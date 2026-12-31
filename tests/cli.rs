//! The binaries' command lines on a small table (h0, made here by `gen`):
//! every form that scripts and the README use (`solve <table>`, `bench <table>
//! <file>`, `gen <k> auto <out>`: legacy forms) prints the format they expect,
//! and the other options (`--json`, subcommands, `--help`, completions,
//! environment variables) work. Exit statuses: 0, 1 for a failed check or an error, 2 for unusable input.

use egg_solver::metric::Metric;
use egg_solver::tables::default_base_metric;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::OnceLock;

const SOLVE: &str = env!("CARGO_BIN_EXE_solve");
const BENCH: &str = env!("CARGO_BIN_EXE_bench");
const GEN: &str = env!("CARGO_BIN_EXE_gen");
const EGG_SOLVER: &str = env!("CARGO_BIN_EXE_egg-solver");

/// Short scrambles (fast on h0), with a blank line.
const SCRAMBLES: &str = "R U R' U'\n\nF2 D L2 B' U\nR1 U2 F3 D1 L2 B1 R3\nU R2 F B R B2 R U2\n";

/// A scratch folder for this test run.
fn scratch() -> &'static Path {
    DIR.get_or_init(|| {
        remove_stale_scratch();
        let dir = std::env::temp_dir().join(format!("{SCRATCH_PREFIX}{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // (The test harness has no hook at its end: the C library's.)
        // SAFETY: `remove_scratch` is an `extern "C" fn()` that does not
        // unwind (it ignores the removal's errors) and reads a `static`.
        #[cfg(unix)]
        unsafe {
            libc::atexit(remove_scratch);
        }
        dir
    })
}

static DIR: OnceLock<PathBuf> = OnceLock::new();
const SCRATCH_PREFIX: &str = "egg-solver-cli-";

/// Removes the scratch folder (its tables take over 200 MB) when the test
/// process exits.
#[cfg(unix)]
extern "C" fn remove_scratch() {
    if let Some(dir) = DIR.get() {
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// Removes the scratch folders of test processes that were killed (they would
/// fill the disk in time). On Linux only, where `/proc` tells whether a process is alive.
fn remove_stale_scratch() {
    if !cfg!(target_os = "linux") {
        return;
    }
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let pid = name
            .to_str()
            .and_then(|name| name.strip_prefix(SCRATCH_PREFIX))
            .and_then(|pid| pid.parse::<u32>().ok());
        if let Some(pid) = pid {
            if !Path::new(&format!("/proc/{pid}")).exists() {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }
}

/// A file in the scratch folder.
fn scratch_file(name: &str) -> String {
    scratch().join(name).to_string_lossy().into_owned()
}

/// h0 base 8 made by `gen 0 8 <path> -t 4` (the legacy form), once.
fn h0() -> &'static str {
    static PATH: OnceLock<String> = OnceLock::new();
    PATH.get_or_init(|| {
        let path = scratch_file("h0");
        let out = run(GEN, &["0", "8", &path, "-t", "4"], "");
        let log = text(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "{log}");
        assert!(log.contains("[gen h0] depth 0:"), "{log}");
        assert!(log.contains("h0 base 8 distribution ["), "{log}");
        path
    })
}

/// A file of `SCRAMBLES`.
fn scrambles_file() -> &'static str {
    static PATH: OnceLock<String> = OnceLock::new();
    PATH.get_or_init(|| {
        let path = scratch_file("scrambles.txt");
        std::fs::write(&path, SCRAMBLES).unwrap();
        path
    })
}

/// Run `binary` with `args` and `stdin`.
fn run(binary: &str, args: &[&str], stdin: &str) -> Output {
    run_env(binary, args, stdin, &[])
}

/// Shared memory keys of this test process: every run gets `shm_key(0)`, a
/// key without a segment (so that no segment a user loaded is used);
/// `solve_shared_memory` makes its segments at `shm_key(1)` and
/// `solve_shared_memory_fallbacks` at `shm_key(2)`.
fn shm_key(n: u32) -> String {
    format!("{:#010x}", 0x5800_0000 | std::process::id() << 2 | n)
}

/// Run `binary` with `args`, `stdin` and the environment variables `env`
/// (the binaries' own variables are unset otherwise, and `EGG_SOLVER_SHM_KEY`
/// is `shm_key(0)` but with `--completions`).
fn run_env(binary: &str, args: &[&str], stdin: &str, env: &[(&str, &str)]) -> Output {
    start(binary, args, stdin, env).wait_with_output().unwrap()
}

/// Start `binary` as `run_env` runs it, with `stdin` written and closed.
fn start(binary: &str, args: &[&str], stdin: &str, env: &[(&str, &str)]) -> std::process::Child {
    // (Shown if the test fails.)
    eprintln!("{binary} {args:?} {env:?}");
    let mut command = Command::new(binary);
    command
        .args(args)
        // (Tables without a name go to a folder in the current one.)
        .current_dir(scratch())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for variable in [
        "EGG_SOLVER_LOAD",
        "EGG_SOLVER_PREFAULT",
        "EGG_SOLVER_SHM_DENY_HUGE",
        "EGG_SOLVER_SHM_KEY",
        "EGG_SOLVER_SHM_PAGES",
        "EGG_SOLVER_TABLE",
        "EGG_SOLVER_THREADS",
        "EGG_SOLVER_PREFLIGHT_LIMIT",
        "RUST_LOG",
    ] {
        command.env_remove(variable);
    }
    // (`--completions` is exclusive, and clap counts a variable's value as
    // given.)
    if !args.contains(&"--completions") {
        command.env("EGG_SOLVER_SHM_KEY", shm_key(0));
    }
    for &(modern, previous) in egg_solver::env::ALIASES {
        if modern != "EGG_SOLVER_SHM_KEY" || args.contains(&"--completions") {
            command.env_remove(modern);
        }
        command.env_remove(previous);
    }
    command.envs(env.iter().copied());
    let mut child = command.spawn().unwrap();
    // (Closed at the end of the block. A binary may exit before reading
    // all of it.)
    if let Some(mut input) = child.stdin.take() {
        let _ = std::io::Write::write_all(&mut input, stdin.as_bytes());
    }
    child
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// stdout of a run that must succeed.
#[track_caller]
fn ok(out: &Output) -> String {
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout:\n{}\nstderr:\n{}",
        text(&out.stdout),
        text(&out.stderr)
    );
    text(&out.stdout)
}

/// The JSON value that a run that must succeed prints.
#[track_caller]
fn json(out: &Output) -> Value {
    serde_json::from_str(ok(out).trim()).unwrap()
}

/// The JSON value of each line that a run that must succeed prints.
#[track_caller]
fn json_lines(out: &Output) -> Vec<Value> {
    ok(out)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// Check that a run was refused: exit status 2, with `message` in the log.
#[track_caller]
fn check_refused(out: &Output, message: &str) {
    let log = text(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{log}");
    assert!(log.contains(message), "no {message:?} in: {log}");
}

/// `solve <h0> -t 2 <args>`.
fn solve(args: &[&str], stdin: &str) -> Output {
    run(SOLVE, &[&[h0(), "-t", "2"], args].concat(), stdin)
}

/// `solve --fast --table <h0> -t 2 <args>`.
fn solve_fast_on_h0(args: &[&str]) -> Output {
    let fast = ["--fast", "--table", h0(), "-t", "2"];
    run(SOLVE, &[&fast, args].concat(), "")
}

/// Whether `line` is the words of `pattern`, where `#` is any number and
/// `#s` a number of seconds (`1.5s`), and a last `*` any rest.
fn matches(line: &str, pattern: &str) -> bool {
    let mut words = line.split(' ');
    for want in pattern.split(' ') {
        if want == "*" {
            return true;
        }
        let Some(word) = words.next() else {
            return false;
        };
        let number = |w: &str| !w.is_empty() && w.parse::<f64>().is_ok();
        let fits = match want {
            "#" => number(word),
            "#s" => word.strip_suffix('s').is_some_and(number),
            _ => word == want,
        };
        if !fits {
            return false;
        }
    }
    words.next().is_none()
}

/// Check each line of `output` against its pattern (see `matches`).
fn check_lines(output: &str, patterns: &[&str]) {
    let lines: Vec<&str> = output.lines().collect();
    assert_eq!(lines.len(), patterns.len(), "{output}");
    for (line, pattern) in lines.iter().zip(patterns) {
        assert!(
            matches(line, pattern),
            "{line:?} is not {pattern:?}\n{output}"
        );
    }
}

/// `solve`'s output: `n` cubes solved (each solution as long as it says),
/// then the total.
fn check_solve_output(output: &str, n: usize, threads: &str, lanes: &str, concurrency: &str) {
    let rows: Vec<&str> = output.lines().collect();
    assert_eq!(rows.len(), n + 1, "{output}");
    let mut indices = Vec::new();
    for line in &rows[..n] {
        assert!(matches(line, "solved # # # # *"), "{line}");
        let words: Vec<&str> = line.split(' ').collect();
        let length: usize = words[2].parse().unwrap();
        assert_eq!(words.len() - 5, length, "{line}");
        indices.push(words[1].parse::<usize>().unwrap());
    }
    indices.sort_unstable();
    assert_eq!(indices, (0..n).collect::<Vec<_>>());
    let total = format!(
        "total {n} cubes wall # wall/cube # nodes/cube # threads {threads} lanes {lanes} concurrency {concurrency}"
    );
    assert!(matches(rows[n], &total), "{}", rows[n]);
}

#[test]
fn solve_legacy_forms() {
    let table = h0();
    // README: `solve <table> < file` (all cores).
    let out = run(SOLVE, &[table], SCRAMBLES);
    let threads = std::thread::available_parallelism().unwrap().to_string();
    check_solve_output(&ok(&out), 4, &threads, "24", "0");
    assert_eq!(text(&out.stderr), "", "nothing on stderr");
    // Scripts: `solve <table> -t T -c C [-n N] [-l L]`.
    let out = run(SOLVE, &[table, "-t", "2", "-c", "1", "-n", "3"], SCRAMBLES);
    check_solve_output(&ok(&out), 3, "2", "24", "1");
    let out = run(SOLVE, &[table, "-t", "2", "-l", "4", "-c", "0"], SCRAMBLES);
    check_solve_output(&ok(&out), 4, "2", "4", "0");
    // runtest.sh sets EGG_SOLVER_LOAD.
    for load in ["copy", "map", "auto", ""] {
        let env = [("EGG_SOLVER_LOAD", load)];
        let out = run_env(SOLVE, &[table, "-t", "2", "-c", "1"], SCRAMBLES, &env);
        check_solve_output(&ok(&out), 4, "2", "24", "1");
    }
}

/// `bench tune` measures the search speed of `solve`'s two modes at each
/// thread count and lane count (also on h0, where no random cube is solved
/// within a measurement) and saves the best lane counts; `solve` then uses
/// the entry of its mode, and not a record of the earlier tune command. On
/// a copy of the table: the other tests rely on the untuned default.
#[test]
fn bench_tune_and_its_record() {
    let table = scratch_file("h0-tuned");
    std::fs::copy(h0(), &table).unwrap();
    let record = format!("{table}.tune");
    let out = run(BENCH, &["tune", &table, "--window", "0.1", "--json"], "");
    let lines = json_lines(&out);
    let of_type =
        |kind: &str| -> Vec<&Value> { lines.iter().filter(|line| line["type"] == kind).collect() };
    // Thread counts: 1, half of all (if at least 4) and all.
    let all = std::thread::available_parallelism().unwrap().get();
    let mut thread_counts = vec![1];
    if all >= 4 {
        thread_counts.push(all / 2);
    }
    if all > 1 {
        thread_counts.push(all);
    }
    let (measured, best) = (of_type("tune"), of_type("best"));
    assert_eq!(measured.len(), 2 * thread_counts.len() * 8, "{lines:?}");
    assert_eq!(best.len(), 2 * thread_counts.len(), "{lines:?}");
    for line in &measured {
        assert!(line["nodes_per_second"].as_f64().unwrap() > 0.0, "{line}");
        assert!(line["mode"] == "batch" || line["mode"] == "one", "{line}");
        let threads = usize::try_from(line["threads"].as_u64().unwrap()).unwrap();
        assert!(thread_counts.contains(&threads), "{line}");
    }
    assert_eq!(of_type("saved")[0]["path"], record.as_str());
    // The record: the header, then each best lane count.
    let saved = std::fs::read_to_string(&record).unwrap();
    let mut rows = vec!["# egg-solver tune 2".to_string()];
    for line in &best {
        let mode = line["mode"].as_str().unwrap();
        rows.push(format!("{mode} {} {}", line["threads"], line["lanes"]));
    }
    assert_eq!(saved.lines().collect::<Vec<_>>(), rows);
    // `solve` uses the entry of its mode.
    let lanes_of = |mode: &str| {
        let entry = best.iter().find(|b| b["mode"] == mode && b["threads"] == 1);
        entry.unwrap()["lanes"].to_string()
    };
    for (concurrency, mode) in [("1", "one"), ("0", "batch")] {
        let args = ["-v", "--table", &table, "-t", "1", "-c", concurrency];
        let out = run(SOLVE, &args, SCRAMBLES);
        check_solve_output(&ok(&out), 4, "1", &lanes_of(mode), concurrency);
        let log = text(&out.stderr);
        assert!(log.contains("from .tune file"), "{log}");
    }
    // A record of the earlier tune command (`threads lanes` lines) is not
    // used, and the log says so.
    std::fs::write(&record, "1 48\n8 48\n").unwrap();
    let out = run(SOLVE, &["-v", "--table", &table, "-t", "1"], SCRAMBLES);
    check_solve_output(&ok(&out), 4, "1", "24", "0");
    let log = text(&out.stderr);
    assert!(log.contains(".tune file outdated"), "{log}");
    // The text output, in the legacy form.
    let out = ok(&run(BENCH, &[&table, "tune", "0.05"], ""));
    assert!(out.contains("batch threads 1 lanes 8: "), "{out}");
    assert!(out.contains(" M nodes/s"), "{out}");
    assert!(out.contains("best for one at 1 threads: "), "{out}");
    assert!(out.ends_with(&format!("saved to {record}\n")), "{out}");
    assert!(std::fs::read_to_string(&record)
        .unwrap()
        .starts_with("# egg-solver tune 2\n"));
}

/// One explicit scramble, with an optional short warm-up.
#[test]
fn solve_fast() {
    let table = h0();
    let warmup = ["--warmup", "F2 D"];
    for scramble in [&["R", "U", "R'", "U'"][..], &["R U R' U'"]] {
        let out = ok(&solve_fast_on_h0(&[&warmup, scramble].concat()));
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 6, "{out}");
        assert_eq!(lines[0], format!("table    {table}"));
        assert_eq!(lines[1], "threads  2");
        assert_eq!(lines[2], "scramble R U R' U'");
        assert_eq!(lines[3].split(' ').count(), 5, "{out}");
        assert!(lines[3].starts_with("solution "), "{out}");
        assert_eq!(lines[4], "length   4 moves (optimal, verified)");
        // `time     <ms> ms   (<n> M nodes, <rate> M nodes/s)`
        assert!(
            lines[5].starts_with("time     ") && lines[5].contains(" ms   ("),
            "{out}"
        );
        let time: Vec<&str> = lines[5].split_whitespace().collect();
        assert_eq!(time.len(), 9, "{out}");
        let words = [time[0], time[2], time[4], time[5], time[7], time[8]];
        assert_eq!(
            words,
            ["time", "ms", "M", "nodes,", "M", "nodes/s)"],
            "{out}"
        );
        let numbers = [time[1], time[3].trim_start_matches('('), time[6]];
        assert!(numbers.iter().all(|x| x.parse::<f64>().is_ok()), "{out}");
    }
    let args = [&warmup[..], &["--json", "R U R' U'"]].concat();
    let report = json(&solve_fast_on_h0(&args));
    assert_eq!(report["length"], 4);
    assert_eq!(report["threads"], 2);
    assert_eq!(report["scramble"], "R U R' U'");
    let missing = scratch_file("missing");
    let out = run(SOLVE, &["--fast", "--table", &missing, "R"], "");
    assert_eq!(out.status.code(), Some(2));
    let out = solve_fast_on_h0(&[&warmup[..], &["R", "X"]].concat());
    assert_eq!(out.status.code(), Some(2));
}

/// `solve` and `bench` read a line of 54 stickers as that cube (what the web
/// page shows for a random cube), not as 54 moves: the stickers of the cube
/// after R are solved by R', in the face letters or any six symbols. Such a
/// line that is not a cube is unusable input, and so is junk, with messages
/// that say which.
#[test]
fn sticker_strings_are_cubes() {
    let table = h0();
    let after_r = "UUFUUFUUFRRRRRRRRRFFDFFDFFDDDBDDBDDBLLLLLLLLLUBBUBBUBB";
    let colours = "wwgwwgwwg rrrrrrrrr ggyggyggy yybyybyyb ooooooooo wbbwbbwbb";
    let input = format!("{after_r}\nR\n{colours}\n");
    let out = ok(&solve(&[], &input));
    let solved: Vec<&str> = out.lines().filter(|l| l.starts_with("solved ")).collect();
    assert_eq!(solved.len(), 3, "{out}");
    for line in &solved {
        // `solved <index> <length> <nodes> <seconds> <moves>`
        let fields: Vec<&str> = line.split(' ').collect();
        assert_eq!((fields[2], &fields[5..]), ("1", &["R'"][..]), "{out}");
    }
    let out = ok(&solve_fast_on_h0(&[after_r]));
    assert!(out.contains("\nsolution R'\n"), "{out}");
    assert!(
        out.contains("length   1 moves (optimal, verified)"),
        "{out}"
    );
    let out = ok(&solve(&["--all-optimal"], after_r));
    assert!(out.contains("\nsolution 0 1 R'\n"), "{out}");
    let file = scratch_file("stickers.txt");
    std::fs::write(&file, format!("{after_r}\n")).unwrap();
    let out = ok(&run(BENCH, &["batch", "-t", "2", table, &file], ""));
    assert!(
        out.contains("cubes 1 ") && out.contains("lengths 1:1"),
        "{out}"
    );
    // One corner twisted: 54 stickers, but not a cube.
    let twisted = "UUUUUUUURFRRRRRRRRFFUFFFFFFDDDDDDDDDLLLLLLLLLBBBBBBBBB";
    for (args, input) in [
        (vec![table], format!("R\n{twisted}\n")),
        (vec!["--fast", "--table", table, twisted], String::new()),
    ] {
        let out = run(SOLVE, &args, &input);
        check_refused(&out, "invalid stickers: ");
        assert!(!text(&out.stdout).contains("solved 1"));
    }
    let out = run(SOLVE, &[table], "R\nhello\n");
    check_refused(&out, "line 2: invalid scramble: \"hello\"");
}

/// Input without a scramble fails before a table is opened (the path of none
/// shows that).
#[test]
fn solve_requires_explicit_input() {
    let missing = scratch_file("not-a-table");
    for args in [&["--fast", "--table", &missing][..], &["--table", &missing]] {
        for input in ["", " \n\t\n"] {
            let out = run(SOLVE, args, input);
            check_refused(&out, "no scramble");
            assert_eq!(text(&out.stdout), "");
        }
    }
    let neither = format!("cannot open table: {missing}: ");
    for args in [&[&missing[..], "R"][..], &["--fast", &missing, "R"]] {
        check_refused(&run(SOLVE, args, ""), &neither);
    }
    let out = run(SOLVE, &["--table", &missing, "--warmup", "U"], "R\n");
    check_refused(&out, "--warmup requires SCRAMBLE");
    let out = run(SOLVE, &["--fast", "--table", &missing], "R\nU\n");
    check_refused(&out, "exactly one scramble");
    assert_eq!(text(&out.stdout), "");
}

#[test]
fn solve_fast_stdin_without_warmup() {
    let args = ["--fast", "--table", h0(), "-t", "2", "--json"];
    let out = run(SOLVE, &args, "\nR U R' U'\n\n");
    let report = json(&out);
    assert_eq!(report["scramble"], "R U R' U'");
    assert_eq!(report["length"], 4);
    // With no default warm-up even h0 can solve an explicit argument quickly.
    let out = run(SOLVE, &[&args[..], &["R"]].concat(), "");
    let report = json(&out);
    assert_eq!(report["length"], 1);
}

#[test]
fn solve_json_env_and_logging() {
    let env = [("EGG_SOLVER_TABLE", h0()), ("EGG_SOLVER_PREFAULT", "0")];
    let args = ["--json", "-t", "2", "-v"];
    let out = run_env(SOLVE, &args, SCRAMBLES, &env);
    let lines = json_lines(&out);
    assert_eq!(lines.len(), 5);
    for line in &lines[..4] {
        assert_eq!(line["type"], "solved");
        assert_eq!(line["ok"], true);
        let moves = line["moves"].as_str().unwrap();
        let length = line["length"].as_u64().unwrap();
        assert_eq!(moves.split_whitespace().count() as u64, length, "{line}");
        assert!(line["nodes"].is_u64() && line["seconds"].is_f64(), "{line}");
    }
    assert_eq!(lines[4]["type"], "total");
    assert_eq!(lines[4]["cubes"], 4);
    assert_eq!(lines[4]["threads"], 2);
    let log = text(&out.stderr);
    assert!(log.contains("h0 base 8"), "{log}");
    assert!(log.contains("2 threads, 24 lanes per thread"), "{log}");
}

/// Removes a shared memory test's segment on drop.
#[cfg(target_os = "linux")]
struct Segment<'a>(&'a [(&'a str, &'a str)]);
#[cfg(target_os = "linux")]
impl Drop for Segment<'_> {
    fn drop(&mut self) {
        let _ = run_env(SOLVE, &["--shm-remove", h0()], "", self.0);
    }
}

/// `solve --shm-load` makes a table's shared memory segment, later runs
/// attach it (`--shm`, and `auto` loads), explicit copy loads do not, and
/// `--shm-remove` removes it. (With a key of its own and never 1 GiB pages;
/// the segment is removed at the end, also when the test fails.)
#[test]
#[cfg(target_os = "linux")]
fn solve_shared_memory() {
    let table = h0();
    let key = shm_key(1);
    let env = [
        ("EGG_SOLVER_SHM_KEY", key.as_str()),
        ("EGG_SOLVER_SHM_PAGES", "2m,4k"),
    ];
    let segment = Segment(&env);
    // (One left by a crashed earlier run of this process id.)
    drop(run_env(SOLVE, &["--shm-remove", table], "", &env));
    let made = run_env(SOLVE, &["--shm-load", table], "", &env);
    let stdout = ok(&made);
    assert!(
        stdout.starts_with(&format!("segment {key} shmid "))
            && stdout.contains(": h0 base 8, 0.03 GiB on ")
            && stdout.contains(&format!(" pages, loaded from {table} in ")),
        "{stdout}"
    );
    if stdout.contains("on 4 KiB pages") {
        // (2 MiB pages were allowed: why they were not had, and a warning.)
        let log = text(&made.stderr);
        assert!(
            log.contains("is on 4 KiB pages") && log.contains("2 MiB pages: "),
            "{log}"
        );
    }
    let again = ok(&run_env(SOLVE, &["--shm-load", table], "", &env));
    assert!(
        again.contains(&format!("already loaded (from {table} by process ")),
        "{again}"
    );
    for load in ["--shm", "--load=auto"] {
        let args = [table, "-t", "2", "-c", "1", "-v", load];
        let out = run_env(SOLVE, &args, SCRAMBLES, &env);
        check_solve_output(&ok(&out), 4, "2", "24", "1");
        let log = text(&out.stderr);
        assert!(
            log.contains(&format!("shared memory segment {key} (shmid "))
                && log.contains("attached (created by process "),
            "{log}"
        );
    }
    // With the segment there, no memory is needed (no copy).
    let low = [
        ("EGG_SOLVER_SHM_KEY", key.as_str()),
        ("EGG_SOLVER_PREFLIGHT_LIMIT", "1000000"),
    ];
    let out = run_env(SOLVE, &[table, "-t", "2", "-c", "1"], SCRAMBLES, &low);
    check_solve_output(&ok(&out), 4, "2", "24", "1");
    let args = [table, "-t", "2", "-c", "1", "-v", "--load", "copy"];
    let out = run_env(SOLVE, &args, SCRAMBLES, &env);
    check_solve_output(&ok(&out), 4, "2", "24", "1");
    assert!(!text(&out.stderr).contains("shared memory segment"));
    let removed = ok(&run_env(SOLVE, &["--shm-remove", table], "", &env));
    assert!(
        removed.starts_with(&format!("removed segment {key} shmid "))
            && removed.contains(": h0 base 8, checksum "),
        "{removed}"
    );
    let none = ok(&run_env(SOLVE, &["--shm-remove", table], "", &env));
    assert_eq!(none.trim(), format!("no segment {key} for {table}"));
    drop(segment);
}

/// A new segment's fallbacks: without the permission for huge pages
/// (simulated), 4 KiB pages with a warning; without the memory for 4 KiB
/// pages, refused before anything is made. (Its own key; removed at the
/// end, also when the test fails.)
#[test]
#[cfg(target_os = "linux")]
fn solve_shared_memory_fallbacks() {
    let table = h0();
    let key = shm_key(2);
    let env = [("EGG_SOLVER_SHM_KEY", key.as_str())];
    let segment = Segment(&env);
    // A new segment on 4 KiB pages without the memory for it: refused
    // before anything is made (exit 2), as a copy would be.
    let low = [
        ("EGG_SOLVER_SHM_KEY", key.as_str()),
        ("EGG_SOLVER_SHM_PAGES", "4k"),
        ("EGG_SOLVER_PREFLIGHT_LIMIT", "1000000"),
    ];
    let refused = run_env(SOLVE, &["--shm-load", table], "", &low);
    let log = text(&refused.stderr);
    assert_eq!(refused.status.code(), Some(2), "{log}");
    assert!(
        log.contains("not enough memory for shared memory segment of table")
            && log.contains("on 4 KiB pages"),
        "{log}"
    );
    let none = ok(&run_env(SOLVE, &["--shm-remove", table], "", &env));
    assert_eq!(none.trim(), format!("no segment {key} for {table}"));
    // Without the permission for huge pages (simulated: the kernel is not
    // asked), 1 GiB and then 2 MiB pages are skipped with how to get it,
    // and the segment gets 4 KiB pages, with a warning.
    let denied = [
        ("EGG_SOLVER_SHM_KEY", key.as_str()),
        ("EGG_SOLVER_SHM_DENY_HUGE", "1"),
        ("EGG_SOLVER_SHM_PAGES", "1g,2m,4k"),
    ];
    let made = run_env(SOLVE, &["--shm-load", table], "", &denied);
    assert!(ok(&made).contains(" 0.03 GiB on 4 KiB pages, loaded from "));
    let log = text(&made.stderr);
    let gib =
        log.find("1 GiB pages: no permission: huge pages require the group vm.hugetlb_shm_group");
    let mib = log.find("2 MiB pages: no permission: ");
    assert!(gib.is_some() && mib > gib, "{log}");
    assert!(log.contains("or CAP_IPC_LOCK; allow group "), "{log}");
    assert!(
        log.contains(&format!("shared memory segment {key} is on 4 KiB pages")),
        "{log}"
    );
    drop(segment);
}

#[test]
fn bench_legacy_stream_forms() {
    let table = h0();
    for (args, mode) in [
        (vec![table, "stream", "0.1", "0.5", "2", "4"], ""),
        (
            vec![table, "stream", "0.1", "0.5", "2", "4", "7", "share"],
            " share 0",
        ),
        (
            vec![table, "stream", "0.1", "0.5", "2", "4", "7", "share:1"],
            " share 1",
        ),
    ] {
        let out = run(BENCH, &args, "");
        let first = format!("threads 2 lanes 4 window 0.5s{mode}");
        let patterns = [
            &first,
            "nodes/cube # lookups/cube #",
            "lengths *",
            "throughput #",
        ];
        check_lines(&ok(&out), &patterns);
        assert!(text(&out.stderr).starts_with("table h0 base 8 loaded in "));
    }
}

/// (Not `random:N:SEED` sets: a random state takes minutes on h0. Their
/// parsing is in bench's unit tests; verify.sh runs them on h11.)
#[test]
fn bench_legacy_batch_forms() {
    let table = h0();
    let file = scrambles_file();
    for (args, cubes, mode) in [
        (vec![table, file, "4", "2", "4"], "4", ""),
        (vec![table, file, "3", "2", "4"], "3", ""),
        (vec![table, file, "4", "2", "4", "share"], "4", " share 0"),
        (vec![table, file, "4", "2", "4", "share:1"], "4", " share 1"),
    ] {
        let out = run(BENCH, &args, "");
        let first = format!("cubes {cubes} threads 2 lanes 4 time #s{mode}");
        let patterns = [
            &first,
            "solves/sec #",
            "nodes/cube # lookups/cube #",
            "lengths *",
            "solve time max #s p50 #s",
        ];
        check_lines(&ok(&out), &patterns);
    }
}

/// The subcommand forms give what the legacy forms give (the counts are
/// deterministic), and `--json` the same numbers.
#[test]
fn bench_subcommands_match_legacy() {
    let table = h0();
    let file = scrambles_file();
    let counts = |out: &str| -> Vec<String> {
        out.lines()
            .filter(|l| l.starts_with("nodes/cube") || l.starts_with("lengths"))
            .map(String::from)
            .collect()
    };
    let legacy = ok(&run(BENCH, &[table, file, "4", "2", "4"], ""));
    let args = [
        "batch",
        table,
        file,
        "-n",
        "4",
        "--threads",
        "2",
        "--lanes",
        "4",
    ];
    let new = ok(&run(BENCH, &args, ""));
    assert_eq!(counts(&legacy).len(), 2);
    assert_eq!(counts(&legacy), counts(&new));
    let args = ["batch", table, file, "-t", "2", "-l", "4", "--json"];
    let report = json(&run(BENCH, &args, ""));
    assert_eq!(report["type"], "batch");
    assert_eq!(report["cubes"], 4);
    let nodes = format!("{:.0}", report["nodes_per_cube"].as_f64().unwrap());
    assert!(counts(&legacy)[0].starts_with(&format!("nodes/cube {nodes} ")));
    let mut lengths: Vec<(u64, u64)> = report["lengths"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(length, count)| (length.parse().unwrap(), count.as_u64().unwrap()))
        .collect();
    lengths.sort_unstable();
    let lengths: Vec<String> = lengths.iter().map(|(l, c)| format!("{l}:{c}")).collect();
    assert_eq!(counts(&legacy)[1], format!("lengths {}", lengths.join(" ")));
    let args = [table, "stream", "0", "0.3", "2", "4", "--json"];
    let report = json(&run(BENCH, &args, ""));
    assert_eq!(report["type"], "stream");
    assert_eq!(report["window"], 0.3);
    assert!(report["share"].is_null());
}

#[test]
fn egg_solver_legacy_form() {
    let out = run(EGG_SOLVER, &[h0()], "R U R' U'\nnonsense\n");
    let stdout = ok(&out);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 2, "{stdout}");
    // `<solution> (<length>) <seconds>s nodes <nodes>`
    let words: Vec<&str> = lines[0].split(' ').collect();
    assert_eq!(words.len(), 8, "{stdout}");
    assert!(matches(&words[4..].join(" "), "(4) #s nodes #"), "{stdout}");
    assert_eq!(lines[1], "invalid scramble");
}

#[test]
fn gen_legacy_forms() {
    let table = h0();
    // README: `gen <k> auto <out>`.
    let auto = scratch_file("h0-auto");
    let out = run(GEN, &["0", "auto", &auto, "-t", "4"], "");
    ok(&out);
    let auto_base = egg_solver::tables::default_base(0);
    let log = text(&out.stderr);
    let head = format!("[gen] h0 base {auto_base}: 0.03 GiB, 4 threads\n");
    assert!(log.starts_with(&head), "{log}");
    let tail = format!("\nh0 base {auto_base} distribution [");
    assert!(log.contains(&tail), "{log}");
    let checked = ok(&run(GEN, &["check", table], ""));
    let lines: Vec<&str> = checked.lines().collect();
    assert_eq!(lines.len(), 3, "{checked}");
    assert_eq!(lines[0], format!("{table}: h0 base 8"));
    assert!(lines[1].starts_with("distribution ["), "{checked}");
    assert_eq!(lines[2], "ok");
    let report = json(&run(GEN, &["check", table, "--json"], ""));
    assert_eq!(report["ok"], true);
    assert_eq!(report["checksum"], report["trailer_checksum"]);
    let distribution: Vec<u64> = report["distribution"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x.as_u64().unwrap())
        .collect();
    assert_eq!(format!("distribution {distribution:?}"), lines[1]);
    // derive (h0 from h0: a copy), compare.
    let derived = scratch_file("h0-derived");
    let out = run(GEN, &["derive", table, "0", &derived], "");
    ok(&out);
    assert!(text(&out.stderr).starts_with("h0 base 8 derived in "));
    let compared = ok(&run(GEN, &["compare", table, &derived], ""));
    let lines: Vec<&str> = compared.lines().collect();
    let head = format!("{table} (h0 base 8) vs {derived} (h0 base 8): Diff {{");
    assert!(lines[0].starts_with(&head), "{compared}");
    assert_eq!(lines[1..], ["same"]);
    // stamp: the table without its trailer gets it back.
    let mut bytes = std::fs::read(table).unwrap();
    let data_len = bytes.len() - 4096;
    let bare = scratch_file("h0-bare");
    let trailer = bytes.split_off(data_len);
    std::fs::write(&bare, [&bytes[..], &[0; 4096]].concat()).unwrap();
    let stamped = ok(&run(GEN, &["stamp", &bare, "0", "8"], ""));
    let head = format!("stamped {bare}: h0 base 8, checksum ");
    assert!(stamped.starts_with(&head), "{stamped}");
    assert_eq!(std::fs::read(&bare).unwrap(), std::fs::read(table).unwrap());
    // Damaged data fails the check (status 1).
    bytes[1000] ^= 0x55;
    let damaged = scratch_file("h0-damaged");
    std::fs::write(&damaged, [bytes, trailer].concat()).unwrap();
    let out = run(GEN, &["check", &damaged], "");
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out.stdout).contains("MISMATCH checksum"));
}

/// The checks before a run (disk, memory), with every measured amount cut
/// to 1 MB (`EGG_SOLVER_PREFLIGHT_LIMIT`, for tests): exit 2 with the numbers
/// before any work, nothing written; `--force` skips them.
#[test]
fn preflight_failures() {
    let table = h0();
    let limit = [("EGG_SOLVER_PREFLIGHT_LIMIT", "1000000")];
    let out = scratch_file("h0-preflight");
    let failed = run_env(GEN, &["0", "8", &out, "-t", "2"], "", &limit);
    assert_eq!(failed.status.code(), Some(2));
    let message = text(&failed.stderr);
    assert!(message.starts_with("gen: "), "{message}");
    assert!(
        message.contains(" for h0: 0.0 GiB needed (+ 0.1 GiB margin), "),
        "{message}"
    );
    assert!(message.contains("--force"), "{message}");
    assert!(!Path::new(&out).exists());
    let failed = run_env(GEN, &["derive", table, "0", &out], "", &limit);
    assert_eq!(failed.status.code(), Some(2), "{}", text(&failed.stderr));
    let forced = run_env(GEN, &["0", "8", &out, "-t", "2", "--force"], "", &limit);
    ok(&forced);
    // A missing folder fails at once too.
    let nowhere = scratch_file("no-such-folder/h0");
    let failed = run(GEN, &["0", "8", &nowhere], "");
    assert_eq!(failed.status.code(), Some(2));
    assert!(
        text(&failed.stderr).contains(": folder "),
        "{}",
        text(&failed.stderr)
    );
    // solve: copying the table into memory needs its size in memory.
    let args = [table, "--load", "copy", "-t", "2"];
    let failed = run_env(SOLVE, &args, "R U\n", &limit);
    assert_eq!(failed.status.code(), Some(2));
    let message = text(&failed.stderr);
    assert!(
        message.contains("not enough memory for copying table "),
        "{message}"
    );
    assert!(message.contains("hugetlbfs"), "{message}");
    // (Mapped: no copy, no check.)
    let args = [table, "--load", "map", "-t", "2"];
    ok(&run_env(SOLVE, &args, "R U\n", &limit));
}

#[test]
fn help_version_and_completions() {
    for binary in [SOLVE, BENCH, GEN, EGG_SOLVER] {
        let help = ok(&run(binary, &["--help"], ""));
        assert!(help.contains("Usage:"), "{help}");
        let version = ok(&run(binary, &["--version"], ""));
        assert!(version.ends_with(concat!(" ", env!("CARGO_PKG_VERSION"), "\n")));
        for shell in ["bash", "zsh", "fish"] {
            let script = ok(&run(binary, &["--completions", shell], ""));
            assert!(script.len() > 100, "{script}");
        }
    }
    let help = ok(&run(GEN, &["--help"], ""));
    for command in ["generate", "stamp", "check", "derive", "compare"] {
        assert!(help.contains(command), "{help}");
    }
    let help = ok(&run(BENCH, &["--help"], ""));
    for command in ["stream", "batch", "tune", "bench <table> stream [warmup]"] {
        assert!(help.contains(command), "{help}");
    }
}

#[test]
fn exit_statuses() {
    let table = h0();
    let status = |binary: &str, args: &[&str], stdin: &str| run(binary, args, stdin).status.code();
    let missing = scratch_file("missing");
    // Usage errors and unusable input: 2.
    assert_eq!(status(SOLVE, &[], ""), Some(2));
    assert_eq!(status(SOLVE, &[table, "-t", "x"], ""), Some(2));
    assert_eq!(status(SOLVE, &[table, "-t", "0"], ""), Some(2));
    assert_eq!(status(SOLVE, &[table], "R U X\n"), Some(2));
    assert_eq!(status(SOLVE, &[&missing], "R U\n"), Some(2));
    let bad_load = run_env(SOLVE, &[table], "R U\n", &[("EGG_SOLVER_LOAD", "fast")]);
    assert_eq!(bad_load.status.code(), Some(2));
    assert_eq!(status(BENCH, &[table, "random:x"], ""), Some(2));
    assert_eq!(status(BENCH, &[table, "stream", "x"], ""), Some(2));
    assert_eq!(status(GEN, &["12", "auto", &missing], ""), Some(2));
    assert_eq!(status(GEN, &["1", "auto", &missing, "--dfs"], ""), Some(2));
    assert_eq!(status(GEN, &["5", "auto", &missing, "0:8:x"], ""), Some(2));
    assert_eq!(status(GEN, &["stamp", table, "0", "13"], ""), Some(2));
    assert_eq!(status(BENCH, &[&missing, "stream", "0", "1"], ""), Some(2));
    let out = run(SOLVE, &["--table", &missing], "R U\n");
    let message = format!("solve: cannot open table: {missing}: No such file");
    assert!(
        text(&out.stderr).starts_with(&message),
        "{}",
        text(&out.stderr)
    );
    // Other errors and failed checks: 1.
    assert_eq!(status(GEN, &["check", &missing], ""), Some(1));
    assert_eq!(status(BENCH, &[table, &missing], ""), Some(1));
}

/// Existing settings work, and modern settings take precedence.
#[test]
fn previous_environment_names_remain_fallbacks() {
    let legacy = run_env(
        SOLVE,
        &["-c", "1"],
        "R U\n",
        &[("CUBEOPT_TABLE", h0()), ("CUBEOPT_THREADS", "2")],
    );
    assert!(ok(&legacy).contains("threads 2"));
    let modern = run_env(
        SOLVE,
        &["-c", "1"],
        "R U\n",
        &[
            ("CUBEOPT_TABLE", "missing"),
            ("CUBEOPT_THREADS", "invalid"),
            ("EGG_SOLVER_TABLE", h0()),
            ("EGG_SOLVER_THREADS", "1"),
        ],
    );
    assert!(ok(&modern).contains("threads 1"));
}

/// The data of a table file and the text of its trailer.
fn split_trailer(file: &[u8]) -> (&[u8], String) {
    let (data, trailer) = file.split_at(file.len() - 4096);
    (data, text(trailer).trim_end_matches('\0').to_string())
}

/// An h0 of `metric` made by `gen 0 auto <more>`, whose log and trailer name
/// the metric (`layout`); `check` takes it, and `stamp` gives it its trailer
/// back.
fn metric_table(metric: Metric, layout: &str, more: &[&str]) -> String {
    let path = scratch_file(&format!("h0-{metric}"));
    let of_metric = ["--metric", metric.name()];
    let args = ["0", "auto", &path, "-t", "4"];
    let out = run(GEN, &[&args, more, &of_metric].concat(), "");
    ok(&out);
    let base = default_base_metric(0, metric);
    let log = text(&out.stderr);
    let head = format!("[gen] h0 base {base} {metric}: 0.03 GiB, 4 threads\n");
    assert!(log.starts_with(&head), "{log}");
    let bytes = std::fs::read(&path).unwrap();
    let (data, trailer) = split_trailer(&bytes);
    assert!(
        trailer.contains(&format!("\nlayout {layout}\n")),
        "{trailer}"
    );
    let checked = ok(&run(GEN, &["check", &path], ""));
    let head = format!("{path}: h0 base {base} {metric}\n");
    assert!(checked.starts_with(&head), "{checked}");
    let stripped = scratch_file(&format!("h0-{metric}-stripped"));
    std::fs::write(&stripped, [data, &[0; 4096]].concat()).unwrap();
    let args = ["stamp", &stripped, "0", &base.to_string()];
    ok(&run(GEN, &[&args, &of_metric[..]].concat(), ""));
    assert_eq!(std::fs::read(&stripped).unwrap(), bytes);
    path
}

/// `solve --table <table> --metric <metric> -t 2 <more>` on `cubes`.
fn solve_in(metric: Metric, table: &str, more: &[&str], cubes: &str) -> Output {
    let args = ["--table", table, "--metric", metric.name(), "-t", "2"];
    run(SOLVE, &[&args, more].concat(), cubes)
}

/// Check that `solve` in `metric` on `cubes` (each on all threads or in a
/// batch: `concurrency`) gives `solutions`, each with its length marked at
/// its end: `U2 (1a)`.
fn check_solutions(
    metric: Metric,
    table: &str,
    concurrency: &str,
    cubes: &str,
    solutions: &[&str],
) {
    let output = ok(&solve_in(metric, table, &["-c", concurrency], cubes));
    let mut rows: Vec<&str> = output.lines().collect();
    let end = format!(" concurrency {concurrency} metric {metric}");
    assert!(
        rows.pop().is_some_and(|total| total.ends_with(&end)),
        "{output}"
    );
    rows.sort_unstable();
    assert_eq!(rows.len(), solutions.len(), "{output}");
    for (i, (row, solution)) in rows.iter().zip(solutions).enumerate() {
        assert!(row.starts_with(&format!("solved {i} ")), "{row}");
        assert!(row.ends_with(&format!(" {solution}")), "{row}");
        let length = row.split(' ').nth(2).unwrap();
        let mark = format!("({length}{})", metric.suffix());
        assert!(row.ends_with(&mark), "{row}");
    }
}

/// The lengths of the solutions of `SCRAMBLES` in `solve`'s output.
fn lengths_of(output: &str) -> Vec<usize> {
    let mut lengths = vec![0; 4];
    for line in output.lines().filter(|line| line.starts_with("solved ")) {
        let words: Vec<&str> = line.split(' ').collect();
        let index: usize = words[1].parse().unwrap();
        assert_eq!(lengths[index], 0, "cube {index} solved twice");
        lengths[index] = words[2].parse().unwrap();
    }
    assert!(!lengths.contains(&0), "{output}");
    lengths
}

/// `--metric qtm`: `gen` makes a QTM table, `solve` solves in QTM on HTM and
/// QTM tables with the same lengths (`(Nq)` after each solution, `metric qtm`
/// in the summary and in JSON), and an HTM solve refuses a QTM table.
#[test]
fn qtm_metric() {
    let qtm = Metric::Qtm;
    let table = metric_table(qtm, "h48-qtm", &[]);
    let mut lengths = Vec::new();
    for table in [h0(), &table] {
        let output = ok(&solve_in(qtm, table, &[], SCRAMBLES));
        let rows: Vec<&str> = output.lines().collect();
        assert_eq!(rows.len(), 5, "{output}");
        for line in &rows[..4] {
            assert!(matches(line, "solved # # # # *"), "{line}");
            let words: Vec<&str> = line.split(' ').collect();
            let length: usize = words[2].parse().unwrap();
            let (moves, mark) = words[5..].split_at(words.len() - 6);
            assert_eq!(mark, [format!("({length}q)").as_str()], "{line}");
            let costs = moves.iter().map(|m| if m.ends_with('2') { 2 } else { 1 });
            assert_eq!(costs.sum::<usize>(), length, "{line}");
        }
        assert!(rows[4].ends_with(" concurrency 0 metric qtm"), "{output}");
        lengths.push(lengths_of(&output));
    }
    assert_eq!(lengths[0], lengths[1]);
    assert_eq!(lengths[0][0], 4, "R U R' U' is 4q");
    // JSON, --fast.
    let report = json(&solve_in(qtm, &table, &["--fast", "--json", "U2"], ""));
    assert_eq!(report["metric"], "qtm");
    assert_eq!(report["length"], 2);
    assert!(ok(&solve_fast_on_h0(&["U2"])).contains("length   1 moves"));
    // An HTM solve on the QTM table: refused, with a hint.
    let out = run(SOLVE, &["--table", &table, "-t", "2"], SCRAMBLES);
    check_refused(&out, "use --metric qtm");
}

/// `--metric atm`: `gen` makes an ATM table, `solve` solves in ATM on it with
/// the lengths marked (`(Na)`, `metric atm` in the summary and in JSON), lists
/// solutions, and refuses tables that cannot bound an ATM search; an HTM solve
/// takes the ATM table, but not the dense one that `gen` makes by default.
#[test]
fn atm_metric() {
    let atm = Metric::Atm;
    let table = metric_table(atm, "h48-atm", &["--codes", "min"]);
    // Solves: batch, on one cube at a time, --fast, JSON.
    let cubes = "U D' R2 L\nR L U2 D F\nU2\n";
    let solutions = ["R2 L' U' D (2a)", "F' U2 D' R' L' (3a)", "U2 (1a)"];
    for concurrency in ["0", "1"] {
        check_solutions(atm, &table, concurrency, cubes, &solutions);
    }
    let output = ok(&solve_in(atm, &table, &["--fast", "U D'"], ""));
    let length = "\nlength   1a (axial-turn metric; optimal, verified)\n";
    assert!(output.contains(length), "{output}");
    let report = json(&solve_in(atm, &table, &["--fast", "--json", "U D'"], ""));
    assert_eq!(report["metric"], "atm");
    assert_eq!(report["length"], 1);
    // Lists.
    let out = solve_in(atm, &table, &["--max-length", "2"], "U2 D2 R2 L2\n");
    let (list, total) = parse_lists(&ok(&out), 1);
    assert_eq!(list[0].head[2..5], ["2", "2", "2"]);
    assert!(total.ends_with(" metric atm"), "{total}");
    let out = solve_in(atm, &table, &["--max-length", "21"], "U\n");
    assert_eq!(out.status.code(), Some(2));
    // Tables of other metrics.
    check_refused(&solve_in(atm, h0(), &[], cubes), "use --metric htm");
    for metric in [Metric::Htm, Metric::Qtm] {
        let lengths = |table: &str| lengths_of(&ok(&solve_in(metric, table, &[], SCRAMBLES)));
        assert_eq!(lengths(&table), lengths(h0()));
    }
    // Without --codes: the dense layout, for ATM solves alone.
    let dense = scratch_file("h0-atm-dense");
    let args = ["0", "auto", &dense, "-t", "4", "--metric", "atm"];
    ok(&run(GEN, &args, ""));
    let bytes = std::fs::read(&dense).unwrap();
    let (_, trailer) = split_trailer(&bytes);
    assert!(
        trailer.contains("\nlayout h48-atm-dense-halves\n"),
        "{trailer}"
    );
    let checked = ok(&run(GEN, &["check", &dense], ""));
    let base = default_base_metric(0, atm);
    let head = format!("{dense}: h0 base {base} atm dense\n");
    assert!(checked.starts_with(&head), "{checked}");
    check_solutions(atm, &dense, "1", cubes, &solutions);
    for metric in [Metric::Htm, Metric::Qtm, Metric::Cw] {
        check_refused(&solve_in(metric, &dense, &[], cubes), "use --metric atm");
    }
    let out = run(GEN, &["derive", &dense, "0", &scratch_file("refused")], "");
    assert_eq!(out.status.code(), Some(2));
}

/// `--metric stm`: `gen` makes an STM table, `solve` solves in STM on it and on
/// an ATM one with slices written as such (as many moves as the length), also
/// their face turns in JSON, lists solutions, and refuses an HTM table; an HTM
/// solve takes the STM table, but not the dense one.
#[test]
fn stm_metric() {
    let stm = Metric::Stm;
    let table = metric_table(stm, "h48-stm", &["--codes", "min"]);
    let dense = scratch_file("h0-stm-dense");
    let args = ["0", "auto", &dense, "-t", "4", "--metric", "stm"];
    ok(&run(GEN, &args, ""));
    let checked = ok(&run(GEN, &["check", &dense], ""));
    assert!(checked.contains(" stm dense\n"), "{checked}");
    let cubes = "M\nR L' U\nM U R2 E F\n";
    let solutions = ["M' (1s)", "U' M' (2s)", "F' E' R2 U' M' (5s)"];
    for table in [&table, &dense] {
        for concurrency in ["0", "1"] {
            check_solutions(stm, table, concurrency, cubes, &solutions);
        }
    }
    // The solutions solve the scrambles as they are written.
    let output = ok(&solve_in(stm, &dense, &[], SCRAMBLES));
    let lengths = lengths_of(&output);
    for line in output.lines().filter(|line| line.starts_with("solved ")) {
        let words: Vec<&str> = line.split(' ').collect();
        let index: usize = words[1].parse().unwrap();
        let moves = &words[5..words.len() - 1];
        assert_eq!(moves.len(), lengths[index], "{line}");
        let mut scrambles = SCRAMBLES.lines().filter(|line| !line.is_empty());
        let scramble = scrambles.nth(index).unwrap();
        let cube = egg_solver::cubie::parse_cube(&format!("{scramble} {}", moves.join(" ")));
        assert_eq!(
            cube.unwrap(),
            egg_solver::cubie::CubieCube::SOLVED,
            "{line}"
        );
    }
    // JSON, --fast, lists.
    let output = ok(&solve_in(stm, &table, &["--fast", "M2 U"], ""));
    let turns = "\nsolution U' M2\nturns    U' R2 L2\nlength   2s (slice-turn metric; ";
    assert!(output.contains(turns), "{output}");
    let report = json(&solve_in(stm, &table, &["--fast", "--json", "M"], ""));
    assert_eq!(report["metric"], "stm");
    assert_eq!(
        (&report["solution"], &report["turns"]),
        (&"M'".into(), &"R' L".into())
    );
    let out = solve_in(stm, &dense, &["--max-length", "2"], "M2 E2\n");
    let (list, total) = parse_lists(&ok(&out), 1);
    assert_eq!(list[0].head[2..5], ["2", "2", "2"]);
    assert!(total.ends_with(" metric stm"), "{total}");
    // Tables of other metrics.
    check_refused(&solve_in(stm, h0(), &[], cubes), "use --metric htm");
    assert_eq!(
        lengths_of(&ok(&solve_in(Metric::Htm, &table, &[], SCRAMBLES))),
        lengths_of(&ok(&solve_in(Metric::Htm, h0(), &[], SCRAMBLES)))
    );
    for metric in [Metric::Htm, Metric::Atm] {
        check_refused(&solve_in(metric, &dense, &[], cubes), "use --metric stm");
    }
}

/// `--metric cw`: `gen` makes a CW table (also of a base above 12), `solve`
/// solves with clockwise quarter turns on it and on an HTM table, with the
/// lengths marked (`(Nc)`, `metric cw`), lists solutions, and refuses the CW
/// table for the other metrics.
#[test]
fn cw_metric() {
    let cw = Metric::Cw;
    let table = metric_table(cw, "h48-cw", &[]);
    // (Bases above 12 only for CW, and no derived tables.)
    let refused = scratch_file("h0-cw-refused");
    for args in [
        &["0", "13", &refused][..],
        &["0", "13", &refused, "--metric", "qtm"],
        &["0", "17", &refused, "--metric", "cw"],
        &["0", "6", &refused, "--metric", "cw", "0:6:/dev/null"],
    ] {
        assert_eq!(run(GEN, args, "").status.code(), Some(2), "{args:?}");
    }
    assert!(!Path::new(&refused).exists());
    let cubes = "U D' R2\nR' F' U2\nU\n";
    let solutions = ["R R U U U D (6c)", "U U F R (4c)", "U U U (3c)"];
    for (table, concurrency) in [(table.as_str(), "0"), (&table, "1"), (h0(), "1")] {
        check_solutions(cw, table, concurrency, cubes, &solutions);
    }
    let output = ok(&solve_in(cw, &table, &["--fast", "U D'"], ""));
    let length = "\nlength   4c (clockwise quarter turns only; optimal, verified)\n";
    assert!(output.contains(length), "{output}");
    let report = json(&solve_in(cw, &table, &["--fast", "--json", "U D'"], ""));
    assert_eq!(report["metric"], "cw");
    assert_eq!(report["length"], 4);
    // Lists.
    let out = solve_in(cw, &table, &["--max-length", "4"], "U2 D2\n");
    let (list, total) = parse_lists(&ok(&out), 1);
    assert_eq!(list[0].head[2..5], ["1", "4", "4"]);
    assert!(total.ends_with(" metric cw"), "{total}");
    let out = solve_in(cw, &table, &["--max-length", "61"], "U\n");
    assert_eq!(out.status.code(), Some(2));
    for metric in [Metric::Htm, Metric::Qtm, Metric::Atm] {
        check_refused(&solve_in(metric, &table, &[], cubes), "use --metric cw");
    }
}

/// The options of `solve` and `gen` for the generators U L and F R B, which
/// generate the whole cube group.
const TWO: [&str; 2] = ["--generators", "U L, F R B"];

/// The tables of `TWO` that `gen` makes, by metric.
fn two_generators_table(metric: &str) -> String {
    let path = scratch_file(&format!("two-{metric}"));
    let args = ["1", "auto", &path, "-t", "4", "--metric", metric];
    let out = run(GEN, &[&args, &TWO[..]].concat(), "");
    ok(&out);
    let log = text(&out.stderr);
    assert!(
        log.contains("(U L) of order 105, (F R B) of order 90"),
        "{log}"
    );
    assert!(log.contains("\ngenerated in "), "{log}");
    path
}

/// `--generators`: `gen` makes a table for them, which `gen check` takes, and
/// `solve` solves with them, in a batch and with `--fast`, as text and as JSON.
#[test]
fn generators() {
    let table = two_generators_table("qtm");
    // (Large enough for an h0, but no such table.)
    let stamp = run(GEN, &["stamp", &table, "0", "8"], "");
    let log = text(&stamp.stderr);
    assert_eq!(stamp.status.code(), Some(1), "{log}");
    assert!(
        log.contains("already has a trailer: generators U L, F R B"),
        "{log}"
    );
    let checked = ok(&run(GEN, &["check", &table], ""));
    assert!(
        checked.ends_with(" generators U L, F R B (qtm)\nok\n"),
        "{checked}"
    );
    let on_table = ["--table", &table, "--metric", "qtm", "-t", "2"];
    let solve =
        |more: &[&str], stdin: &str| run(SOLVE, &[&on_table, &TWO[..], more].concat(), stdin);
    // (With groups and counts in the scrambles, and without.)
    let cubes = "U L U L F R B\n(U L)3 (F R B)' U L\n\nU L B' R' F' U L U L\n";
    let solutions = [
        "(F R B)' (U L)2'",
        "(U L)' (F R B) (U L)3'",
        "(U L)2' (F R B) (U L)'",
    ];
    let lengths = [3, 5, 4];
    let output = ok(&solve(&[], cubes));
    let mut rows: Vec<&str> = output.lines().collect();
    let total = "total 3 cubes wall # wall/cube # nodes/cube # threads 2 lanes 8 concurrency 0 \
                 metric qtm";
    assert!(matches(rows.pop().unwrap(), total), "{output}");
    rows.sort_unstable();
    for (i, row) in rows.iter().enumerate() {
        let (length, solution) = (lengths[i], solutions[i]);
        let pattern = format!("solved {i} {length} # # {solution} ({length}q)");
        assert!(matches(row, &pattern), "{output}");
    }
    let mut lines = json_lines(&solve(&["--json"], cubes));
    assert_eq!(lines.pop().unwrap()["generators"], "U L, F R B");
    lines.sort_unstable_by_key(|line| line["index"].as_u64());
    for (i, line) in lines.iter().enumerate() {
        assert_eq!(line["moves"], solutions[i]);
        assert_eq!(line["length"], lengths[i]);
        assert_eq!(line["ok"], true);
    }
    assert_eq!(lines[0]["turns"], "B' R' F' L' U' L' U'");
    check_lines(
        &ok(&solve(&["--fast", "(U L)'"], "")),
        &[
            &format!("table    {table}"),
            "generators U L, F R B",
            "threads  2",
            "scramble (U L)'",
            "solution (U L)",
            "turns    U L",
            "length   1q (quarter-turn metric; optimal, verified)",
            "time     # ms   *",
        ],
    );
    let found = json(&solve(&["--fast", "--json", "--plus", "2", "(U L)'"], ""));
    assert_eq!(found["generators"], "U L, F R B");
    assert_eq!(found["max_length"], 3);
    assert_eq!(found["solutions"][0]["moves"], "(U L)");
    assert_eq!(found["solutions"][0]["turns"], "U L");
}

/// The three metrics on the moves of one generator, of order 105: an inverse
/// is one move in QTM and HTM, and 104 moves in CTM. So few positions need no
/// table.
#[test]
fn generators_of_a_small_group() {
    let solve = |metric: &str, scramble: &str| {
        let one = [
            "--fast",
            "--json",
            "--generators",
            "U L",
            "--metric",
            metric,
        ];
        json(&run(SOLVE, &[&one, &[scramble][..]].concat(), ""))
    };
    for (metric, scramble, solution, length) in [
        ("ctm", "U L", "(U L)104", 104),
        ("cw", "(U L)'", "(U L)", 1),
        ("qtm", "U L", "(U L)'", 1),
        ("qtm", "(U L)10", "(U L)10'", 10),
        ("htm", "(U L)10", "(U L)10'", 1),
        ("htm", "(U L)105", "", 0),
    ] {
        let found = solve(metric, scramble);
        assert_eq!(found["solution"], solution, "{metric} {scramble}");
        assert_eq!(found["length"], length, "{metric} {scramble}");
        assert_eq!(found["table"], Value::Null);
    }
    let two = ["--generators", "U2, R2", "--metric", "qtm", "--all-optimal"];
    let output = ok(&run(SOLVE, &two, "U2 R2 U2 R2 U2 R2\nU2\n"));
    let (lists, _) = parse_lists(&output, 2);
    let text = |length: usize, moves: &str| (length, moves.to_string());
    let three_each = ["U2 R2 U2 R2 U2 R2", "R2 U2 R2 U2 R2 U2"].map(|moves| text(6, moves));
    assert_eq!(listed(&lists), [&three_each[..], &[text(1, "U2")]]);
    // (Lists go up to 250 moves, one solution to any length.)
    let long = ["--generators", "R U2 D' B D'", "--metric", "ctm"];
    let output = ok(&run(SOLVE, &long, "R U2 D' B D'\n"));
    assert!(output.starts_with("solved 0 1259 "), "{output}");
    let output = ok(&run(
        SOLVE,
        &[&long[..], &["--all-optimal"]].concat(),
        "R U2 D' B D'\n",
    ));
    assert!(output.starts_with("solutions 0 0 - 250 "), "{output}");
}

/// Slices and wide moves in scrambles: the cube is solved as it is held after
/// them.
#[test]
fn slices_and_wide_moves() {
    let args = [h0(), "-t", "2", "-c", "1"];
    let turned = ok(&run(SOLVE, &args, "r U Rw'\nM' U M\nM2 E2 S2\nM D2\n"));
    let faces = "L F L'\nR' L F R L'\nR2 L2 U2 D2 F2 B2\nR L' D2\n";
    let faces = ok(&run(SOLVE, &args, faces));
    assert_eq!(lengths_of(&turned), [3, 5, 6, 3]);
    let solutions = |output: &str| {
        let mut rows: Vec<&str> = output.lines().collect();
        rows.pop();
        rows.sort_unstable();
        let words = rows.iter().map(|row| row.split(' ').skip(5));
        words
            .map(|words| words.collect::<Vec<_>>().join(" "))
            .collect::<Vec<_>>()
    };
    let (turned, faces) = (solutions(&turned), solutions(&faces));
    assert_eq!(turned[..2], ["L F' L'", "R' L F' R L'"]);
    assert_eq!(turned, faces);
}

/// Slices and wide moves as generators, which solve the cube as it is held
/// when each is made.
#[test]
fn slices_and_wide_generators() {
    let solve = |generators: &str, metric: &str, scramble: &str| {
        let set = ["--fast", "--json", "--generators", generators];
        json(&run(
            SOLVE,
            &[&set[..], &["--metric", metric, scramble]].concat(),
            "",
        ))
    };
    for (generators, metric, scramble, solution, turns) in [
        ("M, U", "qtm", "M' U M", "M' U' M", "R' L F' R L'"),
        ("M, U", "ctm", "M' U M'", "M U3 M", "R L' B' R L'"),
        ("M, E, S", "htm", "M2 E2", "E2 M2", "U2 D2 L2 R2"),
        ("M2, U2", "htm", "R2 L2 U2", "U2 M2", "U2 R2 L2"),
    ] {
        let found = solve(generators, metric, scramble);
        assert_eq!(found["solution"], solution, "{generators} {scramble}");
        assert_eq!(found["turns"], turns, "{generators} {scramble}");
    }
    let table = scratch_file("slice-turns");
    let slices = ["--generators", "U, D, R, L, F, B, M, E, S"];
    ok(&run(
        GEN,
        &[&["0", "4", &table, "-t", "4"], &slices[..]].concat(),
        "",
    ));
    let on_table = [&["--table", &table, "-t", "2"], &slices[..]].concat();
    let output = ok(&run(SOLVE, &on_table, "M2 E2 S2\nR M' U2 E\nL2 R2 F\nl\n"));
    assert_eq!(lengths_of(&output), [3, 3, 2, 1]);
    // (Wide moves do what face turns do, but are written as they were given.)
    let wide = ["--generators", "l, r, u, d, f, b"];
    let table = scratch_file("wide-turns");
    ok(&run(
        GEN,
        &[&["0", "4", &table, "-t", "4"], &wide[..]].concat(),
        "",
    ));
    let on_table = [&["--table", &table, "-t", "2"], &wide[..]].concat();
    let output = ok(&run(SOLVE, &on_table, "R U\n"));
    assert!(
        matches(output.lines().next().unwrap(), "solved 0 2 # # d' b'"),
        "{output}"
    );
}

/// Rotations in scrambles: only how the cube is held changes.
#[test]
fn rotations() {
    let args = [h0(), "-t", "2", "-c", "1"];
    let scrambles = "x R\nR U x\ny R U R' y'\nz2 R y' x3 U2\n";
    let output = ok(&run(SOLVE, &args, scrambles));
    // (The U2 of the last one turns the face that its R did.)
    assert_eq!(lengths_of(&output), [1, 2, 3, 1]);
    for line in ["solved 0 1 # # R'", "solved 1 2 # # B' R'"] {
        assert!(output.lines().any(|row| matches(row, line)), "{output}");
    }
    let solved = ok(&run(SOLVE, &args, "x y2 z'\n"));
    assert!(solved.starts_with("solved 0 0 "), "{solved}");
}

/// Rotations as generators are moves too, but not where they change nothing.
#[test]
fn rotations_as_generators() {
    for (generators, metric, scramble, solution, turns) in [
        ("U2, x", "htm", "F2 U2 x", "x' U2 x U2", "B2 U2"),
        ("U2, x", "cw", "F2 D2", "x2 U2 x3 U2", "D2 F2"),
        ("U2 x, x2", "qtm", "F2", "x2 (U2 x)'", "F2"),
    ] {
        let args = ["--fast", "--json", "--generators", generators];
        let args = [&args[..], &["--metric", metric, scramble]].concat();
        let found = json(&run(SOLVE, &args, ""));
        assert_eq!(found["solution"], solution, "{generators} {scramble}");
        assert_eq!(found["turns"], turns, "{generators} {scramble}");
    }
    let table = scratch_file("rotations");
    let set = ["--generators", "U, R, x"];
    let make = [&["0", "4", &table, "-t", "4"], &set[..]].concat();
    ok(&run(GEN, &make, ""));
    let on_table = [&["--table", &table, "-t", "2"], &set[..]].concat();
    let output = ok(&run(SOLVE, &on_table, "R U\nF\nB2 R\nx U x' U\n"));
    assert_eq!(lengths_of(&output), [2, 2, 3, 3]);
    // (With all faces the usual tables will do.)
    let faces = ["--generators", "x, U, D, R, L, F, B, y2"];
    let args = [&[h0(), "-t", "2"], &faces[..]].concat();
    let output = ok(&run(SOLVE, &args, "R U x\n"));
    let line = "solved 0 2 # # B' R'";
    assert!(matches(output.lines().next().unwrap(), line), "{output}");
}

/// The turns of the six faces as generators are solved as without
/// `--generators`, on the same tables, and `gen` makes those.
#[test]
fn generators_that_are_the_six_faces() {
    let faces = ["--generators", "R', U, D, L, F, (B)"];
    let args = [h0(), "-t", "2", "-c", "1"];
    let plain = run(SOLVE, &args, SCRAMBLES);
    let named = run(SOLVE, &[&args, &faces[..]].concat(), SCRAMBLES);
    assert_eq!(lengths_of(&ok(&named)), lengths_of(&ok(&plain)));
    // (Groups are read all the same.)
    let grouped = run(SOLVE, &[&args, &faces[..]].concat(), "(R U)2\n");
    let line = "solved 0 4 # # U' R' U' R'";
    let output = ok(&grouped);
    assert!(matches(output.lines().next().unwrap(), line), "{output}");
    let path = scratch_file("six-faces");
    ok(&run(
        GEN,
        &[&["0", "8", &path, "-t", "4"], &faces[..]].concat(),
        "",
    ));
    assert!(std::fs::read(&path).unwrap() == std::fs::read(h0()).unwrap());
}

/// What does not go with `--generators` is refused, with what to do instead.
#[test]
fn generators_refused() {
    let qtm = ["--metric", "qtm"];
    let table = scratch_file("no-table");
    let make = |more: &[&str]| run(GEN, &[&["1", "auto", &table], more].concat(), "");
    let atm = ["--metric", "atm"];
    check_refused(
        &make(&[&TWO, &atm[..]].concat()),
        "generators do not support atm",
    );
    check_refused(
        &make(&["--generators", "U L, m2"]),
        "invalid move \"m\" at character 1",
    );
    check_refused(
        &make(&["--generators", "U2, R2"]),
        "reach only 12 positions",
    );
    check_refused(
        &make(&[&TWO, &["--parts", "2"][..]].concat()),
        "--generators cannot be used with --parts",
    );
    // (Larger tables than those for face turns.)
    let sizes = [
        ("12", "reach only 12 positions"),
        ("18", "expected 0..11 (0..17 with --generators)"),
    ];
    for (k, message) in sizes {
        let args = [k, "auto", &table, "--generators", "U2, R2"];
        check_refused(&run(GEN, &args, ""), message);
    }
    let faces = [
        &["12", "auto", &table, "--generators", "U, D, R, L, F, B"][..],
        &["12", "auto", &table],
    ];
    for args in faces {
        check_refused(
            &run(GEN, args, ""),
            "K 12: maximum is 11 without --generators",
        );
    }
    let solve = |more: &[&str], stdin: &str| run(SOLVE, &[more, &TWO, &qtm].concat(), stdin);
    let long = "U L ".repeat(1100) + ", F R B";
    check_refused(
        &make(&["--generators", &long]),
        "generators too long (maximum: ",
    );
    check_refused(&solve(&[h0()], "U\n"), "is not for --generators");
    check_refused(
        &solve(&[h0(), "--shm"], "U\n"),
        "--load shm does not support --generators",
    );
    check_refused(
        &solve(&[h0(), "--max-length", "251"], "U\n"),
        "maximum is 250",
    );
    let two = two_generators_table("ctm");
    check_refused(
        &solve(&[&two], "U\n"),
        "for --generators \"U L, F R B\" --metric cw",
    );
    let face_turns = run(SOLVE, &[&two], "U\n");
    check_refused(
        &face_turns,
        "is for --generators \"U L, F R B\" --metric cw",
    );
    let small = ["--generators", "U L", "--metric", "htm"];
    let unsolvable = run(SOLVE, &small, "U L\nR\n");
    check_refused(
        &unsolvable,
        "line 2: unsolvable with these generators: \"R\"",
    );
    // (A damaged table is found out by `gen check`.)
    let mut bytes = std::fs::read(&two).unwrap();
    bytes[1000] ^= 1;
    let damaged = scratch_file("two-damaged");
    std::fs::write(&damaged, bytes).unwrap();
    let out = run(GEN, &["check", &damaged], "");
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out.stdout).contains("MISMATCH checksum"));
}

/// The names of the files in `folder`, sorted.
fn files_in(folder: &str) -> Vec<String> {
    let files = std::fs::read_dir(folder).unwrap();
    let names = files.map(|file| file.unwrap().file_name().into_string().unwrap());
    let mut names: Vec<String> = names.collect();
    names.sort();
    names
}

/// Of runs at the same time without a table one makes it, in the folder
/// `tables`, and the others and later ones use it, also with the generators in
/// another order.
#[test]
fn a_missing_table_is_made() {
    let args = |generators| ["--metric", "cw", "--generators", generators, "-t", "2"];
    let first: Vec<_> = (0..3)
        .map(|_| start(SOLVE, &args("R, U"), "(R U)'\n(U R U)'\nR'\nU'\n", &[]))
        .collect();
    let made = first.into_iter().map(|child| {
        let out = child.wait_with_output().unwrap();
        assert_eq!(lengths_of(&ok(&out)), [2, 3, 1, 1]);
        text(&out.stderr)
            .matches("generating table tables/cw-R_U-k2-base17 (0.04 GiB)")
            .count()
    });
    assert_eq!(made.sum::<usize>(), 1);
    let tables = scratch_file("tables");
    let ours = |name: &String| name.starts_with("cw-R_U");
    let files: Vec<String> = files_in(&tables).into_iter().filter(ours).collect();
    assert_eq!(files, ["cw-R_U-k2-base17"]);
    let later = run(SOLVE, &[&args("U, R")[..], &["(R U)'"]].concat(), "");
    assert_eq!(text(&later.stderr), "");
    let head = "table    tables/cw-R_U-k2-base17\ngenerators U, R\n";
    assert!(ok(&later).starts_with(head), "{}", text(&later.stdout));
    ok(&run(GEN, &["check", "tables/cw-R_U-k2-base17"], ""));
}

/// In a folder, `solve` takes the largest table of its metric, and none that is
/// not complete or that there is no memory for. (With so little room, no larger
/// one is made.)
#[test]
fn tables_are_found_in_a_folder() {
    let folder = scratch_file("some-tables");
    let gen = |args: &[&str]| run(GEN, &[args, &["-t", "4"]].concat(), "");
    let slash = format!("{folder}/");
    let h0 = format!("{folder}/htm-h0-base7");
    // `gen` prints where a table is, and does not make one twice.
    assert_eq!(ok(&gen(&["0", "auto", &slash])), format!("{h0}\n"));
    let again = gen(&["0", "auto", &folder]);
    assert_eq!(ok(&again), format!("{h0}\n"));
    assert_eq!(text(&again.stderr), format!("{h0} already exists\n"));
    ok(&gen(&["0", "4", &folder, "--metric", "atm"]));
    ok(&gen(&["1", "6", &format!("{folder}/of any name")]));
    std::fs::copy(&h0, format!("{folder}/htm-h9-base9.partial")).unwrap();
    std::fs::write(format!("{folder}/htm-h8-base9"), vec![0; 1 << 20]).unwrap();
    let table_of = |limit: &str, args: &[&str]| {
        let env = [("EGG_SOLVER_PREFLIGHT_LIMIT", limit)];
        let out = run_env(
            SOLVE,
            &[args, &["--table", &folder, "-t", "2", "R U"]].concat(),
            "",
            &env,
        );
        let log = text(&out.stderr);
        assert!(log.contains("using smaller table "), "{log}");
        let output = ok(&out);
        let table = output
            .lines()
            .next()
            .and_then(|line| line.strip_prefix("table    "));
        table.unwrap().rsplit('/').next().unwrap().to_string()
    };
    assert_eq!(table_of("340000000", &[]), "of any name");
    assert_eq!(table_of("310000000", &[]), "htm-h0-base7");
    assert_eq!(
        table_of("340000000", &["--metric", "atm"]),
        "atm-h0-base4-dense"
    );
    // None at all.
    let low = [("EGG_SOLVER_PREFLIGHT_LIMIT", "340000000")];
    let args = ["--table", &folder, "--metric", "qtm", "R U"];
    check_refused(
        &run_env(SOLVE, &args, "", &low),
        "a smaller table (`gen 2`)",
    );
    let args = ["--metric", "qtm", "--shm-load", &folder];
    check_refused(&run(SOLVE, &args, ""), "no table for --metric qtm in ");
}

/// The words of the command line: a scramble, or a table and a scramble.
#[test]
fn solve_scramble_arguments() {
    let table = h0();
    for args in [
        &["--table", table, "R U F"][..],
        &["--table", table, "R", "U", "F"],
        &[table, "R U F"],
        &[table, "R", "U", "F"],
        &[table, "--fast", "R", "U", "F"],
        &[table, "-c", "1", "R U F"],
    ] {
        // (stdin is not read.)
        let output = ok(&run(SOLVE, &[args, &["-t", "2"]].concat(), "U\n"));
        assert!(output.contains("\nsolution F' U' R'\n"), "{output}");
    }
    let env = [("EGG_SOLVER_TABLE", table)];
    let output = ok(&run_env(SOLVE, &["R U F"], "", &env));
    assert!(
        output.starts_with(&format!("table    {table}\n")),
        "{output}"
    );
    for (bad, message) in [
        ("R U X", "invalid move: \"X\""),
        ("nothing", "invalid scramble: \"nothing\""),
    ] {
        check_refused(&run_env(SOLVE, &[bad], "", &env), message);
    }
    check_refused(
        &run_env(SOLVE, &["R", "X"], "", &env),
        "invalid move: \"X\"",
    );
}

/// A terminal: our end of it, and the one for a program.
#[cfg(unix)]
fn terminal() -> (std::fs::File, std::os::fd::OwnedFd) {
    use std::os::fd::{FromRawFd as _, OwnedFd};
    use std::ptr::null_mut;
    let (mut ours, mut theirs) = (0, 0);
    // SAFETY: valid out-pointers, and no name, settings or size.
    let opened = unsafe {
        libc::openpty(
            &raw mut ours,
            &raw mut theirs,
            null_mut(),
            null_mut(),
            null_mut(),
        )
    };
    assert_eq!(opened, 0);
    // SAFETY: two new descriptors of our own.
    unsafe {
        (
            OwnedFd::from_raw_fd(ours).into(),
            OwnedFd::from_raw_fd(theirs),
        )
    }
}

/// Run `solve` on h0 on a terminal. Each of `keys` is typed once the text before
/// it was shown (an empty one: SIGINT). Returns what was shown and the exit
/// status.
#[cfg(unix)]
fn solve_on_a_terminal(args: &[&str], keys: &[(&str, &str)]) -> (String, Option<i32>) {
    use std::io::{Read as _, Write as _};
    let (mut ours, theirs) = terminal();
    let mut child = Command::new(SOLVE)
        .args(["--table", h0(), "-t", "2"])
        .args(args)
        .env_remove("NO_COLOR")
        .env("TERM", "xterm")
        .stdin(theirs.try_clone().unwrap())
        .stdout(theirs.try_clone().unwrap())
        .stderr(theirs)
        .spawn()
        .unwrap();
    let mut keys = keys.iter();
    let mut next = keys.next();
    let (mut shown, mut seen) = (String::new(), 0);
    let mut bytes = [0; 4096];
    // (Reading fails once the program has ended.)
    while let Ok(read @ 1..) = ours.read(&mut bytes) {
        shown.push_str(&String::from_utf8_lossy(&bytes[..read]));
        while let Some((_, typed)) = next.filter(|(text, _)| shown[seen..].contains(text)) {
            seen = shown.len();
            if typed.is_empty() {
                let pid = libc::pid_t::try_from(child.id()).unwrap();
                // SAFETY: a signal to our own child process.
                assert_eq!(unsafe { libc::kill(pid, libc::SIGINT) }, 0);
            }
            ours.write_all(typed.as_bytes()).unwrap();
            next = keys.next();
        }
    }
    assert_eq!(next, None, "{shown}");
    (shown, child.wait().unwrap().code())
}

/// A cube that h0 solves in minutes.
const HARD: &str = "D2 F2 U' L2 B2 U R2 F2 D' B2 U' R' D B' L F' U R2 D' F' L'";

/// On a terminal, the lengths searched, the current one, the time left and the
/// result are shown, and Ctrl-C ends the search with what is known.
#[test]
#[cfg(unix)]
fn solve_shows_the_search_on_a_terminal() {
    let (shown, status) = solve_on_a_terminal(&["R U F"], &[]);
    assert_eq!(status, Some(0), "{shown}");
    assert!(shown.contains("half-turn metric · table "), "{shown}");
    assert!(shown.contains("\x1b[1;32mF' U' R'\x1b[0m"), "{shown}");
    assert!(shown.contains("3 moves, optimal"), "{shown}");
    let (shown, status) = solve_on_a_terminal(&[HARD], &[("nodes/s · next: depth ", "")]);
    assert_eq!(status, Some(130), "{shown}");
    for part in ["──", "%  up to ", " left", "stopped"] {
        assert!(shown.contains(part), "{part}: {shown}");
    }
    assert!(shown.contains(": no solution within 1"), "{shown}");
}

/// The interactive mode on a terminal: lines are edited, cubes wait for the
/// running one, and Ctrl-C stops that but not the program.
#[test]
#[cfg(unix)]
fn a_session_on_a_terminal() {
    let hard = format!("{HARD}\r");
    let keys = [
        ("(help).", "R X\x7fU F\r"),
        ("3 moves, optimal", "hello\r"),
        (
            "invalid command or scramble: \"hello\"",
            "solutions optimal\r",
        ),
        ("solutions optimal", "\x1b[A\x1b[A\x1b[A\r"),
        ("3 moves, optimal: 1 solution", &hard),
        ("nodes/s", "random 2\r"),
        ("2 queued", "status\r"),
        ("solutions: all optimal", "\x03"),
        ("stopped", "\x04"),
    ];
    let (shown, status) = solve_on_a_terminal(&[], &keys);
    assert_eq!(status, Some(0), "{shown}");
    // (The cubes that waited are forgotten.)
    assert_eq!(shown.matches("stopped").count(), 1, "{shown}");
}

/// `solve -i` with the commands in a pipe: all are done before it ends.
#[test]
fn a_session_of_a_pipe() {
    let commands = "R U F\n# a comment\n\nstatus\nhello\nsolutions +1\nR2 U2\nmetric x\nstop now";
    let out = solve(&["--interactive"], commands);
    assert_eq!(out.status.code(), Some(0));
    let output = text(&out.stdout);
    assert_eq!(output.matches("table    ").count(), 2, "{output}");
    for part in [
        "\nsolution F' U' R'\n",
        "\noptimal  2 moves\n",
        " up to 3 moves",
    ] {
        assert!(output.contains(part), "{part}: {output}");
    }
    let log = text(&out.stderr);
    for part in ["\"hello\"", "usage: metric htm", "\"stop now\""] {
        assert!(log.contains(part), "{part}: {log}");
    }
    assert!(!log.contains('\x1b'), "{log}");
    // Several commands in a line: of settings in a row only the last are used,
    // and nothing is done if a command is invalid.
    let commands = "generators U2, L2; threads 1; generators U2, R2; R2 U2; U2; # R\n\
                    stop; solutions +1; nope\nthreads 2; R2\n";
    let out = solve(&["-i"], commands);
    let output = text(&out.stdout);
    let used: Vec<&str> = output
        .lines()
        .filter(|line| {
            ["generators", "threads", "solution "]
                .iter()
                .any(|word| line.starts_with(word))
        })
        .collect();
    assert_eq!(
        used,
        [
            "threads  2",
            "generators U2, R2",
            "threads  1",
            "solution U2 R2",
            "solution U2",
            "generators U2, R2",
            "threads  2",
            "solution R2",
        ],
        "{output}"
    );
    let log = text(&out.stderr);
    let refused = "invalid command or scramble: \"nope\" (line ignored)\n";
    assert!(
        log.ends_with(refused) && !log.contains("nothing to stop"),
        "{log}"
    );
    // One JSON object for each cube, also with a scramble of the command line,
    // and for one that is stopped.
    let more = ["-i", "--json", "R U F"];
    let lines = json_lines(&solve(&more, "R2\nthreads 1\nU"));
    let solutions: Vec<_> = lines.iter().map(|line| &line["solution"]).collect();
    assert_eq!(solutions, ["F' U' R'", "R2", "U'"]);
    assert_eq!(lines[2]["threads"], 1);
    check_refused(&solve(&["-i", "-c", "1"], ""), "--concurrency");
}

/// A cube of a session that is stopped is reported, and settings that do not
/// work are taken back.
#[test]
fn a_session_goes_on() {
    use std::io::Write as _;
    let mut child = Command::new(SOLVE)
        .args(["--table", h0(), "-t", "2", "-i", "--json"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut commands = child.stdin.take().unwrap();
    writeln!(commands, "{HARD}").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1500));
    let nothing = scratch_file("no-table");
    std::fs::write(&nothing, "nothing").unwrap();
    writeln!(commands, "skip\nR U\ntable {nothing}").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(500));
    writeln!(commands, "R2").unwrap();
    drop(commands);
    let out = child.wait_with_output().unwrap();
    let output = text(&out.stdout);
    let lines: Vec<Value> = output
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 3, "{output}");
    assert_eq!(lines[0]["stopped"], "cancelled");
    assert!(lines[0]["solution"].is_null(), "{output}");
    assert!(
        lines[0]["complete_length"].as_u64().unwrap() >= 9,
        "{output}"
    );
    assert_eq!(lines[1]["solution"], "U' R'");
    assert_eq!(lines[2]["solution"], "R2");
    // (A command failed.)
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out.stderr).contains("no-table"));
}

/// On a terminal `solve` asks for scrambles until the end of the input.
#[test]
#[cfg(unix)]
fn solve_asks_on_a_terminal() {
    let (mut keyboard, theirs) = terminal();
    // (4 is Ctrl-D.)
    std::io::Write::write_all(&mut keyboard, b"R U F\nhello\n\nR2\n\x04").unwrap();
    let out = Command::new(SOLVE)
        .args(["--table", h0(), "-t", "2"])
        .stdin(theirs)
        .output()
        .unwrap();
    let output = ok(&out);
    let solutions = output.lines().filter(|line| line.starts_with("solution "));
    let solutions: Vec<&str> = solutions.collect();
    assert_eq!(solutions, ["solution F' U' R'", "solution R2"]);
    assert_eq!(output.matches("table    ").count(), 1, "{output}");
    let log = text(&out.stderr);
    assert!(
        log.contains("invalid command or scramble: \"hello\""),
        "{log}"
    );
}

/// The thread count of the environment does not get in the way of the other
/// commands of `gen`, nor of the completions.
#[test]
fn gen_commands_with_threads_set() {
    let env = [("EGG_SOLVER_THREADS", "2")];
    ok(&run_env(GEN, &["check", h0()], "", &env));
    ok(&run_env(GEN, &["compare", h0(), h0()], "", &env));
    for binary in [GEN, SOLVE] {
        ok(&run_env(binary, &["--completions", "bash"], "", &env));
    }
    let bad = [("EGG_SOLVER_THREADS", "none")];
    let out = scratch_file("never-made");
    check_refused(
        &run_env(GEN, &["0", "6", &out], "", &bad),
        "expected a number, 1 or more",
    );
}

/// `bench` finds tables as `solve` does.
#[test]
fn bench_table_in_a_folder() {
    let folder = scratch_file("bench-tables");
    ok(&run(GEN, &["0", "6", &format!("{folder}/")], ""));
    let env = [("EGG_SOLVER_PREFLIGHT_LIMIT", "340000000")];
    let args = ["batch", &folder, scrambles_file(), "-t", "2", "-l", "4"];
    let out = run_env(BENCH, &args, "", &env);
    assert!(ok(&out).starts_with("cubes 4 threads 2 lanes 4 "));
    assert!(text(&out.stderr).contains("table h0 base 6 loaded in "));
    let env = [("EGG_SOLVER_TABLE", h0())];
    let args = ["batch", scrambles_file(), "-t", "2", "-l", "4"];
    ok(&run_env(BENCH, &args, "", &env));
}

/// A cube's list in `solve`'s text output with `--all-optimal`, `--plus` or
/// `--max-length`.
#[derive(Clone, Default)]
struct List {
    /// The words of its `solutions` line.
    head: Vec<String>,
    /// Its `truncated` or `stopped` line, if any.
    cut: Option<String>,
    /// Its solutions: length and moves.
    solutions: Vec<(usize, String)>,
}

/// The lists of `cubes` cubes in `solve`'s text output (in input order) and
/// its total line. Each cube's lines are together, and its `solutions` line
/// counts its `solution` lines.
fn parse_lists(output: &str, cubes: usize) -> (Vec<List>, String) {
    let mut lists = vec![List::default(); cubes];
    let mut lines = output.lines().peekable();
    let mut total = String::new();
    while let Some(line) = lines.next() {
        if line.starts_with("total ") {
            total = line.to_string();
            assert!(lines.next().is_none(), "{output}");
            break;
        }
        assert!(matches(line, "solutions # # * "), "{line}");
        let head: Vec<String> = line.split(' ').map(str::to_string).collect();
        assert_eq!(head.len(), 7, "{line}");
        let index: usize = head[1].parse().unwrap();
        assert!(lists[index].head.is_empty(), "cube {index} listed twice");
        let cut = lines
            .next_if(|line| line.starts_with("truncated ") || line.starts_with("stopped "))
            .map(str::to_string);
        if let Some(cut) = &cut {
            assert_eq!(cut.split(' ').nth(1), Some(&*head[1]), "{output}");
        }
        let mut solutions = Vec::new();
        while let Some(line) = lines.next_if(|line| line.starts_with("solution ")) {
            let words: Vec<&str> = line.split(' ').collect();
            assert_eq!(words[1], head[1], "{output}");
            let length: usize = words[2].parse().unwrap();
            let moves: Vec<&str> = (words[3..].iter().copied())
                .filter(|word| !word.starts_with('('))
                .collect();
            solutions.push((length, moves.join(" ")));
        }
        assert_eq!(solutions.len(), head[2].parse::<usize>().unwrap(), "{line}");
        // (By length; of one length, by the moves' numbers: U, D, R, ...)
        assert!(
            solutions.is_sorted_by_key(|solution| solution.0),
            "{output}"
        );
        lists[index] = List {
            head,
            cut,
            solutions,
        };
    }
    assert!(lists.iter().all(|list| !list.head.is_empty()), "{output}");
    (lists, total)
}

/// The checkerboard of 6 half turns (6 optimal solutions, 12 more of 8
/// moves), a 4-move scramble with one solution and one with two.
const LISTED: &str = "U2 D2 R2 L2 F2 B2\nR U R' U'\n\nU2 D2 R2 L2\n";

/// `solve <h0> -t 2 <args>` on `LISTED`: its lists and total line.
fn lists(args: &[&str]) -> (Vec<List>, String) {
    parse_lists(&ok(&solve(args, LISTED)), 3)
}

/// The solutions of each cube of some lists.
fn listed(lists: &[List]) -> Vec<&[(usize, String)]> {
    lists.iter().map(|list| &*list.solutions).collect()
}

/// The solution of the first cube of `LISTED` in a solve for one solution.
fn one_solution() -> String {
    let out = ok(&solve(&["-n", "1"], LISTED));
    // `solved <index> <length> <nodes> <seconds> <moves>`
    let line = out.lines().next().unwrap();
    line.splitn(6, ' ').nth(5).unwrap().to_string()
}

/// Check the total line of `lists`.
fn check_total(total: &str, concurrency: u32) {
    let pattern = "total 3 cubes wall # wall/cube # nodes/cube # threads 2 lanes 24 concurrency";
    assert!(
        matches(total, &format!("{pattern} {concurrency}")),
        "{total}"
    );
}

/// `--max-length N`: every distinct solution of each cube of at most N
/// moves, as text and as JSON, for a batch and with `--fast`; a list cut
/// by `--max-solutions` says so; and what cannot be searched is refused.
#[test]
fn solve_max_length() {
    let (short, total) = lists(&["--max-length", "4", "-c", "1"]);
    check_total(&total, 1);
    // (No solution of at most 4 moves: no optimal length.)
    assert_eq!(short[0].head[2..5], ["0", "-", "4"]);
    assert_eq!(short[1].solutions, [(4, "U R U' R'".into())]);
    assert_eq!(
        short[2].solutions,
        [(4, "U2 D2 R2 L2".into()), (4, "R2 L2 U2 D2".into())]
    );
    assert!(short.iter().all(|list| list.cut.is_none()));
    // Up to 8 moves: by length.
    let (long, _) = lists(&["--max-length", "8"]);
    let lengths: Vec<usize> = long[0]
        .solutions
        .iter()
        .map(|solution| solution.0)
        .collect();
    assert_eq!(lengths, [vec![6; 6], vec![8; 12]].concat());
    assert_eq!(long[0].head[3..5], ["6", "8"], "optimal and limit");
    assert_eq!(long[0].solutions[0], (6, "U2 D2 R2 L2 F2 B2".to_string()));
    // The one solution of the default solve is among the shortest (in the
    // order of the list: U before D).
    let one = one_solution();
    assert!(long[0].solutions[..6].contains(&(6, one)));
    // More solutions than --max-solutions: said, with the last complete
    // length (5: the 6 optimal ones do not fit; 7: those of 8 do not).
    let (cut, _) = lists(&["--max-length", "8", "--max-solutions", "5"]);
    assert_eq!(cut[0].cut.as_deref(), Some("truncated 0 5 5"));
    assert_eq!(cut[0].solutions.len(), 5);
    let (cut, _) = lists(&["--max-length", "8", "--max-solutions", "7"]);
    assert_eq!(cut[0].cut.as_deref(), Some("truncated 0 7 7"));
    assert_eq!(cut[0].solutions[..6], long[0].solutions[..6]);
    assert_eq!(cut[0].solutions.len(), 7);
    // Refused: a length that no search reaches, a cap without a list, no
    // room for any solution.
    for (args, message) in [
        (&["--max-length", "21"][..], "--max-length: maximum is 20"),
        (
            &["--metric", "qtm", "--max-length", "27"][..],
            "--max-length: maximum is 26",
        ),
        (&["--max-solutions", "5"][..], "--max-solutions"),
        (
            &["--max-length", "5", "--max-solutions", "0"][..],
            "--max-solutions",
        ),
    ] {
        let out = solve(args, LISTED);
        check_refused(&out, message);
        assert_eq!(text(&out.stdout), "", "{args:?}");
    }
}

/// `--max-length` as JSON lines.
#[test]
fn solve_max_length_json() {
    let args = ["--max-length", "8", "--max-solutions", "7", "--json"];
    let values = json_lines(&solve(&args, LISTED));
    assert_eq!(values.len(), 4);
    assert_eq!(values[3]["type"], "total");
    let first = values.iter().find(|value| value["index"] == 0).unwrap();
    assert_eq!(first["type"], "solutions");
    assert_eq!(first["count"], 7);
    assert_eq!(first["optimal"], 6);
    assert_eq!(first["max_length"], 8);
    assert_eq!(first["complete_length"], 7);
    assert_eq!(first["truncated"], true);
    assert_eq!(first["ok"], true);
    assert_eq!(first["metric"], "htm");
    assert_eq!(
        first["by_length"],
        serde_json::json!([{"length": 6, "count": 6}, {"length": 8, "count": 1}])
    );
    assert_eq!(first["solutions"].as_array().unwrap().len(), 7);
    assert_eq!(
        first["solutions"][0],
        serde_json::json!({"moves": "U2 D2 R2 L2 F2 B2", "length": 6})
    );
    // (One solution of 4 moves and two of 8.)
    let second = values.iter().find(|value| value["index"] == 1).unwrap();
    assert_eq!(second["truncated"], false);
    assert_eq!(second["count"], 3);
    assert_eq!(second["complete_length"], 8);
}

/// `--max-length` with `--fast`, and in the quarter-turn metric.
#[test]
fn solve_max_length_fast() {
    // --fast: the solutions under a line per length.
    let out = ok(&solve_fast_on_h0(&[
        "--max-length",
        "8",
        "U2 D2 R2 L2 F2 B2",
    ]));
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 26, "{out}");
    assert_eq!(lines[2], "scramble U2 D2 R2 L2 F2 B2");
    assert_eq!(lines[3], "optimal  6 moves");
    assert_eq!(lines[4], "listed   18 solutions up to 8 moves (verified)");
    assert_eq!(lines[5], "6 moves: 6 solutions");
    assert_eq!(lines[6], "  U2 D2 R2 L2 F2 B2");
    assert_eq!(lines[12], "8 moves: 12 solutions");
    assert!(lines[25].starts_with("time     "), "{out}");
    let args = [
        "--max-length",
        "6",
        "--max-solutions",
        "4",
        "U2 D2 R2 L2 F2 B2",
    ];
    let out = ok(&solve_fast_on_h0(&args));
    assert!(
        out.contains("\nlisted   4 solutions up to 6 moves (verified)\n"),
        "{out}"
    );
    let cut = "\ntruncated: more than 4 solutions (--max-solutions); complete up to 5 moves\n";
    assert!(out.contains(cut), "{out}");
    let out = ok(&solve_fast_on_h0(&["--max-length", "3", "R U R' U'"]));
    let none = "\noptimal  more than 3 moves\nlisted   0 solutions up to 3 moves";
    assert!(out.contains(none), "{out}");
    let report = json(&solve_fast_on_h0(&[
        "--max-length",
        "4",
        "--json",
        "U2 D2 R2 L2",
    ]));
    assert_eq!(report["count"], 2);
    assert_eq!(report["optimal"], 4);
    assert_eq!(report["scramble"], "U2 D2 R2 L2");
    assert_eq!(report["solutions"][1]["moves"], "R2 L2 U2 D2");
    assert_eq!(report["truncated"], false);
    // The quarter-turn metric: lengths in quarter turns.
    let args = ["--metric", "qtm", "--max-length", "8"];
    let out = ok(&solve(&args, "U2 D2 R2 L2\nR U2\n"));
    let (qtm, total) = parse_lists(&out, 2);
    assert_eq!(qtm[0].head[3..5], ["8", "8"]);
    assert_eq!(qtm[0].solutions.len(), 2);
    assert_eq!(qtm[1].solutions[0], (3, "U2 R'".to_string()));
    assert!(out.contains("\nsolution 1 3 U2 R' (3q)\n"), "{out}");
    assert!(total.ends_with(" metric qtm"), "{total}");
    let out = ok(&solve_fast_on_h0(&[
        "--metric",
        "qtm",
        "--max-length",
        "4",
        "U2",
    ]));
    let quarter = "\noptimal  2q\nlisted   1 solution up to 4q (verified)\n2q: 1 solution\n  U2\n";
    assert!(out.contains(quarter), "{out}");
}

/// `--all-optimal` and `--plus K`: every distinct optimal solution of each
/// cube, and those of at most K moves more; with `--max-length` the
/// smaller limit.
#[test]
fn solve_all_optimal_and_plus() {
    let (optimal, total) = lists(&["--all-optimal"]);
    check_total(&total, 0);
    let counts: Vec<usize> = optimal.iter().map(|list| list.solutions.len()).collect();
    assert_eq!(counts, [6, 1, 2]);
    assert_eq!(optimal[0].head[3..5], ["6", "6"], "optimal and limit");
    assert_eq!(optimal[1].head[3..5], ["4", "4"]);
    assert!(optimal.iter().all(|list| list.cut.is_none()));
    // The one solution of the default solve is among them.
    let one = one_solution();
    assert!(optimal[0].solutions.contains(&(6, one)));
    // --plus 0 is the same, and --max-length <optimal> for each cube.
    assert_eq!(listed(&lists(&["--plus", "0"]).0), listed(&optimal));
    assert_eq!(
        listed(&lists(&["--max-length", "4"]).0)[1..],
        listed(&optimal)[1..]
    );
    assert_eq!(
        listed(&lists(&["--max-length", "6"]).0)[0],
        listed(&optimal)[0]
    );
    // --plus 2: what --max-length <optimal + 2> lists.
    let (plus, _) = lists(&["--plus", "2"]);
    assert_eq!(plus[0].head[3..5], ["6", "8"]);
    assert_eq!(plus[1].head[3..5], ["4", "6"]);
    assert_eq!(
        listed(&plus)[0],
        listed(&lists(&["--max-length", "8"]).0)[0]
    );
    assert_eq!(
        listed(&plus)[1..],
        listed(&lists(&["--max-length", "6"]).0)[1..]
    );
    assert_eq!(plus[0].solutions[..6], optimal[0].solutions[..]);
    // Both limits: the smaller.
    let both = lists(&["--plus", "2", "--max-length", "7"]).0;
    assert_eq!(listed(&both)[0], optimal[0].solutions);
    assert_eq!(both[0].head[3..5], ["6", "7"]);
    assert_eq!(
        listed(&lists(&["--plus", "0", "--max-length", "9"]).0),
        listed(&optimal)
    );
    // Truncated within the optimal solutions: complete below them.
    let (cut, _) = lists(&["--all-optimal", "--max-solutions", "4"]);
    assert_eq!(cut[0].cut.as_deref(), Some("truncated 0 4 5"));
    assert_eq!(cut[0].solutions.len(), 4);
    // JSON and --fast.
    let report = json(&solve_fast_on_h0(&[
        "--all-optimal",
        "--json",
        "U2 D2 R2 L2",
    ]));
    assert_eq!(report["count"], 2);
    assert_eq!(report["max_length"], 4);
    let out = ok(&solve_fast_on_h0(&["--plus", "2", "U2 D2 R2 L2 F2 B2"]));
    let listing = "\noptimal  6 moves\nlisted   18 solutions up to 8 moves (verified)\n";
    assert!(out.contains(listing), "{out}");
    // The quarter-turn metric.
    let args = ["--metric", "qtm", "--all-optimal"];
    let (qtm, _) = parse_lists(&ok(&solve(&args, "U2 D2 R2 L2\nR U2\n")), 2);
    assert_eq!(qtm[0].head[2..5], ["2", "8", "8"]);
    assert_eq!(qtm[1].solutions, [(3, "U2 R'".into())]);
    // (God's number as --max-length is accepted; with --plus the search
    // ends early.)
    let args = ["--metric", "qtm", "--max-length", "26", "--plus", "0"];
    assert!(ok(&solve(&args, "U2\n")).starts_with("solutions 0 1 2 2 "));
    // Refused: two limits above the optimum at once.
    check_refused(&solve(&["--all-optimal", "--plus", "1"], LISTED), "--plus");
}

/// A scramble whose list up to 16 moves takes long on h0.
const LONG_LIST: &str = "R U F2 D L' B\n";

/// `--time-limit`: a list that the clock stops says so as text, as JSON
/// and with `--fast`, holds what was found (all of it up to the complete
/// length) and is no error; a limit that is not reached changes nothing.
#[test]
fn solve_time_limit() {
    let limited = ["--max-length", "16", "--time-limit", "0.05"];
    let out = ok(&solve(&limited, LONG_LIST));
    let (stopped, total) = parse_lists(&out, 1);
    assert!(total.starts_with("total 1 cubes "), "{total}");
    let line = stopped[0].cut.as_deref().expect("no stopped line");
    let complete = line.strip_prefix("stopped 0 time ").expect(line);
    let complete: usize = complete.parse().unwrap();
    assert!((5..16).contains(&complete), "{out}");
    assert_eq!(stopped[0].head[3..5], ["6", "16"], "optimal and limit");
    // All of the solutions up to the complete length, some longer ones.
    let args = ["--max-length", "11"];
    let (full, _) = parse_lists(&ok(&solve(&args, LONG_LIST)), 1);
    let up_to = |list: &[(usize, String)], length: usize| -> Vec<(usize, String)> {
        let short = |solution: &&(usize, String)| solution.0 <= length;
        list.iter().filter(short).cloned().collect()
    };
    let common = complete.min(11);
    assert_eq!(
        up_to(&stopped[0].solutions, common),
        up_to(&full[0].solutions, common)
    );
    assert!(stopped[0].solutions.iter().all(|solution| solution.0 <= 16));
    // JSON.
    let value = &json_lines(&solve(&[&limited[..], &["--json"]].concat(), LONG_LIST))[0];
    assert_eq!(value["stopped"], "time");
    assert_eq!(value["truncated"], false);
    assert_eq!(value["ok"], true);
    assert!(value["complete_length"].as_u64().unwrap() < 16);
    assert_eq!(value["max_length"], 16);
    // --fast.
    let list = [&limited[..], &["R U F2 D L' B"]].concat();
    let out = ok(&solve_fast_on_h0(&list));
    assert!(out.contains("\noptimal  6 moves\n"), "{out}");
    let flag = "\nstopped: time limit; complete up to ";
    assert!(out.contains(flag), "{out}");
    let report = json(&solve_fast_on_h0(&[&list[..], &["--json"]].concat()));
    assert_eq!(report["stopped"], "time");
    // A limit that is not reached: the list without it, not marked.
    let args = ["--max-length", "11", "--time-limit", "3600"];
    let (roomy, _) = parse_lists(&ok(&solve(&args, LONG_LIST)), 1);
    assert!(roomy[0].cut.is_none());
    assert_eq!(roomy[0].solutions, full[0].solutions);
    let args = ["--plus", "0", "--json"];
    let value = &json_lines(&solve(&args, LONG_LIST))[0];
    assert!(value["stopped"].is_null(), "{value}");
    // Refused: no time, and a limit without a list.
    for args in [
        &["--plus", "1", "--time-limit", "0"][..],
        &["--plus", "1", "--time-limit", "soon"][..],
        &["--time-limit", "5"][..],
    ] {
        check_refused(&solve(args, LONG_LIST), "--time-limit");
    }
}

/// Ctrl-C during a list: the search stops, what was found is printed as
/// cancelled, the cubes not started are left out and the exit status is
/// 130.
#[cfg(unix)]
#[test]
fn solve_list_interrupted() {
    let table = h0();
    // Start a list with `-v`, wait until its log says that the search
    // starts (`marker`), let it search for a while and send SIGINT.
    let interrupt = |args: &[&str], stdin: &str, marker: &str| {
        let mut child = start(SOLVE, &[args, &["-v"]].concat(), stdin, &[]);
        let mut log = std::io::BufReader::new(child.stderr.take().unwrap());
        let mut line = String::new();
        while !line.contains(marker) {
            line.clear();
            let read = std::io::BufRead::read_line(&mut log, &mut line).unwrap();
            assert!(read > 0, "the search did not start");
        }
        std::thread::sleep(std::time::Duration::from_millis(1500));
        let pid = libc::pid_t::try_from(child.id()).unwrap();
        // SAFETY: a signal to our own child process.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGINT) }, 0);
        child.wait_with_output().unwrap()
    };
    let list = ["--max-length", "17", "--max-solutions", "100000000"];
    let args = [&[table, "-t", "2", "-c", "1"], &list[..]].concat();
    let out = interrupt(
        &args,
        &format!("{LONG_LIST}U2 D2 R2 L2\n"),
        " cubes, at most ",
    );
    assert_eq!(out.status.code(), Some(130));
    let output = text(&out.stdout);
    let (lists, total) = parse_lists(&output, 1);
    let line = lists[0].cut.as_deref().expect("no stopped line");
    assert!(line.starts_with("stopped 0 cancelled "), "{line}");
    assert!(lists[0].solutions.len() > 10, "what was found is listed");
    // (The second cube was not started: the total is of the first.)
    assert!(total.starts_with("total 1 cubes "), "{total}");
    // Generators.
    let two = two_generators_table("htm");
    let far =
        "(U L)3 (F R B)7 (U L)20 (F R B)31 (U L)44 (F R B)5 (U L)13 (F R B)17 (U L)8 (F R B)12 \
               (U L)9 (F R B)25\n";
    let args = [&[&two[..], "-t", "2", "--plus", "3"], &TWO[..]].concat();
    let out = interrupt(&args, far, " cubes, at most ");
    assert_eq!(out.status.code(), Some(130));
    let (lists, _) = parse_lists(&text(&out.stdout), 1);
    let line = lists[0].cut.as_deref().expect("no stopped line");
    assert!(line.starts_with("stopped 0 cancelled "), "{line}");
    // --fast and JSON.
    let fast = ["--fast", "--table", table, "-t", "2", "--json"];
    let args = [&fast[..], &list[..], &["R U F2 D L' B"]].concat();
    let out = interrupt(&args, "", "listing, ");
    assert_eq!(out.status.code(), Some(130));
    let report: Value = serde_json::from_str(text(&out.stdout).trim()).unwrap();
    assert_eq!(report["stopped"], "cancelled");
    assert!(report["count"].as_u64().unwrap() > 10);
    assert_eq!(report["optimal"], 6);
}
