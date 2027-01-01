//! Host capability probe: memory, CPU count, Raspberry Pi model.
//!
//! Ported from `src/tailcam/hostinfo.py`. TailCam runs on anything from a 1 GB
//! Raspberry Pi to a GPU workstation; a few defaults (stream size, encoder
//! preset, whether detection provisions itself at boot) differ between those.
//! Everything is best-effort and cached; nothing here can fail.

use std::sync::OnceLock;

/// Below this much RAM the host is "low power" (Pi Zero 2, Pi 4 1-2 GB, Pi 5 1 GB).
const LOW_POWER_RAM_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// A Pi 5 with 8 GB is a capable box; only the small Pis get lighter defaults.
const PI_LOW_POWER_RAM_BYTES: u64 = 4 * 1024 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub struct HostProfile {
    pub total_ram_bytes: u64,
    pub cpu_count: usize,
    /// For example "Raspberry Pi 5 Model B Rev 1.0", or empty.
    pub model: String,
    pub is_raspberry_pi: bool,
    pub low_power: bool,
}

impl HostProfile {
    pub fn total_ram_gb(&self) -> f64 {
        let gb = self.total_ram_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
        (gb * 100.0).round() / 100.0
    }
}

#[cfg(unix)]
fn total_ram() -> u64 {
    // SAFETY: sysconf takes no pointers and returns -1 on error.
    let (pages, page) =
        unsafe { (libc::sysconf(libc::_SC_PHYS_PAGES), libc::sysconf(libc::_SC_PAGESIZE)) };
    if pages > 0 && page > 0 {
        return pages as u64 * page as u64;
    }
    std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|text| {
            text.lines()
                .find(|line| line.starts_with("MemTotal:"))
                .and_then(|line| line.split_whitespace().nth(1).map(str::to_string))
        })
        .and_then(|kb| kb.parse::<u64>().ok())
        .map(|kb| kb * 1024)
        .unwrap_or(0)
}

#[cfg(windows)]
fn total_ram() -> u64 {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: the struct is plain data, sized by dwLength as the API requires.
    unsafe {
        let mut status: MEMORYSTATUSEX = std::mem::zeroed();
        status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        if GlobalMemoryStatusEx(&mut status) != 0 {
            return status.ullTotalPhys;
        }
    }
    0
}

#[cfg(not(any(unix, windows)))]
fn total_ram() -> u64 {
    0
}

fn pi_model() -> String {
    if !cfg!(target_os = "linux") {
        return String::new();
    }
    std::fs::read("/proc/device-tree/model")
        .map(|raw| String::from_utf8_lossy(&raw).trim_matches('\0').trim().to_string())
        .unwrap_or_default()
}

fn compute(low_power_override: Option<&str>) -> HostProfile {
    let ram = total_ram();
    let model = pi_model();
    let is_pi = model.to_lowercase().contains("raspberry pi");
    let low = match low_power_override {
        Some("1" | "true" | "yes") => true,
        Some("0" | "false" | "no") => false,
        _ => {
            (ram > 0 && ram < LOW_POWER_RAM_BYTES)
                || (is_pi && ram > 0 && ram < PI_LOW_POWER_RAM_BYTES)
        }
    };
    HostProfile {
        total_ram_bytes: ram,
        cpu_count: std::thread::available_parallelism().map(usize::from).unwrap_or(1),
        model,
        is_raspberry_pi: is_pi,
        low_power: low,
    }
}

/// The cached profile of this host. `TAILCAM_LOW_POWER=1|0` forces the result.
pub fn profile() -> &'static HostProfile {
    static PROFILE: OnceLock<HostProfile> = OnceLock::new();
    PROFILE.get_or_init(|| compute(std::env::var("TAILCAM_LOW_POWER").ok().as_deref()))
}

pub fn is_low_power() -> bool {
    profile().low_power
}

/// libx264 preset for live encodes: the cheapest one on a Pi.
pub fn x264_preset() -> &'static str {
    if is_low_power() {
        "ultrafast"
    } else {
        "veryfast"
    }
}

/// Thread budget for background encoders so they cannot starve capture.
pub fn encode_threads() -> usize {
    if is_low_power() {
        2
    } else {
        (profile().cpu_count / 2).clamp(1, 4)
    }
}

/// "Linux x86_64", "Darwin arm64", "Windows AMD64": the same strings Python's
/// `platform.system()` and `platform.machine()` produce, shown in node health.
pub fn platform() -> String {
    let system = match std::env::consts::OS {
        "linux" => "Linux",
        "macos" => "Darwin",
        "windows" => "Windows",
        other => other,
    };
    let machine = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => "arm64",
        ("windows", "x86_64") => "AMD64",
        ("windows", "aarch64") => "ARM64",
        // What a 32-bit Raspberry Pi OS calls itself.
        ("linux", "arm") => "armv7l",
        (_, arch) => arch,
    };
    format!("{system} {machine}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn override_forces_the_profile_either_way() {
        assert!(compute(Some("1")).low_power);
        assert!(!compute(Some("0")).low_power);
    }

    #[test]
    fn ram_is_rounded_to_two_places() {
        let profile = HostProfile {
            total_ram_bytes: 16_868_675_584,
            cpu_count: 4,
            model: String::new(),
            is_raspberry_pi: false,
            low_power: false,
        };
        assert_eq!(profile.total_ram_gb(), 15.71);
    }
}
