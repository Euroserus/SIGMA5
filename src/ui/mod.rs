//! Native Win32 UI: one pre-created popup window that is shown/hidden on the
//! global hotkey, so opening it is instant.

pub mod draw;
pub mod fidget;
pub mod hotkey;
pub mod icons;
pub mod input;
pub mod installer;
pub mod paint;
pub mod picker;
pub mod system;
pub mod pixfont;
pub mod settings;
pub mod solar;
pub mod storage;
pub mod theme;
pub mod tray;
pub mod window;

use windows::Win32::UI::WindowsAndMessaging::WM_APP;

/// Set only by tests that run the real launcher off-screen: it then never
/// touches anything system-wide (startup entry, tray, global hotkeys,
/// keyboard hook, update checks).
static HEADLESS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn headless() -> bool {
    HEADLESS.load(std::sync::atomic::Ordering::Relaxed)
}

#[cfg(test)]
pub fn set_headless() {
    HEADLESS.store(true, std::sync::atomic::Ordering::Relaxed);
}

pub const WINDOW_CLASS: &str = "SIGMA5.Launcher";

/// Show the launcher (sent by a second instance or the tray).
pub const WM_APP_SHOW: u32 = WM_APP + 1;
/// Indexer finished: LPARAM = Box<IndexResult>.
pub const WM_APP_INDEX: u32 = WM_APP + 2;
/// Icon batch: LPARAM = Box<Vec<IconPixels>>.
pub const WM_APP_ICONS: u32 = WM_APP + 3;
/// Tray icon callback.
pub const WM_APP_TRAY: u32 = WM_APP + 4;
/// Search text changed (posted from EN_CHANGE to avoid re-entrancy).
pub const WM_APP_QUERY: u32 = WM_APP + 5;
/// Navigation key from the search box: WPARAM = virtual key, LPARAM = 1 if Ctrl.
pub const WM_APP_NAV: u32 = WM_APP + 6;
/// Deferred hide (e.g. after losing focus).
pub const WM_APP_HIDE: u32 = WM_APP + 7;
/// Run a tray-menu command: WPARAM = menu id.
pub const WM_APP_TRAYCMD: u32 = WM_APP + 8;
/// DPI or system theme changed; re-layout.
pub const WM_APP_RELAYOUT: u32 = WM_APP + 9;
/// Exit the app.
pub const WM_APP_QUIT: u32 = WM_APP + 10;
/// Settings window saved config.toml; reload and apply it.
pub const WM_APP_CONFIG_CHANGED: u32 = WM_APP + 11;
/// Settings window asked to clear launch history.
pub const WM_APP_CLEAR_HISTORY: u32 = WM_APP + 12;
/// The Windows key was tapped on its own (see `input`).
pub const WM_APP_WINKEY: u32 = WM_APP + 13;
/// Key captured for the settings recorder: WPARAM = key code, LPARAM = modifier bits.
pub const WM_APP_CAPTURED: u32 = WM_APP + 14;
/// Modifiers currently held while capturing: WPARAM = modifier bits.
pub const WM_APP_CAPTURE_MODS: u32 = WM_APP + 15;
/// Settings asks the launcher to let the user pick an app: WPARAM = settings HWND.
pub const WM_APP_PICK_APP: u32 = WM_APP + 16;
/// Launcher returns the picked app to settings: LPARAM = Box<(id, name)>.
pub const WM_APP_APP_PICKED: u32 = WM_APP + 17;
/// Settings: show a deferred popup menu (avoids holding state during the menu loop).
pub const WM_APP_SETTINGS_MENU: u32 = WM_APP + 18;
/// WinGet query finished: LPARAM = Box<WingetResult>.
pub const WM_APP_WINGET: u32 = WM_APP + 19;
/// Update check / download progress: LPARAM = Box<UpdateEvent>.
pub const WM_APP_UPDATE: u32 = WM_APP + 20;
/// Settings asks the launcher to check for updates now.
pub const WM_APP_CHECK_UPDATE: u32 = WM_APP + 21;
/// The search box was pressed past its text: start dragging the launcher.
pub const WM_APP_DRAG_BEGIN: u32 = WM_APP + 22;
/// Mouse capture was lost: stop dragging.
pub const WM_APP_DRAG_END: u32 = WM_APP + 23;
/// A character typed while fidget mode runs: WPARAM = UTF-16 code unit.
pub const WM_APP_FIDGET_CHAR: u32 = WM_APP + 24;
/// Fidget mode: the monitor refreshed, draw a frame (posted by the vsync thread).
pub const WM_APP_FIDGET_FRAME: u32 = WM_APP + 25;
/// File Search worker result: LPARAM = Box<FilesMsg>.
pub const WM_APP_FILES: u32 = WM_APP + 26;
/// Colour picker finished: WPARAM = COLORREF, LPARAM = 1 if a colour was picked.
pub const WM_APP_COLOR_PICKED: u32 = WM_APP + 27;
/// Top bar readings: LPARAM = Box<sysinfo::Snapshot>.
pub const WM_APP_SYSINFO: u32 = WM_APP + 28;
/// Now playing changed: LPARAM = Box<Option<media::NowPlaying>>.
pub const WM_APP_MEDIA: u32 = WM_APP + 29;
/// A key typed on the Typing Test page: WPARAM = UTF-16 code unit
/// (8 = Backspace, 0x7F = Ctrl+Backspace).
pub const WM_APP_TYPE_CHAR: u32 = WM_APP + 30;
/// The Solar System window asks for the Typing Test.
pub const WM_APP_OPEN_TYPING: u32 = WM_APP + 31;
/// Show the Typing Test length menu: LPARAM = screen point (x, y as i16 pair).
pub const WM_APP_TYPING_MENU: u32 = WM_APP + 32;
/// The launcher's orbiting star was clicked: LPARAM = its screen centre (x, y as i16 pair).
pub const WM_APP_OPEN_SOLAR: u32 = WM_APP + 33;
/// A start of N5 finished: LPARAM = Box<Result<(), String>>.
pub const WM_APP_N5_DONE: u32 = WM_APP + 34;
