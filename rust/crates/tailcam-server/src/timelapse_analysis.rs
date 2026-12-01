//! The queue between timelapse capture and the model that watches a print.
//!
//! Ported from `TimelapseAnalysisQueue` in `src/tailcam/timelapse/analyzer.py`.
//! One worker thread keeps the model's latency out of the capture threads.
//! Only the newest waiting frame of each timelapse is kept, so a slow model
//! catches up to what the print looks like now instead of working through a
//! backlog of stale frames.

use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::{Condvar, Mutex};
use tailcam_ai::printer::{PrinterAnalysis, PrinterAnalyzer};
use tailcam_store::{Store, TimelapseAnalysisEvent};

/// What is recorded when the model gave no usable answer for a frame.
const UNAVAILABLE: &str = "Local printer analysis unavailable for this frame";
/// How long shutdown waits for the frame being analyzed.
const SHUTDOWN_WAIT: Duration = Duration::from_secs(2);

/// Looks at one frame. The model in production; a stand-in in tests.
pub trait FrameAnalyzer: Send + Sync + 'static {
    fn analyze_path(&self, path: &std::path::Path) -> Option<PrinterAnalysis>;
}

impl FrameAnalyzer for PrinterAnalyzer {
    fn analyze_path(&self, path: &std::path::Path) -> Option<PrinterAnalysis> {
        PrinterAnalyzer::analyze_path(self, path)
    }
}

#[derive(Default)]
struct State {
    /// `(timelapse, frame number, picture)`, oldest submission first, at
    /// most one per timelapse.
    pending: Vec<(i64, i64, PathBuf)>,
    closed: bool,
    /// Signalled when the worker thread has ended.
    done: Option<Receiver<()>>,
}

struct Inner {
    store: Arc<Store>,
    analyzer: Box<dyn FrameAnalyzer>,
    state: Mutex<State>,
    wake: Condvar,
}

#[derive(Clone)]
pub struct AnalysisQueue {
    inner: Arc<Inner>,
}

impl AnalysisQueue {
    pub fn new(store: Arc<Store>, analyzer: impl FrameAnalyzer) -> Self {
        Self {
            inner: Arc::new(Inner {
                store,
                analyzer: Box::new(analyzer),
                state: Mutex::new(State::default()),
                wake: Condvar::new(),
            }),
        }
    }

    /// Hand over a frame. Returns at once; a frame of the same timelapse
    /// that is still waiting is replaced.
    pub fn submit(&self, timelapse_id: i64, frame_number: i64, picture: PathBuf) {
        let mut state = self.inner.state.lock();
        if state.closed {
            return;
        }
        if state.done.is_none() {
            // Started with the first frame: most nodes never watch a print.
            let (finished, done) = channel();
            let inner = self.inner.clone();
            let started = std::thread::Builder::new()
                .name("timelapse-printer-analysis".into())
                .spawn(move || {
                    inner.run();
                    let _ = finished.send(());
                });
            match started {
                Ok(_) => state.done = Some(done),
                Err(error) => {
                    tracing::error!("could not start the printer analysis thread: {error}");
                    return;
                }
            }
        }
        state.pending.retain(|(id, _, _)| *id != timelapse_id);
        state.pending.push((timelapse_id, frame_number, picture));
        self.inner.wake.notify_one();
    }

    /// Take no more frames, and give the one being analyzed a moment.
    pub fn shutdown(&self) {
        let done = {
            let mut state = self.inner.state.lock();
            state.closed = true;
            self.inner.wake.notify_one();
            state.done.take()
        };
        if let Some(done) = done {
            let _ = done.recv_timeout(SHUTDOWN_WAIT);
        }
    }
}

impl Inner {
    fn run(&self) {
        loop {
            let (timelapse_id, frame_number, picture) = {
                let mut state = self.state.lock();
                while state.pending.is_empty() && !state.closed {
                    self.wake.wait(&mut state);
                }
                if state.pending.is_empty() {
                    return;
                }
                state.pending.remove(0)
            };
            let result = self.analyzer.analyze_path(&picture).unwrap_or_else(|| PrinterAnalysis {
                state: "uncertain".to_string(),
                confidence: 0.0,
                description: UNAVAILABLE.to_string(),
            });
            let event = TimelapseAnalysisEvent {
                id: 0,
                timelapse_id,
                frame_number,
                state: result.state,
                confidence: result.confidence,
                description: result.description,
                evidence_path: picture.display().to_string(),
                created_ts: tailcam_store::now(),
            };
            // The timelapse may have been deleted while the model was
            // thinking. The worker stays for the next print.
            if let Err(error) = self.store.add_timelapse_analysis_event(&event) {
                tracing::warn!("Could not persist timelapse analysis event: {error}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
    use std::time::Instant;

    use tailcam_store::TimelapseRecord;

    use super::*;

    fn open_store() -> Arc<Store> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let folder = std::env::temp_dir().join(format!(
            "tailcam-print-watch-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&folder).unwrap();
        Arc::new(Store::open(folder.join("tailcam.db")).unwrap())
    }

    /// Answers by file name, and can be held on its first frame.
    struct Scripted {
        gate: Mutex<Option<Receiver<()>>>,
        entered: SyncSender<()>,
        seen: Arc<AtomicUsize>,
    }

    impl FrameAnalyzer for Scripted {
        fn analyze_path(&self, path: &std::path::Path) -> Option<PrinterAnalysis> {
            self.seen.fetch_add(1, Ordering::SeqCst);
            let _ = self.entered.try_send(());
            if let Some(gate) = self.gate.lock().take() {
                let _ = gate.recv_timeout(Duration::from_secs(10));
            }
            let name = path.file_name()?.to_string_lossy().into_owned();
            name.starts_with("bad").then(|| PrinterAnalysis {
                state: "failure".to_string(),
                confidence: 0.9,
                description: name,
            })
        }
    }

    fn timelapse(store: &Store) -> i64 {
        let record = TimelapseRecord { camera_id: "cam".to_string(), ..TimelapseRecord::default() };
        store.add_timelapse(&record).unwrap()
    }

    fn wait_for(what: &str, ready: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !ready() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn only_the_newest_waiting_frame_of_a_timelapse_is_analyzed() {
        let store = open_store();
        let (first, second) = (timelapse(&store), timelapse(&store));
        let (release, gate) = sync_channel(1);
        let (entered, was_entered) = sync_channel(1);
        let seen = Arc::new(AtomicUsize::new(0));
        let queue = AnalysisQueue::new(
            store.clone(),
            Scripted { gate: Mutex::new(Some(gate)), entered, seen: seen.clone() },
        );

        // The worker is held inside the first frame while more arrive.
        queue.submit(first, 0, PathBuf::from("ok-0.jpg"));
        was_entered.recv_timeout(Duration::from_secs(10)).unwrap();
        queue.submit(first, 5, PathBuf::from("ok-5.jpg"));
        queue.submit(second, 0, PathBuf::from("bad-0.jpg"));
        queue.submit(first, 10, PathBuf::from("bad-10.jpg"));
        release.send(()).unwrap();

        wait_for("three events", || {
            store.list_timelapse_analysis_events(first).unwrap().len()
                + store.list_timelapse_analysis_events(second).unwrap().len()
                == 3
        });
        queue.shutdown();
        // Frame 5 was replaced by frame 10 before the model was free.
        assert_eq!(seen.load(Ordering::SeqCst), 3);
        let events = store.list_timelapse_analysis_events(first).unwrap();
        let summary: Vec<_> =
            events.iter().map(|event| (event.frame_number, event.state.as_str())).collect();
        assert_eq!(summary, [(0, "uncertain"), (10, "failure")]);
        // No answer is recorded as uncertain, in 1.x's words.
        assert_eq!(events[0].confidence, 0.0);
        assert_eq!(events[0].description, UNAVAILABLE);
        assert_eq!(events[0].evidence_path, "ok-0.jpg");
        assert_eq!(events[1].confidence, 0.9);
        let other = store.list_timelapse_analysis_events(second).unwrap();
        assert_eq!((other[0].frame_number, other[0].state.as_str()), (0, "failure"));
    }

    #[test]
    fn nothing_is_taken_after_shutdown_and_a_deleted_timelapse_does_not_stop_the_worker() {
        let store = open_store();
        let kept = timelapse(&store);
        let (entered, _was_entered) = sync_channel(1);
        let seen = Arc::new(AtomicUsize::new(0));
        let queue = AnalysisQueue::new(
            store.clone(),
            Scripted { gate: Mutex::new(None), entered, seen: seen.clone() },
        );
        // A timelapse that is not there: its event cannot be stored.
        queue.submit(kept + 100, 0, PathBuf::from("bad-gone.jpg"));
        queue.submit(kept, 3, PathBuf::from("bad-3.jpg"));
        wait_for("the event after the failed one", || {
            store.list_timelapse_analysis_events(kept).unwrap().len() == 1
        });
        queue.shutdown();
        queue.submit(kept, 4, PathBuf::from("bad-4.jpg"));
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(seen.load(Ordering::SeqCst), 2);
        assert_eq!(store.list_timelapse_analysis_events(kept).unwrap().len(), 1);
    }
}
