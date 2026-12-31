//! The line that is typed at the prompt, on a terminal that sends each key.

/// What keys ask for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Key {
    /// This line was entered.
    Line(String),
    /// Ctrl-C.
    Interrupt,
    /// Ctrl-D on an empty line.
    End,
}

/// A line being edited, and those entered before.
#[derive(Debug, Default)]
pub struct Editor {
    line: Vec<char>,
    column: usize,
    history: Vec<String>,
    /// How many lines back in `history`, and the line that was typed before.
    back: usize,
    typed: Vec<char>,
    /// The bytes of a key that is not complete.
    pending: Vec<u8>,
}

/// A key in the bytes that a terminal sends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pressed {
    Char(char),
    Control(u8),
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    Delete,
    Other,
}

impl Editor {
    pub fn line(&self) -> String {
        self.line.iter().collect()
    }

    pub fn column(&self) -> usize {
        self.column
    }

    pub fn clear(&mut self) {
        self.line.clear();
        self.column = 0;
        self.back = 0;
    }

    /// Edit the line with the keys in `bytes`; returns what they ask for.
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<Key> {
        self.pending.extend_from_slice(bytes);
        let mut asked = Vec::new();
        while let Some((pressed, length)) = next_key(&self.pending) {
            self.pending.drain(..length);
            asked.extend(self.press(pressed));
        }
        asked
    }

    fn press(&mut self, pressed: Pressed) -> Option<Key> {
        match pressed {
            Pressed::Char(c) => {
                self.line.insert(self.column, c);
                self.column += 1;
            }
            Pressed::Control(b'\r' | b'\n') => {
                let line = self.line();
                self.clear();
                if !line.trim().is_empty() && self.history.last() != Some(&line) {
                    self.history.push(line.clone());
                }
                return Some(Key::Line(line));
            }
            // Ctrl-C and Ctrl-D.
            Pressed::Control(3) => return Some(Key::Interrupt),
            Pressed::Control(4) if self.line.is_empty() => return Some(Key::End),
            Pressed::Control(4) | Pressed::Delete => {
                if self.column < self.line.len() {
                    self.line.remove(self.column);
                }
            }
            // Backspace.
            Pressed::Control(8 | 127) => {
                if self.column > 0 {
                    self.column -= 1;
                    self.line.remove(self.column);
                }
            }
            // Ctrl-A and Ctrl-E.
            Pressed::Control(1) | Pressed::Home => self.column = 0,
            Pressed::Control(5) | Pressed::End => self.column = self.line.len(),
            // Ctrl-U, Ctrl-K and Ctrl-W: delete to the start, to the end, a word.
            Pressed::Control(21) => drop(self.line.drain(..std::mem::take(&mut self.column))),
            Pressed::Control(11) => self.line.truncate(self.column),
            Pressed::Control(23) => {
                let before = self.line.iter().take(self.column);
                let word = before
                    .rev()
                    .scan(false, |in_word, c| {
                        let goes_on = !(*in_word && c.is_whitespace());
                        *in_word |= !c.is_whitespace();
                        goes_on.then_some(())
                    })
                    .count();
                self.line.drain(self.column - word..self.column);
                self.column -= word;
            }
            Pressed::Left => self.column = self.column.saturating_sub(1),
            Pressed::Right => self.column = (self.column + 1).min(self.line.len()),
            Pressed::Up => self.recall(self.back + 1),
            Pressed::Down => self.recall(self.back.saturating_sub(1)),
            Pressed::Control(_) | Pressed::Other => {}
        }
        None
    }

    /// Show the line entered `back` lines before (0: the one that is typed).
    fn recall(&mut self, back: usize) {
        if self.back == 0 {
            self.typed.clone_from(&self.line);
        }
        let line = match back {
            0 => self.typed.clone(),
            _ => match self.history.iter().nth_back(back - 1) {
                Some(line) => line.chars().collect(),
                None => return,
            },
        };
        (self.line, self.back) = (line, back);
        self.column = self.line.len();
    }
}

/// The first key in `bytes` and how many of them it is, unless there are more to
/// come.
fn next_key(bytes: &[u8]) -> Option<(Pressed, usize)> {
    let (&first, rest) = bytes.split_first()?;
    match first {
        // (Escape, and `[` or `O` with what a key sends after it.)
        0x1b => match rest.split_first()? {
            (b'[' | b'O', code) => {
                let last = code.iter().position(|byte| (0x40..0x7f).contains(byte))?;
                let pressed = match code.get(..=last) {
                    Some(b"A") => Pressed::Up,
                    Some(b"B") => Pressed::Down,
                    Some(b"C") => Pressed::Right,
                    Some(b"D") => Pressed::Left,
                    Some(b"H" | b"1~" | b"7~") => Pressed::Home,
                    Some(b"F" | b"4~" | b"8~") => Pressed::End,
                    Some(b"3~") => Pressed::Delete,
                    _ => Pressed::Other,
                };
                Some((pressed, last + 3))
            }
            _ => Some((Pressed::Other, 2)),
        },
        ..0x20 | 0x7f => Some((Pressed::Control(first), 1)),
        ..0x80 => Some((Pressed::Char(first.into()), 1)),
        _ => {
            let length = match first {
                0xc0..0xe0 => 2,
                0xe0..0xf0 => 3,
                0xf0..0xf8 => 4,
                _ => return Some((Pressed::Other, 1)),
            };
            let text = std::str::from_utf8(bytes.get(..length)?).ok();
            let c = text.and_then(|text| text.chars().next());
            Some(c.map_or((Pressed::Other, 1), |c| (Pressed::Char(c), length)))
        }
    }
}

/// The terminal sends each key as it is pressed, and shows none, until this is
/// dropped or `restore` is called.
pub struct RawTerminal(());

#[cfg(unix)]
static BEFORE: std::sync::Mutex<Option<libc::termios>> = std::sync::Mutex::new(None);

impl RawTerminal {
    /// None if stdin is no terminal that can do this.
    pub fn new() -> Option<RawTerminal> {
        #[cfg(unix)]
        {
            // SAFETY: a `termios` is numbers, which `tcgetattr` sets.
            let mut mode: libc::termios = unsafe { std::mem::zeroed() };
            // SAFETY: the call writes a `termios`.
            if unsafe { libc::tcgetattr(libc::STDIN_FILENO, &raw mut mode) } != 0 {
                return None;
            }
            let before = mode;
            mode.c_lflag &= !(libc::ICANON | libc::ECHO | libc::ISIG | libc::IEXTEN);
            mode.c_iflag &= !(libc::IXON | libc::ICRNL);
            mode.c_cc[libc::VMIN] = 1;
            mode.c_cc[libc::VTIME] = 0;
            // SAFETY: a mode of this terminal with some flags changed.
            if unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSADRAIN, &raw const mode) } != 0
            {
                return None;
            }
            let mut saved = BEFORE
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *saved = Some(before);
            Some(RawTerminal(()))
        }
        #[cfg(not(unix))]
        None
    }
}

/// End a `RawTerminal`, if there is one.
pub fn restore() {
    #[cfg(unix)]
    {
        let mut saved = BEFORE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(before) = saved.take() {
            // SAFETY: the mode that `tcgetattr` returned.
            unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSADRAIN, &raw const before) };
        }
    }
}

impl Drop for RawTerminal {
    fn drop(&mut self) {
        restore();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The line after these keys, and where its cursor is.
    fn typed(keys: &str) -> (String, usize) {
        let mut editor = Editor::default();
        assert_eq!(editor.feed(keys.as_bytes()), []);
        (editor.line(), editor.column())
    }

    #[test]
    fn keys_edit_the_line() {
        for (keys, line, column) in [
            ("R U", "R U", 3),
            ("R U\x1b[D\x1b[DX", "RX U", 2),
            ("R U\x7f\x7f'", "R'", 2),
            ("R U F2\x17", "R U ", 4),
            ("R U F2 \x17\x17", "R ", 2),
            ("R U\x01\x1b[3~F", "F U", 1),
            ("R U\x1b[H\x0b", "", 0),
            ("R U\x1b[D\x15", "U", 0),
            ("R\x1b[1;5DU\x1bx", "RU", 2),
            ("é’", "é’", 2),
        ] {
            assert_eq!(typed(keys), (line.to_string(), column), "{keys:?}");
        }
    }

    #[test]
    fn keys_ask() {
        let mut editor = Editor::default();
        let line = |text: &str| Key::Line(text.to_string());
        assert_eq!(editor.feed(b"R U\rF\nx"), [line("R U"), line("F")]);
        assert_eq!(editor.feed(b"\x04\x03"), [Key::Interrupt]);
        assert_eq!(editor.line(), "x");
        assert_eq!(editor.feed(b"\x7f\x04"), [Key::End]);
    }

    #[test]
    fn lines_are_recalled() {
        let mut editor = Editor::default();
        editor.feed(b"one\rtwo\rtwo\rth\x1b[A");
        assert_eq!(editor.line(), "two");
        editor.feed(b"\x1b[A\x1b[A");
        assert_eq!(editor.line(), "one");
        editor.feed(b"\x1b[B\x1b[B");
        assert_eq!(editor.line(), "th");
    }

    /// Keys whose bytes come one at a time.
    #[test]
    fn keys_are_put_together() {
        let mut editor = Editor::default();
        for byte in "ab\x1b[Dé".bytes() {
            assert_eq!(editor.feed(&[byte]), []);
        }
        assert_eq!((editor.line(), editor.column()), ("aéb".to_string(), 2));
    }
}
