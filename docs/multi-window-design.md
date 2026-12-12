# Several windows in one Herdr (design)

Issues: herdrdev/herdr-app#948 (several windows, one process), #475 (a window
per core session), #713 (profile windows with a label). Prior art: PR #1511
(tear a tab off into a macOS window) and dev-null-undefined's `windows` branch
(a full `AppWindow` per window).

## In plain words

Today Herdr is one window. People who want one window per monitor run a second
copy of the app with its own home folder, which gives them two Dock icons, two
sets of settings and two sidebars that don't know about each other.

This change lets one Herdr open more windows. Each extra window shows **one
space** (its tabs and live terminals) and has its own selected tab, so you can
keep repo A's agents on the left monitor and repo B's on the right. All windows
use the same core session, so terminals keep running and nothing is restarted
when a space moves between windows. One Dock icon, one settings file.

- **Cmd-Shift-N** (macOS) opens a new window with a new space, its shell started in
  the folder you're in. `herdr-app do window.new` does the same;
  `window.new --space <id>` opens an existing space in its own window.
- A space is shown in one window at a time. Selecting a space that another
  window shows (sidebar click, notification, `space.select`) brings that
  window to the front instead.
- Keys work in every window and act on what that window shows: Cmd-T makes a
  tab in that window's space, Cmd-D splits its pane, Cmd-W closes its tab.
- Closing an extra window only closes the window. Its space goes back to the
  main window's list; its terminals keep running.
- The extra windows and the space each shows come back after a restart.

What the extra windows **don't** have in this first version: the sidebar, the
tab bar and the other parts drawn by mods. An extra window draws a plain
title row with the space's name and its tabs (click to switch). Dialogs
(rename, confirm close, the palette) open in the main window, which comes to
the front for them.

## Why this shape (and not a full copy of the main window per window)

Everything the app knows lives in one `AppWindow` (src/window.rs): the core
connection, the space/tab model, the layout document it writes to the core,
the terminal views, and the mod runtime. Mods read **one** process-wide
snapshot (`mods.rs` `SNAPSHOT`: `spaces()`, `focused()`, `window()`...). A
second full `AppWindow` would need a second model writing the same core
document, a per-window mod snapshot, and routing for every command and alert:
that is the 3000-line, 24-commit branch upstream (with gpui changes), and it
would collide with every other branch touching window.rs.

Instead the main `AppWindow` stays the single owner and extra windows are
light views onto it, the approach PR #1511 uses for one tab:

| State | Per process (main `AppWindow`) | Per extra window |
|---|---|---|
| Core connection, reconnects, events | yes | — |
| Model (spaces, tabs, panes, selected tab per space) | yes | — |
| Which space is shown | `model.active` | `Extra.space` |
| Terminal views (`terms`) | owns them all (every tab stays attached) | draws its space's tab with them |
| Mod runtime, snapshot, layout chrome | yes | none (plain title row) |
| settings.json, keys.json, view.json, window.json | yes | — |
| Window place | window.json | windows.json |
| `herdr-app do` control socket | receives everything | addressed by `window` arg |

Terminal views are not duplicated: all of a space's terminals are already
attached while the app runs (`sync`, "every tab's terminals stay attached"),
so an extra window just draws the views of its space's selected tab. A space
is shown in one window at a time, so no view is ever drawn twice.

One GPUI detail this depends on: `WeakEntity::update_in` runs in the
window that *last drew* the entity. Once an extra window draws the main
window's views, the main window's background tasks (polling, control
requests, core events) would run against the extra window, and stop for good
when it closes. Those tasks go through `AppWindow::in_main`, which always
uses the main window's handle.

## How commands pick a window

- **Keys and menu items** in an extra window are forwarded to the main
  `AppWindow` and run *as that window*: for the length of the command the
  model's shown space is the extra window's, so every existing command
  (tab.new, tab.next, pane.split, pane.close, terminal.copy...) works
  unchanged. The command runs with the extra window's `Window`, so focus and
  terminal-size decisions land in the right window. Afterwards the main
  window's own space is put back. If the command switched space (space.next,
  space.new...), the extra window now shows that one; a space the main window
  showed swaps with it; one another window shows is brought forward instead.
- **Mods, `herdr-app do`, notifications and links** run in the main window, as
  today. A command that would show a space held by an extra window (selecting
  it, focusing one of its panes or agents) brings that window forward.
- `window.new {space?, name?, folder?}`, `window.close {window?}` (default:
  the window the key was pressed in; from a script with no window, the main
  window as before), and `herdr-app status` lists `windows`.
- Mods see which window shows a space: `spaces()[i].window` (absent: the main
  window).

## Persistence

`windows.json` in the app home: `[{ "id": "w2", "space": "<id>", "bounds":
[x, y, w, h], "display": "<uuid>" }]`, written when an extra window opens,
closes, switches space or settles after a move. On start, each entry opens
once its space's machine document has loaded: if the space is gone, the entry
is dropped. Quitting does not count as closing (windows reopen next start).

## Scope of this PR

- Extra windows per space, same core session; Cmd-Shift-N / `window.new`,
  `window.close`, restore on restart; keys, clicks, divider drags in them.
- macOS default keys: Cmd-N stays `space.new` (Kyle's call), and
  Cmd-Shift-N opens a window (the old defaults stay in `src/keys/shipped/`
  so untouched keys files upgrade). Linux/Windows keep their keys; `window.new` is in the
  palette.

## Deferred

- **Mod chrome per window** (sidebar, tab bar, agents list in extra windows).
  Needs per-window mod snapshots: the bigger rewrite above.
- **Windows on another core session / home** (#475, #713). Each core session
  has its own `AppWindow`, mods and documents; it needs the per-window
  snapshot too, plus several `Core` connections. Not attempted.
- Tearing off a single tab, drag between windows (PR #1511 covers tabs).
- Dialogs, popups and toasts inside extra windows (they open in the main one).
- Pane grip drags and floats in extra windows. A layout terminal block or
  agent block showing a pane that an extra window shows stays empty in the
  main window.
- While an extra window's command runs, mods briefly see its space as the
  shown one (the snapshot is republished when it ends).
- Per-window title from mods (`setWindowTitle` names the main window).
