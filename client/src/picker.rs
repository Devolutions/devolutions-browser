//! Client-side DVC File Picker (`0x24`) and Transfer read-stream host (`0x25`).
//!
//! Translates `NOW_BROWSER_PICKER_REQ_MSG` (`FILE_OPEN` / `FOLDER_OPEN`) into native OS dialogs via
//! `rustolonia`'s `StorageProvider`, opens picked local files under client-allocated stream IDs
//! (`>= CLIENT_ALLOCATED_ID`), and serves positioned 64 KiB `NOW_BROWSER_TRANSFER_READ_REQ_MSG` chunks.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use now_browser_pdu::now_proto_pdu::NowProtoError;
use now_browser_pdu::{
    CLIENT_ALLOCATED_ID, MAX_TRANSFER_CHUNK_SIZE, NowBrowserDecision, NowBrowserFileRequest,
    NowBrowserFileRequestFlags, NowBrowserPickedFile, NowBrowserPickerAnswer, NowBrowserPickerFilesMsg,
    NowBrowserPickerRspMsg, NowBrowserStartIn, NowBrowserTransferAccess, NowBrowserTransferOpenMsg,
    NowBrowserTransferPurpose, NowBrowserTransferReadReqMsg, NowBrowserTransferReadRspMsg,
};
use rustolonia::storage::{FileTypeFilter, FolderPickerOptions, OpenFilePickerOptions, WellKnownFolder};

/// Maximum files collected from a single folder picker selection.
const MAX_FOLDER_FILES: usize = 1000;
/// Maximum file entries carried per `NOW_BROWSER_PICKER_FILES_MSG` batch.
const FILES_BATCH_SIZE: usize = 64;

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

/// Holds client-owned picked local files backing active `NOW_BROWSER_TRANSFER_*` read streams.
///
/// Paths are stored lazily and only the currently active stream holds an open OS `File` handle, avoiding
/// file-descriptor exhaustion when a folder selection contains hundreds of files.
pub struct PickerTransferHost {
    next_stream_seq: u32,
    streams: BTreeMap<u32, PathBuf>,
    active_file: Option<(u32, File)>,
}

impl Default for PickerTransferHost {
    fn default() -> Self {
        Self {
            next_stream_seq: 1,
            streams: BTreeMap::new(),
            active_file: None,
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

    /// Closes and drops a transfer stream registration and its cached file handle if active.
    pub fn close_stream(&mut self, stream_id: u32) {
        self.streams.remove(&stream_id);
        if self.active_file.as_ref().is_some_and(|(id, _)| *id == stream_id) {
            self.active_file = None;
        }
    }

    /// Drops all stream registrations and any open file handle (e.g. when the channel closes).
    pub fn clear(&mut self) {
        self.streams.clear();
        self.active_file = None;
    }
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
}
