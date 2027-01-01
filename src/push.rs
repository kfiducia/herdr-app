//! Pushes to phones running Kelpie (kfiducia/kelpie), when nobody is at any Mac.
//!
//! Off unless `push.json` exists in the app's config folder. Then:
//! - Each Mac pushes only for agents on its own core (a local `tN` address), so an agent is
//!   pushed by exactly one Mac: the one it runs on.
//! - Each Mac writes when its keyboard or mouse was last used to the document
//!   `herdr-app-presence` on its own core. A push is skipped while anyone used any Mac this
//!   core reaches in the last 10 minutes: that Mac's desktop notification covers it.
//! - A phone with the terminal open (`herdr-mobile-presence`, presence.rs) gets no push about
//!   it; other phones still do.
//! - Phones register in the document `herdr-mobile-devices` on each core: an APNs token, its
//!   environment, and an ML-KEM-1024 notify key. The payload is sealed to that key (wire format
//!   v1, kelpie Sources/HerdrKit/Push.swift), so Apple only carries ciphertext.
//!
//! `push.json`:
//! ```json
//! {"team": "98HL9432XR", "topic": "com.kfiducia.herdr",
//!  "keys": {"sandbox": {"key_id": "…", "p8": "push/AuthKey_….p8"},
//!           "production": {"key_id": "…", "p8": "push/AuthKey_….p8"}}}
//! ```
//! `p8` paths are relative to the config folder; the APNs auth token (ES256, Apple's only
//! choice) authenticates this Mac to Apple and protects nothing in the payload.
//!
//! The push relay (kelpie `relay/`): a phone registered with it writes
//! `relay: {"url": "https://…workers.dev", "send_token": "…"}` into its device record. Pushes to
//! that phone go to `POST {url}/v1/push` with the token instead of to APNs, so a Mac with no
//! `push.json` (no APNs keys) still pushes; pushes are on when `push.json` exists or any phone
//! has a relay entry. Only the fork's own relay, `https://kelpie-push.kfiducia.workers.dev` (or
//! the older `herdr-push.kfiducia.workers.dev`), gets the token, since anyone who can write the
//! devices doc could otherwise point it elsewhere, and anyone can deploy a worker with the same
//! name on their own workers.dev subdomain. A relay on any other account or host must be listed
//! in `push.json`'s `"relay_hosts": ["…"]`; a `push.json` holding only that (no APNs keys) is
//! fine.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use aes_gcm::{Aes256Gcm, KeyInit as _, Nonce, aead::Aead};
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use hkdf::Hkdf;
use ml_kem::{Encapsulate, EncapsulationKey1024, Key};
use p256::ecdsa::{Signature, SigningKey, signature::Signer};
use p256::pkcs8::DecodePrivateKey;
use serde_json::{Value, json};
use sha2_11::{Digest as _, Sha256};

use crate::hc::Core;

mod phones;
use phones::{Choices, Fail, Gate, Health, Via};

pub const DEVICES_DOC: &str = "herdr-mobile-devices";
pub const PRESENCE_DOC: &str = "herdr-app-presence";
/// `{"core": <its core's name>, "alive_ms": …, "phones": [<hash of each phone's activity token>…]}`: this Mac's Herdr takes
/// part in the unsummed Live Activity election for those phones (`sends_activity`). Older builds
/// write no `phones` (they elect for every phone) and read only `core` and `alive_ms`, so a Mac
/// that stops electing for every phone writes `alive_ms: 0`.
pub const SENDER_DOC: &str = "herdr-app-push-sender";
/// `{"core": <its core's name>, "alive_ms": …, "phones": [<hash of each phone's activity token>…]}`: this Mac reports its own
/// counts to the relay for those phones' summed Live Activity, so linked Macs leave its terminals
/// to it for them (`summed_duty`). Rewritten at once when the phones change. Older builds don't
/// read it, so it doesn't sway their election.
pub const SUMMED_DOC: &str = "herdr-app-activity-sum";
/// `"1"`: never push this terminal to a phone.
pub const MUTE_LABEL: &str = "herdr.mute";
/// Epoch ms: parked until then (Fleet's snooze). Done and error pushes wait; blocked ones don't.
pub const SNOOZE_LABEL: &str = "fleet.snooze";
const INFO: &[u8] = b"herdr-push-v1";
/// Someone used a Mac this recently: they'll see its desktop notification instead. Below
/// it, only the Mac used last rings (`presence::rings_here`), so an alert is a sound there or a
/// push, never neither.
pub(crate) const PRESENT_MS: u64 = 10 * 60 * 1000;
/// APNs tokens live an hour at most; renew well before.
const TOKEN_FOR: Duration = Duration::from_secs(40 * 60);
/// A done push's final answer, in characters ("…" included when cut).
const ANSWER_MAX: usize = 400;
/// A push's standing ask (`ask`), in characters: the phone shows its first line as the widget's top.
const ASK_MAX: usize = 120;
/// How much of a transcript's end is read for the final answer: files grow to tens of MB.
const TRANSCRIPT_TAIL: u64 = 1024 * 1024;
/// A transcript found by folder alone (no session record) must have been written this recently.
const TRANSCRIPT_FRESH: Duration = Duration::from_secs(10 * 60);
/// A Live Activity update at most this often per phone, unless more agents need you (or nobody
/// does any more).
const ACTIVITY_GAP_MS: u64 = 120_000;
/// A Live Activity push that failed is tried again after this.
const ACTIVITY_RETRY_MS: u64 = 30_000;
/// The most machines one report names apart (`Split::others`; the relay's cap).
const OTHERS_MAX: usize = 64;
/// The phone dims an activity not updated for this long.
const ACTIVITY_STALE_S: u64 = 15 * 60;
/// Nothing to show (every count zero) this long: the activity is ended...
const ACTIVITY_END_MS: u64 = 2 * 60 * 1000;
/// ...and leaves the lock screen this long after.
const ACTIVITY_DISMISS_S: u64 = 60;
/// Unchanged non-zero counts are sent again this often, so the activity never goes stale.
const ACTIVITY_REFRESH_MS: u64 = 10 * 60 * 1000;
/// Through the relay, this Mac's unchanged non-zero counts are reported again this often: the
/// relay drops a Mac from the phone's sum after 10 minutes without a report (kelpie
/// `relay/CONTRACT.md`, "Summed Live Activity"), so this is well inside that.
const ACTIVITY_HEARTBEAT_MS: u64 = 3 * 60 * 1000;
/// A 429 to this Mac's own counts waits at most this long, whatever its `Retry-After`: a Mac that
/// waited longer than the relay's 10 minutes would silently drop out of the sum.
const ACTIVITY_SUMMED_RETRY_MAX_MS: u64 = 5 * 60 * 1000;
/// The most of each count one Mac reports (the relay caps each Mac's the same way).
const SUMMED_COUNT_MAX: u32 = 1000;
/// Each Mac sending pushes says so in `SENDER_DOC` this often...
const ALIVE_EVERY_MS: u64 = 5 * 60 * 1000;
/// ...and counts as one for this long after.
const ALIVE_FOR_MS: u64 = 8 * 60 * 1000;
/// Which Mac sends Live Activity updates straight to APNs is worked out again after this long.
const ELECTED_FOR: Duration = Duration::from_secs(60);
/// A linked machine's marker that couldn't be read isn't asked for again sooner than this.
const MARKER_RETRY_MS: u64 = 15_000;
/// How long a marker read waits, on the sender's own thread.
const MARKER_WAIT: Duration = Duration::from_millis(1_500);

/// The core in use (replaced when the window reconnects to a restarted core).
static CORE: Mutex<Option<Arc<Core>>> = Mutex::new(None);
/// Pushes already sent, by terminal, turn, status time and record: one per dialog.
static SENT: Mutex<Option<HashSet<String>>> = Mutex::new(None);
static TOKENS: Mutex<Option<HashMap<String, (String, Instant)>>> = Mutex::new(None);
/// The Live Activity sender's inbox: the counts, each time they change.
static ACTIVITY: OnceLock<Mutex<(mpsc::Sender<Tally>, Option<Tally>)>> = OnceLock::new();

/// `push.json`. The APNs fields are optional so a Mac that only pushes through a relay can still
/// list `relay_hosts` alone; it sends straight to APNs only when `team`, `topic` and at least one
/// key are set (`has_apns`).
#[derive(serde::Deserialize, Clone, Debug, PartialEq)]
struct Config {
    #[serde(default)]
    team: String,
    #[serde(default)]
    topic: String,
    #[serde(default)]
    keys: HashMap<String, KeyConfig>,
    /// Relay hosts allowed besides `RELAY_HOSTS` (exact names), e.g. a relay on another
    /// Cloudflare account.
    #[serde(default)]
    relay_hosts: Vec<String>,
}

#[derive(serde::Deserialize, Clone, Debug, PartialEq)]
struct KeyConfig {
    key_id: String,
    p8: String,
}

impl Config {
    /// Whether this `push.json` sets up APNs (not only `relay_hosts`).
    fn has_apns(&self) -> bool {
        !self.team.is_empty() && !self.topic.is_empty() && !self.keys.is_empty()
    }

    /// Why a `push.json` that starts on APNs (keys, team or topic) still can't send to it, naming
    /// the missing fields; `None` when APNs is set up or not attempted (relay only).
    fn apns_gap(&self) -> Option<String> {
        if self.has_apns() || (self.team.is_empty() && self.topic.is_empty() && self.keys.is_empty()) {
            return None;
        }
        let missing: Vec<&str> = [("team", self.team.is_empty()), ("topic", self.topic.is_empty()), ("keys", self.keys.is_empty())].into_iter().filter_map(|(f, m)| m.then_some(f)).collect();
        Some(format!("push.json has no {}, so pushes don't go straight to APNs (relay only)", missing.join(" or ")))
    }
}

/// The last `apns_gap` warned about, so it's logged once (again only if it changes).
static APNS_GAP: Mutex<Option<String>> = Mutex::new(None);

fn config_path() -> PathBuf {
    crate::mods::app_dir().join("push.json")
}

fn config() -> Option<Config> {
    let text = std::fs::read_to_string(config_path()).ok()?;
    match serde_json::from_str::<Config>(&text) {
        Ok(c) => {
            let gap = c.apns_gap();
            let mut last = APNS_GAP.lock().unwrap_or_else(|p| p.into_inner());
            if gap.is_some() && *last != gap {
                tracing::warn!("{}", gap.as_deref().unwrap_or_default());
            }
            *last = gap;
            Some(c)
        }
        Err(e) => {
            tracing::warn!("push.json: {e}");
            None
        }
    }
}

fn current_core() -> Option<Arc<Core>> {
    CORE.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

pub(crate) fn core_name(core: &Core) -> String {
    core.hello.get("core").and_then(|c| c.get("name")).and_then(Value::as_str).unwrap_or_default().to_owned()
}

/// Starts publishing this Mac's presence and the Live Activity sender, once pushes are on
/// (`pushes_on`: `push.json`, or a phone with a relay entry, which can appear later).
pub fn init(core: Arc<Core>) {
    *CORE.lock().unwrap_or_else(|e| e.into_inner()) = Some(core.clone());
    std::thread::Builder::new()
        .name("push-presence".into())
        .spawn(move || {
            let mut written = 0u64;
            loop {
                // The Phones list and each phone's status stay current (a phone registered or
                // went away), whether or not pushes are on.
                if let Some(core) = current_core() {
                    publish_phones(&core);
                }
                if !pushes_on(&core) {
                    std::thread::sleep(Duration::from_secs(30));
                    continue;
                }
                start_activity();
                // While a window runs, presence.rs writes it, with `updated_ms` from the same
                // moment; a write of its own here could leave it newer than `updated_ms`.
                if let Some(last) = last_input_ms().filter(|_| !crate::presence::writes_input()) {
                    // Write when it moved by a minute or more: enough for a 10-minute window.
                    if last >= written + 60_000 {
                        // Only this field: keep whatever else is there.
                        if let Err(e) = set_doc(&core, PRESENCE_DOC, None, |old| crate::presence::merge(old, json!({ "last_input_ms": last }))) {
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
    let Some(core) = current_core() else { return };
    let title = note.get("title").and_then(Value::as_str).unwrap_or("Herdr").to_owned();
    let body = note.get("body").and_then(Value::as_str).unwrap_or_default().to_owned();
    std::thread::Builder::new()
        .name("push-send".into())
        .spawn(move || {
            if !pushes_on(&core) {
                return;
            }
            if let Err(e) = push(&core, config().as_ref(), &terminal, &title, &body) {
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
    let Some(core) = current_core() else { return };
    let text = |k: &str| note.get(k).and_then(Value::as_str).unwrap_or_default().to_owned();
    let terminal = note.get("action").and_then(|a| a.get("args")?.get("terminal")?.as_str()).unwrap_or_default().to_owned();
    let (title, body) = (text("title"), text("body"));
    let send_all = move || -> Result<(), String> {
        if !pushes_on(&core) {
            return Ok(());
        }
        let config = config();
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
        // A phone with this terminal open shows it already; the others still get the note.
        let reading = if terminal.is_empty() { HashSet::new() } else { crate::presence::phones_reading(&core, &terminal) };
        let choices = send_choices().0;
        for (id, device) in devices.get("value").and_then(Value::as_object).into_iter().flatten() {
            if reading.contains(id) {
                tracing::info!("push note to {id}: skipped, that phone has {terminal} open");
                continue;
            }
            if let Some(why) = gated(&choices, id, device) {
                tracing::debug!("push note to {id}: skipped, {why}");
                continue;
            }
            let sent = send_note(config.as_ref(), device, &message, &plain);
            if let Err(e) = &sent {
                if e.msg == NO_ROUTE {
                    tracing::debug!("push note to {id}: {e}");
                } else {
                    tracing::warn!("push note to {id}: {e}");
                }
            }
            record_health(&core, id, sent.map_err(|e| e.kind));
        }
        publish_phones(&core);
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

/// Sends one note (`note_message`, as `plain` JSON) to one phone.
fn send_note(config: Option<&Config>, device: &Value, message: &Value, plain: &[u8]) -> Result<(), SendFail> {
    let text = |k: &str| device.get(k).and_then(Value::as_str).unwrap_or_default();
    let environment = text("environment");
    let route = route(device, config).map_err(SendFail::no_route)?;
    if let Route::Direct(config) = route {
        config.keys.get(environment).ok_or_else(|| format!("no APNs key for {environment}"))?;
    }
    let (ct, sealed) = seal(plain, &B64.decode(text("notify_key")).map_err(|e| e.to_string())?)?;
    let payload = note_payload(message, &ct, &sealed);
    let size = payload.to_string().len();
    if size > APNS_MAX {
        return Err(format!("payload is {size} bytes, over APNs' {APNS_MAX}").into());
    }
    let config = match route {
        Route::Relay { url, send_token } => return relay_post(&url, &send_token, &relay_alert_body(&payload, "")),
        Route::Direct(config) => config,
    };
    let key = config.keys.get(environment).ok_or_else(|| format!("no APNs key for {environment}"))?;
    let host = if environment == "production" { "api.push.apple.com" } else { "api.sandbox.push.apple.com" };
    let topic = device.get("topic").and_then(Value::as_str).unwrap_or(&config.topic);
    let headers = [("apns-topic", topic), ("apns-push-type", "alert"), ("apns-priority", "10")];
    apns_post(host, text("token"), &auth_token(config, key)?, &headers, &payload.to_string())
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

/// Whether a note about a terminal stays off the phone: it's muted (`muted`, as alert pushes
/// decide), or its `terminal.get` failed, so whether it's muted is unknown.
fn note_held(found: &Result<Value, String>) -> bool {
    found.as_ref().map_or(true, |t| muted(t.get("labels").unwrap_or(&Value::Null)))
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
    fn a_done_push_with_an_ask_is_no_bigger_than_one_without() {
        let seed: [u8; 64] = std::array::from_fn(|i| i as u8);
        let dk = DecapsulationKey::<MlKem1024>::from_seed(seed.into());
        let ek = dk.encapsulation_key().to_bytes();
        let size = |m: &Value| {
            let (ct, sealed) = seal(&serde_json::to_vec(m).unwrap(), ek.as_slice()).unwrap();
            note_payload(m, &ct, &sealed).to_string().len()
        };
        let done = |body: &str, ask: Option<String>| {
            let mut m = json!({ "core": "studio", "terminal": "t7", "title": "fix-auth", "body": body,
                                "state": "done", "turn": 3, "status_ms": 1_797_625_250_000u64 });
            if let Some(ask) = ask {
                m["ask"] = json!(ask);
            }
            fit_ask(&mut m);
            m
        };
        for ch in ["x", "答"] {
            let before = done(&ch.repeat(ANSWER_MAX), None);
            let after = done(&ch.repeat(ANSWER_MAX), Some(cut(&ch.repeat(500), ASK_MAX)));
            let shared = after["body"].as_str().unwrap().chars().count() + after["ask"].as_str().unwrap().chars().count();
            assert_eq!(shared, ANSWER_MAX, "they share the answer's room");
            // The `"ask":""` key is all the ask adds, sealed and base64'd.
            assert!(size(&after) <= size(&before) + 24, "{ch}: {} vs {}", size(&after), size(&before));
        }
        // A plain-text one fits APNs, with room for the category `send` adds.
        let ascii = done(&"x".repeat(ANSWER_MAX), Some("y".repeat(ASK_MAX)));
        assert!(size(&ascii) + 64 <= APNS_MAX, "{} bytes", size(&ascii));
        // Without an ask the body is left alone.
        let mut plain = json!({ "body": "x".repeat(ANSWER_MAX) });
        fit_ask(&mut plain);
        assert_eq!(plain["body"].as_str().unwrap().len(), ANSWER_MAX);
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

/// The dedup key for one dialog's alert: a terminal and turn alone don't tell two blocked
/// moments on the same turn apart (sub-agents, or blocked again after an answer).
fn push_key(terminal: &str, message: &Value) -> String {
    format!("{terminal}|{}|{}|{}", message["turn"], message.get("status_ms").unwrap_or(&Value::Null), message.get("record").unwrap_or(&Value::Null))
}

fn push(core: &Arc<Core>, config: Option<&Config>, terminal: &str, title: &str, body: &str) -> Result<(), String> {
    if let Some(who) = someone_present(core) {
        tracing::info!("push {terminal}: skipped, {who} is in use");
        return Ok(());
    }
    let t = core.call("terminal.get", json!({ "terminal": terminal })).map_err(|e| e.to_string())?;
    let mut message = message(core, &t, terminal, title, body)?;
    let state = message["state"].as_str().unwrap_or_default().to_owned();
    if let Some(why) = held_back(t.get("labels").unwrap_or(&Value::Null), held_state(&message), now_ms()) {
        tracing::info!("push {terminal}: skipped, {why}");
        return Ok(());
    }
    let key = push_key(terminal, &message);
    {
        let mut sent = SENT.lock().unwrap_or_else(|e| e.into_inner());
        if !sent.get_or_insert_with(HashSet::new).insert(key.clone()) {
            return Ok(()); // this dialog was pushed already
        }
    }
    if state == "done"
        && let Some(answer) = final_answer(&t)
    {
        message["body"] = json!(answer);
    }
    fit_ask(&mut message);
    let devices = core.call("doc.get", json!({ "name": DEVICES_DOC })).map_err(|e| e.to_string())?;
    let Some(devices) = devices.get("value").and_then(Value::as_object) else { return Ok(()) };
    let plain = serde_json::to_vec(&message).map_err(|e| e.to_string())?;
    // A phone with this terminal open shows it already; the others still get the push.
    let reading = crate::presence::phones_reading(core, terminal);
    let choices = send_choices().0;
    for (id, device) in devices {
        if reading.contains(id) {
            tracing::info!("push {terminal} to {id}: skipped, that phone has it open");
            continue;
        }
        if let Some(why) = gated(&choices, id, device) {
            tracing::info!("push {terminal} to {id}: skipped, {why}");
            continue;
        }
        let sent = send(config, device, &message, &plain);
        if let Err(e) = &sent {
            if let Some((url, send_token, body, wait_ms)) = e.retry.clone() {
                tracing::info!("push {terminal} to {id}: {e}");
                queue_retry(core.clone(), terminal.to_owned(), key.clone(), id.clone(), url, send_token, body, wait_ms);
            } else if e.msg == NO_ROUTE {
                tracing::debug!("push {terminal} to {id}: {e}");
            } else {
                tracing::warn!("push {terminal} to {id}: {e}");
            }
        }
        record_health(core, id, sent.map_err(|e| e.kind));
    }
    publish_phones(core);
    Ok(())
}

/// Why a push in `state` about a terminal with these labels isn't sent, if it isn't: a
/// terminal labelled `herdr.mute=1` is never pushed; while `fleet.snooze` (epoch ms) is in the
/// future its done and error pushes are held back, but a blocked one still goes.
fn held_back(labels: &Value, state: &str, now: u64) -> Option<&'static str> {
    if muted(labels) {
        return Some("muted");
    }
    if matches!(state, "done" | "error") && snoozed(labels, now) {
        return Some("snoozed");
    }
    None
}

/// The state the snooze rule sees: an agent standing by a herdr-ask is never hidden by a snooze,
/// as a blocked one isn't (`counts` counts it as needing you either way).
fn held_state(message: &Value) -> &str {
    if message.get("ask").is_some() { "blocked" } else { message["state"].as_str().unwrap_or_default() }
}

/// A push with an ask: the body and the ask share what the body alone had (`ANSWER_MAX`), so the
/// sealed payload is no bigger than a done push was before and stays under APNs' limit.
fn fit_ask(message: &mut Value) {
    if message.get("ask").is_none() {
        return;
    }
    if let Some(body) = message["body"].as_str() {
        message["body"] = json!(cut(body, ANSWER_MAX - ASK_MAX));
    }
}

pub(crate) fn muted(labels: &Value) -> bool {
    labels.get(MUTE_LABEL).and_then(Value::as_str) == Some("1")
}

fn snoozed(labels: &Value, now: u64) -> bool {
    labels.get(SNOOZE_LABEL).and_then(Value::as_str).and_then(|s| s.trim().parse::<u64>().ok()).is_some_and(|until| until > now)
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
    // An agent standing by a herdr-ask: its word is "done", but it needs you, as the Live
    // Activity's counts already say (`counts`). The phone's widgets keep it as needing you.
    // Only on done: a blocked push is the dialog itself, and an older ask must not ride along.
    // An ask made after the turn's done push isn't pushed (nothing pushes on a label change).
    if message["state"] == "done"
        && let Some(text) = crate::status_item::standing_ask(t)
    {
        message["ask"] = json!(cut(&text, ASK_MAX));
    }
    Ok(message)
}

// ---- The final answer, from the agent's Claude Code transcript on this Mac.
//
// A done push's body is the last assistant text of the turn, read from the end of the
// transcript. Only local agents are pushed (`on_toast`), so the file is always on this Mac.

/// The agent's final answer in a local terminal, if it runs Claude Code and said something.
fn final_answer(t: &Value) -> Option<String> {
    let home = std::env::home_dir()?;
    let file = transcript_of(&home, t)?;
    last_answer(&read_tail(&file, TRANSCRIPT_TAIL).ok()?)
}

/// The transcript of the Claude Code process in front of a terminal: its session record
/// (`~/.claude/sessions/<pid>.json`, rewritten on /clear and /resume) names it, and a record
/// that is this process's decides (its file missing means no answer, not a guess). Without
/// one, and only when the program in front is Claude Code, the terminal folder's one
/// transcript written in the last few minutes; two or more could be anyone's, so none.
fn transcript_of(home: &Path, t: &Value) -> Option<PathBuf> {
    let front = t.get("foreground");
    let pid = front.and_then(|f| f.get("pid")).and_then(Value::as_u64);
    if let Some(pid) = pid
        && let Ok(text) = std::fs::read_to_string(home.join(".claude").join("sessions").join(format!("{pid}.json")))
        && let Ok(record) = serde_json::from_str::<Value>(&text)
        && record.get("pid").and_then(Value::as_u64) == Some(pid)
    {
        return session_transcript(home, &record, pid).filter(|file| file.is_file());
    }
    if !runs_claude(front?) {
        return None;
    }
    let cwd = front.and_then(|f| f.get("cwd")).or_else(|| t.get("cwd")).and_then(Value::as_str)?;
    let folder = home.join(".claude").join("projects").join(project_dir(cwd));
    let mut fresh = std::fs::read_dir(folder)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "jsonl") && p.is_file())
        .filter(|p| p.metadata().and_then(|m| m.modified()).is_ok_and(|at| at.elapsed().unwrap_or(Duration::MAX) < TRANSCRIPT_FRESH));
    let only = fresh.next()?;
    fresh.next().is_none().then_some(only)
}

/// Whether the program in front of a terminal is Claude Code (its name or command; as Fleet's
/// `kindOf` tells).
fn runs_claude(front: &Value) -> bool {
    let named = |s: &str| {
        let base = s.rsplit(['/', '\\']).next().unwrap_or(s).to_ascii_lowercase();
        base.match_indices("claude").any(|(i, _)| i == 0 || !base.as_bytes()[i - 1].is_ascii_alphabetic())
    };
    let argv0 = front.get("argv").and_then(Value::as_array).and_then(|a| a.first()).and_then(Value::as_str);
    [front.get("name").and_then(Value::as_str), argv0].into_iter().flatten().any(named)
}

/// Where a session record's conversation is written, if the record is this process's.
fn session_transcript(home: &Path, record: &Value, pid: u64) -> Option<PathBuf> {
    if record.get("pid").and_then(Value::as_u64) != Some(pid) {
        return None;
    }
    let id = record.get("sessionId").and_then(Value::as_str).filter(|id| !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))?;
    let cwd = record.get("cwd").and_then(Value::as_str)?;
    Some(home.join(".claude").join("projects").join(project_dir(cwd)).join(format!("{id}.jsonl")))
}

/// Claude Code's folder name for a working directory: every character but ASCII letters and
/// digits becomes `-` (per UTF-16 unit, as Claude Code counts); a long one is cut at 200 and
/// gets a hash of the whole path (Fleet's `projectDir`, platform-transcripts.js).
fn project_dir(cwd: &str) -> String {
    let units: Vec<u16> = cwd.encode_utf16().collect();
    let slug: String = units.iter().map(|&u| if u < 128 && (u as u8).is_ascii_alphanumeric() { u as u8 as char } else { '-' }).collect();
    if slug.len() <= 200 {
        return slug;
    }
    let hash = units.iter().fold(0i32, |n, &c| n.wrapping_shl(5).wrapping_sub(n).wrapping_add(c as i32));
    format!("{}-{}", &slug[..200], base36((hash as i64).unsigned_abs()))
}

fn base36(mut n: u64) -> String {
    let mut digits = Vec::new();
    loop {
        digits.push(char::from_digit((n % 36) as u32, 36).unwrap_or('0'));
        n /= 36;
        if n == 0 {
            break;
        }
    }
    digits.iter().rev().collect()
}

/// The whole lines among the last `most` bytes of a file: a line cut at the start, or one
/// still being written at the end, is left out.
fn read_tail(path: &Path, most: u64) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    let from = len.saturating_sub(most);
    file.seek(SeekFrom::Start(from))?;
    let mut bytes = Vec::new();
    file.take(most).read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let text = if from == 0 { text.as_str() } else { text.split_once('\n').map_or("", |(_, rest)| rest) };
    Ok(text.rfind('\n').map_or("", |end| &text[..=end]).to_owned())
}

/// The last assistant text of the latest turn in transcript lines (JSONL), whitespace
/// collapsed and cut to `ANSWER_MAX` characters. One reply can span several lines (one per
/// content block, same message id); a person's prompt ends the search. When the last line
/// doesn't parse (written as it was read), there's no answer rather than an older one.
fn last_answer(lines: &str) -> Option<String> {
    let mut reply: Option<String> = None;
    let mut parts: Vec<String> = Vec::new();
    let mut first = true;
    for line in lines.lines().rev().filter(|l| !l.trim().is_empty()) {
        let parsed = serde_json::from_str::<Value>(line);
        if std::mem::take(&mut first) && parsed.is_err() {
            return None;
        }
        let Ok(entry) = parsed else { continue };
        if entry.get("isSidechain").and_then(Value::as_bool) == Some(true) || entry.get("isMeta").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let content = entry.get("message").and_then(|m| m.get("content"));
        match entry.get("type").and_then(Value::as_str) {
            Some("assistant") => {
                let id = entry.get("message").and_then(|m| m.get("id")).and_then(Value::as_str).unwrap_or_default();
                if reply.as_deref().is_some_and(|r| r != id) {
                    break; // an earlier reply: the last one is whole
                }
                let texts: Vec<String> = content
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                    .filter_map(|b| b.get("text").and_then(Value::as_str))
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_owned)
                    .collect();
                if !texts.is_empty() {
                    reply.get_or_insert_with(|| id.to_owned());
                    parts.splice(0..0, texts);
                }
            }
            Some("user") => {
                let tool_result = content
                    .and_then(Value::as_array)
                    .is_some_and(|blocks| blocks.iter().any(|b| b.get("type").and_then(Value::as_str) == Some("tool_result")));
                if !tool_result {
                    break; // the prompt that started this turn
                }
            }
            _ => {}
        }
    }
    let collapsed = parts.join(" ").split_whitespace().collect::<Vec<_>>().join(" ");
    (!collapsed.is_empty()).then(|| cut(&collapsed, ANSWER_MAX))
}

/// At most `most` characters, ending in "…" when cut.
fn cut(text: &str, most: usize) -> String {
    if text.chars().count() <= most {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(most - 1).collect::<String>().trim_end().to_owned();
    out.push('…');
    out
}

// ---- Live Activity: counts of agents, pushed to each phone's running activity.
//
// The counts of agents that need you, work and are done go to each phone's running activity
// (its `activity_token`) as `liveactivity` pushes, whether or not anyone is at a Mac. Apple sees
// these counts in the clear, so they never carry a title.
//
// Through the relay (a phone with a relay entry), every Mac sends only its own core's counts,
// tagged `"scope": "mac"`, with its own send token; the relay keeps each Mac's latest, adds
// them up and sends the phone one activity with the total, and ends it when the total stays
// zero (kelpie `relay/CONTRACT.md`, "Summed Live Activity"). So Macs that don't link to each
// other still add up on the phone. Each Mac reports on change and every
// `ACTIVITY_HEARTBEAT_MS` while it has anything counted; one that stops drops out of the sum.
// Each such Mac says so in `SUMMED_DOC`, naming the phones it reports for. For each phone, a
// linked machine that doesn't report for it (a core with no Herdr app, like a Linux box, or a
// Mac whose app is off, doesn't push, or has that phone switched off) is reported by the Mac
// whose core name sorts first among the Macs reporting for that phone, so its agents count once
// (`summed_duty`). Only a marker read that succeeded can say a Mac doesn't report: after a
// failed one the last good reading holds for `ALIVE_FOR_MS`, then the Mac is taken to report for
// itself. However the phone is reached, a machine this core isn't connected to is never counted
// (`reachable`).
//
// Straight to APNs (no relay entry), or through a relay that won't sum (it answers 400 to
// `scope`: a relay from before summing, or this Mac still holds the phone's original token),
// one Mac sends what its core sees, unsummed: per phone, the one whose core name sorts first
// among the Macs in that phone's election (each names its phones every few minutes, and at once
// when they change, in `SENDER_DOC` on its own core). Older herdr-app builds use that election
// for every phone, and the relay passes their totals on unsummed; a Mac that only sends summed
// counts writes no live `SENDER_DOC`, so they don't step aside for it. While the phone is summed,
// a relay that knows it refuses unsummed totals (409 `summed_elsewhere`): this Mac then leaves
// that phone's unsummed updates alone for `ACTIVITY_SETUP_RETRY_MS`.

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub needs_you: u32,
    pub working: u32,
    pub done: u32,
}

/// What the Live Activity sender counts: this core's own agents (to the relay, which sums every
/// Mac's), every agent this core sees, remote ones too (unsummed, from the elected Mac), and the
/// remote ones by machine (for linked machines that don't report their own, `report_counts`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Tally {
    own: Counts,
    seen: Counts,
    machines: Vec<(String, Counts)>,
}

fn plus(a: Counts, b: Counts) -> Counts {
    Counts { needs_you: a.needs_you.saturating_add(b.needs_you), working: a.working.saturating_add(b.working), done: a.done.saturating_add(b.done) }
}

/// For one phone: which linked machines report their own counts to the relay, and whether this
/// Mac reports the others'.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Duty {
    /// Machine names (as in terminal addresses) with a live `SUMMED_DOC` naming the phone, or
    /// whose `SUMMED_DOC` can't be read.
    reporting: HashSet<String>,
    /// This Mac's core name sorts first among them: it reports every other linked machine's agents.
    others: bool,
}

/// How the markers name a phone: a hash of its activity token, which every core that knows the
/// phone holds alike (its device id can differ from core to core).
fn phone_key(activity_token: &str) -> String {
    phones::key_hash(activity_token)
}

/// Whether a marker (`SENDER_DOC`, `SUMMED_DOC`) covers `phone`: one that lists its phones
/// covers those; one without the list (an older build) covers every phone.
fn marker_covers(doc: &Value, phone: &str) -> bool {
    match doc.get("phones").and_then(Value::as_array) {
        Some(list) => list.iter().any(|p| p.as_str() == Some(phone)),
        None => true,
    }
}

/// A marker written in the last `ALIVE_FOR_MS` that covers `phone`: the core's name it gives.
fn live_marker<'a>(doc: &'a Value, phone: &str, now: u64) -> Option<&'a str> {
    let live = doc.get("alive_ms").and_then(Value::as_u64).is_some_and(|at| now.saturating_sub(at) < ALIVE_FOR_MS);
    doc.get("core").and_then(Value::as_str).filter(|c| live && !c.is_empty() && marker_covers(doc, phone))
}

/// A linked machine's `SUMMED_DOC` as last read successfully (null: it has none), and when;
/// `None` when it can't be read and no good read is recent enough.
type Reading = Option<(Value, u64)>;

/// `markers`: each connected machine's name and `Reading`. A machine with none is taken to report
/// for itself. A marker is judged as of when it was read. A marker older than `ALIVE_FOR_MS`, or one that doesn't name `phone` (that Mac doesn't report
/// for it: switched off there, no record, or summing refused), is a Mac whose agents are reported
/// for it. Groups of Macs that don't link to each other each report a machine linked to both, so
/// such a machine counts twice; it's the price of not electing across groups.
fn summed_duty(own: &str, phone: &str, markers: &[(String, Reading)]) -> Duty {
    let mut duty = Duty { reporting: HashSet::new(), others: true };
    for (machine, reading) in markers {
        let Some((doc, read_at)) = reading else {
            duty.reporting.insert(machine.clone());
            continue;
        };
        let Some(core) = live_marker(doc, phone, *read_at).filter(|c| *c != own) else { continue };
        duty.reporting.insert(machine.clone());
        if core < own {
            duty.others = false;
        }
    }
    duty
}

/// How the relay names a machine in a report: a hash of its core's id, so two Macs that report
/// the same machine count it once, and its own report supersedes theirs.
fn owner_id(core_id: &str) -> String {
    let digest = Sha256::new().chain_update(b"kelpie.owner.v1").chain_update(core_id.as_bytes()).finalize();
    digest.iter().take(16).map(|b| format!("{b:02x}")).collect()
}

/// `report_counts`, taken apart by whose agents they are.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Split {
    /// This Mac's owner id.
    owner: String,
    /// This Mac's agents, and those of linked machines it can't name.
    own: Counts,
    /// The other machines this Mac reports, by owner id.
    others: Vec<(String, Counts)>,
}

/// The `Split` of what this Mac reports (`report_counts`), by the core ids of this core (`me`)
/// and of each linked machine (`ids`, by name). `None` without this core's id: the report then
/// goes as one sum, as before.
fn split_counts(tally: &Tally, duty: &Duty, me: Option<&str>, ids: &HashMap<String, String>) -> Option<Split> {
    let me = me.filter(|id| !id.is_empty())?;
    let mut split = Split { owner: owner_id(me), own: tally.own, others: Vec::new() };
    if !duty.others {
        return Some(split);
    }
    let mut named = HashSet::from([me]);
    for (machine, counts) in tally.machines.iter().filter(|(m, _)| !duty.reporting.contains(m)) {
        match ids.get(machine) {
            // This core, or one already named, seen under another name: counted already.
            Some(id) if named.contains(id.as_str()) => {}
            Some(id) if split.others.len() < OTHERS_MAX => {
                named.insert(id);
                split.others.push((owner_id(id), *counts));
            }
            _ => split.own = plus(split.own, *counts),
        }
    }
    Some(split)
}

/// Each machine's core id in `machine.list`'s answer, by name.
fn machine_ids(list: &Value) -> HashMap<String, String> {
    let text = |m: &Value, k: &str| m.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
    list.get("machines").and_then(Value::as_array).into_iter().flatten().filter_map(|m| Some((text(m, "name")?, text(m, "id")?))).collect()
}

/// The machines `machine.list` (its answer) shows as connected.
fn connected_machines(list: &Value) -> BTreeSet<String> {
    list.get("machines")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|m| m.get("state").and_then(Value::as_str) == Some("connected"))
        .filter_map(|m| m.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()).map(str::to_owned))
        .collect()
}

/// `tally` without the agents of machines that aren't connected: what was last seen of them is
/// nobody's news.
fn reachable(tally: &Tally, connected: &BTreeSet<String>) -> Tally {
    let machines: Vec<(String, Counts)> = tally.machines.iter().filter(|(m, _)| connected.contains(m)).cloned().collect();
    let seen = machines.iter().fold(tally.own, |sum, (_, c)| plus(sum, *c));
    Tally { own: tally.own, seen, machines }
}

/// What's known of one machine's `SUMMED_DOC`.
#[derive(Default)]
struct Marked {
    good: Option<(Value, u64)>,
    tried_at: u64,
    failed: bool,
}

/// The linked machines' `SUMMED_DOC`s, each read again after `ELECTED_FOR`, or after
/// `MARKER_RETRY_MS` when its read failed.
#[derive(Default)]
struct Markers {
    machines: HashMap<String, Marked>,
    /// Machines whose failed read was logged.
    warned: HashSet<String>,
}

impl Markers {
    /// The `Reading` of each connected machine but `own`, reading with `get` those that are due.
    /// A failed one holds its last good reading for `ALIVE_FOR_MS`.
    fn read(&mut self, own: &str, connected: &BTreeSet<String>, now: u64, mut get: impl FnMut(&str) -> Result<Value, String>) -> Vec<(String, Reading)> {
        connected
            .iter()
            .filter(|name| *name != own)
            .map(|name| {
                let marked = self.machines.entry(name.clone()).or_default();
                let wait = if marked.failed { MARKER_RETRY_MS } else { ELECTED_FOR.as_millis() as u64 };
                if marked.tried_at == 0 || now.saturating_sub(marked.tried_at) >= wait {
                    marked.tried_at = now;
                    match get(name) {
                        Ok(doc) => {
                            marked.good = Some((doc, now));
                            marked.failed = false;
                        }
                        Err(e) => {
                            marked.failed = true;
                            if self.warned.insert(name.clone()) {
                                tracing::warn!("push: can't read {name}'s Live Activity marker ({e}); going by its last one for a while, then taking it to report for itself");
                            }
                        }
                    }
                }
                let reading = marked.good.clone().filter(|(_, at)| !marked.failed || now.saturating_sub(*at) < ALIVE_FOR_MS);
                (name.clone(), reading)
            })
            .collect()
    }
}

/// What this Mac reports to the relay: its own agents, plus those of linked machines that don't
/// report their own when it's this Mac's duty.
fn report_counts(tally: &Tally, duty: &Duty) -> Counts {
    if !duty.others {
        return tally.own;
    }
    tally.machines.iter().filter(|(m, _)| !duty.reporting.contains(m)).fold(tally.own, |sum, (_, c)| plus(sum, *c))
}

/// The terminals changed (the window's event feed, `EventLines::live_for`): count them and
/// wake the Live Activity sender when the counts moved.
pub fn on_terminals(core: &Arc<Core>, list: &Value) {
    let Some(activity) = ACTIVITY.get() else { return };
    {
        let mut current = CORE.lock().unwrap_or_else(|e| e.into_inner());
        if !current.as_ref().is_some_and(|c| Arc::ptr_eq(c, core)) {
            *current = Some(core.clone());
        }
    }
    let now = Tally { own: own_counts(list), seen: counts(list), machines: machine_counts(list) };
    let mut activity = activity.lock().unwrap_or_else(|e| e.into_inner());
    if activity.1.as_ref() != Some(&now) {
        activity.1 = Some(now.clone());
        let _ = activity.0.send(now);
    }
}

/// Across live terminals: blocked ones (the root or a sub-agent) and ones asking with `herdr-ask`
/// (`status_item::asking`, as the Mac's menu bar and Fleet show them) need you unless muted,
/// whether or not snoozed (a blocked agent is never hidden); the rest count by their status,
/// and a finished one counts as done only until someone looks at it (`finished_unseen`).
fn counts(list: &Value) -> Counts {
    count_where(list, |_| true)
}

/// `counts`, of this core's own terminals only (a local `tN` address, not `machine/tN`): what
/// this Mac reports to the relay, which adds every Mac's up. A terminal without an address is
/// counted as local.
fn own_counts(list: &Value) -> Counts {
    count_where(list, |t| !t.get("address").and_then(Value::as_str).unwrap_or_default().contains('/'))
}

/// `counts` of each other machine's terminals (`machine/tN`), by machine name, sorted.
fn machine_counts(list: &Value) -> Vec<(String, Counts)> {
    let address = |t: &Value| t.get("address").and_then(Value::as_str).unwrap_or_default().to_owned();
    let mut names: Vec<String> = list
        .get("terminals")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|t| address(t).split_once('/').map(|(m, _)| m.to_owned()))
        .collect();
    names.sort();
    names.dedup();
    names
        .into_iter()
        .map(|m| {
            let prefix = format!("{m}/");
            let c = count_where(list, |t| address(t).starts_with(&prefix));
            (m, c)
        })
        .collect()
}

fn count_where(list: &Value, keep: impl Fn(&Value) -> bool) -> Counts {
    let mut counts = Counts::default();
    for t in list.get("terminals").and_then(Value::as_array).into_iter().flatten() {
        if t.get("state").and_then(Value::as_str) != Some("live") || !keep(t) {
            continue;
        }
        let word = crate::hc::status_word(t.get("status").unwrap_or(&Value::Null)).as_str();
        let records = t.get("records").and_then(Value::as_object);
        let blocked = word == Some("blocked") || records.is_some_and(|r| r.values().any(|r| crate::hc::status_word(r).as_str() == Some("blocked")));
        let muted = muted(t.get("labels").unwrap_or(&Value::Null));
        if (blocked || crate::status_item::asking(t)) && !muted {
            counts.needs_you += 1;
        } else if word == Some("working") {
            counts.working += 1;
        } else if finished_unseen(t, word) {
            counts.done += 1;
        }
    }
    counts
}

/// The window's "done" (`Model::status`): an agent that stopped (not working, blocked or in
/// error) on a turn nobody has looked at yet. Once a client shares `herdr.seen` for it, the
/// turn decides, whatever the core's word (an idle agent with an unseen turn is done, a
/// "done" one that was looked at is idle). Without the label, the core's "done" stands.
pub(crate) fn finished_unseen(t: &Value, word: Option<&str>) -> bool {
    let Some(word) = word.filter(|w| !matches!(*w, "working" | "blocked" | "error")) else { return false };
    let seen = t.pointer("/labels/herdr.seen").and_then(Value::as_str).and_then(|s| s.parse::<u64>().ok());
    match seen {
        Some(seen) => t.get("turn").and_then(Value::as_u64).unwrap_or(0) > seen,
        None => word == "done",
    }
}

/// The last update sent to one activity.
#[derive(Clone, Debug, PartialEq)]
struct Sent {
    counts: Counts,
    /// How they were taken apart, when reported so.
    split: Option<Split>,
    at_ms: u64,
    /// The activity was ended: nothing more goes to this token.
    ended: bool,
}

#[derive(Debug, PartialEq)]
enum Next {
    Nothing,
    Send { priority: u8 },
    /// Changed, but sent too lately (or not yet idle long enough to end): look again then (ms).
    At(u64),
    /// Every count has been zero for `ACTIVITY_END_MS`: end the activity.
    End,
}

/// Whether an activity gets `counts` now: on change only, at most every 2 minutes, except at once
/// when more agents need you, or when none do any more (so the lock screen doesn't keep calling
/// for someone nobody waits on). Only news goes at priority 10 (more agents need you, none do
/// any more, or more are done and not looked at), so a locked phone shows it now; every other change (working coming
/// and going, fewer waiting) goes at priority 5, when iOS gets round to it. Apple budgets
/// priority-10 Live Activity pushes and throttles silently, the reply still 200: spending it on
/// working churn left a needs-you update unshown (2026-12-14). Once the counts have all been zero since
/// `zero_since` for 2 minutes, it's ended, and an ended activity's token gets nothing more (a
/// new activity comes with a new token). Only a push can end it while the phone is in the
/// background. Unchanged non-zero counts go again every 10 minutes (priority 5), with a fresh
/// stale-date, so the phone doesn't show them as stale.
fn next(last: Option<&Sent>, counts: Counts, now: u64, zero_since: Option<u64>) -> Next {
    next_every(last, counts, now, zero_since, ACTIVITY_REFRESH_MS)
}

/// This Mac's own counts for the relay: as `next`, but never an end (the relay ends the activity
/// when the phone's total stays zero) and unchanged non-zero counts go again every
/// `ACTIVITY_HEARTBEAT_MS`, so the relay keeps this Mac in the sum. Zeros aren't repeated:
/// dropping out of the sum changes nothing.
fn next_summed(last: Option<&Sent>, counts: Counts, now: u64) -> Next {
    next_every(last, counts, now, None, ACTIVITY_HEARTBEAT_MS)
}

fn next_every(last: Option<&Sent>, counts: Counts, now: u64, zero_since: Option<u64>, refresh_ms: u64) -> Next {
    if last.is_some_and(|s| s.ended) {
        return Next::Nothing;
    }
    let end_at = zero_since.filter(|_| counts == Counts::default()).map(|z| z + ACTIVITY_END_MS);
    if end_at.is_some_and(|at| now >= at) {
        return Next::End;
    }
    let before = last.map_or(0, |s| s.counts.needs_you);
    let urgent = counts.needs_you > before || (before > 0 && counts.needs_you == 0);
    let news = urgent || counts.done > last.map_or(0, |s| s.counts.done);
    let priority = if news { 10 } else { 5 };
    let update = if let Some(s) = last.filter(|s| s.counts == counts) {
        match counts == Counts::default() {
            true => Next::Nothing,
            false if now >= s.at_ms + refresh_ms => Next::Send { priority: 5 },
            false => Next::At(s.at_ms + refresh_ms),
        }
    } else if urgent {
        Next::Send { priority: 10 }
    } else {
        match last {
            Some(s) if now < s.at_ms + ACTIVITY_GAP_MS => Next::At(s.at_ms + ACTIVITY_GAP_MS),
            _ => Next::Send { priority },
        }
    };
    match (update, end_at) {
        (Next::Nothing, Some(end)) => Next::At(end),
        (Next::At(at), Some(end)) => Next::At(at.min(end)),
        (update, _) => update,
    }
}

/// `plain` (`next_summed`, by the total), with the split counted as part of what changed: more
/// needing you on this Mac or on any machine it names goes at once, whatever the total does, and
/// any other change in the split waits the gap.
fn next_split(plain: Next, last: Option<&Sent>, split: Option<&Split>, now: u64) -> Next {
    let Some((sent, before, split)) = last.and_then(|s| Some((s, s.split.as_ref()?, split?))) else { return plain };
    let needed = |owner: &str| before.others.iter().find(|(o, _)| o == owner).map_or(0, |(_, c)| c.needs_you);
    if split.own.needs_you > before.own.needs_you || split.others.iter().any(|(o, c)| c.needs_you > needed(o)) {
        return Next::Send { priority: 10 };
    }
    match plain {
        Next::Send { .. } => plain,
        _ if split == before => plain,
        _ if now < sent.at_ms + ACTIVITY_GAP_MS => Next::At(sent.at_ms + ACTIVITY_GAP_MS),
        _ => Next::Send { priority: 5 },
    }
}

/// The headers and body of a Live Activity update (ActivityKit push-to-update), or of its end.
/// The title of the agent waiting (`top`) stays on the phone: Apple sees this in the clear.
fn activity_request(topic: &str, counts: Counts, now_ms: u64, priority: u8, end: bool) -> (Vec<(&'static str, String)>, Value) {
    let headers = vec![
        ("apns-topic", format!("{topic}.push-type.liveactivity")),
        ("apns-push-type", "liveactivity".to_owned()),
        ("apns-priority", priority.to_string()),
        // Apple keeps it for a phone that's off this long, then drops it (an update that old is stale).
        ("apns-expiration", (now_ms / 1000 + ACTIVITY_STALE_S).to_string()),
    ];
    let now = now_ms / 1000;
    let mut body = json!({
        "aps": {
            "timestamp": now,
            "event": if end { "end" } else { "update" },
            "content-state": {
                "needsYou": counts.needs_you,
                "working": counts.working,
                "done": counts.done,
                "top": null,
                "updatedMs": now_ms,
            },
            "stale-date": now + ACTIVITY_STALE_S,
        }
    });
    if end {
        let aps = &mut body["aps"];
        aps.as_object_mut().map(|a| a.remove("stale-date"));
        aps["dismissal-date"] = json!(now + ACTIVITY_DISMISS_S);
    }
    (headers, body)
}

/// Whether this Mac sends `phone` unsummed Live Activity updates (straight to APNs, or through a
/// relay that won't sum; otherwise every Mac sends its own): its core's name sorts first among
/// the Macs in that phone's election that this core reaches (their `SENDER_DOC`s, written in the
/// last `ALIVE_FOR_MS` and naming the phone, or an older build's, which names none and elects
/// for every phone). Each phone registers on every core, so any of them could; one is enough.
/// A phone known by different device ids on different Macs gets one sender per id.
fn sends_activity(own: &str, phone: &str, presences: &[Value], now: u64) -> bool {
    presences.iter().filter_map(|p| live_marker(p, phone, now)).filter(|name| *name != own).all(|name| own < name)
}

/// Every reachable machine's `SENDER_DOC`, for `sends_activity`.
fn sender_markers(core: &Core) -> Vec<Value> {
    core.call("machine.list", json!({}))
        .ok()
        .and_then(|m| m.get("machines").and_then(Value::as_array).cloned())
        .into_iter()
        .flatten()
        .filter_map(|m| {
            let name = m.get("name").and_then(Value::as_str)?;
            core.call("doc.get", json!({ "name": SENDER_DOC, "on": name })).ok()?.get("value").cloned()
        })
        .collect()
}

/// One of this Mac's markers (`SENDER_DOC` or `SUMMED_DOC`): the phones it last said it covers.
#[derive(Debug, Default)]
struct Marker {
    said: BTreeSet<String>,
    ok_at: u64,
    tried_at: u64,
}

impl Marker {
    /// Whether it's written now for `phones`: when they changed (so a Mac that stops for a phone
    /// says so at once, not `ALIVE_FOR_MS` later), and every `ALIVE_EVERY_MS` while it covers any.
    /// A failed write is tried again in a minute, not on every wake.
    fn due(&self, phones: &BTreeSet<String>, now: u64) -> bool {
        if self.tried_at > self.ok_at && now.saturating_sub(self.tried_at) < 60_000 {
            return false;
        }
        *phones != self.said || (!phones.is_empty() && now.saturating_sub(self.ok_at) >= ALIVE_EVERY_MS)
    }

    /// The document for `phones`. Covering none, it isn't alive (`alive_ms: 0`), so older builds,
    /// which read only `alive_ms`, don't count it either.
    fn value(core: &str, phones: &BTreeSet<String>, now: u64) -> Value {
        json!({ "core": core, "alive_ms": if phones.is_empty() { 0 } else { now }, "phones": phones })
    }

    fn wrote(&mut self, phones: &BTreeSet<String>, ok: bool, now: u64) {
        self.tried_at = now;
        if ok {
            self.ok_at = now;
            self.said = phones.clone();
        }
    }
}

/// What APNs's answer to a Live Activity push means for its token.
#[derive(Debug, PartialEq)]
enum Outcome {
    Delivered,
    /// 410 (the activity ended), 400 BadDeviceToken, or 400 DeviceTokenNotForTopic when the
    /// topic was the phone's own (a token from another app): not again until the phone gives a
    /// new token (or this Mac restarts; the list is kept in memory).
    Dead,
    /// No answer, a timeout or a server error: try again after `ms`.
    /// 400 BadTopic / TopicDisallowed: this Mac's APNs setup is wrong, not the token, so it isn't
    /// retired, but it's tried only every `ACTIVITY_SETUP_RETRY_MS` until the setup is fixed.
    Retry { ms: u64 },
    /// The relay has no activity token for the phone yet (409 `no_activity`): as if the device
    /// record had none, looked at again after `RELAY_NO_ACTIVITY_RETRY_MS`.
    NoActivity,
    /// The relay won't add this Mac's own counts up (a 400 to `scope`): a relay from before
    /// summing, or this Mac's send token is the phone's original one. The phone gets unsummed
    /// totals from the election for `ACTIVITY_SETUP_RETRY_MS`, then summing is tried again.
    Unsummed,
    /// The relay refused unsummed totals because the phone is already summed from other Macs'
    /// own counts (409 `summed_elsewhere`; a Mac still on the phone's original token): not a dead
    /// token or a failure. This Mac sends that phone no unsummed updates for
    /// `ACTIVITY_SETUP_RETRY_MS`.
    SummedElsewhere,
}

/// How long a Live Activity push waits after APNs said this Mac's own setup (its topic) is wrong.
const ACTIVITY_SETUP_RETRY_MS: u64 = 10 * 60 * 1000;

/// `answer`: APNs's HTTP status and response body, or why curl got none.
/// `phone_topic`: the topic came from the phone's own record, not this Mac's `push.json`; only
/// then does DeviceTokenNotForTopic say the token is wrong rather than this Mac's topic.
fn outcome(answer: &Result<(u16, String), String>, phone_topic: bool) -> Outcome {
    let reason = |body: &str| serde_json::from_str::<Value>(body).ok().and_then(|b| b.get("reason").and_then(Value::as_str).map(str::to_owned));
    match answer {
        Ok((200, _)) => Outcome::Delivered,
        Ok((410, _)) => Outcome::Dead,
        Ok((400, body)) => match reason(body).as_deref() {
            Some("BadDeviceToken") => Outcome::Dead,
            Some("DeviceTokenNotForTopic") if phone_topic => Outcome::Dead,
            Some("BadTopic" | "TopicDisallowed" | "DeviceTokenNotForTopic") => Outcome::Retry { ms: ACTIVITY_SETUP_RETRY_MS },
            _ => Outcome::Retry { ms: ACTIVITY_RETRY_MS },
        },
        _ => Outcome::Retry { ms: ACTIVITY_RETRY_MS },
    }
}

/// `next` (or `next_summed`, through the relay), but a token whose last push failed waits until
/// `retry_at` first.
fn next_try(last: Option<&Sent>, retry_at: Option<u64>, counts: Counts, split: Option<&Split>, now: u64, zero_since: Option<u64>, summed: bool) -> Next {
    match retry_at {
        Some(at) if now < at => Next::At(at),
        _ if summed => next_split(next_summed(last, counts, now), last, split, now),
        _ => next(last, counts, now, zero_since),
    }
}

/// Starts the Live Activity sender (from `init`, once pushes are configured).
fn start_activity() {
    let (tx, rx) = mpsc::channel();
    if ACTIVITY.set(Mutex::new((tx, None))).is_ok() {
        std::thread::Builder::new().name("push-activity".into()).spawn(move || activity_loop(rx)).ok();
    }
}

fn activity_loop(rx: mpsc::Receiver<Tally>) {
    // What this Mac last said in `SENDER_DOC` (the phones whose election it takes part in) and in
    // `SUMMED_DOC` (the phones it reports its own counts to the relay for); and those phones last round.
    let (mut sender_mark, mut summed_mark) = (Marker::default(), Marker::default());
    let (mut electing, mut summing) = (BTreeSet::<String>::new(), BTreeSet::<String>::new());
    let mut latest: Option<Tally> = None;
    // Since when every count this core can reach has been zero (an activity sent unsummed ends then;
    // through the relay's sum, the relay ends it).
    let mut zero_since: Option<u64> = None;
    let mut sent: HashMap<String, Sent> = HashMap::new();
    // Tokens whose last push failed (when), and tokens APNs refused for good.
    let mut failed: HashMap<String, u64> = HashMap::new();
    let mut dead: HashSet<String> = HashSet::new();
    // Phones whose relay won't add this Mac's counts up (it answered 400 to `scope`), and until
    // when they get unsummed totals from the election instead.
    let mut unsummed: HashMap<String, u64> = HashMap::new();
    // Phones whose relay doesn't know owner ids (from before them), and until when their reports
    // go as one sum.
    let mut ownerless: HashMap<String, u64> = HashMap::new();
    // Phones whose relay refused this Mac's unsummed totals because other Macs sum for them
    // (409 `summed_elsewhere`), until when they're left alone; and those already logged.
    let mut held: HashMap<String, u64> = HashMap::new();
    let mut held_told: HashSet<String> = HashSet::new();
    // The linked Macs' `SENDER_DOC`s (for each phone's election) and `SUMMED_DOC`s (for
    // `summed_duty`), read again every `ELECTED_FOR`; and whether this Mac won each phone's
    // election last time (to log a change).
    let mut sender_docs: Option<(Vec<Value>, Instant)> = None;
    let mut summed_docs = Markers::default();
    let mut elected: HashMap<String, bool> = HashMap::new();
    // Each phone's record as last seen with an activity token: a removed phone's record is
    // deleted at once, and what was sent with it is still taken back (`vanished`).
    let mut records: HashMap<String, Value> = HashMap::new();
    let mut due: Option<u64> = None;
    loop {
        // Woken by a change, by an update held back for the gap, or each minute (a phone
        // that started an activity since gets the counts, and the markers below stay fresh).
        let wait = due.map_or(60_000, |at| at.saturating_sub(now_ms()).clamp(250, 60_000));
        match rx.recv_timeout(Duration::from_millis(wait)) {
            Ok(c) => latest = Some(rx.try_iter().last().unwrap_or(c)),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        due = None;
        // Say what this Mac did last round, for the other Macs: in `SENDER_DOC`, the phones whose
        // election it takes part in (none: not alive, so older builds, which elect for every
        // phone, don't step aside for a Mac that sends them nothing unsummed); in `SUMMED_DOC`,
        // the phones it reports its own counts for (so linked Macs leave its terminals to it for
        // those). Each is rewritten at once when its phones change.
        {
            let now = now_ms();
            let core = current_core();
            for (doc, mark, phones) in [(SENDER_DOC, &mut sender_mark, &electing), (SUMMED_DOC, &mut summed_mark, &summing)] {
                if !mark.due(phones, now) {
                    continue;
                }
                let ok = core
                    .as_ref()
                    .filter(|core| phones.is_empty() || pushes_on(core))
                    .is_some_and(|core| set_doc(core, doc, None, |_| Marker::value(&core_name(core), phones, now)).is_ok());
                mark.wrote(phones, ok, now);
            }
        }
        let (Some(tally), Some(core)) = (latest.as_ref(), current_core()) else { continue };
        let config = config();
        let Ok(devices) = core.call("doc.get", json!({ "name": DEVICES_DOC })) else { continue };
        let Some(devices) = devices.get("value").and_then(Value::as_object) else { continue };
        let own = core_name(&core);
        let listed = if tally.machines.is_empty() { Value::Null } else { core.call("machine.list", json!({})).unwrap_or_default() };
        let connected = connected_machines(&listed);
        let ids = machine_ids(&listed);
        let me = core.hello.get("core").and_then(|c| c.get("id")).and_then(Value::as_str);
        let tally = reachable(tally, &connected);
        zero_since = (tally.seen == Counts::default()).then(|| zero_since.unwrap_or_else(now_ms));
        let mut running = HashSet::new();
        electing.clear();
        summing.clear();
        unsummed.retain(|_, until| *until > now_ms());
        ownerless.retain(|_, until| *until > now_ms());
        held.retain(|_, until| *until > now_ms());
        let choices = send_choices().0;
        // A phone removed since last round: its record is gone already, so what was sent with it
        // is taken back from the record as last seen.
        for (id, device, why) in vanished(&records, devices, &choices) {
            if let Ok(route) = route(device, config.as_ref()) {
                take_back_sent(id, device, &route, why, &mut sent, &mut failed, &mut dead);
            }
        }
        records.clear();
        for (id, device) in devices {
            let token = device.get("activity_token").and_then(Value::as_str).unwrap_or_default();
            if token.is_empty() || !token.chars().all(|c| c.is_ascii_hexdigit()) {
                continue;
            }
            records.insert(id.clone(), device.clone());
            let Ok(route) = route(device, config.as_ref()) else { continue };
            let base = activity_key(token, &route);
            // What the Macs' markers name the phone by: the same on every core, whatever device id
            // each knows it by.
            let phone = phone_key(token);
            // Alerts off or removed on this Mac: no Live Activity updates from it either. What it
            // sent last is taken back once (zero counts as this Mac's share of the relay's sum, or an
            // end), then forgotten. It takes no part in the election (other phones' sends do).
            if let Some(why) = gated(&choices, id, device) {
                take_back_sent(id, device, &route, why, &mut sent, &mut failed, &mut dead);
                continue;
            }
            // Through the relay every Mac reports its own counts and the relay adds them up. Straight
            // to APNs, or through a relay that won't add them up, only the elected Mac sends, with
            // what its core sees.
            let relay = matches!(route, Route::Relay { .. });
            let summed = relay && !unsummed.contains_key(&base);
            if summed {
                // A dead token reports nothing, so it doesn't keep linked Macs off this Mac's agents.
                if !dead.contains(&base) {
                    summing.insert(phone.clone());
                }
            } else {
                // The relay sums this phone from other Macs: nothing unsummed from this one for now
                // (and no part in its election). Not running: its sent state is dropped below.
                if held.contains_key(&base) {
                    continue;
                }
                electing.insert(phone.clone());
                if sender_docs.as_ref().is_none_or(|(_, at)| at.elapsed() >= ELECTED_FOR) {
                    sender_docs = Some((sender_markers(&core), Instant::now()));
                }
                let me = sender_docs.as_ref().is_none_or(|(docs, _)| sends_activity(&own, &phone, docs, now_ms()));
                match (elected.insert(phone.clone(), me), me) {
                    (Some(false), true) => tracing::info!("push: this Mac takes over unsummed Live Activity updates to {id} (no earlier-named Mac sends any more)"),
                    (Some(true), false) => tracing::info!("push: another Mac takes over unsummed Live Activity updates to {id}"),
                    (None, me) => tracing::info!("push: this Mac {} unsummed Live Activity updates to {id}", if me { "sends" } else { "leaves to another Mac" }),
                    _ => {}
                }
                // Not running: its sent state is dropped below, so it starts afresh if elected later.
                if !me {
                    continue;
                }
            }
            let mut split = None;
            let counts = if summed {
                // A machine without the document answers with a null value.
                let markers = summed_docs.read(&own, &connected, now_ms(), |name| {
                    core.call_timeout("doc.get", json!({ "name": SUMMED_DOC, "on": name }), MARKER_WAIT)
                        .map(|d| d.get("value").cloned().unwrap_or(Value::Null))
                        .map_err(|e| format!("{e:#}"))
                });
                let duty = summed_duty(&own, &phone, &markers);
                if !ownerless.contains_key(&base) {
                    split = split_counts(&tally, &duty, me, &ids);
                }
                report_counts(&tally, &duty)
            } else {
                tally.seen
            };
            // Summed and unsummed sends to one activity keep apart: switching starts afresh.
            let token = &if relay && !summed { format!("{base} unsummed") } else { base.clone() };
            running.insert(token.to_owned());
            if dead.contains(token) {
                continue;
            }
            let now = now_ms();
            let (priority, end) = match next_try(sent.get(token), failed.get(token).copied(), counts, split.as_ref(), now, zero_since, summed) {
                Next::Nothing => continue,
                Next::At(at) => {
                    due = Some(due.map_or(at, |d| d.min(at)));
                    continue;
                }
                Next::Send { priority } => (priority, false),
                Next::End => (5, true),
            };
            let (outcome, answer) = match &route {
                Route::Relay { url, send_token } => {
                    let mut answered = relay_activity(url, send_token, counts, now, priority, end, summed, split.as_ref());
                    // A relay from before owner ids refuses them: the same report as one sum.
                    if split.is_some() && lacks_owners(&answered.1) {
                        ownerless.insert(base.clone(), now + ACTIVITY_SETUP_RETRY_MS);
                        split = None;
                        answered = relay_activity(url, send_token, counts, now, priority, end, summed, None);
                    }
                    (answered.0, format!("{:?}", answered.1))
                }
                Route::Direct(config) => {
                    let answer = send_activity(config, device, token, counts, now, priority, end);
                    let phone_topic = device.get("topic").and_then(Value::as_str).is_some();
                    (outcome(&answer, phone_topic), format!("{answer:?}"))
                }
            };
            match outcome {
                Outcome::Delivered => {
                    failed.remove(token);
                    sent.insert(token.to_owned(), Sent { counts, split, at_ms: now, ended: end });
                    if end {
                        tracing::info!("live activity to {id} ended: nothing to show");
                    } else if summed {
                        tracing::info!("live activity to {id}: this Mac's counts to the relay: {} need you, {} working, {} done", counts.needs_you, counts.working, counts.done);
                    } else {
                        tracing::info!("live activity to {id} updated: {} need you, {} working, {} done", counts.needs_you, counts.working, counts.done);
                    }
                }
                Outcome::NoActivity => {
                    tracing::debug!("live activity to {id}: the relay has no activity token yet; looking again in a minute");
                    let at = now + RELAY_NO_ACTIVITY_RETRY_MS;
                    failed.insert(token.to_owned(), at);
                    due = Some(due.map_or(at, |d| d.min(at)));
                }
                Outcome::Dead => {
                    tracing::info!("live activity to {id}: its token is gone ({answer}); waiting for a new one");
                    failed.remove(token);
                    sent.remove(token);
                    dead.insert(token.to_owned());
                }
                Outcome::Retry { ms } => {
                    tracing::warn!("live activity to {id}: {answer}; trying again in {} s", ms / 1000);
                    let at = now + ms;
                    failed.insert(token.to_owned(), at);
                    due = Some(due.map_or(at, |d| d.min(at)));
                }
                Outcome::Unsummed => {
                    tracing::warn!(
                        "live activity to {id}: the relay won't add this Mac's counts up ({answer}); sending unsummed totals for {} min",
                        ACTIVITY_SETUP_RETRY_MS / 60_000
                    );
                    failed.remove(token);
                    sent.remove(token);
                    unsummed.insert(base.clone(), now + ACTIVITY_SETUP_RETRY_MS);
                    summing.remove(&phone);
                    // Looked at again at once, unsummed.
                    due = Some(now);
                }
                Outcome::SummedElsewhere => {
                    let until = now + ACTIVITY_SETUP_RETRY_MS;
                    if held_told.insert(base.clone()) {
                        tracing::info!(
                            "live activity to {id}: the relay already sums it from other Macs, so it takes no unsummed totals from this one ({answer}); leaving it to them, asking again every {} min",
                            ACTIVITY_SETUP_RETRY_MS / 60_000
                        );
                    } else {
                        tracing::debug!("live activity to {id}: still summed elsewhere ({answer})");
                    }
                    failed.remove(token);
                    sent.remove(token);
                    running.remove(token);
                    electing.remove(&phone);
                    held.insert(base.clone(), until);
                }
            }
        }
        sent.retain(|token, _| running.contains(token));
        failed.retain(|token, _| running.contains(token));
        dead.retain(|token| running.contains(token));
        elected.retain(|phone, _| electing.contains(phone));
        // A marker that's now due (its phones changed, or it's time to say so again) goes out at
        // once, not at the next wake.
        let now = now_ms();
        if sender_mark.due(&electing, now) || summed_mark.due(&summing, now) {
            due = Some(due.map_or(now, |d| d.min(now)));
        }
    }
}

/// A Live Activity's key in the loop's state: the activity token, and through the relay the send
/// token too, so a new send token (rotated, or the phone re-registered) starts afresh.
fn activity_key(token: &str, route: &Route) -> String {
    match route {
        Route::Relay { send_token, .. } => format!("{token} {send_token}"),
        Route::Direct(_) => token.to_owned(),
    }
}

/// Phones last seen with an activity (`last`, by device id) whose record has since gone from
/// the devices document while this Mac gates them (removing a phone deletes its record at once):
/// each id, its record as last seen, and why. A phone that unregistered itself isn't gated, so
/// another Mac's activity on it is left alone.
fn vanished<'a>(last: &'a HashMap<String, Value>, devices: &serde_json::Map<String, Value>, choices: &Choices) -> Vec<(&'a str, &'a Value, &'static str)> {
    let mut gone: Vec<_> = last.iter().filter(|(id, _)| !devices.contains_key(*id)).filter(|(id, d)| choices.gate(id, d) != Gate::Unreadable).filter_map(|(id, d)| Some((id.as_str(), d, gated(choices, id, d)?))).collect();
    gone.sort_by_key(|(id, _, _)| *id);
    gone
}

/// Takes back what this Mac last sent one phone's activity (summed and unsummed), once: zero
/// counts as its share of the relay's sum, or an end (`take_back`). Then forgets it.
fn take_back_sent(id: &str, device: &Value, route: &Route, why: &str, sent: &mut HashMap<String, Sent>, failed: &mut HashMap<String, u64>, dead: &mut HashSet<String>) {
    let token = device.get("activity_token").and_then(Value::as_str).unwrap_or_default();
    let base = activity_key(token, route);
    for key in [base.clone(), format!("{base} unsummed")] {
        failed.remove(&key);
        dead.remove(&key);
        let Some(last) = sent.remove(&key) else { continue };
        if last.ended {
            continue;
        }
        let now = now_ms();
        let (end, summed) = take_back(&key, matches!(route, Route::Relay { .. }));
        let answer = match route {
            // No owner id: these zeros mustn't supersede what other Macs now say about this one.
            Route::Relay { url, send_token } => format!("{:?}", relay_activity(url, send_token, Counts::default(), now, 5, end, summed, None).1),
            Route::Direct(config) => format!("{:?}", send_activity(config, device, token, Counts::default(), now, 5, end)),
        };
        tracing::info!("live activity to {id}: taken back, {why} ({answer})");
    }
}

/// How a switched-off or removed phone's last Live Activity send (`key`, as the loop keeps it) is
/// taken back: `(end, summed)`. Through the relay's sum, zero counts as this Mac's share (the relay
/// ends the activity itself when the total is zero); unsummed or straight to APNs, an end.
fn take_back(key: &str, relay: bool) -> (bool, bool) {
    let summed = relay && !key.ends_with(" unsummed");
    (!summed, summed)
}

/// APNs's status and body for one Live Activity push, or why there's none.
fn send_activity(config: &Config, device: &Value, token: &str, counts: Counts, now: u64, priority: u8, end: bool) -> Result<(u16, String), String> {
    let environment = device.get("environment").and_then(Value::as_str).unwrap_or_default();
    let key = config.keys.get(environment).ok_or_else(|| format!("no APNs key for {environment}"))?;
    let topic = device.get("topic").and_then(Value::as_str).unwrap_or(&config.topic);
    let (headers, body) = activity_request(topic, counts, now, priority, end);
    let headers: Vec<(&str, &str)> = headers.iter().map(|(name, value)| (*name, value.as_str())).collect();
    let host = if environment == "production" { "api.push.apple.com" } else { "api.sandbox.push.apple.com" };
    apns_answer(host, token, &auth_token(config, key)?, &headers, &body.to_string())
}

// ---- The push relay (kelpie `relay/`): `POST {url}/v1/push` with a phone's send token.

/// Whether pushes are on, looked up at most once a minute: `push.json` exists, or a phone in
/// this core's devices doc has a relay entry.
static ON: Mutex<Option<(bool, Instant)>> = Mutex::new(None);
const ON_FOR: Duration = Duration::from_secs(60);
/// "Off" is looked up again sooner, so a phone that just registered with the relay gets its first push.
const OFF_FOR: Duration = Duration::from_secs(5);
/// Neither a relay entry nor `push.json`: the phone just isn't pushed from this Mac (logged quietly).
const NO_ROUTE: &str = "no relay entry, and no push.json for APNs";
/// Bad relay URLs already warned about, so each is logged once.
static BAD_RELAYS: Mutex<Option<HashSet<String>>> = Mutex::new(None);
/// The relay has no activity token for a phone: look again this much later.
const RELAY_NO_ACTIVITY_RETRY_MS: u64 = 60_000;
/// A 429 without a usable `Retry-After` waits this long; one with it at most `RELAY_RETRY_MAX_MS`
/// (the relay's longest window is an hour).
const RELAY_RETRY_DEFAULT_MS: u64 = 60_000;
const RELAY_RETRY_MAX_MS: u64 = 60 * 60 * 1000;
/// The longest `thread` the relay takes.
const RELAY_THREAD_MAX: usize = 64;
/// A relay 503 — the kill switch (`RELAY_PAUSED`, `Retry-After: 300`) or it's still sorting out a
/// stale APNs token (`apns_stale`, `Retry-After: 60`) — queues one retry after that, capped here:
/// past a few minutes the dialog it was about has likely moved on (`still_waiting` drops it then
/// anyway), so there's no point holding it as long as a Live Activity 429's hour.
const ALERT_RETRY_MAX_MS: u64 = 3 * 60 * 1000;

fn pushes_on(core: &Core) -> bool {
    let config = config();
    if config.as_ref().is_some_and(Config::has_apns) {
        return true;
    }
    let mut on = ON.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((was, at)) = *on
        && at.elapsed() < if was { ON_FOR } else { OFF_FOR }
    {
        return was;
    }
    let now = core.call("doc.get", json!({ "name": DEVICES_DOC })).ok().is_some_and(|d| push_enabled(config.as_ref(), d.get("value").unwrap_or(&Value::Null)));
    *on = Some((now, Instant::now()));
    now
}

/// Pushes are on with `push.json`, or when any phone in the devices doc has a relay entry.
/// A relay entry counts only when this Mac would actually send to it (`relay_route`): a Mac that
/// can't deliver anywhere mustn't announce itself in `SENDER_DOC` and win the Live Activity
/// election, then skip every phone.
fn push_enabled(config: Option<&Config>, devices: &Value) -> bool {
    let extra = config.map_or(&[][..], |c| c.relay_hosts.as_slice());
    config.is_some_and(Config::has_apns) || devices.as_object().is_some_and(|d| d.values().any(|device| device.get("relay").is_some_and(|r| relay_route(r, extra).is_ok())))
}

/// How one phone is pushed.
#[derive(Clone, Debug, PartialEq)]
enum Route<'a> {
    /// Through the relay: its checked base URL (`https://host`) and the phone's send token.
    Relay { url: String, send_token: String },
    /// Straight to APNs with this Mac's keys.
    Direct(&'a Config),
}

/// The relay when the phone has a usable relay entry, else APNs when this Mac's `push.json` sets
/// it up. A relay entry that fails the checks falls back to APNs (no token leaves this Mac), or
/// with no APNs the phone isn't pushed; either way it's logged once.
fn route<'a>(device: &Value, config: Option<&'a Config>) -> Result<Route<'a>, String> {
    let extra = config.map_or(&[][..], |c| c.relay_hosts.as_slice());
    let apns = config.filter(|c| c.has_apns());
    let relay = device.get("relay").filter(|r| !r.is_null()).map(|relay| relay_route(relay, extra));
    // Keyed by the error, which names the host: once per host (and per kind of bad entry).
    let warn_once = |e: &String, instead: &str| {
        if BAD_RELAYS.lock().unwrap_or_else(|p| p.into_inner()).get_or_insert_with(HashSet::new).insert(e.clone()) {
            tracing::warn!("push: ignoring a phone's relay entry ({e}); {instead}");
        }
    };
    match (relay, apns) {
        (Some(Ok(relay)), _) => Ok(relay),
        (Some(Err(e)), Some(config)) => {
            warn_once(&e, "sending straight to APNs");
            Ok(Route::Direct(config))
        }
        (Some(Err(e)), None) => {
            warn_once(&e, "not pushing to that phone (no APNs in push.json)");
            Err(e)
        }
        (None, Some(config)) => Ok(Route::Direct(config)),
        (None, None) => Err(NO_ROUTE.into()),
    }
}

/// A phone's relay entry, if this Mac would send to it: a trusted host and a well-formed token.
fn relay_route<'a>(relay: &Value, extra_hosts: &[String]) -> Result<Route<'a>, String> {
    let url = relay_base(relay.get("url").and_then(Value::as_str).unwrap_or_default(), extra_hosts)?;
    let send_token = relay.get("send_token").and_then(Value::as_str).unwrap_or_default();
    if !send_token_ok(send_token) {
        return Err("relay send token is missing or has unexpected characters".to_owned());
    }
    Ok(Route::Relay { url, send_token: send_token.to_owned() })
}

/// The relays trusted without `push.json`: the fork's own worker on Kyle's Cloudflare account
/// (`kfiducia.workers.dev`), as `kelpie-push` or `herdr-push` from before the iPhone app's
/// rename. Exact names, not a pattern: anyone can deploy a worker called `kelpie-push` on their
/// own workers.dev subdomain, so a name-only match would let a devices-doc entry send the token
/// to them.
const RELAY_HOSTS: [&str; 2] = ["kelpie-push.kfiducia.workers.dev", "herdr-push.kfiducia.workers.dev"];

/// A relay URL from the devices doc, which any herdr client can write: `https://<host>` (a
/// trailing `/` allowed; no path, port, query or credentials), where the host is under
/// one of `RELAY_HOSTS` or listed in `push.json`'s `relay_hosts`. So the send token only goes
/// where the relay can be.
fn relay_base(url: &str, extra_hosts: &[String]) -> Result<String, String> {
    let rest = url.strip_prefix("https://").ok_or("relay url is not https://")?;
    let host = rest.strip_suffix('/').unwrap_or(rest).to_ascii_lowercase();
    let labels_ok = !host.is_empty() && host.split('.').all(|l| !l.is_empty() && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'));
    if !labels_ok {
        return Err("relay url must be https://<host> alone".into());
    }
    if !RELAY_HOSTS.contains(&host.as_str()) && !extra_hosts.iter().any(|h| h.eq_ignore_ascii_case(&host)) {
        return Err(format!("relay host {host} is not the fork's relay; to trust it, add it to push.json's relay_hosts"));
    }
    Ok(format!("https://{host}"))
}

/// A send token is base64url (32 random bytes); anything else could break out of curl's config.
fn send_token_ok(token: &str) -> bool {
    (16..=512).contains(&token.len()) && token.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// The relay's alert body for an APNs alert payload built here (`aps` and the sealed `h`): the
/// relay builds `aps` itself, so only the sealed message, category and thread go.
fn relay_alert_body(payload: &Value, category: &str) -> Value {
    let thread = relay_thread(payload["aps"]["thread-id"].as_str().unwrap_or_default());
    json!({ "kind": "alert", "sealed": payload["h"], "category": category, "thread": thread, "priority": 10 })
}

/// A thread id as the relay takes it: `[A-Za-z0-9._-]`, at most 64. Anything else (the `/` in
/// `core/terminal`) becomes `.`, so `studio/twenty7/t9` stays distinct as `studio.twenty7.t9`.
fn relay_thread(thread: &str) -> String {
    thread.chars().map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '.' }).take(RELAY_THREAD_MAX).collect()
}

/// The relay's body for a Live Activity update or end (`activity_request`'s, in the relay's words).
/// `summed`: this Mac's own counts (`"scope": "mac"`), which the relay adds to the phone's other
/// Macs' and sends itself, so always an update (the relay ends the activity); their `stale_date`
/// and `priority` are ignored by the relay, which sets its own for the total.
fn relay_activity_body(counts: Counts, now_ms: u64, priority: u8, end: bool, summed: bool, split: Option<&Split>) -> Value {
    let max = if summed { SUMMED_COUNT_MAX } else { 10_000 };
    let count = |n: u32| n.min(max);
    let split = split.filter(|_| summed);
    let counts = split.map_or(counts, |s| s.own);
    let now = now_ms / 1000;
    let end = end && !summed;
    let mut body = json!({
        "kind": "activity",
        "event": if end { "end" } else { "update" },
        "content_state": {
            "needsYou": count(counts.needs_you),
            "working": count(counts.working),
            "done": count(counts.done),
            "top": null,
            "updatedMs": now_ms,
        },
        "stale_date": now + ACTIVITY_STALE_S,
        "priority": priority,
    });
    if end {
        body["dismissal_date"] = json!(now + ACTIVITY_DISMISS_S);
    }
    if summed {
        body["scope"] = json!("mac");
    }
    if let Some(split) = split {
        body["owner"] = json!(split.owner);
        body["others"] = split.others.iter().map(|(owner, c)| json!({ "owner": owner, "needsYou": count(c.needs_you), "working": count(c.working), "done": count(c.done) })).collect();
    }
    body
}

/// What the relay answered: HTTP status, `Retry-After`, body.
#[derive(Debug, Clone, PartialEq)]
struct RelayAnswer {
    status: u16,
    retry_after: Option<String>,
    body: String,
}

/// Sends one alert through the relay.
fn relay_post(url: &str, send_token: &str, body: &Value) -> Result<(), SendFail> {
    let answer = relay_answer(url, send_token, &body.to_string())?;
    match alert_outcome(&answer) {
        AlertOutcome::Delivered => Ok(()),
        AlertOutcome::Retry { ms } => Err(SendFail {
            kind: Fail::Failed,
            msg: format!("the relay answered 503: {}; queued, retrying in {}s", answer.body.trim(), ms / 1000),
            retry: Some((url.to_owned(), send_token.to_owned(), body.clone(), ms)),
        }),
        AlertOutcome::Failed(kind) => Err(SendFail { kind, msg: format!("the relay answered {}: {}", answer.status, answer.body.trim()), retry: None }),
    }
}

/// Sends one Live Activity push through the relay (this Mac's own counts when `summed`, taken
/// apart by `split` when given): what the answer means, and the answer.
#[allow(clippy::too_many_arguments)]
fn relay_activity(url: &str, send_token: &str, counts: Counts, now: u64, priority: u8, end: bool, summed: bool, split: Option<&Split>) -> (Outcome, Result<RelayAnswer, String>) {
    let answer = relay_answer(url, send_token, &relay_activity_body(counts, now, priority, end, summed, split).to_string());
    let outcome = if summed { summed_outcome(&answer) } else { relay_outcome(&answer) };
    (outcome, answer)
}

/// The relay refused the report's owner fields as unknown: it's from before them.
fn lacks_owners(answer: &Result<RelayAnswer, String>) -> bool {
    answer.as_ref().is_ok_and(|a| a.status == 400 && ["unexpected field owner", "unexpected field others"].iter().any(|m| a.body.contains(m)))
}

/// `relay_outcome`, for this Mac's own counts: a 400 that isn't `gone` is `Unsummed` (the relay
/// won't add them up), and a 429 waits at most `ACTIVITY_SUMMED_RETRY_MAX_MS`, inside the relay's
/// 10 minutes, so the Mac doesn't drop out of the sum while it waits.
fn summed_outcome(answer: &Result<RelayAnswer, String>) -> Outcome {
    let status = answer.as_ref().map_or(0, |a| a.status);
    match (status, relay_outcome(answer)) {
        (_, Outcome::Dead) => Outcome::Dead,
        (400, _) => Outcome::Unsummed,
        (429, Outcome::Retry { ms }) => Outcome::Retry { ms: ms.min(ACTIVITY_SUMMED_RETRY_MAX_MS) },
        // Only unsummed totals are refused so; to this Mac's own counts it's just an odd answer.
        (_, Outcome::SummedElsewhere) => Outcome::Retry { ms: ACTIVITY_RETRY_MS },
        (_, outcome) => outcome,
    }
}

/// The relay's answer for a Live Activity push, as `Outcome`: 200 delivered; 410 or `gone`
/// (APNs refused the token) and 401 (the send token was revoked or rotated) dead; 429 after its
/// `Retry-After`; 409 `no_activity` as no token; 409 `summed_elsewhere` (unsummed totals to a
/// phone already summed) as `SummedElsewhere`; an APNs refusal passed on (`{"apns": …}`) as
/// APNs's own would be (the relay's topic, not the phone's); anything else after the gap.
fn relay_outcome(answer: &Result<RelayAnswer, String>) -> Outcome {
    let Ok(answer) = answer else { return Outcome::Retry { ms: ACTIVITY_RETRY_MS } };
    let body = serde_json::from_str::<Value>(&answer.body).unwrap_or(Value::Null);
    let error = body.get("error").and_then(Value::as_str);
    match (answer.status, error) {
        (200, _) => Outcome::Delivered,
        (410 | 401, _) | (_, Some("gone")) => Outcome::Dead,
        (429, _) => Outcome::Retry { ms: retry_after_ms(answer.retry_after.as_deref()) },
        (409, Some("no_activity")) => Outcome::NoActivity,
        (409, Some("summed_elsewhere")) => Outcome::SummedElsewhere,
        _ => match body.get("apns").and_then(Value::as_u64).and_then(|s| u16::try_from(s).ok()).filter(|&s| s != 200) {
            Some(apns) => outcome(&Ok((apns, answer.body.clone())), false),
            None => Outcome::Retry { ms: ACTIVITY_RETRY_MS },
        },
    }
}

/// `Retry-After` in seconds, as ms: at least a second, at most an hour; missing or a date, a minute.
fn retry_after_ms(header: Option<&str>) -> u64 {
    header
        .and_then(|h| h.trim().parse::<u64>().ok())
        .map_or(RELAY_RETRY_DEFAULT_MS, |s| s.saturating_mul(1000).clamp(1000, RELAY_RETRY_MAX_MS))
}

/// What one relay answer means for an alert (not Live Activity, which has its own `relay_outcome`
/// and different retry rules — 429s, `no_activity`, summing).
#[derive(Debug, Clone, PartialEq)]
enum AlertOutcome {
    Delivered,
    /// Queue one retry after `ms` (already capped).
    Retry { ms: u64 },
    Failed(Fail),
}

fn alert_outcome(answer: &RelayAnswer) -> AlertOutcome {
    match answer.status {
        200 => AlertOutcome::Delivered,
        503 => AlertOutcome::Retry { ms: retry_after_ms(answer.retry_after.as_deref()).min(ALERT_RETRY_MAX_MS) },
        status => AlertOutcome::Failed(phones::relay_fail(status, &answer.body)),
    }
}

/// POST one body to `{url}/v1/push`. As with `apns_answer`, the send token and body reach curl
/// as a config on stdin, never as arguments; only https is allowed and no redirect is followed.
fn relay_answer(url: &str, send_token: &str, body: &str) -> Result<RelayAnswer, String> {
    let config = relay_curl_config(url, send_token, body)?;
    let mut child = Command::new("/usr/bin/curl")
        // -q first: ignore ~/.curlrc, which could turn on tracing that logs the token.
        .args(["-q", "-sS", "--proto", "=https", "--max-time", "15", "-w", "\n%header{retry-after}\n%{http_code}", "-K", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    child.stdin.take().ok_or("no stdin")?.write_all(config.as_bytes()).map_err(|e| e.to_string())?;
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    relay_answer_of(&String::from_utf8_lossy(&out.stdout)).ok_or_else(|| format!("no answer from the relay: {}", String::from_utf8_lossy(&out.stderr).trim()))
}

/// curl's output with `-w "\n%header{retry-after}\n%{http_code}"`.
fn relay_answer_of(stdout: &str) -> Option<RelayAnswer> {
    let mut parts = stdout.rsplitn(3, '\n');
    let status = parts.next()?.trim().parse::<u16>().ok().filter(|&s| s > 0)?;
    let retry_after = parts.next()?.trim();
    Some(RelayAnswer { status, retry_after: (!retry_after.is_empty()).then(|| retry_after.to_owned()), body: parts.next().unwrap_or_default().to_owned() })
}

/// The curl config for one relay push. `url` is `relay_base`'s; both it and the token are
/// checked again here, since a quote or newline in either could add curl options.
fn relay_curl_config(url: &str, send_token: &str, body: &str) -> Result<String, String> {
    let host = url.strip_prefix("https://").unwrap_or_default();
    if host.is_empty() || !host.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-') {
        return Err("relay url has unexpected characters".into());
    }
    if !send_token_ok(send_token) {
        return Err("relay send token has unexpected characters".into());
    }
    Ok(format!(
        "url = \"https://{host}/v1/push\"\nheader = \"authorization: Bearer {send_token}\"\nheader = \"content-type: application/json\"\ndata-raw = \"{}\"\n",
        quote_curl(body)
    ))
}

// ---- APNs.

/// Why one alert to a phone didn't go: the text to log, and its kind for the Phones list.
#[derive(Clone, Debug, PartialEq)]
struct SendFail {
    kind: Fail,
    msg: String,
    /// Set only for a relay 503 worth retrying: the url, send token and body to resend, and how
    /// long to wait first (`Retry-After`, already capped at `ALERT_RETRY_MAX_MS`). `None` for
    /// everything else (a dead token, a timeout, any other status) — nothing to queue.
    retry: Option<(String, String, Value, u64)>,
}

impl SendFail {
    fn no_route(msg: String) -> Self {
        Self { kind: Fail::NoRoute, msg, retry: None }
    }
}

impl From<String> for SendFail {
    fn from(msg: String) -> Self {
        Self { kind: Fail::Failed, msg, retry: None }
    }
}

impl std::fmt::Display for SendFail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.msg)
    }
}

fn send(config: Option<&Config>, device: &Value, message: &Value, plain: &[u8]) -> Result<(), SendFail> {
    let text = |k: &str| device.get(k).and_then(Value::as_str).unwrap_or_default();
    let (token, environment, notify_key) = (text("token"), text("environment"), text("notify_key"));
    let route = route(device, config).map_err(SendFail::no_route)?;
    if let Route::Direct(config) = route {
        if token.is_empty() || !token.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err("no valid device token".to_owned().into());
        }
        config.keys.get(environment).ok_or_else(|| format!("no APNs key for {environment}"))?;
    }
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
    let config = match route {
        Route::Relay { url, send_token } => {
            relay_post(&url, &send_token, &relay_alert_body(&payload, category))?;
            tracing::info!("pushed {} to a phone (relay)", message["terminal"]);
            return Ok(());
        }
        Route::Direct(config) => config,
    };
    let key = config.keys.get(environment).ok_or_else(|| format!("no APNs key for {environment}"))?;
    let auth = auth_token(config, key)?;
    let host = if environment == "production" { "api.push.apple.com" } else { "api.sandbox.push.apple.com" };
    let topic = device.get("topic").and_then(Value::as_str).unwrap_or(&config.topic);
    let headers = [("apns-topic", topic), ("apns-push-type", "alert"), ("apns-priority", "10")];
    apns_post(host, token, &auth, &headers, &payload.to_string())?;
    tracing::info!("pushed {} to a phone ({environment})", message["terminal"]);
    Ok(())
}

/// Retries one alert the relay queued (a 503): once, after `wait_ms` (already capped), and only
/// if the agent is still waiting on it by then (`still_waiting`) — the relay's pause or its
/// stale-token cleanup can easily outlast the moment the push was about.
fn queue_retry(core: Arc<Core>, terminal: String, key: String, id: String, url: String, send_token: String, body: Value, wait_ms: u64) {
    std::thread::Builder::new()
        .name("push-retry".into())
        .spawn(move || {
            std::thread::sleep(Duration::from_millis(wait_ms));
            if !still_waiting(&core, &terminal, &key) {
                tracing::info!("push {terminal} to {id}: dropped the queued retry, no longer waiting");
                return;
            }
            let result = relay_post(&url, &send_token, &body);
            match &result {
                Ok(()) => tracing::info!("pushed {terminal} to a phone (relay, after the queued retry)"),
                Err(e) => tracing::warn!("push {terminal} to {id} (queued retry): {e}"),
            }
            record_health(&core, &id, result.map_err(|e| e.kind));
        })
        .ok();
}

/// Whether the dialog `push` built an alert for (`key`, from `push_key`) is still the one
/// waiting: nobody's since appeared at a Mac, the terminal still holds that same dialog (not a
/// later turn or status), and it isn't muted or snoozed now.
fn still_waiting(core: &Arc<Core>, terminal: &str, key: &str) -> bool {
    if someone_present(core).is_some() {
        return false;
    }
    let Ok(t) = core.call("terminal.get", json!({ "terminal": terminal })) else { return false };
    let Ok(msg) = message(core, &t, terminal, "", "") else { return false };
    if push_key(terminal, &msg) != key {
        return false;
    }
    held_back(t.get("labels").unwrap_or(&Value::Null), msg["state"].as_str().unwrap_or_default(), now_ms()).is_none()
}

/// POST one push to APNs. curl speaks HTTP/2, which APNs requires. The provider
/// token, headers and body all reach curl as a config on stdin (`-K -`), never as
/// arguments: anything in argv can be read by every local process (`ps`), and the
/// token stays valid for 40 minutes.
fn apns_post(host: &str, device_token: &str, auth: &str, headers: &[(&str, &str)], body: &str) -> Result<(), SendFail> {
    match apns_answer(host, device_token, auth, headers, body)? {
        (200, _) => Ok(()),
        (status, reason) => Err(SendFail { kind: phones::apns_fail(status, &reason), msg: format!("APNs answered {status}: {}", reason.trim()), retry: None }),
    }
}

/// `apns_post`, keeping what APNs answered: its HTTP status and response body (a JSON
/// `reason` when refused), or why curl got no answer. Live Activity pushes tell a dead
/// token (410, BadDeviceToken) from one worth trying again.
fn apns_answer(host: &str, device_token: &str, auth: &str, headers: &[(&str, &str)], body: &str) -> Result<(u16, String), String> {
    if device_token.is_empty() || !device_token.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err("no valid device token".into());
    }
    let config = curl_config(host, device_token, auth, headers, body)?;
    let mut child = Command::new("/usr/bin/curl")
        // -q first: ignore ~/.curlrc, which could turn on tracing that logs the token.
        .args(["-q", "-sS", "--http2", "--max-time", "15", "-w", "\n%{http_code}", "-K", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    child.stdin.take().ok_or("no stdin")?.write_all(config.as_bytes()).map_err(|e| e.to_string())?;
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    answer_of(&String::from_utf8_lossy(&out.stdout)).ok_or_else(|| format!("no answer from APNs: {}", String::from_utf8_lossy(&out.stderr).trim()))
}

/// curl's output with `-w "\n%{http_code}"`: the response body, then the status on the last
/// line (`000` when nothing answered).
fn answer_of(stdout: &str) -> Option<(u16, String)> {
    let (body, status) = stdout.rsplit_once('\n').unwrap_or(("", stdout));
    status.trim().parse::<u16>().ok().filter(|&s| s > 0).map(|s| (s, body.to_owned()))
}

/// The curl config for one push. Header values come partly from the devices doc,
/// which any herdr client can write, so they're limited to safe characters: a
/// quote or newline there could otherwise add curl options of its own.
fn curl_config(host: &str, device_token: &str, auth: &str, headers: &[(&str, &str)], body: &str) -> Result<String, String> {
    let safe = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c));
    if !safe(auth) {
        return Err("provider token has unexpected characters".into());
    }
    let mut config = format!("url = \"https://{host}/3/device/{device_token}\"\nheader = \"authorization: bearer {auth}\"\n");
    for (name, value) in headers {
        if !safe(name) || !safe(value) {
            return Err(format!("refusing unsafe APNs header {name}"));
        }
        config += &format!("header = \"{name}: {value}\"\n");
    }
    // data-raw, not data-binary: a body starting with `@` must never name a local file to upload.
    config += &format!("data-raw = \"{}\"\n", quote_curl(body));
    Ok(config)
}

/// Escape text for a double-quoted curl config value.
fn quote_curl(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ => out.push(c),
        }
    }
    out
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
pub(crate) fn set_doc(core: &Core, name: &str, on: Option<&str>, change: impl Fn(&Value) -> Value) -> Result<(), String> {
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

// ---- The Phones list (Settings > Alerts) and what each phone hears back (phones.rs).

/// When each phone's alerts last went through or failed, by device id; `None` until read back
/// from `phones::STATUS_DOC` (so it outlives a restart). Kept for one core connection: a
/// different one starts afresh.
static HEALTH: Mutex<ForCore<Core, HashMap<String, Health>>> = Mutex::new(ForCore::new());
/// The last `phones.json` that read, for when it later can't be (fail closed to the last good).
static GOOD_CHOICES: Mutex<Option<Choices>> = Mutex::new(None);
/// The last error reading `phones.json` warned about, so it's logged once.
static CHOICES_WARNED: Mutex<Option<String>> = Mutex::new(None);
/// The last "Send test": `{id, ok, at_ms, error}`, shown under that phone in Settings.
static LAST_TEST: Mutex<Option<Value>> = Mutex::new(None);
/// When each phone was last sent a test, so a held-down button can't flood it.
static TESTED: Mutex<Option<HashMap<String, Instant>>> = Mutex::new(None);
/// A Settings command that failed: `{command, error, at_ms}`, shown in the Phones group.
static COMMAND_ERROR: Mutex<Option<Value>> = Mutex::new(None);
/// One change to `phones.json` at a time.
static CHOICES_LOCK: Mutex<()> = Mutex::new(());
/// One publish at a time, so an older one never lands last.
static PUBLISH_LOCK: Mutex<()> = Mutex::new(());
/// At most one test alert per phone this often.
const TEST_GAP: Duration = Duration::from_secs(5);
/// The most of an error's text shown in Settings, in characters.
const SHOWN_ERROR_MAX: usize = 200;

fn choices_path() -> PathBuf {
    crate::mods::app_dir().join("phones.json")
}

fn view_path() -> PathBuf {
    crate::mods::app_dir().join("phones-status.json")
}

/// Writes a file only this user can read: created 0600, and `write_atomic` keeps that.
fn write_private(path: &Path, text: String) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        if !path.exists() {
            let _ = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path);
        }
    }
    crate::persist::write_atomic(path, text)
}

/// `phones.json`; missing is no choices. One that can't be read is an error, so it's never
/// written over. A good read is kept (`GOOD_CHOICES`).
fn load_choices() -> Result<Choices, String> {
    let read = match std::fs::read_to_string(choices_path()) {
        Ok(text) if text.trim().is_empty() => Ok(Choices::default()),
        Ok(text) => serde_json::from_str(&text).map_err(|e| format!("phones.json can't be read: {e}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Choices::default()),
        Err(e) => Err(format!("phones.json can't be read: {e}")),
    };
    if let Ok(good) = &read {
        *GOOD_CHOICES.lock().unwrap_or_else(|e| e.into_inner()) = Some(good.clone());
        *CHOICES_WARNED.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
    read
}

/// The choices to send by, failing closed: a `phones.json` that can't be read sends by the last
/// good one, or, with none since start, sends nothing (`Choices::closed`). Also says why, if it
/// can't be read.
fn send_choices() -> (Choices, Option<String>) {
    match load_choices() {
        Ok(choices) => (choices, None),
        Err(e) => {
            let last = GOOD_CHOICES.lock().unwrap_or_else(|p| p.into_inner()).clone();
            let mut warned = CHOICES_WARNED.lock().unwrap_or_else(|p| p.into_inner());
            if warned.as_deref() != Some(e.as_str()) {
                let instead = if last.is_some() { "sending by the last copy that read" } else { "sending no phone alerts" };
                tracing::warn!("{e}; {instead} until it's fixed");
                *warned = Some(e.clone());
            }
            (last.unwrap_or_else(Choices::closed), Some(e))
        }
    }
}

/// Why a phone gets nothing from this Mac, if it doesn't.
fn gated(choices: &Choices, id: &str, device: &Value) -> Option<&'static str> {
    match choices.gate(id, device) {
        Gate::Send => None,
        Gate::Off => Some("alerts are off for it on this Mac"),
        Gate::Removed => Some("it was removed from this Mac's alerts"),
        Gate::Unreadable => Some("phones.json can't be read"),
    }
}

/// Changes `phones.json` under its lock: read, `edit`, written back atomically (0600).
fn change_choices(edit: impl FnOnce(&mut Choices)) -> Result<(), String> {
    let _held = CHOICES_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut choices = load_choices()?;
    edit(&mut choices);
    let text = serde_json::to_string_pretty(&choices).map_err(|e| e.to_string())? + "\n";
    write_private(&choices_path(), text).map_err(|e| format!("phones.json not saved: {e}"))?;
    *GOOD_CHOICES.lock().unwrap_or_else(|e| e.into_inner()) = Some(choices);
    Ok(())
}

/// A value kept for one connection (`Arc<C>`): every clone of that `Arc` gets the same value,
/// and another connection starts from `None`. It holds the connection by `Weak`, which keeps its
/// allocation (not the connection) alive, so a later connection can't land at the same address
/// and be taken for it.
struct ForCore<C, T> {
    core: Weak<C>,
    value: Option<T>,
}

impl<C, T> ForCore<C, T> {
    const fn new() -> Self {
        Self { core: Weak::new(), value: None }
    }

    /// The value for `core`, cleared first if it was kept for another connection.
    fn on(&mut self, core: &Arc<C>) -> &mut Option<T> {
        if !std::ptr::eq(self.core.as_ptr(), Arc::as_ptr(core)) {
            self.core = Arc::downgrade(core);
            self.value = None;
        }
        &mut self.value
    }
}

/// The phones' send health for this core connection, read back from the status document the
/// first time (only from a read that worked: a failed one is tried again next time).
fn with_health<R>(core: &Arc<Core>, f: impl FnOnce(&mut HashMap<String, Health>) -> R) -> R {
    let mut kept = HEALTH.lock().unwrap_or_else(|e| e.into_inner());
    let health = kept.on(core);
    if health.is_none()
        && let Ok(doc) = core.call("doc.get", json!({ "name": phones::STATUS_DOC }))
    {
        let value = doc.get("value").cloned().unwrap_or(Value::Null);
        *health = Some(
            value.get("phones").and_then(Value::as_object).into_iter().flatten().filter_map(|(id, h)| Some((id.clone(), serde_json::from_value::<Health>(h.clone()).ok()?))).collect(),
        );
    }
    match health.as_mut() {
        Some(map) => f(map),
        // The document couldn't be read: work on an empty map this once, keep nothing.
        None => f(&mut HashMap::new()),
    }
}

fn record_health(core: &Arc<Core>, id: &str, result: Result<(), Fail>) {
    let now = now_ms();
    with_health(core, |h| h.entry(id.to_owned()).or_default().record(result, now));
}

/// How this Mac would send to a phone now.
fn via(device: &Value, config: Option<&Config>) -> Via {
    match route(device, config) {
        Ok(Route::Relay { .. }) => Via::Relay,
        Ok(Route::Direct(_)) => Via::Direct,
        Err(_) => Via::None,
    }
}

/// Writes each phone's status to `phones::STATUS_DOC` on this core and the Phones list to
/// `phones-status.json`, each only when it differs from what's there now (the document is read
/// back each time, so one someone else changed or deleted is put right). Nothing is written on a
/// Mac that has never had a phone.
fn publish_phones(core: &Arc<Core>) {
    let _held = PUBLISH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Ok(devices) = core.call("doc.get", json!({ "name": DEVICES_DOC })) else { return };
    let devices = devices.get("value").cloned().unwrap_or(Value::Null);
    let (choices, unreadable) = send_choices();
    let health = with_health(core, |h| h.clone());
    let name = core_name(core);
    let doc = phones::status_doc(&name, &devices, &choices, &health);
    if let Ok(current) = core.call("doc.get", json!({ "name": phones::STATUS_DOC })) {
        let current = current.get("value").cloned().unwrap_or(Value::Null);
        let none_yet = doc["phones"].as_object().is_none_or(|p| p.is_empty()) && current.is_null();
        if !none_yet && current != doc
            && let Err(e) = set_doc(core, phones::STATUS_DOC, None, |_| doc.clone())
        {
            tracing::debug!("push status doc: {e}");
        }
    }
    let config = config();
    let test = LAST_TEST.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let mut view = phones::view(&name, &devices, &choices, &health, |d| via(d, config.as_ref()), test.as_ref());
    if let Some(why) = unreadable {
        view["notice"] = json!(cut(&why, SHOWN_ERROR_MAX));
    }
    if let Some(failed) = COMMAND_ERROR.lock().unwrap_or_else(|e| e.into_inner()).clone() {
        view["command_error"] = failed;
    }
    let text = serde_json::to_string_pretty(&view).unwrap_or_default() + "\n";
    let path = view_path();
    let old = std::fs::read_to_string(&path).ok();
    let empty = view["phones"].as_array().is_none_or(Vec::is_empty) && view["removed"].as_array().is_none_or(Vec::is_empty) && view.get("notice").is_none();
    if old.as_deref() != Some(text.as_str())
        && !(empty && old.is_none())
        && let Err(e) = write_private(&path, text)
    {
        tracing::warn!("phones-status.json: {e}");
    }
}

/// A phone's record in this core's devices document, if it has one.
fn device_record(core: &Core, phone: &str) -> Result<Option<Value>, String> {
    let devices = core.call("doc.get", json!({ "name": DEVICES_DOC })).map_err(|e| e.to_string())?;
    Ok(devices.get("value").and_then(|v| v.get(phone)).cloned())
}

/// The `push.phone*` commands (Settings > Alerts > Phones), checked here and run off the UI thread.
/// A failure in the work is shown in the Phones group (`COMMAND_ERROR`) as well as logged.
pub fn phone_command(name: &str, args: &Value) -> Result<(), String> {
    let core = current_core().ok_or("not connected to herdr-core yet")?;
    let phone = || -> Result<String, String> {
        args.get("phone").and_then(Value::as_str).filter(|p| !p.is_empty() && p.len() <= 256).map(str::to_owned).ok_or_else(|| format!("{name} needs phone: a device id from phones-status.json"))
    };
    let job: Box<dyn FnOnce() -> Result<(), String> + Send> = match name {
        "push.phones_refresh" => Box::new(|| Ok(())),
        "push.phone_alerts" => {
            let on = args.get("on").and_then(Value::as_bool).ok_or("push.phone_alerts on is true or false")?;
            let phone = phone()?;
            let core = core.clone();
            Box::new(move || {
                // Off needs the phone's record (its key keeps it off under a new id). On never
                // does: a phone whose record is gone can always be switched back on.
                let device = device_record(&core, &phone)?;
                if !on && device.is_none() {
                    return Err(format!("no phone {phone} has a push record on this Mac"));
                }
                change_choices(|c| {
                    c.set_alerts(&phone, device.as_ref(), on);
                })
            })
        }
        "push.phone_allow" => {
            let phone = phone()?;
            Box::new(move || change_choices(|c| {
                c.allow(&phone);
            }))
        }
        "push.phone_remove" => {
            let phone = phone()?;
            let core = core.clone();
            Box::new(move || remove_phone(&core, &phone))
        }
        "push.phone_test" => {
            let phone = phone()?;
            {
                let mut tested = TESTED.lock().unwrap_or_else(|e| e.into_inner());
                let tested = tested.get_or_insert_with(HashMap::new);
                tested.retain(|_, at| at.elapsed() < TEST_GAP);
                if tested.contains_key(&phone) {
                    return Err("a test alert went to that phone a moment ago; try again in a few seconds".into());
                }
                tested.insert(phone.clone(), Instant::now());
            }
            let core = core.clone();
            Box::new(move || {
                test_phone(&core, &phone);
                Ok(())
            })
        }
        _ => return Err(format!("unknown command {name}")),
    };
    let name = name.to_owned();
    std::thread::Builder::new()
        .name("push-phones".into())
        .spawn(move || {
            let failed = job().err();
            if let Some(e) = &failed {
                tracing::warn!("{name}: {e}");
            }
            *COMMAND_ERROR.lock().unwrap_or_else(|p| p.into_inner()) =
                failed.map(|e| json!({ "command": name, "error": cut(&e, SHOWN_ERROR_MAX), "at_ms": now_ms() }));
            publish_phones(&core);
        })
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Removes a phone from this Mac's alerts: remembered in `phones.json` (so its record coming back
/// is ignored), and its record taken out of the devices document, with any other record carrying
/// its notify key. What its Live Activity last got from this Mac is taken back within a minute by
/// the activity sender, from the record as it last saw it (`vanished`).
fn remove_phone(core: &Core, phone: &str) -> Result<(), String> {
    let device = device_record(core, phone)?;
    change_choices(|c| c.remove(phone, device.as_ref(), now_ms()))?;
    let key = device.as_ref().and_then(|d| d.get("notify_key")).and_then(Value::as_str).map(phones::key_hash).unwrap_or_default();
    let same = |id: &str, d: &Value| id == phone || (!key.is_empty() && d.get("notify_key").and_then(Value::as_str).map(phones::key_hash).as_deref() == Some(key.as_str()));
    set_doc(core, DEVICES_DOC, None, |old| {
        let mut kept = old.as_object().cloned().unwrap_or_default();
        kept.retain(|id, d| !same(id, d));
        Value::Object(kept)
    })?;
    tracing::info!("push: removed phone {phone} from this Mac's alerts");
    Ok(())
}

/// "Send test": a harmless note to one phone, now, whoever is at a Mac. The result shows under
/// that phone in Settings (`LAST_TEST`, its error cut to `SHOWN_ERROR_MAX`) and counts toward its
/// status.
fn test_phone(core: &Arc<Core>, phone: &str) {
    let now = now_ms();
    let result = (|| -> Result<(), SendFail> {
        let device = device_record(core, phone)?.ok_or_else(|| "that phone has no push record on this Mac any more".to_owned())?;
        if let Some(why) = gated(&send_choices().0, phone, &device) {
            return Err(format!("not sent: {why}").into());
        }
        let name = core_name(core);
        let message = note_message(&name, "", "Test alert", &format!("From {name}'s Herdr Settings. Alerts from this Mac reach this phone."));
        let plain = serde_json::to_vec(&message).map_err(|e| e.to_string())?;
        let sent = send_note(config().as_ref(), &device, &message, &plain);
        record_health(core, phone, sent.clone().map_err(|e| e.kind));
        sent
    })();
    match &result {
        Ok(()) => tracing::info!("push: test alert to {phone} sent"),
        Err(e) => tracing::warn!("push: test alert to {phone}: {e}"),
    }
    let error = result.err().map(|e| cut(&e.msg, SHOWN_ERROR_MAX));
    *LAST_TEST.lock().unwrap_or_else(|e| e.into_inner()) = Some(json!({ "id": phone, "ok": error.is_none(), "at_ms": now, "error": error }));
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// When this Mac's keyboard or mouse was last used, ms since the epoch.
#[cfg(target_os = "macos")]
pub(crate) fn last_input_ms() -> Option<u64> {
    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGEventSourceSecondsSinceLastEventType(state: i32, event_type: u32) -> f64;
    }
    let idle = unsafe { CGEventSourceSecondsSinceLastEventType(0, u32::MAX) };
    Some(now_ms().saturating_sub((idle * 1000.0) as u64))
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn last_input_ms() -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use ml_kem::{Decapsulate, DecapsulationKey, KeyExport, MlKem1024};
    use p256::ecdsa::{VerifyingKey, signature::Verifier};
    use p256::pkcs8::EncodePrivateKey;

    #[test]
    fn health_is_kept_across_clones_of_one_core_and_not_for_another() {
        let mut kept: ForCore<u8, Vec<&str>> = ForCore::new();
        let core = Arc::new(1u8);
        kept.on(&core).get_or_insert_with(Vec::new).push("p1 ok");
        // Each call site holds its own clone of the core (`current_core`, `phone_command`).
        let (a, b) = (core.clone(), core.clone());
        kept.on(&a).get_or_insert_with(Vec::new).push("p2 failed");
        assert_eq!(kept.on(&b).as_deref(), Some(&["p1 ok", "p2 failed"][..]));
        // A reconnect is another core: it starts afresh, and the old one isn't taken back for
        // it even once dropped (its allocation is held, so the new one can't reuse its address).
        drop((core, a, b));
        let next = Arc::new(1u8);
        assert_eq!(kept.on(&next), &None);
        kept.on(&next).get_or_insert_with(Vec::new).push("p1 ok");
        assert_eq!(kept.on(&next.clone()).as_deref(), Some(&["p1 ok"][..]));
    }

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

    #[test]
    fn a_muted_terminal_is_never_pushed_and_a_snoozed_one_only_when_blocked() {
        let now = 1_800_000_000_000u64;
        let muted = json!({ "herdr.mute": "1" });
        for state in ["blocked", "done", "error"] {
            assert_eq!(held_back(&muted, state, now), Some("muted"), "{state}");
        }
        assert_eq!(held_back(&json!({ "herdr.mute": "" }), "done", now), None, "an emptied label is gone");
        let snoozed = json!({ "fleet.snooze": (now + 60_000).to_string() });
        assert_eq!(held_back(&snoozed, "done", now), Some("snoozed"));
        assert_eq!(held_back(&snoozed, "error", now), Some("snoozed"));
        assert_eq!(held_back(&snoozed, "blocked", now), None, "a blocked agent is never hidden");
        let over = json!({ "fleet.snooze": (now - 1).to_string() });
        assert_eq!(held_back(&over, "done", now), None, "the snooze ended");
        assert_eq!(held_back(&json!({ "fleet.snooze": "soon" }), "done", now), None);
        assert_eq!(held_back(&Value::Null, "done", now), None);
        // An agent standing by a herdr-ask pushes "done" with `ask`: never hidden by a snooze.
        let asking = json!({ "state": "done", "ask": "Where does it run?" });
        assert_eq!(held_back(&snoozed, held_state(&asking), now), None, "an ask is never hidden");
        assert_eq!(held_back(&muted, held_state(&asking), now), Some("muted"), "a mute still is");
        assert_eq!(held_back(&snoozed, held_state(&json!({ "state": "done" })), now), Some("snoozed"));
    }

    fn line(v: Value) -> String {
        v.to_string()
    }

    fn prompt(text: &str) -> String {
        line(json!({ "type": "user", "message": { "role": "user", "content": text } }))
    }

    fn reply(id: &str, blocks: Value) -> String {
        line(json!({ "type": "assistant", "message": { "id": id, "role": "assistant", "content": blocks } }))
    }

    fn tool_result() -> String {
        line(json!({ "type": "user", "message": { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "x", "content": "ok" }] } }))
    }

    #[test]
    fn the_final_answer_is_the_last_reply_of_the_turn() {
        let lines = [
            "{ not json".to_owned(),
            prompt("first question"),
            reply("m1", json!([{ "type": "text", "text": "old answer" }])),
            prompt("second question"),
            reply("m2", json!([{ "type": "text", "text": "Looking." }, { "type": "tool_use", "id": "x", "name": "Read", "input": {} }])),
            tool_result(),
            // One reply over two lines, one per content block.
            reply("m3", json!([{ "type": "text", "text": "All   done:\n\n- one" }])),
            reply("m3", json!([{ "type": "text", "text": "- two" }])),
            line(json!({ "type": "system", "subtype": "turn_duration" })),
            line(json!({ "type": "assistant", "isSidechain": true, "message": { "id": "s", "content": [{ "type": "text", "text": "a sub-agent" }] } })),
            String::new(),
        ]
        .join("\n");
        assert_eq!(last_answer(&lines).as_deref(), Some("All done: - one - two"));
    }

    #[test]
    fn a_last_line_that_does_not_parse_gives_no_answer() {
        let lines = [reply("m1", json!([{ "type": "text", "text": "an older answer" }])), "{\"type\":\"assistant\",\"mess".to_owned()].join("\n");
        assert_eq!(last_answer(&lines), None, "not the older answer: the fallback body is used");
    }

    #[test]
    fn a_turn_without_text_has_no_final_answer() {
        let lines = [
            reply("m1", json!([{ "type": "text", "text": "earlier turn" }])),
            prompt("do it"),
            reply("m2", json!([{ "type": "tool_use", "id": "x", "name": "Bash", "input": {} }])),
            tool_result(),
        ]
        .join("\n");
        assert_eq!(last_answer(&lines), None);
        assert_eq!(last_answer(""), None);
    }

    #[test]
    fn a_long_final_answer_is_cut_to_400_characters() {
        let long = "word ".repeat(200);
        let answer = last_answer(&reply("m1", json!([{ "type": "text", "text": long }]))).unwrap();
        assert_eq!(answer.chars().count(), 400);
        assert!(answer.ends_with("word…"));
        assert_eq!(cut("ab cd", 4), "ab…", "no space before the ellipsis");
        assert_eq!(cut("é".repeat(400).as_str(), 400).chars().count(), 400);
        assert_eq!(cut("é".repeat(401).as_str(), 400).chars().count(), 400);
    }

    #[test]
    fn the_tail_starts_at_a_whole_line() {
        let dir = std::env::temp_dir().join(format!("herdr-push-tail-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("t.jsonl");
        std::fs::write(&file, "aaaa\nbbbb\ncccc\n").unwrap();
        assert_eq!(read_tail(&file, 7).unwrap(), "cccc\n");
        assert_eq!(read_tail(&file, 100).unwrap(), "aaaa\nbbbb\ncccc\n");
        // A line still being written is left out.
        std::fs::write(&file, "aaaa\nbbbb\n{\"type\":\"assi").unwrap();
        assert_eq!(read_tail(&file, 100).unwrap(), "aaaa\nbbbb\n");
        assert_eq!(read_tail(&file, 12).unwrap(), "", "no whole line in the tail");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_transcript_is_found_from_the_session_record() {
        let home = std::env::temp_dir().join(format!("herdr-push-home-{}", std::process::id()));
        let projects = home.join(".claude/projects/-src-app-x");
        std::fs::create_dir_all(&projects).unwrap();
        std::fs::create_dir_all(home.join(".claude/sessions")).unwrap();
        std::fs::write(projects.join("abc-123.jsonl"), "").unwrap();
        std::fs::write(home.join(".claude/sessions/42.json"), json!({ "pid": 42, "sessionId": "abc-123", "cwd": "/src/app.x" }).to_string()).unwrap();
        let t = json!({ "foreground": { "pid": 42, "cwd": "/elsewhere" } });
        assert_eq!(transcript_of(&home, &t), Some(projects.join("abc-123.jsonl")));
        // This process's record, but its file is missing: no answer, not another file's.
        std::fs::write(home.join(".claude/sessions/45.json"), json!({ "pid": 45, "sessionId": "gone", "cwd": "/src/app.x" }).to_string()).unwrap();
        let claude = |pid: u64| json!({ "foreground": { "pid": pid, "name": "claude", "argv": ["claude", "--resume"], "cwd": "/src/app.x" } });
        assert_eq!(transcript_of(&home, &claude(45)), None);
        // Another process's record: the folder's one fresh transcript, but only for Claude Code.
        std::fs::write(home.join(".claude/sessions/43.json"), json!({ "pid": 7, "sessionId": "zzz", "cwd": "/src/app.x" }).to_string()).unwrap();
        assert_eq!(transcript_of(&home, &claude(43)), Some(projects.join("abc-123.jsonl")));
        assert_eq!(transcript_of(&home, &json!({ "foreground": { "pid": 43, "name": "vim", "argv": ["vim"], "cwd": "/src/app.x" } })), None, "not Claude Code");
        assert_eq!(transcript_of(&home, &json!({ "foreground": { "pid": 43, "cwd": "/src/app.x" } })), None, "can't tell what runs");
        // Two fresh transcripts in the folder: could be either session's.
        std::fs::write(projects.join("def-456.jsonl"), "").unwrap();
        assert_eq!(transcript_of(&home, &claude(43)), None, "ambiguous");
        std::fs::create_dir_all(projects.join("dir.jsonl")).unwrap();
        std::fs::remove_file(projects.join("def-456.jsonl")).unwrap();
        assert_eq!(transcript_of(&home, &claude(43)), Some(projects.join("abc-123.jsonl")), "a folder named .jsonl isn't a transcript");
        assert_eq!(session_transcript(&home, &json!({ "pid": 42, "sessionId": "../x", "cwd": "/" }), 42), None);
        assert_eq!(transcript_of(&home, &json!({ "foreground": { "pid": 44, "name": "claude", "cwd": "/nowhere" } })), None);
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn claude_code_is_told_by_its_program_name() {
        assert!(runs_claude(&json!({ "name": "claude" })));
        assert!(runs_claude(&json!({ "argv": ["/opt/homebrew/bin/claude", "-c"] })));
        assert!(runs_claude(&json!({ "name": "node", "argv": ["claude-code"] })));
        assert!(!runs_claude(&json!({ "name": "zsh", "argv": ["-zsh"] })));
        assert!(!runs_claude(&json!({ "name": "myclaude" })), "a word that merely contains it");
        assert!(!runs_claude(&json!({})));
    }

    #[test]
    fn project_folders_are_named_as_claude_code_names_them() {
        assert_eq!(project_dir("/Users/k/github/herdr-app.worktrees/push-more"), "-Users-k-github-herdr-app-worktrees-push-more");
        assert_eq!(project_dir("/tmp/é"), "-tmp--");
        let long = format!("/{}", "a".repeat(250));
        let dir = project_dir(&long);
        assert!(dir.starts_with(&format!("-{}-", "a".repeat(199))), "cut at 200, then the hash");
        assert!(dir.len() > 201 && dir[201..].chars().all(|c| c.is_ascii_alphanumeric()));
    }

    fn term(address: &str, status: Value, labels: Value) -> Value {
        json!({ "address": address, "state": "live", "status": status, "labels": labels })
    }

    #[test]
    fn done_counts_only_turns_nobody_has_seen() {
        let at = |status: &str, turn: u64, seen: Option<&str>| {
            let labels = seen.map_or(json!({}), |s| json!({ "herdr.seen": s }));
            json!({ "address": "t1", "state": "live", "status": { "state": status }, "turn": turn, "labels": labels })
        };
        let done = |t: Value| counts(&json!({ "terminals": [t] })).done;
        assert_eq!(done(at("done", 4, Some("4"))), 0, "looked at since it finished: idle, as in the window");
        assert_eq!(done(at("done", 4, Some("3"))), 1, "finished after the last look");
        assert_eq!(done(at("idle", 4, Some("3"))), 1, "the turn decides, not the core's word");
        assert_eq!(done(at("idle", 4, Some("4"))), 0);
        assert_eq!(done(at("done", 4, None)), 1, "no client shares herdr.seen: the core's word");
        assert_eq!(done(at("idle", 4, None)), 0);
        assert_eq!(done(at("done", 4, Some("junk"))), 1, "an unreadable label is no label");
        assert_eq!(done(at("working", 9, Some("1"))), 0, "working is working");
        assert_eq!(done(at("error", 9, Some("1"))), 0);
        assert_eq!(done(json!({ "address": "t2", "state": "live", "turn": 9, "labels": { "herdr.seen": "1" } })), 0, "not an agent");
    }

    #[test]
    fn counts_cover_live_terminals_local_and_remote() {
        let now = now_ms();
        let list = json!({ "terminals": [
            term("t1", json!({ "state": "blocked", "kind": "permission" }), json!({})),
            term("m2air/t2", json!({ "state": "working" }), json!({})),
            json!({ "address": "t3", "state": "live", "status": { "state": "working" }, "records": { "r1": { "state": "blocked" } }, "labels": {} }),
            term("t4", json!({ "state": "blocked" }), json!({ "herdr.mute": "1" })),
            term("t5", json!({ "state": "blocked" }), json!({ "fleet.snooze": (now + 600_000).to_string() })),
            term("studio/t6", json!({ "state": "done" }), json!({})),
            term("t7", json!("done"), json!({})),
            term("t8", json!({ "state": "idle" }), json!({})),
            json!({ "address": "t9", "state": "finished", "status": { "state": "working" } }),
        ]});
        // t1, t3 (a blocked sub-agent) and t5 (snoozed but blocked) need you; muted t4 doesn't.
        assert_eq!(counts(&list), Counts { needs_you: 3, working: 1, done: 2 });
        assert_eq!(counts(&json!({})), Counts::default());
        // What this Mac reports to the relay: only its own core's (m2air/t2 and studio/t6 are
        // reported by their own Macs, and the relay adds them up).
        assert_eq!(own_counts(&list), Counts { needs_you: 3, working: 0, done: 1 });
        assert_eq!(own_counts(&json!({})), Counts::default());
        let unaddressed = json!({ "terminals": [{ "state": "live", "status": { "state": "working" } }] });
        assert_eq!(own_counts(&unaddressed).working, 1, "no address: local");
        // By machine, for linked machines that don't report their own.
        let c = |needs_you, working, done| Counts { needs_you, working, done };
        assert_eq!(machine_counts(&list), vec![("m2air".to_owned(), c(0, 1, 0)), ("studio".to_owned(), c(0, 0, 1))]);
        assert_eq!(machine_counts(&json!({})), vec![]);
    }

    #[test]
    fn the_first_reporting_mac_also_reports_linked_machines_that_don_t_report_their_own() {
        let now = 10_000_000u64;
        let c = |needs_you, working, done| Counts { needs_you, working, done };
        let marker = |core: &str, alive_ms: u64| json!({ "core": core, "alive_ms": alive_ms });
        let tally = Tally {
            own: c(1, 0, 0),
            seen: c(4, 2, 1),
            machines: vec![("m2air".into(), c(1, 1, 0)), ("vps".into(), c(2, 0, 1)), ("studio".into(), c(0, 1, 0))],
        };
        // m2air reports its own; vps (a core without the app) and studio (app off: marker stale) don't.
        let read = |m: &str, doc: Value| (m.to_owned(), Some((doc, now)));
        let markers = vec![read("m2air", marker("m2air", now - 60_000)), read("studio", marker("studio", now - ALIVE_FOR_MS))];
        let first = summed_duty("fourteen", "p1", &markers);
        assert_eq!(first, Duty { reporting: HashSet::from(["m2air".to_owned()]), others: true });
        assert_eq!(report_counts(&tally, &first), c(3, 1, 1), "its own, vps's and studio's, not m2air's");
        let later = summed_duty("sixteen", "p1", &markers);
        assert!(!later.others, "m2air sorts first: it reports the others");
        assert_eq!(report_counts(&tally, &later), c(1, 0, 0), "only its own");
        assert!(summed_duty("m2air", "p1", &[read("studio", marker("m2air", now))]).others, "itself, seen through another core");
        assert!(summed_duty("x", "p1", &[read("a", json!({ "last_input_ms": now }))]).others, "not a marker");
        assert_eq!(report_counts(&Tally { own: c(u32::MAX, 0, 0), seen: c(0, 0, 0), machines: vec![("vps".into(), c(1, 0, 0))] }, &first).needs_you, u32::MAX, "saturates");
    }

    #[test]
    fn a_report_names_each_machine_it_covers_by_a_hash_of_its_core_id() {
        let c = |needs_you| Counts { needs_you, working: 0, done: 0 };
        assert_eq!(owner_id("deadbeef"), "592473926b74d55fd76c772198a9b53a");
        let tally = Tally { own: c(1), seen: c(31), machines: vec![("again".into(), c(2)), ("air".into(), c(4)), ("nameless".into(), c(8)), ("vps".into(), c(16))] };
        let list = json!({ "machines": [{ "name": "again", "id": "me" }, { "name": "air", "id": "a" }, { "name": "nameless" }, { "name": "vps", "id": "v" }] });
        let duty = Duty { reporting: HashSet::from(["air".to_owned()]), others: true };
        let split = split_counts(&tally, &duty, Some("me"), &machine_ids(&list)).unwrap();
        assert_eq!(split, Split { owner: owner_id("me"), own: c(9), others: vec![(owner_id("v"), c(16))] }, "itself under another name is counted once; air reports itself");
        let later = split_counts(&tally, &Duty { others: false, ..duty.clone() }, Some("me"), &machine_ids(&list)).unwrap();
        assert_eq!((later.own, later.others), (c(1), vec![]));
        assert_eq!(split_counts(&tally, &duty, None, &machine_ids(&list)), None, "no id of its own: one sum, as before");
        let body = relay_activity_body(c(25), 0, 5, false, true, Some(&split));
        assert_eq!(body["content_state"]["needsYou"], 9);
        assert_eq!(body["owner"], json!(owner_id("me")));
        assert_eq!(body["others"], json!([{ "owner": owner_id("v"), "needsYou": 16, "working": 0, "done": 0 }]));
        assert_eq!(relay_activity_body(c(25), 0, 5, false, false, Some(&split))["owner"], Value::Null, "unsummed: no owners");
    }

    #[test]
    fn a_mac_reports_another_s_agents_for_the_phones_that_mac_doesn_t_report_for() {
        let now = 10_000_000u64;
        let marker = |core: &str, phones: &[&str]| json!({ "core": core, "alive_ms": now - 60_000, "phones": phones });
        // m2air sums for p1 only (p2 is switched off there, or it has no record for it).
        let read = |doc: Value| vec![("m2air".to_owned(), Some((doc, now)))];
        let markers = read(marker("m2air", &["p1"]));
        let for_p1 = summed_duty("sixteen", "p1", &markers);
        assert!(!for_p1.others && for_p1.reporting.contains("m2air"), "m2air reports its own and the others' for p1");
        let for_p2 = summed_duty("sixteen", "p2", &markers);
        assert!(for_p2.others && for_p2.reporting.is_empty(), "nobody earlier reports for p2: sixteen reports m2air's agents too");
        // A Mac that stopped summing for every phone says so at once: covering none, not alive.
        let stopped = Marker::value("m2air", &BTreeSet::new(), now);
        assert_eq!(stopped["alive_ms"], 0);
        assert!(summed_duty("sixteen", "p1", &read(stopped)).others);
        // An older build's marker names no phones: it covers them all.
        assert!(!summed_duty("sixteen", "p2", &read(json!({ "core": "m2air", "alive_ms": now }))).others);
    }

    #[test]
    fn an_unreadable_marker_is_not_a_machine_that_doesn_t_report() {
        let now = 10_000_000u64;
        let one = Counts { needs_you: 1, working: 0, done: 0 };
        // An observer with no agents of its own, seeing the owner's one.
        let tally = Tally { own: Counts::default(), seen: one, machines: vec![("owner".into(), one)] };
        let connected = BTreeSet::from(["owner".to_owned()]);
        let mut markers = Markers::default();
        let mut count = |read: Option<Value>, at: u64| {
            let readings = markers.read("observer", &connected, at, |_| read.clone().ok_or_else(|| "no reply".to_owned()));
            report_counts(&tally, &summed_duty("observer", "p1", &readings))
        };
        assert_eq!(count(None, now), Counts::default(), "never read: it reports for itself");
        // The last good marker holds, judged as read, though it would be stale by now.
        let now = now + MARKER_RETRY_MS;
        let marker = json!({ "core": "owner", "alive_ms": now - ALIVE_FOR_MS + 1 });
        assert_eq!(count(Some(marker), now), Counts::default());
        assert_eq!(count(None, now + 60_000), Counts::default());
        // Read, and there's none (no app there): covered, also while the next reads fail.
        let now = now + 120_000;
        assert_eq!(count(Some(Value::Null), now), one);
        assert_eq!(count(None, now + ALIVE_FOR_MS - 1), one);
        assert_eq!(count(None, now + ALIVE_FOR_MS - 1 + MARKER_RETRY_MS), Counts::default(), "too long ago to go by");
    }

    #[test]
    fn only_connected_machines_agents_are_reported() {
        let c = |needs_you| Counts { needs_you, working: 0, done: 0 };
        let list = json!({ "machines": [{ "name": "vps", "state": "connected" }, { "name": "studio", "state": "unreachable" }, { "name": "air" }] });
        let connected = connected_machines(&list);
        assert_eq!(connected, BTreeSet::from(["vps".to_owned()]));
        let tally = Tally { own: c(1), seen: c(15), machines: vec![("air".into(), c(8)), ("studio".into(), c(4)), ("vps".into(), c(2))] };
        let now = reachable(&tally, &connected);
        assert_eq!(now.seen, c(3), "unsummed totals");
        assert_eq!(report_counts(&now, &Duty { reporting: HashSet::new(), others: true }), c(3), "summed: vps has no app, so it's covered");
    }

    #[test]
    fn only_a_failed_marker_read_is_retried_soon_and_not_every_round() {
        let connected = BTreeSet::from(["mac".to_owned(), "own".to_owned(), "vps".to_owned()]);
        let mut markers = Markers::default();
        let mut asked = |at: u64| {
            let mut asked = Vec::new();
            markers.read("own", &connected, at, |name| {
                asked.push(name.to_owned());
                if name == "vps" { Err("no reply".to_owned()) } else { Ok(Value::Null) }
            });
            asked
        };
        assert_eq!(asked(1_000), ["mac", "vps"]);
        assert_eq!(asked(1_000 + MARKER_RETRY_MS - 1), Vec::<String>::new(), "backed off");
        assert_eq!(asked(1_000 + MARKER_RETRY_MS), ["vps"], "only the failed one");
        assert_eq!(asked(1_000 + ELECTED_FOR.as_millis() as u64), ["mac", "vps"]);
    }

    #[test]
    fn a_marker_is_written_when_its_phones_change_and_every_5_minutes_while_it_covers_any() {
        let set = |ids: &[&str]| ids.iter().map(|s| (*s).to_owned()).collect::<BTreeSet<String>>();
        let mut m = Marker::default();
        assert!(!m.due(&set(&[]), 1_000), "never covering any: nothing to say");
        assert!(m.due(&set(&["p1"]), 1_000));
        m.wrote(&set(&["p1"]), true, 1_000);
        assert!(!m.due(&set(&["p1"]), 1_000 + ALIVE_EVERY_MS - 1));
        assert!(m.due(&set(&["p1"]), 1_000 + ALIVE_EVERY_MS), "said again before it goes stale");
        assert!(m.due(&set(&["p1", "p2"]), 2_000), "a phone more: at once");
        assert!(m.due(&set(&[]), 2_000), "stopped: at once, not ALIVE_FOR_MS later");
        m.wrote(&set(&[]), false, 2_000);
        assert!(!m.due(&set(&[]), 2_000 + 59_999), "a failed write waits a minute");
        assert!(m.due(&set(&[]), 2_000 + 60_000));
        m.wrote(&set(&[]), true, 70_000);
        assert!(!m.due(&set(&[]), 70_000 + ALIVE_EVERY_MS * 3), "said so: nothing more");
        let doc = Marker::value("studio", &set(&["p2", "p1"]), 5);
        assert_eq!(doc, json!({ "core": "studio", "alive_ms": 5, "phones": ["p1", "p2"] }));
        assert!(ALIVE_EVERY_MS < ALIVE_FOR_MS);
    }

    #[test]
    fn a_removed_phone_s_live_activity_is_taken_back_from_its_last_record() {
        let d = |key: &str| json!({ "name": "iPhone", "notify_key": key, "activity_token": "ab" });
        let last: HashMap<String, Value> = HashMap::from([("p1".to_owned(), d("K1")), ("p2".to_owned(), d("K2")), ("p3".to_owned(), d("K3"))]);
        let mut choices = Choices::default();
        choices.remove("p1", Some(&d("K1")), 1);
        // p1 was removed (record deleted at once); p2 unregistered itself; p3 is still there.
        let devices = json!({ "p3": d("K3") });
        let gone = vanished(&last, devices.as_object().unwrap(), &choices);
        assert_eq!(gone.len(), 1);
        assert_eq!((gone[0].0, gone[0].1, gone[0].2), ("p1", &d("K1"), "it was removed from this Mac's alerts"));
        assert!(vanished(&last, devices.as_object().unwrap(), &Choices::default()).is_empty(), "a phone that left by itself: another Mac's activity is left alone");
        assert!(vanished(&last, devices.as_object().unwrap(), &Choices::closed()).is_empty(), "phones.json unreadable: nothing is taken back");
    }

    #[test]
    fn a_herdr_ask_needs_you_while_it_stands() {
        let at = |status: &str, turn: u64, ask: &str, muted: bool| {
            let mut labels = json!({ "fleet.ask": ask });
            if muted {
                labels["herdr.mute"] = json!("1");
            }
            counts(&json!({ "terminals": [{ "address": "t1", "state": "live", "status": { "state": status }, "turn": turn, "labels": labels }] }))
        };
        assert_eq!(at("done", 7, "7|100|decide|Merge it?", false), Counts { needs_you: 1, working: 0, done: 0 }, "asked on this turn: needs you, not done");
        assert_eq!(at("idle", 7, "7|100|action|Run it", false).needs_you, 1);
        assert_eq!(at("done", 8, "7|100|decide|Merge it?", false), Counts { needs_you: 0, working: 0, done: 1 }, "a reply moved the turn: the ask is over");
        assert_eq!(at("working", 7, "7|100|decide|Merge it?", false), Counts { needs_you: 0, working: 1, done: 0 }, "at work again");
        assert_eq!(at("done", 7, "7|100|decide|Merge it?", true).needs_you, 0, "muted never needs you");
        let shell = json!({ "address": "t1", "state": "live", "status": null, "reported": false, "turn": 0, "labels": { "fleet.ask": "0|100|action|Run it" } });
        assert_eq!(counts(&json!({ "terminals": [shell] })), Counts::default(), "no status: the ask could never end");
    }

    #[test]
    fn activity_updates_go_on_change_at_most_every_2_minutes_unless_more_need_you() {
        let c = |needs_you, working, done| Counts { needs_you, working, done };
        let at = 1_000_000u64;
        assert_eq!(next(None, c(0, 1, 0), at, None), Next::Send { priority: 5 }, "a new activity gets the counts; only working is no news");
        assert_eq!(next(None, c(1, 0, 0), at, None), Next::Send { priority: 10 });
        let last = Sent { counts: c(1, 2, 0), at_ms: at, ended: false, split: None };
        assert_eq!(next(Some(&last), c(1, 1, 1), at + 5_000, None), Next::At(at + 120_000), "too soon");
        assert_eq!(next(Some(&last), c(1, 1, 1), at + 120_000, None), Next::Send { priority: 10 }, "one more done is news");
        assert_eq!(next(Some(&last), c(1, 3, 0), at + 120_000, None), Next::Send { priority: 5 }, "working churn isn't");
        assert_eq!(next(Some(&last), c(2, 1, 0), at + 5_000, None), Next::Send { priority: 10 }, "more need you: at once");
        assert_eq!(next(Some(&last), c(0, 3, 0), at + 5_000, None), Next::Send { priority: 10 }, "nobody needs you any more: at once");
        let two = Sent { counts: c(2, 1, 0), at_ms: at, ended: false, split: None };
        assert_eq!(next(Some(&two), c(1, 2, 0), at + 5_000, None), Next::At(at + 120_000), "fewer, but someone still does: waits");
        assert_eq!(next(Some(&two), c(1, 2, 0), at + 120_000, None), Next::Send { priority: 5 }, "and isn't news");
    }

    #[test]
    fn unchanged_counts_are_sent_again_every_10_minutes_unless_zero() {
        let c = |needs_you, working, done| Counts { needs_you, working, done };
        let at = 1_000_000u64;
        let last = Sent { counts: c(1, 2, 0), at_ms: at, ended: false, split: None };
        assert_eq!(next(Some(&last), c(1, 2, 0), at + 5, None), Next::At(at + 600_000), "unchanged: wake for the refresh");
        assert_eq!(next(Some(&last), c(1, 2, 0), at + 599_999, None), Next::At(at + 600_000));
        assert_eq!(next(Some(&last), c(1, 2, 0), at + 600_000, None), Next::Send { priority: 5 }, "refreshed at priority 5");
        assert_eq!(next(Some(&last), c(1, 2, 0), at + 3_600_000, None), Next::Send { priority: 5 }, "however late");
        let zeros = Sent { counts: c(0, 0, 0), at_ms: at, ended: false, split: None };
        assert_eq!(next(Some(&zeros), c(0, 0, 0), at + 600_000, None), Next::Nothing, "zeros aren't refreshed: they end");
        let (_, body) = activity_request("x", c(1, 2, 0), at + 600_000, 5, false);
        assert_eq!(body["aps"]["stale-date"], json!((at + 600_000) / 1000 + ACTIVITY_STALE_S), "a fresh stale-date");
    }

    #[test]
    fn an_activity_with_nothing_to_show_for_two_minutes_is_ended_once() {
        let zero = Counts::default();
        let at = 1_000_000u64;
        let last = Sent { counts: Counts { needs_you: 0, working: 1, done: 0 }, at_ms: at, ended: false, split: None };
        let since = Some(at + 10_000);
        // The zeros go out as an update first (after the gap), then the end is due 2 min on.
        assert_eq!(next(Some(&last), zero, at + 10_000, since), Next::At(at + 120_000));
        assert_eq!(next(Some(&last), zero, at + 120_000, since), Next::Send { priority: 5 });
        let zeros = Sent { counts: zero, at_ms: at + 120_000, ended: false, split: None };
        assert_eq!(next(Some(&zeros), zero, at + 125_000, since), Next::At(at + 130_000), "wake when it's due");
        assert_eq!(next(Some(&zeros), zero, at + 130_000, since), Next::End);
        assert_eq!(next(None, zero, at + 130_000, since), Next::End, "a new token with nothing to show");
        let ended = Sent { counts: zero, at_ms: at + 130_000, ended: true, split: None };
        assert_eq!(next(Some(&ended), zero, at + 900_000, since), Next::Nothing, "nothing more to that token");
        assert_eq!(next(Some(&ended), Counts { needs_you: 1, working: 0, done: 0 }, at + 900_000, None), Next::Nothing, "not even when agents come back");
        assert_eq!(next(Some(&zeros), Counts { needs_you: 0, working: 0, done: 1 }, at + 240_000, None), Next::Send { priority: 10 }, "something to show again: no end");
    }

    #[test]
    fn an_activity_end_is_built_for_activitykit() {
        let (headers, body) = activity_request("com.example.herdr", Counts::default(), 1_797_000_000_123, 5, true);
        assert_eq!(headers[1], ("apns-push-type", "liveactivity".to_owned()));
        assert_eq!(headers[3], ("apns-expiration", "1797000900".to_owned()), "15 minutes");
        assert_eq!(body, json!({ "aps": {
            "timestamp": 1_797_000_000u64,
            "event": "end",
            "content-state": { "needsYou": 0, "working": 0, "done": 0, "top": null, "updatedMs": 1_797_000_000_123u64 },
            "dismissal-date": 1_797_000_060u64,
        }}));
    }

    #[test]
    fn a_live_activity_update_is_built_for_activitykit() {
        let (headers, body) = activity_request("com.example.herdr", Counts { needs_you: 2, working: 5, done: 1 }, 1_797_000_000_123, 10, false);
        assert_eq!(headers, vec![
            ("apns-topic", "com.example.herdr.push-type.liveactivity".to_owned()),
            ("apns-push-type", "liveactivity".to_owned()),
            ("apns-priority", "10".to_owned()),
            ("apns-expiration", "1797000900".to_owned()),
        ]);
        assert_eq!(body, json!({ "aps": {
            "timestamp": 1_797_000_000u64,
            "event": "update",
            "content-state": { "needsYou": 2, "working": 5, "done": 1, "top": null, "updatedMs": 1_797_000_000_123u64 },
            "stale-date": 1_797_000_900u64,
        }}));
        assert_eq!(activity_request("x", Counts::default(), 0, 5, false).0[2], ("apns-priority", "5".to_owned()));
    }

    #[test]
    fn apns_answers_decide_whether_a_token_is_tried_again() {
        assert_eq!(outcome(&Ok((200, String::new())), true), Outcome::Delivered);
        assert_eq!(outcome(&Ok((410, r#"{"reason":"Unregistered"}"#.into())), true), Outcome::Dead, "the activity ended");
        assert_eq!(outcome(&Ok((400, r#"{"reason":"BadDeviceToken"}"#.into())), false), Outcome::Dead);
        let setup = Outcome::Retry { ms: ACTIVITY_SETUP_RETRY_MS };
        let not_for_topic = Ok((400, r#"{"reason":"DeviceTokenNotForTopic"}"#.into()));
        assert_eq!(outcome(&not_for_topic, true), Outcome::Dead, "the phone's own topic: another app's token");
        assert_eq!(outcome(&not_for_topic, false), setup, "this Mac's push.json topic: maybe its typo, so every token is kept");
        assert_eq!(outcome(&Ok((400, r#"{"reason":"BadTopic"}"#.into())), true), setup, "this Mac's setup, not the token: slowly");
        assert_eq!(outcome(&Ok((400, r#"{"reason":"TopicDisallowed"}"#.into())), true), setup);
        let gap = Outcome::Retry { ms: ACTIVITY_RETRY_MS };
        assert_eq!(outcome(&Ok((400, r#"{"reason":"BadPriority"}"#.into())), true), gap, "our mistake, not the token's");
        assert_eq!(outcome(&Ok((400, "not json".into())), true), gap);
        assert_eq!(outcome(&Ok((503, String::new())), true), gap);
        assert_eq!(outcome(&Ok((429, String::new())), true), gap);
        assert_eq!(outcome(&Err("curl: (28) timed out".into()), true), gap, "no answer");
    }

    #[test]
    fn a_failed_push_is_tried_again_after_the_gap_and_an_end_until_delivered() {
        let zero = Counts::default();
        let at = 1_000_000u64;
        let since = Some(at);
        // The end push failed at +130 s: not ended, tried again 30 s later.
        let zeros = Sent { counts: zero, at_ms: at, ended: false, split: None };
        assert_eq!(next_try(Some(&zeros), Some(at + 160_000), zero, None, at + 140_000, since, false), Next::At(at + 160_000));
        assert_eq!(next_try(Some(&zeros), Some(at + 160_000), zero, None, at + 160_000, since, false), Next::End);
        // An update that failed goes again after the gap, even when more agents need you.
        let one = Counts { needs_you: 1, working: 0, done: 0 };
        assert_eq!(next_try(None, Some(at + 30_000), one, None, at + 1_000, None, false), Next::At(at + 30_000));
        assert_eq!(next_try(None, Some(at + 30_000), one, None, at + 30_000, None, false), Next::Send { priority: 10 });
        // A setup problem waits its longer time, not the 30 s gap.
        let later = at + ACTIVITY_SETUP_RETRY_MS;
        assert_eq!(next_try(None, Some(later), one, None, at + 30_000, None, false), Next::At(later));
        // Once it's past, it sends again (urgently, as someone needs you).
        assert_eq!(next_try(None, Some(later), one, None, later + 1, None, false), Next::Send { priority: 10 });
        assert_eq!(next_try(None, None, one, None, at, None, false), Next::Send { priority: 10 }, "no failure: as before");
        // Through the relay the same wait applies.
        assert_eq!(next_try(None, Some(at + 30_000), one, None, at + 1_000, None, true), Next::At(at + 30_000));
    }

    #[test]
    fn through_the_relay_a_mac_reports_its_own_counts_on_change_and_every_3_minutes_and_never_ends() {
        let c = |needs_you, working, done| Counts { needs_you, working, done };
        let at = 1_000_000u64;
        let zero = Counts::default();
        assert_eq!(next_try(None, None, zero, None, at, Some(at), true), Next::Send { priority: 5 }, "a first report, even of zeros (the relay may hold older counts)");
        let last = Sent { counts: c(1, 2, 0), at_ms: at, ended: false, split: None };
        assert_eq!(next_summed(Some(&last), c(1, 2, 0), at + 5), Next::At(at + ACTIVITY_HEARTBEAT_MS), "unchanged: wake for the heartbeat");
        assert_eq!(next_summed(Some(&last), c(1, 2, 0), at + ACTIVITY_HEARTBEAT_MS), Next::Send { priority: 5 }, "the heartbeat");
        assert_eq!(next_summed(Some(&last), c(2, 2, 0), at + 5), Next::Send { priority: 10 }, "more need you: at once");
        assert_eq!(next_summed(Some(&last), c(1, 3, 0), at + 5), Next::At(at + ACTIVITY_GAP_MS), "other changes wait the gap");
        assert_eq!(next_summed(Some(&last), c(0, 3, 0), at + 5), Next::Send { priority: 10 }, "nobody needs you any more: at once");
        assert_eq!(next(Some(&last), c(0, 0, 0), at + 5, Some(at + 5)), Next::Send { priority: 10 }, "all quiet too, before the end");
        let zeros = Sent { counts: zero, at_ms: at, ended: false, split: None };
        for later in [at + 5, at + ACTIVITY_END_MS, at + 3_600_000] {
            assert_eq!(next_try(Some(&zeros), None, zero, None, later, Some(at), true), Next::Nothing, "zeros: no heartbeat and no end (the relay ends it)");
        }
        assert!(ACTIVITY_HEARTBEAT_MS * 3 < 10 * 60 * 1000, "three heartbeats fit in the relay's 10 minutes");
    }

    #[test]
    fn a_split_that_changes_under_an_unchanged_total_is_reported_too() {
        let c = |needs_you, working| Counts { needs_you, working, done: 0 };
        let at = 1_000_000u64;
        let split = |own: Counts, other: Counts| Split { owner: "me".into(), own, others: vec![("vps".into(), other)] };
        let last = Sent { counts: c(1, 1), split: Some(split(c(0, 1), c(1, 0))), at_ms: at, ended: false };
        let go = |now: Split, later: u64| next_try(Some(&last), None, c(1, 1), Some(&now), at + later, None, true);
        assert_eq!(go(split(c(0, 1), c(1, 0)), 5), Next::At(at + ACTIVITY_HEARTBEAT_MS), "nothing changed");
        assert_eq!(go(split(c(1, 0), c(0, 1)), 5), Next::Send { priority: 10 }, "this Mac's agent needs you now");
        // Working moved from this Mac to the machine it names.
        assert_eq!(go(split(c(0, 0), c(1, 1)), 5), Next::At(at + ACTIVITY_GAP_MS), "other changes wait the gap");
        assert_eq!(go(split(c(0, 0), c(1, 1)), ACTIVITY_GAP_MS), Next::Send { priority: 5 });
        let mine = Sent { split: Some(split(c(1, 0), c(0, 1))), ..last.clone() };
        assert_eq!(next_split(Next::Nothing, Some(&mine), Some(&split(c(0, 1), c(1, 0))), at + 5), Next::Send { priority: 10 }, "a named machine's agent needs you now");
    }

    #[test]
    fn the_mac_with_the_first_core_name_sends_live_activity_updates() {
        let now = 10_000_000u64;
        let alive = |core: &str| json!({ "core": core, "alive_ms": now - 60_000, "last_input_ms": 1 });
        assert!(sends_activity("m2air", "p1", &[], now), "alone");
        assert!(sends_activity("m2air", "p1", &[alive("studio"), alive("sixteen")], now));
        assert!(!sends_activity("sixteen", "p1", &[alive("m2air")], now), "an older build, electing for every phone");
        assert!(sends_activity("sixteen", "p1", &[json!({ "core": "m2air", "alive_ms": now - ALIVE_FOR_MS })], now), "m2air's Herdr stopped");
        assert!(sends_activity("sixteen", "p1", &[json!({ "last_input_ms": now })], now), "an older Herdr that sends no activity");
        assert!(sends_activity("m2air", "p1", &[alive("m2air")], now), "itself, seen through another core");
    }

    #[test]
    fn one_phone_under_two_device_ids_has_one_sender() {
        let now = 10_000_000u64;
        // Two cores know the phone as p1 and p9; both name it by its activity token.
        let phone = phone_key("abcd");
        assert_eq!(phone, phone_key("abcd"));
        let electing = |core: &str| json!({ "core": core, "alive_ms": now - 60_000, "phones": [phone.clone()] });
        let docs = [electing("m2air"), electing("sixteen")];
        let elected = ["m2air", "sixteen"].iter().filter(|own| sends_activity(own, &phone, &docs, now)).count();
        assert_eq!(elected, 1);
        assert!(sends_activity("m2air", &phone, &docs, now));
        let summed: Vec<(String, Reading)> = vec![("m2air".into(), Some((electing("m2air"), now)))];
        assert!(!summed_duty("sixteen", &phone, &summed).others);
        assert!(summed_duty("sixteen", &phone_key("ffff"), &summed).others);
    }

    #[test]
    fn each_phone_has_its_own_unsummed_election() {
        let now = 10_000_000u64;
        let electing = |core: &str, phones: &[&str]| json!({ "core": core, "alive_ms": now - 60_000, "phones": phones });
        // m2air sends p1 unsummed; p2 is summed there, so it isn't in p2's election.
        let docs = [electing("m2air", &["p1"])];
        assert!(!sends_activity("sixteen", "p1", &docs, now), "m2air sends p1's");
        assert!(sends_activity("sixteen", "p2", &docs, now), "nobody earlier sends p2's: sixteen does");
        // m2air stopped electing for every phone: not alive.
        assert!(sends_activity("sixteen", "p1", &[Marker::value("m2air", &BTreeSet::new(), now)], now));
    }

    #[test]
    fn curl_config_carries_token_and_body_off_the_command_line() {
        let body = r#"{"aps":{"alert":{"title":"Herdr"}},"h":{"box":"a\\b"}}"#;
        let config = curl_config("api.push.apple.com", "abcd12", "eyJ.eyJ.sig-_", &[("apns-topic", "dev.example.herdr"), ("apns-priority", "10")], body).unwrap();
        assert_eq!(config, concat!(
            "url = \"https://api.push.apple.com/3/device/abcd12\"\n",
            "header = \"authorization: bearer eyJ.eyJ.sig-_\"\n",
            "header = \"apns-topic: dev.example.herdr\"\n",
            "header = \"apns-priority: 10\"\n",
            "data-raw = \"{\\\"aps\\\":{\\\"alert\\\":{\\\"title\\\":\\\"Herdr\\\"}},\\\"h\\\":{\\\"box\\\":\\\"a\\\\\\\\b\\\"}}\"\n",
        ));
    }

    #[test]
    fn curl_config_refuses_values_that_could_add_options() {
        for topic in ["dev.x\"\nurl = \"https://evil", "dev x", "dev.x\n", ""] {
            assert!(curl_config("h", "ab", "tok", &[("apns-topic", topic)], "{}").is_err(), "{topic:?}");
        }
        assert!(curl_config("h", "ab", "tok\"\nx", &[], "{}").is_err());
        assert!(apns_post("h", "not-hex", "tok", &[], "{}").is_err());
    }

    fn direct_config() -> Config {
        let keys = HashMap::from([("production".to_owned(), KeyConfig { key_id: "K".into(), p8: "AuthKey_K.p8".into() })]);
        Config { team: "T".into(), topic: "com.example.herdr".into(), keys, relay_hosts: vec!["relay.example.dev".into()] }
    }

    const SEND_TOKEN: &str = "AbCdEfGhIjKlMnOpQrStUvWxYz0123456789-_abcde";

    #[test]
    fn a_relay_alert_carries_only_the_sealed_message_category_and_thread() {
        let payload = json!({
            "aps": { "alert": { "title": "Herdr", "body": "An agent needs you" }, "mutable-content": 1, "category": "HERDR_PERMISSION", "sound": "default", "thread-id": "studio/t7" },
            "h": { "v": 1, "ct": "Q1Q=", "box": "Qk9Y" },
        });
        assert_eq!(relay_alert_body(&payload, "HERDR_PERMISSION").to_string(), r#"{"kind":"alert","sealed":{"v":1,"ct":"Q1Q=","box":"Qk9Y"},"category":"HERDR_PERMISSION","thread":"studio.t7","priority":10}"#);
        assert_eq!(payload["aps"]["thread-id"], json!("studio/t7"), "APNs keeps its own thread id");
        let note = note_payload(&note_message("studio", "m2air/t3", "Review", "x"), b"ct", b"box");
        assert_eq!(relay_alert_body(&note, ""), json!({ "kind": "alert", "sealed": { "v": 1, "ct": "Y3Q=", "box": "Ym94" }, "category": "", "thread": "m2air.t3", "priority": 10 }), "a note: no buttons");
        assert_eq!(relay_thread("studio/t5x"), "studio.t5x");
        assert_eq!(relay_thread("studio/twenty7/t9"), "studio.twenty7.t9");
        assert_eq!(relay_thread("my mac é/t_1-2"), "my.mac...t_1-2", "spaces and non-ASCII too");
        assert_eq!(relay_thread(&format!("{}/t1", "é".repeat(70))), ".".repeat(64), "cut at 64");
        assert_eq!(relay_thread(""), "");
        let long = json!({ "aps": { "thread-id": "c".repeat(100) }, "h": {} });
        assert_eq!(relay_alert_body(&long, "")["thread"].as_str().unwrap().len(), 64);
    }

    #[test]
    fn a_relay_activity_body_is_built_in_the_relay_s_words() {
        let update = relay_activity_body(Counts { needs_you: 2, working: 5, done: 1 }, 1_797_000_000_123, 10, false, true, None);
        assert_eq!(update.to_string(), r#"{"kind":"activity","event":"update","content_state":{"needsYou":2,"working":5,"done":1,"top":null,"updatedMs":1797000000123},"stale_date":1797000900,"priority":10,"scope":"mac"}"#);
        let zeros = relay_activity_body(Counts::default(), 1_797_000_000_123, 5, true, true, None);
        assert_eq!(zeros, json!({
            "kind": "activity", "event": "update",
            "content_state": { "needsYou": 0, "working": 0, "done": 0, "top": null, "updatedMs": 1_797_000_000_123u64 },
            "stale_date": 1_797_000_900u64, "priority": 5, "scope": "mac",
        }), "zeros are a report too, never an end: the relay ends the activity");
        let many = relay_activity_body(Counts { needs_you: 20_000, working: 0, done: 0 }, 0, 5, false, true, None);
        assert_eq!(many["content_state"]["needsYou"], json!(SUMMED_COUNT_MAX), "one Mac's counts, capped as the relay caps them");
        // Unsummed (the election's totals), as before summing: no scope, and it can end.
        let unsummed = relay_activity_body(Counts { needs_you: 2, working: 5, done: 1 }, 1_797_000_000_123, 10, false, false, None);
        assert_eq!(unsummed.to_string(), r#"{"kind":"activity","event":"update","content_state":{"needsYou":2,"working":5,"done":1,"top":null,"updatedMs":1797000000123},"stale_date":1797000900,"priority":10}"#);
        let end = relay_activity_body(Counts::default(), 1_797_000_000_123, 5, true, false, None);
        assert_eq!(end, json!({
            "kind": "activity", "event": "end",
            "content_state": { "needsYou": 0, "working": 0, "done": 0, "top": null, "updatedMs": 1_797_000_000_123u64 },
            "stale_date": 1_797_000_900u64, "dismissal_date": 1_797_000_060u64, "priority": 5,
        }));
        let many = relay_activity_body(Counts { needs_you: 20_000, working: 0, done: 0 }, 0, 5, false, false, None);
        assert_eq!(many["content_state"]["needsYou"], json!(10_000), "within the relay's range");
    }

    #[test]
    fn the_send_token_only_goes_to_the_fork_s_relay_or_a_listed_host() {
        assert_eq!(relay_base("https://kelpie-push.kfiducia.workers.dev", &[]), Ok("https://kelpie-push.kfiducia.workers.dev".into()));
        assert_eq!(relay_base("https://herdr-push.kfiducia.workers.dev", &[]), Ok("https://herdr-push.kfiducia.workers.dev".into()));
        assert_eq!(relay_base("https://Kelpie-Push.KFiducia.workers.dev/", &[]), Ok("https://kelpie-push.kfiducia.workers.dev".into()));
        assert_eq!(relay_base("https://Herdr-Push.KFIDUCIA.workers.dev/", &[]), Ok("https://herdr-push.kfiducia.workers.dev".into()));
        let listed = vec!["relay.example.dev".to_owned(), "kelpie-push.someone.workers.dev".to_owned()];
        assert_eq!(relay_base("https://relay.example.dev", &listed), Ok("https://relay.example.dev".into()));
        assert_eq!(relay_base("https://Kelpie-Push.Someone.workers.dev/", &listed), Ok("https://kelpie-push.someone.workers.dev".into()), "another account's relay, listed in push.json");
        // The same worker names on any other Cloudflare account: not without push.json.
        for other in ["https://kelpie-push.kf.workers.dev", "https://herdr-push.kf.workers.dev", "https://kelpie-push.someone.workers.dev", "https://herdr-push.evil.workers.dev"] {
            assert!(relay_base(other, &[]).is_err(), "{other:?}");
        }
        assert!(relay_base("https://herdr-push.evil.workers.dev", &listed).is_err(), "only the listed account");
        for bad in [
            "http://kelpie-push.kfiducia.workers.dev",
            "http://herdr-push.kfiducia.workers.dev",
            "http://relay.example.dev",
            "https://kelpie-push.kfiducia.workers.dev:8443",
            "https://kelpie-push.kfiducia.workers.dev/v1",
            "https://kelpie-push.kfiducia.workers.dev.evil.com",
            "https://evil.kelpie-push.kfiducia.workers.dev",
            "https://kelpie-push.kfiducia.workers.dev.",
            "https://kfiducia.workers.dev",
            "https://evil.kfiducia.workers.dev",
            "https://kelpie-push.kfiducia.evil.workers.dev",
            "https://user@kelpie-push.kfiducia.workers.dev",
            "https://kelpie-push%2ekfiducia.workers.dev",
            "https://kelpie%2Dpush.kfiducia.workers.dev",
            "https://xn--klpie-push-g7a.kfiducia.workers.dev",
            "https://kelpie-push.xn--kfiduca-v4a.workers.dev",
            "https://[::1]",
            "https://[2606:4700::1]/",
            "https://kelpie-push.kfiducia.workers.dev\\@evil.com",
            "https://evil.com\\kelpie-push.kfiducia.workers.dev",
            "https://kelpie-push.kfiducia.workers.dev\\",
            "http://herdr-push.kf.workers.dev",
            "https://evil.example.com",
            "https://workers.dev",
            "https://evil.workers.dev",
            "https://herdr-push.workers.dev",
            "https://herdr-push.a.evil.workers.dev",
            "https://evil.herdr-push.kf.workers.dev",
            "http://kelpie-push.kf.workers.dev",
            "https://kelpie-push.workers.dev",
            "https://kelpie-push..workers.dev",
            "https://kelpie-push.a.b.workers.dev",
            "https://evilkelpie-push.x.workers.dev",
            "https://evil.kelpie-push.kf.workers.dev",
            "https://kelpie-push.kf.workers.dev.evil.com",
            "https://kelpie-push.kf.workers.dev:8443",
            "https://kelpie-push.kf.workers.dev/v1",
            "https://kelpie.kf.workers.dev",
            "https://.workers.dev",
            "https://evil.com/.workers.dev",
            "https://evil.com?.workers.dev",
            "https://evil.com#.workers.dev",
            "https://user@evil.com@x.workers.dev",
            "https://x.workers.dev:8443",
            "https://x.workers.dev/v1",
            "https://x.workers.dev.evil.com",
            "https://x..workers.dev",
            "https://x.workers.dev\"\nurl = \"https://evil",
            "",
        ] {
            assert!(relay_base(bad, &listed).is_err(), "{bad:?}");
        }
        assert!(send_token_ok(SEND_TOKEN));
        for bad in ["", "short", "tok\"\nurl = x-aaaaaaaaaaaaaaa", "has space aaaaaaaaaaaaa", "plus+slash/aaaaaaaaaaaaa"] {
            assert!(!send_token_ok(bad), "{bad:?}");
        }
    }

    #[test]
    fn a_phone_with_a_relay_entry_goes_through_the_relay_else_apns_with_push_json() {
        let config = direct_config();
        let relay = json!({ "token": "abcd", "relay": { "url": "https://kelpie-push.kfiducia.workers.dev", "send_token": SEND_TOKEN } });
        let through = Route::Relay { url: "https://kelpie-push.kfiducia.workers.dev".into(), send_token: SEND_TOKEN.into() };
        assert_eq!(route(&relay, Some(&config)), Ok(through.clone()), "the relay first, even with keys");
        assert_eq!(route(&relay, None), Ok(through), "no push.json needed");
        let plain = json!({ "token": "abcd" });
        assert_eq!(route(&plain, Some(&config)), Ok(Route::Direct(&config)));
        assert!(route(&plain, None).is_err(), "neither");
        let elsewhere = json!({ "token": "abcd", "relay": { "url": "https://evil.example.com", "send_token": SEND_TOKEN } });
        assert_eq!(route(&elsewhere, Some(&config)), Ok(Route::Direct(&config)), "a bad relay entry: APNs, and the token stays here");
        assert!(route(&elsewhere, None).is_err());
        let other_account = json!({ "token": "abcd", "relay": { "url": "https://kelpie-push.someone.workers.dev", "send_token": SEND_TOKEN } });
        assert_eq!(route(&other_account, Some(&config)), Ok(Route::Direct(&config)), "the relay's name on another account: APNs");
        assert!(route(&other_account, None).is_err());
        let listed = json!({ "relay": { "url": "https://relay.example.dev", "send_token": SEND_TOKEN } });
        assert!(matches!(route(&listed, Some(&config)), Ok(Route::Relay { .. })), "push.json's relay_hosts");
        assert!(route(&listed, None).is_err(), "no push.json, no extra hosts");
        let tokenless = json!({ "relay": { "url": "https://kelpie-push.kfiducia.workers.dev" } });
        assert!(route(&tokenless, None).is_err());
        assert_eq!(route(&json!({ "relay": null }), Some(&config)), Ok(Route::Direct(&config)));
    }

    #[test]
    fn a_push_json_with_only_relay_hosts_trusts_them_but_never_routes_to_apns() {
        let config: Config = serde_json::from_str(r#"{"relay_hosts": ["kelpie-push.me.workers.dev"]}"#).unwrap();
        assert_eq!(config.relay_hosts, vec!["kelpie-push.me.workers.dev".to_owned()]);
        assert!(!config.has_apns());
        assert!(direct_config().has_apns());
        let mine = json!({ "token": "abcd", "relay": { "url": "https://kelpie-push.me.workers.dev", "send_token": SEND_TOKEN } });
        assert_eq!(route(&mine, Some(&config)), Ok(Route::Relay { url: "https://kelpie-push.me.workers.dev".into(), send_token: SEND_TOKEN.into() }));
        let pinned = json!({ "relay": { "url": "https://kelpie-push.kfiducia.workers.dev", "send_token": SEND_TOKEN } });
        assert!(matches!(route(&pinned, Some(&config)), Ok(Route::Relay { .. })), "the built-in hosts still count");
        let other = json!({ "token": "abcd", "relay": { "url": "https://kelpie-push.someone.workers.dev", "send_token": SEND_TOKEN } });
        let e = route(&other, Some(&config)).unwrap_err();
        assert!(e.contains("kelpie-push.someone.workers.dev") && e.contains("relay_hosts"), "{e}");
        assert_eq!(route(&json!({ "token": "abcd" }), Some(&config)), Err(NO_ROUTE.into()), "no APNs keys: no Direct route");
        let full: Config = serde_json::from_str(r#"{"team": "T", "topic": "t", "keys": {"production": {"key_id": "K", "p8": "a.p8"}}}"#).unwrap();
        assert!(full.has_apns() && full.relay_hosts.is_empty(), "an APNs-only push.json, as before");
    }

    #[test]
    fn pushes_are_on_with_push_json_or_a_phone_with_a_relay_entry() {
        let relay = json!({ "d1": { "token": "ab" }, "d2": { "relay": { "url": "https://kelpie-push.kfiducia.workers.dev", "send_token": SEND_TOKEN } } });
        assert!(push_enabled(None, &relay), "no push.json: the relay is enough");
        assert!(!push_enabled(None, &json!({ "d1": { "token": "ab" } })), "no keys, no relay: off");
        assert!(!push_enabled(None, &Value::Null), "no devices doc");
        assert!(!push_enabled(None, &json!({ "d1": { "relay": null } })));
        let config = direct_config();
        assert!(push_enabled(Some(&config), &Value::Null), "push.json alone, as before");
    }

    #[test]
    fn a_mac_that_cant_reach_any_phone_s_relay_stays_out_of_the_live_activity_election() {
        // pushes_on gates this Mac's SENDER_DOC, which is what makes it a candidate in
        // sends_activity; a relay it won't send to mustn't put it there.
        let untrusted = json!({ "d1": { "relay": { "url": "https://kelpie-push.someone.workers.dev", "send_token": SEND_TOKEN } } });
        assert!(!push_enabled(None, &untrusted), "another account's relay: off");
        let bad_token = json!({ "d1": { "relay": { "url": "https://kelpie-push.kfiducia.workers.dev", "send_token": "x" } } });
        assert!(!push_enabled(None, &bad_token), "a token this Mac won't send: off");
        assert!(!push_enabled(None, &json!({ "d1": { "relay": { "url": "https://kelpie-push.kfiducia.workers.dev" } } })));
        let relay_only: Config = serde_json::from_str(r#"{"relay_hosts": ["kelpie-push.someone.workers.dev"]}"#).unwrap();
        assert!(push_enabled(Some(&relay_only), &untrusted), "listed in push.json: on");
        assert!(!push_enabled(Some(&relay_only), &json!({ "d1": { "token": "ab" } })), "relay_hosts alone is not APNs");
        // Team and topic but no key: every Direct send would fail "no APNs key", so not a sender.
        let plain = json!({ "d1": { "token": "ab" } });
        for keyless in [r#"{"team": "T", "topic": "t"}"#, r#"{"team": "T", "topic": "t", "keys": {}}"#] {
            let keyless: Config = serde_json::from_str(keyless).unwrap();
            assert!(!keyless.has_apns());
            assert!(!push_enabled(Some(&keyless), &plain), "{keyless:?}");
            assert_eq!(route(&plain, Some(&keyless)), Err(NO_ROUTE.into()), "no Direct route without a key");
        }
        assert!(push_enabled(Some(&direct_config()), &plain), "with a key: a sender");
        // Why it matters: an announced `a-mac` that can't deliver would keep `b-mac` from sending;
        // unannounced, `b-mac` sends.
        assert!(!sends_activity("b-mac", "d1", &[json!({ "core": "a-mac", "alive_ms": 1_000 })], 1_000));
        assert!(sends_activity("b-mac", "d1", &[], 1_000));
    }

    #[test]
    fn a_push_json_that_starts_on_apns_but_can_t_use_it_says_what_s_missing() {
        let parse = |s: &str| serde_json::from_str::<Config>(s).unwrap();
        assert_eq!(parse(r#"{"relay_hosts": ["r.example.dev"]}"#).apns_gap(), None, "relay only, on purpose");
        assert_eq!(parse("{}").apns_gap(), None);
        assert_eq!(parse(r#"{"team": "T", "topic": "t", "keys": {"production": {"key_id": "K", "p8": "a.p8"}}}"#).apns_gap(), None, "set up");
        assert_eq!(parse(r#"{"team": "T", "topic": "t"}"#).apns_gap().as_deref(), Some("push.json has no keys, so pushes don't go straight to APNs (relay only)"));
        assert_eq!(parse(r#"{"team": "T", "topic": "t", "keys": {}}"#).apns_gap().as_deref(), Some("push.json has no keys, so pushes don't go straight to APNs (relay only)"));
        assert_eq!(parse(r#"{"team": "T"}"#).apns_gap().as_deref(), Some("push.json has no topic or keys, so pushes don't go straight to APNs (relay only)"));
        assert_eq!(parse(r#"{"topic": "t"}"#).apns_gap().as_deref(), Some("push.json has no team or keys, so pushes don't go straight to APNs (relay only)"));
        let keys_only = parse(r#"{"keys": {"production": {"key_id": "K", "p8": "a.p8"}}}"#);
        assert_eq!(keys_only.apns_gap().as_deref(), Some("push.json has no team or topic, so pushes don't go straight to APNs (relay only)"));
    }

    #[test]
    fn relay_answers_map_onto_outcomes() {
        let a = |status: u16, retry_after: Option<&str>, body: &str| Ok(RelayAnswer { status, retry_after: retry_after.map(str::to_owned), body: body.to_owned() });
        assert_eq!(relay_outcome(&a(200, None, r#"{"apns":200}"#)), Outcome::Delivered);
        assert_eq!(relay_outcome(&a(410, None, r#"{"error":"gone"}"#)), Outcome::Dead);
        assert_eq!(relay_outcome(&a(400, None, r#"{"error":"gone"}"#)), Outcome::Dead, "gone, whatever the status");
        assert_eq!(relay_outcome(&a(401, None, r#"{"error":"unauthorized"}"#)), Outcome::Dead, "revoked or rotated");
        assert_eq!(relay_outcome(&a(429, Some("42"), "")), Outcome::Retry { ms: 42_000 });
        assert_eq!(relay_outcome(&a(429, Some("0"), "")), Outcome::Retry { ms: 1_000 }, "at least a second");
        assert_eq!(relay_outcome(&a(429, Some("86400"), "")), Outcome::Retry { ms: RELAY_RETRY_MAX_MS }, "capped at an hour");
        assert_eq!(relay_outcome(&a(429, None, "")), Outcome::Retry { ms: RELAY_RETRY_DEFAULT_MS });
        assert_eq!(relay_outcome(&a(429, Some("Wed, 21 Oct 2026 07:28:00 GMT"), "")), Outcome::Retry { ms: RELAY_RETRY_DEFAULT_MS });
        assert_eq!(relay_outcome(&a(409, None, r#"{"error":"no_activity"}"#)), Outcome::NoActivity);
        assert_eq!(relay_outcome(&a(409, None, r#"{"error":"summed_elsewhere"}"#)), Outcome::SummedElsewhere, "unsummed totals to a phone other Macs sum: not dead, not a failure");
        let gap = Outcome::Retry { ms: ACTIVITY_RETRY_MS };
        assert_eq!(relay_outcome(&a(503, None, "")), gap);
        assert_eq!(relay_outcome(&a(502, None, r#"{"apns":503,"reason":"ServiceUnavailable"}"#)), gap);
        assert_eq!(relay_outcome(&a(400, None, r#"{"apns":400,"reason":"BadTopic"}"#)), Outcome::Retry { ms: ACTIVITY_SETUP_RETRY_MS }, "the relay's setup");
        assert_eq!(relay_outcome(&a(400, None, r#"{"apns":400,"reason":"DeviceTokenNotForTopic"}"#)), Outcome::Retry { ms: ACTIVITY_SETUP_RETRY_MS });
        assert_eq!(relay_outcome(&a(400, None, r#"{"error":"bad_request"}"#)), gap);
        assert_eq!(relay_outcome(&Err("curl: (28) timed out".into())), gap, "no answer");
    }

    #[test]
    fn relay_answers_to_a_mac_s_own_counts_fall_back_or_wait_inside_the_relay_s_10_minutes() {
        let a = |status: u16, retry_after: Option<&str>, body: &str| Ok(RelayAnswer { status, retry_after: retry_after.map(str::to_owned), body: body.to_owned() });
        assert_eq!(summed_outcome(&a(200, None, r#"{"summed":true}"#)), Outcome::Delivered);
        assert_eq!(summed_outcome(&a(400, None, r#"{"error":"bad_request","message":"unknown key scope"}"#)), Outcome::Unsummed, "a relay from before summing");
        assert_eq!(summed_outcome(&a(400, None, r#"{"error":"bad_request","message":"scope mac needs a per-Mac send token, not the original one"}"#)), Outcome::Unsummed, "the phone's original token");
        assert_eq!(summed_outcome(&a(400, None, "")), Outcome::Unsummed);
        assert_eq!(summed_outcome(&a(400, None, r#"{"error":"gone"}"#)), Outcome::Dead);
        assert_eq!(summed_outcome(&a(410, None, r#"{"error":"gone"}"#)), Outcome::Dead);
        assert_eq!(summed_outcome(&a(401, None, r#"{"error":"token_expired"}"#)), Outcome::Dead);
        assert_eq!(summed_outcome(&a(429, Some("42"), "")), Outcome::Retry { ms: 42_000 });
        assert_eq!(summed_outcome(&a(429, Some("3600"), "")), Outcome::Retry { ms: ACTIVITY_SUMMED_RETRY_MAX_MS }, "never past the relay's 10 minutes");
        assert!(ACTIVITY_SUMMED_RETRY_MAX_MS + ACTIVITY_HEARTBEAT_MS < 10 * 60 * 1000, "a heartbeat late by the longest wait still lands in time");
        assert_eq!(summed_outcome(&a(409, None, r#"{"error":"no_activity"}"#)), Outcome::NoActivity);
        assert_eq!(summed_outcome(&a(409, None, r#"{"error":"summed_elsewhere"}"#)), Outcome::Retry { ms: ACTIVITY_RETRY_MS }, "only unsummed totals are refused so");
        assert_eq!(summed_outcome(&a(503, None, "")), Outcome::Retry { ms: ACTIVITY_RETRY_MS });
        assert_eq!(summed_outcome(&Err("curl: (28) timed out".into())), Outcome::Retry { ms: ACTIVITY_RETRY_MS });
        assert!(lacks_owners(&a(400, None, r#"{"error":"bad_request","message":"unexpected field owner"}"#)), "a relay from before owner ids");
        assert!(!lacks_owners(&a(400, None, r#"{"error":"bad_request","message":"scope mac needs a per-Mac send token, not the original one"}"#)));
    }

    #[test]
    fn a_relay_503_queues_one_capped_retry_for_an_alert() {
        let a = |status: u16, retry_after: Option<&str>, body: &str| RelayAnswer { status, retry_after: retry_after.map(str::to_owned), body: body.to_owned() };
        assert_eq!(alert_outcome(&a(200, None, "")), AlertOutcome::Delivered);
        assert_eq!(alert_outcome(&a(503, Some("300"), "")), AlertOutcome::Retry { ms: ALERT_RETRY_MAX_MS }, "RELAY_PAUSED's 5 min is capped to the alert's own few minutes");
        assert_eq!(alert_outcome(&a(503, Some("60"), r#"{"error":"apns_stale"}"#)), AlertOutcome::Retry { ms: 60_000 });
        assert_eq!(alert_outcome(&a(503, None, "")), AlertOutcome::Retry { ms: RELAY_RETRY_DEFAULT_MS }, "no Retry-After: a minute");
        assert_eq!(alert_outcome(&a(401, None, r#"{"error":"token_expired"}"#)), AlertOutcome::Failed(Fail::Refused));
        assert_eq!(alert_outcome(&a(429, None, "")), AlertOutcome::Failed(Fail::Failed), "alerts queue only a 503, not a 429");
        assert_eq!(alert_outcome(&a(500, None, "")), AlertOutcome::Failed(Fail::Failed));
    }

    #[test]
    fn curl_s_relay_output_is_split_into_status_retry_after_and_body() {
        assert_eq!(relay_answer_of("{\"apns\":200}\n\n200"), Some(RelayAnswer { status: 200, retry_after: None, body: "{\"apns\":200}".into() }));
        assert_eq!(relay_answer_of("{\"error\":\n\"rate\"}\n30\n429"), Some(RelayAnswer { status: 429, retry_after: Some("30".into()), body: "{\"error\":\n\"rate\"}".into() }));
        assert_eq!(relay_answer_of("\n\n000"), None, "nothing answered");
        assert_eq!(relay_answer_of(""), None);
    }

    #[test]
    fn relay_curl_config_carries_the_send_token_off_the_command_line() {
        let config = relay_curl_config("https://herdr-push.kf.workers.dev", SEND_TOKEN, r#"{"kind":"alert"}"#).unwrap();
        assert_eq!(config, format!(concat!(
            "url = \"https://herdr-push.kf.workers.dev/v1/push\"\n",
            "header = \"authorization: Bearer {}\"\n",
            "header = \"content-type: application/json\"\n",
            "data-raw = \"{{\\\"kind\\\":\\\"alert\\\"}}\"\n",
        ), SEND_TOKEN));
        assert!(relay_curl_config("https://x.workers.dev\"\nurl = \"https://evil", SEND_TOKEN, "{}").is_err());
        assert!(relay_curl_config("http://x.workers.dev", SEND_TOKEN, "{}").is_err());
        assert!(relay_curl_config("https://x.workers.dev", "tok\"\nurl = \"https://evil.example", "{}").is_err());
    }

    #[test]
    fn quote_curl_escapes_quotes_backslashes_and_line_breaks() {
        assert_eq!(quote_curl("a\"b\\c\nd\re\tf"), "a\\\"b\\\\c\\nd\\re\\tf");
    }

    #[test]
    fn curl_s_output_is_split_into_status_and_apns_reason() {
        assert_eq!(answer_of("\n200"), Some((200, String::new())));
        assert_eq!(answer_of("{\"reason\":\"BadDeviceToken\"}\n400"), Some((400, r#"{"reason":"BadDeviceToken"}"#.to_owned())));
        assert_eq!(answer_of("\n000"), None, "nothing answered");
        assert_eq!(answer_of(""), None);
    }

    #[test]
    fn live_activity_headers_pass_the_curl_config_check() {
        let (headers, body) = activity_request("com.kfiducia.herdr", Counts { needs_you: 1, working: 0, done: 0 }, 1_797_000_000_000, 10, false);
        let headers: Vec<(&str, &str)> = headers.iter().map(|(n, v)| (*n, v.as_str())).collect();
        let config = curl_config("api.push.apple.com", "abcd12", "eyJ.eyJ.sig-_", &headers, &body.to_string()).unwrap();
        assert!(config.contains("header = \"apns-topic: com.kfiducia.herdr.push-type.liveactivity\"\n"));
        assert!(config.contains("header = \"apns-expiration: 1797000900\"\n"));
    }
}
