//! Notifications that reach the person when Herdr is behind other apps.
//!
//! A toast whose notification says `"system": true` is also posted to the
//! system's notification center when the window isn't in front and someone is
//! using this computer. Clicking it brings Herdr forward and runs the toast's
//! action, as clicking the toast does. `herdr://` links go to a terminal or a
//! space the same way, from anywhere that opens a link.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Mutex;

use gpui::{App, SharedString, SystemNotification};
use serde_json::{Value, json};

use crate::mods::{self, Request};

/// Input on this computer more recently than this: the person is here.
/// Every computer running Herdr sees the same agents; only the one being used
/// should ring.
const PRESENT_SECS: f64 = 10.0 * 60.0;

thread_local! {
    /// The action of each notification still posted, by its tag.
    static POSTED: RefCell<HashMap<String, Value>> = RefCell::new(HashMap::new());
}

/// Links opened before the app could take commands, run once it can.
static WAITING: Mutex<Vec<Value>> = Mutex::new(Vec::new());

pub fn init(cx: &mut App) {
    cx.on_system_notification_response(|response, cx| {
        let tag = response.tag.to_string();
        // One posted before Herdr last started (it restarted, or updated) is no
        // longer remembered: its tag still names the terminal it's about.
        let action = POSTED.with(|p| p.borrow_mut().remove(&tag)).or_else(|| remembered(&tag));
        cx.activate(true);
        if let Some(action) = action {
            run(&action);
        }
    });
}

/// Runs the links that opened the app, once it takes commands (`mods::install_policy`).
pub fn replay_waiting() {
    let waiting = std::mem::take(&mut *WAITING.lock().unwrap_or_else(|e| e.into_inner()));
    waiting.iter().for_each(run);
}

/// The action a tag Herdr gives (`agent:<address>`, Fleet's `ask:<address>`) stands for.
fn remembered(tag: &str) -> Option<Value> {
    let terminal = tag.strip_prefix("agent:").or_else(|| tag.strip_prefix("ask:")).filter(|t| !t.is_empty())?;
    Some(json!({ "name": "agent.focus", "args": { "terminal": terminal } }))
}

/// Posts `note` (a toast's notification) to the system when it asks for that,
/// the window isn't in front and the person is at this computer.
pub fn post(note: &Value, overlay: &str, window_active: bool, cx: &App) {
    // Phones get it when nobody is at any Mac (push.rs decides, and only for this core's agents;
    // a `notification.show` note goes as a note, whoever it's about).
    if note.get("note").and_then(Value::as_bool) == Some(true) {
        crate::push::on_note(note);
    } else {
        crate::push::on_toast(note);
    }
    if window_active || note.get("system").and_then(Value::as_bool) != Some(true) || !present() {
        return;
    }
    let text = |k: &str| note.get(k).and_then(Value::as_str).unwrap_or_default().to_owned();
    let title = text("title");
    if title.is_empty() {
        return;
    }
    let tag = Some(text("tag")).filter(|t| !t.is_empty()).unwrap_or_else(|| overlay.to_owned());
    POSTED.with(|p| {
        let mut p = p.borrow_mut();
        match note.get("action").filter(|a| a.get("name").and_then(Value::as_str).is_some()) {
            Some(action) => p.insert(tag.clone(), action.clone()),
            None => p.remove(&tag),
        };
    });
    cx.show_system_notification(SystemNotification {
        tag: SharedString::from(tag),
        title: title.into(),
        body: text("body").into(),
        actions: Vec::new(),
    });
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
    let tags: Vec<String> = POSTED.with(|p| {
        let mut p = p.borrow_mut();
        let tags: Vec<String> = p.iter().filter(|(_, a)| focuses(a, terminal)).map(|(t, _)| t.clone()).collect();
        tags.iter().for_each(|t| {
            p.remove(t);
        });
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

fn run(action: &Value) {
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
        if mods::request_sender().is_some() {
            run(&action);
        } else {
            WAITING.lock().unwrap_or_else(|e| e.into_inner()).push(action);
        }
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

/// Whether someone used this computer's keyboard or mouse lately.
#[cfg(target_os = "macos")]
fn present() -> bool {
    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGEventSourceSecondsSinceLastEventType(state: i32, event_type: u32) -> f64;
    }
    // kCGEventSourceStateCombinedSessionState, kCGAnyInputEventType.
    let idle = unsafe { CGEventSourceSecondsSinceLastEventType(0, u32::MAX) };
    idle < PRESENT_SECS
}

#[cfg(not(target_os = "macos"))]
fn present() -> bool {
    true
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
    fn a_terminal_s_notifications_are_the_ones_focusing_it() {
        let action = json!({ "name": "agent.focus", "args": { "terminal": "m2air/t2g" } });
        assert!(focuses(&action, "m2air/t2g"));
        assert!(!focuses(&action, "m2air/t2"));
        assert!(!focuses(&json!({ "name": "space.select", "args": { "terminal": "m2air/t2g" } }), "m2air/t2g"));
    }
}
