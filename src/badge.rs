//! The badge on the app's icon (the Dock on macOS), which mods set with
//! `setBadge`: only the app's own process can draw it. Other platforms keep
//! no badge for now; the call is accepted and does nothing there.
//!
//! Without a mod setting it, the app shows how many agents need you
//! (`status_item`); once a mod sets it, the badge is the mod's until the app
//! quits.

use std::cell::{Cell, RefCell};

thread_local! {
    static SHOWN: RefCell<Option<String>> = const { RefCell::new(None) };
    static MOD_SET: Cell<bool> = const { Cell::new(false) };
}

/// A mod's `setBadge`: shows `text` on the app icon; `None` or blank clears it.
/// Only a mod that shows something takes the badge over: clearing it on start
/// leaves the app's count. Runs on the UI thread.
pub fn set(text: Option<&str>) {
    if text.is_some_and(|t| !t.trim().is_empty()) {
        MOD_SET.set(true);
    }
    show(text);
}

/// The app's own count, unless a mod has set the badge.
pub fn set_by_app(text: Option<&str>) {
    if !MOD_SET.get() {
        show(text);
    }
}

fn show(text: Option<&str>) {
    let text = text.map(str::trim).filter(|t| !t.is_empty()).map(str::to_owned);
    let changed = SHOWN.with_borrow_mut(|shown| {
        if *shown == text {
            return false;
        }
        shown.clone_from(&text);
        true
    });
    if changed {
        platform::set(text.as_deref());
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use objc2::MainThreadMarker;
    use objc2_app_kit::NSApplication;
    use objc2_foundation::NSString;

    pub fn set(text: Option<&str>) {
        let Some(mtm) = MainThreadMarker::new() else {
            tracing::warn!("setBadge off the main thread");
            return;
        };
        let tile = NSApplication::sharedApplication(mtm).dockTile();
        tile.setBadgeLabel(text.map(NSString::from_str).as_deref());
    }
}

#[cfg(not(target_os = "macos"))]
mod platform {
    pub fn set(_text: Option<&str>) {}
}
