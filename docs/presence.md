# Presence documents

Two herdr-core documents tell Herdr clients who is looking at what, so a
person reading an agent on one device isn't pinged about it on another.
Both are per core (like `herdr-mobile-devices`), and every writer uses
read-change-write: `doc.get`, then `doc.set` with its `version`, again on
a conflict. Every writer keeps the fields it doesn't own.

## `herdr-mobile-presence`: a phone has a terminal open

Written by the phone app on the core that owns the terminal:

```json
{"devices": {"<deviceID>": {"terminal": "t7", "name": "Kyle's iPhone", "until_ms": 1797000060000}}}
```

- `terminal` is the address on that core, with no machine prefix. Device
  ids are the ones in `herdr-mobile-devices`.
- The phone refreshes its entry every 20 s, 60 s ahead, and removes it when
  it leaves the screen. One terminal per device.
- While any entry has a terminal with `until_ms` in the future, the desktop
  app plays no sound and shows no toast or system notification for it. It
  reads the document from the terminal's own core: `studio/t7` is entry
  `t7` in studio's document.
- Phone pushes about that terminal skip that device only; other phones
  still get them.
- A phone's clock can be wrong, so the desktop counts an entry at most
  90 s past its own clock, and not at all once its `until_ms` has stayed
  the same for 90 s. Before holding an alert back, it reads the document
  once more (up to a second); if that fails or the entry is gone, the
  alert goes out.

## `herdr-app-presence`: what a Mac shows

Each desktop app writes it on its own core. Run one app per core: the
document is keyed by core, and `machine` is that core's name, so two apps
on one core would overwrite each other.

```json
{"last_input_ms": 1797000000000, "machine": "studio", "focused": "t7", "visible": ["t3", "t7"], "active": true, "updated_ms": 1797000000000}
```

- `last_input_ms`: when this Mac's keyboard or mouse was last used (macOS),
  epoch ms from the same clock as `updated_ms` and written with it, so
  `updated_ms - last_input_ms` is how long the Mac had been idle then.
  Pushes wait while anyone used any Mac in the last 10 minutes.
- `focused`: the terminal with the keyboard, in whichever Herdr window has
  it (the main window's when none does), or `null`, also when it isn't on
  screen (Fleet or a mod layout in front). `visible`: every
  terminal on screen across all windows. Addresses are as this core names
  them, so another machine's keep `machine/tN`.
- `active`: a Herdr window has the keyboard and the Mac was used in the
  last 2 minutes. It turns false (and is written within the 2 s gap) when
  the Mac goes idle, the window loses the keyboard or the app stops
  reporting, and on quit (best effort).
- Written on change at most every 2 s, and every 60 s regardless
  (`updated_ms`). Phones skip their in-app banner for a terminal that is
  `focused` on a Mac with `active` true and `updated_ms` in the last
  3 minutes.
