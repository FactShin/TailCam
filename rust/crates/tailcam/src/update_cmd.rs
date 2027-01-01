//! `tailcam update`: replace this executable with the latest release.
//!
//! 1.x updated by installing the `main` branch with pip. This build
//! downloads the release archive for its platform, checks it against the
//! release's `SHA256SUMS`, swaps the executable and restarts the service.
//!
//! The swap is made so that a failure at any point leaves a working
//! executable in place: the new file is written beside the old one and only
//! then renamed over it. A running program cannot be overwritten on Windows,
//! but it can be renamed, so there the old file is moved aside first and
//! removed by the next update.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use tailcam_core::plugins::sha256_hex;
use tailcam_core::update::{self, Release, CHECKSUMS_FILE, LATEST_RELEASE_URL};
use tailcam_core::VERSION;

use crate::term::say;
use crate::{probe, service};

/// No release archive is anywhere near this size.
const MAX_ARCHIVE_BYTES: usize = 300_000_000;
const MAX_SMALL_BYTES: usize = 2_000_000;

/// The error text of a failed request, with its causes: reqwest's own
/// message stops at "error sending request".
fn describe(error: reqwest::Error) -> String {
    let mut message = error.to_string();
    let mut source = std::error::Error::source(&error);
    while let Some(cause) = source {
        message.push_str(&format!(": {cause}"));
        source = cause.source();
    }
    message
}

/// What a missing page is reported as, so "nothing published yet" can be
/// told apart from "could not ask".
const NOT_FOUND: &str = "not found";

/// Fetch over HTTPS. GitHub's API refuses requests with no user agent.
fn fetch(url: &str, limit: usize, timeout: Duration) -> Result<Vec<u8>, String> {
    let request = async {
        let client = reqwest::Client::builder()
            .user_agent(concat!("tailcam/", env!("CARGO_PKG_VERSION")))
            .timeout(timeout)
            .build()
            .map_err(|error| error.to_string())?;
        let response = client.get(url).send().await.map_err(describe)?;
        if response.status().as_u16() == 404 {
            return Err(NOT_FOUND.to_string());
        }
        let mut response = response.error_for_status().map_err(|error| error.to_string())?;
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|error| error.to_string())? {
            body.extend_from_slice(&chunk);
            if body.len() > limit {
                return Err("the download is larger than any release".to_string());
            }
        }
        Ok(body)
    };
    probe::block_on(request).unwrap_or_else(|| Err("could not start the network client".into()))
}

/// Pull the named programs out of a release archive.
///
/// A release archive holds one folder with the programs in it. Only plain
/// files directly inside that folder are looked at, by file name: nothing in
/// the archive decides where anything is written.
fn extract(archive: &[u8], wanted: &[&str]) -> Result<Vec<(String, Vec<u8>)>, String> {
    let unreadable = |error: std::io::Error| format!("the archive could not be read: {error}");
    let mut found = Vec::new();
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(archive));
    for entry in tar.entries().map_err(unreadable)? {
        let mut entry = entry.map_err(unreadable)?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = entry.path().map_err(unreadable)?.into_owned();
        let name = path.file_name().and_then(|name| name.to_str()).unwrap_or("");
        if path.components().count() != 2 || !wanted.contains(&name) {
            continue;
        }
        if entry.size() > MAX_ARCHIVE_BYTES as u64 {
            return Err(format!("{name} in the archive is implausibly large"));
        }
        let mut bytes = Vec::with_capacity(entry.size() as usize);
        entry.read_to_end(&mut bytes).map_err(unreadable)?;
        found.push((name.to_string(), bytes));
    }
    Ok(found)
}

fn aside(target: &Path) -> PathBuf {
    let mut name = target.file_name().unwrap_or_default().to_os_string();
    name.push(".old");
    target.with_file_name(name)
}

/// Put `bytes` where `target` is, leaving a working file there at every step.
fn replace(target: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut name = target.file_name().unwrap_or_default().to_os_string();
    name.push(".new");
    let staged = target.with_file_name(name);
    {
        let mut file = std::fs::File::create(&staged)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755))?;
    }
    if cfg!(windows) && target.exists() {
        // A running program cannot be replaced, only renamed.
        let old = aside(target);
        let _ = std::fs::remove_file(&old);
        std::fs::rename(target, &old)?;
        if let Err(error) = std::fs::rename(&staged, target) {
            let _ = std::fs::rename(&old, target);
            let _ = std::fs::remove_file(&staged);
            return Err(error);
        }
        return Ok(());
    }
    std::fs::rename(&staged, target).inspect_err(|_| {
        let _ = std::fs::remove_file(&staged);
    })
}

/// What the program at `path` says its version is.
fn version_of(path: &Path) -> Option<String> {
    let output = tailcam_core::proc::hidden(path).arg("--version").output().ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    output.status.success().then(|| text.split_whitespace().last().unwrap_or("").to_string())
}

/// Download a URL, refusing more than the given number of bytes.
type Download<'a> = &'a dyn Fn(&str, usize) -> Result<Vec<u8>, String>;

/// Download, verify and install `release` over the running executable.
fn install(release: &Release, exe: &Path, fetch: Download) -> Result<(), String> {
    let platform = update::platform().ok_or("no release is made for this kind of machine")?;
    let archive_name = release.archive_name(platform);
    let archive_url = release
        .asset(&archive_name)
        .ok_or_else(|| format!("release {} has no build for {platform}", release.version))?;
    let sums_url = release
        .asset(CHECKSUMS_FILE)
        .ok_or_else(|| format!("release {} publishes no checksums", release.version))?;
    let sums = fetch(sums_url, MAX_SMALL_BYTES)?;
    let expected = update::checksum_for(&String::from_utf8_lossy(&sums), &archive_name)
        .ok_or_else(|| format!("the checksum list does not mention {archive_name}"))?;
    let archive = fetch(archive_url, MAX_ARCHIVE_BYTES)?;
    if sha256_hex(&archive) != expected {
        return Err("checksum mismatch — the download does not match the release, refusing to \
                    install"
            .to_string());
    }

    let program = exe.file_name().and_then(|name| name.to_str()).unwrap_or("tailcam");
    let launcher = if cfg!(windows) { "tailcamw.exe" } else { "" };
    let programs = extract(&archive, &[program, launcher])?;
    let main = programs
        .iter()
        .find(|(name, _)| name == program)
        .ok_or_else(|| format!("the archive does not contain {program}"))?;
    let failed = |error: std::io::Error| {
        format!(
            "could not replace {}: {error}. If TailCam was installed by a package manager or \
             runs in a container, update it the same way it was installed.",
            exe.display()
        )
    };
    replace(exe, &main.1).map_err(failed)?;
    for (name, bytes) in &programs {
        if name != program {
            replace(&exe.with_file_name(name), bytes).map_err(failed)?;
        }
    }
    Ok(())
}

/// Let the new version open the firewall for Apple Home and Home Assistant
/// and say how to add TailCam to them. The update has worked by now, so
/// nothing here may fail it.
fn home_setup(exe: &Path) {
    // What Apple Home needs first (a Python library, once), so that the
    // summary can say it is running.
    let steps: [(&[&str], u64); 3] = [
        (&["addon", "install", "homekit", "--if-wanted"], 900),
        (&["network-setup"], 300),
        (&["network-setup", "--summary"], 300),
    ];
    for (step, seconds) in steps {
        let mut command = std::process::Command::new(exe);
        command.args(step);
        let Ok(mut child) = command.spawn() else { return };
        let deadline = std::time::Instant::now() + Duration::from_secs(seconds);
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(200));
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return;
                }
            }
        }
    }
}

/// `tailcam update [--check]`
pub fn command(check: bool) -> Result<u8, String> {
    let mut out = std::io::stdout();
    let latest = fetch(LATEST_RELEASE_URL, MAX_SMALL_BYTES, Duration::from_secs(10))
        .and_then(|body| Release::parse(&body));
    let release = match latest {
        Ok(release) => release,
        // The project has published no release at all yet.
        Err(reason) if reason == NOT_FOUND => {
            say!(out, "Up to date ({VERSION}). No release has been published yet.");
            return Ok(0);
        }
        Err(reason) => {
            say!(out, "Current version {VERSION} — couldn't reach GitHub to check for updates.");
            say!(out, "({reason})");
            return Ok(1);
        }
    };
    if !update::newer(&release.version, VERSION) {
        say!(out, "Up to date ({VERSION}).");
        return Ok(0);
    }
    say!(out, "Update available: {VERSION} → {}", release.version);
    if check {
        return Ok(0);
    }

    let exe = std::env::current_exe()
        .and_then(|exe| exe.canonicalize())
        .map_err(|error| format!("could not find this executable: {error}"))?;
    // Left behind by the last update on Windows; harmless if absent.
    let _ = std::fs::remove_file(aside(&exe));
    say!(out, "Installing…");
    let download = |url: &str, limit: usize| fetch(url, limit, Duration::from_secs(600));
    if let Err(reason) = install(&release, &exe, &download) {
        say!(out, "Update failed: {reason}");
        return Ok(1);
    }

    // Installing again, not only restarting: writing the service definition
    // afresh also moves a node off the pre-rename service names.
    let message = if service::is_installed() { service::install() } else { service::restart() };
    say!(out, "{message}");
    // This process is still the old program; ask the new one what it is.
    match version_of(&exe) {
        Some(now) if now == release.version => {
            say!(out, "Updated to {}.", release.version);
            home_setup(&exe);
        }
        Some(now) => say!(
            out,
            "The new program reports version {now}, not {}; check with `tailcam version`.",
            release.version
        ),
        None => say!(
            out,
            "Installed, but the new program's version couldn't be read back; check with \
             `tailcam version` (expected {}).",
            release.version
        ),
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::testing::scratch_home;

    /// A release archive as the release workflow builds it.
    fn archive(files: &[(&str, &[u8])]) -> Vec<u8> {
        let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let mut tar = tar::Builder::new(encoder);
        for (path, bytes) in files {
            let mut header = tar::Header::new_gnu();
            header.set_size(bytes.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            tar.append_data(&mut header, path, *bytes).unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap()
    }

    fn release(version: &str, platform: &str) -> Release {
        let name = format!("tailcam-{version}-{platform}.tar.gz");
        Release {
            version: version.to_string(),
            assets: vec![
                (name.clone(), format!("https://example.org/{name}")),
                (CHECKSUMS_FILE.to_string(), "https://example.org/SHA256SUMS".to_string()),
            ],
        }
    }

    #[test]
    fn only_the_named_programs_directly_in_the_folder_are_taken() {
        let packed = archive(&[
            ("tailcam-2.0.1-linux-x86_64/tailcam", b"new program"),
            ("tailcam-2.0.1-linux-x86_64/LICENSE", b"text"),
            ("tailcam-2.0.1-linux-x86_64/extra/tailcam", b"nested"),
            ("tailcam", b"at the top"),
        ]);
        let found = extract(&packed, &["tailcam", "tailcamw.exe"]).unwrap();
        assert_eq!(found, [("tailcam".to_string(), b"new program".to_vec())]);
        assert!(extract(b"not an archive", &["tailcam"]).is_err());
    }

    #[test]
    fn the_program_is_swapped_and_stays_runnable() {
        let root = scratch_home("update-swap");
        let exe = root.join(if cfg!(windows) { "tailcam.exe" } else { "tailcam" });
        std::fs::write(&exe, b"old").unwrap();
        replace(&exe, b"new").unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"new");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&exe).unwrap().permissions().mode() & 0o777, 0o755);
        }
        // Nothing half-written is left beside it.
        let left: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".new"))
            .collect();
        assert!(left.is_empty(), "{left:?}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_download_that_fails_its_checksum_changes_nothing() {
        let Some(platform) = update::platform() else { return };
        let root = scratch_home("update-verify");
        let exe = root.join("tailcam");
        std::fs::write(&exe, b"old").unwrap();
        let release = release("2.0.1", platform);
        let folder = format!("tailcam-2.0.1-{platform}/tailcam");
        let good = archive(&[(folder.as_str(), b"new program")]);
        let sums = format!("{}  tailcam-2.0.1-{platform}.tar.gz\n", sha256_hex(&good));

        let tampered = archive(&[(folder.as_str(), b"something else")]);
        let serve = |body: Vec<u8>| {
            let sums = sums.clone();
            move |url: &str, _limit: usize| {
                Ok(if url.ends_with("SHA256SUMS") {
                    sums.clone().into_bytes()
                } else {
                    body.clone()
                })
            }
        };
        let refused = install(&release, &exe, &serve(tampered)).unwrap_err();
        assert!(refused.starts_with("checksum mismatch"), "{refused}");
        assert_eq!(std::fs::read(&exe).unwrap(), b"old");

        install(&release, &exe, &serve(good)).unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"new program");

        // A release with nothing for this platform, or no checksums, is refused.
        let other = Release { assets: Vec::new(), ..release.clone() };
        assert!(install(&other, &exe, &|_, _| Ok(Vec::new()))
            .unwrap_err()
            .contains("no build for"));
        let unsummed = Release { assets: release.assets[..1].to_vec(), ..release };
        assert!(install(&unsummed, &exe, &|_, _| Ok(Vec::new()))
            .unwrap_err()
            .contains("publishes no checksums"));
        let _ = std::fs::remove_dir_all(root);
    }
}
