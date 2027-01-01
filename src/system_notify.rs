//! Herdr's own alerts in the system's notifications, and `herdr://` links.
//!
//! Settings > Alerts picks the delivery (`notifications` in settings.json):
//! - `in_app` (default): a toast in Herdr's corner. One whose notification says
//!   `"system": true` (an agent that needs you, `notification.show`) is also
//!   posted to the system's notifications while no Herdr window is in front.
//! - `system`: every toast goes to the system's notifications instead (`"system":
//!   false` keeps one in the corner).
//!
//! Either way the system's notifications are used only on the Mac the person used
//! last (`presence::used_last_here`, however long ago), so exactly one Mac has
//! them even while the person is away; every other Mac shows the corner toast,
//! as `in_app` does there.
//!
//! Either way one alert is posted at most once, under its `tag` (`agent:<address>`),
//! so a newer alert about the same agent replaces the older one, going to the
//! agent takes it back, and a click on one from before a restart still finds
//! its agent. Phones get their push here too (push.rs decides). Clicking runs
//! the toast's action, as clicking the toast does; `herdr://` links go to a
//! terminal or a space the same way, from anywhere that opens a link. Mods'
//! own `systemNotify` notifications are alert.rs's.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::{LazyLock, Mutex};

use gpui::{App, SharedString, SystemNotification};
use serde_json::{Value, json};

use crate::mods::{self, Request};
use crate::settings::NotificationDelivery;

/// Notifications still remembered (their click runs an action): the platform
/// only reports clicks, so the oldest beyond this are taken down.
const KEPT: usize = 256;

/// Untagged toasts are posted as `<this run>/<overlay>`: overlay ids start over
/// each run, so a click on an older run's never runs a newer toast's action.
static RUN: LazyLock<String> = LazyLock::new(|| {
    format!("herdr-app/{:x}/", std::time::SystemTime::UNIX_EPOCH.elapsed().unwrap_or_default().as_nanos())
});

struct Posted {
    tag: String,
    overlay: String,
    action: Value,
    /// Posted instead of a toast (System delivery): closing the overlay takes it down.
    instead: bool,
}

thread_local! {
    /// What is posted now, oldest first.
    static POSTED: RefCell<VecDeque<Posted>> = const { RefCell::new(VecDeque::new()) };
}

/// Links and clicks that came before the app could take commands, run once it can.
static WAITING: Mutex<Vec<Value>> = Mutex::new(Vec::new());

/// Where a toast goes: the corner, the system's notifications, or both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Delivery {
    Toast,
    ToastAndSystem,
    System,
}

/// `note` is a toast's notification. `herdr_active`: a Herdr window is in front. `in_use`:
/// this is the Mac the person used last (`presence::used_last_here`); every Herdr sees the same
/// agents, and only that one posts to the system.
pub fn delivery(note: &Value, chosen: NotificationDelivery, herdr_active: bool, in_use: bool) -> Delivery {
    let system = note.get("system").and_then(Value::as_bool);
    let titled = note.get("title").and_then(Value::as_str).is_some_and(|t| !t.is_empty());
    if !titled || !in_use {
        return Delivery::Toast;
    }
    match chosen {
        NotificationDelivery::System if system != Some(false) => Delivery::System,
        NotificationDelivery::InApp if system == Some(true) && !herdr_active => Delivery::ToastAndSystem,
        _ => Delivery::Toast,
    }
}

/// Where a toast about to show goes, after giving phones their push (both deliveries).
pub fn route(note: &Value, chosen: NotificationDelivery, herdr_active: bool) -> Delivery {
    // Phones get it when nobody is at any Mac (push.rs decides, and only for this core's agents;
    // a `notification.show` note goes as a note, whoever it's about).
    if note.get("note").and_then(Value::as_bool) == Some(true) {
        crate::push::on_note(note);
    } else {
        crate::push::on_toast(note);
    }
    delivery(note, chosen, herdr_active, crate::presence::used_last_here())
}

/// The tag a toast is posted under: its own (`agent:<address>`), else this run's overlay id.
fn tag_for(note: &Value, overlay: &str) -> String {
    note.get("tag").and_then(Value::as_str).filter(|t| !t.is_empty()).map_or_else(|| format!("{}{overlay}", *RUN), str::to_owned)
}

/// Posts toast `overlay`'s notification to the system. `instead`: there is no toast.
pub fn post(note: &Value, overlay: &str, instead: bool, cx: &App) {
    let text = |k: &str| note.get(k).and_then(Value::as_str).unwrap_or_default().to_owned();
    let tag = tag_for(note, overlay);
    let action = note.get("action").filter(|a| a.get("name").and_then(Value::as_str).is_some()).cloned().unwrap_or(Value::Null);
    let dropped = remember(Posted { tag: tag.clone(), overlay: overlay.to_owned(), action, instead });
    for old in dropped {
        cx.dismiss_system_notification(&old).detach();
    }
    cx.show_system_notification(SystemNotification {
        tag: SharedString::from(tag),
        title: text("title").into(),
        body: text("body").into(),
        actions: Vec::new(),
    });
}

/// Keeps `posted`, replacing one with the same tag. Returns the tags let go of for room.
fn remember(posted: Posted) -> Vec<String> {
    POSTED.with_borrow_mut(|p| {
        p.retain(|old| old.tag != posted.tag);
        let mut dropped = Vec::new();
        while p.len() >= KEPT {
            dropped.extend(p.pop_front().map(|old| old.tag));
        }
        p.push_back(posted);
        dropped
    })
}

/// A click on one of Herdr's notifications: the action it runs, also for one
/// from before Herdr last started (restarted, or updated), whose tag still names
/// the terminal it's about. None: not Herdr's, or nothing to run.
pub fn clicked(tag: &str) -> Option<Value> {
    let posted = POSTED.with_borrow_mut(|p| {
        let i = p.iter().position(|old| old.tag == tag)?;
        p.remove(i).map(|old| old.action)
    });
    match posted {
        Some(action) => Some(action).filter(|a| !a.is_null()),
        None => remembered(tag),
    }
}

/// Closing toast `overlay` that went to the system instead takes the notification
/// down. Returns whether it was one.
pub fn withdraw_overlay(overlay: &str, cx: &App) -> bool {
    let tag = POSTED.with_borrow_mut(|p| {
        let i = p.iter().position(|old| old.overlay == overlay && old.instead)?;
        p.remove(i).map(|old| old.tag)
    });
    tag.map(|tag| cx.dismiss_system_notification(&tag).detach()).is_some()
}

/// Runs the links and clicks that opened the app, once it takes commands (`mods::install_policy`).
pub fn replay_waiting() {
    let waiting = std::mem::take(&mut *WAITING.lock().unwrap_or_else(|e| e.into_inner()));
    waiting.iter().for_each(run);
}

/// A toast tag a mod gives (`notify`, `openOverlay`) is posted as `mod:<mod>/<tag>`: it replaces
/// that mod's own toasts only, and can't stand for Herdr's `agent:` alerts or reach another mod's
/// `systemNotify` clicks (alert.rs). Mod names are folder names, so they hold no `/`.
pub fn scope_mod_tag(spec: &mut Value, mod_name: &str) {
    if spec.get("kind").and_then(Value::as_str) != Some("toast") {
        return;
    }
    if let Some(tag) = spec.pointer_mut("/notification/tag")
        && let Some(own) = tag.as_str().filter(|t| !t.is_empty())
    {
        *tag = json!(format!("mod:{mod_name}/{own}"));
    }
}

/// The action a tag Herdr gives (`agent:<address>`, a mod's `ask:<address>` as Fleet posts,
/// scoped to the mod) stands for.
fn remembered(tag: &str) -> Option<Value> {
    let tag = tag.strip_prefix("mod:").and_then(|t| t.split_once('/')).map_or(tag, |(_, own)| own);
    let terminal = tag.strip_prefix("agent:").or_else(|| tag.strip_prefix("ask:")).filter(|t| !t.is_empty())?;
    Some(json!({ "name": "agent.focus", "args": { "terminal": terminal } }))
}

/// What `notification.show` posts: the toast's notification and the attention sound to play.
#[derive(Debug, PartialEq)]
pub struct Shown {
    pub note: Value,
    pub sound: Option<&'static str>,
}

/// Reads `notification.show`'s arguments into the notification a toast takes,
/// rejecting what the toast would silently drop (a wrong level, a click that
/// runs no command).
pub fn from_command(args: &Value) -> Result<Shown, String> {
    let text = |k: &str| match args.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(format!("notification.show {k} must be a string")),
    };
    let title = text("title")?.filter(|t| !t.trim().is_empty()).ok_or("notification.show needs title")?;
    let body = text("body")?.unwrap_or_default();
    let level = text("level")?.unwrap_or_else(|| "info".into());
    if !matches!(level.as_str(), "info" | "success" | "warning" | "error") {
        return Err(format!("notification.show level is info, success, warning or error, not {level:?}"));
    }
    // `note`: pushed to phones as a note, not as an agent's alert.
    let mut note = json!({ "title": title, "body": body, "level": level, "note": true });
    if let Some(icon) = text("icon")?.filter(|i| !i.is_empty()) {
        note["icon"] = json!(icon);
    }
    match args.get("timeout") {
        None | Some(Value::Null) => {}
        Some(t) => match t.as_f64() {
            Some(ms) if ms > 0.0 && ms.is_finite() => note["timeout"] = json!(ms),
            _ => return Err("notification.show timeout is a number of milliseconds above 0".into()),
        },
    }
    match args.get("action") {
        None | Some(Value::Null) => {}
        Some(action) => note["action"] = check_action(action)?,
    }
    note["system"] = match args.get("system") {
        None | Some(Value::Null) => json!(true),
        Some(Value::Bool(b)) => json!(b),
        Some(_) => return Err("notification.show system is true or false".into()),
    };
    let urgent = matches!(level.as_str(), "error" | "warning");
    let sound = match args.get("sound") {
        None | Some(Value::Null) | Some(Value::Bool(true)) => Some(if urgent { "blocked" } else { "done" }),
        Some(Value::Bool(false)) => None,
        Some(Value::String(s)) if s == "done" => Some("done"),
        Some(Value::String(s)) if s == "blocked" => Some("blocked"),
        Some(_) => return Err("notification.show sound is \"done\", \"blocked\" or false".into()),
    };
    Ok(Shown { note, sound })
}

/// A notification's click: an app command with arguments it takes, or a mod's `<mod>.<command>`.
fn check_action(action: &Value) -> Result<Value, String> {
    let name = action.get("name").and_then(Value::as_str).filter(|n| !n.trim().is_empty())
        .ok_or("notification.show action is {name, args}: name is a command")?;
    let args = match action.get("args") {
        None | Some(Value::Null) => json!({}),
        Some(a @ Value::Object(_)) => a.clone(),
        Some(_) => return Err("notification.show action args must be an object".into()),
    };
    let current = crate::keys::current(name);
    let base = current.split_once(':').map_or(current.as_str(), |(n, _)| n);
    match crate::commands::find(base) {
        Some(c) => {
            crate::commands::validate_args(c, &args)?;
            if !current.contains(':')
                && let Some(arg) = crate::commands::missing(c, &args)
            {
                return Err(format!("notification.show action {name} needs {arg}"));
            }
        }
        // `<mod>.<command>`: the mod checks it when clicked.
        None if current.contains('.') => {}
        None => return Err(format!("notification.show action: unknown command {name:?}")),
    }
    Ok(json!({ "name": name, "args": args }))
}

/// Takes back what was posted about a terminal: the person went to it.
pub fn seen_terminal(terminal: &str, cx: &App) {
    let tags: Vec<String> = POSTED.with_borrow_mut(|p| {
        let tags = p.iter().filter(|old| focuses(&old.action, terminal)).map(|old| old.tag.clone()).collect();
        p.retain(|old| !focuses(&old.action, terminal));
        tags
    });
    for tag in tags {
        cx.dismiss_system_notification(&tag).detach();
    }
}

fn focuses(action: &Value, terminal: &str) -> bool {
    action.get("name").and_then(Value::as_str) == Some("agent.focus")
        && action.get("args").and_then(|a| a.get("terminal")).and_then(Value::as_str) == Some(terminal)
}

/// Runs a click's or link's action, or keeps it until the app takes commands.
pub fn run(action: &Value) {
    if mods::request_sender().is_none() {
        WAITING.lock().unwrap_or_else(|e| e.into_inner()).push(action.clone());
        return;
    }
    let Some(name) = action.get("name").and_then(Value::as_str) else { return };
    let args = action.get("args").cloned().unwrap_or(Value::Null);
    mods::request(Request::Run { name: name.to_owned(), args });
}

/// Opens `herdr://` links: `herdr://terminal/<address>` shows that terminal
/// (`m2air/t2g`, or a local `t2g`), `herdr://space/<id>` that space. Nothing
/// else: a link can come from any page, so it only ever goes somewhere.
pub fn open_urls(urls: Vec<String>) {
    for url in urls {
        let Some(action) = link_action(&url) else {
            tracing::info!("herdr link not understood: {url}");
            continue;
        };
        run(&action);
    }
}

pub fn link_action(url: &str) -> Option<Value> {
    let rest = url.strip_prefix("herdr://")?;
    let rest = rest.split(['?', '#']).next().unwrap_or_default().trim_end_matches('/');
    let (kind, target) = rest.split_once('/')?;
    let target = decode(target)?;
    if target.is_empty() || target.chars().any(char::is_control) {
        return None;
    }
    match kind {
        "terminal" => Some(json!({ "name": "agent.focus", "args": { "terminal": target } })),
        "space" => Some(json!({ "name": "space.select", "args": { "id": target } })),
        _ => None,
    }
}

/// Percent-decoding, for addresses whose `/` a link escaped.
fn decode(s: &str) -> Option<String> {
    let mut out = Vec::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = std::str::from_utf8(bytes.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_go_to_a_terminal_or_a_space_and_nowhere_else() {
        assert_eq!(link_action("herdr://terminal/m2air/t2g"), Some(json!({ "name": "agent.focus", "args": { "terminal": "m2air/t2g" } })));
        assert_eq!(link_action("herdr://terminal/m2air%2Ft2g/"), Some(json!({ "name": "agent.focus", "args": { "terminal": "m2air/t2g" } })));
        assert_eq!(link_action("herdr://terminal/t2g?from=ask"), Some(json!({ "name": "agent.focus", "args": { "terminal": "t2g" } })));
        assert_eq!(link_action("herdr://space/s4"), Some(json!({ "name": "space.select", "args": { "id": "s4" } })));
        assert_eq!(link_action("herdr://run/space.close"), None, "a link never runs any other command");
        assert_eq!(link_action("herdr://terminal/"), None);
        assert_eq!(link_action("herdr://terminal/%zz"), None);
        assert_eq!(link_action("herdr://terminal/a%0Ab"), None);
        assert_eq!(link_action("https://terminal/t2g"), None);
    }

    #[test]
    fn a_notification_from_before_a_restart_still_goes_to_its_terminal() {
        assert_eq!(remembered("agent:m2air/t2g"), Some(json!({ "name": "agent.focus", "args": { "terminal": "m2air/t2g" } })));
        assert_eq!(remembered("ask:t2g"), Some(json!({ "name": "agent.focus", "args": { "terminal": "t2g" } })));
        assert_eq!(remembered("mod:fleet/ask:t2g"), Some(json!({ "name": "agent.focus", "args": { "terminal": "t2g" } })), "Fleet's, scoped");
        assert_eq!(remembered("mod:fleet/x"), None);
        assert_eq!(remembered("o17"), None);
        assert_eq!(remembered("agent:"), None);
    }

    #[test]
    fn notification_show_posts_what_a_toast_takes_with_herdr_s_sound() {
        let shown = from_command(&json!({ "title": "Review ready", "body": "PR 12" })).unwrap();
        assert_eq!(shown.note, json!({ "title": "Review ready", "body": "PR 12", "level": "info", "note": true, "system": true }));
        assert_eq!(shown.sound, Some("done"));
        let shown = from_command(&json!({
            "title": "Chat down", "level": "error", "icon": "icons/x.svg", "timeout": 9000, "system": false,
            "action": { "name": "agent.focus", "args": { "terminal": "t7" } },
        })).unwrap();
        assert_eq!(shown.sound, Some("blocked"), "error and warning ring as needing you");
        assert_eq!(shown.note["system"], json!(false));
        assert_eq!(shown.note["timeout"], json!(9000.0));
        assert_eq!(shown.note["icon"], json!("icons/x.svg"));
        assert_eq!(shown.note["action"], json!({ "name": "agent.focus", "args": { "terminal": "t7" } }));
        assert_eq!(from_command(&json!({ "title": "x", "sound": false })).unwrap().sound, None);
        assert_eq!(from_command(&json!({ "title": "x", "sound": "blocked" })).unwrap().sound, Some("blocked"));
        // A click with no args, a key's shorthand, and a mod's own command.
        assert_eq!(from_command(&json!({ "title": "x", "action": { "name": "app.help" } })).unwrap().note["action"], json!({ "name": "app.help", "args": {} }));
        assert!(from_command(&json!({ "title": "x", "action": { "name": "tab.select:2" } })).is_ok());
        assert!(from_command(&json!({ "title": "x", "action": { "name": "fleet.refresh" } })).is_ok());
    }

    #[test]
    fn notification_show_refuses_what_the_toast_would_drop() {
        for (args, error) in [
            (json!({ "body": "no title" }), "needs title"),
            (json!({ "title": "  " }), "needs title"),
            (json!({ "title": 3 }), "title must be a string"),
            (json!({ "title": "x", "level": "fatal" }), "level is info"),
            (json!({ "title": "x", "timeout": 0 }), "timeout"),
            (json!({ "title": "x", "timeout": "5s" }), "timeout"),
            (json!({ "title": "x", "system": "yes" }), "system is true or false"),
            (json!({ "title": "x", "sound": "ding" }), "sound is"),
            (json!({ "title": "x", "action": "agent.focus" }), "name is a command"),
            (json!({ "title": "x", "action": { "name": "nope" } }), "unknown command"),
            (json!({ "title": "x", "action": { "name": "agent.focus" } }), "needs terminal"),
            (json!({ "title": "x", "action": { "name": "agent.focus", "args": { "pane": "p1" } } }), "unknown argument"),
            (json!({ "title": "x", "action": { "name": "agent.focus", "args": [] } }), "args must be an object"),
        ] {
            let e = from_command(&args).unwrap_err();
            assert!(e.contains(error), "{args}: {e}");
        }
    }

    #[test]
    fn one_alert_goes_to_the_corner_the_system_or_both_never_twice() {
        use NotificationDelivery::{InApp, System};
        let needs = json!({ "title": "Claude needs you", "system": true, "tag": "agent:t1" });
        let done = json!({ "title": "Claude finished", "tag": "agent:t1" });
        let quiet = json!({ "title": "Saved", "system": false });
        // In-app: a needs-you also reaches the system while Herdr is behind, on the Mac used last.
        assert_eq!(delivery(&needs, InApp, false, true), Delivery::ToastAndSystem);
        assert_eq!(delivery(&needs, InApp, true, true), Delivery::Toast, "Herdr is in front");
        assert_eq!(delivery(&needs, InApp, false, false), Delivery::Toast, "not the Mac used last");
        assert_eq!(delivery(&done, InApp, false, true), Delivery::Toast);
        // System: every alert goes there instead, unless it asked not to, on the Mac used last only.
        for active in [true, false] {
            assert_eq!(delivery(&needs, System, active, true), Delivery::System);
            assert_eq!(delivery(&done, System, active, true), Delivery::System);
            assert_eq!(delivery(&quiet, System, active, true), Delivery::Toast);
            // Another Mac was used since: the corner toast, as in_app shows there.
            assert_eq!(delivery(&needs, System, active, false), Delivery::Toast);
            assert_eq!(delivery(&done, System, active, false), Delivery::Toast);
        }
        assert_eq!(delivery(&json!({ "title": "" }), System, false, true), Delivery::Toast, "nothing to show there");
    }

    #[test]
    fn a_tag_is_posted_once_and_a_click_runs_its_action() {
        std::thread::spawn(|| {
            let focus = |t: &str| json!({ "name": "agent.focus", "args": { "terminal": t } });
            let tag = tag_for(&json!({ "tag": "agent:t1" }), "o1");
            assert_eq!(tag, "agent:t1");
            assert!(tag_for(&json!({}), "o2").starts_with("herdr-app/") && tag_for(&json!({}), "o2").ends_with("/o2"));
            remember(Posted { tag: tag.clone(), overlay: "o1".into(), action: focus("t1"), instead: true });
            // A newer alert about the same agent replaces the older one.
            remember(Posted { tag: tag.clone(), overlay: "o3".into(), action: focus("t1"), instead: true });
            assert_eq!(POSTED.with_borrow(|p| p.len()), 1);
            assert_eq!(clicked(&tag), Some(focus("t1")));
            // Clicked once; afterwards (or after a restart) the tag still names its agent.
            assert_eq!(clicked(&tag), Some(focus("t1")));
            assert_eq!(clicked(&tag_for(&json!({}), "o9")), None, "an untagged one from another run");
            remember(Posted { tag: "x".into(), overlay: "o4".into(), action: Value::Null, instead: false });
            assert_eq!(clicked("x"), None, "nothing to run");
            for i in 0..KEPT + 3 {
                let dropped = remember(Posted { tag: format!("t{i}"), overlay: format!("o{i}"), action: Value::Null, instead: true });
                assert_eq!(dropped, if i < KEPT { vec![] } else { vec![format!("t{}", i - KEPT)] });
            }
        })
        .join()
        .unwrap();
    }

    #[test]
    fn a_mod_s_toast_tags_are_its_own() {
        let mut spec = json!({ "kind": "toast", "notification": { "title": "x", "tag": "agent:t1" } });
        scope_mod_tag(&mut spec, "fleet");
        assert_eq!(spec["notification"]["tag"], "mod:fleet/agent:t1");
        let mut spec = json!({ "kind": "toast", "notification": { "title": "x", "tag": "herdr-mod/other/t" } });
        scope_mod_tag(&mut spec, "fleet");
        assert_eq!(spec["notification"]["tag"], "mod:fleet/herdr-mod/other/t");
        let mut spec = json!({ "kind": "toast", "notification": { "title": "x" } });
        scope_mod_tag(&mut spec, "fleet");
        assert_eq!(spec["notification"].get("tag"), None, "untagged stays untagged");
        let mut spec = json!({ "kind": "window", "notification": { "tag": "t" } });
        scope_mod_tag(&mut spec, "fleet");
        assert_eq!(spec["notification"]["tag"], "t", "only toasts");
    }

    #[test]
    fn a_terminal_s_notifications_are_the_ones_focusing_it() {
        let action = json!({ "name": "agent.focus", "args": { "terminal": "m2air/t2g" } });
        assert!(focuses(&action, "m2air/t2g"));
        assert!(!focuses(&action, "m2air/t2"));
        assert!(!focuses(&json!({ "name": "space.select", "args": { "terminal": "m2air/t2g" } }), "m2air/t2g"));
    }
}
