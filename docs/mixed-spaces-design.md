# Mixed spaces: panes from different machines in one tab

Upstream issue #1790. Status: first version (fork, `mixed-spaces`).

## In plain words

Today every space belongs to one machine. Its tabs, its splits and every
terminal in it live on that machine, and its layout is saved in that
machine's core (the `herdr-app` document). A tab can't show a shell on this
Mac next to a shell on another one.

With mixed spaces a space still has one **home** machine. The home machine
keeps the layout, as before: the space shows up in the same place in the
sidebar, and nothing about who saves what changes. What's new is that a
single **pane** can run its terminal on another machine. Right-click a pane
and pick "Split right on fourteen", or run
`herdr-app do pane.split --direction right --machine fourteen`, and the new
pane is a shell on fourteen sitting inside this Mac's tab.

So what:

- Splitting a pane that's already on another machine makes another pane on
  that machine (a split follows the pane it splits, as today).
- New tabs and new spaces are unchanged: they start on the space's home.
- Closing the pane, tab or space ends the terminal, wherever it runs, and
  undo-close brings it back, as for any pane.
- Every computer that shows the home machine's spaces sees the same mixed
  tab, as long as it can also reach the other machine. One that can't shows a
  note in that pane instead of the terminal ("on a machine this computer
  doesn't know"), and keeps the pane in the layout untouched.
- The other machine's own window doesn't grow a stray space for the
  borrowed terminal: Herdr doesn't label it into any space over there.

## How it works

### Where the layout lives

Unchanged: the home machine's `herdr-app` document holds the space, its tabs
and the tree of panes. No new document, no merging across machines, no core
change. The document's shape is unchanged too (`spaces[].id/name/folder/tabs`,
tab `root` trees); only the value of one string widens, see "Layout doc
changes" below.

### Naming a terminal on a third machine

Inside a machine's document, terminals are written relative to that machine:
`t5` means "terminal t5 on the document's own machine". A pane on another
machine needs a name that every reader agrees on, and machine *names* don't
work for that: they are per-computer aliases (`hc machine add <host> --name
<anything>`), so this Mac's "fourteen" might be another computer's "laptop".
The stable name is the machine's **core id** (`hello.core.id`, and `id` in
`hc machine ls`). So a borrowed terminal is written as `<core id>/<terminal>`:

```json
{ "id": "p…", "type": "block", "content": { "terminal": "de68a8822b0b6e4b5cf78d1bbf9d3ed5/t5" } }
```

Each reader translates it to its own address on load: its own core id
becomes a bare `t5`; a known machine's id becomes `fourteen/t5` (by id first,
then by name, then by a unique host, the same order `EventLines::live_for`
uses for parent addresses). A machine it can't place stays as a
**placeholder** address `@<core id>/t5`: never attached, never checked for
closing, never relabeled, and written back exactly as it was read. When the
machine list arrives later (it comes after the first layout read at
startup), placeholders that now resolve become real addresses.

Writing is the reverse: a terminal on the document's own machine is written
bare as today; any other one is written as `<core id>/<terminal>`. A machine
that leaves the list (removed, renamed) keeps its id for the rest of the run,
so its panes aren't rewritten. Only an id never seen this run falls back to
the machine's name (readers accept names, resolving ids first); a split onto a
machine whose id isn't known yet is refused instead.

This translation lives in `mirror.rs` (`Peers`, plus the terminal-address
half of `map_node`); node ids (panes, splits, tabs) keep their current
`qualify`/`local` mapping with the space's machine, since they belong to the
document, not to a terminal. `Model` carries the `Peers` facts (this core's
id and name, `machine.list`'s name/id/host), so `Document::capture` and
`replace` keep their signatures.

### Starting the terminal

`pane.split` takes an optional `machine`: a name from `hc machine ls`, or
`""` for this computer. Without it a split keeps today's rule (the split
pane's machine, else the space's). The new pane's id is made on the space's
home machine (it is part of that document); the terminal is started with
`terminal.run {on: machine}` as for remote spaces. Its folder is that
machine's home unless `folder` is given, since the split pane's folder means
nothing over there. Both the home machine's layout and the target machine
must be available, or the split fails with the usual message.

### Labels: what the other machine sees

A terminal Herdr starts for a space carries `herdr.space`/`herdr.tab`, and
every Herdr window adopts labeled terminals it can't find in a layout. If the
borrowed terminal carried the home space's id, the other machine's own window
(and every older build) would adopt it into a brand-new space there. So a
borrowed terminal gets **empty** `herdr.space`/`herdr.tab` (as a parked
terminal does: not adopted anywhere) and an informational
`herdr.home=<home core id>/<space>/<tab>` so `hc ls` says where it is. Core
keep is on, as for every pane.

Consequence: if the home layout loses the pane some other way (not a close),
the terminal keeps running unplaced, like a parked one. Re-adopting from
`herdr.home` is deferred.

### Closing, undo, attention

Closing a pane whose machine this computer doesn't know is refused (its
terminal couldn't be ended from here and would run on, placed nowhere);
closing its tab or space still works and leaves that terminal running.
Closes never try to kill an unplaced address. Undo-close puts back panes it
can't check (an unplaced one, or one on a known machine that's offline now)
rather than dropping them from the home layout; only a terminal that has
really ended, or one on a machine gone from the list, stays closed.
Otherwise unchanged code paths: closing ends terminals by address (any machine);
undo-close keeps them alive and puts the pane back; alerts ring for any
terminal that has a pane; a borrowed terminal that exits closes its pane via
the normal check. A split onto another machine first needs the home layout
to be available, like any structural command.

### Known limitations: park and Keep

Not fixed in this version:

- `terminal.park` on a borrowed terminal checks the layout of the terminal's
  machine, not the space's home: with the home layout unavailable it can still
  remove the pane, and the change is lost or reverted when the home layout
  comes back.
- "Keep" (`terminal.keep`, peek's Keep button) checks that the terminal and the
  space are on the same machine, so on a screen that can't see the borrowed
  terminal's pane (the home layout isn't loaded, or it's that machine's own
  window without the home machine added) Keep can place a borrowed terminal on
  machine B into one of B's spaces. Two layouts then own one terminal: closing
  either pane ends it for both.

## Layout doc changes

For the phone client and other readers of the `herdr-app` document:

- **Unchanged:** `spaces[].id`, `.name`, `.folder`, `.tabs`, tab `id`,
  `name`, `root`, node shape. No fields renamed or removed.
- **Old:** a terminal block's `content.terminal` was always a terminal on the
  document's own machine (`"t5"`).
- **New:** it may also be `"<core id>/<terminal>"` (or, rarely,
  `"<machine name>/<terminal>"` written before the writer knew the id): a
  terminal on another machine. A reader resolves the prefix against
  `hello.core.id` (its own) and `machine.list` (`id`, then `name`, then a
  unique `host`); one it can't resolve should show a placeholder and must not
  treat the pane as closed or rewrite it.
- An older reader takes the prefixed address as an ordinary machine-qualified
  address. Cores accept a core id as a machine prefix (checked on the live
  cores), so it can't show a wrong terminal: an older app usually shows a blank
  pane there (it doesn't know the terminal as listed under that prefix) and
  drops the pane only when that terminal has really ended, as for any pane.
  It doesn't drop it for everyone while the terminal runs. Updating every
  computer before using mixed tabs is still the safe path.

## Deferred

- Re-adopting a borrowed terminal from `herdr.home` when the pane is lost.
- `terminal.keep` / peek "Keep" into a space on another machine, and the park
  and Keep limitations above.
- Moving an existing pane between machines (it can't move: a terminal stays
  where it runs); dragging panes between spaces of different homes.
- A machine badge in the pane header (the address already shows
  `machine/tN`).
