//! Composition-paced redraws for Windows.
//!
//! A `WM_TIMER` redraw source is limited by the system timer granularity of about 15.6 ms,
//! which caps rendering well below the refresh rate of high-refresh displays.
//! The frame pacer instead waits on a worker thread for each desktop composition with `DwmFlush`
//! and only invalidates the window, like the macOS display link only triggers a frame.
//! All rendering still happens in the window's own `WM_PAINT` handler on its UI thread,
//! so the worker never touches window or handler state.
//! Windows does not deliver `WM_PAINT` to hidden or minimized windows, so they stay idle.

use crate::wrappers::win32::window::{HWnd, SyncHwnd};
use crate::wrappers::win32::{wait_for_composition, CompositionWait};
use std::cell::{Cell, RefCell};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// A composition wait shorter than this did not wait for a display refresh.
const MINIMUM_COMPOSITION_WAIT: Duration = Duration::from_millis(1);

/// Consecutive short waits before composition counts as unavailable.
/// A single short wait happens when a request arrives just before a composition.
const SHORT_WAITS_BEFORE_FALLBACK: u32 = 3;

/// Paces redraws when composition is unavailable, such as on a locked or sleeping display.
/// This matches the interval of the previous `WM_TIMER` redraw source.
const FALLBACK_INTERVAL: Duration = Duration::from_millis(15);

/// Bounds window destruction if composition stalls.
/// A worker that outlives the bound has already observed the stop and never touches the window.
const STOP_TIMEOUT: Duration = Duration::from_millis(250);

/// Requests one paint per desktop composition while running.
pub(crate) struct FramePacer {
    shared: Arc<Shared>,
    /// The UI thread's copy of the running flag, so unchanged requests skip the lock.
    running: Cell<bool>,
    /// Signals worker exit, so stopping can be bounded without a timed join.
    exited: Receiver<()>,
    /// Joined when the worker exits within the stop bound.
    worker: RefCell<Option<JoinHandle<()>>>,
}

/// State shared between the UI thread and the worker.
struct Shared {
    state: Mutex<PacerState>,
    wake: Condvar,
}

#[derive(Default)]
struct PacerState {
    running: bool,
    stopped: bool,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, PacerState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl FramePacer {
    /// Starts an idle worker for the window.
    ///
    /// The window must stay alive until [`stop`](Self::stop) returns.
    pub fn start(hwnd: HWnd) -> std::io::Result<Self> {
        let hwnd = SyncHwnd::from(hwnd);
        Self::start_with(wait_for_composition_or_fallback(), move || hwnd.invalidate_window())
    }

    /// Starts a worker with explicit wait and invalidation steps.
    fn start_with(
        mut wait: impl FnMut() + Send + 'static, invalidate: impl Fn() + Send + 'static,
    ) -> std::io::Result<Self> {
        let shared = Arc::new(Shared { state: Mutex::default(), wake: Condvar::new() });
        let (exit_sender, exited) = mpsc::sync_channel(1);
        let worker_shared = Arc::clone(&shared);
        let worker =
            std::thread::Builder::new().name("baseview frame pacer".into()).spawn(move || {
                pace(&worker_shared, &mut wait, &invalidate);
                let _ = exit_sender.send(());
            })?;

        Ok(Self { shared, running: Cell::new(false), exited, worker: RefCell::new(Some(worker)) })
    }

    /// Starts or pauses the per-composition invalidation.
    pub fn set_running(&self, running: bool) {
        if self.running.replace(running) == running {
            return;
        }

        self.shared.lock().running = running;
        if running {
            self.shared.wake.notify_one();
        }
    }

    /// Stops the worker before the window is destroyed.
    ///
    /// Once this returns, the worker never invalidates the window again.
    /// It joins the worker, or leaves it to exit on its own after a bounded wait if composition stalls.
    pub fn stop(&self) {
        self.running.set(false);
        {
            let mut state = self.shared.lock();
            state.running = false;
            state.stopped = true;
        }
        self.shared.wake.notify_one();

        let Some(worker) = self.worker.borrow_mut().take() else { return };
        if self.exited.recv_timeout(STOP_TIMEOUT).is_ok() {
            let _ = worker.join();
        }
    }
}

impl Drop for FramePacer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Invalidates once per composition while running, and sleeps on the condition variable while paused.
fn pace(shared: &Shared, wait: &mut dyn FnMut(), invalidate: &dyn Fn()) {
    loop {
        {
            let mut state = shared.lock();
            while !state.running && !state.stopped {
                state = shared.wake.wait(state).unwrap_or_else(PoisonError::into_inner);
            }
            if state.stopped {
                return;
            }
        }

        wait();

        // Invalidating under the lock means `stop` cannot return while an invalidation is in flight.
        // `InvalidateRect` only marks the update region and does not wait for the window's thread.
        let state = shared.lock();
        if state.stopped {
            return;
        }
        if state.running {
            invalidate();
        }
    }
}

/// Waits for the next composition, sleeping instead once composition is unavailable.
fn wait_for_composition_or_fallback() -> impl FnMut() + Send {
    let mut short_waits: u32 = 0;
    move || {
        let started = Instant::now();
        let composed = matches!(wait_for_composition(), CompositionWait::Composed);
        let waited = started.elapsed();

        if composed && waited >= MINIMUM_COMPOSITION_WAIT {
            short_waits = 0;
            return;
        }

        short_waits = short_waits.saturating_add(1);
        if !composed || short_waits >= SHORT_WAITS_BEFORE_FALLBACK {
            std::thread::sleep(FALLBACK_INTERVAL.saturating_sub(waited));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Generous bound for the worker to observe a change on a loaded test machine.
    const SETTLE: Duration = Duration::from_millis(100);

    #[expect(clippy::expect_used, reason = "a test cannot continue without its worker")]
    fn counting_pacer(wait: Duration) -> (FramePacer, Arc<AtomicUsize>) {
        let count = Arc::new(AtomicUsize::new(0));
        let worker_count = Arc::clone(&count);
        let pacer = FramePacer::start_with(
            move || std::thread::sleep(wait),
            move || {
                worker_count.fetch_add(1, Ordering::SeqCst);
            },
        )
        .expect("start frame pacer");
        (pacer, count)
    }

    #[test]
    fn an_idle_pacer_never_invalidates() {
        let (pacer, count) = counting_pacer(Duration::from_millis(1));
        std::thread::sleep(SETTLE);
        assert_eq!(count.load(Ordering::SeqCst), 0);
        pacer.stop();
        assert_eq!(count.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_running_pacer_invalidates_until_paused() {
        let (pacer, count) = counting_pacer(Duration::from_millis(1));
        pacer.set_running(true);
        assert!(pacer.running.get());
        std::thread::sleep(SETTLE);
        assert!(count.load(Ordering::SeqCst) >= 2);

        pacer.set_running(false);
        assert!(!pacer.running.get());
        // A wait in progress may still complete one invalidation after the pause is observed.
        std::thread::sleep(SETTLE);
        let paused = count.load(Ordering::SeqCst);
        std::thread::sleep(SETTLE);
        assert_eq!(count.load(Ordering::SeqCst), paused);

        pacer.set_running(true);
        std::thread::sleep(SETTLE);
        assert!(count.load(Ordering::SeqCst) > paused);
    }

    #[test]
    fn nothing_is_invalidated_after_stop_returns() {
        let (pacer, count) = counting_pacer(Duration::from_millis(1));
        pacer.set_running(true);
        std::thread::sleep(SETTLE);
        pacer.stop();
        let stopped = count.load(Ordering::SeqCst);
        std::thread::sleep(SETTLE);
        assert_eq!(count.load(Ordering::SeqCst), stopped);
        assert!(!pacer.running.get());
    }

    #[test]
    fn stopping_a_paused_pacer_joins_promptly() {
        let (pacer, _count) = counting_pacer(Duration::from_millis(1));
        let started = Instant::now();
        pacer.stop();
        assert!(started.elapsed() < STOP_TIMEOUT);
        assert!(pacer.worker.borrow().is_none());
    }

    #[test]
    fn a_stalled_wait_bounds_stop_and_never_invalidates_afterwards() {
        let (pacer, count) = counting_pacer(Duration::from_millis(600));
        pacer.set_running(true);
        std::thread::sleep(SETTLE);
        let started = Instant::now();
        pacer.stop();
        assert!(started.elapsed() < STOP_TIMEOUT + SETTLE);
        std::thread::sleep(Duration::from_millis(700));
        assert_eq!(count.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn stop_is_idempotent() {
        let (pacer, _count) = counting_pacer(Duration::from_millis(1));
        pacer.stop();
        pacer.stop();
        drop(pacer);
    }
}
