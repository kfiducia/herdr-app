//! The Phones list (Settings > Alerts): every phone that gets alerts from this Mac, how its
//! alerts are doing, and this Mac's own choices for it. Only the deciding lives here; push.rs
//! reads the documents and files and sends.
//!
//! - **This Mac's choices**, `phones.json` in the app's config folder (local, so a phone can't
//!   change them): `{"off": ["<device id>"…], "off_keys": {"<key>": "<device id>"…}, "removed": {"<device id>": {"name", "key", "at_ms"}}}`.
//!   `off` is the per-phone "Send alerts" switch, by device id and (`off_keys`) by the SHA-256
//!   of the phone's notify key (mapped to the id it was switched off from), so a phone that
//!   registers again under a new id stays off. Switching on works without the phone's record:
//!   by its id, and every key switched off from that id. A
//!   `phones.json` that can't be read fails closed (push.rs keeps the last good one, or sends
//!   nothing: `Choices::closed`). `removed` phones get nothing from this Mac and
//!   are left out of the list until allowed again, even if they write a new record into
//!   `herdr-mobile-devices` (matched by their device id, or by `key`, the SHA-256 of their
//!   notify key, so a new device id with the same key is still removed). Removing stops alerts
//!   only: the phone can still connect to this Mac over SSH.
//! - **What each phone hears back**, the document `herdr-app-push-status` on this Mac's own core
//!   (`status_doc`): per device id, when an alert last went through, the kind of the last failure
//!   since, and whether this Mac has alerts off or removed it. Kelpie reads it per machine and
//!   shows only problems.
//! - **What Settings shows**, `phones-status.json` (`view`), rewritten whenever it changes.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

/// The status document's name on each Mac's own core.
pub const STATUS_DOC: &str = "herdr-app-push-status";
/// The status document's format; a reader that doesn't know it shows nothing.
pub const STATUS_VERSION: u64 = 1;

/// Why an alert to a phone didn't go through, as the phone and Settings tell it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Fail {
    /// The phone's token was refused: the relay's send token expired (90 days without the phone
    /// reaching this Mac), was revoked or replaced, or APNs says the device token is gone. It
    /// comes back when the phone next connects to this Mac and writes a fresh one.
    Refused,
    /// Anything else: the relay or APNs couldn't be reached, was busy, or answered an error.
    Failed,
    /// This Mac has no way to send to it: no usable relay entry for this Mac, and no APNs keys.
    NoRoute,
}

/// How the last alerts to one phone went (kept in `STATUS_DOC`, so they outlive a restart).
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Health {
    /// When an alert last went through.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ok_ms: Option<u64>,
    /// The last attempt's failure, when the last attempt failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<Fail>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_ms: Option<u64>,
}

impl Health {
    pub fn record(&mut self, result: Result<(), Fail>, now: u64) {
        match result {
            Ok(()) => {
                self.ok_ms = Some(now);
                self.error = None;
                self.error_ms = None;
            }
            Err(kind) => {
                self.error = Some(kind);
                self.error_ms = Some(now);
            }
        }
    }
}

/// A phone this Mac removed from its alerts.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Removed {
    #[serde(default)]
    pub name: String,
    /// `key_hash` of its notify key ("" when its record was already gone).
    #[serde(default)]
    pub key: String,
    #[serde(default)]
    pub at_ms: u64,
}

/// `phones.json`: this Mac's choices per phone.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Choices {
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub off: BTreeSet<String>,
    /// `key_hash` of the notify keys of phones switched off, each to the device id it was
    /// switched off from.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub off_keys: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub removed: BTreeMap<String, Removed>,
    /// `phones.json` couldn't be read and there was never a good copy: nothing is sent.
    #[serde(skip)]
    pub closed: bool,
}

/// The longest phone name kept or shown, in characters (a record's name is the phone's to write).
pub const NAME_MAX: usize = 100;

/// A phone's name as kept and shown: at most `NAME_MAX` characters.
pub fn short_name(name: &str) -> String {
    name.chars().take(NAME_MAX).collect()
}

/// Whether this Mac sends a phone alerts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gate {
    Send,
    /// "Send alerts" is switched off for it.
    Off,
    /// Removed: not sent anything and not listed until allowed again.
    Removed,
    /// `phones.json` can't be read (and no good copy is known): nothing is sent.
    Unreadable,
}

/// SHA-256 of a notify key as the device record carries it (base64), in hex: enough to know the
/// same phone again without keeping its key.
pub fn key_hash(notify_key: &str) -> String {
    if notify_key.is_empty() {
        return String::new();
    }
    Sha256::digest(notify_key.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

fn notify_key(device: &Value) -> &str {
    device.get("notify_key").and_then(Value::as_str).unwrap_or_default()
}

impl Choices {
    /// The removed entry a device record matches: its own id, or a removed phone's notify key.
    pub fn removed_as<'a>(&'a self, id: &'a str, device: &Value) -> Option<&'a str> {
        if self.removed.contains_key(id) {
            return Some(id);
        }
        let key = key_hash(notify_key(device));
        if key.is_empty() {
            return None;
        }
        self.removed.iter().find(|(_, r)| r.key == key).map(|(id, _)| id.as_str())
    }

    /// Every phone gated as `Unreadable`: for a `phones.json` that never read.
    pub fn closed() -> Self {
        Self { closed: true, ..Self::default() }
    }

    pub fn gate(&self, id: &str, device: &Value) -> Gate {
        if self.closed {
            return Gate::Unreadable;
        }
        if self.removed_as(id, device).is_some() {
            return Gate::Removed;
        }
        let key = key_hash(notify_key(device));
        if self.off.contains(id) || (!key.is_empty() && self.off_keys.contains_key(&key)) { Gate::Off } else { Gate::Send }
    }

    /// The "Send alerts" switch for a phone (its record, if still there, gives its key). On
    /// needs no record: it clears the id, every key switched off from it, and the record's key
    /// if known. Returns whether anything changed.
    pub fn set_alerts(&mut self, id: &str, device: Option<&Value>, on: bool) -> bool {
        let key = device.map(|d| key_hash(notify_key(d))).unwrap_or_default();
        let before = (self.off.clone(), self.off_keys.clone());
        if on {
            self.off.remove(id);
            self.off_keys.remove(&key);
            self.off_keys.retain(|_, from| from != id);
        } else {
            self.off.insert(id.to_owned());
            if !key.is_empty() {
                self.off_keys.insert(key, id.to_owned());
            }
        }
        before != (self.off.clone(), self.off_keys.clone())
    }

    /// Removes a phone (its record, if still there, gives its name and key). Its switch goes with
    /// it: the id, the record's key, and every key switched off from that id (known even when the
    /// record is gone), so allowing it again later sends to it.
    pub fn remove(&mut self, id: &str, device: Option<&Value>, now: u64) {
        let name = short_name(device.map(name_of).filter(|n| !n.is_empty()).unwrap_or(id));
        let mut key = device.map(|d| key_hash(notify_key(d))).unwrap_or_default();
        if key.is_empty() {
            // No record: the key it was switched off by (if any) still identifies the phone.
            key = self.off_keys.iter().find(|(_, from)| *from == id).map(|(k, _)| k.clone()).unwrap_or_default();
        }
        self.off.remove(id);
        self.off_keys.remove(&key);
        self.off_keys.retain(|_, from| from != id);
        self.removed.insert(id.to_owned(), Removed { name, key, at_ms: now });
    }

    /// Lets a removed phone get alerts again (it registers again when it next connects), switched
    /// on: a switch left from before it was removed (a `phones.json` written by an earlier build)
    /// is cleared too. Returns whether it was removed.
    pub fn allow(&mut self, id: &str) -> bool {
        let was = self.removed.remove(id);
        if was.is_some() {
            self.off.remove(id);
            self.off_keys.retain(|_, from| from != id);
            if let Some(key) = was.as_ref().map(|r| r.key.as_str()).filter(|k| !k.is_empty()) {
                self.off_keys.remove(key);
            }
        }
        was.is_some()
    }
}

fn name_of(device: &Value) -> &str {
    device.get("name").and_then(Value::as_str).unwrap_or_default()
}

/// How this Mac would reach a phone right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Via {
    Relay,
    Direct,
    /// No usable relay entry and no APNs keys.
    None,
}

impl Via {
    fn word(self) -> &'static str {
        match self {
            Via::Relay => "relay",
            Via::Direct => "direct",
            Via::None => "none",
        }
    }
}

/// The three statuses the Phones list shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// "Getting alerts".
    Getting,
    /// "Alerts paused": switched off here, the phone's token was refused, or there's no way to send.
    Paused,
    /// "Can't reach": the last alert failed.
    CantReach,
}

impl Status {
    pub fn word(self) -> &'static str {
        match self {
            Status::Getting => "getting",
            Status::Paused => "paused",
            Status::CantReach => "cant_reach",
        }
    }
}

/// A listed phone's status, and one plain sentence saying why when it isn't getting alerts.
pub fn status(gate: Gate, via: Via, health: Option<&Health>) -> (Status, &'static str) {
    match gate {
        Gate::Send => {}
        Gate::Unreadable => return (Status::Paused, "This Mac's phones.json can't be read, so it sends no alerts to any phone until it's fixed."),
        Gate::Off | Gate::Removed => return (Status::Paused, "Send alerts is off for this phone on this Mac."),
    }
    if via == Via::None {
        return (Status::Paused, "This Mac has no way to send to it yet: the phone hasn't given it a relay token, and push.json has no APNs keys.");
    }
    match health.and_then(|h| h.error) {
        Some(Fail::Refused) => (Status::Paused, "Its alert pairing with this Mac expired or was refused. It renews by itself when the phone next connects to this Mac."),
        Some(Fail::Failed) => (Status::CantReach, "The last alert didn't go through. This Mac tries again with the next one."),
        // No route then, but there is one now: nothing has failed on it yet.
        Some(Fail::NoRoute) | None => (Status::Getting, ""),
    }
}

/// `STATUS_DOC`'s value: each phone in the devices document, and each removed one.
pub fn status_doc(core: &str, devices: &Value, choices: &Choices, health: &HashMap<String, Health>) -> Value {
    let mut phones = serde_json::Map::new();
    for (id, device) in devices.as_object().into_iter().flatten() {
        let mut entry = serde_json::to_value(health.get(id).cloned().unwrap_or_default()).unwrap_or_else(|_| json!({}));
        match choices.gate(id, device) {
            Gate::Send => {}
            Gate::Off | Gate::Unreadable => entry["off"] = json!(true),
            Gate::Removed => entry["removed"] = json!(true),
        }
        phones.insert(id.clone(), entry);
    }
    // Removed phones whose record is gone hear it too (the phone looks itself up by id).
    for id in choices.removed.keys() {
        phones.entry(id.clone()).or_insert_with(|| json!({ "removed": true }));
    }
    json!({ "v": STATUS_VERSION, "core": core, "phones": phones })
}

/// What Settings shows (`phones-status.json`): the listed phones, name order, and the removed ones.
/// `via` says how each record would be sent to; `test` is the last "Send test" result, if any.
pub fn view(core: &str, devices: &Value, choices: &Choices, health: &HashMap<String, Health>, via: impl Fn(&Value) -> Via, test: Option<&Value>) -> Value {
    let mut phones: Vec<Value> = Vec::new();
    for (id, device) in devices.as_object().into_iter().flatten() {
        let gate = choices.gate(id, device);
        if gate == Gate::Removed {
            continue;
        }
        let way = via(device);
        let h = health.get(id);
        let (status, detail) = status(gate, way, h);
        phones.push(json!({
            "id": id,
            "name": short_name(Some(name_of(device)).filter(|n| !n.is_empty()).unwrap_or("Phone")),
            "route": way.word(),
            "registered_ms": device.get("updated_ms").and_then(Value::as_u64),
            "ok_ms": h.and_then(|h| h.ok_ms),
            "error": h.and_then(|h| h.error),
            "error_ms": h.and_then(|h| h.error_ms),
            "alerts": gate == Gate::Send,
            "status": status.word(),
            "detail": detail,
        }));
    }
    phones.sort_by(|a, b| (a["name"].as_str(), a["id"].as_str()).cmp(&(b["name"].as_str(), b["id"].as_str())));
    let removed: Vec<Value> = choices.removed.iter().map(|(id, r)| json!({ "id": id, "name": short_name(&r.name), "at_ms": r.at_ms })).collect();
    let mut out = json!({ "v": 1, "core": core, "phones": phones, "removed": removed });
    if let Some(test) = test {
        out["test"] = test.clone();
    }
    out
}

/// The kind of a relay refusal of an alert: 401 (send token unknown, revoked, replaced or past its
/// 90 days) and 410 / `gone` (APNs refused the device token) mean the phone must write a fresh one.
pub fn relay_fail(status: u16, body: &str) -> Fail {
    let error = serde_json::from_str::<Value>(body).ok().and_then(|b| b.get("error").and_then(Value::as_str).map(str::to_owned));
    match (status, error.as_deref()) {
        (401 | 410, _) | (_, Some("gone" | "token_expired" | "unauthorized")) => Fail::Refused,
        _ => Fail::Failed,
    }
}

/// The kind of an APNs refusal: 410 (the token is no longer active) and 400 for a bad or
/// mismatched device token are the phone's token; anything else (including this Mac's own key
/// being refused, 403) is a failure worth trying again.
pub fn apns_fail(status: u16, body: &str) -> Fail {
    let reason = serde_json::from_str::<Value>(body).ok().and_then(|b| b.get("reason").and_then(Value::as_str).map(str::to_owned));
    match (status, reason.as_deref()) {
        (410, _) | (400, Some("BadDeviceToken" | "DeviceTokenNotForTopic")) => Fail::Refused,
        _ => Fail::Failed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(name: &str, key: &str) -> Value {
        json!({ "name": name, "notify_key": key, "updated_ms": 1_000, "token": "ab" })
    }

    #[test]
    fn a_phone_is_sent_to_unless_switched_off_or_removed() {
        let mut c = Choices::default();
        let d = device("Kyle's iPhone", "KEY");
        assert_eq!(c.gate("p1", &d), Gate::Send);
        assert!(c.set_alerts("p1", Some(&d), false));
        assert_eq!(c.gate("p1", &d), Gate::Off);
        assert!(!c.set_alerts("p1", Some(&d), false), "already off");
        assert!(c.set_alerts("p1", Some(&d), true));
        assert_eq!(c.gate("p1", &d), Gate::Send);
    }

    #[test]
    fn a_phone_switched_off_stays_off_under_a_new_device_id_with_the_same_key() {
        let mut c = Choices::default();
        c.set_alerts("p1", Some(&device("iPhone", "KEY")), false);
        assert_eq!(c.gate("p2", &device("iPhone", "KEY")), Gate::Off, "registered again under a new id");
        assert_eq!(c.gate("p3", &device("iPad", "OTHER")), Gate::Send);
        // Switched on from its new id: on under both.
        assert!(c.set_alerts("p2", Some(&device("iPhone", "KEY")), true));
        assert_eq!(c.gate("p2", &device("iPhone", "KEY")), Gate::Send);
        assert!(c.off_keys.is_empty());
        // Removing it clears its switch, keys included.
        c.set_alerts("p1", Some(&device("iPhone", "KEY")), false);
        c.remove("p1", Some(&device("iPhone", "KEY")), 1);
        assert!(c.off.is_empty() && c.off_keys.is_empty());
    }

    #[test]
    fn a_phone_switches_back_on_after_its_record_is_gone() {
        let mut c = Choices::default();
        c.set_alerts("p1", Some(&device("iPhone", "KEY")), false);
        // Its record went away (it unregistered): on by id alone clears the id and its key.
        assert!(c.set_alerts("p1", None, true));
        assert!(c.off.is_empty() && c.off_keys.is_empty());
        assert_eq!(c.gate("p1", &device("iPhone", "KEY")), Gate::Send, "it registers again");
        assert_eq!(c.gate("p2", &device("iPhone", "KEY")), Gate::Send, "under a new id");
        // Another phone's switch is left alone.
        c.set_alerts("p3", Some(&device("iPad", "OTHER")), false);
        assert!(!c.set_alerts("p1", None, true), "nothing of p1's left to clear");
        assert_eq!(c.gate("p3", &device("iPad", "OTHER")), Gate::Off);
    }

    #[test]
    fn choices_that_never_read_send_nothing() {
        let c = Choices::closed();
        let d = device("iPhone", "KEY");
        assert_eq!(c.gate("p1", &d), Gate::Unreadable);
        let (s, why) = status(Gate::Unreadable, Via::Relay, None);
        assert_eq!(s, Status::Paused);
        assert!(why.contains("phones.json"));
        let doc = status_doc("studio", &json!({ "p1": d }), &c, &HashMap::new());
        assert_eq!(doc["phones"]["p1"], json!({ "off": true }), "the phone hears alerts are off");
        assert_eq!(serde_json::to_value(&c).unwrap(), json!({}), "the flag is never written");
    }

    #[test]
    fn a_gated_phones_live_activity_is_taken_back() {
        use super::super::{Counts, relay_activity_body, take_back};
        assert_eq!(take_back("tok send", true), (false, true), "summed: zero as this Mac's share");
        assert_eq!(take_back("tok send unsummed", true), (true, false), "unsummed: an end");
        assert_eq!(take_back("tok", false), (true, false), "APNs: an end");
        let body = relay_activity_body(Counts::default(), 1_000, 5, false, true, None);
        assert_eq!(body["scope"], "mac");
        assert_eq!((body["content_state"]["needsYou"].as_u64(), body["content_state"]["working"].as_u64(), body["content_state"]["done"].as_u64()), (Some(0), Some(0), Some(0)));
        assert_eq!(relay_activity_body(Counts::default(), 1_000, 5, true, false, None)["event"], "end");
    }

    #[test]
    fn a_long_name_is_cut() {
        let long = "x".repeat(500);
        let devices = json!({ "p1": device(&long, "K") });
        let v = view("studio", &devices, &Choices::default(), &HashMap::new(), |_| Via::Relay, None);
        assert_eq!(v["phones"][0]["name"].as_str().unwrap().chars().count(), NAME_MAX);
        let mut c = Choices::default();
        c.remove("p1", Some(&devices["p1"]), 1);
        assert_eq!(c.removed["p1"].name.chars().count(), NAME_MAX);
    }

    #[test]
    fn a_removed_phone_stays_removed_under_a_new_device_id_with_the_same_key() {
        let mut c = Choices::default();
        c.set_alerts("p1", None, false);
        c.remove("p1", Some(&device("Kyle's iPhone", "KEY")), 5);
        assert!(c.off.is_empty(), "removing clears the switch");
        assert_eq!(c.removed["p1"], Removed { name: "Kyle's iPhone".into(), key: key_hash("KEY"), at_ms: 5 });
        // It registers again, under its old id or a new one with the same notify key.
        assert_eq!(c.gate("p1", &device("Kyle's iPhone", "OTHER")), Gate::Removed);
        assert_eq!(c.gate("p2", &device("Renamed", "KEY")), Gate::Removed);
        assert_eq!(c.removed_as("p2", &device("Renamed", "KEY")), Some("p1"));
        // Another phone isn't caught by it, nor is a record with no key.
        assert_eq!(c.gate("p3", &device("iPad", "KEY2")), Gate::Send);
        assert_eq!(c.gate("p3", &json!({})), Gate::Send);
        // Allowed again: sent to again.
        assert!(c.allow("p1"));
        assert!(!c.allow("p1"));
        assert_eq!(c.gate("p2", &device("Renamed", "KEY")), Gate::Send);
    }

    #[test]
    fn a_phone_switched_off_then_removed_without_a_record_stays_removed_under_a_new_id() {
        let mut c = Choices::default();
        let d = device("iPhone", "KEY");
        c.set_alerts("p1", Some(&d), false);
        c.remove("p1", None, 7);
        assert_eq!(c.removed["p1"].key, key_hash("KEY"));
        assert_ne!(c.gate("p2", &d), Gate::Send);
        assert_eq!(c.gate("p2", &d), Gate::Removed);
    }

    #[test]
    fn a_phone_switched_off_then_removed_then_allowed_gets_alerts_again() {
        let mut c = Choices::default();
        let d = device("iPhone", "KEY");
        c.set_alerts("p1", Some(&d), false);
        // Removed after its record went away: only its id is known.
        c.remove("p1", None, 3);
        assert!(c.off_keys.is_empty(), "keys switched off from p1 go with it");
        assert!(c.allow("p1"));
        assert_eq!(c.gate("p1", &d), Gate::Send, "it registers again");
        assert_eq!(c.gate("p2", &d), Gate::Send, "under a new id");
        // A phones.json from an earlier build that kept the switch through a removal.
        let mut old: Choices = serde_json::from_str(&format!(r#"{{"off":["p1"],"off_keys":{{"{}":"p1"}},"removed":{{"p1":{{"name":"iPhone","key":"","at_ms":3}}}}}}"#, key_hash("KEY"))).unwrap();
        assert!(old.allow("p1"));
        assert_eq!(old.gate("p2", &d), Gate::Send);
        // Another phone's switch is left alone.
        let mut c = Choices::default();
        c.set_alerts("p3", Some(&device("iPad", "OTHER")), false);
        c.remove("p1", None, 4);
        c.allow("p1");
        assert_eq!(c.gate("p3", &device("iPad", "OTHER")), Gate::Off);
    }

    #[test]
    fn removing_a_phone_whose_record_is_gone_keeps_its_id() {
        let mut c = Choices::default();
        c.remove("p1", None, 7);
        assert_eq!(c.removed["p1"], Removed { name: "p1".into(), key: String::new(), at_ms: 7 });
        assert_eq!(c.gate("p9", &device("x", "")), Gate::Send, "an empty key matches nothing");
    }

    #[test]
    fn choices_read_and_write_as_documented() {
        let c: Choices = serde_json::from_str(r#"{"off":["a"],"off_keys":{"h":"a"},"removed":{"b":{"name":"iPad","key":"k","at_ms":3}}}"#).unwrap();
        assert!(c.off.contains("a"));
        assert_eq!(c.off_keys["h"], "a");
        assert_eq!(c.removed["b"].name, "iPad");
        assert_eq!(serde_json::to_value(Choices::default()).unwrap(), json!({}), "nothing chosen writes {{}}");
        let empty: Choices = serde_json::from_str("{}").unwrap();
        assert_eq!(empty, Choices::default());
    }

    #[test]
    fn three_statuses_from_the_switch_the_route_and_the_last_attempt() {
        let ok = Health { ok_ms: Some(10), ..Default::default() };
        assert_eq!(status(Gate::Send, Via::Relay, None).0, Status::Getting, "nothing sent yet");
        assert_eq!(status(Gate::Send, Via::Relay, Some(&ok)), (Status::Getting, ""));
        assert_eq!(status(Gate::Off, Via::Relay, Some(&ok)).0, Status::Paused);
        assert_eq!(status(Gate::Send, Via::None, Some(&ok)).0, Status::Paused, "no way to send");
        let mut h = ok.clone();
        h.record(Err(Fail::Refused), 20);
        assert_eq!(status(Gate::Send, Via::Relay, Some(&h)).0, Status::Paused, "token refused");
        h.record(Err(Fail::Failed), 30);
        assert_eq!(status(Gate::Send, Via::Direct, Some(&h)).0, Status::CantReach);
        h.record(Ok(()), 40);
        assert_eq!(h, Health { ok_ms: Some(40), error: None, error_ms: None }, "a success clears the failure");
        assert_eq!(status(Gate::Send, Via::Direct, Some(&h)).0, Status::Getting);
        // No route earlier, a route now: nothing has failed on it.
        h.record(Err(Fail::NoRoute), 50);
        assert_eq!(status(Gate::Send, Via::Relay, Some(&h)).0, Status::Getting);
        assert_eq!(h.ok_ms, Some(40), "a failure keeps when the last one went through");
    }

    #[test]
    fn the_status_doc_tells_each_phone_only_what_this_mac_knows() {
        let devices = json!({ "p1": device("iPhone", "K1"), "p2": device("iPad", "K2"), "p3": device("Old", "K3") });
        let mut c = Choices::default();
        c.set_alerts("p2", Some(&devices["p2"]), false);
        c.remove("p3", Some(&devices["p3"]), 9);
        c.remove("gone", None, 9);
        let mut health = HashMap::new();
        health.entry("p1".to_owned()).or_insert_with(Health::default).record(Err(Fail::Refused), 77);
        let doc = status_doc("studio", &devices, &c, &health);
        assert_eq!(
            doc,
            json!({ "v": 1, "core": "studio", "phones": {
                "p1": { "error": "refused", "error_ms": 77 },
                "p2": { "off": true },
                "p3": { "removed": true },
                "gone": { "removed": true },
            }})
        );
        // Nothing secret or identifying beyond what the devices doc already holds.
        let text = doc.to_string();
        assert!(!text.contains("K1") && !text.contains(&key_hash("K3")));
    }

    #[test]
    fn the_view_lists_phones_by_name_and_removed_ones_apart() {
        let devices = json!({ "b": device("Zed's phone", "K1"), "a": device("", "K2"), "r": device("Old", "K3") });
        let mut c = Choices::default();
        c.set_alerts("a", Some(&devices["a"]), false);
        c.remove("r", Some(&devices["r"]), 9);
        let mut health = HashMap::new();
        health.entry("b".to_owned()).or_insert_with(Health::default).record(Err(Fail::Failed), 5);
        let test = json!({ "id": "b", "ok": false, "at_ms": 6, "error": "x" });
        let v = view("studio", &devices, &c, &health, |d| if name_of(d).is_empty() { Via::None } else { Via::Relay }, Some(&test));
        let phones = v["phones"].as_array().unwrap();
        assert_eq!(phones.len(), 2, "the removed phone isn't listed");
        assert_eq!(phones[0]["name"], "Phone", "a nameless record");
        assert_eq!(phones[0]["alerts"], false);
        assert_eq!(phones[0]["status"], "paused");
        assert_eq!(phones[0]["route"], "none");
        assert_eq!(phones[1]["name"], "Zed's phone");
        assert_eq!(phones[1]["status"], "cant_reach");
        assert_eq!(phones[1]["route"], "relay");
        assert_eq!(phones[1]["registered_ms"], 1_000);
        assert_eq!(phones[1]["error"], "failed");
        assert_eq!(v["removed"], json!([{ "id": "r", "name": "Old", "at_ms": 9 }]));
        assert_eq!(v["test"], test);
    }

    #[test]
    fn refusals_of_the_phones_token_tell_apart_from_other_failures() {
        assert_eq!(relay_fail(401, r#"{"error":"token_expired"}"#), Fail::Refused, "90 days without the phone");
        assert_eq!(relay_fail(401, r#"{"error":"unauthorized"}"#), Fail::Refused, "revoked");
        assert_eq!(relay_fail(410, r#"{"error":"gone"}"#), Fail::Refused);
        assert_eq!(relay_fail(429, ""), Fail::Failed);
        assert_eq!(relay_fail(502, "bad gateway"), Fail::Failed);
        assert_eq!(apns_fail(410, r#"{"reason":"Unregistered"}"#), Fail::Refused);
        assert_eq!(apns_fail(400, r#"{"reason":"BadDeviceToken"}"#), Fail::Refused);
        assert_eq!(apns_fail(400, r#"{"reason":"PayloadTooLarge"}"#), Fail::Failed);
        assert_eq!(apns_fail(403, r#"{"reason":"InvalidProviderToken"}"#), Fail::Failed, "this Mac's key, not the phone");
    }
}
