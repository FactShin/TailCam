//! Let the home network reach this computer (`tailcam network-setup`).
//!
//! iPhones and Home Assistant connect *to* TailCam, so a firewall on this
//! computer stops both. This opens exactly the ports they need, for the
//! local network only. The installers, `tailcam update` and `tailcam doctor`
//! all use this one module.
//!
//! - Linux: only when ufw or firewalld is on. Needs sudo.
//! - Windows: rules by port, as 1.11 made them, so rules from either build
//!   are the same rules. One permission prompt.
//! - macOS: nothing to open, but two system settings can get in the way.
//!
//! Ported from `src/tailcam/netsetup.py` (1.11). What it decides and the
//! commands it runs are held to that file by
//! `tests/fixtures/netsetup-1.11.json`, which was recorded from it.

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde_json::{json, Map, Value};
use tailcam_core::config::AppConfig;
use tailcam_core::paths::Paths;
use tailcam_core::proc;

use crate::probe;

/// The addresses home networks use. Windows has its own word for it
/// (LocalSubnet).
const LOCAL_NETWORKS: [&str; 3] = ["10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16"];
const RULE_GROUP: &str = "TailCam";
pub const COMMAND: &str = "tailcam network-setup";
const UFW_CONF: &str = "/etc/ufw/ufw.conf";
const ROUTES: &str = "/proc/net/route";

/// A port the home network has to reach, and what for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Port {
    /// `tcp` or `udp`.
    pub protocol: &'static str,
    pub number: u16,
    pub purpose: &'static str,
}

impl Port {
    fn new(protocol: &'static str, number: u16, purpose: &'static str) -> Self {
        Self { protocol, number, purpose }
    }

    /// As it is written down in the marker: `tcp/8089`.
    pub fn key(&self) -> String {
        format!("{}/{}", self.protocol, self.number)
    }
}

impl fmt::Display for Port {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({} {})", self.purpose, self.protocol.to_uppercase(), self.number)
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Status {
    /// The firewall that is on, or empty when there is none to open.
    pub firewall: String,
    /// Needed, but not opened yet.
    pub closed: Vec<Port>,
    /// What only the person can do.
    pub notes: Vec<String>,
}

/// `TAILCAM_HOMEKIT=0`: never start a bridge, whatever the settings say.
pub fn homekit_switched_off_here() -> bool {
    std::env::var("TAILCAM_HOMEKIT").is_ok_and(|value| {
        matches!(value.trim().to_lowercase().as_str(), "0" | "false" | "no" | "off")
    })
}

pub fn needed_ports(config: &AppConfig, paths: &Paths) -> Vec<Port> {
    needed(
        config,
        homekit_switched_off_here(),
        paths.config_dir().join("homeassistant.json").exists(),
    )
}

fn needed(config: &AppConfig, homekit_off_here: bool, home_assistant_known: bool) -> Vec<Port> {
    if !config.node.roles.iter().any(|role| role == "capture") {
        return Vec::new(); // no cameras here, so nothing to show
    }
    let mut ports = Vec::new();
    if config.homekit.enabled && !homekit_off_here {
        ports.push(Port::new("tcp", config.homekit.port, "Apple Home"));
    }
    if config.homeassistant.discover || home_assistant_known {
        ports.push(Port::new("tcp", config.homeassistant.feed_port, "Home Assistant video"));
    }
    if !ports.is_empty() {
        ports.push(Port::new("udp", 5353, "being found"));
    }
    ports
}

pub fn in_container() -> bool {
    Path::new("/.dockerenv").exists() || Path::new("/run/.containerenv").exists()
}

/// An installer that must not ask anything is running this.
pub fn unattended() -> bool {
    std::env::var("TAILCAM_INSTALL_NONINTERACTIVE")
        .is_ok_and(|value| !matches!(value.as_str(), "" | "0"))
}

// -- the computer, as this module sees it -------------------------------------
/// What is asked of the computer. Tests answer from a table instead.
pub trait System {
    /// What a command printed, or `None` when it failed or is not there.
    fn output(&self, command: &[String]) -> Option<String>;
    fn read(&self, path: &str) -> Option<String>;
    fn is_root(&self) -> bool;
    fn has_sudo(&self) -> bool;
    fn has_terminal(&self) -> bool;
    /// `sudo -v`, which asks for the password on the terminal itself.
    fn ask_sudo(&self) -> bool;
    /// Where what TailCam opened is written down.
    fn marker(&self) -> PathBuf;
}

pub struct Computer {
    marker: PathBuf,
}

impl Computer {
    pub fn new(paths: &Paths) -> Self {
        Self { marker: paths.config_dir().join("firewall.json") }
    }
}

fn words(command: &[&str]) -> Vec<String> {
    command.iter().map(|word| (*word).to_string()).collect()
}

impl System for Computer {
    fn output(&self, command: &[String]) -> Option<String> {
        let (program, args) = command.split_first()?;
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let done = proc::run(program, &args, Duration::from_secs(20))?;
        done.success().then(|| done.stdout.trim().to_string())
    }

    fn read(&self, path: &str) -> Option<String> {
        std::fs::read_to_string(path).ok()
    }

    fn is_root(&self) -> bool {
        cfg!(unix) && self.output(&words(&["id", "-u"])).is_some_and(|id| id == "0")
    }

    fn has_sudo(&self) -> bool {
        proc::which("sudo").is_some()
    }

    fn has_terminal(&self) -> bool {
        Path::new("/dev/tty").exists()
    }

    fn ask_sudo(&self) -> bool {
        std::process::Command::new("sudo")
            .arg("-v")
            .stdin(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    fn marker(&self) -> PathBuf {
        self.marker.clone()
    }
}

// -- what TailCam opened -------------------------------------------------------
// Reading ufw's rules needs root, so remember what was opened. It also lets
// remove() undo exactly that, even after a port was changed.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Opened {
    firewall: Option<String>,
    ports: Vec<String>,
    zone: Option<String>,
}

/// A port as the marker may name it. What the marker says ends up in
/// commands run as root, so anything else in it is not believed.
fn port_key(key: &str) -> Option<(&str, &str)> {
    let (protocol, number) = key.split_once('/')?;
    let plain = matches!(protocol, "tcp" | "udp")
        && number.parse::<u16>().is_ok_and(|n| n > 0)
        && number.bytes().all(|byte| byte.is_ascii_digit());
    plain.then_some((protocol, number))
}

/// The name of a firewalld zone, as the marker may name it.
fn plain_name(name: &str) -> bool {
    name.len() <= 64
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

fn opened(system: &dyn System) -> Opened {
    let read = std::fs::read_to_string(system.marker()).ok();
    let Some(Value::Object(data)) = read.and_then(|text| serde_json::from_str(&text).ok()) else {
        return Opened::default();
    };
    let word = |key: &str| {
        data.get(key).and_then(Value::as_str).filter(|name| plain_name(name)).map(str::to_string)
    };
    Opened {
        firewall: word("firewall"),
        ports: data
            .get("ports")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|key| port_key(key).is_some())
            .map(str::to_string)
            .collect(),
        zone: word("zone"),
    }
}

/// The marker as 1.11 writes it: `{"firewall": "ufw", "ports": [...], "zone": ""}`.
fn marker_text(firewall: &str, keys: &[String], zone: &str) -> String {
    let quoted = |text: &str| Value::String(text.to_string()).to_string();
    let ports: Vec<String> = keys.iter().map(|key| quoted(key)).collect();
    format!(
        "{{\"firewall\": {}, \"ports\": [{}], \"zone\": {}}}",
        quoted(firewall),
        ports.join(", "),
        quoted(zone)
    )
}

fn remember(system: &dyn System, firewall: &str, keys: &[String], zone: &str) {
    let path = system.marker();
    if keys.is_empty() {
        let _ = std::fs::remove_file(path);
        return;
    }
    if let Some(folder) = path.parent() {
        let _ = std::fs::create_dir_all(folder);
    }
    // For this user only: what it says ends up in commands run as root.
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let written = options.open(&path).and_then(|mut file| {
        use std::io::Write as _;
        // Also when the file was there already, with whatever mode it had.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(marker_text(firewall, keys, zone).as_bytes())
    });
    if let Err(error) = written {
        tracing::warn!("Could not write {}: {error}", path.display());
    }
}

// -- Linux ---------------------------------------------------------------------
fn linux_firewall(system: &dyn System) -> &'static str {
    let ufw_on = system
        .read(UFW_CONF)
        .is_some_and(|conf| conf.split_whitespace().any(|word| word == "ENABLED=yes"));
    if ufw_on {
        return "ufw";
    }
    // Not `firewall-cmd --state`: many systems don't let a normal user ask it.
    if system.output(&words(&["systemctl", "is-active", "--quiet", "firewalld"])).is_some() {
        return "firewalld";
    }
    ""
}

/// The zone of the network this computer uses, else the default zone.
fn firewalld_zone(system: &dyn System, prefix: &[String]) -> String {
    let ask = |question: String| {
        let mut command = prefix.to_vec();
        command.extend(["firewall-cmd".to_string(), question]);
        system.output(&command).filter(|answer| !answer.is_empty())
    };
    if let Some(routes) = system.read(ROUTES) {
        for line in routes.lines().skip(1) {
            let mut fields = line.split_whitespace();
            let (Some(interface), Some(destination)) = (fields.next(), fields.next()) else {
                break; // not a routing table after all
            };
            if destination == "00000000" {
                if let Some(zone) = ask(format!("--get-zone-of-interface={interface}")) {
                    return zone;
                }
            }
        }
    }
    ask("--get-default-zone".to_string()).unwrap_or_else(|| "public".to_string())
}

/// Whether the zone already lets this in for everyone (Fedora does).
fn firewalld_allows(system: &dyn System, port: &Port, zone: &str) -> bool {
    let list = |what: &str| {
        let command = vec!["firewall-cmd".to_string(), format!("--zone={zone}"), what.to_string()];
        system.output(&command).unwrap_or_default()
    };
    if port.number == 5353 && list("--list-services").split_whitespace().any(|name| name == "mdns")
    {
        return true;
    }
    list("--list-ports").split_whitespace().any(|item| {
        let (numbers, protocol) = item.split_once('/').unwrap_or((item, ""));
        let (low, high) = numbers.split_once('-').unwrap_or((numbers, numbers));
        match (low.parse::<u32>(), high.parse::<u32>()) {
            (Ok(low), Ok(high)) => {
                protocol == port.protocol && (low..=high).contains(&u32::from(port.number))
            }
            _ => false,
        }
    })
}

fn linux_commands(firewall: &str, zone: &str, keys: &[String], add: bool) -> Vec<Vec<String>> {
    let rules: Vec<(&str, &str, &str)> = keys
        .iter()
        .filter_map(|key| port_key(key))
        .flat_map(|(protocol, number)| LOCAL_NETWORKS.map(|net| (net, protocol, number)))
        .collect();
    if rules.is_empty() {
        return Vec::new();
    }
    if firewall == "ufw" {
        let verb: &[&str] = if add { &["allow"] } else { &["delete", "allow"] };
        let comment: &[&str] = if add { &["comment", RULE_GROUP] } else { &[] };
        return rules
            .iter()
            .map(|(net, protocol, number)| {
                let mut command = vec!["ufw"];
                command.extend(verb);
                command.extend(["proto", protocol, "from", net, "to", "any", "port", number]);
                command.extend(comment);
                words(&command)
            })
            .collect();
    }
    let flag = if add { "--add-rich-rule" } else { "--remove-rich-rule" };
    let rich: Vec<String> = rules
        .iter()
        .map(|(net, protocol, number)| {
            format!(
                "{flag}=rule family=\"ipv4\" source address=\"{net}\" port port=\"{number}\" \
                 protocol=\"{protocol}\" accept"
            )
        })
        .collect();
    // Once for now and once for after a restart; a reload would drop other
    // programs' temporary rules.
    let base = vec!["firewall-cmd".to_string(), format!("--zone={zone}")];
    let now = [base.clone(), rich.clone()].concat();
    let later = [base, vec!["--permanent".to_string()], rich].concat();
    vec![now, later]
}

/// How to run a command as root, or `None` when that isn't possible now.
fn root_prefix(system: &dyn System, ask: bool) -> Option<Vec<String>> {
    if system.is_root() {
        return Some(Vec::new());
    }
    if !system.has_sudo() {
        return None;
    }
    if system.output(&words(&["sudo", "-n", "true"])).is_some() {
        return Some(words(&["sudo", "-n"]));
    }
    // sudo asks on the terminal itself, so this works under `curl | bash` too.
    if ask && system.has_terminal() && system.ask_sudo() {
        return Some(words(&["sudo"]));
    }
    None
}

fn run_as_root(system: &dyn System, commands: &[Vec<String>], prefix: &[String]) -> bool {
    let mut ok = true;
    for command in commands {
        if system.output(&[prefix, command.as_slice()].concat()).is_none() {
            tracing::warn!("Firewall command failed: {}", command.join(" "));
            ok = false;
        }
    }
    ok
}

fn linux_check(system: &dyn System, ports: &[Port]) -> Status {
    let firewall = linux_firewall(system);
    if firewall.is_empty() {
        return Status::default();
    }
    let before = opened(system);
    let done = if before.firewall.as_deref() == Some(firewall) { before.ports } else { Vec::new() };
    let mut closed: Vec<Port> =
        ports.iter().filter(|port| !done.contains(&port.key())).cloned().collect();
    if !closed.is_empty() && firewall == "firewalld" {
        let zone = firewalld_zone(system, &[]);
        closed.retain(|port| !firewalld_allows(system, port, &zone));
    }
    Status { firewall: firewall.to_string(), closed, notes: Vec::new() }
}

/// Open these ports and close any TailCam opened earlier that aren't listed.
fn linux_change(system: &dyn System, ports: &[Port], ask: bool) -> bool {
    let before = opened(system);
    let old = &before.ports;
    let status = linux_check(system, ports);
    let wanted: Vec<String> = ports
        .iter()
        .filter(|port| status.closed.contains(port) || old.contains(&port.key()))
        .map(Port::key)
        .collect();
    if status.closed.is_empty() && old.iter().all(|key| wanted.contains(key)) {
        return true;
    }
    let Some(prefix) = root_prefix(system, ask) else {
        return false;
    };
    let firewall = if status.firewall.is_empty() {
        before.firewall.clone().unwrap_or_default()
    } else {
        status.firewall.clone()
    };
    let zone =
        if firewall == "firewalld" { firewalld_zone(system, &prefix) } else { String::new() };
    // Rules can only be taken back from the firewall and zone they were added to.
    let same_place = before.firewall.as_deref() == Some(firewall.as_str())
        && before.zone.as_deref() == Some(zone.as_str());
    let unwanted: Vec<String> =
        old.iter().filter(|key| !same_place || !wanted.contains(key)).cloned().collect();
    let take_back = linux_commands(
        before.firewall.as_deref().unwrap_or(""),
        before.zone.as_deref().unwrap_or(""),
        &unwanted,
        false,
    );
    run_as_root(system, &take_back, &prefix);
    if !run_as_root(system, &linux_commands(&firewall, &zone, &wanted, true), &prefix) {
        return false;
    }
    remember(system, &firewall, &wanted, &zone);
    true
}

// -- Windows -------------------------------------------------------------------
struct Ran {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

fn encode(script: &str) -> String {
    let quiet = "$ErrorActionPreference='Stop'; $ProgressPreference='SilentlyContinue'\n";
    let wide: Vec<u8> =
        format!("{quiet}{script}").encode_utf16().flat_map(u16::to_le_bytes).collect();
    base64::engine::general_purpose::STANDARD.encode(wide)
}

fn powershell(script: &str, timeout: Duration) -> Option<Ran> {
    let encoded = encode(script);
    let args = ["-NoProfile", "-NonInteractive", "-EncodedCommand", encoded.as_str()];
    match proc::run("powershell", &args, timeout) {
        Some(done) => {
            Some(Ran { code: done.status.code(), stdout: done.stdout, stderr: done.stderr })
        }
        None => {
            tracing::warn!("PowerShell failed");
            None
        }
    }
}

fn windows_check_script(programs: &[String]) -> String {
    let names: Vec<String> =
        programs.iter().map(|program| format!("'{}'", program.replace('\'', "''"))).collect();
    let names = names.join(",");
    format!(
        r#"
$on = @(Get-NetFirewallProfile -PolicyStore ActiveStore | Where-Object {{ $_.Enabled -eq 'True' }})
$open = @(Get-NetFirewallRule -Group '{RULE_GROUP}' -ErrorAction SilentlyContinue |
  Where-Object {{ $_.Enabled -eq 'True' }} | ForEach-Object {{
    $p = $_ | Get-NetFirewallPortFilter; "$($p.Protocol)/$($p.LocalPort)".ToLower() }})
$blocked = @(foreach ($program in @({names})) {{
  Get-NetFirewallApplicationFilter -Program $program -ErrorAction SilentlyContinue |
    Get-NetFirewallRule | Where-Object {{ $_.Enabled -eq 'True' -and
      $_.Direction -eq 'Inbound' -and $_.Action -eq 'Block' }} }})
@{{ on = $on.Count -gt 0; open = $open; blocked = $blocked.Count -gt 0 }} | ConvertTo-Json -Compress
"#
    )
}

/// Runs with administrator rights. Replaces TailCam's own rules, no others.
fn windows_change_script(ports: &[Port]) -> String {
    let mut lines =
        vec![format!("Remove-NetFirewallRule -Group '{RULE_GROUP}' -ErrorAction SilentlyContinue")];
    lines.extend(ports.iter().map(|port| {
        format!(
            "New-NetFirewallRule -Group '{RULE_GROUP}' -DisplayName 'TailCam: {}' -Direction \
             Inbound -Action Allow -Protocol {} -LocalPort {} -RemoteAddress LocalSubnet \
             -Profile Any | Out-Null",
            port.purpose,
            port.protocol.to_uppercase(),
            port.number
        )
    }));
    lines.join("\n")
}

/// Ask Windows for permission once, then run `script` in a hidden window.
fn windows_elevate_script(script: &str) -> String {
    format!(
        "\n$p = Start-Process powershell.exe -Verb RunAs -WindowStyle Hidden -Wait -PassThru \
         -ArgumentList `\n  '-NoProfile', '-NonInteractive', '-EncodedCommand', '{}'\nexit \
         $p.ExitCode\n",
        encode(script)
    )
}

fn windows_is_admin() -> bool {
    let asked = powershell(
        "[bool](([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::\
         GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator))",
        Duration::from_secs(30),
    );
    asked.is_some_and(|ran| ran.code == Some(0) && ran.stdout.trim().eq_ignore_ascii_case("true"))
}

/// The programs Windows sees listening: this one, its windowless twin, and
/// the Python behind the add-on, which runs HomeKit.
fn windows_programs(paths: &Paths) -> Vec<String> {
    let mut programs = Vec::new();
    if let Ok(me) = std::env::current_exe() {
        if let Some(folder) = me.parent() {
            programs.extend(
                ["tailcam.exe", "tailcamw.exe"].map(|name| folder.join(name).display().to_string()),
            );
        }
    }
    // A venv's python.exe only starts the real one; a rule for it never matches.
    let real =
        tailcam_addon::python::find_with(paths.data_dir(), true, &[]).ok().and_then(|python| {
            let code = "import sys; print(getattr(sys, '_base_executable', '') or sys.executable)";
            let path = python.path.display().to_string();
            proc::run(&path, &["-c", code], Duration::from_secs(20))
                .filter(proc::Output::success)
                .map(|done| PathBuf::from(done.stdout.trim()))
        });
    if let Some(folder) = real.as_deref().and_then(Path::parent) {
        programs.extend(
            ["python.exe", "pythonw.exe"].map(|name| folder.join(name).display().to_string()),
        );
    }
    programs
}

/// What the check script found, read into a status.
fn windows_status(ports: &[Port], found: &Value) -> Status {
    if found.get("on").and_then(Value::as_bool) != Some(true) {
        return Status::default();
    }
    // One rule comes back as a string, several as a list.
    let open: Vec<&str> = match found.get("open") {
        Some(Value::String(one)) => vec![one.as_str()],
        Some(Value::Array(many)) => many.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    };
    let closed =
        ports.iter().filter(|port| !open.contains(&port.key().as_str())).cloned().collect();
    let mut status = Status { firewall: "Windows Firewall".to_string(), closed, notes: Vec::new() };
    if !ports.is_empty() && found.get("blocked").and_then(Value::as_bool) == Some(true) {
        status.notes.push(
            "Windows Firewall blocks TailCam, which overrides TailCam's rules. Open Start > \
             Allow an app through Windows Firewall, choose Change settings, and tick both boxes \
             next to every TailCam and Python entry."
                .to_string(),
        );
    }
    status
}

fn windows_check(paths: &Paths, ports: &[Port]) -> Status {
    let ran = powershell(&windows_check_script(&windows_programs(paths)), Duration::from_secs(60));
    let found = match &ran {
        Some(ran) if ran.code == Some(0) => serde_json::from_str::<Value>(ran.stdout.trim()).ok(),
        _ => None,
    };
    match found {
        Some(found) => windows_status(ports, &found),
        None => {
            let why = ran.map(|ran| ran.stderr.trim().chars().take(300).collect::<String>());
            tracing::warn!(
                "Could not read Windows Firewall: {}",
                why.unwrap_or_else(|| "no PowerShell".to_string())
            );
            Status {
                firewall: "Windows Firewall".to_string(),
                closed: ports.to_vec(),
                notes: Vec::new(),
            }
        }
    }
}

fn windows_change(ports: &[Port], ask: bool) -> bool {
    let script = windows_change_script(ports);
    let ran = if windows_is_admin() {
        powershell(&script, Duration::from_secs(60))
    } else if ask {
        // The person may take a while to find the prompt.
        powershell(&windows_elevate_script(&script), Duration::from_secs(300))
    } else {
        return false;
    };
    ran.is_some_and(|ran| ran.code == Some(0))
}

// -- macOS ---------------------------------------------------------------------
fn macos_status(version: &str, firewall_state: &str) -> Status {
    let mut status = Status::default();
    let major = version.split('.').next().and_then(|major| major.trim().parse::<u32>().ok());
    if major.unwrap_or(0) >= 15 {
        status.notes.push(
            "If macOS asks whether TailCam or Python may find devices on your local network, \
             choose Allow. You can change it in System Settings > Privacy & Security > Local \
             Network."
                .to_string(),
        );
    }
    if firewall_state.contains("State = 2") {
        status.notes.push(
            "The macOS firewall blocks all incoming connections, so Apple Home can't reach \
             TailCam. Turn that option off in System Settings > Network > Firewall > Options."
                .to_string(),
        );
    } else if firewall_state.contains("State = 1") {
        status.notes.push(
            "The macOS firewall is on. If it asks whether TailCam or Python may accept incoming \
             connections, choose Allow."
                .to_string(),
        );
    }
    status
}

fn macos_check(system: &dyn System) -> Status {
    let version = system.output(&words(&["sw_vers", "-productVersion"])).unwrap_or_default();
    let state = system
        .output(&words(&["/usr/libexec/ApplicationFirewall/socketfilterfw", "--getglobalstate"]))
        .unwrap_or_default();
    macos_status(&version, &state)
}

// -- one front door ------------------------------------------------------------
fn container_status(ports: &[Port]) -> Status {
    if ports.is_empty() {
        return Status::default();
    }
    let note = if tailcam_homeassistant::net::isolated_container() {
        "TailCam runs in a container that your home network can't see. On Linux, run the Docker \
         installer again with --host-network."
            .to_string()
    } else {
        format!(
            "TailCam runs in a container and can't change the firewall of the computer around \
             it. If that has one, allow {} there, from your local network.",
            listed(ports)
        )
    };
    Status { notes: vec![note], ..Status::default() }
}

/// What is still in the way. Changes nothing and never asks for anything.
pub fn check(config: &AppConfig, paths: &Paths) -> Status {
    let ports = needed_ports(config, paths);
    let system = Computer::new(paths);
    if in_container() {
        container_status(&ports)
    } else if cfg!(target_os = "windows") {
        windows_check(paths, &ports)
    } else if cfg!(target_os = "macos") {
        if ports.is_empty() {
            Status::default()
        } else {
            macos_check(&system)
        }
    } else {
        linux_check(&system, &ports)
    }
}

/// Open what is missing and say what is left. `ask` allows one permission
/// prompt (sudo or Windows); without it, only do what needs no prompt.
pub fn open_ports(config: &AppConfig, paths: &Paths, ask: bool) -> Status {
    if in_container() || cfg!(target_os = "macos") {
        return check(config, paths);
    }
    let ports = needed_ports(config, paths);
    if cfg!(target_os = "windows") {
        let status = windows_check(paths, &ports);
        if status.closed.is_empty() || !windows_change(&ports, ask) {
            return status;
        }
        return windows_check(paths, &ports);
    }
    let system = Computer::new(paths);
    linux_change(&system, &ports, ask);
    linux_check(&system, &ports)
}

/// Take back every rule TailCam added. True when none are left.
pub fn remove(paths: &Paths, ask: bool) -> bool {
    if in_container() || cfg!(target_os = "macos") {
        return true;
    }
    if cfg!(target_os = "windows") {
        let count = format!(
            "@(Get-NetFirewallRule -Group '{RULE_GROUP}' -ErrorAction SilentlyContinue).Count"
        );
        let none =
            powershell(&count, Duration::from_secs(60)).is_some_and(|ran| ran.stdout.trim() == "0");
        return none || windows_change(&[], ask);
    }
    linux_change(&Computer::new(paths), &[], ask)
}

/// A word as a shell takes it, quoted where it has to be.
fn shell_word(word: &str) -> String {
    let plain = !word.is_empty()
        && word.chars().all(|c| c.is_ascii_alphanumeric() || "@%+=:,./-_".contains(c));
    if plain {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', "'\"'\"'"))
    }
}

/// For the uninstaller, when remove() was not allowed to: the commands that
/// take the rules back without TailCam. Forgets them, so a later install
/// adds its own.
pub fn hand_over(paths: &Paths) -> Vec<String> {
    hand_over_from(&Computer::new(paths))
}

fn hand_over_from(system: &dyn System) -> Vec<String> {
    let before = opened(system);
    let commands = linux_commands(
        before.firewall.as_deref().unwrap_or(""),
        before.zone.as_deref().unwrap_or(""),
        &before.ports,
        false,
    );
    remember(system, "", &[], "");
    commands
        .iter()
        .map(|command| {
            let quoted: Vec<String> = command.iter().map(|word| shell_word(word)).collect();
            format!("sudo {}", quoted.join(" "))
        })
        .collect()
}

pub fn listed(ports: &[Port]) -> String {
    let names: Vec<String> = ports.iter().map(Port::to_string).collect();
    match names.split_last() {
        None => String::new(),
        Some((only, [])) => only.clone(),
        Some((last, rest)) => format!("{} and {last}", rest.join(", ")),
    }
}

pub fn closed_sentence(status: &Status) -> String {
    format!(
        "{} on this computer may keep out {}. Run `{COMMAND}` in a terminal on this computer to \
         let your home network in.",
        status.firewall,
        listed(&status.closed)
    )
}

// -- what the installers say at the end ---------------------------------------
/// Names come from the network; keep control characters off the terminal.
fn printable(text: &str) -> String {
    text.chars()
        .filter(|c| {
            let hidden = c.is_control()
                || matches!(
                    *c as u32,
                    0xAD | 0xA0
                        | 0x1680
                        | 0x180E
                        | 0x2000..=0x200F
                        | 0x2028..=0x202F
                        | 0x205F..=0x2064
                        | 0x2066..=0x206F
                        | 0x3000
                        | 0xFEFF
                        | 0xFFF9..=0xFFFB
                        | 0xE000..=0xF8FF
                );
            !hidden
        })
        .collect()
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("")
}

fn truthy(value: &Value, key: &str) -> bool {
    match value.get(key) {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Null) | None => false,
        Some(_) => true,
    }
}

fn apple_home_line(homekit: &Value) -> String {
    if !truthy(homekit, "enabled") {
        return String::new();
    }
    if truthy(homekit, "paired") {
        return "Apple Home: already added.".to_string();
    }
    if truthy(homekit, "running") && truthy(homekit, "pin") {
        return format!(
            "Apple Home: on your iPhone open Home, tap +, Add Accessory, More options, pick \
             \"{}\" and type {}.",
            printable(text(homekit, "bridge_name")),
            text(homekit, "pin")
        );
    }
    format!("Apple Home: not running yet. {}", printable(text(homekit, "error")))
        .trim_end()
        .to_string()
}

fn home_assistant_line(link: &Value, page: &str) -> String {
    let home = match link.get("home") {
        Some(home @ Value::Object(_)) => Some(home),
        _ => link.get("found").and_then(Value::as_array).and_then(|found| found.first()),
    };
    let place = home.map(|home| {
        format!("\"{}\" at {}", printable(text(home, "name")), printable(text(home, "url")))
    });
    match place {
        Some(place) if text(link, "state") == "connected" => {
            format!("Home Assistant: connected to {place}.")
        }
        Some(place) => format!(
            "Home Assistant: found {place}. To add your cameras, open {page} and press Connect."
        ),
        None if text(link, "state") == "connected" => "Home Assistant: connected to .".to_string(),
        None => format!(
            "Home Assistant: none found on your network. TailCam keeps looking. If you have \
             one, type its address here: {page}"
        ),
    }
}

/// Have the running server offer Home Assistant its cameras again right
/// away. By itself it waits ten minutes after Home Assistant could not
/// reach it.
pub fn try_again(config: &AppConfig) {
    let url =
        format!("http://127.0.0.1:{}/api/integrations/homeassistant/sync", config.server.port);
    let asked = async {
        let client = probe::loopback_client(Duration::from_secs(10))?;
        client.post(url).json(&json!({})).timeout(Duration::from_secs(10)).send().await.ok()
    };
    if probe::block_on(asked).flatten().is_none() {
        tracing::debug!("TailCam is not running or still busy");
    }
}

async fn fetch(client: &reqwest::Client, url: String) -> Option<Map<String, Value>> {
    let response = client.get(url).timeout(Duration::from_secs(5)).send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    match response.json::<Value>().await.ok()? {
        Value::Object(data) => Some(data),
        _ => None,
    }
}

/// How to add this TailCam to Apple Home and Home Assistant, asked from the
/// running server. It has often only just started, so give it a moment.
pub fn home_lines(config: &AppConfig, paths: &Paths, wait: Duration) -> Vec<String> {
    if !config.node.roles.iter().any(|role| role == "capture") {
        return vec![
            "This computer shows no cameras of its own, so there is nothing to add.".to_string()
        ];
    }
    if needed_ports(config, paths).is_empty() {
        return vec!["Both are switched off. To use them, open Settings, Integrations. Switch \
                     HomeKit on there, or press Search harder to find Home Assistant."
            .to_string()];
    }
    let base = format!("http://127.0.0.1:{}", config.server.port);
    let asked = async {
        let client = probe::loopback_client(Duration::from_secs(5))?;
        let deadline = Instant::now() + wait;
        let (mut system, mut info) = (Map::new(), None::<Map<String, Value>>);
        loop {
            if let Some(answer) = fetch(&client, format!("{base}/api/system")).await {
                system = answer;
                if let Some(answer) = fetch(&client, format!("{base}/api/integrations")).await {
                    let homekit = answer.get("homekit").cloned().unwrap_or(Value::Null);
                    let settled = truthy(&homekit, "running")
                        || truthy(&homekit, "error")
                        || !truthy(&homekit, "enabled");
                    let state = answer
                        .get("homeassistant")
                        .and_then(|home| home.get("link"))
                        .map(|link| text(link, "state").to_string());
                    info = Some(answer);
                    if settled && state.is_some_and(|state| state != "searching") {
                        break;
                    }
                }
            }
            if Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        info.map(|info| (system, info))
    };
    let Some((system, info)) = probe::block_on(asked).flatten() else {
        return Vec::new();
    };
    let word = |key: &str| system.get(key).and_then(Value::as_str).unwrap_or("").to_string();
    let access = word("access_url");
    let base = if access.starts_with("https://") { access } else { word("local_url") };
    let mut lines = vec![apple_home_line(info.get("homekit").unwrap_or(&Value::Null))];
    if config.homeassistant.discover {
        let page = format!("{}/settings#integrations", base.trim_end_matches('/'));
        let link = info.get("homeassistant").and_then(|home| home.get("link"));
        lines.push(home_assistant_line(link.unwrap_or(&json!({})), &page));
    }
    lines.retain(|line| !line.is_empty());
    lines
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::HashMap;

    use super::*;

    const FIXTURE: &str = include_str!("../tests/fixtures/netsetup-1.11.json");

    /// A computer that answers from the table a scenario gives, and writes
    /// down what it was asked to run.
    struct Scripted {
        ufw_conf: Option<String>,
        route: Option<String>,
        answers: HashMap<String, Option<String>>,
        root: bool,
        sudo: String,
        marker: PathBuf,
        ran: RefCell<Vec<Vec<String>>>,
    }

    impl System for Scripted {
        fn output(&self, command: &[String]) -> Option<String> {
            let line = command.join(" ");
            if line == "sudo -n true" {
                return (self.sudo == "passwordless").then(String::new);
            }
            self.ran.borrow_mut().push(command.to_vec());
            match self.answers.get(&line) {
                Some(answer) => answer.clone(),
                None => Some(String::new()),
            }
        }

        fn read(&self, path: &str) -> Option<String> {
            match path {
                UFW_CONF => self.ufw_conf.clone(),
                ROUTES => self.route.clone(),
                other => panic!("unexpected read of {other}"),
            }
        }

        fn is_root(&self) -> bool {
            self.root
        }

        fn has_sudo(&self) -> bool {
            self.sudo != "none"
        }

        fn has_terminal(&self) -> bool {
            true
        }

        fn ask_sudo(&self) -> bool {
            self.ran.borrow_mut().push(words(&["sudo", "-v"]));
            true
        }

        fn marker(&self) -> PathBuf {
            self.marker.clone()
        }
    }

    fn port(given: &Value) -> Port {
        let purpose = match given[2].as_str().unwrap() {
            "Apple Home" => "Apple Home",
            "Home Assistant video" => "Home Assistant video",
            "being found" => "being found",
            other => panic!("unknown purpose {other}"),
        };
        let protocol = if given[0] == "tcp" { "tcp" } else { "udp" };
        Port::new(protocol, given[1].as_u64().unwrap() as u16, purpose)
    }

    /// Whether a command changes the firewall or asks for the password. The
    /// questions in between are this build's own business.
    fn changes(command: &[String]) -> bool {
        let line = command.join(" ");
        line == "sudo -v"
            || line.contains("ufw allow ")
            || line.contains("ufw delete ")
            || line.contains("-rich-rule=")
    }

    fn closed_keys(status: &Status) -> Vec<String> {
        status.closed.iter().map(Port::key).collect()
    }

    #[test]
    fn it_decides_and_runs_what_1_11_does_in_every_recorded_scenario() {
        let fixture: Value = serde_json::from_str(FIXTURE).unwrap();
        let networks: Vec<&str> = fixture["local_networks"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(networks, LOCAL_NETWORKS);
        let folder = std::env::temp_dir().join(format!("tailcam-netsetup-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let scenarios = fixture["scenarios"].as_array().unwrap();
        assert!(scenarios.len() >= 20);
        for given in scenarios {
            let name = given["name"].as_str().unwrap();
            let marker = folder.join("firewall.json");
            let _ = std::fs::remove_file(&marker);
            if !given["marker"].is_null() {
                // As Python wrote it when the scenario was recorded.
                std::fs::write(&marker, tailcam_core::pyjson::dumps(&given["marker"])).unwrap();
            }
            let answers = given["answers"]
                .as_object()
                .unwrap()
                .iter()
                .map(|(line, answer)| (line.clone(), answer.as_str().map(str::to_string)))
                .collect();
            let system = Scripted {
                ufw_conf: given["ufw_conf"].as_str().map(str::to_string),
                route: given["route"].as_str().map(str::to_string),
                answers,
                root: given["root"].as_bool().unwrap(),
                sudo: given["sudo"].as_str().unwrap().to_string(),
                marker: marker.clone(),
                ran: RefCell::new(Vec::new()),
            };
            let ports: Vec<Port> = given["ports"].as_array().unwrap().iter().map(port).collect();
            let expect = &given["expect"];
            let keys_of = |list: &Value| -> Vec<String> {
                list.as_array()
                    .unwrap()
                    .iter()
                    .map(|key| key.as_str().unwrap().to_string())
                    .collect()
            };

            let before = linux_check(&system, &ports);
            assert_eq!(before.firewall, expect["check_before"]["firewall"], "{name}: firewall");
            assert_eq!(
                closed_keys(&before),
                keys_of(&expect["check_before"]["closed"]),
                "{name}: closed before"
            );

            system.ran.borrow_mut().clear();
            let changed = linux_change(&system, &ports, given["ask"].as_bool().unwrap());
            assert_eq!(changed, expect["changed"].as_bool().unwrap(), "{name}: result");
            let ran: Vec<String> = system
                .ran
                .borrow()
                .iter()
                .filter(|command| changes(command))
                .map(|command| command.join(" "))
                .collect();
            let wanted: Vec<String> = expect["commands"]
                .as_array()
                .unwrap()
                .iter()
                .map(&keys_of)
                .filter(|command| changes(command))
                .map(|command| command.join(" "))
                .collect();
            assert_eq!(ran, wanted, "{name}: commands");

            let after = linux_check(&system, &ports);
            assert_eq!(
                closed_keys(&after),
                keys_of(&expect["check_after"]["closed"]),
                "{name}: closed after"
            );
            let written = std::fs::read_to_string(&marker).ok();
            assert_eq!(written.as_deref(), expect["marker_text"].as_str(), "{name}: marker");
            #[cfg(unix)]
            if written.is_some() && changed && !wanted.is_empty() {
                use std::os::unix::fs::PermissionsExt as _;
                let mode = std::fs::metadata(&marker).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o600, "{name}: the marker is for this user only");
            }

            assert_eq!(hand_over_from(&system), keys_of(&expect["hand_over"]), "{name}: hand over");
            assert!(!marker.exists(), "{name}: handing over forgets");
        }
        let _ = std::fs::remove_dir_all(folder);
    }

    #[test]
    fn the_sentences_and_the_windows_scripts_are_those_of_1_11() {
        let fixture: Value = serde_json::from_str(FIXTURE).unwrap();
        let said = &fixture["sentences"];
        for case in said["listed"].as_array().unwrap() {
            let ports: Vec<Port> = case[0].as_array().unwrap().iter().map(port).collect();
            assert_eq!(listed(&ports), case[1].as_str().unwrap());
        }
        let video = Port::new("tcp", 8089, "Home Assistant video");
        let found = Port::new("udp", 5353, "being found");
        let homekit = Port::new("tcp", 51826, "Apple Home");
        let status = Status {
            firewall: "ufw".to_string(),
            closed: vec![video.clone(), found.clone()],
            notes: Vec::new(),
        };
        assert_eq!(closed_sentence(&status), said["closed"].as_str().unwrap());

        let all = [homekit, video, found];
        assert_eq!(windows_change_script(&all), said["windows_change"].as_str().unwrap());
        assert_eq!(windows_change_script(&[]), said["windows_change_none"].as_str().unwrap());
        let programs = [
            "C:\\Program Files\\TailCam\\tailcam.exe".to_string(),
            "C:\\Users\\O'Neil\\py\\python.exe".to_string(),
        ];
        assert_eq!(windows_check_script(&programs), said["windows_check"].as_str().unwrap());
        assert_eq!(
            windows_elevate_script("Write-Output 'hi'"),
            said["windows_elevate"].as_str().unwrap()
        );
        assert_eq!(encode("Write-Output 'héllo'"), said["windows_encode"].as_str().unwrap());

        for case in said["apple_home"].as_array().unwrap() {
            assert_eq!(apple_home_line(&case[0]), case[1].as_str().unwrap(), "{}", case[0]);
        }
        let page = "https://cam.tail1.ts.net/settings#integrations";
        for case in said["home_assistant"].as_array().unwrap() {
            assert_eq!(
                home_assistant_line(&case[0], page),
                case[1].as_str().unwrap(),
                "{}",
                case[0]
            );
        }
    }

    #[test]
    fn what_the_home_needs_follows_the_settings() {
        let mut config = AppConfig::default();
        config.homekit.enabled = true;
        let all = needed(&config, false, false);
        assert_eq!(
            listed(&all),
            "Apple Home (TCP 51826), Home Assistant video (TCP 8089) and being found (UDP 5353)"
        );
        // HomeKit kept off on this computer, or in the settings.
        assert_eq!(
            closed_keys(&Status { closed: needed(&config, true, false), ..Status::default() }),
            ["tcp/8089", "udp/5353"]
        );
        config.homekit.enabled = false;
        config.homekit.port = 51900;
        config.homeassistant.feed_port = 18089;
        assert_eq!(
            listed(&needed(&config, false, false)),
            "Home Assistant video (TCP 18089) and being found (UDP 5353)"
        );
        // Not looking for Home Assistant: nothing, unless one is connected already.
        config.homeassistant.discover = false;
        assert!(needed(&config, false, false).is_empty());
        assert_eq!(needed(&config, false, true).len(), 2);
        // No cameras here, so nothing to show.
        config.homekit.enabled = true;
        config.homeassistant.discover = true;
        config.node.roles = vec!["storage".to_string()];
        assert!(needed(&config, false, true).is_empty());
    }

    #[test]
    fn a_marker_is_not_believed_beyond_ports_and_plain_names() {
        let folder = std::env::temp_dir().join(format!("tailcam-marker-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let system = Scripted {
            ufw_conf: None,
            route: None,
            answers: HashMap::new(),
            root: true,
            sudo: "none".to_string(),
            marker: folder.join("firewall.json"),
            ran: RefCell::new(Vec::new()),
        };
        std::fs::write(
            system.marker(),
            r#"{"firewall": "firewalld", "zone": "home\" accept' --add-service=ssh",
                "ports": ["tcp/8089", "tcp/22\" accept", "icmp/1", "udp/0", "udp/70000", 5353, "udp/5353"]}"#,
        )
        .unwrap();
        let read = opened(&system);
        assert_eq!(read.ports, ["tcp/8089", "udp/5353"]);
        assert_eq!((read.firewall.as_deref(), read.zone), (Some("firewalld"), None));
        for line in hand_over_from(&system) {
            assert!(line.starts_with("sudo firewall-cmd --zone= "), "{line}");
            assert!(!line.contains("ssh") && !line.contains("\"22\""), "{line}");
        }
        assert_eq!(shell_word("--zone=home"), "--zone=home");
        assert_eq!(shell_word("it's"), "'it'\"'\"'s'");
        assert_eq!(shell_word(""), "''");
        let _ = std::fs::remove_dir_all(folder);
    }

    #[test]
    fn windows_and_macos_findings_are_read_as_1_11_reads_them() {
        let ports =
            [Port::new("tcp", 8089, "Home Assistant video"), Port::new("udp", 5353, "being found")];
        assert_eq!(
            windows_status(&ports, &json!({"on": false, "open": [], "blocked": true})),
            Status::default()
        );
        let some =
            windows_status(&ports, &json!({"on": true, "open": "udp/5353", "blocked": false}));
        assert_eq!(
            (some.firewall.as_str(), closed_keys(&some)),
            ("Windows Firewall", vec!["tcp/8089".to_string()])
        );
        assert!(some.notes.is_empty());
        let all = windows_status(
            &ports,
            &json!({"on": true, "open": ["tcp/8089", "udp/5353"], "blocked": true}),
        );
        assert!(all.closed.is_empty() && all.notes.len() == 1);
        assert!(windows_status(&[], &json!({"on": true, "open": null, "blocked": true}))
            .notes
            .is_empty());

        assert!(macos_status("14.6.1", "Firewall is disabled. (State = 0)").notes.is_empty());
        let asks = macos_status("15.2", "Firewall is enabled. (State = 1)");
        assert_eq!(asks.notes.len(), 2);
        assert!(asks.notes[0].contains("Local Network") && asks.notes[1].contains("choose Allow"));
        let shut = macos_status(
            "",
            "Firewall is set to block all non-essential incoming connections. (State = 2)",
        );
        assert_eq!(shut.notes.len(), 1);
        assert!(shut.notes[0].contains("blocks all incoming connections"));
    }

    #[test]
    fn names_from_the_network_cannot_steer_the_terminal() {
        assert_eq!(printable("Den\u{1b}[31m\u{7} cam\u{202e}era\u{200b}"), "Den[31m camera");
        assert_eq!(printable("Küche 厨房"), "Küche 厨房");
    }
}
