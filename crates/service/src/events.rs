//! Events sent to the UI, and the single emitter thread that orders,
//! throttles and coalesces them.
//!
//! Every event goes through one channel to one thread, so the order the
//! service decides on (under its state lock) is the order the UI sees.
//!
//! * `progress`, `backup_progress`, `estimate_progress` and
//!   `undo_progress` are coalesced: at most one of each per interval
//!   (default 100 ms, i.e. ≤ 10/s), always the maximum seen so far, so
//!   `done` never decreases even though worker threads report out of order.
//!   The latest value is flushed before any "boundary" event (stage or phase
//!   change, `run_finished`).
//! * Job events can be held back (while the service emits "backup verified"
//!   and "running") and are released afterwards, so the UI always sees
//!   `backup_progress{verified}` before the first `file_done`.
//! * `run_finished` is the last event of a run: the scheduler's own
//!   `Finished`, `Paused` and `Resumed` events are not forwarded (the service
//!   sends `run_state` itself, under its lock).

use crate::dto::{BackupProgress, BackupStage, Count, FileResult, Progress, RunState, RunSummary};
use serde::Serialize;
use squeeze_core::scheduler::Event;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const EV_ESTIMATE_PROGRESS: &str = "estimate_progress";
pub const EV_BACKUP_PROGRESS: &str = "backup_progress";
pub const EV_PROGRESS: &str = "progress";
pub const EV_FILE_DONE: &str = "file_done";
pub const EV_RUN_STATE: &str = "run_state";
pub const EV_RUN_FINISHED: &str = "run_finished";
pub const EV_UNDO_PROGRESS: &str = "undo_progress";

/// Every event name the UI can listen to.
pub const EVENT_NAMES: &[&str] = &[
    EV_ESTIMATE_PROGRESS,
    EV_BACKUP_PROGRESS,
    EV_PROGRESS,
    EV_FILE_DONE,
    EV_RUN_STATE,
    EV_RUN_FINISHED,
    EV_UNDO_PROGRESS,
];

/// An event for the UI. Serialises as its payload only (`untagged`); the
/// name travels separately ([`ServiceEvent::name`]).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum ServiceEvent {
    EstimateProgress(Count),
    BackupProgress(BackupProgress),
    Progress(Progress),
    FileDone(FileResult),
    RunState(RunState),
    RunFinished(RunSummary),
    UndoProgress(Count),
}

impl ServiceEvent {
    pub fn name(&self) -> &'static str {
        match self {
            ServiceEvent::EstimateProgress(_) => EV_ESTIMATE_PROGRESS,
            ServiceEvent::BackupProgress(_) => EV_BACKUP_PROGRESS,
            ServiceEvent::Progress(_) => EV_PROGRESS,
            ServiceEvent::FileDone(_) => EV_FILE_DONE,
            ServiceEvent::RunState(_) => EV_RUN_STATE,
            ServiceEvent::RunFinished(_) => EV_RUN_FINISHED,
            ServiceEvent::UndoProgress(_) => EV_UNDO_PROGRESS,
        }
    }
}

/// Where events go (the Tauri wrapper forwards them with `app.emit`).
pub type Sink = Arc<dyn Fn(ServiceEvent) + Send + Sync>;

pub(crate) enum Msg {
    /// Sent now, after flushing coalesced progress when `flush`.
    Emit(Box<ServiceEvent>, bool),
    /// Coalesced kinds (job progress arrives as `Job(Event::Progress)`).
    Backup(BackupProgress),
    Estimate(Count),
    Undo(Count),
    /// An event from the scheduler.
    Job(Event),
    /// Start holding job events back.
    HoldJob,
    /// Stop holding; send the held events.
    ReleaseJob,
    /// A new operation starts: forget the maxima of the previous one.
    /// `base` is added to the job's progress (files done before a resume).
    Reset { base: Progress },
    /// Flush everything, then acknowledge.
    Sync(Sender<()>),
}

/// One coalesced slot.
struct Slot<T> {
    pending: Option<T>,
    last: Option<Instant>,
}

impl<T> Default for Slot<T> {
    fn default() -> Self {
        Slot { pending: None, last: None }
    }
}

impl<T> Slot<T> {
    fn due(&self, interval: Duration, now: Instant) -> bool {
        self.last.is_none_or(|l| now.duration_since(l) >= interval)
    }
    fn deadline(&self, interval: Duration) -> Option<Instant> {
        self.pending.as_ref().map(|_| self.last.map_or_else(Instant::now, |l| l + interval))
    }
}

struct Pump {
    sink: Sink,
    interval: Duration,
    base: Progress,
    /// Maximum seen this operation (job-relative for progress).
    max_progress: Option<Progress>,
    max_backup: Option<BackupProgress>,
    max_estimate: Option<Count>,
    max_undo: Option<Count>,
    progress: Slot<Progress>,
    backup: Slot<BackupProgress>,
    estimate: Slot<Count>,
    undo: Slot<Count>,
    hold: bool,
    held: Vec<Event>,
}

fn max_count(a: Option<Count>, b: Count) -> Count {
    match a {
        Some(a) => Count { done: a.done.max(b.done), total: a.total.max(b.total) },
        None => b,
    }
}

fn stage_rank(s: BackupStage) -> u8 {
    match s {
        BackupStage::Writing => 0,
        BackupStage::Verifying => 1,
        BackupStage::Verified => 2,
    }
}

impl Pump {
    fn send(&self, e: ServiceEvent) {
        let sink = self.sink.clone();
        // A panicking sink must not take the emitter down.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| sink(e)));
    }

    fn offer<T: Copy>(
        sink: &Pump,
        slot: &mut Slot<T>,
        v: T,
        interval: Duration,
        wrap: fn(T) -> ServiceEvent,
    ) {
        let now = Instant::now();
        if slot.due(interval, now) {
            slot.pending = None;
            slot.last = Some(now);
            sink.send(wrap(v));
        } else {
            slot.pending = Some(v);
        }
    }

    fn fire_due(&mut self, force: bool) {
        let now = Instant::now();
        let iv = self.interval;
        macro_rules! fire {
            ($slot:ident, $wrap:expr) => {
                if self.$slot.pending.is_some() && (force || self.$slot.due(iv, now)) {
                    let v = self.$slot.pending.take().unwrap();
                    self.$slot.last = Some(now);
                    self.send($wrap(v));
                }
            };
        }
        fire!(backup, ServiceEvent::BackupProgress);
        fire!(estimate, ServiceEvent::EstimateProgress);
        fire!(progress, ServiceEvent::Progress);
        fire!(undo, ServiceEvent::UndoProgress);
    }

    fn next_deadline(&self) -> Option<Instant> {
        let iv = self.interval;
        [self.progress.deadline(iv), self.backup.deadline(iv), self.estimate.deadline(iv), self.undo.deadline(iv)]
            .into_iter()
            .flatten()
            .min()
    }

    fn on_progress(&mut self, p: Progress) {
        let m = match self.max_progress {
            Some(m) => Progress { done: m.done.max(p.done), total: m.total.max(p.total), saved_bytes: m.saved_bytes.max(p.saved_bytes) },
            None => p,
        };
        if self.max_progress == Some(m) {
            return;
        }
        self.max_progress = Some(m);
        let shown = Progress {
            done: self.base.done + m.done,
            total: self.base.total + m.total,
            saved_bytes: self.base.saved_bytes + m.saved_bytes,
        };
        let iv = self.interval;
        let mut slot = std::mem::take(&mut self.progress);
        Pump::offer(self, &mut slot, shown, iv, ServiceEvent::Progress);
        self.progress = slot;
    }

    fn on_job(&mut self, e: Event) {
        match e {
            Event::FileDone { path, outcome } => self.send(ServiceEvent::FileDone(FileResult::new(&path, &outcome))),
            Event::Progress { done, total, saved } => self.on_progress(Progress { done, total, saved_bytes: saved }),
            // The service reports phases and the summary itself.
            Event::Finished => self.fire_due(true),
            Event::Paused | Event::Resumed => {}
        }
    }

    fn handle(&mut self, m: Msg) -> bool {
        let iv = self.interval;
        match m {
            Msg::Emit(e, flush) => {
                if flush {
                    self.fire_due(true);
                }
                self.send(*e);
            }
            Msg::Backup(b) => {
                let m = match self.max_backup {
                    Some(m) if stage_rank(m.stage) > stage_rank(b.stage) => m,
                    Some(m) if m.stage == b.stage => BackupProgress {
                        stage: b.stage,
                        done_bytes: m.done_bytes.max(b.done_bytes),
                        total_bytes: m.total_bytes.max(b.total_bytes),
                    },
                    _ => b,
                };
                if self.max_backup == Some(m) {
                    return true;
                }
                let stage_change = self.max_backup.is_some_and(|o| o.stage != m.stage);
                self.max_backup = Some(m);
                if stage_change {
                    // A new stage is a boundary: flush the old one, send now.
                    self.fire_due(true);
                    self.backup.last = Some(Instant::now());
                    self.send(ServiceEvent::BackupProgress(m));
                } else {
                    let mut slot = std::mem::take(&mut self.backup);
                    Pump::offer(self, &mut slot, m, iv, ServiceEvent::BackupProgress);
                    self.backup = slot;
                }
            }
            Msg::Estimate(c) => {
                let m = max_count(self.max_estimate, c);
                if self.max_estimate != Some(m) {
                    self.max_estimate = Some(m);
                    let mut slot = std::mem::take(&mut self.estimate);
                    Pump::offer(self, &mut slot, m, iv, ServiceEvent::EstimateProgress);
                    self.estimate = slot;
                }
            }
            Msg::Undo(c) => {
                let m = max_count(self.max_undo, c);
                if self.max_undo != Some(m) {
                    self.max_undo = Some(m);
                    let mut slot = std::mem::take(&mut self.undo);
                    Pump::offer(self, &mut slot, m, iv, ServiceEvent::UndoProgress);
                    self.undo = slot;
                }
            }
            Msg::Job(e) => {
                if self.hold {
                    self.held.push(e);
                } else {
                    self.on_job(e);
                }
            }
            Msg::HoldJob => self.hold = true,
            Msg::ReleaseJob => {
                self.hold = false;
                for e in std::mem::take(&mut self.held) {
                    self.on_job(e);
                }
            }
            Msg::Reset { base } => {
                self.fire_due(true);
                self.base = base;
                self.max_progress = None;
                self.max_backup = None;
                self.max_estimate = None;
                self.max_undo = None;
                self.progress = Slot::default();
                self.backup = Slot::default();
                self.estimate = Slot::default();
                self.undo = Slot::default();
                self.hold = false;
                self.held.clear();
            }
            Msg::Sync(ack) => {
                self.fire_due(true);
                let _ = ack.send(());
            }
        }
        true
    }

    fn run(mut self, rx: Receiver<Msg>) {
        loop {
            let msg = match self.next_deadline() {
                Some(d) => match rx.recv_timeout(d.saturating_duration_since(Instant::now())) {
                    Ok(m) => Some(m),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => break,
                },
                None => match rx.recv() {
                    Ok(m) => Some(m),
                    Err(_) => break,
                },
            };
            if let Some(m) = msg {
                self.handle(m);
            }
            self.fire_due(false);
        }
        self.fire_due(true);
    }
}

/// Handle to the emitter thread. Cheap to clone; the thread ends when the
/// last handle is dropped (after flushing).
#[derive(Clone)]
pub(crate) struct Emitter {
    tx: Sender<Msg>,
}

impl Emitter {
    pub(crate) fn spawn(sink: Sink, interval: Duration) -> Emitter {
        let (tx, rx) = mpsc::channel();
        let pump = Pump {
            sink,
            interval,
            base: Progress { done: 0, total: 0, saved_bytes: 0 },
            max_progress: None,
            max_backup: None,
            max_estimate: None,
            max_undo: None,
            progress: Slot::default(),
            backup: Slot::default(),
            estimate: Slot::default(),
            undo: Slot::default(),
            hold: false,
            held: Vec::new(),
        };
        std::thread::Builder::new()
            .name("squeeze-events".into())
            .spawn(move || pump.run(rx))
            .expect("could not start the event thread");
        Emitter { tx }
    }

    pub(crate) fn send(&self, m: Msg) {
        let _ = self.tx.send(m);
    }

    /// Sends `e` after flushing coalesced progress.
    pub(crate) fn boundary(&self, e: ServiceEvent) {
        self.send(Msg::Emit(Box::new(e), true))
    }

    /// Waits until everything sent so far was delivered to the sink.
    pub(crate) fn sync(&self) {
        let (tx, rx) = mpsc::channel();
        self.send(Msg::Sync(tx));
        let _ = rx.recv_timeout(Duration::from_secs(10));
    }

    pub(crate) fn sender(&self) -> Sender<Msg> {
        self.tx.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    type Rec = Arc<Mutex<Vec<(Instant, ServiceEvent)>>>;

    fn recorder() -> (Rec, Sink) {
        let v: Rec = Arc::default();
        let v2 = v.clone();
        (v, Arc::new(move |e| v2.lock().unwrap().push((Instant::now(), e))))
    }

    #[test]
    fn progress_is_throttled_coalesced_and_monotonic() {
        let (rec, sink) = recorder();
        let em = Emitter::spawn(sink, Duration::from_millis(100));
        em.send(Msg::Reset { base: Progress { done: 0, total: 0, saved_bytes: 0 } });
        let start = Instant::now();
        // 2000 updates over ~400 ms, out of order (pairs swapped).
        for i in 0..2000u64 {
            let d = if i % 2 == 0 { i + 1 } else { i - 1 };
            em.send(Msg::Job(Event::Progress { done: d, total: 2000, saved: d * 10 }));
            if i % 10 == 0 {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        em.send(Msg::Job(Event::Finished));
        em.sync();
        let elapsed = start.elapsed();
        let ev = rec.lock().unwrap();
        let progs: Vec<(Instant, Progress)> = ev
            .iter()
            .filter_map(|(t, e)| match e {
                ServiceEvent::Progress(p) => Some((*t, *p)),
                _ => None,
            })
            .collect();
        assert!(!progs.is_empty());
        // <= 10 per second (+1 for the first and +1 for the final flush).
        let allowed = (elapsed.as_secs_f64() * 10.0).ceil() as usize + 2;
        assert!(progs.len() <= allowed, "{} progress events in {:?}", progs.len(), elapsed);
        for w in progs.windows(2) {
            assert!(w[1].1.done >= w[0].1.done, "done went backwards: {:?}", w);
            assert!(w[1].1.saved_bytes >= w[0].1.saved_bytes);
            // Spacing between non-final events respects the interval (10 ms slack).
        }
        for w in progs[..progs.len() - 1].windows(2) {
            assert!(w[1].0.duration_since(w[0].0) >= Duration::from_millis(90), "too close: {:?}", w[1].0 - w[0].0);
        }
        assert_eq!(progs.last().unwrap().1.done, 1999, "final flush carries the maximum sent");
    }

    #[test]
    fn held_job_events_come_after_released_boundary() {
        let (rec, sink) = recorder();
        let em = Emitter::spawn(sink, Duration::from_millis(100));
        em.send(Msg::HoldJob);
        em.send(Msg::Job(Event::FileDone {
            path: "/x/a.jpg".into(),
            outcome: squeeze_core::Outcome::Skipped(squeeze_core::SkipReason::NotSmaller),
        }));
        em.boundary(ServiceEvent::BackupProgress(BackupProgress {
            stage: BackupStage::Verified,
            done_bytes: 1,
            total_bytes: 1,
        }));
        em.send(Msg::ReleaseJob);
        em.sync();
        let names: Vec<&str> = rec.lock().unwrap().iter().map(|(_, e)| e.name()).collect();
        assert_eq!(names, vec![EV_BACKUP_PROGRESS, EV_FILE_DONE]);
    }

    #[test]
    fn scheduler_finished_paused_resumed_are_not_forwarded() {
        let (rec, sink) = recorder();
        let em = Emitter::spawn(sink, Duration::from_millis(100));
        em.send(Msg::Job(Event::Paused));
        em.send(Msg::Job(Event::Resumed));
        em.send(Msg::Job(Event::Finished));
        em.sync();
        assert!(rec.lock().unwrap().is_empty());
    }

    #[test]
    fn resume_base_is_added_to_progress() {
        let (rec, sink) = recorder();
        let em = Emitter::spawn(sink, Duration::from_millis(100));
        em.send(Msg::Reset { base: Progress { done: 3, total: 3, saved_bytes: 100 } });
        em.send(Msg::Job(Event::Progress { done: 1, total: 2, saved: 5 }));
        em.sync();
        let ev = rec.lock().unwrap();
        assert_eq!(ev[0].1, ServiceEvent::Progress(Progress { done: 4, total: 5, saved_bytes: 105 }));
    }

    #[test]
    fn event_names_are_stable() {
        assert_eq!(
            EVENT_NAMES,
            &["estimate_progress", "backup_progress", "progress", "file_done", "run_state", "run_finished", "undo_progress"]
        );
    }
}
