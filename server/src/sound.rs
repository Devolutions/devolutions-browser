use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ironrdp_rdpsnd::pdu::{AudioFormat, WaveFormat};
use ironrdp_rdpsnd::server::{NegotiatedFormat, RdpsndError, RdpsndServerHandler, RdpsndServerMessage};
use ironrdp_server::{ServerEvent, ServerEventSender, SoundServerFactory};
use tokio::sync::Semaphore;
use tokio::sync::mpsc::UnboundedSender;

pub const CAPTURE_SAMPLE_RATE: u32 = 48_000;
pub const CAPTURE_FRAMES_PER_BUFFER: i32 = 960;
const MAX_PACKET_FRAMES: usize = 4_800;
const MAX_TAB_BUFFER_FRAMES: usize = 9_600;
const STALE_STREAM_AGE: Duration = Duration::from_millis(150);
const MAX_IN_FLIGHT_WAVES: usize = 32;
const MAX_QUEUED_WAVES: usize = 4;
const CONFIRM_STALL_RECOVERY: Duration = Duration::from_secs(5);

fn pcm_output_format(channels: u16, sample_rate: u32) -> AudioFormat {
    let block_align = channels * 2;
    AudioFormat {
        format: WaveFormat::PCM,
        n_channels: channels,
        n_samples_per_sec: sample_rate,
        n_avg_bytes_per_sec: sample_rate * u32::from(block_align),
        n_block_align: block_align,
        bits_per_sample: 16,
        data: None,
    }
}

#[derive(Clone, Debug)]
pub(crate) struct AudioOutput {
    enabled: bool,
    shared: Arc<Mutex<Shared>>,
}

#[derive(Debug, Default)]
struct Shared {
    events: Option<UnboundedSender<ServerEvent>>,
    generation: u64,
    stream: Option<ActiveStream>,
    streams: BTreeMap<i32, TabAudioBuffer>,
}

#[derive(Debug)]
struct TabAudioBuffer {
    left: VecDeque<f32>,
    right: VecDeque<f32>,
    updated_at: Instant,
}

impl TabAudioBuffer {
    fn new(now: Instant) -> Self {
        Self {
            left: VecDeque::new(),
            right: VecDeque::new(),
            updated_at: now,
        }
    }

    fn len(&self) -> usize {
        self.left.len()
    }

    fn push(&mut self, left_plane: &[f32], right_plane: &[f32], frames: usize, now: Instant) {
        self.updated_at = now;
        for i in 0..frames {
            let l = if left_plane[i].is_finite() { left_plane[i] } else { 0.0 };
            let r = if right_plane[i].is_finite() {
                right_plane[i]
            } else {
                0.0
            };
            self.left.push_back(l);
            self.right.push_back(r);
        }
        while self.left.len() > MAX_TAB_BUFFER_FRAMES {
            self.left.pop_front();
            self.right.pop_front();
        }
    }
}

#[derive(Debug)]
struct ActiveStream {
    generation: u64,
    format: AudioFormat,
    token: Arc<AtomicBool>,
    queued_permits: Arc<Semaphore>,
    unconfirmed: usize,
    blocked_since: Option<Instant>,
}

impl AudioOutput {
    pub(crate) fn new(enabled: bool) -> Self {
        Self {
            enabled,
            shared: Arc::new(Mutex::new(Shared::default())),
        }
    }

    pub(crate) fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub(crate) fn disconnected(&self) {
        if !self.enabled {
            return;
        }
        let mut shared = self.shared.lock().expect("audio-output state poisoned");
        shared.generation = shared.generation.wrapping_add(1);
        shared.streams.clear();
        if let Some(stream) = shared.stream.take() {
            stream.token.store(false, Ordering::Release);
        }
    }

    pub(crate) fn remove_tab(&self, tab: i32) {
        if self.enabled {
            self.shared
                .lock()
                .expect("audio-output state poisoned")
                .streams
                .remove(&tab);
        }
    }

    pub(crate) fn factory(&self) -> Option<Box<dyn SoundServerFactory>> {
        self.enabled
            .then(|| Box::new(self.clone()) as Box<dyn SoundServerFactory>)
    }

    pub(crate) fn push_planar_f32(&self, tab: i32, channels: &[&[f32]], frames: usize, pts_ms: i64) {
        if !self.enabled || channels.is_empty() || frames == 0 {
            return;
        }
        let bounded_frames = frames.min(MAX_PACKET_FRAMES);
        if channels.iter().any(|plane| plane.len() < bounded_frames) {
            return;
        }
        let now = Instant::now();
        let dispatches = {
            let mut shared = self.shared.lock().expect("audio-output state poisoned");
            shared
                .streams
                .retain(|&id, buf| id == tab || now.duration_since(buf.updated_at) <= STALE_STREAM_AGE);
            let Some(events) = shared.events.clone() else {
                return;
            };
            let Some(format) = shared.stream.as_ref().map(|stream| stream.format.clone()) else {
                return;
            };
            let timestamp = u32::try_from(pts_ms.max(0) & i64::from(u32::MAX)).unwrap_or(0);
            let single_tab = shared.streams.is_empty()
                || (shared.streams.len() == 1 && shared.streams.get(&tab).is_some_and(|buf| buf.len() == 0));

            let mut out = Vec::new();
            if single_tab {
                shared
                    .streams
                    .entry(tab)
                    .and_modify(|buf| buf.updated_at = now)
                    .or_insert_with(|| TabAudioBuffer::new(now));
                if let Some(wave) = prepare_wave(&mut shared, &events, &format, channels, bounded_frames, timestamp) {
                    out.push(wave);
                }
            } else {
                let left_plane = channels[0];
                let right_plane = channels.get(1).copied().unwrap_or(left_plane);
                shared
                    .streams
                    .entry(tab)
                    .or_insert_with(|| TabAudioBuffer::new(now))
                    .push(left_plane, right_plane, bounded_frames, now);

                let chunk_cap = CAPTURE_FRAMES_PER_BUFFER as usize;
                loop {
                    let min_len = shared.streams.values().map(TabAudioBuffer::len).min().unwrap_or(0);
                    let max_len = shared.streams.values().map(TabAudioBuffer::len).max().unwrap_or(0);
                    let mix_frames = if min_len > 0 {
                        min_len.min(chunk_cap)
                    } else if max_len >= chunk_cap * 2 {
                        chunk_cap
                    } else {
                        break;
                    };
                    let mut mixed_left = vec![0.0_f32; mix_frames];
                    let mut mixed_right = vec![0.0_f32; mix_frames];
                    for buf in shared.streams.values_mut() {
                        for i in 0..mix_frames {
                            mixed_left[i] += buf.left.pop_front().unwrap_or(0.0);
                            mixed_right[i] += buf.right.pop_front().unwrap_or(0.0);
                        }
                    }
                    for sample in &mut mixed_left {
                        *sample = sample.clamp(-1.0, 1.0);
                    }
                    for sample in &mut mixed_right {
                        *sample = sample.clamp(-1.0, 1.0);
                    }
                    let planes = [mixed_left.as_slice(), mixed_right.as_slice()];
                    match prepare_wave(&mut shared, &events, &format, &planes, mix_frames, timestamp) {
                        Some(wave) => out.push(wave),
                        None => break,
                    }
                }
            }
            out
        };
        for (events, pcm, timestamp, permit, token) in dispatches {
            if events
                .send(ServerEvent::RdpsndWithValidity {
                    message: RdpsndServerMessage::Wave(pcm, timestamp),
                    permit: Some(permit),
                    is_current: Box::new(move || token.load(Ordering::Acquire)),
                })
                .is_err()
            {
                self.disconnected();
                break;
            }
        }
    }
}

type PreparedWave = (
    UnboundedSender<ServerEvent>,
    Vec<u8>,
    u32,
    tokio::sync::OwnedSemaphorePermit,
    Arc<AtomicBool>,
);

fn prepare_wave(
    shared: &mut Shared,
    events: &UnboundedSender<ServerEvent>,
    format: &AudioFormat,
    channels: &[&[f32]],
    frames: usize,
    timestamp: u32,
) -> Option<PreparedWave> {
    let stream = shared.stream.as_mut()?;
    let queued = MAX_QUEUED_WAVES.saturating_sub(stream.queued_permits.available_permits());
    if MAX_IN_FLIGHT_WAVES <= stream.unconfirmed.saturating_add(queued) {
        let now = Instant::now();
        let since = *stream.blocked_since.get_or_insert(now);
        if now.duration_since(since) < CONFIRM_STALL_RECOVERY {
            tracing::trace!("Dropping browser audio packet while RDPSND blocks are unconfirmed");
            return None;
        }
        // Recover if client confirmations stalled past the 16-bit RDPSND timestamp horizon.
        stream.unconfirmed = 0;
        stream.blocked_since = None;
    } else {
        stream.blocked_since = None;
    }
    let Ok(permit) = Arc::clone(&stream.queued_permits).try_acquire_owned() else {
        tracing::trace!("Dropping browser audio packet while RDPSND event queue is full");
        return None;
    };
    let pcm = encode_planar_f32_to_pcm16(channels, frames, format);
    if pcm.is_empty() {
        return None;
    }
    Some((events.clone(), pcm, timestamp, permit, Arc::clone(&stream.token)))
}

impl ServerEventSender for AudioOutput {
    fn set_sender(&mut self, sender: UnboundedSender<ServerEvent>) {
        self.shared.lock().expect("audio-output state poisoned").events = Some(sender);
    }
}

impl SoundServerFactory for AudioOutput {
    fn build_backend(&self) -> Box<dyn RdpsndServerHandler> {
        let mut shared = self.shared.lock().expect("audio-output state poisoned");
        shared.generation = shared.generation.wrapping_add(1);
        if let Some(stream) = shared.stream.take() {
            stream.token.store(false, Ordering::Release);
        }
        let generation = shared.generation;
        drop(shared);
        Box::new(Backend {
            shared: Arc::clone(&self.shared),
            generation,
            formats: vec![
                pcm_output_format(2, CAPTURE_SAMPLE_RATE),
                pcm_output_format(1, CAPTURE_SAMPLE_RATE),
                pcm_output_format(2, 44_100),
            ],
        })
    }
}

#[derive(Debug)]
struct Backend {
    shared: Arc<Mutex<Shared>>,
    generation: u64,
    formats: Vec<AudioFormat>,
}

impl RdpsndServerHandler for Backend {
    fn get_formats(&self) -> &[AudioFormat] {
        &self.formats
    }

    fn choose_format<'a>(&mut self, common: &'a [NegotiatedFormat]) -> Option<&'a NegotiatedFormat> {
        common.first()
    }

    fn start(&mut self, format: &NegotiatedFormat) -> Result<(), Box<dyn RdpsndError>> {
        let mut shared = self.shared.lock().expect("audio-output state poisoned");
        if shared.generation == self.generation {
            if let Some(previous) = shared.stream.take() {
                previous.token.store(false, Ordering::Release);
            }
            shared.stream = Some(ActiveStream {
                generation: self.generation,
                format: format.format().clone(),
                token: Arc::new(AtomicBool::new(true)),
                queued_permits: Arc::new(Semaphore::new(MAX_QUEUED_WAVES)),
                unconfirmed: 0,
                blocked_since: None,
            });
        }
        Ok(())
    }

    fn unconfirmed_waves_changed(&mut self, unconfirmed: usize) {
        let mut shared = self.shared.lock().expect("audio-output state poisoned");
        if let Some(stream) = shared.stream.as_mut()
            && stream.generation == self.generation
        {
            if unconfirmed < stream.unconfirmed {
                stream.blocked_since = None;
            }
            stream.unconfirmed = unconfirmed;
        }
    }

    fn stop(&mut self) {
        let mut shared = self.shared.lock().expect("audio-output state poisoned");
        if shared.stream.as_ref().is_some_and(|s| s.generation == self.generation)
            && let Some(stream) = shared.stream.take()
        {
            stream.token.store(false, Ordering::Release);
        }
    }
}

fn sample_to_i16(sample: f32) -> i16 {
    if !sample.is_finite() {
        return 0;
    }
    let scaled = (sample.clamp(-1.0, 1.0) * f32::from(i16::MAX)).round();
    scaled as i16
}

fn encode_planar_f32_to_pcm16(planes: &[&[f32]], in_frames: usize, target: &AudioFormat) -> Vec<u8> {
    let out_channels = usize::from(target.n_channels);
    if !(out_channels == 1 || out_channels == 2) || target.bits_per_sample != 16 || target.format != WaveFormat::PCM {
        return Vec::new();
    }
    let out_rate = target.n_samples_per_sec.max(1);
    let out_frames = if out_rate == CAPTURE_SAMPLE_RATE {
        in_frames
    } else {
        usize::try_from((u64::try_from(in_frames).unwrap_or(0) * u64::from(out_rate)) / u64::from(CAPTURE_SAMPLE_RATE))
            .unwrap_or(0)
    };
    if out_frames == 0 {
        return Vec::new();
    }
    let mut pcm = Vec::with_capacity(out_frames * out_channels * 2);
    for out_idx in 0..out_frames {
        let (left, right) = if out_rate == CAPTURE_SAMPLE_RATE || in_frames == 1 || out_frames == 1 {
            let src_idx = if out_rate == CAPTURE_SAMPLE_RATE {
                out_idx
            } else {
                ((out_idx * in_frames) / out_frames).min(in_frames - 1)
            };
            let l = planes[0][src_idx];
            let r = planes.get(1).map_or(l, |plane| plane[src_idx]);
            (l, r)
        } else {
            let pos = (out_idx as f64) * (CAPTURE_SAMPLE_RATE as f64) / (out_rate as f64);
            let idx = (pos.floor() as usize).min(in_frames - 1);
            let next = (idx + 1).min(in_frames - 1);
            let frac = (pos - idx as f64) as f32;
            let lerp = |plane: &[f32]| {
                let a = if plane[idx].is_finite() { plane[idx] } else { 0.0 };
                let b = if plane[next].is_finite() { plane[next] } else { 0.0 };
                a + (b - a) * frac
            };
            let l = lerp(planes[0]);
            let r = planes.get(1).map_or(l, |plane| lerp(plane));
            (l, r)
        };
        if out_channels == 2 {
            pcm.extend_from_slice(&sample_to_i16(left).to_le_bytes());
            pcm.extend_from_slice(&sample_to_i16(right).to_le_bytes());
        } else {
            let mono = 0.5 * (left + right);
            pcm.extend_from_slice(&sample_to_i16(mono).to_le_bytes());
        }
    }
    pcm
}

#[cfg(test)]
mod tests {
    use ironrdp_core::encode_vec;
    use ironrdp_rdpsnd::pdu::{ClientAudioFormatPdu, ClientAudioOutputPdu, QualityMode, TrainingConfirmPdu, Version};
    use ironrdp_rdpsnd::server::RdpsndServer;
    use ironrdp_svc::SvcProcessor as _;
    use tokio::sync::mpsc::unbounded_channel;

    use super::*;

    fn negotiate(output: &mut AudioOutput, channels: u16) -> RdpsndServer {
        let backend = output.build_backend();
        let mut server = RdpsndServer::new(backend);
        server.start().unwrap();
        let client_formats = ClientAudioOutputPdu::AudioFormat(ClientAudioFormatPdu {
            version: Version::V8,
            flags: ironrdp_rdpsnd::pdu::AudioFormatFlags::ALIVE,
            formats: vec![pcm_output_format(channels, CAPTURE_SAMPLE_RATE)],
            volume_left: 0xFFFF,
            volume_right: 0xFFFF,
            pitch: 0,
            dgram_port: 0,
        });
        server.process(&encode_vec(&client_formats).unwrap()).unwrap();
        let quality = ClientAudioOutputPdu::QualityMode(ironrdp_rdpsnd::pdu::QualityModePdu {
            quality_mode: QualityMode::Dynamic,
        });
        server.process(&encode_vec(&quality).unwrap()).unwrap();
        let training = ClientAudioOutputPdu::TrainingConfirm(TrainingConfirmPdu {
            timestamp: 1,
            pack_size: 8,
        });
        server.process(&encode_vec(&training).unwrap()).unwrap();
        server
    }

    // oracle: mutant swapping stereo channels, mis-scaling normalized floats, or propagating NaN.
    #[test]
    fn planar_float_packets_encode_interleaved_little_endian_pcm16_and_mix_background_tabs() {
        let mut output = AudioOutput::new(true);
        let (sender, mut events) = unbounded_channel();
        output.set_sender(sender);
        let _server = negotiate(&mut output, 2);

        // First packet from a single tab takes the zero-latency fast path.
        output.push_planar_f32(1, &[&[1.0, f32::NAN], &[-1.0, 0.0]], 2, 250);
        let ServerEvent::RdpsndWithValidity {
            message: RdpsndServerMessage::Wave(bytes, ts),
            is_current,
            ..
        } = events.try_recv().expect("RDPSND wave")
        else {
            panic!("expected RDPSND wave event");
        };
        assert!(is_current());
        assert_eq!(ts, 250);
        let samples: Vec<i16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&chunk| i16::from_le_bytes(chunk))
            .collect();
        assert_eq!(samples, [i16::MAX, -i16::MAX, 0, 0]);

        // Second active tab triggers software mixing and additive clamping to [-1.0, 1.0].
        output.push_planar_f32(2, &[&[0.6, -0.7], &[0.5, -0.6]], 2, 270);
        assert!(events.try_recv().is_err(), "mixer waits for tab 1 chunk");
        output.push_planar_f32(1, &[&[0.7, -0.6], &[0.2, 0.1]], 2, 270);
        let ServerEvent::RdpsndWithValidity {
            message: RdpsndServerMessage::Wave(mixed_bytes, _),
            ..
        } = events.try_recv().expect("mixed wave")
        else {
            panic!("expected mixed RDPSND wave event");
        };
        let mixed: Vec<i16> = mixed_bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&chunk| i16::from_le_bytes(chunk))
            .collect();
        assert_eq!(mixed[0], i16::MAX, "positive sum should clamp to +1.0");
        assert_eq!(mixed[2], -i16::MAX, "negative sum should clamp to -1.0");
        assert_eq!(mixed[1], sample_to_i16(0.7));
        assert_eq!(mixed[3], sample_to_i16(-0.5));

        // Removing the background tab returns tab 1 to the zero-latency fast path.
        output.remove_tab(2);
        output.push_planar_f32(1, &[&[0.25], &[0.25]], 1, 290);
        assert!(events.try_recv().is_ok(), "single tab should bypass mixer buffer");

        output.disconnected();
        assert!(!is_current(), "disconnect must invalidate queued RDPSND waves");
    }

    #[test]
    fn linear_resampler_interpolates_48khz_to_44100hz() {
        let ramp: Vec<f32> = (0..480).map(|i| i as f32 / 479.0).collect();
        let format = pcm_output_format(1, 44_100);
        let bytes = encode_planar_f32_to_pcm16(&[&ramp], ramp.len(), &format);
        let samples: Vec<i16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&chunk| i16::from_le_bytes(chunk))
            .collect();
        assert_eq!(samples.len(), 441);
        assert_eq!(samples[0], 0);
        // Check mid-sample is linearly interpolated between adjacent 48kHz samples.
        let expected_pos = 10.0 * 48_000.0 / 44_100.0;
        let expected_val = (expected_pos / 479.0) as f32;
        assert!((samples[10] - sample_to_i16(expected_val)).abs() <= 1);
    }

    // oracle: mutant queueing unbounded RDPSND waves without client WaveConfirm or double-counting duplicate/forged confirms.
    #[test]
    fn unconfirmed_waves_cap_at_limit_and_resume_after_valid_wave_confirm() {
        let mut output = AudioOutput::new(true);
        let (sender, mut events) = unbounded_channel();
        output.set_sender(sender);
        let mut server = negotiate(&mut output, 1);

        for i in 0..MAX_IN_FLIGHT_WAVES {
            output.push_planar_f32(1, &[&[0.5], &[0.5]], 1, (100 + i) as i64);
            let ServerEvent::RdpsndWithValidity {
                message: RdpsndServerMessage::Wave(data, ts),
                ..
            } = events.try_recv().expect("queued wave")
            else {
                panic!("expected wave");
            };
            server.wave(data, ts).unwrap();
        }
        output.push_planar_f32(1, &[&[0.5], &[0.5]], 1, 500);
        assert!(events.try_recv().is_err(), "exceeded MAX_IN_FLIGHT_WAVES");

        // Stale confirm (timestamp before send timestamp 100) must not release a slot.
        let stale = ClientAudioOutputPdu::WaveConfirm(ironrdp_rdpsnd::pdu::WaveConfirmPdu {
            timestamp: 50,
            block_no: 0,
        });
        server.process(&encode_vec(&stale).unwrap()).unwrap();
        output.push_planar_f32(1, &[&[0.5], &[0.5]], 1, 501);
        assert!(events.try_recv().is_err(), "stale confirm released a wave slot");

        let confirm = ClientAudioOutputPdu::WaveConfirm(ironrdp_rdpsnd::pdu::WaveConfirmPdu {
            timestamp: 110,
            block_no: 0,
        });
        // Windows and FreeRDP send two WaveConfirms per block; the second must not free an extra slot.
        server.process(&encode_vec(&confirm).unwrap()).unwrap();
        server.process(&encode_vec(&confirm).unwrap()).unwrap();

        output.push_planar_f32(1, &[&[0.5], &[0.5]], 1, 999);
        let ServerEvent::RdpsndWithValidity {
            message: RdpsndServerMessage::Wave(data, ts),
            ..
        } = events.try_recv().expect("resumed wave")
        else {
            panic!("expected resumed wave");
        };
        server.wave(data, ts).unwrap();
        output.push_planar_f32(1, &[&[0.5], &[0.5]], 1, 1000);
        assert!(events.try_recv().is_err(), "duplicate confirm freed an extra wave slot");
    }
}
