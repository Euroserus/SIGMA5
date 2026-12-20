//! The PC's drives: letters, labels, capacity, and which ones are cloud
//! drives (Google Drive for desktop mounts a virtual "Google Drive" volume).

use std::path::PathBuf;

use windows::Win32::Storage::FileSystem::{GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW};
use windows::core::PCWSTR;

use crate::util::wide;

const DRIVE_REMOVABLE: u32 = 2;
const DRIVE_FIXED: u32 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// An internal disk.
    Fixed,
    /// A USB stick or SD card.
    Removable,
    /// A cloud drive's virtual volume (files may only be in the cloud).
    Cloud,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Drive {
    pub letter: char,
    pub label: String,
    pub kind: Kind,
    pub total: u64,
    pub free: u64,
}

impl Drive {
    /// "C:\".
    pub fn root(&self) -> PathBuf {
        PathBuf::from(format!("{}:\\", self.letter))
    }

    pub fn used(&self) -> u64 {
        self.total.saturating_sub(self.free)
    }

    /// "GALAXIA (C:)", or "Local Disk (C:)" without a label.
    pub fn title(&self) -> String {
        let label = if self.label.is_empty() { "Local Disk" } else { &self.label };
        format!("{label} ({}:)", self.letter)
    }
}

/// Every mounted fixed, removable and cloud drive, in letter order.
pub fn list() -> Vec<Drive> {
    let mask = unsafe { GetLogicalDrives() };
    (0..26u8)
        .filter(|i| mask & (1 << i) != 0)
        .filter_map(|i| {
            let letter = (b'A' + i) as char;
            let root = wide(&format!("{letter}:\\"));
            let ty = unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) };
            if ty != DRIVE_FIXED && ty != DRIVE_REMOVABLE {
                return None;
            }
            let mut name = [0u16; 128];
            let mut fs = [0u16; 32];
            // An empty card reader fails here.
            unsafe { GetVolumeInformationW(PCWSTR(root.as_ptr()), Some(&mut name), None, None, None, Some(&mut fs)).ok()? };
            let label = from_wide(&name);
            let (mut total, mut free) = (0u64, 0u64);
            unsafe { GetDiskFreeSpaceExW(PCWSTR(root.as_ptr()), None, Some(&mut total), Some(&mut free)).ok()? };
            let kind = if is_cloud_label(&label) {
                Kind::Cloud
            } else if ty == DRIVE_REMOVABLE {
                Kind::Removable
            } else {
                Kind::Fixed
            };
            Some(Drive { letter, label, kind, total, free })
        })
        .collect()
}

fn from_wide(buf: &[u16]) -> String {
    let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..n])
}

/// Virtual volumes made by cloud sync apps.
fn is_cloud_label(label: &str) -> bool {
    label.eq_ignore_ascii_case("Google Drive")
}

/// Bytes as "1.2 GB" (powers of 1024, like Explorer).
pub fn size_label(b: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = b as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    match u {
        0 => format!("{b} B"),
        _ if v >= 100.0 => format!("{v:.0} {}", UNITS[u]),
        _ => format!("{v:.1} {}", UNITS[u]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(size_label(0), "0 B");
        assert_eq!(size_label(1023), "1023 B");
        assert_eq!(size_label(1536), "1.5 KB");
        assert_eq!(size_label(250 * 1024 * 1024 * 1024), "250 GB");
        assert_eq!(size_label(3 * 1024u64.pow(4) / 2), "1.5 TB");
    }

    #[test]
    fn lists_the_system_drive() {
        let d = list();
        assert!(d.iter().any(|d| d.letter == 'C' && d.kind == Kind::Fixed && d.total > d.free));
    }
}
