//! Unified CDP page-bridge scripts & event parser for NOW-BROWSER capabilities that live in web content:
//! - Web Notifications (`0x27`: `NotificationShow` / `NotificationEvent`, main world)
//! - Media Session (`0x29`: `MediaSession` / `MediaCleared` / `MediaAction`, main world)
//! - Credential / Password Forms (`0x2C`: `CredForm` / `CredFill` / `CredSave`, isolated CDP world)
//!
//! Security: The server NEVER trusts any origin reported by page JavaScript. Every parsed event receives the
//! authoritative `NowBrowserOrigin` computed from CEF's tab URL, and credential events are accepted ONLY from the
//! isolated CDP world (`CRED_WORLD_NAME`) so untrusted page scripts cannot invoke the credential binding or tamper
//! with `__nowBrowserCredFill`.

use now_browser_pdu::now_proto_pdu::{NowGuid, Uuid};
use now_browser_pdu::{
    NowBrowserContext, NowBrowserCredField, NowBrowserCredFieldType, NowBrowserCredFormFlags, NowBrowserCredFormKind,
    NowBrowserCredFormMsg, NowBrowserF64, NowBrowserMediaAction, NowBrowserMediaActionMask, NowBrowserMediaSessionMsg,
    NowBrowserNotificationEventKind, NowBrowserNotificationFlags, NowBrowserNotificationShowMsg, NowBrowserOrigin,
    NowBrowserPlaybackState, NowBrowserRect,
};
use serde_json::Value;

/// Name of the main-world CDP binding (Web Notifications + Media Session).
#[cfg_attr(not(feature = "chromium"), expect(dead_code, reason = "used by Chromium CDP binding registration"))]
pub(crate) const BRIDGE_BINDING: &str = "__nowBrowserBridge";
/// Name of the isolated CDP world used exclusively for credential form observation & autofill.
pub(crate) const CRED_WORLD_NAME: &str = "now_browser_cred";
/// Name of the isolated-world CDP binding (Credentials `0x2C` only).
#[cfg_attr(not(feature = "chromium"), expect(dead_code, reason = "used by Chromium CDP binding registration"))]
pub(crate) const CRED_BINDING: &str = "__nowBrowserCredBridge";

/// Capabilities that the page bridge enables for a document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct BridgeFeatures {
    pub(crate) notifications: bool,
    pub(crate) media_session: bool,
    pub(crate) passwords: bool,
}

/// Parsed event emitted by the injected page bridge script.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum BridgeEvent {
    NotificationShow(NowBrowserNotificationShowMsg),
    MediaSession(NowBrowserMediaSessionMsg),
    MediaCleared { tab_id: u32 },
    CredForm {
        msg: NowBrowserCredFormMsg,
        anchor: NowBrowserRect,
    },
    CredSave {
        context: NowBrowserContext,
        origin: NowBrowserOrigin,
        username: String,
        password: String,
    },
}

/// Main-world document-init script (Web Notifications + Media Session only).
pub(crate) fn build_main_bridge_script() -> &'static str {
    r#"(function(){
if(window.__nowBrowserMainInstalled)return;
window.__nowBrowserMainInstalled=true;
const emit=(obj)=>{try{if(typeof window.__nowBrowserBridge==='function')window.__nowBrowserBridge(JSON.stringify(obj));}catch(_){}};

// 1. Web Notifications bridge
const notifMap=new Map();
window.__nowBrowserDispatchNotif=(id,kind)=>{
  const n=notifMap.get(id);
  if(!n)return;
  try{
    if(kind==='click'){
      const ev=new Event('click');
      if(typeof n.onclick==='function')n.onclick(ev);
      n.dispatchEvent(ev);
    }else if(kind==='close'){
      const ev=new Event('close');
      if(typeof n.onclose==='function')n.onclose(ev);
      n.dispatchEvent(ev);
      notifMap.delete(id);
    }
  }catch(_){}
};
if(typeof window.Notification==='function'){
  const NativeNotif=window.Notification;
  class BridgedNotification extends EventTarget{
    constructor(title,opts){
      super();
      opts=opts||{};
      this.title=String(title||'');
      this.body=String(opts.body||'');
      this.lang=String(opts.lang||'');
      this.tag=String(opts.tag||'');
      this.silent=Boolean(opts.silent);
      this.requireInteraction=Boolean(opts.requireInteraction);
      this.onclick=null;
      this.onclose=null;
      this.onshow=null;
      this.onerror=null;
      this._id=(typeof crypto!=='undefined'&&crypto.randomUUID)?crypto.randomUUID():'00000000-0000-4000-8000-'+String(Date.now()).slice(-12).padStart(12,'0');
      if(NativeNotif.permission==='granted'){
        notifMap.set(this._id,this);
        emit({kind:'notification_show',id:this._id,title:this.title.slice(0,256),body:this.body.slice(0,2048),lang:this.lang.slice(0,32),silent:this.silent,requireInteraction:this.requireInteraction,timestamp:Date.now()});
        queueMicrotask(()=>{try{const ev=new Event('show');if(typeof this.onshow==='function')this.onshow(ev);this.dispatchEvent(ev);}catch(_){}});
      }
    }
    close(){notifMap.delete(this._id);}
    static get permission(){return NativeNotif.permission;}
    static get maxActions(){return NativeNotif.maxActions||2;}
    static requestPermission(cb){return NativeNotif.requestPermission(cb);}
  }
  try{Object.defineProperty(window,'Notification',{value:BridgedNotification,configurable:true,writable:true});}catch(_){}
}

// 2. Media Session bridge
const mediaHandlers=new Map();
if(navigator.mediaSession&&typeof navigator.mediaSession.setActionHandler==='function'){
  const origSet=navigator.mediaSession.setActionHandler.bind(navigator.mediaSession);
  navigator.mediaSession.setActionHandler=(action,handler)=>{
    if(typeof handler==='function')mediaHandlers.set(action,handler);
    else mediaHandlers.delete(action);
    try{origSet(action,handler);}catch(_){}
  };
}
let lastMediaJson='';
const collectMedia=()=>{
  const els=Array.from(document.querySelectorAll('video,audio'));
  const active=els.find(e=>!e.paused&&!e.ended)||els.find(e=>e.currentTime>0&&!e.ended)||null;
  const ms=navigator.mediaSession;
  const meta=(ms&&ms.metadata)||null;
  if(!active&&!meta){
    if(lastMediaJson!==''){lastMediaJson='';emit({kind:'media_cleared'});}
    return;
  }
  const playback=active?(active.paused?'paused':'playing'):(ms&&ms.playbackState==='playing'?'playing':(ms&&ms.playbackState==='paused'?'paused':'none'));
  const title=(meta&&meta.title)||document.title||'';
  const artist=(meta&&meta.artist)||'';
  const album=(meta&&meta.album)||'';
  const dur=(active&&Number.isFinite(active.duration))?Math.round(active.duration*1000):0;
  const pos=(active&&Number.isFinite(active.currentTime))?Math.round(active.currentTime*1000):0;
  const rate=(active&&Number.isFinite(active.playbackRate))?active.playbackRate:1.0;
  const actions=Array.from(mediaHandlers.keys());
  if(active){
    if(!actions.includes('play'))actions.push('play');
    if(!actions.includes('pause'))actions.push('pause');
    if(!actions.includes('seekto'))actions.push('seekto');
    if(!actions.includes('stop'))actions.push('stop');
  }
  const payload={kind:'media_session',playback,title:String(title).slice(0,256),artist:String(artist).slice(0,256),album:String(album).slice(0,256),durationMs:Math.max(0,dur),positionMs:Math.max(0,pos),rate,actions};
  const key=JSON.stringify(payload);
  if(key!==lastMediaJson){lastMediaJson=key;emit(payload);}
};
let mediaTimer=null;
const scheduleMedia=()=>{if(mediaTimer)return;mediaTimer=setTimeout(()=>{mediaTimer=null;collectMedia();},200);};
['play','pause','ended','loadedmetadata','ratechange'].forEach(ev=>document.addEventListener(ev,scheduleMedia,true));
window.__nowBrowserMediaAction=(action,seekMs)=>{
  const h=mediaHandlers.get(action);
  if(typeof h==='function'){
    try{h(action==='seekto'?{action,seekTime:seekMs/1000}:{action});scheduleMedia();return;}catch(_){}
  }
  const els=Array.from(document.querySelectorAll('video,audio'));
  const el=els.find(e=>!e.paused&&!e.ended)||els[0];
  if(!el)return;
  try{
    if(action==='play')el.play();
    else if(action==='pause')el.pause();
    else if(action==='stop'){el.pause();el.currentTime=0;}
    else if(action==='seekto')el.currentTime=seekMs/1000;
    else if(action==='seekbackward')el.currentTime=Math.max(0,el.currentTime-10);
    else if(action==='seekforward')el.currentTime=el.currentTime+10;
    scheduleMedia();
  }catch(_){}
};
})();"#
}

/// Isolated-world document-init script (Credentials `0x2C` form observer & DOM filler).
///
/// Runs inside `CRED_WORLD_NAME` so untrusted page scripts cannot invoke `__nowBrowserCredBridge` or overwrite
/// `__nowBrowserCredFill`.
pub(crate) fn build_isolated_cred_script() -> &'static str {
    r#"(function(){
if(window.__nowBrowserCredInstalled)return;
window.__nowBrowserCredInstalled=true;
const emit=(obj)=>{try{if(typeof window.__nowBrowserCredBridge==='function')window.__nowBrowserCredBridge(JSON.stringify(obj));}catch(_){}};
let nextCredId=1;
const formIds=new WeakMap();
const fieldIds=new WeakMap();
const fieldById=new Map();
const getFormId=(el)=>{let id=formIds.get(el);if(!id){id=nextCredId++;formIds.set(el,id);}return id;};
const getFieldId=(el)=>{let id=fieldIds.get(el);if(!id){id=nextCredId++;fieldIds.set(el,id);fieldById.set(id,el);}return id;};
const classifyInput=(el)=>{
  const t=(el.type||'text').toLowerCase();
  const ac=(el.autocomplete||'').toLowerCase();
  const nm=((el.name||'')+' '+(el.id||'')).toLowerCase();
  if(t==='password')return ac.includes('new-password')?'new_password':'current_password';
  if(t==='email'||ac.includes('email')||nm.includes('email'))return 'email';
  if(t==='text'||t==='tel'){
    if(ac.includes('username')||nm.includes('user')||nm.includes('login')||nm.includes('acct'))return 'username';
  }
  return null;
};
const inspectForm=(target)=>{
  if(!(target instanceof HTMLInputElement))return;
  const kind=classifyInput(target);
  if(!kind)return;
  const scope=target.form||document;
  const inputs=Array.from(scope.querySelectorAll('input')).filter(el=>el.offsetParent!==null||el===target);
  const pw=inputs.find(el=>(el.type||'').toLowerCase()==='password');
  if(!pw)return;
  const fields=[];
  for(const inp of inputs){
    const ft=classifyInput(inp);
    if(!ft)continue;
    fields.push({fieldId:getFieldId(inp),fieldType:ft,label:String(inp.placeholder||inp.name||inp.id||'').slice(0,128)});
  }
  if(!fields.length)return;
  const dpr=window.devicePixelRatio||1;
  const r=target.getBoundingClientRect();
  const fid=getFormId(target.form||pw);
  emit({kind:'cred_form',formId:fid,focusedFieldId:getFieldId(target),notSecure:window.location.protocol!=='https:',fields,anchor:{x:Math.round(r.left*dpr),y:Math.round(r.bottom*dpr),w:Math.round(r.width*dpr),h:Math.round(r.height*dpr)}});
};
document.addEventListener('focusin',(ev)=>{try{inspectForm(ev.target);}catch(_){}},true);
document.addEventListener('submit',(ev)=>{
  try{
    const form=ev.target;
    if(!(form instanceof HTMLFormElement))return;
    const inputs=Array.from(form.querySelectorAll('input'));
    const pw=inputs.find(el=>(el.type||'').toLowerCase()==='password'&&el.value);
    if(!pw)return;
    const user=inputs.find(el=>{const ft=classifyInput(el);return(ft==='username'||ft==='email')&&el.value;})||inputs.find(el=>(el.type||'text').toLowerCase()==='text'&&el.value);
    emit({kind:'cred_save',username:user?String(user.value).slice(0,256):'',password:String(pw.value).slice(0,512)});
  }catch(_){}
},true);
window.__nowBrowserCredFill=(pairs)=>{
  const setter=Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype,'value')?.set;
  for(const p of pairs){
    const el=fieldById.get(p.fieldId);
    if(!el)continue;
    try{
      if(setter)setter.call(el,p.value);else el.value=p.value;
      el.dispatchEvent(new Event('input',{bubbles:true}));
      el.dispatchEvent(new Event('change',{bubbles:true}));
    }catch(_){}
  }
};
})();"#
}

/// Parses a JSON payload delivered by the page bridge into a typed [`BridgeEvent`], always applying the server's
/// authoritative `origin` (never trusting page-supplied origins) and enforcing isolated-world origin for credentials.
pub(crate) fn parse_bridge_event(
    tab_id: u32,
    document_id: u32,
    origin: NowBrowserOrigin,
    from_isolated_world: bool,
    raw: &str,
    features: BridgeFeatures,
) -> Option<BridgeEvent> {
    let val: Value = serde_json::from_str(raw).ok()?;
    let obj = val.as_object()?;
    let kind = obj.get("kind")?.as_str()?;
    match kind {
        "notification_show" if features.notifications && !from_isolated_world => {
            if origin.is_opaque() {
                return None;
            }
            let uuid = obj
                .get("id")
                .and_then(Value::as_str)
                .and_then(|s| Uuid::parse_str(s).ok())?;
            let title = obj.get("title").and_then(Value::as_str).unwrap_or("");
            let body = obj.get("body").and_then(Value::as_str).unwrap_or("");
            let mut msg = NowBrowserNotificationShowMsg::new(NowGuid::new(uuid), tab_id, origin, title, body);
            msg.lang = obj.get("lang").and_then(Value::as_str).unwrap_or("").to_owned();
            msg.timestamp = obj.get("timestamp").and_then(Value::as_u64).unwrap_or(0);
            if obj.get("silent").and_then(Value::as_bool).unwrap_or(false) {
                msg.flags |= NowBrowserNotificationFlags::SILENT;
            }
            if obj.get("requireInteraction").and_then(Value::as_bool).unwrap_or(false) {
                msg.flags |= NowBrowserNotificationFlags::REQUIRE_INTERACTION;
            }
            Some(BridgeEvent::NotificationShow(msg))
        }
        "media_session" if features.media_session && !from_isolated_world => {
            let playback = match obj.get("playback").and_then(Value::as_str).unwrap_or("none") {
                "playing" => NowBrowserPlaybackState::PLAYING,
                "paused" => NowBrowserPlaybackState::PAUSED,
                _ => NowBrowserPlaybackState::NONE,
            };
            let title = obj.get("title").and_then(Value::as_str).unwrap_or("");
            let artist = obj.get("artist").and_then(Value::as_str).unwrap_or("");
            let album = obj.get("album").and_then(Value::as_str).unwrap_or("");
            let mut actions = NowBrowserMediaActionMask::empty();
            if let Some(arr) = obj.get("actions").and_then(Value::as_array) {
                for a in arr {
                    match a.as_str() {
                        Some("play") => actions |= NowBrowserMediaActionMask::PLAY,
                        Some("pause") => actions |= NowBrowserMediaActionMask::PAUSE,
                        Some("previoustrack") => actions |= NowBrowserMediaActionMask::PREVIOUS_TRACK,
                        Some("nexttrack") => actions |= NowBrowserMediaActionMask::NEXT_TRACK,
                        Some("seekbackward") => actions |= NowBrowserMediaActionMask::SEEK_BACKWARD,
                        Some("seekforward") => actions |= NowBrowserMediaActionMask::SEEK_FORWARD,
                        Some("seekto") => actions |= NowBrowserMediaActionMask::SEEK_TO,
                        Some("stop") => actions |= NowBrowserMediaActionMask::STOP,
                        _ => {}
                    }
                }
            }
            let mut msg = NowBrowserMediaSessionMsg::new(tab_id, playback);
            msg.title = title.to_owned();
            msg.artist = artist.to_owned();
            msg.album = album.to_owned();
            msg.actions = actions;
            msg.duration_ms = obj.get("durationMs").and_then(Value::as_u64).unwrap_or(0);
            msg.position_ms = obj.get("positionMs").and_then(Value::as_u64).unwrap_or(0);
            if let Some(rate) = obj.get("rate").and_then(Value::as_f64).and_then(NowBrowserF64::new) {
                msg.rate = rate;
            }
            Some(BridgeEvent::MediaSession(msg))
        }
        "media_cleared" if features.media_session && !from_isolated_world => Some(BridgeEvent::MediaCleared { tab_id }),
        "cred_form" if features.passwords && from_isolated_world => {
            if origin.is_opaque() {
                return None;
            }
            let form_id = u32::try_from(obj.get("formId")?.as_u64()?).ok()?;
            let focused_field_id = u32::try_from(obj.get("focusedFieldId")?.as_u64()?).ok()?;
            let mut fields = Vec::new();
            for item in obj.get("fields")?.as_array()? {
                let fid = u32::try_from(item.get("fieldId")?.as_u64()?).ok()?;
                let ftype = match item.get("fieldType")?.as_str()? {
                    "username" => NowBrowserCredFieldType::USERNAME,
                    "email" => NowBrowserCredFieldType::EMAIL,
                    "current_password" => NowBrowserCredFieldType::CURRENT_PASSWORD,
                    "new_password" => NowBrowserCredFieldType::NEW_PASSWORD,
                    _ => continue,
                };
                let label = item.get("label").and_then(Value::as_str).unwrap_or("");
                fields.push(NowBrowserCredField::new(fid, ftype, label));
            }
            if fields.is_empty() {
                return None;
            }
            let not_secure = !origin.serialized.starts_with("https://");
            let mut msg = NowBrowserCredFormMsg::new(
                form_id,
                NowBrowserContext { tab_id, document_id },
                NowBrowserCredFormKind::SIGN_IN,
                focused_field_id,
                origin,
                fields,
            );
            if not_secure {
                msg.flags |= NowBrowserCredFormFlags::NOT_SECURE;
            }
            let anchor = obj
                .get("anchor")
                .and_then(Value::as_object)
                .map(|a| NowBrowserRect {
                    x: a.get("x").and_then(Value::as_i64).and_then(|v| i32::try_from(v).ok()).unwrap_or(0),
                    y: a.get("y").and_then(Value::as_i64).and_then(|v| i32::try_from(v).ok()).unwrap_or(0),
                    width: a.get("w").and_then(Value::as_u64).and_then(|v| u32::try_from(v).ok()).unwrap_or(0),
                    height: a.get("h").and_then(Value::as_u64).and_then(|v| u32::try_from(v).ok()).unwrap_or(0),
                })
                .unwrap_or_default();
            Some(BridgeEvent::CredForm { msg, anchor })
        }
        "cred_save" if features.passwords && from_isolated_world => {
            if origin.is_opaque() {
                return None;
            }
            let username = obj.get("username").and_then(Value::as_str).unwrap_or("").to_owned();
            let password = obj.get("password").and_then(Value::as_str).unwrap_or("").to_owned();
            if password.is_empty() {
                return None;
            }
            Some(BridgeEvent::CredSave {
                context: NowBrowserContext { tab_id, document_id },
                origin,
                username,
                password,
            })
        }
        _ => None,
    }
}

/// Builds the JS expression to dispatch a `NOW_BROWSER_NOTIFICATION_EVENT_MSG` back into the page.
pub(crate) fn notification_event_js(id: NowGuid, kind: NowBrowserNotificationEventKind) -> Option<String> {
    let ev = match kind {
        NowBrowserNotificationEventKind::CLICKED | NowBrowserNotificationEventKind::ACTION_CLICKED => "click",
        NowBrowserNotificationEventKind::CLOSED => "close",
        _ => return None,
    };
    let id_json = serde_json::to_string(&id.to_string()).ok()?;
    Some(format!(
        "window.__nowBrowserDispatchNotif&&window.__nowBrowserDispatchNotif({id_json},'{ev}');"
    ))
}

/// Builds the JS expression to execute a `NOW_BROWSER_MEDIA_ACTION_MSG` in the page.
pub(crate) fn media_action_js(action: NowBrowserMediaAction, seek_ms: u64) -> Option<String> {
    let name = match action {
        NowBrowserMediaAction::PLAY => "play",
        NowBrowserMediaAction::PAUSE => "pause",
        NowBrowserMediaAction::PREVIOUS_TRACK => "previoustrack",
        NowBrowserMediaAction::NEXT_TRACK => "nexttrack",
        NowBrowserMediaAction::SEEK_BACKWARD => "seekbackward",
        NowBrowserMediaAction::SEEK_FORWARD => "seekforward",
        NowBrowserMediaAction::SEEK_TO => "seekto",
        NowBrowserMediaAction::STOP => "stop",
        _ => return None,
    };
    Some(format!(
        "window.__nowBrowserMediaAction&&window.__nowBrowserMediaAction('{name}',{seek_ms});"
    ))
}

/// Builds the JS expression to fill DOM fields from `NOW_BROWSER_CRED_FILL_RSP_MSG` values (evaluated in the
/// isolated credential world).
///
/// The returned string contains sensitive values and MUST NOT be logged.
pub(crate) fn cred_fill_js(values: &[now_browser_pdu::NowBrowserCredFieldValue]) -> Option<String> {
    let pairs: Vec<Value> = values
        .iter()
        .map(|v| serde_json::json!({ "fieldId": v.field_id, "value": v.value }))
        .collect();
    let encoded = serde_json::to_string(&pairs).ok()?;
    Some(format!(
        "window.__nowBrowserCredFill&&window.__nowBrowserCredFill({encoded});"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: BridgeFeatures = BridgeFeatures {
        notifications: true,
        media_session: true,
        passwords: true,
    };

    #[test]
    fn parses_events_using_server_authoritative_origin_and_enforces_isolated_world() {
        let server_origin = NowBrowserOrigin::new("https://real.test", "real.test");

        // Spoofed origin inside JSON must be ignored in favor of `server_origin`.
        let notif = parse_bridge_event(
            3,
            7,
            server_origin.clone(),
            false,
            r#"{"kind":"notification_show","id":"00112233-4455-6677-8899-aabbccddeeff","origin":{"serialized":"https://spoof.test","display":"spoof.test"},"title":"New mail","body":"Hello","silent":true,"timestamp":1234}"#,
            ALL,
        )
        .expect("notification");
        let BridgeEvent::NotificationShow(n) = notif else {
            panic!("expected NotificationShow");
        };
        assert_eq!(n.origin, server_origin);
        assert!(n.flags.contains(NowBrowserNotificationFlags::SILENT));

        let media = parse_bridge_event(
            3,
            7,
            server_origin.clone(),
            false,
            r#"{"kind":"media_session","playback":"playing","title":"Song","artist":"Band","album":"LP","durationMs":180000,"positionMs":5000,"rate":1.0,"actions":["play","pause","nexttrack"]}"#,
            ALL,
        )
        .expect("media");
        let BridgeEvent::MediaSession(m) = media else {
            panic!("expected MediaSession");
        };
        assert_eq!(m.playback, NowBrowserPlaybackState::PLAYING);
        assert!(m.actions.contains(NowBrowserMediaActionMask::NEXT_TRACK));

        // Credential events from the untrusted main world MUST be rejected.
        let main_world_cred = parse_bridge_event(
            3,
            7,
            server_origin.clone(),
            false,
            r#"{"kind":"cred_save","username":"alice","password":"pw"}"#,
            ALL,
        );
        assert!(main_world_cred.is_none());

        // Credential events from the isolated world use server_origin.
        let cred = parse_bridge_event(
            3,
            7,
            server_origin.clone(),
            true,
            r#"{"kind":"cred_form","formId":1,"focusedFieldId":2,"fields":[{"fieldId":2,"fieldType":"username","label":"User"},{"fieldId":3,"fieldType":"current_password","label":"Pass"}],"anchor":{"x":10,"y":40,"w":200,"h":24}}"#,
            ALL,
        )
        .expect("cred");
        let BridgeEvent::CredForm { msg, anchor } = cred else {
            panic!("expected CredForm");
        };
        assert_eq!(msg.origin, server_origin);
        assert_eq!(msg.fields.len(), 2);
        assert_eq!(anchor.y, 40);
    }

    #[test]
    fn ignores_disabled_features_and_opaque_origins() {
        let none = BridgeFeatures::default();
        let opaque = NowBrowserOrigin::new(NowBrowserOrigin::OPAQUE, "");
        assert!(parse_bridge_event(1, 1, opaque.clone(), false, r#"{"kind":"media_cleared"}"#, none).is_none());
        assert!(
            parse_bridge_event(
                1,
                1,
                opaque,
                true,
                r#"{"kind":"cred_save","username":"a","password":"b"}"#,
                ALL
            )
            .is_none()
        );
    }
}
