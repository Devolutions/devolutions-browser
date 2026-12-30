//! The server end of NOW-BROWSER: hands the questions pages ask, and the tab strip and toolbar, to a client that draws
//! them itself.
//!
//! The client opens the conversation with its capability set; prompts go to it only for the classes both sides
//! support. Everything else, and every prompt still open when the channel closes, is shown in the remote desktop.
//!
//! A client that negotiates the tab class follows every tab's state; one that also negotiates
//! NOW_BROWSER_CAP_TAB_CLIENT_CHROME draws the tab strip and toolbar and acts on tabs with tab commands, and the
//! remote desktop is then the page alone. A client without the channel, or without that capability, keeps the
//! server's chrome. A client may also take the status text, find in page and tabs' history, each with its own
//! capability, and the downloads, which the bottom bar then leaves out.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ironrdp_core::{Encode, EncodeResult, WriteCursor, ensure_size, impl_as_any};
use ironrdp_dvc::{
    DrdynvcServer, DvcEncode, DvcMessage, DvcMessageBatch, DvcProcessor, DvcServerProcessor, encode_dvc_messages,
};
use ironrdp_pdu::PduResult;
use ironrdp_server::{DynamicChannelFactory, ServerEvent, ServerEventSender};
use ironrdp_svc::ChannelFlags;
use now_browser_pdu::now_proto_pdu::ironrdp_core as now_core;
use now_browser_pdu::now_proto_pdu::{NowChannelCloseMsg, NowChannelHeartbeatMsg, NowGuid, NowProtoError, Uuid};
use now_browser_pdu::{
    CLIENT_ALLOCATED_ID, DEFAULT_MAX_MESSAGE_SIZE, NowBrowserBatteryInfo, NowBrowserCancelReason, NowBrowserCapsetMsg,
    NowBrowserColorScheme, NowBrowserContext, NowBrowserContrast, NowBrowserCredCaps, NowBrowserCredFillReqMsg,
    NowBrowserCredFillRspMsg, NowBrowserCredFormMsg, NowBrowserCredSaveReqMsg, NowBrowserCredSaveRspMsg,
    NowBrowserCredSuggestionsMsg, NowBrowserDecision, NowBrowserDownloadAction, NowBrowserDownloadCaps,
    NowBrowserDownloadRemovedMsg, NowBrowserDownloadState, NowBrowserDownloadStateMsg, NowBrowserEnvCaps,
    NowBrowserExternalKind, NowBrowserFullscreenFlags, NowBrowserHandoffCaps, NowBrowserHttpAuthFlags,
    NowBrowserIdleInfo, NowBrowserImageDeleteMsg, NowBrowserImagePutMsg, NowBrowserIndicators, NowBrowserJsDialog,
    NowBrowserMediaActionMsg, NowBrowserMediaCaps, NowBrowserMediaClearedMsg, NowBrowserMediaSessionMsg,
    NowBrowserMessage, NowBrowserNotificationCaps, NowBrowserNotificationCloseMsg, NowBrowserNotificationEventKind,
    NowBrowserNotificationEventMsg, NowBrowserNotificationShowMsg, NowBrowserOmniboxQueryMsg,
    NowBrowserOmniboxResultMsg, NowBrowserOpenExternalReqMsg, NowBrowserOpenUrlMsg, NowBrowserOrigin,
    NowBrowserPermission, NowBrowserPermissionRequest, NowBrowserPickerCancelMsg, NowBrowserPickerCaps,
    NowBrowserPickerFilesMsg, NowBrowserPickerReqMsg, NowBrowserPickerRspMsg, NowBrowserPopupCaps,
    NowBrowserPopupHideMsg, NowBrowserPopupItem, NowBrowserPopupItemFlags, NowBrowserPopupItemType,
    NowBrowserPopupKeyboard, NowBrowserPopupKind, NowBrowserPopupShowMsg, NowBrowserPromptAnswer,
    NowBrowserPromptCancelMsg, NowBrowserPromptCaps, NowBrowserPromptFlags, NowBrowserPromptKind,
    NowBrowserPromptPayload, NowBrowserPromptReqMsg, NowBrowserPromptRspMsg, NowBrowserRect, NowBrowserResyncMsg,
    NowBrowserScope, NowBrowserScreenInfo, NowBrowserSitePermissionSetMsg, NowBrowserSitePermissionsReqMsg,
    NowBrowserSitePermissionsRspMsg, NowBrowserTabCaps, NowBrowserTabChanged, NowBrowserTabClosedMsg,
    NowBrowserTabCommand, NowBrowserTabCommandMsg, NowBrowserTabFindResultMsg, NowBrowserTabFullscreenMsg,
    NowBrowserTabHistoryReqMsg, NowBrowserTabHistoryRspMsg, NowBrowserTabIndicatorsMsg, NowBrowserTabStateMsg,
    NowBrowserTabStatusTextMsg, NowBrowserTextCaps, NowBrowserTextCommitMsg, NowBrowserTextCompositionMsg,
    NowBrowserTextStateMsg, NowBrowserTooltipMsg, NowBrowserTransferCaps, NowBrowserTransferCloseMsg,
    NowBrowserTransferCommitRspMsg, NowBrowserTransferCreditMsg, NowBrowserTransferReadReqMsg,
    NowBrowserTransferReadRspMsg, NowBrowserTransferWriteRspMsg,
};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::{Semaphore, oneshot};

use crate::chrome::ContextMenuRequest;
use crate::download::{Listed, Progress};
use crate::prompt::{Answer, Kind, Permission, Request, display_origin};
use crate::pump::Pump;

/// The NOW header: size, class, type and flags.
const HEADER_SIZE: usize = 8;
/// The most messages to the client awaiting their transport write.
/// Maximum number of pending DVC writes in flight before backpressure kicks in.
const QUEUED_WRITES: usize = 32;
/// Maximum number of reliable control messages buffered while all `QUEUED_WRITES` permits are in flight.
const MAX_OUTBOUND_QUEUE: usize = 256;
/// Maximum image cache budget the server advertises (4 MiB).
const SERVER_MAX_IMAGE_CACHE_SIZE: u32 = 4 * 1024 * 1024;
/// Default heartbeat interval hint advertised by the server (seconds).
const SERVER_HEARTBEAT_INTERVAL_SECS: u32 = 30;

/// The tab capabilities the server offers besides drawing the chrome: what the client may show of the tabs itself.
const TAB_EXTRAS: NowBrowserTabCaps = NowBrowserTabCaps::STATE
    .union(NowBrowserTabCaps::INDICATORS)
    .union(NowBrowserTabCaps::FULLSCREEN)
    .union(NowBrowserTabCaps::STATUS_TEXT)
    .union(NowBrowserTabCaps::FIND)
    .union(NowBrowserTabCaps::HISTORY)
    .union(NowBrowserTabCaps::OMNIBOX);

const POPUP_CAPS: NowBrowserPopupCaps = NowBrowserPopupCaps::CONTEXT_MENU
    .union(NowBrowserPopupCaps::AUTOFILL)
    .union(NowBrowserPopupCaps::TOOLTIP);
const PICKER_CAPS: NowBrowserPickerCaps = NowBrowserPickerCaps::FILE_OPEN
    .union(NowBrowserPickerCaps::FOLDER)
    .union(NowBrowserPickerCaps::FILE_SAVE)
    .union(NowBrowserPickerCaps::DELIVER_STREAM)
    .union(NowBrowserPickerCaps::WRITE);
const TRANSFER_CAPS: NowBrowserTransferCaps = NowBrowserTransferCaps::IMAGES
    .union(NowBrowserTransferCaps::READ)
    .union(NowBrowserTransferCaps::WRITE)
    .union(NowBrowserTransferCaps::PUSH);
const HANDOFF_CAPS: NowBrowserHandoffCaps = NowBrowserHandoffCaps::EXTERNAL
    .union(NowBrowserHandoffCaps::CLIENT_BROWSER)
    .union(NowBrowserHandoffCaps::OPEN_URL);
const ENV_CAPS: NowBrowserEnvCaps = NowBrowserEnvCaps::APPEARANCE
    .union(NowBrowserEnvCaps::LANGUAGES)
    .union(NowBrowserEnvCaps::IDLE);
const TEXT_CAPS: NowBrowserTextCaps = NowBrowserTextCaps::COMPOSITION;
const NOTIFICATION_CAPS: NowBrowserNotificationCaps = NowBrowserNotificationCaps::SHOW;
const MEDIA_CAPS: NowBrowserMediaCaps = NowBrowserMediaCaps::SESSION;
const CRED_CAPS: NowBrowserCredCaps = NowBrowserCredCaps::PASSWORDS.union(NowBrowserCredCaps::SAVE);

/// IME composition or commit received from the client over `NOW_BROWSER_TEXT_*_MSG`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TextInput {
    Commit(NowBrowserTextCommitMsg),
    Composition(NowBrowserTextCompositionMsg),
}

/// Client environment changes reported over NOW-BROWSER (`EnvUpdate` or initial `Capset.languages`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum EnvChange {
    ColorScheme { dark: bool },
    ReducedMotion(bool),
    Contrast(NowBrowserContrast),
    Languages(String),
    Battery(NowBrowserBatteryInfo),
    Idle(NowBrowserIdleInfo),
    Screens(Vec<NowBrowserScreenInfo>),
}

/// What the client asked to do with a download.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DownloadAction {
    Cancel,
    /// Pause it, or resume it when `false`.
    Pause(bool),
}

/// What became of a prompt handed to the client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Outcome {
    Answered(Answer),
    /// The client did not answer and never will, as the channel closed or the client could not show it: the browser
    /// shows it itself.
    Returned,
}

/// The browser's end of the channel, shared by the CEF thread, which offers prompts, and the RDP thread, which
/// carries them.
#[derive(Clone)]
pub(crate) struct PromptChannel {
    shared: Arc<Mutex<Shared>>,
    /// The generation of the open channel, or 0, which the RDP server checks before a write.
    current: Arc<AtomicU64>,
    /// Generation of the most recently negotiated `Capset`, or `0` before negotiation / after close.
    negotiated: Arc<AtomicU64>,
    permits: Arc<Semaphore>,
    /// The writes the RDP server has not finished; it discards a write nobody awaits.
    writes: Arc<Mutex<Vec<oneshot::Receiver<()>>>>,
    pump: Arc<Pump>,
}

struct Shared {
    /// Whether prompts may go to the client at all.
    client_prompts: bool,
    /// Whether the client may draw the tab strip and toolbar.
    client_chrome: bool,
    /// Tab commands from a client that draws the chrome, not yet applied.
    tab_commands: Vec<NowBrowserTabCommandMsg>,
    /// History requests from a client that shows tabs' history, not yet answered.
    history_requests: Vec<NowBrowserTabHistoryReqMsg>,
    /// Downloads a client that shows downloads asked to cancel, not yet cancelled.
    download_actions: Vec<(u32, DownloadAction)>,
    /// Context menu selections or cancellations from the client (`(cef_menu_id, Option<command_id>)`).
    context_menu_answers: Vec<(u64, Option<i32>)>,
    /// Environment updates reported by the client (appearance / languages).
    env_changes: Vec<EnvChange>,
    /// IME composition and commit messages received from the client.
    text_inputs: Vec<TextInput>,
    /// Client-requested HTTP(S) URLs to open via `NOW_BROWSER_OPEN_URL_MSG`.
    open_urls: Vec<NowBrowserOpenUrlMsg>,
    /// Site permission query requests received from the client.
    site_permissions_requests: Vec<NowBrowserSitePermissionsReqMsg>,
    /// Site permission updates requested by the client.
    site_permission_sets: Vec<NowBrowserSitePermissionSetMsg>,
    /// Omnibox queries received from the client.
    omnibox_queries: Vec<NowBrowserOmniboxQueryMsg>,
    /// Overflow file lists received before `NOW_BROWSER_PICKER_RSP_MSG`.
    picker_files: Vec<NowBrowserPickerFilesMsg>,
    /// Picker responses received from the client.
    picker_rsps: Vec<NowBrowserPickerRspMsg>,
    /// Positioned read responses for DVC Transfer pull streams.
    transfer_read_rsps: Vec<NowBrowserTransferReadRspMsg>,
    /// Positioned write responses for DVC Transfer save streams.
    transfer_write_rsps: Vec<NowBrowserTransferWriteRspMsg>,
    /// Commit responses for DVC Transfer save streams.
    transfer_commit_rsps: Vec<NowBrowserTransferCommitRspMsg>,
    /// Flow-control credit grants for server-pushed DVC download streams.
    transfer_credits: Vec<NowBrowserTransferCreditMsg>,
    /// Client-initiated Transfer stream closes.
    transfer_closes: Vec<NowBrowserTransferCloseMsg>,
    /// Notification interactions reported by the client.
    notification_events: Vec<NowBrowserNotificationEventMsg>,
    /// Media session actions requested by the client.
    media_actions: Vec<NowBrowserMediaActionMsg>,
    /// Credential autofill suggestions reported by the client.
    cred_suggestions: Vec<NowBrowserCredSuggestionsMsg>,
    /// Credential fill responses carrying secret values from the client.
    cred_fill_rsps: Vec<NowBrowserCredFillRspMsg>,
    /// Credential save decisions from the client.
    cred_save_rsps: Vec<NowBrowserCredSaveRspMsg>,
    /// Autofill popup answers `(popup_id, selected_item_id)`.
    autofill_popup_answers: Vec<(u32, Option<u32>)>,
    sender: Option<UnboundedSender<ServerEvent>>,
    generation: u64,
    open: Option<Open>,
    outcomes: Vec<(u64, Outcome)>,
    next_request: u32,
}

struct SentContextMenu {
    cef_id: u64,
    tab: i32,
    /// Maps NOW-BROWSER `item_id` -> CEF `command_id`.
    commands: BTreeMap<u32, i32>,
    show: NowBrowserPopupShowMsg,
}

struct CachedImage {
    image_id: u32,
    width: u16,
    height: u16,
    png: Vec<u8>,
}

struct Open {
    generation: u64,
    channel_id: u32,
    max_message_size: u32,
    max_image_cache_size: u32,
    /// The prompt classes both sides support, empty until the client sent its capabilities.
    caps: NowBrowserPromptCaps,
    /// The prompts the client holds, by request identifier.
    sent: BTreeMap<u32, Sent>,
    /// The tab classes both sides support, empty until the client sent its capabilities.
    tab_caps: NowBrowserTabCaps,
    /// The tab states the client holds, by tab.
    tabs: BTreeMap<u32, NowBrowserTabStateMsg>,
    /// The client asked for every tab state again.
    resync: bool,
    /// The status text the client shows for each tab.
    status: BTreeMap<u32, String>,
    /// The active find result last sent for each tab.
    find_results: BTreeMap<u32, NowBrowserTabFindResultMsg>,
    /// The active fullscreen state last sent for each tab.
    fullscreen: BTreeMap<u32, NowBrowserTabFullscreenMsg>,
    /// The tooltip message last sent for each tab.
    tooltips: BTreeMap<u32, NowBrowserTooltipMsg>,
    /// The active resource indicators last sent for each tab.
    indicators: BTreeMap<u32, (NowBrowserIndicators, NowBrowserOrigin, u32)>,
    /// The active media session snapshot last sent for each tab.
    media_sessions: BTreeMap<u32, NowBrowserMediaSessionMsg>,
    /// Active notifications currently shown on the client, keyed by GUID.
    notifications: BTreeMap<Uuid, NowBrowserNotificationShowMsg>,
    /// The last IME text state sent for each tab.
    text_states: BTreeMap<u32, NowBrowserTextStateMsg>,
    /// The currently outstanding picker request, if any (replayed on RESYNC).
    active_picker: Option<NowBrowserPickerReqMsg>,
    /// The download classes both sides support, empty until the client sent its capabilities.
    download_caps: NowBrowserDownloadCaps,
    /// The download states the client holds, by download.
    downloads: BTreeMap<u32, NowBrowserDownloadStateMsg>,
    /// The finished downloads the client took off its list, which stay off it.
    removed: BTreeSet<u32>,
    /// Negotiated popup, picker, transfer, handoff, environment, text, media, notification and credential capabilities.
    popup_caps: NowBrowserPopupCaps,
    picker_caps: NowBrowserPickerCaps,
    transfer_caps: NowBrowserTransferCaps,
    handoff_caps: NowBrowserHandoffCaps,
    env_caps: NowBrowserEnvCaps,
    text_caps: NowBrowserTextCaps,
    notification_caps: NowBrowserNotificationCaps,
    media_caps: NowBrowserMediaCaps,
    cred_caps: NowBrowserCredCaps,
    /// Negotiated heartbeat interval in seconds (0 disables heartbeats).
    heartbeat_interval_secs: u32,
    last_heartbeat_sent: Instant,
    last_rx: Instant,
    /// Open client-rendered context menus, keyed by `popup_id`.
    popups: BTreeMap<u32, SentContextMenu>,
    /// Open client-rendered autofill popups, keyed by `popup_id`.
    autofill_popups: BTreeMap<u32, NowBrowserPopupShowMsg>,
    /// Cached per-tab favicon images sent to the client, keyed by `tab_id`.
    tab_images: BTreeMap<u32, CachedImage>,
    /// Total encoded PNG bytes currently in `tab_images`.
    image_cache_bytes: usize,
    next_popup: u32,
    next_image: u32,
    next_handoff: u32,
    /// Bytes of a message the client has not finished sending.
    buffer: Vec<u8>,
    /// Reliable outbound control messages waiting for a free `QUEUED_WRITES` permit.
    outbound: VecDeque<NowBrowserMessage>,
    /// Set when the client sent `NOW_CHANNEL_CLOSE_MSG` so `process()` drops `open` and zeroes `current`.
    closed: bool,
}

impl Shared {
    fn clear_inbound(&mut self) {
        self.tab_commands.clear();
        self.history_requests.clear();
        self.download_actions.clear();
        self.env_changes.clear();
        self.text_inputs.clear();
        self.open_urls.clear();
        self.site_permissions_requests.clear();
        self.site_permission_sets.clear();
        self.omnibox_queries.clear();
        self.picker_files.clear();
        self.picker_rsps.clear();
        self.transfer_read_rsps.clear();
        self.transfer_write_rsps.clear();
        self.transfer_commit_rsps.clear();
        self.transfer_credits.clear();
        self.transfer_closes.clear();
        self.notification_events.clear();
        self.media_actions.clear();
        self.cred_suggestions.clear();
        self.cred_fill_rsps.clear();
        self.cred_save_rsps.clear();
        self.autofill_popup_answers.clear();
    }
}

struct Sent {
    id: u64,
    kind: NowBrowserPromptKind,
    request: NowBrowserPromptReqMsg,
}

impl PromptChannel {
    /// A channel that hands prompts to clients when `client_prompts`, and otherwise tells clients it has none for
    /// them, and lets clients draw the tab strip and toolbar when `client_chrome`.
    pub(crate) fn new(client_prompts: bool, client_chrome: bool, pump: Arc<Pump>) -> Self {
        Self {
            shared: Arc::new(Mutex::new(Shared {
                client_prompts,
                client_chrome,
                tab_commands: Vec::new(),
                history_requests: Vec::new(),
                download_actions: Vec::new(),
                context_menu_answers: Vec::new(),
                env_changes: Vec::new(),
                text_inputs: Vec::new(),
                open_urls: Vec::new(),
                site_permissions_requests: Vec::new(),
                site_permission_sets: Vec::new(),
                omnibox_queries: Vec::new(),
                picker_files: Vec::new(),
                picker_rsps: Vec::new(),
                transfer_read_rsps: Vec::new(),
                transfer_write_rsps: Vec::new(),
                transfer_commit_rsps: Vec::new(),
                transfer_credits: Vec::new(),
                transfer_closes: Vec::new(),
                notification_events: Vec::new(),
                media_actions: Vec::new(),
                cred_suggestions: Vec::new(),
                cred_fill_rsps: Vec::new(),
                cred_save_rsps: Vec::new(),
                autofill_popup_answers: Vec::new(),
                sender: None,
                generation: 0,
                open: None,
                outcomes: Vec::new(),
                next_request: 0,
            })),
            current: Arc::new(AtomicU64::new(0)),
            negotiated: Arc::new(AtomicU64::new(0)),
            permits: Arc::new(Semaphore::new(QUEUED_WRITES)),
            writes: Arc::new(Mutex::new(Vec::new())),
            pump,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Shared> {
        self.shared.lock().expect("prompt channel poisoned")
    }

    /// Hands `request` to the client, or returns `false` when the browser must show it itself.
    pub(crate) fn offer(&self, request: &Request, document_id: u32) -> bool {
        let mut shared = self.lock();
        let Shared {
            client_prompts,
            sender,
            open,
            next_request,
            ..
        } = &mut *shared;
        let (true, Some(sender), Some(open)) = (*client_prompts, sender.as_ref(), open.as_mut()) else {
            return false;
        };
        let class = match request.kind {
            Kind::Permission { .. } => NowBrowserPromptCaps::PERMISSION,
            Kind::HttpAuth { .. } => NowBrowserPromptCaps::HTTP_AUTH,
            _ => NowBrowserPromptCaps::JS_DIALOG,
        };
        if !open.caps.contains(class) {
            return false;
        }
        *next_request = next_request.wrapping_add(1) % CLIENT_ALLOCATED_ID;
        if *next_request == 0 {
            *next_request = 1;
        }
        let message = request_message(*next_request, request, document_id);
        let kind = message.kind();
        match self.send(sender, open, NowBrowserMessage::PromptReq(message.clone())) {
            Ok(true) => {
                tracing::info!(id = request.id, request = *next_request, "Prompt handed to the client");
                open.sent.insert(
                    *next_request,
                    Sent {
                        id: request.id,
                        kind,
                        request: message,
                    },
                );
                true
            }
            Ok(false) => false,
            Err(error) => {
                tracing::warn!(%error, "Prompt could not be sent to the client");
                false
            }
        }
    }

    /// Takes prompt `id` back from the client because the page no longer asks it.
    pub(crate) fn withdraw(&self, id: u64, reason: NowBrowserCancelReason) {
        let mut shared = self.lock();
        let Shared { sender, open, .. } = &mut *shared;
        let (Some(sender), Some(open)) = (sender.as_ref(), open.as_mut()) else {
            return;
        };
        let Some(request_id) = open
            .sent
            .iter()
            .find(|(_, sent)| sent.id == id)
            .map(|(&request, _)| request)
        else {
            return;
        };
        open.sent.remove(&request_id);
        let cancel = NowBrowserPromptCancelMsg { request_id, reason };
        if let Err(error) = self.send_or_queue(sender, open, NowBrowserMessage::PromptCancel(cancel)) {
            tracing::debug!(%error, "Prompt cancellation could not be sent to the client");
        }
    }

    /// The prompts the client answered or gave back since the last call.
    pub(crate) fn take_outcomes(&self) -> Vec<(u64, Outcome)> {
        core::mem::take(&mut self.lock().outcomes)
    }

    /// Whether the client draws the tab strip and toolbar.
    pub(crate) fn client_chrome(&self) -> bool {
        self.lock()
            .open
            .as_ref()
            .is_some_and(|open| open.tab_caps.contains(NowBrowserTabCaps::CLIENT_CHROME))
    }

    /// Whether the client follows tab states.
    pub(crate) fn follows_tabs(&self) -> bool {
        self.lock().open.as_ref().is_some_and(|open| !open.tab_caps.is_empty())
    }

    /// The tab commands the client sent since the last call.
    pub(crate) fn take_tab_commands(&self) -> Vec<NowBrowserTabCommandMsg> {
        core::mem::take(&mut self.lock().tab_commands)
    }

    /// Whether the client shows the downloads.
    pub(crate) fn shows_downloads(&self) -> bool {
        self.lock()
            .open
            .as_ref()
            .is_some_and(|open| open.download_caps.contains(NowBrowserDownloadCaps::STATE))
    }

    /// The downloads the client asked to cancel since the last call.
    pub(crate) fn take_download_actions(&self) -> Vec<(u32, DownloadAction)> {
        core::mem::take(&mut self.lock().download_actions)
    }

    /// Brings the client's downloads up to `downloads`, every download the browser lists: those gone go as removed,
    /// and the others whenever they change. What cannot be sent now goes at a later call.
    pub(crate) fn publish_downloads(&self, downloads: &[Listed]) {
        let mut shared = self.lock();
        let Shared { sender, open, .. } = &mut *shared;
        let (Some(sender), Some(open)) = (sender.as_ref(), open.as_mut()) else {
            return;
        };
        if !open.download_caps.contains(NowBrowserDownloadCaps::STATE) {
            return;
        }
        let send = |open: &Open, message: NowBrowserMessage| match self.send(sender, open, message) {
            Ok(sent) => sent,
            Err(error) => {
                tracing::warn!(%error, "Download state could not be sent to the client");
                false
            }
        };
        let gone: Vec<u32> = open
            .downloads
            .keys()
            .copied()
            .filter(|id| !downloads.iter().any(|download| download.id == *id) || open.removed.contains(id))
            .collect();
        for download_id in gone {
            if !send(
                open,
                NowBrowserMessage::DownloadRemoved(NowBrowserDownloadRemovedMsg { download_id }),
            ) {
                return;
            }
            open.downloads.remove(&download_id);
        }
        for download in downloads.iter().filter(|download| !open.removed.contains(&download.id)) {
            let message = download_message(download);
            if open.downloads.get(&download.id) == Some(&message) {
                continue;
            }
            if !send(open, NowBrowserMessage::DownloadState(message.clone())) {
                return;
            }
            open.downloads.insert(download.id, message);
        }
    }

    /// The history requests the client sent since the last call.
    pub(crate) fn take_history_requests(&self) -> Vec<NowBrowserTabHistoryReqMsg> {
        core::mem::take(&mut self.lock().history_requests)
    }

    /// Answers a history request.
    pub(crate) fn answer_history(&self, response: NowBrowserTabHistoryRspMsg) {
        self.send_tab(NowBrowserTabCaps::HISTORY, NowBrowserMessage::TabHistoryRsp(response));
    }

    /// Shows `text` as tab `tab`'s status text on the client, such as a hovered link's target; empty hides it.
    pub(crate) fn status_text(&self, tab: u32, text: &str) {
        let mut shared = self.lock();
        let Shared { sender, open, .. } = &mut *shared;
        let (Some(sender), Some(open)) = (sender.as_ref(), open.as_mut()) else {
            return;
        };
        if !open.tab_caps.contains(NowBrowserTabCaps::STATUS_TEXT)
            || open.status.get(&tab).map_or(text.is_empty(), |shown| shown == text)
        {
            return;
        }
        match self.send(
            sender,
            open,
            NowBrowserMessage::TabStatusText(NowBrowserTabStatusTextMsg::new(tab, text)),
        ) {
            Ok(true) => {
                open.status.insert(tab, text.to_owned());
            }
            Ok(false) => {}
            Err(error) => tracing::debug!(%error, "Status text could not be sent to the client"),
        }
    }

    /// Reports how find in page goes for the client's last Find command.
    pub(crate) fn find_result(&self, result: NowBrowserTabFindResultMsg) {
        let mut shared = self.lock();
        let Shared { sender, open, .. } = &mut *shared;
        let (Some(sender), Some(open)) = (sender.as_ref(), open.as_mut()) else {
            return;
        };
        if !open.tab_caps.contains(NowBrowserTabCaps::FIND) {
            return;
        }
        if result.matches == 0 && result.active_ordinal == 0 {
            open.find_results.remove(&result.tab_id);
        } else {
            open.find_results.insert(result.tab_id, result);
        }
        let _ = self.send_or_queue(sender, open, NowBrowserMessage::TabFindResult(result));
    }

    /// Tells the client that tab `tab`'s page entered or left fullscreen.
    pub(crate) fn fullscreen(&self, tab: u32, document_id: u32, entered: bool, origin: NowBrowserOrigin) {
        let mut shared = self.lock();
        let Shared { sender, open, .. } = &mut *shared;
        let (Some(sender), Some(open)) = (sender.as_ref(), open.as_mut()) else {
            return;
        };
        if !open.tab_caps.contains(NowBrowserTabCaps::FULLSCREEN) {
            return;
        }
        let flags = if entered {
            NowBrowserFullscreenFlags::ENTERED
        } else {
            NowBrowserFullscreenFlags::empty()
        };
        let msg = NowBrowserTabFullscreenMsg::new(
            NowBrowserContext {
                tab_id: tab,
                document_id,
            },
            flags,
            origin,
        );
        if entered {
            open.fullscreen.insert(tab, msg.clone());
        } else {
            open.fullscreen.remove(&tab);
        }
        let _ = self.send_or_queue(sender, open, NowBrowserMessage::TabFullscreen(msg));
    }

    /// Reports active camera, microphone or location usage for `tab`.
    pub(crate) fn publish_indicators(
        &self,
        tab: u32,
        document_id: u32,
        in_use: NowBrowserIndicators,
        origin: NowBrowserOrigin,
    ) {
        let mut shared = self.lock();
        let Shared { sender, open, .. } = &mut *shared;
        let (Some(sender), Some(open)) = (sender.as_ref(), open.as_mut()) else {
            return;
        };
        if !open.tab_caps.contains(NowBrowserTabCaps::INDICATORS) {
            return;
        }
        if open
            .indicators
            .get(&tab)
            .is_some_and(|(prev, prev_origin, _)| *prev == in_use && *prev_origin == origin)
        {
            return;
        }
        if !open.indicators.contains_key(&tab) && in_use.is_empty() {
            return;
        }
        let msg = NowBrowserTabIndicatorsMsg::new(
            NowBrowserContext {
                tab_id: tab,
                document_id,
            },
            in_use,
            origin.clone(),
        );
        if let Ok(true) = self.send_or_queue(sender, open, NowBrowserMessage::TabIndicators(msg)) {
            if in_use.is_empty() {
                open.indicators.remove(&tab);
            } else {
                open.indicators.insert(tab, (in_use, origin, document_id));
            }
        }
    }

    /// Hands a page context menu to the client over `NOW_BROWSER_POPUP_SHOW_MSG` when negotiated.
    pub(crate) fn open_context_menu(&self, request: &ContextMenuRequest, document_id: u32) -> bool {
        let mut shared = self.lock();
        let Shared {
            sender,
            open,
            context_menu_answers,
            ..
        } = &mut *shared;
        let (Some(sender), Some(open)) = (sender.as_ref(), open.as_mut()) else {
            return false;
        };
        if !open.popup_caps.contains(NowBrowserPopupCaps::CONTEXT_MENU) {
            return false;
        }
        // Hide any previous context menu for this tab first.
        let stale: Vec<(u32, u64)> = open
            .popups
            .iter()
            .filter(|(_, menu)| menu.tab == request.tab)
            .map(|(&popup_id, menu)| (popup_id, menu.cef_id))
            .collect();
        for (popup_id, cef_id) in stale {
            open.popups.remove(&popup_id);
            let _ = self.send_or_queue(
                sender,
                open,
                NowBrowserMessage::PopupHide(NowBrowserPopupHideMsg { popup_id }),
            );
            context_menu_answers.push((cef_id, None));
        }
        open.next_popup = open.next_popup.wrapping_add(1) % CLIENT_ALLOCATED_ID;
        if open.next_popup == 0 {
            open.next_popup = 1;
        }
        let popup_id = open.next_popup;
        let mut items = Vec::with_capacity(request.items.len() * 2);
        let mut commands = BTreeMap::new();
        let mut next_item_id: u32 = 1;
        for (index, entry) in request.items.iter().enumerate() {
            if index > 0 && entry.separator_before {
                items.push(NowBrowserPopupItem::separator(next_item_id));
                next_item_id = next_item_id.saturating_add(1);
            }
            let item_id = next_item_id;
            next_item_id = next_item_id.saturating_add(1);
            commands.insert(item_id, entry.command_id);
            items.push(NowBrowserPopupItem {
                item_id,
                parent_id: 0,
                item_type: NowBrowserPopupItemType::COMMAND,
                flags: if entry.enabled {
                    NowBrowserPopupItemFlags::ENABLED
                } else {
                    NowBrowserPopupItemFlags::empty()
                },
                icon: 0,
                label: entry.label.clone(),
                sublabel: String::new(),
                accelerator: String::new(),
            });
        }
        let show = NowBrowserPopupShowMsg::new(
            popup_id,
            NowBrowserContext {
                tab_id: u32::try_from(request.tab).unwrap_or(0),
                document_id,
            },
            NowBrowserPopupKind::CONTEXT_MENU,
            NowBrowserPopupKeyboard::CAPTURE,
            NowBrowserRect::new(request.x, request.y, 0, 0),
            items,
        );
        match self.send_or_queue(sender, open, NowBrowserMessage::PopupShow(show.clone())) {
            Ok(true) => {
                open.popups.insert(
                    popup_id,
                    SentContextMenu {
                        cef_id: request.id,
                        tab: request.tab,
                        commands,
                        show,
                    },
                );
                true
            }
            Ok(false) => false,
            Err(error) => {
                tracing::warn!(%error, "Context menu could not be sent to the client");
                false
            }
        }
    }

    /// Hides any client-rendered context menu open for `tab`.
    pub(crate) fn hide_context_menu(&self, tab: i32) {
        let mut shared = self.lock();
        let Shared {
            sender,
            open,
            context_menu_answers,
            ..
        } = &mut *shared;
        let (Some(sender), Some(open)) = (sender.as_ref(), open.as_mut()) else {
            return;
        };
        let popup_ids: Vec<u32> = open
            .popups
            .iter()
            .filter(|(_, menu)| menu.tab == tab)
            .map(|(&popup_id, _)| popup_id)
            .collect();
        for popup_id in popup_ids {
            if let Some(menu) = open.popups.remove(&popup_id) {
                let _ = self.send_or_queue(
                    sender,
                    open,
                    NowBrowserMessage::PopupHide(NowBrowserPopupHideMsg { popup_id }),
                );
                context_menu_answers.push((menu.cef_id, None));
            }
        }
    }

    /// Context menu selections or cancellations received from the client.
    pub(crate) fn take_context_menu_answers(&self) -> Vec<(u64, Option<i32>)> {
        core::mem::take(&mut self.lock().context_menu_answers)
    }

    /// Sends a tooltip update to the client when `NOW_BROWSER_CAP_POPUP_TOOLTIP` is negotiated.
    pub(crate) fn tooltip(&self, tab: u32, anchor: NowBrowserRect, text: &str) {
        let mut shared = self.lock();
        let Shared { sender, open, .. } = &mut *shared;
        let (Some(sender), Some(open)) = (sender.as_ref(), open.as_mut()) else {
            return;
        };
        if !open.popup_caps.contains(NowBrowserPopupCaps::TOOLTIP)
            || open
                .tooltips
                .get(&tab)
                .map_or(text.is_empty(), |shown| shown.text == text)
        {
            return;
        }
        let msg = NowBrowserTooltipMsg::new(tab, anchor, text);
        if let Ok(true) = self.send(sender, open, NowBrowserMessage::Tooltip(msg.clone())) {
            if text.is_empty() {
                open.tooltips.remove(&tab);
            } else {
                open.tooltips.insert(tab, msg);
            }
        }
    }

    /// Stores or replaces `tab`'s favicon PNG in the client's image cache, returning its `image_id`.
    pub(crate) fn put_tab_favicon(&self, tab: u32, width: u16, height: u16, png: Vec<u8>) -> Option<u32> {
        let mut shared = self.lock();
        let Shared { sender, open, .. } = &mut *shared;
        let (Some(sender), Some(open)) = (sender.as_ref(), open.as_mut()) else {
            return None;
        };
        if !open.transfer_caps.contains(NowBrowserTransferCaps::IMAGES) || open.max_image_cache_size == 0 {
            return None;
        }
        let budget = usize::try_from(open.max_image_cache_size).unwrap_or(0);
        if png.is_empty() || png.len() > budget || png.len() + 64 > usize::try_from(open.max_message_size).unwrap_or(0)
        {
            return None;
        }
        if let Some(existing) = open.tab_images.get(&tab)
            && existing.png == png
            && existing.width == width
            && existing.height == height
        {
            return Some(existing.image_id);
        }
        let image_id = if let Some(existing) = open.tab_images.remove(&tab) {
            open.image_cache_bytes = open.image_cache_bytes.saturating_sub(existing.png.len());
            existing.image_id
        } else {
            open.next_image = open.next_image.wrapping_add(1) % CLIENT_ALLOCATED_ID;
            if open.next_image == 0 {
                open.next_image = 1;
            }
            open.next_image
        };
        while open.image_cache_bytes.saturating_add(png.len()) > budget {
            let Some(&evict_tab) = open.tab_images.keys().next() else {
                break;
            };
            if let Some(evicted) = open.tab_images.remove(&evict_tab) {
                open.image_cache_bytes = open.image_cache_bytes.saturating_sub(evicted.png.len());
                let _ = self.send_or_queue(
                    sender,
                    open,
                    NowBrowserMessage::ImageDelete(NowBrowserImageDeleteMsg {
                        image_id: evicted.image_id,
                    }),
                );
            }
        }
        let put = NowBrowserImagePutMsg::new(image_id, width, height, 100, png.clone());
        match self.send_or_queue(sender, open, NowBrowserMessage::ImagePut(put)) {
            Ok(true) => {
                open.image_cache_bytes = open.image_cache_bytes.saturating_add(png.len());
                open.tab_images.insert(
                    tab,
                    CachedImage {
                        image_id,
                        width,
                        height,
                        png,
                    },
                );
                Some(image_id)
            }
            _ => None,
        }
    }

    /// Returns the cached `NOW_BROWSER_IMAGE_REF` for `tab`'s favicon, or `0` if none.
    pub(crate) fn tab_favicon_id(&self, tab: u32) -> u32 {
        self.lock()
            .open
            .as_ref()
            .and_then(|open| open.tab_images.get(&tab))
            .map_or(0, |img| img.image_id)
    }

    /// Removes a closed tab's cached favicon from the client's image cache.
    pub(crate) fn delete_tab_favicon(&self, tab: u32) {
        let mut shared = self.lock();
        let Shared { sender, open, .. } = &mut *shared;
        let (Some(sender), Some(open)) = (sender.as_ref(), open.as_mut()) else {
            return;
        };
        if let Some(removed) = open.tab_images.remove(&tab) {
            open.image_cache_bytes = open.image_cache_bytes.saturating_sub(removed.png.len());
            let _ = self.send_or_queue(
                sender,
                open,
                NowBrowserMessage::ImageDelete(NowBrowserImageDeleteMsg {
                    image_id: removed.image_id,
                }),
            );
        }
    }

    /// Whether the client negotiated `NOW_BROWSER_CAP_HANDOFF_CLIENT_BROWSER`.
    pub(crate) fn supports_client_browser(&self) -> bool {
        self.lock()
            .open
            .as_ref()
            .is_some_and(|open| open.handoff_caps.contains(NowBrowserHandoffCaps::CLIENT_BROWSER))
    }

    /// Asks the client to open a URL locally (custom scheme via `EXTERNAL_PROTOCOL` or web link via `CLIENT_BROWSER`).
    pub(crate) fn open_external(
        &self,
        tab: u32,
        document_id: u32,
        origin: NowBrowserOrigin,
        kind: NowBrowserExternalKind,
        url: String,
    ) -> bool {
        let mut shared = self.lock();
        let Shared { sender, open, .. } = &mut *shared;
        let (Some(sender), Some(open)) = (sender.as_ref(), open.as_mut()) else {
            return false;
        };
        let required = if kind == NowBrowserExternalKind::CLIENT_BROWSER {
            NowBrowserHandoffCaps::CLIENT_BROWSER
        } else {
            NowBrowserHandoffCaps::EXTERNAL
        };
        if !open.handoff_caps.contains(required) {
            return false;
        }
        open.next_handoff = open.next_handoff.wrapping_add(1) % CLIENT_ALLOCATED_ID;
        if open.next_handoff == 0 {
            open.next_handoff = 1;
        }
        let req = NowBrowserOpenExternalReqMsg::new(
            open.next_handoff,
            NowBrowserContext {
                tab_id: tab,
                document_id,
            },
            kind,
            origin,
            url,
        )
        .with_user_gesture(true);
        matches!(
            self.send_or_queue(sender, open, NowBrowserMessage::OpenExternalReq(req)),
            Ok(true)
        )
    }

    /// Environment changes (appearance / languages) reported by the client since the last call.
    pub(crate) fn take_env_changes(&self) -> Vec<EnvChange> {
        core::mem::take(&mut self.lock().env_changes)
    }

    /// IME composition and commit messages received from the client since the last call.
    pub(crate) fn take_text_inputs(&self) -> Vec<TextInput> {
        core::mem::take(&mut self.lock().text_inputs)
    }

    /// Validated `http:` / `https:` URLs requested by the client via `NOW_BROWSER_OPEN_URL_MSG`.
    pub(crate) fn take_open_urls(&self) -> Vec<NowBrowserOpenUrlMsg> {
        core::mem::take(&mut self.lock().open_urls)
    }

    /// Site permission queries received from the client.
    pub(crate) fn take_site_permissions_requests(&self) -> Vec<NowBrowserSitePermissionsReqMsg> {
        core::mem::take(&mut self.lock().site_permissions_requests)
    }

    /// Site permission updates requested by the client.
    pub(crate) fn take_site_permission_sets(&self) -> Vec<NowBrowserSitePermissionSetMsg> {
        core::mem::take(&mut self.lock().site_permission_sets)
    }

    /// Sends a `NOW_BROWSER_SITE_PERMISSIONS_RSP_MSG` reply (or unsolicited update when `request_id == 0`).
    pub(crate) fn answer_site_permissions(&self, response: NowBrowserSitePermissionsRspMsg) {
        let mut shared = self.lock();
        let Shared { sender, open, .. } = &mut *shared;
        let (Some(sender), Some(open)) = (sender.as_ref(), open.as_mut()) else {
            return;
        };
        if !open.caps.contains(NowBrowserPromptCaps::SITE_PERMISSIONS) {
            return;
        }
        if let Err(error) = self.send_or_queue(sender, open, NowBrowserMessage::SitePermissionsRsp(response)) {
            tracing::debug!(%error, "Site permissions response could not be sent to the client");
        }
    }

    /// Sends periodic `NOW_CHANNEL_HEARTBEAT_MSG` pings according to the negotiated `heartbeatInterval`,
    /// closing the channel if `3 * interval` elapses with no inbound traffic from the client.
    pub(crate) fn tick_heartbeat(&self) {
        let mut shared = self.lock();
        let timed_out = {
            let Shared { sender, open, .. } = &mut *shared;
            let (Some(sender), Some(open)) = (sender.as_ref(), open.as_mut()) else {
                return;
            };
            if open.heartbeat_interval_secs == 0 {
                return;
            }
            let interval = Duration::from_secs(u64::from(open.heartbeat_interval_secs));
            if open.last_rx.elapsed() >= interval.saturating_mul(3) {
                tracing::warn!(
                    idle_secs = open.last_rx.elapsed().as_secs(),
                    "NOW-BROWSER client missed heartbeats; closing browser channel"
                );
                if let Ok(close) = NowChannelCloseMsg::from_error(NowProtoError::Aborted) {
                    let _ = self.send_close_immediate(sender, open.channel_id, close);
                }
                true
            } else {
                if open.last_heartbeat_sent.elapsed() >= interval
                    && let Ok(true) = self.send_or_queue(
                        sender,
                        open,
                        NowBrowserMessage::Heartbeat(NowChannelHeartbeatMsg::default()),
                    )
                {
                    open.last_heartbeat_sent = Instant::now();
                }
                false
            }
        };
        if timed_out && let Some(open) = shared.open.take() {
            self.current.store(0, Ordering::Release);
            self.negotiated.store(0, Ordering::Release);
            shared.clear_inbound();
            let Shared {
                outcomes,
                context_menu_answers,
                ..
            } = &mut *shared;
            return_all(outcomes, context_menu_answers, open);
            drop(shared);
            self.pump.wake();
        }
    }

    /// Returns the active channel generation, or `0` when no browser channel is open.
    #[cfg(test)]
    pub(crate) fn generation(&self) -> u64 {
        self.current.load(Ordering::Acquire)
    }

    /// Returns the post-`Capset` negotiated generation, or `0` before negotiation or after close.
    pub(crate) fn negotiated_generation(&self) -> u64 {
        self.negotiated.load(Ordering::Acquire)
    }

    /// Flushes any queued reliable outbound control messages whose permits have become available.
    pub(crate) fn flush_outbound(&self) {
        let mut shared = self.lock();
        let Shared { sender, open, .. } = &mut *shared;
        let (Some(sender), Some(open)) = (sender.as_ref(), open.as_mut()) else {
            return;
        };
        let _ = self.drain_outbound(sender, open);
    }

    /// Omnibox queries received from the client.
    pub(crate) fn take_omnibox_queries(&self) -> Vec<NowBrowserOmniboxQueryMsg> {
        core::mem::take(&mut self.lock().omnibox_queries)
    }

    /// Answers an omnibox query from the client.
    pub(crate) fn answer_omnibox(&self, result: NowBrowserOmniboxResultMsg) {
        self.send_tab(NowBrowserTabCaps::OMNIBOX, NowBrowserMessage::OmniboxResult(result));
    }

    /// Whether the client supports DVC-native file/folder pickers with Transfer READ streaming.
    pub(crate) fn supports_file_picker(&self, folder: bool) -> bool {
        self.lock().open.as_ref().is_some_and(|open| {
            let kind_cap = if folder {
                NowBrowserPickerCaps::FOLDER
            } else {
                NowBrowserPickerCaps::FILE_OPEN
            };
            open.picker_caps
                .contains(kind_cap | NowBrowserPickerCaps::DELIVER_STREAM)
                && open.transfer_caps.contains(NowBrowserTransferCaps::READ)
        })
    }

    /// Whether the client supports DVC-native file-save pickers with Transfer WRITE streaming.
    pub(crate) fn supports_file_save(&self) -> bool {
        self.lock().open.as_ref().is_some_and(|open| {
            open.picker_caps
                .contains(NowBrowserPickerCaps::FILE_SAVE | NowBrowserPickerCaps::DELIVER_STREAM)
                && open.transfer_caps.contains(NowBrowserTransferCaps::WRITE)
        })
    }

    /// Whether the client accepts server-pushed downloads over Transfer PUSH + CREDIT.
    pub(crate) fn supports_transfer_push(&self) -> bool {
        self.lock()
            .open
            .as_ref()
            .is_some_and(|open| open.transfer_caps.contains(NowBrowserTransferCaps::PUSH))
    }

    /// Whether the client supports password autofill (`0x2C`).
    pub(crate) fn supports_passwords(&self) -> bool {
        self.lock()
            .open
            .as_ref()
            .is_some_and(|open| open.cred_caps.contains(NowBrowserCredCaps::PASSWORDS))
    }

    /// Whether the client supports credential save prompts (`0x2C`).
    pub(crate) fn supports_cred_save(&self) -> bool {
        self.lock()
            .open
            .as_ref()
            .is_some_and(|open| open.cred_caps.contains(NowBrowserCredCaps::SAVE))
    }

    /// Whether the client displays web notifications (`0x27`).
    pub(crate) fn supports_notifications(&self) -> bool {
        self.lock()
            .open
            .as_ref()
            .is_some_and(|open| open.notification_caps.contains(NowBrowserNotificationCaps::SHOW))
    }

    /// Whether the client follows media sessions (`0x29`).
    pub(crate) fn supports_media_session(&self) -> bool {
        self.lock()
            .open
            .as_ref()
            .is_some_and(|open| open.media_caps.contains(NowBrowserMediaCaps::SESSION))
    }

    /// Sends a `NOW_BROWSER_PICKER_REQ_MSG` to the client and remembers it for `RESYNC`.
    pub(crate) fn send_picker_req(&self, req: NowBrowserPickerReqMsg) -> bool {
        let mut shared = self.lock();
        let Shared { sender, open, .. } = &mut *shared;
        let (Some(sender), Some(open)) = (sender.as_ref(), open.as_mut()) else {
            return false;
        };
        let sent = matches!(
            self.send_or_queue(sender, open, NowBrowserMessage::PickerReq(req.clone())),
            Ok(true)
        );
        if sent {
            open.active_picker = Some(req);
        }
        sent
    }

    /// Sends a `NOW_BROWSER_PICKER_CANCEL_MSG` to withdraw an active picker.
    pub(crate) fn send_picker_cancel(&self, picker_id: u32, reason: NowBrowserCancelReason) {
        let mut shared = self.lock();
        let Shared { sender, open, .. } = &mut *shared;
        let (Some(sender), Some(open)) = (sender.as_ref(), open.as_mut()) else {
            return;
        };
        if open.active_picker.as_ref().is_some_and(|p| p.picker_id == picker_id) {
            open.active_picker = None;
        }
        let _ = self.send_or_queue(
            sender,
            open,
            NowBrowserMessage::PickerCancel(NowBrowserPickerCancelMsg { picker_id, reason }),
        );
    }

    /// Sends any Transfer-class outbound message reliably via the outbound queue.
    pub(crate) fn send_transfer_msg(&self, msg: NowBrowserMessage) -> bool {
        let mut shared = self.lock();
        let Shared { sender, open, .. } = &mut *shared;
        let (Some(sender), Some(open)) = (sender.as_ref(), open.as_mut()) else {
            return false;
        };
        matches!(self.send_or_queue(sender, open, msg), Ok(true))
    }

    pub(crate) fn take_transfer_write_rsps(&self) -> Vec<NowBrowserTransferWriteRspMsg> {
        core::mem::take(&mut self.lock().transfer_write_rsps)
    }

    pub(crate) fn take_transfer_commit_rsps(&self) -> Vec<NowBrowserTransferCommitRspMsg> {
        core::mem::take(&mut self.lock().transfer_commit_rsps)
    }

    pub(crate) fn take_transfer_credits(&self) -> Vec<NowBrowserTransferCreditMsg> {
        core::mem::take(&mut self.lock().transfer_credits)
    }

    pub(crate) fn take_transfer_closes(&self) -> Vec<NowBrowserTransferCloseMsg> {
        core::mem::take(&mut self.lock().transfer_closes)
    }

    /// Allocates a server-scoped `popup_id` for a credential autofill popup.
    pub(crate) fn alloc_popup_id(&self) -> Option<u32> {
        let mut shared = self.lock();
        let open = shared.open.as_mut()?;
        if !open.popup_caps.contains(NowBrowserPopupCaps::AUTOFILL) {
            return None;
        }
        open.next_popup = open.next_popup.wrapping_add(1) % CLIENT_ALLOCATED_ID;
        if open.next_popup == 0 {
            open.next_popup = 1;
        }
        Some(open.next_popup)
    }

    /// Displays an autofill popup (`NOW_BROWSER_POPUP_SHOW_MSG`) on the client.
    pub(crate) fn show_autofill_popup(&self, show: NowBrowserPopupShowMsg) -> bool {
        let mut shared = self.lock();
        let Shared { sender, open, .. } = &mut *shared;
        let (Some(sender), Some(open)) = (sender.as_ref(), open.as_mut()) else {
            return false;
        };
        if !open.popup_caps.contains(NowBrowserPopupCaps::AUTOFILL) {
            return false;
        }
        let popup_id = show.popup_id;
        if matches!(
            self.send_or_queue(sender, open, NowBrowserMessage::PopupShow(show.clone())),
            Ok(true)
        ) {
            open.autofill_popups.insert(popup_id, show);
            true
        } else {
            false
        }
    }

    /// Hides an open autofill popup on the client.
    pub(crate) fn hide_autofill_popup(&self, popup_id: u32) {
        let mut shared = self.lock();
        let Shared { sender, open, .. } = &mut *shared;
        let (Some(sender), Some(open)) = (sender.as_ref(), open.as_mut()) else {
            return;
        };
        if open.autofill_popups.remove(&popup_id).is_some() {
            let _ = self.send_or_queue(
                sender,
                open,
                NowBrowserMessage::PopupHide(NowBrowserPopupHideMsg { popup_id }),
            );
        }
    }

    pub(crate) fn take_autofill_popup_answers(&self) -> Vec<(u32, Option<u32>)> {
        core::mem::take(&mut self.lock().autofill_popup_answers)
    }

    pub(crate) fn send_cred_form(&self, msg: NowBrowserCredFormMsg) -> bool {
        let mut shared = self.lock();
        let Shared { sender, open, .. } = &mut *shared;
        let (Some(sender), Some(open)) = (sender.as_ref(), open.as_mut()) else {
            return false;
        };
        if !open.cred_caps.contains(NowBrowserCredCaps::PASSWORDS) {
            return false;
        }
        matches!(self.send_or_queue(sender, open, NowBrowserMessage::CredForm(msg)), Ok(true))
    }

    pub(crate) fn send_cred_fill_req(&self, req: NowBrowserCredFillReqMsg) -> bool {
        let mut shared = self.lock();
        let Shared { sender, open, .. } = &mut *shared;
        let (Some(sender), Some(open)) = (sender.as_ref(), open.as_mut()) else {
            return false;
        };
        if !open.cred_caps.contains(NowBrowserCredCaps::PASSWORDS) {
            return false;
        }
        matches!(
            self.send_or_queue(sender, open, NowBrowserMessage::CredFillReq(req)),
            Ok(true)
        )
    }

    pub(crate) fn send_cred_save_req(&self, req: NowBrowserCredSaveReqMsg) -> bool {
        let mut shared = self.lock();
        let Shared { sender, open, .. } = &mut *shared;
        let (Some(sender), Some(open)) = (sender.as_ref(), open.as_mut()) else {
            return false;
        };
        if !open.cred_caps.contains(NowBrowserCredCaps::SAVE) {
            return false;
        }
        matches!(
            self.send_or_queue(sender, open, NowBrowserMessage::CredSaveReq(req)),
            Ok(true)
        )
    }

    pub(crate) fn take_cred_suggestions(&self) -> Vec<NowBrowserCredSuggestionsMsg> {
        core::mem::take(&mut self.lock().cred_suggestions)
    }

    pub(crate) fn take_cred_fill_rsps(&self) -> Vec<NowBrowserCredFillRspMsg> {
        core::mem::take(&mut self.lock().cred_fill_rsps)
    }

    pub(crate) fn take_cred_save_rsps(&self) -> Vec<NowBrowserCredSaveRspMsg> {
        core::mem::take(&mut self.lock().cred_save_rsps)
    }

    /// Sends a positioned chunk read request on a client-opened Transfer stream.
    pub(crate) fn send_transfer_read_req(&self, req: NowBrowserTransferReadReqMsg) -> bool {
        let mut shared = self.lock();
        let Shared { sender, open, .. } = &mut *shared;
        let (Some(sender), Some(open)) = (sender.as_ref(), open.as_mut()) else {
            return false;
        };
        if !open.transfer_caps.contains(NowBrowserTransferCaps::READ) {
            return false;
        }
        matches!(
            self.send_or_queue(sender, open, NowBrowserMessage::TransferReadReq(req)),
            Ok(true)
        )
    }

    /// Closes a Transfer stream on the client.
    pub(crate) fn send_transfer_close(&self, msg: NowBrowserTransferCloseMsg) {
        let mut shared = self.lock();
        let Shared { sender, open, .. } = &mut *shared;
        let (Some(sender), Some(open)) = (sender.as_ref(), open.as_mut()) else {
            return;
        };
        let _ = self.send_or_queue(sender, open, NowBrowserMessage::TransferClose(msg));
    }

    pub(crate) fn take_picker_files(&self) -> Vec<NowBrowserPickerFilesMsg> {
        core::mem::take(&mut self.lock().picker_files)
    }

    pub(crate) fn take_picker_rsps(&self) -> Vec<NowBrowserPickerRspMsg> {
        core::mem::take(&mut self.lock().picker_rsps)
    }

    pub(crate) fn take_transfer_read_rsps(&self) -> Vec<NowBrowserTransferReadRspMsg> {
        core::mem::take(&mut self.lock().transfer_read_rsps)
    }

    /// Sends a web notification toast to the client when `NotificationCaps::SHOW` is negotiated.
    pub(crate) fn publish_notification(&self, msg: NowBrowserNotificationShowMsg) -> bool {
        let mut shared = self.lock();
        let Shared { sender, open, .. } = &mut *shared;
        let (Some(sender), Some(open)) = (sender.as_ref(), open.as_mut()) else {
            return false;
        };
        if !open.notification_caps.contains(NowBrowserNotificationCaps::SHOW) {
            return false;
        }
        let id = msg.notification_id.as_uuid();
        let sent = matches!(
            self.send_or_queue(sender, open, NowBrowserMessage::NotificationShow(msg.clone())),
            Ok(true)
        );
        if sent {
            open.notifications.insert(id, msg);
            while open.notifications.len() > 32 {
                if let Some(oldest) = open.notifications.keys().next().copied() {
                    open.notifications.remove(&oldest);
                }
            }
        }
        sent
    }

    /// Dismisses a previously shown web notification on the client.
    #[allow(dead_code)]
    pub(crate) fn close_notification(&self, notification_id: NowGuid) {
        let mut shared = self.lock();
        let Shared { sender, open, .. } = &mut *shared;
        let (Some(sender), Some(open)) = (sender.as_ref(), open.as_mut()) else {
            return;
        };
        if !open.notification_caps.contains(NowBrowserNotificationCaps::SHOW) {
            return;
        }
        open.notifications.remove(&notification_id.as_uuid());
        let _ = self.send_or_queue(
            sender,
            open,
            NowBrowserMessage::NotificationClose(NowBrowserNotificationCloseMsg { notification_id }),
        );
    }

    pub(crate) fn take_notification_events(&self) -> Vec<NowBrowserNotificationEventMsg> {
        core::mem::take(&mut self.lock().notification_events)
    }

    /// Publishes a tab's media session metadata when `MediaCaps::SESSION` is negotiated.
    pub(crate) fn publish_media_session(&self, msg: NowBrowserMediaSessionMsg) -> bool {
        let mut shared = self.lock();
        let Shared { sender, open, .. } = &mut *shared;
        let (Some(sender), Some(open)) = (sender.as_ref(), open.as_mut()) else {
            return false;
        };
        if !open.media_caps.contains(NowBrowserMediaCaps::SESSION) {
            return false;
        }
        let tab = msg.tab_id;
        let sent = matches!(
            self.send_or_queue(sender, open, NowBrowserMessage::MediaSession(msg.clone())),
            Ok(true)
        );
        if sent {
            open.media_sessions.insert(tab, msg);
        }
        sent
    }

    /// Clears a tab's active media session on the client.
    pub(crate) fn clear_media_session(&self, tab_id: u32) {
        let mut shared = self.lock();
        let Shared { sender, open, .. } = &mut *shared;
        let (Some(sender), Some(open)) = (sender.as_ref(), open.as_mut()) else {
            return;
        };
        if !open.media_caps.contains(NowBrowserMediaCaps::SESSION) {
            return;
        }
        open.media_sessions.remove(&tab_id);
        let _ = self.send_or_queue(
            sender,
            open,
            NowBrowserMessage::MediaCleared(NowBrowserMediaClearedMsg { tab_id }),
        );
    }

    pub(crate) fn take_media_actions(&self) -> Vec<NowBrowserMediaActionMsg> {
        core::mem::take(&mut self.lock().media_actions)
    }

    /// Publishes an updated editable-field / IME caret state for a tab when `COMPOSITION` is negotiated.
    pub(crate) fn publish_text_state(&self, state: NowBrowserTextStateMsg) {
        let mut shared = self.lock();
        let Shared { sender, open, .. } = &mut *shared;
        let (Some(sender), Some(open)) = (sender.as_ref(), open.as_mut()) else {
            return;
        };
        if !open.text_caps.contains(NowBrowserTextCaps::COMPOSITION) {
            return;
        }
        let tab = state.context.tab_id;
        if open.text_states.get(&tab) == Some(&state) {
            return;
        }
        if let Ok(true) = self.send(sender, open, NowBrowserMessage::TextState(state.clone())) {
            open.text_states.insert(tab, state);
        }
    }

    fn send_tab(&self, capability: NowBrowserTabCaps, message: NowBrowserMessage) {
        let mut shared = self.lock();
        let Shared { sender, open, .. } = &mut *shared;
        let (Some(sender), Some(open)) = (sender.as_ref(), open.as_mut()) else {
            return;
        };
        if !open.tab_caps.contains(capability) {
            return;
        }
        if let Err(error) = self.send_or_queue(sender, open, message) {
            tracing::debug!(%error, "Tab message could not be sent to the client");
        }
    }

    /// Brings the client's tabs up to `tabs`, the state of every tab: closed tabs go as closed, new ones whole, and
    /// the others with the fields that changed. What cannot be sent now goes at a later call.
    pub(crate) fn publish_tabs(&self, tabs: &[NowBrowserTabStateMsg]) {
        let mut shared = self.lock();
        let Shared { sender, open, .. } = &mut *shared;
        let (Some(sender), Some(open)) = (sender.as_ref(), open.as_mut()) else {
            return;
        };
        if open.tab_caps.is_empty() {
            return;
        }
        if let Err(error) = self.drain_outbound(sender, open) {
            tracing::warn!(%error, "Queued control messages could not be flushed");
            return;
        }
        if open.resync {
            if !matches!(self.send_or_queue(sender, open, NowBrowserMessage::Resync(NowBrowserResyncMsg)), Ok(true)) {
                return;
            }
            open.resync = false;
            open.tabs.clear();
            // Per NOW-BROWSER RESYNC rules:
            // 1. Both sides treat the image cache as empty from the server's RESYNC on; resend every referenced
            //    image BEFORE any tab, popup, prompt, notification, or media message referencing it.
            let mut replay: Vec<NowBrowserMessage> = open
                .tab_images
                .values()
                .map(|image| {
                    NowBrowserMessage::ImagePut(NowBrowserImagePutMsg::new(
                        image.image_id,
                        image.width,
                        image.height,
                        100,
                        image.png.clone(),
                    ))
                })
                .collect();
            // 2. Replay all current tabs (full fields) right after ImagePut.
            for tab in tabs {
                let mut msg = tab.clone();
                msg.changed = NowBrowserTabChanged::all();
                replay.push(NowBrowserMessage::TabState(msg));
                open.tabs.insert(tab.context.tab_id, tab.clone());
            }
            // 3. Replay active indicators, fullscreen, non-empty status text, find results, tooltips, media sessions,
            //    downloads, notifications, focused text states, open popups, outstanding prompts, and outstanding
            //    pickers (preserving buffered picker_files per spec).
            for (&tab_id, (in_use, origin, doc_id)) in &open.indicators {
                if !in_use.is_empty() {
                    replay.push(NowBrowserMessage::TabIndicators(NowBrowserTabIndicatorsMsg::new(
                        NowBrowserContext {
                            tab_id,
                            document_id: *doc_id,
                        },
                        *in_use,
                        origin.clone(),
                    )));
                }
            }
            for fs in open.fullscreen.values() {
                replay.push(NowBrowserMessage::TabFullscreen(fs.clone()));
            }
            for (&tab_id, text) in &open.status {
                if !text.is_empty() {
                    replay.push(NowBrowserMessage::TabStatusText(NowBrowserTabStatusTextMsg::new(
                        tab_id, text,
                    )));
                }
            }
            for find in open.find_results.values() {
                replay.push(NowBrowserMessage::TabFindResult(*find));
            }
            for tip in open.tooltips.values() {
                if !tip.text.is_empty() {
                    replay.push(NowBrowserMessage::Tooltip(tip.clone()));
                }
            }
            for media in open.media_sessions.values() {
                replay.push(NowBrowserMessage::MediaSession(media.clone()));
            }
            for dl in open.downloads.values() {
                replay.push(NowBrowserMessage::DownloadState(dl.clone()));
            }
            for notif in open.notifications.values() {
                replay.push(NowBrowserMessage::NotificationShow(notif.clone()));
            }
            for text_state in open.text_states.values() {
                replay.push(NowBrowserMessage::TextState(text_state.clone()));
            }
            for menu in open.popups.values() {
                replay.push(NowBrowserMessage::PopupShow(menu.show.clone()));
            }
            for popup in open.autofill_popups.values() {
                replay.push(NowBrowserMessage::PopupShow(popup.clone()));
            }
            for sent in open.sent.values() {
                replay.push(NowBrowserMessage::PromptReq(sent.request.clone()));
            }
            if let Some(picker) = &open.active_picker {
                replay.push(NowBrowserMessage::PickerReq(picker.clone()));
            }
            for msg in replay {
                let _ = self.send_or_queue(sender, open, msg);
            }
            return;
        }
        if !open.outbound.is_empty() {
            // Let queued RESYNC / ImagePut messages go out before TabState references them.
            return;
        }
        let send = |open: &Open, message: NowBrowserMessage| match self.send(sender, open, message) {
            Ok(sent) => sent,
            Err(error) => {
                tracing::warn!(%error, "Tab state could not be sent to the client");
                false
            }
        };
        let closed: Vec<u32> = open
            .tabs
            .keys()
            .copied()
            .filter(|id| !tabs.iter().any(|tab| tab.context.tab_id == *id))
            .collect();
        for tab_id in closed {
            if !send(open, NowBrowserMessage::TabClosed(NowBrowserTabClosedMsg { tab_id })) {
                return;
            }
            open.tabs.remove(&tab_id);
        }
        for tab in tabs {
            let changed = match open.tabs.get(&tab.context.tab_id) {
                Some(previous) => tab.changes_since(previous),
                None => NowBrowserTabChanged::all(),
            };
            if changed.is_empty() {
                continue;
            }
            let mut message = tab.clone();
            message.changed = changed;
            if !send(open, NowBrowserMessage::TabState(message)) {
                return;
            }
            open.tabs.insert(tab.context.tab_id, tab.clone());
        }
    }

    /// Gives every prompt back to the browser, as the client is gone.
    pub(crate) fn disconnected(&self) {
        let mut shared = self.lock();
        shared.clear_inbound();
        if let Some(open) = shared.open.take() {
            self.current.store(0, Ordering::Release);
            self.negotiated.store(0, Ordering::Release);
            let Shared {
                outcomes,
                context_menu_answers,
                ..
            } = &mut *shared;
            return_all(outcomes, context_menu_answers, open);
            drop(shared);
            self.pump.wake();
        }
    }

    /// Sends a final `NOW_CHANNEL_CLOSE_MSG` directly to the RDP task without gating on `current == generation` or
    /// `QUEUED_WRITES`, so teardown immediately afterward does not drop the close frame before it reaches the wire.
    fn send_close_immediate(
        &self,
        sender: &UnboundedSender<ServerEvent>,
        channel_id: u32,
        close: NowChannelCloseMsg<'static>,
    ) -> anyhow::Result<()> {
        let bytes = now_core::encode_vec(&NowBrowserMessage::Close(close))
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        let messages = encode_dvc_messages(channel_id, vec![Box::new(Raw(bytes))], ChannelFlags::SHOW_PROTOCOL)?;
        let batch = DvcMessageBatch::try_new(channel_id, messages)?;
        let (completion, written) = oneshot::channel();
        let permit = Arc::new(Semaphore::new(1))
            .try_acquire_owned()
            .expect("fresh semaphore has one permit");
        sender
            .send(ServerEvent::DynamicChannelWithCompletion {
                batch,
                completion,
                permit,
                is_current: Box::new(|| true),
            })
            .map_err(|_| anyhow::anyhow!("the RDP server stopped"))?;
        let mut writes = self.writes.lock().expect("prompt writes poisoned");
        writes.retain_mut(|write| matches!(write.try_recv(), Err(oneshot::error::TryRecvError::Empty)));
        writes.push(written);
        Ok(())
    }

    /// Drains previously buffered reliable control messages while permits are available.
    fn drain_outbound(&self, sender: &UnboundedSender<ServerEvent>, open: &mut Open) -> anyhow::Result<bool> {
        while let Some(front) = open.outbound.front() {
            match self.send(sender, open, front.clone())? {
                true => {
                    open.outbound.pop_front();
                }
                false => return Ok(false),
            }
        }
        Ok(true)
    }

    /// Sends `message` immediately when permits are free, or buffers it in `open.outbound` so critical control
    /// traffic (cancels, picker reads/closes, fullscreen exit, resync images) is not dropped under burst load.
    fn send_or_queue(
        &self,
        sender: &UnboundedSender<ServerEvent>,
        open: &mut Open,
        message: NowBrowserMessage,
    ) -> anyhow::Result<bool> {
        if self.drain_outbound(sender, open)? && self.send(sender, open, message.clone())? {
            return Ok(true);
        }
        if open.outbound.len() >= MAX_OUTBOUND_QUEUE {
            tracing::warn!(
                queued = open.outbound.len(),
                "NOW-BROWSER outbound control queue full; dropping message"
            );
            return Ok(false);
        }
        open.outbound.push_back(message);
        Ok(true)
    }

    /// Queues `message` for the client; `false` when too many writes are pending.
    fn send(
        &self,
        sender: &UnboundedSender<ServerEvent>,
        open: &Open,
        message: NowBrowserMessage,
    ) -> anyhow::Result<bool> {
        let Ok(permit) = Arc::clone(&self.permits).try_acquire_owned() else {
            return Ok(false);
        };
        let bytes = now_core::encode_vec(&message).map_err(|error| anyhow::anyhow!("{error}"))?;
        let messages = encode_dvc_messages(open.channel_id, vec![Box::new(Raw(bytes))], ChannelFlags::SHOW_PROTOCOL)?;
        let batch = DvcMessageBatch::try_new(open.channel_id, messages)?;
        let (completion, written) = oneshot::channel();
        let current = Arc::clone(&self.current);
        let generation = open.generation;
        sender
            .send(ServerEvent::DynamicChannelWithCompletion {
                batch,
                completion,
                permit,
                is_current: Box::new(move || current.load(Ordering::Acquire) == generation),
            })
            .map_err(|_| anyhow::anyhow!("the RDP server stopped"))?;
        let mut writes = self.writes.lock().expect("prompt writes poisoned");
        writes.retain_mut(|write| matches!(write.try_recv(), Err(oneshot::error::TryRecvError::Empty)));
        writes.push(written);
        Ok(true)
    }
}

/// The state message of `download`.
fn download_message(download: &Listed) -> NowBrowserDownloadStateMsg {
    let origin = if download.origin.is_empty() {
        NowBrowserOrigin::new(NowBrowserOrigin::OPAQUE, "")
    } else {
        NowBrowserOrigin::new(download.origin.as_str(), display_origin(&download.origin))
    };
    let mut message = NowBrowserDownloadStateMsg::new(download.id, download.name.as_str(), origin);
    message.state = match download.progress {
        Progress::Waiting => NowBrowserDownloadState::WAITING,
        Progress::Running => NowBrowserDownloadState::IN_PROGRESS,
        Progress::Paused => NowBrowserDownloadState::PAUSED,
        Progress::Complete => NowBrowserDownloadState::COMPLETE,
        Progress::Failed => NowBrowserDownloadState::FAILED,
        Progress::Cancelled => NowBrowserDownloadState::CANCELLED,
    };
    message.received = download.received;
    message.total = download.total.unwrap_or(NowBrowserDownloadStateMsg::UNKNOWN_TOTAL);
    message
}

fn return_all(outcomes: &mut Vec<(u64, Outcome)>, context_menu_answers: &mut Vec<(u64, Option<i32>)>, open: Open) {
    for sent in open.sent.into_values() {
        outcomes.push((sent.id, Outcome::Returned));
    }
    for menu in open.popups.into_values() {
        context_menu_answers.push((menu.cef_id, None));
    }
}

fn clear_open_capabilities(
    open: &mut Open,
    outcomes: &mut Vec<(u64, Outcome)>,
    context_menu_answers: &mut Vec<(u64, Option<i32>)>,
) {
    open.caps = NowBrowserPromptCaps::empty();
    open.tab_caps = NowBrowserTabCaps::empty();
    open.tabs.clear();
    open.status.clear();
    open.find_results.clear();
    open.fullscreen.clear();
    open.tooltips.clear();
    open.indicators.clear();
    open.media_sessions.clear();
    open.notifications.clear();
    open.text_states.clear();
    open.active_picker = None;
    open.download_caps = NowBrowserDownloadCaps::empty();
    open.downloads.clear();
    open.popup_caps = NowBrowserPopupCaps::empty();
    open.picker_caps = NowBrowserPickerCaps::empty();
    open.transfer_caps = NowBrowserTransferCaps::empty();
    open.handoff_caps = NowBrowserHandoffCaps::empty();
    open.env_caps = NowBrowserEnvCaps::empty();
    open.text_caps = NowBrowserTextCaps::empty();
    open.notification_caps = NowBrowserNotificationCaps::empty();
    open.media_caps = NowBrowserMediaCaps::empty();
    open.cred_caps = NowBrowserCredCaps::empty();
    open.heartbeat_interval_secs = 0;
    open.tab_images.clear();
    open.image_cache_bytes = 0;
    open.autofill_popups.clear();
    for (_, sent) in core::mem::take(&mut open.sent) {
        outcomes.push((sent.id, Outcome::Returned));
    }
    for (_, menu) in core::mem::take(&mut open.popups) {
        context_menu_answers.push((menu.cef_id, None));
    }
}

impl ServerEventSender for PromptChannel {
    fn set_sender(&mut self, sender: UnboundedSender<ServerEvent>) {
        self.lock().sender = Some(sender);
    }
}

impl DynamicChannelFactory for PromptChannel {
    fn attach(&self, channels: DrdynvcServer) -> DrdynvcServer {
        let generation = {
            let mut shared = self.lock();
            shared.generation = shared.generation.wrapping_add(1).max(1);
            shared.generation
        };
        channels.with_dynamic_channel(Processor {
            channel: self.clone(),
            generation,
        })
    }
}

struct Processor {
    channel: PromptChannel,
    generation: u64,
}

impl_as_any!(Processor);

impl Processor {
    /// Applies one message from the client and returns the replies.
    fn handle(&self, open: &mut Open, shared: Handling<'_>, message: NowBrowserMessage) -> Vec<NowBrowserMessage> {
        let Handling {
            outcomes,
            tab_commands,
            history_requests,
            download_actions,
            context_menu_answers,
            env_changes,
            text_inputs,
            open_urls,
            site_permissions_requests,
            site_permission_sets,
            omnibox_queries,
            picker_files,
            picker_rsps,
            transfer_read_rsps,
            transfer_write_rsps,
            transfer_commit_rsps,
            transfer_credits,
            transfer_closes,
            notification_events,
            media_actions,
            cred_suggestions,
            cred_fill_rsps,
            cred_save_rsps,
            autofill_popup_answers,
            client_prompts,
            client_chrome,
        } = shared;
        open.last_rx = Instant::now();
        match message {
            NowBrowserMessage::Capset(client) => {
                let caps = if client_prompts {
                    NowBrowserPromptCaps::PERMISSION
                        | NowBrowserPromptCaps::JS_DIALOG
                        | NowBrowserPromptCaps::HTTP_AUTH
                        | NowBrowserPromptCaps::SITE_PERMISSIONS
                } else {
                    NowBrowserPromptCaps::empty()
                };
                let tab_caps = if client_chrome {
                    NowBrowserTabCaps::CLIENT_CHROME | TAB_EXTRAS
                } else {
                    TAB_EXTRAS
                };
                let mut server =
                    NowBrowserCapsetMsg::new(concat!("ironrdp-browser ", env!("DEVOLUTIONS_BROWSER_BUILD_VERSION")))
                        .with_prompt_caps(caps)
                        .with_tab_caps(tab_caps)
                        .with_download_caps(NowBrowserDownloadCaps::STATE)
                        .with_popup_caps(POPUP_CAPS)
                        .with_picker_caps(PICKER_CAPS)
                        .with_transfer_caps(TRANSFER_CAPS)
                        .with_handoff_caps(HANDOFF_CAPS)
                        .with_env_caps(ENV_CAPS)
                        .with_text_caps(TEXT_CAPS)
                        .with_notification_caps(NOTIFICATION_CAPS)
                        .with_media_caps(MEDIA_CAPS)
                        .with_cred_caps(CRED_CAPS)
                        .with_max_image_cache_size(SERVER_MAX_IMAGE_CACHE_SIZE);
                server.heartbeat_interval = Some(SERVER_HEARTBEAT_INTERVAL_SECS);
                let reply = match client.negotiate(&server) {
                    Ok(reply) => reply,
                    Err(error) => {
                        // The client speaks another major version: close instead of replying, so its
                        // prompts stay in the bottom bar.
                        tracing::warn!(
                            client = %client.client_name,
                            version = client.version_major,
                            "Client speaks an incompatible browser channel version"
                        );
                        clear_open_capabilities(open, outcomes, context_menu_answers);
                        return NowChannelCloseMsg::from_error(error)
                            .map(|close| vec![NowBrowserMessage::Close(close)])
                            .unwrap_or_default();
                    }
                };
                open.max_message_size = reply.max_message_size;
                open.max_image_cache_size = reply.max_image_cache_size;
                open.caps = reply.prompt_caps();
                open.tab_caps = reply.tab_caps();
                open.tabs.clear();
                open.status.clear();
                open.find_results.clear();
                open.fullscreen.clear();
                open.tooltips.clear();
                open.indicators.clear();
                open.media_sessions.clear();
                open.notifications.clear();
                open.text_states.clear();
                open.active_picker = None;
                open.autofill_popups.clear();
                open.download_caps = reply.download_caps();
                open.downloads.clear();
                open.popup_caps = reply.popup_caps();
                open.picker_caps = reply.picker_caps();
                open.transfer_caps = reply.transfer_caps();
                open.handoff_caps = reply.handoff_caps();
                open.env_caps = reply.env_caps();
                open.text_caps = reply.text_caps();
                open.notification_caps = reply.notification_caps();
                open.media_caps = reply.media_caps();
                open.cred_caps = reply.cred_caps();
                open.heartbeat_interval_secs = reply.heartbeat_interval.unwrap_or(60);
                open.last_heartbeat_sent = Instant::now();
                open.last_rx = Instant::now();
                open.tab_images.clear();
                open.image_cache_bytes = 0;
                self.channel.negotiated.store(open.generation, Ordering::Release);
                if !client.languages.is_empty() {
                    env_changes.push(EnvChange::Languages(client.languages.clone()));
                }
                tracing::info!(
                    client = %client.client_name,
                    prompts = ?open.caps,
                    tabs = ?open.tab_caps,
                    downloads = ?open.download_caps,
                    popups = ?open.popup_caps,
                    transfer = ?open.transfer_caps,
                    handoff = ?open.handoff_caps,
                    env = ?open.env_caps,
                    text = ?open.text_caps,
                    notifications = ?open.notification_caps,
                    media = ?open.media_caps,
                    cred = ?open.cred_caps,
                    "Client joined the browser channel"
                );
                if open.tab_caps.contains(NowBrowserTabCaps::CLIENT_CHROME) {
                    tracing::info!("Client draws the chrome");
                } else if client.tab_caps().contains(NowBrowserTabCaps::CLIENT_CHROME) {
                    tracing::info!("Server draws the chrome: --client-chrome=false");
                }
                vec![NowBrowserMessage::Capset(reply)]
            }
            NowBrowserMessage::PromptRsp(response) => {
                if let Some(sent) = open.sent.remove(&response.request_id()) {
                    let outcome = outcome(&response, sent.kind);
                    tracing::info!(id = sent.id, ?outcome, "Client answered a prompt");
                    outcomes.push((sent.id, outcome));
                }
                Vec::new()
            }
            NowBrowserMessage::SitePermissionsReq(request) => {
                if open.caps.contains(NowBrowserPromptCaps::SITE_PERMISSIONS) {
                    site_permissions_requests.push(request);
                }
                Vec::new()
            }
            NowBrowserMessage::SitePermissionSet(update) => {
                if open.caps.contains(NowBrowserPromptCaps::SITE_PERMISSIONS) {
                    site_permission_sets.push(update);
                }
                Vec::new()
            }
            NowBrowserMessage::PopupRsp(response) => {
                if let Some(menu) = open.popups.remove(&response.popup_id) {
                    let chosen = if response.cancelled {
                        None
                    } else {
                        response
                            .selected
                            .first()
                            .and_then(|item_id| menu.commands.get(item_id).copied())
                    };
                    context_menu_answers.push((menu.cef_id, chosen));
                } else if open.autofill_popups.remove(&response.popup_id).is_some() {
                    let selected = if response.cancelled {
                        None
                    } else {
                        response.selected.first().copied()
                    };
                    autofill_popup_answers.push((response.popup_id, selected));
                }
                Vec::new()
            }
            NowBrowserMessage::EnvUpdate(update) => {
                for property in &update.properties {
                    if open.env_caps.contains(NowBrowserEnvCaps::APPEARANCE) {
                        if let Some(scheme) = property.as_color_scheme() {
                            env_changes.push(EnvChange::ColorScheme {
                                dark: scheme == NowBrowserColorScheme::DARK,
                            });
                            continue;
                        }
                        if let Some(reduced) = property.as_reduced_motion() {
                            env_changes.push(EnvChange::ReducedMotion(reduced));
                            continue;
                        }
                        if let Some(contrast) = property.as_contrast() {
                            env_changes.push(EnvChange::Contrast(contrast));
                            continue;
                        }
                    }
                    if open.env_caps.contains(NowBrowserEnvCaps::LANGUAGES)
                        && let Some(Ok(languages)) = property.as_content_languages()
                    {
                        env_changes.push(EnvChange::Languages(languages));
                        continue;
                    }
                    if open.env_caps.contains(NowBrowserEnvCaps::POWER)
                        && let Some(Ok(battery)) = property.as_battery()
                    {
                        env_changes.push(EnvChange::Battery(battery));
                        continue;
                    }
                    if open.env_caps.contains(NowBrowserEnvCaps::IDLE)
                        && let Some(Ok(idle)) = property.as_idle()
                    {
                        env_changes.push(EnvChange::Idle(idle));
                        continue;
                    }
                    if open.env_caps.contains(NowBrowserEnvCaps::SCREENS)
                        && let Some(Ok(screens)) = property.as_screens()
                    {
                        env_changes.push(EnvChange::Screens(screens));
                    }
                }
                Vec::new()
            }
            NowBrowserMessage::OpenUrl(open_url) => {
                if open.handoff_caps.contains(NowBrowserHandoffCaps::OPEN_URL) && is_http_or_https_url(&open_url.url) {
                    open_urls.push(open_url);
                } else {
                    tracing::warn!(url = %open_url.url, "Rejected NOW_BROWSER_OPEN_URL_MSG");
                }
                Vec::new()
            }
            NowBrowserMessage::OpenExternalRsp(response) => {
                tracing::info!(
                    request = response.request_id(),
                    decision = ?response.decision(),
                    status = ?response.to_result(),
                    "Client answered an external URL handoff request"
                );
                Vec::new()
            }
            NowBrowserMessage::TextCommit(commit) => {
                if open.text_caps.contains(NowBrowserTextCaps::COMPOSITION) {
                    text_inputs.push(TextInput::Commit(commit));
                }
                Vec::new()
            }
            NowBrowserMessage::TextComposition(composition) => {
                if open.text_caps.contains(NowBrowserTextCaps::COMPOSITION) {
                    text_inputs.push(TextInput::Composition(composition));
                }
                Vec::new()
            }
            NowBrowserMessage::NotificationEvent(ev) => {
                tracing::debug!(
                    id = %ev.notification_id,
                    event = ev.event.0,
                    action_index = ev.action_index,
                    "Client reported a notification event"
                );
                if ev.event == NowBrowserNotificationEventKind::CLOSED {
                    open.notifications.remove(&ev.notification_id.as_uuid());
                }
                notification_events.push(ev);
                Vec::new()
            }
            NowBrowserMessage::MediaAction(action) => {
                if open.media_caps.contains(NowBrowserMediaCaps::SESSION) {
                    media_actions.push(action);
                }
                Vec::new()
            }
            NowBrowserMessage::OmniboxQuery(query) => {
                if open.tab_caps.contains(NowBrowserTabCaps::OMNIBOX) {
                    omnibox_queries.push(query);
                }
                Vec::new()
            }
            NowBrowserMessage::PickerFiles(files) => {
                if !open.picker_caps.is_empty() {
                    picker_files.push(files);
                }
                Vec::new()
            }
            NowBrowserMessage::PickerRsp(rsp) => {
                if !open.picker_caps.is_empty() {
                    if open.active_picker.as_ref().is_some_and(|p| p.picker_id == rsp.picker_id()) {
                        open.active_picker = None;
                    }
                    picker_rsps.push(rsp);
                }
                Vec::new()
            }
            NowBrowserMessage::TransferOpen(open_msg) => {
                tracing::debug!(
                    stream = open_msg.stream_id,
                    purpose = open_msg.purpose.0,
                    size = open_msg.size,
                    name = %open_msg.name,
                    "Client opened a transfer stream"
                );
                Vec::new()
            }
            NowBrowserMessage::TransferReadRsp(rsp) => {
                if open.transfer_caps.contains(NowBrowserTransferCaps::READ) {
                    transfer_read_rsps.push(rsp);
                }
                Vec::new()
            }
            NowBrowserMessage::TransferWriteRsp(rsp) => {
                if open.transfer_caps.contains(NowBrowserTransferCaps::WRITE) {
                    transfer_write_rsps.push(rsp);
                }
                Vec::new()
            }
            NowBrowserMessage::TransferCommitRsp(rsp) => {
                if open.transfer_caps.contains(NowBrowserTransferCaps::WRITE) {
                    transfer_commit_rsps.push(rsp);
                }
                Vec::new()
            }
            NowBrowserMessage::TransferCredit(credit) => {
                if open.transfer_caps.contains(NowBrowserTransferCaps::PUSH) {
                    transfer_credits.push(credit);
                }
                Vec::new()
            }
            NowBrowserMessage::TransferClose(close) => {
                transfer_closes.push(close);
                Vec::new()
            }
            NowBrowserMessage::CredSuggestions(msg) => {
                if open.cred_caps.contains(NowBrowserCredCaps::PASSWORDS) {
                    cred_suggestions.push(msg);
                }
                Vec::new()
            }
            NowBrowserMessage::CredFillRsp(rsp) => {
                if open.cred_caps.contains(NowBrowserCredCaps::PASSWORDS) {
                    cred_fill_rsps.push(rsp);
                }
                Vec::new()
            }
            NowBrowserMessage::CredSaveRsp(rsp) => {
                if open.cred_caps.contains(NowBrowserCredCaps::SAVE) {
                    cred_save_rsps.push(rsp);
                }
                Vec::new()
            }
            NowBrowserMessage::TabCommand(command) => {
                // Without client chrome, find and fullscreen exit are the only commands that apply.
                let finding = matches!(
                    command.command,
                    NowBrowserTabCommand::FIND | NowBrowserTabCommand::STOP_FINDING
                ) && open.tab_caps.contains(NowBrowserTabCaps::FIND);
                let exiting_fullscreen = command.command == NowBrowserTabCommand::EXIT_FULLSCREEN
                    && open.tab_caps.contains(NowBrowserTabCaps::FULLSCREEN);
                if finding || exiting_fullscreen || open.tab_caps.contains(NowBrowserTabCaps::CLIENT_CHROME) {
                    tab_commands.push(command);
                }
                Vec::new()
            }
            NowBrowserMessage::DownloadAction(action) => {
                let listed = open.downloads.get(&action.download_id).map(|download| download.state);
                match (action.action, listed) {
                    (NowBrowserDownloadAction::CANCEL, Some(state))
                        if state == NowBrowserDownloadState::IN_PROGRESS
                            || state == NowBrowserDownloadState::PAUSED
                            || state == NowBrowserDownloadState::WAITING =>
                    {
                        download_actions.push((action.download_id, DownloadAction::Cancel));
                    }
                    (NowBrowserDownloadAction::PAUSE, Some(NowBrowserDownloadState::IN_PROGRESS)) => {
                        download_actions.push((action.download_id, DownloadAction::Pause(true)));
                    }
                    (NowBrowserDownloadAction::RESUME, Some(NowBrowserDownloadState::PAUSED)) => {
                        download_actions.push((action.download_id, DownloadAction::Pause(false)));
                    }
                    (NowBrowserDownloadAction::REMOVE, Some(state))
                        if state != NowBrowserDownloadState::IN_PROGRESS
                            && state != NowBrowserDownloadState::PAUSED
                            && state != NowBrowserDownloadState::WAITING =>
                    {
                        // The next publication sends it as removed.
                        open.removed.insert(action.download_id);
                    }
                    _ => tracing::debug!(
                        download = action.download_id,
                        action = action.action.0,
                        "Ignored download action"
                    ),
                }
                Vec::new()
            }
            NowBrowserMessage::TabHistoryReq(request) => {
                if open.tab_caps.contains(NowBrowserTabCaps::HISTORY) {
                    history_requests.push(request);
                }
                Vec::new()
            }
            NowBrowserMessage::Resync(_) => {
                open.resync = true;
                Vec::new()
            }
            NowBrowserMessage::Heartbeat(_) => {
                // `open.last_rx` was already updated for this message; do not echo back or both peers ping-pong.
                Vec::new()
            }
            NowBrowserMessage::Close(_) => {
                clear_open_capabilities(open, outcomes, context_menu_answers);
                open.closed = true;
                Vec::new()
            }
            other => {
                tracing::debug!(message = ?other, "Ignored browser channel message");
                Vec::new()
            }
        }
    }
}

/// What handling a client message may change beyond the open channel.
struct Handling<'a> {
    outcomes: &'a mut Vec<(u64, Outcome)>,
    tab_commands: &'a mut Vec<NowBrowserTabCommandMsg>,
    history_requests: &'a mut Vec<NowBrowserTabHistoryReqMsg>,
    download_actions: &'a mut Vec<(u32, DownloadAction)>,
    context_menu_answers: &'a mut Vec<(u64, Option<i32>)>,
    env_changes: &'a mut Vec<EnvChange>,
    text_inputs: &'a mut Vec<TextInput>,
    open_urls: &'a mut Vec<NowBrowserOpenUrlMsg>,
    site_permissions_requests: &'a mut Vec<NowBrowserSitePermissionsReqMsg>,
    site_permission_sets: &'a mut Vec<NowBrowserSitePermissionSetMsg>,
    omnibox_queries: &'a mut Vec<NowBrowserOmniboxQueryMsg>,
    picker_files: &'a mut Vec<NowBrowserPickerFilesMsg>,
    picker_rsps: &'a mut Vec<NowBrowserPickerRspMsg>,
    transfer_read_rsps: &'a mut Vec<NowBrowserTransferReadRspMsg>,
    transfer_write_rsps: &'a mut Vec<NowBrowserTransferWriteRspMsg>,
    transfer_commit_rsps: &'a mut Vec<NowBrowserTransferCommitRspMsg>,
    transfer_credits: &'a mut Vec<NowBrowserTransferCreditMsg>,
    transfer_closes: &'a mut Vec<NowBrowserTransferCloseMsg>,
    notification_events: &'a mut Vec<NowBrowserNotificationEventMsg>,
    media_actions: &'a mut Vec<NowBrowserMediaActionMsg>,
    cred_suggestions: &'a mut Vec<NowBrowserCredSuggestionsMsg>,
    cred_fill_rsps: &'a mut Vec<NowBrowserCredFillRspMsg>,
    cred_save_rsps: &'a mut Vec<NowBrowserCredSaveRspMsg>,
    autofill_popup_answers: &'a mut Vec<(u32, Option<u32>)>,
    client_prompts: bool,
    client_chrome: bool,
}

impl DvcProcessor for Processor {
    fn channel_name(&self) -> &str {
        now_browser_pdu::CHANNEL_NAME
    }

    fn start(&mut self, channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        let mut shared = self.channel.lock();
        shared.clear_inbound();
        if let Some(previous) = shared.open.take() {
            let Shared {
                outcomes,
                context_menu_answers,
                ..
            } = &mut *shared;
            return_all(outcomes, context_menu_answers, previous);
        }
        shared.open = Some(Open {
            generation: self.generation,
            channel_id,
            max_message_size: DEFAULT_MAX_MESSAGE_SIZE,
            max_image_cache_size: 0,
            caps: NowBrowserPromptCaps::empty(),
            sent: BTreeMap::new(),
            tab_caps: NowBrowserTabCaps::empty(),
            tabs: BTreeMap::new(),
            resync: false,
            status: BTreeMap::new(),
            find_results: BTreeMap::new(),
            fullscreen: BTreeMap::new(),
            tooltips: BTreeMap::new(),
            indicators: BTreeMap::new(),
            media_sessions: BTreeMap::new(),
            notifications: BTreeMap::new(),
            text_states: BTreeMap::new(),
            active_picker: None,
            download_caps: NowBrowserDownloadCaps::empty(),
            downloads: BTreeMap::new(),
            removed: BTreeSet::new(),
            popup_caps: NowBrowserPopupCaps::empty(),
            picker_caps: NowBrowserPickerCaps::empty(),
            transfer_caps: NowBrowserTransferCaps::empty(),
            handoff_caps: NowBrowserHandoffCaps::empty(),
            env_caps: NowBrowserEnvCaps::empty(),
            text_caps: NowBrowserTextCaps::empty(),
            notification_caps: NowBrowserNotificationCaps::empty(),
            media_caps: NowBrowserMediaCaps::empty(),
            cred_caps: NowBrowserCredCaps::empty(),
            heartbeat_interval_secs: 0,
            last_heartbeat_sent: Instant::now(),
            last_rx: Instant::now(),
            popups: BTreeMap::new(),
            autofill_popups: BTreeMap::new(),
            tab_images: BTreeMap::new(),
            image_cache_bytes: 0,
            next_popup: 0,
            next_image: 0,
            next_handoff: 0,
            buffer: Vec::new(),
            outbound: VecDeque::new(),
            closed: false,
        });
        self.channel.current.store(self.generation, Ordering::Release);
        self.channel.negotiated.store(0, Ordering::Release);
        tracing::debug!(channel_id, "Browser channel opened");
        Ok(Vec::new())
    }

    fn process(&mut self, channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        let mut replies = Vec::new();
        let answered = {
            let mut shared = self.channel.lock();
            let Shared {
                client_prompts,
                client_chrome,
                open,
                outcomes,
                tab_commands,
                history_requests,
                download_actions,
                context_menu_answers,
                env_changes,
                text_inputs,
                open_urls,
                site_permissions_requests,
                site_permission_sets,
                omnibox_queries,
                picker_files,
                picker_rsps,
                transfer_read_rsps,
                transfer_write_rsps,
                transfer_commit_rsps,
                transfer_credits,
                transfer_closes,
                notification_events,
                media_actions,
                cred_suggestions,
                cred_fill_rsps,
                cred_save_rsps,
                autofill_popup_answers,
                ..
            } = &mut *shared;
            let Some(open) = open
                .as_mut()
                .filter(|open| open.generation == self.generation && open.channel_id == channel_id)
            else {
                return Ok(Vec::new());
            };
            let before = (
                outcomes.len(),
                tab_commands.len()
                    + history_requests.len()
                    + download_actions.len()
                    + context_menu_answers.len()
                    + env_changes.len()
                    + text_inputs.len()
                    + open_urls.len()
                    + site_permissions_requests.len()
                    + site_permission_sets.len()
                    + omnibox_queries.len()
                    + picker_files.len()
                    + picker_rsps.len()
                    + transfer_read_rsps.len()
                    + transfer_write_rsps.len()
                    + transfer_commit_rsps.len()
                    + transfer_credits.len()
                    + transfer_closes.len()
                    + notification_events.len()
                    + media_actions.len()
                    + cred_suggestions.len()
                    + cred_fill_rsps.len()
                    + cred_save_rsps.len()
                    + autofill_popup_answers.len(),
                open.tab_caps,
                open.resync,
                open.removed.len(),
            );
            open.buffer.extend_from_slice(payload);
            loop {
                let limit = open.max_message_size;
                match take_message(&mut open.buffer, limit) {
                    Ok(Some(message)) => {
                        let handling = Handling {
                            outcomes: &mut *outcomes,
                            tab_commands: &mut *tab_commands,
                            history_requests: &mut *history_requests,
                            download_actions: &mut *download_actions,
                            context_menu_answers: &mut *context_menu_answers,
                            env_changes: &mut *env_changes,
                            text_inputs: &mut *text_inputs,
                            open_urls: &mut *open_urls,
                            site_permissions_requests: &mut *site_permissions_requests,
                            site_permission_sets: &mut *site_permission_sets,
                            omnibox_queries: &mut *omnibox_queries,
                            picker_files: &mut *picker_files,
                            picker_rsps: &mut *picker_rsps,
                            transfer_read_rsps: &mut *transfer_read_rsps,
                            transfer_write_rsps: &mut *transfer_write_rsps,
                            transfer_commit_rsps: &mut *transfer_commit_rsps,
                            transfer_credits: &mut *transfer_credits,
                            transfer_closes: &mut *transfer_closes,
                            notification_events: &mut *notification_events,
                            media_actions: &mut *media_actions,
                            cred_suggestions: &mut *cred_suggestions,
                            cred_fill_rsps: &mut *cred_fill_rsps,
                            cred_save_rsps: &mut *cred_save_rsps,
                            autofill_popup_answers: &mut *autofill_popup_answers,
                            client_prompts: *client_prompts,
                            client_chrome: *client_chrome,
                        };
                        let replies_now = self.handle(open, handling, message);
                        replies.extend(replies_now);
                    }
                    Ok(None) => break,
                    Err(error) => {
                        // A client that sends what it cannot frame gets a graceful close carrying InvalidRequest.
                        tracing::warn!(%error, "Malformed browser channel message");
                        open.buffer.clear();
                        clear_open_capabilities(open, outcomes, context_menu_answers);
                        if let Ok(close) = NowChannelCloseMsg::from_error(NowProtoError::InvalidRequest) {
                            replies.push(NowBrowserMessage::Close(close));
                        }
                        break;
                    }
                }
            }
            // The browser applies answers and commands, and switches chrome, at its next turn.
            let changed = (
                outcomes.len(),
                tab_commands.len()
                    + history_requests.len()
                    + download_actions.len()
                    + context_menu_answers.len()
                    + env_changes.len()
                    + text_inputs.len()
                    + open_urls.len()
                    + site_permissions_requests.len()
                    + site_permission_sets.len()
                    + omnibox_queries.len()
                    + picker_files.len()
                    + picker_rsps.len()
                    + transfer_read_rsps.len()
                    + transfer_write_rsps.len()
                    + transfer_commit_rsps.len()
                    + transfer_credits.len()
                    + transfer_closes.len()
                    + notification_events.len()
                    + media_actions.len()
                    + cred_suggestions.len()
                    + cred_fill_rsps.len()
                    + cred_save_rsps.len()
                    + autofill_popup_answers.len(),
                open.tab_caps,
                open.resync,
                open.removed.len(),
            ) != before;
            let closed = open.closed;
            if closed {
                shared.open.take();
                self.channel.current.store(0, Ordering::Release);
                self.channel.negotiated.store(0, Ordering::Release);
                shared.clear_inbound();
            }
            changed || closed
        };
        if answered {
            self.channel.pump.wake();
        }
        replies
            .into_iter()
            .map(|message| {
                now_core::encode_vec(&message)
                    .map(|bytes| Box::new(Raw(bytes)) as DvcMessage)
                    .map_err(|error| ironrdp_pdu::pdu_other_err!("NowBrowserMessage", source: std::io::Error::other(error.to_string())))
            })
            .collect()
    }

    fn close(&mut self, _channel_id: u32) {
        let mut shared = self.channel.lock();
        if shared
            .open
            .as_ref()
            .is_some_and(|open| open.generation == self.generation)
        {
            shared.clear_inbound();
            let open = shared.open.take().expect("checked");
            self.channel.current.store(0, Ordering::Release);
            self.channel.negotiated.store(0, Ordering::Release);
            let Shared {
                outcomes,
                context_menu_answers,
                ..
            } = &mut *shared;
            return_all(outcomes, context_menu_answers, open);
            drop(shared);
            self.channel.pump.wake();
        }
    }
}

impl DvcServerProcessor for Processor {}

/// Validates that `url` uses an `http://` or `https://` scheme with no control characters.
fn is_http_or_https_url(url: &str) -> bool {
    if url.is_empty() || url.chars().any(char::is_control) {
        return false;
    }
    let Some((scheme, rest)) = url.split_once("://") else {
        return false;
    };
    !rest.is_empty() && (scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
}

/// Removes and decodes the first whole message of `buffer`, if it holds one.
fn take_message(buffer: &mut Vec<u8>, max_message_size: u32) -> anyhow::Result<Option<NowBrowserMessage>> {
    let Some(size) = buffer.get(..4) else {
        return Ok(None);
    };
    let size = u32::from_le_bytes(size.try_into().expect("four bytes"));
    let total = u64::from(size) + HEADER_SIZE as u64;
    anyhow::ensure!(
        total <= u64::from(max_message_size),
        "message of {total} bytes exceeds negotiated maxMessageSize ({max_message_size})"
    );
    let total = usize::try_from(total)?;
    if buffer.len() < total {
        return Ok(None);
    }
    let message =
        NowBrowserMessage::decode_with_max_size(&mut now_core::ReadCursor::new(&buffer[..total]), max_message_size);
    buffer.drain(..total);
    message.map(Some).map_err(|error| anyhow::anyhow!("{error}"))
}

fn request_message(request_id: u32, request: &Request, document_id: u32) -> NowBrowserPromptReqMsg {
    let mut flags = NowBrowserPromptFlags::empty();
    let payload = match &request.kind {
        Kind::Alert { message } => {
            flags |= NowBrowserPromptFlags::TAB_MODAL;
            js_dialog(NowBrowserJsDialog::Alert, message, "")
        }
        Kind::Confirm { message } => {
            flags |= NowBrowserPromptFlags::TAB_MODAL;
            js_dialog(NowBrowserJsDialog::Confirm, message, "")
        }
        Kind::Prompt { message, default } => {
            flags |= NowBrowserPromptFlags::TAB_MODAL;
            js_dialog(NowBrowserJsDialog::Prompt, message, default)
        }
        Kind::LeavePage { reload } => {
            flags |= NowBrowserPromptFlags::TAB_MODAL;
            if *reload {
                flags |= NowBrowserPromptFlags::RELOAD;
            }
            js_dialog(NowBrowserJsDialog::LeavePage, "", "")
        }
        Kind::Permission { permissions } => NowBrowserPromptPayload::Permission {
            // The browser keeps no grant beyond the request.
            scopes: NowBrowserScope::ONCE,
            permissions: permissions
                .iter()
                .map(|&permission| NowBrowserPermissionRequest {
                    permission: match permission {
                        Permission::Camera => NowBrowserPermission::CAMERA,
                        Permission::Microphone => NowBrowserPermission::MICROPHONE,
                        Permission::Location => NowBrowserPermission::LOCATION,
                        Permission::Notifications => NowBrowserPermission::NOTIFICATIONS,
                        Permission::AutomaticDownloads => NowBrowserPermission::AUTOMATIC_DOWNLOADS,
                        Permission::StorageAccess => NowBrowserPermission::STORAGE_ACCESS,
                    },
                    optional: false,
                    label: permission.label().to_owned(),
                    detail: String::new(),
                })
                .collect(),
        },
        Kind::HttpAuth {
            realm,
            scheme,
            proxy,
            failed,
            insecure,
        } => {
            let mut auth_flags = NowBrowserHttpAuthFlags::empty();
            auth_flags.set(NowBrowserHttpAuthFlags::PROXY, *proxy);
            auth_flags.set(NowBrowserHttpAuthFlags::FAILED, *failed);
            auth_flags.set(NowBrowserHttpAuthFlags::INSECURE, *insecure);
            NowBrowserPromptPayload::HttpAuth {
                flags: auth_flags.bits(),
                realm: realm.clone(),
                scheme: scheme.clone(),
            }
        }
    };
    NowBrowserPromptReqMsg::new(
        request_id,
        NowBrowserContext {
            tab_id: u32::try_from(request.tab).unwrap_or(0),
            document_id,
        },
        NowBrowserOrigin::new(request.origin.clone(), display_origin(&request.origin)),
        request.choice().text,
        payload,
    )
    .with_flags(flags)
}

fn js_dialog(dialog: NowBrowserJsDialog, message: &str, default: &str) -> NowBrowserPromptPayload {
    NowBrowserPromptPayload::JsDialog {
        dialog,
        message: message.to_owned(),
        default_value: default.to_owned(),
    }
}

/// The answer in `response` to a prompt of `kind`.
fn outcome(response: &NowBrowserPromptRspMsg, kind: NowBrowserPromptKind) -> Outcome {
    if let Err(error) = response.to_result() {
        tracing::info!(%error, "Client could not show a prompt");
        return Outcome::Returned;
    }
    let answer = match response.decision() {
        NowBrowserDecision::Deny => Answer::Deny,
        NowBrowserDecision::Dismiss => Answer::Dismiss,
        NowBrowserDecision::Allow => match response.answer(kind) {
            Ok(NowBrowserPromptAnswer::Text(text)) => Answer::Allow(Some(text)),
            Ok(NowBrowserPromptAnswer::Credentials { username, password }) => {
                Answer::Credentials { username, password }
            }
            // Signing in takes a user name and password.
            Ok(_) if kind == NowBrowserPromptKind::HTTP_AUTH => {
                tracing::warn!("Client signed in without credentials");
                return Outcome::Returned;
            }
            // The browser grants all the permissions of a request or none of them.
            Ok(NowBrowserPromptAnswer::Permission { answers, .. })
                if answers.iter().any(|answer| *answer != NowBrowserDecision::Allow) =>
            {
                Answer::Deny
            }
            Ok(_) => Answer::Allow(None),
            Err(error) => {
                tracing::warn!(%error, "Client sent a malformed prompt answer");
                return Outcome::Returned;
            }
        },
    };
    Outcome::Answered(answer)
}

/// One NOW-BROWSER message, encoded.
struct Raw(Vec<u8>);

impl Encode for Raw {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.0.len());
        dst.write_slice(&self.0);
        Ok(())
    }

    fn name(&self) -> &'static str {
        "NowBrowserMessage"
    }

    fn size(&self) -> usize {
        self.0.len()
    }
}

impl DvcEncode for Raw {}

#[cfg(test)]
mod tests {
    use now_browser_pdu::NowBrowserDownloadActionMsg;

    use super::*;

    fn notification_request() -> Request {
        Request {
            id: 42,
            tab: 3,
            origin: "http://127.0.0.1:9000".to_owned(),
            kind: Kind::Permission {
                permissions: vec![Permission::Notifications],
            },
        }
    }

    fn open_channel(
        client_prompts: bool,
    ) -> (
        PromptChannel,
        Processor,
        tokio::sync::mpsc::UnboundedReceiver<ServerEvent>,
    ) {
        open_channel_with(client_prompts, true)
    }

    fn open_channel_with(
        client_prompts: bool,
        client_chrome: bool,
    ) -> (
        PromptChannel,
        Processor,
        tokio::sync::mpsc::UnboundedReceiver<ServerEvent>,
    ) {
        let mut channel = PromptChannel::new(client_prompts, client_chrome, Arc::new(Pump::default()));
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        channel.set_sender(sender);
        let generation = {
            let mut shared = channel.lock();
            shared.generation += 1;
            shared.generation
        };
        let mut processor = Processor {
            channel: channel.clone(),
            generation,
        };
        processor.start(7).expect("start");
        (channel, processor, receiver)
    }

    fn client_capset() -> Vec<u8> {
        let capset = NowBrowserCapsetMsg::new("test client")
            .with_prompt_caps(NowBrowserPromptCaps::PERMISSION | NowBrowserPromptCaps::JS_DIALOG);
        now_core::encode_vec(&NowBrowserMessage::Capset(capset)).expect("encode")
    }

    fn reply_caps(replies: &[DvcMessage]) -> NowBrowserPromptCaps {
        let [reply] = replies else { panic!("expected one reply") };
        let mut bytes = vec![0; reply.size()];
        reply.encode(&mut WriteCursor::new(&mut bytes)).expect("encode");
        match take_message(&mut bytes, DEFAULT_MAX_MESSAGE_SIZE)
            .expect("decode")
            .expect("whole")
        {
            NowBrowserMessage::Capset(capset) => capset.prompt_caps(),
            other => panic!("expected a capset, got {other:?}"),
        }
    }

    // oracle: NOW-BROWSER capset: differing major versions close the channel with NOW_CODE_PROTOCOL_VERSION instead of
    // a reply
    // mutant: an incompatible client negotiated anyway and handed prompts it cannot read
    #[test]
    fn a_client_of_another_major_version_is_closed() {
        let (channel, mut processor, _events) = open_channel(true);
        let mut capset = NowBrowserCapsetMsg::new("future client").with_prompt_caps(NowBrowserPromptCaps::JS_DIALOG);
        capset.version_major = 2;
        let bytes = now_core::encode_vec(&NowBrowserMessage::Capset(capset)).expect("encode");

        let replies = processor.process(7, &bytes).expect("process");

        let [reply] = replies.as_slice() else {
            panic!("expected one reply")
        };
        let mut encoded = vec![0; reply.size()];
        reply.encode(&mut WriteCursor::new(&mut encoded)).expect("encode");
        let NowBrowserMessage::Close(close) = take_message(&mut encoded, DEFAULT_MAX_MESSAGE_SIZE)
            .expect("decode")
            .expect("whole")
        else {
            panic!("expected a close");
        };
        assert!(close.to_result().is_err());
        assert!(!channel.offer(&notification_request(), 1));
    }

    // oracle: NOW-BROWSER capability negotiation: the server's reply holds the classes both sides support, and only those
    // receive prompts
    // mutant: prompts sent before the client's capabilities arrive, despite --client-prompts=false, or as a write the
    // server discards
    #[test]
    fn prompts_reach_the_client_only_after_negotiation() {
        let (channel, mut processor, mut events) = open_channel(true);
        assert!(
            !channel.offer(&notification_request(), 1),
            "nothing goes out before the capabilities"
        );

        let replies = processor.process(7, &client_capset()).expect("process");
        assert_eq!(
            reply_caps(&replies),
            NowBrowserPromptCaps::PERMISSION | NowBrowserPromptCaps::JS_DIALOG
        );
        assert!(channel.offer(&notification_request(), 1));
        // The RDP server discards a write whose completion nobody awaits.
        let Ok(ServerEvent::DynamicChannelWithCompletion {
            completion, is_current, ..
        }) = events.try_recv()
        else {
            panic!("expected a dynamic channel write");
        };
        assert!(!completion.is_closed() && is_current());

        let (channel, mut processor, _events) = open_channel(false);
        let replies = processor.process(7, &client_capset()).expect("process");
        assert!(reply_caps(&replies).is_empty());
        assert!(!channel.offer(&notification_request(), 1));
    }

    // oracle: NOW-BROWSER prompt responses: the decision, and for a permission one decision per permission
    // mutant: a deny ignored, or a partly denied permission granted
    #[test]
    fn answers_and_a_closed_channel_come_back_to_the_browser() {
        let (channel, mut processor, _events) = open_channel(true);
        processor.process(7, &client_capset()).expect("process");
        assert!(channel.offer(&notification_request(), 1));
        let request_id = channel
            .lock()
            .open
            .as_ref()
            .expect("open")
            .sent
            .keys()
            .copied()
            .next()
            .expect("sent");

        let answer = NowBrowserPromptAnswer::Permission {
            scope: NowBrowserScope::ONCE,
            answers: vec![NowBrowserDecision::Allow],
        };
        let response = NowBrowserPromptRspMsg::new(request_id, NowBrowserDecision::Allow, &answer).expect("response");
        let bytes = now_core::encode_vec(&NowBrowserMessage::PromptRsp(response)).expect("encode");
        // The pipe proxy may split a message across DVC messages.
        processor.process(7, &bytes[..5]).expect("first part");
        assert!(channel.take_outcomes().is_empty());
        processor.process(7, &bytes[5..]).expect("second part");
        assert_eq!(channel.take_outcomes(), [(42, Outcome::Answered(Answer::Allow(None)))]);

        let mut request = notification_request();
        request.id = 43;
        assert!(channel.offer(&request, 1));
        processor.close(7);
        assert_eq!(channel.take_outcomes(), [(43, Outcome::Returned)]);
        assert!(!channel.offer(&request, 1), "a closed channel takes no prompts");
    }

    // oracle: NOW-BROWSER prompt responses: a JavaScript prompt allowed returns the client's text
    // mutant: the text dropped
    #[test]
    fn javascript_prompt_answers_carry_their_text() {
        let response = NowBrowserPromptRspMsg::new(
            1,
            NowBrowserDecision::Allow,
            &NowBrowserPromptAnswer::Text("Grace".to_owned()),
        )
        .expect("response");
        assert_eq!(
            outcome(&response, NowBrowserPromptKind::JS_PROMPT),
            Outcome::Answered(Answer::Allow(Some("Grace".to_owned())))
        );
        let denied =
            NowBrowserPromptRspMsg::new(1, NowBrowserDecision::Deny, &NowBrowserPromptAnswer::None).expect("response");
        assert_eq!(
            outcome(&denied, NowBrowserPromptKind::JS_CONFIRM),
            Outcome::Answered(Answer::Deny)
        );
    }

    // oracle: NOW-BROWSER HTTP sign-in: flags 0x01 proxy, 0x02 failed, 0x04 not secure; the answer to ALLOW is a user
    // name and password, which the browser signs in with
    // mutant: flag bits swapped, the password dropped, or a sign-in allowed without credentials accepted
    #[test]
    fn sign_in_requests_carry_their_flags_and_answers_their_credentials() {
        let request = Request {
            id: 3,
            tab: 2,
            origin: "http://127.0.0.1:9139".to_owned(),
            kind: Kind::HttpAuth {
                realm: "Test realm".to_owned(),
                scheme: "basic".to_owned(),
                proxy: false,
                failed: true,
                insecure: true,
            },
        };
        let message = request_message(5, &request, 9);
        assert_eq!(message.context.document_id, 9);
        assert_eq!(message.kind(), NowBrowserPromptKind::HTTP_AUTH);
        assert!(
            matches!(&message.payload, NowBrowserPromptPayload::HttpAuth { flags: 0x06, realm, scheme }
                if realm == "Test realm" && scheme == "basic"),
            "{:?}",
            message.payload
        );
        let response = NowBrowserPromptRspMsg::new(
            5,
            NowBrowserDecision::Allow,
            &NowBrowserPromptAnswer::Credentials {
                username: "user".to_owned(),
                password: "pass".to_owned(),
            },
        )
        .expect("response");
        assert_eq!(
            outcome(&response, NowBrowserPromptKind::HTTP_AUTH),
            Outcome::Answered(Answer::Credentials {
                username: "user".to_owned(),
                password: "pass".to_owned(),
            })
        );
        let empty =
            NowBrowserPromptRspMsg::new(5, NowBrowserDecision::Allow, &NowBrowserPromptAnswer::None).expect("response");
        assert_eq!(outcome(&empty, NowBrowserPromptKind::HTTP_AUTH), Outcome::Returned);
    }

    fn encoded(message: NowBrowserMessage) -> Vec<u8> {
        now_core::encode_vec(&message).expect("encode")
    }

    fn chrome_capset() -> Vec<u8> {
        let capset = NowBrowserCapsetMsg::new("Devolutions Browser")
            .with_tab_caps(NowBrowserTabCaps::CLIENT_CHROME | NowBrowserTabCaps::STATE);
        encoded(NowBrowserMessage::Capset(capset))
    }

    fn decode_reply(replies: &[DvcMessage]) -> NowBrowserCapsetMsg {
        let [reply] = replies else { panic!("expected one reply") };
        let mut bytes = vec![0; reply.size()];
        reply.encode(&mut WriteCursor::new(&mut bytes)).expect("encode");
        match take_message(&mut bytes, DEFAULT_MAX_MESSAGE_SIZE)
            .expect("decode")
            .expect("whole")
        {
            NowBrowserMessage::Capset(capset) => capset,
            other => panic!("expected a capset, got {other:?}"),
        }
    }

    /// The messages the server queued for the client, decoded.
    fn written(events: &mut tokio::sync::mpsc::UnboundedReceiver<ServerEvent>) -> Vec<NowBrowserMessage> {
        let mut messages = Vec::new();
        while let Ok(event) = events.try_recv() {
            let ServerEvent::DynamicChannelWithCompletion { batch, .. } = event else {
                continue;
            };
            for message in batch.into_messages() {
                let bytes = message.encode_unframed_pdu().expect("encode");
                // Skip the DVC data PDU header in front of the NOW-BROWSER message.
                let start = bytes.len() - message_len(&bytes);
                let mut body = bytes[start..].to_vec();
                messages.push(
                    take_message(&mut body, DEFAULT_MAX_MESSAGE_SIZE)
                        .expect("decode")
                        .expect("whole"),
                );
            }
        }
        messages
    }

    /// The length of the NOW-BROWSER message that ends `bytes`, found by its size field.
    fn message_len(bytes: &[u8]) -> usize {
        (0..bytes.len())
            .find(|&start| {
                bytes.get(start..start + 4).is_some_and(|size| {
                    let size = u32::from_le_bytes(size.try_into().expect("four bytes")) as usize;
                    start + HEADER_SIZE + size == bytes.len()
                })
            })
            .map(|start| bytes.len() - start)
            .expect("a NOW-BROWSER message")
    }

    fn tab(id: u32, title: &str) -> NowBrowserTabStateMsg {
        let mut tab = NowBrowserTabStateMsg::new(NowBrowserContext {
            tab_id: id,
            document_id: 0,
        });
        title.clone_into(&mut tab.title);
        tab
    }

    // oracle: NOW-BROWSER Tab class: NOW_BROWSER_CAP_TAB_CLIENT_CHROME is granted only when both sides set it, and a
    // client without it keeps the server's chrome
    // mutant: client chrome granted despite --client-chrome=false, or kept after the channel closed
    #[test]
    fn the_client_draws_the_chrome_only_when_both_sides_agree() {
        let (channel, mut processor, _events) = open_channel_with(true, true);
        assert!(!channel.client_chrome(), "nothing before the capabilities");
        let reply = decode_reply(&processor.process(7, &chrome_capset()).expect("process"));
        assert_eq!(
            reply.tab_caps(),
            NowBrowserTabCaps::CLIENT_CHROME | NowBrowserTabCaps::STATE
        );
        assert!(channel.client_chrome());
        processor.close(7);
        assert!(!channel.client_chrome(), "a closed channel gives the chrome back");

        let (channel, mut processor, _events) = open_channel_with(true, false);
        let reply = decode_reply(&processor.process(7, &chrome_capset()).expect("process"));
        assert_eq!(reply.tab_caps(), NowBrowserTabCaps::STATE);
        assert!(!channel.client_chrome() && channel.follows_tabs());

        // A client that asks for prompts only, as ironrdp-agent does, follows no tabs.
        let (channel, mut processor, _events) = open_channel_with(true, true);
        let reply = decode_reply(&processor.process(7, &client_capset()).expect("process"));
        assert!(reply.tab_caps().is_empty());
        assert!(!channel.client_chrome() && !channel.follows_tabs());
    }

    // oracle: NOW-BROWSER Tab class: without NOW_BROWSER_CAP_TAB_CLIENT_CHROME the server ignores tab commands other
    // than find and fullscreen exit
    // mutant: commands applied for a client that does not draw the chrome
    #[test]
    fn tab_commands_reach_the_browser_only_from_a_client_that_draws_the_chrome() {
        let command = encoded(NowBrowserMessage::TabCommand(NowBrowserTabCommandMsg::new(
            3,
            now_browser_pdu::NowBrowserTabCommand::RELOAD,
        )));

        let (channel, mut processor, _events) = open_channel_with(true, false);
        processor.process(7, &chrome_capset()).expect("capset");
        processor.process(7, &command).expect("command");
        assert!(channel.take_tab_commands().is_empty());

        let (channel, mut processor, _events) = open_channel_with(true, true);
        processor.process(7, &chrome_capset()).expect("capset");
        processor.process(7, &command).expect("command");
        let commands = channel.take_tab_commands();
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].tab_id, 3);
        assert_eq!(commands[0].command, now_browser_pdu::NowBrowserTabCommand::RELOAD);
        assert!(channel.take_tab_commands().is_empty(), "a command is applied once");
    }

    // oracle: NOW_BROWSER_TAB_STATE_MSG: changedFields names the fields that changed since the last message for the
    // tab, every field for a tab the client has not seen; NOW_BROWSER_TAB_CLOSED_MSG ends a tab
    // mutant: every field resent each turn, a closed tab never reported, or a resync ignored
    #[test]
    fn tab_states_go_out_as_differences() {
        let (channel, mut processor, mut events) = open_channel_with(true, true);
        processor.process(7, &chrome_capset()).expect("capset");
        let _ = written(&mut events);

        channel.publish_tabs(&[tab(1, "One"), tab(2, "Two")]);
        let sent = written(&mut events);
        assert_eq!(sent.len(), 2);
        for message in &sent {
            let NowBrowserMessage::TabState(state) = message else {
                panic!("expected tab states, got {message:?}");
            };
            assert_eq!(state.changed, NowBrowserTabChanged::all());
        }

        channel.publish_tabs(&[tab(1, "One"), tab(2, "Two")]);
        assert!(written(&mut events).is_empty(), "nothing changed, nothing sent");

        channel.publish_tabs(&[tab(1, "Uno")]);
        let sent = written(&mut events);
        assert!(
            matches!(&sent[..], [NowBrowserMessage::TabClosed(closed), NowBrowserMessage::TabState(state)]
                if closed.tab_id == 2 && state.changed == NowBrowserTabChanged::TITLE && state.title == "Uno"),
            "{sent:?}"
        );

        processor
            .process(7, &encoded(NowBrowserMessage::Resync(NowBrowserResyncMsg)))
            .expect("resync");
        channel.publish_tabs(&[tab(1, "Uno")]);
        let sent = written(&mut events);
        assert!(
            matches!(&sent[..], [NowBrowserMessage::Resync(_), NowBrowserMessage::TabState(state)]
                if state.changed == NowBrowserTabChanged::all()),
            "{sent:?}"
        );
    }

    fn full_capset() -> Vec<u8> {
        let capset = NowBrowserCapsetMsg::new("Devolutions Browser")
            .with_tab_caps(
                NowBrowserTabCaps::CLIENT_CHROME
                    | NowBrowserTabCaps::STATE
                    | NowBrowserTabCaps::INDICATORS
                    | NowBrowserTabCaps::FULLSCREEN
                    | NowBrowserTabCaps::STATUS_TEXT
                    | NowBrowserTabCaps::FIND
                    | NowBrowserTabCaps::HISTORY
                    | NowBrowserTabCaps::OMNIBOX,
            )
            .with_download_caps(NowBrowserDownloadCaps::STATE | NowBrowserDownloadCaps::DANGER)
            .with_popup_caps(POPUP_CAPS)
            .with_picker_caps(PICKER_CAPS)
            .with_transfer_caps(TRANSFER_CAPS)
            .with_handoff_caps(HANDOFF_CAPS)
            .with_env_caps(ENV_CAPS)
            .with_notification_caps(NOTIFICATION_CAPS)
            .with_media_caps(MEDIA_CAPS)
            .with_cred_caps(CRED_CAPS)
            .with_max_image_cache_size(SERVER_MAX_IMAGE_CACHE_SIZE);
        encoded(NowBrowserMessage::Capset(capset))
    }

    fn listed(id: u32, progress: Progress, received: u64) -> Listed {
        Listed {
            id,
            name: format!("file-{id}.bin"),
            origin: String::new(),
            progress,
            received,
            total: Some(100),
        }
    }

    #[test]
    fn download_message_carries_origin_when_known() {
        let mut item = listed(9, Progress::Complete, 100);
        item.origin = "https://downloads.example.com".to_owned();
        let message = download_message(&item);
        assert_eq!(message.origin.serialized, "https://downloads.example.com");
        assert_eq!(message.origin.display, "downloads.example.com");

        let opaque = download_message(&listed(10, Progress::Running, 50));
        assert_eq!(opaque.origin.serialized, NowBrowserOrigin::OPAQUE);
        assert_eq!(opaque.origin.display, "");
    }

    // oracle: NOW-BROWSER capability negotiation: the reply holds the intersection, so status text, find, history and
    // download states are granted without client chrome, and DANGER, which the server never sends, is not
    // mutant: an extra capability granted that the browser does not serve, or the extras tied to client chrome
    #[test]
    fn status_text_find_history_and_downloads_are_offered_with_or_without_client_chrome() {
        for client_chrome in [true, false] {
            let (channel, mut processor, _events) = open_channel_with(true, client_chrome);
            let reply = decode_reply(&processor.process(7, &full_capset()).expect("process"));
            assert_eq!(
                reply.tab_caps() - NowBrowserTabCaps::CLIENT_CHROME,
                TAB_EXTRAS,
                "client chrome {client_chrome}"
            );
            assert_eq!(
                reply.tab_caps().contains(NowBrowserTabCaps::CLIENT_CHROME),
                client_chrome
            );
            assert_eq!(reply.download_caps(), NowBrowserDownloadCaps::STATE);
            assert!(channel.shows_downloads());
        }

        // A client that asks for none of them, as ironrdp-agent does, gets none.
        let (channel, mut processor, _events) = open_channel_with(true, true);
        let reply = decode_reply(&processor.process(7, &client_capset()).expect("process"));
        assert!(reply.download_caps().is_empty());
        assert!(!channel.shows_downloads());
    }

    // oracle: NOW_BROWSER_TAB_STATUS_TEXT_MSG: sent when a tab's status text changes, an empty text clearing it
    // mutant: the same text sent on every hover event, a clear sent for a tab that shows none, or text sent to a
    // client without NOW_BROWSER_CAP_TAB_STATUS_TEXT
    #[test]
    fn status_text_goes_out_when_it_changes() {
        let (channel, mut processor, mut events) = open_channel_with(true, false);
        channel.status_text(1, "http://before.test/");
        processor.process(7, &full_capset()).expect("capset");
        let _ = written(&mut events);

        channel.status_text(1, "");
        channel.status_text(1, "http://a.test/");
        channel.status_text(1, "http://a.test/");
        channel.status_text(2, "http://b.test/");
        channel.status_text(1, "");
        let sent = written(&mut events);
        let texts: Vec<(u32, &str)> = sent
            .iter()
            .map(|message| match message {
                NowBrowserMessage::TabStatusText(status) => (status.tab_id, status.text.as_str()),
                other => panic!("expected status text, got {other:?}"),
            })
            .collect();
        assert_eq!(texts, [(1, "http://a.test/"), (2, "http://b.test/"), (1, "")]);

        let (channel, mut processor, mut events) = open_channel_with(true, true);
        processor.process(7, &chrome_capset()).expect("capset");
        let _ = written(&mut events);
        channel.status_text(1, "http://a.test/");
        assert!(written(&mut events).is_empty());
    }

    // oracle: NOW-BROWSER Tab class: without NOW_BROWSER_CAP_TAB_CLIENT_CHROME the server still applies find commands
    // when NOW_BROWSER_CAP_TAB_FIND was negotiated; NOW_BROWSER_TAB_HISTORY_REQ_MSG needs NOW_BROWSER_CAP_TAB_HISTORY
    // mutant: find dropped for a client that leaves the chrome to the server, or history requests taken from a client
    // that did not negotiate them
    #[test]
    fn find_and_history_reach_the_browser_when_negotiated() {
        let find = encoded(NowBrowserMessage::TabCommand(NowBrowserTabCommandMsg {
            tab_id: 3,
            command: NowBrowserTabCommand::FIND,
            value: NowBrowserTabCommandMsg::FIND_FORWARD,
            text: "needle".to_owned(),
        }));
        let reload = encoded(NowBrowserMessage::TabCommand(NowBrowserTabCommandMsg::new(
            3,
            NowBrowserTabCommand::RELOAD,
        )));
        let history = encoded(NowBrowserMessage::TabHistoryReq(NowBrowserTabHistoryReqMsg::new(9, 3)));

        let (channel, mut processor, _events) = open_channel_with(true, false);
        processor.process(7, &full_capset()).expect("capset");
        for message in [&find, &reload, &history] {
            processor.process(7, message).expect("message");
        }
        let commands = channel.take_tab_commands();
        assert_eq!(commands.len(), 1, "{commands:?}");
        assert_eq!(commands[0].command, NowBrowserTabCommand::FIND);
        let requests = channel.take_history_requests();
        assert_eq!(requests.len(), 1);
        assert_eq!((requests[0].request_id, requests[0].tab_id), (9, 3));

        let (channel, mut processor, _events) = open_channel_with(true, true);
        processor.process(7, &chrome_capset()).expect("capset");
        processor.process(7, &history).expect("history");
        assert!(channel.take_history_requests().is_empty());
    }

    // oracle: NOW_BROWSER_DOWNLOAD_STATE_MSG goes out when a download is new or changed and
    // NOW_BROWSER_DOWNLOAD_REMOVED_MSG when it leaves the list; NOW_BROWSER_DOWNLOAD_ACTION_MSG cancel applies to a
    // running, paused or waiting download, remove to a finished one, pause to a running one and resume to a paused one
    // mutant: unchanged states resent every turn, a removed download listed again, a finished download cancelled, a
    // running one removed, a paused download paused again, or a running one resumed
    #[test]
    fn downloads_go_out_as_differences_and_follow_the_clients_actions() {
        let (channel, mut processor, mut events) = open_channel_with(true, true);
        processor.process(7, &full_capset()).expect("capset");
        let _ = written(&mut events);

        channel.publish_downloads(&[listed(1, Progress::Running, 10), listed(2, Progress::Waiting, 0)]);
        let sent = written(&mut events);
        assert!(
            matches!(&sent[..], [NowBrowserMessage::DownloadState(one), NowBrowserMessage::DownloadState(two)]
                if one.download_id == 1 && one.state == NowBrowserDownloadState::IN_PROGRESS && one.received == 10
                    && one.total == 100 && one.file_name == "file-1.bin"
                    && two.state == NowBrowserDownloadState::WAITING),
            "{sent:?}"
        );
        channel.publish_downloads(&[listed(1, Progress::Running, 10), listed(2, Progress::Waiting, 0)]);
        assert!(written(&mut events).is_empty(), "nothing changed, nothing sent");

        let action = |id, action| {
            encoded(NowBrowserMessage::DownloadAction(NowBrowserDownloadActionMsg::new(
                id, action,
            )))
        };
        processor
            .process(7, &action(1, NowBrowserDownloadAction::REMOVE))
            .expect("remove");
        processor
            .process(7, &action(2, NowBrowserDownloadAction::CANCEL))
            .expect("cancel");
        processor
            .process(7, &action(5, NowBrowserDownloadAction::CANCEL))
            .expect("unknown");
        assert_eq!(channel.take_download_actions(), [(2, DownloadAction::Cancel)]);

        channel.publish_downloads(&[listed(1, Progress::Complete, 100), listed(2, Progress::Cancelled, 0)]);
        let sent = written(&mut events);
        assert!(
            matches!(&sent[..], [NowBrowserMessage::DownloadState(one), NowBrowserMessage::DownloadState(two)]
                if one.state == NowBrowserDownloadState::COMPLETE && two.state == NowBrowserDownloadState::CANCELLED),
            "{sent:?}"
        );

        processor
            .process(7, &action(1, NowBrowserDownloadAction::REMOVE))
            .expect("remove");
        processor
            .process(7, &action(2, NowBrowserDownloadAction::CANCEL))
            .expect("cancel");
        assert!(channel.take_download_actions().is_empty());
        channel.publish_downloads(&[listed(1, Progress::Complete, 100), listed(2, Progress::Cancelled, 0)]);
        channel.publish_downloads(&[listed(1, Progress::Complete, 100)]);
        let sent = written(&mut events);
        assert!(
            matches!(&sent[..], [NowBrowserMessage::DownloadRemoved(one), NowBrowserMessage::DownloadRemoved(two)]
                if one.download_id == 1 && two.download_id == 2),
            "{sent:?}"
        );
        channel.publish_downloads(&[listed(1, Progress::Complete, 100)]);
        assert!(written(&mut events).is_empty(), "a removed download stays off the list");

        // PAUSE applies to a running download and RESUME to a paused one.
        channel.publish_downloads(&[listed(3, Progress::Running, 5), listed(4, Progress::Paused, 7)]);
        let sent = written(&mut events);
        assert!(
            sent.iter()
                .any(|message| matches!(message, NowBrowserMessage::DownloadState(state)
                if state.download_id == 4 && state.state == NowBrowserDownloadState::PAUSED)),
            "{sent:?}"
        );
        for (id, what) in [
            (3, NowBrowserDownloadAction::PAUSE),
            (3, NowBrowserDownloadAction::RESUME),
            (4, NowBrowserDownloadAction::RESUME),
            (4, NowBrowserDownloadAction::PAUSE),
        ] {
            processor.process(7, &action(id, what)).expect("action");
        }
        assert_eq!(
            channel.take_download_actions(),
            [(3, DownloadAction::Pause(true)), (4, DownloadAction::Pause(false))]
        );
    }

    #[test]
    fn media_permission_prompt_encodes_camera_and_microphone() {
        let req = Request {
            id: 99,
            tab: 1,
            origin: "https://meet.example.com".to_owned(),
            kind: Kind::Permission {
                permissions: vec![Permission::Camera, Permission::Microphone],
            },
        };
        let msg = request_message(7, &req, 2);
        let NowBrowserPromptPayload::Permission { permissions, .. } = msg.payload else {
            panic!("expected permission payload");
        };
        let codes: Vec<_> = permissions.iter().map(|entry| entry.permission).collect();
        assert_eq!(
            codes,
            vec![NowBrowserPermission::CAMERA, NowBrowserPermission::MICROPHONE]
        );
    }

    #[test]
    fn leave_page_reload_sets_tab_modal_and_reload_flags() {
        let req = Request {
            id: 1,
            tab: 2,
            origin: "https://example.com".to_owned(),
            kind: Kind::LeavePage { reload: true },
        };
        let msg = request_message(3, &req, 5);
        assert!(msg.flags.contains(NowBrowserPromptFlags::TAB_MODAL));
        assert!(msg.flags.contains(NowBrowserPromptFlags::RELOAD));
        assert_eq!(msg.context.document_id, 5);
    }

    #[test]
    fn context_menu_popup_roundtrips_selection_and_cancel() {
        use now_browser_pdu::NowBrowserPopupRspMsg;

        let (channel, mut processor, mut events) = open_channel_with(true, true);
        processor.process(7, &full_capset()).expect("capset");
        let _ = written(&mut events);

        let request = ContextMenuRequest {
            id: 55,
            tab: 3,
            x: 120,
            y: 240,
            items: vec![
                crate::chrome::ContextMenuItem {
                    command_id: 100,
                    label: "Back".to_owned(),
                    enabled: true,
                    separator_before: false,
                },
                crate::chrome::ContextMenuItem {
                    command_id: 200,
                    label: "Print…".to_owned(),
                    enabled: true,
                    separator_before: true,
                },
            ],
        };
        assert!(channel.open_context_menu(&request, 4));
        let sent = written(&mut events);
        let [NowBrowserMessage::PopupShow(show)] = sent.as_slice() else {
            panic!("expected PopupShow, got {sent:?}");
        };
        assert_eq!(
            show.context,
            NowBrowserContext {
                tab_id: 3,
                document_id: 4
            }
        );
        // Back (item 1), Separator (item 2), Print (item 3).
        assert_eq!(show.items.len(), 3);
        assert_eq!(show.items[1].item_type, NowBrowserPopupItemType::SEPARATOR);

        let rsp = encoded(NowBrowserMessage::PopupRsp(NowBrowserPopupRspMsg::selected(
            show.popup_id,
            vec![show.items[2].item_id],
        )));
        processor.process(7, &rsp).expect("rsp");
        assert_eq!(channel.take_context_menu_answers(), [(55, Some(200))]);
    }

    #[test]
    fn favicon_image_cache_and_env_updates_work() {
        use now_browser_pdu::{NowBrowserEnvProperty, NowBrowserEnvUpdateMsg};

        let (channel, mut processor, mut events) = open_channel_with(true, true);
        processor.process(7, &full_capset()).expect("capset");
        let _ = written(&mut events);

        let image_id = channel
            .put_tab_favicon(1, 16, 16, vec![0x89, 0x50, 0x4E, 0x47])
            .expect("cached");
        assert_eq!(channel.tab_favicon_id(1), image_id);
        let sent = written(&mut events);
        assert!(matches!(sent.as_slice(), [NowBrowserMessage::ImagePut(p)] if p.image_id == image_id));

        let env = encoded(NowBrowserMessage::EnvUpdate(NowBrowserEnvUpdateMsg::new(vec![
            NowBrowserEnvProperty::color_scheme(NowBrowserColorScheme::DARK),
            NowBrowserEnvProperty::reduced_motion(true),
            NowBrowserEnvProperty::contrast(NowBrowserContrast::MORE),
            NowBrowserEnvProperty::content_languages("fr-CA,en").unwrap(),
        ])));
        processor.process(7, &env).expect("env");
        assert_eq!(
            channel.take_env_changes(),
            [
                EnvChange::ColorScheme { dark: true },
                EnvChange::ReducedMotion(true),
                EnvChange::Contrast(NowBrowserContrast::MORE),
                EnvChange::Languages("fr-CA,en".to_owned()),
            ]
        );
    }

    #[test]
    fn open_url_validates_http_and_https_schemes_and_text_state_deduplicates() {
        use now_browser_pdu::NowBrowserTextFlags;

        let (channel, mut processor, mut events) = open_channel_with(true, true);
        let capset = encoded(NowBrowserMessage::Capset(
            NowBrowserCapsetMsg::new("client")
                .with_handoff_caps(HANDOFF_CAPS)
                .with_text_caps(TEXT_CAPS),
        ));
        processor.process(7, &capset).expect("capset");
        let _ = written(&mut events);

        for url in [
            NowBrowserOpenUrlMsg::new(1, "https://devolutions.net"),
            NowBrowserOpenUrlMsg::new(0, "http://example.com/path"),
            NowBrowserOpenUrlMsg::new(1, "javascript:alert(1)"),
            NowBrowserOpenUrlMsg::new(1, "file:///etc/passwd"),
        ] {
            processor
                .process(7, &encoded(NowBrowserMessage::OpenUrl(url)))
                .expect("open_url");
        }
        assert_eq!(
            channel.take_open_urls(),
            [
                NowBrowserOpenUrlMsg::new(1, "https://devolutions.net"),
                NowBrowserOpenUrlMsg::new(0, "http://example.com/path"),
            ]
        );

        let mut state = NowBrowserTextStateMsg::unfocused(NowBrowserContext {
            tab_id: 2,
            document_id: 4,
        });
        state.flags = NowBrowserTextFlags::FOCUSED;
        state.caret_rect = NowBrowserRect::new(100, 200, 2, 18);
        channel.publish_text_state(state.clone());
        channel.publish_text_state(state.clone());
        let sent = written(&mut events);
        assert_eq!(sent, [NowBrowserMessage::TextState(state)]);
    }

    #[test]
    fn malformed_message_replies_with_close_invalid_request() {
        let (_channel, mut processor, _events) = open_channel_with(true, true);
        processor.process(7, &full_capset()).expect("capset");
        // NOW_CHANNEL_CAPSET_MSG (class 0x10, type 0x01) is forbidden on NOW-BROWSER.
        let forbidden = [0x00, 0x00, 0x00, 0x00, 0x10, 0x01, 0x00, 0x00];
        let replies = processor.process(7, &forbidden).expect("process");
        let [reply] = replies.as_slice() else {
            panic!("expected close reply");
        };
        let mut bytes = vec![0; reply.size()];
        reply.encode(&mut WriteCursor::new(&mut bytes)).expect("encode");
        let NowBrowserMessage::Close(close) = take_message(&mut bytes, DEFAULT_MAX_MESSAGE_SIZE)
            .expect("decode")
            .expect("whole")
        else {
            panic!("expected Close");
        };
        assert!(close.to_result().is_err());
    }

    #[test]
    fn text_commit_and_composition_messages_are_queued_when_negotiated() {
        let (channel, mut processor, _events) = open_channel_with(true, true);
        let capset = encoded(NowBrowserMessage::Capset(
            NowBrowserCapsetMsg::new("client").with_text_caps(TEXT_CAPS),
        ));
        processor.process(7, &capset).expect("capset");

        let ctx = NowBrowserContext {
            tab_id: 2,
            document_id: 3,
        };
        let comp = NowBrowserTextCompositionMsg::update(ctx, 1, 2, "ni", vec![]);
        let commit = NowBrowserTextCommitMsg::new(ctx, 1, "你好");
        let mut raw = encoded(NowBrowserMessage::TextComposition(comp.clone()));
        raw.extend(encoded(NowBrowserMessage::TextCommit(commit.clone())));
        processor.process(7, &raw).expect("text");
        assert_eq!(
            channel.take_text_inputs(),
            [TextInput::Composition(comp), TextInput::Commit(commit)]
        );
    }

    #[test]
    fn site_permissions_and_client_browser_handoff_roundtrip() {
        use now_browser_pdu::{
            NowBrowserSitePermissionEntry, NowBrowserSitePermissionFlags, NowBrowserSitePermissionSetting,
        };

        let (channel, mut processor, mut events) = open_channel_with(true, true);
        let capset = encoded(NowBrowserMessage::Capset(
            NowBrowserCapsetMsg::new("client")
                .with_prompt_caps(NowBrowserPromptCaps::PERMISSION | NowBrowserPromptCaps::SITE_PERMISSIONS)
                .with_handoff_caps(HANDOFF_CAPS),
        ));
        processor.process(7, &capset).expect("capset");
        let _ = written(&mut events);
        assert!(channel.supports_client_browser());

        let req = NowBrowserSitePermissionsReqMsg::new(11, "https://meet.test");
        let set = NowBrowserSitePermissionSetMsg::new(
            "https://meet.test",
            NowBrowserPermission::CAMERA,
            NowBrowserSitePermissionSetting::BLOCK,
        )
        .expect("set");
        let mut raw = encoded(NowBrowserMessage::SitePermissionsReq(req.clone()));
        raw.extend(encoded(NowBrowserMessage::SitePermissionSet(set.clone())));
        processor.process(7, &raw).expect("site_perms");
        assert_eq!(channel.take_site_permissions_requests(), [req]);
        assert_eq!(channel.take_site_permission_sets(), [set]);

        let rsp = NowBrowserSitePermissionsRspMsg::new(
            11,
            vec![NowBrowserSitePermissionEntry::new(
                NowBrowserOrigin::new("https://meet.test", "meet.test"),
                NowBrowserPermission::CAMERA,
                NowBrowserSitePermissionSetting::ALLOW,
                NowBrowserSitePermissionFlags::POLICY,
                "Camera",
            )],
        );
        channel.answer_site_permissions(rsp.clone());
        assert!(channel.open_external(
            3,
            2,
            NowBrowserOrigin::new("https://meet.test", "meet.test"),
            NowBrowserExternalKind::CLIENT_BROWSER,
            "https://docs.test/guide".to_owned(),
        ));
        let sent = written(&mut events);
        assert!(matches!(
            sent.as_slice(),
            [
                NowBrowserMessage::SitePermissionsRsp(r),
                NowBrowserMessage::OpenExternalReq(ext),
            ] if *r == rsp && ext.kind == NowBrowserExternalKind::CLIENT_BROWSER && ext.url == "https://docs.test/guide"
        ));
    }

    #[test]
    fn omnibox_picker_media_and_env_telemetry_roundtrip() {
        use now_browser_pdu::{
            NowBrowserEnvProperty, NowBrowserEnvUpdateMsg, NowBrowserMediaAction, NowBrowserOmniboxKind,
            NowBrowserOmniboxSuggestion,
        };

        let (channel, mut processor, mut events) = open_channel_with(true, true);
        processor.process(7, &full_capset()).expect("capset");
        let _ = written(&mut events);
        assert!(channel.supports_file_picker(false));
        assert!(channel.supports_file_picker(true));

        let query = NowBrowserOmniboxQueryMsg::new(4, 1, 3, "dev");
        let media_act = NowBrowserMediaActionMsg::new(1, NowBrowserMediaAction::PAUSE, 0);
        let idle = NowBrowserIdleInfo {
            user_idle: true,
            screen_locked: false,
        };
        let env = NowBrowserEnvUpdateMsg::new(vec![NowBrowserEnvProperty::idle(idle)]);
        let mut raw = encoded(NowBrowserMessage::OmniboxQuery(query.clone()));
        raw.extend(encoded(NowBrowserMessage::MediaAction(media_act)));
        raw.extend(encoded(NowBrowserMessage::EnvUpdate(env)));
        processor.process(7, &raw).expect("process");
        assert_eq!(channel.take_omnibox_queries(), [query]);
        assert_eq!(channel.take_media_actions(), [media_act]);
        assert_eq!(channel.take_env_changes(), [EnvChange::Idle(idle)]);

        let result = NowBrowserOmniboxResultMsg::new(
            4,
            "",
            vec![NowBrowserOmniboxSuggestion::new(
                NowBrowserOmniboxKind::OPEN_TAB,
                0,
                "https://devolutions.net",
                "Devolutions",
                "https://devolutions.net",
            )],
        )
        .with_final(true);
        channel.answer_omnibox(result.clone());
        assert_eq!(written(&mut events), [NowBrowserMessage::OmniboxResult(result)]);
    }

    #[test]
    fn server_does_not_echo_client_heartbeat_and_clears_state_on_close() {
        let (channel, mut processor, mut events) = open_channel_with(true, true);
        processor.process(7, &full_capset()).expect("capset");
        let _ = written(&mut events);
        assert_ne!(channel.generation(), 0);

        let hb = encoded(NowBrowserMessage::Heartbeat(NowChannelHeartbeatMsg::default()));
        let replies = processor.process(7, &hb).expect("heartbeat");
        assert!(replies.is_empty(), "server must not echo client heartbeat back");

        let close = encoded(NowBrowserMessage::Close(NowChannelCloseMsg::default()));
        let replies = processor.process(7, &close).expect("close");
        assert!(replies.is_empty());
        assert_eq!(channel.generation(), 0);
    }

    #[test]
    fn full_resync_replays_images_before_tabs_and_all_active_state() {
        use now_browser_pdu::now_proto_pdu::Uuid;
        use now_browser_pdu::{NowBrowserFileRequest, NowBrowserPickerReqPayload, NowBrowserPlaybackState};

        let (channel, mut processor, mut events) = open_channel_with(true, true);
        processor.process(7, &full_capset()).expect("capset");
        let _ = written(&mut events);

        let image_id = channel
            .put_tab_favicon(1, 16, 16, vec![0x89, 0x50, 0x4E, 0x47])
            .expect("favicon");
        let mut tab = NowBrowserTabStateMsg::new(NowBrowserContext {
            tab_id: 1,
            document_id: 2,
        });
        tab.title = "Media Page".to_owned();
        tab.favicon = image_id;
        channel.publish_tabs(std::slice::from_ref(&tab));
        channel.publish_indicators(
            1,
            2,
            NowBrowserIndicators::CAMERA,
            NowBrowserOrigin::new("https://call.test", "call.test"),
        );
        channel.fullscreen(1, 2, true, NowBrowserOrigin::new("https://call.test", "call.test"));
        channel.status_text(1, "https://call.test/room");
        channel.tooltip(1, NowBrowserRect::new(10, 20, 0, 0), "Mute");
        let mut media = NowBrowserMediaSessionMsg::new(1, NowBrowserPlaybackState::PLAYING);
        media.title = "Track".to_owned();
        media.artist = "Artist".to_owned();
        media.album = "Album".to_owned();
        channel.publish_media_session(media);
        channel.publish_notification(NowBrowserNotificationShowMsg::new(
            NowGuid::new(Uuid::from_u128(0x11223344_5566_7788_99aa_bbccddeeff00)),
            1,
            NowBrowserOrigin::new("https://call.test", "call.test"),
            "Ping",
            "Body",
        ));
        channel.send_picker_req(NowBrowserPickerReqMsg::new(
            5,
            NowBrowserContext {
                tab_id: 1,
                document_id: 2,
            },
            NowBrowserRect::default(),
            NowBrowserOrigin::new("https://call.test", "call.test"),
            NowBrowserPickerReqPayload::FileOpen(NowBrowserFileRequest::default()),
        ));
        let _ = written(&mut events);

        // Request RESYNC and verify ImagePut precedes TabState and all active state replays.
        processor
            .process(7, &encoded(NowBrowserMessage::Resync(NowBrowserResyncMsg)))
            .expect("resync");
        channel.publish_tabs(std::slice::from_ref(&tab));
        let sent = written(&mut events);
        assert!(matches!(sent.first(), Some(NowBrowserMessage::Resync(_))));
        let img_idx = sent
            .iter()
            .position(|m| matches!(m, NowBrowserMessage::ImagePut(p) if p.image_id == image_id))
            .expect("ImagePut replayed");
        let tab_idx = sent
            .iter()
            .position(|m| matches!(m, NowBrowserMessage::TabState(_)))
            .expect("TabState replayed");
        assert!(img_idx < tab_idx, "ImagePut must precede TabState on RESYNC");
        assert!(sent.iter().any(|m| matches!(m, NowBrowserMessage::TabIndicators(_))));
        assert!(sent.iter().any(|m| matches!(m, NowBrowserMessage::TabFullscreen(_))));
        assert!(sent.iter().any(|m| matches!(m, NowBrowserMessage::TabStatusText(_))));
        assert!(sent.iter().any(|m| matches!(m, NowBrowserMessage::Tooltip(_))));
        assert!(sent.iter().any(|m| matches!(m, NowBrowserMessage::MediaSession(_))));
        assert!(sent.iter().any(|m| matches!(m, NowBrowserMessage::NotificationShow(_))));
        assert!(sent.iter().any(|m| matches!(m, NowBrowserMessage::PickerReq(_))));
    }

    #[test]
    fn file_save_push_downloads_and_credentials_roundtrip() {
        use now_browser_pdu::{
            NowBrowserCredFieldValue, NowBrowserCredFillRspMsg, NowBrowserCredSaveRspMsg, NowBrowserCredSuggestion,
            NowBrowserCredSuggestionsMsg, NowBrowserTransferCommitRspMsg, NowBrowserTransferWriteRspMsg,
        };

        let (channel, mut processor, mut events) = open_channel_with(true, true);
        processor.process(7, &full_capset()).expect("capset");
        let _ = written(&mut events);

        assert!(channel.supports_file_save());
        assert!(channel.supports_transfer_push());
        assert!(channel.supports_passwords());
        assert!(channel.supports_cred_save());

        let mut raw = encoded(NowBrowserMessage::TransferWriteRsp(NowBrowserTransferWriteRspMsg::new(1)));
        raw.extend(encoded(NowBrowserMessage::TransferCommitRsp(
            NowBrowserTransferCommitRspMsg::new(2),
        )));
        raw.extend(encoded(NowBrowserMessage::TransferCredit(
            NowBrowserTransferCreditMsg::new(3, 65_536),
        )));
        raw.extend(encoded(NowBrowserMessage::CredSuggestions(
            NowBrowserCredSuggestionsMsg::new(
                4,
                NowBrowserContext {
                    tab_id: 1,
                    document_id: 1,
                },
                vec![NowBrowserCredSuggestion::new("c1", "ada", "app.test")],
            ),
        )));
        raw.extend(encoded(NowBrowserMessage::CredFillRsp(NowBrowserCredFillRspMsg::new(
            5,
            vec![NowBrowserCredFieldValue::new(10, "pw")],
        ))));
        raw.extend(encoded(NowBrowserMessage::CredSaveRsp(NowBrowserCredSaveRspMsg::new(
            6,
            NowBrowserDecision::Allow,
            false,
        ))));
        processor.process(7, &raw).expect("process");

        assert_eq!(channel.take_transfer_write_rsps().len(), 1);
        assert_eq!(channel.take_transfer_commit_rsps().len(), 1);
        assert_eq!(channel.take_transfer_credits().len(), 1);
        assert_eq!(channel.take_cred_suggestions().len(), 1);
        assert_eq!(channel.take_cred_fill_rsps().len(), 1);
        assert_eq!(channel.take_cred_save_rsps().len(), 1);
    }
}
