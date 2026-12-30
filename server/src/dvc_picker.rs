//! DVC-native file picker (`0x24`) and chunked Transfer pull staging (`0x25`) for CEF file choosers.
//!
//! When a client negotiates `NOW_BROWSER_CAP_PICKER_FILE_OPEN` / `FOLDER` + `DELIVER_STREAM` and
//! `NOW_BROWSER_CAP_TRANSFER_READ`, the server delegates page file choosers directly to the client's native OS file
//! dialog and pulls the selected files over positioned 64 KiB `NOW_BROWSER_TRANSFER_READ_REQ_MSG` chunks without
//! requiring RDPDR drive redirection.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use now_browser_pdu::{
    CLIENT_ALLOCATED_ID, MAX_TRANSFER_CHUNK_SIZE, NowBrowserContext, NowBrowserDecision, NowBrowserFileDelivery,
    NowBrowserFileFilter, NowBrowserFileRequest, NowBrowserFileRequestFlags, NowBrowserOrigin, NowBrowserPickedFile,
    NowBrowserPickedFileFlags, NowBrowserPickerAnswer, NowBrowserPickerFilesMsg, NowBrowserPickerKind,
    NowBrowserPickerReqMsg, NowBrowserPickerReqPayload, NowBrowserPickerRspMsg, NowBrowserRect, NowBrowserStartIn,
    NowBrowserTransferCloseMsg, NowBrowserTransferReadReqMsg, NowBrowserTransferReadRspMsg,
};

use crate::files::{self, Mode};
use crate::upload::{self, Limits};

static STAGING_SEQ: AtomicU64 = AtomicU64::new(1);

/// Maximum number of completed staging directories retained simultaneously so CEF can read previously uploaded files.
const MAX_RETAINED_STAGING_DIRS: usize = 8;

/// Outcome of processing a picker response or transfer chunk.
#[derive(Debug)]
pub(crate) enum PickerAction {
    /// No CEF callback yet; send these transfer messages to the client.
    Send {
        reads: Vec<NowBrowserTransferReadReqMsg>,
        closes: Vec<NowBrowserTransferCloseMsg>,
    },
    /// The picker finished (with staged paths on success, or `None` on cancel/failure).
    Finish {
        cef_id: u64,
        paths: Option<Vec<PathBuf>>,
        closes: Vec<NowBrowserTransferCloseMsg>,
    },
    /// A `FILE_SAVE` picker finished: CEF should write to `staged_path` inside `root_dir` (owned by
    /// `DvcWriteTransferManager`), which will be written and committed to `stream_id`.
    SaveTarget {
        cef_id: u64,
        stream_id: u32,
        root_dir: PathBuf,
        staged_path: PathBuf,
        name: String,
    },
}

struct PendingFile {
    stream_id: u32,
    staged_path: PathBuf,
    expected_size: u64,
    written: u64,
    file: Option<File>,
}

struct StagingTransfer {
    root_dir: PathBuf,
    folder_mode: bool,
    folder_root: Option<PathBuf>,
    files: Vec<PendingFile>,
    current: usize,
    in_flight_request: Option<u32>,
    total_written: u64,
}

struct ActivePicker {
    picker_id: u32,
    cef_id: u64,
    tab: i32,
    kind: NowBrowserPickerKind,
    overflow_files: Vec<NowBrowserPickedFile>,
    /// Deduplicated, bounded set of stream IDs seen in `PickerFiles` so rejection closes them without duplicates or
    /// unbounded memory growth.
    seen_stream_ids: BTreeSet<u32>,
    overflow_truncated: bool,
    staging: Option<StagingTransfer>,
}

/// Manages one active DVC file picker + chunked read-pull transfer at a time, plus staged temp-file cleanup.
pub(crate) struct DvcPickerManager {
    base_dir: PathBuf,
    active: Option<ActivePicker>,
    next_picker_id: u32,
    next_read_req_id: u32,
    session_bytes: u64,
    retained_dirs: Vec<PathBuf>,
}

impl Default for DvcPickerManager {
    fn default() -> Self {
        Self::new(std::env::temp_dir().join("devolutions-browser-dvc-picker"))
    }
}

impl Drop for DvcPickerManager {
    fn drop(&mut self) {
        if let Some(active) = self.active.take()
            && let Some(staging) = active.staging
        {
            let _ = fs::remove_dir_all(&staging.root_dir);
        }
        for dir in self.retained_dirs.drain(..) {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

impl DvcPickerManager {
    pub(crate) fn new(base_dir: PathBuf) -> Self {
        Self {
            base_dir,
            active: None,
            next_picker_id: 0,
            next_read_req_id: 0,
            session_bytes: 0,
            retained_dirs: Vec::new(),
        }
    }

    pub(crate) fn is_busy(&self) -> bool {
        self.active.is_some()
    }

    /// Whether the active picker (if any) is a folder picker.
    pub(crate) fn active_is_folder(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|a| a.kind == NowBrowserPickerKind::FOLDER_OPEN)
    }

    /// Whether the active picker (if any) is a file-save picker.
    pub(crate) fn active_is_save(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|a| a.kind == NowBrowserPickerKind::FILE_SAVE)
    }

    /// Cancels any active picker and resets the per-session byte counter on client disconnect/reset.
    pub(crate) fn reset_session(&mut self) -> Option<(u64, Vec<NowBrowserTransferCloseMsg>)> {
        self.session_bytes = 0;
        self.cancel_all()
    }

    fn alloc_picker_id(&mut self) -> u32 {
        self.next_picker_id = self.next_picker_id.wrapping_add(1) % CLIENT_ALLOCATED_ID;
        if self.next_picker_id == 0 {
            self.next_picker_id = 1;
        }
        self.next_picker_id
    }

    fn alloc_read_req_id(&mut self) -> u32 {
        self.next_read_req_id = self.next_read_req_id.wrapping_add(1) % CLIENT_ALLOCATED_ID;
        if self.next_read_req_id == 0 {
            self.next_read_req_id = 1;
        }
        self.next_read_req_id
    }

    /// Starts a DVC file picker request for `request`, returning the wire message to send to the client.
    pub(crate) fn start(
        &mut self,
        request: &files::Request,
        document_id: u32,
        origin: NowBrowserOrigin,
    ) -> Option<NowBrowserPickerReqMsg> {
        if self.active.is_some() {
            return None;
        }
        let mut flags = NowBrowserFileRequestFlags::DELIVER_STREAM | NowBrowserFileRequestFlags::ACCEPT_ALL;
        let accept = build_file_filters(&request.accept);
        let file_req = NowBrowserFileRequest {
            flags: match request.mode {
                Mode::OpenMultiple => flags | NowBrowserFileRequestFlags::MULTIPLE,
                Mode::Open | Mode::Folder => {
                    if request.accept.iter().any(|ext| ext != "*") {
                        flags |= NowBrowserFileRequestFlags::ACCEPT_ALL;
                    }
                    flags
                }
                Mode::Save => flags | NowBrowserFileRequestFlags::WRITE,
            },
            start_in: NowBrowserStartIn::DEFAULT,
            accept,
            suggested_name: request.name.clone(),
            title: request.title.clone(),
        };
        let payload = match request.mode {
            Mode::Open | Mode::OpenMultiple => NowBrowserPickerReqPayload::FileOpen(file_req),
            Mode::Folder => NowBrowserPickerReqPayload::FolderOpen(file_req),
            Mode::Save => NowBrowserPickerReqPayload::FileSave(file_req),
        };
        let kind = payload.kind();
        let picker_id = self.alloc_picker_id();
        let tab_u32 = u32::try_from(request.tab).unwrap_or(0);
        self.active = Some(ActivePicker {
            picker_id,
            cef_id: request.id,
            tab: request.tab,
            kind,
            overflow_files: Vec::new(),
            seen_stream_ids: BTreeSet::new(),
            overflow_truncated: false,
            staging: None,
        });
        Some(NowBrowserPickerReqMsg::new(
            picker_id,
            NowBrowserContext {
                tab_id: tab_u32,
                document_id,
            },
            NowBrowserRect::default(),
            origin,
            payload,
        ))
    }

    /// Accumulates overflow file entries sent before [`NowBrowserPickerRspMsg`].
    pub(crate) fn on_picker_files(&mut self, msg: NowBrowserPickerFilesMsg, limits: &Limits) {
        let Some(active) = self.active.as_mut().filter(|a| a.picker_id == msg.picker_id) else {
            return;
        };
        let max_tracked_streams = limits.files.saturating_mul(4).max(256);
        for file in msg.files {
            if file.delivery == NowBrowserFileDelivery::STREAM
                && file.stream_id != 0
                && active.seen_stream_ids.len() < max_tracked_streams
            {
                active.seen_stream_ids.insert(file.stream_id);
            }
            if active.overflow_files.len() < limits.files {
                active.overflow_files.push(file);
            } else {
                active.overflow_truncated = true;
            }
        }
    }

    /// Handles the client's [`NowBrowserPickerRspMsg`] and initiates chunked Transfer reads if files were picked.
    pub(crate) fn on_picker_rsp(&mut self, rsp: NowBrowserPickerRspMsg, limits: &Limits) -> Option<PickerAction> {
        let active = self.active.as_mut().filter(|a| a.picker_id == rsp.picker_id())?;
        if rsp.to_result().is_err() || rsp.decision() != NowBrowserDecision::Allow {
            let active = self.active.take().expect("checked");
            return Some(PickerAction::Finish {
                cef_id: active.cef_id,
                paths: None,
                closes: close_all(&active.seen_stream_ids, false),
            });
        }
        let mut picked = core::mem::take(&mut active.overflow_files);
        let mut all_stream_ids = core::mem::take(&mut active.seen_stream_ids);
        let overflow_truncated = active.overflow_truncated;
        let max_tracked_streams = limits.files.saturating_mul(4).max(256);
        match rsp.answer(active.kind) {
            Ok(NowBrowserPickerAnswer::Files(more)) => {
                for f in &more {
                    if f.delivery == NowBrowserFileDelivery::STREAM
                        && f.stream_id != 0
                        && all_stream_ids.len() < max_tracked_streams
                    {
                        all_stream_ids.insert(f.stream_id);
                    }
                }
                picked.extend(more);
            }
            _ => {
                let active = self.active.take().expect("checked");
                return Some(PickerAction::Finish {
                    cef_id: active.cef_id,
                    paths: None,
                    closes: close_all(&all_stream_ids, false),
                });
            }
        }
        if active.kind == NowBrowserPickerKind::FILE_SAVE {
            let active = self.active.take().expect("checked");
            if picked.len() != 1 || overflow_truncated {
                return Some(PickerAction::Finish {
                    cef_id: active.cef_id,
                    paths: None,
                    closes: close_all(&all_stream_ids, false),
                });
            }
            let entry = picked.into_iter().next().expect("checked");
            if entry.delivery != NowBrowserFileDelivery::STREAM
                || entry.stream_id == 0
                || !entry.flags.contains(NowBrowserPickedFileFlags::WRITABLE)
                || !NowBrowserPickedFile::is_valid_name(&entry.name)
            {
                return Some(PickerAction::Finish {
                    cef_id: active.cef_id,
                    paths: None,
                    closes: close_all(&all_stream_ids, false),
                });
            }
            let root_dir = unique_staging_dir(&self.base_dir);
            if create_private_dir(&root_dir).is_err() {
                return Some(PickerAction::Finish {
                    cef_id: active.cef_id,
                    paths: None,
                    closes: close_all(&all_stream_ids, false),
                });
            }
            let staged_path = root_dir.join(upload::staging_name(&entry.name));
            // Hand ownership of `root_dir` directly to `DvcWriteTransferManager` so later Open File pickers cannot
            // evict it from `self.retained_dirs` while it is still being watched for File System Access writes.
            return Some(PickerAction::SaveTarget {
                cef_id: active.cef_id,
                stream_id: entry.stream_id,
                root_dir,
                staged_path,
                name: entry.name,
            });
        }
        if picked.is_empty() || overflow_truncated || picked.len() > limits.files {
            let active = self.active.take().expect("checked");
            return Some(PickerAction::Finish {
                cef_id: active.cef_id,
                paths: None,
                closes: close_all(&all_stream_ids, false),
            });
        }
        let folder_mode = active.kind == NowBrowserPickerKind::FOLDER_OPEN;
        let root_dir = unique_staging_dir(&self.base_dir);
        if create_private_dir(&root_dir).is_err() {
            let active = self.active.take().expect("checked");
            return Some(PickerAction::Finish {
                cef_id: active.cef_id,
                paths: None,
                closes: close_all(&all_stream_ids, false),
            });
        }

        let mut pending_files = Vec::with_capacity(picked.len());
        let mut folder_root = None;
        let mut planned_total = 0u64;
        for (index, entry) in picked.into_iter().enumerate() {
            if entry.delivery != NowBrowserFileDelivery::STREAM
                || entry.stream_id == 0
                || entry.size > limits.file_bytes
                || !NowBrowserPickedFile::is_valid_name(&entry.name)
                || !NowBrowserPickedFile::is_valid_relative_path(&entry.relative_path)
            {
                let _ = fs::remove_dir_all(&root_dir);
                let active = self.active.take().expect("checked");
                return Some(PickerAction::Finish {
                    cef_id: active.cef_id,
                    paths: None,
                    closes: close_all(&all_stream_ids, false),
                });
            }
            planned_total = planned_total.saturating_add(entry.size);
            if self.session_bytes.saturating_add(planned_total) > limits.session_bytes {
                let _ = fs::remove_dir_all(&root_dir);
                let active = self.active.take().expect("checked");
                return Some(PickerAction::Finish {
                    cef_id: active.cef_id,
                    paths: None,
                    closes: close_all(&all_stream_ids, false),
                });
            }
            let staged_path = if folder_mode && !entry.relative_path.is_empty() {
                let mut rel = PathBuf::new();
                for (seg_idx, seg) in entry.relative_path.split('/').enumerate() {
                    let clean = upload::staging_name(seg);
                    if seg_idx == 0 && folder_root.is_none() {
                        folder_root = Some(root_dir.join(&clean));
                    }
                    rel.push(clean);
                }
                let candidate = root_dir.join(rel);
                if pending_files.iter().any(|f: &PendingFile| f.staged_path == candidate) {
                    let _ = fs::remove_dir_all(&root_dir);
                    let active = self.active.take().expect("checked");
                    return Some(PickerAction::Finish {
                        cef_id: active.cef_id,
                        paths: None,
                        closes: close_all(&all_stream_ids, false),
                    });
                }
                candidate
            } else {
                // Separate duplicate file names under a dedicated `dups/{index}` subtree so a picked file named
                // `file-1` cannot collide with the disambiguation directory.
                let clean = upload::staging_name(&entry.name);
                let candidate = root_dir.join("files").join(&clean);
                if pending_files.iter().any(|f: &PendingFile| f.staged_path == candidate) {
                    root_dir.join("dups").join(index.to_string()).join(clean)
                } else {
                    candidate
                }
            };
            if let Some(parent) = staged_path.parent()
                && fs::create_dir_all(parent).is_err()
            {
                let _ = fs::remove_dir_all(&root_dir);
                let active = self.active.take().expect("checked");
                return Some(PickerAction::Finish {
                    cef_id: active.cef_id,
                    paths: None,
                    closes: close_all(&all_stream_ids, false),
                });
            }
            pending_files.push(PendingFile {
                stream_id: entry.stream_id,
                staged_path,
                expected_size: entry.size,
                written: 0,
                file: None,
            });
        }

        let staging = StagingTransfer {
            root_dir,
            folder_mode,
            folder_root,
            files: pending_files,
            current: 0,
            in_flight_request: None,
            total_written: 0,
        };
        active.staging = Some(staging);
        Some(self.advance_transfer())
    }

    /// Handles a chunk response for the in-flight Transfer read request.
    pub(crate) fn on_transfer_read_rsp(
        &mut self,
        rsp: NowBrowserTransferReadRspMsg,
        limits: &Limits,
    ) -> Option<PickerAction> {
        let active = self.active.as_mut()?;
        let staging = active.staging.as_mut()?;
        if staging.in_flight_request != Some(rsp.request_id()) {
            return None;
        }
        staging.in_flight_request = None;

        if rsp.to_result().is_err() {
            return Some(self.fail_active_transfer());
        }
        let chunk = rsp.data();
        let eof = rsp.is_eof() || chunk.is_empty();
        let current_file = staging.files.get_mut(staging.current)?;
        if !chunk.is_empty() {
            let next_file_written = current_file.written.saturating_add(chunk.len() as u64);
            let next_session = self
                .session_bytes
                .saturating_add(staging.total_written)
                .saturating_add(chunk.len() as u64);
            if next_file_written > limits.file_bytes || next_session > limits.session_bytes {
                return Some(self.fail_active_transfer());
            }
            if current_file.file.is_none() {
                match File::create(&current_file.staged_path) {
                    Ok(f) => current_file.file = Some(f),
                    Err(_) => return Some(self.fail_active_transfer()),
                }
            }
            if let Some(f) = current_file.file.as_mut()
                && f.write_all(chunk).is_err()
            {
                return Some(self.fail_active_transfer());
            }
            current_file.written = next_file_written;
            staging.total_written = staging.total_written.saturating_add(chunk.len() as u64);
        } else if current_file.file.is_none() {
            // Zero-byte file: still create the empty staged file on disk.
            match File::create(&current_file.staged_path) {
                Ok(f) => current_file.file = Some(f),
                Err(_) => return Some(self.fail_active_transfer()),
            }
        }

        let reached_end = eof || (current_file.expected_size > 0 && current_file.written >= current_file.expected_size);
        if reached_end {
            current_file.file = None;
            let closed_stream = current_file.stream_id;
            staging.current += 1;
            let mut step = self.advance_transfer();
            match &mut step {
                PickerAction::Send { closes, .. } | PickerAction::Finish { closes, .. } => {
                    closes.insert(0, NowBrowserTransferCloseMsg::new(closed_stream, true));
                }
                PickerAction::SaveTarget { .. } => {}
            }
            Some(step)
        } else {
            Some(self.advance_transfer())
        }
    }

    fn advance_transfer(&mut self) -> PickerAction {
        let Some(active) = self.active.as_mut() else {
            return PickerAction::Send {
                reads: Vec::new(),
                closes: Vec::new(),
            };
        };
        let Some(staging) = active.staging.as_mut() else {
            return PickerAction::Send {
                reads: Vec::new(),
                closes: Vec::new(),
            };
        };
        if staging.current >= staging.files.len() {
            let active = self.active.take().expect("checked");
            let staging = active.staging.expect("checked");
            self.session_bytes = self.session_bytes.saturating_add(staging.total_written);
            let paths = if staging.folder_mode {
                staging
                    .folder_root
                    .map(|p| vec![p])
                    .unwrap_or_else(|| staging.files.into_iter().map(|f| f.staged_path).collect())
            } else {
                staging.files.into_iter().map(|f| f.staged_path).collect()
            };
            self.retain_dir(staging.root_dir);
            return PickerAction::Finish {
                cef_id: active.cef_id,
                paths: Some(paths),
                closes: Vec::new(),
            };
        }
        let stream_id = staging.files[staging.current].stream_id;
        let offset = staging.files[staging.current].written;
        let req_id = self.alloc_read_req_id();
        if let Some(staging) = self.active.as_mut().and_then(|a| a.staging.as_mut()) {
            staging.in_flight_request = Some(req_id);
        }
        PickerAction::Send {
            reads: vec![NowBrowserTransferReadReqMsg::new(
                req_id,
                stream_id,
                offset,
                MAX_TRANSFER_CHUNK_SIZE,
            )],
            closes: Vec::new(),
        }
    }

    fn fail_active_transfer(&mut self) -> PickerAction {
        let active = self.active.take().expect("active picker present");
        let closes = if let Some(staging) = active.staging {
            let remaining: Vec<u32> = staging.files[staging.current..].iter().map(|f| f.stream_id).collect();
            let _ = fs::remove_dir_all(&staging.root_dir);
            close_all(&remaining, false)
        } else {
            Vec::new()
        };
        PickerAction::Finish {
            cef_id: active.cef_id,
            paths: None,
            closes,
        }
    }

    /// Cancels an active picker if it belongs to `tab`, returning `(picker_id, cef_id, close_messages)`.
    pub(crate) fn cancel_tab(&mut self, tab: i32) -> Option<(u32, u64, Vec<NowBrowserTransferCloseMsg>)> {
        if self.active.as_ref().is_none_or(|a| a.tab != tab) {
            return None;
        }
        let active = self.active.take()?;
        let mut closes = cleanup_staging(active.staging);
        if closes.is_empty() && !active.seen_stream_ids.is_empty() {
            closes = close_all(&active.seen_stream_ids, false);
        }
        Some((active.picker_id, active.cef_id, closes))
    }

    /// Cancels any active picker (e.g. when the NOW-BROWSER channel closes), returning `(cef_id, close_messages)`.
    pub(crate) fn cancel_all(&mut self) -> Option<(u64, Vec<NowBrowserTransferCloseMsg>)> {
        let active = self.active.take()?;
        let mut closes = cleanup_staging(active.staging);
        if closes.is_empty() && !active.seen_stream_ids.is_empty() {
            closes = close_all(&active.seen_stream_ids, false);
        }
        Some((active.cef_id, closes))
    }

    fn retain_dir(&mut self, dir: PathBuf) {
        self.retained_dirs.push(dir);
        while self.retained_dirs.len() > MAX_RETAINED_STAGING_DIRS {
            let oldest = self.retained_dirs.remove(0);
            let _ = fs::remove_dir_all(oldest);
        }
    }
}

fn cleanup_staging(staging: Option<StagingTransfer>) -> Vec<NowBrowserTransferCloseMsg> {
    let Some(staging) = staging else {
        return Vec::new();
    };
    let remaining: Vec<u32> = staging.files[staging.current..].iter().map(|f| f.stream_id).collect();
    let _ = fs::remove_dir_all(&staging.root_dir);
    close_all(&remaining, false)
}

fn close_all<'a>(stream_ids: impl IntoIterator<Item = &'a u32>, commit: bool) -> Vec<NowBrowserTransferCloseMsg> {
    stream_ids
        .into_iter()
        .map(|&id| NowBrowserTransferCloseMsg::new(id, commit))
        .collect()
}

fn unique_staging_dir(base_dir: &std::path::Path) -> PathBuf {
    let seq = STAGING_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    base_dir.join(format!("run-{pid}-{seq}"))
}

fn create_private_dir(dir: &PathBuf) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn build_file_filters(accept: &[String]) -> Vec<NowBrowserFileFilter> {
    let filtered: Vec<&str> = accept
        .iter()
        .map(String::as_str)
        .filter(|s| !s.is_empty() && *s != "*")
        .collect();
    if filtered.is_empty() {
        return Vec::new();
    }
    vec![NowBrowserFileFilter::new("Accepted files", filtered.join(","))]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dvc_picker_pulls_multi_chunk_file_and_cleans_up_on_drop() {
        let mut mgr = DvcPickerManager::default();
        let limits = Limits::default();
        let req = files::Request {
            id: 42,
            tab: 1,
            mode: Mode::Open,
            title: "Choose a report".to_owned(),
            accept: vec![".txt".to_owned(), ".md".to_owned()],
            name: String::new(),
        };
        let wire_req = mgr
            .start(&req, 3, NowBrowserOrigin::new("https://app.test", "app.test"))
            .expect("picker started");
        assert!(mgr.is_busy());

        let picked = NowBrowserPickedFile::via_stream(0x8000_0001, "report.txt", 10, 0);
        let rsp = NowBrowserPickerRspMsg::new(
            wire_req.picker_id,
            NowBrowserDecision::Allow,
            &NowBrowserPickerAnswer::Files(vec![picked]),
        )
        .expect("rsp");
        let PickerAction::Send { reads, closes } = mgr.on_picker_rsp(rsp, &limits).expect("send") else {
            panic!("expected read request");
        };
        assert!(closes.is_empty());
        assert_eq!(reads.len(), 1);
        assert_eq!(reads[0].offset, 0);

        let chunk1 = NowBrowserTransferReadRspMsg::new(reads[0].request_id, b"hello".to_vec(), false);
        let PickerAction::Send { reads: reads2, .. } = mgr.on_transfer_read_rsp(chunk1, &limits).expect("chunk1")
        else {
            panic!("expected second read");
        };
        assert_eq!(reads2[0].offset, 5);

        let chunk2 = NowBrowserTransferReadRspMsg::new(reads2[0].request_id, b"world".to_vec(), true);
        let PickerAction::Finish { cef_id, paths, closes } = mgr.on_transfer_read_rsp(chunk2, &limits).expect("chunk2")
        else {
            panic!("expected finish");
        };
        assert_eq!(cef_id, 42);
        assert_eq!(closes.len(), 1);
        assert!(closes[0].commit());
        let paths = paths.expect("staged paths");
        assert_eq!(paths.len(), 1);
        assert_eq!(fs::read(&paths[0]).expect("read staged"), b"helloworld");
        assert_eq!(paths[0].file_name().and_then(|n| n.to_str()), Some("report.txt"));

        let staged_dir = paths[0]
            .parent()
            .and_then(|p| p.parent())
            .expect("staging root")
            .to_path_buf();
        drop(mgr);
        assert!(!staged_dir.exists(), "staging directory cleaned up on drop");
    }

    #[test]
    fn dvc_picker_rejects_oversized_file_and_closes_streams() {
        let mut mgr = DvcPickerManager::default();
        let limits = Limits {
            file_bytes: 16,
            session_bytes: 32,
            files: 4,
        };
        let req = files::Request {
            id: 7,
            tab: 1,
            mode: Mode::Open,
            title: String::new(),
            accept: Vec::new(),
            name: String::new(),
        };
        let wire_req = mgr
            .start(&req, 1, NowBrowserOrigin::new("https://app.test", "app.test"))
            .expect("started");
        let picked = NowBrowserPickedFile::via_stream(0x8000_0009, "huge.bin", 1024, 0);
        let rsp = NowBrowserPickerRspMsg::new(
            wire_req.picker_id,
            NowBrowserDecision::Allow,
            &NowBrowserPickerAnswer::Files(vec![picked]),
        )
        .expect("rsp");
        let PickerAction::Finish { cef_id, paths, closes } = mgr.on_picker_rsp(rsp, &limits).expect("finish") else {
            panic!("expected rejection");
        };
        assert_eq!(cef_id, 7);
        assert!(paths.is_none());
        assert_eq!(closes.len(), 1);
        assert_eq!(closes[0].stream_id(), 0x8000_0009);
        assert!(!closes[0].commit());
    }

    #[test]
    fn dvc_picker_closes_all_overflow_streams_when_folder_exceeds_file_limit() {
        let mut mgr = DvcPickerManager::default();
        let limits = Limits {
            file_bytes: 1024,
            session_bytes: 4096,
            files: 2,
        };
        let req = files::Request {
            id: 11,
            tab: 1,
            mode: Mode::Folder,
            title: String::new(),
            accept: Vec::new(),
            name: String::new(),
        };
        let wire_req = mgr
            .start(&req, 1, NowBrowserOrigin::new("https://app.test", "app.test"))
            .expect("started");
        mgr.on_picker_files(
            NowBrowserPickerFilesMsg::new(
                wire_req.picker_id,
                vec![
                    NowBrowserPickedFile::via_stream(0x8000_0001, "a.txt", 4, 0),
                    NowBrowserPickedFile::via_stream(0x8000_0002, "b.txt", 4, 0),
                    NowBrowserPickedFile::via_stream(0x8000_0003, "c.txt", 4, 0),
                ],
            ),
            &limits,
        );
        let rsp = NowBrowserPickerRspMsg::new(
            wire_req.picker_id,
            NowBrowserDecision::Allow,
            &NowBrowserPickerAnswer::Files(vec![NowBrowserPickedFile::via_stream(0x8000_0004, "d.txt", 4, 0)]),
        )
        .expect("rsp");
        let PickerAction::Finish { cef_id, paths, closes } = mgr.on_picker_rsp(rsp, &limits).expect("finish") else {
            panic!("expected rejection");
        };
        assert_eq!(cef_id, 11);
        assert!(paths.is_none());
        let closed_ids: Vec<u32> = closes.iter().map(NowBrowserTransferCloseMsg::stream_id).collect();
        assert_eq!(closed_ids, [0x8000_0001, 0x8000_0002, 0x8000_0003, 0x8000_0004]);
    }
}
