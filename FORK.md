# This fork of Herdr

This is [Kyle Fiducia](https://github.com/kfiducia)'s fork of [herdrdev/herdr-app](https://github.com/herdrdev/herdr-app),
the Herdr desktop app, kept for my own Macs. It isn't a product or supported for anyone else, and
the changes worth sharing are meant to go upstream (see [Upstreaming](#upstreaming)).

Its main point is the pairing with [Kelpie](https://github.com/kfiducia/kelpie), my
iPhone and iPad app: the Macs and the phone work as one system, so an agent that needs me reaches
me wherever I am, and I can answer it from whichever screen is at hand.

It follows upstream closely: each upstream release is merged in, and its
own releases are named after it (`0.1.21-reuse.7` is upstream 0.1.21 plus this fork, build 7;
the `reuse` comes from the fork's first fix, layout blocks reusing a pane's view). It's currently
based on upstream 0.1.21; what upstream has changed since arrives with the next merge.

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
   is its partner, Kelpie.
3. **Remote terminals that feel local, and a fleet layout.** Typing into a slow remote terminal
   shows keys before the echo returns, a space can mix panes from several machines, one app can
   show several windows, and mods can draw a tab's layout. These came from using Herdr to run a
   fleet of agents across Macs.

Where a change would help everyone it's meant to go upstream; most of what's here is specific to
the phone pairing and to running many Macs.

## How it fits together

![Each Mac running this fork seals an alert's text to the phone's key and sends it through Apple's push service, via the herdr-push relay or directly; the phone decrypts it and answers over post-quantum SSH](docs/fork/how-it-fits.svg)

- **Kelpie** (iPhone and iPad; [kfiducia/kelpie](https://github.com/kfiducia/kelpie)) registers itself in each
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
  (phones register with each core separately). The Mac sends a phone's relay token only to
  `kelpie-push.kfiducia.workers.dev` or `herdr-push.kfiducia.workers.dev` (the relay on this
  fork's Cloudflare account), or to a host listed in `push.json`'s `relay_hosts`. Running your
  own relay on another account? List its host there; a worker of the same name on another
  workers.dev subdomain isn't trusted otherwise. A relay-only Mac needs no APNs keys for this:
  `{"relay_hosts": ["kelpie-push.<you>.workers.dev"]}` is a complete `push.json`. **A relay on
  any other host is never used until its host is in `relay_hosts`, and nothing on screen says
  why:** the phone is logged once as a warning (`push: ignoring a phone's relay entry`, naming
  the host) and gets APNs, or no push without keys, and Settings > Alerts > Phones shows it as
  reached directly or as having no way to send. A `push.json` with only some APNs fields (`team`, `topic` and at least one key
  are all needed) is warned about too, naming what's missing. **Upgrading:** phones registered with a relay on another
  account stop getting pushes from this version on until that host is added to `relay_hosts`
  (Kelpie registers with `kelpie-push.kfiducia.workers.dev`, so its phones are unaffected).
  The `kfiducia` workers.dev subdomain must never be renamed or released before a herdr-app
  release drops it from `RELAY_HOSTS` (`src/push.rs`): whoever claimed the name next would get
  every phone's send token.
- **Presence** decides who gets told: each Mac records when it was last used and what it shows,
  and each phone what it has open ([docs/presence.md](docs/presence.md)). A phone reading a
  terminal gets no push about it; a Mac nobody's at doesn't ring.

## What's different from upstream

**Phone and notifications**
- Encrypted push to Kelpie when nobody is at any Mac, with the agent's question, OK / Deny /
  Open, and its final answer. Muted agents stay quiet; snoozed ones hold back their done and error
  pushes but still push when they need you.
- A Live Activity on the phone with how many agents need you, are working, or are done, across
  every Mac. Through the relay each Mac sends only its own agents' counts (on change, at most every
  2 minutes unless more need you or none do any more, and every 3 minutes while it has any), and the relay adds every Mac's up and sends the phone the total, so
  Macs that don't link to each other still add up instead of taking turns on the lock screen. A
  Mac that stops reporting drops out of the total after 10 minutes. Machines that don't report
  their own for a phone (a Linux box with only a core, or a Mac whose app is off, doesn't push,
  or has that phone switched off) are counted for it by the first-named Mac linked to them that
  reports for that phone. Those go apart from its own, each under a hash of that machine's core
  id, so one linked to two groups of Macs that don't link to each other counts once, and its own
  report supersedes theirs (older builds and relays can't tell, and may count it twice). Phones without the relay get the counts straight from APNs, from one Mac elected per
  phone among those linked (it can't see Macs it isn't linked to); so does a phone whose relay
  won't sum (a relay from before this, or a Mac still on the phone's original send token), for
  10 minutes at a time. While other Macs sum a phone, a relay that knows it refuses such a Mac's
  unsummed totals (`summed_elsewhere`), and that Mac leaves the phone to them for 10 minutes at a
  time (logged once). Removing a phone or switching it off takes back this Mac's last counts.
  Deploy the relay first ([kelpie
  `relay/CONTRACT.md`](https://github.com/kfiducia/kelpie), "Summed Live Activity"); against an
  older relay this build falls back to the election and tries summing again every 10 minutes (one
  refused report per phone each time). Mixed with older builds of this app, which still elect one Mac
  and send its totals unsummed: the phone alternates between those totals and the relay's sum
  until every Mac runs this build (an older Mac no longer steps aside for a new one, which
  doesn't take part in its election).
- macOS system notifications for agents needing you, with `herdr://` links back to the terminal.
  (Upstream added its own system notifications after 0.1.21; the next merge reconciles the two.)
- Menu bar status (Herdr's ram icon, then each nonzero count in the Live Activity's colours) and
  a Dock count of agents that need you.
- Sounds only on the Mac used last, optional quiet hours (off by default; 22:00 to 09:00 once turned
  on), and per-terminal mute
  (`terminal.mute`, the `herdr.mute` label).
- **Pair a Phone…** (Herdr menu, `app.pair_phone`, macOS): a window that runs `kelpie-pair`,
  Kelpie's pairing helper, and draws its QR code. Kelpie scans it, the person types the code
  the phone then shows, and the helper adds the phone's keys to `~/.ssh/authorized_keys`
  (Revoke on "Device paired" takes them off again). The window only shows what the helper
  says and passes the person's answers back (`src/pair.rs`; the contract is Kelpie's
  `Sources/kelpie-pair/JSON.md`): every check stays in the helper. Herdr.app carries it as
  `Contents/MacOS/kelpie-pair`, built by `scripts/kelpie-pair` from the public
  [kfiducia/kelpie](https://github.com/kfiducia/kelpie) at the commit in
  `distribution/kelpie-pair-commit` (it must be on that repo's main) and signed with the app.
  While that file says `unpublished`, releases are built without the helper (with a loud
  warning) and the window says "kelpie-pair is not bundled in this build"; once a commit is
  pinned, the helper is required. Local installs and debug builds can use
  `KELPIE_PAIR_BIN=<path>` instead; packages never do.
- A Phones list in Settings > Alerts: each phone this Mac alerts, how it's reached, and whether it's
  getting alerts, with a per-phone Send alerts switch, Send test, and Remove (stops alerts only; the
  phone can't re-add itself until allowed again). Each Mac tells each phone how its alerts are doing
  (`herdr-app-push-status`, `src/push/phones.rs`), and Kelpie shows only the problems.

**Working across machines**
- Local echo: keys typed into a slow remote terminal show at once.
- Remote panes go easy on the link: one that's off screen stops pulling output (its Mac holds it
  back) and catches up with short history when shown, at most four attach at once in the
  background, and a failing attach backs off, from half a second up to 30 seconds.
- Mixed spaces: a pane can run on another machine than its space
  ([docs/mixed-spaces-design.md](docs/mixed-spaces-design.md)).
- Several windows in one app, each with its own space; Cmd-Shift-N opens one
  ([docs/multi-window-design.md](docs/multi-window-design.md)).
- Moving a tab to another space, and undoing a close for 10 seconds.
- Layout blocks reuse a pane's view instead of attaching to it a second time.

**For mod authors** (`api/herdr.d.ts`, and the commands in `src/commands.rs`)
- `pane.split {machine}` opens a pane on another machine; `tab.move {space, index?}` moves a tab
  into another space with its splits and terminals.
- `panes()` gives each pane's place in its tab (`rect`, as fractions) and, for a pane shown in
  another window, which window (`window`).
- `terminal.mute` and the `herdr.mute` label mute one terminal's alerts.
- `notification.show` posts a notification like Herdr's own; `playSound` is silent in quiet hours
  unless `always` is set.
- The Dock badge shows how many agents need you until a mod sets it.

**Releases**
- Builds are signed with my Developer ID and notarized by Apple, and update themselves from this
  repository's [releases](https://github.com/kfiducia/herdr-app/releases) (`scripts/fork-release`).

## Setting up a Mac

Download [Herdr-macos-aarch64.dmg](https://github.com/kfiducia/herdr-app/releases/latest/download/Herdr-macos-aarch64.dmg)
and drag Herdr to Applications. It updates itself from this fork's releases.

Things to remember:
- **Apple Silicon Macs only.** There are no fork builds for Intel Macs, Linux or Windows (upstream
  has started building for Intel Macs; `scripts/fork-release` hasn't).
- **It replaces the official app.** It uses the same app ID (`dev.herdr.app`) and settings folder,
  so install one or the other.
- **herdr-core updates separately.** The setup screen can install herdr-core, and update one
  that's too old (`hc update`), but this build's updater only updates the app. Don't move the core
  past what the fork supports: if the core is newer, the setup screen suggests upstream's
  installer, which would replace this build with the official app. Wait for a fork release instead.
- The install commands in the README below are upstream's and install the official app.

## Upstreaming

Each change that lands upstream is one less to carry through every merge. Likely candidates,
smallest first:
- Lighter remote panes (off-screen panes stop pulling output; attaches queued and capped).
- Local echo for slow remote terminals.
- `terminal.mute`, `notification.show`, and undoing a close.
- Bigger, worth asking upstream about first: mixed spaces, several windows, moving tabs between
  spaces.

Push to Kelpie and presence are built around the phone app and relay here, so they stay in
the fork.

## Credits

All of Herdr is by its upstream authors ([Can](https://github.com/ogulcancelik) and contributors);
this fork only adds to it. Questions and issues about Herdr itself belong upstream.
