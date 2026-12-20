//! The Power window: one place for the battery, Windows' power plans and
//! modes, processor and energy-saver settings, the display's refresh rate,
//! and what every program is using (a power user's Task Manager).
//!
//! Like Storage and Settings, a normal top-level window drawn with the
//! launcher's GDI primitives, created on demand and destroyed when closed.
//! Everything is re-read every two seconds while it's open, so changes made
//! elsewhere (Windows Settings, Fn+Q, Lenovo's apps) show up here too.

use std::cell::Cell;
use std::time::Instant;

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VIRTUAL_KEY, VK_ESCAPE};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::PCWSTR;

use super::draw::{self, BackBuffer, DISPLAY_FACES, ICON_FACES, UI_FACES, bordered_round_rect, contains, fill, mix, round_rect, text, text_width};
use super::theme::{self, Theme, WHITE};
use super::tray;
use crate::drives::size_label;
use crate::power::{self, Battery, Display, Mode, Plan, Proc, Profile, Setting, refresh_choices};
use crate::util::wide;

const CLASS: &str = "SIGMA5.System";

// Layout, in logical pixels.
const CLIENT_W: i32 = 1000;
const CLIENT_H: i32 = 720;
const MIN_W: i32 = 820;
const MIN_H: i32 = 520;
const SIDEBAR_W: i32 = 212;
const PAD: i32 = 32;
const ROW_H: i32 = 60;
const PROC_H: i32 = 44;
const CARD_R: i32 = 8;

/// Re-reads everything while open.
const REFRESH_TIMER: usize = 1;
const REFRESH_MS: u32 = 2000;
const NOTICE_TIMER: usize = 2;
/// Top bar readings (CPU, GPU, temperatures): LPARAM = Box<Snapshot>.
const WM_SYSINFO: u32 = WM_APP + 300;
/// Run `pending` (dialogs and menus, shown without holding the state).
const WM_PENDING: u32 = WM_APP + 301;
/// Lenovo state from the admin helper: LPARAM = Box<LenovoReply>.
const WM_LENOVO: u32 = WM_APP + 302;
/// The admin helper started (or didn't): LPARAM = Box<Result<(), String>>.
const WM_HELPER: u32 = WM_APP + 303;

/// What a Lenovo request came back with: an error from a change, and the state after it.
struct LenovoReply {
    set_error: Option<String>,
    state: Result<crate::elevated::Lenovo, String>,
}

/// Legion modes offered, with Lenovo's values for them.
const LEGION_MODES: [(&str, i32); 3] = [("Quiet", 1), ("Balanced", 2), ("Performance", 3)];
/// GPU modes, with Lenovo's values.
const GPU_MODES: [(&str, i32); 3] = [("Hybrid", 0), ("Integrated only", 1), ("Auto", 2)];

thread_local! {
    static OPEN: Cell<HWND> = const { Cell::new(HWND(std::ptr::null_mut())) };
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Page {
    Overview,
    Processes,
    Colour,
}

impl Page {
    const ALL: [Page; 3] = [Page::Overview, Page::Processes, Page::Colour];
    fn title(self) -> &'static str {
        match self {
            Page::Overview => "Power",
            Page::Processes => "Processes",
            Page::Colour => "Colour",
        }
    }
    fn glyph(self) -> char {
        match self {
            Page::Overview => '\u{E945}',
            Page::Processes => '\u{E9D9}',
            Page::Colour => '\u{E790}',
        }
    }
}

/// Every colour people can see: the CIE 1931 spectral locus, 380–700 nm.
const LOCUS: [(f32, f32); 34] = [
    (0.1741, 0.0050), (0.1738, 0.0049), (0.1733, 0.0048), (0.1726, 0.0048), (0.1714, 0.0051), (0.1689, 0.0069),
    (0.1644, 0.0109), (0.1566, 0.0177), (0.1440, 0.0297), (0.1241, 0.0578), (0.0913, 0.1327), (0.0454, 0.2950),
    (0.0082, 0.5384), (0.0039, 0.6548), (0.0139, 0.7502), (0.0743, 0.8338), (0.1547, 0.8059), (0.2296, 0.7543),
    (0.3016, 0.6923), (0.3731, 0.6245), (0.4441, 0.5547), (0.5125, 0.4866), (0.5752, 0.4242), (0.6270, 0.3725),
    (0.6658, 0.3340), (0.6915, 0.3083), (0.7079, 0.2920), (0.7190, 0.2809), (0.7260, 0.2740), (0.7300, 0.2700),
    (0.7320, 0.2680), (0.7334, 0.2666), (0.7344, 0.2656), (0.7347, 0.2653),
];

/// One colour per screen on the chart: the categorical palette's first
/// slots, in a fixed order that stays distinct for colour-blind readers.
fn series_color(i: usize, t: &Theme) -> COLORREF {
    const LIGHT: [u32; 4] = [0x2a78d6, 0xeb6834, 0x1baf7a, 0x6250d6];
    const DARK: [u32; 4] = [0x3987e5, 0xd95926, 0x199e70, 0x9085e9];
    let v = if t.dark { DARK[i % 4] } else { LIGHT[i % 4] };
    super::theme::rgb((v >> 16) as u8, (v >> 8) as u8, v as u8)
}

/// Lines through `pts`, solid or dotted (dotted lines are 1 px).
fn polyline(dc: HDC, pts: &[POINT], color: COLORREF, width: i32, dotted: bool) {
    unsafe {
        let pen = CreatePen(if dotted { PS_DOT } else { PS_SOLID }, if dotted { 1 } else { width.max(1) }, color);
        let old = SelectObject(dc, pen.into());
        SetBkMode(dc, TRANSPARENT);
        let _ = Polyline(dc, pts);
        SelectObject(dc, old);
        let _ = DeleteObject(pen.into());
    }
}

fn profile_glyph(p: Profile) -> char {
    match p {
        Profile::Saver => '\u{EC0A}',
        Profile::Balanced => '\u{E9F5}',
        Profile::Full => '\u{E945}',
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Sort {
    Cpu,
    Gpu,
    Mem,
    Io,
    Name,
}

/// Clickable things; zones are rebuilt on every paint.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Ctl {
    Nav(Page),
    Profile(Profile),
    Plan(usize),
    Mode(Mode),
    /// A setting: (which, plugged in, value).
    Set(SettingId, bool, u32),
    /// A display (index into `displays`) and a rate.
    Refresh(usize, u32),
    Sort(Sort),
    /// A process row (index into `procs`).
    Proc(usize),
    AllProcs,
    /// Pick a colour profile for screen i.
    ProfileMenu(usize),
    /// Auto colour management for screen i, on or off.
    Acm(usize, bool),
    /// Start the admin helper for Lenovo's controls.
    Unlock,
    /// The profile switched to automatically when plugged in (true) or on battery.
    Auto(bool, Option<Profile>),
    /// Lenovo's Legion mode (fan mode value).
    Legion(i32),
    /// Lenovo's GPU mode.
    Gpu(i32),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SettingId {
    Boost,
    MaxState,
    SaverAt,
}

impl SettingId {
    fn setting(self) -> Setting {
        match self {
            SettingId::Boost => power::BOOST,
            SettingId::MaxState => power::MAX_STATE,
            SettingId::SaverAt => power::SAVER_AT,
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Pending {
    Menu(usize),
    ProfileMenu(usize),
}

struct Fonts {
    title: HFONT,
    hero: HFONT,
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
            hero: draw::font(s(40), 600, &display),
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
        draw::delete_fonts(&[self.title, self.hero, self.big, self.label, self.small, self.kbd, self.glyph, self.glyph_small, self.brand]);
    }
}

/// Everything read from Windows on each refresh.
#[derive(Clone, Debug, Default)]
struct State {
    battery: Option<Battery>,
    plans: Vec<Plan>,
    active: Option<windows::core::GUID>,
    mode: Option<Mode>,
    /// (AC, DC) values of each setting.
    boost: (Option<u32>, Option<u32>),
    max_state: (Option<u32>, Option<u32>),
    saver_at: Option<u32>,
    /// Built-in screen first.
    displays: Vec<Display>,
    /// Profiles switched to automatically: (plugged in, on battery).
    auto: (Option<Profile>, Option<Profile>),
}

impl State {
    fn read() -> Self {
        let both = |s: Setting| (power::read(s, true), power::read(s, false));
        Self {
            battery: power::battery(),
            plans: power::plans(),
            active: power::active_plan(),
            mode: power::mode(),
            boost: both(power::BOOST),
            max_state: both(power::MAX_STATE),
            saver_at: power::read(power::SAVER_AT, false),
            displays: power::displays(),
            auto: {
                let c = crate::config::ConfigStore::load().config;
                (Profile::parse(&c.power_on_ac), Profile::parse(&c.power_on_battery))
            },
        }
    }

    fn get(&self, id: SettingId, ac: bool) -> Option<u32> {
        let (a, d) = match id {
            SettingId::Boost => self.boost,
            SettingId::MaxState => self.max_state,
            SettingId::SaverAt => (self.saver_at, self.saver_at),
        };
        if ac { a } else { d }
    }

    /// The profile the current settings match, if any.
    fn profile(&self) -> Option<Profile> {
        let main = self.displays.first();
        let max_hz = main.and_then(|d| refresh_choices(d).last().copied());
        let hz = main.map(|d| d.hz);
        if self.boost == (Some(0), Some(0)) && self.max_state.1 == Some(99) && self.saver_at == Some(100) {
            return Some(Profile::Saver);
        }
        if hz != max_hz {
            return None;
        }
        if self.boost == (Some(2), Some(2)) && self.active.is_some_and(|a| self.plans.iter().any(|p| p.guid == a && p.name != "Balanced") || self.mode == Some(Mode::Performance)) {
            return Some(Profile::Full);
        }
        (self.boost == (Some(1), Some(1)) && self.active == Some(power::BALANCED) && self.mode == Some(Mode::Balanced)).then_some(Profile::Balanced)
    }
}


struct SystemWindow {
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
    view_h: i32,
    backbuf: BackBuffer,
    logo: Option<HICON>,
    state: State,
    sampler: power::Sampler,
    procs: Vec<Proc>,
    sort: Sort,
    sys: crate::sysinfo::Snapshot,
    sys_sampler: Option<crate::sysinfo::Sampler>,
    notice: Option<(String, Instant)>,
    pending: Option<Pending>,
    /// Lenovo state from the admin helper, and requests in flight.
    lenovo: Option<crate::elevated::Lenovo>,
    /// The Colour page: every screen, and every display profile installed.
    screens: Vec<crate::icc::Screen>,
    profiles: Vec<crate::icc::Profile>,
    lenovo_busy: bool,
    helper_starting: bool,
    helper_error: Option<String>,
}

impl SystemWindow {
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

    fn set_notice(&mut self, msg: impl Into<String>) {
        self.notice = Some((msg.into(), Instant::now() + std::time::Duration::from_secs(5)));
        unsafe {
            SetTimer(Some(self.hwnd), NOTICE_TIMER, 5100, None);
        }
    }

    /// Re-reads Windows' state and samples processes.
    fn refresh(&mut self) {
        if self.page == Page::Colour {
            self.refresh_colour(false);
        }
        self.state = State::read();
        self.procs = self.sampler.sample();
        self.sort_procs();
        if crate::elevated::running() && !self.lenovo_busy {
            self.lenovo_task(None);
        }
        self.invalidate();
    }

    /// Sends `set` (if any) to the admin helper, then reads Lenovo's state,
    /// on a worker thread.
    fn lenovo_task(&mut self, set: Option<String>) {
        self.lenovo_busy = true;
        let hwnd = crate::util::SendHwnd::new(self.hwnd);
        let _ = std::thread::Builder::new().name("sigma5-lenovo".into()).spawn(move || {
            let set_error = set.and_then(|cmd| crate::elevated::request(&cmd).err());
            let reply = LenovoReply { set_error, state: crate::elevated::lenovo() };
            let raw = Box::into_raw(Box::new(reply));
            unsafe {
                if PostMessageW(Some(hwnd.get()), WM_LENOVO, WPARAM(0), LPARAM(raw as isize)).is_err() {
                    drop(Box::from_raw(raw));
                }
            }
        });
    }

    fn on_lenovo(&mut self, r: LenovoReply) {
        self.lenovo_busy = false;
        if let Some(e) = r.set_error {
            self.set_notice(format!("Lenovo: {e}"));
        }
        match r.state {
            Ok(l) => self.lenovo = Some(l),
            Err(e) => {
                self.lenovo = None;
                self.helper_error = Some(e);
            }
        }
        self.invalidate();
    }

    /// Starts the admin helper (Windows asks for admin rights) on a worker thread.
    fn unlock(&mut self) {
        if self.helper_starting || crate::elevated::running() {
            return;
        }
        self.helper_starting = true;
        self.helper_error = None;
        let hwnd = crate::util::SendHwnd::new(self.hwnd);
        let _ = std::thread::Builder::new().name("sigma5-helper".into()).spawn(move || {
            let r = Box::into_raw(Box::new(crate::elevated::start()));
            unsafe {
                if PostMessageW(Some(hwnd.get()), WM_HELPER, WPARAM(0), LPARAM(r as isize)).is_err() {
                    drop(Box::from_raw(r));
                }
            }
        });
    }

    fn on_helper(&mut self, r: Result<(), String>) {
        self.helper_starting = false;
        match r {
            Ok(()) => self.lenovo_task(None),
            Err(e) => self.helper_error = Some(e),
        }
        self.invalidate();
    }

    fn sort_procs(&mut self) {
        match self.sort {
            Sort::Cpu => self.procs.sort_by(|a, b| b.cpu.total_cmp(&a.cpu).then(b.mem.cmp(&a.mem))),
            Sort::Gpu => self.procs.sort_by(|a, b| b.gpu.total_cmp(&a.gpu).then(b.cpu.total_cmp(&a.cpu))),
            Sort::Mem => self.procs.sort_by(|a, b| b.mem.cmp(&a.mem)),
            Sort::Io => self.procs.sort_by(|a, b| b.io.cmp(&a.io).then(b.cpu.total_cmp(&a.cpu))),
            Sort::Name => self.procs.sort_by_key(|p| p.name.to_ascii_lowercase()),
        }
    }

    // ----- actions ----------------------------------------------------------------

    fn apply_profile(&mut self, p: Profile) {
        let ok = power::apply(p);
        // Lenovo's own mode too, when its controls are unlocked.
        if crate::elevated::running() && self.lenovo.is_some_and(|l| l.fan.is_some()) {
            self.lenovo_task(Some(format!("set fan {}", p.legion_mode())));
        }
        self.set_notice(if ok { format!("{} is on", p.name()) } else { format!("{}: some settings couldn't be changed", p.name()) });
        self.refresh();
    }

    fn act(&mut self, ctl: Ctl) {
        match ctl {
            Ctl::Nav(p) => {
                self.page = p;
                self.scroll = 0;
                if p == Page::Colour {
                    self.refresh_colour(true);
                }
            }
            Ctl::Profile(p) => self.apply_profile(p),
            Ctl::Plan(i) => {
                if let Some(p) = self.state.plans.get(i).cloned() {
                    if !power::set_plan(&p.guid) {
                        self.set_notice(format!("Couldn't switch to {}", p.name));
                    }
                }
                self.refresh();
            }
            Ctl::Mode(m) => {
                if !power::set_mode(m) {
                    self.set_notice("Windows didn't accept the power mode");
                }
                self.refresh();
            }
            Ctl::Set(id, ac, v) => {
                if !power::write(id.setting(), ac, v) {
                    self.set_notice("Windows didn't accept that setting");
                }
                self.refresh();
            }
            Ctl::Refresh(i, hz) => {
                if let Some(d) = self.state.displays.get(i) {
                    if !power::set_refresh(&d.device, hz) {
                        self.set_notice(format!("{} didn't accept {hz} Hz", d.name));
                    }
                }
                self.refresh();
            }
            Ctl::Sort(s) => {
                self.sort = s;
                self.sort_procs();
            }
            Ctl::Proc(i) => self.post_pending(Pending::Menu(i)),
            Ctl::Unlock => self.unlock(),
            Ctl::Auto(ac, p) => {
                let mut store = crate::config::ConfigStore::load();
                let v = p.map_or(String::new(), |p| p.as_str().to_string());
                if ac {
                    store.config.power_on_ac = v;
                } else {
                    store.config.power_on_battery = v;
                }
                store.save();
                // The launcher (which does the switching) re-reads its settings.
                unsafe {
                    let class = wide(super::WINDOW_CLASS);
                    if let Ok(launcher) = FindWindowW(PCWSTR(class.as_ptr()), PCWSTR::null()) {
                        let _ = PostMessageW(Some(launcher), super::WM_APP_CONFIG_CHANGED, WPARAM(0), LPARAM(0));
                    }
                }
                // Apply it now if it's for the current power source.
                match p.filter(|_| self.state.battery.as_ref().is_none_or(|b| b.on_ac) == ac) {
                    Some(p) => self.apply_profile(p),
                    None => self.refresh(),
                }
            }
            Ctl::Legion(v) => {
                if let Some(l) = &mut self.lenovo {
                    l.fan = Some(v); // show it straight away
                }
                self.lenovo_task(Some(format!("set fan {v}")));
            }
            Ctl::Gpu(v) => {
                if let Some(l) = &mut self.lenovo {
                    l.igpu = Some(v);
                }
                self.lenovo_task(Some(format!("set igpu {v}")));
            }
            Ctl::ProfileMenu(i) => self.post_pending(Pending::ProfileMenu(i)),
            Ctl::Acm(i, on) => {
                if let Some(s) = self.screens.get(i).cloned() {
                    if let Err(e) = crate::icc::set_acm(&s, on) {
                        self.set_notice(format!("{}: {e}", s.display.name));
                    }
                }
                self.refresh_colour(false);
            }
            Ctl::AllProcs => {
                self.page = Page::Processes;
                self.scroll = 0;
            }
        }
        self.invalidate();
    }

    fn post_pending(&mut self, p: Pending) {
        self.pending = Some(p);
        unsafe {
            let _ = PostMessageW(Some(self.hwnd), WM_PENDING, WPARAM(0), LPARAM(0));
        }
    }

    fn on_proc_menu(&mut self, p: Proc, cmd: usize) {
        let n = p.pids.len();
        match cmd {
            MENU_ECO => {
                let on = !p.efficient;
                let done = power::set_efficiency(&p.pids, on);
                self.set_notice(match (done, on) {
                    (0, _) => format!("Windows didn't let SIGMA5 change {}", p.name),
                    (_, true) => format!("Efficiency mode on for {}", p.name),
                    (_, false) => format!("Efficiency mode off for {}", p.name),
                });
            }
            MENU_END => {
                let done = power::end(&p.pids);
                self.set_notice(if done == 0 { format!("Windows didn't let SIGMA5 end {}", p.name) } else { format!("Ended {} ({done} of {n})", p.name) });
            }
            MENU_REVEAL => {
                if let Some(path) = &p.path {
                    crate::launch::reveal(path);
                }
            }
            _ => return,
        }
        self.refresh();
    }

    // ----- input ------------------------------------------------------------------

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
        let s = (self.scroll - delta * self.s(60) / 120).clamp(0, (self.content_h - h).max(0));
        if s != self.scroll {
            self.scroll = s;
            self.hover = None;
            self.invalidate();
        }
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
        self.sys_sampler = None;
        self.fonts.destroy();
        if let Some(l) = self.logo.take() {
            unsafe {
                let _ = DestroyIcon(l);
            }
        }
    }

    // ----- painting -----------------------------------------------------------------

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
    }

    fn render(&mut self, dc: HDC, w: i32, h: i32) {
        let t = self.theme;
        self.zones.clear();
        self.view_h = h;
        draw::set_corner_cap(self.s(t.radius));
        fill(dc, &RECT { left: 0, top: 0, right: w, bottom: h }, t.bg);
        let x0 = self.s(SIDEBAR_W) + self.s(PAD);
        let x1 = w - self.s(PAD);
        self.scroll = self.scroll.clamp(0, (self.content_h - h).max(0));
        let off = -self.scroll;
        let y = self.s(24) + off;
        let bottom = match self.page {
            Page::Overview => self.draw_overview(dc, x0, x1, y),
            Page::Processes => self.draw_processes(dc, x0, x1, y),
            Page::Colour => self.draw_colour(dc, x0, x1, y),
        };
        self.content_h = bottom - off + self.s(28);

        let sw = self.s(SIDEBAR_W);
        fill(dc, &RECT { left: 0, top: 0, right: sw, bottom: h }, t.bg);
        self.zones.retain(|(r, _)| r.right > sw);
        self.draw_sidebar(dc, h);
        if self.content_h > h {
            let track = h - self.s(16);
            let thumb = (track * h / self.content_h).max(self.s(24));
            let y = self.s(8) + (track - thumb) * self.scroll / (self.content_h - h).max(1);
            let x = w - self.s(6);
            round_rect(dc, &RECT { left: x - self.s(3), top: y, right: x, bottom: y + thumb }, self.s(3), t.scrollbar);
        }
        // A short confirmation in the corner after a change.
        if let Some((msg, until)) = &self.notice {
            if Instant::now() < *until {
                let tw = text_width(dc, msg, self.fonts.label) + self.s(32);
                let rc = RECT { left: x1 - tw, top: h - self.s(60), right: x1, bottom: h - self.s(20) };
                round_rect(dc, &rc, self.s(8), t.accent);
                text(dc, msg, &rc, self.fonts.label, WHITE, DT_CENTER);
            }
        }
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
        text(dc, "System", &RECT { left: bx, top: self.s(38), right: sw, bottom: self.s(56) }, self.fonts.small, t.subtext, DT_LEFT);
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

        // Live readings.
        y += self.s(14);
        text(dc, "NOW", &RECT { left: self.s(26), top: y, right: sw, bottom: y + self.s(20) }, self.fonts.kbd, t.header, DT_LEFT);
        y += self.s(24);
        let mut si = self.sys;
        // Lenovo's own sensors fill in where Windows has none.
        if let Some(l) = self.lenovo {
            si.cpu_temp = si.cpu_temp.or(l.cpu_temp.map(|v| v as f32));
            si.gpu_temp = si.gpu_temp.or(l.gpu_temp.map(|v| v as f32));
        }
        let pct = |v: Option<f32>| v.map_or("—".to_string(), |v| format!("{v:.0}%"));
        let deg = |v: Option<f32>| v.map_or(String::new(), |v| format!(" · {v:.0}°C"));
        let rows = [
            ("CPU", format!("{}{}", pct(si.cpu), deg(si.cpu_temp)), si.cpu),
            ("GPU", format!("{}{}", pct(si.gpu), deg(si.gpu_temp)), si.gpu),
            ("RAM", si.ram.map_or("—".into(), |(u, tot, _)| format!("{u:.1} of {tot:.0} GB")), si.ram.map(|r| r.2)),
        ];
        for (label, value, frac) in rows {
            let r = RECT { left: self.s(26), top: y, right: sw - self.s(20), bottom: y + self.s(20) };
            text(dc, label, &r, self.fonts.kbd, t.subtext, DT_LEFT);
            text(dc, &value, &r, self.fonts.small, t.text, DT_RIGHT);
            let m = RECT { left: r.left, top: y + self.s(23), right: r.right, bottom: y + self.s(26) };
            fill(dc, &m, mix(t.bg, t.text, 0.12));
            if let Some(f) = frac {
                let fx = m.left + ((m.right - m.left) as f32 * (f / 100.0).clamp(0.0, 1.0)) as i32;
                fill(dc, &RECT { right: fx, ..m }, if f > 90.0 { t.warn } else { t.accent });
            }
            y += self.s(38);
        }
    }

    // ----- building blocks ------------------------------------------------------------

    fn card(&self, dc: HDC, x0: i32, x1: i32, y: i32, h: i32, hovered: bool, selected: bool) -> RECT {
        let t = self.theme;
        let rc = RECT { left: x0, top: y, right: x1, bottom: y + h };
        let fill_c = if selected { mix(t.card, t.accent, 0.16) } else if hovered { mix(t.card, t.hover, 0.5) } else { t.card };
        let edge = if selected { t.accent } else { t.card_border };
        bordered_round_rect(dc, &rc, self.s(CARD_R), 1, fill_c, edge);
        rc
    }

    fn section(&self, dc: HDC, x0: i32, x1: i32, y: i32, title: &str) -> i32 {
        text(dc, title, &RECT { left: x0 + self.s(2), top: y, right: x1, bottom: y + self.s(22) }, self.fonts.kbd, self.theme.header, DT_LEFT);
        y + self.s(30)
    }

    fn heading(&self, dc: HDC, x0: i32, x1: i32, y: i32, title: &str, detail: &str) -> i32 {
        let t = self.theme;
        text(dc, title, &RECT { left: x0, top: y, right: x1, bottom: y + self.s(36) }, self.fonts.title, t.text, DT_LEFT);
        text(dc, detail, &RECT { left: x0, top: y + self.s(38), right: x1, bottom: y + self.s(58) }, self.fonts.small, t.subtext, DT_LEFT | DT_END_ELLIPSIS);
        y + self.s(74)
    }

    /// Right-aligned segmented control. Returns its left edge.
    fn segmented(&mut self, dc: HDC, right: i32, cy: i32, opts: &[(String, Ctl, bool)]) -> i32 {
        let t = self.theme;
        let widths: Vec<i32> = opts.iter().map(|o| text_width(dc, &o.0, self.fonts.label) + self.s(24)).collect();
        let h = self.s(34);
        let p = self.s(3);
        let total = widths.iter().sum::<i32>() + 2 * p;
        let outer = RECT { left: right - total, top: cy - h / 2, right, bottom: cy - h / 2 + h };
        round_rect(dc, &outer, self.s(8), t.kbd_bg);
        let mut l = outer.left + p;
        for ((label, ctl, sel), w) in opts.iter().zip(widths) {
            let rc = RECT { left: l, top: outer.top + p, right: l + w, bottom: outer.bottom - p };
            if *sel {
                bordered_round_rect(dc, &rc, self.s(6), 1, t.accent, t.accent);
            } else if self.hover == Some(*ctl) {
                round_rect(dc, &rc, self.s(6), t.hover);
            }
            text(dc, label, &rc, self.fonts.label, if *sel { WHITE } else { t.subtext }, DT_CENTER);
            self.zones.push((rc, *ctl));
            l += w;
        }
        outer.left
    }

    /// A settings card: label and description left, a segmented control right.
    fn control_row(&mut self, dc: HDC, x0: i32, x1: i32, y: i32, label: &str, desc: &str, opts: &[(String, Ctl, bool)]) -> i32 {
        let t = self.theme;
        let rc = self.card(dc, x0, x1, y, self.s(ROW_H), false, false);
        let cy = (rc.top + rc.bottom) / 2;
        let left = self.segmented(dc, rc.right - self.s(14), cy, opts);
        let lx = rc.left + self.s(20);
        let lr = left - self.s(16);
        if desc.is_empty() {
            text(dc, label, &RECT { left: lx, right: lr, ..rc }, self.fonts.label, t.text, DT_LEFT | DT_END_ELLIPSIS);
        } else {
            text(dc, label, &RECT { left: lx, top: cy - self.s(20), right: lr, bottom: cy }, self.fonts.label, t.text, DT_LEFT | DT_END_ELLIPSIS);
            text(dc, desc, &RECT { left: lx, top: cy + self.s(1), right: lr, bottom: cy + self.s(19) }, self.fonts.small, t.subtext, DT_LEFT | DT_END_ELLIPSIS);
        }
        rc.bottom + self.s(6)
    }

    fn setting_row(&mut self, dc: HDC, x0: i32, x1: i32, y: i32, label: &str, desc: &str, id: SettingId, ac: bool, choices: &[(&str, u32)]) -> i32 {
        let cur = self.state.get(id, ac);
        let opts: Vec<(String, Ctl, bool)> = choices.iter().map(|&(l, v)| (l.to_string(), Ctl::Set(id, ac, v), cur == Some(v))).collect();
        self.control_row(dc, x0, x1, y, label, desc, &opts)
    }

    // ----- Overview -------------------------------------------------------------------

    fn draw_overview(&mut self, dc: HDC, x0: i32, x1: i32, y: i32) -> i32 {
        let t = self.theme;
        let st = self.state.clone();
        let detail = match &st.battery {
            Some(b) => battery_line(b),
            None => "Plugged in · no battery".into(),
        };
        let mut y = self.heading(dc, x0, x1, y, "Power", &detail);
        if let Some(b) = &st.battery {
            y = self.draw_battery(dc, x0, x1, y, b) + self.s(18);
        }

        // Profiles.
        y = self.section(dc, x0, x1, y, "PROFILES");
        let current = st.profile();
        let gap = self.s(10);
        let w = (x1 - x0 - 2 * gap) / 3;
        let ph = self.s(104);
        for (i, p) in Profile::ALL.into_iter().enumerate() {
            let l = x0 + i as i32 * (w + gap);
            let ctl = Ctl::Profile(p);
            let rc = self.card(dc, l, l + w, y, ph, self.hover == Some(ctl), current == Some(p));
            let pad = self.s(16);
            let tile = RECT { left: rc.left + pad, top: rc.top + pad, right: rc.left + pad + self.s(30), bottom: rc.top + pad + self.s(30) };
            round_rect(dc, &tile, self.s(6), if current == Some(p) { t.accent } else { mix(t.card, t.text, 0.12) });
            text(dc, &profile_glyph(p).to_string(), &tile, self.fonts.glyph_small, if current == Some(p) { WHITE } else { t.text }, DT_CENTER);
            text(dc, p.name(), &RECT { left: tile.right + self.s(12), top: tile.top, right: rc.right - pad, bottom: tile.bottom }, self.fonts.big, t.text, DT_LEFT | DT_END_ELLIPSIS);
            let mut dr = RECT { left: rc.left + pad, top: tile.bottom + self.s(10), right: rc.right - pad, bottom: rc.bottom - self.s(10) };
            let mut buf: Vec<u16> = p.description().encode_utf16().collect();
            unsafe {
                let old = SelectObject(dc, self.fonts.small.into());
                SetTextColor(dc, t.subtext);
                DrawTextW(dc, &mut buf, &mut dr, DT_LEFT | DT_WORDBREAK | DT_NOPREFIX | DT_END_ELLIPSIS);
                SelectObject(dc, old);
            }
            self.zones.push((rc, ctl));
        }
        y += ph + self.s(10);
        for (label, desc, ac) in [
            ("When plugged in", "Switches the moment you plug in", true),
            ("On battery", "Switches the moment you unplug", false),
        ] {
            let cur = if ac { st.auto.0 } else { st.auto.1 };
            let mut opts: Vec<(String, Ctl, bool)> = vec![("Leave as is".into(), Ctl::Auto(ac, None), cur.is_none())];
            opts.extend(Profile::ALL.iter().map(|&p| (p.name().to_string(), Ctl::Auto(ac, Some(p)), cur == Some(p))));
            y = self.control_row(dc, x0, x1, y, label, desc, &opts);
        }
        y += self.s(18);

        // Windows: plan and power mode.
        y = self.section(dc, x0, x1, y, "WINDOWS");
        let plans: Vec<(String, Ctl, bool)> = st.plans.iter().enumerate().map(|(i, p)| (p.name.clone(), Ctl::Plan(i), st.active == Some(p.guid))).collect();
        y = self.control_row(dc, x0, x1, y, "Power plan", "Holds every setting below", &plans);
        let on_balanced = st.active == Some(power::BALANCED);
        let modes: Vec<(String, Ctl, bool)> = Mode::ALL.iter().map(|&m| (m.name().to_string(), Ctl::Mode(m), on_balanced && st.mode == Some(m))).collect();
        let desc = if on_balanced { "The slider in Windows Settings › Power" } else { "Needs the Balanced plan (picking one switches to it)" };
        y = self.control_row(dc, x0, x1, y, "Power mode", desc, &modes);
        y += self.s(18);

        // Processor.
        y = self.section(dc, x0, x1, y, "PROCESSOR");
        let boost = [("Off", 0), ("On", 1), ("Aggressive", 2)];
        y = self.setting_row(dc, x0, x1, y, "Turbo boost, plugged in", "Higher clock speeds when busy, for more heat and power", SettingId::Boost, true, &boost);
        y = self.setting_row(dc, x0, x1, y, "Turbo boost, on battery", "Off makes the battery last far longer and keeps it cool", SettingId::Boost, false, &boost);
        let max = [("100%", 100), ("99% (no turbo)", 99), ("80%", 80), ("60%", 60)];
        y = self.setting_row(dc, x0, x1, y, "Top speed, on battery", "Caps the CPU's clock speed", SettingId::MaxState, false, &max);
        y = self.setting_row(dc, x0, x1, y, "Top speed, plugged in", "", SettingId::MaxState, true, &max);
        y += self.s(18);

        // Battery and display.
        y = self.section(dc, x0, x1, y, "BATTERY & DISPLAY");
        if st.battery.is_some() {
            let saver = [("Never", 0), ("20%", 20), ("30%", 30), ("50%", 50), ("Always", 100)];
            let desc = if st.battery.as_ref().is_some_and(|b| b.saver_on) { "On now: background apps are limited and the screen dims" } else { "Limits background apps and dims the screen on battery" };
            y = self.setting_row(dc, x0, x1, y, "Energy saver turns on at", desc, SettingId::SaverAt, false, &saver);
        }
        for (i, d) in st.displays.iter().enumerate() {
            let opts: Vec<(String, Ctl, bool)> = refresh_choices(d).into_iter().map(|hz| (format!("{hz} Hz"), Ctl::Refresh(i, hz), d.hz == hz)).collect();
            if opts.len() > 1 {
                let label = format!("Refresh rate · {}", d.name);
                let desc = if d.internal {
                    format!("{}×{} · lower saves battery", d.width, d.height)
                } else {
                    format!("{}×{}", d.width, d.height)
                };
                y = self.control_row(dc, x0, x1, y, &label, &desc, &opts);
            }
        }
        if is_lenovo() {
            y += self.s(18);
            y = self.section(dc, x0, x1, y, "LENOVO");
            y = self.draw_lenovo(dc, x0, x1, y);
        }

        // The busiest programs.
        y += self.s(18);
        y = self.section(dc, x0, x1, y, "USING THE MOST");
        let top: Vec<Proc> = self.procs.iter().take(6).cloned().collect();
        y = self.draw_proc_rows(dc, x0, x1, y, &top, 0);
        let ctl = Ctl::AllProcs;
        let rc = RECT { left: x0, top: y + self.s(4), right: x0 + self.s(160), bottom: y + self.s(30) };
        text(dc, "See every program  \u{203A}", &rc, self.fonts.label, if self.hover == Some(ctl) { t.text } else { t.accent }, DT_LEFT);
        self.zones.push((rc, ctl));
        rc.bottom
    }

    /// Lenovo's own controls: a button to unlock them, then Legion and GPU modes.
    fn draw_lenovo(&mut self, dc: HDC, x0: i32, x1: i32, y: i32) -> i32 {
        let t = self.theme;
        match self.lenovo.filter(|_| crate::elevated::running()) {
            Some(l) if l.fan.is_some() || l.igpu.is_some() => {
                let mut y = y;
                if let Some(fan) = l.fan {
                    let mut opts: Vec<(String, Ctl, bool)> = LEGION_MODES.iter().map(|&(n, v)| (n.to_string(), Ctl::Legion(v), fan == v)).collect();
                    if !LEGION_MODES.iter().any(|m| m.1 == fan) {
                        // Extreme or Custom, set in Lenovo's app: shown, not offered.
                        opts.push((if fan == 224 { "Extreme" } else { "Custom" }.into(), Ctl::Legion(fan), true));
                    }
                    y = self.control_row(dc, x0, x1, y, "Legion mode", "Lenovo's power limits and fan curves (Fn+Q)", &opts);
                }
                if let Some(g) = l.igpu {
                    let opts: Vec<(String, Ctl, bool)> = GPU_MODES.iter().map(|&(n, v)| (n.to_string(), Ctl::Gpu(v), g == v)).collect();
                    y = self.control_row(dc, x0, x1, y, "GPU mode", "Integrated only turns the NVIDIA GPU off for the longest battery", &opts);
                }
                y
            }
            Some(_) => {
                let rc = self.card(dc, x0, x1, y, self.s(ROW_H), false, false);
                let msg = "This Lenovo doesn't offer Legion or GPU modes to other apps";
                text(dc, msg, &RECT { left: rc.left + self.s(20), right: rc.right - self.s(16), ..rc }, self.fonts.label, t.subtext, DT_LEFT | DT_END_ELLIPSIS);
                rc.bottom + self.s(6)
            }
            None => {
                let rc = self.card(dc, x0, x1, y, self.s(ROW_H), false, false);
                let cy = (rc.top + rc.bottom) / 2;
                let (label, ctl) = if self.helper_starting {
                    ("Waiting for Windows…", None)
                } else if crate::elevated::running() {
                    ("Reading…", None)
                } else {
                    ("Unlock", Some(Ctl::Unlock))
                };
                let bl = match ctl {
                    Some(c) => {
                        let h = self.s(32);
                        let w = text_width(dc, label, self.fonts.label) + self.s(28);
                        let b = RECT { left: rc.right - self.s(14) - w, top: cy - h / 2, right: rc.right - self.s(14), bottom: cy - h / 2 + h };
                        round_rect(dc, &b, self.s(6), if self.hover == Some(c) { mix(t.accent, WHITE, 0.12) } else { t.accent });
                        text(dc, label, &b, self.fonts.label, WHITE, DT_CENTER);
                        self.zones.push((b, c));
                        b.left
                    }
                    None => {
                        let w = text_width(dc, label, self.fonts.label);
                        text(dc, label, &RECT { left: rc.right - self.s(16) - w, right: rc.right - self.s(16), ..rc }, self.fonts.label, t.subtext, DT_RIGHT);
                        rc.right - self.s(16) - w
                    }
                };
                let lx = rc.left + self.s(20);
                let lr = bl - self.s(16);
                let desc = match &self.helper_error {
                    Some(e) => format!("{e}. Try again, and choose Yes when Windows asks."),
                    None => "Lenovo only lets apps with admin rights change these. Windows asks once; it lasts until SIGMA5 closes.".into(),
                };
                text(dc, "Legion mode and GPU mode", &RECT { left: lx, top: cy - self.s(20), right: lr, bottom: cy }, self.fonts.label, t.text, DT_LEFT | DT_END_ELLIPSIS);
                text(dc, &desc, &RECT { left: lx, top: cy + self.s(1), right: lr, bottom: cy + self.s(19) }, self.fonts.small, if self.helper_error.is_some() { t.warn } else { t.subtext }, DT_LEFT | DT_END_ELLIPSIS);
                rc.bottom + self.s(6)
            }
        }
    }

    fn draw_battery(&mut self, dc: HDC, x0: i32, x1: i32, y: i32, b: &Battery) -> i32 {
        let t = self.theme;
        let rc = self.card(dc, x0, x1, y, self.s(150), false, false);
        let pad = self.s(22);
        // Big percentage and a charge bar.
        let pct = format!("{}%", b.percent);
        let pw = text_width(dc, &pct, self.fonts.hero);
        text(dc, &pct, &RECT { left: rc.left + pad, top: rc.top + self.s(14), right: rc.left + pad + pw + 4, bottom: rc.top + self.s(66) }, self.fonts.hero, t.text, DT_LEFT);
        let state = if b.on_ac {
            match b.rate_mw {
                Some(r) if r > 0 => "Charging",
                _ if b.percent >= 100 => "Full",
                _ => "Plugged in, not charging",
            }
        } else {
            "On battery"
        };
        text(dc, state, &RECT { left: rc.left + pad + pw + self.s(12), top: rc.top + self.s(30), right: x1, bottom: rc.top + self.s(56) }, self.fonts.label, t.subtext, DT_LEFT);
        let bar = RECT { left: rc.left + pad, top: rc.top + self.s(74), right: rc.right - pad, bottom: rc.top + self.s(84) };
        round_rect(dc, &bar, self.s(4), mix(t.card, t.text, 0.10));
        let fw = (bar.right - bar.left) * b.percent as i32 / 100;
        let col = if b.percent <= 20 && !b.on_ac { t.warn } else { t.accent };
        round_rect(dc, &RECT { right: bar.left + fw.max(self.s(4)), ..bar }, self.s(4), col);

        // Details in columns.
        let watts = |mw: i32| format!("{:.1} W", mw.unsigned_abs() as f32 / 1000.0);
        let mut stats: Vec<(&str, String)> = Vec::new();
        match b.rate_mw {
            Some(r) if r < 0 => stats.push(("Drawing", watts(r))),
            Some(r) if r > 0 => stats.push(("Charging at", watts(r))),
            _ => stats.push(("Drawing", "From the charger".into())),
        }
        if let Some(s) = b.secs_left.or(b.secs_to_full()) {
            stats.push((if b.on_ac { "Full in" } else { "Time left" }, power::duration_label(s)));
        }
        if b.full_mwh > 0 {
            stats.push(("Charge", format!("{:.1} of {:.1} Wh", b.now_mwh as f32 / 1000.0, b.full_mwh as f32 / 1000.0)));
        }
        if let Some(h) = b.health() {
            stats.push(("Health", format!("{h:.0}% of new ({:.0} Wh)", b.design_mwh as f32 / 1000.0)));
        }
        if b.cycles > 0 {
            stats.push(("Cycles", b.cycles.to_string()));
        }
        let n = stats.len().max(1) as i32;
        let cw = (rc.right - rc.left - 2 * pad) / n;
        for (i, (label, value)) in stats.iter().enumerate() {
            let l = rc.left + pad + i as i32 * cw;
            text(dc, label, &RECT { left: l, top: rc.top + self.s(98), right: l + cw - self.s(8), bottom: rc.top + self.s(116) }, self.fonts.small, t.subtext, DT_LEFT | DT_END_ELLIPSIS);
            text(dc, value, &RECT { left: l, top: rc.top + self.s(116), right: l + cw - self.s(8), bottom: rc.top + self.s(138) }, self.fonts.label, t.text, DT_LEFT | DT_END_ELLIPSIS);
        }
        rc.bottom
    }

    // ----- Processes --------------------------------------------------------------------

    // ----- Colour -------------------------------------------------------------------------

    /// Re-reads every screen's colour details.
    fn refresh_colour(&mut self, profiles: bool) {
        self.screens = crate::icc::screens();
        if profiles || self.profiles.is_empty() {
            self.profiles = crate::icc::installed();
        }
    }

    fn draw_colour(&mut self, dc: HDC, x0: i32, x1: i32, y: i32) -> i32 {
        let t = self.theme;
        let mut y = self.heading(dc, x0, x1, y, "Colour", "How each screen shows colour, and the profile Windows uses for it");
        let screens = self.screens.clone();
        if screens.is_empty() {
            text(dc, "No screens found", &RECT { left: x0, top: y, right: x1, bottom: y + self.s(60) }, self.fonts.label, t.subtext, DT_CENTER);
            return y + self.s(60);
        }
        if screens.len() > 1 {
            let diffs = crate::icc::differences(&screens);
            let lines = if diffs.is_empty() { vec!["Your screens show ordinary colours the same way.".to_string()] } else { diffs };
            y = self.section(dc, x0, x1, y, "WHY THEY LOOK DIFFERENT");
            y = self.bullets_card(dc, x0, x1, y, &lines) + self.s(18);
        }
        y = self.section(dc, x0, x1, y, "COLOUR RANGE");
        y = self.draw_gamut_chart(dc, x0, x1, y, &screens) + self.s(18);

        for (i, s) in screens.iter().enumerate() {
            y = self.section(dc, x0, x1, y, &s.display.name.to_uppercase());
            // What it shows now.
            let mut detail = format!("{}×{} · {} Hz", s.display.width, s.display.height, s.display.hz);
            if s.bits > 0 {
                detail.push_str(&format!(" · {}-bit", s.bits));
            }
            if !s.product.is_empty() {
                detail.push_str(&format!(" · panel {}", s.product));
            }
            let now = s.effective().map_or(String::new(), |c| format!("{:.0}% of sRGB · {:.0}% of DCI-P3", c.coverage(&crate::icc::Chroma::SRGB) * 100.0, c.coverage(&crate::icc::Chroma::P3) * 100.0));
            y = self.info_row(dc, x0, x1, y, &s.mode_label(), &detail, &now);
            // Its profile.
            let (label, desc) = match &s.profile {
                Some(p) => (crate::icc::short_name(p, &s.product), match p.delta_e {
                    Some((mean, max)) => format!("Factory calibrated (ΔE {mean:.2} average, {max:.2} at worst: invisible below 1)"),
                    None if p.mhc2 => "A calibration profile: Windows corrects every app with it".into(),
                    None => "Used by colour-managed apps like Photoshop and browsers".into(),
                }),
                None => ("No profile".into(), "Windows assumes the screen is sRGB".into()),
            };
            let n = s.choices(&self.profiles).len();
            let opts: Vec<(String, Ctl, bool)> = if n > 0 { vec![(format!("Change ({n})  \u{25BE}"), Ctl::ProfileMenu(i), false)] } else { Vec::new() };
            y = self.control_row(dc, x0, x1, y, &format!("Colour profile: {label}"), &desc, &opts);
            if s.acm.0 {
                let opts = vec![("Off".to_string(), Ctl::Acm(i, false), !s.acm.1), ("On".to_string(), Ctl::Acm(i, true), s.acm.1)];
                y = self.control_row(dc, x0, x1, y, "Auto colour management", "Windows corrects every app from the screen's own colour data", &opts);
            }
            if s.hdr.1 {
                y = self.info_row(dc, x0, x1, y, "HDR is on", "Windows manages colour itself while HDR is on", "");
            }
            y += self.s(14);
        }
        y
    }

    /// A card with a label and description on the left and a value on the right.
    fn info_row(&mut self, dc: HDC, x0: i32, x1: i32, y: i32, label: &str, desc: &str, value: &str) -> i32 {
        let t = self.theme;
        let rc = self.card(dc, x0, x1, y, self.s(ROW_H), false, false);
        let cy = (rc.top + rc.bottom) / 2;
        let vw = text_width(dc, value, self.fonts.label);
        let vr = RECT { left: rc.right - self.s(20) - vw, right: rc.right - self.s(20), ..rc };
        text(dc, value, &vr, self.fonts.label, t.text, DT_RIGHT);
        let lx = rc.left + self.s(20);
        let lr = vr.left - self.s(16);
        text(dc, label, &RECT { left: lx, top: cy - self.s(20), right: lr, bottom: cy }, self.fonts.label, t.text, DT_LEFT | DT_END_ELLIPSIS);
        text(dc, desc, &RECT { left: lx, top: cy + self.s(1), right: lr, bottom: cy + self.s(19) }, self.fonts.small, t.subtext, DT_LEFT | DT_END_ELLIPSIS);
        rc.bottom + self.s(6)
    }

    /// A card of wrapped sentences, each with a bullet.
    fn bullets_card(&mut self, dc: HDC, x0: i32, x1: i32, y: i32, lines: &[String]) -> i32 {
        let t = self.theme;
        let pad = self.s(20);
        let tx = x0 + pad + self.s(16);
        let wrap = |s: &str, rc: &mut RECT, flags: DRAW_TEXT_FORMAT| unsafe {
            let mut buf: Vec<u16> = s.encode_utf16().collect();
            let old = SelectObject(dc, self.fonts.label.into());
            SetTextColor(dc, t.text);
            DrawTextW(dc, &mut buf, rc, DT_LEFT | DT_WORDBREAK | DT_NOPREFIX | flags);
            SelectObject(dc, old);
        };
        // Measure, then draw.
        let heights: Vec<i32> = lines
            .iter()
            .map(|l| {
                let mut r = RECT { left: tx, top: 0, right: x1 - pad, bottom: 0 };
                wrap(l, &mut r, DT_CALCRECT);
                r.bottom - r.top
            })
            .collect();
        let gap = self.s(10);
        let h = heights.iter().sum::<i32>() + gap * (lines.len() as i32 - 1) + 2 * self.s(16);
        let rc = self.card(dc, x0, x1, y, h, false, false);
        let mut ly = rc.top + self.s(16);
        for (l, lh) in lines.iter().zip(heights) {
            let dot = self.s(6);
            let dy = ly + self.s(8);
            round_rect(dc, &RECT { left: x0 + pad, top: dy, right: x0 + pad + dot, bottom: dy + dot }, dot, t.accent);
            let mut r = RECT { left: tx, top: ly, right: x1 - pad, bottom: ly + lh };
            wrap(l, &mut r, DRAW_TEXT_FORMAT(0));
            ly += lh + gap;
        }
        rc.bottom
    }

    /// A CIE 1931 xy chart: every colour people can see (the horseshoe), sRGB
    /// for reference, and each screen's range (solid: what it shows now,
    /// dotted: what the panel can show), with a legend.
    fn draw_gamut_chart(&mut self, dc: HDC, x0: i32, x1: i32, y: i32, screens: &[crate::icc::Screen]) -> i32 {
        use crate::icc::Chroma;
        let t = self.theme;
        let h = self.s(320);
        let rc = self.card(dc, x0, x1, y, h, false, false);
        let pad = self.s(20);
        let side = h - 2 * pad;
        let k = side as f32 / 0.9;
        let (ox, oy) = (rc.left + pad, rc.bottom - pad);
        let pt = |(x, y): (f32, f32)| POINT { x: ox + (x * k) as i32, y: oy - (y * k) as i32 };
        // Light grid every 0.1.
        let grid = mix(t.card, t.text, 0.07);
        for i in 0..=8 {
            let x = ox + (i as f32 * 0.1 * k) as i32;
            fill(dc, &RECT { left: x, top: oy - side, right: x + 1, bottom: oy }, grid);
        }
        for i in 0..=9 {
            let yy = oy - (i as f32 * 0.1 * k) as i32;
            fill(dc, &RECT { left: ox, top: yy, right: ox + (0.8 * k) as i32, bottom: yy + 1 }, grid);
        }
        // The spectral locus, closed by the line of purples.
        let mut locus: Vec<POINT> = LOCUS.iter().map(|&p| pt(p)).collect();
        locus.push(locus[0]);
        polyline(dc, &locus, mix(t.card, t.text, 0.45), self.s(1).max(1), false);
        let tri = |c: &Chroma| vec![pt(c.r), pt(c.g), pt(c.b), pt(c.r)];
        polyline(dc, &tri(&Chroma::SRGB), mix(t.card, t.text, 0.6), 1, true);
        for (i, s) in screens.iter().enumerate() {
            let col = series_color(i, &t);
            if let Some(n) = s.native {
                polyline(dc, &tri(&n), col, 1, true);
            }
            if let Some(e) = s.effective() {
                polyline(dc, &tri(&e), col, self.s(2), false);
                let w = pt(e.w);
                draw::circle(dc, w.x, w.y, self.s(6), col);
            }
        }

        // Legend: a key line, then each screen's numbers.
        let lx = ox + (0.8 * k) as i32 + self.s(28);
        let lr = rc.right - pad;
        let mut ly = rc.top + pad;
        let swatch = |dc: HDC, y: i32, col: COLORREF, dotted: bool| {
            let p = [POINT { x: lx, y: y + self.s(9) }, POINT { x: lx + self.s(22), y: y + self.s(9) }];
            polyline(dc, &p, col, if dotted { 1 } else { self.s(2) }, dotted);
        };
        for (i, s) in screens.iter().enumerate() {
            let col = series_color(i, &t);
            swatch(dc, ly, col, false);
            text(dc, &s.display.name, &RECT { left: lx + self.s(32), top: ly, right: lr, bottom: ly + self.s(20) }, self.fonts.label, t.text, DT_LEFT | DT_END_ELLIPSIS);
            ly += self.s(22);
            let sub = |c: Chroma| format!("{:.0}% sRGB · {:.0}% DCI-P3 · {:.0} K white", c.coverage(&Chroma::SRGB) * 100.0, c.coverage(&Chroma::P3) * 100.0, c.white_k());
            if let Some(e) = s.effective() {
                text(dc, &format!("Shows now: {}", sub(e)), &RECT { left: lx + self.s(32), top: ly, right: lr, bottom: ly + self.s(18) }, self.fonts.small, t.subtext, DT_LEFT | DT_END_ELLIPSIS);
                ly += self.s(18);
            }
            if let Some(n) = s.native {
                text(dc, &format!("Panel can show: {}", sub(n)), &RECT { left: lx + self.s(32), top: ly, right: lr, bottom: ly + self.s(18) }, self.fonts.small, t.subtext, DT_LEFT | DT_END_ELLIPSIS);
                ly += self.s(18);
            }
            ly += self.s(12);
        }
        swatch(dc, ly, mix(t.card, t.text, 0.6), true);
        text(dc, "sRGB: the colours the web and most apps are made in", &RECT { left: lx + self.s(32), top: ly, right: lr, bottom: ly + self.s(18) }, self.fonts.small, t.subtext, DT_LEFT | DT_END_ELLIPSIS);
        ly += self.s(24);
        let key = "Solid: what each screen shows now · dotted: everything its panel can show · dot: its white";
        let mut r = RECT { left: lx, top: ly, right: lr, bottom: rc.bottom - pad };
        let mut buf: Vec<u16> = key.encode_utf16().collect();
        unsafe {
            let old = SelectObject(dc, self.fonts.small.into());
            SetTextColor(dc, t.subtext);
            DrawTextW(dc, &mut buf, &mut r, DT_LEFT | DT_WORDBREAK | DT_NOPREFIX);
            SelectObject(dc, old);
        }
        rc.bottom
    }

    /// The profile menu's choices for screen `i`.
    fn profile_menu_info(&self, i: usize) -> Option<(crate::icc::Screen, Vec<crate::icc::Profile>)> {
        let s = self.screens.get(i)?.clone();
        let c = s.choices(&self.profiles);
        Some((s, c))
    }

    fn set_screen_profile(&mut self, i: usize, p: &crate::icc::Profile) {
        let Some(s) = self.screens.get(i).cloned() else { return };
        match crate::icc::set_profile(&s, &p.file) {
            Ok(()) => self.set_notice(format!("{} now uses {}", s.display.name, crate::icc::short_name(p, &s.product))),
            Err(e) => self.set_notice(format!("Couldn't change the profile: {e}")),
        }
        self.refresh_colour(false);
        self.invalidate();
    }

    fn draw_processes(&mut self, dc: HDC, x0: i32, x1: i32, y: i32) -> i32 {
        let t = self.theme;
        let cpu: f32 = self.procs.iter().map(|p| p.cpu).sum();
        let mem: u64 = self.procs.iter().map(|p| p.mem).sum();
        let n: usize = self.procs.iter().map(|p| p.pids.len()).sum();
        let detail = format!("{} programs · {n} processes · {cpu:.0}% CPU · {} memory · right-click for efficiency mode or end task", self.procs.len(), size_label(mem));
        let y = self.heading(dc, x0, x1, y, "Processes", &detail);

        // Column headers (click to sort).
        let cols = self.columns(x0, x1);
        let hy = y - self.s(6);
        let heads = [
            (Sort::Name, "Name", cols.0, DT_LEFT),
            (Sort::Cpu, "CPU", cols.1, DT_RIGHT),
            (Sort::Gpu, "GPU", cols.4, DT_RIGHT),
            (Sort::Mem, "Memory", cols.2, DT_RIGHT),
            (Sort::Io, "Disk & network", cols.3, DT_RIGHT),
        ];
        for (s, label, (l, r), align) in heads {
            let rc = RECT { left: l, top: hy, right: r, bottom: hy + self.s(24) };
            let ctl = Ctl::Sort(s);
            let on = self.sort == s;
            let label = if on { format!("{label} \u{2193}") } else { label.to_string() };
            text(dc, &label, &rc, self.fonts.kbd, if on || self.hover == Some(ctl) { t.text } else { t.header }, align);
            self.zones.push((rc, ctl));
        }
        let procs = self.procs.clone();
        self.draw_proc_rows(dc, x0, x1, y + self.s(24), &procs, 0)
    }

    /// Column spans: (name, CPU, memory, I/O, GPU).
    fn columns(&self, x0: i32, x1: i32) -> ((i32, i32), (i32, i32), (i32, i32), (i32, i32), (i32, i32)) {
        let r = x1 - self.s(14);
        let io = (r - self.s(120), r);
        let mem = (io.0 - self.s(100), io.0 - self.s(16));
        let gpu = (mem.0 - self.s(70), mem.0 - self.s(16));
        let cpu = (gpu.0 - self.s(70), gpu.0 - self.s(16));
        ((x0 + self.s(60), cpu.0 - self.s(16)), cpu, mem, io, gpu)
    }

    fn draw_proc_rows(&mut self, dc: HDC, x0: i32, x1: i32, mut y: i32, procs: &[Proc], first: usize) -> i32 {
        let t = self.theme;
        let rh = self.s(PROC_H);
        let cols = self.columns(x0, x1);
        let max_cpu = procs.iter().map(|p| p.cpu).fold(1.0f32, f32::max);
        for (i, p) in procs.iter().enumerate() {
            let idx = first + self.procs.iter().position(|q| q.name == p.name).unwrap_or(i);
            let rc = RECT { left: x0, top: y, right: x1, bottom: y + rh };
            y += rh + self.s(2);
            if rc.bottom < 0 || rc.top > self.view_h {
                continue;
            }
            let ctl = Ctl::Proc(idx);
            if self.hover == Some(ctl) {
                round_rect(dc, &rc, self.s(6), mix(t.bg, t.selection, 0.8));
            }
            // A CPU heat strip behind the name column.
            let heat = (p.cpu / max_cpu.max(5.0)).clamp(0.0, 1.0);
            if heat > 0.08 {
                let hw = ((cols.1.1 - x0) as f32 * heat) as i32;
                round_rect(dc, &RECT { left: x0, top: rc.top + self.s(2), right: x0 + hw, bottom: rc.bottom - self.s(2) }, self.s(6), mix(t.bg, t.accent, if t.dark { 0.20 } else { 0.12 }));
            }
            let cy = (rc.top + rc.bottom) / 2;
            let tile = RECT { left: x0 + self.s(14), top: cy - self.s(14), right: x0 + self.s(42), bottom: cy + self.s(14) };
            round_rect(dc, &tile, self.s(6), mix(t.bg, t.text, if t.dark { 0.10 } else { 0.07 }));
            text(dc, if p.efficient { "\u{EC0A}" } else { "\u{E756}" }, &tile, self.fonts.glyph_small, if p.efficient { t.accent } else { t.text }, DT_CENTER);
            let name = p.name.strip_suffix(".exe").unwrap_or(&p.name);
            let count = if p.pids.len() > 1 { format!(" ×{}", p.pids.len()) } else { String::new() };
            let mut sub = format!("{} thread{}", p.threads, if p.threads == 1 { "" } else { "s" });
            if p.efficient {
                sub.push_str(" · efficiency mode");
            }
            let (nl, nr) = cols.0;
            text(dc, &format!("{name}{count}"), &RECT { left: nl, top: cy - self.s(18), right: nr, bottom: cy }, self.fonts.label, t.text, DT_LEFT | DT_END_ELLIPSIS);
            text(dc, &sub, &RECT { left: nl, top: cy, right: nr, bottom: cy + self.s(16) }, self.fonts.small, t.subtext, DT_LEFT | DT_END_ELLIPSIS);
            let cell = |(l, r): (i32, i32)| RECT { left: l, top: rc.top, right: r, bottom: rc.bottom };
            text(dc, &format!("{:.1}%", p.cpu), &cell(cols.1), self.fonts.label, if p.cpu >= 10.0 { t.text } else { t.subtext }, DT_RIGHT);
            let gpu = if p.gpu < 0.05 { "—".to_string() } else { format!("{:.1}%", p.gpu) };
            text(dc, &gpu, &cell(cols.4), self.fonts.label, if p.gpu >= 10.0 { t.text } else { t.subtext }, DT_RIGHT);
            text(dc, &size_label(p.mem), &cell(cols.2), self.fonts.label, t.subtext, DT_RIGHT);
            let io = if p.io < 1024 { "—".to_string() } else { crate::sysinfo::rate(p.io as f64) };
            text(dc, &io, &cell(cols.3), self.fonts.label, t.subtext, DT_RIGHT);
            self.zones.push((rc, ctl));
        }
        y
    }
}

fn battery_line(b: &Battery) -> String {
    let mut s = if b.on_ac { format!("Plugged in · {}%", b.percent) } else { format!("On battery · {}%", b.percent) };
    match b.rate_mw {
        Some(r) if r < 0 => s.push_str(&format!(" · drawing {:.1} W", -r as f32 / 1000.0)),
        Some(r) if r > 0 => s.push_str(&format!(" · charging at {:.1} W", r as f32 / 1000.0)),
        _ => {}
    }
    if let Some(left) = b.secs_left {
        s.push_str(&format!(" · {} left", power::duration_label(left)));
    }
    if b.on_ac && b.rate_mw.is_none_or(|r| r == 0) && b.percent < 100 {
        s.push_str(" · holding charge (a charge limit may be on)");
    }
    s
}

/// A Lenovo laptop (Legion modes live in Lenovo's WMI interface).
fn is_lenovo() -> bool {
    use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
    let mut buf = [0u16; 64];
    let mut size = (buf.len() * 2) as u32;
    let ok = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            windows::core::w!("HARDWARE\\DESCRIPTION\\System\\BIOS"),
            windows::core::w!("SystemManufacturer"),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr() as _),
            Some(&mut size),
        )
        .is_ok()
    };
    let n = buf.iter().position(|&c| c == 0).unwrap_or(0);
    ok && String::from_utf16_lossy(&buf[..n]).to_ascii_uppercase().starts_with("LENOVO")
}

// Process menu commands.
const MENU_ECO: usize = 1;
const MENU_END: usize = 2;
const MENU_REVEAL: usize = 3;

/// The menu on a process row; returns the command picked (0 if none).
fn proc_menu(hwnd: HWND, p: &Proc) -> usize {
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return 0 };
        let add = |id: usize, label: &str, enabled: bool| {
            let w = wide(label);
            let flags = if enabled { MF_STRING } else { MF_STRING | MF_GRAYED };
            let _ = AppendMenuW(menu, flags, id, PCWSTR(w.as_ptr()));
        };
        add(MENU_ECO, if p.efficient { "Turn off efficiency mode" } else { "Efficiency mode (slower, cooler, quieter)" }, true);
        add(MENU_REVEAL, "Open file location", p.path.is_some());
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        add(MENU_END, if p.pids.len() > 1 { "End task (every process)" } else { "End task" }, true);
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, pt.x, pt.y, None, hwnd, None);
        let _ = DestroyMenu(menu);
        cmd.0 as usize
    }
}

/// The profile menu for a screen; returns 1 + the index picked (0 if none).
fn profile_menu(hwnd: HWND, s: &crate::icc::Screen, choices: &[crate::icc::Profile]) -> usize {
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return 0 };
        for (i, p) in choices.iter().enumerate() {
            let mut label = crate::icc::short_name(p, &s.product);
            if let Some((mean, _)) = p.delta_e {
                label.push_str(&format!("\tfactory calibrated · ΔE {mean:.2}"));
            } else if p.mhc2 {
                label.push_str("\tcalibration");
            }
            let w = wide(&label);
            let current = s.profile.as_ref().is_some_and(|c| c.file.eq_ignore_ascii_case(&p.file));
            let flags = if current { MF_STRING | MF_CHECKED } else { MF_STRING };
            let _ = AppendMenuW(menu, flags, i + 1, PCWSTR(w.as_ptr()));
        }
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, pt.x, pt.y, None, hwnd, None);
        let _ = DestroyMenu(menu);
        cmd.0 as usize
    }
}

fn confirm(hwnd: HWND, msg: &str) -> bool {
    let (m, title) = (wide(msg), wide("SIGMA5 System"));
    unsafe { MessageBoxW(Some(hwnd), PCWSTR(m.as_ptr()), PCWSTR(title.as_ptr()), MB_OKCANCEL | MB_ICONWARNING | MB_DEFBUTTON2) == IDOK }
}

// ---------------------------------------------------------------------------
// Window management.

/// Opens the Power window, or brings it to the front if it's open.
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
        let Some(hwnd) = create() else { return };
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
    }
}

/// Creates the window, hidden.
fn create() -> Option<HWND> {
    unsafe {
        let hinst = GetModuleHandleW(None).ok()?;
        let class = wide(CLASS);
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hIcon: tray::load_app_icon(32).unwrap_or_default(),
            hIconSm: tray::load_app_icon(16).unwrap_or_default(),
            lpszClassName: PCWSTR(class.as_ptr()),
            ..Default::default()
        };
        RegisterClassExW(&wc);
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
        let title = wide("SIGMA5 System");
        let hwnd = CreateWindowExW(WINDOW_EX_STYLE(0), PCWSTR(class.as_ptr()), PCWSTR(title.as_ptr()), style, x, y, ww, wh, None, None, Some(hinst.into()), None).ok()?;
        let cfg = crate::config::ConfigStore::load().config;
        let mut st = Box::new(SystemWindow {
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
            view_h: 0,
            backbuf: BackBuffer::default(),
            logo: None,
            state: State::default(),
            sampler: power::Sampler::new(),
            procs: Vec::new(),
            sort: Sort::Cpu,
            sys: Default::default(),
            sys_sampler: None,
            notice: None,
            pending: None,
            lenovo: None,
            screens: Vec::new(),
            profiles: Vec::new(),
            lenovo_busy: false,
            helper_starting: false,
            helper_error: None,
        });
        st.load_logo();
        st.apply_theme();
        st.refresh();
        if !super::headless() {
            let s = crate::sysinfo::Sampler::start(hwnd, WM_SYSINFO, u32::MAX);
            s.set_active(true);
            st.sys_sampler = Some(s);
        }
        SetTimer(Some(hwnd), REFRESH_TIMER, REFRESH_MS, None);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(st) as isize);
        OPEN.with(|c| c.set(hwnd));
        Some(hwnd)
    }
}

fn point(lp: LPARAM) -> (i32, i32) {
    ((lp.0 & 0xFFFF) as i16 as i32, ((lp.0 >> 16) & 0xFFFF) as i16 as i32)
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut SystemWindow;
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
            let r = unsafe { &*(lp.0 as *const RECT) };
            unsafe {
                let _ = SetWindowPos(hwnd, None, r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE);
            }
            return LRESULT(0);
        }
        WM_PENDING => {
            // Menus and dialogs run their own message loops (which paint
            // this window): the state is only borrowed between them.
            let pending = unsafe { (*ptr).pending.take() };
            if let Some(Pending::ProfileMenu(i)) = pending {
                let Some((screen, choices)) = (unsafe { (*ptr).profile_menu_info(i) }) else { return LRESULT(0) };
                let cmd = profile_menu(hwnd, &screen, &choices);
                if let Some(p) = cmd.checked_sub(1).and_then(|c| choices.get(c)) {
                    unsafe { (*ptr).set_screen_profile(i, p) };
                }
            }
            if let Some(Pending::Menu(i)) = pending {
                let Some(p) = (unsafe { (&(*ptr).procs).get(i).cloned() }) else { return LRESULT(0) };
                let mut cmd = proc_menu(hwnd, &p);
                if cmd == MENU_END {
                    let what = if p.pids.len() > 1 { format!("all {} {} processes", p.pids.len(), p.name) } else { p.name.clone() };
                    if !confirm(hwnd, &format!("End {what}?\n\nAnything unsaved in it will be lost.")) {
                        cmd = 0;
                    }
                }
                unsafe { (*ptr).on_proc_menu(p, cmd) };
            }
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
        WM_LBUTTONUP | WM_RBUTTONUP => {
            if msg == WM_LBUTTONUP {
                unsafe {
                    let _ = ReleaseCapture();
                }
            }
            let (x, y) = point(lp);
            let hit = st.zone_at(x, y);
            let pressed = st.pressed.take();
            if let Some(c) = hit.filter(|h| msg == WM_RBUTTONUP || Some(*h) == pressed) {
                // Right-click only does something on process rows.
                if msg == WM_LBUTTONUP || matches!(c, Ctl::Proc(_)) {
                    st.act(c);
                }
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            if VIRTUAL_KEY(wp.0 as u16) == VK_ESCAPE {
                unsafe {
                    let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                }
            }
            LRESULT(0)
        }
        WM_TIMER if wp.0 == REFRESH_TIMER => {
            st.refresh();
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
        WM_LENOVO => {
            let r = unsafe { Box::from_raw(lp.0 as *mut LenovoReply) };
            st.on_lenovo(*r);
            LRESULT(0)
        }
        WM_HELPER => {
            let r = unsafe { Box::from_raw(lp.0 as *mut Result<(), String>) };
            st.on_helper(*r);
            LRESULT(0)
        }
        WM_SYSINFO => {
            let snap = unsafe { Box::from_raw(lp.0 as *mut crate::sysinfo::Snapshot) };
            st.sys = *snap;
            LRESULT(0)
        }
        WM_SETTINGCHANGE | WM_THEMECHANGED | WM_POWERBROADCAST | WM_DISPLAYCHANGE => {
            st.apply_theme();
            st.refresh();
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

#[cfg(test)]
mod snapshots {
    use super::*;

    /// Renders both pages off-screen on a private desktop (reads only):
    /// `SIGMA5_SNAP_DIR=<dir> cargo test system_snapshots -- --ignored`
    #[test]
    #[ignore]
    fn system_snapshots() {
        let Ok(dir) = std::env::var("SIGMA5_SNAP_DIR") else { return };
        #[link(name = "user32")]
        unsafe extern "system" {
            fn CreateDesktopW(name: PCWSTR, dev: PCWSTR, mode: *const core::ffi::c_void, flags: u32, access: u32, sa: *const core::ffi::c_void) -> isize;
            fn SetThreadDesktop(desk: isize) -> i32;
        }
        crate::ui::set_headless();
        std::thread::spawn(move || unsafe {
            let desk = CreateDesktopW(windows::core::w!("SIGMA5.SystemSnap"), PCWSTR::null(), std::ptr::null(), 0, 0x1000_0000, std::ptr::null());
            assert!(desk != 0 && SetThreadDesktop(desk) != 0);
            let hwnd = create().unwrap();
            let st = &mut *(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut SystemWindow);
            std::thread::sleep(std::time::Duration::from_millis(900));
            st.procs = st.sampler.sample();
            st.sort_procs();
            st.refresh_colour(true);
            let (w, h) = (st.s(CLIENT_W), st.s(2000));
            for page in Page::ALL {
                st.page = page;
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
                        crate::ui::draw::write_png(&format!("{dir}/system-{page:?}.png"), px, w as usize, used as usize, 1);
                    }
                    SelectObject(dc, old);
                    let _ = DeleteObject(bmp.into());
                    let _ = DeleteDC(dc);
                }
            }
            let _ = KillTimer(Some(hwnd), REFRESH_TIMER);
            let _ = DestroyWindow(hwnd);
        })
        .join()
        .unwrap();
    }
}
