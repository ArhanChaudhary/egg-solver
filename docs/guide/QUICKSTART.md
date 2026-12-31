# Build and solve a cube

[Documentation](../README.md) · [Tables and memory](OVERVIEW.md) · [Full command reference](../reference/USER_GUIDE.md)

Run these commands from a source checkout containing `Cargo.toml`. Rust and Cargo are required. The release build targets the build machine's CPU by default.

## First solve

```sh
cargo build --release --locked
target/release/solve "R U R' U' F2"
```

The first run makes the table that the search needs, about half a GiB, in the folder `tables`: 4 to 20 seconds on an Apple M2. Later runs find it there. A possible shortest solution is `F2 U R U' R'`; a different shortest sequence is also valid. The solver verifies the returned moves.

On a terminal, `solve` shows while it works which length it searches, how far it is and how long that takes at most. Ctrl-C ends the search.

Without a scramble, `solve` on a terminal is [interactive](../reference/USER_GUIDE.md#interactive-mode): type scrambles, one after the other, or `help` for the commands. Ctrl-D or `quit` leaves.

## Arbitrary states and batches

Make a [larger table that fits in RAM](OVERVIEW.md#tables-and-memory) for many random states. It is made once, and `solve` then uses the largest one in the folder:

```sh
target/release/gen 7
target/release/solve < testdata/random_state.txt
```

Each input line is a scramble. The default batch mode allows workers to share searches across the input. Add `-c 1` to finish one cube before starting the next. `-t N` chooses worker threads; `-l N` chooses interleaved lanes per worker. `--json` emits one result per cube and a final total.

## Other tables and folders

`--table` names a table file, or a folder to use instead of `tables`. `gen 7 auto FOLDER` puts a table there, and `gen 7 auto FILE` gives it a name of your own. See [choosing and making tables](../reference/USER_GUIDE.md#choose-and-generate-a-table).

`--load copy` reads the table into private RAM before searching. Mapping and Linux shared-memory modes are also available. See [load modes](../reference/USER_GUIDE.md#table-files) for residency, page size and backing-file requirements. The time printed for a cube excludes table loading; startup is a separate cost.
