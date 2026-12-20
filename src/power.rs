//! Power: the battery, power plans and modes, processor and battery-saver
//! settings, the display's refresh rate, and what each process is using.
//! These are the data and controls behind the Power window, and none of
//! them need admin rights.
//!
//! Windows has three overlapping layers. A *power plan* holds every setting
//! (Balanced, High performance, or a maker's own). The *power mode* (Best
//! power efficiency / Balanced / Best performance in Settings) is an overlay
//! that only applies on top of the Balanced plan. Individual settings in the
//! active plan, like CPU boost, can be changed for plugged in (AC) and on
//! battery (DC) separately. Laptop makers' modes (Lenovo's Quiet / Balanced /
//! Performance) sit on top and often switch plans themselves.

use std::collections::HashMap;
use std::time::Instant;

use windows::Win32::Foundation::{CloseHandle, FILETIME, GENERIC_READ, GENERIC_WRITE, HANDLE, HLOCAL, LocalFree};
use windows::Win32::System::Power::*;
use windows::core::{GUID, PCWSTR};

// ---------------------------------------------------------------------------
// Battery.

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Battery {
    pub percent: u8,
    pub on_ac: bool,
    /// Charge or discharge rate in mW: positive when charging, negative on battery.
    pub rate_mw: Option<i32>,
    /// Charge now, when full, and when new, in mWh.
    pub now_mwh: u32,
    pub full_mwh: u32,
    pub design_mwh: u32,
    pub cycles: u32,
    pub voltage_mv: u32,
    pub chemistry: String,
    /// Windows' estimate of the time left on battery.
    pub secs_left: Option<u32>,
    /// Windows' battery (energy) saver is on.
    pub saver_on: bool,
}

impl Battery {
    /// Full charge capacity as a share of what it held when new.
    pub fn health(&self) -> Option<f32> {
        (self.design_mwh > 0 && self.full_mwh > 0).then(|| self.full_mwh as f32 / self.design_mwh as f32 * 100.0)
    }

    /// Time to full from the charge rate.
    pub fn secs_to_full(&self) -> Option<u32> {
        let r = self.rate_mw.filter(|&r| r > 0)?;
        let left = self.full_mwh.saturating_sub(self.now_mwh);
        (left > 0).then(|| (left as u64 * 3600 / r as u64) as u32)
    }
}

/// The battery, or None on a desktop. Details come from the battery driver;
/// the rest from Windows' power status.
pub fn battery() -> Option<Battery> {
    let mut s = SYSTEM_POWER_STATUS::default();
    unsafe { GetSystemPowerStatus(&mut s).ok()? };
    const NO_BATTERY: u8 = 128;
    if s.BatteryFlag & NO_BATTERY != 0 || s.BatteryFlag == 255 {
        return None;
    }
    let mut b = Battery {
        percent: s.BatteryLifePercent.min(100),
        on_ac: s.ACLineStatus == 1,
        secs_left: (s.BatteryLifeTime != u32::MAX && s.ACLineStatus != 1).then_some(s.BatteryLifeTime),
        saver_on: s.SystemStatusFlag & 1 != 0,
        ..Default::default()
    };
    let _ = query_driver(&mut b);
    Some(b)
}

/// Fills in capacity, wear, rate and voltage from the first battery device.
fn query_driver(b: &mut Battery) -> Option<()> {
    use windows::Win32::Devices::DeviceAndDriverInstallation::*;
    use windows::Win32::Storage::FileSystem::{CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING};
    use windows::Win32::System::IO::DeviceIoControl;
    unsafe {
        let set = SetupDiGetClassDevsW(Some(&GUID_DEVCLASS_BATTERY), PCWSTR::null(), None, DIGCF_PRESENT | DIGCF_DEVICEINTERFACE).ok()?;
        let path = (|| {
            let mut did = SP_DEVICE_INTERFACE_DATA { cbSize: std::mem::size_of::<SP_DEVICE_INTERFACE_DATA>() as u32, ..Default::default() };
            SetupDiEnumDeviceInterfaces(set, None, &GUID_DEVCLASS_BATTERY, 0, &mut did).ok()?;
            let mut need = 0u32;
            let _ = SetupDiGetDeviceInterfaceDetailW(set, &did, None, 0, Some(&mut need), None);
            let mut buf = vec![0u64; (need as usize).div_ceil(8) + 1];
            let detail = buf.as_mut_ptr() as *mut SP_DEVICE_INTERFACE_DETAIL_DATA_W;
            (*detail).cbSize = std::mem::size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
            SetupDiGetDeviceInterfaceDetailW(set, &did, Some(detail), need, None, None).ok()?;
            let p = std::ptr::addr_of!((*detail).DevicePath) as *const u16;
            let len = (0..).take_while(|&i| *p.add(i) != 0).count();
            Some(std::slice::from_raw_parts(p, len + 1).to_vec())
        })();
        let _ = SetupDiDestroyDeviceInfoList(set);
        let path = path?;
        let h = CreateFileW(
            PCWSTR(path.as_ptr()),
            (GENERIC_READ | GENERIC_WRITE).0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
        .ok()?;
        let r = (|| {
            let (wait, mut tag) = (0u32, 0u32);
            DeviceIoControl(h, IOCTL_BATTERY_QUERY_TAG, Some(&wait as *const _ as _), 4, Some(&mut tag as *mut _ as _), 4, None, None).ok()?;
            let q = BATTERY_QUERY_INFORMATION { BatteryTag: tag, InformationLevel: BatteryInformation, AtRate: 0 };
            let mut info = BATTERY_INFORMATION::default();
            let size = std::mem::size_of::<BATTERY_INFORMATION>() as u32;
            let qsize = std::mem::size_of::<BATTERY_QUERY_INFORMATION>() as u32;
            if DeviceIoControl(h, IOCTL_BATTERY_QUERY_INFORMATION, Some(&q as *const _ as _), qsize, Some(&mut info as *mut _ as _), size, None, None).is_ok() {
                const RELATIVE: u32 = 0x4000_0000;
                if info.Capabilities & RELATIVE == 0 {
                    b.design_mwh = info.DesignedCapacity;
                    b.full_mwh = info.FullChargedCapacity;
                }
                b.cycles = info.CycleCount;
                b.chemistry = String::from_utf8_lossy(&info.Chemistry).trim_matches(|c: char| c == '\0' || c == ' ').to_string();
            }
            let ws = BATTERY_WAIT_STATUS { BatteryTag: tag, ..Default::default() };
            let mut st = BATTERY_STATUS::default();
            DeviceIoControl(
                h,
                IOCTL_BATTERY_QUERY_STATUS,
                Some(&ws as *const _ as _),
                std::mem::size_of::<BATTERY_WAIT_STATUS>() as u32,
                Some(&mut st as *mut _ as _),
                std::mem::size_of::<BATTERY_STATUS>() as u32,
                None,
                None,
            )
            .ok()?;
            const UNKNOWN: u32 = 0xFFFF_FFFF;
            if st.Capacity != UNKNOWN {
                b.now_mwh = st.Capacity;
            }
            if st.Voltage != UNKNOWN {
                b.voltage_mv = st.Voltage;
            }
            b.rate_mw = (st.Rate != i32::MIN).then_some(st.Rate);
            Some(())
        })();
        let _ = CloseHandle(h);
        r
    }
}

// ---------------------------------------------------------------------------
// Power plans and modes.

#[derive(Clone, Debug, PartialEq)]
pub struct Plan {
    pub guid: GUID,
    pub name: String,
}

pub const BALANCED: GUID = GUID::from_u128(0x381b4222_f694_41f0_9685_ff5bb260df2e);

/// Every power plan, in Windows' order (no duplicates).
pub fn plans() -> Vec<Plan> {
    let mut out: Vec<Plan> = Vec::new();
    for i in 0.. {
        let mut g = GUID::zeroed();
        let mut size = std::mem::size_of::<GUID>() as u32;
        let r = unsafe { PowerEnumerate(None, None, None, ACCESS_SCHEME, i, Some(&mut g as *mut _ as *mut u8), &mut size) };
        if r.0 != 0 {
            break;
        }
        if !out.iter().any(|p| p.guid == g) {
            out.push(Plan { name: plan_name(&g), guid: g });
        }
    }
    out
}

fn plan_name(g: &GUID) -> String {
    let mut size = 0u32;
    unsafe {
        let _ = PowerReadFriendlyName(None, Some(g), None, None, None, &mut size);
        let mut buf = vec![0u16; size as usize / 2 + 1];
        if PowerReadFriendlyName(None, Some(g), None, None, Some(buf.as_mut_ptr() as *mut u8), &mut size).0 != 0 {
            return format!("{g:?}");
        }
        let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..n])
    }
}

pub fn active_plan() -> Option<GUID> {
    let mut p: *mut GUID = std::ptr::null_mut();
    unsafe {
        if PowerGetActiveScheme(None, &mut p).0 != 0 || p.is_null() {
            return None;
        }
        let g = *p;
        let _ = LocalFree(Some(HLOCAL(p as _)));
        Some(g)
    }
}

pub fn set_plan(g: &GUID) -> bool {
    unsafe { PowerSetActiveScheme(None, Some(g)).0 == 0 }
}

/// Windows' power mode (the slider in Settings › Power).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Efficiency,
    Balanced,
    Performance,
}

impl Mode {
    pub const ALL: [Mode; 3] = [Mode::Efficiency, Mode::Balanced, Mode::Performance];

    pub fn name(self) -> &'static str {
        match self {
            Mode::Efficiency => "Best efficiency",
            Mode::Balanced => "Balanced",
            Mode::Performance => "Best performance",
        }
    }

    fn guid(self) -> GUID {
        match self {
            Mode::Efficiency => GUID::from_u128(0x961cc777_2547_4f9d_8174_7d86181b8a7a),
            Mode::Balanced => GUID::zeroed(),
            Mode::Performance => GUID::from_u128(0xded574b5_45a0_4f42_8737_46345c09c238),
        }
    }
}

/// The overlay functions are exported by powrprof.dll but not in its
/// import library, so they are looked up at run time.
fn overlay_fn(name: &str) -> Option<unsafe extern "system" fn(*mut GUID) -> u32> {
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    unsafe {
        let lib = LoadLibraryW(windows::core::w!("powrprof.dll")).ok()?;
        let name = std::ffi::CString::new(name).ok()?;
        let f = GetProcAddress(lib, windows::core::PCSTR(name.as_ptr() as _))?;
        Some(std::mem::transmute::<unsafe extern "system" fn() -> isize, unsafe extern "system" fn(*mut GUID) -> u32>(f))
    }
}

/// The power mode in effect (only meaningful on the Balanced plan).
pub fn mode() -> Option<Mode> {
    let f = overlay_fn("PowerGetEffectiveOverlayScheme")?;
    let mut g = GUID::zeroed();
    if unsafe { f(&mut g) } != 0 {
        return None;
    }
    Some(Mode::ALL.into_iter().find(|m| m.guid() == g).unwrap_or(Mode::Balanced))
}

/// Sets the power mode, switching to the Balanced plan first (the mode
/// does nothing on other plans).
pub fn set_mode(m: Mode) -> bool {
    if active_plan() != Some(BALANCED) && !set_plan(&BALANCED) {
        return false;
    }
    let Some(f) = overlay_fn("PowerSetActiveOverlayScheme") else { return false };
    let mut g = m.guid();
    unsafe { f(&mut g) == 0 }
}

// ---------------------------------------------------------------------------
// Settings in the active plan, for plugged in (AC) and on battery (DC).

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Setting {
    group: GUID,
    id: GUID,
}

const SUB_PROCESSOR: GUID = GUID::from_u128(0x54533251_82be_4824_96c1_47b60b740d00);

/// CPU turbo boost: 0 off, 1 on, 2 aggressive, 3 efficient, 4 efficient aggressive.
pub const BOOST: Setting = Setting { group: SUB_PROCESSOR, id: GUID::from_u128(0xbe337238_0d82_4146_a960_4f3749d470c7) };
/// Maximum processor state, percent (99% keeps Intel CPUs out of turbo).
pub const MAX_STATE: Setting = Setting { group: SUB_PROCESSOR, id: GUID::from_u128(0xbc5038f7_23e0_4960_96da_33abaf5935ec) };
/// Battery level (percent) at which energy saver turns on: 0 never, 100 always.
pub const SAVER_AT: Setting = Setting {
    group: GUID::from_u128(0xde830923_a562_41af_a086_e3a2c6bad2da),
    id: GUID::from_u128(0xe69653ca_cf7f_4f05_aa73_cb833fa90ad4),
};

pub fn read(s: Setting, ac: bool) -> Option<u32> {
    let plan = active_plan()?;
    let mut v = 0u32;
    let r = unsafe {
        if ac {
            PowerReadACValueIndex(None, Some(&plan), Some(&s.group), Some(&s.id), &mut v).0
        } else {
            PowerReadDCValueIndex(None, Some(&plan), Some(&s.group), Some(&s.id), &mut v)
        }
    };
    (r == 0).then_some(v)
}

/// Changes a setting in the active plan and applies it straight away.
pub fn write(s: Setting, ac: bool, v: u32) -> bool {
    let Some(plan) = active_plan() else { return false };
    let r = unsafe {
        if ac {
            PowerWriteACValueIndex(None, &plan, Some(&s.group), Some(&s.id), v).0
        } else {
            PowerWriteDCValueIndex(None, &plan, Some(&s.group), Some(&s.id), v)
        }
    };
    r == 0 && set_plan(&plan)
}

// ---------------------------------------------------------------------------
// Profiles: everything above, set together.

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Profile {
    Saver,
    Balanced,
    Full,
}

impl Profile {
    pub const ALL: [Profile; 3] = [Profile::Saver, Profile::Balanced, Profile::Full];

    pub fn name(self) -> &'static str {
        match self {
            Profile::Saver => "Battery Saver",
            Profile::Balanced => "Balanced",
            Profile::Full => "Full Power",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Profile::Saver => "Longest battery: no turbo, 60 Hz, energy saver on",
            Profile::Balanced => "Windows' defaults: boost when needed, fast screen",
            Profile::Full => "Everything flat out for games and renders",
        }
    }

    /// Its name in config.toml.
    pub fn as_str(self) -> &'static str {
        match self {
            Profile::Saver => "saver",
            Profile::Balanced => "balanced",
            Profile::Full => "full",
        }
    }

    pub fn parse(s: &str) -> Option<Profile> {
        Profile::ALL.into_iter().find(|p| p.as_str().eq_ignore_ascii_case(s.trim()))
    }

    /// The matching Lenovo Legion mode (Quiet, Balanced, Performance).
    pub fn legion_mode(self) -> i32 {
        match self {
            Profile::Saver => 1,
            Profile::Balanced => 2,
            Profile::Full => 3,
        }
    }
}

/// Refresh rates worth offering: 60 Hz and up, without the 59/119 Hz
/// variants of 60/120.
pub fn refresh_choices(d: &Display) -> Vec<u32> {
    d.rates.iter().copied().filter(|&r| r >= 60 && !d.rates.contains(&(r + 1))).collect()
}

/// Sets the plan or mode, turbo, top speed, energy saver and refresh rate
/// for a profile (Lenovo's mode is set separately, through the admin
/// helper). Returns false if Windows refused any of it.
pub fn apply(p: Profile) -> bool {
    let mut ok = match p {
        Profile::Saver => set_mode(Mode::Efficiency),
        Profile::Balanced => set_mode(Mode::Balanced),
        Profile::Full => {
            let plans = plans();
            match plans.iter().find(|x| x.name.eq_ignore_ascii_case("High performance") || x.name.eq_ignore_ascii_case("Ultimate Performance")) {
                Some(plan) => set_plan(&plan.guid),
                None => set_mode(Mode::Performance),
            }
        }
    };
    // Settings go into whichever plan is now active.
    let (boost, max_dc, saver) = match p {
        Profile::Saver => (0, 99, 100),
        Profile::Balanced => (1, 100, 20),
        Profile::Full => (2, 100, 20),
    };
    for ac in [true, false] {
        ok &= write(BOOST, ac, boost);
    }
    ok &= write(MAX_STATE, true, 100);
    ok &= write(MAX_STATE, false, max_dc);
    ok &= write(SAVER_AT, false, saver);
    // Only the built-in screen: external monitors are left as they are.
    if let Some(d) = main_display() {
        let choices = refresh_choices(&d);
        let hz = if p == Profile::Saver { choices.first() } else { choices.last() };
        if let Some(&hz) = hz.filter(|&&hz| hz != d.hz) {
            ok &= set_refresh(&d.device, hz);
        }
    }
    ok
}

/// The power source last seen (0 unknown, 1 battery, 2 plugged in).
static LAST_SOURCE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Notes the power source now, so the next change can be told apart from
/// a battery level update.
pub fn remember_source() {
    let mut s = SYSTEM_POWER_STATUS::default();
    if unsafe { GetSystemPowerStatus(&mut s).is_ok() } {
        LAST_SOURCE.store(if s.ACLineStatus == 1 { 2 } else { 1 }, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Called when Windows reports a power change: applies the profile chosen
/// for the new power source, if it changed. Returns the profile applied.
pub fn on_power_change(cfg: &crate::config::Config) -> Option<Profile> {
    let mut s = SYSTEM_POWER_STATUS::default();
    unsafe { GetSystemPowerStatus(&mut s).ok()? };
    let ac = s.ACLineStatus == 1;
    let now = if ac { 2 } else { 1 };
    let before = LAST_SOURCE.swap(now, std::sync::atomic::Ordering::Relaxed);
    if before == 0 || before == now {
        return None; // the first reading, or not a plug/unplug
    }
    let p = Profile::parse(if ac { &cfg.power_on_ac } else { &cfg.power_on_battery })?;
    apply(p);
    Some(p)
}

// ---------------------------------------------------------------------------
// Display refresh rate.

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Display {
    /// GDI device name, e.g. `\\.\DISPLAY1`.
    pub device: String,
    /// "Laptop screen" for a built-in panel, else the monitor's name.
    pub name: String,
    /// A built-in panel (where a lower rate saves battery).
    pub internal: bool,
    pub width: u32,
    pub height: u32,
    pub hz: u32,
    /// Rates available at the current resolution, lowest first.
    pub rates: Vec<u32>,
    /// Display config ids: the adapter, its source (the desktop) and target (the screen).
    pub adapter: windows::Win32::Foundation::LUID,
    pub source: u32,
    pub target: u32,
    /// The monitor's device path (`\\?\DISPLAY#SDC420A#…`), for its EDID and colour profiles.
    pub monitor_path: String,
}

fn devmode() -> windows::Win32::Graphics::Gdi::DEVMODEW {
    windows::Win32::Graphics::Gdi::DEVMODEW { dmSize: std::mem::size_of::<windows::Win32::Graphics::Gdi::DEVMODEW>() as u16, ..Default::default() }
}

fn from_wide(buf: &[u16]) -> String {
    let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..n])
}

/// Every active display: built-in panels first, then the rest in Windows' order.
pub fn displays() -> Vec<Display> {
    use windows::Win32::Devices::Display::*;
    let mut out = Vec::new();
    unsafe {
        let (mut np, mut nm) = (0u32, 0u32);
        if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut np, &mut nm).0 != 0 {
            return out;
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); np as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); nm as usize];
        if QueryDisplayConfig(QDC_ONLY_ACTIVE_PATHS, &mut np, paths.as_mut_ptr(), &mut nm, modes.as_mut_ptr(), None).0 != 0 {
            return out;
        }
        paths.truncate(np as usize);
        for p in &paths {
            let mut src = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
            src.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
            src.header.size = std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
            src.header.adapterId = p.sourceInfo.adapterId;
            src.header.id = p.sourceInfo.id;
            if DisplayConfigGetDeviceInfo(&mut src.header) != 0 {
                continue;
            }
            let mut tgt = DISPLAYCONFIG_TARGET_DEVICE_NAME::default();
            tgt.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME;
            tgt.header.size = std::mem::size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32;
            tgt.header.adapterId = p.targetInfo.adapterId;
            tgt.header.id = p.targetInfo.id;
            let named = DisplayConfigGetDeviceInfo(&mut tgt.header) == 0;
            let tech = p.targetInfo.outputTechnology;
            let internal = tech == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL
                || tech == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EMBEDDED
                || tech == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_UDI_EMBEDDED
                || tech == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_LVDS;
            let device = from_wide(&src.viewGdiDeviceName);
            let monitor = if named { from_wide(&tgt.monitorFriendlyDeviceName) } else { String::new() };
            let monitor_path = if named { from_wide(&tgt.monitorDevicePath) } else { String::new() };
            let name = if internal { "Laptop screen".to_string() } else if monitor.is_empty() { device.trim_start_matches(r"\\.\").to_string() } else { monitor };
            if out.iter().any(|d: &Display| d.device == device) {
                continue; // a duplicated (mirrored) output
            }
            if let Some(mut d) = read_modes(&device, name, internal) {
                d.adapter = p.sourceInfo.adapterId;
                d.source = p.sourceInfo.id;
                d.target = p.targetInfo.id;
                d.monitor_path = monitor_path;
                out.push(d);
            }
        }
    }
    out.sort_by_key(|d| !d.internal);
    out
}

/// A display's current mode and the refresh rates at its resolution.
fn read_modes(device: &str, name: String, internal: bool) -> Option<Display> {
    use windows::Win32::Graphics::Gdi::{ENUM_CURRENT_SETTINGS, ENUM_DISPLAY_SETTINGS_MODE, EnumDisplaySettingsW};
    let w = crate::util::wide(device);
    let mut cur = devmode();
    unsafe { EnumDisplaySettingsW(PCWSTR(w.as_ptr()), ENUM_CURRENT_SETTINGS, &mut cur).ok().ok()? };
    let mut d = Display { device: device.to_string(), name, internal, width: cur.dmPelsWidth, height: cur.dmPelsHeight, hz: cur.dmDisplayFrequency, ..Default::default() };
    for i in 0.. {
        let mut m = devmode();
        if !unsafe { EnumDisplaySettingsW(PCWSTR(w.as_ptr()), ENUM_DISPLAY_SETTINGS_MODE(i), &mut m) }.as_bool() {
            break;
        }
        if m.dmPelsWidth == d.width && m.dmPelsHeight == d.height && m.dmBitsPerPel == cur.dmBitsPerPel && m.dmDisplayFrequency > 1 {
            d.rates.push(m.dmDisplayFrequency);
        }
    }
    d.rates.sort_unstable();
    d.rates.dedup();
    Some(d)
}

/// The display that matters for battery life: the built-in panel, or the
/// first display on a desktop.
pub fn main_display() -> Option<Display> {
    displays().into_iter().next()
}

/// Switches a display's refresh rate (kept after restarting).
pub fn set_refresh(device: &str, hz: u32) -> bool {
    use windows::Win32::Graphics::Gdi::{CDS_UPDATEREGISTRY, ChangeDisplaySettingsExW, DISP_CHANGE_SUCCESSFUL, DM_DISPLAYFREQUENCY, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW};
    let w = crate::util::wide(device);
    let mut m = devmode();
    unsafe {
        if !EnumDisplaySettingsW(PCWSTR(w.as_ptr()), ENUM_CURRENT_SETTINGS, &mut m).as_bool() {
            return false;
        }
        m.dmDisplayFrequency = hz;
        m.dmFields = DM_DISPLAYFREQUENCY;
        ChangeDisplaySettingsExW(PCWSTR(w.as_ptr()), Some(&m), None, CDS_UPDATEREGISTRY, None) == DISP_CHANGE_SUCCESSFUL
    }
}

// ---------------------------------------------------------------------------
// Processes.

/// What one program is using: every process with the same exe, added up.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Proc {
    pub name: String,
    pub pids: Vec<u32>,
    /// Share of the whole CPU (all cores), percent.
    pub cpu: f32,
    /// Its busiest GPU engine (3D, video, copy…), percent, as Task Manager shows.
    pub gpu: f32,
    /// Working set, bytes.
    pub mem: u64,
    /// Disk and network reads and writes, bytes per second.
    pub io: u64,
    pub threads: u32,
    /// Windows' efficiency mode is on (as in Task Manager).
    pub efficient: bool,
    pub path: Option<std::path::PathBuf>,
}

/// Samples processes; usage is measured between one call and the next.
pub struct Sampler {
    prev: HashMap<u32, (u64, u64)>,
    last: Option<Instant>,
    cores: u32,
    gpu: Option<GpuEngines>,
}

/// Windows' per-process GPU engine counters.
struct GpuEngines {
    query: isize,
    counter: isize,
}

impl GpuEngines {
    fn open() -> Option<Self> {
        use windows::Win32::System::Performance::{PDH_HCOUNTER, PDH_HQUERY, PdhAddEnglishCounterW, PdhCollectQueryData, PdhOpenQueryW};
        let mut q = PDH_HQUERY::default();
        let mut c = PDH_HCOUNTER::default();
        unsafe {
            if PdhOpenQueryW(None, 0, &mut q) != 0 {
                return None;
            }
            if PdhAddEnglishCounterW(q, windows::core::w!("\\GPU Engine(*)\\Utilization Percentage"), 0, &mut c) != 0 {
                windows::Win32::System::Performance::PdhCloseQuery(q);
                return None;
            }
            PdhCollectQueryData(q);
        }
        Some(Self { query: q.0 as isize, counter: c.0 as isize })
    }

    /// Each process's busiest engine type: (pid → percent).
    fn sample(&self) -> HashMap<u32, f32> {
        use windows::Win32::System::Performance::*;
        let mut per: HashMap<(u32, String), f32> = HashMap::new();
        unsafe {
            PdhCollectQueryData(PDH_HQUERY(self.query as *mut _));
            let c = PDH_HCOUNTER(self.counter as *mut _);
            let (mut size, mut count) = (0u32, 0u32);
            PdhGetFormattedCounterArrayW(c, PDH_FMT_DOUBLE, &mut size, &mut count, None);
            if size > 0 {
                let mut buf = vec![0u64; (size as usize).div_ceil(8)];
                let items = buf.as_mut_ptr() as *mut PDH_FMT_COUNTERVALUE_ITEM_W;
                if PdhGetFormattedCounterArrayW(c, PDH_FMT_DOUBLE, &mut size, &mut count, Some(items)) == 0 {
                    for it in std::slice::from_raw_parts(items, count as usize) {
                        if it.FmtValue.CStatus != 0 {
                            continue;
                        }
                        // "pid_1234_luid_0x…_phys_0_eng_3_engtype_VideoDecode"
                        let name = it.szName.to_string().unwrap_or_default();
                        let pid = name.strip_prefix("pid_").and_then(|r| r.split('_').next()).and_then(|p| p.parse().ok());
                        let engine = name.rsplit_once("engtype_").map(|(_, e)| e.to_string()).unwrap_or_default();
                        if let Some(pid) = pid {
                            *per.entry((pid, engine)).or_default() += it.FmtValue.Anonymous.doubleValue as f32;
                        }
                    }
                }
            }
        }
        let mut out: HashMap<u32, f32> = HashMap::new();
        for ((pid, _), v) in per {
            let e = out.entry(pid).or_default();
            *e = e.max(v.min(100.0));
        }
        out
    }
}

impl Drop for GpuEngines {
    fn drop(&mut self) {
        unsafe {
            windows::Win32::System::Performance::PdhCloseQuery(windows::Win32::System::Performance::PDH_HQUERY(self.query as *mut _));
        }
    }
}

fn ft(f: FILETIME) -> u64 {
    (f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64
}

impl Sampler {
    pub fn new() -> Self {
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get() as u32);
        Self { prev: HashMap::new(), last: None, cores, gpu: GpuEngines::open() }
    }

    /// Every running program, busiest first.
    pub fn sample(&mut self) -> Vec<Proc> {
        use windows::Win32::System::Diagnostics::ToolHelp::*;
        use windows::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
        use windows::Win32::System::Threading::*;
        let now = Instant::now();
        let secs = self.last.map_or(0.0, |t| now.duration_since(t).as_secs_f64());
        self.last = Some(now);
        let mut next = HashMap::new();
        let gpu = self.gpu.as_ref().map(|g| g.sample()).unwrap_or_default();
        let mut by_name: HashMap<String, Proc> = HashMap::new();
        unsafe {
            let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return Vec::new() };
            let mut e = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
            let mut ok = Process32FirstW(snap, &mut e).is_ok();
            while ok {
                let pid = e.th32ProcessID;
                let n = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(260);
                let name = String::from_utf16_lossy(&e.szExeFile[..n]);
                let p = by_name.entry(name.to_ascii_lowercase()).or_insert_with(|| Proc { name: name.clone(), ..Default::default() });
                p.pids.push(pid);
                p.threads += e.cntThreads;
                p.gpu = p.gpu.max(gpu.get(&pid).copied().unwrap_or(0.0));
                if pid != 0 {
                    if let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
                        let (mut c, mut x, mut k, mut u) = Default::default();
                        let cpu = if GetProcessTimes(h, &mut c, &mut x, &mut k, &mut u).is_ok() { ft(k) + ft(u) } else { 0 };
                        let mut io = IO_COUNTERS::default();
                        let io = if GetProcessIoCounters(h, &mut io).is_ok() { io.ReadTransferCount + io.WriteTransferCount + io.OtherTransferCount } else { 0 };
                        let mut mc = PROCESS_MEMORY_COUNTERS { cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32, ..Default::default() };
                        if K32GetProcessMemoryInfo(h, &mut mc, mc.cb).as_bool() {
                            p.mem += mc.WorkingSetSize as u64;
                        }
                        let mut pt = PROCESS_POWER_THROTTLING_STATE::default();
                        let size = std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32;
                        if GetProcessInformation(h, ProcessPowerThrottling, &mut pt as *mut _ as _, size).is_ok()
                            && pt.StateMask & PROCESS_POWER_THROTTLING_EXECUTION_SPEED != 0
                        {
                            p.efficient = true;
                        }
                        if p.path.is_none() {
                            p.path = image_path(h);
                        }
                        if let Some(&(pc, pio)) = self.prev.get(&pid).filter(|_| secs > 0.0) {
                            // CPU time is in 100 ns units, across every core.
                            p.cpu += (cpu.saturating_sub(pc) as f64 / 1e7 / secs / self.cores as f64 * 100.0) as f32;
                            p.io += (io.saturating_sub(pio) as f64 / secs) as u64;
                        }
                        next.insert(pid, (cpu, io));
                        let _ = CloseHandle(h);
                    }
                }
                ok = Process32NextW(snap, &mut e).is_ok();
            }
            let _ = CloseHandle(snap);
        }
        self.prev = next;
        let mut out: Vec<Proc> = by_name.into_values().filter(|p| p.pids != [0]).collect();
        out.sort_by(|a, b| b.cpu.total_cmp(&a.cpu).then(b.mem.cmp(&a.mem)));
        out
    }
}

fn image_path(h: HANDLE) -> Option<std::path::PathBuf> {
    use windows::Win32::System::Threading::{PROCESS_NAME_WIN32, QueryFullProcessImageNameW};
    let mut buf = [0u16; 1024];
    let mut n = buf.len() as u32;
    unsafe { QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, windows::core::PWSTR(buf.as_mut_ptr()), &mut n).ok()? };
    Some(String::from_utf16_lossy(&buf[..n as usize]).into())
}

/// Turns Windows' efficiency mode on or off for processes: lower priority
/// and slower, cooler cores, as Task Manager does. Returns how many changed.
pub fn set_efficiency(pids: &[u32], on: bool) -> usize {
    use windows::Win32::System::Threading::*;
    let mut n = 0;
    for &pid in pids {
        unsafe {
            let Ok(h) = OpenProcess(PROCESS_SET_INFORMATION, false, pid) else { continue };
            let st = PROCESS_POWER_THROTTLING_STATE {
                Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
                ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
                StateMask: if on { PROCESS_POWER_THROTTLING_EXECUTION_SPEED } else { 0 },
            };
            let size = std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32;
            let ok = SetProcessInformation(h, ProcessPowerThrottling, &st as *const _ as _, size).is_ok();
            let _ = SetPriorityClass(h, if on { IDLE_PRIORITY_CLASS } else { NORMAL_PRIORITY_CLASS });
            n += ok as usize;
            let _ = CloseHandle(h);
        }
    }
    n
}

/// Ends processes. Returns how many were ended.
pub fn end(pids: &[u32]) -> usize {
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_TERMINATE, TerminateProcess};
    let mut n = 0;
    for &pid in pids {
        unsafe {
            let Ok(h) = OpenProcess(PROCESS_TERMINATE, false, pid) else { continue };
            n += TerminateProcess(h, 1).is_ok() as usize;
            let _ = CloseHandle(h);
        }
    }
    n
}

/// "3 h 10 min".
pub fn duration_label(secs: u32) -> String {
    let (h, m) = (secs / 3600, secs % 3600 / 60);
    match h {
        0 => format!("{m} min"),
        _ => format!("{h} h {m} min"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_and_health() {
        assert_eq!(duration_label(11_400), "3 h 10 min");
        assert_eq!(duration_label(300), "5 min");
        let b = Battery { full_mwh: 85_300, design_mwh: 80_000, now_mwh: 68_250, rate_mw: Some(34_100), ..Default::default() };
        assert!((b.health().unwrap() - 106.6).abs() < 0.1);
        assert_eq!(b.secs_to_full(), Some(1800));
    }

    /// Reads everything (changes nothing) on this PC:
    /// `cargo test power_real -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn power_real() {
        println!("battery: {:?}", battery());
        println!("plans: {:?}", plans().iter().map(|p| &p.name).collect::<Vec<_>>());
        println!("active: {:?}  mode: {:?}", active_plan().map(|g| plan_name(&g)), mode());
        for (name, s) in [("boost", BOOST), ("max state", MAX_STATE), ("saver at", SAVER_AT)] {
            println!("{name}: AC {:?} DC {:?}", read(s, true), read(s, false));
        }
        for d in displays() {
            println!("display: {d:?}");
        }
        let mut s = Sampler::new();
        s.sample();
        std::thread::sleep(std::time::Duration::from_millis(800));
        let t = Instant::now();
        let p = s.sample();
        println!("{} programs in {:.1} ms", p.len(), t.elapsed().as_secs_f64() * 1000.0);
        for p in p.iter().take(8) {
            println!("  {:<28} {:>5.1}% gpu {:>5.1}%  {:>6} MB  {:>8} B/s  x{} {}", p.name, p.cpu, p.gpu, p.mem >> 20, p.io, p.pids.len(), if p.efficient { "eco" } else { "" });
        }
    }
}
