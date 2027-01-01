//! Mod panes in another machine's layout. That machine's document says which
//! mod runs and with what props, but the mod runs here: one opened on this
//! computer loads, any other waits for the person. The document doesn't say who
//! opened a pane, so one from before this was kept track of waits once too.
use super::*;

/// Shipped views that show the focused folder, whatever their props say.
const VIEWERS: &[&str] = &["changes", "files"];
/// Shipped panels that people may keep in a pane. They take no action from
/// their props, so they can be opened from the note. Herdr's dialogs, menus and
/// bars do what their props say, and never open from someone's layout.
const PANELS: &[&str] = &["agents", "spaces", "tabs", "terminals-bar", "workspace-status"];
pub(super) const FILE: &str = "opened-mods.json";

#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct Entry {
    #[serde(rename = "mod")]
    name: String,
    #[serde(default)]
    props: Value,
}

/// The mod panes opened on this computer, by machine. Taking an entry out of
/// the file makes its pane wait again.
#[derive(Default)]
pub(super) struct Opened {
    panes: BTreeMap<String, Vec<Entry>>,
    /// Why the file can't be read. It's left alone until it can.
    problem: Option<String>,
    /// Whether the person was told of it.
    told: bool,
    /// Why the last answer couldn't be saved, until the person is told.
    pub(super) unwritten: Option<String>,
    /// Opened while the file can't be read, by machine: saved once it can.
    unsaved: Vec<(String, Entry)>,
}

impl Opened {
    pub(super) fn load() -> Self {
        let mut opened = Self::default();
        opened.reload();
        opened
    }

    /// Takes what the file says now. One with a mistake in it changes nothing.
    pub(super) fn reload(&mut self) {
        let read = match std::fs::read_to_string(mods::app_dir().join(FILE)) {
            Ok(text) => serde_json::from_str(&text).map_err(|e| e.to_string()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(e) => Err(e.to_string()),
        };
        match read {
            Ok(panes) => {
                let unsaved = std::mem::take(&mut self.unsaved);
                *self = Self { panes, ..Self::default() };
                let save = !unsaved.is_empty();
                for (machine, entry) in unsaved {
                    let opened = self.panes.entry(machine).or_default();
                    if !opened.contains(&entry) {
                        opened.push(entry);
                    }
                }
                if save {
                    self.save();
                }
            }
            Err(e) => {
                tracing::warn!("cannot read {FILE}: {e}");
                self.problem = Some(e);
            }
        }
    }

    fn contains(&self, machine: &str, name: &str, props: &Value) -> bool {
        self.panes.get(machine).is_some_and(|opened| opened.iter().any(|e| e.name == name && e.props == *props))
    }

    fn insert(&mut self, machine: &str, name: &str, props: &Value) {
        // Edits Herdr hasn't noticed yet stay.
        self.reload();
        if self.contains(machine, name, props) {
            return;
        }
        let entry = Entry { name: name.to_owned(), props: props.clone() };
        self.panes.entry(machine.to_owned()).or_default().push(entry.clone());
        if self.problem.is_some() {
            self.unsaved.push((machine.to_owned(), entry));
        } else {
            self.save();
        }
    }

    fn save(&mut self) {
        let text = serde_json::to_string_pretty(&self.panes).unwrap_or_default();
        if let Err(e) = crate::persist::write_atomic(&mods::app_dir().join(FILE), text) {
            tracing::warn!("cannot save {FILE}: {e}");
            self.unwritten = Some(e.to_string());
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

    /// Says that an answer wasn't saved, and once that the file can't be read:
    /// panes that are open don't show it.
    pub(super) fn note_opened_mods(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(e) = self.opened_mods.unwritten.take() {
            self.error_notice(&format!("Could not save {FILE}"), &format!("Herdr will ask again about the mod pane you opened. {e}"), window, cx);
        }
        if self.opened_mods.told {
            return;
        }
        if let Some(e) = self.opened_mods.problem.clone() {
            self.opened_mods.told = true;
            let body = format!("Until it's fixed, Herdr goes by the answers it has read since it started, so taking one out has no effect. New answers are saved afterwards. {e}");
            self.error_notice(&format!("{FILE} has a mistake"), &body, window, cx);
        }
    }

    /// Whether a pane's mod waits for the person: another machine's layout names it.
    pub(super) fn waits(&self, pane: &str, name: &str, props: &Value) -> bool {
        self.model.space_of(pane).and_then(|s| s.machine.as_deref())
            .is_some_and(|machine| !VIEWERS.contains(&name) && !self.opened_mods.contains(machine, name, props))
    }

    /// The button on a waiting pane: opens what its note described, or closes the pane.
    fn answer_waiting(&mut self, pane: &str, asked: &(String, Value), open: bool, window: &mut Window, cx: &mut Context<Self>) {
        let now = self.model.tab_of(pane).and_then(|t| t.root.find(pane)?.content());
        if !matches!(now, Some(Content::Mod { name, props }) if (name, props) == (&asked.0, &asked.1)) {
            return;
        }
        if open {
            let machine = self.model.space_of(pane).and_then(|s| s.machine.clone());
            self.opened_mod(machine.as_deref(), &asked.0, &asked.1);
            self.sync(window, cx);
        } else {
            self.run("pane.close", json!({ "pane": pane }), window, cx);
        }
    }

    pub(super) fn render_waiting(&self, pane: &str, name: &str, props: &Value, cx: &mut Context<Self>) -> AnyElement {
        let machine = self.model.space_of(pane).and_then(|s| s.machine.clone()).unwrap_or_default();
        let open = !mods::is_shipped(name) || PANELS.contains(&name);
        let why = if open {
            "Herdr can't tell whether you opened it on this computer. Mods can run programs here, so it waits until you open it once.".to_owned()
        } else {
            format!("{name} is one of Herdr's own dialogs or bars. Those open from this computer, not from a layout. Closing the pane takes it out of {machine}'s layout, so it closes on your other computers too.")
        };
        let problem = self.opened_mods.problem.as_ref().filter(|_| open)
            .map(|e| format!("{FILE} in the app home has a mistake, so Herdr can't read your earlier answers: {e}"));
        let (id, asked) = (pane.to_owned(), (name.to_owned(), props.clone()));
        let button = div().id(SharedString::from(format!("answer-{pane}"))).flex_none().cursor_pointer().rounded_md().px(settings::z(10.0)).py(settings::z(6.0))
            .bg(c("raised")).text_color(c("foreground")).hover(|s| s.text_color(c("accent"))).child(if open { "Open here" } else { "Close pane" })
            .on_click(cx.listener(move |_, _, _, cx| {
                // An extra window may have drawn it; mods load in the main one.
                let (this, id, asked) = (cx.weak_entity(), id.clone(), asked.clone());
                cx.defer(move |cx| {
                    let _ = Self::in_main(&this, cx, |this, window, cx| this.answer_waiting(&id, &asked, open, window, cx));
                });
            }));
        let id = pane.to_owned();
        div().id(SharedString::from(format!("waiting-{pane}"))).size_full().p(settings::z(14.0)).overflow_y_scroll()
            .on_any_mouse_down(cx.listener(move |this, _, _, cx| this.press_mod_pane(&id, cx)))
            .flex().flex_col().items_start().gap(settings::z(8.0)).text_size(settings::z(13.0)).text_color(c("dim"))
            .child(div().flex_none().text_color(c("foreground")).child(format!("{machine}'s layout shows the mod {name} here")))
            .child(div().flex_none().child(why))
            .children(problem.map(|text| div().flex_none().text_color(c("blocked")).child(text)))
            .child(button)
            .children((!props.is_null()).then(|| div().flex_none().w_full().child(format!("Its props: {props}"))))
            .into_any_element()
    }
}
