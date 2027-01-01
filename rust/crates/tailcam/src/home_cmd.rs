//! The commands for the home: `tailcam network-setup`, `tailcam homeassistant`
//! and `tailcam homekit`.
//!
//! All three are new or reworked in 1.11 (`src/tailcam/cli.py`). They are
//! what the installers run and what a person types over ssh, so what they
//! print is the same, sentence for sentence. HomeKit and Home Assistant live
//! in the running service; these commands ask it, and say so when it is not
//! there.

use std::io::{IsTerminal, Write};
use std::process::ExitCode;
use std::time::Duration;

use clap::{Args, Subcommand};
use serde_json::{json, Value};
use tailcam_core::config::AppConfig;
use tailcam_core::paths::Paths;
use tailcam_fleet::TailscaleClient;

use crate::term::{say, usage_error};
use crate::{netsetup, probe};

const NOT_RUNNING: &str = "TailCam is not running. Start it with `tailcam start` and try again.";

fn config() -> Result<AppConfig, String> {
    AppConfig::load(Paths::from_env().config_file()).map_err(|err| err.to_string())
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("")
}

fn flag(value: &Value, key: &str) -> bool {
    match value.get(key) {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Null) | None => false,
        Some(_) => true,
    }
}

fn list<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value.get(key).and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

// -- network-setup --------------------------------------------------------------------------

#[derive(Args)]
pub struct NetworkSetupArgs {
    /// Only say what is closed; change nothing.
    #[arg(long)]
    check: bool,
    /// Take back the rules TailCam added.
    #[arg(long)]
    remove: bool,
    /// Say how to add TailCam to Apple Home and Home Assistant.
    #[arg(long)]
    summary: bool,
    /// Never ask for a password or permission.
    #[arg(long = "non-interactive")]
    non_interactive: bool,
    /// Print the commands that take the rules back without TailCam, and
    /// forget them. For an uninstaller that `--remove` was not allowed to
    /// finish for; 1.x asked its Python module. Left out of `--help`.
    #[arg(long = "hand-over", hide = true)]
    hand_over: bool,
}

/// `tailcam network-setup`
pub fn network_setup(args: &NetworkSetupArgs) -> ExitCode {
    if u8::from(args.check) + u8::from(args.remove) + u8::from(args.summary) > 1 {
        return usage_error("network-setup", "Choose one of --check, --remove and --summary");
    }
    let mut out = std::io::stdout();
    let paths = Paths::from_env();
    if args.hand_over {
        for command in netsetup::hand_over(&paths) {
            say!(out, "{command}");
        }
        return ExitCode::SUCCESS;
    }
    let ask = !(args.non_interactive || netsetup::unattended());
    if args.remove {
        if !netsetup::remove(&paths, ask) {
            say!(
                out,
                "TailCam's firewall rules are still there. Run `{} --remove` in a terminal on \
                 this computer.",
                netsetup::COMMAND
            );
            return ExitCode::FAILURE;
        }
        say!(out, "No firewall rules from TailCam are left.");
        return ExitCode::SUCCESS;
    }
    let config = match config() {
        Ok(config) => config,
        Err(message) => {
            say!(std::io::stderr(), "{message}");
            return ExitCode::FAILURE;
        }
    };
    let mut status = netsetup::check(&config, &paths);
    if args.summary {
        let mut lines = netsetup::home_lines(&config, &paths, Duration::from_secs(20));
        if !status.closed.is_empty() {
            lines.push(netsetup::closed_sentence(&status));
        }
        for line in lines.iter().chain(&status.notes) {
            say!(out, "{line}");
        }
        return ExitCode::SUCCESS;
    }
    let ports = netsetup::needed_ports(&config, &paths);
    if !status.closed.is_empty() && ask && !args.check {
        say!(
            out,
            "Opening {} for {}, from your local network only. This needs permission once.",
            status.firewall,
            netsetup::listed(&status.closed)
        );
    }
    if !args.check {
        // Also closes what is no longer needed.
        let was_closed = !status.closed.is_empty();
        status = netsetup::open_ports(&config, &paths, ask && was_closed);
        if was_closed && status.closed.is_empty() {
            netsetup::try_again(&config);
        }
    }
    if !status.closed.is_empty() {
        say!(out, "{}", netsetup::closed_sentence(&status));
    } else if ports.is_empty() {
        say!(out, "Nothing here needs your home network.");
    } else if !status.firewall.is_empty() {
        say!(out, "{} lets your home network in: {}.", status.firewall, netsetup::listed(&ports));
    } else if status.notes.is_empty() {
        say!(out, "No firewall is in the way.");
    }
    for note in &status.notes {
        say!(out, "{note}");
    }
    if status.closed.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

// -- asking the running service -------------------------------------------------------------

pub(crate) enum Asked {
    /// The reply, whatever its status.
    Answer(u16, Value),
    /// Nothing is listening on the port.
    NobodyThere,
    /// Something is there and did not answer in a way to be understood.
    NoAnswer,
}

/// One request to the service on this computer: a `GET`, or a `POST` with a
/// JSON body.
pub(crate) fn ask(path: &str, body: Option<&Value>, timeout: Duration) -> Asked {
    let port = match config() {
        Ok(config) => config.server.port,
        Err(_) => return Asked::NoAnswer,
    };
    let url = format!("http://127.0.0.1:{port}{path}");
    let asked = async {
        let Some(client) = probe::loopback_client(timeout) else { return Asked::NoAnswer };
        let request = match body {
            Some(body) => client.post(url).json(body),
            None => client.get(url),
        };
        match request.timeout(timeout).send().await {
            Ok(response) => {
                let status = response.status().as_u16();
                match response.json::<Value>().await {
                    Ok(data) => Asked::Answer(status, data),
                    Err(_) => Asked::NoAnswer,
                }
            }
            Err(error) if error.is_connect() => Asked::NobodyThere,
            Err(_) => Asked::NoAnswer,
        }
    };
    probe::block_on(asked).unwrap_or(Asked::NoAnswer)
}

// -- homekit ----------------------------------------------------------------------------------

#[derive(Args)]
pub struct HomekitArgs {
    #[command(subcommand)]
    command: Option<HomekitCommand>,
}

#[derive(Subcommand)]
enum HomekitCommand {
    /// Show your cameras in Apple's Home app.
    On,
    /// Stop showing them. A home that is already paired stays paired.
    Off,
}

/// (all is well, one line, what to do next)
pub fn homekit_summary(homekit: &Value) -> (bool, String, String) {
    if !flag(homekit, "enabled") {
        return (true, "off".to_string(), "Turn it on with: tailcam homekit on".to_string());
    }
    if !flag(homekit, "running") {
        let error = text(homekit, "error");
        let hint =
            if error.is_empty() { "It is still starting. Try again in a moment." } else { error };
        return (false, "not running".to_string(), hint.to_string());
    }
    let name = format!("\"{}\"", text(homekit, "bridge_name"));
    let line = if flag(homekit, "paired") {
        format!("{name} is added to a home")
    } else {
        format!("{name} is ready to add, setup code {}", text(homekit, "pin"))
    };
    if !flag(homekit, "ffmpeg_present") {
        let hint = "Live video needs ffmpeg, and this computer has none.";
        return (false, line, hint.to_string());
    }
    (true, line, String::new())
}

/// The setup code as a picture the Home app can scan, drawn with coloured
/// spaces: two to a module, and a quiet border two modules wide.
fn terminal_qr(uri: &str) -> Option<String> {
    let code = qrcode::QrCode::new(uri.as_bytes()).ok()?;
    let width = code.width();
    let dark = code.to_colors();
    let (black, white, reset) = ("\x1b[40m  ", "\x1b[47m  ", "\x1b[0m");
    let border = 2;
    let blank = format!("{}{reset}\n", white.repeat(width + 2 * border));
    let mut drawn = String::from("\n");
    drawn.push_str(&blank.repeat(border));
    for row in dark.chunks(width) {
        drawn.push_str(&white.repeat(border));
        for module in row {
            drawn.push_str(if *module == qrcode::Color::Dark { black } else { white });
        }
        drawn.push_str(&white.repeat(border));
        drawn.push_str(reset);
        drawn.push('\n');
    }
    drawn.push_str(&blank.repeat(border));
    Some(drawn)
}

fn homekit_show(out: &mut impl Write, homekit: &Value) {
    let (_, line, hint) = homekit_summary(homekit);
    say!(out, "HomeKit: {line}");
    if !hint.is_empty() {
        say!(out, "{hint}");
    }
    if flag(homekit, "running") && !flag(homekit, "paired") {
        say!(out, "On your iPhone open Home, tap +, then Add Accessory, and scan the code.");
        say!(out, "Or tap More options, pick this TailCam and type the setup code.");
        let uri = text(homekit, "setup_uri");
        if !uri.is_empty() && std::io::stdout().is_terminal() {
            if let Some(picture) = terminal_qr(uri) {
                say!(out, "{picture}");
            }
        }
    }
}

fn homekit_switch(out: &mut impl Write, on: bool) -> Result<u8, String> {
    // Starting can take a while: it waits until the bridge answers.
    let body = json!({ "enabled": on });
    match ask("/api/integrations/homekit", Some(&body), Duration::from_secs(60)) {
        Asked::Answer(status, homekit) if (200..300).contains(&status) => {
            homekit_show(out, &homekit);
            Ok(0)
        }
        Asked::NobodyThere => {
            let mut config = config()?;
            config.homekit.enabled = on;
            config.save().map_err(|err| err.to_string())?;
            let state = if on { "on" } else { "off" };
            say!(out, "HomeKit is {state} from the next time TailCam starts.");
            Ok(0)
        }
        _ => {
            say!(out, "TailCam did not answer. Try again in a moment.");
            Ok(1)
        }
    }
}

/// `tailcam homekit [on|off]`
pub fn homekit(args: &HomekitArgs) -> Result<u8, String> {
    let mut out = std::io::stdout();
    match args.command {
        Some(HomekitCommand::On) => homekit_switch(&mut out, true),
        Some(HomekitCommand::Off) => homekit_switch(&mut out, false),
        None => match ask("/api/integrations", None, Duration::from_secs(10)) {
            Asked::Answer(status, data)
                if (200..300).contains(&status) && data["homekit"].is_object() =>
            {
                homekit_show(&mut out, &data["homekit"]);
                Ok(0)
            }
            _ => {
                say!(out, "{NOT_RUNNING}");
                Ok(1)
            }
        },
    }
}

// -- homeassistant ----------------------------------------------------------------------------

#[derive(Args)]
pub struct HomeAssistantArgs {
    #[command(subcommand)]
    command: Option<HomeAssistantCommand>,
}

#[derive(Subcommand)]
enum HomeAssistantCommand {
    /// Look for Home Assistant now.
    Find {
        /// Also try every address on your local network.
        #[arg(long)]
        deep: bool,
    },
    /// Open the page where you connect Home Assistant and approve it.
    Connect {
        /// Its address, if TailCam did not find it.
        url: Option<String>,
    },
    /// End the approval. The cameras stay in Home Assistant unless you say --remove.
    Disconnect {
        /// Also delete the cameras and sensors TailCam added there.
        #[arg(long)]
        remove: bool,
    },
}

/// A failure that was already said; the exit status is all that is left.
struct Said;

/// Ask the running service about Home Assistant, or tell it to do
/// something. The link as the service describes it.
fn link(out: &mut impl Write, action: &str, body: Value) -> Result<Value, Said> {
    let asked = if action.is_empty() {
        ask("/api/integrations", None, Duration::from_secs(60))
    } else {
        let path = format!("/api/integrations/homeassistant/{action}");
        ask(&path, Some(&body), Duration::from_secs(60))
    };
    let Asked::Answer(status, mut data) = asked else {
        say!(out, "{NOT_RUNNING}");
        return Err(Said);
    };
    if status != 200 {
        let detail = match data.get("detail") {
            Some(Value::String(detail)) if !detail.is_empty() => detail.clone(),
            Some(Value::Null) | None => "That did not work.".to_string(),
            Some(other) => other.to_string(),
        };
        say!(out, "{detail}");
        return Err(Said);
    }
    let holder = if action.is_empty() { &mut data["homeassistant"] } else { &mut data };
    match holder.get_mut("link").map(Value::take) {
        Some(link @ Value::Object(_)) => Ok(link),
        _ => {
            say!(out, "{NOT_RUNNING}");
            Err(Said)
        }
    }
}

fn route_words(route: &str) -> &'static str {
    match route {
        "this_computer" => "directly, on this computer",
        "tailscale" => "over Tailscale",
        "local_network" => "over your local network, with a password",
        _ => "another way",
    }
}

/// A value the way 1.x wrote it into a sentence: text as it is, nothing as
/// `None`.
fn written(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Null) | None => "None".to_string(),
        Some(other) => other.to_string(),
    }
}

/// (all is well, one line, what to do next)
pub fn home_assistant_summary(link: &Value) -> (bool, String, String) {
    let home = link.get("home").filter(|home| home.is_object());
    let problem = text(link, "problem").to_string();
    let name = format!(
        "{} ({})",
        written(home.and_then(|home| home.get("name"))),
        written(home.and_then(|home| home.get("url")))
    );
    let cameras = list(link, "cameras");
    match text(link, "state") {
        "connected" => {
            let added = cameras.iter().filter(|camera| text(camera, "state") == "added").count();
            let line = format!("connected to {name}, {added} of {} camera(s) added", cameras.len());
            let failed = cameras
                .iter()
                .find(|camera| text(camera, "state") == "failed")
                .map_or("", |camera| text(camera, "problem"));
            let hint = if problem.is_empty() { failed.to_string() } else { problem };
            (hint.is_empty(), line, hint)
        }
        "connecting" => (true, format!("connecting to {name}"), String::new()),
        "unreachable" => (false, format!("{name} is not answering"), problem),
        "needs_approval" => (
            false,
            format!("{name} needs your approval"),
            format!("{problem} Run: tailcam homeassistant connect"),
        ),
        state => {
            let found = list(link, "found");
            if !found.is_empty() {
                let places: Vec<String> = found
                    .iter()
                    .map(|home| {
                        format!("{} ({})", written(home.get("name")), written(home.get("url")))
                    })
                    .collect();
                let hint = "Connect it with: tailcam homeassistant connect";
                return (false, format!("found {}", places.join(", ")), hint.to_string());
            }
            if state == "searching" {
                return (true, "looking for it on your network".to_string(), String::new());
            }
            let hint = if problem.is_empty() {
                "If you have one, run: tailcam homeassistant connect http://its-address:8123"
                    .to_string()
            } else {
                problem
            };
            (false, "not found on your network".to_string(), hint)
        }
    }
}

fn home_assistant_show(out: &mut impl Write, link: &Value) {
    let (_, line, hint) = home_assistant_summary(link);
    say!(out, "Home Assistant: {line}");
    let state = text(link, "state");
    if matches!(state, "connected" | "unreachable") {
        for camera in list(link, "cameras") {
            let row = format!(
                "  {}: {}  {}",
                text(camera, "name"),
                text(camera, "state"),
                text(camera, "problem")
            );
            say!(out, "{}", row.trim_end());
        }
        let route = text(link, "route");
        if !route.is_empty() {
            say!(out, "  It gets the pictures {}.", route_words(route));
        }
        if state == "connected" {
            let sensors = if flag(link, "sensors") { "there" } else { "not there (yet)" };
            say!(out, "  Motion and online sensors: {sensors}");
        }
    }
    if !hint.is_empty() {
        say!(out, "{hint}");
    }
}

fn connect(out: &mut impl Write, url: Option<&str>) -> Result<u8, Said> {
    let mut found = match url {
        Some(url) => link(out, "find", json!({ "url": url }))?,
        None => link(out, "", Value::Null)?,
    };
    if matches!(text(&found, "state"), "not_found" | "searching") {
        say!(out, "Looking for Home Assistant...");
        found = link(out, "find", json!({}))?;
    }
    let problem = text(&found, "problem");
    if url.is_some() && !problem.is_empty() {
        say!(out, "{problem}");
        return Ok(1);
    }
    let known =
        !list(&found, "found").is_empty() || found.get("home").is_some_and(Value::is_object);
    if matches!(text(&found, "state"), "connected" | "connecting") || !known {
        home_assistant_show(out, &found);
        return Ok(0);
    }
    let Ok(config) = config() else { return Ok(1) };
    let page = "settings#integrations";
    let here = format!("http://127.0.0.1:{}/{page}", config.server.port);
    say!(out, "Press Connect on this page, then approve TailCam in Home Assistant:");
    say!(out, "  {here}");
    let tailscale = TailscaleClient::new().status();
    if let Some(name) =
        tailscale.magic_dns.filter(|_| tailscale.running && config.tailscale.auto_serve)
    {
        let port = match config.tailscale.serve_port {
            443 => String::new(),
            port => format!(":{port}"),
        };
        say!(out, "  From another device: https://{name}{port}/{page}");
    }
    let remote = std::env::var_os("SSH_CONNECTION").is_some_and(|value| !value.is_empty());
    if std::io::stdout().is_terminal() && !remote {
        let _ = crate::app_cmd::open_in_browser(&here);
    }
    Ok(0)
}

/// `tailcam homeassistant [find|connect|disconnect]`
pub fn home_assistant(args: HomeAssistantArgs) -> Result<u8, String> {
    let mut out = std::io::stdout();
    let done = match args.command {
        None => link(&mut out, "", Value::Null).map(|link| {
            home_assistant_show(&mut out, &link);
            0
        }),
        Some(HomeAssistantCommand::Find { deep }) => {
            say!(out, "Looking for Home Assistant...");
            link(&mut out, "find", json!({ "deep": deep })).map(|link| {
                home_assistant_show(&mut out, &link);
                0
            })
        }
        Some(HomeAssistantCommand::Connect { url }) => connect(&mut out, url.as_deref()),
        Some(HomeAssistantCommand::Disconnect { remove }) => {
            link(&mut out, "disconnect", json!({ "remove": remove })).map(|link| {
                say!(out, "Disconnected from Home Assistant.");
                let problem = text(&link, "problem");
                if !problem.is_empty() {
                    say!(out, "{problem}");
                }
                0
            })
        }
    };
    Ok(done.unwrap_or(1))
}

// -- doctor -----------------------------------------------------------------------------------

/// What the running service says about HomeKit and Home Assistant, for
/// `tailcam doctor`. `None` when nothing is running; doctor has said so.
pub fn integrations() -> Option<(Value, Value)> {
    match ask("/api/integrations", None, Duration::from_secs(10)) {
        Asked::Answer(_, mut data) => {
            let homekit = data.get_mut("homekit").map(Value::take)?;
            let link = data.get_mut("homeassistant")?.get_mut("link").map(Value::take)?;
            (homekit.is_object() && link.is_object()).then_some((homekit, link))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(link: &Value) -> String {
        let mut out = Vec::new();
        home_assistant_show(&mut out, link);
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn home_assistant_is_summed_up_in_the_words_of_1_11() {
        let home =
            json!({"name": "My Home", "url": "http://ha.local:8123", "version": "2026.12.4"});
        let camera = |state: &str, problem: &str| json!({"camera_id": "a", "name": "Porch", "state": state, "problem": problem});
        let connected = json!({
            "state": "connected", "home": home, "found": [], "problem": "", "route": "local_network",
            "sensors": false, "cameras": [camera("added", ""), camera("failed", "No picture.")],
        });
        assert_eq!(
            shown(&connected),
            "Home Assistant: connected to My Home (http://ha.local:8123), 1 of 2 camera(s) added\n\
             \x20 Porch: added\n\
             \x20 Porch: failed  No picture.\n\
             \x20 It gets the pictures over your local network, with a password.\n\
             \x20 Motion and online sensors: not there (yet)\n\
             No picture.\n"
        );
        assert!(!home_assistant_summary(&connected).0);

        let waiting = json!({"state": "needs_approval", "home": home, "found": [],
            "problem": "It no longer accepts TailCam.", "route": "tailscale", "cameras": []});
        assert_eq!(
            shown(&waiting),
            "Home Assistant: My Home (http://ha.local:8123) needs your approval\n\
             It no longer accepts TailCam. Run: tailcam homeassistant connect\n"
        );
        let connecting = json!({"state": "connecting", "home": home, "found": [], "problem": ""});
        assert_eq!(
            shown(&connecting),
            "Home Assistant: connecting to My Home (http://ha.local:8123)\n"
        );
        let searching = json!({"state": "searching", "home": null, "found": [], "problem": ""});
        assert_eq!(shown(&searching), "Home Assistant: looking for it on your network\n");
        assert!(home_assistant_summary(&searching).0);
        let two = json!({"state": "found", "home": null, "problem": "", "found": [
            {"name": "Home Assistant", "url": "http://a:8123"}, {"name": "Cabin", "url": "http://b:8123"}]});
        assert_eq!(
            shown(&two),
            "Home Assistant: found Home Assistant (http://a:8123), Cabin (http://b:8123)\n\
             Connect it with: tailcam homeassistant connect\n"
        );
        let nothing = json!({"state": "not_found", "home": null, "found": [],
            "problem": "TailCam runs in a container that cannot see your home network."});
        assert_eq!(
            shown(&nothing),
            "Home Assistant: not found on your network\n\
             TailCam runs in a container that cannot see your home network.\n"
        );
    }

    #[test]
    fn homekit_is_summed_up_in_the_words_of_1_11() {
        let off = json!({"enabled": false});
        assert_eq!(
            homekit_summary(&off),
            (true, "off".to_string(), "Turn it on with: tailcam homekit on".to_string())
        );
        let starting = json!({"enabled": true, "running": false, "error": ""});
        assert_eq!(homekit_summary(&starting).2, "It is still starting. Try again in a moment.");
        let broken = json!({"enabled": true, "running": false, "error": "Port 51826 is in use."});
        assert_eq!(
            homekit_summary(&broken),
            (false, "not running".to_string(), "Port 51826 is in use.".to_string())
        );
        let ready = json!({"enabled": true, "running": true, "paired": false, "pin": "031-45-154",
            "bridge_name": "TailCam den", "ffmpeg_present": true, "setup_uri": "X-HM://0023ISYWY"});
        assert_eq!(
            homekit_summary(&ready),
            (
                true,
                "\"TailCam den\" is ready to add, setup code 031-45-154".to_string(),
                String::new()
            )
        );
        let mut out = Vec::new();
        homekit_show(&mut out, &ready);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "HomeKit: \"TailCam den\" is ready to add, setup code 031-45-154\n\
             On your iPhone open Home, tap +, then Add Accessory, and scan the code.\n\
             Or tap More options, pick this TailCam and type the setup code.\n"
        );
        let paired = json!({"enabled": true, "running": true, "paired": true,
            "bridge_name": "TailCam den", "ffmpeg_present": false});
        assert_eq!(
            homekit_summary(&paired),
            (
                false,
                "\"TailCam den\" is added to a home".to_string(),
                "Live video needs ffmpeg, and this computer has none.".to_string()
            )
        );
    }

    #[test]
    fn the_setup_code_is_drawn_square_with_a_quiet_border() {
        let picture = terminal_qr("X-HM://0023ISYWY").unwrap();
        let rows: Vec<&str> = picture.trim_matches('\n').lines().collect();
        // Version 1 is 21 modules; two more on every side.
        assert_eq!(rows.len(), 25);
        for row in &rows {
            assert_eq!(row.matches("m  ").count(), 25, "{row:?}");
            assert!(row.ends_with("\x1b[0m"));
        }
        assert_eq!(rows[0], format!("{}\x1b[0m", "\x1b[47m  ".repeat(25)));
        // The finder pattern's corner: after the border, seven dark modules.
        assert!(rows[2].starts_with(&format!(
            "{}{}",
            "\x1b[47m  ".repeat(2),
            "\x1b[40m  ".repeat(7)
        )));
    }
}
