//! The "Pair a phone" window: one at a time, drawn from `Pairing`.

use super::{Cmd, Incoming, Matrix, Pairing, Phase, Session};
use crate::settings::{self, color as c};
use gpui::prelude::FluentBuilder as _;
use gpui::*;
use gpui_base::input::{Input, InputEditorStyle, InputEvent, InputState};
use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

thread_local! {
    static OPEN: RefCell<Option<WindowHandle<PairWindow>>> = const { RefCell::new(None) };
}

/// Opens the window, or brings the open one forward.
pub fn open(cx: &mut App) {
    if let Some(handle) = OPEN.with_borrow(|h| *h)
        && handle.update(cx, |_, window, _| window.activate_window()).is_ok()
    {
        return;
    }
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(None, size(px(460.0), px(640.0)), cx))),
        titlebar: Some(TitlebarOptions { title: Some("Pair a Phone".into()), ..Default::default() }),
        app_id: Some("herdr-app".into()),
        ..Default::default()
    };
    let opened = cx.open_window(options, |window, cx| {
        hide_from_capture(window);
        let view = cx.new(|cx| PairWindow::new(window, cx));
        let weak = view.downgrade();
        window.on_window_should_close(cx, move |_, cx| {
            // End of input: the helper cancels what's pending and cleans up.
            let _ = weak.update(cx, |this, _| this.end());
            true
        });
        view
    });
    if let Ok(handle) = opened {
        OPEN.with_borrow_mut(|h| *h = Some(handle));
        cx.activate(true);
    }
}

pub struct PairWindow {
    pairing: Pairing,
    session: Option<Session>,
    input: Entity<InputState>,
    qr: Option<Rc<Matrix>>,
    _tasks: Vec<Task<()>>,
}

impl PairWindow {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Code shown on your phone"));
        input.update(cx, |state, _| state.set_editor_style(input_style()));
        cx.subscribe_in(&input, window, |this, _, event: &InputEvent, window, cx| {
            if let InputEvent::PressEnter { .. } = event {
                this.confirm(window, cx);
            }
        })
        .detach();
        let helper = super::helper();
        let session = helper.as_deref().map(|bin| Session::spawn(bin, &["--json"]));
        let mut pairing = Pairing::new(helper.is_some());
        let mut tasks = Vec::new();
        let session = match session {
            Some(Ok(session)) => {
                let events = session.events.clone();
                tasks.push(cx.spawn_in(window, async move |this, cx| {
                    while let Ok(incoming) = events.recv().await {
                        if this.update_in(cx, |this, window, cx| this.receive(incoming, window, cx)).is_err() {
                            break;
                        }
                    }
                }));
                // The countdown under the code.
                tasks.push(cx.spawn(async move |this, cx| {
                    loop {
                        cx.background_executor().timer(Duration::from_secs(1)).await;
                        if this.update(cx, |this, cx| if matches!(this.pairing.phase, Phase::Code { .. }) { cx.notify() }).is_err() {
                            break;
                        }
                    }
                }));
                Some(session)
            }
            Some(Err(error)) => {
                pairing.ended(None, Some(format!("It couldn't start: {error}.")));
                None
            }
            None => None,
        };
        Self { pairing, session, input, qr: None, _tasks: tasks }
    }

    fn receive(&mut self, incoming: Incoming, window: &mut Window, cx: &mut Context<Self>) {
        match incoming {
            Incoming::Event(event) => {
                let offer = matches!(event, super::Event::Offer { .. });
                self.pairing.apply(event);
                self.qr = match &self.pairing.phase {
                    Phase::Code { code, .. } => super::qr(code.expose()).map(Rc::new),
                    _ => None,
                };
                if offer {
                    self.input.update(cx, |state, cx| {
                        state.set_value("", window, cx);
                        state.focus(window, cx);
                    });
                }
            }
            Incoming::Ended { status, detail } => {
                self.pairing.ended(status, detail);
                self.session = None;
            }
        }
        if self.pairing.over && self.pairing.closing {
            window.remove_window();
            return;
        }
        cx.notify();
    }

    fn send(&mut self, cmd: Option<Cmd>, cx: &mut Context<Self>) {
        let Some(cmd) = cmd else { return };
        if let Some(session) = &mut self.session
            && session.send(&cmd).is_err()
        {
            // It's gone: its Ended arrives next and says so.
            session.close();
        }
        cx.notify();
    }

    fn confirm(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let typed = self.input.read(cx).value().to_string();
        if typed.trim().is_empty() {
            return;
        }
        let cmd = self.pairing.confirm(&typed);
        self.send(cmd, cx);
    }

    fn decline(&mut self, cx: &mut Context<Self>) {
        let cmd = self.pairing.confirm("");
        self.send(cmd, cx);
    }

    fn fresh(&mut self, cx: &mut Context<Self>) {
        let cmd = self.pairing.fresh();
        self.send(cmd, cx);
    }

    fn revoke(&mut self, cx: &mut Context<Self>) {
        let cmd = self.pairing.revoke();
        self.send(cmd, cx);
    }

    /// Done keeps what was added; the window closes once the helper finishes.
    fn done(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.pairing.done() {
            Some(cmd) => self.send(Some(cmd), cx),
            None => window.remove_window(),
        }
    }

    /// Cancel: the helper removes the code's line and socket; the window closes at once.
    fn cancel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.pairing.over {
            self.send(Some(Cmd::Cancel), cx);
        }
        window.remove_window();
    }

    fn end(&mut self) {
        if let Some(session) = &mut self.session {
            session.close();
        }
    }

    fn body(&self, cx: &mut Context<Self>) -> Div {
        let login = self.pairing.login.clone();
        match &self.pairing.phase {
            Phase::Missing => column()
                .child(title(super::NOT_BUNDLED))
                .child(text("Pairing runs kelpie-pair, which ships inside Herdr.app. This build has none: releases carry it once the pinned public Kelpie commit is set, and a development build can point KELPIE_PAIR_BIN at one built from the public Kelpie source (swift build --product kelpie-pair)."))
                .child(row().child(button("close", "Close", true).on_click(cx.listener(|_, _, w, _| w.remove_window())))),
            Phase::Starting => column()
                .child(title("Pair a phone"))
                .child(text(if login.is_some() { "Making a code…" } else { "Checking this Mac's SSH server…" })),
            Phase::Code { exp: _, name, addrs, port, user, notes, .. } => {
                let left = self.pairing.remaining(now()).unwrap_or(0);
                let place = match (user, port) {
                    (Some(user), Some(port)) => format!("{user} on port {port}"),
                    (Some(user), None) => user.clone(),
                    (None, Some(port)) => format!("port {port}"),
                    (None, None) => String::new(),
                };
                column()
                    .child(title("Pair a phone"))
                    .child(text("In Kelpie on your phone, add a machine and scan this code."))
                    .child(div().flex().justify_center().child(qr_view(self.qr.clone())))
                    .child(div().text_size(px(13.0)).font_weight(FontWeight::SEMIBOLD).text_color(if left > 0 { c("foreground") } else { c("blocked") })
                        .child(if left > 0 { format!("Expires in {}", super::clock(left)) } else { "This code has expired.".into() }))
                    .child(fact("Machine", name.clone()))
                    .when(!addrs.is_empty(), |d| d.child(fact("Addresses", addrs.join(", "))))
                    .when(!place.is_empty(), |d| d.child(fact("Login", place)))
                    .children(notes.iter().map(|n| small(n.clone())))
                    .child(row()
                        .child(button("fresh", "New code", false).on_click(cx.listener(|this, _, _, cx| this.fresh(cx))))
                        .child(button("cancel", "Cancel", false).on_click(cx.listener(|this, _, w, cx| this.cancel(w, cx)))))
            }
            Phase::Offer { phone, keys, attempt, tries, sent } => {
                let sent = *sent;
                column()
                    .child(title("A phone wants to pair"))
                    .child(text(super::offer_prompt(phone.as_deref(), keys)))
                    .child(text("Type the code shown on your phone. Only pair a phone you're holding."))
                    .when(*attempt > 1, |d| d.child(warn(format!("That code didn't match. Try {attempt} of {tries}."))))
                    .child(div().h(px(36.0)).child(Input::new(&self.input)))
                    .child(row()
                        .child(button("confirm", if sent { "Checking…" } else { "Pair" }, true).when(!sent, |b| b.on_click(cx.listener(|this, _, w, cx| this.confirm(w, cx)))))
                        .child(button("decline", "Decline", false).when(!sent, |b| b.on_click(cx.listener(|this, _, _, cx| this.decline(cx))))))
            }
            Phase::Paired { phone, fingerprints, keys, already_present, revoking } => {
                let who = phone.as_deref().filter(|p| !p.trim().is_empty()).map_or_else(|| "a phone that gave no name".to_owned(), |p| format!("the phone calling itself \"{}\"", super::claim(p)));
                let revoking = *revoking;
                column()
                    .child(title("Device paired"))
                    .child(text(if fingerprints.is_empty() {
                        format!("Paired {who}: its keys were already on this Mac, so nothing was added.")
                    } else {
                        format!("Added these keys from {who} to this Mac's ~/.ssh/authorized_keys:")
                    }))
                    .children(fingerprints.iter().enumerate().map(|(i, fp)| {
                        let kind = keys.get(i).cloned().unwrap_or_default();
                        div().flex().flex_col().child(small(kind)).child(mono(fp.clone()))
                    }))
                    .when(*already_present > 0, |d| d.child(small(match already_present {
                        1 => "1 offered key was already there; Revoke leaves it.".to_owned(),
                        n => format!("{n} offered keys were already there; Revoke leaves them."),
                    })))
                    .child(row()
                        .child(button("done", "Done", true).on_click(cx.listener(|this, _, w, cx| this.done(w, cx))))
                        .when(!fingerprints.is_empty(), |r| r.child(button("revoke", if revoking { "Removing…" } else { "Revoke" }, false)
                            .when(!revoking, |b| b.on_click(cx.listener(|this, _, _, cx| this.revoke(cx)))))))
            }
            Phase::Revoked { problem, .. } => column()
                .child(title(if problem.is_some() { "Revoke failed" } else { "Keys removed" }))
                .child(match problem {
                    Some(p) => warn(format!("{p} The keys may still be in ~/.ssh/authorized_keys.")),
                    None => text("The keys this pairing added are gone: that phone can't log in with them."),
                })
                .child(row().child(button("close", "Close", true).on_click(cx.listener(|this, _, w, cx| this.done(w, cx))))),
            Phase::Error { message, can_retry, .. } => {
                let retry = *can_retry && self.pairing.can_fresh();
                column()
                    .child(title("Pairing stopped"))
                    .child(text(message.clone()))
                    .child(row()
                        .when(retry, |r| r.child(button("fresh", "New code", true).on_click(cx.listener(|this, _, _, cx| this.fresh(cx)))))
                        .child(button("done", "Done", !retry).on_click(cx.listener(|this, _, w, cx| this.done(w, cx)))))
            }
            Phase::Finished { summary } => column()
                .child(title("Pairing finished"))
                .when_some(summary.clone(), |d, s| d.child(text(s)))
                .child(row().child(button("close", "Close", true).on_click(cx.listener(|_, _, w, _| w.remove_window())))),
            Phase::Ended { message } => column()
                .child(title("Pairing stopped"))
                .child(text(message.clone()))
                .child(row().child(button("close", "Close", true).on_click(cx.listener(|_, _, w, _| w.remove_window())))),
        }
    }
}

impl Drop for PairWindow {
    fn drop(&mut self) {
        self.end();
    }
}

impl Render for PairWindow {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let note = self.pairing.note.clone();
        div()
            .size_full()
            .flex()
            .flex_col()
            .p(px(24.0))
            .bg(c("background"))
            .text_color(c("foreground"))
            .font_family(settings::get().ui_font_family.clone())
            .child(self.body(cx))
            .when_some(note, |d, n| d.child(div().pt(px(12.0)).child(small(n))))
    }
}

/// Screen sharing and recording show the window blank: the QR code is a
/// secret for its two minutes (the code typed from the phone still guards a
/// photographed one; this only narrows who sees it).
fn hide_from_capture(window: &Window) {
    use objc2::runtime::AnyObject;
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let Ok(handle) = HasWindowHandle::window_handle(window) else { return };
    let RawWindowHandle::AppKit(appkit) = handle.as_raw() else { return };
    let view = appkit.ns_view.as_ptr().cast::<AnyObject>();
    // NSWindowSharingNone = 0.
    unsafe {
        let ns_window: *mut AnyObject = objc2::msg_send![view, window];
        if !ns_window.is_null() {
            let _: () = objc2::msg_send![ns_window, setSharingType: 0usize];
        }
    }
}

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// Dark modules on white with a four-module quiet zone, whatever the theme:
/// cameras read dark on light.
fn qr_view(matrix: Option<Rc<Matrix>>) -> impl IntoElement {
    const SIDE: f32 = 264.0;
    div().w(px(SIDE)).h(px(SIDE)).bg(gpui::white()).rounded(px(6.0)).child(
        canvas(
            |_, _, _| {},
            move |bounds, _, window, _| {
                let Some(m) = matrix else { return };
                let cells = (m.size + 8) as f32;
                let unit = (f32::from(bounds.size.width).min(f32::from(bounds.size.height)) / cells).floor().max(1.0);
                let origin = bounds.origin + point(px((f32::from(bounds.size.width) - unit * cells) / 2.0), px((f32::from(bounds.size.height) - unit * cells) / 2.0));
                for y in 0..m.size {
                    // Runs of dark modules in a row, one quad each.
                    let mut x = 0;
                    while x < m.size {
                        if !m.at(x, y) {
                            x += 1;
                            continue;
                        }
                        let start = x;
                        while x < m.size && m.at(x, y) {
                            x += 1;
                        }
                        let at = origin + point(px(unit * (start + 4) as f32), px(unit * (y + 4) as f32));
                        window.paint_quad(fill(Bounds::new(at, size(px(unit * (x - start) as f32), px(unit))), gpui::black()));
                    }
                }
            },
        )
        .size_full(),
    )
}

fn input_style() -> InputEditorStyle {
    InputEditorStyle {
        foreground: c("foreground"),
        muted_foreground: c("muted"),
        background: c("input"),
        border: c("border"),
        selection: c("selection"),
        caret: c("foreground"),
        ..InputEditorStyle::default()
    }
}

fn column() -> Div {
    div().flex().flex_col().gap(px(12.0))
}

fn row() -> Div {
    div().flex().gap(px(10.0)).pt(px(6.0))
}

fn title(s: impl Into<SharedString>) -> Div {
    div().text_size(px(20.0)).font_weight(FontWeight::SEMIBOLD).child(s.into())
}

fn text(s: impl Into<SharedString>) -> Div {
    div().text_size(px(14.0)).line_height(px(21.0)).child(s.into())
}

fn small(s: impl Into<SharedString>) -> Div {
    div().text_size(px(12.5)).line_height(px(18.0)).text_color(c("muted")).child(s.into())
}

fn warn(s: impl Into<SharedString>) -> Div {
    div().text_size(px(13.0)).line_height(px(19.0)).text_color(c("blocked")).child(s.into())
}

fn mono(s: impl Into<SharedString>) -> Div {
    div().text_size(px(12.0)).font_family(settings::get().font_family.clone()).child(s.into())
}

fn fact(label: &'static str, value: String) -> Div {
    div().flex().gap(px(8.0)).text_size(px(13.0)).child(div().w(px(80.0)).flex_shrink_0().text_color(c("muted")).child(label)).child(div().flex_1().min_w_0().child(value))
}

fn button(id: &'static str, label: &'static str, primary: bool) -> Stateful<Div> {
    div()
        .id(id)
        .h(px(34.0))
        .px(px(16.0))
        .flex()
        .items_center()
        .rounded(px(8.0))
        .cursor_pointer()
        .text_size(px(13.5))
        .font_weight(FontWeight::SEMIBOLD)
        .when(primary, |d| d.bg(c("accent")).text_color(c("accent_foreground")).hover(|s| s.opacity(0.9)))
        .when(!primary, |d| d.border_1().border_color(c("border")).text_color(c("foreground")).hover(|s| s.bg(c("raised"))))
        .child(label)
}
