//! Long jobs in the add-on: passing their progress on, and stopping them.
//!
//! Training a model takes minutes to hours. The service reports each
//! finished epoch as a notification carrying the job's number; the thread
//! that started the job wants to hear of it (to update the run record), and
//! must be able to ask the job to stop. Both the training engine and the
//! vision-model fine-tuner work this way, so the machinery is here once.

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use serde_json::{json, Value};
use tailcam_ai::addon::{OnEpoch, ShouldStop};

use crate::service::{AddonError, Notified, Service};

/// How often a running job is asked whether it should stop.
const STOP_POLL: Duration = Duration::from_millis(500);
/// A stop request is a short message; this only bounds a hang.
const STOP_TIMEOUT: Duration = Duration::from_secs(120);

/// A long job: the method that runs it, the one that asks it to stop, and
/// how long it may take before it is given up on.
pub(crate) struct Job<'a> {
    pub method: &'a str,
    pub stop: &'a str,
    pub timeout: Duration,
}

#[derive(Default)]
pub(crate) struct Progress {
    /// Where each job's finished epochs are sent, by job number.
    listeners: Arc<Mutex<HashMap<i64, mpsc::Sender<i64>>>>,
    /// Numbers the jobs of this process, to tell their progress apart.
    jobs: AtomicI64,
}

impl Progress {
    /// The handler for a service's notifications: `event` carries `run` and
    /// `epoch`, and goes to whoever started that job.
    pub(crate) fn notified(&self, event: &'static str) -> Notified {
        let listeners = self.listeners.clone();
        Arc::new(move |method, params| {
            if method != event {
                return;
            }
            let job = params.get("run").and_then(Value::as_i64);
            let epoch = params.get("epoch").and_then(Value::as_i64);
            if let (Some(job), Some(epoch)) = (job, epoch) {
                if let Some(listener) = listeners.lock().get(&job) {
                    let _ = listener.send(epoch);
                }
            }
        })
    }

    /// Run a job to its end. `on_epoch` hears each finished epoch on this
    /// thread; if it objects, or `should_stop` (asked twice a second) turns
    /// true, the job is asked to stop and ends after the epoch it is on. An
    /// objection becomes the error.
    pub(crate) fn run(
        &self,
        service: &Service,
        what: Job<'_>,
        mut params: Value,
        on_epoch: OnEpoch<'_>,
        should_stop: ShouldStop<'_>,
    ) -> Result<Value, String> {
        let job = self.jobs.fetch_add(1, Ordering::SeqCst) + 1;
        params["run"] = json!(job);
        let (epochs, finished) = mpsc::channel();
        self.listeners.lock().insert(job, epochs);
        let (reply, objection) = std::thread::scope(|scope| {
            // The job works on its own thread; this one stays free to pass
            // progress on and to notice a stop request.
            let call = scope.spawn(|| service.call(what.method, params, what.timeout));
            let mut asked = false;
            let mut objection: Option<String> = None;
            let stop = |asked: &mut bool| {
                if !std::mem::replace(asked, true) {
                    let asking = service.call(what.stop, json!({"run": job}), STOP_TIMEOUT);
                    if let Err(error) = asking {
                        tracing::warn!("could not ask the job to stop: {error}");
                    }
                }
            };
            while !call.is_finished() {
                match finished.recv_timeout(STOP_POLL) {
                    Ok(epoch) => {
                        if let Err(reason) = on_epoch(epoch) {
                            objection.get_or_insert(reason);
                            stop(&mut asked);
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
                if should_stop() {
                    stop(&mut asked);
                }
            }
            // Epochs that were reported as the job ended.
            while let Ok(epoch) = finished.try_recv() {
                if objection.is_none() {
                    if let Err(reason) = on_epoch(epoch) {
                        objection = Some(reason);
                    }
                }
            }
            let reply = call.join().unwrap_or_else(|_| {
                Err(AddonError::Lost("the job's call ended unexpectedly".to_string()))
            });
            (reply, objection)
        });
        self.listeners.lock().remove(&job);
        if let Some(reason) = objection {
            return Err(reason);
        }
        reply.map_err(|error| error.to_string())
    }
}
