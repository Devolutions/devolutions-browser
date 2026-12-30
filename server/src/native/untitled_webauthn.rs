//! Pure-Rust WebAuthn JSON <-> CTAP2 CBOR bridge connecting Untitled Browser's
//! `navigator.credentials.create` / `get` to IronRDP's `WebAuthnInput` (MS-RDPEWA).

use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use untitled_engine::embed::js::WebAuthnBridge;

use crate::remote_devices::{AuthenticatorRequest, in_process_platform_available, in_process_webauthn_ceremony};

/// Bridges Untitled Browser's JS `navigator.credentials` directly to `RemoteAuthenticator::in_process()`.
pub(crate) struct InProcessWebAuthnBridge;

impl WebAuthnBridge for InProcessWebAuthnBridge {
    fn is_platform_available(&self) -> bool {
        in_process_platform_available()
    }

    fn create(&self, origin: &str, options_json: &str) -> Result<String, String> {
        let opts: Value = serde_json::from_str(options_json).map_err(|e| format!("invalid options: {e}"))?;
        let req = build_make_credential_request(origin, &opts)?;
        let client_data_b64 = b64url_encode(&req.client_data_json);
        let resp_bytes = in_process_webauthn_ceremony(req).map_err(|e| e.to_string())?;
        decode_make_credential_response(&resp_bytes, &client_data_b64)
    }

    fn get(&self, origin: &str, options_json: &str) -> Result<String, String> {
        let opts: Value = serde_json::from_str(options_json).map_err(|e| format!("invalid options: {e}"))?;
        let req = build_get_assertion_request(origin, &opts)?;
        let client_data_b64 = b64url_encode(&req.client_data_json);
        let resp_bytes = in_process_webauthn_ceremony(req).map_err(|e| e.to_string())?;
        decode_get_assertion_response(&resp_bytes, &client_data_b64)
    }
}

fn default_rp_id(origin: &str) -> String {
    origin
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(origin)
        .split(['/', ':', '?', '#'])
        .next()
        .unwrap_or("")
        .to_owned()
}

fn extract_b64u_field(v: &Value) -> Option<Vec<u8>> {
    let s = v.get("__b64u").and_then(Value::as_str).or_else(|| v.as_str())?;
    b64url_decode(s)
}

fn extract_b64u_str(v: &Value) -> Option<String> {
    v.get("__b64u")
        .and_then(Value::as_str)
        .or_else(|| v.as_str())
        .map(ToOwned::to_owned)
}

fn attachment_code(s: Option<&str>) -> u32 {
    match s {
        Some("platform") => 1,
        Some("cross-platform") => 2,
        _ => 0,
    }
}

fn uv_code(s: Option<&str>) -> u32 {
    match s {
        Some("required") => 1,
        Some("preferred") => 2,
        Some("discouraged") => 3,
        _ => 0,
    }
}

fn attestation_code(s: Option<&str>) -> u32 {
    match s {
        Some("none") => 0,
        Some("indirect") => 1,
        Some("direct") => 2,
        Some("enterprise") => 3,
        _ => 0,
    }
}

fn build_make_credential_request(origin: &str, opts: &Value) -> Result<AuthenticatorRequest, String> {
    let challenge_b64 = opts
        .get("challenge")
        .and_then(extract_b64u_str)
        .ok_or_else(|| "missing challenge".to_owned())?;
    let client_data_json = json!({
        "type": "webauthn.create",
        "challenge": challenge_b64,
        "origin": origin,
        "crossOrigin": false,
    })
    .to_string()
    .into_bytes();
    let client_data_hash = Sha256::digest(&client_data_json);

    let rp_id = opts
        .get("rp")
        .and_then(|rp| rp.get("id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| default_rp_id(origin));
    let rp_name = opts
        .get("rp")
        .and_then(|rp| rp.get("name"))
        .and_then(Value::as_str)
        .unwrap_or(&rp_id);

    let user = opts.get("user").ok_or_else(|| "missing user".to_owned())?;
    let user_id = user
        .get("id")
        .and_then(extract_b64u_field)
        .ok_or_else(|| "missing user.id".to_owned())?;
    let user_name = user.get("name").and_then(Value::as_str).unwrap_or("");
    let user_display = user.get("displayName").and_then(Value::as_str).unwrap_or(user_name);

    let pub_key_params: Vec<i64> = opts
        .get("pubKeyCredParams")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|p| p.get("alg").and_then(Value::as_i64))
                .collect()
        })
        .filter(|v: &Vec<i64>| !v.is_empty())
        .unwrap_or_else(|| vec![-7, -257]);

    let exclude: Vec<Vec<u8>> = opts
        .get("excludeCredentials")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|c| c.get("id").and_then(extract_b64u_field))
                .collect()
        })
        .unwrap_or_default();

    let sel = opts.get("authenticatorSelection");
    let attachment = attachment_code(sel.and_then(|s| s.get("authenticatorAttachment")).and_then(Value::as_str));
    let user_verification = uv_code(sel.and_then(|s| s.get("userVerification")).and_then(Value::as_str));
    let rk_str = sel.and_then(|s| s.get("residentKey")).and_then(Value::as_str);
    let require_rk = sel
        .and_then(|s| s.get("requireResidentKey"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || rk_str == Some("required");
    let prefer_rk = require_rk || rk_str == Some("preferred");
    let attestation = attestation_code(opts.get("attestation").and_then(Value::as_str));
    let timeout_ms = opts
        .get("timeout")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(60_000);

    // CTAP2 MakeCredential command (0x01) + CBOR map:
    // 1: clientDataHash, 2: rp, 3: user, 4: pubKeyCredParams, [5: excludeList]
    let mut ctap = vec![0x01u8];
    let map_len = if exclude.is_empty() { 4 } else { 5 };
    cbor_map(&mut ctap, map_len);
    // 1: clientDataHash
    cbor_uint(&mut ctap, 1);
    cbor_bytes(&mut ctap, &client_data_hash);
    // 2: rp { "id": rp_id, "name": rp_name }
    cbor_uint(&mut ctap, 2);
    cbor_map(&mut ctap, 2);
    cbor_text(&mut ctap, "id");
    cbor_text(&mut ctap, &rp_id);
    cbor_text(&mut ctap, "name");
    cbor_text(&mut ctap, rp_name);
    // 3: user { "id": bytes, "name": text, "displayName": text }
    cbor_uint(&mut ctap, 3);
    cbor_map(&mut ctap, 3);
    cbor_text(&mut ctap, "id");
    cbor_bytes(&mut ctap, &user_id);
    cbor_text(&mut ctap, "name");
    cbor_text(&mut ctap, user_name);
    cbor_text(&mut ctap, "displayName");
    cbor_text(&mut ctap, user_display);
    // 4: pubKeyCredParams
    cbor_uint(&mut ctap, 4);
    cbor_array(&mut ctap, pub_key_params.len());
    for alg in pub_key_params {
        cbor_map(&mut ctap, 2);
        cbor_text(&mut ctap, "alg");
        cbor_int(&mut ctap, alg);
        cbor_text(&mut ctap, "type");
        cbor_text(&mut ctap, "public-key");
    }
    // 5: excludeList (optional)
    if !exclude.is_empty() {
        cbor_uint(&mut ctap, 5);
        cbor_array(&mut ctap, exclude.len());
        for id in exclude {
            cbor_map(&mut ctap, 2);
            cbor_text(&mut ctap, "id");
            cbor_bytes(&mut ctap, &id);
            cbor_text(&mut ctap, "type");
            cbor_text(&mut ctap, "public-key");
        }
    }

    Ok(AuthenticatorRequest {
        rp_id,
        origin: origin.to_owned(),
        client_data_json,
        ctap_request: ctap,
        timeout_ms,
        attachment,
        user_verification,
        attestation,
        require_resident_key: require_rk,
        prefer_resident_key: prefer_rk,
    })
}

fn build_get_assertion_request(origin: &str, opts: &Value) -> Result<AuthenticatorRequest, String> {
    let challenge_b64 = opts
        .get("challenge")
        .and_then(extract_b64u_str)
        .ok_or_else(|| "missing challenge".to_owned())?;
    let client_data_json = json!({
        "type": "webauthn.get",
        "challenge": challenge_b64,
        "origin": origin,
        "crossOrigin": false,
    })
    .to_string()
    .into_bytes();
    let client_data_hash = Sha256::digest(&client_data_json);

    let rp_id = opts
        .get("rpId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| default_rp_id(origin));

    let allow: Vec<Vec<u8>> = opts
        .get("allowCredentials")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|c| c.get("id").and_then(extract_b64u_field))
                .collect()
        })
        .unwrap_or_default();

    let user_verification = uv_code(opts.get("userVerification").and_then(Value::as_str));
    let timeout_ms = opts
        .get("timeout")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(60_000);

    // CTAP2 GetAssertion command (0x02) + CBOR map:
    // 1: rpId, 2: clientDataHash, [3: allowList]
    let mut ctap = vec![0x02u8];
    let map_len = if allow.is_empty() { 2 } else { 3 };
    cbor_map(&mut ctap, map_len);
    cbor_uint(&mut ctap, 1);
    cbor_text(&mut ctap, &rp_id);
    cbor_uint(&mut ctap, 2);
    cbor_bytes(&mut ctap, &client_data_hash);
    if !allow.is_empty() {
        cbor_uint(&mut ctap, 3);
        cbor_array(&mut ctap, allow.len());
        for id in allow {
            cbor_map(&mut ctap, 2);
            cbor_text(&mut ctap, "id");
            cbor_bytes(&mut ctap, &id);
            cbor_text(&mut ctap, "type");
            cbor_text(&mut ctap, "public-key");
        }
    }

    Ok(AuthenticatorRequest {
        rp_id,
        origin: origin.to_owned(),
        client_data_json,
        ctap_request: ctap,
        timeout_ms,
        attachment: 0,
        user_verification,
        attestation: 0,
        require_resident_key: false,
        prefer_resident_key: false,
    })
}

fn decode_make_credential_response(raw: &[u8], client_data_b64: &str) -> Result<String, String> {
    if raw.is_empty() || raw[0] != 0x00 {
        return Err(format!(
            "authenticator returned error status 0x{:02x}",
            raw.first().copied().unwrap_or(0xff)
        ));
    }
    let cbor = &raw[1..];
    // Extract authData (key 2) to read credentialId (after 32-byte rpIdHash + 1-byte flags + 4-byte signCount + 16-byte aaguid + 2-byte credIdLen).
    let auth_data = cbor_map_get_bytes(cbor, 2).unwrap_or_default();
    let cred_id = if auth_data.len() >= 55 && (auth_data[32] & 0x40) != 0 {
        let len = u16::from_be_bytes([auth_data[53], auth_data[54]]) as usize;
        if auth_data.len() >= 55 + len {
            auth_data[55..55 + len].to_vec()
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };
    // Build WebAuthn attestationObject CBOR map {"fmt": ..., "attStmt": ..., "authData": ...} or pass raw CBOR if already shaped.
    let id_b64 = b64url_encode(&cred_id);
    Ok(json!({
        "id": id_b64,
        "rawId": id_b64,
        "response": {
            "clientDataJSON": client_data_b64,
            "attestationObject": b64url_encode(cbor),
        }
    })
    .to_string())
}

fn decode_get_assertion_response(raw: &[u8], client_data_b64: &str) -> Result<String, String> {
    if raw.is_empty() || raw[0] != 0x00 {
        return Err(format!(
            "authenticator returned error status 0x{:02x}",
            raw.first().copied().unwrap_or(0xff)
        ));
    }
    let cbor = &raw[1..];
    let cred_id = cbor_map_get_nested_bytes(cbor, 1, "id").unwrap_or_default();
    let auth_data = cbor_map_get_bytes(cbor, 2).unwrap_or_default();
    let signature = cbor_map_get_bytes(cbor, 3).unwrap_or_default();
    let user_handle = cbor_map_get_nested_bytes(cbor, 4, "id");
    let id_b64 = b64url_encode(&cred_id);
    Ok(json!({
        "id": id_b64,
        "rawId": id_b64,
        "response": {
            "clientDataJSON": client_data_b64,
            "authenticatorData": b64url_encode(&auth_data),
            "signature": b64url_encode(&signature),
            "userHandle": user_handle.map(|u| b64url_encode(&u)),
        }
    })
    .to_string())
}

// -------------------------------------------------------------------------------------------------
// Minimal RFC 8949 CBOR encoder / decoder + base64url helpers
// -------------------------------------------------------------------------------------------------

fn cbor_head(out: &mut Vec<u8>, major: u8, n: u64) {
    let m = major << 5;
    if n < 24 {
        out.push(m | (n as u8));
    } else if n <= u64::from(u8::MAX) {
        out.push(m | 24);
        out.push(n as u8);
    } else if n <= u64::from(u16::MAX) {
        out.push(m | 25);
        out.extend_from_slice(&(n as u16).to_be_bytes());
    } else if n <= u64::from(u32::MAX) {
        out.push(m | 26);
        out.extend_from_slice(&(n as u32).to_be_bytes());
    } else {
        out.push(m | 27);
        out.extend_from_slice(&n.to_be_bytes());
    }
}

fn cbor_uint(out: &mut Vec<u8>, n: u64) {
    cbor_head(out, 0, n);
}

fn cbor_int(out: &mut Vec<u8>, n: i64) {
    if n >= 0 {
        cbor_head(out, 0, n as u64);
    } else {
        cbor_head(out, 1, (-1 - n) as u64);
    }
}

fn cbor_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    cbor_head(out, 2, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

fn cbor_text(out: &mut Vec<u8>, s: &str) {
    cbor_head(out, 3, s.len() as u64);
    out.extend_from_slice(s.as_bytes());
}

fn cbor_array(out: &mut Vec<u8>, len: usize) {
    cbor_head(out, 4, len as u64);
}

fn cbor_map(out: &mut Vec<u8>, len: usize) {
    cbor_head(out, 5, len as u64);
}

fn read_cbor_head(buf: &[u8], pos: &mut usize) -> Option<(u8, u64)> {
    let first = *buf.get(*pos)?;
    *pos += 1;
    let major = first >> 5;
    let info = first & 0x1f;
    let val = match info {
        0..=23 => u64::from(info),
        24 => {
            let b = *buf.get(*pos)?;
            *pos += 1;
            u64::from(b)
        }
        25 => {
            let s = buf.get(*pos..*pos + 2)?;
            *pos += 2;
            u64::from(u16::from_be_bytes([s[0], s[1]]))
        }
        26 => {
            let s = buf.get(*pos..*pos + 4)?;
            *pos += 4;
            u64::from(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
        }
        27 => {
            let s = buf.get(*pos..*pos + 8)?;
            *pos += 8;
            u64::from_be_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]])
        }
        _ => return None,
    };
    Some((major, val))
}

fn skip_cbor(buf: &[u8], pos: &mut usize) -> Option<()> {
    let (major, val) = read_cbor_head(buf, pos)?;
    match major {
        0 | 1 | 7 => Some(()),
        2 | 3 => {
            let len = usize::try_from(val).ok()?;
            if *pos + len > buf.len() {
                return None;
            }
            *pos += len;
            Some(())
        }
        4 => {
            for _ in 0..val {
                skip_cbor(buf, pos)?;
            }
            Some(())
        }
        5 => {
            for _ in 0..val {
                skip_cbor(buf, pos)?;
                skip_cbor(buf, pos)?;
            }
            Some(())
        }
        6 => skip_cbor(buf, pos),
        _ => None,
    }
}

fn cbor_map_get_bytes(buf: &[u8], target_key: u64) -> Option<Vec<u8>> {
    let mut pos = 0;
    let (major, count) = read_cbor_head(buf, &mut pos)?;
    if major != 5 {
        return None;
    }
    for _ in 0..count {
        let (km, kv) = read_cbor_head(buf, &mut pos)?;
        if km == 0 && kv == target_key {
            let (vm, vlen) = read_cbor_head(buf, &mut pos)?;
            if vm == 2 {
                let len = usize::try_from(vlen).ok()?;
                return buf.get(pos..pos + len).map(|s| s.to_vec());
            }
            return None;
        }
        if km == 2 || km == 3 {
            let len = usize::try_from(kv).ok()?;
            pos = pos.checked_add(len)?;
        }
        skip_cbor(buf, &mut pos)?;
    }
    None
}

fn cbor_map_get_nested_bytes(buf: &[u8], outer_key: u64, inner_key: &str) -> Option<Vec<u8>> {
    let mut pos = 0;
    let (major, count) = read_cbor_head(buf, &mut pos)?;
    if major != 5 {
        return None;
    }
    for _ in 0..count {
        let (km, kv) = read_cbor_head(buf, &mut pos)?;
        if km == 0 && kv == outer_key {
            let (im, icount) = read_cbor_head(buf, &mut pos)?;
            if im != 5 {
                return None;
            }
            for _ in 0..icount {
                let (ikm, ikv) = read_cbor_head(buf, &mut pos)?;
                if ikm == 3 {
                    let len = usize::try_from(ikv).ok()?;
                    let key_str = std::str::from_utf8(buf.get(pos..pos + len)?).ok()?;
                    pos += len;
                    if key_str == inner_key {
                        let (vm, vlen) = read_cbor_head(buf, &mut pos)?;
                        if vm == 2 {
                            let len = usize::try_from(vlen).ok()?;
                            return buf.get(pos..pos + len).map(|s| s.to_vec());
                        }
                        return None;
                    }
                    skip_cbor(buf, &mut pos)?;
                } else {
                    if ikm == 2 {
                        let len = usize::try_from(ikv).ok()?;
                        pos = pos.checked_add(len)?;
                    }
                    skip_cbor(buf, &mut pos)?;
                }
            }
            return None;
        }
        if km == 2 || km == 3 {
            let len = usize::try_from(kv).ok()?;
            pos = pos.checked_add(len)?;
        }
        skip_cbor(buf, &mut pos)?;
    }
    None
}

fn b64url_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(chunk.get(1).copied().unwrap_or(0));
        let b2 = u32::from(chunk.get(2).copied().unwrap_or(0));
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 0x3f) as usize] as char);
        }
    }
    out
}

fn b64url_decode(s: &str) -> Option<Vec<u8>> {
    let val = |b: u8| -> Option<u32> {
        match b {
            b'A'..=b'Z' => Some(u32::from(b - b'A')),
            b'a'..=b'z' => Some(u32::from(b - b'a' + 26)),
            b'0'..=b'9' => Some(u32::from(b - b'0' + 52)),
            b'-' | b'+' => Some(62),
            b'_' | b'/' => Some(63),
            _ => None,
        }
    };
    let clean: Vec<u8> = s.bytes().filter(|&b| b != b'=' && !b.is_ascii_whitespace()).collect();
    let mut out = Vec::with_capacity(clean.len() * 3 / 4);
    for chunk in clean.chunks(4) {
        let v0 = val(chunk[0])?;
        let v1 = val(*chunk.get(1)?)?;
        out.push(((v0 << 2) | (v1 >> 4)) as u8);
        if let Some(&c2) = chunk.get(2) {
            let v2 = val(c2)?;
            out.push((((v1 & 0x0f) << 4) | (v2 >> 2)) as u8);
            if let Some(&c3) = chunk.get(3) {
                let v3 = val(c3)?;
                out.push((((v2 & 0x03) << 6) | v3) as u8);
            }
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use ironrdp_rdpewa::WebAuthnRequestBody;

    use super::*;

    #[test]
    fn encodes_valid_ctap2_make_credential_and_get_assertion() {
        let make_opts = json!({
            "challenge": { "__b64u": b64url_encode(b"random-challenge-bytes") },
            "rp": { "id": "example.com", "name": "Example" },
            "user": { "id": { "__b64u": b64url_encode(b"user-1") }, "name": "alice", "displayName": "Alice" },
            "pubKeyCredParams": [{ "type": "public-key", "alg": -7 }],
            "authenticatorSelection": { "authenticatorAttachment": "platform", "residentKey": "preferred", "userVerification": "required" }
        });
        let req = build_make_credential_request("https://example.com", &make_opts).expect("make req");
        assert!(WebAuthnRequestBody::decode(&req.ctap_request).is_ok());

        let get_opts = json!({
            "challenge": { "__b64u": b64url_encode(b"login-challenge") },
            "rpId": "example.com",
            "allowCredentials": [{ "type": "public-key", "id": { "__b64u": b64url_encode(b"cred-123") } }],
            "userVerification": "preferred"
        });
        let req = build_get_assertion_request("https://example.com", &get_opts).expect("get req");
        assert!(WebAuthnRequestBody::decode(&req.ctap_request).is_ok());
    }
}
