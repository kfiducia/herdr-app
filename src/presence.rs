//! Who is looking at what, shared with Herdr mobile (kfiducia/herdr-mobile) through two
//! herdr-core documents. Both are per core and written read-change-write: each writer keeps
//! the fields it doesn't own.
//!
//! - `herdr-mobile-presence`, written by phones on the core that owns the terminal:
//!   `{"devices": {"<deviceID>": {"terminal": "t7", "name": "…", "until_ms": …}}}`. While a
//!   phone has a terminal open (`until_ms` in the future), this Mac shows no toast, plays no
//!   sound and posts no system notification for it (`phone_is_reading`), and `push.rs` sends
//!   that phone no push about it (`devices_reading`).
//! - `herdr-app-presence`, written by each Mac on its own core: `{"last_input_ms", "machine",
//!   "focused", "visible", "active", "updated_ms"}`, written from the windows (`note_screen`):
//!   on change at most every 2 s, and every 60 s regardless. Each write carries `last_input_ms`
//!   read with `updated_ms` from the same clock; `push.rs` writes it alone only while no
//!   window runs this writer (`writes_input`). Phones skip their in-app banner for a terminal focused on an
//!   active Mac. `rings` says whether this Mac plays attention sounds now (sounds on, not quiet
//!   hours); the other Macs' `last_input_ms` and `rings` decide where they play (`rings_here`):
//!   only on the ringing Mac used last, and, when a phone is registered, on none once all have
//!   sat idle 10 minutes (the phone gets the push then).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::Thread;
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use crate::hc::Core;

pub const MOBILE_DOC: &str = "herdr-mobile-presence";
pub const APP_DOC: &str = crate::push::PRESENCE_DOC;
/// A Mac whose window has the keyboard counts as active while it was used this recently.
const ACTIVE_INPUT_MS: u64 = 2 * 60 * 1000;
/// A changed screen is written at most this often...
const WRITE_GAP: Duration = Duration::from_secs(2);
/// ...and an unchanged one again this often, so readers can tell it's current.
const HEARTBEAT: Duration = Duration::from_secs(60);
/// Phones' documents are read again this often, or at once (at most every second) when a
/// document changed.
const MOBILE_EVERY: Duration = Duration::from_secs(5);
const MOBILE_GAP: Duration = Duration::from_secs(1);
/// Each read of a phone's document gives up after this: another machine can be slow or gone.
const READ_WAIT: Duration = Duration::from_millis(1_500);
/// The windows report every 400 ms; a screen not reported for this long (the app hung or is
/// going away) no longer has the keyboard.
const SCREEN_STALE: Duration = Duration::from_secs(2);
/// Whether any phone is registered (`herdr-mobile-devices`) is checked again this often; with
/// none, no phone documents are read.
const PHONES_EVERY: Duration = Duration::from_secs(60);
/// A phone's clock can be wrong. An entry counts at most this far ahead of this Mac's clock...
const UNTIL_CAP_MS: u64 = 90_000;
/// ...and not at all once its `until_ms` has stayed the same this long by this Mac's monotonic
/// clock: a phone with the terminal open moves it every 20 s.
const UNCHANGED_FOR: Duration = Duration::from_secs(90);
/// An alert held back for a phone checks that phone's document once more, this briefly.
const RECHECK_WAIT: Duration = Duration::from_secs(1);
/// How long a quitting app waits to say it's gone.
const QUIT_WAIT: Duration = Duration::from_millis(500);

/// What the windows show, as `AppWindow::poll` sees it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Screen {
    /// The terminal with the keyboard, in the window that has it (or the main window's when
    /// none does). Addresses as this core names them: a remote one is `machine/tN`.
    pub focused: Option<String>,
    /// Every terminal on screen, across the main and extra windows.
    pub visible: BTreeSet<String>,
    /// A Herdr window has the keyboard.
    pub key: bool,
    /// This Mac plays attention sounds now (sounds on, not quiet hours): only a Mac that does
    /// can take the ring from the others (`rings_here`).
    pub rings: bool,
}

impl Screen {
    /// `focused` counts only while it's on screen: with Fleet or a mod layout in front, the
    /// pane that last had the keyboard is hidden, and a phone mustn't think it's being read.
    pub fn new(focused: Option<String>, visible: BTreeSet<String>, key: bool) -> Self {
        Screen { focused: focused.filter(|f| visible.contains(f)), visible, key, rings: true }
    }
}

#[derive(Default)]
struct Shared {
    core: Option<Arc<Core>>,
    screen: Screen,
    /// When the windows last reported `screen`.
    screen_at: Option<Instant>,
    /// Terminal address (as this core names it) -> the latest `until_ms` any phone gave it,
    /// capped (`Tracker`).
    phones: HashMap<String, u64>,
    tracker: Tracker,
    /// Machine -> the `last_input_ms` its Mac wrote to `herdr-app-presence` and whether that
    /// Mac rings, for the machines this core reaches (read with the phones').
    macs: HashMap<String, MacInput>,
    /// A phone is registered: it gets the push once every Mac has sat idle.
    phone: bool,
    /// A document changed: read the phones' again soon.
    poked: bool,
}

static SHARED: Mutex<Option<Shared>> = Mutex::new(None);
/// The writer and the phones' reader, woken by `note_screen` and `poke`.
static STARTED: OnceLock<(Option<Thread>, Option<Thread>)> = OnceLock::new();

fn with<R>(f: impl FnOnce(&mut Shared) -> R) -> R {
    let mut shared = SHARED.lock().unwrap_or_else(|e| e.into_inner());
    f(shared.get_or_insert_with(Shared::default))
}

/// The windows' current screen (each poll). Starts the writer and the phones' reader on first use.
pub fn note_screen(core: &Arc<Core>, screen: Screen) {
    let changed = with(|s| {
        let changed = !s.core.as_ref().is_some_and(|c| Arc::ptr_eq(c, core)) || s.screen != screen;
        if changed {
            s.core = Some(core.clone());
            s.screen = screen;
        }
        s.screen_at = Some(Instant::now());
        changed
    });
    // Tests open windows on fake cores that record every call: they mustn't see these.
    if cfg!(test) {
        return;
    }
    let (writer, _) = STARTED.get_or_init(|| {
        let writer = std::thread::Builder::new().name("presence".into()).spawn(run).ok().map(|h| h.thread().clone());
        // Its own thread: a slow machine mustn't hold back this Mac's writes.
        let reader = std::thread::Builder::new().name("presence-phones".into()).spawn(read_loop).ok().map(|h| h.thread().clone());
        (writer, reader)
    });
    if changed && let Some(w) = writer {
        w.unpark();
    }
}

/// Whether this module's writer runs (a window reported its screen): it alone writes
/// `last_input_ms` then, so `push.rs` doesn't.
pub fn writes_input() -> bool {
    STARTED.get().is_some_and(|(writer, _)| writer.is_some())
}

/// `screen` as of `now`: one the windows stopped reporting no longer has the keyboard, so
/// `active` drops when polling stops.
fn current(screen: &Screen, at: Option<Instant>, now: Instant) -> Screen {
    let fresh = at.is_some_and(|at| now.saturating_duration_since(at) < SCREEN_STALE);
    Screen { key: screen.key && fresh, ..screen.clone() }
}

/// The app is quitting: say this Mac is no longer active, best effort and briefly.
pub fn quit() {
    let Some(core) = with(|s| s.core.clone()) else { return };
    if cfg!(test) || STARTED.get().is_none() {
        return;
    }
    let params = json!({ "name": APP_DOC });
    let Ok(current) = core.call_timeout("doc.get", params, QUIT_WAIT) else { return };
    let value = merge(current.get("value").unwrap_or(&Value::Null), json!({ "active": false, "rings": false, "focused": null, "visible": [], "updated_ms": crate::push::now_ms() }));
    let version = current.get("version").cloned().unwrap_or(json!(0));
    if let Err(e) = core.call_timeout("doc.set", json!({ "name": APP_DOC, "version": version, "value": value }), QUIT_WAIT) {
        tracing::debug!("presence on quit: {e}");
    }
}

/// Documents changed (`hc::Pushed::doc_names`): when a phone may have opened or left a
/// terminal, its documents are read again within a second.
pub fn poke(names: &[String]) {
    if !wants_read(names) {
        return;
    }
    with(|s| s.poked = true);
    if let Some((_, Some(reader))) = STARTED.get() {
        reader.unpark();
    }
}

/// A phone's document changed, or one that can't be told apart ("": events were missed).
fn wants_read(names: &[String]) -> bool {
    names.iter().any(|n| n.is_empty() || n == MOBILE_DOC)
}

/// Whether a phone has this terminal open now: its toast, sound and system notification are
/// left out. `addr` as this core names it.
pub fn phone_is_reading(addr: &str) -> bool {
    with(|s| is_reading(&s.phones, addr, crate::push::now_ms()))
}

fn is_reading(phones: &HashMap<String, u64>, addr: &str, now: u64) -> bool {
    phones.get(addr).is_some_and(|&until| until > now)
}

/// Whether this Mac plays attention sounds (an agent finished or needs you): only the Mac the
/// person used last among those that ring, so one Mac rings, not every one in the house. With
/// a phone registered, one that sat idle 10 minutes stays quiet: the phone gets the push then
/// (`push.rs`). Without one, the Mac used last rings however long ago that was.
pub fn rings_here() -> bool {
    let (others, phone): (Vec<u64>, bool) = with(|s| (s.macs.values().filter(|m| m.rings).map(|m| m.ms).collect(), s.phone));
    rings(crate::push::last_input_ms(), &others, phone, crate::push::now_ms())
}

/// Whether this is the Mac the person used last: its input is at least as recent as every other
/// Mac running Herdr that this core reaches, whatever their sounds (`rings_here` counts only Macs
/// that ring) and however long ago. System notifications go only here (system_notify.rs), so
/// exactly one Mac posts them even when every Mac sits idle. With no other Mac known, or where
/// input time can't be told (not macOS), this Mac counts: better twice than nowhere.
pub fn used_last_here() -> bool {
    #[cfg(test)]
    if let Some(forced) = tests::USED_LAST.with(std::cell::Cell::get) {
        return forced;
    }
    let others: Vec<u64> = with(|s| s.macs.values().map(|m| m.ms).collect());
    used_last(crate::push::last_input_ms(), &others)
}

fn used_last(mine: Option<u64>, others: &[u64]) -> bool {
    let Some(mine) = mine else { return true };
    others.iter().all(|&t| t <= mine)
}

/// `mine`: this Mac's last input; None where it can't be told (not macOS): rings as before.
fn rings(mine: Option<u64>, others: &[u64], phone: bool, now: u64) -> bool {
    let Some(mine) = mine else { return true };
    let idle = now.saturating_sub(mine) >= crate::push::PRESENT_MS;
    !(phone && idle) && others.iter().all(|&t| t <= mine)
}

/// A phone entry that counts now.
#[derive(Debug, PartialEq)]
struct Reading {
    device: String,
    /// As the document names it (no machine prefix).
    terminal: String,
    /// As this core names it: `machine/tN` for another machine's document.
    addr: String,
    /// `until_ms`, at most `UNTIL_CAP_MS` past this Mac's clock when read.
    until: u64,
}

/// Each phone entry's `until_ms` and when it last changed, by (machine, device id); "" is this
/// core. A phone whose clock runs ahead can't silence a terminal for good: its entry is capped,
/// and dropped once it stops changing.
#[derive(Default)]
struct Tracker(HashMap<(String, String), (u64, Instant)>);

impl Tracker {
    /// The entries of `machine`'s ("" for this core) `herdr-mobile-presence` value that count now.
    fn observe(&mut self, machine: &str, doc: &Value, now_ms: u64, now: Instant) -> Vec<Reading> {
        let mut out = Vec::new();
        let mut present = HashSet::new();
        for (device, d) in doc.get("devices").and_then(Value::as_object).into_iter().flatten() {
            let terminal = d.get("terminal").and_then(Value::as_str).filter(|t| !t.is_empty() && !t.contains('/'));
            let (Some(terminal), Some(until)) = (terminal, d.get("until_ms").and_then(Value::as_u64)) else { continue };
            present.insert(device.clone());
            let key = (machine.to_owned(), device.clone());
            let changed = match self.0.get(&key) {
                Some((was, at)) if *was == until => *at,
                _ => now,
            };
            self.0.insert(key, (until, changed));
            let until = until.min(now_ms + UNTIL_CAP_MS);
            if until > now_ms && now.saturating_duration_since(changed) <= UNCHANGED_FOR {
                let addr = if machine.is_empty() { terminal.to_owned() } else { format!("{machine}/{terminal}") };
                out.push(Reading { device: device.clone(), terminal: terminal.to_owned(), addr, until });
            }
        }
        self.0.retain(|(m, d), _| m != machine || present.contains(d));
        out
    }
}

/// Whether a phone still has `addr` open, read fresh from its core's document (an alert about
/// to be held back for it: the cache can be seconds old, and the phone may just have left).
/// A read that fails or is slow says no, so the alert goes out. Blocks up to a second.
pub fn still_reading(core: &Core, addr: &str) -> bool {
    !reading_within(core, addr, RECHECK_WAIT).is_empty()
}

/// The phones (device ids) that have `addr` open now, read from its own core's document:
/// `machine/tN` is `tN` in `machine`'s. A read that fails or is slow gives none, so every phone
/// still gets the push.
pub fn phones_reading(core: &Core, addr: &str) -> HashSet<String> {
    reading_within(core, addr, READ_WAIT)
}

fn reading_within(core: &Core, addr: &str, wait: Duration) -> HashSet<String> {
    let (machine, terminal) = addr.split_once('/').unwrap_or(("", addr));
    let mut params = json!({ "name": MOBILE_DOC });
    if !machine.is_empty() {
        params["on"] = json!(machine);
    }
    match core.call_timeout("doc.get", params, wait) {
        Ok(doc) => devices_reading(machine, doc.get("value").unwrap_or(&Value::Null), terminal, crate::push::now_ms()),
        Err(e) => {
            tracing::debug!("phones reading {addr}: {e}");
            HashSet::new()
        }
    }
}

/// The phones (device ids, as in `herdr-mobile-devices`) that have `terminal` open now, from
/// `machine`'s ("" for this core) `herdr-mobile-presence` value: pushes about it skip them.
pub fn devices_reading(machine: &str, doc: &Value, terminal: &str, now: u64) -> HashSet<String> {
    let readings = with(|s| s.tracker.observe(machine, doc, now, Instant::now()));
    readings.into_iter().filter(|r| r.terminal == terminal).map(|r| r.device).collect()
}

/// `old` with `fields` set over it: whatever else another writer put there stays.
pub fn merge(old: &Value, fields: Value) -> Value {
    let mut out = old.as_object().cloned().unwrap_or_else(Map::new);
    if let Value::Object(fields) = fields {
        out.extend(fields);
    }
    Value::Object(out)
}

/// The part of `herdr-app-presence` this module owns, minus `updated_ms`.
#[derive(Clone, Debug, PartialEq)]
struct Fields {
    machine: String,
    focused: Option<String>,
    visible: Vec<String>,
    active: bool,
    rings: bool,
}

fn fields(machine: &str, screen: &Screen, last_input: Option<u64>, now: u64) -> Fields {
    // Without a way to tell input (not macOS), having the keyboard is enough.
    let used = last_input.is_none_or(|t| now.saturating_sub(t) < ACTIVE_INPUT_MS);
    Fields { machine: machine.to_owned(), focused: screen.focused.clone(), visible: screen.visible.iter().cloned().collect(), active: screen.key && used, rings: screen.rings }
}

/// What this module writes. `last_input_ms` goes with `updated_ms`, read at the same moment
/// from the same epoch clock, so a phone can tell how long the Mac has been idle from
/// `updated_ms - last_input_ms` (push.rs writes it too, less often).
fn value(f: &Fields, last_input: Option<u64>, now: u64) -> Value {
    let mut v = json!({ "machine": f.machine, "focused": f.focused, "visible": f.visible, "active": f.active, "rings": f.rings, "updated_ms": now });
    if let Some(t) = last_input {
        v["last_input_ms"] = json!(t.min(now));
    }
    v
}

/// Whether to write `now_fields`: when they changed (but not within 2 s of the last write), and
/// every 60 s regardless. Scheduled on the monotonic clock: a wall clock set back or forward
/// mustn't stop or flood the writes (epoch ms are only what's written).
fn due(last: Option<&(Fields, Instant)>, now_fields: &Fields, now: Instant) -> bool {
    match last {
        None => true,
        Some((f, at)) => now >= *at + HEARTBEAT || (f != now_fields && now >= *at + WRITE_GAP),
    }
}

fn run() {
    let mut written: Option<(Fields, Instant)> = None;
    let mut written_to: Option<Arc<Core>> = None;
    let mut retry_at: Option<Instant> = None;
    let mut wake = Instant::now();
    loop {
        // Woken by a new screen, else at the next time something could change (see `next_wake`).
        std::thread::park_timeout(wake.saturating_duration_since(Instant::now()));
        let (core, screen, screen_at) = with(|s| (s.core.clone(), current(&s.screen, s.screen_at, Instant::now()), s.screen_at));
        let Some(core) = core else {
            wake = Instant::now() + HEARTBEAT;
            continue;
        };
        // A new core (the app reconnected) gets the whole value at once.
        if !written_to.as_ref().is_some_and(|c| Arc::ptr_eq(c, &core)) {
            (written, retry_at) = (None, None);
            written_to = Some(core.clone());
        }
        let (now, last_input, tick) = (crate::push::now_ms(), crate::push::last_input_ms(), Instant::now());
        let f = fields(&crate::push::core_name(&core), &screen, last_input, now);
        if retry_at.is_none_or(|at| tick >= at) && due(written.as_ref(), &f, tick) {
            match crate::push::set_doc(&core, APP_DOC, None, |old| merge(old, value(&f, last_input, now))) {
                Ok(()) => (written, retry_at) = (Some((f.clone(), tick)), None),
                Err(e) => {
                    tracing::debug!("presence: {e}");
                    // Again after the gap, not every half second.
                    retry_at = Some(tick + WRITE_GAP);
                }
            }
        }
        let pending = written.as_ref().is_some_and(|(w, _)| *w != f);
        let idle_in = last_input.map(|t| Duration::from_millis((t + ACTIVE_INPUT_MS).saturating_sub(now)));
        wake = next_wake(tick, written.as_ref().map(|(_, at)| *at), pending, retry_at, screen.key.then_some(screen_at).flatten(), f.active.then_some(idle_in).flatten());
    }
}

/// When the writer looks again: the heartbeat, the end of the 2 s gap for a change waiting
/// on it, a retry, the moment a reported screen goes stale, and the moment the Mac counts as
/// idle (`idle_in`, while active). Never later than a heartbeat, never sooner than 50 ms.
fn next_wake(now: Instant, written_at: Option<Instant>, pending: bool, retry_at: Option<Instant>, keyed_screen_at: Option<Instant>, idle_in: Option<Duration>) -> Instant {
    let mut at = written_at.map_or(now, |w| w + HEARTBEAT).min(now + HEARTBEAT);
    if pending && let Some(w) = written_at {
        at = at.min(w + WRITE_GAP);
    }
    for t in [retry_at, keyed_screen_at.map(|s| s + SCREEN_STALE), idle_in.map(|d| now + d)].into_iter().flatten() {
        at = at.min(t);
    }
    at.max(now + Duration::from_millis(50))
}

/// Reads the phones' documents: every 5 s, or within a second of a document changing.
fn read_loop() {
    let mut read_at: Option<Instant> = None;
    // Whether any core has a phone registered, and when that was checked.
    let mut registered: Option<(bool, Instant)> = None;
    loop {
        let (core, poked) = with(|s| (s.core.clone(), s.poked));
        let wait = if poked { MOBILE_GAP } else { MOBILE_EVERY };
        let due = read_at.map_or(Instant::now(), |at| at + wait);
        if Instant::now() < due {
            std::thread::park_timeout(due.saturating_duration_since(Instant::now()));
            continue;
        }
        let Some(core) = core else {
            std::thread::park_timeout(MOBILE_EVERY);
            continue;
        };
        with(|s| s.poked = false);
        read_at = Some(Instant::now());
        if registered.is_none_or(|(_, at)| at.elapsed() >= PHONES_EVERY) {
            registered = Some((any_phone(&core), Instant::now()));
        }
        let others = other_machines(&core);
        let phone = registered.is_some_and(|(any, _)| any);
        let phones = if phone { read_phones(&core, &others) } else { HashMap::new() };
        let was = with(|s| s.macs.clone());
        let macs = read_macs(&core, &others, &was);
        with(|s| (s.phones, s.macs, s.phone) = (phones, macs, phone));
    }
}

/// Whether a phone is registered (`herdr-mobile-devices`) on this core or one it reaches.
fn any_phone(core: &Core) -> bool {
    let has = |params: Value| {
        core.call_timeout("doc.get", params, READ_WAIT).ok().is_some_and(|d| d.get("value").and_then(Value::as_object).is_some_and(|o| !o.is_empty()))
    };
    if has(json!({ "name": crate::push::DEVICES_DOC })) {
        return true;
    }
    let own = crate::push::core_name(core);
    let machines = core.call_timeout("machine.list", json!({}), READ_WAIT).ok();
    machines
        .as_ref()
        .and_then(|m| m.get("machines"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|m| m.get("name").and_then(Value::as_str).filter(|n| !n.is_empty() && *n != own))
        .any(|name| has(json!({ "name": crate::push::DEVICES_DOC, "on": name })))
}

/// The machines this core reaches, by name, without itself.
fn other_machines(core: &Core) -> Vec<String> {
    let own = crate::push::core_name(core);
    let machines = core.call_timeout("machine.list", json!({}), READ_WAIT).ok();
    let names = machines.as_ref().and_then(|m| m.get("machines")).and_then(Value::as_array).into_iter().flatten();
    names.filter_map(|m| m.get("name").and_then(Value::as_str).filter(|n| !n.is_empty() && *n != own).map(str::to_owned)).collect()
}

/// Each other Mac's last input, from its `herdr-app-presence`. A machine with none (no Herdr
/// app, not a Mac) is left out: it can't silence this one. One that doesn't answer in time keeps
/// what `was` read last, so a slow link doesn't flip the ring.
fn read_macs(core: &Core, others: &[String], was: &HashMap<String, MacInput>) -> HashMap<String, MacInput> {
    let mut macs = HashMap::new();
    for name in others {
        let t = match core.call_timeout("doc.get", json!({ "name": APP_DOC, "on": name }), READ_WAIT) {
            Ok(d) => mac_input(d.get("value").unwrap_or(&Value::Null)),
            Err(_) => was.get(name).copied(),
        };
        if let Some(t) = t {
            macs.insert(name.clone(), t);
        }
    }
    macs
}

/// Another Mac's last input and whether it rings (sounds on, outside quiet hours).
#[derive(Clone, Copy, Debug, PartialEq)]
struct MacInput {
    ms: u64,
    rings: bool,
}

/// A Mac's last input from its `herdr-app-presence` value. An app from before `rings` was
/// written rings everywhere, so its absence counts as ringing.
fn mac_input(doc: &Value) -> Option<MacInput> {
    let ms = doc.get("last_input_ms").and_then(Value::as_u64)?;
    Some(MacInput { ms, rings: doc.get("rings").and_then(Value::as_bool) != Some(false) })
}

/// Every phone's open terminal, from this core's document and each machine's it reaches.
fn read_phones(core: &Core, others: &[String]) -> HashMap<String, u64> {
    let mut docs: Vec<(String, Value)> = Vec::new();
    if let Ok(d) = core.call_timeout("doc.get", json!({ "name": MOBILE_DOC }), READ_WAIT) {
        docs.push((String::new(), d.get("value").cloned().unwrap_or(Value::Null)));
    }
    for name in others {
        if let Ok(d) = core.call_timeout("doc.get", json!({ "name": MOBILE_DOC, "on": name }), READ_WAIT) {
            docs.push((name.clone(), d.get("value").cloned().unwrap_or(Value::Null)));
        }
    }
    let (now_ms, now) = (crate::push::now_ms(), Instant::now());
    let readings: Vec<Reading> = with(|s| docs.iter().flat_map(|(machine, doc)| s.tracker.observe(machine, doc, now_ms, now)).collect());
    let mut phones = HashMap::new();
    for r in readings {
        let latest = phones.entry(r.addr).or_insert(0u64);
        *latest = (*latest).max(r.until);
    }
    phones
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    thread_local! {
        /// Tests that post notifications say whether this is the Mac used last, not the real input clock.
        pub(crate) static USED_LAST: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    }

    pub(crate) fn set_used_last(used_last: Option<bool>) {
        USED_LAST.with(|c| c.set(used_last));
    }

    fn addrs(readings: &[Reading]) -> HashMap<String, u64> {
        readings.iter().map(|r| (r.addr.clone(), r.until)).collect()
    }

    #[test]
    fn a_phone_reads_a_terminal_until_its_entry_runs_out() {
        let doc = json!({"devices": {
            "A": {"terminal": "t7", "name": "Kyle's iPhone", "until_ms": 2000},
            "B": {"terminal": "t3", "until_ms": 500},
        }});
        let phones = addrs(&Tracker::default().observe("", &doc, 1000, Instant::now()));
        assert!(is_reading(&phones, "t7", 1000));
        assert!(!is_reading(&phones, "t7", 2000), "until_ms is exclusive");
        assert!(!is_reading(&phones, "t3", 1000), "expired");
        assert!(!is_reading(&phones, "t9", 1000), "nobody has it");
    }

    #[test]
    fn another_machines_phones_name_its_terminals_by_machine() {
        let doc = json!({"devices": {"A": {"terminal": "t7", "until_ms": 2000}}});
        let r = Tracker::default().observe("studio", &doc, 1000, Instant::now());
        assert_eq!(r, vec![Reading { device: "A".into(), terminal: "t7".into(), addr: "studio/t7".into(), until: 2000 }]);
    }

    #[test]
    fn a_phone_clock_far_ahead_is_capped_at_90_seconds() {
        let doc = json!({"devices": {"A": {"terminal": "t7", "until_ms": 10_000_000_000u64}}});
        let phones = addrs(&Tracker::default().observe("", &doc, 1_000, Instant::now()));
        assert_eq!(phones["t7"], 1_000 + UNTIL_CAP_MS);
        assert!(is_reading(&phones, "t7", 1_000 + UNTIL_CAP_MS - 1));
        assert!(!is_reading(&phones, "t7", 1_000 + UNTIL_CAP_MS), "the cache runs out on its own");
    }

    #[test]
    fn an_entry_that_stops_changing_for_90_seconds_is_dead() {
        let far = 10_000_000_000u64;
        let doc = |until: u64| json!({"devices": {"A": {"terminal": "t7", "until_ms": until}}});
        let mut t = Tracker::default();
        let t0 = Instant::now();
        assert_eq!(t.observe("", &doc(far), 0, t0).len(), 1);
        // Same value read again and again: still counts for 90 s, then not.
        assert_eq!(t.observe("", &doc(far), 60_000, t0 + Duration::from_secs(60)).len(), 1);
        assert_eq!(t.observe("", &doc(far), 90_000, t0 + UNCHANGED_FOR).len(), 1);
        assert!(t.observe("", &doc(far), 91_000, t0 + UNCHANGED_FOR + Duration::from_secs(1)).is_empty());
        // A phone that refreshes it every 20 s keeps counting.
        let mut t = Tracker::default();
        for i in 0..10u64 {
            let r = t.observe("", &doc(far + i), i * 20_000, t0 + Duration::from_secs(i * 20));
            assert_eq!(r.len(), 1, "refresh {i}");
        }
        // Entries are tracked per machine and device: another machine's doesn't reset it.
        let mut t = Tracker::default();
        t.observe("", &doc(far), 0, t0);
        t.observe("studio", &doc(far + 1), 0, t0 + Duration::from_secs(80));
        assert!(t.observe("", &doc(far), 0, t0 + Duration::from_secs(100)).is_empty());
        // Gone from the document and back: counts afresh.
        t.observe("", &json!({"devices": {}}), 0, t0 + Duration::from_secs(101));
        assert_eq!(t.observe("", &doc(far), 0, t0 + Duration::from_secs(102)).len(), 1);
    }

    #[test]
    fn only_the_mac_used_last_rings_and_with_a_phone_none_after_10_idle_minutes() {
        let now = 100 * 60 * 1000;
        let min = 60 * 1000;
        for phone in [true, false] {
            // Alone, in use: rings.
            assert!(rings(Some(now - 5_000), &[], phone, now));
            // Another Mac used more recently: that one rings, not this.
            assert!(!rings(Some(now - 5 * min), &[now - 10_000], phone, now));
            assert!(rings(Some(now - 10_000), &[now - 5 * min], phone, now), "this one is the latest");
            assert!(rings(Some(now - 10_000), &[now - 10_000], phone, now), "a tie rings: better twice than not at all");
            assert!(rings(Some(now - 10 * min + 1), &[], phone, now));
            // Can't tell input (not macOS): rings as before.
            assert!(rings(None, &[now], phone, now));
        }
        // Idle 10 minutes with a phone: quiet, whatever the others did (the phone has it).
        assert!(!rings(Some(now - 10 * min), &[], true, now));
        assert!(!rings(Some(now - 30 * min), &[now - 60 * min], true, now));
        // No phone to push to: the Mac used last still rings, however long ago.
        assert!(rings(Some(now - 30 * min), &[now - 60 * min], false, now));
        assert!(!rings(Some(now - 60 * min), &[now - 30 * min], false, now));
    }

    #[test]
    fn system_notifications_go_to_the_mac_used_last_however_long_ago() {
        let (now, min) = (1_000 * 60_000, 60_000);
        assert!(used_last(Some(now - 5_000), &[]), "no other Mac known: this one");
        assert!(used_last(Some(now - 5_000), &[now - min]), "used after the other");
        assert!(!used_last(Some(now - min), &[now - 5_000]), "another Mac was used since");
        assert!(used_last(Some(now - 300 * min), &[now - 600 * min]), "everyone away: the one used last still posts");
        assert!(used_last(Some(now - min), &[now - min]), "a tie posts on both: better twice than nowhere");
        assert!(used_last(None, &[now]), "input time unknown (not macOS): as before");
    }

    #[test]
    fn a_mac_counts_with_its_last_input_only_while_it_rings() {
        let input = |ms, rings| Some(MacInput { ms, rings });
        assert_eq!(mac_input(&json!({"last_input_ms": 123, "rings": true})), input(123, true));
        assert_eq!(mac_input(&json!({"last_input_ms": 123})), input(123, true), "an older app rings everywhere");
        assert_eq!(mac_input(&json!({"last_input_ms": 123, "rings": false})), input(123, false), "sounds off or quiet hours: still in use");
        assert_eq!(mac_input(&json!({"rings": true})), None, "no input clock: can't silence anyone");
        assert_eq!(mac_input(&Value::Null), None);
    }

    #[test]
    fn other_macs_input_is_read_from_their_presence_and_fails_open() {
        let (core, sent) = crate::hc::recording();
        let was = HashMap::from([("studio".to_owned(), MacInput { ms: 7, rings: true })]);
        assert!(read_macs(&core, &["studio".into()], &was).is_empty(), "no input in its document: can't silence this Mac");
        assert_eq!(sent.lock().unwrap()[0]["params"], json!({"name": APP_DOC, "on": "studio"}));
        assert!(read_macs(&crate::hc::offline(), &["studio".into()], &HashMap::new()).is_empty());
        assert_eq!(read_macs(&crate::hc::offline(), &["studio".into()], &was), was, "a read that fails keeps the last one");
    }

    #[test]
    fn malformed_phone_entries_are_ignored() {
        let doc = json!({"devices": {
            "A": {"terminal": "", "until_ms": 2000},
            "B": {"terminal": "t1"},
            "C": {"terminal": "x/t1", "until_ms": 2000},
            "D": "nope",
        }});
        let mut t = Tracker::default();
        assert!(t.observe("", &doc, 0, Instant::now()).is_empty());
        assert!(t.observe("", &Value::Null, 0, Instant::now()).is_empty());
        assert!(t.observe("", &json!({"devices": []}), 0, Instant::now()).is_empty());
    }

    #[test]
    fn only_the_phone_reading_a_terminal_misses_its_push() {
        let doc = json!({"devices": {
            "A": {"terminal": "t7", "until_ms": 2000},
            "B": {"terminal": "t3", "until_ms": 2000},
            "C": {"terminal": "t7", "until_ms": 900},
        }});
        // A machine name of its own: the tracker is shared with other tests.
        let m = "test-only-the-phone-reading";
        assert_eq!(devices_reading(m, &doc, "t7", 1000), HashSet::from(["A".to_owned()]));
        assert!(devices_reading(m, &doc, "t7", 2000).is_empty());
        assert!(devices_reading(m, &Value::Null, "t7", 0).is_empty());
    }

    #[test]
    fn a_focused_terminal_off_screen_is_not_focused() {
        let visible: BTreeSet<String> = ["t1".to_owned(), "studio/t2".to_owned()].into();
        assert_eq!(Screen::new(Some("t1".into()), visible.clone(), true).focused.as_deref(), Some("t1"));
        assert_eq!(Screen::new(Some("studio/t2".into()), visible.clone(), true).focused.as_deref(), Some("studio/t2"));
        assert_eq!(Screen::new(Some("t9".into()), visible.clone(), true).focused, None, "hidden behind Fleet or a mod layout");
        assert_eq!(Screen::new(Some("t1".into()), BTreeSet::new(), true).focused, None);
    }

    #[test]
    fn a_screen_the_windows_stopped_reporting_loses_the_keyboard() {
        let screen = Screen::new(Some("t1".into()), ["t1".to_owned()].into(), true);
        let t0 = Instant::now();
        assert!(current(&screen, Some(t0), t0 + Duration::from_millis(1_900)).key);
        assert!(!current(&screen, Some(t0), t0 + SCREEN_STALE).key);
        assert!(!current(&screen, None, t0).key, "never reported");
        assert_eq!(current(&screen, Some(t0), t0 + SCREEN_STALE).focused.as_deref(), Some("t1"));
        let f = fields("m", &current(&screen, Some(t0), t0 + SCREEN_STALE), None, 0);
        assert!(!f.active);
    }

    #[test]
    fn only_a_phones_document_or_missed_events_wake_the_reader() {
        assert!(wants_read(&["herdr-app".into(), MOBILE_DOC.into()]));
        assert!(wants_read(&[String::new()]), "missed events: can't tell");
        assert!(!wants_read(&["herdr-app".into(), APP_DOC.into()]));
        assert!(!wants_read(&[]));
    }

    #[test]
    fn the_writer_wakes_for_the_next_thing_that_could_change() {
        let t0 = Instant::now();
        let s = |n: u64| Duration::from_secs(n);
        // Nothing pending: the heartbeat.
        assert_eq!(next_wake(t0, Some(t0), false, None, None, None), t0 + HEARTBEAT);
        // A change waiting on the 2 s gap.
        assert_eq!(next_wake(t0 + s(1), Some(t0), true, None, None, None), t0 + WRITE_GAP);
        // A keyed screen goes stale 2 s after it was reported.
        assert_eq!(next_wake(t0, Some(t0), false, None, Some(t0), None), t0 + SCREEN_STALE);
        // The Mac turns idle in 30 s.
        assert_eq!(next_wake(t0, Some(t0), false, None, None, Some(s(30))), t0 + s(30));
        assert_eq!(next_wake(t0, Some(t0), false, Some(t0 + s(2)), None, None), t0 + s(2), "retry");
        // Never busy-loops, never sleeps past a heartbeat.
        assert_eq!(next_wake(t0, None, false, None, None, None), t0 + Duration::from_millis(50));
        // Written long ago (built forward from it: an Instant can't go before boot on Windows).
        let long_ago = t0;
        let later = long_ago + s(600);
        assert_eq!(next_wake(later, Some(long_ago), false, None, None, None), later + Duration::from_millis(50));
    }

    #[test]
    fn the_last_look_before_holding_an_alert_back_fails_open() {
        // No core: the alert goes out.
        assert!(!still_reading(&crate::hc::offline(), "t7"));
        assert!(!still_reading(&crate::hc::offline(), "studio/t7"));
        // A core whose document has no such entry (the phone left): the alert goes out.
        let (core, sent) = crate::hc::recording();
        assert!(!still_reading(&core, "studio/t7"));
        assert_eq!(sent.lock().unwrap()[0]["params"], json!({"name": MOBILE_DOC, "on": "studio"}));
    }

    #[test]
    fn a_remote_terminals_phones_are_read_on_its_machine_and_fail_open() {
        assert!(phones_reading(&crate::hc::offline(), "studio/t7").is_empty(), "no answer: every phone gets it");
        let (core, sent) = crate::hc::recording();
        assert!(phones_reading(&core, "studio/t7").is_empty());
        assert!(phones_reading(&core, "t3").is_empty());
        let sent = sent.lock().unwrap();
        assert_eq!(sent[0]["params"], json!({"name": MOBILE_DOC, "on": "studio"}));
        assert_eq!(sent[1]["params"], json!({"name": MOBILE_DOC}));
    }

    #[test]
    fn writers_keep_each_others_fields() {
        let old = json!({"last_input_ms": 5, "machine": "old", "extra": true});
        let new = merge(&old, json!({"machine": "studio", "focused": null}));
        assert_eq!(new, json!({"last_input_ms": 5, "machine": "studio", "focused": null, "extra": true}));
        assert_eq!(merge(&new, json!({"last_input_ms": 9}))["machine"], "studio");
        assert_eq!(merge(&Value::Null, json!({"last_input_ms": 9})), json!({"last_input_ms": 9}));
    }

    #[test]
    fn active_means_the_keyboard_and_input_in_the_last_two_minutes() {
        let screen = Screen { focused: Some("t7".into()), visible: ["t7".to_owned(), "studio/t1".to_owned()].into(), key: true, rings: true };
        let now = 10 * 60 * 1000;
        assert!(fields("m", &screen, Some(now - 1000), now).active);
        assert!(!fields("m", &screen, Some(now - ACTIVE_INPUT_MS), now).active);
        assert!(fields("m", &screen, None, now).active, "no input clock: the keyboard decides");
        assert!(!fields("m", &Screen { key: false, ..screen.clone() }, Some(now), now).active);
        let v = value(&fields("m", &screen, None, now), None, now);
        assert_eq!(v, json!({"machine": "m", "focused": "t7", "visible": ["studio/t1", "t7"], "active": true, "rings": true, "updated_ms": now}));
    }

    #[test]
    fn last_input_and_updated_come_from_the_same_clock_in_the_same_write() {
        let screen = Screen { focused: None, visible: BTreeSet::new(), key: false, rings: true };
        let now = 1_797_000_000_000;
        let v = value(&fields("m", &screen, Some(now - 30_000), now), Some(now - 30_000), now);
        assert_eq!(v["updated_ms"].as_u64().unwrap() - v["last_input_ms"].as_u64().unwrap(), 30_000, "the phone's idle age");
        // Never in the future of updated_ms, even if the input clock rounds up.
        assert_eq!(value(&fields("m", &screen, Some(now + 5), now), Some(now + 5), now)["last_input_ms"], now);
        // The push writer's field survives this writer's merge only when there's nothing newer.
        let old = json!({"last_input_ms": 1});
        assert_eq!(merge(&old, value(&fields("m", &screen, None, now), None, now))["last_input_ms"], 1);
    }

    #[test]
    fn going_idle_or_losing_the_keyboard_is_written_within_the_2_second_gap() {
        let screen = Screen { focused: Some("t7".into()), visible: ["t7".to_owned()].into(), key: true, rings: true };
        let input = 1_000_000u64;
        let t0 = Instant::now();
        let tick = |ms: u64| t0 + Duration::from_millis(ms - input);
        // Written while active, just after the last input.
        let at = input + 1_000;
        let was = fields("m", &screen, Some(input), at);
        assert!(was.active);
        let last = (was, tick(at));
        // Two minutes without input: inactive, written on the next check (well before the heartbeat).
        let idle_at = input + ACTIVE_INPUT_MS;
        let idle = fields("m", &screen, Some(input), idle_at);
        assert!(!idle.active);
        assert!(due(Some(&last), &idle, tick(idle_at)));
        // The window loses the keyboard a moment after a write: written once the 2 s gap is up.
        let unkeyed = fields("m", &Screen { key: false, ..screen.clone() }, Some(input), at + 500);
        assert!(!unkeyed.active);
        assert!(!due(Some(&last), &unkeyed, tick(at + 500)));
        assert!(due(Some(&last), &unkeyed, tick(at) + WRITE_GAP));
        assert!(WRITE_GAP < HEARTBEAT);
    }

    #[test]
    fn presence_is_written_on_change_at_most_every_2_seconds_and_every_minute() {
        let a = Fields { machine: "m".into(), focused: Some("t1".into()), visible: vec!["t1".into()], active: true, rings: true };
        let b = Fields { focused: Some("t2".into()), ..a.clone() };
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        // Turning sounds off (or quiet hours starting) is written like any change.
        assert!(due(Some(&(a.clone(), at(0))), &Fields { rings: false, ..a.clone() }, at(WRITE_GAP.as_millis() as u64)));
        assert!(due(None, &a, t0));
        let last = (a.clone(), at(10_000));
        assert!(!due(Some(&last), &a, at(11_000)), "unchanged");
        assert!(!due(Some(&last), &b, at(11_000)), "changed, but too soon");
        assert!(due(Some(&last), &b, at(12_000)));
        assert!(!due(Some(&last), &a, at(69_999)));
        assert!(due(Some(&last), &a, at(70_000)), "heartbeat");
    }
}
