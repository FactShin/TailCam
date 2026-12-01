//! Self-update from release binaries.
//!
//! 1.x updated itself by installing the `main` branch with pip. A native
//! build updates from the project's releases: each release carries one
//! archive per platform and a `SHA256SUMS` file. This module holds the parts
//! that need no network: comparing versions, reading the release
//! description, choosing the archive for this platform and checking it.
//!
//! The checksum protects against a damaged or truncated download. It does
//! not protect against a release that was itself tampered with; that needs
//! signed releases, which this does not have yet.

use std::cmp::Ordering;

use serde_json::Value;

/// Where the latest release is described.
pub const LATEST_RELEASE_URL: &str =
    "https://api.github.com/repos/factshin/tailcam/releases/latest";
pub const CHECKSUMS_FILE: &str = "SHA256SUMS";

/// The name release archives carry for the platform this binary was built
/// for; `None` on a platform no release is made for.
pub fn platform() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Some("linux-x86_64"),
        ("linux", "aarch64") => Some("linux-arm64"),
        // 32-bit ARM: the 32-bit Raspberry Pi OS on a Pi 2 or newer.
        ("linux", "arm") => Some("linux-armv7"),
        ("macos", "aarch64") => Some("macos-arm64"),
        ("macos", "x86_64") => Some("macos-x86_64"),
        ("windows", "x86_64") => Some("windows-x86_64"),
        _ => None,
    }
}

/// The numbers of a version and what follows them: `2.0.0-beta.2` is
/// `([2, 0, 0], "beta.2")`. A leading `v` and anything before the first
/// digit are ignored, as in 1.x.
fn split(version: &str) -> (Vec<u64>, &str) {
    let start = version.find(|c: char| c.is_ascii_digit()).unwrap_or(version.len());
    let rest = &version[start..];
    let end = rest.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(rest.len());
    let numbers = rest[..end].split('.').filter_map(|part| part.parse().ok()).collect();
    (numbers, rest[end..].trim_start_matches(['-', '+', '.']))
}

/// Order two versions. Every numeric part counts, so `1.8.1.1` sorts after
/// `1.8.1`. With equal numbers, a pre-release (`-alpha.1`) is older than the
/// release itself, and pre-releases order by their parts.
pub fn compare(a: &str, b: &str) -> Ordering {
    let ((numbers_a, suffix_a), (numbers_b, suffix_b)) = (split(a), split(b));
    let length = numbers_a.len().max(numbers_b.len());
    let part = |numbers: &[u64], index: usize| numbers.get(index).copied().unwrap_or(0);
    for index in 0..length {
        match part(&numbers_a, index).cmp(&part(&numbers_b, index)) {
            Ordering::Equal => {}
            unequal => return unequal,
        }
    }
    match (suffix_a.is_empty(), suffix_b.is_empty()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        (false, false) => {
            let mut parts_a = suffix_a.split('.');
            let mut parts_b = suffix_b.split('.');
            loop {
                match (parts_a.next(), parts_b.next()) {
                    (None, None) => return Ordering::Equal,
                    (None, Some(_)) => return Ordering::Less,
                    (Some(_), None) => return Ordering::Greater,
                    (Some(x), Some(y)) => {
                        let order = match (x.parse::<u64>(), y.parse::<u64>()) {
                            (Ok(x), Ok(y)) => x.cmp(&y),
                            _ => x.cmp(y),
                        };
                        if order != Ordering::Equal {
                            return order;
                        }
                    }
                }
            }
        }
    }
}

/// Whether `latest` is a newer version than `current`.
pub fn newer(latest: &str, current: &str) -> bool {
    compare(latest, current) == Ordering::Greater
}

/// One release: its version and the files attached to it.
#[derive(Debug, Clone, PartialEq)]
pub struct Release {
    pub version: String,
    /// `(file name, download URL)`.
    pub assets: Vec<(String, String)>,
}

impl Release {
    /// Read a release as the GitHub API describes it.
    pub fn parse(body: &[u8]) -> Result<Self, String> {
        let raw: Value = serde_json::from_slice(body).map_err(|error| error.to_string())?;
        let tag =
            raw.get("tag_name").and_then(Value::as_str).ok_or("the release has no version tag")?;
        let version = tag.trim().trim_start_matches(['v', 'V']).to_string();
        if split(&version).0.is_empty() {
            return Err(format!("the release tag {tag:?} is not a version"));
        }
        let assets = raw
            .get("assets")
            .and_then(Value::as_array)
            .map(|assets| {
                assets
                    .iter()
                    .filter_map(|asset| {
                        let name = asset.get("name")?.as_str()?;
                        let url = asset.get("browser_download_url")?.as_str()?;
                        // Only ever fetch over HTTPS.
                        url.starts_with("https://").then(|| (name.to_string(), url.to_string()))
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok(Self { version, assets })
    }

    pub fn asset(&self, name: &str) -> Option<&str> {
        self.assets.iter().find(|(asset, _)| asset == name).map(|(_, url)| url.as_str())
    }

    /// The archive a release carries for a platform.
    pub fn archive_name(&self, platform: &str) -> String {
        format!("tailcam-{}-{platform}.tar.gz", self.version)
    }
}

/// The checksum a `SHA256SUMS` file gives for `file`, in lower case.
pub fn checksum_for(sums: &str, file: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let (sum, name) = line.split_once(char::is_whitespace)?;
        // `sha256sum` marks binary mode with a star before the name.
        let name = name.trim().trim_start_matches('*');
        let valid = sum.len() == 64 && sum.bytes().all(|b| b.is_ascii_hexdigit());
        (name == file && valid).then(|| sum.to_ascii_lowercase())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_order_by_every_number_then_by_pre_release() {
        let ordered = [
            "1.8.1",
            "1.8.1.1",
            "1.10.0",
            "2.0.0-alpha.1",
            "2.0.0-alpha.2",
            "2.0.0-alpha.10",
            "2.0.0-beta.1",
            "2.0.0",
            "2.0.1",
            "v2.1",
        ];
        for pair in ordered.windows(2) {
            assert_eq!(compare(pair[0], pair[1]), Ordering::Less, "{} < {}", pair[0], pair[1]);
            assert!(newer(pair[1], pair[0]) && !newer(pair[0], pair[1]));
        }
        assert_eq!(compare("2.0", "2.0.0"), Ordering::Equal);
        assert_eq!(compare("v2.0.0", "2.0.0"), Ordering::Equal);
        assert!(!newer("2.0.0", "2.0.0"));
        // Not a version at all: never "newer".
        assert!(!newer("latest", "2.0.0"));
    }

    #[test]
    fn a_release_lists_its_https_downloads() {
        let body = br#"{"tag_name": "v2.0.1", "assets": [
            {"name": "tailcam-2.0.1-linux-x86_64.tar.gz", "browser_download_url": "https://example.org/a.tar.gz"},
            {"name": "SHA256SUMS", "browser_download_url": "https://example.org/SHA256SUMS"},
            {"name": "plain", "browser_download_url": "http://example.org/plain"},
            {"name": "broken"}
        ]}"#;
        let release = Release::parse(body).unwrap();
        assert_eq!(release.version, "2.0.1");
        assert_eq!(release.archive_name("linux-x86_64"), "tailcam-2.0.1-linux-x86_64.tar.gz");
        assert_eq!(release.asset("SHA256SUMS"), Some("https://example.org/SHA256SUMS"));
        assert_eq!(release.asset("plain"), None);
        assert_eq!(release.assets.len(), 2);

        assert!(Release::parse(b"{}").is_err());
        assert!(Release::parse(br#"{"tag_name": "nightly"}"#).is_err());
        assert!(Release::parse(b"<html>").is_err());
        // A release with nothing attached is still a version.
        assert!(Release::parse(br#"{"tag_name": "1.10.0"}"#).unwrap().assets.is_empty());
    }

    #[test]
    fn checksums_are_read_by_file_name() {
        let sum = "A".repeat(64);
        let sums = format!(
            "{}  tailcam-2.0.1-linux-arm64.tar.gz\n{sum} *tailcam-2.0.1-linux-x86_64.tar.gz\nshort  x\n",
            "b".repeat(64)
        );
        assert_eq!(checksum_for(&sums, "tailcam-2.0.1-linux-x86_64.tar.gz"), Some("a".repeat(64)));
        assert_eq!(checksum_for(&sums, "x"), None);
        assert_eq!(checksum_for(&sums, "missing.tar.gz"), None);
    }

    #[test]
    fn this_platform_has_a_name_where_releases_are_made() {
        if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            assert_eq!(platform(), Some("linux-x86_64"));
        }
        if cfg!(all(target_os = "linux", target_arch = "arm")) {
            assert_eq!(platform(), Some("linux-armv7"));
        }
    }
}
