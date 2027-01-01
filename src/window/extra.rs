//! More windows (docs/multi-window-design.md). The main window keeps the
//! model, the core connection, every terminal view and the mods; an extra
//! window shows one space with those same views. A space is shown in one
//! window at a time, so a view is never drawn twice.
//!
//! Keys and clicks in an extra window run the main window's commands *as*
//! that window: for the length of the command the shown space is the extra
//! window's (`act_for`), then the main window's comes back (`done_acting`).

use super::*;
use crate::place::Place;

/// windows.json: the extra windows, what each shows and where, for the next start.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub(super) struct Saved {
    id: String,
    space: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    place: Option<Place>,
}

pub(super) struct Extra {
    pub(super) id: String,
    pub(super) space: String,
    pub(super) handle: Option<WindowHandle<ExtraWindow>>,
    place: Option<Place>,
}

struct Acting {
    id: String,
    /// The space the main window showed before.
    main_active: Option<String>,
    modals: usize,
}

#[derive(Default)]
pub(super) struct Extras {
    pub(super) list: Vec<Extra>,
    /// Saved windows whose space's machine hasn't loaded yet.
    pub(super) waiting: Vec<Saved>,
    /// Saved windows that failed to open this run: kept in the file, not retried.
    failed: Vec<Saved>,
    acting: Option<Acting>,
    /// What the main window showed before the command running now (`run_as`):
    /// one that selected a space another window shows brings that window forward.
    before: Option<Option<String>>,
    pub(super) main: Option<WindowHandle<AppWindow>>,
    written: Option<String>,
    write: Option<Task<()>>,
}

fn path() -> PathBuf {
    file("windows.json")
}

/// The machine a space lives on, from its id (`mirror::qualify`); "" is this one.
fn machine_of(space: &str) -> &str {
    space.split_once('/').map_or("", |(m, _)| m)
}

/// What an extra window shows after a command it ran.
#[derive(Debug, PartialEq)]
pub(super) enum After {
    /// The same space.
    Same,
    /// Its space is gone: the window closes.
    Close,
    /// Another space, which the main window didn't show.
    Show(String),
    /// The main window's space: the two swap.
    Swap(String),
    /// A space another window shows: that one comes forward, this one stays.
    Raise(String),
}

pub(super) fn after_acting(old: &str, now: Option<&str>, exists: impl Fn(&str) -> bool, main: Option<&str>, holder: impl Fn(&str) -> Option<String>) -> After {
    if !exists(old) {
        return After::Close;
    }
    let Some(now) = now.filter(|n| *n != old && exists(n)) else { return After::Same };
    if let Some(other) = holder(now) {
        return After::Raise(other);
    }
    if main == Some(now) { After::Swap(now.to_owned()) } else { After::Show(now.to_owned()) }
}

/// The space the main window shows when its own is taken: the next free one
/// after it, else before it, else none.
pub(super) fn fallback(spaces: &[String], from: Option<&str>, taken: impl Fn(&str) -> bool) -> Option<String> {
    let n = spaces.len();
    let start = from.and_then(|f| spaces.iter().position(|s| s == f)).unwrap_or(0);
    (0..n).map(|k| &spaces[(start + k) % n]).find(|s| !taken(s)).cloned()
}

/// The lowest free window id: w2, w3, ... (the main window is the first).
pub(super) fn next_id<'a>(taken: impl Iterator<Item = &'a str> + Clone) -> String {
    (2..).map(|n| format!("w{n}")).find(|id| !taken.clone().any(|t| t == id)).expect("a free id")
}

impl Extras {
    pub(super) fn load(main: Option<WindowHandle<AppWindow>>) -> Self {
        let text = std::fs::read_to_string(path()).ok();
        let waiting: Vec<Saved> = text.as_deref().and_then(|s| serde_json::from_str(s).ok()).unwrap_or_default();
        Extras { waiting, main, written: text, ..Default::default() }
    }

    pub(super) fn holder(&self, space: &str) -> Option<&Extra> {
        self.list.iter().find(|e| e.space == space)
    }

    fn holder_except(&self, space: &str, id: &str) -> Option<String> {
        self.list.iter().find(|e| e.space == space && e.id != id).map(|e| e.id.clone())
    }

    fn get(&self, id: &str) -> Option<&Extra> {
        self.list.iter().find(|e| e.id == id)
    }

    fn saved(&self) -> Vec<Saved> {
        self.list.iter().map(|e| Saved { id: e.id.clone(), space: e.space.clone(), place: e.place.clone() })
            .chain(self.waiting.iter().cloned()).chain(self.failed.iter().cloned()).collect()
    }

    /// Writes windows.json when it changed (never while quitting: the windows
    /// closing then open again next start). Moves wait for the window to settle.
    fn save(&mut self, settle: bool, cx: &App) {
        if QUITTING.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        let saved = self.saved();
        let text = (!saved.is_empty()).then(|| serde_json::to_string_pretty(&saved).unwrap_or_default() + "\n");
        if text == self.written {
            return;
        }
        self.written = text.clone();
        let write = move || match &text {
            Some(text) => { write_atomic(&path(), text); }
            None => { let _ = std::fs::remove_file(path()); }
        };
        if settle {
            let ex = cx.background_executor().clone();
            self.write = Some(cx.background_executor().spawn(async move {
                ex.timer(Duration::from_millis(400)).await;
                write();
            }));
        } else {
            self.write = None;
            write();
        }
    }

    /// The main window is gone: so are the others (they open again next start).
    pub(super) fn close_all(&mut self, cx: &mut App) {
        for handle in self.list.drain(..).filter_map(|e| e.handle) {
            let _ = handle.update(cx, |_, window, _| window.remove_window());
        }
    }
}

impl AppWindow {
    /// A space another window shows, from where the command running now stands.
    pub(super) fn space_taken(&self, space: &str) -> bool {
        match &self.extras.acting {
            Some(a) => a.main_active.as_deref() == Some(space) || self.extras.holder_except(space, &a.id).is_some(),
            None => self.extras.holder(space).is_some(),
        }
    }

    /// The window showing a space: an extra window's id, or None for the main one.
    pub(super) fn window_of_space(&self, space: &str) -> Option<String> {
        self.extras.holder(space).map(|e| e.id.clone())
    }

    /// Before a command the main window runs: what it shows now.
    pub(super) fn note_before_command(&mut self) {
        if self.extras.acting.is_none() {
            self.extras.before = Some(self.model.active.clone());
        }
    }

    pub(super) fn after_command(&mut self) {
        self.extras.before = None;
    }

    /// Part of `sync`: saved windows open once their space's machine has loaded,
    /// windows whose space is gone close, and the main window never shows a
    /// space another window shows.
    pub(super) fn sync_extras(&mut self, cx: &mut Context<Self>) {
        let loaded = |m: &str| self.documents.get(m).is_some_and(|s| s.available || s.document.is_some());
        let (ready, waiting): (Vec<Saved>, Vec<Saved>) = std::mem::take(&mut self.extras.waiting).into_iter().partition(|s| loaded(machine_of(&s.space)));
        self.extras.waiting = waiting;
        let mut changed = false;
        for saved in ready {
            changed = true;
            if self.model.space(&saved.space).is_some() && self.extras.holder(&saved.space).is_none() && self.extras.get(&saved.id).is_none() {
                self.open_extra(saved.id, saved.space, saved.place, false, cx);
            }
        }
        if self.extras.acting.is_none() {
            let gone: Vec<String> = self.extras.list.iter().filter(|e| self.model.space(&e.space).is_none()).map(|e| e.id.clone()).collect();
            for id in gone {
                changed = true;
                self.drop_extra(&id, cx);
            }
            if let Some(active) = self.model.active.clone()
                && let Some(handle) = self.extras.holder(&active).map(|h| h.handle)
            {
                // Selected from here (sidebar, link, script): that window comes forward.
                if let Some(Some(before)) = self.extras.before.take().filter(|b| b.as_deref().is_some_and(|b| self.model.space(b).is_some())) {
                    if let Some(handle) = handle {
                        cx.defer(move |cx| { let _ = handle.update(cx, |_, window, _| window.activate_window()); });
                    }
                    self.model.active = Some(before);
                }
                if self.model.active.as_deref().is_none_or(|a| self.model.space(a).is_none() || self.extras.holder(a).is_some()) {
                    let spaces: Vec<String> = self.model.spaces.iter().map(|s| s.id.clone()).collect();
                    self.model.active = fallback(&spaces, Some(&active), |s| self.extras.holder(s).is_some());
                }
            }
        }
        if changed {
            self.extras.save(false, cx);
        }
    }

    fn drop_extra(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(i) = self.extras.list.iter().position(|e| e.id == id) else { return };
        let extra = self.extras.list.remove(i);
        if let Some(handle) = extra.handle {
            cx.defer(move |cx| { let _ = handle.update(cx, |_, window, _| window.remove_window()); });
        }
    }

    fn open_extra(&mut self, id: String, space: String, place: Option<Place>, activate: bool, cx: &mut Context<Self>) {
        let Some(main) = self.extras.main else { return };
        self.extras.list.push(Extra { id: id.clone(), space: space.clone(), handle: None, place: place.clone() });
        let owner = cx.weak_entity();
        // GPUI draws a new window before returning: open it after this update,
        // so its first frame can read the model.
        cx.defer(move |cx| {
            let (bounds, display_id) = crate::place::open_at(place.as_ref(), (960.0, 640.0), cx);
            let options = WindowOptions {
                window_bounds: Some(bounds),
                display_id,
                titlebar: Some(TitlebarOptions { title: Some("Herdr".into()), appears_transparent: false, traffic_light_position: None }),
                app_id: Some(std::env::var("HERDR_APP_ID").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "herdr-app".into())),
                ..Default::default()
            };
            let opened = cx.open_window(options, |window, cx| cx.new(|cx| ExtraWindow::new(id.clone(), owner.clone(), main, window, cx)));
            match opened {
                Ok(handle) => {
                    let place = handle.update(cx, |_, window, cx| crate::place::of(window, cx)).ok().flatten();
                    let kept = main.update(cx, |this, window, cx| {
                        let Some(extra) = this.extras.list.iter_mut().find(|e| e.id == id) else { return false };
                        extra.handle = Some(handle);
                        // Where it opened, so it opens there again even if never moved.
                        this.extra_moved(&id, place, cx);
                        this.sync(window, cx);
                        true
                    });
                    if !matches!(kept, Ok(true)) {
                        let _ = handle.update(cx, |_, window, _| window.remove_window());
                    } else if activate {
                        let _ = handle.update(cx, |this, window, cx| {
                            window.activate_window();
                            this.refocus(window, cx);
                        });
                    }
                }
                Err(error) => {
                    let _ = main.update(cx, |this, window, cx| {
                        this.extras.list.retain(|e| e.id != id);
                        if activate {
                            this.command_error("window.new", &error.to_string(), window, cx);
                        } else {
                            // A saved window that can't open now stays saved for the next start.
                            tracing::warn!("cannot open window {id}: {error:#}");
                            this.extras.failed.push(Saved { id, space, place });
                        }
                        this.extras.save(false, cx);
                        this.sync(window, cx);
                    });
                }
            }
        });
    }

    /// `window.new {space?, name?, folder?}`: an existing space in a window of
    /// its own, else a new space (as space.new) in a new window.
    pub(super) fn window_new(&mut self, a: &Value, cx: &mut Context<Self>) {
        if self.extras.main.is_none() {
            return self.fail("no main window to open windows from");
        }
        let space = match Self::owned(a, "space") {
            Some(id) => {
                if self.model.space(&id).is_none() {
                    return self.fail(format!("no space {id:?}"));
                }
                if let Some(holder) = self.extras.holder(&id) {
                    let (wid, handle) = (holder.id.clone(), holder.handle);
                    if let Some(handle) = handle {
                        cx.defer(move |cx| { let _ = handle.update(cx, |_, window, _| window.activate_window()); });
                    }
                    return self.answer(Ok(json!({ "window": wid, "space": id })));
                }
                id
            }
            // A new space starts its terminal off the UI thread (`prepare_launch`), then
            // opens here through `window_for_new_space`.
            None => return self.fail("window.new without space starts a new space: run it as a command"),
        };
        let id = self.open_window_for(space.clone(), cx);
        self.answer(Ok(json!({ "window": id, "space": space })));
    }

    /// `window.new` for a space its launch just made: the reply of `space.new` becomes `{window, space}`.
    pub(super) fn window_for_new_space(&mut self, made: &Value, cx: &mut Context<Self>) -> Value {
        let space = made["space"].as_str().unwrap_or_default().to_owned();
        let id = self.open_window_for(space.clone(), cx);
        json!({ "window": id, "space": space })
    }

    fn open_window_for(&mut self, space: String, cx: &mut Context<Self>) -> String {
        let id = next_id(self.extras.list.iter().map(|e| e.id.as_str()).chain(self.extras.waiting.iter().chain(&self.extras.failed).map(|s| s.id.as_str())));
        if let Some(acting) = &self.extras.acting
            && acting.main_active.as_deref() == Some(space.as_str())
        {
            // Taken from the main window: it shows another one when the command ends.
            self.extras.acting.as_mut().unwrap().main_active = None;
        }
        self.open_extra(id.clone(), space, None, true, cx);
        self.extras.save(false, cx);
        id
    }

    /// `window.close {window?}`: an extra window (default: the one the key was
    /// pressed in). Its space goes back to the main window's list.
    pub(super) fn window_close(&mut self, a: &Value, cx: &mut Context<Self>) {
        let id = Self::owned(a, "window").or_else(|| self.extras.acting.as_ref().map(|a| a.id.clone()));
        let Some(id) = id else { return self.fail("window.close needs window") };
        if self.extras.get(&id).is_none() {
            return self.fail(format!("no window {id:?} (`herdr-app status` lists them)"));
        }
        self.drop_extra(&id, cx);
        self.extras.save(false, cx);
    }

    /// The window's own close button.
    fn extra_closed(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if QUITTING.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        self.extras.list.retain(|e| e.id != id);
        self.extras.save(false, cx);
        self.sync(window, cx);
    }

    fn extra_moved(&mut self, id: &str, place: Option<Place>, cx: &mut Context<Self>) {
        if let Some(extra) = self.extras.list.iter_mut().find(|e| e.id == id)
            && place.is_some()
            && extra.place != place
        {
            extra.place = place;
            self.extras.save(true, cx);
        }
    }

    /// Runs a key's command for an extra window, in that window: what it shows
    /// stands in for the main window's space until `done_acting`.
    /// False when it didn't start (then there is nothing for `done_acting` to end).
    pub(super) fn act_for(&mut self, id: &str, name: &str, args: Value, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(space) = self.extras.get(id).map(|e| e.space.clone()) else { return false };
        if self.extras.acting.is_some() {
            return false;
        }
        let modals = self.overlays.iter().filter(|o| o.kind.modal_keys()).count();
        self.extras.acting = Some(Acting { id: id.to_owned(), main_active: self.model.active.clone(), modals });
        self.model.active = Some(space);
        self.focused_pane = self.model.focused_pane();
        self.synced_model_pane = self.focused_pane.clone();
        self.focused_block = None;
        if crate::keys::current(name) == "window.close" && args.get("window").is_none() {
            self.window_close(&json!({ "window": id }), cx);
        } else {
            self.run_key(name, args, window, cx);
        }
        true
    }

    /// After `act_for`, in the main window: the extra window takes the space
    /// the command left shown, and the main window gets its own back.
    pub(super) fn done_acting(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(acting) = self.extras.acting.take() else { return };
        let mut main = acting.main_active.filter(|s| self.model.space(s).is_some());
        if let Some(i) = self.extras.list.iter().position(|e| e.id == acting.id) {
            let old = self.extras.list[i].space.clone();
            let now = self.model.active.clone();
            let after = after_acting(&old, now.as_deref(), |s| self.model.space(s).is_some(), main.as_deref(), |s| self.extras.holder_except(s, &acting.id));
            match after {
                After::Same => {}
                After::Close => self.drop_extra(&acting.id, cx),
                After::Show(now) => self.extras.list[i].space = now,
                After::Swap(now) => {
                    self.extras.list[i].space = now;
                    main = Some(old);
                }
                After::Raise(other) => {
                    if let Some(handle) = self.extras.get(&other).and_then(|e| e.handle) {
                        cx.defer(move |cx| { let _ = handle.update(cx, |_, window, _| window.activate_window()); });
                    }
                }
            }
        }
        if main.is_none() {
            let spaces: Vec<String> = self.model.spaces.iter().map(|s| s.id.clone()).collect();
            main = fallback(&spaces, None, |s| self.extras.holder(s).is_some());
        }
        self.model.active = main;
        self.extras.save(false, cx);
        self.sync(window, cx);
        // A dialog it opened (rename, confirm) is in this window: bring it forward.
        if self.overlays.iter().filter(|o| o.kind.modal_keys()).count() > acting.modals {
            window.activate_window();
            self.restore_focus(window, cx);
        }
    }

    /// A command is running for an extra window (`act_for` to `done_acting`).
    pub(super) fn extra_acting(&self) -> bool {
        self.extras.acting.is_some()
    }

    /// A pane another window shows: never drawn here too (one view, one place).
    pub(super) fn pane_elsewhere(&self, pane: &str) -> bool {
        self.extras.acting.is_none() && self.model.space_of(pane).is_some_and(|s| self.extras.holder(&s.id).is_some())
    }

    /// A click on a pane another window shows focuses it there, without
    /// showing its space here. True when it was such a pane.
    pub(super) fn focus_in_extra(&mut self, pane: &str, cx: &mut Context<Self>) -> bool {
        if self.extras.acting.is_some() {
            return false;
        }
        let Some(space) = self.model.space_of(pane).map(|s| s.id.clone()) else { return false };
        if self.extras.holder(&space).is_none() {
            return false;
        }
        let Some(tab) = self.model.tab_of(pane).map(|t| t.id.clone()) else { return false };
        if let Some(tab) = self.model.tab_mut(&tab)
            && tab.focused.as_deref() != Some(pane)
        {
            tab.focus(pane);
            self.publish(cx);
            self.save();
            cx.notify();
        }
        true
    }

    /// Terminals and mod panes the extra windows draw, for `visible`.
    pub(super) fn extra_visible(&self, terms: &mut Vec<(String, String)>, mods: &mut Vec<(String, Instance)>) {
        let header = self.pane_style().and_then(|s| s.header.as_ref()).and_then(|h| match &h.content {
            HeaderContent::Mod { name, props } => Some((name.clone(), props.clone())),
            HeaderContent::Builtin(_) => None,
        });
        for extra in &self.extras.list {
            if self.model.active.as_deref() == Some(extra.space.as_str()) {
                continue;
            }
            let Some(tab) = self.model.space(&extra.space).and_then(|s| s.active_tab()) else { continue };
            for n in tab.shown().visible_blocks() {
                if let Some((name, props)) = &header
                    && n.is_pane()
                    && pane_size::TabFrame::for_tab(self.pane_style().unwrap(), tab).is_some()
                {
                    mods.push(pane_header_mod(n, name, props));
                }
                match n.content() {
                    Some(Content::Terminal { terminal }) => terms.push((n.id.clone(), terminal.clone())),
                    Some(Content::Mod { name, props }) if !self.waits(&n.id, name, props) => mods.push((n.id.clone(), Instance { name: name.clone(), props: props.clone() })),
                    _ => {}
                }
                if let Some(a) = self.swapped.get(&n.id) {
                    terms.push((format!("{}{SWAP}", n.id), a.clone()));
                }
            }
        }
    }

    /// Whether any Herdr window has the keyboard: `window` (the main one, or an extra running a
    /// command through `act_for`), the main window, or an extra. A window being updated can't be
    /// asked through its handle, so `window` is asked directly.
    pub(super) fn herdr_in_front(&self, window: &Window, cx: &mut App) -> bool {
        window.is_window_active() || self.extras.main.is_some_and(|h| h.is_active(cx).unwrap_or(false)) || self.extra_active(cx)
    }

    /// Whether an extra window has the keyboard (the person is looking at it).
    pub(super) fn extra_active(&self, cx: &mut App) -> bool {
        self.extras.list.iter().filter_map(|e| e.handle).any(|h| h.is_active(cx).unwrap_or(false))
    }

    /// The terminal with the keyboard in the extra window that has it, when one does.
    pub(super) fn extra_focused(&self, cx: &mut App) -> Option<Option<String>> {
        let extra = self.extras.list.iter().find(|e| e.handle.is_some_and(|h| h.is_active(cx).unwrap_or(false)))?;
        let pane = self.model.space(&extra.space).and_then(|s| s.active_tab()).and_then(|t| t.focused_pane());
        Some(pane.and_then(|p| self.pane_term(&p)).map(|t| t.address.clone()))
    }

    /// For `herdr-app status`.
    pub(super) fn windows_status(&self) -> Value {
        self.extras.list.iter().map(|e| json!({
            "window": e.id, "space": e.space,
            "tab": self.model.space(&e.space).and_then(|s| s.active_tab()).map(|t| t.id.clone()),
        })).collect()
    }

    /// The pane an extra window gives the keyboard to.
    fn extra_focus(&self, id: &str, cx: &App) -> Option<FocusHandle> {
        let extra = self.extras.get(id)?;
        let pane = self.model.space(&extra.space)?.active_tab()?.focused_pane()?;
        self.pane_focus(&pane, cx)
    }

    fn extra_view(&self, id: &str, window: &Window, cx: &mut Context<Self>) -> Option<(String, Vec<TabChip>, AnyElement, String)> {
        let extra = self.extras.get(id)?;
        let space = self.model.space(&extra.space)?;
        let title = format!("{} \u{b7} Herdr", self.model.space_name(space, &home()));
        let active = space.active_tab().map(|t| t.id.clone());
        let chips = space.tabs.iter().filter(|t| t.settled.is_none() || Some(&t.id) == active.as_ref()).map(|t| TabChip {
            id: t.id.clone(),
            name: Model::tab_name(space, t),
            active: Some(&t.id) == active.as_ref(),
            status: self.model.rollup(&model::addresses(&t.root)),
        }).collect();
        let body = match space.active_tab() {
            Some(tab) => {
                let mut focused = HashSet::new();
                if let Some(p) = tab.focused_pane()
                    && self.pane_term(&p).is_some_and(|t| t.view.read(cx).owns_keyboard_focus(window, cx))
                {
                    focused.extend(tab.root.path_to(&p).unwrap_or_default());
                    focused.insert(p);
                }
                let frame = self.pane_style().and_then(|style| pane_size::TabFrame::for_tab(style, tab));
                let scope = corners::Scope::root(false, c("background"));
                self.render_node(tab.shown(), &focused, frame, scope, &mut HashSet::new(), cx)
            }
            None => div().into_any_element(),
        };
        Some((title, chips, body, self.layout_name.clone()))
    }
}

struct TabChip {
    id: String,
    name: String,
    active: bool,
    status: Option<&'static str>,
}

/// An extra window: one space, drawn with the main window's views.
pub(super) struct ExtraWindow {
    id: String,
    owner: WeakEntity<AppWindow>,
    main: WindowHandle<AppWindow>,
    focus: FocusHandle,
    title: String,
    _subs: Vec<Subscription>,
}

impl ExtraWindow {
    fn new(id: String, owner: WeakEntity<AppWindow>, main: WindowHandle<AppWindow>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut subs = Vec::new();
        if let Some(owner) = owner.upgrade() {
            subs.push(cx.observe(&owner, |_, _, cx| cx.notify()));
        }
        subs.push(cx.on_focus_lost(window, |this, window, cx| this.refocus(window, cx)));
        subs.push(cx.observe_window_bounds(window, |this, window, cx| {
            let place = crate::place::of(window, cx);
            let id = this.id.clone();
            let _ = this.owner.update(cx, |owner, cx| owner.extra_moved(&id, place, cx));
        }));
        subs.push(cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() {
                this.refocus(window, cx);
            }
        }));
        let closing = id.clone();
        window.on_window_should_close(cx, move |_, cx| {
            let _ = main.update(cx, |this, window, cx| this.extra_closed(&closing, window, cx));
            true
        });
        let focus = cx.focus_handle();
        Self { id, owner, main, focus, title: String::new(), _subs: subs }
    }

    /// The keyboard to the pane this window shows, else to the window.
    fn refocus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let id = self.id.clone();
        let pane = self.owner.upgrade().and_then(|o| o.read(cx).extra_focus(&id, cx));
        match pane {
            Some(f) if !f.is_focused(window) => f.focus(window, cx),
            Some(_) => {}
            None if !self.focus.contains_focused(window, cx) => self.focus.focus(window, cx),
            None => {}
        }
    }

    /// A key or menu item here: the main window runs it as this window.
    pub(super) fn forward(&mut self, name: &str, args: Value, window: &mut Window, cx: &mut Context<Self>) {
        let Some(owner) = self.owner.upgrade() else { return };
        let id = self.id.clone();
        if owner.update(cx, |owner, cx| owner.act_for(&id, name, args, window, cx)) {
            let _ = self.main.update(cx, |owner, window, cx| owner.done_acting(window, cx));
        }
        self.refocus(window, cx);
        cx.notify();
    }

    fn with_owner<R>(&self, cx: &mut Context<Self>, f: impl FnOnce(&mut AppWindow, &mut Context<AppWindow>) -> R) -> Option<R> {
        self.owner.upgrade().map(|o| o.update(cx, f))
    }
}

impl Render for ExtraWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        window.set_rem_size(px(settings::ui_font_size()));
        let id = self.id.clone();
        let parts = self.owner.upgrade().and_then(|o| o.update(cx, |o, cx| o.extra_view(&id, window, cx)));
        let Some((title, chips, body, layout)) = parts else {
            return div().id("herdr-extra").size_full().bg(c("background")).into_any_element();
        };
        if title != self.title {
            window.set_window_title(&title);
            self.title = title;
        }
        let z = settings::z;
        let mut strip = div().id("extra-tabs").flex_none().h(z(32.)).w_full().flex().flex_row().items_center()
            .gap(z(3.)).px(z(8.)).overflow_x_scroll().bg(c("chrome")).border_b_1().border_color(c("border"))
            .text_size(z(12.5)).font_family(settings::get().ui_font_family.clone());
        for chip in chips {
            let tab = chip.id.clone();
            strip = strip.child(div().id(SharedString::from(format!("extra-tab-{}", chip.id)))
                .flex_none().h(z(24.)).px(z(10.)).flex().items_center().gap(z(6.)).rounded(z(6.))
                .text_color(if chip.active { c("foreground") } else { c("muted") })
                .when(chip.active, |d| d.bg(c("raised")))
                .hover(|s| s.bg(c("hover")))
                .on_click(cx.listener(move |this, _, window, cx| this.forward("tab.select", json!({ "id": tab }), window, cx)))
                .child(div().max_w(z(170.)).truncate().child(chip.name))
                .when(matches!(chip.status, Some("blocked" | "done")), |d| d.child(div().size(z(6.)).rounded(z(3.)).bg(c(chip.status.unwrap()))))
                .when(chip.status == Some("working"), |d| d.child(div().size(z(6.)).rounded(z(3.)).bg(c("working")))));
        }
        strip = strip.child(div().id("extra-tab-new").flex_none().size(z(24.)).flex().items_center().justify_center()
            .rounded(z(6.)).text_color(c("dim")).hover(|s| s.bg(c("hover")).text_color(c("foreground")))
            .on_click(cx.listener(|this, _, window, cx| this.forward("tab.new", json!({}), window, cx)))
            .child("+"));
        div()
            .id("herdr-extra")
            .track_focus(&self.focus)
            .key_context(key_context("Herdr", "layout", &layout))
            .size_full()
            .flex()
            .flex_col()
            .bg(c("background"))
            .text_color(c("foreground"))
            .on_action(cx.listener(|this, a: &ShellAction, window, cx| {
                // Nothing selected: the copy chord goes to the program (#216).
                if a.id() == "terminal.copy" {
                    if this.with_owner(cx, |o, cx| o.copy_key(window, cx)) != Some(true) {
                        cx.propagate();
                    }
                    return;
                }
                if !a.id().starts_with("send:") {
                    this.forward(a.id(), Value::Null, window, cx);
                }
            }))
            .on_action(cx.listener(|this, a: &crate::keys::CommandBinding, window, cx| match a.command() {
                Ok((name, args)) => {
                    #[cfg(target_os = "macos")]
                    if let Some(action) = crate::macos::action(&name) {
                        window.dispatch_action(action, cx);
                        return;
                    }
                    this.forward(&name, args, window, cx);
                }
                Err(error) => {
                    let _ = this.main.update(cx, |o, window, cx| o.command_error("Key binding", &error, window, cx));
                }
            }))
            // Divider drags between this window's panes.
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, window, cx| {
                this.with_owner(cx, |o, cx| {
                    if o.drag.is_none() {
                        return;
                    }
                    if ev.pressed_button != Some(MouseButton::Left) {
                        o.finish_divider_drag(window, cx);
                    } else {
                        o.drag_to(ev.position);
                        cx.notify();
                    }
                });
            }))
            .on_mouse_up(MouseButton::Left, cx.listener(|this, _, window, cx| {
                this.with_owner(cx, |o, cx| o.finish_divider_drag(window, cx));
            }))
            .child(strip)
            .child(div().flex_1().min_h_0().flex().child(body))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{After, after_acting, fallback, next_id};

    #[test]
    fn a_command_moves_an_extra_window_or_brings_another_forward() {
        let exists = |s: &str| s != "gone";
        let none = |_: &str| None;
        assert_eq!(after_acting("a", Some("a"), exists, Some("m"), none), After::Same);
        assert_eq!(after_acting("a", None, exists, Some("m"), none), After::Same);
        assert_eq!(after_acting("gone", Some("b"), exists, Some("m"), none), After::Close);
        assert_eq!(after_acting("a", Some("b"), exists, Some("m"), none), After::Show("b".into()));
        assert_eq!(after_acting("a", Some("m"), exists, Some("m"), none), After::Swap("m".into()));
        assert_eq!(after_acting("a", Some("b"), exists, Some("m"), |s: &str| (s == "b").then(|| "w3".to_owned())), After::Raise("w3".into()));
        // A space that vanished during the command is not one to show.
        assert_eq!(after_acting("a", Some("gone"), exists, Some("m"), none), After::Same);
    }

    #[test]
    fn the_main_window_falls_back_to_the_next_free_space() {
        let spaces: Vec<String> = ["a", "b", "c"].map(String::from).to_vec();
        assert_eq!(fallback(&spaces, Some("b"), |s| s == "b").as_deref(), Some("c"));
        assert_eq!(fallback(&spaces, Some("c"), |s| s == "c").as_deref(), Some("a"));
        assert_eq!(fallback(&spaces, None, |s| s == "a").as_deref(), Some("b"));
        assert_eq!(fallback(&spaces, Some("a"), |_| true), None);
        assert_eq!(fallback(&[], None, |_| false), None);
    }

    #[test]
    fn window_ids_take_the_lowest_free_number() {
        assert_eq!(next_id([].into_iter()), "w2");
        assert_eq!(next_id(["w2", "w4"].into_iter()), "w3");
        assert_eq!(next_id(["w3"].into_iter()), "w2");
    }

    #[test]
    fn saved_windows_name_their_machine_by_the_space_id() {
        assert_eq!(super::machine_of("sp123"), "");
        assert_eq!(super::machine_of("studio/sp123"), "studio");
    }
}
