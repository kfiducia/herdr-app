# Security and privacy

## Mods have your access

A mod is trusted JavaScript running inside Herdr. It can run programs with your environment, fetch URLs and read files.
The built-in file API limits writes to the app home, but a mod can run a program to write elsewhere. That is not a security boundary.
Mods can also run programs on connected machines.
Git commands that only read a repository (`status`, `diff`, `log` and others listed in the app home's `AGENTS.md`) run without network access and use filter, diff and signature programs from your own Git settings, not the repository's. Files with a filter set only in the repository, such as git-crypt's, can show as modified; set the filter with `git config --global` to use it in Herdr. Commands that change a checkout (committing, adding a worktree) run as in a terminal, with the repository's hooks and filters.

There is no permission prompt for each program or network request. Read a mod before installing it, and treat it like a shell script you would run yourself.
Layouts can load mods. Check those references too.

Spaces on a connected machine keep their tabs in that machine's layout, mod panes included. A mod pane you opened on this computer loads here. Any other waits: it shows its name and props with an “Open here” button. The layout doesn't say who opened a pane, so panes from before Herdr kept track wait once too, as do panes whose props changed. Herdr keeps your answers in `opened-mods.json` in the app home; take an entry out and its pane waits again. If the file has a mistake, Herdr says so and leaves it alone. Until it's fixed, the answers Herdr read since it started stay in force, including any you are taking out, and new ones are saved afterwards. The shipped Files and Changes panels load at once. Herdr's own dialogs, menus and bars never open from a layout on another machine; their panes offer “Close pane”, which takes the pane out of that machine's layout and so closes it on your other computers too.

## Project mods

A local Git repository can offer views from `.herdr/mods/<name>/` in the main checkout, including when you work in a linked worktree. Review all of them before accepting. These mods have the same privileges as personal mods. Switching projects hides their palette entries and floating views. Hidden views keep their state and can still run code. Remote and WSL terminals don't offer project mods.

Herdr reads up to 1,024 entries, 16 levels and 16 MiB, rejects links, and hashes the captured files with SHA-256. Approval installs that snapshot under `mods/.projects/` in the app home. Only installed views run. Project link handlers are disabled. Herdr records the checkout path, approval, installed names and hashes, and last declined version in `project-mods.json`. “Not now” leaves the installed version working, except for mods that wait for a new approval (below). Changes, including removals, require approval. Edited copies stay on disk when replaced.

Approving also fetches the Git dependencies that a mod's `gpui-shell.json` names, and records the commit of each. The mod loads those commits from then on, even if a branch or tag moves; approving changed project files records them anew. If a dependency can't be fetched, nothing is approved. A mod with such dependencies that was approved before commits were recorded stays off until you approve it once more; after “Not now”, Herdr asks again when you next come back to the project or start the app. The file must be named `gpui-shell.json`, in lower case.

Installed copies name the commit in a `commit` field next to `branch` or `tag`. Herdr versions without this field refuse a `gpui-shell.json` that has it: after going back to one, close Herdr, take the project out of `project-mods.json` in the app home, and approve its mods again when Herdr asks. Add `commit` to a shared project only when everyone has updated.

## What stays on disk

The default app home is `~/.config/herdr-app`, including on macOS and Windows (under your user home).
`XDG_CONFIG_HOME` changes the config root. `HERDR_APP_HOME` selects an app home directly and takes precedence.

This folder holds your settings, keys, layouts, mods, generated agent guide and API types.
It also holds mod data, shared state, window positions, this screen's focus and zoom, update notes and cached media, and telemetry while enabled.
Mods may store sensitive data here. Herdr does not encrypt this folder.
The [installed guide's file map](../defaults/AGENTS.md#the-files) explains the files.

Spaces, tabs and splits are stored in each machine's core document, not in the app home.
Terminals and their output belong to [herdr-core](https://github.com/herdrdev/herdr-core).
Removing the app home does not stop the core or erase its data.

The app exposes a local control socket in its home so agents can inspect and drive the window.
Treat access to that home as access to the window and its commands.
Remote connections use SSH through the core.

## Updates and signing

Installed releases check the Herdr release service, download an update, and check its SHA-256 checksum against the release manifest before unpacking it.
In Automatic mode, the app switches to the downloaded version on quit. Notify only fetches release metadata hourly and downloads on request. Off checks only on request. In Notify only and Off, a staged update applies when you choose Restart to update. Set `HERDR_APP_NO_UPDATE=1` to disable in-app checks and updates.
On macOS, Finder and Dock launches don’t inherit shell environment variables. Set `"updates": "off"` in `settings.json` to turn off automatic updates for GUI installs, including Homebrew casks.
Source builds do not update themselves. Core updates run through the core's updater. The app only starts a core update automatically in Automatic mode, after an app update.

A checksum from the same service detects a damaged download; it is not an independent signature on the manifest.
The app does not verify a separate cryptographic signature on update manifests.

The release pipeline supports Apple Developer ID signing on macOS and Azure artifact signing on Windows when their credentials are configured.
Without them, packages can be unsigned or ad hoc signed.
On macOS the installer and updater verify certificate-signed bundles and preserve their signatures.
Apple notarization is tested separately; it is not required for publishing a release.
Do not assume every download is notarized or signed.

## Telemetry

Usage telemetry is **on by default**. Release builds send a small daily report to `https://telemetry.herdr.dev/v1/report` with a random install ID.
Reports include app and core versions, OS and architecture, bucketed usage time and counts, known agent names, built-in layout names, mod counts, app command names, and fixed event counters.
Custom layout names become `custom`; custom mod names are not sent.
Terminal text, prompts, file contents, folder paths and free-text names are not included.

Turn it off in **Settings → Privacy**. That page also lets you inspect the report.
Or set this field in your existing `settings.json`:

```json
{
  "telemetry": false
}
```

Turning it off deletes the local install ID and unsent reports. It cannot recall reports already sent.
For one run, set `DO_NOT_TRACK=1` or `HERDR_TELEMETRY=0`. CI environments disable collection too.
Ordinary source builds collect locally while enabled but do not send, unless pointed at a test endpoint with `HERDR_TELEMETRY_URL`.

Telemetry being off does not stop update checks, mod network requests or feedback you choose to send.
Feedback is drafted for you to review and send, not sent silently.

[Back to Herdr](../README.md)
