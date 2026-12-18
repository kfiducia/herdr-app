//! ~/.config/herdr-app/keys.json: string or object actions, reloaded live.
//!
//! ```json
//! {
//!   "global":   { "ctrl-shift-t": "tab.new", "ctrl-1": "tab.select:1" },
//!   "terminal": { "ctrl-left": "send:\u001bb", "ctrl-shift-t": "terminal" },
//!   "layout:terminals": { "ctrl-]": "space.next" },
//!   "mod:editor": { "ctrl-s": "editor.save" }
//! }
//! ```
//!
//! An action is a command (`pane.split:right`: the value fills its first
//! argument), an object (`{"command":"layout.resize","args":{"id":"sidebar","px":240}}`),
//! `send:<text>` (types into the focused terminal),
//! `<mod>.<command>` (delivered to that mod's `nextCommand()`), or `terminal`
//! (the program gets the key: the binding is switched off where this section
//! applies).
//!
//! An object may add `hint`: the app command the key stands in for. It changes
//! nothing about what the key does; it lets the macOS menu bar name the key that
//! will actually fire when a layout gives a menu verb to a mod (`menu_keys`).

use gpui::{App, KeyBinding, KeyBindingContextPredicate, NoAction};
use std::rc::Rc;
use herdr_shell::action::ShellAction;
use std::collections::BTreeMap;

/// The reserved shortcut that restores the default layout and keys.
pub const ESCAPE_HATCH: &str = "ctrl-alt-shift-escape";

/// The shipped keys: prefix-free; plain ctrl+letter always stays with the
/// program. Herdr uses ctrl+shift (defaults/keys.json), or cmd on macOS
/// (defaults/keys.macos.json, with Mac terminal editing keys).
#[cfg(not(target_os = "macos"))]
pub const DEFAULTS: &str = include_str!("../defaults/keys.json");
#[cfg(target_os = "macos")]
pub const DEFAULTS: &str = include_str!("../defaults/keys.macos.json");

// Exact originals from release tags, deduplicated across v0.1.4–v0.1.15.
// Keep these when defaults change: only untouched shipped files may migrate.
#[cfg(any(not(target_os = "macos"), test))]
const SHIPPED_KEYS: &[&str] = &[
    include_str!("keys/shipped/v0.1.4-keys.json"),
    include_str!("keys/shipped/v0.1.5-keys.json"),
    include_str!("keys/shipped/v0.1.12-keys.json"),
];
#[cfg(any(target_os = "macos", test))]
const SHIPPED_MACOS_KEYS: &[&str] = &[
    include_str!("keys/shipped/v0.1.4-keys.macos.json"),
    include_str!("keys/shipped/v0.1.5-keys.macos.json"),
    include_str!("keys/shipped/v0.1.15-keys.macos.json"),
    include_str!("keys/shipped/v0.1.21-keys.macos.json"),
];

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum Binding {
    String(String),
    Object(serde_json::Map<String, serde_json::Value>),
}

type Sections = BTreeMap<String, BTreeMap<String, Binding>>;

/// Kept separate from string actions so colon payloads always stay literal.
#[derive(Clone, PartialEq, gpui::Action, serde::Deserialize)]
#[action(no_json)]
pub struct CommandBinding {
    pub value: serde_json::Map<String, serde_json::Value>,
}

impl CommandBinding {
    /// The command to run and its arguments. `hint` is read while parsing and
    /// never dispatched: a mod's `nextCommand()` takes the command alone.
    pub fn command(&self) -> Result<(String, serde_json::Value), String> {
        use serde_json::{Value, json};
        if let Some(key) = self.value.keys().find(|k| !matches!(k.as_str(), "command" | "args" | "hint")) {
            return Err(format!("unknown key binding field {key:?}; use command, args and hint"));
        }
        let name = self.value.get("command").and_then(Value::as_str)
            .ok_or("key binding command must be a string")?;
        let name = current(name);
        let command = match crate::commands::find(&name) {
            Some(c) => c,
            None if mod_command(&name) => {
                if self.value.contains_key("args") {
                    return Err(format!("{name}: a mod's command takes no args: the mod reads the key, not the app"));
                }
                return Ok((name, json!({})));
            }
            None => return Err(format!("unknown key binding command {name:?}")),
        };
        let args = self.value.get("args").cloned().unwrap_or_else(|| json!({}));
        if !args.is_object() {
            return Err(format!("{name}: key binding args must be an object"));
        }
        crate::commands::validate_args(command, &args)?;
        Ok((name, args))
    }
}

fn defaults() -> Sections {
    serde_json::from_str(DEFAULTS).expect("defaults/keys.json is valid")
}

/// Every binding as `(section, keys, action)`, for the keybind help.
pub fn listing() -> Vec<(String, String, String)> {
    let text = std::fs::read_to_string(path()).unwrap_or_default();
    let sections: Sections = serde_json::from_str(&text).unwrap_or_else(|_| defaults());
    let mut out = Vec::new();
    for (s, keys) in sections {
        for (k, a) in keys {
            match a {
                Binding::String(a) => {
                    let a = current(&a);
                    if !gone_mod(&a) {
                        out.push((s.clone(), k, a));
                    }
                }
                Binding::Object(a) => {
                    // Mods match bindings by the command a key runs (`herdr.d.ts` says
                    // `action` is a string), so an object goes out as the command it
                    // names: its hint and args are the file's business, read by the
                    // parsed keys and the menu bar, not by a list of chords.
                    if let Some(name) = a.get("command").and_then(serde_json::Value::as_str) {
                        let name = current(name);
                        if !gone_mod(&name) {
                            out.push((s.clone(), k, name));
                        }
                    }
                }
            }
        }
    }
    out.push(("global".into(), ESCAPE_HATCH.into(), "app.reset".into()));
    out
}

/// Display a binding using the native platform's modifier labels.
pub fn shortcut_label(binding: &str) -> String {
    let mac = cfg!(target_os = "macos");
    let os = if mac {
        gpui::OperatingSystem::Mac
    } else if cfg!(target_os = "windows") {
        gpui::OperatingSystem::Windows
    } else {
        gpui::OperatingSystem::Linux
    };
    let separator = if mac { "" } else { " " };
    let [ctrl, alt, shift, platform, function] = if mac {
        ["⌃", "⌥", "⇧", "⌘", "Fn"]
    } else {
        ["Ctrl", "Alt", "⇧", "Super", "Fn"]
    };
    binding.split_whitespace().map(|stroke| {
        let Ok(gpui::Keystroke { modifiers, key, .. }) = gpui::Keystroke::parse_with_os(stroke, os) else {
            return stroke.to_owned();
        };
        let label: String = match key.as_str() {
            "control" => ctrl.into(),
            "alt" => alt.into(),
            "shift" => shift.into(),
            "platform" => platform.into(),
            "function" => function.into(),
            "escape" => "Esc".into(),
            "pageup" => "Page Up".into(),
            "pagedown" => "Page Down".into(),
            _ => {
                let mut chars = key.chars();
                chars.next().into_iter().flat_map(char::to_uppercase).chain(chars).collect()
            }
        };
        [
            modifiers.control.then_some(ctrl),
            modifiers.alt.then_some(alt),
            modifiers.shift.then_some(shift),
            modifiers.platform.then_some(platform),
            modifiers.function.then_some(function),
            Some(label.as_str()),
        ].into_iter().flatten().collect::<Vec<_>>().join(separator)
    }).collect::<Vec<_>>().join(", ")
}

pub fn path() -> std::path::PathBuf {
    crate::mods::app_dir().join("keys.json")
}

/// The GPUI key tab a section applies in. `global` is the window itself,
/// not "no tab": GPUI ranks a binding without one above every other, so
/// it would beat `layout:` (same depth, added earlier) and only lose to
/// `terminal` and `mod:` by order.
fn tab(section: &str) -> Result<KeyBindingContextPredicate, String> {
    use KeyBindingContextPredicate::{Equal, Identifier};
    match section {
        "global" => Ok(Identifier("Herdr".into())),
        "terminal" => Ok(Identifier("Terminal".into())),
        s => match (s.strip_prefix("mod:"), s.strip_prefix("layout:")) {
            (Some(p), _) if !p.is_empty() => Ok(Equal("mod".into(), p.to_owned().into())),
            // While layouts/<name>.json is shown (the window's tab says which).
            (_, Some(l)) if !l.is_empty() => Ok(Equal("layout".into(), l.to_owned().into())),
            _ => Err(format!("unknown section {s:?}: use \"global\", \"terminal\", \"layout:<name>\" or \"mod:<name>\"")),
        },
    }
}

/// 0.1.0's words in a keys.json from then (installed once, so still theirs):
/// projects became spaces, contexts tabs, the start popup the new tab.
pub(crate) fn current(action: &str) -> String {
    if action == "mod.open:start" {
        return "tab.new".into();
    }
    let command = |a: &str| crate::commands::find(a.split_once(':').map_or(a, |(n, _)| n)).is_some();
    for (old, new) in [("project.", "space."), ("context.", "tab.")] {
        if let Some(rest) = action.strip_prefix(old) {
            let renamed = format!("{new}{rest}");
            // Only a command that was renamed: a mod named `project` keeps its own.
            if command(&renamed) && !command(action) {
                return renamed;
            }
        }
    }
    action.to_owned()
}

/// A mod's command whose mod is gone (0.1.x's `ribbon.next`): bound to nothing.
fn gone_mod(action: &str) -> bool {
    let name = action.split_once(':').map_or(action, |(n, _)| n);
    crate::commands::find(name).is_none()
        && name.split_once('.').is_some_and(|(m, _)| !m.starts_with("frame-") && !crate::mods::mods_dir().join(m).is_dir())
}

fn valid_action(action: &str) -> bool {
    let name = action.split_once(':').map_or(action, |(n, _)| n);
    crate::commands::find(name).is_some()
        || action == "terminal"
        || action.starts_with("send:")
        || name.split_once('.').is_some_and(|(m, c)| !m.is_empty() && !c.is_empty())
}

/// A mod's command: `<mod>.<command>`, each half a name. Whether the mod is
/// loaded is not checked here: `run` says so when the key is pressed, which is
/// when the person can hear about it, so the key stays bound and warns.
fn mod_command(action: &str) -> bool {
    action.split_once('.').is_some_and(|(m, c)| {
        !m.is_empty()
            && !c.is_empty()
            && m.chars().all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
            && c.chars().all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
    })
}

/// The layout the window shows, named as its keys section is (`layout:<name>`).
pub fn shown_layout() -> Option<String> {
    crate::mods::shared("layout").and_then(|v| v.as_str().map(str::to_owned))
}

/// Reads keys.json, installing or updating untouched defaults, or says what's wrong.
///
/// The hints it finds are kept for the menu bar (`Hints`): the bar is built
/// again when the shown layout changes, and rebinding then reads them back
/// rather than reading the file again.
pub fn load(cx: &mut App) -> Result<Vec<KeyBinding>, String> {
    #[cfg(not(target_os = "macos"))]
    let originals = SHIPPED_KEYS;
    #[cfg(target_os = "macos")]
    let originals = SHIPPED_MACOS_KEYS;
    let (bindings, hints) = parse_hints(&load_text(&path(), DEFAULTS, originals)?, cx)?;
    // Only a file that parsed replaces the hints: an invalid keys.json leaves
    // the keys, and what the menu bar says about them, as they were.
    cx.set_global(Hints(hints));
    Ok(bindings)
}

fn load_text(path: &std::path::Path, defaults: &str, originals: &[&str]) -> Result<String, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::write(path, defaults).map_err(|e| e.to_string())?;
            return Ok(defaults.to_owned());
        }
        Err(e) => return Err(e.to_string()),
    };
    if text != defaults && originals.contains(&text.as_str()) {
        std::fs::write(path, defaults).map_err(|e| e.to_string())?;
        return Ok(defaults.to_owned());
    }
    Ok(text)
}

/// The keys as the person bound them, without the hints beside them.
/// Production wants both, so it reads them through `load`; this is what the
/// tests of one key's binding want to see.
#[cfg(test)]
pub fn parse(text: &str, cx: &App) -> Result<Vec<KeyBinding>, String> {
    Ok(parse_hints(text, cx)?.0)
}

/// Every hint in these keys, whoever wrote it, beside the bindings they came
/// from. Which of them apply is `mint`'s question, asked again each time the
/// menu bar is built: a layout's hint belongs to the day it shows.
pub fn parse_hints(text: &str, cx: &App) -> Result<(Vec<KeyBinding>, Vec<Hint>), String> {
    let sections: Sections = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    let mut hints = Vec::new();
    let mut problems = Vec::new();
    for (section, keys) in &sections {
        let predicate = match tab(section) {
            Ok(c) => Some(Rc::new(c)),
            Err(e) => {
                problems.push(e);
                continue;
            }
        };
        for (keys, action) in keys {
            let string = match action {
                Binding::String(action) => Some(current(action)),
                Binding::Object(_) => None,
            };
            if let Some(action) = &string {
                if gone_mod(action) {
                    continue;
                }
                if !valid_action(action) {
                    problems.push(format!("{section}.{keys}: unknown action {action:?}"));
                    continue;
                }
            }
            if keys == ESCAPE_HATCH {
                problems.push(format!("{ESCAPE_HATCH} is reserved for resetting Herdr"));
                continue;
            }
            // A hint says which app command this key stands in for, so the menu
            // bar can name the key that actually fires. Checked whether or not
            // its layout shows, so a typo in a saved layout is still reported.
            if let Binding::Object(value) = action {
                let hint = match value.get("hint") {
                    None => None,
                    Some(serde_json::Value::String(hint)) => {
                        let hint = current(hint);
                        if crate::commands::find(&hint).is_none() {
                            problems.push(format!("{section}.{keys}: hint must name one app command, not {hint:?}"));
                            None
                        } else if value.get("command").and_then(serde_json::Value::as_str).map(current).as_deref() == Some(hint.as_str()) {
                            None // the key already runs that command: the hint says nothing
                        } else {
                            Some(hint)
                        }
                    }
                    Some(other) => {
                        problems.push(format!("{section}.{keys}: hint must name one app command, not {other}"));
                        None
                    }
                };
                // Collected whatever shows now: `mint` decides per keystroke
                // each time the menu bar is built, and a layout switch rebuilds
                // it without reading keys.json again.
                if let Some(command) = hint {
                    hints.push(Hint {
                        keys: keys.clone(),
                        section: section.clone(),
                        predicate: predicate.clone(),
                        command,
                        rank: u8::from(section != "global"),
                    });
                }
            }
            let action: Box<dyn gpui::Action> = if let Binding::Object(value) = action {
                Box::new(CommandBinding { value: value.clone() })
            } else if string.as_deref() == Some("terminal") {
                // Off where this section applies; globally, simply not bound.
                if section == "global" {
                    continue;
                }
                Box::new(NoAction)
            } else {
                let action = string.as_ref().expect("string binding");
                #[cfg(target_os = "macos")]
                let native = crate::macos::action(action);
                #[cfg(not(target_os = "macos"))]
                let native: Option<Box<dyn gpui::Action>> = None;
                native.unwrap_or_else(|| Box::new(ShellAction::new(action.clone())))
            };
            let binding = KeyBinding::load_with_dummy_mapper(keys, action, predicate.clone(), false, None, cx.platform_info().os);
            match binding {
                Ok(b) => out.push(b),
                Err(e) => problems.push(format!("{section}.{keys}: {e}")),
            }
        }
    }
    if problems.is_empty() { Ok((out, hints)) } else { Err(problems.join("; ")) }
}

/// The UI kit's own keys (text editing in inputs, lists): bound at its init,
/// kept across every reload of keys.json.
struct KitKeys(Vec<KeyBinding>);
impl gpui::Global for KitKeys {}

/// One key that stands in for an app command, as keys.json says with `hint`.
#[derive(Clone)]
pub struct Hint {
    /// The keys, as keys.json writes them.
    keys: String,
    /// The section they came from: `global`, or `layout:<name>`.
    section: String,
    /// Copied from that binding, so the two are eligible together (`mint`).
    predicate: Option<Rc<KeyBindingContextPredicate>>,
    /// The app command the menu bar should name these keys for.
    command: String,
    /// Whose word wins for these keys: 1 the layout's own, 0 the window's.
    rank: u8,
}

/// Every hint in the keys.json that is bound now. The menu bar is built again
/// whenever the shown layout changes, and it names a verb by whatever key is
/// bound to it then, so the hints are read back from here each time instead of
/// from the file.
struct Hints(Vec<Hint>);
impl gpui::Global for Hints {}

/// The person's keys as installed, so a layout switch can bind them again
/// without reading keys.json again.
struct Installed(Vec<KeyBinding>);
impl gpui::Global for Installed {}

/// The keys that hold however the keyboard is held.
fn reserved() -> [KeyBinding; 2] {
    [
        KeyBinding::new(ESCAPE_HATCH, ShellAction::new("app.reset"), None),
        KeyBinding::new("escape", ShellAction::new("overlay.close"), Some("Overlay")),
    ]
}

/// Restores kit bindings, keeps the person's keys and the hints they carry,
/// and binds everything through `rebind`, which puts the menu bar's own bindings
/// first — ahead of the shipped pairing it exists to correct.
pub fn install(bindings: Vec<KeyBinding>, cx: &mut App) {
    if !cx.has_global::<KitKeys>() {
        let kit = cx.key_bindings().borrow().bindings().cloned().collect();
        cx.set_global(KitKeys(kit));
    }
    cx.set_global(Installed(bindings));
    rebind(cx);
    // The menu bar shows the keys it finds when it's built.
    #[cfg(target_os = "macos")]
    crate::macos::refresh_menus(cx);
}

/// Binds everything the window should answer to: the kit's editing keys, the
/// menu bar's view of the person's keys, the person's keys, the reserved two.
///
/// Called on every reload of keys.json and on every layout switch: a hint
/// belongs to the layout it was written for, and the menu bar names each verb
/// by the key that fires now, so a switch has to rebuild both.
pub fn rebind(cx: &mut App) {
    // Nothing installed yet (the menu bar is built before keys.json is read):
    // the kit's editing keys keep binding the window until then.
    let Some(people) = cx.try_global::<Installed>().map(|i| i.0.clone()) else { return };
    let kit = cx.try_global::<KitKeys>().map(|k| k.0.clone()).unwrap_or_default();
    let menu = menu_keys(cx);
    cx.clear_key_bindings();
    // The bar's own, ahead of even the app's shipped pairing. The menu reads the
    // earliest binding it can see for a verb, and the shipped keys name these very
    // verbs: as long as `cmd-shift-w` was registered first, it out-voted the
    // layout's `cmd-w` for `pane.close` and the bar kept advertising the old key.
    // Nothing is taken by the order. A hint belongs to a keystroke the person
    // bound, and their own binding follows with the very same predicate, so a tie
    // goes to the later binding: the key still reaches the mod that asked for it.
    cx.bind_keys(menu);
    cx.bind_keys(kit);
    cx.bind_keys(people);
    cx.bind_keys(reserved());
}

/// The menu bar's own bindings for the layout shown now: bound ahead of the
/// person's, by `rebind`, and again on every layout switch.
fn menu_keys(cx: &App) -> Vec<KeyBinding> {
    let Some(hints) = cx.try_global::<Hints>().map(|h| h.0.clone()) else { return vec![] };
    mint(&hints, shown_layout().as_deref(), cx)
}

/// The hinted keys, as bindings the menu bar can read. One word per keystroke:
/// the shown layout's own before the window's, and nothing at all from a layout
/// that isn't showing.
///
/// macOS takes a menu item's shortcut from the earliest binding registered for
/// its action, not from the one that would fire (`create_menu_item` in
/// `gpui-pre-macos`, with zed#23621 for why). So these are bound ahead of every
/// other binding, where a person's rebind of a menu verb would else leave the
/// item advertising the command it no longer runs.
///
/// They never fire. Each one carries the very predicate of the binding it came
/// from, so the two are eligible in exactly the same contexts, and a tie in
/// precedence goes to the later binding: the person's own. Nothing here can
/// take a keystroke away from them.
pub fn mint(hints: &[Hint], shown: Option<&str>, cx: &App) -> Vec<KeyBinding> {
    let mut best: BTreeMap<String, &Hint> = BTreeMap::new();
    for hint in hints {
        let here = hint.section == "global"
            || shown.is_some_and(|l| *hint.section == format!("layout:{l}"));
        if !here {
            continue;
        }
        if best.get(&hint.keys).is_some_and(|stronger| stronger.rank >= hint.rank) {
            continue;
        }
        best.insert(hint.keys.clone(), hint);
    }

    let mut out = Vec::with_capacity(best.len());
    for hint in best.into_values() {
        #[cfg(target_os = "macos")]
        let native = crate::macos::action(&hint.command);
        #[cfg(not(target_os = "macos"))]
        let native: Option<Box<dyn gpui::Action>> = None;
        let action = native.unwrap_or_else(|| Box::new(ShellAction::new(hint.command.clone())));
        match KeyBinding::load_with_dummy_mapper(&hint.keys, action, hint.predicate.clone(), false, None, cx.platform_info().os) {
            Ok(binding) => out.push(binding),
            // A keystroke the menu can't name is the person's problem, and
            // `parse_hints` already reported it: their own binding carries the
            // key, and this one only ever echoes it.
            Err(_) => continue,
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_key_list_names_the_command_an_object_binding_runs() {
        // What `keys()` hands mods and what the keybind help shows: the command the
        // key runs, whatever the file writes beside it — never a JSON object's text,
        // which no `action === command` match could ever meet.
        let home = |keys: &str| {
            let dir = std::env::temp_dir().join(format!("herdr-keys-listing-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("keys.json"), keys).unwrap();
            dir
        };
        // SAFETY: tests here run before any thread spawns; nothing else reads this env mid-run.
        unsafe { std::env::set_var("HERDR_APP_HOME", home(r#"{"global":{"f6":"app.help","f7":{"command":"app.help","args":{},"hint":"tab.close"}}}"#)) };
        let listed = super::listing();
        let action = |key: &str| listed.iter().find(|(s, k, _)| s == "global" && k == key).map(|(_, _, a)| a.as_str());
        assert_eq!(action("f6"), Some("app.help"));
        assert_eq!(action("f7"), Some("app.help"), "the object's command, not its JSON");
        unsafe {
            std::env::set_var("HERDR_APP_HOME", &home(r#"{"global":{"f8":{"command":"ribbon.next"}}}"#));
        }
        let listed = super::listing();
        unsafe { std::env::remove_var("HERDR_APP_HOME") };
        assert!(listed.iter().all(|(_, k, _)| k != "f8"), "a gone mod's command is bound to nothing, as a string's would be");
    }

    #[test]
    fn shortcut_labels_follow_the_key_grammar() {
        use super::shortcut_label;
        for (keys, linux, mac) in [
            ("ctrl-shift-t", "Ctrl ⇧ T", "⌃⇧T"),
            ("sHiFt-cTrL->", "Ctrl ⇧ >", "⌃⇧>"),
            ("ctrl->", "Ctrl >", "⌃>"),
            ("ctrl-a->ä", "Ctrl A", "⌃A"),
            ("ctrl--", "Ctrl -", "⌃-"),
            ("-", "-", "-"),
            ("f2", "F2", "F2"),
            ("ctrl-shift", "Ctrl ⇧", "⌃⇧"),
            ("shift-ctrl", "Ctrl ⇧", "⌃⇧"),
            ("cmd-alt-shift-ctrl-fn", "Ctrl Alt Super Fn ⇧", "⌃⌥⌘Fn⇧"),
            ("secondary-T f2 ctrl--", "Ctrl ⇧ T, F2, Ctrl -", "⇧⌘T, F2, ⌃-"),
            ("ctrl-a", "Ctrl A", "⌃A"),
            ("ctrl a", "Ctrl, A", "⌃, A"),
            ("shift-a", "⇧ A", "⇧A"),
            ("shift a", "⇧, A", "⇧, A"),
            ("shift-pageup win-]", "⇧ Page Up, Super ]", "⇧Page Up, ⌘]"),
            ("   ", "", ""),
        ] {
            assert_eq!(shortcut_label(keys), if cfg!(target_os = "macos") { mac } else { linux }, "{keys}");
        }
    }

    #[test]
    fn only_byte_identical_shipped_keys_are_upgraded() {
        let dir = std::env::temp_dir().join(format!("herdr-keys-migration-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("keys.json");
        for (defaults, originals) in [
            (include_str!("../defaults/keys.json"), super::SHIPPED_KEYS),
            (include_str!("../defaults/keys.macos.json"), super::SHIPPED_MACOS_KEYS),
        ] {
            for original in originals {
                std::fs::write(&path, original).unwrap();
                assert_eq!(super::load_text(&path, defaults, originals).unwrap(), defaults);
                assert_eq!(std::fs::read_to_string(&path).unwrap(), defaults);

                // Even a whitespace-only edit is personal, not an untouched original.
                for edited in [format!("{original}\n"), original.replace("tab.new", "pane.zoom")] {
                    std::fs::write(&path, &edited).unwrap();
                    assert_eq!(super::load_text(&path, defaults, originals).unwrap(), edited);
                    assert_eq!(std::fs::read_to_string(&path).unwrap(), edited);
                }
            }
            std::fs::write(&path, defaults).unwrap();
            assert_eq!(super::load_text(&path, defaults, originals).unwrap(), defaults);
            std::fs::remove_file(&path).unwrap();
            assert_eq!(super::load_text(&path, defaults, originals).unwrap(), defaults);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), defaults);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn keys_from_0_1_0_mean_the_same_now() {
        assert_eq!(super::current("project.select:2"), "space.select:2");
        assert_eq!(super::current("context.new"), "tab.new");
        assert_eq!(super::current("mod.open:start"), "tab.new");
        assert_eq!(super::current("pane.zoom"), "pane.zoom");
    }

    #[cfg(target_os = "macos")]
    #[gpui::test]
    fn mac_shifted_punctuation_matches_existing_keys_files(cx: &mut gpui::TestAppContext) {
        use gpui::{KeybindingKeystroke, Keystroke, OperatingSystem};
        let bindings = cx.read(|cx| super::parse(include_str!("../defaults/keys.macos.json"), cx)).unwrap();
        for (base, shifted) in [("]", "}"), ("[", "{")] {
            let event = Keystroke {
                unshifted_key: Some(base.into()),
                ..Keystroke::parse_with_os(&format!("cmd-{shifted}"), OperatingSystem::Mac).unwrap()
            };
            assert!(bindings.iter().any(|binding| binding.match_keystrokes(&[event.clone()]) == Some(false)));
        }
        // Layout-derived aliases, not a US punctuation lookup table.
        for (base, shifted) in [("=", "+"), ("-", "_"), ("ö", "Ö"), ("č", "Č"), ("7", "/")] {
            let event = Keystroke {
                unshifted_key: Some(base.into()),
                ..Keystroke::parse_with_os(&format!("cmd-{shifted}"), OperatingSystem::Mac).unwrap()
            };
            for keys in [format!("cmd-shift-{base}"), format!("cmd-{shifted}")] {
                let target = KeybindingKeystroke::from_keystroke(Keystroke::parse_with_os(&keys, OperatingSystem::Mac).unwrap());
                assert!(event.should_match(&target), "{keys}");
            }
        }
        assert!(Keystroke::parse("cmd-shift-]").unwrap().unshifted_key.is_none());
        assert!(Keystroke::default().unshifted_key.is_none());
    }

    #[cfg(target_os = "linux")]
    #[gpui::test]
    fn linux_help_binding_matches_shifted_slash(cx: &mut gpui::TestAppContext) {
        // Linux reports Ctrl+Shift+/ as Ctrl+? without the Shift modifier.
        let event = gpui::Keystroke::parse("ctrl-?").unwrap();
        let defaults: serde_json::Value = serde_json::from_str(super::DEFAULTS).unwrap();
        let help = defaults["global"].as_object().unwrap().iter()
            .filter(|(_, action)| action.as_str() == Some("app.help"))
            .map(|(keys, action)| (keys.clone(), action.clone()))
            .collect::<serde_json::Map<_, _>>();
        let bindings = cx.read(|cx| super::parse(&serde_json::json!({ "global": help }).to_string(), cx)).unwrap();
        assert!(bindings.iter().any(|binding| binding.match_keystrokes(&[event.clone()]) == Some(false)));
    }

    #[gpui::test]
    fn object_bindings_pass_named_typed_arguments(cx: &mut gpui::TestAppContext) {
        use serde_json::json;
        for (name, args) in [
            ("layout.resize", json!({"id":"sidebar", "px":240})),
            ("tab.new", json!({"mod":"editor", "props":{"enabled":true, "items":[1,null,"a:b"]}})),
            ("app.help", json!({})),
        ] {
            let bindings = cx.read(|cx| super::parse(&json!({"global":{"f6":{"command":name,"args":args}}}).to_string(), cx)).unwrap();
            assert_eq!(bindings.len(), 1);
            let action = bindings[0].action().as_any().downcast_ref::<super::CommandBinding>().unwrap();
            assert_eq!(action.command().unwrap(), (name.into(), args));
        }
        let bindings = cx.read(|cx| super::parse(r#"{"global":{"f6":{"command":"app.help"}}}"#, cx)).unwrap();
        let action = bindings[0].action().as_any().downcast_ref::<super::CommandBinding>().unwrap();
        assert_eq!(action.command().unwrap(), ("app.help".into(), json!({})));
    }

    /// What the person writes when a layout gives a menu verb to one of its
    /// mods: the hint says what that key means now, so the menu bar can name
    /// the key that fires instead of the one it replaced.
    const HINTED: &str = r#"{
        "global": { "cmd-w": "tab.close", "cmd-shift-w": "pane.close" },
        "layout:fleet": {
            "cmd-w": { "command": "fleet-strip.close", "hint": "pane.close" },
            "cmd-shift-w": { "command": "fleet-strip.close-tab", "hint": "tab.close" }
        }
    }"#;

    /// A context with the window and one layout shown, as `AppWindow` builds it.
    fn shown(layout: &str) -> [gpui::KeyContext; 1] {
        let mut context = gpui::KeyContext::default();
        context.add("Herdr");
        context.set("layout", String::from(layout));
        [context]
    }

    /// What the window binds: the menu bar's own keys, then the person's, in
    /// the order `rebind` puts them in the keymap.
    fn bound(
        text: &'static str,
        shown: Option<&str>,
        cx: &mut gpui::TestAppContext,
    ) -> (Vec<gpui::KeyBinding>, Vec<super::Hint>) {
        cx.read(|cx| {
            let (people, hints) = super::parse_hints(text, cx).unwrap();
            let mut bound = super::mint(&hints, shown, cx);
            bound.extend(people);
            (bound, hints)
        })
    }

    #[gpui::test]
    fn a_layouts_hint_leads_the_default_it_replaces(cx: &mut gpui::TestAppContext) {
        use gpui::{KeyBinding, Keymap};
        use herdr_shell::action::ShellAction;
        let stroke = |keys: &'static str| KeyBinding::new(keys, gpui::NoAction, None).keystrokes()[0].clone();
        // What a binding would run, however the person wrote it: the menu bar
        // looks up by the app command, the person's key may name a mod's.
        let runs = |binding: &KeyBinding| match binding.action().as_any().downcast_ref::<ShellAction>() {
            Some(shell) => Some(shell.id().to_string()),
            None => binding
                .action()
                .as_any()
                .downcast_ref::<super::CommandBinding>()
                .and_then(|command| command.command().ok().map(|(name, _)| name)),
        };

        let (bindings, hints) = bound(HINTED, Some("fleet"), cx);
        assert_eq!(hints.len(), 2, "the shown layout's two hints");
        assert_eq!(bindings.len(), 6, "the person's four keys, then the menu bar's two");

        // The menu bar takes an item's shortcut from the earliest binding of its
        // action, so the hint has to lead: that is what makes it say ⌘W.
        let keymap = Keymap::new(bindings.clone());
        let named = |verb: &str| keymap.bindings_for_action(&ShellAction::new(verb)).next().map(|b| b.keystrokes()[0].clone());
        assert_eq!(named("pane.close").as_ref(), Some(&stroke("cmd-w")), "Close Pane names the key that closes a pane");
        assert_eq!(named("tab.close").as_ref(), Some(&stroke("cmd-shift-w")), "and Close Tab the key that closes the tab");

        // The person's own key still fires: the same context, and a tie between
        // equal bindings goes to the later one, which is theirs.
        let here = shown("fleet");
        let fired = |keys: &'static str| keymap.bindings_for_input(&[gpui::Keystroke::parse(keys).unwrap()], &here).0.first().cloned().unwrap();
        assert_eq!(runs(&fired("cmd-w")).as_deref(), Some("fleet-strip.close"));
        assert_eq!(runs(&fired("cmd-shift-w")).as_deref(), Some("fleet-strip.close-tab"));

        // Another layout, and its hints aren't bound at all: the menu bar is
        // built again on the switch, and says nothing it can't keep.
        let (bindings, hints) = bound(HINTED, Some("main"), cx);
        assert_eq!(bindings.len(), 4, "the hints are read, but no layout's keys are bound here");
        assert_eq!(hints.len(), 2);
    }

    /// A hint is a claim about a key, so a bad one is reported rather than
    /// quietly ignored, and one that repeats the command is dropped.
    #[gpui::test]
    fn a_bad_hint_is_reported_and_a_silent_one_dropped(cx: &mut gpui::TestAppContext) {
        for text in [
            r#"{"global":{"f6":{"command":"space.new","hint":"not.a.command"}}}"#,
            r#"{"global":{"f6":{"command":"space.new","hint":"nope.close"}}}"#,
            r#"{"global":{"f6":{"command":"space.new","hint":3}}}"#,
            r#"{"global":{"f6":{"command":"space.new","hint":null}}}"#,
            r#"{"global":{"f6":{"command":"space.new","hint":["pane.close"]}}}"#,
        ] {
            assert!(cx.read(|cx| super::parse(text, cx)).is_err(), "{text} should say what's wrong");
        }
        let text: &'static str = r#"{"global":{"f6":{"command":"space.new","hint":"space.new"}}}"#;
        let (bindings, hints) = bound(text, None, cx);
        assert_eq!(bindings.len(), 1);
        assert!(hints.is_empty(), "the key already runs that command");
    }

    /// An object binding may name one of the person's mods, which is the case
    /// the hint is for. The mod takes the command alone: the app has no way to
    /// hand a mod arguments.
    #[gpui::test]
    fn object_bindings_reach_a_mod_command(cx: &mut gpui::TestAppContext) {
        use serde_json::json;
        let text: &'static str = r#"{"global":{"f6":{"command":"fleet-strip.close","hint":"pane.close"}}}"#;
        let (bindings, hints) = bound(text, None, cx);
        assert_eq!(bindings.len(), 2, "the mod's key, and the menu's own for it");
        assert_eq!(hints.len(), 1);
        let action = bindings[1].action().as_any().downcast_ref::<super::CommandBinding>().unwrap();
        assert_eq!(action.command().unwrap(), ("fleet-strip.close".into(), json!({})));

        let text: &'static str = r#"{"global":{"f6":{"command":"fleet-strip.close","args":{"pane":"p2"}}}}"#;
        let bindings = cx.read(|cx| super::parse(text, cx)).unwrap();
        let action = bindings[0].action().as_any().downcast_ref::<super::CommandBinding>().unwrap();
        assert!(action.command().is_err(), "a mod's command with args says so, and doesn't drop them");
    }

    /// The wiring, not just the parts: installing a layout's keys puts the
    /// menu bar's own ahead of the person's in the keymap the window reads,
    /// which is where the macOS menu bar looks.
    #[gpui::test]
    fn installing_a_layouts_keys_leads_the_keymap(cx: &mut gpui::TestAppContext) {
        use herdr_shell::action::ShellAction;
        let keymap = cx.update(|cx| {
            // A window with a layout shown: without one, none of these hints is
            // the layout's own and there is nothing to install, which is the
            // quiet way for this test to prove nothing.
            crate::mods::set_shared("layout".into(), serde_json::json!("fleet"));
            // What a real window looks like when keys.json is read: the app's
            // shipped pairing is already bound, so it is part of the kit `install`
            // restores, and it is what the bar's own bindings have to lead.
            let shipped = |keys: &str, command: &str| {
                gpui::KeyBinding::load_with_dummy_mapper(
                    keys,
                    Box::new(ShellAction::new(command)),
                    None,
                    false,
                    None,
                    cx.platform_info().os,
                )
                .unwrap()
            };
            cx.bind_keys(vec![
                shipped("cmd-w", "tab.close"),
                shipped("cmd-shift-w", "pane.close"),
            ]);
            let (people, hints) = super::parse_hints(HINTED, cx).unwrap();
            cx.set_global(super::Hints(hints));
            super::install(people, cx);
            cx.key_bindings().clone()
        });
        let first = |verb: &str| {
            keymap
                .borrow()
                .bindings_for_action(&ShellAction::new(verb))
                .next()
                .map(|binding| binding.keystrokes()[0].clone())
        };
        let stroke = |keys: &'static str| gpui::KeyBinding::new(keys, gpui::NoAction, None).keystrokes()[0].clone();
        assert_eq!(first("pane.close").as_ref(), Some(&stroke("cmd-w")));
        assert_eq!(first("tab.close").as_ref(), Some(&stroke("cmd-shift-w")));

        // And the keys themselves are all still bound: the person's own, and
        // the menu bar's copy of each.
        let bound = |keys: &'static str| {
            let stroke = gpui::Keystroke::parse(keys).unwrap();
            keymap
                .borrow()
                .bindings()
                .filter(|binding| binding.match_keystrokes(&[stroke.clone()]) == Some(false))
                .count()
        };
        // Four for each key: the shipped pairing, the window's own verb, the
        // layout's key, and the menu bar's copy of it. All four stay bound; the
        // layout's is the one that fires, the bar's copy is the one it names.
        assert_eq!(bound("cmd-w"), 4, "the person's ⌘W still fires, and ⌘W is what the bar now says");
        assert_eq!(bound("cmd-shift-w"), 4);
        cx.update(|_cx| crate::mods::set_shared("layout".into(), serde_json::Value::Null));
    }

    #[cfg(target_os = "macos")]
    #[gpui::test]
    fn object_bindings_resolve_native_app_actions_after_validation(cx: &mut gpui::TestAppContext) {
        use serde_json::json;
        for name in ["app.quit", "app.hide", "app.hide_others", "app.show_all", "app.settings"] {
            let bindings = cx.read(|cx| super::parse(&json!({"global":{"f6":{"command":name}}}).to_string(), cx)).unwrap();
            let action = bindings[0].action().as_any().downcast_ref::<super::CommandBinding>().unwrap();
            let (command, args) = action.command().unwrap();
            assert_eq!(args, json!({}));
            let native = crate::macos::action(&command).unwrap();
            let expected = crate::macos::action(name).unwrap();
            assert!(native.partial_eq(expected.as_ref()));
            let bad = super::CommandBinding { value: json!({"command":name,"args":{"typo":true}}).as_object().unwrap().clone() };
            assert!(bad.command().is_err());
        }
    }

    #[gpui::test]
    fn bad_object_bindings_stay_bound_for_error_toasts(cx: &mut gpui::TestAppContext) {
        use serde_json::json;
        for value in [
            json!({}), json!({"command":3}), json!({"command":"unknown"}),
            json!({"command":"space.new:{work}"}),
            json!({"command":"app.help","extra":true}),
            json!({"command":"app.help","args":null}),
            json!({"command":"app.help","args":[]}),
            json!({"command":"app.help","args":"{}"}),
            json!({"command":"layout.resize","args":{"typo":240}}),
            json!({"command":"layout.resize","args":{"id":123,"px":240}}),
        ] {
            let bindings = cx.read(|cx| super::parse(&json!({"terminal":{"f6":value}}).to_string(), cx)).unwrap();
            assert_eq!(bindings.len(), 1, "{value}");
            assert_eq!(bindings[0].match_keystrokes(&[gpui::Keystroke::parse("f6").unwrap()]), Some(false));
            let action = bindings[0].action().as_any().downcast_ref::<super::CommandBinding>().unwrap();
            assert!(action.command().is_err(), "{value}");
        }
    }

    #[gpui::test]
    fn colon_payloads_stay_literal_including_valid_and_invalid_json(cx: &mut gpui::TestAppContext) {
        use serde_json::json;
        for value in ["{work}", "{}", "{", "  {bad}", r#"{"name":"work"}"#,
            r#"{"name":"work",}"#, r#"{"name":"work"} trailing"#,
            "hello:world", "", "3", "-1", "true", "null", "[]", "[broken", r#""name""#] {
            let action = format!("space.new:{value}");
            let bindings = cx.read(|cx| super::parse(&json!({"global":{"f6":action}}).to_string(), cx)).unwrap();
            let bound = bindings[0].action().as_any().downcast_ref::<herdr_shell::action::ShellAction>().unwrap();
            assert_eq!(bound.id(), action);
            let (name, payload) = bound.id().split_once(':').unwrap();
            assert_eq!(crate::commands::shorthand(crate::commands::find(name).unwrap(), payload), json!({"name":value}));
        }
        assert_eq!(crate::commands::shorthand(crate::commands::find("tab.select").unwrap(), "3"), json!({"index":3}));
    }

    #[gpui::test]
    fn shipped_keys_load(cx: &mut gpui::TestAppContext) {
        for keys in [include_str!("../defaults/keys.json"), include_str!("../defaults/keys.macos.json")] {
            assert_eq!(cx.read(|cx| super::parse(keys, cx)).err(), None);
        }
    }

    #[gpui::test]
    fn keys_parse_uses_dummy_mapper_even_when_platform_mapper_rewrites_shifted_keys(
        cx: &mut gpui::TestAppContext,
    ) {
        // Simulates WindowsKeyboardMapper rewriting `ctrl-shift-/` -> `ctrl-?`.
        let bindings = cx.update(|cx| {
            cx.set_key_equivalent_mapper(|mut keystroke, _use_key_equivalents| {
                if keystroke.modifiers.shift && keystroke.key == "/" {
                    keystroke.modifiers.shift = false;
                    keystroke.key = "?".into();
                }
                gpui::KeybindingKeystroke::from_keystroke(keystroke)
            });
            // Sanity check: KeyBinding::load WOULD rewrite ctrl-shift-/ under this mapper.
            let mapped = gpui::KeyBinding::load(
                "ctrl-shift-/",
                Box::new(gpui::NoAction),
                None,
                false,
                None,
                cx,
            )
            .unwrap();
            assert_eq!(mapped.keystrokes()[0].inner().key, "?");
            assert!(!mapped.keystrokes()[0].inner().modifiers.shift);

            // Real caller under test: keys::parse must bypass the rewriting mapper.
            super::parse(r#"{"global":{"ctrl-shift-/":"app.help"}}"#, cx).unwrap()
        });
        assert_eq!(bindings.len(), 1);
        let stroke = bindings[0].keystrokes()[0].inner();
        assert_eq!(stroke.key, "/");
        assert!(stroke.modifiers.control);
        assert!(stroke.modifiers.shift);
    }
}
