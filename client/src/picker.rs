//! Client-side DVC File Picker (`0x24`) and Transfer stream host (`0x25`).
//!
//! Translates `NOW_BROWSER_PICKER_REQ_MSG` (`FILE_OPEN` / `FOLDER_OPEN` / `FILE_SAVE`) into native OS dialogs via
//! `rustolonia`'s `StorageProvider`, opens picked local files under client-allocated stream IDs
//! (`>= CLIENT_ALLOCATED_ID`), serves positioned 64 KiB `NOW_BROWSER_TRANSFER_READ_REQ_MSG` and
//! `NOW_BROWSER_TRANSFER_WRITE_REQ_MSG`/`COMMIT_REQ_MSG` requests, and receives server-pushed downloads over
//! `NOW_BROWSER_TRANSFER_PUSH_MSG` with flow-control `NOW_BROWSER_TRANSFER_CREDIT_MSG`.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::UNIX_EPOCH;

use now_browser_pdu::now_proto_pdu::NowProtoError;
use now_browser_pdu::{
    CLIENT_ALLOCATED_ID, MAX_TRANSFER_CHUNK_SIZE, NowBrowserDecision, NowBrowserFileRequest,
    NowBrowserFileRequestFlags, NowBrowserPickedFile, NowBrowserPickedFileFlags, NowBrowserPickerAnswer,
    NowBrowserPickerFilesMsg, NowBrowserPickerRspMsg, NowBrowserStartIn, NowBrowserTransferAccess,
    NowBrowserTransferCloseMsg, NowBrowserTransferCommitReqMsg, NowBrowserTransferCommitRspMsg,
    NowBrowserTransferCreditMsg, NowBrowserTransferOpenMsg, NowBrowserTransferPurpose, NowBrowserTransferPushMsg,
    NowBrowserTransferReadReqMsg, NowBrowserTransferReadRspMsg, NowBrowserTransferWriteReqMsg,
    NowBrowserTransferWriteRspMsg,
};
use rustolonia::storage::{
    FileTypeFilter, FolderPickerOptions, OpenFilePickerOptions, SaveFilePickerOptions, WellKnownFolder,
};

/// Maximum files collected from a single folder picker selection.
const MAX_FOLDER_FILES: usize = 1000;
/// Maximum file entries carried per `NOW_BROWSER_PICKER_FILES_MSG` batch.
const FILES_BATCH_SIZE: usize = 64;
/// Initial flow-control credit granted for a server-pushed download stream (256 KiB).
pub const INITIAL_PUSH_CREDIT: u32 = 256 * 1024;
/// Low-water mark at which the client tops up flow-control credit (128 KiB).
const PUSH_CREDIT_REFILL_THRESHOLD: u32 = 128 * 1024;
/// Maximum concurrent server-pushed download streams accepted by the client.
const MAX_CONCURRENT_PUSH_STREAMS: usize = 8;

static SWAP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Converts a `NOW_BROWSER_FILE_REQUEST` into [`OpenFilePickerOptions`] for `rustolonia`.
pub fn open_file_options(req: &NowBrowserFileRequest) -> OpenFilePickerOptions {
    let mut opts =
        OpenFilePickerOptions::new().allow_multiple(req.flags.contains(NowBrowserFileRequestFlags::MULTIPLE));
    if !req.title.is_empty() {
        opts = opts.title(&req.title);
    }
    if !req.suggested_name.is_empty() {
        opts = opts.suggested_file_name(&req.suggested_name);
    }
    if let Some(folder) = well_known_folder(req.start_in) {
        opts = opts.start_in(folder);
    }
    for filter in &req.accept {
        let mut ft = FileTypeFilter::new(if filter.description.is_empty() {
            "Files"
        } else {
            &filter.description
        });
        for token in filter.accept.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            if token.contains('/') {
                ft = ft.with_mime_type(token);
            } else if token.starts_with('.') {
                ft = ft.with_extension(token);
            } else if token.starts_with("*.") {
                ft = ft.with_pattern(token);
            }
        }
        if !ft.patterns.is_empty() || !ft.mime_types.is_empty() {
            opts = opts.file_type(ft);
        }
    }
    opts
}

/// Converts a `NOW_BROWSER_FILE_REQUEST` into [`FolderPickerOptions`] for `rustolonia`.
pub fn open_folder_options(req: &NowBrowserFileRequest) -> FolderPickerOptions {
    let mut opts = FolderPickerOptions::new();
    if !req.title.is_empty() {
        opts = opts.title(&req.title);
    }
    if let Some(folder) = well_known_folder(req.start_in) {
        opts = opts.start_in(folder);
    }
    opts
}

/// Converts a `NOW_BROWSER_FILE_REQUEST` into [`SaveFilePickerOptions`] for `rustolonia`.
pub fn save_file_options(req: &NowBrowserFileRequest) -> SaveFilePickerOptions {
    let mut opts = SaveFilePickerOptions::new().show_overwrite_prompt(true);
    if !req.title.is_empty() {
        opts = opts.title(&req.title);
    }
    if !req.suggested_name.is_empty() {
        opts = opts.suggested_file_name(&req.suggested_name);
    }
    if let Some(folder) = well_known_folder(req.start_in) {
        opts = opts.start_in(folder);
    }
    for filter in &req.accept {
        let mut ft = FileTypeFilter::new(if filter.description.is_empty() {
            "Files"
        } else {
            &filter.description
        });
        for token in filter.accept.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            if token.contains('/') {
                ft = ft.with_mime_type(token);
            } else if token.starts_with('.') {
                ft = ft.with_extension(token);
            } else if token.starts_with("*.") {
                ft = ft.with_pattern(token);
            }
        }
        if !ft.patterns.is_empty() || !ft.mime_types.is_empty() {
            opts = opts.file_type(ft);
        }
    }
    opts
}

fn well_known_folder(start_in: NowBrowserStartIn) -> Option<WellKnownFolder> {
    match start_in {
        NowBrowserStartIn::DOCUMENTS => Some(WellKnownFolder::Documents),
        NowBrowserStartIn::DOWNLOADS => Some(WellKnownFolder::Downloads),
        NowBrowserStartIn::DESKTOP => Some(WellKnownFolder::Desktop),
        NowBrowserStartIn::PICTURES => Some(WellKnownFolder::Pictures),
        NowBrowserStartIn::MUSIC => Some(WellKnownFolder::Music),
        NowBrowserStartIn::VIDEOS => Some(WellKnownFolder::Videos),
        _ => None,
    }
}

/// A writable client save target backed by a sibling swap file that atomically replaces `target_path` on commit.
struct WritableStream {
    target_path: PathBuf,
    swap_path: PathBuf,
    file: Option<File>,
    committed: bool,
}

impl WritableStream {
    fn new(target_path: PathBuf) -> Self {
        let seq = SWAP_SEQ.fetch_add(1, Ordering::Relaxed);
        let file_name = target_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("save");
        let swap_path = target_path.with_file_name(format!(".{file_name}.{seq}.nowtmp"));
        Self {
            target_path,
            swap_path,
            file: None,
            committed: false,
        }
    }

    fn ensure_open(&mut self) -> std::io::Result<&mut File> {
        if self.file.is_none() {
            let file = OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(false)
                .open(&self.swap_path)?;
            self.file = Some(file);
        }
        Ok(self.file.as_mut().expect("opened"))
    }

    fn commit(&mut self) -> std::io::Result<()> {
        if let Some(file) = self.file.as_mut() {
            file.flush()?;
            file.sync_data()?;
        } else {
            // Zero-byte save: create an empty swap file before moving into place.
            File::create(&self.swap_path)?;
        }
        // Release the handle before renaming (required on Windows).
        self.file = None;
        replace_file_atomic(&self.swap_path, &self.target_path)?;
        self.committed = true;
        Ok(())
    }

    fn discard(&mut self) {
        self.file = None;
        if !self.committed {
            let _ = fs::remove_file(&self.swap_path);
        }
    }
}

impl Drop for WritableStream {
    fn drop(&mut self) {
        self.discard();
    }
}

/// Holds client-owned picked local files backing active `NOW_BROWSER_TRANSFER_*` read and write streams.
///
/// Paths are stored lazily and only the currently active read stream holds an open OS `File` handle, avoiding
/// file-descriptor exhaustion when a folder selection contains hundreds of files.
pub struct PickerTransferHost {
    next_stream_seq: u32,
    streams: BTreeMap<u32, PathBuf>,
    active_file: Option<(u32, File)>,
    write_streams: BTreeMap<u32, WritableStream>,
}

impl Default for PickerTransferHost {
    fn default() -> Self {
        Self {
            next_stream_seq: 1,
            streams: BTreeMap::new(),
            active_file: None,
            write_streams: BTreeMap::new(),
        }
    }
}

impl PickerTransferHost {
    fn alloc_stream_id(&mut self) -> u32 {
        let seq = self.next_stream_seq;
        self.next_stream_seq = self.next_stream_seq.wrapping_add(1) & !CLIENT_ALLOCATED_ID;
        if self.next_stream_seq == 0 {
            self.next_stream_seq = 1;
        }
        CLIENT_ALLOCATED_ID | seq
    }

    /// Inspects every picked local file (or recursively walks a picked folder), registers lazy read streams, and
    /// returns the `TransferOpen`, optional `PickerFiles` overflow batches (each capped to `max_message_size`), and
    /// final `PickerRsp` messages to send to the server.
    pub fn register_picked_paths(
        &mut self,
        picker_id: u32,
        paths: &[PathBuf],
        folder_mode: bool,
        max_message_size: u32,
    ) -> (
        Vec<NowBrowserTransferOpenMsg>,
        Vec<NowBrowserPickerFilesMsg>,
        NowBrowserPickerRspMsg,
    ) {
        let mut collected: Vec<(PathBuf, String)> = Vec::new();
        if folder_mode {
            for root in paths {
                if let Some(root_name) = root.file_name().and_then(|n| n.to_str()) {
                    walk_folder(root, root_name, &mut collected);
                }
            }
        } else {
            for path in paths {
                collected.push((path.clone(), String::new()));
            }
        }

        let mut opens = Vec::with_capacity(collected.len());
        let mut entries = Vec::with_capacity(collected.len());
        for (path, relative_path) in collected {
            let Ok(meta) = fs::metadata(&path) else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let size = meta.len();
            let last_modified = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .and_then(|d| u64::try_from(d.as_millis()).ok())
                .unwrap_or(0);
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file").to_owned();
            if !NowBrowserPickedFile::is_valid_name(&name)
                || !NowBrowserPickedFile::is_valid_relative_path(&relative_path)
            {
                continue;
            }
            let stream_id = self.alloc_stream_id();
            self.streams.insert(stream_id, path);
            opens.push(NowBrowserTransferOpenMsg::new(
                stream_id,
                NowBrowserTransferPurpose::PICKED_FILE,
                NowBrowserTransferAccess::READ,
                size,
                &name,
                "",
            ));
            let mut entry = NowBrowserPickedFile::via_stream(stream_id, name, size, last_modified);
            entry.relative_path = relative_path;
            entries.push(entry);
        }

        if entries.is_empty() {
            let rsp =
                NowBrowserPickerRspMsg::new(picker_id, NowBrowserDecision::Dismiss, &NowBrowserPickerAnswer::Empty)
                    .expect("empty picker rsp encodes");
            return (Vec::new(), Vec::new(), rsp);
        }

        // Pack entries into batches that respect both `FILES_BATCH_SIZE` and the negotiated `max_message_size`.
        let budget = usize::try_from(max_message_size.saturating_sub(4096)).unwrap_or(64 * 1024).max(1024);
        let mut all_groups: Vec<Vec<NowBrowserPickedFile>> = Vec::new();
        let mut current_group: Vec<NowBrowserPickedFile> = Vec::new();
        let mut current_bytes = 64usize;
        for entry in entries {
            let entry_bytes = 64usize
                .saturating_add(entry.name.len())
                .saturating_add(entry.relative_path.len())
                .saturating_add(entry.drive_path.len());
            if !current_group.is_empty()
                && (current_group.len() >= FILES_BATCH_SIZE || current_bytes.saturating_add(entry_bytes) > budget)
            {
                all_groups.push(core::mem::take(&mut current_group));
                current_bytes = 64;
            }
            current_bytes = current_bytes.saturating_add(entry_bytes);
            current_group.push(entry);
        }
        if !current_group.is_empty() {
            all_groups.push(current_group);
        }
        let final_entries = all_groups.pop().unwrap_or_default();
        let batches: Vec<NowBrowserPickerFilesMsg> = all_groups
            .into_iter()
            .map(|chunk| NowBrowserPickerFilesMsg::new(picker_id, chunk))
            .collect();
        let rsp = NowBrowserPickerRspMsg::new(
            picker_id,
            NowBrowserDecision::Allow,
            &NowBrowserPickerAnswer::Files(final_entries),
        )
        .expect("picker rsp encodes");
        (opens, batches, rsp)
    }

    /// Serves a positioned read request from a registered picked-file stream, opening its handle lazily.
    pub fn handle_read_req(&mut self, req: &NowBrowserTransferReadReqMsg) -> NowBrowserTransferReadRspMsg {
        let Some(path) = self.streams.get(&req.stream_id) else {
            return NowBrowserTransferReadRspMsg::from_error(req.request_id, NowProtoError::NotFound);
        };
        if self.active_file.as_ref().is_none_or(|(id, _)| *id != req.stream_id) {
            self.active_file = None;
            let Ok(file) = File::open(path) else {
                return NowBrowserTransferReadRspMsg::from_error(req.request_id, NowProtoError::NotFound);
            };
            self.active_file = Some((req.stream_id, file));
        }
        let Some((_, file)) = self.active_file.as_mut() else {
            return NowBrowserTransferReadRspMsg::from_error(req.request_id, NowProtoError::Aborted);
        };
        let to_read = usize::try_from(req.length.min(MAX_TRANSFER_CHUNK_SIZE)).unwrap_or(0);
        if file.seek(SeekFrom::Start(req.offset)).is_err() {
            return NowBrowserTransferReadRspMsg::from_error(req.request_id, NowProtoError::Aborted);
        }
        let mut buf = vec![0u8; to_read];
        let mut read_total = 0usize;
        while read_total < to_read {
            match file.read(&mut buf[read_total..]) {
                Ok(0) => break,
                Ok(n) => read_total += n,
                Err(_) => {
                    return NowBrowserTransferReadRspMsg::from_error(req.request_id, NowProtoError::Aborted);
                }
            }
        }
        buf.truncate(read_total);
        let eof = read_total < to_read
            || file
                .metadata()
                .ok()
                .is_some_and(|meta| req.offset.saturating_add(read_total as u64) >= meta.len());
        NowBrowserTransferReadRspMsg::new(req.request_id, buf, eof)
    }

    /// Registers a single user-selected save path as a writable `SAVE_TARGET` Transfer stream.
    pub fn register_save_path(
        &mut self,
        picker_id: u32,
        path: PathBuf,
    ) -> (NowBrowserTransferOpenMsg, NowBrowserPickerRspMsg) {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| NowBrowserPickedFile::is_valid_name(n))
            .unwrap_or("saved-file")
            .to_owned();
        let stream_id = self.alloc_stream_id();
        self.write_streams.insert(stream_id, WritableStream::new(path));
        let open = NowBrowserTransferOpenMsg::new(
            stream_id,
            NowBrowserTransferPurpose::SAVE_TARGET,
            NowBrowserTransferAccess::WRITE,
            0,
            &name,
            "",
        );
        let mut entry = NowBrowserPickedFile::via_stream(stream_id, name, 0, 0);
        entry.flags = NowBrowserPickedFileFlags::WRITABLE;
        let rsp = NowBrowserPickerRspMsg::new(
            picker_id,
            NowBrowserDecision::Allow,
            &NowBrowserPickerAnswer::Files(vec![entry]),
        )
        .expect("save picker rsp encodes");
        (open, rsp)
    }

    /// Serves a positioned write request on a client-owned `SAVE_TARGET` stream.
    pub fn handle_write_req(&mut self, req: &NowBrowserTransferWriteReqMsg) -> NowBrowserTransferWriteRspMsg {
        let Some(stream) = self.write_streams.get_mut(&req.stream_id) else {
            return NowBrowserTransferWriteRspMsg::from_error(req.request_id, NowProtoError::NotFound);
        };
        if req.data.len() > MAX_TRANSFER_CHUNK_SIZE as usize {
            return NowBrowserTransferWriteRspMsg::from_error(req.request_id, NowProtoError::InvalidRequest);
        }
        let file = match stream.ensure_open() {
            Ok(f) => f,
            Err(err) => {
                let code = if err.kind() == std::io::ErrorKind::PermissionDenied {
                    NowProtoError::AccessDenied
                } else {
                    NowProtoError::Aborted
                };
                return NowBrowserTransferWriteRspMsg::from_error(req.request_id, code);
            }
        };
        if file.seek(SeekFrom::Start(req.offset)).is_err() {
            return NowBrowserTransferWriteRspMsg::from_error(req.request_id, NowProtoError::Aborted);
        }
        if !req.data.is_empty() && file.write_all(&req.data).is_err() {
            return NowBrowserTransferWriteRspMsg::from_error(req.request_id, NowProtoError::Aborted);
        }
        if req.truncate {
            let end = req.offset.saturating_add(req.data.len() as u64);
            if file.set_len(end).is_err() {
                return NowBrowserTransferWriteRspMsg::from_error(req.request_id, NowProtoError::Aborted);
            }
        }
        // Reset committed flag if the page writes a fresh revision to the same save handle.
        stream.committed = false;
        NowBrowserTransferWriteRspMsg::new(req.request_id)
    }

    /// Flushes and atomically commits a writable save stream into its target path.
    pub fn handle_commit_req(&mut self, req: &NowBrowserTransferCommitReqMsg) -> NowBrowserTransferCommitRspMsg {
        let Some(stream) = self.write_streams.get_mut(&req.stream_id) else {
            return NowBrowserTransferCommitRspMsg::from_error(req.request_id, NowProtoError::NotFound);
        };
        match stream.commit() {
            Ok(()) => NowBrowserTransferCommitRspMsg::new(req.request_id),
            Err(err) => {
                let code = if err.kind() == std::io::ErrorKind::PermissionDenied {
                    NowProtoError::AccessDenied
                } else {
                    NowProtoError::Internal
                };
                NowBrowserTransferCommitRspMsg::from_error(req.request_id, code)
            }
        }
    }

    /// Closes and drops a transfer stream registration (committing a writable stream first when `commit` is set).
    pub fn close_stream_with_commit(&mut self, stream_id: u32, commit: bool) {
        self.streams.remove(&stream_id);
        if self.active_file.as_ref().is_some_and(|(id, _)| *id == stream_id) {
            self.active_file = None;
        }
        if let Some(mut writable) = self.write_streams.remove(&stream_id) {
            if commit && !writable.committed {
                let _ = writable.commit();
            } else {
                writable.discard();
            }
        }
    }

    /// Closes and drops a transfer stream registration and its cached file handle if active.
    #[cfg(test)]
    pub fn close_stream(&mut self, stream_id: u32) {
        self.close_stream_with_commit(stream_id, false);
    }

    /// Drops all stream registrations and any open file handle (e.g. when the channel closes).
    pub fn clear(&mut self) {
        self.streams.clear();
        self.active_file = None;
        for (_, mut writable) in core::mem::take(&mut self.write_streams) {
            writable.discard();
        }
    }
}

/// Outcome of processing a server-pushed [`NowBrowserTransferPushMsg`] chunk.
#[derive(Debug)]
pub enum PushOutcome {
    /// Chunk written; optionally grant additional flow-control credit to the server.
    Continue { credit: Option<NowBrowserTransferCreditMsg> },
    /// Final chunk received and atomically moved into `final_path`.
    Completed {
        original_name: String,
        final_path: PathBuf,
        close: NowBrowserTransferCloseMsg,
    },
    /// Stream violated flow control or failed I/O and was aborted.
    Failed { close: NowBrowserTransferCloseMsg },
}

struct ActivePushDownload {
    target_dir: PathBuf,
    original_name: String,
    safe_name: String,
    part_path: PathBuf,
    file: Option<File>,
    credit_remaining: u32,
    received: u64,
}

impl Drop for ActivePushDownload {
    fn drop(&mut self) {
        self.file = None;
        let _ = fs::remove_file(&self.part_path);
    }
}

/// Receives server-pushed `DOWNLOAD` / `PRINT_DOCUMENT` streams (`NOW_BROWSER_TRANSFER_PUSH_MSG`) into the user's
/// local Downloads directory with strict flow-control credit accounting and atomic `.part` finalization.
pub struct PushDownloadHost {
    download_dir: PathBuf,
    streams: BTreeMap<u32, ActivePushDownload>,
}

impl Default for PushDownloadHost {
    fn default() -> Self {
        let dir = crate::session::download_dir()
            .or_else(dirs::download_dir)
            .unwrap_or_else(std::env::temp_dir);
        Self::new(dir)
    }
}

impl PushDownloadHost {
    pub fn new(download_dir: PathBuf) -> Self {
        Self {
            download_dir,
            streams: BTreeMap::new(),
        }
    }

    /// Accepts a server-opened `PUSH` download stream and returns the initial flow-control credit.
    pub fn handle_open(
        &mut self,
        msg: &NowBrowserTransferOpenMsg,
    ) -> Result<NowBrowserTransferCreditMsg, NowBrowserTransferCloseMsg> {
        let allowed_purpose = matches!(
            msg.purpose,
            NowBrowserTransferPurpose::DOWNLOAD | NowBrowserTransferPurpose::PRINT_DOCUMENT
        );
        if !allowed_purpose || !msg.access.contains(NowBrowserTransferAccess::PUSH) {
            return Err(NowBrowserTransferCloseMsg::from_error(
                msg.stream_id,
                NowProtoError::InvalidRequest,
            ));
        }
        if self.streams.contains_key(&msg.stream_id) || self.streams.len() >= MAX_CONCURRENT_PUSH_STREAMS {
            return Err(NowBrowserTransferCloseMsg::from_error(
                msg.stream_id,
                NowProtoError::InvalidRequest,
            ));
        }
        if fs::create_dir_all(&self.download_dir).is_err() {
            return Err(NowBrowserTransferCloseMsg::from_error(
                msg.stream_id,
                NowProtoError::AccessDenied,
            ));
        }
        let safe = sanitize_download_name(&msg.name);
        let seq = SWAP_SEQ.fetch_add(1, Ordering::Relaxed);
        let part_path = self.download_dir.join(format!(".{safe}.{seq}.nowpart"));
        let Ok(file) = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&part_path)
        else {
            return Err(NowBrowserTransferCloseMsg::from_error(
                msg.stream_id,
                NowProtoError::AccessDenied,
            ));
        };
        self.streams.insert(
            msg.stream_id,
            ActivePushDownload {
                target_dir: self.download_dir.clone(),
                original_name: msg.name.clone(),
                safe_name: safe,
                part_path,
                file: Some(file),
                credit_remaining: INITIAL_PUSH_CREDIT,
                received: 0,
            },
        );
        Ok(NowBrowserTransferCreditMsg::new(msg.stream_id, INITIAL_PUSH_CREDIT))
    }

    /// Consumes a pushed chunk, enforcing granted credit and finalizing on `msg.last`.
    pub fn handle_push(&mut self, msg: &NowBrowserTransferPushMsg) -> PushOutcome {
        let Some(stream) = self.streams.get_mut(&msg.stream_id) else {
            return PushOutcome::Failed {
                close: NowBrowserTransferCloseMsg::from_error(msg.stream_id, NowProtoError::NotFound),
            };
        };
        let chunk_len = u32::try_from(msg.data.len()).unwrap_or(u32::MAX);
        if chunk_len > stream.credit_remaining {
            self.streams.remove(&msg.stream_id);
            return PushOutcome::Failed {
                close: NowBrowserTransferCloseMsg::from_error(msg.stream_id, NowProtoError::InvalidRequest),
            };
        }
        stream.credit_remaining -= chunk_len;
        if !msg.data.is_empty() {
            let Some(file) = stream.file.as_mut() else {
                self.streams.remove(&msg.stream_id);
                return PushOutcome::Failed {
                    close: NowBrowserTransferCloseMsg::from_error(msg.stream_id, NowProtoError::Aborted),
                };
            };
            if file.write_all(&msg.data).is_err() {
                self.streams.remove(&msg.stream_id);
                return PushOutcome::Failed {
                    close: NowBrowserTransferCloseMsg::from_error(msg.stream_id, NowProtoError::Aborted),
                };
            }
            stream.received = stream.received.saturating_add(msg.data.len() as u64);
        }
        if msg.last {
            let mut stream = self.streams.remove(&msg.stream_id).expect("checked");
            if let Some(mut file) = stream.file.take()
                && (file.flush().is_err() || file.sync_data().is_err())
            {
                return PushOutcome::Failed {
                    close: NowBrowserTransferCloseMsg::from_error(msg.stream_id, NowProtoError::Aborted),
                };
            }
            match finalize_collision_free(&stream.part_path, &stream.target_dir, &stream.safe_name) {
                Ok(final_path) => PushOutcome::Completed {
                    original_name: stream.original_name.clone(),
                    final_path,
                    close: NowBrowserTransferCloseMsg::new(msg.stream_id, false),
                },
                Err(_) => PushOutcome::Failed {
                    close: NowBrowserTransferCloseMsg::from_error(msg.stream_id, NowProtoError::AccessDenied),
                },
            }
        } else {
            let credit = if stream.credit_remaining <= PUSH_CREDIT_REFILL_THRESHOLD {
                let grant = INITIAL_PUSH_CREDIT.saturating_sub(stream.credit_remaining);
                stream.credit_remaining = stream.credit_remaining.saturating_add(grant);
                (grant > 0).then_some(NowBrowserTransferCreditMsg::new(msg.stream_id, grant))
            } else {
                None
            };
            PushOutcome::Continue { credit }
        }
    }

    /// Cancels and deletes any incomplete `.nowpart` file for `stream_id`.
    pub fn close_stream(&mut self, stream_id: u32) {
        self.streams.remove(&stream_id);
    }

    /// Cancels all active pushed downloads (e.g. on channel disconnect).
    pub fn clear(&mut self) {
        self.streams.clear();
    }
}

fn replace_file_atomic(from: &Path, to: &Path) -> std::io::Result<()> {
    match fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(err) => {
            #[cfg(windows)]
            {
                if to.exists() {
                    let _ = fs::remove_file(to);
                    return fs::rename(from, to);
                }
            }
            Err(err)
        }
    }
}

fn sanitize_download_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|ch| {
            if ch.is_control()
                || matches!(
                    ch,
                    '/' | '\\'
                        | ':'
                        | '*'
                        | '?'
                        | '"'
                        | '<'
                        | '>'
                        | '|'
                        | '\u{200e}'
                        | '\u{200f}'
                        | '\u{202a}'..='\u{202e}'
                        | '\u{2066}'..='\u{2069}'
                )
            {
                '_'
            } else {
                ch
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches(['.', ' ']);
    if trimmed.is_empty() {
        "download".to_owned()
    } else {
        trimmed.chars().take(160).collect()
    }
}

fn finalize_collision_free(part_path: &Path, dir: &Path, name: &str) -> std::io::Result<PathBuf> {
    let (stem, ext) = match name.rfind('.') {
        Some(dot) if dot > 0 => (&name[..dot], &name[dot..]),
        _ => (name, ""),
    };
    for attempt in 0u32..1000 {
        let candidate = if attempt == 0 {
            dir.join(name)
        } else {
            dir.join(format!("{stem} ({attempt}){ext}"))
        };
        if !candidate.exists() {
            fs::rename(part_path, &candidate)?;
            return Ok(candidate);
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "too many filename collisions",
    ))
}

fn walk_folder(dir: &Path, rel_prefix: &str, out: &mut Vec<(PathBuf, String)>) {
    if out.len() >= MAX_FOLDER_FILES {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if out.len() >= MAX_FOLDER_FILES {
            break;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let rel = format!("{rel_prefix}/{name}");
        if file_type.is_dir() {
            walk_folder(&path, &rel, out);
        } else if file_type.is_file() {
            out.push((path, rel));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picker_transfer_host_registers_and_reads_chunks() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file_path = dir.path().join("notes.txt");
        fs::write(&file_path, b"0123456789abcdef").expect("write");

        let mut host = PickerTransferHost::default();
        let (opens, batches, rsp) = host.register_picked_paths(
            5,
            &[file_path],
            false,
            now_browser_pdu::DEFAULT_MAX_MESSAGE_SIZE,
        );
        assert!(batches.is_empty());
        assert_eq!(opens.len(), 1);
        assert!(opens[0].stream_id >= CLIENT_ALLOCATED_ID);
        assert_eq!(opens[0].size, 16);
        assert_eq!(rsp.decision(), NowBrowserDecision::Allow);

        let r1 = host.handle_read_req(&NowBrowserTransferReadReqMsg::new(1, opens[0].stream_id, 0, 10));
        assert!(r1.to_result().is_ok());
        assert_eq!(r1.data(), b"0123456789");
        assert!(!r1.is_eof());

        let r2 = host.handle_read_req(&NowBrowserTransferReadReqMsg::new(2, opens[0].stream_id, 10, 10));
        assert!(r2.to_result().is_ok());
        assert_eq!(r2.data(), b"abcdef");
        assert!(r2.is_eof());

        host.close_stream(opens[0].stream_id);
        let r3 = host.handle_read_req(&NowBrowserTransferReadReqMsg::new(3, opens[0].stream_id, 0, 10));
        assert!(r3.to_result().is_err());
    }

    #[test]
    fn picker_transfer_host_walks_folders_with_safe_relative_paths() {
        let dir = tempfile::tempdir().expect("tempdir");
        let folder = dir.path().join("bundle");
        fs::create_dir_all(folder.join("sub")).expect("mkdir");
        fs::write(folder.join("a.txt"), b"alpha").expect("write a");
        fs::write(folder.join("sub").join("b.txt"), b"beta").expect("write b");

        let mut host = PickerTransferHost::default();
        let (opens, _batches, rsp) = host.register_picked_paths(
            9,
            &[folder],
            true,
            now_browser_pdu::DEFAULT_MAX_MESSAGE_SIZE,
        );
        assert_eq!(opens.len(), 2);
        let NowBrowserPickerAnswer::Files(files) =
            rsp.answer(now_browser_pdu::NowBrowserPickerKind::FOLDER_OPEN).unwrap()
        else {
            panic!("expected files");
        };
        let mut rels: Vec<_> = files.iter().map(|f| f.relative_path.as_str()).collect();
        rels.sort_unstable();
        assert_eq!(rels, ["bundle/a.txt", "bundle/sub/b.txt"]);
    }

    #[test]
    fn picker_transfer_host_writes_truncates_and_commits_save_target() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("report.txt");
        fs::write(&target, b"old content").expect("seed target");

        let mut host = PickerTransferHost::default();
        let (open, rsp) = host.register_save_path(12, target.clone());
        assert_eq!(open.purpose, NowBrowserTransferPurpose::SAVE_TARGET);
        assert_eq!(open.access, NowBrowserTransferAccess::WRITE);
        assert_eq!(rsp.decision(), NowBrowserDecision::Allow);

        // Write 10 bytes, then overwrite from offset 0 with 5 bytes + truncate -> final file must be 5 bytes.
        let w1 = host.handle_write_req(&NowBrowserTransferWriteReqMsg::new(1, open.stream_id, 0, b"0123456789".to_vec()));
        assert!(w1.to_result().is_ok());
        // Before commit, target on disk still holds the previous version.
        assert_eq!(fs::read(&target).unwrap(), b"old content");

        let w2 = host.handle_write_req(
            &NowBrowserTransferWriteReqMsg::new(2, open.stream_id, 0, b"hello".to_vec()).with_truncate(true),
        );
        assert!(w2.to_result().is_ok());

        let commit = host.handle_commit_req(&NowBrowserTransferCommitReqMsg::new(3, open.stream_id));
        assert!(commit.to_result().is_ok());
        assert_eq!(fs::read(&target).unwrap(), b"hello");

        host.close_stream_with_commit(open.stream_id, false);
        assert!(host.handle_commit_req(&NowBrowserTransferCommitReqMsg::new(4, open.stream_id)).to_result().is_err());
    }

    #[test]
    fn push_download_host_enforces_credit_and_finalizes_without_collision() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(dir.path().join("archive.zip"), b"existing").expect("existing");

        let mut host = PushDownloadHost::new(dir.path().to_path_buf());
        let open = NowBrowserTransferOpenMsg::new(
            7,
            NowBrowserTransferPurpose::DOWNLOAD,
            NowBrowserTransferAccess::PUSH,
            10,
            "archive.zip",
            "application/zip",
        );
        let credit = host.handle_open(&open).expect("open accepted");
        assert_eq!(credit.stream_id, 7);
        assert_eq!(credit.bytes, INITIAL_PUSH_CREDIT);

        let p1 = host.handle_push(&NowBrowserTransferPushMsg::new(7, b"hello ".to_vec(), false));
        assert!(matches!(p1, PushOutcome::Continue { .. }));

        let p2 = host.handle_push(&NowBrowserTransferPushMsg::new(7, b"world".to_vec(), true));
        let PushOutcome::Completed {
            original_name,
            final_path,
            close,
        } = p2
        else {
            panic!("expected Completed");
        };
        assert_eq!(original_name, "archive.zip");
        assert_eq!(close.stream_id(), 7);
        assert_eq!(final_path.file_name().and_then(|n| n.to_str()), Some("archive (1).zip"));
        assert_eq!(fs::read(&final_path).unwrap(), b"hello world");

        // Credit overrun must close stream with InvalidRequest and remove .nowpart.
        let open2 = NowBrowserTransferOpenMsg::new(
            8,
            NowBrowserTransferPurpose::DOWNLOAD,
            NowBrowserTransferAccess::PUSH,
            u64::MAX,
            "bad.bin",
            "",
        );
        host.handle_open(&open2).expect("open2 accepted");
        host.streams.get_mut(&8).unwrap().credit_remaining = 4;
        let overrun = host.handle_push(&NowBrowserTransferPushMsg::new(8, vec![0u8; 5], false));
        let PushOutcome::Failed { close } = overrun else {
            panic!("expected Failed on credit overrun");
        };
        assert!(close.to_result().is_err());
        assert!(!host.streams.contains_key(&8));
    }
}
