//! The Windows devices a session redirects beyond what `ironrdp-client` sets up by itself: the clipboard, drives and
//! printers, location, and the keyboard layout.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context as _;
use ironrdp_client::rdp::{LocationQueueError, RdpInputEvent, RdpInputSender};
use ironrdp_cliprdr::backend::{ClipboardMessage, ClipboardMessageProxy, CliprdrBackendFactory};
use ironrdp_cliprdr_native::WinClipboard;
use ironrdp_core::{ReadCursor, impl_as_any};
use ironrdp_pdu::PduResult;
use ironrdp_rdpdr::pdu::efs::{
    AnyIoCtlCode, DecodedDeviceControlRequest, DeviceControlRequest, DeviceIoRequest, PrinterIoRequest,
    ServerDeviceAnnounceResponse, ServerDriveIoRequest,
};
use ironrdp_rdpdr::pdu::esc::{ScardCall, ScardIoCtlCode};
use ironrdp_rdpdr::pdu::esp::PortIoRequest;
use ironrdp_rdpdr::pdu::{Component, PacketId, SharedHeader};
use ironrdp_rdpdr::{
    Rdpdr, RdpdrBackend, RdpdrBackendFactory, RdpdrBackendFactoryResult, RdpdrBackendProduct, RdpdrDrive,
};
use ironrdp_rdpdr_native::{
    FIRST_NAMED_DRIVE_DEVICE_ID, LogicalDriveChange, LogicalDriveSelection, LogicalDriveWatcher, RedirectedDrive,
    WindowsDownloadSinkFactory, WindowsPrinterRedirection, WindowsPrinterSelection, WindowsRdpdrBackendFactory,
};
use ironrdp_svc::SvcMessage;
use tokio::sync::mpsc::error::TrySendError;

/// The session that local clipboard changes go to, once it has started.
#[derive(Clone, Debug, Default)]
pub struct SessionSlot(Arc<Mutex<Option<RdpInputSender>>>);

impl SessionSlot {
    pub fn attach(&self, input: RdpInputSender) {
        *self.0.lock().expect("clipboard session lock poisoned") = Some(input);
    }

    pub fn detach(&self) {
        *self.0.lock().expect("clipboard session lock poisoned") = None;
    }
}

impl ClipboardMessageProxy for SessionSlot {
    fn send_clipboard_message(&self, message: ClipboardMessage) {
        let session = self.0.lock().expect("clipboard session lock poisoned").clone();
        match session {
            Some(input) => {
                if input.send_clipboard(message).is_err() {
                    tracing::debug!("Dropping a clipboard change because the session has ended");
                }
            }
            None => tracing::debug!("Dropping a clipboard change made before the session started"),
        }
    }
}

/// The local clipboard, shared with the session in both directions, files included.
pub struct Clipboard {
    pub factory: Box<dyn CliprdrBackendFactory + Send>,
    pub session: SessionSlot,
}

/// Owns the single window-lifetime Windows clipboard listener and reuses it across session reconnects.
pub struct ClipboardHost {
    clipboard: WinClipboard,
    session: SessionSlot,
}

impl ClipboardHost {
    /// Opens the local clipboard. Runs on the UI thread: the clipboard's hidden window receives its messages from that
    /// thread's message loop, and pasting files into Explorer needs its single-threaded apartment.
    pub fn new() -> anyhow::Result<Self> {
        // SAFETY: called on the UI thread before the clipboard uses COM; OLE stays initialized for the process.
        if let Err(error) = unsafe { windows::Win32::System::Ole::OleInitialize(None) } {
            tracing::warn!(%error, "OLE is unavailable; copied files cannot be pasted into Explorer");
        }
        let session = SessionSlot::default();
        let clipboard =
            WinClipboard::with_file_transfer(session.clone(), true).context("failed to open the Windows clipboard")?;
        Ok(Self { clipboard, session })
    }

    /// Creates a per-session clipboard handle backed by this host listener.
    pub fn session_clipboard(&self) -> Clipboard {
        Clipboard {
            factory: self.clipboard.backend_factory(),
            session: self.session.clone(),
        }
    }

    /// Detaches the ended session so clipboard changes stop targeting a closed channel until reconnect.
    pub fn detach(&self) {
        self.session.detach();
    }
}

/// The drive name the browser server opens save choosers on.
const DOWNLOADS_DRIVE: &str = "Downloads";

/// The restricted RDPDR download sink drive name that IronRDP's browser server picks up automatically.
const DOWNLOAD_SINK_DRIVE: &str = "DL";

/// Device ID assigned to [`DOWNLOAD_SINK_DRIVE`] on the wire.
///
/// Logical drives `A:`..`Z:` use `1..=26`, [`DOWNLOADS_DRIVE`] uses [`FIRST_NAMED_DRIVE_DEVICE_ID`] (`27`),
/// ports start at `0x4000_0000`, and printers allocate downward from `u32::MAX - 1`, so `FIRST_NAMED_DRIVE_DEVICE_ID + 1`
/// is disjoint from every device managed by [`WindowsRdpdrBackendFactory`].
const DOWNLOAD_SINK_DEVICE_ID: u32 = FIRST_NAMED_DRIVE_DEVICE_ID + 1;

/// Controls which local filesystem devices are redirected to the browser server on Windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriveAccess {
    /// Redirect all local drives, dynamic hotplug drives, the Downloads folder, printers, and the restricted `DL` sink.
    AllDrives,
    /// Redirect only the restricted write-only `DL` download sink so a remote/disposable server cannot browse local files.
    DownloadSinkOnly,
}

/// Backend factory and optional hotplug watcher returned by [`drives_and_printers`].
pub struct DrivesAndPrinters {
    pub factory: Option<Box<dyn RdpdrBackendFactory + Send>>,
    pub watcher: Option<LogicalDriveWatcher>,
}

/// Redirects local drives/printers or only the restricted `DL` download sink according to `access`.
///
/// The browser server routes browser downloads automatically to `DL` without prompting for a save location. When
/// `access` is [`DriveAccess::AllDrives`], remaining drives are listed in the server's file panel for uploads and
/// saves and printers are redirected through Easy Print; when [`DriveAccess::DownloadSinkOnly`], only `DL` is
/// announced so an untrusted remote container cannot access local files.
pub fn drives_and_printers(input: &RdpInputSender, access: DriveAccess) -> anyhow::Result<DrivesAndPrinters> {
    let download_dir = crate::session::download_dir();
    if access == DriveAccess::DownloadSinkOnly {
        let factory = download_dir
            .as_deref()
            .and_then(download_sink)
            .map(|downloads| Box::new(downloads) as Box<dyn RdpdrBackendFactory + Send>);
        return Ok(DrivesAndPrinters { factory, watcher: None });
    }
    let selection = LogicalDriveSelection::from_letters(true, []);
    let drives_factory = WindowsRdpdrBackendFactory::from_drives(
        download_dir.as_deref().and_then(downloads_drive).into_iter().collect(),
    )
    .context("empty drive configuration")?
    .with_logical_drives(selection.clone())
    .context("drive letters conflict")?
    .with_dynamic_drives(true)
    .with_printer_redirection(WindowsPrinterRedirection::new(WindowsPrinterSelection::All));
    let factory: Box<dyn RdpdrBackendFactory + Send> = match download_dir.as_deref().and_then(download_sink) {
        Some(downloads) => Box::new(CompositeRdpdrBackendFactory {
            drives: drives_factory,
            downloads,
        }),
        None => Box::new(drives_factory),
    };
    let input = input.clone();
    let watcher = LogicalDriveWatcher::spawn(selection, move |change| {
        let event = match change {
            LogicalDriveChange::Arrived(drive) => RdpInputEvent::AddRdpdrDrive {
                device_id: drive.device_id(),
                name: drive.display_name(),
            },
            LogicalDriveChange::Removed(drive) => RdpInputEvent::RemoveRdpdrDrive {
                device_id: drive.device_id(),
            },
        };
        // A full queue leaves the change to the watcher's next poll; a closed one has no session to tell.
        !matches!(input.try_send(event), Err(TrySendError::Full(_)))
    })
    .inspect_err(|error| tracing::warn!(%error, "Drives connected during the session will not be redirected"))
    .ok();
    Ok(DrivesAndPrinters {
        factory: Some(factory),
        watcher,
    })
}

/// The user's Downloads folder as a drive, if it has one.
fn downloads_drive(folder: &Path) -> Option<RedirectedDrive> {
    RedirectedDrive::new(FIRST_NAMED_DRIVE_DEVICE_ID, DOWNLOADS_DRIVE, folder, false)
        .inspect_err(|error| {
            tracing::warn!(%error, folder = %folder.display(), "Saves will not start in the Downloads folder");
        })
        .ok()
}

/// The user's Downloads folder as IronRDP's restricted `DL` download sink, if it can be opened safely.
fn download_sink(folder: &Path) -> Option<WindowsDownloadSinkFactory> {
    WindowsDownloadSinkFactory::new(folder)
        .inspect_err(|error| {
            tracing::warn!(
                %error,
                folder = %folder.display(),
                "Restricted download directory is unavailable; downloads will ask where to save"
            );
        })
        .ok()
}

/// Combines [`WindowsRdpdrBackendFactory`] (local drives and printers) with [`WindowsDownloadSinkFactory`] (`DL`),
/// remapping the download sink onto [`DOWNLOAD_SINK_DEVICE_ID`] so it never collides with logical drive `A:` (`1`).
struct CompositeRdpdrBackendFactory {
    drives: WindowsRdpdrBackendFactory,
    downloads: WindowsDownloadSinkFactory,
}

impl RdpdrBackendFactory for CompositeRdpdrBackendFactory {
    fn build_rdpdr_backend(&self) -> RdpdrBackendFactoryResult<RdpdrBackendProduct> {
        let drives_product = self.drives.build_rdpdr_backend()?;
        let downloads_product = self.downloads.build_rdpdr_backend()?;

        let drive_hotplug = drives_product.drive_hotplug();
        let printers = drives_product.printers().to_vec();
        let printer_cache_store = drives_product.printer_cache_store().cloned();
        let ports = drives_product.ports().to_vec();
        let (drives_backend, mut initial_drives) = drives_product.into_parts();
        let (downloads_backend, download_drives) = downloads_product.into_parts();

        let sink_device_id = download_drives.first().map_or(1, RdpdrDrive::device_id);
        let download_name = download_drives
            .first()
            .map_or_else(|| DOWNLOAD_SINK_DRIVE.to_owned(), |drive| drive.name().to_owned());
        initial_drives.push(RdpdrDrive::new(DOWNLOAD_SINK_DEVICE_ID, download_name));

        let backend = CompositeRdpdrBackend {
            drives: drives_backend,
            downloads: downloads_backend,
            sink_device_id,
            download_device_id: DOWNLOAD_SINK_DEVICE_ID,
        };
        let mut product = RdpdrBackendProduct::new(Box::new(backend), initial_drives)
            .with_drive_hotplug(drive_hotplug)
            .with_printers(printers)
            .with_ports(ports);
        if let Some(store) = printer_cache_store {
            product = product.with_printer_cache_store(store);
        }
        Ok(product)
    }
}

#[derive(Debug)]
struct CompositeRdpdrBackend {
    drives: Box<dyn RdpdrBackend>,
    downloads: Box<dyn RdpdrBackend>,
    sink_device_id: u32,
    download_device_id: u32,
}

impl_as_any!(CompositeRdpdrBackend);

impl RdpdrBackend for CompositeRdpdrBackend {
    fn max_filesystem_message_size(&self) -> Option<usize> {
        self.drives.max_filesystem_message_size()
    }

    fn supports_drive_security(&self) -> bool {
        self.drives.supports_drive_security()
    }

    fn reset(&mut self) -> PduResult<()> {
        self.drives.reset()?;
        self.downloads.reset()
    }

    fn restore_drive(&mut self, device_id: u32) -> PduResult<()> {
        if device_id == self.download_device_id {
            self.downloads.restore_drive(self.sink_device_id)
        } else {
            self.drives.restore_drive(device_id)
        }
    }

    fn add_drive(&mut self, device_id: u32) -> PduResult<()> {
        if device_id == self.download_device_id {
            self.downloads.add_drive(self.sink_device_id)
        } else {
            self.drives.add_drive(device_id)
        }
    }

    fn remove_drive(&mut self, device_id: u32) -> PduResult<Vec<SvcMessage>> {
        if device_id == self.download_device_id {
            let messages = self.downloads.remove_drive(self.sink_device_id)?;
            remap_io_responses(messages, self.sink_device_id, self.download_device_id)
        } else {
            self.drives.remove_drive(device_id)
        }
    }

    fn handle_server_device_announce_response(&mut self, mut pdu: ServerDeviceAnnounceResponse) -> PduResult<()> {
        if pdu.device_id == self.download_device_id {
            pdu.device_id = self.sink_device_id;
            self.downloads.handle_server_device_announce_response(pdu)
        } else {
            self.drives.handle_server_device_announce_response(pdu)
        }
    }

    fn handle_scard_call(
        &mut self,
        req: DeviceControlRequest<ScardIoCtlCode>,
        call: ScardCall,
    ) -> PduResult<Vec<SvcMessage>> {
        self.drives.handle_scard_call(req, call)
    }

    fn handle_drive_io_request(&mut self, mut req: ServerDriveIoRequest) -> PduResult<Vec<SvcMessage>> {
        let device_id = drive_io_device_id_mut(&mut req);
        if *device_id == self.download_device_id {
            *device_id = self.sink_device_id;
            let messages = self.downloads.handle_drive_io_request(req)?;
            remap_io_responses(messages, self.sink_device_id, self.download_device_id)
        } else {
            self.drives.handle_drive_io_request(req)
        }
    }

    fn handle_drive_device_control(
        &mut self,
        mut req: DecodedDeviceControlRequest<AnyIoCtlCode>,
    ) -> PduResult<Vec<SvcMessage>> {
        if req.request.header.device_id == self.download_device_id {
            req.request.header.device_id = self.sink_device_id;
            let messages = self.downloads.handle_drive_device_control(req)?;
            remap_io_responses(messages, self.sink_device_id, self.download_device_id)
        } else {
            self.drives.handle_drive_device_control(req)
        }
    }

    fn poll_deferred_messages(&mut self) -> PduResult<Vec<SvcMessage>> {
        let mut messages = self.drives.poll_deferred_messages()?;
        let download_messages = remap_io_responses(
            self.downloads.poll_deferred_messages()?,
            self.sink_device_id,
            self.download_device_id,
        )?;
        messages.extend(download_messages);
        Ok(messages)
    }

    fn handle_user_logged_on(&mut self, rdpdr: &mut Rdpdr) -> PduResult<Vec<SvcMessage>> {
        self.drives.handle_user_logged_on(rdpdr)
    }

    fn handle_printer_io_request(&mut self, req: PrinterIoRequest) -> PduResult<Vec<SvcMessage>> {
        self.drives.handle_printer_io_request(req)
    }

    fn handle_port_io_request(&mut self, req: PortIoRequest) -> PduResult<Vec<SvcMessage>> {
        self.drives.handle_port_io_request(req)
    }

    fn handle_printer_using_xps(&mut self, device_id: u32) -> PduResult<()> {
        self.drives.handle_printer_using_xps(device_id)
    }

    fn prints_xps(&self) -> bool {
        self.drives.prints_xps()
    }

    fn reject_printer_write(&mut self, req: DeviceIoRequest) -> PduResult<Vec<SvcMessage>> {
        self.drives.reject_printer_write(req)
    }
}

fn drive_io_device_id_mut(req: &mut ServerDriveIoRequest) -> &mut u32 {
    match req {
        ServerDriveIoRequest::ServerCreateDriveRequest(req) => &mut req.device_io_request.device_id,
        ServerDriveIoRequest::ServerDriveQueryInformationRequest(req) => &mut req.device_io_request.device_id,
        ServerDriveIoRequest::DeviceCloseRequest(req) => &mut req.device_io_request.device_id,
        ServerDriveIoRequest::ServerDriveQueryDirectoryRequest(req) => &mut req.device_io_request.device_id,
        ServerDriveIoRequest::ServerDriveNotifyChangeDirectoryRequest(req) => &mut req.device_io_request.device_id,
        ServerDriveIoRequest::ServerDriveQueryVolumeInformationRequest(req) => &mut req.device_io_request.device_id,
        ServerDriveIoRequest::DeviceControlRequest(req) => &mut req.header.device_id,
        ServerDriveIoRequest::DeviceReadRequest(req) => &mut req.device_io_request.device_id,
        ServerDriveIoRequest::DeviceWriteRequest(req) => &mut req.device_io_request.device_id,
        ServerDriveIoRequest::DeviceFlushBuffersRequest(req) => &mut req.device_io_request.device_id,
        ServerDriveIoRequest::ServerDriveSetInformationRequest(req) => &mut req.device_io_request.device_id,
        ServerDriveIoRequest::ServerDriveLockControlRequest(req) => &mut req.device_io_request.device_id,
        ServerDriveIoRequest::ServerDriveQuerySecurityRequest(req) => &mut req.device_io_request.device_id,
        ServerDriveIoRequest::ServerDriveSetSecurityRequest(req) => &mut req.device_io_request.device_id,
    }
}

/// Rewrites `DeviceIoResponse.device_id` (MS-RDPEFS 2.2.1.5 bytes `4..8`) on `CoreDeviceIoCompletion` PDUs emitted by
/// the download sink from `from_device_id` back to `to_device_id`.
fn remap_io_responses(messages: Vec<SvcMessage>, from_device_id: u32, to_device_id: u32) -> PduResult<Vec<SvcMessage>> {
    if from_device_id == to_device_id {
        return Ok(messages);
    }
    let from_bytes = from_device_id.to_le_bytes();
    let to_bytes = to_device_id.to_le_bytes();
    messages
        .into_iter()
        .map(|message| {
            let mut bytes = message.encode_unframed_pdu().map_err(|error| {
                ironrdp_pdu::PduError::new(
                    "encode download sink RDPDR PDU",
                    ironrdp_pdu::PduErrorKind::Other {
                        description: "encode download sink RDPDR PDU",
                    },
                )
                .with_source(error)
            })?;
            if bytes.len() >= 8 {
                let mut cursor = ReadCursor::new(&bytes);
                if let Ok(header) = SharedHeader::decode(&mut cursor)
                    && matches!(header.component, Component::RdpdrCtypCore)
                    && matches!(header.packet_id, PacketId::CoreDeviceIoCompletion)
                    && bytes[4..8] == from_bytes
                {
                    bytes[4..8].copy_from_slice(&to_bytes);
                }
            }
            Ok(SvcMessage::from(bytes))
        })
        .collect()
}

/// The keyboard layout ID (KLID) of the calling thread's active layout, such as `0x00000409` for US English, which
/// the server types keys with.
pub fn keyboard_layout() -> Option<u32> {
    let mut name = [0u16; 9];
    // SAFETY: `name` holds KL_NAMELENGTH (9) characters.
    unsafe { windows::Win32::UI::Input::KeyboardAndMouse::GetKeyboardLayoutNameW(&mut name) }.ok()?;
    let length = name.iter().position(|&c| c == 0).unwrap_or(name.len());
    u32::from_str_radix(&String::from_utf16_lossy(&name[..length]), 16).ok()
}

/// How often the session's location is refreshed.
const LOCATION_PERIOD: Duration = Duration::from_secs(60);

/// Sends the device's location, from Windows location services, to the session until `ended` is set.
///
/// Windows decides whether desktop apps may read the location (Settings > Privacy & security > Location); when it
/// refuses, the session gets none.
pub fn share_location(input: RdpInputSender, ended: Arc<AtomicBool>) {
    let spawned = std::thread::Builder::new().name("location".to_owned()).spawn(move || {
        if let Err(error) = run_location(&input, &ended) {
            tracing::warn!(%error, "Location is not shared with the browser");
        }
    });
    if let Err(error) = spawned {
        tracing::warn!(%error, "Failed to start sharing the location");
    }
}

fn run_location(input: &RdpInputSender, ended: &AtomicBool) -> anyhow::Result<()> {
    use windows::Devices::Geolocation::{GeolocationAccessStatus, Geolocator};

    let access = Geolocator::RequestAccessAsync()
        .and_then(|operation| operation.join())
        .context("failed to ask Windows for location access")?;
    anyhow::ensure!(
        access == GeolocationAccessStatus::Allowed,
        "Windows does not let desktop apps read the location"
    );
    let locator = Geolocator::new().context("failed to open Windows location services")?;
    loop {
        match position(&locator) {
            Ok((latitude, longitude, altitude)) => {
                match input.try_send_location(latitude, longitude, altitude, LOCATION_PERIOD) {
                    Ok(_) | Err(LocationQueueError::Full) => {}
                    Err(LocationQueueError::Closed) => return Ok(()),
                }
            }
            Err(error) => tracing::debug!(%error, "No location fix"),
        }
        std::thread::sleep(LOCATION_PERIOD);
        if ended.load(Ordering::Acquire) {
            return Ok(());
        }
    }
}

fn position(locator: &windows::Devices::Geolocation::Geolocator) -> windows::core::Result<(f64, f64, i32)> {
    let position = locator
        .GetGeopositionAsync()?
        .join()?
        .Coordinate()?
        .Point()?
        .Position()?;
    #[expect(clippy::cast_possible_truncation, reason = "altitudes in metres fit an i32")]
    let altitude = position.Altitude.round() as i32;
    Ok((position.Latitude, position.Longitude, altitude))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ironrdp_rdpdr::pdu::efs::{
        Boolean, CreateDisposition, CreateOptions, DesiredAccess, DeviceCloseRequest, DeviceCreateRequest,
        DeviceFlushBuffersRequest, DeviceIoResponse, DeviceReadRequest, DeviceWriteRequest, FileAttributes,
        FileInformationClass, FileRenameInformation, MajorFunction, MinorFunction, NtStatus,
        ServerDriveSetInformationRequest, SharedAccess,
    };

    fn io_header(device_id: u32, file_id: u32, completion_id: u32, major_function: MajorFunction) -> DeviceIoRequest {
        DeviceIoRequest {
            device_id,
            file_id,
            completion_id,
            major_function,
            minor_function: MinorFunction::from(0),
        }
    }

    fn decode_io_response(messages: Vec<SvcMessage>) -> (DeviceIoResponse, Vec<u8>) {
        assert_eq!(messages.len(), 1, "expected one RDPDR completion");
        let bytes = messages[0].encode_unframed_pdu().expect("encode completion");
        let mut cursor = ReadCursor::new(&bytes);
        let header = SharedHeader::decode(&mut cursor).expect("decode shared header");
        assert!(matches!(header.component, Component::RdpdrCtypCore));
        assert!(matches!(header.packet_id, PacketId::CoreDeviceIoCompletion));
        let response = DeviceIoResponse::decode(&mut cursor).expect("decode DeviceIoResponse");
        let tail = cursor.remaining().to_vec();
        (response, tail)
    }

    fn create_download(backend: &mut dyn RdpdrBackend, completion_id: u32, path: &str) -> (DeviceIoResponse, u32) {
        let messages = backend
            .handle_drive_io_request(ServerDriveIoRequest::ServerCreateDriveRequest(DeviceCreateRequest {
                device_io_request: io_header(DOWNLOAD_SINK_DEVICE_ID, 0, completion_id, MajorFunction::Create),
                desired_access: DesiredAccess::GENERIC_WRITE | DesiredAccess::DELETE,
                allocation_size: 0,
                file_attributes: FileAttributes::FILE_ATTRIBUTE_NORMAL,
                shared_access: SharedAccess::empty(),
                create_disposition: CreateDisposition::FILE_CREATE,
                create_options: CreateOptions::FILE_NON_DIRECTORY_FILE,
                path: path.to_owned(),
            }))
            .expect("handle create");
        let (response, tail) = decode_io_response(messages);
        let file_id = u32::from_le_bytes(tail[0..4].try_into().expect("file_id bytes"));
        (response, file_id)
    }

    #[test]
    fn composite_backend_announces_dl_and_delivers_with_collision_detection() {
        let drive_dir = tempfile::tempdir().expect("create drive temp dir");
        let download_dir = tempfile::tempdir().expect("create download temp dir");
        std::fs::write(drive_dir.path().join("existing.txt"), b"from-drive").expect("seed drive file");

        let drives_factory = WindowsRdpdrBackendFactory::from_drives(vec![
            RedirectedDrive::new(FIRST_NAMED_DRIVE_DEVICE_ID, DOWNLOADS_DRIVE, drive_dir.path(), false)
                .expect("redirected drive"),
        ])
        .expect("drives factory");
        let downloads_factory = WindowsDownloadSinkFactory::new(download_dir.path()).expect("download sink factory");
        let factory = CompositeRdpdrBackendFactory {
            drives: drives_factory,
            downloads: downloads_factory,
        };

        let product = factory.build_rdpdr_backend().expect("build composite backend");
        let (mut backend, initial_drives) = product.into_parts();
        assert!(
            initial_drives
                .iter()
                .any(|drive| drive.device_id() == FIRST_NAMED_DRIVE_DEVICE_ID && drive.name() == DOWNLOADS_DRIVE)
        );
        assert!(
            initial_drives
                .iter()
                .any(|drive| drive.device_id() == DOWNLOAD_SINK_DEVICE_ID && drive.name() == DOWNLOAD_SINK_DRIVE)
        );

        backend.reset().expect("reset");
        backend
            .restore_drive(FIRST_NAMED_DRIVE_DEVICE_ID)
            .expect("restore regular drive");
        backend
            .restore_drive(DOWNLOAD_SINK_DEVICE_ID)
            .expect("restore download sink");

        // Full download delivery on DL: Create -> Write -> Flush -> Rename -> Close.
        let (resp, file_id) = create_download(backend.as_mut(), 10, "\\stage-1.part");
        assert_eq!(resp.device_id, DOWNLOAD_SINK_DEVICE_ID);
        assert_eq!(resp.completion_id, 10);
        assert_eq!(resp.io_status, NtStatus::SUCCESS);

        let (resp, _) = decode_io_response(
            backend
                .handle_drive_io_request(ServerDriveIoRequest::DeviceWriteRequest(DeviceWriteRequest {
                    device_io_request: io_header(DOWNLOAD_SINK_DEVICE_ID, file_id, 11, MajorFunction::Write),
                    offset: 0,
                    write_data: b"first-report".to_vec(),
                }))
                .expect("write"),
        );
        assert_eq!(resp.device_id, DOWNLOAD_SINK_DEVICE_ID);
        assert_eq!(resp.io_status, NtStatus::SUCCESS);

        let (resp, _) = decode_io_response(
            backend
                .handle_drive_io_request(ServerDriveIoRequest::DeviceFlushBuffersRequest(
                    DeviceFlushBuffersRequest {
                        device_io_request: io_header(DOWNLOAD_SINK_DEVICE_ID, file_id, 12, MajorFunction::FlushBuffers),
                    },
                ))
                .expect("flush"),
        );
        assert_eq!(resp.device_id, DOWNLOAD_SINK_DEVICE_ID);
        assert_eq!(resp.io_status, NtStatus::SUCCESS);

        let (resp, _) = decode_io_response(
            backend
                .handle_drive_io_request(ServerDriveIoRequest::ServerDriveSetInformationRequest(
                    ServerDriveSetInformationRequest {
                        device_io_request: io_header(
                            DOWNLOAD_SINK_DEVICE_ID,
                            file_id,
                            13,
                            MajorFunction::SetInformation,
                        ),
                        set_buffer: FileInformationClass::Rename(FileRenameInformation {
                            replace_if_exists: Boolean::False,
                            file_name: "report.pdf".to_owned(),
                        }),
                    },
                ))
                .expect("rename"),
        );
        assert_eq!(resp.device_id, DOWNLOAD_SINK_DEVICE_ID);
        assert_eq!(resp.io_status, NtStatus::SUCCESS);

        let (resp, _) = decode_io_response(
            backend
                .handle_drive_io_request(ServerDriveIoRequest::DeviceCloseRequest(DeviceCloseRequest {
                    device_io_request: io_header(DOWNLOAD_SINK_DEVICE_ID, file_id, 14, MajorFunction::Close),
                }))
                .expect("close"),
        );
        assert_eq!(resp.device_id, DOWNLOAD_SINK_DEVICE_ID);
        assert_eq!(resp.io_status, NtStatus::SUCCESS);
        assert_eq!(
            std::fs::read(download_dir.path().join("report.pdf")).expect("read published"),
            b"first-report"
        );

        // Second download with the same name collides with OBJECT_NAME_COLLISION and publishes as `report (1).pdf`.
        let (resp, file_id2) = create_download(backend.as_mut(), 20, "\\stage-2.part");
        assert_eq!(resp.io_status, NtStatus::SUCCESS);
        let (resp, _) = decode_io_response(
            backend
                .handle_drive_io_request(ServerDriveIoRequest::DeviceWriteRequest(DeviceWriteRequest {
                    device_io_request: io_header(DOWNLOAD_SINK_DEVICE_ID, file_id2, 21, MajorFunction::Write),
                    offset: 0,
                    write_data: b"second-report".to_vec(),
                }))
                .expect("write second"),
        );
        assert_eq!(resp.io_status, NtStatus::SUCCESS);

        let (resp, _) = decode_io_response(
            backend
                .handle_drive_io_request(ServerDriveIoRequest::ServerDriveSetInformationRequest(
                    ServerDriveSetInformationRequest {
                        device_io_request: io_header(
                            DOWNLOAD_SINK_DEVICE_ID,
                            file_id2,
                            22,
                            MajorFunction::SetInformation,
                        ),
                        set_buffer: FileInformationClass::Rename(FileRenameInformation {
                            replace_if_exists: Boolean::False,
                            file_name: "report.pdf".to_owned(),
                        }),
                    },
                ))
                .expect("rename collision"),
        );
        assert_eq!(resp.device_id, DOWNLOAD_SINK_DEVICE_ID);
        assert_eq!(resp.io_status, NtStatus::OBJECT_NAME_COLLISION);

        let (resp, _) = decode_io_response(
            backend
                .handle_drive_io_request(ServerDriveIoRequest::ServerDriveSetInformationRequest(
                    ServerDriveSetInformationRequest {
                        device_io_request: io_header(
                            DOWNLOAD_SINK_DEVICE_ID,
                            file_id2,
                            23,
                            MajorFunction::SetInformation,
                        ),
                        set_buffer: FileInformationClass::Rename(FileRenameInformation {
                            replace_if_exists: Boolean::False,
                            file_name: "report (1).pdf".to_owned(),
                        }),
                    },
                ))
                .expect("rename deduplicated"),
        );
        assert_eq!(resp.device_id, DOWNLOAD_SINK_DEVICE_ID);
        assert_eq!(resp.io_status, NtStatus::SUCCESS);

        let (resp, _) = decode_io_response(
            backend
                .handle_drive_io_request(ServerDriveIoRequest::DeviceCloseRequest(DeviceCloseRequest {
                    device_io_request: io_header(DOWNLOAD_SINK_DEVICE_ID, file_id2, 24, MajorFunction::Close),
                }))
                .expect("close second"),
        );
        assert_eq!(resp.io_status, NtStatus::SUCCESS);
        assert_eq!(
            std::fs::read(download_dir.path().join("report.pdf")).expect("original preserved"),
            b"first-report"
        );
        assert_eq!(
            std::fs::read(download_dir.path().join("report (1).pdf")).expect("deduplicated created"),
            b"second-report"
        );

        // DL remains write-only: opening an existing file for read is denied, while the regular drive still reads.
        let (resp, _) = decode_io_response(
            backend
                .handle_drive_io_request(ServerDriveIoRequest::ServerCreateDriveRequest(DeviceCreateRequest {
                    device_io_request: io_header(DOWNLOAD_SINK_DEVICE_ID, 0, 30, MajorFunction::Create),
                    desired_access: DesiredAccess::GENERIC_READ,
                    allocation_size: 0,
                    file_attributes: FileAttributes::FILE_ATTRIBUTE_NORMAL,
                    shared_access: SharedAccess::FILE_SHARE_READ,
                    create_disposition: CreateDisposition::FILE_OPEN,
                    create_options: CreateOptions::FILE_NON_DIRECTORY_FILE,
                    path: "\\report.pdf".to_owned(),
                }))
                .expect("read denied on DL"),
        );
        assert_eq!(resp.device_id, DOWNLOAD_SINK_DEVICE_ID);
        assert_eq!(resp.io_status, NtStatus::ACCESS_DENIED);

        let (resp, tail) = decode_io_response(
            backend
                .handle_drive_io_request(ServerDriveIoRequest::ServerCreateDriveRequest(DeviceCreateRequest {
                    device_io_request: io_header(FIRST_NAMED_DRIVE_DEVICE_ID, 0, 31, MajorFunction::Create),
                    desired_access: DesiredAccess::GENERIC_READ,
                    allocation_size: 0,
                    file_attributes: FileAttributes::FILE_ATTRIBUTE_NORMAL,
                    shared_access: SharedAccess::FILE_SHARE_READ,
                    create_disposition: CreateDisposition::FILE_OPEN,
                    create_options: CreateOptions::FILE_NON_DIRECTORY_FILE,
                    path: "\\existing.txt".to_owned(),
                }))
                .expect("open on regular drive"),
        );
        assert_eq!(resp.device_id, FIRST_NAMED_DRIVE_DEVICE_ID);
        assert_eq!(resp.io_status, NtStatus::SUCCESS);
        let regular_file_id = u32::from_le_bytes(tail[0..4].try_into().expect("regular file_id"));
        let (resp, _) = decode_io_response(
            backend
                .handle_drive_io_request(ServerDriveIoRequest::DeviceReadRequest(DeviceReadRequest {
                    device_io_request: io_header(FIRST_NAMED_DRIVE_DEVICE_ID, regular_file_id, 32, MajorFunction::Read),
                    length: 32,
                    offset: 0,
                }))
                .expect("read regular drive"),
        );
        assert_eq!(resp.device_id, FIRST_NAMED_DRIVE_DEVICE_ID);
        assert_eq!(resp.io_status, NtStatus::SUCCESS);
    }
}
