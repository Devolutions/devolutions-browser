//! The client end of NOW-BROWSER: asks the server to leave the tab strip and toolbar to this window, follows every
//! tab's state, sends what the user does with the chrome as tab commands, and takes the questions pages ask.
//!
//! The client opens the channel with its capability set. A server that grants NOW_BROWSER_CAP_TAB_CLIENT_CHROME
//! draws only the page; one that does not, or that never opens the channel, keeps drawing its own chrome, and the
//! window then shows the remote desktop alone. A server that grants prompt capabilities hands this window the
//! questions of those kinds, which it answers; the others stay in the server's bottom bar. Status text, find in page,
//! tabs' history and the downloads each come with their own capability.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use ironrdp_client::rdp::{RdpInputEvent, RdpInputSender};
use ironrdp_core::{Encode, EncodeResult, WriteCursor, ensure_size, impl_as_any};
use ironrdp_dvc::{DvcClientProcessor, DvcEncode, DvcMessage, DvcProcessor, encode_dvc_messages};
use ironrdp_pdu::PduResult;
use ironrdp_svc::ChannelFlags;
use now_browser_pdu::now_proto_pdu::ironrdp_core as now_core;
use now_browser_pdu::now_proto_pdu::{NowChannelCloseMsg, NowGuid, NowProtoError};
use now_browser_pdu::{
    NowBrowserBatteryInfo, NowBrowserCapsetMsg, NowBrowserCertSelectReqMsg, NowBrowserCertSelectRspMsg,
    NowBrowserCertSignReqMsg, NowBrowserCertSignRspMsg, NowBrowserColorScheme, NowBrowserContext, NowBrowserContrast,
    NowBrowserCredCaps, NowBrowserCredFillReqMsg, NowBrowserCredFillRspMsg, NowBrowserCredFormMsg,
    NowBrowserCredSaveReqMsg, NowBrowserCredSaveRspMsg, NowBrowserCredSuggestionsMsg, NowBrowserDecision,
    NowBrowserDownloadAction, NowBrowserDownloadActionMsg, NowBrowserDownloadCaps, NowBrowserDownloadStateMsg,
    NowBrowserEnvCaps, NowBrowserEnvProperty, NowBrowserEnvUpdateMsg, NowBrowserHandoffCaps, NowBrowserIdleInfo,
    NowBrowserImagePutMsg, NowBrowserMediaAction, NowBrowserMediaActionMsg, NowBrowserMediaCaps,
    NowBrowserMediaSessionMsg, NowBrowserMessage, NowBrowserNotificationCaps, NowBrowserNotificationEventKind,
    NowBrowserNotificationEventMsg, NowBrowserNotificationShowMsg, NowBrowserOmniboxQueryMsg,
    NowBrowserOmniboxResultMsg, NowBrowserOpenExternalReqMsg, NowBrowserOpenExternalRspMsg, NowBrowserOpenUrlMsg,
    NowBrowserPermission, NowBrowserPickerCaps, NowBrowserPickerFilesMsg, NowBrowserPickerReqMsg,
    NowBrowserPickerRspMsg, NowBrowserPopupCaps, NowBrowserPopupRspMsg, NowBrowserPopupShowMsg,
    NowBrowserPromptAnswer, NowBrowserPromptCaps, NowBrowserPromptReqMsg, NowBrowserPromptRspMsg, NowBrowserRect,
    NowBrowserScreenInfo, NowBrowserSitePermissionSetMsg, NowBrowserSitePermissionSetting,
    NowBrowserSitePermissionsReqMsg, NowBrowserSitePermissionsRspMsg, NowBrowserTabCaps, NowBrowserTabCommandMsg,
    NowBrowserTabFindResultMsg, NowBrowserTabHistoryReqMsg, NowBrowserTabHistoryRspMsg, NowBrowserTabIndicatorsMsg,
    NowBrowserTabStateMsg, NowBrowserTextCaps, NowBrowserTextCommitMsg, NowBrowserTextStateMsg,
    NowBrowserTransferCaps, NowBrowserTransferCloseMsg, NowBrowserTransferCommitReqMsg,
    NowBrowserTransferCommitRspMsg, NowBrowserTransferCreditMsg, NowBrowserTransferOpenMsg,
    NowBrowserTransferPushMsg, NowBrowserTransferReadReqMsg, NowBrowserTransferReadRspMsg,
    NowBrowserTransferWriteReqMsg, NowBrowserTransferWriteRspMsg,
};

/// The four-byte size and the class, type and flags in front of every NOW-BROWSER message body.
const HEADER_SIZE: usize = 8;

/// Maximum total image cache bytes this client advertises in `NOW_BROWSER_CAPSET_MSG`.
pub const CLIENT_MAX_IMAGE_CACHE_SIZE: u32 = 4 * 1024 * 1024;
/// Default heartbeat interval hint advertised by this client (seconds).
pub const CLIENT_HEARTBEAT_INTERVAL_SECS: u32 = 30;

/// What the server leaves to the window, as it answered the capabilities.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Granted {
    /// The window draws the tab strip and toolbar.
    pub chrome: bool,
    /// The window shows each tab's status text.
    pub status_text: bool,
    /// The window finds in pages.
    pub find: bool,
    /// The window shows tabs' history.
    pub history: bool,
    /// The window queries the server for omnibox suggestions (open tabs / server history).
    pub omnibox: bool,
    /// The window lists the downloads.
    pub downloads: bool,
    /// The window goes fullscreen with the page.
    pub fullscreen: bool,
    /// The window shows trusted media/location usage indicators.
    pub indicators: bool,
    /// The window renders page context menus natively.
    pub context_menu: bool,
    /// The window renders credential/form autofill popups natively.
    pub autofill_popup: bool,
    /// The window renders page hover tooltips natively.
    pub tooltip: bool,
    /// The window serves native OS open-file pickers with Transfer READ streams.
    pub file_picker: bool,
    /// The window serves native OS folder pickers with Transfer READ streams.
    pub folder_picker: bool,
    /// The window serves native OS save-file pickers with Transfer WRITE streams.
    pub file_save: bool,
    /// The window receives server-sent PNG favicons via the Transfer image cache.
    pub images: bool,
    /// The window serves writable Transfer streams (`WRITE` + `COMMIT`).
    pub transfer_write: bool,
    /// The window accepts server-pushed download streams (`PUSH` + `CREDIT`).
    pub transfer_push: bool,
    /// The window handles external protocol handoff requests locally.
    pub external_handoff: bool,
    /// The window handles "Open in local browser" web link handoffs locally.
    pub client_browser_handoff: bool,
    /// The window can ask the server to open `http:`/`https:` URLs directly.
    pub open_url: bool,
    /// The window can query and update server-side site permissions.
    pub site_permissions: bool,
    /// The window pushes host color-scheme preference to the server.
    pub env_appearance: bool,
    /// The window reports battery telemetry to the server.
    pub env_power: bool,
    /// The window reports user idle telemetry to the server.
    pub env_idle: bool,
    /// The window reports screen geometry telemetry to the server.
    pub env_screens: bool,
    /// The window sends committed IME / Unicode text over `NOW_BROWSER_TEXT_COMMIT_MSG`.
    pub text_composition: bool,
    /// The window displays web notifications natively.
    pub notifications: bool,
    /// The window receives media session metadata and can dispatch media actions.
    pub media_session: bool,
    /// The window provides password autofill suggestions & fill values.
    pub cred_passwords: bool,
    /// The window handles credential save prompts.
    pub cred_save: bool,
    /// Negotiated heartbeat interval in seconds (0 when disabled).
    pub heartbeat_interval: u32,
}

impl Granted {
    fn from_capset(capset: &NowBrowserCapsetMsg) -> Self {
        let tabs = capset.tab_caps();
        let prompts = capset.prompt_caps();
        let downloads = capset.download_caps();
        let popups = capset.popup_caps();
        let picker = capset.picker_caps();
        let transfer = capset.transfer_caps();
        let handoff = capset.handoff_caps();
        let env = capset.env_caps();
        let text = capset.text_caps();
        let notifications = capset.notification_caps();
        let media = capset.media_caps();
        let cred = capset.cred_caps();
        let can_stream =
            picker.contains(NowBrowserPickerCaps::DELIVER_STREAM) && transfer.contains(NowBrowserTransferCaps::READ);
        let can_write_stream =
            picker.contains(NowBrowserPickerCaps::DELIVER_STREAM) && transfer.contains(NowBrowserTransferCaps::WRITE);
        Self {
            chrome: tabs.contains(NowBrowserTabCaps::CLIENT_CHROME),
            status_text: tabs.contains(NowBrowserTabCaps::STATUS_TEXT),
            find: tabs.contains(NowBrowserTabCaps::FIND),
            history: tabs.contains(NowBrowserTabCaps::HISTORY),
            omnibox: tabs.contains(NowBrowserTabCaps::OMNIBOX),
            downloads: downloads.contains(NowBrowserDownloadCaps::STATE),
            fullscreen: tabs.contains(NowBrowserTabCaps::FULLSCREEN),
            indicators: tabs.contains(NowBrowserTabCaps::INDICATORS),
            context_menu: popups.contains(NowBrowserPopupCaps::CONTEXT_MENU),
            autofill_popup: popups.contains(NowBrowserPopupCaps::AUTOFILL),
            tooltip: popups.contains(NowBrowserPopupCaps::TOOLTIP),
            file_picker: can_stream && picker.contains(NowBrowserPickerCaps::FILE_OPEN),
            folder_picker: can_stream && picker.contains(NowBrowserPickerCaps::FOLDER),
            file_save: can_write_stream && picker.contains(NowBrowserPickerCaps::FILE_SAVE),
            images: transfer.contains(NowBrowserTransferCaps::IMAGES),
            transfer_write: transfer.contains(NowBrowserTransferCaps::WRITE),
            transfer_push: transfer.contains(NowBrowserTransferCaps::PUSH),
            external_handoff: handoff.contains(NowBrowserHandoffCaps::EXTERNAL),
            client_browser_handoff: handoff.contains(NowBrowserHandoffCaps::CLIENT_BROWSER),
            open_url: handoff.contains(NowBrowserHandoffCaps::OPEN_URL),
            site_permissions: prompts.contains(NowBrowserPromptCaps::SITE_PERMISSIONS),
            env_appearance: env.contains(NowBrowserEnvCaps::APPEARANCE),
            env_power: env.contains(NowBrowserEnvCaps::POWER),
            env_idle: env.contains(NowBrowserEnvCaps::IDLE),
            env_screens: env.contains(NowBrowserEnvCaps::SCREENS),
            text_composition: text.contains(NowBrowserTextCaps::COMPOSITION),
            notifications: notifications.contains(NowBrowserNotificationCaps::SHOW),
            media_session: media.contains(NowBrowserMediaCaps::SESSION),
            cred_passwords: cred.contains(NowBrowserCredCaps::PASSWORDS),
            cred_save: cred.contains(NowBrowserCredCaps::SAVE),
            heartbeat_interval: capset.heartbeat_interval.unwrap_or(60),
        }
    }
}

/// What the window learns from the channel.
#[derive(Debug, Clone, PartialEq)]
pub enum Update {
    /// The server answered the capabilities with what it leaves to this window.
    Joined(Granted),
    /// A tab's state, with the fields that changed since its last state.
    Tab(NowBrowserTabStateMsg),
    /// A tab went away.
    Closed(u32),
    /// Every tab follows anew: forget them all.
    Resync,
    /// A page asks a question, which the window answers with [`Link::answer`].
    Prompt(Box<NowBrowserPromptReqMsg>),
    /// The question with this request identifier is no longer asked.
    PromptGone(u32),
    /// A tab's status text, such as a hovered link's target; empty hides it.
    StatusText { tab: u32, text: String },
    /// How find in page goes in a tab.
    Found(NowBrowserTabFindResultMsg),
    /// The answer to [`Link::history`].
    History(NowBrowserTabHistoryRspMsg),
    /// A download's state, whole.
    Download(Box<NowBrowserDownloadStateMsg>),
    /// A download left the list.
    DownloadGone(u32),
    /// A tab's page entered fullscreen, or left it when `entered` is false; `origin` names the site, for the hint.
    Fullscreen { tab: u32, entered: bool, origin: String },
    /// A tab's active media/sensor usage indicators changed.
    Indicators(NowBrowserTabIndicatorsMsg),
    /// The server wants the window to show a native popup (such as a page context menu).
    PopupShow(Box<NowBrowserPopupShowMsg>),
    /// The server dismissed popup `popup_id`.
    PopupHide(u32),
    /// A tab's hover tooltip text and anchor; empty text hides it.
    Tooltip {
        tab: u32,
        text: String,
        anchor: NowBrowserRect,
    },
    /// The server uploaded a re-encoded PNG image for the tab favicon cache.
    ImagePut(Box<NowBrowserImagePutMsg>),
    /// The server evicted an image from the tab favicon cache.
    ImageDelete(u32),
    /// A page asked to open an external custom-scheme URL locally.
    OpenExternal(Box<NowBrowserOpenExternalReqMsg>),
    /// The server asked the window to show a web notification.
    NotificationShow(Box<NowBrowserNotificationShowMsg>),
    /// The server dismissed a previously shown web notification.
    NotificationClose(NowGuid),
    /// The server reported updated IME / editable-field caret state for a tab.
    TextState(Box<NowBrowserTextStateMsg>),
    /// The server answered a site permissions query (or pushed an update when `request_id() == 0`).
    SitePermissions(Box<NowBrowserSitePermissionsRspMsg>),
    /// The server answered an omnibox autocomplete query.
    Omnibox(Box<NowBrowserOmniboxResultMsg>),
    /// The server asked the client to open a native OS file or folder picker.
    PickerReq(Box<NowBrowserPickerReqMsg>),
    /// The server withdrew an outstanding picker request.
    PickerCancel(u32),
    /// The server requested a positioned chunk from a client-opened Transfer read stream.
    TransferReadReq(NowBrowserTransferReadReqMsg),
    /// The server requested a positioned write chunk on a client-opened Transfer save stream.
    TransferWriteReq(Box<NowBrowserTransferWriteReqMsg>),
    /// The server asked to flush and atomically commit a client-opened Transfer save stream.
    TransferCommitReq(NowBrowserTransferCommitReqMsg),
    /// The server opened a server-owned pushed download stream.
    TransferOpen(Box<NowBrowserTransferOpenMsg>),
    /// The server pushed a chunk for a server-owned download stream.
    TransferPush(Box<NowBrowserTransferPushMsg>),
    /// The server closed a Transfer stream.
    TransferClose { stream_id: u32, commit: bool },
    /// The server updated a tab's active media session metadata.
    MediaSession(Box<NowBrowserMediaSessionMsg>),
    /// The server cleared a tab's active media session.
    MediaCleared(u32),
    /// The server reported a focused fillable credential form.
    CredForm(Box<NowBrowserCredFormMsg>),
    /// The server asked for secret field values for a chosen suggestion.
    CredFillReq(Box<NowBrowserCredFillReqMsg>),
    /// The server offered to save submitted credentials.
    CredSaveReq(Box<NowBrowserCredSaveReqMsg>),
    /// The server asked to select a client TLS certificate.
    CertSelectReq(Box<NowBrowserCertSelectReqMsg>),
    /// The server asked to sign TLS handshake data with a selected certificate key.
    CertSignReq(Box<NowBrowserCertSignReqMsg>),
    /// The server released a previously selected certificate key.
    CertRelease(u32),
    /// The channel closed: the server draws the chrome again, and takes back the questions it handed over.
    Gone,
}

/// Where the processor hands what the server says.
pub type Deliver = Arc<dyn Fn(Update) + Send + Sync>;

/// The tab capabilities a window that draws the chrome asks for: with it the status text, find in page, history and
/// indicators.
pub const CHROME_CAPS: NowBrowserTabCaps = NowBrowserTabCaps::CLIENT_CHROME
    .union(NowBrowserTabCaps::STATE)
    .union(NowBrowserTabCaps::FULLSCREEN)
    .union(NowBrowserTabCaps::STATUS_TEXT)
    .union(NowBrowserTabCaps::FIND)
    .union(NowBrowserTabCaps::HISTORY)
    .union(NowBrowserTabCaps::INDICATORS)
    .union(NowBrowserTabCaps::OMNIBOX);

/// The download capabilities a window that lists downloads asks for.
pub const DOWNLOAD_CAPS: NowBrowserDownloadCaps = NowBrowserDownloadCaps::STATE;

/// The prompt capabilities a window that answers questions asks for: the kinds the server hands over.
pub const PROMPT_CAPS: NowBrowserPromptCaps = NowBrowserPromptCaps::PERMISSION
    .union(NowBrowserPromptCaps::JS_DIALOG)
    .union(NowBrowserPromptCaps::HTTP_AUTH)
    .union(NowBrowserPromptCaps::SITE_PERMISSIONS);

/// The popup capabilities a window that renders native context menus, autofill menus, and page tooltips asks for.
pub const POPUP_CAPS: NowBrowserPopupCaps = NowBrowserPopupCaps::CONTEXT_MENU
    .union(NowBrowserPopupCaps::AUTOFILL)
    .union(NowBrowserPopupCaps::TOOLTIP);

/// The picker capabilities a window that serves native OS open/save file and folder pickers asks for.
pub const PICKER_CAPS: NowBrowserPickerCaps = NowBrowserPickerCaps::FILE_OPEN
    .union(NowBrowserPickerCaps::FOLDER)
    .union(NowBrowserPickerCaps::FILE_SAVE)
    .union(NowBrowserPickerCaps::DELIVER_STREAM)
    .union(NowBrowserPickerCaps::WRITE);

/// The transfer capabilities a window that displays favicons, serves picked-file read/write streams, and accepts
/// pushed downloads asks for.
pub const TRANSFER_CAPS: NowBrowserTransferCaps = NowBrowserTransferCaps::IMAGES
    .union(NowBrowserTransferCaps::READ)
    .union(NowBrowserTransferCaps::WRITE)
    .union(NowBrowserTransferCaps::PUSH);

/// The handoff capabilities a window that opens custom-scheme or local-browser links and hands URLs to the server asks for.
pub const HANDOFF_CAPS: NowBrowserHandoffCaps = NowBrowserHandoffCaps::EXTERNAL
    .union(NowBrowserHandoffCaps::CLIENT_BROWSER)
    .union(NowBrowserHandoffCaps::OPEN_URL);

/// The environment capabilities a window that synchronizes appearance, languages, and idle state asks for.
pub const ENV_CAPS: NowBrowserEnvCaps = NowBrowserEnvCaps::APPEARANCE
    .union(NowBrowserEnvCaps::LANGUAGES)
    .union(NowBrowserEnvCaps::IDLE);

/// The text input capabilities a window that sends IME / composed text commits asks for.
pub const TEXT_CAPS: NowBrowserTextCaps = NowBrowserTextCaps::COMPOSITION;

/// The notification capabilities a window that shows web notification toasts asks for.
pub const NOTIFICATION_CAPS: NowBrowserNotificationCaps = NowBrowserNotificationCaps::SHOW;

/// The media session capabilities this window advertises.
pub const MEDIA_CAPS: NowBrowserMediaCaps = NowBrowserMediaCaps::SESSION;

/// The credential capabilities this window advertises (password autofill + save prompts).
pub const CRED_CAPS: NowBrowserCredCaps = NowBrowserCredCaps::PASSWORDS.union(NowBrowserCredCaps::SAVE);

/// The window's handle on the channel: it sends tab commands and answers while the channel is open.
#[derive(Clone)]
pub struct Link {
    channel: Arc<Mutex<Option<u32>>>,
    max_message_size: Arc<AtomicU32>,
    tab_caps: NowBrowserTabCaps,
    prompt_caps: NowBrowserPromptCaps,
    download_caps: NowBrowserDownloadCaps,
    popup_caps: NowBrowserPopupCaps,
    picker_caps: NowBrowserPickerCaps,
    transfer_caps: NowBrowserTransferCaps,
    handoff_caps: NowBrowserHandoffCaps,
    env_caps: NowBrowserEnvCaps,
    text_caps: NowBrowserTextCaps,
    notification_caps: NowBrowserNotificationCaps,
    media_caps: NowBrowserMediaCaps,
    cred_caps: NowBrowserCredCaps,
}

impl Default for Link {
    fn default() -> Self {
        Self::new(CHROME_CAPS, PROMPT_CAPS, DOWNLOAD_CAPS)
    }
}

impl Link {
    /// A link that asks the server for these capabilities.
    pub fn new(
        tab_caps: NowBrowserTabCaps,
        prompt_caps: NowBrowserPromptCaps,
        download_caps: NowBrowserDownloadCaps,
    ) -> Self {
        let client_chrome = tab_caps.contains(NowBrowserTabCaps::CLIENT_CHROME);
        Self {
            channel: Arc::default(),
            max_message_size: Arc::new(AtomicU32::new(now_browser_pdu::DEFAULT_MAX_MESSAGE_SIZE)),
            tab_caps,
            prompt_caps,
            download_caps,
            popup_caps: if client_chrome {
                POPUP_CAPS
            } else {
                NowBrowserPopupCaps::empty()
            },
            picker_caps: if client_chrome {
                PICKER_CAPS
            } else {
                NowBrowserPickerCaps::empty()
            },
            transfer_caps: if client_chrome {
                TRANSFER_CAPS
            } else {
                NowBrowserTransferCaps::empty()
            },
            handoff_caps: if client_chrome {
                HANDOFF_CAPS
            } else {
                NowBrowserHandoffCaps::empty()
            },
            env_caps: if client_chrome {
                ENV_CAPS
            } else {
                NowBrowserEnvCaps::empty()
            },
            text_caps: if client_chrome {
                TEXT_CAPS
            } else {
                NowBrowserTextCaps::empty()
            },
            notification_caps: if client_chrome {
                NOTIFICATION_CAPS
            } else {
                NowBrowserNotificationCaps::empty()
            },
            media_caps: if client_chrome {
                MEDIA_CAPS
            } else {
                NowBrowserMediaCaps::empty()
            },
            cred_caps: if client_chrome {
                CRED_CAPS
            } else {
                NowBrowserCredCaps::empty()
            },
        }
    }

    /// The processor the session registers, which hands what the server says to `deliver`.
    pub fn processor(&self, deliver: Deliver) -> Processor {
        Processor {
            channel: Arc::clone(&self.channel),
            shared_max_message_size: Arc::clone(&self.max_message_size),
            tab_caps: self.tab_caps,
            prompt_caps: self.prompt_caps,
            download_caps: self.download_caps,
            popup_caps: self.popup_caps,
            picker_caps: self.picker_caps,
            transfer_caps: self.transfer_caps,
            handoff_caps: self.handoff_caps,
            env_caps: self.env_caps,
            text_caps: self.text_caps,
            notification_caps: self.notification_caps,
            media_caps: self.media_caps,
            cred_caps: self.cred_caps,
            deliver,
            buffer: Vec::new(),
            asked: None,
            max_message_size: now_browser_pdu::DEFAULT_MAX_MESSAGE_SIZE,
        }
    }

    /// Negotiated maximum NOW-BROWSER message frame size in bytes.
    pub fn max_message_size(&self) -> u32 {
        self.max_message_size.load(Ordering::Relaxed)
    }

    /// Sends `command` to the server, or drops it when the channel is closed.
    pub fn send(&self, input: &RdpInputSender, command: NowBrowserTabCommandMsg) {
        self.send_message(input, NowBrowserMessage::TabCommand(command));
    }

    /// Answers the question with request identifier `request_id`, or drops the answer when the channel is closed.
    pub fn answer(
        &self,
        input: &RdpInputSender,
        request_id: u32,
        decision: NowBrowserDecision,
        answer: &NowBrowserPromptAnswer,
    ) {
        match NowBrowserPromptRspMsg::new(request_id, decision, answer) {
            Ok(response) => self.send_message(input, NowBrowserMessage::PromptRsp(response)),
            Err(error) => tracing::warn!(%error, request_id, "Prompt answer could not be encoded"),
        }
    }

    /// Asks for tab `tab_id`'s history, which comes back as [`Update::History`] with `request_id`.
    pub fn history(&self, input: &RdpInputSender, request_id: u32, tab_id: u32) {
        self.send_message(
            input,
            NowBrowserMessage::TabHistoryReq(NowBrowserTabHistoryReqMsg::new(request_id, tab_id)),
        );
    }

    /// Asks the server to act on download `download_id`.
    pub fn download(&self, input: &RdpInputSender, download_id: u32, action: NowBrowserDownloadAction) {
        self.send_message(
            input,
            NowBrowserMessage::DownloadAction(NowBrowserDownloadActionMsg::new(download_id, action)),
        );
    }

    /// Reports that the user selected `item_id` in popup `popup_id`.
    pub fn popup_select(&self, input: &RdpInputSender, popup_id: u32, item_id: u32) {
        self.send_message(
            input,
            NowBrowserMessage::PopupRsp(NowBrowserPopupRspMsg::selected(popup_id, vec![item_id])),
        );
    }

    /// Reports that popup `popup_id` was cancelled without a selection.
    pub fn popup_cancel(&self, input: &RdpInputSender, popup_id: u32) {
        self.send_message(
            input,
            NowBrowserMessage::PopupRsp(NowBrowserPopupRspMsg::cancelled(popup_id)),
        );
    }

    /// Pushes the host's preferred appearance (color scheme, reduced motion, contrast) to the server.
    pub fn env_appearance(
        &self,
        input: &RdpInputSender,
        dark: bool,
        reduced_motion: bool,
        contrast: NowBrowserContrast,
    ) {
        let scheme = if dark {
            NowBrowserColorScheme::DARK
        } else {
            NowBrowserColorScheme::LIGHT
        };
        self.send_message(
            input,
            NowBrowserMessage::EnvUpdate(NowBrowserEnvUpdateMsg::new(vec![
                NowBrowserEnvProperty::color_scheme(scheme),
                NowBrowserEnvProperty::reduced_motion(reduced_motion),
                NowBrowserEnvProperty::contrast(contrast),
            ])),
        );
    }

    /// Queries the server's stored / policy-enforced permissions for `origin` (or all origins when empty).
    pub fn site_permissions_req(&self, input: &RdpInputSender, request_id: u32, origin: impl Into<String>) {
        self.send_message(
            input,
            NowBrowserMessage::SitePermissionsReq(NowBrowserSitePermissionsReqMsg::new(request_id, origin)),
        );
    }

    /// Updates or resets a site permission on the server.
    pub fn site_permission_set(
        &self,
        input: &RdpInputSender,
        origin: impl Into<String>,
        permission: NowBrowserPermission,
        setting: NowBrowserSitePermissionSetting,
    ) {
        match NowBrowserSitePermissionSetMsg::new(origin, permission, setting) {
            Ok(msg) => self.send_message(input, NowBrowserMessage::SitePermissionSet(msg)),
            Err(error) => tracing::debug!(%error, "Ignored invalid site permission origin"),
        }
    }

    /// Answers an external protocol handoff request.
    pub fn open_external_rsp(&self, input: &RdpInputSender, request_id: u32, decision: NowBrowserDecision) {
        self.send_message(
            input,
            NowBrowserMessage::OpenExternalRsp(NowBrowserOpenExternalRspMsg::new(request_id, decision)),
        );
    }

    /// Asks the server to open an `http:` or `https:` URL with the given disposition (`0` current, `1` new tab).
    #[allow(dead_code)]
    pub fn open_url(&self, input: &RdpInputSender, disposition: u8, url: impl Into<String>) {
        self.send_message(
            input,
            NowBrowserMessage::OpenUrl(NowBrowserOpenUrlMsg::new(disposition, url)),
        );
    }

    /// Commits IME or composed Unicode text directly into `(tab_id, document_id)`.
    pub fn text_commit(&self, input: &RdpInputSender, tab_id: u32, document_id: u32, text: &str) {
        self.send_message(
            input,
            NowBrowserMessage::TextCommit(NowBrowserTextCommitMsg::new(
                NowBrowserContext { tab_id, document_id },
                0,
                text,
            )),
        );
    }

    /// Reports a user interaction on a shown web notification.
    pub fn notification_event(
        &self,
        input: &RdpInputSender,
        notification_id: NowGuid,
        event: NowBrowserNotificationEventKind,
    ) {
        self.send_message(
            input,
            NowBrowserMessage::NotificationEvent(NowBrowserNotificationEventMsg::new(notification_id, event)),
        );
    }

    /// Queries the server for omnibox suggestions matching `text`.
    pub fn omnibox_query(&self, input: &RdpInputSender, request_id: u32, tab_id: u32, cursor: u32, text: &str) {
        self.send_message(
            input,
            NowBrowserMessage::OmniboxQuery(NowBrowserOmniboxQueryMsg::new(request_id, tab_id, cursor, text)),
        );
    }

    /// Opens a client-owned Transfer stream on the server (for picked files).
    pub fn transfer_open(&self, input: &RdpInputSender, msg: NowBrowserTransferOpenMsg) {
        self.send_message(input, NowBrowserMessage::TransferOpen(msg));
    }

    /// Sends a positioned chunk read response for a Transfer read stream.
    pub fn transfer_read_rsp(&self, input: &RdpInputSender, rsp: NowBrowserTransferReadRspMsg) {
        self.send_message(input, NowBrowserMessage::TransferReadRsp(rsp));
    }

    /// Sends a positioned chunk write response for a Transfer save stream.
    pub fn transfer_write_rsp(&self, input: &RdpInputSender, rsp: NowBrowserTransferWriteRspMsg) {
        self.send_message(input, NowBrowserMessage::TransferWriteRsp(rsp));
    }

    /// Sends a commit response for a Transfer save stream.
    pub fn transfer_commit_rsp(&self, input: &RdpInputSender, rsp: NowBrowserTransferCommitRspMsg) {
        self.send_message(input, NowBrowserMessage::TransferCommitRsp(rsp));
    }

    /// Grants flow-control credit for a server-pushed Transfer download stream.
    pub fn transfer_credit(&self, input: &RdpInputSender, msg: NowBrowserTransferCreditMsg) {
        self.send_message(input, NowBrowserMessage::TransferCredit(msg));
    }

    /// Closes a Transfer stream.
    pub fn transfer_close(&self, input: &RdpInputSender, msg: NowBrowserTransferCloseMsg) {
        self.send_message(input, NowBrowserMessage::TransferClose(msg));
    }

    /// Sends autofill credential suggestions (labels only) for a reported form.
    pub fn cred_suggestions(&self, input: &RdpInputSender, msg: NowBrowserCredSuggestionsMsg) {
        self.send_message(input, NowBrowserMessage::CredSuggestions(msg));
    }

    /// Sends requested credential field values for a chosen suggestion.
    pub fn cred_fill_rsp(&self, input: &RdpInputSender, rsp: NowBrowserCredFillRspMsg) {
        self.send_message(input, NowBrowserMessage::CredFillRsp(rsp));
    }

    /// Sends the user's decision for a credential save request.
    pub fn cred_save_rsp(&self, input: &RdpInputSender, rsp: NowBrowserCredSaveRspMsg) {
        self.send_message(input, NowBrowserMessage::CredSaveRsp(rsp));
    }

    /// Answers a client certificate selection request.
    pub fn cert_select_rsp(&self, input: &RdpInputSender, rsp: NowBrowserCertSelectRspMsg) {
        self.send_message(input, NowBrowserMessage::CertSelectRsp(rsp));
    }

    /// Answers a client certificate signing request.
    pub fn cert_sign_rsp(&self, input: &RdpInputSender, rsp: NowBrowserCertSignRspMsg) {
        self.send_message(input, NowBrowserMessage::CertSignRsp(rsp));
    }

    /// Sends overflow picked-file entries before `NOW_BROWSER_PICKER_RSP_MSG`.
    pub fn picker_files(&self, input: &RdpInputSender, msg: NowBrowserPickerFilesMsg) {
        self.send_message(input, NowBrowserMessage::PickerFiles(msg));
    }

    /// Sends the final answer to a `NOW_BROWSER_PICKER_REQ_MSG`.
    pub fn picker_rsp(&self, input: &RdpInputSender, rsp: NowBrowserPickerRspMsg) {
        self.send_message(input, NowBrowserMessage::PickerRsp(rsp));
    }

    /// Sends optional battery, idle, and screen geometry telemetry over `NOW_BROWSER_ENV_UPDATE_MSG`.
    pub fn env_telemetry(
        &self,
        input: &RdpInputSender,
        battery: Option<NowBrowserBatteryInfo>,
        idle: Option<NowBrowserIdleInfo>,
        screens: Option<&[NowBrowserScreenInfo]>,
    ) {
        let mut props = Vec::new();
        if let Some(battery) = battery {
            props.push(NowBrowserEnvProperty::battery(&battery));
        }
        if let Some(idle) = idle {
            props.push(NowBrowserEnvProperty::idle(idle));
        }
        if let Some(screens) = screens
            && let Ok(prop) = NowBrowserEnvProperty::screens(screens)
        {
            props.push(prop);
        }
        if !props.is_empty() {
            self.send_message(input, NowBrowserMessage::EnvUpdate(NowBrowserEnvUpdateMsg::new(props)));
        }
    }

    /// Sends a media session control action (`PLAY`, `PAUSE`, `NEXT_TRACK`, etc.) to `tab_id`.
    #[allow(dead_code)]
    pub fn media_action(&self, input: &RdpInputSender, tab_id: u32, action: NowBrowserMediaAction, seek_ms: u64) {
        self.send_message(
            input,
            NowBrowserMessage::MediaAction(NowBrowserMediaActionMsg::new(tab_id, action, seek_ms)),
        );
    }

    fn send_message(&self, input: &RdpInputSender, message: NowBrowserMessage) {
        let Some(channel_id) = *self.channel.lock().expect("channel lock poisoned") else {
            tracing::debug!("Browser channel message dropped: the channel is closed");
            return;
        };
        let result = encode(&message)
            .and_then(|message| Ok(encode_dvc_messages(channel_id, vec![message], ChannelFlags::empty())?))
            .and_then(|messages| {
                input
                    .try_send(RdpInputEvent::SendDvcMessages { channel_id, messages })
                    .map_err(|error| anyhow::anyhow!("{error}"))
            });
        if let Err(error) = result {
            tracing::warn!(
                error = format!("{error:#}"),
                "Browser channel message could not be sent"
            );
        }
    }
}

/// The dynamic channel processor for NOW-BROWSER.
pub struct Processor {
    channel: Arc<Mutex<Option<u32>>>,
    shared_max_message_size: Arc<AtomicU32>,
    tab_caps: NowBrowserTabCaps,
    prompt_caps: NowBrowserPromptCaps,
    download_caps: NowBrowserDownloadCaps,
    popup_caps: NowBrowserPopupCaps,
    picker_caps: NowBrowserPickerCaps,
    transfer_caps: NowBrowserTransferCaps,
    handoff_caps: NowBrowserHandoffCaps,
    env_caps: NowBrowserEnvCaps,
    text_caps: NowBrowserTextCaps,
    notification_caps: NowBrowserNotificationCaps,
    media_caps: NowBrowserMediaCaps,
    cred_caps: NowBrowserCredCaps,
    deliver: Deliver,
    /// Bytes of a message split across DVC messages.
    buffer: Vec<u8>,
    /// The capabilities sent, until the server answers them.
    asked: Option<NowBrowserCapsetMsg>,
    /// Negotiated maximum message body size in bytes.
    max_message_size: u32,
}

impl_as_any!(Processor);

impl Processor {
    /// Applies one message from the server and returns the replies.
    fn handle(&mut self, message: NowBrowserMessage) -> Vec<NowBrowserMessage> {
        match message {
            NowBrowserMessage::Capset(reply) => {
                let Some(asked) = self.asked.take() else {
                    tracing::warn!("Browser channel capabilities arrived twice");
                    return Vec::new();
                };
                if let Err(error) = asked.check_reply(&reply) {
                    tracing::warn!(%error, "Browser channel reply is not one this client can use");
                    self.gone();
                    return NowChannelCloseMsg::from_error(NowProtoError::InvalidRequest)
                        .ok()
                        .into_iter()
                        .map(NowBrowserMessage::Close)
                        .collect();
                }
                self.max_message_size = reply.max_message_size;
                self.shared_max_message_size
                    .store(reply.max_message_size, Ordering::Relaxed);
                let granted = Granted::from_capset(&reply);
                tracing::info!(
                    server = %reply.client_name,
                    tabs = ?reply.tab_caps(),
                    prompts = ?reply.prompt_caps(),
                    downloads = ?reply.download_caps(),
                    popups = ?reply.popup_caps(),
                    transfer = ?reply.transfer_caps(),
                    handoff = ?reply.handoff_caps(),
                    env = ?reply.env_caps(),
                    notifications = ?reply.notification_caps(),
                    media = ?reply.media_caps(),
                    cred = ?reply.cred_caps(),
                    max_message_size = reply.max_message_size,
                    "Browser channel negotiated"
                );
                (self.deliver)(Update::Joined(granted));
                Vec::new()
            }
            NowBrowserMessage::TabState(state) => {
                (self.deliver)(Update::Tab(state));
                Vec::new()
            }
            NowBrowserMessage::TabClosed(closed) => {
                (self.deliver)(Update::Closed(closed.tab_id));
                Vec::new()
            }
            NowBrowserMessage::PromptReq(request) => {
                (self.deliver)(Update::Prompt(Box::new(request)));
                Vec::new()
            }
            NowBrowserMessage::PromptCancel(cancel) => {
                (self.deliver)(Update::PromptGone(cancel.request_id));
                Vec::new()
            }
            NowBrowserMessage::TabStatusText(status) => {
                (self.deliver)(Update::StatusText {
                    tab: status.tab_id,
                    text: status.text,
                });
                Vec::new()
            }
            NowBrowserMessage::TabFindResult(found) => {
                (self.deliver)(Update::Found(found));
                Vec::new()
            }
            NowBrowserMessage::TabHistoryRsp(history) => {
                (self.deliver)(Update::History(history));
                Vec::new()
            }
            NowBrowserMessage::DownloadState(download) => {
                (self.deliver)(Update::Download(Box::new(download)));
                Vec::new()
            }
            NowBrowserMessage::TabFullscreen(fullscreen) => {
                (self.deliver)(Update::Fullscreen {
                    tab: fullscreen.context.tab_id,
                    entered: fullscreen
                        .flags
                        .contains(now_browser_pdu::NowBrowserFullscreenFlags::ENTERED),
                    origin: fullscreen.origin.display,
                });
                Vec::new()
            }
            NowBrowserMessage::TabIndicators(indicators) => {
                (self.deliver)(Update::Indicators(indicators));
                Vec::new()
            }
            NowBrowserMessage::PopupShow(popup) => {
                (self.deliver)(Update::PopupShow(Box::new(popup)));
                Vec::new()
            }
            NowBrowserMessage::PopupHide(hide) => {
                (self.deliver)(Update::PopupHide(hide.popup_id));
                Vec::new()
            }
            NowBrowserMessage::Tooltip(tooltip) => {
                (self.deliver)(Update::Tooltip {
                    tab: tooltip.tab_id,
                    text: tooltip.text,
                    anchor: tooltip.anchor,
                });
                Vec::new()
            }
            NowBrowserMessage::ImagePut(image) => {
                (self.deliver)(Update::ImagePut(Box::new(image)));
                Vec::new()
            }
            NowBrowserMessage::ImageDelete(delete) => {
                (self.deliver)(Update::ImageDelete(delete.image_id));
                Vec::new()
            }
            NowBrowserMessage::OpenExternalReq(request) => {
                (self.deliver)(Update::OpenExternal(Box::new(request)));
                Vec::new()
            }
            NowBrowserMessage::NotificationShow(notification) => {
                (self.deliver)(Update::NotificationShow(Box::new(notification)));
                Vec::new()
            }
            NowBrowserMessage::NotificationClose(close) => {
                (self.deliver)(Update::NotificationClose(close.notification_id));
                Vec::new()
            }
            NowBrowserMessage::TextState(state) => {
                (self.deliver)(Update::TextState(Box::new(state)));
                Vec::new()
            }
            NowBrowserMessage::SitePermissionsRsp(rsp) => {
                (self.deliver)(Update::SitePermissions(Box::new(rsp)));
                Vec::new()
            }
            NowBrowserMessage::OmniboxResult(result) => {
                (self.deliver)(Update::Omnibox(Box::new(result)));
                Vec::new()
            }
            NowBrowserMessage::PickerReq(req) => {
                (self.deliver)(Update::PickerReq(Box::new(req)));
                Vec::new()
            }
            NowBrowserMessage::PickerCancel(cancel) => {
                (self.deliver)(Update::PickerCancel(cancel.picker_id));
                Vec::new()
            }
            NowBrowserMessage::TransferReadReq(req) => {
                (self.deliver)(Update::TransferReadReq(req));
                Vec::new()
            }
            NowBrowserMessage::TransferWriteReq(req) => {
                (self.deliver)(Update::TransferWriteReq(Box::new(req)));
                Vec::new()
            }
            NowBrowserMessage::TransferCommitReq(req) => {
                (self.deliver)(Update::TransferCommitReq(req));
                Vec::new()
            }
            NowBrowserMessage::TransferOpen(open) => {
                (self.deliver)(Update::TransferOpen(Box::new(open)));
                Vec::new()
            }
            NowBrowserMessage::TransferPush(push) => {
                (self.deliver)(Update::TransferPush(Box::new(push)));
                Vec::new()
            }
            NowBrowserMessage::TransferClose(close) => {
                (self.deliver)(Update::TransferClose {
                    stream_id: close.stream_id(),
                    commit: close.commit(),
                });
                Vec::new()
            }
            NowBrowserMessage::MediaSession(session) => {
                (self.deliver)(Update::MediaSession(Box::new(session)));
                Vec::new()
            }
            NowBrowserMessage::MediaCleared(cleared) => {
                (self.deliver)(Update::MediaCleared(cleared.tab_id));
                Vec::new()
            }
            NowBrowserMessage::CredForm(form) => {
                (self.deliver)(Update::CredForm(Box::new(form)));
                Vec::new()
            }
            NowBrowserMessage::CredFillReq(req) => {
                (self.deliver)(Update::CredFillReq(Box::new(req)));
                Vec::new()
            }
            NowBrowserMessage::CredSaveReq(req) => {
                (self.deliver)(Update::CredSaveReq(Box::new(req)));
                Vec::new()
            }
            NowBrowserMessage::CertSelectReq(req) => {
                (self.deliver)(Update::CertSelectReq(Box::new(req)));
                Vec::new()
            }
            NowBrowserMessage::CertSignReq(req) => {
                (self.deliver)(Update::CertSignReq(Box::new(req)));
                Vec::new()
            }
            NowBrowserMessage::CertRelease(release) => {
                (self.deliver)(Update::CertRelease(release.key_id));
                Vec::new()
            }
            NowBrowserMessage::DownloadRemoved(removed) => {
                (self.deliver)(Update::DownloadGone(removed.download_id));
                Vec::new()
            }
            NowBrowserMessage::Resync(_) => {
                (self.deliver)(Update::Resync);
                Vec::new()
            }
            NowBrowserMessage::Heartbeat(heartbeat) => vec![NowBrowserMessage::Heartbeat(heartbeat)],
            NowBrowserMessage::Close(_) => {
                self.gone();
                Vec::new()
            }
            other => {
                tracing::debug!(message = ?other, "Ignored browser channel message");
                Vec::new()
            }
        }
    }

    fn gone(&mut self) {
        if self.channel.lock().expect("channel lock poisoned").take().is_some() {
            (self.deliver)(Update::Gone);
        }
        self.asked = None;
        self.buffer.clear();
        self.max_message_size = now_browser_pdu::DEFAULT_MAX_MESSAGE_SIZE;
        self.shared_max_message_size
            .store(now_browser_pdu::DEFAULT_MAX_MESSAGE_SIZE, Ordering::Relaxed);
    }
}

impl DvcProcessor for Processor {
    fn channel_name(&self) -> &str {
        now_browser_pdu::CHANNEL_NAME
    }

    fn start(&mut self, channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        *self.channel.lock().expect("channel lock poisoned") = Some(channel_id);
        self.buffer.clear();
        self.max_message_size = now_browser_pdu::DEFAULT_MAX_MESSAGE_SIZE;
        self.shared_max_message_size
            .store(now_browser_pdu::DEFAULT_MAX_MESSAGE_SIZE, Ordering::Relaxed);
        let mut capset = NowBrowserCapsetMsg::new(concat!(
            "Devolutions Browser ",
            env!("DEVOLUTIONS_BROWSER_BUILD_VERSION")
        ))
        .with_tab_caps(self.tab_caps)
        .with_prompt_caps(self.prompt_caps)
        .with_download_caps(self.download_caps)
        .with_popup_caps(self.popup_caps)
        .with_picker_caps(self.picker_caps)
        .with_transfer_caps(self.transfer_caps)
        .with_handoff_caps(self.handoff_caps)
        .with_env_caps(self.env_caps)
        .with_text_caps(self.text_caps)
        .with_notification_caps(self.notification_caps)
        .with_media_caps(self.media_caps)
        .with_cred_caps(self.cred_caps);
        capset.heartbeat_interval = Some(CLIENT_HEARTBEAT_INTERVAL_SECS);
        if self.transfer_caps.contains(NowBrowserTransferCaps::IMAGES) {
            capset = capset.with_max_image_cache_size(CLIENT_MAX_IMAGE_CACHE_SIZE);
        }
        if let Some(languages) = detect_host_languages() {
            capset = capset.with_languages(languages);
        }
        self.asked = Some(capset.clone());
        tracing::debug!(channel_id, "Browser channel opened");
        encode(&NowBrowserMessage::Capset(capset))
            .map(|message| vec![message])
            .map_err(|error| ironrdp_pdu::pdu_other_err!("NowBrowserMessage", source: std::io::Error::other(error.to_string())))
    }

    fn process(&mut self, _channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        self.buffer.extend_from_slice(payload);
        let mut replies = Vec::new();
        loop {
            match take_message(&mut self.buffer, self.max_message_size) {
                Ok(Some(message)) => replies.extend(self.handle(message)),
                Ok(None) => break,
                Err(error) => {
                    // A server this client cannot follow keeps its own chrome.
                    tracing::warn!(error = format!("{error:#}"), "Malformed browser channel message");
                    if let Ok(close) = NowChannelCloseMsg::from_error(NowProtoError::InvalidRequest) {
                        replies.push(NowBrowserMessage::Close(close));
                    }
                    self.gone();
                    break;
                }
            }
        }
        replies
            .iter()
            .map(|message| {
                encode(message).map_err(|error| {
                    ironrdp_pdu::pdu_other_err!("NowBrowserMessage", source: std::io::Error::other(error.to_string()))
                })
            })
            .collect()
    }

    fn close(&mut self, _channel_id: u32) {
        tracing::debug!("Browser channel closed");
        self.gone();
    }
}

impl DvcClientProcessor for Processor {}

/// Normalizes a POSIX locale string (such as `fr_CA.UTF-8` or `en_US@euro`) into a BCP-47 tag (`fr-CA`).
fn normalize_posix_locale(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let base = trimmed.split(['.', '@']).next().unwrap_or("");
    if base.is_empty() || base.eq_ignore_ascii_case("C") || base.eq_ignore_ascii_case("POSIX") {
        return None;
    }
    let tag = base.replace('_', "-");
    tag.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        .then_some(tag)
}

/// Detects the user's preferred language tag for `NOW_BROWSER_CAPSET_MSG.languages`.
///
/// Queries `GetUserDefaultLocaleName` on Windows and falls back to POSIX locale environment variables (`LC_ALL`,
/// `LC_MESSAGES`, `LANG`) normalized to BCP-47.
fn detect_host_languages() -> Option<String> {
    #[cfg(windows)]
    {
        use windows::Win32::Globalization::GetUserDefaultLocaleName;

        let mut buf = [0u16; 85];
        // SAFETY: `buf` is a writable UTF-16 buffer of length `buf.len()` for `GetUserDefaultLocaleName`.
        let len = unsafe { GetUserDefaultLocaleName(&mut buf) };
        if len > 1 {
            let tag = String::from_utf16_lossy(&buf[..usize::try_from(len - 1).unwrap_or(0)]);
            if !tag.is_empty() && tag.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
                return Some(tag);
            }
        }
    }
    for var in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(value) = std::env::var(var)
            && let Some(tag) = normalize_posix_locale(&value)
        {
            return Some(tag);
        }
    }
    None
}

/// Detects host accessibility preferences (`reduced_motion`, `contrast`) for `NOW_BROWSER_ENV_UPDATE_MSG`.
pub fn detect_host_accessibility() -> (bool, NowBrowserContrast) {
    #[cfg(windows)]
    {
        use std::mem::size_of;
        use windows::Win32::UI::Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW};
        use windows::Win32::UI::WindowsAndMessaging::{
            SPI_GETCLIENTAREAANIMATION, SPI_GETHIGHCONTRAST, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
        };

        let mut anim_enabled: i32 = 1;
        // SAFETY: `anim_enabled` is a valid `BOOL` out-parameter for `SPI_GETCLIENTAREAANIMATION`.
        let reduced_motion = unsafe {
            SystemParametersInfoW(
                SPI_GETCLIENTAREAANIMATION,
                0,
                Some((&raw mut anim_enabled).cast()),
                SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
            )
            .is_ok()
                && anim_enabled == 0
        };

        let mut hc = HIGHCONTRASTW {
            cbSize: u32::try_from(size_of::<HIGHCONTRASTW>()).expect("struct size fits u32"),
            ..Default::default()
        };
        // SAFETY: `hc.cbSize` is set to `size_of::<HIGHCONTRASTW>()` as required by `SPI_GETHIGHCONTRAST`.
        let contrast = unsafe {
            if SystemParametersInfoW(
                SPI_GETHIGHCONTRAST,
                hc.cbSize,
                Some((&raw mut hc).cast()),
                SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
            )
            .is_ok()
                && hc.dwFlags.contains(HCF_HIGHCONTRASTON)
            {
                NowBrowserContrast::FORCED_COLORS
            } else {
                NowBrowserContrast::NO_PREFERENCE
            }
        };
        (reduced_motion, contrast)
    }
    #[cfg(not(windows))]
    {
        (false, NowBrowserContrast::NO_PREFERENCE)
    }
}

/// Detects host battery status on Windows via `GetSystemPowerStatus`, returning `None` when unavailable.
pub fn detect_host_battery() -> Option<NowBrowserBatteryInfo> {
    #[cfg(windows)]
    {
        use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};

        let mut status = SYSTEM_POWER_STATUS::default();
        // SAFETY: `status` is a valid out-parameter for `GetSystemPowerStatus`.
        if unsafe { GetSystemPowerStatus(&raw mut status) }.is_err() {
            return None;
        }
        // `BatteryLifePercent == 255` indicates unknown percentage; `ACLineStatus == 1` means plugged in.
        let level_percent = if status.BatteryLifePercent <= 100 {
            status.BatteryLifePercent
        } else {
            100
        };
        let charging = status.ACLineStatus == 1 || (status.BatteryFlag & 8) != 0;
        let discharging_time_secs = if status.BatteryLifeTime == u32::MAX {
            NowBrowserBatteryInfo::UNKNOWN_TIME
        } else {
            status.BatteryLifeTime
        };
        Some(NowBrowserBatteryInfo {
            charging,
            level_percent,
            charging_time_secs: NowBrowserBatteryInfo::UNKNOWN_TIME,
            discharging_time_secs,
        })
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Detects host user-idle status on Windows via `GetLastInputInfo`, treating >= `threshold_ms` without input as idle.
pub fn detect_host_idle(threshold_ms: u32) -> Option<NowBrowserIdleInfo> {
    #[cfg(windows)]
    {
        use std::mem::size_of;
        use windows::Win32::System::SystemInformation::GetTickCount;
        use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};

        let mut info = LASTINPUTINFO {
            cbSize: u32::try_from(size_of::<LASTINPUTINFO>()).expect("struct size fits u32"),
            dwTime: 0,
        };
        // SAFETY: `info.cbSize` is initialized to `size_of::<LASTINPUTINFO>()` as required by `GetLastInputInfo`.
        if !unsafe { GetLastInputInfo(&raw mut info) }.as_bool() {
            return None;
        }
        // SAFETY: `GetTickCount` has no preconditions and returns the 32-bit system uptime tick matching `dwTime`.
        let now = unsafe { GetTickCount() };
        let elapsed_ms = now.wrapping_sub(info.dwTime);
        Some(NowBrowserIdleInfo {
            user_idle: elapsed_ms >= threshold_ms,
            screen_locked: false,
        })
    }
    #[cfg(not(windows))]
    {
        let _ = threshold_ms;
        None
    }
}

fn encode(message: &NowBrowserMessage) -> anyhow::Result<DvcMessage> {
    let bytes = now_core::encode_vec(message).map_err(|error| anyhow::anyhow!("{error}"))?;
    Ok(Box::new(Raw(bytes)))
}

/// Removes and decodes the first whole message of `buffer`, if it holds one.
fn take_message(buffer: &mut Vec<u8>, max_message_size: u32) -> anyhow::Result<Option<NowBrowserMessage>> {
    let Some(size) = buffer.get(..4) else {
        return Ok(None);
    };
    let size = u32::from_le_bytes(size.try_into().expect("four bytes"));
    let total = HEADER_SIZE.checked_add(usize::try_from(size)?).ok_or_else(|| {
        anyhow::anyhow!("message of {size} bytes overflows frame size")
    })?;
    anyhow::ensure!(
        total <= usize::try_from(max_message_size)?,
        "message frame of {total} bytes exceeds negotiated limit {max_message_size}"
    );
    if buffer.len() < total {
        return Ok(None);
    }
    let message = NowBrowserMessage::decode_with_max_size(&mut now_core::ReadCursor::new(&buffer[..total]), max_message_size);
    buffer.drain(..total);
    message.map(Some).map_err(|error| anyhow::anyhow!("{error}"))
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
    use now_browser_pdu::NowBrowserResyncMsg;

    use super::*;

    fn bytes(message: &DvcMessage) -> Vec<u8> {
        let mut bytes = vec![0; message.size()];
        message.encode(&mut WriteCursor::new(&mut bytes)).expect("encode");
        bytes
    }

    fn processor() -> (Link, Processor, Arc<Mutex<Vec<Update>>>) {
        let link = Link::default();
        let updates = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&updates);
        let processor = link.processor(Arc::new(move |update| seen.lock().unwrap().push(update)));
        (link, processor, updates)
    }

    fn server_reply(caps: NowBrowserTabCaps) -> Vec<u8> {
        let mut server = NowBrowserCapsetMsg::new("ironrdp-browser")
            .with_tab_caps(caps)
            .with_prompt_caps(PROMPT_CAPS)
            .with_download_caps(DOWNLOAD_CAPS)
            .with_popup_caps(POPUP_CAPS)
            .with_picker_caps(PICKER_CAPS)
            .with_transfer_caps(TRANSFER_CAPS)
            .with_max_image_cache_size(CLIENT_MAX_IMAGE_CACHE_SIZE)
            .with_handoff_caps(HANDOFF_CAPS)
            .with_env_caps(ENV_CAPS)
            .with_text_caps(TEXT_CAPS)
            .with_notification_caps(NOTIFICATION_CAPS)
            .with_media_caps(MEDIA_CAPS)
            .with_cred_caps(CRED_CAPS);
        server.heartbeat_interval = Some(CLIENT_HEARTBEAT_INTERVAL_SECS);
        let mut client = NowBrowserCapsetMsg::new("Devolutions Browser")
            .with_tab_caps(CHROME_CAPS)
            .with_prompt_caps(PROMPT_CAPS)
            .with_download_caps(DOWNLOAD_CAPS)
            .with_popup_caps(POPUP_CAPS)
            .with_picker_caps(PICKER_CAPS)
            .with_transfer_caps(TRANSFER_CAPS)
            .with_max_image_cache_size(CLIENT_MAX_IMAGE_CACHE_SIZE)
            .with_handoff_caps(HANDOFF_CAPS)
            .with_env_caps(ENV_CAPS)
            .with_text_caps(TEXT_CAPS)
            .with_notification_caps(NOTIFICATION_CAPS)
            .with_media_caps(MEDIA_CAPS)
            .with_cred_caps(CRED_CAPS);
        client.heartbeat_interval = Some(CLIENT_HEARTBEAT_INTERVAL_SECS);
        let reply = client.negotiate(&server).expect("negotiate");
        now_core::encode_vec(&NowBrowserMessage::Capset(reply)).expect("encode")
    }

    // oracle: NOW-BROWSER capability negotiation: the client sends its capability set first, and the server's reply
    // holds the flags both sides support; NOW_BROWSER_CAP_TAB_CLIENT_CHROME then means the client draws the chrome
    // mutant: the client claiming the chrome without the server's grant, or keeping it after the channel closed
    #[test]
    fn the_window_draws_the_chrome_only_when_the_server_grants_it() {
        let (link, mut processor, updates) = processor();
        let started = processor.start(9).expect("start");
        let mut sent = bytes(&started[0]);
        let NowBrowserMessage::Capset(capset) = take_message(&mut sent, now_browser_pdu::DEFAULT_MAX_MESSAGE_SIZE)
            .expect("decode")
            .expect("whole")
        else {
            panic!("expected the capabilities first");
        };
        assert_eq!(capset.tab_caps(), CHROME_CAPS);
        assert_eq!(capset.prompt_caps(), PROMPT_CAPS);
        assert_eq!(capset.download_caps(), DOWNLOAD_CAPS);
        assert_eq!(capset.popup_caps(), POPUP_CAPS);
        assert_eq!(capset.transfer_caps(), TRANSFER_CAPS);
        assert_eq!(capset.handoff_caps(), HANDOFF_CAPS);
        assert_eq!(capset.env_caps(), ENV_CAPS);
        assert_eq!(*link.channel.lock().unwrap(), Some(9));

        processor
            .process(9, &server_reply(NowBrowserTabCaps::STATE | NowBrowserTabCaps::FIND))
            .expect("reply");
        assert_eq!(
            updates.lock().unwrap().as_slice(),
            [Update::Joined(Granted {
                chrome: false,
                find: true,
                downloads: true,
                context_menu: true,
                autofill_popup: true,
                tooltip: true,
                file_picker: true,
                folder_picker: true,
                file_save: true,
                images: true,
                transfer_write: true,
                transfer_push: true,
                external_handoff: true,
                client_browser_handoff: true,
                open_url: true,
                site_permissions: true,
                env_appearance: true,
                env_power: false,
                env_idle: true,
                env_screens: false,
                text_composition: true,
                notifications: true,
                media_session: true,
                cred_passwords: true,
                cred_save: true,
                heartbeat_interval: CLIENT_HEARTBEAT_INTERVAL_SECS,
                ..Granted::default()
            })]
        );

        let (_link, mut processor, updates) = processor_with_grant();
        processor.close(9);
        assert_eq!(updates.lock().unwrap().as_slice(), [Update::Joined(ALL), Update::Gone]);
    }

    const ALL: Granted = Granted {
        chrome: true,
        status_text: true,
        find: true,
        history: true,
        omnibox: true,
        downloads: true,
        fullscreen: true,
        indicators: true,
        context_menu: true,
        autofill_popup: true,
        tooltip: true,
        file_picker: true,
        folder_picker: true,
        file_save: true,
        images: true,
        transfer_write: true,
        transfer_push: true,
        external_handoff: true,
        client_browser_handoff: true,
        open_url: true,
        site_permissions: true,
        env_appearance: true,
        env_power: false,
        env_idle: true,
        env_screens: false,
        text_composition: true,
        notifications: true,
        media_session: true,
        cred_passwords: true,
        cred_save: true,
        heartbeat_interval: CLIENT_HEARTBEAT_INTERVAL_SECS,
    };

    fn processor_with_grant() -> (Link, Processor, Arc<Mutex<Vec<Update>>>) {
        let (link, mut processor, updates) = processor();
        processor.start(9).expect("start");
        processor.process(9, &server_reply(CHROME_CAPS)).expect("reply");
        (link, processor, updates)
    }

    // oracle: NOW_BROWSER_TAB_STATE_MSG and NOW_BROWSER_TAB_CLOSED_MSG reach the window; a message may arrive split
    // across DVC messages
    // mutant: a split message dropped, or a resync not passed on
    #[test]
    fn tab_states_reach_the_window_whole() {
        let (_link, mut processor, updates) = processor_with_grant();
        let mut state = NowBrowserTabStateMsg::new(now_browser_pdu::NowBrowserContext {
            tab_id: 4,
            document_id: 0,
        });
        "Example".clone_into(&mut state.title);
        let encoded = now_core::encode_vec(&NowBrowserMessage::TabState(state.clone())).expect("encode");
        processor.process(9, &encoded[..7]).expect("first part");
        processor.process(9, &encoded[7..]).expect("second part");
        let resync = now_core::encode_vec(&NowBrowserMessage::Resync(NowBrowserResyncMsg)).expect("encode");
        processor.process(9, &resync).expect("resync");
        assert_eq!(
            updates.lock().unwrap().as_slice(),
            [Update::Joined(ALL), Update::Tab(state), Update::Resync]
        );
    }

    // oracle: NOW-BROWSER Prompt class: the client asks only for the prompt kinds it shows, and the server's
    // NOW_BROWSER_PROMPT_REQ_MSG and NOW_BROWSER_PROMPT_CANCEL_MSG reach the window
    // mutant: a window that leaves prompts to the server still asking for them, or a withdrawn question kept
    #[test]
    fn questions_reach_the_window_that_asked_for_them() {
        let link = Link::new(
            NowBrowserTabCaps::STATE,
            NowBrowserPromptCaps::empty(),
            NowBrowserDownloadCaps::empty(),
        );
        let mut processor = link.processor(Arc::new(|_| {}));
        let mut sent = bytes(&processor.start(3).expect("start")[0]);
        let NowBrowserMessage::Capset(capset) = take_message(&mut sent, now_browser_pdu::DEFAULT_MAX_MESSAGE_SIZE)
            .expect("decode")
            .expect("whole")
        else {
            panic!("expected the capabilities first");
        };
        assert_eq!(capset.tab_caps(), NowBrowserTabCaps::STATE);
        assert!(capset.prompt_caps().is_empty());

        let (_link, mut processor, updates) = processor_with_grant();
        let request = NowBrowserPromptReqMsg::new(
            12,
            now_browser_pdu::NowBrowserContext {
                tab_id: 4,
                document_id: 0,
            },
            now_browser_pdu::NowBrowserOrigin::new("https://example.com".to_owned(), "example.com".to_owned()),
            "example.com says: Proceed?".to_owned(),
            now_browser_pdu::NowBrowserPromptPayload::JsDialog {
                dialog: now_browser_pdu::NowBrowserJsDialog::Confirm,
                message: "Proceed?".to_owned(),
                default_value: String::new(),
            },
        );
        let cancel = now_browser_pdu::NowBrowserPromptCancelMsg {
            request_id: 12,
            reason: now_browser_pdu::NowBrowserCancelReason::NAVIGATION,
        };
        let mut bytes = now_core::encode_vec(&NowBrowserMessage::PromptReq(request.clone())).expect("encode");
        bytes.extend(now_core::encode_vec(&NowBrowserMessage::PromptCancel(cancel)).expect("encode"));
        processor.process(9, &bytes).expect("process");
        assert_eq!(
            updates.lock().unwrap().as_slice(),
            [
                Update::Joined(ALL),
                Update::Prompt(Box::new(request)),
                Update::PromptGone(12)
            ]
        );
    }

    // oracle: NOW_BROWSER_TAB_STATUS_TEXT_MSG, NOW_BROWSER_TAB_FIND_RESULT_MSG, NOW_BROWSER_TAB_HISTORY_RSP_MSG,
    // NOW_BROWSER_DOWNLOAD_STATE_MSG and NOW_BROWSER_DOWNLOAD_REMOVED_MSG reach the window; history requests and
    // download actions go out as NOW_BROWSER_TAB_HISTORY_REQ_MSG and NOW_BROWSER_DOWNLOAD_ACTION_MSG
    // mutant: one of the messages dropped, or a removal reported for another download
    #[test]
    fn status_find_history_and_downloads_reach_the_window() {
        let (_link, mut processor, updates) = processor_with_grant();
        let found = NowBrowserTabFindResultMsg::new(4, 3, 1, now_browser_pdu::NowBrowserRect::new(1, 2, 3, 4));
        let history = NowBrowserTabHistoryRspMsg::new(
            7,
            0,
            vec![now_browser_pdu::NowBrowserHistoryEntry::new(
                0,
                "One",
                "https://one.test/",
            )],
        )
        .expect("history");
        let download = NowBrowserDownloadStateMsg::new(
            5,
            "file.zip",
            now_browser_pdu::NowBrowserOrigin::new(now_browser_pdu::NowBrowserOrigin::OPAQUE, ""),
        );
        let mut bytes = Vec::new();
        for message in [
            NowBrowserMessage::TabStatusText(now_browser_pdu::NowBrowserTabStatusTextMsg::new(4, "https://a.test/")),
            NowBrowserMessage::TabFindResult(found),
            NowBrowserMessage::TabHistoryRsp(history.clone()),
            NowBrowserMessage::DownloadState(download.clone()),
            NowBrowserMessage::DownloadRemoved(now_browser_pdu::NowBrowserDownloadRemovedMsg { download_id: 5 }),
            NowBrowserMessage::TabFullscreen(now_browser_pdu::NowBrowserTabFullscreenMsg::new(
                now_browser_pdu::NowBrowserContext {
                    tab_id: 4,
                    document_id: 0,
                },
                now_browser_pdu::NowBrowserFullscreenFlags::ENTERED,
                now_browser_pdu::NowBrowserOrigin::new("https://a.test", "a.test"),
            )),
        ] {
            bytes.extend(now_core::encode_vec(&message).expect("encode"));
        }
        processor.process(9, &bytes).expect("process");
        assert_eq!(
            updates.lock().unwrap().as_slice(),
            [
                Update::Joined(ALL),
                Update::StatusText {
                    tab: 4,
                    text: "https://a.test/".to_owned()
                },
                Update::Found(found),
                Update::History(history),
                Update::Download(Box::new(download)),
                Update::DownloadGone(5),
                Update::Fullscreen {
                    tab: 4,
                    entered: true,
                    origin: "a.test".to_owned()
                },
            ]
        );
    }

    #[test]
    fn indicators_popups_images_and_external_handoff_reach_the_window() {
        let (_link, mut processor, updates) = processor_with_grant();
        let ctx = now_browser_pdu::NowBrowserContext {
            tab_id: 4,
            document_id: 2,
        };
        let indicators = NowBrowserTabIndicatorsMsg::new(
            ctx,
            now_browser_pdu::NowBrowserIndicators::CAMERA | now_browser_pdu::NowBrowserIndicators::MICROPHONE,
            now_browser_pdu::NowBrowserOrigin::new("https://meet.test", "meet.test"),
        );
        let popup = NowBrowserPopupShowMsg::new(
            10,
            ctx,
            now_browser_pdu::NowBrowserPopupKind::CONTEXT_MENU,
            now_browser_pdu::NowBrowserPopupKeyboard::CAPTURE,
            NowBrowserRect::new(100, 200, 1, 1),
            vec![now_browser_pdu::NowBrowserPopupItem::command(1, "Reload", true)],
        );
        let image = NowBrowserImagePutMsg::new(7, 16, 16, 100, vec![0x89, b'P', b'N', b'G']);
        let external = NowBrowserOpenExternalReqMsg::new(
            3,
            ctx,
            now_browser_pdu::NowBrowserExternalKind::EXTERNAL_PROTOCOL,
            now_browser_pdu::NowBrowserOrigin::new("https://app.test", "app.test"),
            "mailto:hello@app.test",
        );
        let mut raw = Vec::new();
        for msg in [
            NowBrowserMessage::TabIndicators(indicators.clone()),
            NowBrowserMessage::PopupShow(popup.clone()),
            NowBrowserMessage::PopupHide(now_browser_pdu::NowBrowserPopupHideMsg { popup_id: 10 }),
            NowBrowserMessage::Tooltip(now_browser_pdu::NowBrowserTooltipMsg::new(
                4,
                NowBrowserRect::new(50, 60, 0, 0),
                "Save changes",
            )),
            NowBrowserMessage::ImagePut(image.clone()),
            NowBrowserMessage::ImageDelete(now_browser_pdu::NowBrowserImageDeleteMsg { image_id: 7 }),
            NowBrowserMessage::OpenExternalReq(external.clone()),
        ] {
            raw.extend(now_core::encode_vec(&msg).expect("encode"));
        }
        processor.process(9, &raw).expect("process");
        assert_eq!(
            updates.lock().unwrap().as_slice(),
            [
                Update::Joined(ALL),
                Update::Indicators(indicators),
                Update::PopupShow(Box::new(popup)),
                Update::PopupHide(10),
                Update::Tooltip {
                    tab: 4,
                    text: "Save changes".to_owned(),
                    anchor: NowBrowserRect::new(50, 60, 0, 0),
                },
                Update::ImagePut(Box::new(image)),
                Update::ImageDelete(7),
                Update::OpenExternal(Box::new(external)),
            ]
        );
    }

    #[test]
    fn malformed_message_sends_close_and_drops_channel() {
        let (_link, mut processor, updates) = processor_with_grant();
        // Advertise a message larger than DEFAULT_MAX_MESSAGE_SIZE.
        let mut bad = Vec::new();
        bad.extend_from_slice(&(now_browser_pdu::DEFAULT_MAX_MESSAGE_SIZE + 1).to_le_bytes());
        bad.extend_from_slice(&[0u8; 4]);
        let replies = processor.process(9, &bad).expect("process");
        assert_eq!(replies.len(), 1);
        let mut reply_bytes = bytes(&replies[0]);
        let NowBrowserMessage::Close(_) = take_message(&mut reply_bytes, now_browser_pdu::DEFAULT_MAX_MESSAGE_SIZE)
            .expect("decode")
            .expect("whole")
        else {
            panic!("expected close reply on malformed frame");
        };
        assert_eq!(updates.lock().unwrap().last(), Some(&Update::Gone));
    }

    #[test]
    fn posix_locales_normalize_to_bcp47_tags() {
        assert_eq!(normalize_posix_locale("fr_CA.UTF-8"), Some("fr-CA".to_owned()));
        assert_eq!(normalize_posix_locale("en_US@euro"), Some("en-US".to_owned()));
        assert_eq!(normalize_posix_locale("C.UTF-8"), None);
        assert_eq!(normalize_posix_locale("POSIX"), None);
        assert_eq!(normalize_posix_locale(""), None);
    }
}
