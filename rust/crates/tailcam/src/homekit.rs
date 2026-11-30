//! `tailcam homekit`: the Apple HomeKit bridge settings, read from the
//! config file, and whether this machine can run the bridge.
//!
//! The bridge is built on HAP-python and runs in the Python add-on, so
//! where 1.x reported whether that library was installed beside it, this
//! reports whether the add-on's Python has it.

use std::io::Write;

use tailcam_core::config::{AppConfig, HomeKitConfig};
use tailcam_core::paths::Paths;
use tailcam_core::proc;

use crate::term::{say, Paint, Style, Table};

/// Setup codes HomeKit refuses for being trivial.
const PIN_BLOCKLIST: [&str; 12] = [
    "12345678", "87654321", "00000000", "11111111", "22222222", "33333333", "44444444", "55555555",
    "66666666", "77777777", "88888888", "99999999",
];

/// A well-formed, non-trivial HomeKit setup code (`XXX-XX-XXX`).
pub fn valid_pin(pin: &str) -> bool {
    let bytes = pin.as_bytes();
    let shaped = bytes.len() == 10
        && bytes.iter().enumerate().all(|(index, byte)| match index {
            3 | 6 => *byte == b'-',
            _ => byte.is_ascii_digit(),
        });
    shaped && !PIN_BLOCKLIST.contains(&pin.replace('-', "").as_str())
}

fn table(homekit: &HomeKitConfig, ffmpeg_found: bool, library: bool) -> Table {
    let mut table = Table::new("Apple HomeKit", &["Setting", "Value"]);
    let mut row = |setting: &str, value: String| table.row(vec![setting.into(), value.into()]);
    row("Enabled", if homekit.enabled { "yes" } else { "no" }.to_string());
    row("Bridge name", homekit.bridge_name.clone());
    row(
        "Setup code",
        if valid_pin(&homekit.pin) {
            homekit.pin.clone()
        } else {
            "(generated on first enable)".to_string()
        },
    );
    row("Port", homekit.port.to_string());
    row(
        "Cameras",
        if homekit.cameras.is_empty() { "all".to_string() } else { homekit.cameras.join(", ") },
    );
    row(
        "HAP-python",
        if library {
            "installed".to_string()
        } else {
            "missing — tailcam addon install homekit".to_string()
        },
    );
    row(
        "ffmpeg (live video)",
        if ffmpeg_found {
            "found".to_string()
        } else {
            format!("missing — install ffmpeg ({})", homekit.ffmpeg)
        },
    );
    table
}

/// `tailcam homekit`
pub fn command() -> Result<u8, String> {
    let config = AppConfig::load(Paths::from_env().config_file()).map_err(|err| err.to_string())?;
    let style = Style::for_stdout();
    let mut out = std::io::stdout();
    let paths = Paths::from_env();
    let ffmpeg_found = proc::which(&config.homekit.ffmpeg).is_some();
    let library = tailcam_addon::python::find_with(paths.data_dir(), true, &["pyhap"])
        .map(|python| !tailcam_addon::python::importable(&python.path, &["pyhap"]).is_empty())
        .unwrap_or(false);
    say!(out, "{}", table(&config.homekit, ffmpeg_found, library).render(style));
    let pairing = "Pair in the Home app: + → Add Accessory → More options, then scan the QR \
                   from Settings → Integrations (or type the setup code). Apple Home consumes \
                   camera video over HAP — Matter does not carry camera streams.";
    say!(out, "{}", style.paint(Paint::Dim, pairing));
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_codes_must_be_well_formed_and_not_trivial() {
        assert!(valid_pin("031-45-154"));
        for bad in ["", "03145154", "031-45-15", "031-45-1544", "o31-45-154", "031 45 154"] {
            assert!(!valid_pin(bad), "{bad}");
        }
        assert!(!valid_pin("123-45-678"));
        assert!(!valid_pin("000-00-000"));
    }

    #[test]
    fn the_table_shows_the_saved_settings() {
        let text = table(&HomeKitConfig::default(), true, false).render(Style::PLAIN);
        for row in [
            "│ Enabled             │ no ",
            "│ Bridge name         │ TailCam ",
            "│ Setup code          │ (generated on first enable) ",
            "│ Port                │ 51826 ",
            "│ Cameras             │ all ",
            "│ ffmpeg (live video) │ found ",
        ] {
            assert!(text.contains(row), "{row}\n{text}");
        }
        // Without the library, the row says how to get it.
        assert!(text.contains("│ HAP-python          │ missing — tailcam addon install homekit"));

        let configured = HomeKitConfig {
            enabled: true,
            pin: "031-45-154".to_string(),
            cameras: vec!["/dev/video0".to_string(), "/dev/video2".to_string()],
            ffmpeg: "/opt/ffmpeg".to_string(),
            ..Default::default()
        };
        let text = table(&configured, false, true).render(Style::PLAIN);
        assert!(text.contains("│ Enabled             │ yes "), "{text}");
        assert!(text.contains("│ Setup code          │ 031-45-154 "), "{text}");
        assert!(text.contains("│ Cameras             │ /dev/video0, /dev/video2 "), "{text}");
        assert!(
            text.contains("│ ffmpeg (live video) │ missing — install ffmpeg (/opt/ffmpeg) "),
            "{text}"
        );
    }
}
