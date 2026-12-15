# This fork of Herdr

This is [Kyle Fiducia](https://github.com/kfiducia)'s fork of [herdrdev/herdr-app](https://github.com/herdrdev/herdr-app),
the Herdr desktop app. It follows upstream closely: each upstream release is merged in, and its
own releases are named after it (`0.1.21-reuse.7` is upstream 0.1.21 plus this fork, build 7;
the `reuse` comes from the fork's first fix, layout blocks reusing a pane's view).

## Why it exists

I run coding agents on several Macs at once, often while I'm away from all of them. Herdr is the
best way I've found to watch them, but three things were missing for that way of working:

1. **Agents waiting on me while I'm away from every Mac.** Herdr's official mobile app is closed
   source and has no push notifications, so an agent that needs an answer just waits until I sit
   down again. This fork pushes "needs you" alerts to my phone, their text end-to-end encrypted, but only when
   nobody has used any Mac for 10 minutes; otherwise the Mac I'm at notifies me as usual.
2. **The Mac and the phone acting as one system.** Answering on the phone, opening the terminal
   there, a Live Activity with the counts, and every Mac knowing which one I'm at (so only that one
   rings) all need the desktop app to share what it knows. That lives in this fork; the phone app
   is its partner, Herdr mobile.
3. **Remote terminals that feel local, and a fleet layout.** Typing into a slow remote terminal
   shows keys before the echo returns, a space can mix panes from several machines, one app can
   show several windows, and mods can draw a tab's layout. These came from using Herdr to run a
   fleet of agents across Macs.

Where a change would help everyone it's meant to go upstream; most of what's here is specific to
the phone pairing and to running many Macs.

## How it fits together

![Each Mac running this fork seals an alert's text to the phone's key and sends it through Apple's push service, via the herdr-push relay or directly; the phone decrypts it and answers over post-quantum SSH](docs/fork/how-it-fits.svg)

- **Herdr mobile** (iPhone and iPad; TestFlight, source not yet public) registers itself in each
  Mac's herdr-core: its push address, and an ML-KEM-1024 public key. An alert's text is sealed to
  that key on the Mac, so Apple and the relay can't read it. They do see what's needed to deliver
  it: the alert's kind (a question or a permission request), which Mac and terminal it's about,
  and the Live Activity's counts. The phone answers agents and
  opens terminals over SSH with a post-quantum (ML-KEM hybrid) key exchange and a login key kept in
  the Secure Enclave.
- **Pushing needs no Apple keys on the Mac.** A phone registered with the `herdr-push` relay gets
  its pushes through the relay, from every Mac. A Mac's own APNs key (`push.json`, see
  `src/push.rs`) is used for phones without a usable relay entry. So a new Mac (say, a work
  machine) needs nothing but this app, once the phone has registered with that Mac's herdr-core
  (phones register with each core separately).
- **Presence** decides who gets told: each Mac records when it was last used and what it shows,
  and each phone what it has open ([docs/presence.md](docs/presence.md)). A phone reading a
  terminal gets no push about it; a Mac nobody's at doesn't ring.

## What's different from upstream

**Phone and notifications**
- Encrypted push to Herdr mobile when nobody is at any Mac, with the agent's question, OK / Deny /
  Open, and its final answer. Muted agents stay quiet; snoozed ones hold back their done and error
  pushes but still push when they need you.
- A Live Activity on the phone with how many agents need you, are working, or are done.
- macOS system notifications for agents needing you, with `herdr://` links back to the terminal.
- Menu bar status (Herdr's ram icon, then each nonzero count in the Live Activity's colours) and
  a Dock count of agents that need you.
- Sounds only on the Mac used last, optional quiet hours (off by default; 22:00 to 09:00 once turned
  on), and per-terminal mute
  (`terminal.mute`, the `herdr.mute` label).
- `notification.show`, so scripts and agents can post notifications like Herdr's own.

**Working across machines**
- Local echo: keys typed into a slow remote terminal show at once.
- Mixed spaces: a pane can run on another machine than its space
  ([docs/mixed-spaces-design.md](docs/mixed-spaces-design.md)).
- Several windows in one app, each with its own space
  ([docs/multi-window-design.md](docs/multi-window-design.md)).
- Moving a tab to another space, and undoing a close for 10 seconds.
- Layout blocks reuse a pane's view, and `panes()` gives mods each pane's rectangle.

**Releases**
- Builds are signed with my Developer ID and notarized by Apple, and update themselves from this
  repository's [releases](https://github.com/kfiducia/herdr-app/releases) (`scripts/fork-release`).

## Install

Download [Herdr-macos-aarch64.dmg](https://github.com/kfiducia/herdr-app/releases/latest/download/Herdr-macos-aarch64.dmg)
and drag Herdr to Applications. It updates itself from this fork's releases.

Things to know:
- **Apple Silicon Macs only.** There are no fork builds for Intel Macs, Linux or Windows.
- **It replaces the official app.** It uses the same app ID (`dev.herdr.app`) and settings folder,
  so install one or the other.
- **herdr-core updates separately.** The setup screen can install herdr-core, and update one
  that's too old (`hc update`), but this build's updater only updates the app. Don't move the core
  past what the fork supports: if the core is newer, the setup screen suggests upstream's
  installer, which would replace this build with the official app. Wait for a fork release instead.
- The install commands in the README below are upstream's and install the official app.

## Credits

All of Herdr is by its upstream authors ([Can](https://github.com/ogulcancelik) and contributors);
this fork only adds to it. Questions and issues about Herdr itself belong upstream.
