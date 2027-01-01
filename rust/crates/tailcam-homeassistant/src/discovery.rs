//! Finding Home Assistant on the network.
//!
//! Home Assistant announces itself over mDNS. When nothing is heard, a few
//! usual addresses are tried. Nothing is listed before it answers as Home
//! Assistant.

use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

use futures_util::future::join_all;
use futures_util::stream::{self, StreamExt};
use serde_json::Value;
use url::Url;

use crate::net::{lan_addresses, lan_ip, same_place};
use crate::web::{certificate_trouble, LinkError, Web};

pub const PORT: u16 = 8123;
const SERVICE: &str = "_home-assistant._tcp.local.";

/// One Home Assistant that answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoundHome {
    /// Home Assistant's own id when it told us, else its address.
    pub id: String,
    pub name: String,
    /// `scheme://host:port`, no trailing slash.
    pub url: String,
    pub version: String,
}

impl FoundHome {
    fn at(url: String) -> Self {
        Self { id: url.clone(), name: "Home Assistant".to_string(), url, version: String::new() }
    }

    pub fn json(&self) -> Value {
        serde_json::json!({
            "id": self.id, "name": self.name, "url": self.url, "version": self.version,
        })
    }
}

/// `scheme://host[:port]` of an address, with the port only when it is not
/// the scheme's own.
fn origin(url: &Url) -> Option<String> {
    let host = url.host_str()?;
    Some(match url.port() {
        Some(port) => format!("{}://{host}:{port}", url.scheme()),
        None => format!("{}://{host}", url.scheme()),
    })
}

/// The address Home Assistant really answers on at `url`, or nothing.
pub async fn identify(web: &Web, url: &str, timeout: Duration) -> Option<String> {
    let response =
        web.following.get(format!("{url}/manifest.json")).timeout(timeout).send().await.ok()?;
    let (status, answered) = (response.status(), response.url().clone());
    let body: Value = response.json().await.ok()?;
    let is_it = status == reqwest::StatusCode::OK
        && body.get("name").and_then(Value::as_str) == Some("Home Assistant");
    is_it.then(|| origin(&answered)).flatten()
}

/// The first of `urls` that is Home Assistant, asking all at once.
async fn first_home(web: &Web, urls: &[String], timeout: Duration) -> Option<String> {
    let mut ordered: Vec<&String> = Vec::new();
    for url in urls {
        if !ordered.contains(&url) {
            ordered.push(url);
        }
    }
    join_all(ordered.into_iter().map(|url| identify(web, url, timeout)))
        .await
        .into_iter()
        .flatten()
        .next()
}

const NOT_AN_ADDRESS: &str = "That is not an address. Try something like http://192.168.1.20:8123";

/// What a person's typed address can mean, likeliest first.
pub fn typed_urls(text: &str) -> Result<Vec<String>, LinkError> {
    let text = text.trim();
    let not_an_address = || LinkError::plain(NOT_AN_ADDRESS);
    let has_scheme = text.contains("://");
    let scheme = if has_scheme {
        text.split("://").next().unwrap_or("").to_lowercase()
    } else {
        String::new()
    };
    if has_scheme && scheme != "http" && scheme != "https" {
        return Err(not_an_address());
    }
    // Only the host and the port are read; a path someone pasted along is dropped.
    let rest = if has_scheme { text.split_once("://").map_or("", |(_, rest)| rest) } else { text };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.contains('@') {
        return Err(not_an_address());
    }
    let parsed = Url::parse(&format!("http://{authority}")).map_err(|_| not_an_address())?;
    let host = parsed.host_str().unwrap_or("").to_string();
    // The port as it was typed: the parser drops one that is the scheme's own.
    let typed_port = authority
        .rsplit_once(':')
        .filter(|(before, _)| !before.ends_with(']') || before.starts_with('['))
        .and_then(|(_, port)| port.parse::<u16>().ok())
        .filter(|_| !authority.ends_with(']'));
    let bad_character =
        |c: char| c.is_whitespace() || matches!(c, '\\' | '%' | '<' | '>' | '"' | '\'');
    if host.is_empty() || authority.chars().any(bad_character) {
        return Err(not_an_address());
    }
    let schemes: Vec<&str> = if has_scheme { vec![scheme.as_str()] } else { vec!["http", "https"] };
    Ok(match typed_port.filter(|port| *port != 0) {
        Some(port) => schemes.iter().map(|s| format!("{s}://{host}:{port}")).collect(),
        None => schemes
            .iter()
            .flat_map(|s| [format!("{s}://{host}:{PORT}"), format!("{s}://{host}")])
            .collect(),
    })
}

/// Check an address someone typed. The error says why it is not listed.
pub fn find_typed(web: &Web, text: &str) -> Result<FoundHome, LinkError> {
    let urls = typed_urls(text)?;
    let timeout = Duration::from_secs(5);
    web.block(async {
        if let Some(url) = first_home(web, &urls, timeout).await {
            return Ok(FoundHome::at(url));
        }
        for candidate in &urls {
            match web.following.get(candidate).timeout(timeout).send().await {
                Ok(_) => {
                    return Err(LinkError::plain(format!(
                        "Something answers at {candidate}, but not Home Assistant."
                    )))
                }
                Err(error) if certificate_trouble(&error) => {
                    return Err(LinkError::plain(
                        "This computer does not trust that address's certificate. Type the \
                         address the certificate was made for.",
                    ))
                }
                Err(_) => {}
            }
        }
        Err(LinkError::plain(format!(
            "Nothing answers at {}. Check the address and that it is running.",
            urls[0]
        )))
    })
}

// -- mDNS --------------------------------------------------------------------

/// One announcement: who says they are Home Assistant, and where to try them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Heard {
    pub name: String,
    pub uuid: String,
    pub version: String,
    pub urls: Vec<String>,
}

fn cut(text: &str, most: usize) -> String {
    text.chars().take(most).collect()
}

/// The addresses to try for one announcement, likeliest first: what it says
/// its own address is, then the numbers it was heard from, then its address
/// for the outside.
pub fn read_announcement(
    properties: &HashMap<String, String>,
    addresses: &[Ipv4Addr],
    port: u16,
) -> Heard {
    let property = |key: &str| properties.get(key).map(String::as_str).unwrap_or("");
    let port = if port == 0 { PORT } else { port };
    let mut numbers = addresses.to_vec();
    numbers.sort();
    // Docker's and Home Assistant OS's inner networks are announced too: last.
    numbers.sort_by_key(|ip| ip.octets()[0] == 172);
    let mut candidates = vec![property("internal_url").to_string()];
    for scheme in ["http", "https"] {
        candidates.extend(numbers.iter().map(|ip| format!("{scheme}://{ip}:{port}")));
    }
    candidates.push(property("external_url").to_string());
    let name = cut(property("location_name"), 100);
    Heard {
        name: if name.is_empty() { "Home Assistant".to_string() } else { name },
        uuid: cut(property("uuid"), 100),
        version: cut(property("version"), 40),
        urls: candidates
            .into_iter()
            .filter(|url| url.starts_with("http://") || url.starts_with("https://"))
            .map(|url| url.trim_end_matches('/').to_string())
            .collect(),
    }
}

/// Ask over mDNS who is Home Assistant and collect the answers.
fn listen(seconds: f64) -> Vec<Heard> {
    let daemon = match mdns_sd::ServiceDaemon::new() {
        Ok(daemon) => daemon,
        Err(error) => {
            tracing::debug!("cannot listen for Home Assistant over mDNS: {error}");
            return Vec::new();
        }
    };
    let Ok(events) = daemon.browse(SERVICE) else {
        let _ = daemon.shutdown();
        return Vec::new();
    };
    let mut heard: Vec<(String, Heard)> = Vec::new();
    let mut until = Instant::now() + Duration::from_secs_f64(seconds);
    let mut got_one = false;
    loop {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        let Ok(event) = events.recv_timeout(left) else { break };
        let mdns_sd::ServiceEvent::ServiceResolved(info) = event else { continue };
        let properties: HashMap<String, String> = info
            .txt_properties
            .iter()
            .map(|property| (property.key().to_string(), property.val_str().to_string()))
            .collect();
        let addresses: Vec<Ipv4Addr> = info.get_addresses_v4().into_iter().collect();
        let entry = read_announcement(&properties, &addresses, info.port);
        let key = if entry.uuid.is_empty() { info.fullname.clone() } else { entry.uuid.clone() };
        match heard.iter_mut().find(|(known, _)| *known == key) {
            Some(slot) => slot.1 = entry,
            None => heard.push((key, entry)),
        }
        if !got_one {
            // A second home may only answer the repeated question.
            got_one = true;
            until = Instant::now() + Duration::from_secs(2);
        }
    }
    let _ = daemon.stop_browse(SERVICE);
    let _ = daemon.shutdown();
    heard.into_iter().map(|(_, entry)| entry).collect()
}

// -- the search --------------------------------------------------------------

/// Every address next to this computer's own, at most 254 per network.
fn local_network() -> Vec<Ipv4Addr> {
    let mut out = Vec::new();
    for lan in lan_addresses().into_iter().take(2) {
        let prefix = u32::from(lan.prefix.max(24));
        let mask = u32::MAX << (32 - prefix);
        let network = u32::from(lan.ip) & mask;
        let last = network | !mask;
        // The hosts of the network: not its own number, not its broadcast one.
        out.extend(((network + 1)..last).map(Ipv4Addr::from).filter(|ip| *ip != lan.ip));
    }
    out
}

async fn listening(ip: Ipv4Addr) -> Option<String> {
    let connect = tokio::net::TcpStream::connect((ip, PORT));
    match tokio::time::timeout(Duration::from_millis(800), connect).await {
        Ok(Ok(_)) => Some(format!("http://{ip}:{PORT}")),
        _ => None,
    }
}

/// Every Home Assistant found. `tailnet` lists other computers to try when
/// nothing is announced; `deep` also tries every address on the local network.
pub fn find_homes(web: &Web, tailnet: &[String], deep: bool) -> Vec<FoundHome> {
    let timeout = Duration::from_secs(3);
    let announced = listen(4.0);
    web.block(async {
        let mut found: Vec<FoundHome> = Vec::new();
        for heard in announced {
            if let Some(url) = first_home(web, &heard.urls, timeout).await {
                if !found.iter().any(|known| known.url == url) {
                    let id = if heard.uuid.is_empty() { url.clone() } else { heard.uuid };
                    found.push(FoundHome { id, name: heard.name, url, version: heard.version });
                }
            }
        }
        if found.is_empty() || deep {
            // This computer by its network address if possible: whoever opens
            // the dashboard on a phone has to reach it too.
            let mut own: Vec<String> =
                lan_ip().into_iter().map(|ip| format!("http://{ip}:{PORT}")).collect();
            own.push(format!("http://127.0.0.1:{PORT}"));
            let here = first_home(web, &own, timeout).await;
            let mut urls: Vec<String> = ["homeassistant.local", "homeassistant"]
                .into_iter()
                .map(str::to_string)
                .chain(tailnet.iter().cloned())
                .map(|name| format!("http://{name}:{PORT}"))
                .collect();
            if deep {
                let open: Vec<Option<String>> = stream::iter(local_network())
                    .map(listening)
                    .buffer_unordered(64)
                    .collect()
                    .await;
                urls.extend(open.into_iter().flatten());
            }
            let mut unique: Vec<String> = Vec::new();
            for url in urls {
                if !unique.contains(&url) {
                    unique.push(url);
                }
            }
            let answers = stream::iter(unique)
                .map(|url| async move { identify(web, &url, timeout).await })
                .buffered(16)
                .collect::<Vec<_>>()
                .await;
            for url in std::iter::once(here).chain(answers).flatten() {
                if !found.iter().any(|known| same_place(&url, &known.url)) {
                    found.push(FoundHome::at(url));
                }
            }
        }
        found
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn urls(text: &str) -> Vec<String> {
        typed_urls(text).unwrap()
    }

    #[test]
    fn a_typed_address_means_these_in_this_order() {
        assert_eq!(
            urls("192.168.1.20"),
            [
                "http://192.168.1.20:8123",
                "http://192.168.1.20",
                "https://192.168.1.20:8123",
                "https://192.168.1.20",
            ]
        );
        assert_eq!(
            urls(" homeassistant.local:8124 "),
            ["http://homeassistant.local:8124", "https://homeassistant.local:8124",]
        );
        assert_eq!(urls("https://ha.example"), ["https://ha.example:8123", "https://ha.example"]);
        assert_eq!(urls("http://10.0.0.2:8123/lovelace/0"), ["http://10.0.0.2:8123"]);
        assert_eq!(urls("HTTP://Home.Local"), ["http://home.local:8123", "http://home.local"]);
        assert_eq!(urls("[fd00::5]:8123"), ["http://[fd00::5]:8123", "https://[fd00::5]:8123"]);
        assert_eq!(urls("[fd00::5]")[0], "http://[fd00::5]:8123");
        for bad in ["", "   ", "ftp://x", "user@host", "http://user:pw@host", "a b", "x<y", "'"] {
            assert_eq!(
                typed_urls(bad),
                Err(LinkError::plain(NOT_AN_ADDRESS)),
                "{bad:?} is not an address"
            );
        }
    }

    #[test]
    fn an_announcement_is_tried_at_its_own_address_first() {
        let properties: HashMap<String, String> = [
            ("location_name", "Our House"),
            ("uuid", "abc123"),
            ("version", "2026.12.4"),
            ("internal_url", "http://homeassistant.local:8123/"),
            ("external_url", "https://out.example"),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect();
        let addresses = ["172.30.32.1".parse().unwrap(), "192.168.1.20".parse().unwrap()];
        let heard = read_announcement(&properties, &addresses, 8123);
        assert_eq!((heard.name.as_str(), heard.uuid.as_str()), ("Our House", "abc123"));
        assert_eq!(heard.version, "2026.12.4");
        assert_eq!(
            heard.urls,
            [
                "http://homeassistant.local:8123",
                "http://192.168.1.20:8123",
                "http://172.30.32.1:8123",
                "https://192.168.1.20:8123",
                "https://172.30.32.1:8123",
                "https://out.example",
            ]
        );
        // Nothing said: the usual name, the usual port, only the numbers.
        let bare = read_announcement(&HashMap::new(), &["10.0.0.9".parse().unwrap()], 0);
        assert_eq!(bare.name, "Home Assistant");
        assert_eq!(bare.urls, ["http://10.0.0.9:8123", "https://10.0.0.9:8123"]);
        assert!(bare.uuid.is_empty() && bare.version.is_empty());
    }

    #[test]
    fn an_origin_names_its_port_only_when_it_is_not_the_usual_one() {
        let of = |text: &str| origin(&Url::parse(text).unwrap()).unwrap();
        assert_eq!(of("http://127.0.0.1:8123/manifest.json"), "http://127.0.0.1:8123");
        assert_eq!(of("https://ha.example/manifest.json"), "https://ha.example");
        assert_eq!(of("http://[fd00::5]:8123/x"), "http://[fd00::5]:8123");
    }
}
