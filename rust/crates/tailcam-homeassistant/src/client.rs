//! Talking to one Home Assistant: sign-in tokens, its web API and its websocket.

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use reqwest::{Method, StatusCode};
use serde_json::{json, Map, Value};
use tungstenite::{Message, WebSocket};
use url::Url;

use crate::web::{LinkError, Web};

/// Home Assistant tries the camera's addresses before it answers a form, up
/// to 10 seconds for each.
const FORM_TIMEOUT: Duration = Duration::from_secs(45);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

fn not_answering() -> LinkError {
    LinkError::Unreachable("Home Assistant is not answering. TailCam keeps trying.".to_string())
}

fn not_ready() -> LinkError {
    LinkError::Unreachable("Home Assistant is not ready yet. TailCam keeps trying.".to_string())
}

/// A path as it may be logged: what follows `?` can name what was asked for.
fn without_query(path: &str) -> &str {
    path.split('?').next().unwrap_or(path)
}

fn no_longer_accepted() -> LinkError {
    LinkError::NeedsApproval(
        "Home Assistant no longer accepts TailCam. Press Connect again.".to_string(),
    )
}

/// Send one message to TailCam's own device in Home Assistant. The answer's
/// status and, when it is JSON, its body.
pub fn send_webhook(
    web: &Web,
    url: &str,
    webhook_id: &str,
    kind: &str,
    data: &Value,
) -> Option<(StatusCode, Option<Value>)> {
    // Escaped as 1.11 escapes it: everything but letters, digits and "_.-~".
    const KEEP: &percent_encoding::AsciiSet =
        &percent_encoding::NON_ALPHANUMERIC.remove(b'_').remove(b'.').remove(b'-').remove(b'~');
    let address =
        format!("{url}/api/webhook/{}", percent_encoding::utf8_percent_encode(webhook_id, KEEP));
    web.block(async {
        let response = web
            .direct
            .post(address)
            .timeout(Duration::from_secs(5))
            .json(&json!({ "type": kind, "data": data }))
            .send()
            .await
            .ok()?;
        let status = response.status();
        Some((status, response.json::<Value>().await.ok()))
    })
}

/// Trade the code from the approval page for tokens.
pub fn exchange_code(
    web: &Web,
    url: &str,
    client_id: &str,
    code: &str,
    verifier: &str,
) -> Result<Map<String, Value>, LinkError> {
    let stopped = || {
        LinkError::Unreachable("Home Assistant stopped answering. Press Connect again.".to_string())
    };
    let tokens: Value = web.block(async {
        let response = web
            .direct
            .post(format!("{url}/auth/token"))
            .timeout(REQUEST_TIMEOUT)
            .form(&[
                ("grant_type", "authorization_code"),
                ("code", code),
                ("client_id", client_id),
                ("code_verifier", verifier),
            ])
            .send()
            .await
            .map_err(|_| stopped())?;
        if response.status() != StatusCode::OK {
            return Ok(json!({}));
        }
        response.json::<Value>().await.map_err(|_| stopped())
    })?;
    let has_token =
        tokens.get("refresh_token").and_then(Value::as_str).is_some_and(|token| !token.is_empty());
    match tokens {
        Value::Object(tokens) if has_token => Ok(tokens),
        _ => Err(LinkError::NeedsApproval(
            "Home Assistant did not accept the approval. Press Connect again.".to_string(),
        )),
    }
}

/// The websocket runs over a socket of our own, encrypted or not.
enum Wire {
    Plain(TcpStream),
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
}

impl Read for Wire {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Plain(stream) => stream.read(buffer),
            Self::Tls(stream) => stream.read(buffer),
        }
    }
}

impl Write for Wire {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Plain(stream) => stream.write(buffer),
            Self::Tls(stream) => stream.write(buffer),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Plain(stream) => stream.flush(),
            Self::Tls(stream) => stream.flush(),
        }
    }
}

/// Trust what this computer trusts (a home certificate authority too), plus
/// the usual list for systems that keep none.
fn tls_config() -> Arc<rustls::ClientConfig> {
    static CONFIG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let mut roots = rustls::RootCertStore::empty();
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            for certificate in rustls_native_certs::load_native_certs().certs {
                let _ = roots.add(certificate);
            }
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let config = rustls::ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .expect("the default protocol versions")
                .with_root_certificates(roots)
                .with_no_client_auth();
            Arc::new(config)
        })
        .clone()
}

/// A form Home Assistant has opened: where it is sent, and the fields it
/// asks for.
#[derive(Debug, Clone)]
pub struct Form {
    pub path: String,
    /// `None` when Home Assistant did not say which fields it has.
    fields: Option<Vec<String>>,
}

impl Form {
    fn opened(path: String, body: &Value) -> Self {
        let fields = body.get("data_schema").and_then(Value::as_array).map(|schema| {
            schema
                .iter()
                .filter_map(|field| field.get("name").and_then(Value::as_str))
                .map(str::to_string)
                .collect()
        });
        Self { path, fields }
    }

    /// `answers` cut down to what this form asks for. Home Assistant refuses a
    /// form with a field it did not list and one without a field it requires,
    /// and its two camera forms differ: adding a camera asks for a name,
    /// changing one does not.
    pub fn fill(&self, answers: &Map<String, Value>) -> Value {
        let Some(fields) = &self.fields else { return Value::Object(answers.clone()) };
        let wanted = answers
            .iter()
            .filter(|(name, _)| fields.contains(name))
            .map(|(k, v)| (k.clone(), v.clone()));
        Value::Object(wanted.collect())
    }
}

/// What Home Assistant named when it refused a form as malformed: the
/// fields, and for a field it does not have, its own sentence about it.
/// Neither holds a value that was sent.
fn refused_fields(answer: Option<&Value>) -> String {
    let Some(errors) = answer.and_then(|answer| answer.get("errors")).and_then(Value::as_object)
    else {
        return String::new();
    };
    let mut named = Vec::new();
    for (field, said) in errors {
        match said.as_array() {
            Some(sentences) if field == "base" => {
                named.extend(sentences.iter().filter_map(Value::as_str).map(str::to_string));
            }
            _ => named.push(field.clone()),
        }
    }
    named.join(", ")
}

/// A signed-in connection. Dropping it closes its websocket.
pub struct HomeAssistant {
    pub url: String,
    web: Web,
    client_id: String,
    refresh_token: String,
    access_token: String,
    /// Both clocks: the first stands still while a laptop sleeps, and Home
    /// Assistant warns its owner about every expired token it is sent.
    expires: Option<(Instant, SystemTime)>,
    socket: Option<WebSocket<Wire>>,
    socket_id: u64,
}

impl HomeAssistant {
    pub fn new(web: Web, url: &str, client_id: &str, refresh_token: &str) -> Self {
        Self {
            url: url.to_string(),
            web,
            client_id: client_id.to_string(),
            refresh_token: refresh_token.to_string(),
            access_token: String::new(),
            expires: None,
            socket: None,
            socket_id: 0,
        }
    }

    pub fn close_socket(&mut self) {
        if let Some(mut socket) = self.socket.take() {
            let _ = socket.close(None);
            let _ = socket.flush();
        }
    }

    // -- sign-in -----------------------------------------------------------
    fn token(&mut self) -> Result<String, LinkError> {
        if let Some((steady, wall)) = self.expires {
            if !self.access_token.is_empty() && Instant::now() < steady && SystemTime::now() < wall
            {
                return Ok(self.access_token.clone());
            }
        }
        let form = [
            ("grant_type", "refresh_token"),
            ("refresh_token", self.refresh_token.as_str()),
            ("client_id", self.client_id.as_str()),
        ];
        let (status, body) = self.send_form("/auth/token", &form)?;
        let token = body.get("access_token").and_then(Value::as_str).unwrap_or("");
        if status == StatusCode::OK && !token.is_empty() {
            self.access_token = token.to_string();
            let lasts = body.get("expires_in").and_then(Value::as_i64).unwrap_or(1800) - 60;
            let lasts = Duration::from_secs(lasts.max(30) as u64);
            self.expires = Some((Instant::now() + lasts, SystemTime::now() + lasts));
            return Ok(self.access_token.clone());
        }
        if matches!(status, StatusCode::BAD_REQUEST | StatusCode::FORBIDDEN)
            && body.get("error").is_some()
        {
            return Err(no_longer_accepted());
        }
        tracing::debug!("Home Assistant answered {status} when asked for a new token");
        Err(not_ready())
    }

    /// Take the approval back.
    pub fn revoke(&mut self) -> Result<(), LinkError> {
        let token = self.refresh_token.clone();
        self.send_form("/auth/revoke", &[("token", token.as_str())]).map(|_| ())
    }

    fn send_form(
        &self,
        path: &str,
        form: &[(&str, &str)],
    ) -> Result<(StatusCode, Value), LinkError> {
        let address = format!("{}{path}", self.url);
        self.web.block(async {
            let response = self
                .web
                .direct
                .post(address)
                .timeout(REQUEST_TIMEOUT)
                .form(form)
                .send()
                .await
                .map_err(|_| not_answering())?;
            let status = response.status();
            Ok((status, response.json::<Value>().await.unwrap_or(Value::Null)))
        })
    }

    // -- web API -----------------------------------------------------------
    /// One signed-in request; signs in again once if the token went stale.
    /// The answer's status and body.
    pub fn request(
        &mut self,
        method: Method,
        path: &str,
        body: Option<&Value>,
        timeout: Duration,
    ) -> Result<(StatusCode, Vec<u8>), LinkError> {
        let address = format!("{}{path}", self.url);
        let mut answer = None;
        for attempt in 1..=2 {
            let token = self.token()?;
            let sent = self.web.block(async {
                let mut request = self
                    .web
                    .direct
                    .request(method.clone(), &address)
                    .timeout(timeout)
                    .bearer_auth(token);
                if let Some(body) = body {
                    request = request.json(body);
                }
                let response = request.send().await.map_err(|_| not_answering())?;
                let status = response.status();
                let bytes = response.bytes().await.map_err(|_| not_answering())?;
                Ok::<_, LinkError>((status, bytes.to_vec()))
            })?;
            if sent.0 != StatusCode::UNAUTHORIZED {
                answer = Some(sent);
                break;
            }
            self.access_token.clear();
            if attempt == 2 {
                // Home Assistant answers 401 to anyone who is not an administrator.
                return Err(LinkError::NeedsApproval(
                    "That Home Assistant account is not an administrator. Press Connect and \
                     sign in with an administrator account."
                        .to_string(),
                ));
            }
        }
        let (status, bytes) = answer.ok_or_else(not_answering)?;
        if matches!(
            status,
            StatusCode::BAD_GATEWAY | StatusCode::SERVICE_UNAVAILABLE | StatusCode::GATEWAY_TIMEOUT
        ) {
            tracing::debug!("Home Assistant answered {status} to {method} {}", without_query(path));
            return Err(not_ready());
        }
        Ok((status, bytes))
    }

    /// A signed-in request whose answer is JSON.
    pub fn json(
        &mut self,
        method: Method,
        path: &str,
        body: Option<&Value>,
        timeout: Duration,
    ) -> Result<Value, LinkError> {
        let (status, bytes) = self.request(method.clone(), path, body, timeout)?;
        if status.as_u16() < 400 {
            if let Ok(value) = serde_json::from_slice(&bytes) {
                return Ok(value);
            }
        }
        // 404 is what Home Assistant says for parts it has not loaded yet.
        // The path and the status only: a body can hold what a form was sent.
        tracing::debug!("Home Assistant answered {status} to {method} {}", without_query(path));
        Err(not_ready())
    }

    pub fn get(&mut self, path: &str) -> Result<Value, LinkError> {
        self.json(Method::GET, path, None, REQUEST_TIMEOUT)
    }

    // -- forms (adding an integration, changing its options) ---------------
    /// Start an "add integration" form, or with `options` the settings form
    /// of the entry `handler`. The form's path, and what it answered.
    fn open(&mut self, handler: &str, options: bool) -> Result<(String, Value), LinkError> {
        let base = if options {
            "/api/config/config_entries/options/flow"
        } else {
            "/api/config/config_entries/flow"
        };
        let body =
            self.json(Method::POST, base, Some(&json!({ "handler": handler })), FORM_TIMEOUT)?;
        let flow = body.get("flow_id").and_then(Value::as_str).ok_or_else(not_ready)?;
        Ok((format!("{base}/{flow}"), body))
    }

    pub fn open_form(&mut self, handler: &str, options: bool) -> Result<Form, LinkError> {
        self.open(handler, options).map(|(path, body)| Form::opened(path, &body))
    }

    /// What an entry's settings form is filled in with.
    pub fn options(&mut self, entry_id: &str) -> Result<Map<String, Value>, LinkError> {
        let (form, body) = self.open(entry_id, true)?;
        self.drop_form(&form);
        let mut filled = Map::new();
        for field in body.get("data_schema").and_then(Value::as_array).into_iter().flatten() {
            let Some(name) = field.get("name").and_then(Value::as_str) else { continue };
            let value = match field.get("default") {
                Some(value) => value.clone(),
                None => {
                    field.pointer("/description/suggested_value").cloned().unwrap_or(Value::Null)
                }
            };
            filled.insert(name.to_string(), value);
        }
        Ok(filled)
    }

    /// Send a form filled in with `answers`, as far as it asks for them.
    pub fn submit_form(
        &mut self,
        form: &Form,
        answers: &Map<String, Value>,
    ) -> Result<Value, LinkError> {
        let data = form.fill(answers);
        let (status, bytes) = self.request(Method::POST, &form.path, Some(&data), FORM_TIMEOUT)?;
        let answer = serde_json::from_slice::<Value>(&bytes).ok();
        if status == StatusCode::BAD_REQUEST {
            // "User input malformed": this Home Assistant's form and what
            // TailCam filled in do not fit. Waiting does not change that, so
            // it is said, with the fields Home Assistant named (never their
            // values).
            let about = refused_fields(answer.as_ref());
            let about = if about.is_empty() { String::new() } else { format!(" ({about})") };
            tracing::warn!("Home Assistant refused a camera's details as malformed{about}");
            return Err(LinkError::plain(format!(
                "Home Assistant did not accept the camera's details{about}. Update TailCam; if \
                 it is up to date, this version of Home Assistant is one it does not know yet."
            )));
        }
        match answer {
            Some(answer) if status.as_u16() < 400 => Ok(answer),
            _ => {
                tracing::debug!(
                    "Home Assistant answered {status} to POST {}",
                    without_query(&form.path)
                );
                Err(not_ready())
            }
        }
    }

    pub fn drop_form(&mut self, form: &str) {
        if let Err(error) = self.request(Method::DELETE, form, None, REQUEST_TIMEOUT) {
            tracing::debug!("dropping a Home Assistant form: {error}");
        }
    }

    pub fn delete_entry(&mut self, entry_id: &str) -> Result<(), LinkError> {
        let path = format!("/api/config/config_entries/entry/{entry_id}");
        let (status, _) = self.request(Method::DELETE, &path, None, REQUEST_TIMEOUT)?;
        // 404: already gone.
        if status == StatusCode::OK || status == StatusCode::NOT_FOUND {
            Ok(())
        } else {
            Err(LinkError::plain("Home Assistant did not remove everything. Try again."))
        }
    }

    // -- websocket ---------------------------------------------------------
    /// Run one websocket command and return its result.
    pub fn command(&mut self, kind: &str, fields: Value) -> Result<Value, LinkError> {
        if self.socket.is_none() {
            self.open_socket()?;
        }
        self.socket_id += 1;
        let id = self.socket_id;
        let mut message = Map::new();
        message.insert("id".to_string(), json!(id));
        message.insert("type".to_string(), json!(kind));
        if let Value::Object(fields) = fields {
            message.extend(fields);
        }
        let answer = self.exchange(Value::Object(message), |answer| {
            answer.get("id").and_then(Value::as_u64) == Some(id)
                && answer.get("type").and_then(Value::as_str) == Some("result")
        });
        let answer = match answer {
            Ok(answer) => answer,
            Err(()) => {
                self.close_socket();
                return Err(not_answering());
            }
        };
        if answer.get("success").and_then(Value::as_bool) != Some(true) {
            let message = answer.pointer("/error/message").and_then(Value::as_str).unwrap_or(kind);
            return Err(LinkError::Command(message.to_string()));
        }
        Ok(answer.get("result").cloned().unwrap_or(Value::Null))
    }

    /// Send one message if there is one, and read until an answer that `wanted` accepts.
    fn exchange(&mut self, message: Value, wanted: impl Fn(&Value) -> bool) -> Result<Value, ()> {
        let socket = self.socket.as_mut().ok_or(())?;
        if !message.is_null() {
            socket.send(Message::text(message.to_string())).map_err(|_| ())?;
        }
        loop {
            match socket.read().map_err(|_| ())? {
                Message::Text(text) => {
                    let answer: Value = serde_json::from_str(text.as_str()).map_err(|_| ())?;
                    if wanted(&answer) {
                        return Ok(answer);
                    }
                }
                Message::Close(_) => return Err(()),
                _ => {}
            }
        }
    }

    fn open_socket(&mut self) -> Result<(), LinkError> {
        let token = self.token()?;
        let parsed = Url::parse(&self.url).map_err(|_| not_answering())?;
        let secure = parsed.scheme() == "https";
        let host = parsed.host_str().unwrap_or("").to_string();
        let port = parsed.port().unwrap_or(if secure { 443 } else { 80 });
        // On a socket of our own it cannot be redirected to another address,
        // which would then get the token. Never through a proxy.
        let address = (host.trim_matches(['[', ']']), port)
            .to_socket_addrs()
            .ok()
            .and_then(|mut addresses| addresses.next())
            .ok_or_else(not_answering)?;
        let stream = TcpStream::connect_timeout(&address, Duration::from_secs(10))
            .map_err(|_| not_answering())?;
        // An answer to a command is waited for this long, as in 1.11.
        let _ = stream.set_read_timeout(Some(Duration::from_secs(20)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(20)));
        let wire = if secure {
            let name = rustls::pki_types::ServerName::try_from(host.clone())
                .map_err(|_| not_answering())?;
            let connection =
                rustls::ClientConnection::new(tls_config(), name).map_err(|_| not_answering())?;
            Wire::Tls(Box::new(rustls::StreamOwned::new(connection, stream)))
        } else {
            Wire::Plain(stream)
        };
        let target = format!("ws{}/api/websocket", self.url.trim_start_matches("http"));
        let (socket, _) = tungstenite::client(target, wire).map_err(|error| {
            tracing::debug!("Home Assistant's websocket did not open: {error}");
            not_answering()
        })?;
        self.socket = Some(socket);
        self.socket_id = 0;
        // auth_required, then our token, then auth_ok.
        let asked = self.exchange(Value::Null, |_| true);
        let accepted = asked.and_then(|_| {
            self.exchange(json!({ "type": "auth", "access_token": token }), |_| true)
        });
        match accepted {
            Ok(answer) if answer.get("type").and_then(Value::as_str) == Some("auth_ok") => Ok(()),
            Ok(_) => {
                self.close_socket();
                Err(no_longer_accepted())
            }
            Err(()) => {
                tracing::debug!("Home Assistant's websocket closed before signing in");
                self.close_socket();
                Err(not_answering())
            }
        }
    }
}

impl Drop for HomeAssistant {
    fn drop(&mut self) {
        self.close_socket();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answers() -> Map<String, Value> {
        json!({
            "name": "Porch",
            "mjpeg_url": "http://127.0.0.1:8088/stream/a.mjpg",
            "still_image_url": "http://127.0.0.1:8088/stream/a/snapshot.jpg",
            "username": "",
            "password": "",
            "verify_ssl": true,
        })
        .as_object()
        .cloned()
        .unwrap()
    }

    /// The two camera forms of a real Home Assistant (2026.2.3), as it
    /// describes them.
    fn form(with_name: bool) -> Form {
        let mut schema = vec![
            json!({"type": "string", "name": "mjpeg_url", "required": true, "default": null}),
            json!({"type": "string", "name": "still_image_url", "optional": true}),
            json!({"type": "string", "name": "username", "optional": true}),
            json!({"type": "string", "name": "password", "optional": true, "default": ""}),
            json!({"type": "boolean", "name": "verify_ssl", "optional": true, "default": true}),
        ];
        if with_name {
            schema.insert(0, json!({"type": "string", "name": "name", "required": true}));
        }
        Form::opened("/form".to_string(), &json!({"flow_id": "f", "data_schema": schema}))
    }

    #[test]
    fn a_form_is_filled_in_with_what_it_asks_for_and_nothing_else() {
        // Adding a camera: Home Assistant refuses the form without a name.
        let new = form(true).fill(&answers());
        assert_eq!(new["name"], "Porch");
        assert_eq!(new.as_object().unwrap().len(), 6);
        // Changing one: it refuses the form with a name.
        let change = form(false).fill(&answers());
        assert!(change.get("name").is_none());
        assert_eq!(change.as_object().unwrap().len(), 5);
        assert_eq!(change["mjpeg_url"], "http://127.0.0.1:8088/stream/a.mjpg");
        // A Home Assistant that does not say what its form has gets it all.
        let unknown = Form::opened("/form".to_string(), &json!({"flow_id": "f"}));
        assert_eq!(unknown.fill(&answers()), Value::Object(answers()));
    }

    #[test]
    fn a_refusal_names_fields_and_never_what_was_sent() {
        let missing = json!({"errors": {"name": "expected str"}});
        assert_eq!(refused_fields(Some(&missing)), "name");
        let extra = json!({"errors": {"base": ["extra keys not allowed @ data['name']"]}});
        assert_eq!(refused_fields(Some(&extra)), "extra keys not allowed @ data['name']");
        assert_eq!(refused_fields(Some(&json!({"message": "no"}))), "");
        assert_eq!(refused_fields(None), "");
    }
}
