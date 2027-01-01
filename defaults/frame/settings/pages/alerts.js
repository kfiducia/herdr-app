import { div } from "gpui-kit";
import { v_flex, h_flex } from "gpui-base";
import { MONO } from "../ui.js";
import { appHome, playSound, readTextFile, run, window } from "herdr";

// Herdr rewrites this whenever a phone's alerts change (push.rs, `publish_phones`).
const phonesPath = () => `${appHome()}/phones-status.json`;

const STATUS = {
  getting: { label: "Getting alerts", tone: "accent" },
  paused: { label: "Alerts paused", tone: "muted" },
  cant_reach: { label: "Can't reach", tone: "warn" },
};

const ROUTE = { relay: "Through the relay", direct: "Straight to Apple (APNs)", none: "No way to send yet" };

export const REMOVE_WARNING = "Stops alerts to this phone from this Mac. The phone can still connect and use this Mac; to fully revoke it, remove its key from ~/.ssh/authorized_keys.";
export const REMOVE_TOKEN_NOTE = "Its relay token isn't revoked: alerts stop because this Mac stops sending them.";

export function ago(ms, now = Date.now()) {
  if (!ms) return null;
  const s = Math.max(0, Math.round((now - ms) / 1000));
  if (s < 60) return "just now";
  const m = Math.round(s / 60);
  if (m < 60) return `${m} min ago`;
  const h = Math.round(m / 60);
  if (h < 48) return `${h} h ago`;
  return `${Math.round(h / 24)} days ago`;
}

// One line under a phone's name: how it's reached, when it registered, and the last alert.
export function phoneFacts(phone, now = Date.now()) {
  const facts = [ROUTE[phone.route] ?? ROUTE.none];
  const registered = ago(phone.registered_ms, now);
  if (registered) facts.push(`registered ${registered}`);
  const ok = ago(phone.ok_ms, now);
  facts.push(ok ? `last alert ${ok}` : "no alert sent yet");
  return facts.join(" · ");
}

export function testLine(test, now = Date.now()) {
  if (!test) return null;
  const when = ago(test.at_ms, now) ?? "just now";
  return test.ok ? `Test alert sent ${when}.` : `Test alert didn't go (${when}): ${test.error ?? "unknown error"}`;
}

export const alertsPage = {
  async loadPhones() {
    try {
      const raw = await readTextFile(phonesPath());
      this.phones = raw ? JSON.parse(raw) : { phones: [], removed: [] };
      this.phonesError = null;
    } catch (error) {
      this.phonesError = `Can't read phones-status.json. ${error?.message ?? error}`;
    }
  },

  enterAlerts(cx) {
    run("push.phones_refresh");
    cx.spawn(async (cx) => {
      await this.loadPhones();
      cx.notify();
    });
    this.phonesPoll?.cancel();
    this.phonesPoll = cx.timer.every(2000, (cx) => {
      if (this.section !== "alerts" || !window()?.visible) return;
      cx.spawn(async (cx) => {
        await this.loadPhones();
        cx.notify();
      });
    });
  },

  leaveAlerts() {
    this.phonesPoll?.cancel();
    this.phonesPoll = null;
    this.removingPhone = null;
  },

  phoneCommand(name, args, cx) {
    run(name, args);
    // Herdr rewrites the file off the UI thread; look again shortly rather than wait for the poll.
    cx.spawn(async (cx) => {
      for (const wait of [150, 600]) {
        await cx.sleep(wait);
        await this.loadPhones();
        cx.notify();
      }
    });
  },

  phoneRow(t, phone, test) {
    const status = STATUS[phone.status] ?? STATUS.paused;
    const removing = this.removingPhone === phone.id;
    const id = `st-phone-${phone.id}`;
    const line = test?.id === phone.id ? testLine(test) : null;
    return v_flex().id(id).w_full().px(14).py(10).gap(6)
      .child(h_flex().w_full().gap(10).items_center()
        .child(this.iconBox(t, "smartphone"))
        .child(div().flex_1().min_w(0).truncate().text_size(13).font_medium().text_color(t.foreground).child(phone.name))
        .child(this.pill(t, status.label, status.tone)))
      .child(div().pl(30).text_size(11.5).line_height("16px").text_color(t.muted).child(phoneFacts(phone)))
      .when(Boolean(phone.detail), el => el.child(div().pl(30).text_size(11.5).line_height("16px").text_color(t.muted).child(phone.detail)))
      .when(Boolean(line), el => el.child(div().pl(30).text_size(11.5).line_height("16px")
        .text_color(test?.ok ? t.muted : t.danger).child(line)))
      .child(removing
        ? v_flex().pl(30).pt(2).gap(8)
          .child(div().text_size(12).line_height("17px").text_color(t.foreground).child(REMOVE_WARNING))
          .child(div().text_size(11.5).line_height("16px").text_color(t.muted)
            .child(`${REMOVE_TOKEN_NOTE} It can't add itself back for alerts: Allow again under Removed phones.`))
          .child(h_flex().gap(8)
            .child(this.button(t, id + "-remove-cancel", "Cancel", (_e, cx) => { this.removingPhone = null; cx.notify(); }))
            .child(this.button(t, id + "-remove-confirm", "Stop alerts to this phone",
              (_e, cx) => { this.removingPhone = null; this.phoneCommand("push.phone_remove", { phone: phone.id }, cx); }, "confirm")))
        : h_flex().pl(30).pt(2).gap(10).items_center().flex_wrap()
          .child(h_flex().gap(8).items_center()
            .child(this.toggle(t, id + "-alerts", phone.alerts,
              (_e, cx) => this.phoneCommand("push.phone_alerts", { phone: phone.id, on: !phone.alerts }, cx)))
            .child(div().text_size(12).text_color(t.foreground).child("Send alerts")))
          .child(div().flex_1())
          .child(this.button(t, id + "-test", "Send test",
            phone.alerts ? (_e, cx) => this.phoneCommand("push.phone_test", { phone: phone.id }, cx) : null))
          .child(this.button(t, id + "-remove", "Remove", (_e, cx) => { this.removingPhone = phone.id; cx.notify(); }, "danger")));
  },

  phonesGroups(t) {
    const view = this.phones ?? { phones: [], removed: [] };
    const phones = view.phones ?? [];
    const removed = view.removed ?? [];
    const rows = phones.length
      ? phones.map(phone => this.phoneRow(t, phone, view.test))
      : [this.row(t, "No phones yet", "A phone gets alerts from this Mac once Kelpie connects to it and registers. It shows here then.")];
    // phones.json can't be read (nothing, or only the last good choices, is sent), or a command failed.
    for (const problem of [view.notice, view.command_error?.error, this.phonesError].filter(Boolean).reverse()) {
      rows.unshift(this.row(t, "Phones", this.notice(t, problem)));
    }
    const groups = [this.group(t, "Phones", rows,
      "Phones get alerts from this Mac when nobody has used any Mac for 10 minutes. Send alerts off keeps a phone listed but sends it nothing from this Mac; Remove also keeps it from registering again.",
      phones.length ? String(phones.length) : undefined)];
    if (removed.length) {
      groups.push(this.group(t, "Removed phones", removed.map(phone => this.row(t, phone.name,
        `Gets no alerts from this Mac${phone.at_ms ? `; removed ${ago(phone.at_ms)}` : ""}. It can still connect to this Mac.`,
        this.button(t, `st-phone-allow-${phone.id}`, "Allow again", (_e, cx) => this.phoneCommand("push.phone_allow", { phone: phone.id }, cx)))),
        "Allowed again, a phone gets alerts once it next connects to this Mac."));
    }
    return groups;
  },

  alerts(t) {
    const sounds = this.person.sounds ?? {};
    const on = sounds.enabled !== false;
    const quiet = { enabled: false, from: "22:00", to: "09:00", ...(sounds.quiet ?? {}) };
    const file = (f) => (f ? div().font_family(MONO).child(f.split(/[\\/]/).pop()) : "Herdr's sound");
    const macos = window()?.platform === "macos";
    return v_flex().w_full().gap(26)
      .child(this.group(t, "Sounds", [
        this.row(
          t,
          "Play sounds",
          "When an agent needs you, and when one finishes while you're not looking. The notification shows either way.",
          this.toggle(t, "st-sounds", on, (_e, cx) => this.change((p) => (p.sounds = { ...(p.sounds ?? {}), enabled: !on }), cx, "sounds")),
          "sounds",
        ),
        // Windows has no quiet hours yet (sound.rs): no switch that does nothing.
        ...(window()?.platform !== "windows"
          ? [
              this.row(
                t,
                "Quiet hours",
                `No sounds from ${quiet.from} to ${quiet.to}; notifications still show.`,
                this.toggle(t, "st-quiet", quiet.enabled, (_e, cx) => this.change((p) => (p.sounds = { ...(p.sounds ?? {}), quiet: { ...quiet, enabled: !quiet.enabled } }), cx, "quiet")),
                "quiet",
              ),
            ]
          : []),
        // `always`: the sample plays even in quiet hours or on a Mac that isn't the one ringing.
        this.row(t, "An agent needs you", file(sounds.blocked), this.button(t, "st-play-blocked", "Play", () => playSound("blocked", { always: true }))),
        this.row(t, "An agent finished", file(sounds.done), this.button(t, "st-play-done", "Play", () => playSound("done", { always: true }))),
      ], "Want your own sounds? Ask your agent to set sounds.done and sounds.blocked in settings.json to an MP3. Other quiet hours: sounds.quiet.from and .to."))
      .child(this.group(t, "Notifications", [
        this.row(
          t,
          "Show notifications",
          "In-app shows app and agent alerts in Herdr's corner; one that needs you also goes to the system's notifications while Herdr is behind other apps. System sends every alert there instead. Either way only the computer you used last posts there, even while you're away; others show it in the corner.",
          this.segmented(t, "st-notifications", [
            ["in_app", "In-app"], ["system", "System"],
          ], this.person.notifications ?? "in_app", (value, cx) => this.change((p) => {
            if (value === "in_app") delete p.notifications;
            else p.notifications = value;
          }, cx, "notifications")),
          "notifications",
        ),
        this.row(
          t,
          "Send a test notification",
          macos
            ? "macOS may ask for permission the first time."
            : "See how a notification shows outside Herdr.",
          this.button(t, "st-test-notification", "Send", () => run("app.test_notification")),
        ),
      ]))
      .children(this.phonesGroups(t));
  },
};
