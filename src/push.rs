//! Pushes to phones running Herdr mobile (kfiducia/herdr-mobile), when nobody is at any Mac.
//!
//! Off unless `push.json` exists in the app's config folder. Then:
//! - Each Mac pushes only for agents on its own core (a local `tN` address), so an agent is
//!   pushed by exactly one Mac: the one it runs on.
//! - Each Mac writes when its keyboard or mouse was last used to the document
//!   `herdr-app-presence` on its own core. A push is skipped while anyone used any Mac this
//!   core reaches in the last 10 minutes: that Mac's desktop notification covers it.
//! - Phones register in the document `herdr-mobile-devices` on each core: an APNs token, its
//!   environment, and an ML-KEM-1024 notify key. The payload is sealed to that key (wire format
//!   v1, herdr-mobile Sources/HerdrKit/Push.swift), so Apple only carries ciphertext.
//!
//! `push.json`:
//! ```json
//! {"team": "98HL9432XR", "topic": "com.kfiducia.herdr",
//!  "keys": {"sandbox": {"key_id": "…", "p8": "push/AuthKey_….p8"},
//!           "production": {"key_id": "…", "p8": "push/AuthKey_….p8"}}}
//! ```
//! `p8` paths are relative to the config folder; the APNs auth token (ES256, Apple's only
//! choice) authenticates this Mac to Apple and protects nothing in the payload.

use std::collections::{HashMap, HashSet};
use std::io::Write as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use aes_gcm::{Aes256Gcm, KeyInit as _, Nonce, aead::Aead};
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use hkdf::Hkdf;
use ml_kem::{Encapsulate, EncapsulationKey1024, Key};
use p256::ecdsa::{Signature, SigningKey, signature::Signer};
use p256::pkcs8::DecodePrivateKey;
use serde_json::{Value, json};
use sha2_11::Sha256;

use crate::hc::Core;

pub const DEVICES_DOC: &str = "herdr-mobile-devices";
pub const PRESENCE_DOC: &str = "herdr-app-presence";
const INFO: &[u8] = b"herdr-push-v1";
/// Someone used a Mac this recently: they'll see its desktop notification instead.
const PRESENT_MS: u64 = 10 * 60 * 1000;
/// APNs tokens live an hour at most; renew well before.
const TOKEN_FOR: Duration = Duration::from_secs(40 * 60);

static CORE: OnceLock<Arc<Core>> = OnceLock::new();
/// Pushes already sent, by terminal, turn, status time and record: one per dialog.
static SENT: Mutex<Option<HashSet<String>>> = Mutex::new(None);
static TOKENS: Mutex<Option<HashMap<String, (String, Instant)>>> = Mutex::new(None);

#[derive(serde::Deserialize, Clone)]
struct Config {
    team: String,
    topic: String,
    keys: HashMap<String, KeyConfig>,
}

#[derive(serde::Deserialize, Clone)]
struct KeyConfig {
    key_id: String,
    p8: String,
}

fn config_path() -> PathBuf {
    crate::mods::app_dir().join("push.json")
}

fn config() -> Option<Config> {
    let text = std::fs::read_to_string(config_path()).ok()?;
    match serde_json::from_str(&text) {
        Ok(c) => Some(c),
        Err(e) => {
            tracing::warn!("push.json: {e}");
            None
        }
    }
}

/// Starts publishing this Mac's presence, if pushes are configured.
pub fn init(core: Arc<Core>) {
    if config().is_none() {
        return;
    }
    let _ = CORE.set(core.clone());
    std::thread::Builder::new()
        .name("push-presence".into())
        .spawn(move || {
            let mut written = 0u64;
            loop {
                if let Some(last) = last_input_ms() {
                    // Write when it moved by a minute or more: enough for a 10-minute window.
                    if last >= written + 60_000 {
                        if let Err(e) = set_doc(&core, PRESENCE_DOC, None, |_| json!({ "last_input_ms": last })) {
                            tracing::debug!("push presence: {e}");
                        } else {
                            written = last;
                        }
                    }
                }
                std::thread::sleep(Duration::from_secs(30));
            }
        })
        .ok();
}

/// A toast asked for a system notification: push it to phones if it's about one of this
/// core's agents and nobody is at any Mac.
pub fn on_toast(note: &Value) {
    if note.get("system").and_then(Value::as_bool) != Some(true) {
        return;
    }
    let Some(terminal) = note
        .get("action")
        .filter(|a| a.get("name").and_then(Value::as_str) == Some("agent.focus"))
        .and_then(|a| a.get("args")?.get("terminal")?.as_str())
        .map(str::to_owned)
    else {
        return;
    };
    // Another machine's agent: that machine's own Herdr pushes it.
    if terminal.contains('/') {
        return;
    }
    let (Some(core), Some(config)) = (CORE.get().cloned(), config()) else { return };
    let title = note.get("title").and_then(Value::as_str).unwrap_or("Herdr").to_owned();
    let body = note.get("body").and_then(Value::as_str).unwrap_or_default().to_owned();
    std::thread::Builder::new()
        .name("push-send".into())
        .spawn(move || {
            if let Err(e) = push(&core, &config, &terminal, &title, &body) {
                tracing::warn!("push {terminal}: {e}");
            }
        })
        .ok();
}

/// A `notification.show` note: push it (state "note", no buttons) when nobody is at any Mac.
/// `terminal` is the address its click opens, or "". A note about a `herdr.mute=1` terminal, or
/// one whose labels can't be read, is never pushed (the desktop still shows it: it was asked for).
pub fn on_note(note: &Value) {
    if note.get("system").and_then(Value::as_bool) == Some(false) {
        return;
    }
    let (Some(core), Some(config)) = (CORE.get().cloned(), config()) else { return };
    let text = |k: &str| note.get(k).and_then(Value::as_str).unwrap_or_default().to_owned();
    let terminal = note.get("action").and_then(|a| a.get("args")?.get("terminal")?.as_str()).unwrap_or_default().to_owned();
    let (title, body) = (text("title"), text("body"));
    let send_all = move || -> Result<(), String> {
        if let Some(who) = someone_present(&core) {
            tracing::info!("push note: skipped, {who} is in use");
            return Ok(());
        }
        // About a terminal: pushed only once it's known not to be muted (a failed look stays quiet).
        if !terminal.is_empty() && note_held(&core.call("terminal.get", json!({ "terminal": terminal })).map_err(|e| e.to_string())) {
            tracing::info!("push note: not pushed, {terminal} is muted or can't be read");
            return Ok(());
        }
        let allowed = NOTE_THROTTLE.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(NoteThrottle::default).allow(&terminal, &title, Instant::now());
        if !allowed {
            tracing::debug!("push note: dropped, too many ({terminal:?}, {title:?})");
            return Ok(());
        }
        let name = core.hello.get("core").and_then(|c| c.get("name")).and_then(Value::as_str).unwrap_or_default();
        let message = note_message(name, &terminal, &title, &body);
        let plain = serde_json::to_vec(&message).map_err(|e| e.to_string())?;
        let devices = core.call("doc.get", json!({ "name": DEVICES_DOC })).map_err(|e| e.to_string())?;
        for (id, device) in devices.get("value").and_then(Value::as_object).into_iter().flatten() {
            let sent = (|| -> Result<(), String> {
                let text = |k: &str| device.get(k).and_then(Value::as_str).unwrap_or_default();
                let token = text("token");
                if token.is_empty() || !token.chars().all(|c| c.is_ascii_hexdigit()) {
                    return Err("no valid device token".into());
                }
                let environment = text("environment");
                let key = config.keys.get(environment).ok_or_else(|| format!("no APNs key for {environment}"))?;
                let (ct, sealed) = seal(&plain, &B64.decode(text("notify_key")).map_err(|e| e.to_string())?)?;
                let payload = note_payload(&message, &ct, &sealed);
                let size = payload.to_string().len();
                if size > APNS_MAX {
                    return Err(format!("payload is {size} bytes, over APNs' {APNS_MAX}"));
                }
                let host = if environment == "production" { "api.push.apple.com" } else { "api.sandbox.push.apple.com" };
                let topic = device.get("topic").and_then(Value::as_str).unwrap_or(&config.topic);
                let mut child = Command::new("/usr/bin/curl")
                    .args(["-sS", "--http2", "--max-time", "15", "-o", "/dev/null", "-w", "%{http_code}"])
                    .args(["-H", &format!("authorization: bearer {}", auth_token(&config, key)?)])
                    .args(["-H", &format!("apns-topic: {topic}"), "-H", "apns-push-type: alert", "-H", "apns-priority: 10"])
                    .args(["--data-binary", "@-", &format!("https://{host}/3/device/{token}")])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .map_err(|e| e.to_string())?;
                child.stdin.take().ok_or("no stdin")?.write_all(payload.to_string().as_bytes()).map_err(|e| e.to_string())?;
                let out = child.wait_with_output().map_err(|e| e.to_string())?;
                match String::from_utf8_lossy(&out.stdout) {
                    s if s == "200" => Ok(()),
                    s => Err(format!("APNs answered {s}: {}", String::from_utf8_lossy(&out.stderr))),
                }
            })();
            if let Err(e) = sent {
                tracing::warn!("push note to {id}: {e}");
            }
        }
        Ok(())
    };
    std::thread::Builder::new()
        .name("push-note".into())
        .spawn(move || {
            if let Err(e) = send_all() {
                tracing::warn!("push note: {e}");
            }
        })
        .ok();
}

/// A note's message for the phone. Another machine's terminal (`m2air/t7`) is `t7` on core
/// `m2air`, as the phone finds it (`core` first); a local `t7` is on this core.
fn note_message(this_core: &str, terminal: &str, title: &str, body: &str) -> Value {
    let (core, terminal) = match terminal.split_once('/') {
        Some((machine, t)) if !machine.is_empty() => (machine, t),
        _ => (this_core, terminal),
    };
    json!({ "core": core, "terminal": terminal, "title": cut(title, NOTE_TITLE), "body": cut(body, NOTE_BODY), "state": "note", "turn": 0 })
}

/// Whether a note about a terminal stays off the phone: it's muted (`herdr.mute=1`), or its
/// `terminal.get` failed, so whether it's muted is unknown.
fn note_held(found: &Result<Value, String>) -> bool {
    found.as_ref().map_or(true, |t| t.pointer("/labels/herdr.mute").and_then(Value::as_str) == Some("1"))
}

/// Notes pushed lately: a script posting in a loop mustn't flood the phone.
static NOTE_THROTTLE: Mutex<Option<NoteThrottle>> = Mutex::new(None);
/// One push per (terminal, title) in this long, and at most `NOTE_PER_MINUTE` a minute in all.
const NOTE_REPEAT: Duration = Duration::from_secs(30);
const NOTE_PER_MINUTE: usize = 10;

#[derive(Default)]
struct NoteThrottle {
    last: HashMap<(String, String), Instant>,
    recent: std::collections::VecDeque<Instant>,
}

impl NoteThrottle {
    /// Whether a note may be pushed `now`; counts it if so.
    fn allow(&mut self, terminal: &str, title: &str, now: Instant) -> bool {
        self.last.retain(|_, at| now.saturating_duration_since(*at) < NOTE_REPEAT);
        while self.recent.front().is_some_and(|at| now.saturating_duration_since(*at) >= Duration::from_secs(60)) {
            self.recent.pop_front();
        }
        let key = (terminal.to_owned(), title.to_owned());
        if self.last.contains_key(&key) || self.recent.len() >= NOTE_PER_MINUTE {
            return false;
        }
        self.last.insert(key, now);
        self.recent.push_back(now);
        true
    }
}

/// APNs refuses a payload over 4 KB, and the ML-KEM ciphertext alone takes about 2.1 KB of it.
const APNS_MAX: usize = 4096;
const NOTE_TITLE: usize = 120;
const NOTE_BODY: usize = 400;

/// `s` in at most `max` characters, ending with "…" when cut.
fn cut(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_owned();
    }
    s.chars().take(max - 1).chain(['…']).collect()
}

/// What APNs carries for a note: a generic alert the notification extension replaces with the
/// sealed message, and no category, so no Approve/Deny buttons.
fn note_payload(message: &Value, ct: &[u8], sealed: &[u8]) -> Value {
    let thread = format!("{}/{}", message["core"].as_str().unwrap_or_default(), message["terminal"].as_str().unwrap_or_default());
    json!({
        "aps": { "alert": { "title": "Herdr", "body": "New notification" }, "mutable-content": 1, "sound": "default", "thread-id": thread },
        "h": { "v": 1, "ct": B64.encode(ct), "box": B64.encode(sealed) },
    })
}

#[cfg(test)]
mod note_tests {
    use super::*;
    use ml_kem::{DecapsulationKey, KeyExport, MlKem1024};

    #[test]
    fn a_note_names_the_core_its_terminal_is_on() {
        let m = note_message("studio", "m2air/t7", "Review ready", "PR 12");
        assert_eq!(m, json!({ "core": "m2air", "terminal": "t7", "title": "Review ready", "body": "PR 12", "state": "note", "turn": 0 }));
        let m = note_message("studio", "t7", "x", "");
        assert_eq!((m["core"].as_str(), m["terminal"].as_str()), (Some("studio"), Some("t7")));
        let m = note_message("studio", "", "x", "");
        assert_eq!((m["core"].as_str(), m["terminal"].as_str()), (Some("studio"), Some("")), "about no terminal");
    }

    #[test]
    fn a_note_about_a_muted_or_unreadable_terminal_stays_off_the_phone() {
        assert!(note_held(&Ok(json!({ "labels": { "herdr.mute": "1" } }))));
        assert!(note_held(&Err("no such terminal".into())), "fails closed");
        assert!(!note_held(&Ok(json!({ "labels": {} }))));
        assert!(!note_held(&Ok(json!({ "labels": { "herdr.mute": "" } }))));
    }

    #[test]
    fn notes_are_pushed_once_per_terminal_and_title_per_30_s_and_ten_a_minute() {
        let mut t = NoteThrottle::default();
        let start = Instant::now();
        let at = |s: u64| start + Duration::from_secs(s);
        assert!(t.allow("t7", "Review ready", at(0)));
        assert!(!t.allow("t7", "Review ready", at(29)), "the same note again within 30 s");
        assert!(t.allow("t7", "Chat down", at(29)), "another title");
        assert!(t.allow("t8", "Review ready", at(29)), "another terminal");
        assert!(t.allow("t7", "Review ready", at(30)), "30 s later");
        // Four so far; six more fit in the minute, the eleventh doesn't.
        for i in 0..6 {
            assert!(t.allow("", &format!("job {i}"), at(40)));
        }
        assert!(!t.allow("", "job 6", at(40)), "ten a minute in all");
        assert!(t.allow("", "job 6", at(61)), "the first ones aged out");
    }

    #[test]
    fn a_long_note_is_cut_to_fit_apns_with_no_buttons() {
        let body = "x".repeat(5000);
        let title = "t".repeat(500);
        let m = note_message("studio", "t7", &title, &body);
        let shown = m["body"].as_str().unwrap();
        assert_eq!(shown.chars().count(), 400);
        assert!(shown.ends_with('…'));
        assert_eq!(m["title"].as_str().unwrap().chars().count(), 120);
        assert_eq!(cut("short", 400), "short", "what fits stays whole");
        assert_eq!(cut("ééé", 2), "é…", "counted in characters, not bytes");
        // Sealed to a real notify key, the whole payload stays under APNs' limit.
        let seed: [u8; 64] = std::array::from_fn(|i| i as u8);
        let dk = DecapsulationKey::<MlKem1024>::from_seed(seed.into());
        let ek = dk.encapsulation_key().to_bytes();
        let (ct, sealed) = seal(&serde_json::to_vec(&m).unwrap(), ek.as_slice()).unwrap();
        let payload = note_payload(&m, &ct, &sealed);
        assert!(payload.to_string().len() <= APNS_MAX, "{} bytes", payload.to_string().len());
        assert!(payload["aps"].get("category").is_none(), "no Approve/Deny");
        assert_eq!(payload["aps"]["alert"], json!({ "title": "Herdr", "body": "New notification" }));
        assert_eq!(payload["aps"]["mutable-content"], json!(1));
        assert_eq!(payload["aps"]["thread-id"], json!("studio/t7"));
        assert_eq!(payload["h"]["v"], json!(1));
    }
}

fn push(core: &Core, config: &Config, terminal: &str, title: &str, body: &str) -> Result<(), String> {
    if let Some(who) = someone_present(core) {
        tracing::info!("push {terminal}: skipped, {who} is in use");
        return Ok(());
    }
    let t = core.call("terminal.get", json!({ "terminal": terminal })).map_err(|e| e.to_string())?;
    let message = message(core, &t, terminal, title, body)?;
    let key = format!(
        "{terminal}|{}|{}|{}",
        message["turn"],
        message.get("status_ms").unwrap_or(&Value::Null),
        message.get("record").unwrap_or(&Value::Null)
    );
    {
        let mut sent = SENT.lock().unwrap_or_else(|e| e.into_inner());
        if !sent.get_or_insert_with(HashSet::new).insert(key) {
            return Ok(()); // this dialog was pushed already
        }
    }
    let devices = core.call("doc.get", json!({ "name": DEVICES_DOC })).map_err(|e| e.to_string())?;
    let Some(devices) = devices.get("value").and_then(Value::as_object) else { return Ok(()) };
    let plain = serde_json::to_vec(&message).map_err(|e| e.to_string())?;
    for (id, device) in devices {
        if let Err(e) = send(config, device, &message, &plain) {
            tracing::warn!("push {terminal} to {id}: {e}");
        }
    }
    Ok(())
}

/// What the phone needs: the dialog (so Approve can check it's still the one shown) and the text.
fn message(core: &Core, t: &Value, terminal: &str, title: &str, body: &str) -> Result<Value, String> {
    let status = t.get("status").cloned().unwrap_or(Value::Null);
    // The waiting record: the root, else the first blocked sub-agent by id (as the phone picks).
    let mut blocked: Option<(Option<String>, Value)> = (status.get("state").and_then(Value::as_str) == Some("blocked")).then(|| (None, status.clone()));
    if blocked.is_none() {
        if let Some(records) = t.get("records").and_then(Value::as_object) {
            let mut ids: Vec<&String> = records.keys().collect();
            ids.sort();
            blocked = ids
                .into_iter()
                .find(|id| records[*id].get("state").and_then(Value::as_str) == Some("blocked"))
                .map(|id| (Some(id.clone()), records[id].clone()));
        }
    }
    let shown = blocked.as_ref().map(|(_, s)| s.clone()).unwrap_or(status);
    let mut message = json!({
        "core": core.hello.get("core").and_then(|c| c.get("name")).and_then(Value::as_str).unwrap_or_default(),
        "terminal": terminal,
        "title": title,
        "body": if body.is_empty() { shown.get("msg").and_then(Value::as_str).unwrap_or("Waiting on you") } else { body },
        "state": shown.get("state").and_then(Value::as_str).unwrap_or("blocked"),
        "turn": t.get("turn").and_then(Value::as_u64).unwrap_or(0),
    });
    if let Some(kind) = shown.get("kind").filter(|k| !k.is_null()) {
        message["kind"] = kind.clone();
    }
    if let Some(msg) = shown.get("msg").filter(|m| !m.is_null()) {
        message["msg"] = msg.clone();
    }
    if let Some(ms) = t.get("status_ms").filter(|m| !m.is_null()) {
        message["status_ms"] = ms.clone();
    }
    if let Some((Some(record), _)) = blocked {
        message["record"] = json!(record);
    }
    Ok(message)
}

fn send(config: &Config, device: &Value, message: &Value, plain: &[u8]) -> Result<(), String> {
    let text = |k: &str| device.get(k).and_then(Value::as_str).unwrap_or_default();
    let (token, environment, notify_key) = (text("token"), text("environment"), text("notify_key"));
    if token.is_empty() || !token.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err("no valid device token".into());
    }
    let key = config.keys.get(environment).ok_or_else(|| format!("no APNs key for {environment}"))?;
    let notify_key = B64.decode(notify_key).map_err(|e| e.to_string())?;
    let (ct, sealed) = seal(plain, &notify_key)?;
    let state = message["state"].as_str().unwrap_or_default();
    let kind = message.get("kind").and_then(Value::as_str);
    let category = match (state, kind) {
        ("blocked", Some("permission")) => "HERDR_PERMISSION",
        ("blocked", Some("question")) => "HERDR_QUESTION",
        _ => "HERDR_INFO",
    };
    let payload = json!({
        "aps": {
            "alert": { "title": "Herdr", "body": "An agent needs you" },
            "mutable-content": 1,
            "category": category,
            "sound": "default",
            "thread-id": format!("{}/{}", message["core"].as_str().unwrap_or_default(), message["terminal"].as_str().unwrap_or_default()),
        },
        "h": { "v": 1, "ct": B64.encode(ct), "box": B64.encode(sealed) },
    });
    let auth = auth_token(config, key)?;
    let host = if environment == "production" { "api.push.apple.com" } else { "api.sandbox.push.apple.com" };
    let topic = device.get("topic").and_then(Value::as_str).unwrap_or(&config.topic);
    // curl speaks HTTP/2, which APNs requires; the body goes on stdin, the token in a header.
    let mut child = Command::new("/usr/bin/curl")
        .args(["-sS", "--http2", "--max-time", "15", "-o", "/dev/null", "-w", "%{http_code}"])
        .args(["-H", &format!("authorization: bearer {auth}")])
        .args(["-H", &format!("apns-topic: {topic}"), "-H", "apns-push-type: alert", "-H", "apns-priority: 10"])
        .args(["--data-binary", "@-", &format!("https://{host}/3/device/{token}")])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    child.stdin.take().ok_or("no stdin")?.write_all(payload.to_string().as_bytes()).map_err(|e| e.to_string())?;
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    let status = String::from_utf8_lossy(&out.stdout);
    if status != "200" {
        return Err(format!("APNs answered {status}: {}", String::from_utf8_lossy(&out.stderr)));
    }
    tracing::info!("pushed {} to a phone ({environment})", message["terminal"]);
    Ok(())
}

/// Wire format v1: (ML-KEM-1024 ciphertext, nonce || AES-256-GCM ciphertext || tag).
pub fn seal(plain: &[u8], encapsulation_key: &[u8]) -> Result<(Vec<u8>, Vec<u8>), String> {
    let key = Key::<EncapsulationKey1024>::try_from(encapsulation_key).map_err(|_| "notify key is not 1568 bytes".to_owned())?;
    let ek = EncapsulationKey1024::new(&key).map_err(|_| "notify key is not a valid ML-KEM-1024 key".to_owned())?;
    let (ct, ss) = ek.encapsulate();
    let mut okm = [0u8; 32];
    Hkdf::<Sha256>::new(Some(ct.as_slice()), ss.as_slice()).expand(INFO, &mut okm).map_err(|e| e.to_string())?;
    let cipher = Aes256Gcm::new_from_slice(&okm).map_err(|e| e.to_string())?;
    let mut nonce = [0u8; 12];
    getrandom::fill(&mut nonce).map_err(|e| e.to_string())?;
    let sealed = cipher.encrypt(&Nonce::from(nonce), plain).map_err(|e| e.to_string())?;
    let mut boxed = nonce.to_vec();
    boxed.extend_from_slice(&sealed);
    Ok((ct.to_vec(), boxed))
}

/// The APNs provider token for a key, cached for 40 minutes.
fn auth_token(config: &Config, key: &KeyConfig) -> Result<String, String> {
    let mut tokens = TOKENS.lock().unwrap_or_else(|e| e.into_inner());
    let tokens = tokens.get_or_insert_with(HashMap::new);
    if let Some((token, made)) = tokens.get(&key.key_id) {
        if made.elapsed() < TOKEN_FOR {
            return Ok(token.clone());
        }
    }
    let pem = std::fs::read_to_string(crate::mods::app_dir().join(&key.p8)).map_err(|e| format!("{}: {e}", key.p8))?;
    let token = provider_token(&pem, &key.key_id, &config.team, now_ms() / 1000)?;
    tokens.insert(key.key_id.clone(), (token.clone(), Instant::now()));
    Ok(token)
}

pub fn provider_token(pem: &str, key_id: &str, team: &str, issued_at: u64) -> Result<String, String> {
    let signing = SigningKey::from_pkcs8_pem(pem).map_err(|e| format!("APNs key: {e}"))?;
    let b64 = |v: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v);
    let header = b64(json!({ "alg": "ES256", "kid": key_id }).to_string().as_bytes());
    let claims = b64(json!({ "iss": team, "iat": issued_at }).to_string().as_bytes());
    let signature: Signature = signing.sign(format!("{header}.{claims}").as_bytes());
    Ok(format!("{header}.{claims}.{}", b64(&signature.to_bytes())))
}

/// Who was at a Mac in the last 10 minutes: this one, or one this core reaches.
fn someone_present(core: &Core) -> Option<String> {
    let now = now_ms();
    if last_input_ms().is_some_and(|t| now.saturating_sub(t) < PRESENT_MS) {
        return Some("this Mac".into());
    }
    let machines = core.call("machine.list", json!({})).ok()?;
    for machine in machines.get("machines").and_then(Value::as_array).into_iter().flatten() {
        let Some(name) = machine.get("name").and_then(Value::as_str) else { continue };
        let Ok(doc) = core.call("doc.get", json!({ "name": PRESENCE_DOC, "on": name })) else { continue };
        if let Some(t) = doc.get("value").and_then(|v| v.get("last_input_ms")).and_then(Value::as_u64) {
            if now.saturating_sub(t) < PRESENT_MS {
                return Some(name.to_owned());
            }
        }
    }
    None
}

/// Reads a document, changes it, and writes it back if nobody wrote it in between.
fn set_doc(core: &Core, name: &str, on: Option<&str>, change: impl Fn(&Value) -> Value) -> Result<(), String> {
    for _ in 0..3 {
        let mut params = json!({ "name": name });
        if let Some(on) = on {
            params["on"] = json!(on);
        }
        let current = core.call("doc.get", params.clone()).map_err(|e| e.to_string())?;
        params["version"] = current.get("version").cloned().unwrap_or(json!(0));
        params["value"] = change(current.get("value").unwrap_or(&Value::Null));
        if core.call("doc.set", params).is_ok() {
            return Ok(());
        }
    }
    Err(format!("{name}: kept changing"))
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// When this Mac's keyboard or mouse was last used, ms since the epoch.
#[cfg(target_os = "macos")]
fn last_input_ms() -> Option<u64> {
    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGEventSourceSecondsSinceLastEventType(state: i32, event_type: u32) -> f64;
    }
    let idle = unsafe { CGEventSourceSecondsSinceLastEventType(0, u32::MAX) };
    Some(now_ms().saturating_sub((idle * 1000.0) as u64))
}

#[cfg(not(target_os = "macos"))]
fn last_input_ms() -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use ml_kem::{Decapsulate, DecapsulationKey, KeyExport, MlKem1024};
    use p256::ecdsa::{VerifyingKey, signature::Verifier};
    use p256::pkcs8::EncodePrivateKey;

    #[test]
    fn a_sealed_payload_opens_with_the_notify_key() {
        let seed: [u8; 64] = std::array::from_fn(|i| i as u8);
        let dk = DecapsulationKey::<MlKem1024>::from_seed(seed.into());
        let ek = dk.encapsulation_key().to_bytes();
        let (ct, sealed) = seal(b"{\"terminal\":\"t7\"}", ek.as_slice()).unwrap();
        assert_eq!(ct.len(), 1568);
        let ss = dk.decapsulate(&ct.as_slice().try_into().unwrap());
        let mut okm = [0u8; 32];
        Hkdf::<Sha256>::new(Some(&ct), ss.as_slice()).expand(INFO, &mut okm).unwrap();
        let cipher = Aes256Gcm::new_from_slice(&okm).unwrap();
        let (nonce, rest) = sealed.split_at(12);
        let plain = cipher.decrypt(&Nonce::try_from(nonce).unwrap(), rest).unwrap();
        assert_eq!(plain, b"{\"terminal\":\"t7\"}");
    }

    #[test]
    fn a_wrong_notify_key_is_refused() {
        assert!(seal(b"x", &[0u8; 10]).is_err());
    }

    #[test]
    fn the_provider_token_is_a_valid_es256_jwt() {
        let signing = SigningKey::from_slice(&[7u8; 32]).unwrap();
        let pem = signing.to_pkcs8_pem(Default::default()).unwrap();
        let token = provider_token(&pem, "KEYID12345", "TEAMID1234", 1_800_000_000).unwrap();
        let parts: Vec<&str> = token.split('.').collect();
        assert_eq!(parts.len(), 3);
        let decode = |s: &str| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(s).unwrap();
        let header: Value = serde_json::from_slice(&decode(parts[0])).unwrap();
        assert_eq!(header, json!({ "alg": "ES256", "kid": "KEYID12345" }));
        let claims: Value = serde_json::from_slice(&decode(parts[1])).unwrap();
        assert_eq!(claims, json!({ "iss": "TEAMID1234", "iat": 1_800_000_000u64 }));
        let signature = Signature::from_slice(&decode(parts[2])).unwrap();
        VerifyingKey::from(&signing).verify(format!("{}.{}", parts[0], parts[1]).as_bytes(), &signature).unwrap();
    }

}
