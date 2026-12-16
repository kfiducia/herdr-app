import { div } from "gpui-kit";
import { v_flex } from "gpui-base";
import { MONO } from "../ui.js";
import { playSound, run, window } from "herdr";

export const alertsPage = {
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
      ]));
  },
};
