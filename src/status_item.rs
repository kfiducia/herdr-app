//! Herdr's item in the macOS menu bar: what the agents need from you at a
//! glance while another app is in front, as the phone's Live Activity shows
//! it: the ram, then each count that isn't 0 (need you orange, working blue,
//! done green), or the ram alone and dimmed when all is quiet. Its
//! menu lists the waiting agents and the finished ones nobody has looked at,
//! and choosing one brings Herdr forward on it (`agent.focus`). The Dock icon
//! carries the same count, unless a mod has set the badge itself (`setBadge`).
//!
//! It follows the window's event feed (`Window::terminals_listed`), so it
//! lives exactly as long as the app runs. Other platforms count and show
//! nothing.

use std::cell::RefCell;

use serde_json::Value;

use crate::hc::status_word;

/// Rows of each kind the menu lists; the counts above them say how many more.
const MOST_ROWS: usize = 12;
/// A row's text, in characters, before it's cut with "…".
const ROW_CHARS: usize = 80;

/// One agent the menu lists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    /// Its address, as `agent.focus` takes it (`t2g`, `studio/t5x`).
    pub terminal: String,
    pub text: String,
    /// Since when it has waited or been done (epoch ms), oldest first.
    since: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Glance {
    pub needs_you: Vec<Row>,
    pub working: u32,
    pub done: Vec<Row>,
}

/// Counts the live terminals as the Live Activity does (`push::counts`), and
/// also counts an agent that asked for you with `herdr-ask` (Fleet's
/// `fleet.ask`, standing while it is on that turn and not at work again) as
/// needing you, as Fleet's lists show it. Muted terminals never need you.
pub fn glance(list: &Value) -> Glance {
    let mut glance = Glance::default();
    for t in list.get("terminals").and_then(Value::as_array).into_iter().flatten() {
        if t.get("state").and_then(Value::as_str) != Some("live") {
            continue;
        }
        let Some(terminal) = t.get("address").and_then(Value::as_str) else { continue };
        let status = t.get("status").unwrap_or(&Value::Null);
        let word = status_word(status).as_str();
        let labels = t.get("labels").unwrap_or(&Value::Null);
        let muted = crate::push::muted(labels);
        let turn = t.get("turn").and_then(Value::as_u64).unwrap_or(0);
        // The same rule the phone counts by (`asking`), so the two never disagree.
        let ask = if asking(t) { ask(labels, turn) } else { None };
        let waiting = blocked(t);
        let name = name(t);
        let row = |what: &str, since: u64| Row {
            terminal: terminal.to_owned(),
            text: cut(&if what.is_empty() { name.clone() } else { format!("{name} — {what}") }),
            since,
        };
        let wants = match (ask, waiting) {
            (Some(ask), _) => Some((ask.text, ask.at)),
            (None, Some(record)) => Some((
                record.get("msg").and_then(Value::as_str).unwrap_or("Waiting on you").to_owned(),
                t.get("status_ms").and_then(Value::as_u64).unwrap_or(0),
            )),
            (None, None) => None,
        };
        if let Some((what, since)) = wants.filter(|_| !muted) {
            glance.needs_you.push(row(&what, since));
        } else if word == Some("working") {
            glance.working += 1;
        } else if crate::push::finished_unseen(t, word) {
            glance.done.push(row("", t.get("status_ms").and_then(Value::as_u64).unwrap_or(0)));
        }
    }
    for rows in [&mut glance.needs_you, &mut glance.done] {
        rows.sort_by(|a, b| (a.since, &a.terminal).cmp(&(b.since, &b.terminal)));
    }
    glance
}

struct Ask {
    at: u64,
    text: String,
}

/// An agent that asked for you with `herdr-ask` and still stands by it: on that turn and not at
/// work again. The phone's Live Activity counts it as needing you too (`push::counts`).
/// A terminal with no status (a plain shell) never counts: its turn never moves, so the ask
/// would never end. Fleet likewise looks for asks only on agents, which have a status.
pub(crate) fn asking(t: &Value) -> bool {
    let word = status_word(t.get("status").unwrap_or(&Value::Null)).as_str();
    let turn = t.get("turn").and_then(Value::as_u64).unwrap_or(0);
    word.is_some_and(|w| w != "working") && ask(t.get("labels").unwrap_or(&Value::Null), turn).is_some()
}

/// What the agent asked, while it stands by it (`asking`): the push carries it, so the phone's
/// widgets keep the agent as needing you though its word is "done".
pub(crate) fn standing_ask(t: &Value) -> Option<String> {
    if !asking(t) {
        return None;
    }
    let turn = t.get("turn").and_then(Value::as_u64).unwrap_or(0);
    ask(t.get("labels").unwrap_or(&Value::Null), turn).map(|a| a.text)
}

/// `fleet.ask=<turn>|<epoch ms>|<kind>|<text>` while the terminal is still on that turn
/// (fleet-spaces/ask.js `activeAsk`).
fn ask(labels: &Value, turn: u64) -> Option<Ask> {
    let value = labels.get("fleet.ask")?.as_str()?;
    let mut parts = value.splitn(4, '|');
    let (asked, at, _kind, text) = (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
    (asked.parse::<u64>().ok()? == turn).then(|| Ask { at: at.parse().unwrap_or(0), text: text.to_owned() })
}

/// The waiting status: the root's, else the first blocked sub-agent's by id (as `push::message`).
fn blocked(t: &Value) -> Option<&Value> {
    let status = t.get("status")?;
    if status_word(status).as_str() == Some("blocked") {
        return Some(status);
    }
    let records = t.get("records")?.as_object()?;
    let mut ids: Vec<&String> = records.keys().collect();
    ids.sort();
    ids.into_iter().map(|id| &records[id]).find(|r| status_word(r).as_str() == Some("blocked"))
}

/// What Fleet calls it, else its title, its name, its folder, its address.
fn name(t: &Value) -> String {
    let text = |v: Option<&Value>| v.and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
    text(t.pointer("/labels/fleet.shown"))
        .or_else(|| text(t.get("title")).map(|title| crate::terminal::shown_title(&title).trim().to_owned()).filter(|s| !s.is_empty()))
        .or_else(|| text(t.get("name")))
        .or_else(|| text(t.get("cwd")).and_then(|cwd| cwd.trim_end_matches('/').rsplit('/').next().filter(|s| !s.is_empty()).map(str::to_owned)))
        .unwrap_or_else(|| t.get("address").and_then(Value::as_str).unwrap_or_default().to_owned())
}

fn cut(text: &str) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() <= ROW_CHARS {
        return text;
    }
    let mut cut: String = text.chars().take(ROW_CHARS - 1).collect();
    cut.truncate(cut.trim_end().len());
    cut.push('…');
    cut
}

/// The menu's first line: "2 need you · 5 working · 1 done", or that nothing is going on.
pub fn summary(glance: &Glance) -> String {
    let mut parts = Vec::new();
    if !glance.needs_you.is_empty() {
        parts.push(format!("{} need{} you", glance.needs_you.len(), if glance.needs_you.len() == 1 { "s" } else { "" }));
    }
    if glance.working > 0 {
        parts.push(format!("{} working", glance.working));
    }
    if !glance.done.is_empty() {
        parts.push(format!("{} done", glance.done.len()));
    }
    if parts.is_empty() { "No agents need you".to_owned() } else { parts.join(" · ") }
}

/// What the menu shows, in order: `None` is a separator, a row without a terminal a heading.
fn menu(glance: &Glance) -> Rows {
    let mut items = vec![Some((summary(glance), None))];
    for (heading, rows) in [("Needs you", &glance.needs_you), ("Done", &glance.done)] {
        if rows.is_empty() {
            continue;
        }
        items.push(None);
        items.push(Some((heading.to_owned(), None)));
        items.extend(rows.iter().take(MOST_ROWS).map(|r| Some((r.text.clone(), Some(r.terminal.clone())))));
        if rows.len() > MOST_ROWS {
            items.push(Some((format!("and {} more in Herdr", rows.len() - MOST_ROWS), None)));
        }
    }
    items
}

thread_local! {
    static SHOWN: RefCell<Option<Glance>> = const { RefCell::new(None) };
}

/// The terminals changed: show what they need, when that changed. Runs on the UI thread.
pub fn update(list: &Value) {
    let glance = glance(list);
    let changed = SHOWN.with_borrow_mut(|shown| {
        if shown.as_ref() == Some(&glance) {
            return false;
        }
        *shown = Some(glance.clone());
        true
    });
    if changed {
        crate::badge::set_by_app((!glance.needs_you.is_empty()).then(|| glance.needs_you.len().to_string()).as_deref());
        platform::show(&glance, menu(&glance), true);
    }
}

/// The core went away: say so instead of counts nobody can vouch for, until the next listing.
/// Runs on the UI thread.
pub fn disconnected() {
    SHOWN.set(None);
    crate::badge::set_by_app(None);
    platform::show(&Glance::default(), vec![Some(("Reconnecting to herdr-core…".to_owned(), None))], false);
}

/// The menu's rows (`menu`): `None` a separator, a row without a terminal a heading.
type Rows = Vec<Option<(String, Option<String>)>>;

#[cfg(target_os = "macos")]
mod platform {
    use std::cell::{Cell, RefCell};

    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject, Sel};
    use objc2::{AnyThread, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
    use objc2_app_kit::{
        NSApplication, NSCellImagePosition, NSColor, NSImage, NSMenu, NSMenuDelegate, NSMenuItem, NSStatusBar, NSStatusItem,
        NSVariableStatusItemLength,
    };
    use objc2_app_kit::NSForegroundColorAttributeName;
    use objc2_foundation::{NSAttributedString, NSData, NSDictionary, NSMutableAttributedString, NSSize, NSString};
    use serde_json::json;

    use super::{Glance, Rows};

    struct Item {
        status: Retained<NSStatusItem>,
        menu: Retained<NSMenu>,
        target: Retained<Target>,
    }

    thread_local! {
        static ITEM: RefCell<Option<Item>> = const { RefCell::new(None) };
        /// The menu is open: changes wait for it to close, so rows don't move under the pointer.
        static OPEN: Cell<bool> = const { Cell::new(false) };
        static PENDING: RefCell<Option<(Glance, Rows, bool)>> = const { RefCell::new(None) };
    }

    define_class!(
        // SAFETY: NSObject has no subclassing requirements, and Target doesn't implement Drop.
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[name = "HerdrStatusItemTarget"]
        struct Target;

        impl Target {
            /// A row was chosen: bring Herdr forward on its agent (the row's represented address).
            #[unsafe(method(open:))]
            fn open(&self, sender: &NSMenuItem) {
                let terminal = sender.representedObject().and_then(|o| o.downcast_ref::<NSString>().map(|s| s.to_string()));
                activate(self.mtm());
                if let Some(terminal) = terminal {
                    crate::mods::request(crate::mods::Request::Run { name: "agent.focus".into(), args: json!({ "terminal": terminal }) });
                }
            }

            /// "Show Herdr": just bring it forward.
            #[unsafe(method(front:))]
            fn front(&self, _sender: &NSMenuItem) {
                activate(self.mtm());
            }
        }

        unsafe impl NSObjectProtocol for Target {}

        unsafe impl NSMenuDelegate for Target {
            #[unsafe(method(menuWillOpen:))]
            fn menu_will_open(&self, _menu: &NSMenu) {
                OPEN.set(true);
            }

            #[unsafe(method(menuDidClose:))]
            fn menu_did_close(&self, _menu: &NSMenu) {
                OPEN.set(false);
                if let Some((glance, rows, connected)) = PENDING.take() {
                    draw(self.mtm(), &glance, &rows, connected);
                }
            }
        }
    );

    fn activate(mtm: MainThreadMarker) {
        #[allow(deprecated)]
        NSApplication::sharedApplication(mtm).activateIgnoringOtherApps(true);
    }

    /// The ram's head from the app icon (distribution/macos/dmg/ram.svg, cropped), as a template
    /// image so the menu bar colours it like its neighbours.
    fn ram(description: &str) -> Option<Retained<NSImage>> {
        static PDF: &[u8] = include_bytes!("../assets/icons/menubar-ram.pdf");
        let image = NSImage::initWithData(NSImage::alloc(), &NSData::with_bytes(PDF))?;
        image.setSize(NSSize { width: 18.0, height: 16.0 });
        image.setTemplate(true);
        image.setAccessibilityDescription(Some(&NSString::from_str(description)));
        Some(image)
    }

    fn menu_item(mtm: MainThreadMarker, title: &str, action: Option<Sel>, target: &Target, terminal: Option<&str>) -> Retained<NSMenuItem> {
        // SAFETY: the action is one of Target's methods, which take the sending item.
        let item = unsafe { NSMenuItem::initWithTitle_action_keyEquivalent(NSMenuItem::alloc(mtm), &NSString::from_str(title), action, &NSString::from_str("")) };
        if action.is_some() {
            // SAFETY: the target is kept alive in ITEM, which is never cleared, as long as the menu.
            let target: &AnyObject = target;
            unsafe { item.setTarget(Some(target)) };
            if let Some(terminal) = terminal {
                let terminal = NSString::from_str(terminal);
                let terminal: &AnyObject = &terminal;
                // SAFETY: an NSString, which the item retains.
                unsafe { item.setRepresentedObject(Some(terminal)) };
            }
        } else {
            item.setEnabled(false);
        }
        item
    }

    /// `connected`: false while the core is away, when the count can't be vouched for.
    pub fn show(glance: &Glance, rows: Rows, connected: bool) {
        let Some(mtm) = MainThreadMarker::new() else {
            tracing::warn!("menu bar status off the main thread");
            return;
        };
        if OPEN.get() {
            PENDING.set(Some((glance.clone(), rows, connected)));
            return;
        }
        draw(mtm, glance, &rows, connected);
    }

    fn draw(mtm: MainThreadMarker, glance: &Glance, rows: &Rows, connected: bool) {
        let headline = rows.first().and_then(|r| r.as_ref()).map_or_else(|| super::summary(glance), |(text, _)| text.clone());
        ITEM.with_borrow_mut(|slot| {
            let item = slot.get_or_insert_with(|| {
                let status = NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
                let menu = NSMenu::new(mtm);
                menu.setAutoenablesItems(false);
                status.setMenu(Some(&menu));
                let target: Retained<Target> = unsafe { msg_send![Target::alloc(mtm), init] };
                menu.setDelegate(Some(ProtocolObject::from_ref(&*target)));
                Item { status, menu, target }
            });
            if let Some(button) = item.status.button(mtm) {
                // The ram, then each count that isn't 0 in the Live Activity's colours: need you
                // orange, working blue, done green. All quiet (or no core): the ram alone, dimmed.
                button.setImage(ram(&headline).as_deref());
                button.setImagePosition(NSCellImagePosition::ImageLeading);
                button.setContentTintColor(None);
                let counts = [
                    (glance.needs_you.len(), NSColor::systemOrangeColor()),
                    (glance.working as usize, NSColor::systemBlueColor()),
                    (glance.done.len(), NSColor::systemGreenColor()),
                ];
                let title = NSMutableAttributedString::new();
                if connected {
                    for (n, color) in counts.iter().filter(|(n, _)| *n > 0) {
                        let color: &AnyObject = color;
                        // SAFETY: NSForegroundColorAttributeName takes an NSColor.
                        let attributes = NSDictionary::from_slices(&[unsafe { NSForegroundColorAttributeName }], &[color]);
                        let part = unsafe { NSAttributedString::initWithString_attributes(NSAttributedString::alloc(), &NSString::from_str(&format!(" {n}")), Some(&attributes)) };
                        title.appendAttributedString(&part);
                    }
                } else {
                    title.appendAttributedString(&NSAttributedString::from_nsstring(&NSString::from_str(" –")));
                }
                button.setAppearsDisabled(!connected || counts.iter().all(|(n, _)| *n == 0));
                button.setAttributedTitle(&title);
                button.setToolTip(Some(&NSString::from_str(&headline)));
            }
            item.menu.removeAllItems();
            for row in rows {
                let entry = match row {
                    None => NSMenuItem::separatorItem(mtm),
                    Some((text, None)) => menu_item(mtm, text, None, &item.target, None),
                    Some((text, Some(terminal))) => menu_item(mtm, text, Some(sel!(open:)), &item.target, Some(terminal)),
                };
                item.menu.addItem(&entry);
            }
            item.menu.addItem(&NSMenuItem::separatorItem(mtm));
            item.menu.addItem(&menu_item(mtm, "Show Herdr", Some(sel!(front:)), &item.target, None));
        });
    }
}

#[cfg(not(target_os = "macos"))]
mod platform {
    pub fn show(_glance: &super::Glance, _rows: super::Rows, _connected: bool) {}
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn list(terminals: Value) -> Value {
        json!({ "terminals": terminals })
    }

    #[test]
    fn a_standing_ask_gives_its_text_for_the_push() {
        let at = |status: &str, turn: u64, ask: &str| {
            json!({ "address": "t1", "state": "live", "status": { "state": status }, "turn": turn, "labels": { "fleet.ask": ask } })
        };
        assert_eq!(standing_ask(&at("done", 3, "3|1|decide|Run it on a | b?")).as_deref(), Some("Run it on a | b?"));
        assert_eq!(standing_ask(&at("done", 4, "3|1|decide|hi")), None, "the turn moved: answered");
        assert_eq!(standing_ask(&at("working", 3, "3|1|decide|hi")), None, "at work again");
        assert_eq!(standing_ask(&json!({ "address": "t1", "status": { "state": "done" }, "turn": 3 })), None);
    }

    #[test]
    fn blocked_and_asking_agents_need_you_oldest_first() {
        let g = glance(&list(json!([
            { "address": "t1", "state": "live", "turn": 3, "status": { "state": "blocked", "msg": "Allow Bash?" }, "status_ms": 200, "title": "Fix the build" },
            { "address": "studio/t2", "state": "live", "turn": 7, "status": { "state": "done" }, "labels": { "fleet.ask": "7|100|decide|Merge PR 27?", "fleet.shown": "Cyros" } },
            { "address": "t3", "state": "live", "status": { "state": "working" } },
        ])));
        assert_eq!(g.needs_you.iter().map(|r| (r.terminal.as_str(), r.text.as_str())).collect::<Vec<_>>(), [
            ("studio/t2", "Cyros — Merge PR 27?"),
            ("t1", "Fix the build — Allow Bash?"),
        ]);
        assert_eq!(g.working, 1);
        assert_eq!(summary(&g), "2 need you · 1 working");
    }

    #[test]
    fn an_ask_ends_with_its_turn_or_when_the_agent_works_again() {
        let g = glance(&list(json!([
            { "address": "t1", "state": "live", "turn": 8, "status": { "state": "idle" }, "labels": { "fleet.ask": "7|100|action|Run it", "herdr.seen": "8" } },
            { "address": "t2", "state": "live", "turn": 7, "status": { "state": "working" }, "labels": { "fleet.ask": "7|100|action|Run it" } },
        ])));
        assert!(g.needs_you.is_empty());
        assert_eq!(g.working, 1);
    }

    #[test]
    fn an_ask_on_a_terminal_with_no_status_does_not_need_you() {
        // A plain shell: it never reports, stays on turn 0, so the ask would never end.
        let shell = json!({ "address": "t1", "state": "live", "status": null, "reported": false, "turn": 0, "labels": { "fleet.ask": "0|100|action|Run it" } });
        assert_eq!(standing_ask(&shell), None);
        let g = glance(&list(json!([shell])));
        assert_eq!(summary(&g), "No agents need you");
    }

    #[test]
    fn a_blocked_sub_agent_needs_you_and_muted_ones_never_do() {
        let g = glance(&list(json!([
            { "address": "t1", "state": "live", "status": { "state": "working" }, "records": { "b": { "state": "blocked", "msg": "Allow Edit?" } }, "name": "api" },
            { "address": "t2", "state": "live", "status": { "state": "blocked" }, "labels": { "herdr.mute": "1" } },
            { "address": "t3", "state": "finished", "status": { "state": "blocked" } },
        ])));
        assert_eq!(g.needs_you.len(), 1);
        assert_eq!(g.needs_you[0].text, "api — Allow Edit?");
    }

    #[test]
    fn finished_turns_nobody_saw_are_done() {
        let g = glance(&list(json!([
            { "address": "t1", "state": "live", "turn": 4, "status": { "state": "idle" }, "labels": { "herdr.seen": "3" }, "cwd": "/Users/k/github/yakshave" },
            { "address": "t2", "state": "live", "turn": 4, "status": { "state": "idle" }, "labels": { "herdr.seen": "4" } },
        ])));
        assert_eq!(g.done.iter().map(|r| r.text.as_str()).collect::<Vec<_>>(), ["yakshave"]);
        assert_eq!(summary(&g), "1 done");
        assert_eq!(summary(&Glance::default()), "No agents need you");
    }

    #[test]
    fn the_menu_lists_needs_you_then_done_and_says_how_many_more() {
        let rows: Vec<Value> = (0..14).map(|i| json!({ "address": format!("t{i}"), "state": "live", "status": { "state": "blocked" }, "status_ms": i })).collect();
        let g = glance(&list(Value::Array(rows)));
        let menu = menu(&g);
        assert_eq!(menu[0], Some(("14 need you".into(), None)));
        assert_eq!(menu[2], Some(("Needs you".into(), None)));
        assert_eq!(menu[3].as_ref().unwrap().1.as_deref(), Some("t0"));
        assert_eq!(menu.last().unwrap(), &Some(("and 2 more in Herdr".into(), None)));
    }

    #[test]
    fn long_rows_are_cut() {
        let text = cut(&"word ".repeat(40));
        assert!(text.chars().count() <= ROW_CHARS);
        assert!(text.ends_with('…'));
    }
}
