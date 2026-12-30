//! Server-side DVC Transfer managers (`0x25`):
//! - [`DvcWriteTransferManager`]: watches staged `FILE_SAVE` targets and streams positioned 64 KiB
//!   `NOW_BROWSER_TRANSFER_WRITE_REQ_MSG` chunks followed by `NOW_BROWSER_TRANSFER_COMMIT_REQ_MSG` to the client.
//! - [`DvcPushDownloadManager`]: stages CEF downloads when RDPDR `DL` is unavailable and pushes them to the client
//!   over `NOW_BROWSER_TRANSFER_OPEN_MSG` (`DOWNLOAD` + `PUSH`) and credit-controlled `NOW_BROWSER_TRANSFER_PUSH_MSG`.

use std::collections::{BTreeMap, VecDeque};
use std::fs::{self, File};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime};

use now_browser_pdu::now_proto_pdu::NowProtoError;
use now_browser_pdu::{
    CLIENT_ALLOCATED_ID, MAX_TRANSFER_CHUNK_SIZE, NowBrowserMessage, NowBrowserTransferAccess,
    NowBrowserTransferCloseMsg, NowBrowserTransferCommitReqMsg, NowBrowserTransferCommitRspMsg,
    NowBrowserTransferCreditMsg, NowBrowserTransferOpenMsg, NowBrowserTransferPurpose, NowBrowserTransferPushMsg,
    NowBrowserTransferWriteReqMsg, NowBrowserTransferWriteRspMsg,
};

use crate::download::{Budget, Limits, Listed, Progress, safe_name};
use crate::save::SETTLE;

/// Maximum number of page save targets watched concurrently.
const MAX_WATCHED_SAVES: usize = 16;

fn file_version(path: &Path) -> Option<(u64, SystemTime)> {
    let meta = fs::metadata(path).ok()?;
    Some((meta.len(), meta.modified().ok()?))
}

enum WritePhase {
    Watching {
        written: Option<(u64, SystemTime)>,
        seen: Option<((u64, SystemTime), Instant)>,
    },
    Writing {
        copy_path: PathBuf,
        file: File,
        offset: u64,
        total_len: u64,
        in_flight_write: Option<u32>,
    },
    Committing {
        copy_path: PathBuf,
        in_flight_commit: u32,
    },
}

struct WatchedSave {
    stream_id: u32,
    staged_path: PathBuf,
    name: String,
    one_shot: bool,
    phase: WritePhase,
}

/// Streams staged save targets (`FILE_SAVE`) to client-owned writable Transfer streams using positioned
/// `WRITE_REQ`/`WRITE_RSP` chunks and explicit `COMMIT_REQ`/`COMMIT_RSP` confirmation.
#[derive(Default)]
pub(crate) struct DvcWriteTransferManager {
    saves: Vec<WatchedSave>,
    next_req_id: u32,
}

impl DvcWriteTransferManager {
    fn alloc_req_id(&mut self) -> u32 {
        self.next_req_id = self.next_req_id.wrapping_add(1) % CLIENT_ALLOCATED_ID;
        if self.next_req_id == 0 {
            self.next_req_id = 1;
        }
        self.next_req_id
    }

    /// Watches `staged_path` for page saves (which may be written repeatedly by the File System Access API) and
    /// streams each settled version to `stream_id`.
    pub(crate) fn watch_page_save(&mut self, stream_id: u32, staged_path: PathBuf, name: String) -> Vec<NowBrowserMessage> {
        let mut out = Vec::new();
        while self.saves.len() >= MAX_WATCHED_SAVES {
            if let Some(idx) = self
                .saves
                .iter()
                .position(|s| matches!(s.phase, WritePhase::Watching { .. }))
            {
                let old = self.saves.remove(idx);
                out.push(NowBrowserMessage::TransferClose(NowBrowserTransferCloseMsg::new(
                    old.stream_id,
                    false,
                )));
            } else {
                break;
            }
        }
        self.saves.push(WatchedSave {
            stream_id,
            staged_path,
            name,
            one_shot: false,
            phase: WritePhase::Watching {
                written: None,
                seen: None,
            },
        });
        out
    }

    /// Immediately starts streaming a completed staged file (such as a Save-As download/PDF) to `stream_id` and
    /// closes the stream after commit.
    #[allow(dead_code)]
    pub(crate) fn start_one_shot(&mut self, stream_id: u32, staged_path: PathBuf, name: String) -> Vec<NowBrowserMessage> {
        self.saves.push(WatchedSave {
            stream_id,
            staged_path,
            name,
            one_shot: true,
            phase: WritePhase::Watching {
                written: None,
                seen: None,
            },
        });
        self.poll(Instant::now())
    }

    /// Checks watched files for settled changes and emits the first write chunk for any file ready to transfer.
    pub(crate) fn poll(&mut self, now: Instant) -> Vec<NowBrowserMessage> {
        let mut messages = Vec::new();
        let mut ready_indices = Vec::new();
        for (idx, save) in self.saves.iter_mut().enumerate() {
            let WritePhase::Watching { written, seen } = &mut save.phase else {
                continue;
            };
            let Some(version) = file_version(&save.staged_path) else {
                continue;
            };
            if *written == Some(version) {
                continue;
            }
            if !save.one_shot {
                match seen {
                    Some((last, since)) if *last == version => {
                        if now.saturating_duration_since(*since) < SETTLE {
                            continue;
                        }
                    }
                    _ => {
                        *seen = Some((version, now));
                        continue;
                    }
                }
            }
            *written = Some(version);
            ready_indices.push((idx, version.0));
        }

        for (idx, total_len) in ready_indices {
            let copy_path = self.saves[idx].staged_path.with_file_name(".now-write-copy");
            if fs::copy(&self.saves[idx].staged_path, &copy_path).is_err() {
                continue;
            }
            let Ok(file) = File::open(&copy_path) else {
                let _ = fs::remove_file(&copy_path);
                continue;
            };
            self.saves[idx].phase = WritePhase::Writing {
                copy_path,
                file,
                offset: 0,
                total_len,
                in_flight_write: None,
            };
            if let Some(msg) = self.send_next_chunk(idx) {
                messages.push(msg);
            }
        }
        messages
    }

    /// Handles a client `NOW_BROWSER_TRANSFER_WRITE_RSP_MSG`, advancing to the next chunk or sending `COMMIT_REQ`.
    pub(crate) fn on_write_rsp(&mut self, rsp: NowBrowserTransferWriteRspMsg) -> Vec<NowBrowserMessage> {
        let Some(idx) = self.saves.iter().position(|save| {
            matches!(save.phase, WritePhase::Writing { in_flight_write: Some(id), .. } if id == rsp.request_id())
        }) else {
            return Vec::new();
        };
        if let Err(err) = rsp.to_result() {
            tracing::warn!(
                stream = self.saves[idx].stream_id,
                name = %self.saves[idx].name,
                ?err,
                "Client rejected TransferWriteReq"
            );
            return self.abort_index(idx);
        }
        if let WritePhase::Writing {
            in_flight_write,
            offset,
            total_len,
            copy_path,
            ..
        } = &mut self.saves[idx].phase
        {
            *in_flight_write = None;
            if *offset >= *total_len {
                let copy_path = copy_path.clone();
                let stream_id = self.saves[idx].stream_id;
                let req_id = self.alloc_req_id();
                self.saves[idx].phase = WritePhase::Committing {
                    copy_path,
                    in_flight_commit: req_id,
                };
                return vec![NowBrowserMessage::TransferCommitReq(NowBrowserTransferCommitReqMsg::new(
                    req_id, stream_id,
                ))];
            }
        }
        self.send_next_chunk(idx).into_iter().collect()
    }

    /// Handles a client `NOW_BROWSER_TRANSFER_COMMIT_RSP_MSG`.
    pub(crate) fn on_commit_rsp(&mut self, rsp: NowBrowserTransferCommitRspMsg) -> Vec<NowBrowserMessage> {
        let Some(idx) = self.saves.iter().position(|save| {
            matches!(save.phase, WritePhase::Committing { in_flight_commit, .. } if in_flight_commit == rsp.request_id())
        }) else {
            return Vec::new();
        };
        let stream_id = self.saves[idx].stream_id;
        let one_shot = self.saves[idx].one_shot;
        if let WritePhase::Committing { copy_path, .. } = &self.saves[idx].phase {
            let _ = fs::remove_file(copy_path);
        }
        if let Err(err) = rsp.to_result() {
            tracing::warn!(
                stream = stream_id,
                name = %self.saves[idx].name,
                ?err,
                "Client failed to commit save target"
            );
        } else {
            tracing::info!(stream = stream_id, name = %self.saves[idx].name, "Committed save target over DVC");
        }
        if one_shot {
            self.saves.remove(idx);
            vec![NowBrowserMessage::TransferClose(NowBrowserTransferCloseMsg::new(
                stream_id, false,
            ))]
        } else {
            let version = file_version(&self.saves[idx].staged_path);
            self.saves[idx].phase = WritePhase::Watching {
                written: version,
                seen: None,
            };
            Vec::new()
        }
    }

    /// Handles a client-initiated `NOW_BROWSER_TRANSFER_CLOSE_MSG` for a watched save stream.
    pub(crate) fn on_client_close(&mut self, stream_id: u32) {
        if let Some(idx) = self.saves.iter().position(|s| s.stream_id == stream_id) {
            let save = self.saves.remove(idx);
            cleanup_write_phase(save.phase);
        }
    }

    /// Clears all watched save streams on channel disconnect.
    pub(crate) fn reset(&mut self) {
        for save in self.saves.drain(..) {
            cleanup_write_phase(save.phase);
        }
    }

    fn send_next_chunk(&mut self, idx: usize) -> Option<NowBrowserMessage> {
        let req_id = self.alloc_req_id();
        let save = self.saves.get_mut(idx)?;
        let WritePhase::Writing {
            file,
            offset,
            total_len,
            in_flight_write,
            ..
        } = &mut save.phase
        else {
            return None;
        };
        let mut buf = vec![0u8; MAX_TRANSFER_CHUNK_SIZE as usize];
        let mut n = 0usize;
        while n < buf.len() {
            match file.read(&mut buf[n..]) {
                Ok(0) => break,
                Ok(read) => n += read,
                Err(_) => return None,
            }
        }
        buf.truncate(n);
        let chunk_offset = *offset;
        *offset = offset.saturating_add(n as u64);
        let truncate = *offset >= *total_len || n == 0;
        *in_flight_write = Some(req_id);
        Some(NowBrowserMessage::TransferWriteReq(
            NowBrowserTransferWriteReqMsg::new(req_id, save.stream_id, chunk_offset, buf).with_truncate(truncate),
        ))
    }

    fn abort_index(&mut self, idx: usize) -> Vec<NowBrowserMessage> {
        let save = self.saves.remove(idx);
        cleanup_write_phase(save.phase);
        vec![NowBrowserMessage::TransferClose(NowBrowserTransferCloseMsg::new(
            save.stream_id,
            false,
        ))]
    }
}

fn cleanup_write_phase(phase: WritePhase) {
    match phase {
        WritePhase::Watching { .. } => {}
        WritePhase::Writing { copy_path, .. } | WritePhase::Committing { copy_path, .. } => {
            let _ = fs::remove_file(copy_path);
        }
    }
}

struct PushDownloadEntry {
    download_id: u32,
    stream_id: Option<u32>,
    name: String,
    origin: String,
    staged_path: PathBuf,
    received: u64,
    total: Option<u64>,
    cef_complete: bool,
    paused: bool,
    cancelled: bool,
    pushed_bytes: u64,
    credit: u32,
    file: Option<File>,
}

struct PushDownloadState {
    root: PathBuf,
    enabled: bool,
    negotiated: bool,
    budget: Budget,
    next_stream_id: u32,
    entries: BTreeMap<u32, PushDownloadEntry>,
    ended: VecDeque<Listed>,
    pending_messages: VecDeque<NowBrowserMessage>,
}

/// Manages server-staged downloads pushed directly to the client over `NOW_BROWSER_TRANSFER_PUSH_MSG` +
/// `NOW_BROWSER_TRANSFER_CREDIT_MSG` when RDPDR drive redirection is unavailable.
#[derive(Clone)]
pub(crate) struct DvcPushDownloadManager(Arc<Mutex<PushDownloadState>>);

impl DvcPushDownloadManager {
    pub(crate) fn new(profile_dir: &Path, enabled: bool, limits: Limits) -> anyhow::Result<Self> {
        let root = profile_dir.join("dvc-downloads");
        fs::create_dir_all(&root)?;
        Ok(Self(Arc::new(Mutex::new(PushDownloadState {
            root,
            enabled,
            negotiated: false,
            budget: Budget::new(limits)?,
            next_stream_id: 0,
            entries: BTreeMap::new(),
            ended: VecDeque::new(),
            pending_messages: VecDeque::new(),
        }))))
    }

    /// Updates whether the current client negotiated `NOW_BROWSER_CAP_TRANSFER_PUSH`.
    pub(crate) fn set_negotiated(&self, negotiated: bool) {
        let mut state = self.0.lock().expect("dvc downloads poisoned");
        state.negotiated = negotiated;
        if !negotiated {
            let ids: Vec<u32> = state.entries.keys().copied().collect();
            for id in ids {
                if let Some(entry) = state.entries.remove(&id) {
                    state.budget.finish(id);
                    let _ = fs::remove_file(&entry.staged_path);
                    state.ended.push_back(Listed {
                        id,
                        name: entry.name,
                        origin: entry.origin,
                        progress: Progress::Failed,
                        received: entry.received,
                        total: entry.total,
                    });
                }
            }
            state.pending_messages.clear();
        }
    }

    /// Whether a download can be staged and pushed over NOW-BROWSER DVC right now.
    pub(crate) fn available(&self) -> bool {
        let state = self.0.lock().expect("dvc downloads poisoned");
        state.enabled && state.negotiated
    }

    /// Stages CEF download `download_id` on disk and returns the local staging path for CEF to write into.
    pub(crate) fn begin(&self, download_id: u32, raw_name: &str, origin: &str) -> anyhow::Result<PathBuf> {
        let mut state = self.0.lock().expect("dvc downloads poisoned");
        anyhow::ensure!(state.enabled && state.negotiated, "DVC push downloads unavailable");
        let name = safe_name(raw_name).unwrap_or_else(|_| crate::upload::staging_name(raw_name));
        state.budget.start(download_id)?;
        let staged_path = state.root.join(format!("{download_id}-{name}"));
        state.entries.insert(
            download_id,
            PushDownloadEntry {
                download_id,
                stream_id: None,
                name,
                origin: origin.to_owned(),
                staged_path: staged_path.clone(),
                received: 0,
                total: None,
                cef_complete: false,
                paused: false,
                cancelled: false,
                pushed_bytes: 0,
                credit: 0,
                file: None,
            },
        );
        Ok(staged_path)
    }

    pub(crate) fn tracks(&self, download_id: u32) -> bool {
        self.0
            .lock()
            .expect("dvc downloads poisoned")
            .entries
            .contains_key(&download_id)
    }

    /// Updates CEF progress for a staged DVC download. Returns `true` if CEF should cancel the download.
    pub(crate) fn on_cef_progress(
        &self,
        download_id: u32,
        received: u64,
        total: Option<u64>,
        paused: bool,
        complete: bool,
        cancelled: bool,
    ) -> bool {
        let mut state = self.0.lock().expect("dvc downloads poisoned");
        if !state.entries.contains_key(&download_id) {
            return false;
        }
        let budget_err = state.budget.observe(download_id, received).is_err();
        let should_cancel = {
            let entry = state.entries.get_mut(&download_id).expect("checked");
            entry.received = received;
            entry.total = total.filter(|&t| t > 0);
            entry.paused = paused;
            if budget_err || cancelled {
                entry.cancelled = true;
                true
            } else {
                if complete {
                    entry.cef_complete = true;
                }
                entry.cancelled
            }
        };

        if should_cancel {
            if let Some(entry) = state.entries.remove(&download_id) {
                state.budget.finish(download_id);
                let _ = fs::remove_file(&entry.staged_path);
                if let Some(stream_id) = entry.stream_id {
                    state
                        .pending_messages
                        .push_back(NowBrowserMessage::TransferClose(NowBrowserTransferCloseMsg::from_error(
                            stream_id,
                            NowProtoError::Aborted,
                        )));
                }
                state.ended.push_back(Listed {
                    id: download_id,
                    name: entry.name,
                    origin: entry.origin,
                    progress: if budget_err { Progress::Failed } else { Progress::Cancelled },
                    received: entry.received,
                    total: entry.total,
                });
            }
            return true;
        }

        if complete {
            let stream_id = alloc_server_stream_id(&mut state.next_stream_id);
            if let Some(entry) = state.entries.get_mut(&download_id) {
                let actual_size = fs::metadata(&entry.staged_path).map(|m| m.len()).unwrap_or(entry.received);
                entry.received = actual_size;
                entry.total = Some(actual_size);
                entry.stream_id = Some(stream_id);
                let open = NowBrowserTransferOpenMsg::new(
                    stream_id,
                    NowBrowserTransferPurpose::DOWNLOAD,
                    NowBrowserTransferAccess::PUSH,
                    actual_size,
                    &entry.name,
                    "",
                );
                state.pending_messages.push_back(NowBrowserMessage::TransferOpen(open));
            }
        }
        false
    }

    /// Marks download `download_id` as cancelled by the client.
    pub(crate) fn cancel(&self, download_id: u32) -> bool {
        let mut state = self.0.lock().expect("dvc downloads poisoned");
        let Some(entry) = state.entries.get_mut(&download_id) else {
            return false;
        };
        entry.cancelled = true;
        if entry.cef_complete {
            let entry = state.entries.remove(&download_id).expect("checked");
            state.budget.finish(download_id);
            let _ = fs::remove_file(&entry.staged_path);
            if let Some(stream_id) = entry.stream_id {
                state
                    .pending_messages
                    .push_back(NowBrowserMessage::TransferClose(NowBrowserTransferCloseMsg::from_error(
                        stream_id,
                        NowProtoError::Aborted,
                    )));
            }
            state.ended.push_back(Listed {
                id: download_id,
                name: entry.name,
                origin: entry.origin,
                progress: Progress::Cancelled,
                received: entry.received,
                total: entry.total,
            });
        }
        true
    }

    /// Applies incoming `NOW_BROWSER_TRANSFER_CREDIT_MSG` from the client and queues `TransferPush` chunks within
    /// granted credit.
    pub(crate) fn on_credit(&self, credit: NowBrowserTransferCreditMsg) {
        let mut state = self.0.lock().expect("dvc downloads poisoned");
        let Some(download_id) = state
            .entries
            .values()
            .find(|e| e.stream_id == Some(credit.stream_id))
            .map(|e| e.download_id)
        else {
            return;
        };
        let overflow = {
            let entry = state.entries.get_mut(&download_id).expect("checked");
            match entry.credit.checked_add(credit.bytes) {
                Some(sum) => {
                    entry.credit = sum;
                    false
                }
                None => true,
            }
        };
        if overflow {
            if let Some(entry) = state.entries.remove(&download_id) {
                state.budget.finish(download_id);
                let _ = fs::remove_file(&entry.staged_path);
                state
                    .pending_messages
                    .push_back(NowBrowserMessage::TransferClose(NowBrowserTransferCloseMsg::from_error(
                        credit.stream_id,
                        NowProtoError::InvalidRequest,
                    )));
                state.ended.push_back(Listed {
                    id: download_id,
                    name: entry.name,
                    origin: entry.origin,
                    progress: Progress::Failed,
                    received: entry.received,
                    total: entry.total,
                });
            }
            return;
        }
        pump_push_entry(&mut state, download_id);
    }

    /// Handles a client-initiated `NOW_BROWSER_TRANSFER_CLOSE_MSG` on a pushed download stream.
    pub(crate) fn on_client_close(&self, msg: &NowBrowserTransferCloseMsg) {
        let mut state = self.0.lock().expect("dvc downloads poisoned");
        let Some(download_id) = state
            .entries
            .values()
            .find(|e| e.stream_id == Some(msg.stream_id()))
            .map(|e| e.download_id)
        else {
            return;
        };
        if let Some(entry) = state.entries.remove(&download_id) {
            state.budget.finish(download_id);
            let _ = fs::remove_file(&entry.staged_path);
            let progress = if msg.to_result().is_ok() && entry.cef_complete {
                Progress::Complete
            } else {
                Progress::Failed
            };
            state.ended.push_back(Listed {
                id: download_id,
                name: entry.name,
                origin: entry.origin,
                progress,
                received: entry.received,
                total: entry.total,
            });
        }
    }

    /// Drains outbound `TransferOpen`, `TransferPush`, and `TransferClose` messages ready to send to the client.
    pub(crate) fn drain_messages(&self) -> Vec<NowBrowserMessage> {
        let mut state = self.0.lock().expect("dvc downloads poisoned");
        state.pending_messages.drain(..).collect()
    }

    /// Returns the listed download states for `PromptChannel::publish_downloads`.
    pub(crate) fn listed(&self) -> Vec<Listed> {
        let state = self.0.lock().expect("dvc downloads poisoned");
        let mut out: Vec<Listed> = state.ended.iter().cloned().collect();
        for entry in state.entries.values() {
            let progress = if entry.paused {
                Progress::Paused
            } else {
                Progress::Running
            };
            out.push(Listed {
                id: entry.download_id,
                name: entry.name.clone(),
                origin: entry.origin.clone(),
                progress,
                received: entry.received,
                total: entry.total,
            });
        }
        out
    }
}

fn alloc_server_stream_id(next: &mut u32) -> u32 {
    *next = next.wrapping_add(1) % CLIENT_ALLOCATED_ID;
    if *next == 0 {
        *next = 1;
    }
    *next
}

fn pump_push_entry(state: &mut PushDownloadState, download_id: u32) {
    let mut finished = None;
    if let Some(entry) = state.entries.get_mut(&download_id) {
        let Some(stream_id) = entry.stream_id else {
            return;
        };
        if entry.file.is_none() {
            match File::open(&entry.staged_path) {
                Ok(f) => entry.file = Some(f),
                Err(_) => {
                    finished = Some(Progress::Failed);
                }
            }
        }
        if finished.is_none() {
            let total_size = entry.total.unwrap_or(entry.received);
            while entry.credit > 0 || total_size == 0 {
                let cap = entry.credit.min(MAX_TRANSFER_CHUNK_SIZE) as usize;
                let mut buf = vec![0u8; cap];
                let mut n = 0usize;
                if let Some(file) = entry.file.as_mut() {
                    while n < cap {
                        match file.read(&mut buf[n..]) {
                            Ok(0) => break,
                            Ok(read) => n += read,
                            Err(_) => {
                                finished = Some(Progress::Failed);
                                break;
                            }
                        }
                    }
                }
                if finished.is_some() {
                    break;
                }
                buf.truncate(n);
                entry.credit -= n as u32;
                entry.pushed_bytes = entry.pushed_bytes.saturating_add(n as u64);
                let last = entry.pushed_bytes >= total_size || n == 0;
                state
                    .pending_messages
                    .push_back(NowBrowserMessage::TransferPush(NowBrowserTransferPushMsg::new(
                        stream_id, buf, last,
                    )));
                if last {
                    finished = Some(Progress::Complete);
                    break;
                }
            }
        }
    }

    if let Some(progress) = finished
        && let Some(entry) = state.entries.remove(&download_id)
    {
        state.budget.finish(download_id);
        let _ = fs::remove_file(&entry.staged_path);
        if progress != Progress::Complete
            && let Some(stream_id) = entry.stream_id
        {
            state
                .pending_messages
                .push_back(NowBrowserMessage::TransferClose(NowBrowserTransferCloseMsg::from_error(
                    stream_id,
                    NowProtoError::Aborted,
                )));
        }
        state.ended.push_back(Listed {
            id: download_id,
            name: entry.name,
            origin: entry.origin,
            progress,
            received: entry.received,
            total: entry.total,
        });
        while state.ended.len() > 64 {
            state.ended.pop_front();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_transfer_manager_chunks_truncates_and_commits() {
        let dir = tempfile::tempdir().expect("tempdir");
        let staged = dir.path().join("doc.bin");
        let payload = vec![0x5Au8; (MAX_TRANSFER_CHUNK_SIZE as usize) + 123];
        fs::write(&staged, &payload).expect("seed staged");

        let mut mgr = DvcWriteTransferManager::default();
        let msgs = mgr.start_one_shot(0x8000_0005, staged, "doc.bin".to_owned());
        assert_eq!(msgs.len(), 1);
        let NowBrowserMessage::TransferWriteReq(w1) = &msgs[0] else {
            panic!("expected WriteReq 1");
        };
        assert_eq!(w1.offset, 0);
        assert_eq!(w1.data.len(), MAX_TRANSFER_CHUNK_SIZE as usize);
        assert!(!w1.truncate);

        let msgs2 = mgr.on_write_rsp(NowBrowserTransferWriteRspMsg::new(w1.request_id));
        let NowBrowserMessage::TransferWriteReq(w2) = &msgs2[0] else {
            panic!("expected WriteReq 2");
        };
        assert_eq!(w2.offset, u64::from(MAX_TRANSFER_CHUNK_SIZE));
        assert_eq!(w2.data.len(), 123);
        assert!(w2.truncate);

        let msgs3 = mgr.on_write_rsp(NowBrowserTransferWriteRspMsg::new(w2.request_id));
        let NowBrowserMessage::TransferCommitReq(commit) = &msgs3[0] else {
            panic!("expected CommitReq");
        };
        assert_eq!(commit.stream_id, 0x8000_0005);

        let msgs4 = mgr.on_commit_rsp(NowBrowserTransferCommitRspMsg::new(commit.request_id));
        assert!(matches!(
            msgs4.as_slice(),
            [NowBrowserMessage::TransferClose(c)] if c.stream_id() == 0x8000_0005 && !c.commit()
        ));
    }

    #[test]
    fn push_download_manager_respects_credit_and_completes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mgr = DvcPushDownloadManager::new(dir.path(), true, Limits::default()).expect("mgr");
        mgr.set_negotiated(true);
        let staged = mgr.begin(42, "hello.txt", "https://example.test").expect("begin");
        fs::write(&staged, b"0123456789").expect("write staged");
        assert!(!mgr.on_cef_progress(42, 10, Some(10), false, true, false));

        let open_msgs = mgr.drain_messages();
        let NowBrowserMessage::TransferOpen(open) = &open_msgs[0] else {
            panic!("expected TransferOpen");
        };
        assert_eq!(open.purpose, NowBrowserTransferPurpose::DOWNLOAD);
        assert_eq!(open.size, 10);

        mgr.on_credit(NowBrowserTransferCreditMsg::new(open.stream_id, 6));
        let p1 = mgr.drain_messages();
        let NowBrowserMessage::TransferPush(chunk1) = &p1[0] else {
            panic!("expected Push 1");
        };
        assert_eq!(chunk1.data, b"012345");
        assert!(!chunk1.last);

        mgr.on_credit(NowBrowserTransferCreditMsg::new(open.stream_id, 10));
        let p2 = mgr.drain_messages();
        let NowBrowserMessage::TransferPush(chunk2) = &p2[0] else {
            panic!("expected Push 2");
        };
        assert_eq!(chunk2.data, b"6789");
        assert!(chunk2.last);

        let listed = mgr.listed();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].progress, Progress::Complete);
        assert!(!staged.exists());
    }
}
