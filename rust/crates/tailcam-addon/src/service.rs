//! One add-on service: a Python child process and the conversation with it.
//!
//! A service is started the first time it is asked something, and started
//! again, after a growing pause, whenever it has died. The conversation is
//! JSON-RPC 2.0, one message per line: requests go down the child's standard
//! input, answers and notifications come back up its standard output, and
//! whatever it writes to standard error is copied into this process's log.
//!
//! Everything here blocks, and is meant to be called from worker threads.
//! Several threads may call at once; answers are matched to callers by id.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde_json::{json, Value};

use crate::python::quiet;

/// What it takes to start a service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launch {
    pub python: PathBuf,
    /// The folder holding the `tailcam_addon` package.
    pub package: PathBuf,
    /// Extra environment for the child.
    pub env: Vec<(String, String)>,
    /// The folder the child runs in. Libraries drop files where they stand
    /// (Ultralytics downloads base weights there), so it must not be
    /// wherever the server happened to be started.
    pub cwd: PathBuf,
}

/// Works out how to start the service, each time it is started: the Python
/// it needs may have been installed since the last attempt.
pub type Launcher = Arc<dyn Fn() -> Result<Launch, String> + Send + Sync>;

/// Receives the notifications a service sends (progress, for example).
pub type Notified = Arc<dyn Fn(&str, &Value) + Send + Sync>;

#[derive(Debug, Clone, PartialEq)]
pub enum AddonError {
    /// The service is not running and cannot be started right now. The text
    /// says why, in words fit for the dashboard.
    Unavailable(String),
    /// The service went away while the request was open.
    Lost(String),
    /// No answer in the time allowed.
    Timeout(String),
    /// The service answered, and the answer was no.
    Refused { code: i64, message: String },
}

impl std::fmt::Display for AddonError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AddonError::Unavailable(reason) | AddonError::Lost(reason) => f.write_str(reason),
            AddonError::Timeout(method) => write!(f, "the Python add-on did not answer {method}"),
            AddonError::Refused { message, .. } => f.write_str(message),
        }
    }
}

impl std::error::Error for AddonError {}

type Answer = Result<Value, AddonError>;

struct Running {
    generation: u64,
    stdin: Mutex<Option<ChildStdin>>,
    child: Mutex<Child>,
    pending: Mutex<HashMap<u64, mpsc::Sender<Answer>>>,
    alive: AtomicBool,
    /// Stopped on purpose (asked to, or idle too long), not by a failure.
    retired: AtomicBool,
    last_used: Mutex<Instant>,
}

impl Running {
    fn write(&self, line: &[u8]) -> std::io::Result<()> {
        let mut stdin = self.stdin.lock();
        let Some(pipe) = stdin.as_mut() else {
            return Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "closed"));
        };
        pipe.write_all(line)?;
        pipe.flush()
    }

    /// Stop the child for certain: close its input, give it a moment, then
    /// end it.
    fn end(&self, grace: Duration) {
        self.alive.store(false, Ordering::SeqCst);
        *self.stdin.lock() = None;
        let deadline = Instant::now() + grace;
        let mut child = self.child.lock();
        loop {
            match child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                _ => break,
            }
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

#[derive(Default)]
struct State {
    running: Option<Arc<Running>>,
    /// Deaths and failed starts in a row.
    failures: u32,
    retry_at: Option<Instant>,
    /// Unanswered requests in a row.
    timeouts: u32,
}

pub struct Service {
    name: &'static str,
    launcher: Launcher,
    notified: Notified,
    /// Stop the child once nothing has been asked of it for this long. For
    /// services that are cheap to start and only used now and then.
    idle_limit: Option<Duration>,
    state: Mutex<State>,
    next_id: AtomicU64,
    generations: AtomicU64,
}

/// How long to leave a service alone after it has failed `failures` times in
/// a row. The first failure is retried at once: one crash is bad luck.
fn pause(failures: u32) -> Duration {
    match failures {
        0 | 1 => Duration::ZERO,
        more => Duration::from_secs(1 << (more - 2).min(6)).min(Duration::from_secs(60)),
    }
}

impl Service {
    pub fn new(name: &'static str, launcher: Launcher, notified: Notified) -> Arc<Self> {
        Self::build(name, launcher, notified, None)
    }

    /// A service whose child is stopped after `limit` with nothing asked of
    /// it, and started again by the next call.
    pub fn resting(
        name: &'static str,
        launcher: Launcher,
        notified: Notified,
        limit: Duration,
    ) -> Arc<Self> {
        Self::build(name, launcher, notified, Some(limit))
    }

    fn build(
        name: &'static str,
        launcher: Launcher,
        notified: Notified,
        idle_limit: Option<Duration>,
    ) -> Arc<Self> {
        Arc::new(Self {
            name,
            launcher,
            notified,
            idle_limit,
            state: Mutex::new(State::default()),
            next_id: AtomicU64::new(1),
            generations: AtomicU64::new(0),
        })
    }

    pub fn name(&self) -> &'static str {
        self.name
    }

    /// Whether the child is up right now. Never starts it.
    pub fn running(&self) -> bool {
        let state = self.state.lock();
        state.running.as_ref().is_some_and(|running| running.alive.load(Ordering::SeqCst))
    }

    /// Make sure the child is up, and say which start of it this is. A
    /// caller that set the service up (loaded plugins into it, say) compares
    /// this with the number it saw then to learn that it must do so again.
    pub fn start(&self) -> Result<u64, AddonError> {
        self.session().map(|running| running.generation)
    }

    fn session(&self) -> Result<Arc<Running>, AddonError> {
        let mut state = self.state.lock();
        if let Some(running) = &state.running {
            if running.alive.load(Ordering::SeqCst) {
                *running.last_used.lock() = Instant::now();
                return Ok(running.clone());
            }
            if running.retired.load(Ordering::SeqCst) {
                // Put to rest for being idle: nothing went wrong.
                state.running = None;
            } else {
                // It died on its own since the last call.
                tracing::warn!("the Python add-on's {} service stopped", self.name);
                state.running = None;
                state.failures += 1;
                state.retry_at = Some(Instant::now() + pause(state.failures));
            }
        }
        if let Some(wait) = state.retry_at.and_then(|at| at.checked_duration_since(Instant::now()))
        {
            if !wait.is_zero() {
                return Err(AddonError::Unavailable(format!(
                    "The Python add-on's {} service keeps stopping; trying again in {} s.",
                    self.name,
                    wait.as_secs().max(1)
                )));
            }
        }
        match self.spawn() {
            Ok(running) => {
                state.running = Some(running.clone());
                state.retry_at = None;
                state.timeouts = 0;
                Ok(running)
            }
            Err(reason) => {
                state.failures += 1;
                state.retry_at = Some(Instant::now() + pause(state.failures));
                Err(AddonError::Unavailable(reason))
            }
        }
    }

    fn spawn(&self) -> Result<Arc<Running>, String> {
        let launch = (self.launcher)()?;
        let mut command = Command::new(&launch.python);
        // The package comes first on the module path, ahead of anything the
        // user's environment adds.
        let mut module_path = vec![launch.package.clone()];
        if let Some(existing) = std::env::var_os("PYTHONPATH") {
            module_path.extend(std::env::split_paths(&existing));
        }
        let module_path = std::env::join_paths(module_path).map_err(|err| err.to_string())?;
        std::fs::create_dir_all(&launch.cwd)
            .map_err(|err| format!("could not create {}: {err}", launch.cwd.display()))?;
        command
            .args(["-u", "-m", "tailcam_addon", self.name])
            .current_dir(&launch.cwd)
            .env("PYTHONPATH", module_path)
            // Log lines may hold any text; never let the console's code page
            // turn one into a crash.
            .env("PYTHONIOENCODING", "utf-8")
            .env("PYTHONUTF8", "1")
            .envs(launch.env.iter().map(|(name, value)| (name, value)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = quiet(&mut command)
            .spawn()
            .map_err(|err| format!("could not start {}: {err}", launch.python.display()))?;
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            let _ = child.kill();
            return Err("could not open the add-on's pipes".to_string());
        };
        let running = Arc::new(Running {
            generation: self.generations.fetch_add(1, Ordering::SeqCst) + 1,
            stdin: Mutex::new(Some(stdin)),
            child: Mutex::new(child),
            pending: Mutex::new(HashMap::new()),
            alive: AtomicBool::new(true),
            retired: AtomicBool::new(false),
            last_used: Mutex::new(Instant::now()),
        });

        let name = self.name;
        std::thread::Builder::new()
            .name(format!("addon-{name}-log"))
            .spawn(move || {
                let mut reader = BufReader::new(stderr);
                let mut line = Vec::new();
                while matches!(reader.read_until(b'\n', &mut line), Ok(read) if read > 0) {
                    let text = String::from_utf8_lossy(&line);
                    let text = text.trim_end();
                    if !text.is_empty() {
                        tracing::info!("[python {name}] {text}");
                    }
                    line.clear();
                }
            })
            .map_err(|err| err.to_string())?;

        let reading = running.clone();
        let notified = self.notified.clone();
        std::thread::Builder::new()
            .name(format!("addon-{name}"))
            .spawn(move || {
                let mut reader = BufReader::new(stdout);
                let mut line = Vec::new();
                while matches!(reader.read_until(b'\n', &mut line), Ok(read) if read > 0) {
                    if let Ok(message) = serde_json::from_slice::<Value>(&line) {
                        deliver(&reading, &notified, message);
                    }
                    line.clear();
                }
                // The child closed its output: it has exited or is about to.
                reading.alive.store(false, Ordering::SeqCst);
                let waiting: Vec<_> = reading.pending.lock().drain().collect();
                for (_, caller) in waiting {
                    let _ = caller.send(Err(AddonError::Lost(format!(
                        "The Python add-on's {name} service stopped before it answered."
                    ))));
                }
                reading.end(Duration::from_secs(2));
            })
            .map_err(|err| err.to_string())?;
        if let Some(limit) = self.idle_limit {
            let resting = running.clone();
            std::thread::Builder::new()
                .name(format!("addon-{name}-idle"))
                .spawn(move || {
                    while resting.alive.load(Ordering::SeqCst) {
                        std::thread::sleep(Duration::from_secs(1).min(limit));
                        let quiet = resting.last_used.lock().elapsed() >= limit;
                        if quiet && resting.pending.lock().is_empty() {
                            resting.retired.store(true, Ordering::SeqCst);
                            let _ =
                                resting.write(b"{\"jsonrpc\":\"2.0\",\"method\":\"shutdown\"}\n");
                            resting.end(Duration::from_secs(2));
                            tracing::info!("the Python add-on's {name} service is resting");
                        }
                    }
                })
                .map_err(|err| err.to_string())?;
        }
        tracing::info!("started the Python add-on's {name} service");
        Ok(running)
    }

    /// Ask the service something and wait for the answer. Starts it first
    /// if it is not running.
    pub fn call(&self, method: &str, params: Value, timeout: Duration) -> Answer {
        let running = self.session()?;
        self.call_on(&running, method, params, timeout)
    }

    /// Like [`Service::call`], but only of a service that is running
    /// already: `None` where asking would have started it.
    pub fn ask(&self, method: &str, params: Value, timeout: Duration) -> Option<Answer> {
        let running = {
            let state = self.state.lock();
            state.running.clone().filter(|running| running.alive.load(Ordering::SeqCst))
        }?;
        Some(self.call_on(&running, method, params, timeout))
    }

    fn call_on(
        &self,
        running: &Arc<Running>,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Answer {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (caller, answer) = mpsc::channel();
        running.pending.lock().insert(id, caller);
        let gone = || {
            AddonError::Lost(format!("The Python add-on's {} service is not running.", self.name))
        };
        // If the reader finished before the line above, nobody will ever
        // answer this id.
        if !running.alive.load(Ordering::SeqCst) {
            running.pending.lock().remove(&id);
            return Err(gone());
        }
        let mut line = serde_json::to_vec(
            &json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
        )
        .map_err(|err| AddonError::Refused { code: 0, message: err.to_string() })?;
        line.push(b'\n');
        if running.write(&line).is_err() {
            running.pending.lock().remove(&id);
            return Err(gone());
        }
        match answer.recv_timeout(timeout) {
            Ok(result) => {
                if !matches!(result, Err(AddonError::Lost(_))) {
                    let mut state = self.state.lock();
                    state.failures = 0;
                    state.timeouts = 0;
                }
                result
            }
            Err(RecvTimeoutError::Timeout) => {
                running.pending.lock().remove(&id);
                let stuck = {
                    let mut state = self.state.lock();
                    state.timeouts += 1;
                    state.timeouts >= 3
                };
                if stuck {
                    // Three in a row with no answer: it is not coming back.
                    tracing::warn!(
                        "the Python add-on's {} service has stopped answering; restarting it",
                        self.name
                    );
                    running.end(Duration::ZERO);
                }
                Err(AddonError::Timeout(method.to_string()))
            }
            Err(RecvTimeoutError::Disconnected) => Err(gone()),
        }
    }

    /// Stop the child, if it is running. It is started again by the next
    /// call.
    pub fn stop(&self) {
        let running = {
            let mut state = self.state.lock();
            state.failures = 0;
            state.retry_at = None;
            state.running.take()
        };
        if let Some(running) = running {
            running.retired.store(true, Ordering::SeqCst);
            let _ = running.write(b"{\"jsonrpc\":\"2.0\",\"method\":\"shutdown\"}\n");
            running.end(Duration::from_secs(2));
            tracing::info!("stopped the Python add-on's {} service", self.name);
        }
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        self.stop();
    }
}

fn deliver(running: &Running, notified: &Notified, message: Value) {
    let Some(message) = message.as_object() else { return };
    if let Some(method) = message.get("method").and_then(Value::as_str) {
        notified(method, message.get("params").unwrap_or(&Value::Null));
        return;
    }
    let Some(id) = message.get("id").and_then(Value::as_u64) else { return };
    let Some(caller) = running.pending.lock().remove(&id) else { return };
    let answer = match message.get("error") {
        Some(error) => Err(AddonError::Refused {
            code: error.get("code").and_then(Value::as_i64).unwrap_or(0),
            message: error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("the add-on reported an error")
                .to_string(),
        }),
        None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
    };
    let _ = caller.send(answer);
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{package, python};

    /// A scratch folder with the package written into it.
    pub(crate) fn scratch(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("tailcam-addon-{tag}-{:x}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// How to start a service on this machine, or `None` on a machine with
    /// no Python at all, where there is nothing to test.
    pub(crate) fn launch(dir: &std::path::Path) -> Option<Launch> {
        let python = python::find(dir, true).ok()?;
        let package = package::ensure(&dir.join("addon")).unwrap();
        Some(Launch { python: python.path, package, env: Vec::new(), cwd: dir.join("work") })
    }

    fn service(dir: &std::path::Path) -> Option<Arc<Service>> {
        let launch = launch(dir)?;
        Some(Service::new("plugins", Arc::new(move || Ok(launch.clone())), Arc::new(|_, _| {})))
    }

    const WAIT: Duration = Duration::from_secs(30);

    #[test]
    fn a_service_starts_on_first_use_answers_and_stops() {
        let dir = scratch("service");
        let Some(service) = service(&dir) else { return };
        assert!(!service.running());
        let pong = service.call("ping", json!({}), WAIT).unwrap();
        assert_eq!(pong["service"], "plugins");
        assert_eq!(pong["protocol"], 1);
        assert!(service.running());
        assert_eq!(service.start().unwrap(), 1, "the same child keeps answering");

        // An unknown method is an answer, not a failure of the service.
        let refused = service.call("no.such.method", json!({}), WAIT).unwrap_err();
        assert_eq!(
            refused,
            AddonError::Refused { code: -32601, message: "unknown method: no.such.method".into() }
        );
        assert!(service.running());

        service.stop();
        assert!(!service.running());
        // The next call starts a new child.
        service.call("ping", json!({}), WAIT).unwrap();
        assert_eq!(service.start().unwrap(), 2);
        drop(service);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn many_threads_can_ask_at_once() {
        let dir = scratch("threads");
        let Some(service) = service(&dir) else { return };
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let service = service.clone();
                std::thread::spawn(move || {
                    (0..10).all(|_| service.call("ping", json!({}), WAIT).is_ok())
                })
            })
            .collect();
        assert!(threads.into_iter().all(|thread| thread.join().unwrap()));
        assert_eq!(service.start().unwrap(), 1);
        drop(service);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_child_that_dies_is_started_again() {
        let dir = scratch("restart");
        let Some(service) = service(&dir) else { return };
        let pid = service.call("ping", json!({}), WAIT).unwrap()["pid"].as_u64().unwrap();
        // End the child behind the service's back.
        let running = service.state.lock().running.clone().unwrap();
        running.child.lock().kill().unwrap();
        let deadline = Instant::now() + WAIT;
        while service.running() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!service.running());
        let again = service.call("ping", json!({}), WAIT).unwrap();
        assert_ne!(again["pid"].as_u64().unwrap(), pid);
        assert_eq!(service.start().unwrap(), 2);
        drop(service);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_resting_service_stops_when_idle_and_comes_back_when_asked() {
        let dir = scratch("resting");
        let Some(launch) = launch(&dir) else { return };
        let service = Service::resting(
            "plugins",
            Arc::new(move || Ok(launch.clone())),
            Arc::new(|_, _| {}),
            Duration::from_millis(300),
        );
        service.call("ping", json!({}), WAIT).unwrap();
        assert!(service.running());
        let deadline = Instant::now() + WAIT;
        while service.running() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!service.running(), "an idle service is put to rest");
        // Resting is not failing: the next call starts it at once, and it
        // is the second start, with no pause before it.
        service.call("ping", json!({}), WAIT).unwrap();
        assert_eq!(service.start().unwrap(), 2);
        drop(service);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_service_that_cannot_start_says_why_and_backs_off() {
        let service = Service::new(
            "plugins",
            Arc::new(|| Err("The Python add-on is not installed.".to_string())),
            Arc::new(|_, _| {}),
        );
        let first = service.call("ping", json!({}), WAIT).unwrap_err();
        assert_eq!(first, AddonError::Unavailable("The Python add-on is not installed.".into()));
        // The first failure is retried at once, the second is not.
        assert!(matches!(service.call("ping", json!({}), WAIT), Err(AddonError::Unavailable(_))));
        let third = service.call("ping", json!({}), WAIT).unwrap_err();
        assert!(third.to_string().contains("trying again in"), "{third}");
        assert_eq!(pause(1), Duration::ZERO);
        assert_eq!(pause(2), Duration::from_secs(1));
        assert_eq!(pause(5), Duration::from_secs(8));
        assert_eq!(pause(40), Duration::from_secs(60));
    }
}
