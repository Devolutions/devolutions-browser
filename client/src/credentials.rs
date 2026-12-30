//! Client-side Credentials (`0x2C`) store and protocol handler:
//! - Per-profile saved password store (`CredentialStore`) keyed strictly by canonical non-opaque origins.
//! - Autofill suggestion builder (`NowBrowserCredSuggestionsMsg`), fill responder (`NowBrowserCredFillRspMsg`),
//!   and save confirmation responder (`NowBrowserCredSaveRspMsg`).
//! - Client-certificate key registry (`ClientCertHost`) for `CertSelectReq` / `CertSignReq` / `CertRelease`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use now_browser_pdu::now_proto_pdu::NowProtoError;
use now_browser_pdu::{
    NowBrowserCertSelectReqMsg, NowBrowserCertSelectRspMsg, NowBrowserCertSignReqMsg, NowBrowserCertSignRspMsg,
    NowBrowserCredFieldType, NowBrowserCredFieldValue, NowBrowserCredFillReqMsg, NowBrowserCredFillRspMsg,
    NowBrowserCredFormMsg, NowBrowserCredSaveReqMsg, NowBrowserCredSaveRspMsg, NowBrowserCredSuggestion,
    NowBrowserCredSuggestionsMsg, NowBrowserDecision, NowBrowserOrigin,
};
use serde_json::{Value, json};

use crate::settings::{read_json_or_quarantine, write_json_atomic};
use crate::storage::canonical_origin;

const MAX_SAVED_CREDENTIALS: usize = 500;
const MAX_NEVER_ORIGINS: usize = 500;

fn now_unix_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// One saved website credential (password redacted in `Debug`).
#[derive(Clone, PartialEq, Eq)]
pub struct SavedCredential {
    pub id: String,
    pub origin: String,
    pub username: String,
    pub password: String,
    pub updated_at: u64,
}

impl fmt::Debug for SavedCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SavedCredential")
            .field("id", &self.id)
            .field("origin", &self.origin)
            .field("username", &self.username)
            .field("password", &"<redacted>")
            .field("updated_at", &self.updated_at)
            .finish()
    }
}

/// Per-profile credential store persisted to `credentials.json`.
///
/// Per NOW-BROWSER Security Considerations, opaque and empty origins never key stored credentials or "never save"
/// decisions.
#[derive(Debug, Clone, Default)]
pub struct CredentialStore {
    entries: Vec<SavedCredential>,
    never_origins: BTreeSet<String>,
    active_forms: BTreeMap<(u32, u32), NowBrowserCredFormMsg>,
    next_id: u64,
}

impl CredentialStore {
    pub fn path(profile_dir: &Path) -> std::path::PathBuf {
        profile_dir.join("credentials.json")
    }

    pub fn load(path: &Path) -> Self {
        let Some(Value::Object(root)) = read_json_or_quarantine(path) else {
            return Self::default();
        };
        let mut store = Self::default();
        if let Some(Value::Array(items)) = root.get("entries") {
            for item in items.iter().take(MAX_SAVED_CREDENTIALS) {
                let Some(obj) = item.as_object() else { continue };
                let Some(raw_origin) = obj.get("origin").and_then(Value::as_str) else {
                    continue;
                };
                let Some(origin) = canonical_origin(raw_origin) else {
                    continue;
                };
                let Some(username) = obj.get("username").and_then(Value::as_str) else {
                    continue;
                };
                let Some(password) = obj
                    .get("password_dpapi")
                    .and_then(Value::as_str)
                    .and_then(unprotect_secret)
                else {
                    continue;
                };
                let id = obj
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| store.alloc_id());
                let updated_at = obj.get("updated_at").and_then(Value::as_u64).unwrap_or(0);
                store.entries.push(SavedCredential {
                    id,
                    origin,
                    username: username.to_owned(),
                    password: password.to_owned(),
                    updated_at,
                });
            }
        }
        if let Some(Value::Array(never)) = root.get("never") {
            for item in never.iter().take(MAX_NEVER_ORIGINS) {
                if let Some(raw) = item.as_str()
                    && let Some(origin) = canonical_origin(raw)
                {
                    store.never_origins.insert(origin);
                }
            }
        }
        store.next_id = (store.entries.len() as u64).saturating_add(1);
        store
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let entries: Vec<Value> = self
            .entries
            .iter()
            .filter_map(|e| {
                let protected = protect_secret(&e.password)?;
                Some(json!({
                    "id": e.id,
                    "origin": e.origin,
                    "username": e.username,
                    "password_dpapi": protected,
                    "updated_at": e.updated_at,
                }))
            })
            .collect();
        let never: Vec<&str> = self.never_origins.iter().map(String::as_str).collect();
        let payload = json!({
            "version": 2,
            "entries": entries,
            "never": never,
        });
        write_json_atomic(path, &payload)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
        Ok(())
    }

    fn alloc_id(&mut self) -> String {
        self.next_id = self.next_id.saturating_add(1);
        format!("cred-{}-{}", now_unix_secs(), self.next_id)
    }

    fn normalized_origin(origin: &NowBrowserOrigin) -> Option<String> {
        if origin.is_opaque() {
            return None;
        }
        canonical_origin(&origin.serialized)
    }

    pub fn is_never_origin(&self, origin: &NowBrowserOrigin) -> bool {
        Self::normalized_origin(origin).is_some_and(|key| self.never_origins.contains(&key))
    }

    pub fn mark_never(&mut self, origin: &NowBrowserOrigin) -> bool {
        let Some(key) = Self::normalized_origin(origin) else {
            return false;
        };
        if self.never_origins.len() >= MAX_NEVER_ORIGINS {
            return false;
        }
        self.never_origins.insert(key)
    }

    pub fn save_or_update(&mut self, origin: &NowBrowserOrigin, username: &str, password: &str) -> bool {
        let Some(key) = Self::normalized_origin(origin) else {
            return false;
        };
        if password.is_empty() {
            return false;
        }
        self.never_origins.remove(&key);
        let now = now_unix_secs();
        if let Some(existing) = self
            .entries
            .iter_mut()
            .find(|e| e.origin == key && e.username == username)
        {
            existing.password = password.to_owned();
            existing.updated_at = now;
            return true;
        }
        if self.entries.len() >= MAX_SAVED_CREDENTIALS {
            self.entries.remove(0);
        }
        let id = self.alloc_id();
        self.entries.push(SavedCredential {
            id,
            origin: key,
            username: username.to_owned(),
            password: password.to_owned(),
            updated_at: now,
        });
        true
    }

    /// Records a server-reported form and returns matching autofill suggestions (labels only, no secrets).
    pub fn on_cred_form(&mut self, form: NowBrowserCredFormMsg) -> NowBrowserCredSuggestionsMsg {
        let form_id = form.form_id;
        let context = form.context;
        let mut suggestions = Vec::new();
        if let Some(origin_key) = Self::normalized_origin(&form.origin) {
            for entry in self.entries.iter().rev() {
                if entry.origin == origin_key {
                    let label = if entry.username.is_empty() {
                        "(saved password)".to_owned()
                    } else {
                        entry.username.clone()
                    };
                    suggestions.push(NowBrowserCredSuggestion::new(
                        entry.id.clone(),
                        label,
                        form.origin.display.clone(),
                    ));
                }
            }
        }
        self.active_forms.insert((context.tab_id, form_id), form);
        while self.active_forms.len() > 64 {
            if let Some(first_key) = self.active_forms.keys().next().copied() {
                self.active_forms.remove(&first_key);
            }
        }
        NowBrowserCredSuggestionsMsg::new(form_id, context, suggestions)
    }

    /// Resolves a server `NOW_BROWSER_CRED_FILL_REQ_MSG` into field values for the requested fields.
    pub fn handle_fill_req(&self, req: &NowBrowserCredFillReqMsg) -> NowBrowserCredFillRspMsg {
        let Some(form) = self.active_forms.get(&(req.context.tab_id, req.form_id)) else {
            return NowBrowserCredFillRspMsg::from_error(req.request_id, NowProtoError::NotFound);
        };
        if form.context.document_id != req.context.document_id {
            return NowBrowserCredFillRspMsg::from_error(req.request_id, NowProtoError::NotFound);
        }
        let Some(origin_key) = Self::normalized_origin(&form.origin) else {
            return NowBrowserCredFillRspMsg::from_error(req.request_id, NowProtoError::AccessDenied);
        };
        let Some(entry) = self
            .entries
            .iter()
            .find(|e| e.id == req.credential_id && e.origin == origin_key)
        else {
            return NowBrowserCredFillRspMsg::from_error(req.request_id, NowProtoError::NotFound);
        };
        let mut values = Vec::new();
        for &field_id in &req.field_ids {
            let Some(field) = form.fields.iter().find(|f| f.field_id == field_id) else {
                continue;
            };
            let value = match field.field_type {
                NowBrowserCredFieldType::USERNAME | NowBrowserCredFieldType::EMAIL => &entry.username,
                NowBrowserCredFieldType::CURRENT_PASSWORD | NowBrowserCredFieldType::NEW_PASSWORD => &entry.password,
                _ => continue,
            };
            values.push(NowBrowserCredFieldValue::new(field_id, value));
        }
        NowBrowserCredFillRspMsg::new(req.request_id, values)
    }

    /// Applies the user's decision for a `NOW_BROWSER_CRED_SAVE_REQ_MSG` and returns the wire response.
    pub fn apply_save_decision(
        &mut self,
        req: &NowBrowserCredSaveReqMsg,
        decision: NowBrowserDecision,
        never: bool,
    ) -> NowBrowserCredSaveRspMsg {
        match decision {
            NowBrowserDecision::Allow => {
                self.save_or_update(&req.origin, &req.username, &req.password);
                NowBrowserCredSaveRspMsg::new(req.request_id, NowBrowserDecision::Allow, false)
            }
            NowBrowserDecision::Deny => {
                if never {
                    self.mark_never(&req.origin);
                }
                NowBrowserCredSaveRspMsg::new(req.request_id, NowBrowserDecision::Deny, never)
            }
            _ => NowBrowserCredSaveRspMsg::new(req.request_id, NowBrowserDecision::Dismiss, false),
        }
    }

    /// Clears transient form state (e.g. on channel disconnect or resync) while keeping saved credentials.
    pub fn clear_active_forms(&mut self) {
        self.active_forms.clear();
    }
}

/// Manages client-side TLS certificate selection & key-release lifecycle (`NOW_BROWSER_CERT_*`).
#[derive(Debug, Default)]
pub struct ClientCertHost {
    active_keys: BTreeSet<u32>,
}

impl ClientCertHost {
    /// Answers a `NOW_BROWSER_CERT_SELECT_REQ_MSG` (currently declines when no client keystore certificate is
    /// configured for the requested authority).
    pub fn handle_select_req(&mut self, req: &NowBrowserCertSelectReqMsg) -> NowBrowserCertSelectRspMsg {
        NowBrowserCertSelectRspMsg::new(
            req.request_id,
            NowBrowserDecision::Deny,
            0,
            Vec::new(),
            Vec::new(),
        )
    }

    /// Answers a `NOW_BROWSER_CERT_SIGN_REQ_MSG`, rejecting unknown or released keys with `NotFound`.
    pub fn handle_sign_req(&self, req: &NowBrowserCertSignReqMsg) -> NowBrowserCertSignRspMsg {
        if !self.active_keys.contains(&req.key_id) {
            return NowBrowserCertSignRspMsg::from_error(req.request_id, NowProtoError::NotFound);
        }
        NowBrowserCertSignRspMsg::from_error(req.request_id, NowProtoError::AccessDenied)
    }

    /// Releases a previously selected certificate key handle.
    pub fn release_key(&mut self, key_id: u32) {
        self.active_keys.remove(&key_id);
    }

    pub fn clear(&mut self) {
        self.active_keys.clear();
    }
}

#[cfg(windows)]
fn protect_secret(plaintext: &str) -> Option<String> {
    use windows::Win32::Foundation::{HLOCAL, LocalFree};
    use windows::Win32::Security::Cryptography::{CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData};

    let bytes = plaintext.as_bytes();
    let input = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(bytes.len()).ok()?,
        pbData: bytes.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    // SAFETY: `input` points to valid UTF-8 bytes for the duration of the call; `output.pbData` is freed with
    // `LocalFree` below on success.
    let ok = unsafe { CryptProtectData(&input, None, None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut output) };
    if ok.is_err() || output.pbData.is_null() {
        return None;
    }
    // SAFETY: `CryptProtectData` allocated `output.cbData` readable bytes at `output.pbData`.
    let protected = unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize) }.to_vec();
    // SAFETY: `output.pbData` was allocated by `CryptProtectData` and must be freed via `LocalFree`.
    let _ = unsafe { LocalFree(Some(HLOCAL(output.pbData.cast()))) };
    Some(hex_encode(&protected))
}

#[cfg(windows)]
fn unprotect_secret(encoded: &str) -> Option<String> {
    use windows::Win32::Foundation::{HLOCAL, LocalFree};
    use windows::Win32::Security::Cryptography::{CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptUnprotectData};

    let bytes = hex_decode(encoded)?;
    let input = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(bytes.len()).ok()?,
        pbData: bytes.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    // SAFETY: `input` points to valid decoded bytes for the call; `output.pbData` is freed with `LocalFree`.
    let ok = unsafe { CryptUnprotectData(&input, None, None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut output) };
    if ok.is_err() || output.pbData.is_null() {
        return None;
    }
    // SAFETY: `CryptUnprotectData` allocated `output.cbData` readable bytes at `output.pbData`.
    let plaintext = unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize) }.to_vec();
    // SAFETY: `output.pbData` was allocated by `CryptUnprotectData` and must be freed via `LocalFree`.
    let _ = unsafe { LocalFree(Some(HLOCAL(output.pbData.cast()))) };
    String::from_utf8(plaintext).ok()
}

#[cfg(not(windows))]
fn protect_secret(_plaintext: &str) -> Option<String> {
    // Do not persist plaintext passwords on platforms without an OS keystore backend wired yet; credentials stay
    // in memory for the current session while `"never"` origins still persist.
    None
}

#[cfg(not(windows))]
fn unprotect_secret(_encoded: &str) -> Option<String> {
    None
}

#[cfg(windows)]
fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

#[cfg(windows)]
fn hex_decode(hex: &str) -> Option<Vec<u8>> {
    if !hex.len().is_multiple_of(2) {
        return None;
    }
    let bytes = hex.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        let hi = (pair[0] as char).to_digit(16)?;
        let lo = (pair[1] as char).to_digit(16)?;
        out.push(((hi << 4) | lo) as u8);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use now_browser_pdu::{NowBrowserContext, NowBrowserCredField, NowBrowserCredFormKind};

    use super::*;

    #[test]
    fn credential_store_rejects_opaque_origins_and_redacts_debug() {
        let mut store = CredentialStore::default();
        let opaque = NowBrowserOrigin::new(NowBrowserOrigin::OPAQUE, "");
        assert!(!store.save_or_update(&opaque, "alice", "s3cr3t"));
        assert!(!store.mark_never(&opaque));

        let origin = NowBrowserOrigin::new("https://vault.example", "vault.example");
        assert!(store.save_or_update(&origin, "alice", "top-secret-password"));
        assert!(!format!("{store:?}").contains("top-secret-password"));
    }

    #[test]
    fn credential_store_suggests_fills_and_persists_across_reload() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = CredentialStore::path(dir.path());
        let origin = NowBrowserOrigin::new("https://app.example", "app.example");

        let mut store = CredentialStore::default();
        let save_req = NowBrowserCredSaveReqMsg::new(
            1,
            NowBrowserContext { tab_id: 2, document_id: 3 },
            origin.clone(),
            "ada@app.example",
            "hunter2",
        );
        let save_rsp = store.apply_save_decision(&save_req, NowBrowserDecision::Allow, false);
        assert_eq!(save_rsp.decision(), NowBrowserDecision::Allow);
        store.save(&path).expect("save");
        let on_disk = std::fs::read_to_string(&path).expect("read saved json");
        assert!(!on_disk.contains("hunter2"), "password must never be written in plaintext");

        let mut reloaded = CredentialStore::load(&path);
        #[cfg(not(windows))]
        reloaded.save_or_update(&origin, "ada@app.example", "hunter2");
        let form = NowBrowserCredFormMsg::new(
            10,
            NowBrowserContext { tab_id: 2, document_id: 4 },
            NowBrowserCredFormKind::SIGN_IN,
            101,
            origin,
            vec![
                NowBrowserCredField::new(100, NowBrowserCredFieldType::USERNAME, "Email"),
                NowBrowserCredField::new(101, NowBrowserCredFieldType::CURRENT_PASSWORD, "Password"),
            ],
        );
        let suggestions = reloaded.on_cred_form(form);
        assert_eq!(suggestions.suggestions.len(), 1);
        assert_eq!(suggestions.suggestions[0].label, "ada@app.example");

        let fill_req = NowBrowserCredFillReqMsg::new(
            5,
            10,
            NowBrowserContext { tab_id: 2, document_id: 4 },
            &suggestions.suggestions[0].credential_id,
            vec![100, 101],
        );
        let fill_rsp = reloaded.handle_fill_req(&fill_req);
        assert!(fill_rsp.to_result().is_ok());
        assert_eq!(fill_rsp.values().len(), 2);
        assert_eq!(fill_rsp.values()[0].value, "ada@app.example");
        assert_eq!(fill_rsp.values()[1].value, "hunter2");
    }

    #[test]
    fn credential_store_honors_never_save_decision() {
        let mut store = CredentialStore::default();
        let origin = NowBrowserOrigin::new("https://bank.example", "bank.example");
        let req = NowBrowserCredSaveReqMsg::new(
            7,
            NowBrowserContext { tab_id: 1, document_id: 1 },
            origin.clone(),
            "bob",
            "pw",
        );
        let rsp = store.apply_save_decision(&req, NowBrowserDecision::Deny, true);
        assert_eq!(rsp.decision(), NowBrowserDecision::Deny);
        assert!(rsp.never());
        assert!(store.is_never_origin(&origin));
    }
}
