//! The interactive mode: scrambles and commands are typed while the solver
//! works, one cube after another.

use crate::editor::{restore, Editor, Key, RawTerminal};
use crate::engine::with_engine;
use crate::interrupt::{catch_interrupt, release_interrupt, INTERRUPTED};
use crate::listing::check_listing;
use crate::one::{setting, OneCube};
use crate::watch::{lines_now, Watching, WAITING};
use crate::Args;
use anyhow::Context as _;
use egg_solver::cli::screen::{self, note, paint, Look};
use egg_solver::cli::tables::is_folder;
use egg_solver::cli::BadInput;
use egg_solver::cubie::{format_moves, parse_cube, CubeInputError, CubieCube, Rng};
use egg_solver::generators::set::GeneratorSet;
use egg_solver::generators::word::Word;
use egg_solver::metric::Metric;
use egg_solver::tables::file::TuneMode;
use std::collections::VecDeque;
use std::io::Read as _;
use std::path::Path;
use std::process::ExitCode;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::SystemTime;

const HELP: &str = "  \
  SCRAMBLE              solve a scramble (R U2 F') or 54 stickers
  random [N]            solve N random cubes (default: 1)
  stop                  stop and clear the queue (Ctrl-C)
  skip                  stop the current cube
  status                show status and settings
  metric NAME           htm, qtm, atm, stm or cw
  generators LIST|off   solve with custom moves (U L, F R B)
  solutions WHICH       one, optimal (all optimal) or +K (up to K moves longer)
  table FILE|FOLDER     change the table
  threads N             change the number of threads
  help                  list commands
  quit                  quit (Ctrl-D)";

const PROMPT: &str = "> ";

/// What the solver is to do.
enum Job {
    Cube {
        scramble: String,
        cube: CubieCube,
    },
    /// Go on with other settings.
    Change(Box<Settings>),
}

/// The options that solve, and the generators in them.
#[derive(Clone)]
struct Settings {
    args: Args,
    set: Option<GeneratorSet>,
}

/// What the solver is doing.
enum Doing {
    /// It gets a table ready.
    Preparing,
    Waiting,
    Solving(String),
}

struct State {
    jobs: VecDeque<Job>,
    doing: Doing,
    /// The settings after all `jobs`: those that new scrambles are for.
    asked: Settings,
    /// Nothing more will be asked.
    ended: bool,
    /// What the solver solves with.
    setting: String,
    watching: Option<Arc<Mutex<Watching>>>,
}

/// What the solver and the reader of the commands share.
struct Session {
    state: Mutex<State>,
    changed: Condvar,
}

/// A line of a session.
#[derive(Debug, PartialEq, Eq)]
enum Command<'a> {
    Cube(&'a str),
    Random(usize),
    Stop,
    Skip,
    Status,
    Change(Change<'a>),
    Help,
    Quit,
}

/// A setting to change.
#[derive(Debug, PartialEq, Eq)]
enum Change<'a> {
    Metric(Metric),
    Generators(Option<&'a str>),
    /// All solutions of at most so many moves more than an optimal one, or one.
    Solutions(Option<u8>),
    Table(&'a str),
    Threads(usize),
}

impl Command<'_> {
    fn parse(line: &str) -> Result<Command<'_>, String> {
        let (word, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        let rest = rest.trim();
        let word = word.to_ascii_lowercase();
        let usage = |values: &str| format!("usage: {word} {values}");
        let number = |text: &str| text.parse::<usize>().ok().filter(|&n| n > 0);
        let change = match word.as_str() {
            "solve" if !rest.is_empty() => return Ok(Command::Cube(rest)),
            "solve" => return Err(usage("SCRAMBLE")),
            "random" if rest.is_empty() => return Ok(Command::Random(1)),
            "random" => {
                let count = number(rest).filter(|&n| n <= 1_000_000);
                return count.map(Command::Random).ok_or_else(|| usage("[N]"));
            }
            "metric" => {
                let metric = Metric::parse(rest);
                Change::Metric(metric.ok_or_else(|| usage("htm|qtm|atm|stm|cw"))?)
            }
            "generators" => match rest {
                "" => return Err(usage("LIST|off")),
                "off" => Change::Generators(None),
                list => Change::Generators(Some(list.trim_matches('"'))),
            },
            "solutions" => match (rest, rest.strip_prefix('+').map(str::parse)) {
                ("one", _) => Change::Solutions(None),
                ("optimal", _) => Change::Solutions(Some(0)),
                (_, Some(Ok(more))) => Change::Solutions(Some(more)),
                _ => return Err(usage("one|optimal|+K")),
            },
            "table" if rest.is_empty() => return Err(usage("FILE|FOLDER")),
            "table" => Change::Table(rest),
            "threads" => Change::Threads(number(rest).ok_or_else(|| usage("N"))?),
            word if rest.is_empty() => {
                return Ok(match word {
                    "stop" => Command::Stop,
                    "skip" => Command::Skip,
                    "status" => Command::Status,
                    "help" | "?" => Command::Help,
                    "quit" | "exit" => Command::Quit,
                    _ => Command::Cube(line),
                })
            }
            _ => return Ok(Command::Cube(line)),
        };
        Ok(Command::Change(change))
    }
}

impl Settings {
    fn new(args: Args) -> anyhow::Result<Settings> {
        let set = args.generators()?;
        check_listing(&args, set.as_ref(), args.listing().as_ref())?;
        Ok(Settings { args, set })
    }

    /// These settings with a change.
    fn with(&self, change: &Change<'_>) -> anyhow::Result<Settings> {
        let mut args = self.args.clone();
        // (A table is for one metric, or one list of generators.)
        let other_table = |table: Option<String>| {
            table.map(|table| match Path::new(&table).parent() {
                Some(folder) if !is_folder(&table) => format!("{}/", folder.display()),
                _ => table,
            })
        };
        match *change {
            Change::Metric(metric) => {
                args.metric.metric = metric;
                args.table = other_table(args.table);
            }
            Change::Generators(list) => {
                args.generators = list.map(str::to_string);
                args.table = other_table(args.table);
            }
            Change::Solutions(more) => {
                (args.all_optimal, args.plus, args.max_length) = (false, more, None);
            }
            Change::Table(table) => {
                let is_there = is_folder(table) || Path::new(table).exists();
                anyhow::ensure!(is_there, "table not found: {table}");
                args.table = Some(table.to_string());
            }
            Change::Threads(threads) => args.threads = threads,
        }
        Settings::new(args)
    }

    /// A scramble that these settings solve, of random moves.
    fn random_scramble(&self, rng: &mut Rng) -> String {
        if let Some(set) = &self.set {
            let moves = set.moves().len();
            // (Enough for a sequence of any generators to lose its beginning.)
            let moves: Vec<_> = (0..40)
                .filter_map(|_| rng.below_usize(moves).try_into().ok())
                .collect();
            return set.write(&moves);
        }
        let mut moves: Vec<u8> = Vec::new();
        while moves.len() < 25 {
            let mv = rng.below_u8(18);
            // (Not of a face that has just been turned, or its opposite.)
            if moves.last().is_none_or(|last| last / 3 % 3 != mv / 3 % 3) {
                moves.push(mv);
            }
        }
        format_moves(&moves)
    }
}

impl Session {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The next job, once there is one; none at the end.
    fn next(&self) -> Option<Job> {
        let mut state = self.state();
        state.doing = Doing::Waiting;
        state.watching = None;
        // (Ctrl-C ends a cube, but not the wait after it.)
        release_interrupt();
        let waits = |state: &mut State| state.jobs.is_empty() && !state.ended;
        let waited = self.changed.wait_while(state, waits);
        let mut state = waited.unwrap_or_else(PoisonError::into_inner);
        let job = state.jobs.pop_front()?;
        state.count_waiting();
        state.doing = match &job {
            Job::Cube { scramble, .. } => {
                catch_interrupt();
                Doing::Solving(scramble.clone())
            }
            Job::Change(_) => Doing::Preparing,
        };
        Some(job)
    }

    fn ask(&self, job: Job) {
        let mut state = self.state();
        if let Job::Change(settings) = &job {
            state.asked = (**settings).clone();
        }
        state.jobs.push_back(job);
        state.count_waiting();
        self.changed.notify_all();
    }

    /// Stop the cube that is being solved, and with `all` forget those that
    /// wait. Returns whether there was any.
    fn stop(&self, all: bool) -> bool {
        let mut state = self.state();
        let waiting = state.jobs.len();
        if all {
            state.jobs.retain(|job| matches!(job, Job::Change(_)));
            state.count_waiting();
        }
        let is_solving = matches!(state.doing, Doing::Solving(_));
        if is_solving {
            INTERRUPTED.store(true, Ordering::SeqCst);
        }
        is_solving || state.jobs.len() < waiting
    }

    /// Leave the session, at once if the solver cannot be stopped.
    fn quit(&self) {
        self.stop(true);
        let mut state = self.state();
        state.ended = true;
        state.jobs.clear();
        self.changed.notify_all();
        if matches!(state.doing, Doing::Preparing) {
            screen::set_live(Vec::new());
            screen::set_input(None);
            restore();
            std::process::exit(0);
        }
    }

    fn status(&self) -> String {
        let state = self.state();
        let settings = &state.asked;
        let mut lines = vec![state.setting.clone()];
        if let Some(options) = settings.args.listing() {
            lines.push(match (options.plus, options.max_length) {
                (Some(0), _) => "solutions: all optimal".to_string(),
                (Some(more), _) => format!("solutions: all up to optimal +{more}"),
                (None, most) => format!("solutions: all up to {} moves", most.unwrap_or(0)),
            });
        }
        lines.push(match &state.doing {
            Doing::Preparing => "loading table".to_string(),
            Doing::Waiting => "idle".to_string(),
            Doing::Solving(scramble) => format!("solving {scramble}"),
        });
        let watching = state.watching.clone();
        drop(state);
        // (They are on the screen already if there are live lines.)
        if let Some(watching) = watching.filter(|_| !screen::is_live()) {
            lines.extend(lines_now(&watching));
        }
        lines.retain(|line| !line.is_empty());
        lines.join("\n")
    }

    /// Do what `line` asks for.
    fn obey(&self, line: &str, rng: &mut Rng) -> Result<(), String> {
        let command = Command::parse(line)?;
        let settings = self.state().asked.clone();
        let cube = |scramble: &str| {
            let cube = settings.args.read_cube(scramble, settings.set.as_ref())?;
            let scramble = scramble.to_string();
            self.ask(Job::Cube { scramble, cube });
            Ok(())
        };
        match command {
            Command::Cube(scramble) => {
                let is_command = scramble == line && !starts_with_move(line);
                return cube(scramble).map_err(|message: String| {
                    if is_command {
                        format!("invalid command or scramble: {line:?}")
                    } else {
                        message
                    }
                });
            }
            Command::Random(count) => {
                for _ in 0..count {
                    cube(&settings.random_scramble(rng))?;
                }
            }
            Command::Change(change) => {
                let changed = settings
                    .with(&change)
                    .map_err(|error| format!("{error:#}"))?;
                self.ask(Job::Change(Box::new(changed)));
            }
            Command::Stop | Command::Skip => {
                if !self.stop(command == Command::Stop) {
                    return Err("nothing to stop".to_string());
                }
            }
            Command::Status => note(&self.status()),
            Command::Help => note(HELP),
            Command::Quit => self.quit(),
        }
        Ok(())
    }

    /// Read commands until stdin ends. `is_raw`: from a terminal that sends each
    /// key.
    fn read(&self, is_raw: bool) {
        let seed = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
        let seed = seed.map_or(0, |time| {
            time.as_secs() ^ u64::from(time.subsec_nanos()) << 32
        });
        let mut rng = Rng(seed);
        let mut editor = Editor::default();
        let mut bytes = [0; 4096];
        loop {
            if is_raw {
                let column = PROMPT.len() + editor.column();
                screen::set_input(Some((format!("{PROMPT}{}", editor.line()), column)));
            }
            let read = match std::io::stdin().read(&mut bytes) {
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                read => read.unwrap_or(0),
            };
            if read == 0 {
                break;
            }
            for key in editor.feed(bytes.get(..read).unwrap_or_default()) {
                self.press(key, is_raw, &mut editor, &mut rng);
            }
        }
        if is_raw {
            self.quit();
        } else if !editor.line().trim().is_empty() {
            // (The last line of a file may have no end.)
            self.press(Key::Line(editor.line()), is_raw, &mut editor, &mut rng);
        }
        self.state().ended = true;
        self.changed.notify_all();
    }

    fn press(&self, key: Key, is_raw: bool, editor: &mut Editor, rng: &mut Rng) {
        match key {
            Key::Line(line) => {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') {
                    return;
                }
                // (A cube's line is shown when its turn comes.)
                let is_shown = !matches!(
                    Command::parse(line),
                    Ok(Command::Cube(_) | Command::Random(_))
                );
                if is_raw && is_shown {
                    note(&asked(line));
                }
                if let Err(message) = self.obey(line, rng) {
                    if is_raw && !is_shown {
                        note(&asked(line));
                    }
                    note(&paint(Look::Bad, &message));
                }
            }
            Key::Interrupt if !editor.line().is_empty() => editor.clear(),
            Key::Interrupt => {
                if !self.stop(true) {
                    if matches!(self.state().doing, Doing::Preparing) {
                        self.quit();
                    }
                    note(&paint(Look::Faint, "nothing to stop (Ctrl-D: quit)"));
                }
            }
            Key::End => self.quit(),
        }
    }
}

impl State {
    fn count_waiting(&self) {
        let cubes = self
            .jobs
            .iter()
            .filter(|job| matches!(job, Job::Cube { .. }));
        WAITING.store(cubes.count(), Ordering::Relaxed);
    }
}

/// `line` as it was typed, below an empty line.
fn asked(line: &str) -> String {
    format!("\n{}", paint(Look::Strong, &format!("{PROMPT}{line}")))
}

/// Whether the first word of `line` is one of a scramble, or stickers.
fn starts_with_move(line: &str) -> bool {
    let is_cube = !matches!(parse_cube(line), Err(CubeInputError::Neither));
    let first = line.split_whitespace().next().unwrap_or_default();
    // (A group may have spaces in it.)
    is_cube || first.starts_with('(') || Word::parse(first).is_ok()
}

/// Solve the scrambles that are typed, and `first` before them.
pub fn run_session(args: &Args, first: Option<&str>) -> anyhow::Result<ExitCode> {
    let mut settings = Settings::new(args.clone())?;
    let mut jobs = VecDeque::new();
    if let Some(scramble) = first {
        let cube = args.read_cube(scramble, settings.set.as_ref());
        let cube = cube.map_err(BadInput)?;
        let scramble = scramble.to_string();
        jobs.push_back(Job::Cube { scramble, cube });
    }
    let session = Arc::new(Session {
        state: Mutex::new(State {
            jobs,
            doing: Doing::Preparing,
            asked: settings.clone(),
            ended: false,
            setting: String::new(),
            watching: None,
        }),
        changed: Condvar::new(),
    });
    // (Until the end of this function.)
    let raw = screen::is_live().then(RawTerminal::new).flatten();
    if raw.is_some() {
        note("Enter a scramble (R U2 F') or a command (help).");
    }
    let is_raw = raw.is_some();
    let reader = Arc::clone(&session);
    std::thread::Builder::new()
        .spawn(move || reader.read(is_raw))
        .context("cannot start a thread")?;
    let mut left = args.count.unwrap_or(usize::MAX);
    let mut is_ok = true;
    let mut before = None;
    let end = loop {
        let mut is_ready = false;
        let served = serve(&session, &settings, &mut left, &mut is_ok, &mut is_ready);
        match (served, before.take()) {
            (Ok(Some(next)), _) => before = Some(std::mem::replace(&mut settings, next)),
            (Ok(None), _) => break Ok(()),
            // (Settings that do not work are taken back.)
            (Err(error), Some(old)) if !is_ready => {
                note(&paint(Look::Bad, &format!("{error:#}")));
                is_ok = false;
                settings = old;
                let mut state = session.state();
                state.jobs.clear();
                state.count_waiting();
                state.asked = settings.clone();
            }
            (Err(error), _) => break Err(error),
        }
    };
    screen::set_input(None);
    drop(raw);
    end.map(|()| ExitCode::from(u8::from(!is_ok)))
}

/// Solve the cubes of `session` with `settings`, at most `left` of them; returns
/// the next settings, if they change. `is_ready` is set once `settings` work,
/// and `is_ok` cleared if a cube is not solved.
fn serve(
    session: &Session,
    settings: &Settings,
    left: &mut usize,
    is_ok: &mut bool,
    is_ready: &mut bool,
) -> anyhow::Result<Option<Settings>> {
    let Settings { args, set } = settings;
    let set = set.as_ref();
    let listing = args.listing();
    let table = args.table(set)?;
    let table = table.as_deref();
    with_engine(args, set, table, TuneMode::OneCube, |engine, lanes| {
        *is_ready = true;
        let setting = setting(args, set, table);
        if !args.json {
            screen::print(&setting);
        }
        session.state().setting = setting;
        let one = OneCube {
            args,
            set,
            table,
            engine,
            lanes,
            listing: listing.as_ref(),
        };
        while *left > 0 {
            let (scramble, cube) = match session.next() {
                None => break,
                Some(Job::Change(settings)) => return Ok(Some(*settings)),
                Some(Job::Cube { scramble, cube }) => (scramble, cube),
            };
            if screen::is_pretty() && !args.json {
                screen::print(&asked(&scramble));
            } else if !args.json {
                screen::print(&format!("scramble {scramble}"));
            }
            let watched = |watching| session.state().watching = Some(watching);
            if let Err(error) = one.run(&scramble, cube, None, watched) {
                note(&paint(Look::Bad, &format!("{error:#}")));
                *is_ok = false;
            }
            *left -= 1;
            if !args.json && !screen::is_pretty() {
                screen::print("");
            }
        }
        Ok(None)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser as _;

    fn settings(words: &[&str]) -> Settings {
        let words = std::iter::once("solve").chain(words.iter().copied());
        Settings::new(Args::parse_from(words)).unwrap()
    }

    #[test]
    fn commands() {
        use Command::{Cube, Help, Quit, Random, Skip, Stop};
        let change = |change| Ok(Command::Change(change));
        for (line, command) in [
            ("R U2 F'", Ok(Cube("R U2 F'"))),
            ("solve  R U", Ok(Cube("R U"))),
            ("hello", Ok(Cube("hello"))),
            ("random", Ok(Random(1))),
            ("random 12", Ok(Random(12))),
            ("STOP", Ok(Stop)),
            ("skip", Ok(Skip)),
            ("?", Ok(Help)),
            ("exit", Ok(Quit)),
            ("metric ctm", change(Change::Metric(Metric::Cw))),
            (
                "generators U L, F R B",
                change(Change::Generators(Some("U L, F R B"))),
            ),
            (
                "generators \"M, U\"",
                change(Change::Generators(Some("M, U"))),
            ),
            ("generators off", change(Change::Generators(None))),
            ("solutions one", change(Change::Solutions(None))),
            ("solutions optimal", change(Change::Solutions(Some(0)))),
            ("solutions +2", change(Change::Solutions(Some(2)))),
            ("table a b", change(Change::Table("a b"))),
            ("threads 3", change(Change::Threads(3))),
        ] {
            assert_eq!(Command::parse(line), command, "{line}");
        }
        for line in [
            "solve",
            "random x",
            "random 0",
            "metric",
            "metric x",
            "generators",
        ] {
            assert!(Command::parse(line).is_err(), "{line}");
        }
        for line in ["solutions 2", "solutions", "table", "threads 0", "threads"] {
            assert!(Command::parse(line).is_err(), "{line}");
        }
    }

    #[test]
    fn settings_change() {
        let first = settings(&["--table", "somewhere/htm-table", "--max-length", "9"]);
        let changed = first.with(&Change::Metric(Metric::Qtm)).unwrap();
        assert_eq!(changed.args.table.as_deref(), Some("somewhere/"));
        let changed = changed.with(&Change::Solutions(Some(1))).unwrap();
        let options = changed.args.listing().unwrap();
        assert_eq!((options.plus, options.max_length), (Some(1), None));
        assert!(changed
            .with(&Change::Solutions(None))
            .unwrap()
            .args
            .listing()
            .is_none());
        assert!(first.with(&Change::Generators(Some("U L, x"))).is_err());
        assert!(first.with(&Change::Table("nowhere-at-all")).is_err());
    }

    /// Random scrambles are read, and solved by their generators.
    #[test]
    fn random_scrambles() {
        let mut rng = Rng(5);
        for words in [
            &[][..],
            &["--generators", "U L, F R B"],
            &["--generators", "R2, U2"],
        ] {
            let settings = settings(words);
            let scramble = settings.random_scramble(&mut rng);
            let cube = settings.args.read_cube(&scramble, settings.set.as_ref());
            assert_ne!(cube.unwrap(), CubieCube::SOLVED, "{scramble}");
        }
    }
}
