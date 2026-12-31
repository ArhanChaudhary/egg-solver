//! What a long step is doing, on the live lines of the terminal
//! (`cli::screen`).

use super::screen::{self, bar, paint, rough_time, time, Look};
use crate::gen::progress;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// When the live lines are drawn first (what takes less is not shown), and how
/// often after that.
const SOON: Duration = Duration::from_millis(100);
const TICK: Duration = Duration::from_millis(200);

/// Live lines that a thread of their own keeps up to date until they are
/// dropped.
#[derive(Debug)]
pub struct Live {
    ended: Arc<(Mutex<bool>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}

impl Live {
    /// Show what `lines` returns, asked again and again. (Off a terminal it is
    /// only asked if `always`.)
    pub fn start(always: bool, mut lines: impl FnMut() -> Vec<String> + Send + 'static) -> Live {
        let ended = Arc::new((Mutex::new(false), Condvar::new()));
        let until = Arc::clone(&ended);
        let draw = move || {
            let (ended, told) = &*until;
            let mut is_ended = ended.lock().unwrap_or_else(PoisonError::into_inner);
            for tick in std::iter::once(SOON).chain(std::iter::repeat(TICK)) {
                let waited = told.wait_timeout_while(is_ended, tick, |ended| !*ended);
                is_ended = waited.unwrap_or_else(PoisonError::into_inner).0;
                if *is_ended {
                    return;
                }
                // (With the lines that `lines` prints.)
                let _held = screen::hold();
                screen::set_live(lines());
            }
        };
        // (Without a thread there are just no live lines.)
        let thread = (always || screen::is_live())
            .then(|| std::thread::Builder::new().spawn(draw).ok())
            .flatten();
        Live { ended, thread }
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        let Some(thread) = self.thread.take() else {
            return;
        };
        let (ended, told) = &*self.ended;
        *ended.lock().unwrap_or_else(PoisonError::into_inner) = true;
        told.notify_all();
        let _ = thread.join();
        screen::set_live(Vec::new());
    }
}

/// A long step, of `total` units if that is known.
struct Step {
    /// Its part that is under way, and since when.
    part: Mutex<(String, Instant)>,
    began: Instant,
    total: AtomicU64,
    done: AtomicU64,
}

impl Step {
    fn new(name: String) -> Arc<Step> {
        let now = Instant::now();
        Arc::new(Step {
            part: Mutex::new((name, now)),
            began: now,
            total: AtomicU64::new(0),
            done: AtomicU64::new(0),
        })
    }

    #[expect(clippy::cast_precision_loss, reason = "a share")]
    fn line(&self) -> String {
        let (name, since) = self
            .part
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let elapsed = paint(Look::Faint, &time(self.began.elapsed()));
        let (total, done) = (self.total.load(Relaxed), self.done.load(Relaxed));
        if total == 0 || done == 0 {
            return format!("  {name}  {elapsed}");
        }
        let share = (done as f64 / total as f64).min(1.0);
        let left = since.elapsed().mul_f64((1.0 - share) / share);
        format!(
            "  {name}  {} {:3.0}%  {elapsed}{}",
            bar(share, 24),
            100.0 * share,
            paint(Look::Faint, &format!(", {} left", rough_time(left)))
        )
    }
}

/// Show that the step `name` is under way, until what this returns is dropped.
#[must_use]
pub fn step(name: String) -> Live {
    let step = Step::new(name);
    Live::start(false, move || vec![step.line()])
}

/// Shows what the table generators do (`gen::progress`).
struct Shown {
    lines: Lines,
}

/// The table that is being made.
static MAKING: Mutex<Option<Arc<Step>>> = Mutex::new(None);

fn making() -> Option<Arc<Step>> {
    let step = MAKING.lock().unwrap_or_else(PoisonError::into_inner);
    step.clone()
}

/// Where the lines of the table generators go.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lines {
    /// To stderr.
    Shown,
    /// To the log.
    Logged,
}

impl progress::Reporter for Shown {
    fn line(&self, line: &str) {
        match self.lines {
            Lines::Shown => screen::note(line),
            Lines::Logged => log::info!("{line}"),
        }
    }

    fn start(&self, name: &str, total: u64) {
        if let Some(step) = making() {
            let mut part = step.part.lock().unwrap_or_else(PoisonError::into_inner);
            *part = (name.to_string(), Instant::now());
            step.done.store(0, Relaxed);
            step.total.store(total, Relaxed);
        }
    }

    fn advance(&self, units: u64) {
        if let Some(step) = making() {
            step.done.fetch_add(units, Relaxed);
        }
    }
}

/// `step` for the making of a table, whose parts the generators tell. `lines`
/// is the same in every call.
#[must_use]
pub fn generation(name: String, lines: Lines) -> Live {
    let step = Step::new(name);
    *MAKING.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::clone(&step));
    progress::install(Box::new(Shown { lines }));
    Live::start(false, move || vec![step.line()])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_step_is_a_line() {
        let step = Step::new("making it".to_string());
        assert!(step.line().starts_with("  making it  "), "{}", step.line());
        step.total.store(8, Relaxed);
        step.done.store(4, Relaxed);
        assert!(step.line().contains(" 50%  "), "{}", step.line());
    }
}
