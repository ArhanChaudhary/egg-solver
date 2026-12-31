//! Progress of long steps on stderr: a bar or a spinner on a terminal, nothing
//! in logs and pipes.

use crate::gen::progress;
use indicatif::{ProgressBar, ProgressStyle};
use std::io::IsTerminal as _;

/// Shows the generators' progress (`egg_solver::gen::progress`) on a progress
/// bar, their lines above it.
struct BarReporter(ProgressBar);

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
        self.0.println(line);
    }

    fn start(&self, name: &str, total: u64) {
        self.0.reset();
        self.0.set_length(total);
        self.0.set_message(name.to_string());
    }

    fn advance(&self, units: u64) {
        self.0.inc(units);
    }
}

/// A bar named `name` that shows the progress of the table generators
/// (hidden off a terminal, where their lines go to stderr).
#[must_use]
pub fn generation(name: String) -> ProgressBar {
    let bar = progress_bar(name);
    if !bar.is_hidden() {
        progress::install(Box::new(BarReporter(bar.clone())));
    }
    bar
}
