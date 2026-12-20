//! Colour management: what colours each screen can show, which colour
//! profile Windows uses for it, and changing that profile.
//!
//! - A screen's *native gamut* (the range of colours it can show) comes from
//!   the primaries in its EDID, which every monitor reports to Windows.
//! - Its *colour profile* (an ICC file) tells Windows and colour-managed apps
//!   how the screen really behaves. Laptops often ship factory-calibrated
//!   profiles; "MHC2" profiles go further and make Windows correct every app
//!   on that screen (e.g. clamping a wide-gamut panel to sRGB).
//!
//! Screens with different gamuts and profiles show the same picture
//! differently, which is what the Colour page explains and fixes.

use std::path::{Path, PathBuf};

use crate::power::Display;

/// CIE 1931 xy chromaticities of a colour space's red, green and blue
/// primaries and its white point.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Chroma {
    pub r: (f32, f32),
    pub g: (f32, f32),
    pub b: (f32, f32),
    pub w: (f32, f32),
}

impl Chroma {
    pub const SRGB: Chroma = Chroma { r: (0.640, 0.330), g: (0.300, 0.600), b: (0.150, 0.060), w: (0.3127, 0.3290) };
    pub const P3: Chroma = Chroma { r: (0.680, 0.320), g: (0.265, 0.690), b: (0.150, 0.060), w: (0.3127, 0.3290) };
    #[cfg(test)]
    pub const ADOBE: Chroma = Chroma { r: (0.640, 0.330), g: (0.210, 0.710), b: (0.150, 0.060), w: (0.3127, 0.3290) };

    fn triangle(&self) -> [(f32, f32); 3] {
        [self.r, self.g, self.b]
    }

    /// How much of `other`'s gamut this one covers, 0–1 (in xy).
    pub fn coverage(&self, other: &Chroma) -> f32 {
        let a = area(&other.triangle());
        if a <= 0.0 {
            return 0.0;
        }
        (area(&clip(&other.triangle(), &self.triangle())) / a).clamp(0.0, 1.0)
    }

    /// Correlated colour temperature of the white point (McCamy), kelvin.
    pub fn white_k(&self) -> f32 {
        let (x, y) = self.w;
        let n = (x - 0.3320) / (0.1858 - y);
        449.0 * n.powi(3) + 3525.0 * n.powi(2) + 6823.3 * n + 5520.33
    }

    /// The closest named colour space, if it's close: "sRGB", "DCI-P3", "Adobe RGB".
    #[cfg(test)]
    pub fn named(&self) -> Option<&'static str> {
        let d = |c: &Chroma| [(self.r, c.r), (self.g, c.g), (self.b, c.b)].iter().map(|((a, b), (c, d))| (a - c).abs() + (b - d).abs()).sum::<f32>();
        [("sRGB", Chroma::SRGB), ("DCI-P3", Chroma::P3), ("Adobe RGB", Chroma::ADOBE)]
            .into_iter()
            .map(|(n, c)| (n, d(&c)))
            .filter(|(_, d)| *d < 0.03)
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(n, _)| n)
    }
}

/// Polygon area (shoelace), always positive.
fn area(p: &[(f32, f32)]) -> f32 {
    let n = p.len();
    (0..n).map(|i| p[i].0 * p[(i + 1) % n].1 - p[(i + 1) % n].0 * p[i].1).sum::<f32>().abs() / 2.0
}

/// `subject` clipped to the convex polygon `clipper` (Sutherland–Hodgman).
fn clip(subject: &[(f32, f32)], clipper: &[(f32, f32)]) -> Vec<(f32, f32)> {
    // Work counter-clockwise.
    let mut c = clipper.to_vec();
    let signed: f32 = (0..c.len()).map(|i| c[i].0 * c[(i + 1) % c.len()].1 - c[(i + 1) % c.len()].0 * c[i].1).sum();
    if signed < 0.0 {
        c.reverse();
    }
    let inside = |p: (f32, f32), a: (f32, f32), b: (f32, f32)| (b.0 - a.0) * (p.1 - a.1) - (b.1 - a.1) * (p.0 - a.0) >= 0.0;
    let cross = |p: (f32, f32), q: (f32, f32), a: (f32, f32), b: (f32, f32)| {
        let (a1, b1) = (q.1 - p.1, p.0 - q.0);
        let c1 = a1 * p.0 + b1 * p.1;
        let (a2, b2) = (b.1 - a.1, a.0 - b.0);
        let c2 = a2 * a.0 + b2 * a.1;
        let det = a1 * b2 - a2 * b1;
        if det.abs() < 1e-9 { p } else { ((b2 * c1 - b1 * c2) / det, (a1 * c2 - a2 * c1) / det) }
    };
    let mut out = subject.to_vec();
    for i in 0..c.len() {
        let (a, b) = (c[i], c[(i + 1) % c.len()]);
        let input = std::mem::take(&mut out);
        for j in 0..input.len() {
            let (p, q) = (input[j], input[(j + 1) % input.len()]);
            match (inside(p, a, b), inside(q, a, b)) {
                (true, true) => out.push(q),
                (true, false) => out.push(cross(p, q, a, b)),
                (false, true) => {
                    out.push(cross(p, q, a, b));
                    out.push(q);
                }
                (false, false) => {}
            }
        }
        if out.is_empty() {
            break;
        }
    }
    out
}

// ---------------------------------------------------------------------------
// EDID.

/// The primaries and white point a monitor reports in its EDID, plus its
/// three-letter maker and product code ("SDC", "420A").
pub fn edid(monitor_path: &str) -> Option<(Chroma, String)> {
    use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_BINARY, RegGetValueW};
    // "\\?\DISPLAY#SDC420A#4&7ff350c&0&UID8388688#{…}" → Enum\DISPLAY\SDC420A\4&7ff350c&0&UID8388688
    let parts: Vec<&str> = monitor_path.trim_start_matches(r"\\?\").split('#').collect();
    if parts.len() < 3 {
        return None;
    }
    let key = crate::util::wide(&format!(r"SYSTEM\CurrentControlSet\Enum\{}\{}\{}\Device Parameters", parts[0], parts[1], parts[2]));
    let mut buf = [0u8; 1024];
    let mut size = buf.len() as u32;
    unsafe {
        RegGetValueW(HKEY_LOCAL_MACHINE, windows::core::PCWSTR(key.as_ptr()), windows::core::w!("EDID"), RRF_RT_REG_BINARY, None, Some(buf.as_mut_ptr() as _), Some(&mut size)).ok().ok()?;
    }
    parse_edid(&buf[..size as usize]).map(|c| (c, parts[1].to_string()))
}

fn parse_edid(e: &[u8]) -> Option<Chroma> {
    if e.len() < 35 || e[..8] != [0, 255, 255, 255, 255, 255, 255, 0] {
        return None;
    }
    let lo = |byte: u8, shift: u8| ((byte >> shift) & 3) as u16;
    let v = |hi: u8, low: u16| ((hi as u16) << 2 | low) as f32 / 1024.0;
    let (rg, bw) = (e[25], e[26]);
    let c = Chroma {
        r: (v(e[27], lo(rg, 6)), v(e[28], lo(rg, 4))),
        g: (v(e[29], lo(rg, 2)), v(e[30], lo(rg, 0))),
        b: (v(e[31], lo(bw, 6)), v(e[32], lo(bw, 4))),
        w: (v(e[33], lo(bw, 2)), v(e[34], lo(bw, 0))),
    };
    (c.w.1 > 0.0 && c.r.0 > 0.0).then_some(c)
}

// ---------------------------------------------------------------------------
// ICC profiles.

#[derive(Clone, Debug, PartialEq)]
pub struct Profile {
    /// File name in Windows' colour folder, e.g. "TPLCD_420A_sRGB.icm".
    pub file: String,
    /// The profile's own description.
    pub name: String,
    /// The colour space it describes (or makes the screen show, for MHC2).
    pub chroma: Option<Chroma>,
    /// Windows corrects every app with it (a hardware calibration profile).
    pub mhc2: bool,
    /// From a factory calibration report next to it: mean and max ΔE2000.
    pub delta_e: Option<(f32, f32)>,
}

impl Profile {
    /// "sRGB · factory calibrated (ΔE 0.27)".
    #[cfg(test)]
    pub fn label(&self) -> String {
        let mut s = self.name.clone();
        if let Some((mean, _)) = self.delta_e {
            s.push_str(&format!(" · factory calibrated, ΔE {mean:.2}"));
        }
        s
    }
}

/// Windows' colour profile folder.
pub fn color_dir() -> PathBuf {
    use windows::Win32::UI::ColorSystem::GetColorDirectoryW;
    let mut buf = [0u16; 512];
    let mut size = (buf.len() * 2) as u32;
    unsafe {
        if GetColorDirectoryW(windows::core::PCWSTR::null(), Some(windows::core::PWSTR(buf.as_mut_ptr())), &mut size).as_bool() {
            let n = buf.iter().position(|&c| c == 0).unwrap_or(0);
            return PathBuf::from(String::from_utf16_lossy(&buf[..n]));
        }
    }
    PathBuf::from(std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".into())).join(r"System32\spool\drivers\color")
}

/// Reads a profile's description, primaries and calibration report.
pub fn read_profile(path: &Path) -> Option<Profile> {
    let data = std::fs::read(path).ok()?;
    let file = path.file_name()?.to_string_lossy().into_owned();
    let mut p = parse_icc(&data)?;
    if p.name.is_empty() {
        p.name = file.rsplit_once('.').map_or(file.clone(), |(n, _)| n.to_string());
    }
    // Factory calibration tools leave "<profile>_Quality.txt" with ΔE results.
    let report = path.with_file_name(format!("{}_Quality.txt", file.rsplit_once('.').map_or(file.as_str(), |(n, _)| n)));
    if let Ok(t) = std::fs::read_to_string(report) {
        let num = |key: &str| t.lines().find_map(|l| l.trim().strip_prefix(key)).and_then(|r| r.trim().trim_start_matches('=').split_whitespace().next()?.parse().ok());
        if let (Some(mean), Some(max)) = (num("dE2000 mean"), num("dE2000 max")) {
            p.delta_e = Some((mean, max));
        }
    }
    p.file = file;
    Some(p)
}

/// Parses a display profile: description, primaries (with the D50
/// adaptation undone, so they're the real colours) and whether it's MHC2.
fn parse_icc(d: &[u8]) -> Option<Profile> {
    let u32_at = |o: usize| d.get(o..o + 4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]));
    let s15 = |o: usize| u32_at(o).map(|v| v as i32 as f32 / 65536.0);
    if d.len() < 132 || &d[36..40] != b"acsp" {
        return None;
    }
    let count = u32_at(128)? as usize;
    let mut tags = std::collections::HashMap::new();
    for i in 0..count.min(200) {
        let o = 132 + i * 12;
        let (sig, off, len) = (d.get(o..o + 4)?, u32_at(o + 4)? as usize, u32_at(o + 8)? as usize);
        tags.insert(sig.to_vec(), (off, len));
    }
    let xyz = |sig: &[u8]| -> Option<[f32; 3]> {
        let &(o, _) = tags.get(sig)?;
        Some([s15(o + 8)?, s15(o + 12)?, s15(o + 16)?])
    };
    let name = tags.get(&b"desc".to_vec()).map_or(String::new(), |&(o, len)| desc_text(d.get(o..o + len).unwrap_or(&[])));
    let mhc2 = tags.contains_key(&b"MHC2".to_vec());
    let chroma = (|| {
        let (r, g, b, w) = (xyz(b"rXYZ")?, xyz(b"gXYZ")?, xyz(b"bXYZ")?, xyz(b"wtpt").unwrap_or([0.9642, 1.0, 0.8249]));
        // Undo the chromatic adaptation to D50 when the profile records it.
        let undo = tags.get(&b"chad".to_vec()).and_then(|&(o, _)| {
            let m: Vec<f32> = (0..9).filter_map(|i| s15(o + 8 + i * 4)).collect();
            (m.len() == 9).then(|| invert([[m[0], m[1], m[2]], [m[3], m[4], m[5]], [m[6], m[7], m[8]]])).flatten()
        });
        let fix = |v: [f32; 3]| undo.map_or(v, |m| mul(&m, v));
        let xy = |v: [f32; 3]| {
            let s = v[0] + v[1] + v[2];
            (s > 0.0).then(|| (v[0] / s, v[1] / s))
        };
        // White: the sum of the primaries is the white the profile maps to.
        let (rr, gg, bb) = (fix(r), fix(g), fix(b));
        let white = xy([rr[0] + gg[0] + bb[0], rr[1] + gg[1] + bb[1], rr[2] + gg[2] + bb[2]]).or_else(|| xy(fix(w)))?;
        Some(Chroma { r: xy(rr)?, g: xy(gg)?, b: xy(bb)?, w: white })
    })();
    Some(Profile { file: String::new(), name, chroma, mhc2, delta_e: None })
}

/// Text of a `desc` tag (ICC v2 `desc` or v4 `mluc`).
fn desc_text(t: &[u8]) -> String {
    let u32_at = |o: usize| t.get(o..o + 4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize);
    match t.get(0..4) {
        Some(b"desc") => {
            let n = u32_at(8).unwrap_or(0);
            String::from_utf8_lossy(t.get(12..12 + n).unwrap_or(&[])).trim_end_matches('\0').trim().to_string()
        }
        Some(b"mluc") => {
            let (Some(len), Some(off)) = (u32_at(20), u32_at(24)) else { return String::new() };
            let units: Vec<u16> = t.get(off..off + len).unwrap_or(&[]).chunks_exact(2).map(|c| u16::from_be_bytes([c[0], c[1]])).collect();
            String::from_utf16_lossy(&units).trim_end_matches('\0').trim().to_string()
        }
        _ => String::new(),
    }
}

fn mul(m: &[[f32; 3]; 3], v: [f32; 3]) -> [f32; 3] {
    [0, 1, 2].map(|i| m[i][0] * v[0] + m[i][1] * v[1] + m[i][2] * v[2])
}

fn invert(m: [[f32; 3]; 3]) -> Option<[[f32; 3]; 3]> {
    let det = m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1]) - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
        + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0]);
    if det.abs() < 1e-9 {
        return None;
    }
    let c = |a: usize, b: usize, c: usize, d: usize| (m[a][b] * m[c][d] - m[a][d] * m[c][b]) / det;
    Some([
        [c(1, 1, 2, 2), -c(0, 1, 2, 2), c(0, 1, 1, 2)],
        [-c(1, 0, 2, 2), c(0, 0, 2, 2), -c(0, 0, 1, 2)],
        [c(1, 0, 2, 1), -c(0, 0, 2, 1), c(0, 0, 1, 1)],
    ])
}

/// Every display profile installed (monitor-class ICC files).
pub fn installed() -> Vec<Profile> {
    let dir = color_dir();
    let Ok(rd) = std::fs::read_dir(&dir) else { return Vec::new() };
    let mut out: Vec<Profile> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("icm") || x.eq_ignore_ascii_case("icc")))
        .filter(|p| std::fs::read(p).ok().is_some_and(|d| d.get(12..16) == Some(b"mntr")))
        .filter_map(|p| read_profile(&p))
        .collect();
    out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    out
}

// ---------------------------------------------------------------------------
// Screens.

/// What the Colour page shows about one screen.
#[derive(Clone, Debug, PartialEq)]
pub struct Screen {
    pub display: Display,
    /// Native gamut from the EDID, and the panel's product code.
    pub native: Option<Chroma>,
    pub product: String,
    /// HDR: (supported, on).
    pub hdr: (bool, bool),
    /// Windows 11's Auto Color Management (wide colour mode): (supported, on).
    /// When on, Windows colour-corrects everything on the screen from its EDID.
    pub acm: (bool, bool),
    pub bits: u32,
    /// The profile Windows uses for it now, and the others associated with it.
    pub profile: Option<Profile>,
    pub associated: Vec<String>,
}

impl Screen {
    /// The colours ordinary (sRGB) content actually shows in: sRGB when
    /// Windows manages colour (Auto Color Management or HDR), the profile's
    /// for a calibration (MHC2) profile, otherwise the panel's own.
    pub fn effective(&self) -> Option<Chroma> {
        if self.acm.1 || self.hdr.1 {
            return Some(Chroma::SRGB);
        }
        match &self.profile {
            Some(p) if p.mhc2 => p.chroma.or(self.native),
            _ => self.native,
        }
    }

    /// A short name for the colour mode: "Calibrated: sRGB", "Auto colour management", "Uncorrected".
    pub fn mode_label(&self) -> String {
        if self.hdr.1 {
            "HDR".into()
        } else if self.acm.1 {
            "Auto colour management".into()
        } else if let Some(p) = self.profile.as_ref().filter(|p| p.mhc2) {
            format!("Calibrated: {}", short_name(p, &self.product))
        } else {
            "Uncorrected".into()
        }
    }

    /// Profiles worth offering: its own, then generic ones (not another
    /// panel's factory profiles).
    pub fn choices(&self, all: &[Profile]) -> Vec<Profile> {
        let mine = |p: &Profile| self.associated.iter().any(|a| a.eq_ignore_ascii_case(&p.file)) || (!self.product.is_empty() && p.file.contains(&self.product[self.product.len().saturating_sub(4)..]));
        let other_panel = |p: &Profile| p.file.starts_with("TPLCD_") || p.delta_e.is_some();
        let mut out: Vec<Profile> = all.iter().filter(|p| mine(p)).cloned().collect();
        out.extend(all.iter().filter(|p| !mine(p) && !other_panel(p)).cloned());
        out
    }
}

/// A profile's name without the panel code it starts with ("SDC420A_sRGB" → "sRGB").
pub fn short_name(p: &Profile, product: &str) -> String {
    let n = p.name.as_str();
    let code = &product[product.len().saturating_sub(4)..];
    match n.split_once('_') {
        Some((head, rest)) if !code.is_empty() && head.ends_with(code) => rest.to_string(),
        _ => n.to_string(),
    }
}

/// Windows 11 24H2's colour mode query and wide colour switch (wingdi.h),
/// newer than the `windows` crate's bindings.
const GET_ADVANCED_COLOR_INFO_2: i32 = 15;
const SET_WCG_STATE: i32 = 17;

#[repr(C)]
#[derive(Default)]
struct AdvancedColorInfo2 {
    header: windows::Win32::Devices::Display::DISPLAYCONFIG_DEVICE_INFO_HEADER,
    value: u32,
    encoding: i32,
    bits: u32,
    /// 0 SDR, 1 wide colour, 2 HDR.
    mode: i32,
}

#[repr(C)]
struct SetWcgState {
    header: windows::Win32::Devices::Display::DISPLAYCONFIG_DEVICE_INFO_HEADER,
    value: u32,
}

/// Auto Color Management: (supported, on), where Windows can tell.
fn read_acm(d: &Display) -> Option<(bool, bool)> {
    use windows::Win32::Devices::Display::*;
    let mut i = AdvancedColorInfo2::default();
    i.header.r#type = DISPLAYCONFIG_DEVICE_INFO_TYPE(GET_ADVANCED_COLOR_INFO_2);
    i.header.size = std::mem::size_of::<AdvancedColorInfo2>() as u32;
    i.header.adapterId = d.adapter;
    i.header.id = d.target;
    (unsafe { DisplayConfigGetDeviceInfo(&mut i.header) } == 0).then_some((i.value & (1 << 6) != 0, i.mode == 1))
}

/// Turns Auto Color Management on or off for a screen.
pub fn set_acm(s: &Screen, on: bool) -> Result<(), String> {
    use windows::Win32::Devices::Display::*;
    let mut st = SetWcgState { header: DISPLAYCONFIG_DEVICE_INFO_HEADER::default(), value: on as u32 };
    st.header.r#type = DISPLAYCONFIG_DEVICE_INFO_TYPE(SET_WCG_STATE);
    st.header.size = std::mem::size_of::<SetWcgState>() as u32;
    st.header.adapterId = s.display.adapter;
    st.header.id = s.display.target;
    match unsafe { DisplayConfigSetDeviceInfo(&st.header) } {
        0 => Ok(()),
        e => Err(format!("Windows refused (error {e})")),
    }
}

fn scope(d: &Display) -> windows::Win32::UI::ColorSystem::WCS_PROFILE_MANAGEMENT_SCOPE {
    use windows::Win32::UI::ColorSystem::*;
    unsafe { ColorProfileGetDisplayUserScope(d.adapter, d.source) }.unwrap_or(WCS_PROFILE_MANAGEMENT_SCOPE_CURRENT_USER)
}

fn subtype(hdr_on: bool) -> windows::Win32::UI::ColorSystem::COLORPROFILESUBTYPE {
    use windows::Win32::UI::ColorSystem::*;
    if hdr_on { CPST_EXTENDED_DISPLAY_COLOR_MODE } else { CPST_STANDARD_DISPLAY_COLOR_MODE }
}

/// Every active screen with its colour details.
pub fn screens() -> Vec<Screen> {
    crate::power::displays().into_iter().map(read_screen).collect()
}

fn read_screen(d: Display) -> Screen {
    use windows::Win32::Devices::Display::*;
    use windows::Win32::UI::ColorSystem::*;
    let (native, product) = edid(&d.monitor_path).map_or((None, String::new()), |(c, p)| (Some(c), p));
    let mut info = DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO::default();
    info.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO;
    info.header.size = std::mem::size_of::<DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO>() as u32;
    info.header.adapterId = d.adapter;
    info.header.id = d.target;
    let (hdr, bits) = if unsafe { DisplayConfigGetDeviceInfo(&mut info.header) } == 0 {
        let v = unsafe { info.Anonymous.value };
        ((v & 1 != 0, v & 2 != 0), info.bitsPerColorChannel)
    } else {
        ((false, false), 0)
    };
    let sc = scope(&d);
    let dir = color_dir();
    let take = |p: windows::core::PWSTR| -> String {
        let s = unsafe { p.to_string() }.unwrap_or_default();
        unsafe {
            let _ = windows::Win32::Foundation::LocalFree(Some(windows::Win32::Foundation::HLOCAL(p.0 as _)));
        }
        s
    };
    let default = unsafe { ColorProfileGetDisplayDefault(sc, d.adapter, d.source, CPT_ICC, subtype(hdr.1)) }.ok().map(take).filter(|s| !s.is_empty());
    let mut associated = Vec::new();
    unsafe {
        let (mut list, mut n) = (std::ptr::null_mut(), 0u32);
        if ColorProfileGetDisplayList(sc, d.adapter, d.source, &mut list, &mut n).is_ok() && !list.is_null() {
            for i in 0..n as usize {
                associated.push((*list.add(i)).to_string().unwrap_or_default());
            }
            let _ = windows::Win32::Foundation::LocalFree(Some(windows::Win32::Foundation::HLOCAL(list as _)));
        }
    }
    let profile = default.and_then(|f| read_profile(&dir.join(Path::new(&f).file_name().unwrap_or_default())));
    let acm = read_acm(&d).unwrap_or((false, false));
    Screen { display: d, native, product, hdr, acm, bits, profile, associated }
}

/// Makes `file` (already in Windows' colour folder) the screen's profile,
/// for this user (no admin rights needed).
pub fn set_profile(s: &Screen, file: &str) -> Result<(), String> {
    use windows::Win32::UI::ColorSystem::*;
    let w = crate::util::wide(file);
    let path = crate::util::wide(&s.display.monitor_path);
    unsafe {
        // Per-user settings for this screen, so no admin rights are needed.
        if !s.display.monitor_path.is_empty() {
            let _ = WcsSetUsePerUserProfiles(windows::core::PCWSTR(path.as_ptr()), u32::from_be_bytes(*b"mntr"), true);
        }
        let d = &s.display;
        if ColorProfileAddDisplayAssociation(WCS_PROFILE_MANAGEMENT_SCOPE_CURRENT_USER, windows::core::PCWSTR(w.as_ptr()), d.adapter, d.source, true, s.hdr.1).is_ok() {
            return Ok(());
        }
        ColorProfileSetDisplayDefaultAssociation(WCS_PROFILE_MANAGEMENT_SCOPE_CURRENT_USER, windows::core::PCWSTR(w.as_ptr()), CPT_ICC, subtype(s.hdr.1), d.adapter, d.source)
            .map_err(|e| e.message())
    }
}

/// Plain-English reasons two screens look different, most important first.
pub fn differences(screens: &[Screen]) -> Vec<String> {
    let mut out = Vec::new();
    for (i, a) in screens.iter().enumerate() {
        for b in &screens[i + 1..] {
            let (Some(ca), Some(cb)) = (a.effective(), b.effective()) else { continue };
            let (pa, pb) = (ca.coverage(&Chroma::P3), cb.coverage(&Chroma::P3));
            let (na, nb) = (&a.display.name, &b.display.name);
            if (pa - pb).abs() > 0.12 {
                let (wide, narrow, ws) = if pa > pb { (na, nb, a) } else { (nb, na, b) };
                let fix = if ws.acm.0 {
                    "turn on Auto colour management for it below".to_string()
                } else {
                    "switch it to its sRGB mode (in the monitor's own menu, or an sRGB profile below)".to_string()
                };
                out.push(format!(
                    "{wide} shows ordinary colours stretched over a wider range ({:.0}% of DCI-P3) than {narrow} ({:.0}%), so reds and greens look more vivid on it. To match, {fix}.",
                    pa.max(pb) * 100.0,
                    pa.min(pb) * 100.0
                ));
            }
            let (ka, kb) = (ca.white_k(), cb.white_k());
            if (ka - kb).abs() > 400.0 {
                let (cool, warm) = if ka > kb { (na, nb) } else { (nb, na) };
                out.push(format!("{cool}'s white is cooler (bluer, about {:.0} K) than {warm}'s ({:.0} K).", ka.max(kb), ka.min(kb)));
            }
            if a.hdr.1 != b.hdr.1 {
                let (on, off) = if a.hdr.1 { (na, nb) } else { (nb, na) };
                out.push(format!("HDR is on for {on} but off for {off}, which changes brightness and colour."));
            }
            let managed = |s: &Screen| s.acm.1 || s.hdr.1 || s.profile.as_ref().is_some_and(|p| p.mhc2);
            if managed(a) != managed(b) {
                let (cal, raw) = if managed(a) { (a, nb) } else { (b, na) };
                out.push(format!("{} is colour-corrected ({}), while {raw} shows colours uncorrected.", cal.display.name, cal.mode_label()));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gamut_coverage() {
        assert!((Chroma::SRGB.coverage(&Chroma::SRGB) - 1.0).abs() < 1e-4);
        assert!((Chroma::P3.coverage(&Chroma::SRGB) - 1.0).abs() < 1e-4, "P3 contains sRGB");
        let c = Chroma::SRGB.coverage(&Chroma::P3);
        assert!((0.70..0.76).contains(&c), "sRGB is ~74% of P3 in xy: {c}");
        assert!((Chroma::SRGB.white_k() - 6504.0).abs() < 30.0);
        assert_eq!(Chroma::P3.named(), Some("DCI-P3"));
    }

    #[test]
    fn parses_edid_primaries() {
        // An sRGB-ish EDID block: chromaticity bytes 25–34.
        let mut e = vec![0u8; 128];
        e[..8].copy_from_slice(&[0, 255, 255, 255, 255, 255, 255, 0]);
        e[25..35].copy_from_slice(&[0xEE, 0x91, 0xA3, 0x54, 0x4C, 0x99, 0x26, 0x0F, 0x50, 0x54]);
        let c = parse_edid(&e).unwrap();
        assert!((c.r.0 - 0.640).abs() < 0.005 && (c.g.1 - 0.600).abs() < 0.005 && (c.w.0 - 0.313).abs() < 0.005, "{c:?}");
    }

    /// Reads every screen and profile on this PC (changes nothing):
    /// `cargo test icc_real -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn icc_real() {
        for s in screens() {
            println!(
                "{} ({}): native {:?} sRGB {:.0}% P3 {:.0}% {:.0} K, hdr {:?}, {} bit",
                s.display.name,
                s.product,
                s.native.and_then(|c| c.named()),
                s.native.map_or(0.0, |c| c.coverage(&Chroma::SRGB) * 100.0),
                s.native.map_or(0.0, |c| c.coverage(&Chroma::P3) * 100.0),
                s.native.map_or(0.0, |c| c.white_k()),
                s.hdr,
                s.bits
            );
            println!("   mode: {}  acm {:?}", s.mode_label(), s.acm);
            println!("   profile: {:?}", s.profile.as_ref().map(|p| (p.label(), p.mhc2, p.chroma.and_then(|c| c.named()))));
            println!("   associated: {:?}", s.associated);
            let all = installed();
            println!("   choices: {:?}", s.choices(&all).iter().map(|p| p.file.clone()).collect::<Vec<_>>());
        }
        println!("differences: {:#?}", differences(&screens()));
    }
}
