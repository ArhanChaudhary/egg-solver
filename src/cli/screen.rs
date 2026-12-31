//! What the programs show on a terminal: lines that stay, and below them live
//! lines, drawn again and again while something runs, and the line that the
//! user types. Off a terminal only the lines that stay are written.

use std::fmt::Write as _;
use std::io::{IsTerminal as _, Write as _};
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

/// The part of the terminal below the lines that stay.
struct Screen {
    live: Vec<String>,
    /// The line being typed, and the column of its cursor.
    input: Option<(String, usize)>,
    drawn: Frame,
    /// How many `Held` there are, and the lines to print once there are none.
    held: usize,
    printed: Option<String>,
}

/// Rows of the terminal, with the cursor in the last one.
#[derive(Debug, Default, PartialEq, Eq)]
struct Frame {
    rows: Vec<String>,
    column: usize,
}

static SCREEN: Mutex<Screen> = Mutex::new(Screen {
    live: Vec::new(),
    input: None,
    drawn: Frame {
        rows: Vec::new(),
        column: 0,
    },
    held: 0,
    printed: None,
});

/// Whether live lines are shown: stderr is a terminal.
static LIVE: LazyLock<bool> =
    LazyLock::new(|| std::io::stderr().is_terminal() && !is_dumb_terminal());

static PRETTY: LazyLock<bool> = LazyLock::new(|| std::io::stdout().is_terminal());

/// Whether stdout and stderr are the same terminal.
static IS_ONE: LazyLock<bool> = LazyLock::new(|| {
    #[cfg(unix)]
    {
        use std::os::fd::{AsFd, BorrowedFd};
        use std::os::unix::fs::MetadataExt as _;
        let device = |stream: BorrowedFd<'_>| {
            let file = std::fs::File::from(stream.try_clone_to_owned().ok()?);
            Some(file.metadata().ok()?.rdev())
        };
        let (out, err) = (std::io::stdout(), std::io::stderr());
        *LIVE && *PRETTY && device(out.as_fd()) == device(err.as_fd())
    }
    #[cfg(not(unix))]
    {
        *LIVE && *PRETTY
    }
});

static COLOURS: LazyLock<bool> = LazyLock::new(|| {
    let forbidden = std::env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty());
    !forbidden && !is_dumb_terminal()
});

fn is_dumb_terminal() -> bool {
    std::env::var_os("TERM").is_some_and(|term| term == "dumb")
}

/// Whether live lines are shown.
#[must_use]
pub fn is_live() -> bool {
    *LIVE
}

/// Whether what is printed is for a person: stdout is a terminal.
#[must_use]
pub fn is_pretty() -> bool {
    *PRETTY
}

/// The looks of a text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Look {
    Strong,
    Faint,
    Good,
    Bad,
    Accent,
}

/// `text` with a look, if there may be colours. (`print` and `note` leave them
/// out where there is no terminal.)
#[must_use]
pub fn paint(look: Look, text: &str) -> String {
    if !*COLOURS {
        return text.to_string();
    }
    let code = match look {
        Look::Strong => "1",
        Look::Faint => "2",
        Look::Good => "1;32",
        Look::Bad => "1;31",
        Look::Accent => "36",
    };
    format!("\x1b[{code}m{text}\x1b[0m")
}

fn screen() -> MutexGuard<'static, Screen> {
    SCREEN.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Write to stderr. (If that fails, there is nobody to tell.)
fn write_err(text: &str) {
    let mut out = std::io::stderr().lock();
    let _ = out.write_all(text.as_bytes()).and_then(|()| out.flush());
}

impl Frame {
    /// What draws `next` in place of this one, below the lines of `printed`.
    ///
    /// Rows are written over, and those that stay the same left alone: text
    /// that is erased first and then drawn again flickers.
    fn replaced(&self, printed: Option<&str>, next: &Frame, columns: usize) -> String {
        const ERASE_REST_OF_ROW: &str = "\x1b[K";
        const ERASE_ALL_BELOW: &str = "\x1b[J";
        let mut text = match self.rows.len() {
            0 | 1 => "\r".to_string(),
            rows => format!("\r\x1b[{}A", rows - 1),
        };
        for line in printed.into_iter().flat_map(|printed| printed.split('\n')) {
            text.push_str(line);
            // (After a full row, the cursor is still in it.)
            let width = width(line);
            if width == 0 || !width.is_multiple_of(columns) {
                text.push_str(ERASE_REST_OF_ROW);
            }
            text.push_str("\r\n");
        }
        for (i, row) in next.rows.iter().enumerate() {
            if i > 0 {
                text.push_str("\r\n");
            }
            let is_same = printed.is_none() && self.rows.get(i) == Some(row);
            if !is_same || i + 1 == next.rows.len() {
                text.push_str(row);
                text.push_str(ERASE_REST_OF_ROW);
            }
        }
        if printed.is_some() || next.rows.len() < self.rows.len() {
            text.push_str(ERASE_ALL_BELOW);
        }
        text.push('\r');
        if next.column > 0 {
            let _ = write!(text, "\x1b[{}C", next.column);
        }
        text
    }
}

impl Screen {
    /// The live lines and the typed line, as they are to be drawn.
    fn frame(&self, columns: usize) -> Frame {
        let mut rows: Vec<String> = self.live.iter().map(|line| fit(line, columns)).collect();
        let mut column = rows.last().map_or(0, |row| width(row));
        if let Some((line, at)) = &self.input {
            let (line, at) = scrolled(line, *at, columns);
            rows.push(line);
            column = at;
        }
        Frame { rows, column }
    }

    /// Draw `next`, below the lines that are to be printed.
    fn draw(&mut self, next: Frame, columns: usize) {
        let printed = self.printed.take();
        if printed.is_some() || self.drawn != next {
            // (In one write, without the cursor, and between two marks: a
            // terminal that knows them shows nothing half drawn.)
            let text = self.drawn.replaced(printed.as_deref(), &next, columns);
            write_err(&format!("\x1b[?2026h\x1b[?25l{text}\x1b[?25h\x1b[?2026l"));
            self.drawn = next;
        }
    }

    /// Draw what has changed, unless that is to wait.
    fn redraw(&mut self) {
        if *LIVE && self.held == 0 {
            let columns = columns();
            self.draw(self.frame(columns), columns);
        }
    }

    /// Print the lines of `text` above the live lines, on the terminal.
    fn print_above(&mut self, text: &str) {
        self.printed = Some(match self.printed.take() {
            Some(before) => format!("{before}\n{text}"),
            None => text.to_string(),
        });
        self.redraw();
    }
}

/// While there is one, changes are not drawn; then all of them are at once.
#[must_use]
#[derive(Debug)]
pub struct Held(());

/// Draw no changes until what this returns is dropped.
pub fn hold() -> Held {
    screen().held += 1;
    Held(())
}

impl Drop for Held {
    fn drop(&mut self) {
        let mut screen = screen();
        screen.held -= 1;
        screen.redraw();
    }
}

/// `text` without its escape codes.
fn plain(text: &str) -> String {
    let mut chars = text.chars();
    let mut plain = String::new();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            chars.by_ref().find(char::is_ascii_alphabetic);
        } else {
            plain.push(c);
        }
    }
    plain
}

/// How many columns `line` takes.
fn width(line: &str) -> usize {
    plain(line).chars().count()
}

/// Print `text`, one or more lines, on stdout.
pub fn print(text: &str) {
    let mut screen = screen();
    let has_live_lines = !screen.drawn.rows.is_empty();
    if has_live_lines && *IS_ONE {
        screen.print_above(text);
        return;
    }
    if has_live_lines {
        screen.draw(Frame::default(), columns());
    }
    let text = if *PRETTY { text } else { &plain(text) };
    // (As `println!`, without its panic if stdout is closed.)
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{text}").and_then(|()| out.flush());
    if has_live_lines {
        screen.redraw();
    }
}

/// Print `text`, one or more lines, on stderr.
pub fn note(text: &str) {
    let mut screen = screen();
    if !screen.drawn.rows.is_empty() {
        screen.print_above(text);
    } else if *LIVE {
        write_err(&format!("{text}\n"));
    } else {
        write_err(&format!("{}\n", plain(text)));
    }
}

/// Show `lines` as the live lines (none: nothing any more).
pub fn set_live(lines: Vec<String>) {
    let mut screen = screen();
    if screen.live != lines {
        screen.live = lines;
        screen.redraw();
    }
}

/// Show `line` as the line being typed, with the cursor before the character at
/// `column` (none: no line is typed any more).
pub fn set_input(line: Option<(String, usize)>) {
    let mut screen = screen();
    screen.input = line;
    screen.redraw();
}

/// Print lines of other writers, such as the log, above the live lines.
#[derive(Debug, Default)]
pub struct Notes(Vec<u8>);

impl std::io::Write for Notes {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.extend_from_slice(bytes);
        if let Some(end) = self.0.iter().rposition(|&byte| byte == b'\n') {
            note(&String::from_utf8_lossy(
                self.0.get(..end).unwrap_or_default(),
            ));
            self.0.drain(..=end);
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The columns of the terminal.
fn columns() -> usize {
    #[cfg(unix)]
    {
        let mut size = libc::winsize {
            ws_row: 0,
            ws_col: 0,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: the call writes a `winsize`.
        let asked = unsafe { libc::ioctl(libc::STDERR_FILENO, libc::TIOCGWINSZ, &raw mut size) };
        if asked == 0 && size.ws_col > 0 {
            return size.ws_col.into();
        }
    }
    80
}

/// `line` cut to fit into one row of `columns`, with room for the `^C` that the
/// terminal may add to it. Escape codes take no room.
fn fit(line: &str, columns: usize) -> String {
    let room = columns.saturating_sub(3);
    let mut fitted = String::new();
    let mut width = 0;
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            fitted.push(c);
            for c in chars.by_ref() {
                fitted.push(c);
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
            continue;
        }
        if width == room {
            fitted.push_str("\x1b[0m");
            break;
        }
        fitted.push(c);
        width += 1;
    }
    fitted
}

/// The part of the typed `line` around `column` that fits into a row, and the
/// column in it.
fn scrolled(line: &str, column: usize, columns: usize) -> (String, usize) {
    let room = columns.saturating_sub(1).max(1);
    let skipped = (column + 1).saturating_sub(room);
    let part = line.chars().skip(skipped).take(room).collect();
    (part, column - skipped)
}

/// A bar of `width` columns, `share` (0 to 1) of it filled.
#[must_use]
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "a few columns"
)]
pub fn bar(share: f64, width: usize) -> String {
    let halves = (share.clamp(0.0, 1.0) * (2 * width) as f64) as usize;
    let full = "━".repeat(halves / 2);
    let half = if halves % 2 == 1 { "╸" } else { "" };
    let rest = "─".repeat(width - halves.div_ceil(2));
    paint(Look::Accent, &format!("{full}{half}")) + &paint(Look::Faint, &rest)
}

/// A number of things, such as `950`, `12.3 k` or `1.24 G`.
#[must_use]
#[expect(clippy::cast_precision_loss, reason = "three digits are shown")]
pub fn count(n: u64) -> String {
    if n < 1000 {
        return n.to_string();
    }
    let mut value = n as f64;
    for unit in ["k", "M", "G", "T"] {
        value /= 1000.0;
        if value < 999.5 {
            return format!("{} {unit}", three_digits(value));
        }
    }
    format!("{value:.0} T")
}

fn three_digits(value: f64) -> String {
    match value {
        ..9.995 => format!("{value:.2}"),
        ..99.95 => format!("{value:.1}"),
        _ => format!("{value:.0}"),
    }
}

/// A time that was measured, such as `31.2 ms`, `4.07 s` or `3 min 20 s`.
#[must_use]
pub fn time(time: Duration) -> String {
    let seconds = time.as_secs_f64();
    match seconds {
        ..0.9995 => format!("{} ms", three_digits(seconds * 1000.0)),
        ..59.95 => format!("{} s", three_digits(seconds)),
        _ => long_time(time),
    }
}

/// A time that is a guess, such as `4 s` or `3 min 20 s`.
#[must_use]
pub fn rough_time(time: Duration) -> String {
    let seconds = time.as_secs_f64();
    match seconds {
        ..1.0 => "a second".to_string(),
        ..59.5 => format!("{seconds:.0} s"),
        ..599.5 => long_time(Duration::from_secs_f64((seconds / 10.0).round() * 10.0)),
        _ => long_time(time),
    }
}

/// A time of a minute or more, in its two largest units.
fn long_time(time: Duration) -> String {
    let seconds = time.as_secs_f64().round();
    let units = [
        ("years", 31_557_600.0),
        ("days", 86400.0),
        ("h", 3600.0),
        ("min", 60.0),
        ("s", 1.0),
    ];
    let largest = units.iter().position(|&(_, size)| seconds >= size);
    let mut parts = units.iter().skip(largest.unwrap_or(4)).take(2);
    let (Some(&(name, size)), rest) = (parts.next(), parts.next()) else {
        return String::new();
    };
    let n = (seconds / size).floor();
    let rest = rest.map_or_else(String::new, |&(name, smaller)| {
        match ((seconds - n * size) / smaller).floor() {
            0.0 => String::new(),
            m => format!(" {m} {name}"),
        }
    });
    if size > 1e7 && n >= 10.0 {
        return format!("{n:.0} {name}");
    }
    format!("{n} {name}{rest}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers() {
        let shown = [0, 999, 1000, 12_345, 999_499, 999_600, 1_240_000_000].map(count);
        let wanted = ["0", "999", "1.00 k", "12.3 k", "999 k", "1.00 M", "1.24 G"];
        assert_eq!(shown, wanted);
    }

    #[test]
    fn times() {
        let shown = [
            0.000_31, 0.0312, 0.9996, 4.07, 59.96, 200.4, 7325.0, 9e4, 1e9,
        ];
        let shown = shown.map(|seconds| time(Duration::from_secs_f64(seconds)));
        let wanted = [
            "0.31 ms",
            "31.2 ms",
            "1.00 s",
            "4.07 s",
            "1 min",
            "3 min 20 s",
            "2 h 2 min",
            "1 days 1 h",
            "31 years",
        ];
        assert_eq!(shown, wanted);
        let rough = [0.2, 4.4, 59.7, 203.0, 1234.0];
        let rough = rough.map(|seconds| rough_time(Duration::from_secs_f64(seconds)));
        assert_eq!(
            rough,
            ["a second", "4 s", "1 min", "3 min 20 s", "20 min 34 s"]
        );
    }

    #[test]
    fn lines_are_cut_to_the_terminal() {
        assert_eq!(fit("abc", 6), "abc");
        assert_eq!(fit("abcd", 6), "abc\x1b[0m");
        assert_eq!(fit("\x1b[36mabc\x1b[0m", 6), "\x1b[36mabc\x1b[0m");
        assert_eq!(scrolled("abcdef", 2, 10), ("abcdef".to_string(), 2));
        assert_eq!(scrolled("abcdef", 6, 5), ("def".to_string(), 3));
    }

    #[test]
    fn looks_take_no_room() {
        assert_eq!(width("\x1b[1;31mno\x1b[0m table"), 8);
        assert_eq!(plain("\x1b[1;31mno\x1b[0m table"), "no table");
        assert_eq!(plain("R U2 F'"), "R U2 F'");
    }

    /// A terminal of 12 rows and 8 columns, and its cursor.
    struct Terminal {
        cells: [[char; 8]; 12],
        row: usize,
        column: usize,
    }

    impl Terminal {
        /// Show `text`; returns the cells after each step.
        fn show(&mut self, text: &str) -> Vec<[[char; 8]; 12]> {
            let mut steps = Vec::new();
            let mut chars = text.chars();
            while let Some(c) = chars.next() {
                match c {
                    '\r' => self.column = 0,
                    '\n' => self.row += 1,
                    '\x1b' => {
                        assert_eq!(chars.next(), Some('['));
                        let mut number = String::new();
                        let letter = chars.by_ref().find(|c| {
                            number.extend(c.to_digit(10).and(Some(*c)));
                            c.is_ascii_alphabetic()
                        });
                        self.obey(letter.unwrap(), number.parse().unwrap_or(0));
                    }
                    c => {
                        if self.column == 8 {
                            (self.row, self.column) = (self.row + 1, 0);
                        }
                        self.cells[self.row][self.column] = c;
                        self.column += 1;
                    }
                }
                steps.push(self.cells);
            }
            steps
        }

        /// Do what the escape code of `letter` with `number` asks for.
        fn obey(&mut self, letter: char, number: usize) {
            let column = self.column.min(7);
            match letter {
                'A' => self.row -= number,
                'C' => self.column += number,
                'K' => self.cells[self.row][column..].fill(' '),
                'J' => {
                    self.cells[self.row][column..].fill(' ');
                    self.cells[self.row + 1..].fill([' '; 8]);
                }
                _ => panic!("{letter}"),
            }
        }
    }

    /// Each frame is drawn right, and no text that stays is blank in between.
    #[test]
    fn frames_replace_each_other() {
        let mut terminal = Terminal {
            cells: [[' '; 8]; 12],
            row: 0,
            column: 0,
        };
        let mut drawn = Frame::default();
        let mut above: Vec<&str> = Vec::new();
        for (printed, rows, column) in [
            (None, &["one", "two", "> R"][..], 3),
            (None, &["one", "2", "> R U"], 5),
            (Some("done"), &["one", "2", "> R U"], 2),
            (Some("12345678\n\nabc"), &["three", "> "], 2),
            (None, &["> "], 2),
            (None, &["one", "two", "3", "> "], 2),
            (Some("end"), &[], 0),
        ] {
            let next = Frame {
                rows: rows.iter().map(ToString::to_string).collect(),
                column,
            };
            let text = drawn.replaced(printed, &next, 8);
            let before = terminal.cells;
            let steps = terminal.show(&text);
            above.extend(printed.into_iter().flat_map(|text| text.split('\n')));
            let shown = terminal.cells.map(|row| row.iter().collect::<String>());
            let shown: Vec<&str> = shown.iter().map(|row| row.trim_end()).collect();
            let wanted = above.iter().chain(rows).map(|row| row.trim_end());
            let wanted: Vec<&str> = wanted.chain(std::iter::repeat("")).take(12).collect();
            assert_eq!(shown, wanted);
            let last = above.len() + rows.len().saturating_sub(1);
            assert_eq!((terminal.row, terminal.column), (last, column));
            for (row, column) in (0..12).flat_map(|row| (0..8).map(move |column| (row, column))) {
                let is_text = |cells: &[[char; 8]; 12]| cells[row][column] != ' ';
                let stays = is_text(&before) && is_text(&terminal.cells);
                assert!(!stays || steps.iter().all(is_text), "{row} {column}");
            }
            drawn = next;
        }
    }

    #[test]
    fn bars() {
        let plain = |share| {
            let bar = bar(share, 4);
            bar.chars()
                .filter(|c| "━╸─".contains(*c))
                .collect::<String>()
        };
        assert_eq!(
            [0.0, 0.4, 0.5, 1.0].map(plain),
            ["────", "━╸──", "━━──", "━━━━"]
        );
    }
}
