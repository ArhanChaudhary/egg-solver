//! Solve scrambles from stdin, one per line, with the recursive solver
//! (`solver::Solver`), and print each solution, its length, time and nodes.
//! For speed use `solve` (the `lanes` search) instead.
//!
//! Usage: egg-solver [table file or folder]

// No intentional panics in shipped code (user request; asserts, which no
// lint covers, are checked by tests/no_runtime_panics.rs).
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::unreachable,
        clippy::todo,
        clippy::unimplemented
    )
)]

use anyhow::Context as _;
use clap::Parser;
use egg_solver::cli::tables::{self, Moves};
use egg_solver::cli::{self, Common, LoadArgs};
use egg_solver::cubie::{format_moves, parse_moves, CubieCube};
use egg_solver::metric::Metric;
use egg_solver::solver::Solver;
use egg_solver::tables::Cocsep;
use std::io::BufRead;
use std::process::ExitCode;

/// Solve scrambles from stdin, one per line, with the plain recursive
/// solver (the reference search; `solve` is much faster).
#[derive(Parser, Debug)]
#[command(name = "egg-solver", version)]
struct Args {
    /// The table: a file made by `gen`, or a folder to look for one in, or
    /// make one, as `solve --table` does [default: the folder tables].
    #[arg(env = egg_solver::env::name("EGG_SOLVER_TABLE"))]
    table: Option<String>,
    #[command(flatten)]
    load: LoadArgs,
    #[command(flatten)]
    common: Common,
}

fn main() -> ExitCode {
    let args = Args::parse();
    if args.common.print_completions::<Args>() {
        return ExitCode::SUCCESS;
    }
    args.common.start();
    cli::exit_status("egg-solver", run(&args))
}

fn run(args: &Args) -> anyhow::Result<ExitCode> {
    let (given, faces) = (args.table.as_deref(), Moves::Faces(Metric::Htm));
    // SAFETY: Mapped/shared CLI inputs are required to remain unchanged while loaded (README contract).
    let path = &unsafe { tables::table(given, faces, args.load, egg_solver::thread_count()) }?;
    let corners = Cocsep::generate()?;
    // SAFETY: Mapped/shared CLI inputs are required to remain unchanged while loaded (README contract).
    let table = unsafe { args.load.open(path) }?;
    let solver = Solver::new(&corners, &table);
    for line in std::io::stdin().lock().lines() {
        let line = line.context("cannot read stdin")?;
        let Some(cube) = parse_moves(&line).and_then(|moves| CubieCube::SOLVED.apply_moves(&moves))
        else {
            println!("invalid scramble");
            continue;
        };
        let start = std::time::Instant::now();
        let (solution, stats) = solver.solve(&cube);
        let Some(solution) = solution else {
            println!("no solution within 20 moves, table may be corrupt");
            continue;
        };
        println!(
            "{} ({}) {:.3}s nodes {}",
            format_moves(&solution),
            solution.len(),
            start.elapsed().as_secs_f64(),
            stats.nodes
        );
    }
    Ok(ExitCode::SUCCESS)
}
