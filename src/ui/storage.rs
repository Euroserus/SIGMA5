//! The Storage window: what is using the space on each drive, and clearing it.
//!
//! Like Settings, a normal top-level window drawn with the launcher's GDI
//! primitives, created on demand and destroyed (with its scans) when closed.
//! Every internal and removable drive is scanned on worker threads as soon
//! as it opens (see `crate::storage`).
//!
//! Pages: Overview (each drive's space by category, places to free space,
//! the biggest folders), Folders (any folder's contents, biggest first),
//! Large Files, and Apps & Games (app caches, app data, installed games).
//! Anything not protected can be ticked; the selection bar moves it all to
//! the Recycle Bin in one go (and the Overview empties the Recycle Bin).

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VIRTUAL_KEY, VK_BACK, VK_CONTROL,
    VK_ESCAPE, VK_F5,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::PCWSTR;

use super::draw::{self, BackBuffer, DISPLAY_FACES, ICON_FACES, UI_FACES, bordered_round_rect, contains, fill, mix, round_rect, text, text_width};
use super::theme::{self, Theme, WHITE, rgb};
use super::tray;
use crate::drives::{Drive, Kind, size_label};
use crate::storage::{Cat, Child, Insights, N_CAT, Progress, Scan};
use crate::util::{SendHwnd, wide};

const CLASS: &str = "SIGMA5.Storage";

// Layout, in logical pixels.
const CLIENT_W: i32 = 1040;
const CLIENT_H: i32 = 720;
const MIN_W: i32 = 820;
const MIN_H: i32 = 520;
const SIDEBAR_W: i32 = 228;
const PAD: i32 = 32;
const ROW_H: i32 = 54;
const CARD_R: i32 = 8;
const SEL_BAR_H: i32 = 64;

/// Repaints progress while scanning or deleting.
const TICK_TIMER: usize = 1;
const NOTICE_TIMER: usize = 2;
/// Files listed in a folder (the smallest past this are left out).
const MAX_FILES: usize = 400;
/// Rows on the Large Files page.
const MAX_BIG: usize = 200;
/// Scan threads per drive.
const SCAN_THREADS: usize = 4;

/// A drive scan finished: WPARAM = drive index, LPARAM = Box<(generation, Option<Scan>)>.
const WM_SCANNED: u32 = WM_APP + 200;
/// Deleting finished: LPARAM = Box<Deleted>.
const WM_DELETED: u32 = WM_APP + 201;
/// The Recycle Bin was emptied.
const WM_BIN_EMPTIED: u32 = WM_APP + 202;
/// Run `pending` (dialogs and menus, shown without holding the state).
const WM_PENDING: u32 = WM_APP + 203;

thread_local! {
    static OPEN: Cell<HWND> = const { Cell::new(HWND(std::ptr::null_mut())) };
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Page {
    Overview,
    Folders,
    LargeFiles,
    Apps,
}

impl Page {
    const ALL: [Page; 4] = [Page::Overview, Page::Folders, Page::LargeFiles, Page::Apps];
    fn title(self) -> &'static str {
        match self {
            Page::Overview => "Overview",
            Page::Folders => "Folders",
            Page::LargeFiles => "Large Files",
            Page::Apps => "Apps & Games",
        }
    }
    fn glyph(self) -> char {
        match self {
            Page::Overview => '\u{EDA2}',
            Page::Folders => '\u{E8B7}',
            Page::LargeFiles => '\u{E8A5}',
            Page::Apps => '\u{E7FC}',
        }
    }
}

/// Places to free space on the Overview.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Tip {
    RecycleBin,
    /// Open this folder (drive, folder id).
    Open(usize, u32),
    Caches,
    LargeFiles,
}

/// Clickable things; zones are rebuilt on every paint.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Ctl {
    Nav(Page),
    Drive(usize),
    Rescan,
    Crumb(usize, u32),
    /// A list row (index into `entries`): opens a folder or ticks a file.
    Row(usize),
    Check(usize),
    Filter(Option<Cat>),
    Tip(Tip),
    SelTrash,
    SelClear,
    SelReveal,
}

/// Dialogs and menus, run from WM_PENDING.
#[derive(Clone, Debug)]
enum Pending {
    /// Delete these (or, if None, everything ticked).
    Delete { items: Option<Vec<Sel>>, permanent: bool },
    EmptyBin,
    Menu(usize),
}

// Row menu commands.
const MENU_OPEN: usize = 1;
const MENU_REVEAL: usize = 2;
const MENU_TICK: usize = 3;
const MENU_TRASH: usize = 4;
const MENU_DELETE: usize = 5;

struct Fonts {
    title: HFONT,
    big: HFONT,
    label: HFONT,
    small: HFONT,
    kbd: HFONT,
    glyph: HFONT,
    glyph_small: HFONT,
    brand: HFONT,
}

impl Fonts {
    fn create(dpi: u32, family: &str) -> Self {
        let s = |v: i32| (v * dpi as i32 + 48) / 96;
        let ui = draw::faces(family, UI_FACES);
        let display = draw::faces(family, DISPLAY_FACES);
        Self {
            title: draw::font(s(24), 600, &display),
            big: draw::font(s(17), 600, &display),
            label: draw::font(s(14), 400, &ui),
            small: draw::font(s(12), 400, &ui),
            kbd: draw::font(s(12), 600, &ui),
            glyph: draw::font(s(16), 400, ICON_FACES),
            glyph_small: draw::font(s(12), 400, ICON_FACES),
            brand: draw::font(s(16), 600, &display),
        }
    }
    fn destroy(&self) {
        draw::delete_fonts(&[self.title, self.big, self.label, self.small, self.kbd, self.glyph, self.glyph_small, self.brand]);
    }
}

struct DriveState {
    drive: Drive,
    scan: Option<Box<Scan>>,
    insights: Insights,
    progress: Arc<Progress>,
    /// Bumped per scan, so a cancelled scan's late result is ignored.
    generation: u32,
    scanning: bool,
    /// Recycle Bin: (bytes, items).
    bin: (u64, u64),
}

/// Something ticked for deleting.
#[derive(Clone, Debug)]
struct Sel {
    path: PathBuf,
    size: u64,
    drive: usize,
    /// The category its folder gives it (to count it the way the scan did).
    cat: Option<Cat>,
}

/// A list row on the current page (rebuilt every paint).
#[derive(Clone, Debug)]
struct Entry {
    title: String,
    sub: String,
    path: PathBuf,
    size: u64,
    /// Bar length, 0–1.
    frac: f32,
    glyph: char,
    drive: usize,
    /// Clicking opens this folder.
    open: Option<u32>,
    cat: Option<Cat>,
    /// Can be ticked; otherwise why not (None = no box at all).
    lock: Option<&'static str>,
    checkable: bool,
}

/// Posted by the delete worker.
struct Deleted {
    permanent: bool,
    /// (item, bytes, files, bytes by category, gone afterwards).
    items: Vec<(Sel, u64, u32, [u64; N_CAT], bool)>,
}

struct Storage {
    hwnd: HWND,
    dpi: u32,
    theme: Theme,
    fonts: Fonts,
    page: Page,
    zones: Vec<(RECT, Ctl)>,
    hover: Option<Ctl>,
    pressed: Option<Ctl>,
    tracking: bool,
    scroll: i32,
    content_h: i32,
    backbuf: BackBuffer,
    logo: Option<HICON>,
    drives: Vec<DriveState>,
    /// The folder open on the Folders page, and its contents.
    at: Option<(usize, u32)>,
    listing: Vec<Child>,
    listing_for: Option<(usize, u32)>,
    /// Large Files: only this category.
    filter: Option<Cat>,
    entries: Vec<Entry>,
    selected: Vec<Sel>,
    /// Deleting or emptying the Recycle Bin.
    busy: Option<String>,
    notice: Option<(String, Instant)>,
    pending: Option<Pending>,
    /// Cursor position to hit-test again after a scroll.
    pending_hover: Option<(i32, i32)>,
    /// Height being drawn (rows below it are skipped).
    view_h: i32,
}

fn key_down(vk: VIRTUAL_KEY) -> bool {
    unsafe { GetKeyState(vk.0 as i32) < 0 }
}

/// The chart colours (categorical slots, in a fixed order validated for
/// colour-blind separation), one per category; Other is neutral.
fn cat_color(c: Cat, t: &Theme) -> COLORREF {
    const LIGHT: [u32; 7] = [0x2a78d6, 0xeb6834, 0x1baf7a, 0xeda100, 0xe87ba4, 0x008300, 0x6250d6];
    const DARK: [u32; 7] = [0x3987e5, 0xd95926, 0x199e70, 0xc98500, 0xd55181, 0x008300, 0x9085e9];
    match (c as usize, t.dark) {
        (i, false) if i < 7 => hex(LIGHT[i]),
        (i, true) if i < 7 => hex(DARK[i]),
        _ => mix(t.bg, t.text, 0.34),
    }
}

fn hex(v: u32) -> COLORREF {
    rgb((v >> 16) as u8, (v >> 8) as u8, v as u8)
}

fn plural(n: u64, one: &str) -> String {
    let num = group(n);
    if n == 1 { format!("{num} {one}") } else { format!("{num} {one}s") }
}

/// 1234567 → "1,234,567".
fn group(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// "3 months ago".
fn age(then: u64) -> String {
    if then == 0 {
        return String::new();
    }
    let d = crate::util::now_unix().saturating_sub(then) / 86_400;
    let n = |v: u64, unit: &str| format!("{v} {unit}{} ago", if v == 1 { "" } else { "s" });
    match d {
        0 => "Today".into(),
        1 => "Yesterday".into(),
        2..14 => n(d, "day"),
        14..60 => n(d / 7, "week"),
        60..730 => n(d / 30, "month"),
        _ => n(d / 365, "year"),
    }
}

fn kind_label(name: &str) -> String {
    match name.rsplit_once('.') {
        Some((_, ext)) if !ext.is_empty() && ext.len() <= 8 => format!("{} file", ext.to_uppercase()),
        _ => "File".into(),
    }
}

impl Storage {
    fn s(&self, v: i32) -> i32 {
        (v * self.dpi as i32 + 48) / 96
    }

    fn invalidate(&self) {
        unsafe {
            let _ = InvalidateRect(Some(self.hwnd), None, false);
        }
    }

    fn client(&self) -> (i32, i32) {
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut rc);
        }
        (rc.right, rc.bottom)
    }

    fn apply_theme(&mut self) {
        let cfg = crate::config::ConfigStore::load().config;
        self.theme = theme::resolve(cfg.theme, cfg.accent, &cfg.appearance);
        let t = self.theme;
        unsafe {
            let dark: i32 = t.dark as i32;
            let _ = DwmSetWindowAttribute(self.hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const _ as *const _, 4);
            let _ = DwmSetWindowAttribute(self.hwnd, DWMWA_CAPTION_COLOR, &t.bg as *const _ as *const _, 4);
            let _ = DwmSetWindowAttribute(self.hwnd, DWMWA_TEXT_COLOR, &t.text as *const _ as *const _, 4);
        }
        self.invalidate();
    }

    fn set_notice(&mut self, msg: String) {
        self.notice = Some((msg, Instant::now() + Duration::from_secs(8)));
        unsafe {
            SetTimer(Some(self.hwnd), NOTICE_TIMER, 8100, None);
        }
        self.invalidate();
    }

    fn post_pending(&mut self, p: Pending) {
        self.pending = Some(p);
        unsafe {
            let _ = PostMessageW(Some(self.hwnd), WM_PENDING, WPARAM(0), LPARAM(0));
        }
    }

    // ----- scanning -------------------------------------------------------------

    /// (Re)scans every drive.
    fn start_scans(&mut self) {
        let mut now = crate::drives::list();
        now.retain(|d| d.kind != Kind::Cloud);
        // Keep the drives still here (by letter), add new ones.
        let old = std::mem::take(&mut self.drives);
        for d in now {
            let prev = old.iter().position(|o| o.drive.letter == d.letter);
            let generation = prev.map_or(0, |i| old[i].generation + 1);
            self.drives.push(DriveState {
                bin: crate::storage::recycle_bin(&d.root()),
                drive: d,
                scan: None,
                insights: Insights::default(),
                progress: Arc::new(Progress::default()),
                generation,
                scanning: true,
            });
        }
        for o in &old {
            o.progress.cancel.store(true, Ordering::Relaxed);
        }
        self.listing_for = None;
        if self.at.is_some_and(|(d, _)| d >= self.drives.len()) {
            self.at = None;
        }
        self.at = self.at.map(|(d, _)| (d, 0));
        self.selected.clear();
        for (i, ds) in self.drives.iter().enumerate() {
            let (drive, progress, generation) = (ds.drive.clone(), ds.progress.clone(), ds.generation);
            let hwnd = SendHwnd::new(self.hwnd);
            let _ = std::thread::Builder::new().name("sigma5-storage".into()).spawn(move || {
                let scan = crate::storage::scan(drive, SCAN_THREADS, &progress);
                let raw = Box::into_raw(Box::new((generation, scan)));
                unsafe {
                    if PostMessageW(Some(hwnd.get()), WM_SCANNED, WPARAM(i), LPARAM(raw as isize)).is_err() {
                        drop(Box::from_raw(raw));
                    }
                }
            });
        }
        self.tick();
        self.invalidate();
    }

    fn on_scanned(&mut self, i: usize, generation: u32, scan: Option<Scan>) {
        let Some(ds) = self.drives.get_mut(i).filter(|d| d.generation == generation) else { return };
        ds.scanning = false;
        if let Some(scan) = scan {
            ds.insights = scan.insights();
            ds.scan = Some(Box::new(scan));
        }
        self.listing_for = None;
        self.invalidate();
    }

    /// Keeps the progress ticking while anything is running.
    fn tick(&self) {
        unsafe {
            SetTimer(Some(self.hwnd), TICK_TIMER, 250, None);
        }
    }

    fn on_tick(&mut self) {
        if self.busy.is_none() && !self.drives.iter().any(|d| d.scanning) {
            unsafe {
                let _ = KillTimer(Some(self.hwnd), TICK_TIMER);
            }
        }
        self.invalidate();
    }

    /// Free space and Recycle Bins, read again.
    fn refresh_space(&mut self) {
        let now = crate::drives::list();
        for ds in &mut self.drives {
            if let Some(n) = now.iter().find(|n| n.letter == ds.drive.letter) {
                ds.drive.free = n.free;
                ds.drive.total = n.total;
            }
            ds.bin = crate::storage::recycle_bin(&ds.drive.root());
        }
    }

    // ----- navigation -----------------------------------------------------------

    fn open_folder(&mut self, drive: usize, id: u32) {
        self.page = Page::Folders;
        self.at = Some((drive, id));
        self.scroll = 0;
        self.invalidate();
    }

    fn up(&mut self) {
        if let Some((d, id)) = self.at {
            if let Some(scan) = self.drives.get(d).and_then(|ds| ds.scan.as_ref()) {
                let p = scan.dir(id).parent;
                if p != u32::MAX {
                    self.open_folder(d, p);
                }
            }
        }
    }

    /// The Folders page's contents (read from disk when the folder changes).
    fn ensure_listing(&mut self) {
        if self.listing_for == self.at {
            return;
        }
        self.listing_for = self.at;
        self.listing = match self.at {
            Some((d, id)) => self.drives.get(d).and_then(|ds| ds.scan.as_ref()).map_or(Vec::new(), |s| s.list(id, MAX_FILES)),
            None => Vec::new(),
        };
    }

    // ----- selection ------------------------------------------------------------

    fn is_selected(&self, path: &Path) -> bool {
        self.selected.iter().any(|s| s.path == path)
    }

    fn toggle(&mut self, i: usize) {
        let Some(e) = self.entries.get(i).filter(|e| e.checkable && e.lock.is_none()).cloned() else { return };
        if let Some(pos) = self.selected.iter().position(|s| s.path == e.path) {
            self.selected.remove(pos);
        } else {
            self.selected.push(Sel { path: e.path, size: e.size, drive: e.drive, cat: e.cat });
        }
        self.invalidate();
    }

    /// The selection without anything inside another selected folder.
    fn effective(&self) -> Vec<Sel> {
        self.selected
            .iter()
            .filter(|s| !self.selected.iter().any(|o| o.path != s.path && s.path.starts_with(&o.path)))
            .cloned()
            .collect()
    }

    fn selected_size(&self) -> u64 {
        self.effective().iter().map(|s| s.size).sum()
    }

    /// The question asked before deleting `items`.
    fn delete_question(items: &[Sel], permanent: bool) -> (String, MESSAGEBOX_STYLE) {
        let what = Self::describe(items);
        if permanent {
            (format!("Permanently delete {what}?\n\nThis can't be undone."), MB_ICONWARNING)
        } else {
            (format!("Move {what} to the Recycle Bin?\n\nThe space is freed when you empty the Recycle Bin."), MB_ICONQUESTION)
        }
    }

    /// "“name.iso” (6.0 GB)" or "4 items (23.1 GB)".
    fn describe(items: &[Sel]) -> String {
        let total = size_label(items.iter().map(|s| s.size).sum());
        match items {
            [one] => format!("“{}” ({total})", one.path.file_name().map_or(String::new(), |n| n.to_string_lossy().into_owned())),
            _ => format!("{} items ({total})", items.len()),
        }
    }

    /// Deletes `items` on a worker thread (already confirmed). Each is
    /// measured first, so the totals can be updated exactly afterwards.
    fn start_delete(&mut self, items: Vec<Sel>, permanent: bool) {
        if items.is_empty() || self.busy.is_some() {
            return;
        }
        let what = Self::describe(&items);
        self.busy = Some(if permanent { format!("Deleting {what}…") } else { format!("Moving {what} to the Recycle Bin…") });
        self.tick();
        self.invalidate();
        let hwnd = SendHwnd::new(self.hwnd);
        let _ = std::thread::Builder::new().name("sigma5-delete".into()).spawn(move || unsafe {
            use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let measured: Vec<(Sel, u64, u32, [u64; N_CAT])> = items
                .into_iter()
                .map(|s| {
                    let (b, f, c) = crate::storage::measure(&s.path, s.cat);
                    (s, b, f, c)
                })
                .collect();
            let paths: Vec<PathBuf> = measured.iter().map(|m| m.0.path.clone()).collect();
            crate::storage::delete(hwnd.get(), &paths, permanent);
            let items = measured.into_iter().map(|(s, b, f, c)| {
                let gone = std::fs::symlink_metadata(&s.path).is_err();
                (s, b, f, c, gone)
            });
            let raw = Box::into_raw(Box::new(Deleted { permanent, items: items.collect() }));
            if PostMessageW(Some(hwnd.get()), WM_DELETED, WPARAM(0), LPARAM(raw as isize)).is_err() {
                drop(Box::from_raw(raw));
            }
            CoUninitialize();
        });
    }

    fn on_deleted(&mut self, d: Deleted) {
        self.busy = None;
        let mut freed = 0u64;
        let mut count = 0usize;
        let mut touched = Vec::new();
        for (sel, bytes, files, cats, gone) in &d.items {
            if !gone {
                continue;
            }
            if let Some(scan) = self.drives.get_mut(sel.drive).and_then(|ds| ds.scan.as_mut()) {
                scan.forget(&sel.path, *bytes, *files, cats);
                touched.push(sel.drive);
            }
            self.selected.retain(|s| !s.path.starts_with(&sel.path));
            freed += bytes;
            count += 1;
        }
        touched.dedup();
        for i in touched {
            if let Some(ds) = self.drives.get_mut(i) {
                if let Some(scan) = &ds.scan {
                    ds.insights = scan.insights();
                }
            }
        }
        self.refresh_space();
        self.listing_for = None;
        let left = d.items.len() - count;
        let mut msg = match (count, d.permanent) {
            (0, _) => "Nothing was deleted".to_string(),
            (_, true) => format!("Deleted {} · {} freed", plural(count as u64, "item"), size_label(freed)),
            (_, false) => format!("Moved {} to the Recycle Bin · empty it to free {}", size_label(freed), size_label(freed)),
        };
        if left > 0 && count > 0 {
            msg.push_str(&format!(" · {} couldn't be deleted (in use?)", plural(left as u64, "item")));
        }
        self.set_notice(msg);
    }

    /// The question asked before emptying the Recycle Bin (None if it's empty).
    fn bin_question(&self) -> Option<String> {
        let (bytes, items): (u64, u64) = self.drives.iter().fold((0, 0), |a, d| (a.0 + d.bin.0, a.1 + d.bin.1));
        (items > 0 && self.busy.is_none())
            .then(|| format!("Empty the Recycle Bin?\n\n{} in {} will be deleted for good.", size_label(bytes), plural(items, "item")))
    }

    /// Empties every drive's Recycle Bin on a worker thread (already confirmed).
    fn start_empty_bin(&mut self) {
        self.busy = Some("Emptying the Recycle Bin…".into());
        self.tick();
        self.invalidate();
        let roots: Vec<PathBuf> = self.drives.iter().filter(|d| d.bin.1 > 0).map(|d| d.drive.root()).collect();
        let hwnd = SendHwnd::new(self.hwnd);
        let _ = std::thread::Builder::new().name("sigma5-emptybin".into()).spawn(move || unsafe {
            use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            for r in roots {
                crate::storage::empty_recycle_bin(hwnd.get(), &r);
            }
            let _ = PostMessageW(Some(hwnd.get()), WM_BIN_EMPTIED, WPARAM(0), LPARAM(0));
            CoUninitialize();
        });
    }

    fn on_bin_emptied(&mut self) {
        self.busy = None;
        let before: u64 = self.drives.iter().map(|d| d.bin.0).sum();
        self.refresh_space();
        let after: u64 = self.drives.iter().map(|d| d.bin.0).sum();
        self.set_notice(format!("Recycle Bin emptied · {} freed", size_label(before.saturating_sub(after))));
    }

    /// What the right-click menu on row `i` needs: the row, whether it can
    /// be deleted, and whether it's ticked.
    fn menu_info(&self, i: usize) -> Option<(Entry, bool, bool)> {
        let e = self.entries.get(i)?.clone();
        let can = e.checkable && e.lock.is_none() && self.busy.is_none();
        let sel = self.is_selected(&e.path);
        Some((e, can, sel))
    }

    /// Runs the menu command picked for row `i`; deleting asks first, so
    /// it comes back as a follow-up.
    fn on_row_menu(&mut self, i: usize, e: Entry, cmd: usize) -> Option<Pending> {
        match cmd {
            MENU_OPEN => match e.open {
                Some(id) => self.open_folder(e.drive, id),
                None => crate::launch::open_file(&e.path),
            },
            MENU_REVEAL => crate::launch::reveal(&e.path),
            MENU_TICK => self.toggle(i),
            MENU_TRASH | MENU_DELETE => {
                // Just this one, whatever else is ticked.
                let one = Sel { path: e.path, size: e.size, drive: e.drive, cat: e.cat };
                return Some(Pending::Delete { items: Some(vec![one]), permanent: cmd == MENU_DELETE });
            }
            _ => {}
        }
        None
    }

    fn act(&mut self, ctl: Ctl) {
        match ctl {
            Ctl::Nav(p) => {
                self.page = p;
                self.scroll = 0;
                if p == Page::Folders && self.at.is_none() && !self.drives.is_empty() {
                    self.at = Some((0, 0));
                }
            }
            Ctl::Drive(i) => self.open_folder(i, 0),
            Ctl::Rescan => self.start_scans(),
            Ctl::Crumb(d, id) => self.open_folder(d, id),
            Ctl::Row(i) => {
                let Some(e) = self.entries.get(i).cloned() else { return };
                match e.open {
                    Some(id) => self.open_folder(e.drive, id),
                    None => self.toggle(i),
                }
            }
            Ctl::Check(i) => self.toggle(i),
            Ctl::Filter(c) => {
                self.filter = c;
                self.scroll = 0;
            }
            Ctl::Tip(Tip::RecycleBin) => self.post_pending(Pending::EmptyBin),
            Ctl::Tip(Tip::Open(d, id)) => self.open_folder(d, id),
            Ctl::Tip(Tip::Caches) => {
                self.page = Page::Apps;
                self.scroll = 0;
            }
            Ctl::Tip(Tip::LargeFiles) => {
                self.page = Page::LargeFiles;
                self.scroll = 0;
            }
            Ctl::SelTrash => self.post_pending(Pending::Delete { items: None, permanent: false }),
            Ctl::SelClear => self.selected.clear(),
            Ctl::SelReveal => {
                if let Some(s) = self.selected.first() {
                    crate::launch::reveal(&s.path);
                }
            }
        }
        self.invalidate();
    }

    fn zone_at(&self, x: i32, y: i32) -> Option<Ctl> {
        self.zones.iter().rev().find(|(r, _)| contains(r, x, y)).map(|(_, c)| *c)
    }

    fn on_mouse_move(&mut self, x: i32, y: i32) {
        if !self.tracking {
            let mut tme = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: self.hwnd, dwHoverTime: 0 };
            unsafe {
                let _ = TrackMouseEvent(&mut tme);
            }
            self.tracking = true;
        }
        let h = self.zone_at(x, y);
        if h != self.hover {
            self.hover = h;
            self.invalidate();
        }
    }

    fn on_wheel(&mut self, delta: i32) {
        let (_, h) = self.client();
        let max = (self.content_h - h).max(0);
        let s = (self.scroll - delta * self.s(60) / 120).clamp(0, max);
        if s != self.scroll {
            self.scroll = s;
            self.invalidate();
            // The hovered row moved under the cursor.
            let mut pt = POINT::default();
            unsafe {
                let _ = GetCursorPos(&mut pt);
                let _ = ScreenToClient(self.hwnd, &mut pt);
            }
            self.hover = None;
            self.pending_hover = Some((pt.x, pt.y));
        }
    }

    fn on_key(&mut self, vk: VIRTUAL_KEY) -> bool {
        match vk {
            VK_ESCAPE if !self.selected.is_empty() => self.selected.clear(),
            VK_ESCAPE => unsafe {
                let _ = PostMessageW(Some(self.hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            },
            VK_BACK if self.page == Page::Folders => self.up(),
            VK_F5 => self.start_scans(),
            _ if vk.0 == b'A' as u16 && key_down(VK_CONTROL) => {
                // Tick everything that can be on this page.
                for i in 0..self.entries.len() {
                    let e = &self.entries[i];
                    if e.checkable && e.lock.is_none() && !self.is_selected(&e.path) {
                        self.toggle(i);
                    }
                }
            }
            _ => return false,
        }
        self.invalidate();
        true
    }

    fn on_dpi(&mut self, dpi: u32) {
        self.dpi = dpi;
        self.fonts.destroy();
        self.fonts = Fonts::create(dpi, &crate::config::ConfigStore::load().config.appearance.font);
        self.load_logo();
        self.invalidate();
    }

    fn load_logo(&mut self) {
        if let Some(l) = self.logo.take() {
            unsafe {
                let _ = DestroyIcon(l);
            }
        }
        self.logo = tray::load_app_icon(self.s(28));
    }

    fn destroy(&mut self) {
        for d in &self.drives {
            d.progress.cancel.store(true, Ordering::Relaxed);
        }
        self.fonts.destroy();
        if let Some(l) = self.logo.take() {
            unsafe {
                let _ = DestroyIcon(l);
            }
        }
    }

    // ----- painting -------------------------------------------------------------

    fn paint(&mut self) {
        let mut ps = PAINTSTRUCT::default();
        let hdc = unsafe { BeginPaint(self.hwnd, &mut ps) };
        let (w, h) = self.client();
        if w > 0 && h > 0 {
            let dc = self.backbuf.ensure(hdc, w, h);
            self.render(dc, w, h);
            unsafe {
                let _ = BitBlt(hdc, 0, 0, w, h, Some(dc), 0, 0, SRCCOPY);
            }
        }
        unsafe {
            let _ = EndPaint(self.hwnd, &ps);
        }
        // After scrolling, find what's under the cursor now.
        if let Some((x, y)) = self.pending_hover.take() {
            let h = self.zone_at(x, y);
            if h != self.hover {
                self.hover = h;
                self.invalidate();
            }
        }
    }

    fn render(&mut self, dc: HDC, w: i32, h: i32) {
        let t = self.theme;
        self.zones.clear();
        self.entries.clear();
        self.view_h = h;
        draw::set_corner_cap(self.s(t.radius));
        fill(dc, &RECT { left: 0, top: 0, right: w, bottom: h }, t.bg);

        let x0 = self.s(SIDEBAR_W) + self.s(PAD);
        let x1 = w - self.s(PAD);
        let bar_h = if self.sel_bar_shown() { self.s(SEL_BAR_H) } else { 0 };
        self.scroll = self.scroll.clamp(0, (self.content_h - h).max(0));
        let off = -self.scroll;
        let y = self.s(24) + off;
        let bottom = match self.page {
            Page::Overview => self.draw_overview(dc, x0, x1, y),
            Page::Folders => self.draw_folders(dc, x0, x1, y),
            Page::LargeFiles => self.draw_large(dc, x0, x1, y),
            Page::Apps => self.draw_apps(dc, x0, x1, y),
        };
        let new_h = bottom - off + self.s(28) + bar_h;
        if new_h != self.content_h {
            self.content_h = new_h;
            if self.scroll > (new_h - h).max(0) {
                self.invalidate();
            }
        }

        // Fixed parts on top: the selection bar, the sidebar, the scroll indicator.
        let sw = self.s(SIDEBAR_W);
        if bar_h > 0 {
            self.zones.retain(|(r, _)| r.top < h - bar_h);
            self.draw_sel_bar(dc, sw, w, h - bar_h, h);
        }
        fill(dc, &RECT { left: 0, top: 0, right: sw, bottom: h }, t.bg);
        self.zones.retain(|(r, _)| r.right > sw);
        self.draw_sidebar(dc, h);
        if self.content_h > h {
            let view = h - bar_h;
            let track = view - self.s(16);
            let thumb = (track * view / self.content_h).max(self.s(24));
            let y = self.s(8) + (track - thumb) * self.scroll / (self.content_h - h).max(1);
            let x = w - self.s(6);
            round_rect(dc, &RECT { left: x - self.s(3), top: y, right: x, bottom: y + thumb }, self.s(3), t.scrollbar);
        }
    }

    fn sel_bar_shown(&self) -> bool {
        !self.selected.is_empty() || self.busy.is_some() || self.notice.as_ref().is_some_and(|(_, until)| Instant::now() < *until)
    }

    fn draw_sidebar(&mut self, dc: HDC, h: i32) {
        let t = self.theme;
        let sw = self.s(SIDEBAR_W);
        fill(dc, &RECT { left: sw, top: 0, right: sw + 1, bottom: h }, t.divider);
        let lx = self.s(22);
        if let Some(logo) = self.logo {
            let sz = self.s(28);
            unsafe {
                let _ = DrawIconEx(dc, lx, self.s(24), logo, sz, sz, 0, None, DI_NORMAL);
            }
        }
        let bx = lx + self.s(40);
        text(dc, "SIGMA5", &RECT { left: bx, top: self.s(20), right: sw, bottom: self.s(40) }, self.fonts.brand, t.text, DT_LEFT);
        text(dc, "Storage", &RECT { left: bx, top: self.s(38), right: sw, bottom: self.s(56) }, self.fonts.small, t.subtext, DT_LEFT);

        let mut y = self.s(84);
        for p in Page::ALL {
            let rc = RECT { left: self.s(12), top: y, right: sw - self.s(12), bottom: y + self.s(38) };
            let ctl = Ctl::Nav(p);
            if self.page == p {
                round_rect(dc, &rc, self.s(6), t.selection);
                fill(dc, &RECT { left: rc.left, top: rc.top, right: rc.left + self.s(3), bottom: rc.bottom }, t.accent);
            } else if self.hover == Some(ctl) {
                round_rect(dc, &rc, self.s(6), mix(t.bg, t.selection, 0.6));
            }
            text(dc, &p.glyph().to_string(), &RECT { left: rc.left + self.s(14), right: rc.left + self.s(36), ..rc }, self.fonts.glyph, t.text, DT_CENTER);
            text(dc, p.title(), &RECT { left: rc.left + self.s(46), ..rc }, self.fonts.label, t.text, DT_LEFT);
            self.zones.push((rc, ctl));
            y += self.s(42);
        }

        // Drives: name, a used/free meter and free space; click to browse.
        y += self.s(14);
        text(dc, "DRIVES", &RECT { left: self.s(26), top: y, right: sw, bottom: y + self.s(20) }, self.fonts.kbd, t.header, DT_LEFT);
        y += self.s(26);
        for i in 0..self.drives.len() {
            let d = self.drives[i].drive.clone();
            let rc = RECT { left: self.s(12), top: y, right: sw - self.s(12), bottom: y + self.s(58) };
            let ctl = Ctl::Drive(i);
            let current = self.page == Page::Folders && self.at.is_some_and(|(a, _)| a == i);
            if current {
                round_rect(dc, &rc, self.s(6), t.selection);
            } else if self.hover == Some(ctl) {
                round_rect(dc, &rc, self.s(6), mix(t.bg, t.selection, 0.6));
            }
            let ix = rc.left + self.s(14);
            text(dc, &d.title(), &RECT { left: ix, top: rc.top + self.s(6), right: rc.right - self.s(10), bottom: rc.top + self.s(26) }, self.fonts.label, t.text, DT_LEFT | DT_END_ELLIPSIS);
            let mr = RECT { left: ix, top: rc.top + self.s(30), right: rc.right - self.s(14), bottom: rc.top + self.s(34) };
            fill(dc, &mr, mix(t.bg, t.text, 0.12));
            let f = d.used() as f64 / d.total.max(1) as f64;
            let fx = mr.left + ((mr.right - mr.left) as f64 * f) as i32;
            fill(dc, &RECT { right: fx, ..mr }, if f > 0.9 { t.warn } else { t.accent });
            let free = format!("{} free of {}", size_label(d.free), size_label(d.total));
            text(dc, &free, &RECT { left: ix, top: rc.top + self.s(37), right: rc.right - self.s(10), bottom: rc.top + self.s(54) }, self.fonts.small, t.subtext, DT_LEFT | DT_END_ELLIPSIS);
            self.zones.push((rc, ctl));
            y += self.s(62);
        }
    }

    // ----- building blocks ------------------------------------------------------

    fn card(&self, dc: HDC, x0: i32, x1: i32, y: i32, h: i32, hovered: bool) -> RECT {
        let t = self.theme;
        let rc = RECT { left: x0, top: y, right: x1, bottom: y + h };
        bordered_round_rect(dc, &rc, self.s(CARD_R), 1, if hovered { mix(t.card, t.hover, 0.5) } else { t.card }, t.card_border);
        rc
    }

    fn section(&self, dc: HDC, x0: i32, x1: i32, y: i32, title: &str) -> i32 {
        text(dc, title, &RECT { left: x0 + self.s(2), top: y, right: x1, bottom: y + self.s(22) }, self.fonts.kbd, self.theme.header, DT_LEFT);
        y + self.s(30)
    }

    /// Page title with a line of detail under it. Returns the y below.
    fn heading(&self, dc: HDC, x0: i32, x1: i32, y: i32, title: &str, detail: &str) -> i32 {
        let t = self.theme;
        text(dc, title, &RECT { left: x0, top: y, right: x1, bottom: y + self.s(36) }, self.fonts.title, t.text, DT_LEFT | DT_END_ELLIPSIS);
        text(dc, detail, &RECT { left: x0, top: y + self.s(38), right: x1, bottom: y + self.s(58) }, self.fonts.small, t.subtext, DT_LEFT | DT_END_ELLIPSIS);
        y + self.s(74)
    }

    fn button(&mut self, dc: HDC, right: i32, cy: i32, label: &str, ctl: Ctl, primary: bool) -> i32 {
        let t = self.theme;
        let h = self.s(32);
        let w = text_width(dc, label, self.fonts.label) + self.s(28);
        let rc = RECT { left: right - w, top: cy - h / 2, right, bottom: cy - h / 2 + h };
        let hovered = self.hover == Some(ctl);
        let (bg, fg) = if primary {
            (if hovered { mix(t.accent, WHITE, 0.12) } else { t.accent }, WHITE)
        } else {
            (if hovered { t.hover } else { t.kbd_bg }, t.text)
        };
        round_rect(dc, &rc, self.s(6), bg);
        text(dc, label, &rc, self.fonts.label, fg, DT_CENTER);
        self.zones.push((rc, ctl));
        rc.left
    }

    fn tile(&self, dc: HDC, x: i32, cy: i32, size: i32, glyph: char, bg: COLORREF, fg: COLORREF) -> RECT {
        let rc = RECT { left: x, top: cy - size / 2, right: x + size, bottom: cy - size / 2 + size };
        round_rect(dc, &rc, self.s(6), bg);
        text(dc, &glyph.to_string(), &rc, self.fonts.glyph_small, fg, DT_CENTER);
        rc
    }

    /// Message in place of an empty list.
    fn empty(&self, dc: HDC, x0: i32, x1: i32, y: i32, msg: &str) -> i32 {
        let rc = RECT { left: x0, top: y, right: x1, bottom: y + self.s(80) };
        text(dc, msg, &rc, self.fonts.label, self.theme.subtext, DT_CENTER | DT_END_ELLIPSIS);
        rc.bottom
    }

    /// List rows. Returns the y below them.
    fn draw_rows(&mut self, dc: HDC, x0: i32, x1: i32, mut y: i32, rows: Vec<Entry>) -> i32 {
        let t = self.theme;
        let h = self.view_h;
        let rh = self.s(ROW_H);
        for e in rows {
            let i = self.entries.len();
            let rc = RECT { left: x0, top: y, right: x1, bottom: y + rh };
            y += rh + self.s(2);
            self.entries.push(e);
            if rc.bottom < 0 || rc.top > h {
                continue; // off screen: no drawing, no zones
            }
            let e = &self.entries[i];
            let sel = self.is_selected(&e.path);
            let hovered = matches!(self.hover, Some(Ctl::Row(r) | Ctl::Check(r)) if r == i);
            if sel {
                round_rect(dc, &rc, self.s(6), mix(t.bg, t.accent, if t.dark { 0.18 } else { 0.10 }));
            } else if hovered {
                round_rect(dc, &rc, self.s(6), mix(t.bg, t.selection, 0.8));
            }
            let cy = (rc.top + rc.bottom) / 2;
            let mut x = rc.left + self.s(12);
            // Tick box (or a lock for things that can't be deleted from here).
            let bw = self.s(18);
            let cb = RECT { left: x, top: cy - bw / 2, right: x + bw, bottom: cy - bw / 2 + bw };
            if e.lock.is_some() {
                text(dc, "\u{E72E}", &cb, self.fonts.glyph_small, mix(t.subtext, t.bg, 0.35), DT_CENTER);
            } else if e.checkable {
                if sel {
                    round_rect(dc, &cb, self.s(4), t.accent);
                    text(dc, "\u{E73E}", &cb, self.fonts.glyph_small, WHITE, DT_CENTER);
                } else {
                    let edge = if hovered { t.text } else { mix(t.subtext, t.bg, 0.2) };
                    bordered_round_rect(dc, &cb, self.s(4), self.s(1).max(1) + 1, mix(t.bg, t.card, 0.5), edge);
                    round_rect(dc, &draw::inset(&cb, self.s(2)), self.s(2), mix(t.bg, t.card, 0.5));
                }
            }
            x = cb.right + self.s(14);
            let tile_bg = mix(t.bg, t.text, if t.dark { 0.10 } else { 0.07 });
            let tr = self.tile(dc, x, cy, self.s(32), e.glyph, tile_bg, t.text);
            x = tr.right + self.s(14);

            // Right: size, then a bar.
            let size_w = self.s(78);
            let sr = RECT { left: rc.right - self.s(14) - size_w, top: rc.top, right: rc.right - self.s(14), bottom: rc.bottom };
            text(dc, &size_label(e.size), &sr, self.fonts.label, t.text, DT_RIGHT);
            let bar_w = self.s(130).min((rc.right - x) / 4);
            let br = RECT { left: sr.left - self.s(16) - bar_w, top: cy - self.s(3), right: sr.left - self.s(16), bottom: cy + self.s(3) };
            if bar_w > self.s(40) {
                round_rect(dc, &br, self.s(3), mix(t.bg, t.text, 0.10));
                let fw = ((bar_w as f32) * e.frac.clamp(0.0, 1.0)).round() as i32;
                if fw > 0 {
                    let col = e.cat.map_or(t.accent, |c| cat_color(c, &t));
                    round_rect(dc, &RECT { right: br.left + fw.max(self.s(3)), ..br }, self.s(3), col);
                }
            }
            let tx_right = if bar_w > self.s(40) { br.left } else { sr.left } - self.s(16);
            let title_rc = RECT { left: x, top: cy - self.s(19), right: tx_right, bottom: cy + self.s(1) };
            text(dc, &e.title, &title_rc, self.fonts.label, t.text, DT_LEFT | DT_END_ELLIPSIS);
            let sub = e.lock.filter(|_| hovered).map_or(e.sub.clone(), |why| format!("Can't delete here: {why}"));
            let sub_rc = RECT { left: x, top: cy + self.s(1), right: tx_right, bottom: cy + self.s(19) };
            text(dc, &sub, &sub_rc, self.fonts.small, t.subtext, DT_LEFT | DT_END_ELLIPSIS);

            self.zones.push((rc, Ctl::Row(i)));
            if e.checkable && e.lock.is_none() {
                self.zones.push((draw::inflate(&cb, self.s(8)), Ctl::Check(i)));
            }
        }
        y
    }

    fn entry_for_dir(&self, d: usize, id: u32, title: String, sub: String, max: u64) -> Entry {
        let scan = self.drives[d].scan.as_ref().unwrap();
        let path = scan.path(id);
        let size = scan.dir(id).size;
        Entry {
            title,
            sub,
            lock: crate::storage::protected(&path),
            frac: size as f32 / max.max(1) as f32,
            glyph: '\u{E8B7}',
            drive: d,
            open: Some(id),
            cat: None,
            checkable: true,
            path,
            size,
        }
    }

    // ----- Overview -------------------------------------------------------------

    fn draw_overview(&mut self, dc: HDC, x0: i32, x1: i32, y: i32) -> i32 {
        let t = self.theme;
        let used: u64 = self.drives.iter().map(|d| d.drive.used()).sum();
        let total: u64 = self.drives.iter().map(|d| d.drive.total).sum();
        let scanning = self.drives.iter().filter(|d| d.scanning).count();
        let mut detail = format!("{} · {} used of {}", plural(self.drives.len() as u64, "drive"), size_label(used), size_label(total));
        if scanning > 0 {
            detail.push_str(" · scanning…");
        } else if let Some(f) = self.drives.iter().filter_map(|d| d.scan.as_ref()).map(|s| s.finished).min() {
            detail.push_str(&format!(" · scanned {}", crate::util::ago(crate::util::now_unix() - f.elapsed().as_secs()).replace("now", "just now")));
        }
        let mut y = self.heading(dc, x0, x1, y, "Storage", &detail);
        if scanning == 0 {
            self.button(dc, x1, y - self.s(56), "Rescan", Ctl::Rescan, false);
        }

        for i in 0..self.drives.len() {
            y = self.draw_drive_card(dc, x0, x1, y, i) + self.s(10);
        }

        // Places to free space.
        let tips = self.tips();
        if !tips.is_empty() {
            y = self.section(dc, x0, x1, y + self.s(14), "FREE UP SPACE");
            for (glyph, title, desc, size, button, tip) in tips {
                let ctl = Ctl::Tip(tip);
                let rc = self.card(dc, x0, x1, y, self.s(66), false);
                let cy = (rc.top + rc.bottom) / 2;
                let tr = self.tile(dc, rc.left + self.s(18), cy, self.s(32), glyph, t.accent, WHITE);
                let bl = self.button(dc, rc.right - self.s(16), cy, button, ctl, false);
                let sw = text_width(dc, &size, self.fonts.big);
                let sr = RECT { left: bl - self.s(20) - sw, top: rc.top, right: bl - self.s(20), bottom: rc.bottom };
                text(dc, &size, &sr, self.fonts.big, t.text, DT_RIGHT);
                let lx = tr.right + self.s(14);
                text(dc, &title, &RECT { left: lx, top: cy - self.s(20), right: sr.left - self.s(16), bottom: cy }, self.fonts.label, t.text, DT_LEFT | DT_END_ELLIPSIS);
                text(dc, &desc, &RECT { left: lx, top: cy + self.s(1), right: sr.left - self.s(16), bottom: cy + self.s(19) }, self.fonts.small, t.subtext, DT_LEFT | DT_END_ELLIPSIS);
                y = rc.bottom + self.s(6);
            }
        }

        // The biggest folders across drives.
        let mut folders: Vec<(usize, u32, u64)> = Vec::new();
        for (d, ds) in self.drives.iter().enumerate() {
            if let Some(s) = &ds.scan {
                folders.extend(ds.insights.folders.iter().map(|&k| (d, k, s.dir(k).size)));
            }
        }
        folders.sort_by(|a, b| b.2.cmp(&a.2));
        folders.truncate(10);
        if let Some(max) = folders.first().map(|f| f.2) {
            y = self.section(dc, x0, x1, y + self.s(14), "BIGGEST FOLDERS");
            let rows: Vec<Entry> = folders
                .into_iter()
                .map(|(d, k, _)| {
                    let s = self.drives[d].scan.as_ref().unwrap();
                    let sub = format!("{} · {}", crate::files::display_dir(&s.path(k).join("x")), plural(s.dir(k).files as u64, "file"));
                    let mut e = self.entry_for_dir(d, k, s.name(k).to_string(), sub, max);
                    e.checkable = false;
                    e.lock = None;
                    e
                })
                .collect();
            y = self.draw_rows(dc, x0, x1, y, rows);
        }
        y
    }

    /// (glyph, title, description, size, button, action) for each place
    /// worth clearing, biggest first.
    fn tips(&self) -> Vec<(char, String, String, String, &'static str, Tip)> {
        const MIN: u64 = 200 << 20;
        let mut out: Vec<(u64, char, String, String, &'static str, Tip)> = Vec::new();
        let (bin, items) = self.drives.iter().fold((0u64, 0u64), |a, d| (a.0 + d.bin.0, a.1 + d.bin.1));
        if bin >= 1 << 20 {
            out.push((bin, '\u{E74D}', "Recycle Bin".into(), format!("{}; deleted files still take space until it's emptied", plural(items, "item")), "Empty", Tip::RecycleBin));
        }
        let mut caches = 0u64;
        let mut big = 0u64;
        for (d, ds) in self.drives.iter().enumerate() {
            let Some(s) = &ds.scan else { continue };
            if let Some(k) = ds.insights.downloads.filter(|&k| s.dir(k).size >= MIN) {
                out.push((s.dir(k).size, '\u{E896}', "Downloads".into(), "Installers, archives and disk images pile up here".into(), "Review", Tip::Open(d, k)));
            }
            if let Some(k) = ds.insights.temp.filter(|&k| s.dir(k).size >= MIN) {
                out.push((s.dir(k).size, '\u{E823}', "Temporary files".into(), "Left behind by installers and apps; files in use are skipped".into(), "Review", Tip::Open(d, k)));
            }
            caches += ds.insights.caches.iter().map(|&k| s.dir(k).size).sum::<u64>();
            big += s.big.iter().filter(|b| b.size >= 1 << 30 && user_file(s, b)).map(|b| b.size).sum::<u64>();
        }
        if caches >= MIN {
            out.push((caches, '\u{E7B8}', "App caches".into(), "Apps like Spotify and browsers rebuild these as needed".into(), "Review", Tip::Caches));
        }
        if big >= MIN {
            out.push((big, '\u{E8A5}', "Files over 1 GB".into(), "Videos, disk images and backups outside games and apps".into(), "Review", Tip::LargeFiles));
        }
        out.sort_by(|a, b| b.0.cmp(&a.0));
        out.into_iter().map(|(size, g, title, desc, b, tip)| (g, title, desc, size_label(size), b, tip)).collect()
    }

    fn draw_drive_card(&mut self, dc: HDC, x0: i32, x1: i32, y: i32, i: usize) -> i32 {
        let t = self.theme;
        let ds = &self.drives[i];
        let d = ds.drive.clone();
        let ctl = Ctl::Drive(i);
        let pad = self.s(20);
        let inner = (x0 + pad, x1 - pad);

        // The legend decides the card's height: lay it out first.
        let mut segs: Vec<(Cat, u64)> = Vec::new();
        if let Some(s) = &ds.scan {
            let known: u64 = Cat::ALL.iter().filter(|&&c| c != Cat::Other).map(|&c| s.cats[c as usize]).sum();
            for c in Cat::ALL {
                let v = if c == Cat::Other { d.used().saturating_sub(known) } else { s.cats[c as usize] };
                segs.push((c, v));
            }
        }
        let chip_h = self.s(22);
        let mut chips: Vec<(i32, i32, Cat, String)> = Vec::new(); // (x, line, cat, label)
        let (mut cx, mut line) = (inner.0, 0);
        for &(c, v) in &segs {
            if v == 0 || (v as f64) < d.used() as f64 * 0.004 {
                continue;
            }
            let label = format!("{} {}", c.name(), size_label(v));
            let w = self.s(16) + text_width(dc, &label, self.fonts.small) + self.s(22);
            if cx + w > inner.1 && cx > inner.0 {
                cx = inner.0;
                line += 1;
            }
            chips.push((cx, line, c, label));
            cx += w;
        }
        let lines = if ds.scan.is_some() { line + 1 } else { 1 };
        let h = self.s(100) + lines * chip_h;
        let rc = self.card(dc, x0, x1, y, h, self.hover == Some(ctl));
        self.zones.push((rc, ctl));

        // Name and free space.
        let ty = rc.top + self.s(16);
        let tr = self.tile(dc, inner.0, ty + self.s(14), self.s(28), '\u{EDA2}', mix(t.bg, t.text, 0.10), t.text);
        text(dc, &d.title(), &RECT { left: tr.right + self.s(12), top: ty, right: inner.1, bottom: ty + self.s(28) }, self.fonts.big, t.text, DT_LEFT | DT_END_ELLIPSIS);
        let free = format!("{} free of {}", size_label(d.free), size_label(d.total));
        text(dc, &free, &RECT { left: inner.0, top: ty, right: inner.1, bottom: ty + self.s(28) }, self.fonts.label, t.subtext, DT_RIGHT);

        // The bar: each category's share of the whole drive, then free space.
        let bar = RECT { left: inner.0, top: rc.top + self.s(58), right: inner.1, bottom: rc.top + self.s(72) };
        round_rect(dc, &bar, self.s(4), mix(t.card, t.text, 0.08));
        let bw = (bar.right - bar.left) as f64;
        let gap = self.s(2);
        let mut x = bar.left as f64;
        if segs.is_empty() {
            let w = bw * d.used() as f64 / d.total.max(1) as f64;
            round_rect(dc, &RECT { right: bar.left + w as i32, ..bar }, self.s(4), mix(t.card, t.accent, 0.55));
        }
        for &(c, v) in &segs {
            let w = bw * v as f64 / d.total.max(1) as f64;
            let (l, r) = (x.round() as i32, (x + w).round() as i32);
            if r - l >= 1 {
                let seg = RECT { left: l, top: bar.top, right: (r - gap).max(l + 1), bottom: bar.bottom };
                round_rect(dc, &seg, self.s(2), cat_color(c, &t));
            }
            x += w;
        }

        // Legend, or progress while scanning.
        let ly = bar.bottom + self.s(12);
        if ds.scan.is_some() {
            for (cx, line, c, label) in chips {
                let top = ly + line * chip_h;
                let sw = self.s(10);
                let sy = top + (chip_h - sw) / 2;
                round_rect(dc, &RECT { left: cx, top: sy, right: cx + sw, bottom: sy + sw }, self.s(2), cat_color(c, &t));
                let (name, value) = label.split_at(c.name().len());
                let nw = text_width(dc, name, self.fonts.small);
                text(dc, name, &RECT { left: cx + self.s(16), top, right: cx + self.s(16) + nw + 2, bottom: top + chip_h }, self.fonts.small, t.text, DT_LEFT);
                text(dc, value, &RECT { left: cx + self.s(16) + nw, top, right: inner.1, bottom: top + chip_h }, self.fonts.small, t.subtext, DT_LEFT);
            }
        } else {
            let p = &ds.progress;
            let msg = if ds.scanning {
                format!(
                    "Scanning… {} · {}",
                    plural(p.files.load(Ordering::Relaxed), "file"),
                    size_label(p.bytes.load(Ordering::Relaxed))
                )
            } else {
                "Couldn't scan this drive".into()
            };
            text(dc, &msg, &RECT { left: inner.0, top: ly, right: inner.1, bottom: ly + chip_h }, self.fonts.small, t.subtext, DT_LEFT);
        }
        rc.bottom
    }

    // ----- Folders --------------------------------------------------------------

    fn draw_folders(&mut self, dc: HDC, x0: i32, x1: i32, y: i32) -> i32 {
        let t = self.theme;
        if self.at.is_none() && !self.drives.is_empty() {
            self.at = Some((0, 0));
        }
        let Some((d, id)) = self.at else { return self.empty(dc, x0, x1, y, "No drives found") };
        let Some(scan) = self.drives[d].scan.as_ref() else {
            let title = self.drives[d].drive.title();
            let y = self.heading(dc, x0, x1, y, &title, "Scanning this drive…");
            return self.empty(dc, x0, x1, y, "Folders appear here when the scan finishes (usually a few seconds)");
        };
        // Breadcrumb: drive › folder › folder (the last is the page title).
        let mut chain = vec![id];
        while let Some(&c) = chain.last().filter(|&&c| scan.dir(c).parent != u32::MAX) {
            chain.push(scan.dir(c).parent);
        }
        chain.reverse();
        let title = if id == 0 { scan.drive.title() } else { scan.name(id).to_string() };
        let dir = *scan.dir(id);
        let detail = format!("{} · {}", size_label(dir.size), plural(dir.files as u64, "file"));
        let crumbs: Vec<(u32, String)> =
            chain.iter().take(chain.len() - 1).map(|&c| (c, if c == 0 { format!("{}:", scan.drive.letter) } else { scan.name(c).to_string() })).collect();
        let mut cy = y;
        if !crumbs.is_empty() {
            let mut x = x0;
            for (c, name) in crumbs {
                let w = text_width(dc, &name, self.fonts.small) + self.s(8);
                let rc = RECT { left: x - self.s(4), top: cy, right: x + w, bottom: cy + self.s(20) };
                let ctl = Ctl::Crumb(d, c);
                text(dc, &name, &RECT { left: x, ..rc }, self.fonts.small, if self.hover == Some(ctl) { t.accent } else { t.subtext }, DT_LEFT);
                self.zones.push((rc, ctl));
                x += w;
                text(dc, "\u{E76C}", &RECT { left: x, top: cy, right: x + self.s(14), bottom: cy + self.s(20) }, self.fonts.glyph_small, t.subtext, DT_CENTER);
                x += self.s(18);
                if x > x1 - self.s(80) {
                    break;
                }
            }
            cy += self.s(20);
        }
        let mut y = self.heading(dc, x0, x1, cy, &title, &detail);
        if dir.denied {
            y = self.empty(dc, x0, x1, y, "Windows didn't let SIGMA5 look inside this folder");
        }

        self.ensure_listing();
        let scan = self.drives[d].scan.as_ref().unwrap();
        let max = self.listing.first().map_or(1, |c| c.size);
        let folder_cat = scan.cat(id);
        let rows: Vec<Entry> = self
            .listing
            .iter()
            .map(|c| {
                let sub = if c.is_dir {
                    plural(c.files as u64, "file")
                } else {
                    let a = age(c.mtime);
                    if a.is_empty() { kind_label(&c.name) } else { format!("{} · {a}", kind_label(&c.name)) }
                };
                Entry {
                    title: c.name.clone(),
                    sub,
                    lock: crate::storage::protected(&c.path),
                    frac: c.size as f32 / max.max(1) as f32,
                    glyph: crate::files::glyph_for(&c.path, c.is_dir),
                    drive: d,
                    open: c.dir,
                    cat: if c.is_dir { c.dir.and_then(|k| scan.cat(k)) } else { Some(folder_cat.unwrap_or_else(|| Cat::of_file(&c.name))) },
                    checkable: true,
                    path: c.path.clone(),
                    size: c.size,
                }
            })
            .collect();
        if rows.is_empty() && !dir.denied {
            return self.empty(dc, x0, x1, y, "This folder is empty");
        }
        let y = self.draw_rows(dc, x0, x1, y, rows);
        if self.listing.len() >= MAX_FILES {
            let msg = format!("Showing the {MAX_FILES} biggest files");
            text(dc, &msg, &RECT { left: x0, top: y + self.s(6), right: x1, bottom: y + self.s(26) }, self.fonts.small, t.subtext, DT_CENTER);
            return y + self.s(26);
        }
        y
    }

    // ----- Large Files ----------------------------------------------------------

    fn draw_large(&mut self, dc: HDC, x0: i32, x1: i32, y: i32) -> i32 {
        let t = self.theme;
        let mut files: Vec<(usize, &crate::storage::BigFile)> = Vec::new();
        for (d, ds) in self.drives.iter().enumerate() {
            if let Some(s) = &ds.scan {
                files.extend(s.big.iter().filter(|b| user_file(s, b)).map(|b| (d, b)));
            }
        }
        files.sort_by(|a, b| b.1.size.cmp(&a.1.size));
        let total: u64 = files.iter().map(|f| f.1.size).sum();
        let detail = format!("Your biggest files outside games, apps and Windows · {} in {}", size_label(total), plural(files.len() as u64, "file"));
        let mut y = self.heading(dc, x0, x1, y, "Large Files", &detail);

        // Filters.
        let opts: [(&str, Option<Cat>); 6] = [
            ("All", None),
            ("Videos & Music", Some(Cat::Media)),
            ("Pictures", Some(Cat::Pictures)),
            ("Documents", Some(Cat::Documents)),
            ("App Data", Some(Cat::AppData)),
            ("Other", Some(Cat::Other)),
        ];
        let mut x = x0;
        for (label, c) in opts {
            let ctl = Ctl::Filter(c);
            let w = text_width(dc, label, self.fonts.label) + self.s(26);
            let rc = RECT { left: x, top: y - self.s(6), right: x + w, bottom: y + self.s(26) };
            let on = self.filter == c;
            let bg = if on { t.seg_selected } else if self.hover == Some(ctl) { t.hover } else { t.kbd_bg };
            round_rect(dc, &rc, self.s(6), bg);
            text(dc, label, &rc, self.fonts.label, if on { t.text } else { t.subtext }, DT_CENTER);
            self.zones.push((rc, ctl));
            x = rc.right + self.s(6);
        }
        y += self.s(40);

        let filter = self.filter;
        let rows: Vec<Entry> = {
            let shown: Vec<&(usize, &crate::storage::BigFile)> = files.iter().filter(|(_, b)| filter.is_none_or(|c| b.cat == c)).take(MAX_BIG).collect();
            let max = shown.first().map_or(1, |f| f.1.size);
            shown
                .into_iter()
                .map(|&(d, b)| {
                    let s = self.drives[d].scan.as_ref().unwrap();
                    let path = s.big_path(b);
                    let a = age(b.mtime);
                    Entry {
                        title: b.name.clone(),
                        sub: if a.is_empty() { crate::files::display_dir(&path) } else { format!("{} · {a}", crate::files::display_dir(&path)) },
                        lock: crate::storage::protected(&path),
                        frac: b.size as f32 / max as f32,
                        glyph: crate::files::glyph_for(&path, false),
                        drive: d,
                        open: None,
                        cat: Some(b.cat),
                        checkable: true,
                        path,
                        size: b.size,
                    }
                })
                .collect()
        };
        if rows.is_empty() {
            let msg = if self.drives.iter().any(|d| d.scanning) { "Scanning your drives…" } else { "No large files here" };
            return self.empty(dc, x0, x1, y, msg);
        }
        self.draw_rows(dc, x0, x1, y, rows)
    }

    // ----- Apps & Games ---------------------------------------------------------

    fn draw_apps(&mut self, dc: HDC, x0: i32, x1: i32, y: i32) -> i32 {
        let t = self.theme;
        let mut y = self.heading(dc, x0, x1, y, "Apps & Games", "What apps keep in AppData, and the games you have installed");
        if self.drives.iter().all(|d| d.scan.is_none()) {
            return self.empty(dc, x0, x1, y, "Scanning your drives…");
        }
        let home = std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_default();
        let appdata = home.join("AppData");
        let mut caches = Vec::new();
        let mut apps = Vec::new();
        let mut games = Vec::new();
        for (d, ds) in self.drives.iter().enumerate() {
            let Some(s) = &ds.scan else { continue };
            caches.extend(ds.insights.caches.iter().map(|&k| (d, k, s.dir(k).size)));
            apps.extend(ds.insights.apps.iter().map(|&k| (d, k, s.dir(k).size)));
            games.extend(ds.insights.games.iter().map(|&k| (d, k, s.dir(k).size)));
        }
        for list in [&mut caches, &mut apps, &mut games] {
            list.sort_by(|a, b| b.2.cmp(&a.2));
        }
        apps.truncate(30);

        // Caches: the app's name, and where inside it.
        if let Some(max) = caches.first().map(|c| c.2) {
            y = self.section(dc, x0, x1, y, "CACHES YOU CAN CLEAR");
            text(
                dc,
                "Apps make these again when they need them, so clearing one is safe, though the app may be slower the first time. Close the app first.",
                &RECT { left: x0 + self.s(2), top: y - self.s(8), right: x1, bottom: y + self.s(12) },
                self.fonts.small,
                t.subtext,
                DT_LEFT | DT_END_ELLIPSIS,
            );
            y += self.s(20);
            let rows: Vec<Entry> = caches
                .iter()
                .map(|&(d, k, _)| {
                    let s = self.drives[d].scan.as_ref().unwrap();
                    let path = s.path(k);
                    let rel = path.strip_prefix(&appdata).map(Path::to_path_buf).unwrap_or_else(|_| path.clone());
                    let parts: Vec<String> = rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
                    // Named after the app: past folders that group many apps ("Packages", "Microsoft").
                    let mut a = 1;
                    while a + 2 < parts.len() && crate::storage::is_group(&parts[a]) {
                        a += 1;
                    }
                    let app = parts.get(a).map(|n| crate::storage::app_name(n)).unwrap_or_default();
                    let sub = parts.iter().map(|p| crate::storage::app_name(p)).collect::<Vec<_>>().join(" › ");
                    let mut e = self.entry_for_dir(d, k, app, sub, max);
                    e.glyph = '\u{E7B8}';
                    e
                })
                .collect();
            y = self.draw_rows(dc, x0, x1, y, rows) + self.s(18);
        }

        if let Some(max) = apps.first().map(|c| c.2) {
            y = self.section(dc, x0, x1, y, "APP DATA");
            let rows: Vec<Entry> = apps
                .iter()
                .map(|&(d, k, _)| {
                    let s = self.drives[d].scan.as_ref().unwrap();
                    let area = s.path(k).strip_prefix(&appdata).ok().and_then(|r| r.components().next()).map_or(String::new(), |c| c.as_os_str().to_string_lossy().into_owned());
                    let sub = format!("AppData › {area} · {}", plural(s.dir(k).files as u64, "file"));
                    let mut e = self.entry_for_dir(d, k, crate::storage::app_name(s.name(k)), sub, max);
                    e.checkable = false; // open it and clear what's inside instead
                    e.lock = None;
                    e.glyph = '\u{E74C}';
                    e
                })
                .collect();
            y = self.draw_rows(dc, x0, x1, y, rows) + self.s(18);
        }

        if let Some(max) = games.first().map(|c| c.2) {
            y = self.section(dc, x0, x1, y, "GAMES");
            let rows: Vec<Entry> = games
                .iter()
                .map(|&(d, k, _)| {
                    let s = self.drives[d].scan.as_ref().unwrap();
                    let path = s.path(k);
                    let lower = path.to_string_lossy().to_ascii_lowercase();
                    let from = if lower.contains("steamapps") {
                        "Steam"
                    } else if lower.contains("xboxgames") {
                        "Xbox"
                    } else if lower.contains("epic games") {
                        "Epic Games"
                    } else if lower.contains("riot games") {
                        "Riot"
                    } else {
                        "Game"
                    };
                    let sub = format!("{from} · {}: · uninstall it from {} to remove it", s.drive.letter, if from == "Game" { "its launcher" } else { from });
                    let mut e = self.entry_for_dir(d, k, s.name(k).to_string(), sub, max);
                    e.checkable = false;
                    e.lock = None;
                    e.cat = Some(Cat::Games);
                    e.glyph = '\u{E7FC}';
                    e
                })
                .collect();
            y = self.draw_rows(dc, x0, x1, y, rows);
        }
        y
    }

    // ----- selection bar --------------------------------------------------------

    fn draw_sel_bar(&mut self, dc: HDC, left: i32, right: i32, top: i32, bottom: i32) {
        let t = self.theme;
        let rc = RECT { left: left + 1, top, right, bottom };
        fill(dc, &rc, t.card);
        fill(dc, &RECT { bottom: top + 1, ..rc }, t.divider);
        let cy = (top + bottom) / 2;
        let x0 = left + self.s(PAD);
        let mut r = right - self.s(PAD);
        let msg = if let Some(b) = &self.busy {
            b.clone()
        } else if !self.selected.is_empty() {
            let n = self.effective().len() as u64;
            r = self.button(dc, r, cy, "Move to Recycle Bin", Ctl::SelTrash, true) - self.s(8);
            if n == 1 {
                r = self.button(dc, r, cy, "Show in Explorer", Ctl::SelReveal, false) - self.s(8);
            }
            r = self.button(dc, r, cy, "Clear", Ctl::SelClear, false) - self.s(8);
            format!("{} ticked · {}", plural(n, "item"), size_label(self.selected_size()))
        } else {
            self.notice.as_ref().map_or(String::new(), |n| n.0.clone())
        };
        text(dc, &msg, &RECT { left: x0, top, right: r - self.s(8), bottom }, self.fonts.label, t.text, DT_LEFT | DT_END_ELLIPSIS);
    }
}

/// A big file worth listing: not part of a game, an installed app or Windows.
fn user_file(s: &Scan, b: &crate::storage::BigFile) -> bool {
    !matches!(b.cat, Cat::Games | Cat::Apps | Cat::System) && !matches!(s.cat(b.dir), Some(Cat::Games | Cat::Apps | Cat::System))
}

/// The right-click menu on a row; returns the command picked (0 if none).
fn row_menu(hwnd: HWND, e: &Entry, can_delete: bool, ticked: bool) -> usize {
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return 0 };
        let add = |id: usize, label: &str, enabled: bool| {
            let w = wide(label);
            let flags = if enabled { MF_STRING } else { MF_STRING | MF_GRAYED };
            let _ = AppendMenuW(menu, flags, id, PCWSTR(w.as_ptr()));
        };
        add(MENU_OPEN, if e.open.is_some() { "Open in Storage" } else { "Open" }, true);
        add(MENU_REVEAL, "Show in Explorer", true);
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        add(MENU_TICK, if ticked { "Untick" } else { "Tick" }, can_delete);
        add(MENU_TRASH, "Move to Recycle Bin", can_delete);
        add(MENU_DELETE, "Delete permanently…", can_delete);
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, pt.x, pt.y, None, hwnd, None);
        let _ = DestroyMenu(menu);
        cmd.0 as usize
    }
}

/// An OK/Cancel question; true for OK.
fn confirm(hwnd: HWND, msg: &str, icon: MESSAGEBOX_STYLE) -> bool {
    let (m, title) = (wide(msg), wide("SIGMA5 Storage"));
    unsafe { MessageBoxW(Some(hwnd), PCWSTR(m.as_ptr()), PCWSTR(title.as_ptr()), MB_OKCANCEL | icon | MB_DEFBUTTON2) == IDOK }
}

// ---------------------------------------------------------------------------
// Window management.

/// Opens the Storage window, or brings it to the front if it's open.
pub fn open() {
    let existing = OPEN.with(|c| c.get());
    unsafe {
        if !existing.is_invalid() && IsWindow(Some(existing)).as_bool() {
            if IsIconic(existing).as_bool() {
                let _ = ShowWindow(existing, SW_RESTORE);
            }
            let _ = SetForegroundWindow(existing);
            return;
        }
        let Some(hwnd) = create(true) else { return };
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
    }
}

/// Creates the window (hidden) and starts scanning.
fn create(scan: bool) -> Option<HWND> {
    unsafe {
        let hinst = GetModuleHandleW(None).ok()?;
        let class = wide(CLASS);
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW | CS_DBLCLKS,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hIcon: tray::load_app_icon(32).unwrap_or_default(),
            hIconSm: tray::load_app_icon(16).unwrap_or_default(),
            lpszClassName: PCWSTR(class.as_ptr()),
            ..Default::default()
        };
        RegisterClassExW(&wc); // fails harmlessly if already registered

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let mon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let (mut dpi, mut dy) = (96u32, 96u32);
        let _ = GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &mut dpi, &mut dy);
        let sc = |v: i32| (v * dpi as i32 + 48) / 96;
        let style = WS_OVERLAPPEDWINDOW;
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(mon, &mut mi);
        let wa = mi.rcWork;
        let mut wr = RECT { left: 0, top: 0, right: sc(CLIENT_W), bottom: sc(CLIENT_H) };
        let _ = AdjustWindowRectExForDpi(&mut wr, style, false, WINDOW_EX_STYLE(0), dpi);
        let ww = (wr.right - wr.left).min(wa.right - wa.left);
        let wh = (wr.bottom - wr.top).min(wa.bottom - wa.top);
        let x = wa.left + ((wa.right - wa.left) - ww) / 2;
        let y = (wa.top + ((wa.bottom - wa.top) - wh) / 2).max(wa.top);

        let title = wide("SIGMA5 Storage");
        let hwnd = CreateWindowExW(WINDOW_EX_STYLE(0), PCWSTR(class.as_ptr()), PCWSTR(title.as_ptr()), style, x, y, ww, wh, None, None, Some(hinst.into()), None).ok()?;
        let cfg = crate::config::ConfigStore::load().config;
        let mut st = Box::new(Storage {
            hwnd,
            dpi,
            theme: theme::resolve(cfg.theme, cfg.accent, &cfg.appearance),
            fonts: Fonts::create(dpi, &cfg.appearance.font),
            page: Page::Overview,
            zones: Vec::new(),
            hover: None,
            pressed: None,
            tracking: false,
            scroll: 0,
            content_h: 0,
            backbuf: BackBuffer::default(),
            logo: None,
            drives: Vec::new(),
            at: None,
            listing: Vec::new(),
            listing_for: None,
            filter: None,
            entries: Vec::new(),
            selected: Vec::new(),
            busy: None,
            notice: None,
            pending: None,
            pending_hover: None,
            view_h: 0,
        });
        st.load_logo();
        st.apply_theme();
        if scan {
            st.start_scans();
        }
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(st) as isize);
        OPEN.with(|c| c.set(hwnd));
        Some(hwnd)
    }
}

fn point(lp: LPARAM) -> (i32, i32) {
    ((lp.0 & 0xFFFF) as i16 as i32, ((lp.0 >> 16) & 0xFFFF) as i16 as i32)
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut Storage;
    if ptr.is_null() {
        return unsafe { DefWindowProcW(hwnd, msg, wp, lp) };
    }
    match msg {
        WM_DESTROY => {
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                let mut st = Box::from_raw(ptr);
                st.destroy();
            }
            OPEN.with(|c| c.set(HWND::default()));
            return LRESULT(0);
        }
        WM_DPICHANGED => {
            unsafe { (*ptr).on_dpi((wp.0 & 0xFFFF) as u32) };
            // SetWindowPos re-enters this proc; state is not borrowed here.
            let r = unsafe { &*(lp.0 as *const RECT) };
            unsafe {
                let _ = SetWindowPos(hwnd, None, r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE);
            }
            return LRESULT(0);
        }
        WM_PENDING => {
            // Dialogs and menus run their own message loops (which paint
            // this window): the state is only borrowed between them.
            let mut next = unsafe { (*ptr).pending.take() };
            while let Some(p) = next.take() {
                match p {
                    Pending::Delete { items, permanent } => {
                        let items = items.unwrap_or_else(|| unsafe { (*ptr).effective() });
                        if items.is_empty() || unsafe { (*ptr).busy.is_some() } {
                            break;
                        }
                        let (msg, icon) = Storage::delete_question(&items, permanent);
                        if confirm(hwnd, &msg, icon) {
                            unsafe { (*ptr).start_delete(items, permanent) };
                        }
                    }
                    Pending::EmptyBin => {
                        let Some(msg) = (unsafe { (*ptr).bin_question() }) else { break };
                        if confirm(hwnd, &msg, MB_ICONWARNING) {
                            unsafe { (*ptr).start_empty_bin() };
                        }
                    }
                    Pending::Menu(i) => {
                        let Some((e, can, sel)) = (unsafe { (*ptr).menu_info(i) }) else { break };
                        let cmd = row_menu(hwnd, &e, can, sel);
                        next = unsafe { (*ptr).on_row_menu(i, e, cmd) };
                    }
                }
            }
            unsafe { (*ptr).invalidate() };
            return LRESULT(0);
        }
        WM_ERASEBKGND => return LRESULT(1),
        _ => {}
    }

    let st = unsafe { &mut *ptr };
    match msg {
        WM_PAINT => {
            st.paint();
            LRESULT(0)
        }
        WM_SIZE => {
            st.invalidate();
            LRESULT(0)
        }
        WM_GETMINMAXINFO => {
            let mmi = unsafe { &mut *(lp.0 as *mut MINMAXINFO) };
            mmi.ptMinTrackSize = POINT { x: st.s(MIN_W), y: st.s(MIN_H) };
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let (x, y) = point(lp);
            st.on_mouse_move(x, y);
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            st.tracking = false;
            if st.hover.take().is_some() {
                st.invalidate();
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            st.on_wheel(((wp.0 >> 16) & 0xFFFF) as u16 as i16 as i32);
            LRESULT(0)
        }
        WM_SETCURSOR => {
            if (lp.0 & 0xFFFF) as u32 == HTCLIENT && st.hover.is_some() {
                unsafe {
                    if let Ok(c) = LoadCursorW(None, IDC_HAND) {
                        SetCursor(Some(c));
                    }
                }
                return LRESULT(1);
            }
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }
        WM_LBUTTONDOWN => {
            let (x, y) = point(lp);
            st.pressed = st.zone_at(x, y);
            unsafe {
                SetCapture(hwnd);
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            unsafe {
                let _ = ReleaseCapture();
            }
            let (x, y) = point(lp);
            let hit = st.zone_at(x, y);
            if let Some(c) = hit.filter(|_| hit == st.pressed.take()) {
                st.act(c);
            }
            LRESULT(0)
        }
        WM_LBUTTONDBLCLK => {
            // Double-clicking a file opens it.
            let (x, y) = point(lp);
            if let Some(Ctl::Row(i)) = st.zone_at(x, y) {
                if let Some(e) = st.entries.get(i).filter(|e| e.open.is_none()) {
                    crate::launch::open_file(&e.path);
                }
            }
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            let (x, y) = point(lp);
            if let Some(Ctl::Row(i) | Ctl::Check(i)) = st.zone_at(x, y) {
                st.post_pending(Pending::Menu(i));
            }
            LRESULT(0)
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            if st.on_key(VIRTUAL_KEY(wp.0 as u16)) {
                LRESULT(0)
            } else {
                unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
            }
        }
        WM_SCANNED => {
            let b = unsafe { Box::from_raw(lp.0 as *mut (u32, Option<Scan>)) };
            let (generation, scan) = *b;
            st.on_scanned(wp.0, generation, scan);
            LRESULT(0)
        }
        WM_DELETED => {
            let b = unsafe { Box::from_raw(lp.0 as *mut Deleted) };
            st.on_deleted(*b);
            LRESULT(0)
        }
        WM_BIN_EMPTIED => {
            st.on_bin_emptied();
            LRESULT(0)
        }
        WM_TIMER if wp.0 == TICK_TIMER => {
            st.on_tick();
            LRESULT(0)
        }
        WM_TIMER if wp.0 == NOTICE_TIMER => {
            unsafe {
                let _ = KillTimer(Some(hwnd), NOTICE_TIMER);
            }
            st.notice = None;
            st.invalidate();
            LRESULT(0)
        }
        WM_SETTINGCHANGE | WM_THEMECHANGED => {
            st.apply_theme();
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

#[cfg(test)]
mod snapshots {
    use super::*;

    /// Scans the real drives (read-only) and renders every page off-screen
    /// on a private desktop:
    /// `SIGMA5_SNAP_DIR=<dir> cargo test --release storage_snapshots -- --ignored`
    #[test]
    #[ignore]
    fn storage_snapshots() {
        let Ok(dir) = std::env::var("SIGMA5_SNAP_DIR") else { return };
        #[link(name = "user32")]
        unsafe extern "system" {
            fn CreateDesktopW(name: PCWSTR, dev: PCWSTR, mode: *const core::ffi::c_void, flags: u32, access: u32, sa: *const core::ffi::c_void) -> isize;
            fn SetThreadDesktop(desk: isize) -> i32;
        }
        crate::ui::set_headless();
        std::thread::spawn(move || unsafe {
            let desk = CreateDesktopW(windows::core::w!("SIGMA5.StorageSnap"), PCWSTR::null(), std::ptr::null(), 0, 0x1000_0000, std::ptr::null());
            assert!(desk != 0 && SetThreadDesktop(desk) != 0);
            let hwnd = create(true).unwrap();
            let st = &mut *(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Storage);
            // Pump messages until every drive is scanned.
            let t0 = Instant::now();
            while st.drives.iter().any(|d| d.scanning) && t0.elapsed() < Duration::from_secs(120) {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let home = PathBuf::from(std::env::var_os("USERPROFILE").unwrap());
            let downloads = st.drives.iter().enumerate().find_map(|(i, d)| d.scan.as_ref()?.find(&home.join("Downloads")).map(|k| (i, k)));
            let (w, h) = (st.s(CLIENT_W), st.s(2400));
            let shots: Vec<(&str, Page, Option<(usize, u32)>, usize)> = vec![
                ("overview", Page::Overview, None, 0),
                ("folders-root", Page::Folders, Some((0, 0)), 0),
                ("folders-downloads", Page::Folders, downloads, 2),
                ("large", Page::LargeFiles, None, 1),
                ("apps", Page::Apps, None, 0),
            ];
            for (name, page, at, tick) in shots {
                st.page = page;
                st.scroll = 0;
                if at.is_some() {
                    st.at = at;
                }
                st.selected.clear();
                for pass in 0..2 {
                    let dc = CreateCompatibleDC(None);
                    let info = BITMAPINFO {
                        bmiHeader: BITMAPINFOHEADER { biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32, biWidth: w, biHeight: -h, biPlanes: 1, biBitCount: 32, ..Default::default() },
                        ..Default::default()
                    };
                    let mut bits = std::ptr::null_mut();
                    let bmp = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0).unwrap();
                    let old = SelectObject(dc, bmp.into());
                    SetBkMode(dc, TRANSPARENT);
                    st.render(dc, w, h);
                    let _ = GdiFlush();
                    if pass == 1 {
                        let used = st.content_h.clamp(st.s(CLIENT_H), h);
                        let px = std::slice::from_raw_parts(bits as *const u32, (w * used) as usize);
                        crate::ui::draw::write_png(&format!("{dir}/storage-{name}.png"), px, w as usize, used as usize, 1);
                    }
                    SelectObject(dc, old);
                    let _ = DeleteObject(bmp.into());
                    let _ = DeleteDC(dc);
                    // Tick a few rows on the second pass to show the selection bar.
                    if pass == 0 {
                        for i in 0..st.entries.len().min(tick) {
                            st.toggle(i);
                        }
                    }
                }
            }
            let _ = DestroyWindow(hwnd);
        })
        .join()
        .unwrap();
    }
}
