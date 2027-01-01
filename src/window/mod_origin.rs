//! Mod panes in another machine's layout. That machine's document says which
//! mod runs and with what props, but the mod runs here: one opened on this
//! computer loads, another waits for the person.
use super::*;
use sha2::{Digest, Sha256};

/// Shipped views that show the focused folder, whatever their props say.
const VIEWERS: &[&str] = &["changes", "files"];
const FILE: &str = "opened-mods.json";

/// The mod panes opened on this computer, by machine: a hash of mod and props.
#[derive(Default)]
pub(super) struct Opened(BTreeMap<String, BTreeSet<String>>);

/// `props` with sorted keys: a layout document may come back in another order.
fn sorted(props: &Value) -> Value {
    match props {
        Value::Object(o) => {
            let keys: BTreeMap<_, _> = o.iter().collect();
            Value::Object(keys.into_iter().map(|(k, v)| (k.clone(), sorted(v))).collect())
        }
        Value::Array(a) => Value::Array(a.iter().map(sorted).collect()),
        other => other.clone(),
    }
}

fn key(name: &str, props: &Value) -> String {
    format!("{:x}", Sha256::digest(json!([name, sorted(props)]).to_string()))
}

impl Opened {
    pub(super) fn load() -> Self {
        let text = std::fs::read_to_string(mods::app_dir().join(FILE)).unwrap_or_default();
        Self(serde_json::from_str(&text).unwrap_or_default())
    }

    fn contains(&self, machine: &str, name: &str, props: &Value) -> bool {
        self.0.get(machine).is_some_and(|keys| keys.contains(&key(name, props)))
    }

    fn insert(&mut self, machine: &str, name: &str, props: &Value) {
        if self.0.entry(machine.to_owned()).or_default().insert(key(name, props)) {
            let text = serde_json::to_string_pretty(&self.0).unwrap_or_default();
            if let Err(e) = crate::persist::write_atomic(&mods::app_dir().join(FILE), text) {
                tracing::warn!("cannot save {FILE}: {e}");
            }
        }
    }
}

impl AppWindow {
    /// Remembers a mod pane opened here, so it loads again from its machine's layout.
    pub(super) fn opened_mod(&mut self, machine: Option<&str>, name: &str, props: &Value) {
        if let Some(machine) = machine {
            self.opened_mods.insert(machine, name, props);
        }
    }

    /// Whether a pane's mod waits for the person: another machine's layout names it.
    pub(super) fn waits(&self, pane: &str, name: &str, props: &Value) -> bool {
        self.model.space_of(pane).and_then(|s| s.machine.as_deref())
            .is_some_and(|machine| !VIEWERS.contains(&name) && !self.opened_mods.contains(machine, name, props))
    }

    fn open_waiting(&mut self, pane: &str, window: &mut Window, cx: &mut Context<Self>) {
        let machine = self.model.space_of(pane).and_then(|s| s.machine.clone());
        let Some(Content::Mod { name, props }) = self.model.tab_of(pane).and_then(|t| t.root.find(pane)?.content()).cloned() else { return };
        self.opened_mod(machine.as_deref(), &name, &props);
        self.sync(window, cx);
    }

    pub(super) fn render_waiting(&self, pane: &str, name: &str, props: &Value, cx: &mut Context<Self>) -> AnyElement {
        let machine = self.model.space_of(pane).and_then(|s| s.machine.clone()).unwrap_or_default();
        let note = div().id(SharedString::from(format!("waiting-{pane}"))).size_full().p(settings::z(14.0)).overflow_y_scroll()
            .flex().flex_col().items_start().gap(settings::z(8.0)).text_size(settings::z(13.0)).text_color(c("dim"));
        // Herdr's own dialogs and bars are never panes someone shares.
        if mods::is_shipped(name) {
            return note.child(format!("{machine}'s layout has Herdr's {name} here. It only opens from this computer.")).into_any_element();
        }
        let (id, asked) = (pane.to_owned(), (name.to_owned(), props.clone()));
        note.child(div().text_color(c("foreground")).child(format!("{machine}'s layout shows the mod {name} here")))
            .child("It was opened on another computer. Mods can run programs on this one.")
            .children((!props.is_null()).then(|| props.to_string()))
            .child(div().id(SharedString::from(format!("open-{pane}"))).cursor_pointer().rounded_md().px(settings::z(10.0)).py(settings::z(6.0))
                .bg(c("raised")).hover(|s| s.text_color(c("accent"))).child("Open here")
                .on_click(cx.listener(move |this, _, window, cx| {
                    // Only what the button's note described.
                    let now = this.model.tab_of(&id).and_then(|t| t.root.find(&id)?.content());
                    if matches!(now, Some(Content::Mod { name, props }) if (name, props) == (&asked.0, &asked.1)) {
                        this.open_waiting(&id, window, cx);
                    }
                })))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::key;
    use serde_json::json;

    #[test]
    fn props_match_in_any_key_order() {
        let (a, b) = (json!({"file": "a.md", "view": {"x": 1, "y": [2]}}), json!({"view": {"y": [2], "x": 1}, "file": "a.md"}));
        assert_eq!(key("markdown", &a), key("markdown", &b));
        assert_ne!(key("markdown", &a), key("board", &a));
        assert_ne!(key("markdown", &a), key("markdown", &json!({"file": "b.md"})));
    }
}
