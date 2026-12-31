//! Progress of long steps on stderr: a bar or a spinner on a terminal, nothing
//! in logs and pipes.

use crate::gen::progress;
use indicatif::{ProgressBar, ProgressStyle};
use std::io::IsTerminal as _;

/// Shows the generators' progress (`egg_solver::gen::progress`) on a progress
/// bar.
struct BarReporter {
    bar: ProgressBar,
    lines: Lines,
}

/// Where the lines of the table generators go.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lines {
    /// To stderr, above the bar if there is one.
    Shown,
    /// To the log.
    Logged,
}

/// The progress bar of a long step, on stderr if it is a terminal (else
/// hidden: never in logs or pipes).
#[must_use]
pub fn progress_bar(message: String) -> ProgressBar {
    if !std::io::stderr().is_terminal() {
        return ProgressBar::hidden();
    }
    let style = ProgressStyle::with_template(
        "{spinner} {msg} [{elapsed_precise}] [{wide_bar}] {percent}% (eta {eta})",
    )
    .unwrap_or_else(|_| ProgressStyle::default_bar());
    let bar = ProgressBar::new(0).with_style(style).with_message(message);
    bar.enable_steady_tick(std::time::Duration::from_millis(200));
    bar
}

/// A spinner (with the elapsed time) for a step without progress reports
/// (reading a whole table), like `progress_bar`.
#[must_use]
pub fn spinner(message: String) -> ProgressBar {
    let style = ProgressStyle::with_template("{spinner} {msg} [{elapsed_precise}]")
        .unwrap_or_else(|_| ProgressStyle::default_spinner());
    progress_bar(message).with_style(style)
}

impl progress::Reporter for BarReporter {
    fn line(&self, line: &str) {
        match self.lines {
            Lines::Shown => self.bar.println(line),
            Lines::Logged => log::info!("{line}"),
        }
    }

    fn start(&self, name: &str, total: u64) {
        self.bar.reset();
        self.bar.set_length(total);
        self.bar.set_message(name.to_string());
    }

    fn advance(&self, units: u64) {
        self.bar.inc(units);
    }
}

/// A bar named `name` that shows the progress of the table generators
/// (hidden off a terminal).
#[must_use]
pub fn generation(name: String, lines: Lines) -> ProgressBar {
    let bar = progress_bar(name);
    if lines == Lines::Logged || !bar.is_hidden() {
        let bar = bar.clone();
        progress::install(Box::new(BarReporter { bar, lines }));
    }
    bar
}
