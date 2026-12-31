# User guide

[Documentation](../README.md) · [Quick start](../guide/QUICKSTART.md) · [Benchmarks](../comparisons/README.md)

Commands below run from the project root. The examples use the executables under `target/release/`. Every binary has `--help`; use it for the complete option list.

## Build

```sh
cargo build --release --locked
```

The default x86 release targets the build machine's CPU. Build on the machine that will run the program, or choose a [portable target](#portable-builds). The library can be built without the CLI dependencies using `--no-default-features`.

<a id="running-on-a-laptop"></a>

## Choose and generate a table

See [table sizes](../guide/OVERVIEW.md#tables-and-memory). Choose a table that fits available RAM with room for the process and operating system. Generation and solve speed depend on CPU, memory and storage; server measurements are not laptop performance predictions.

`solve` makes its first table itself, of about half a GiB. For faster solves, make a larger one:

```sh
target/release/gen 7
target/release/gen check tables/htm-h7-base9
```

**Where tables are.** Without a table on the command line, `solve`, `bench` and `gen` use the folder `tables` in the current one. `--table FOLDER`, the environment variable `EGG_SOLVER_TABLE` and the third argument of `gen` (`gen 7 auto FOLDER`) name another one. A folder that does not exist yet is named with a slash at the end, `new/`; any other name is that of a table file. Set `EGG_SOLVER_TABLE` to an absolute path to have the same tables wherever you run the programs.

**Which one is used.** `solve` takes the largest table in the folder that is of its metric, or for its generators, and that there is memory for. It goes by what is written at the end of each file, not by the names, so files can be renamed. If there is no table of about half a GiB or more, it makes one, with a base that takes seconds, not minutes. If there is no room for that, it uses a smaller one from the folder and says so. A table of another metric is used only if `--table` names its file.

**Names.** `gen` prints the path of the table that it makes in a folder, and does not make one again that is there. The names say what tells a table from others:

| Name | Table |
|---|---|
| `htm-h7-base9` | h7 with base 9 for `--metric htm` |
| `atm-h4-base6-dense` | For `--metric atm`, in the dense layout (`-min` for `--codes min`) |
| `cw-UL_FRB-k4-base26` | K 4 for `--metric cw --generators "U L, F R B"` |

In the names of generators `R3` is `R'`, and `Rw` is the wide move `r`, as some file systems do not tell `r` from `R`; rotations are `x`, `y` and `z`. Lists of more than 100 characters are cut and end with a checksum. A table that is being made has a name that ends in `.partial`. If several runs need the same one, one makes it and the others wait. If a run is killed, such a file can be left; the next run that makes the table reuses it, and it can be deleted.

`auto`, also the default, chooses the program's recommended compression base. The base changes pruning bounds, not data capacity. Generate once and reuse the file. The `--parts N` option generates row ranges sequentially to reduce peak memory in depth-first generation; it does not apply to h11's BFS generation. Memory and disk preflight checks run before generation; on hugetlbfs the disk check counts free huge pages, and `--force` skips the checks.

## Solve scrambles

```sh
# One cube, using all selected threads:
target/release/solve "R U R' U' F2"
# Interactive, on a terminal:
target/release/solve
# Batch: one scramble per input line:
target/release/solve < testdata/random_state.txt
# Complete one cube before starting the next:
target/release/solve -c 1 < testdata/random_state.txt
```

The moves of a scramble are:

| Move | Turns |
|---|---|
| `U` `D` `R` `L` `F` `B` | That face |
| `u` `d` `r` `l` `f` `b`, or `Uw` `Dw` ... | A wide move: that face with the slice next to it |
| `M` `E` `S` | The slice between two faces, the way `L`, `D` and `F` turn |
| `x` `y` `z` | The whole cube, the way `R`, `U` and `F` turn: a rotation |

Each is a clockwise quarter turn; `2` after it makes it a half turn, `'` an anticlockwise one. So the case matters: `r` is not `R`, and there is no `X`.

Slices, wide moves and rotations take centres along. The solution is for the cube as you hold it after the scramble: it starts with whatever face is on top then. So `R U x` is solved by `B' R'`, and a scramble of rotations alone is a solved cube. By default it has face turns only. To have slices in it, solve in the [slice-turn metric](#slice-turn-metric); to have wide moves or rotations in it, name them as [generators](#generators-of-your-own).

A cube can also be given as its 54 stickers instead of a scramble, wherever a scramble is read (`solve`, `bench` scramble files, `--warmup`): faces in the order U R F D L B, each read row by row as seen from outside (U with B at the top, D with F at the top, the side faces with U at the top), in any six symbols. This is what the web page shows for a random cube. A line of 54 symbols of six kinds without move suffixes is always read as stickers, also when the symbols are the face letters; if they are not the stickers of a cube that can be solved, it is an input error and nothing is solved. So a scramble of 54 moves of all six faces with no suffix at all must have one move written with the suffix `1` (`U1` is `U`).

A scramble on the command line can be one argument or several. If the first argument is no scramble, it is the table, as with `--table`: `solve tables/htm-h7-base9 "R U"`. Without a scramble, `solve` reads stdin, or is [interactive](#interactive-mode) if that is a terminal. `--fast` reads exactly one nonblank stdin line and prints the result as for a scramble on the command line. Empty input is an error, not a request for a random cube. An explicitly supplied empty scramble argument represents the solved cube. Warm-up is optional: `--warmup SCRAMBLE` adds one solve before the measured solve.

| Option | Meaning |
|---|---|
| `-t N` / `--threads N` | Worker threads; default is the program's detected thread count |
| `-l N` / `--lanes N` | Interleaved contexts per worker; otherwise the table's tune record if there is one, else 24 (16 with `--metric cw`, 8 with `--generators`) |
| `-c 0` | Allow the complete input batch in progress; the default |
| `-c 1` | Complete one input before starting the next; workers still cooperate within a cube |
| `-n N` | Read at most N scrambles from stdin |
| `-i` / `--interactive` | The [interactive mode](#interactive-mode), also after a scramble, or with commands from a file or a pipe |
| `--table FILE` or `FOLDER` | The [table](#choose-and-generate-a-table); the default is the folder `tables` |
| `--json` | Per-cube JSON and a batch total; one JSON result for one scramble |
| `--metric qtm` | Solve in the [quarter-turn metric](#quarter-turn-metric); the default `htm` counts every face turn as one move |
| `--metric atm` | Solve in the [axial-turn metric](#axial-turn-metric) |
| `--metric stm` | Solve in the [slice-turn metric](#slice-turn-metric) |
| `--metric cw` | Solve with [clockwise quarter turns only](#clockwise-turns-only); `ctm` is another name |
| `--generators LIST` | Solve with [move sequences of your own](#generators-of-your-own) as the moves, such as `"U L, F R B"` |
| `--all-optimal`, `--plus K`, `--max-length N` | List [every distinct solution](#all-solutions) up to a length instead of one optimal solution |
| `-v` | Loading and configuration diagnostics on stderr |

`EGG_SOLVER_TABLE` can supply the table, a file or a folder, and `EGG_SOLVER_THREADS` the thread count. Each `EGG_SOLVER_*` setting also accepts the matching `CUBEOPT_*` name from the project's earlier name as a fallback; an explicitly set `EGG_SOLVER_*` name takes precedence.

### What the search is doing

If stderr is a terminal, `solve` shows its work there: the table that is made or loaded, and while a cube is solved a line for each length that is done and two about the current one:

```
half-turn metric · table tables/htm-h4-base8 · 8 threads
  up to 16       44.6 ms   15.4 M nodes  no solution
  depth 17        530 ms    205 M nodes  no solution
  depth 18  ━━━━━━──────────────────  25%  up to 6 s left
  2.50 s · 928 M nodes · 367 M nodes/s · next: depth 19, about 1 min 50 s
```

A search tries one length after another until there is a solution. Lengths that take under 50 ms at the start are told in one line. The time left is that for the whole current length, estimated from its nodes: their number grows by about the same factor from one length to the next, which is measured on the two lengths before (before that, the usual factor of the metric is taken). One solution is mostly found long before all of its length is searched, hence *up to*; a [list](#all-solutions) searches every length to its end. Which length has the solution is not known before: random cubes mostly need 17 or 18 moves in HTM. While a batch is solved, the line says how many of its cubes are; with `-c 1` there are also the two lines about the current cube.

Ctrl-C ends the search. What is known by then is printed (for one solution, that there is none of so many moves or fewer), and the exit status is 130. Without a terminal, `-v` logs each length once it is done, and Ctrl-C ends the program at once unless solutions are listed.

If stdout is a terminal, the results are laid out to be read, with colours (`NO_COLOR=1` leaves them out), and the cubes of a batch are numbered from 1. In files and pipes, and with `--json`, the output is the one that `solve --help` describes; scripts should read that.

### Interactive mode

`solve` without a scramble on a terminal takes scrambles and commands while it solves:

| Line | What it does |
|---|---|
| `R U2 F'` | Solve this cube (a scramble or 54 stickers), once those before it are done |
| `random`, `random 5` | Solve a random cube, or five: 25 random face turns, or 40 moves of the [generators](#generators-of-your-own) |
| `stop`, Ctrl-C | End the running search, and forget the cubes that wait |
| `skip` | End the running search, and go on with the next cube |
| `status` | What is being done, and with which settings |
| `metric qtm` | Go on in another metric |
| `generators U L, F R B`, `generators off` | Go on with these generators, or with face turns |
| `solutions one`, `optimal`, `+1` | Find one solution, all optimal ones, or all of at most so many moves more |
| `table FILE` or `FOLDER`, `threads N` | Go on with another table, or number of threads |
| `metric qtm; generators U, R; R U` | Several commands in one line. Settings next to each other are changed together |
| `help`, `quit` (or Ctrl-D) | The commands; stop and leave |

The options of the command line are the first settings. A change applies to the cubes typed after it, and its table is made or loaded then; one that does not work is taken back, and the cubes that wait are forgotten. To change several settings, put them in one line with `;` between them: only the table of the last ones is made or loaded, and only those have to work together. If a command of a line is invalid, the whole line is ignored. A table that is being made cannot be stopped but by leaving. The arrow keys move in the line and recall earlier ones.

`solve -i < commands.txt` does the same with the lines of a file, and ends once all cubes are solved; lines that start with `#` are skipped. The results are printed as for a scramble on the command line, with `--json` as one object each. A cube that was stopped has `"solution":null,"stopped":"cancelled"`, and no solution of `"complete_length"` moves or fewer.

Search timing excludes table loading. The batch total measures completion of the whole batch; individual cube durations can overlap. See [timing definitions](../comparisons/METHODS.md) before interpreting them as throughput.

## Quarter-turn metric

By default every face turn counts as one move: the half-turn metric (HTM). With `--metric qtm`, `solve` and `bench` count quarter turns instead (QTM): a half turn such as `U2` is two moves, and the solution is optimal in that metric.

```sh
# QTM with an HTM table (valid bounds, weaker):
target/release/solve --table tables/htm-h7-base9 --metric qtm "R U R' U' F2"
# A QTM table gives tighter bounds for QTM solves:
target/release/gen 7 --metric qtm
target/release/solve --metric qtm < testdata/random_state.txt
```

| Table | `--metric htm` (default) | `--metric qtm` | `--metric atm` | `--metric stm` | `--metric cw` |
|---|---|---|---|---|---|
| HTM table (`gen K`) | Yes | Yes: an HTM distance is at most the QTM distance | Refused | Refused | Yes, but much weaker than a CW table |
| QTM table (`gen K --metric qtm`) | Refused | Yes | Refused | Refused | Yes, but much weaker |
| ATM table (`gen K --metric atm`) | Refused | Refused | Yes | Yes, but much weaker than an STM table | Refused |
| STM table (`gen K --metric stm`) | Refused | Refused | Refused | Yes | Refused |
| ATM or STM table with `--codes min` | Yes, but much weaker than an HTM table | Yes, but much weaker | ATM table: yes, but weaker. STM table: refused | Yes, but weaker | Yes, but much weaker |
| CW table (`gen K --metric cw`) | Refused | Refused | Refused | Refused | Yes |

A QTM table is generated with the same tools and has the same size as the HTM table of its k. `auto` picks a base two above the HTM one for the same k (h0: 9, h7: 11), from the QTM depth distributions; it was not tuned by solve speed. Its trailer records the metric as the layout `h48-qtm`, so a build without QTM support refuses the table instead of treating its values as HTM bounds. A metadata sidecar for a QTM table reads `k base qtm`. `gen check`, `gen derive` and `gen compare` keep and compare the metric.

In QTM, each `solved` line reports the QTM length and ends with it, for example `(22q)`, and the summary line ends with `metric qtm`; for one scramble the length is printed as `22q`. JSON output reports `length` in the search's metric and adds a `metric` field (`"htm"`, `"qtm"`, `"atm"`, `"stm"` or `"cw"`) in every metric. The search keeps the 18 face turns in canonical order, charges a half turn two moves, and tries only lengths of the parity of the cube's corner permutation. A solution is printed in canonical form: two equal quarter turns where the two search directions meet become one half turn of the same QTM length.

God's number is 20 in HTM and 26 in QTM: the superflip needs 24 quarter turns, and the superflip composed with the four-spot pattern needs 26.

Measured on the 48-core server (2026-11-16, h7 tables copied into RAM with transparent huge pages, `solve -c 1 -t 48`, the first 50 states of `testdata/random_state.txt`): QTM on a QTM h7 (base 11) took 29.1 ms per cube on average (median 18.5 ms, 79 M nodes per cube), against 19.6 ms (median 11.0 ms) for HTM on the HTM h7. QTM on the HTM h7 took 549 ms per cube on the first 10 states, 19 times as long as with the QTM table. The states were 18 to 22 quarter turns from solved (21 for 27 of them). With the QTM h7, the superflip took 0.87 s (24 quarter turns) and the superflip composed with the four-spot 56 s (26). These are single runs on a machine shared with other work, not benchmarks.

## Axial-turn metric

With `--metric atm`, `solve` and `bench` count axial turns (ATM): turns of two opposite faces, by any amounts, are one move together. `U`, `U D'` and `U2 D` are one move each, `R L' F` is two. There are 45 such moves, 15 for each of the three axes, and the length of a solution is the number of its runs of turns about one axis.

```sh
target/release/gen 7 --metric atm
target/release/solve --metric atm "R U R' U' F2"
```

An ATM search needs an ATM table. ATM distances are at most the HTM distances, so an HTM or QTM table would claim too much and miss solutions; `solve` refuses it. An ATM table has the size of the HTM table of its k. Up to h10, `gen` packs it more densely (`--codes dense`, the trailer layout `h48-atm-dense-halves`): in 5 bits it has four entries, not two and a half, and each stands for fewer positions. On an h7 that made ATM solves of random cubes 2.5 times as fast (73% fewer table lookups). A few kinds of cubes take about twice as long instead: those with all edges solved, and those that a half turn of the whole cube leaves as they are. Only ATM and [STM](#slice-turn-metric) solves can use such a table, and `gen derive` and `gen compare` cannot. With `--codes min` (or for h11) `gen` makes the layout of the other metrics (`h48-atm`): it also bounds every other search, since an ATM distance is at most that of any other metric, only less tightly than a table of that metric. Files made before the dense layout are of this kind and remain usable; programs from before it refuse a dense table. `auto` picks base 6 for h0 to h4, 7 for h5 to h9 and 8 for h10 and h11: each length has about 28 times the positions of the one before, so a base one higher takes much longer to generate (8 times at h7, 15 to 30 times for small tables). The bases for h0 to h4 were chosen by counting table lookups, those for h5 to h7 by solve time (base 7 took 12%, 23% and 46% less than base 6), all on the `min` layout; those above are extrapolated. On a dense h4, base 7 takes 27% less time per solve than base 6, but 58 s to generate instead of 3 s (16 threads).

Output is as in QTM, with `a` for ATM: a `solved` line ends with the ATM length, for example `(14a)`, the summary line with `metric atm`, and JSON has `"metric":"atm"`. Solutions are written as face turns, `U` before `D`, `R` before `L`, `F` before `B`. A shortest solution in ATM can have more face turns than an HTM-optimal one: only the axial turns are fewest.

Every position has an ATM solution of at most 20 moves, since an HTM solution has at most that many. Searches and `--max-length` therefore go up to 20; the exact maximum is not known to this project, and is likely lower. The first 50 states of `testdata/random_state.txt` took 13 (eight), 14 (41) or 15 (one) axial turns.

Measured on an 8-core Ryzen 7 9700X with 16 threads (2026-12-30, single runs, not benchmarks): an ATM h7 (base 7, dense) was generated in 63 s (53 s with `--codes min`), and `solve -c 1` on it took 12 ms per state on average over those 50 (13 M nodes per cube). The superflip took 0.06 s: 14 axial turns. On an h3 (base 6, 232 MiB, generated in 8.5 s) with 4 threads of an 8-core Apple M2, 12 other random states took 0.12 s each.

The ATM search (`src/atm.rs`) tries the 45 axial turns, not single faces. It was checked against brute force: lengths up to 7, all solutions up to 6 moves of short scrambles, and the tables of small bases.

## Slice-turn metric

With `--metric stm`, `solve` and `bench` count slice turns (STM): every turn of a face or of a slice (`M`, `E`, `S`) is one move, half turns too. There are 27 such moves. `M` turns the slice between `L` and `R` the way `L` turns, `E` that between `U` and `D` the way `D` does, and `S` that between `F` and `B` the way `F` does.

```sh
target/release/gen 7 --metric stm
target/release/solve --metric stm "R U M' U2 S E"
```

A solution has one name for each move, so that it has as many moves as its length: `U' F2 M U' R' (5s)`. A slice takes the centres along, and the moves after it are named as the cube is held then: `M U` turns the face that was at the back before `M`. That is how you would do them, and how a scramble with slices is read. The text for one scramble and JSON (`turns`) also give the solution in face turns, written as if the centres never moved: `R L' B` for `M U`. The cube is solved when each face has one colour, whichever way it is held at the end.

An STM search needs an STM or an ATM table: its distances are at least those of ATM and at most those of HTM, so that an HTM table would claim too much. An STM table has the size of the HTM table of its k and, up to h10, the dense layout of ATM tables (`h48-stm-dense-halves`; `--codes min` makes `h48-stm`, which HTM, QTM and CW searches can read too). On an h3 with base 8, the dense layout made STM solves of random cubes 2.4 times as fast. `auto` picks base 7 for h0 to h2, 8 for h3 to h8 and 9 above: each length has about 19 times the positions of the one before, so that a base one higher takes 10 to 30 times as long to generate. Those for h1 to h5 and h7 were the fastest to search on random cubes; those for the others are extrapolated. (An h7 with base 9 took 16 minutes to generate instead of 35 s, and 25% longer per solve.)

Output is as in QTM, with `s` for STM: a `solved` line ends with the STM length, for example `(16s)`, the summary line with `metric stm`, and JSON has `"metric":"stm"`. Every position has an STM solution of at most 20 moves, since an HTM solution has at most that many. Searches and `--max-length` therefore go up to 20; the exact maximum is not known to this project. The first 50 states of `testdata/random_state.txt` took 15 (four), 16 (36) or 17 (ten) moves.

Measured on an 8-core Ryzen 7 9700X with 16 threads (2026-12-31, single runs, not benchmarks): an STM h7 (base 8, dense) was generated in 35 s, and `solve -c 1` on it took 50 ms per state on average over those 50 (median 21 ms, 45 M nodes per cube), about four times as long as [ATM](#axial-turn-metric) on its h7. The superflip took 0.4 s: 16 moves. The same moves as [generators](#slices-and-wide-moves), on a table of the same size and base, took 1.4 times as long as STM with 16 threads and 1.8 times with one (24 random cubes, 1.9 GB); on an 8-core Apple M2 with 8 threads 1.6 to 1.8 times (0.5 GB).

The STM search is the ATM search (`src/atm.rs`) with 18 of the 45 axial turns charged two moves: `U D'` turns a slice, `U D` and `U D2` do not. It was checked against brute force: lengths up to 8, all solutions up to 6 moves of short scrambles, and the tables of small bases; and against the search with generators on deeper cubes.

## Clockwise turns only

With `--metric cw`, `solve` and `bench` use the six clockwise quarter turns `U D R L F B` and nothing else: a half turn is two moves (`U U`), a counterclockwise turn three (`U U U`), and the solution has the fewest such turns.

```sh
target/release/gen 7 --metric cw
target/release/solve --metric cw "R U R' U' F2"
```

This is not a metric in the mathematical sense: the way from one position to another is not as long as the way back. The scramble `U` needs three turns, `U'` one. So a CW table is generated with counterclockwise turns from the solved cube, and holds the number of clockwise turns back to it. A cube and its inverse are not equally far from solved here, but a cube and the mirror image of its inverse are, which lets the search still work from both ends.

A CW table gives CW searches the best bounds, and serves no other search. The tables of the other metrics are valid for a CW search too, since a clockwise turn is a move in each of them, but much weaker. A CW table has the size of the HTM table of its k and the trailer layout `h48-cw`. Its base can be up to 16 (12 in the other metrics). `auto` picks base 11 for h0, 12 for h1 and h2, 13 for h3 and h4, 14 for h5 to h7, 15 for h8 to h10 and 16 for h11; those up to h7 were chosen by solve time, the others are extrapolated. A base more takes 4 to 5 times as long to generate, and a CW table is always made by depth-first passes, h0 and h11 included.

Output is as in QTM, with `c` for CW: a `solved` line ends with the length, for example `(27c)`, the summary line with `metric cw`, and JSON has `"metric":"cw"`. Solutions are written turn by turn, `U` before `D`, `R` before `L`, `F` before `B`.

Every position has a CW solution of at most 60 turns, since an HTM solution has at most 20 moves of at most three turns each. Searches and `--max-length` therefore go up to 60; the exact maximum is not known to this project, and is likely far lower. The 500 states of `testdata/random_state.txt` took 23 to 29 turns, 27.1 on average. The superflip takes 28: its 672 solutions are a single one, made on the cube held in any of 24 ways and begun at any of its 28 turns.

Measured on an 8-core Ryzen 7 9700X with 16 threads (2026-12-30, single runs, not benchmarks): a CW h7 (base 14) was generated in 47 s, and `solve -c 1` on it took 290 ms per state on average over those 500 (median 181 ms, at most 3.0 s; 176 M nodes per cube), and 148 ms for the superflip. On two Xeon X5650 with 24 threads the same table took 469 s. The best number of lanes is smaller than in the other metrics, so the default is 16 without a tune record. With that many threads the table's memory is the limit: a CW search reads it more than once per node.

Expect a CW solve to take several times as long as one in another metric on a table of the same size (four to five times HTM on those 500 states and h7). To search two turns deeper takes about 29 times as long. On an ATM h7, a state that took 2.4 s with the CW h7 was not solved in 40 s.

The CW search (`src/cw.rs`) was checked against brute force: lengths up to 14, all solutions up to 10 turns, and the tables of small bases.

## Generators of your own

With `--generators`, the moves are not face turns but any move sequences you give, separated by commas. `U L` and `F R B`, for example, generate the whole cube group, so every cube can be solved with these two alone:

```sh
target/release/gen 7 --generators "U L, F R B" --metric qtm
target/release/solve --generators "U L, F R B" --metric qtm "U L U L F R B"
```

`--metric` says what counts as one move:

| `--metric` | One move is | Example with `U L, F R B` |
|---|---|---|
| `htm` (default) | A generator repeated any number of times, in either direction | `(U L)10` and `(F R B)6'` are one move each |
| `qtm` | A generator or its inverse | `(U L)10` is ten moves, `(F R B)'` one |
| `ctm` (or `cw`) | A generator as it is written | `(U L)'` is not a move; `(U L)104` does the same in 104 moves, as `U L` has order 105 |

The turns of the faces and slices, `U, D, R, L, F, B, M, E, S` in `htm`, count as [`--metric stm`](#slice-turn-metric) does, but take 1.4 to 1.8 times as long as it with a table of the same size and base. There is no axial-turn metric for generators, but the turns of an axis can be generators themselves: `U, D, U D, U D', U D2, U2 D` and the same for `R L` and `F B`, in `htm`, count as [`--metric atm`](#axial-turn-metric) does. That is about 1.7 times slower than `--metric atm` with a table of the same size.

The solution has the fewest such moves, not the fewest face turns. A `solved` line writes it in the generators, `(U L)2' (F R B)`, where a count and a prime mean repeats and the inverse; the text for one scramble and JSON (`turns`) also give its face turns. JSON also has the `generators` in its last line, or in the object of one scramble.

A generator is a sequence of [the moves of a scramble](#solve-scrambles), `U R2 F'` or `r U`, with groups in parentheses if you like: `(R U R' U')3`. A scramble can have groups too when `--generators` is given. Generators that do the same as another move of the set, or nothing, are left out. If the moves are those of the six faces, the usual tables and searches are used, and solutions are written as usual.

Cubes one move from solved can be far from it in `ctm`: after the scramble `U L`, the way back with `U L` alone is `(U L)104`.

Generators need not reach every position. A cube that they cannot solve is an input error, found before the search; `-v` shows how many positions they reach. With at most two million positions, `solve` needs no table: it goes through all of them at the start. `U L` alone has 105.

### Slices and wide moves

`M`, `E`, `S` and wide moves can be generators, alone or in sequences:

```sh
# Three faces, and the slice between R and L.
target/release/gen 7 --generators "R, U, F, M"
target/release/solve --generators "R, U, F, M" "R U M' U2 F M"
# M and U alone need no table:
target/release/solve --generators "M, U" --metric qtm "M' U M U2"
```

They turn the centres, so that the moves after them are made with the cube held another way: after `M`, `U` turns the face that was at the back. The solution is written that way, move by move as you do it. Its face turns (`turns`) are written as if the centres never moved, `M` as `R L'`. The cube is solved when each face has one colour, whichever way it is held at the end.

If all six faces are generators, wide moves make nothing shorter: `r` does the same as `L`, but for how the cube is held. Only one of the two is a move then, `L` if both are given. In a set without all faces, such as `R, U, r`, `r` is a move of its own.

### Rotations

`x`, `y` and `z` can be generators too, alone or in sequences such as `U x`:

```sh
target/release/solve --generators "R, U, x" --metric qtm "F U"
# Half turns of one face, and rotations: no table needed.
target/release/solve --generators "U2, x, y" "R2 F2"
```

A rotation counts as a move, like every other generator: `x2` is one move in `htm` and two in `qtm` and `ctm`. So with `R, U, x`, the solution of `F` is `x U'`, two moves. To have rotations for free, leave them out and give every face that they bring to one of yours: `R, U, x` without counting `x` is `R, U, F, D, B`.

The cube is solved in whichever way it is held at the end, so no solution ends with a rotation. If the moves are the same however the cube is held, as with all six faces, rotations make nothing shorter and are left out. Rotations alone are not a set of generators, as they change nothing.

### Tables for generators

A table is for one set of moves: another set or another metric needs another table, and `solve` says so when they differ. The order of the generators and the way they are written do not matter. Its size depends on K and on the symmetries of the set, the rotations and reflections of the cube that turn its moves into one another:

- Without any, as with `U L, F R B`, it has 19 MiB times 2^K.
- With symmetries it is smaller by about their number: `R, U` in `qtm` has 4, `U, R, F` has 6, and all faces with all slices have 48, which leaves 0.4 MiB times 2^K. So K can be up to 17, and `gen` says how large the table is.
- It is twice as large if the inverse of some move is no move, as in `ctm`, unless a symmetry turns every move into an inverse, as with all six faces.

A step of K halved the nodes searched with `U L, F R B` (K = 1 to 5 in `qtm`, 1 to 4 in `ctm`) and took about half off the time, so take the largest that fits in memory.

`auto` estimates the base from the number of positions within each number of moves, and from how many of the table's entries the set can reach. A larger one takes longer to generate: each step multiplies that time by about the number of moves that can follow a move. One that is too large makes a worse table. The table is generated in memory. `gen check` works on it; `--parts`, `--codes`, derived tables, `gen derive` and `gen compare` do not, nor do shared memory segments and `bench`. The web page has no generators.

### What to expect

That depends on the set. The search knows which moves lead to the same position in another order, which moves are one move apart and what the symmetries of the set are, so sets with many of these are fast. On an 8-core Apple M2 (2026-12-31, single runs, not benchmarks):

| Generators | Metric | Table | Generated in | Cubes | Solutions | Time per cube |
|---|---|---|---|---|---|---|
| `U, D, R, L, F, B, M, E, S` | `htm` | K = 10, 0.5 GB | 66 s | Six random ones | 16 or 17 moves | 0.1 to 1.7 s, 0.4 s on average |
| `R, U, M` | `qtm` | K = 4, 0.2 GB | 1 s | Six, after 40 random moves of the set | 11 to 22 moves | 0.1 to 13 ms |

The usual solver took 1.1 s on average for the same six random cubes in face turns, 17 or 18 of them, with an h4 (0.45 GB).

`U L, F R B` has none of that. On an 8-core Ryzen 7 9700X with 16 threads (2026-12-30, single runs, not benchmarks), six random cubes took:

| Metric | Table | Generated in | Solutions | Time per cube |
|---|---|---|---|---|
| `qtm` | K = 8, 5 GB | 108 s | 41 or 42 moves | 25 to 123 s, 67 s on average |
| `ctm` | K = 7, 5 GB | 69 s | 60 to 65 moves | 4 to 175 s, 83 s on average |

In `htm` the 193 moves of these two make a random cube much harder: one was not solved in 270 s with K = 8. On the M2 with K = 5 (0.6 GB), scrambles that need 9 moves took less than a second, and those that need 10 took 4 to 166 s. Cubes near to solved are quick in every metric: with K = 5 on the M2, scrambles that need 32 moves in `qtm` took 0.07 s.

Sets whose moves do not do the same whichever way the cube is held, like `R, U, M`, take more lookups per move, one for each way in which it can end up solved.

`--all-optimal`, `--plus` and `--max-length` work as [below](#all-solutions), up to 250 moves, with one difference: any two different sequences of moves are different solutions, also when they differ only in the order of moves that commute. Sequences that come to a position twice are left out, and in `htm` so are those with the same generator twice in a row.

The search (`src/generators/`) was checked against brute force: eighteen sets in the tests, and once about 2,000 random sets of up to 34 generators in all three metrics, with 79,000 shortest solutions and 49,500 lists of all solutions. So were about 800 random sets with slices and wide moves, against a model that turns the 54 stickers in space, centres included, with 31,000 shortest solutions and 9,500 lists; and 650 more, half of them with symmetries, on tables with K up to 7, with 26,000 shortest solutions and 7,800 lists. Another 430 sets, most of them with rotations, were checked against the same model, with 17,200 shortest solutions and 5,160 lists. The turns of the axes as generators gave the lengths of `--metric atm` for 60 cubes. The turns of the six faces as generators gave the lengths of the usual searches.

## All solutions

By default `solve` prints one optimal solution per cube. The shortest algorithm is not always the easiest to execute, so `solve` can also list every distinct solution up to a length:

```sh
# Every optimal solution:
target/release/solve --all-optimal "R U R' U' F2 D L2 B"
# Every solution of at most one move more than optimal:
target/release/solve --plus 1 "R U R' U' F2 D L2 B"
# Every solution of at most 12 moves, for each scramble of a file:
target/release/solve --max-length 12 < scrambles.txt
```

| Option | Lists |
|---|---|
| `--all-optimal` | Every optimal solution; the same as `--plus 0` |
| `--plus K` | Every solution of at most K moves more than an optimal one |
| `--max-length N` | Every solution of at most N moves. With `--plus K`, the smaller of the two limits |
| `--max-solutions M` | At most M solutions per cube; the default is 100000 |
| `--time-limit SECONDS` | Stop a cube's search after that time and list what was found; see [stopping a list](#stopping-a-list) |

The options work for one scramble and in batch mode, with `-t`, `-c`, `--json` and `--metric qtm`. Without them the output is what it was before.

### What a distinct solution is

- Two sequences that differ only in the order of adjacent moves of opposite faces are one solution, since such moves commute: `U D` and `D U`. It is listed once, with U before D, R before L and F before B.
- No two moves of one face follow each other, also after reordering commuting moves: `U D U'` is the one move `D`, not a solution of three moves.
- A sequence with a part that does nothing is left out: it is a shorter solution with a loop added. A sequence that solves the cube before its end is one example. Such a part is a contiguous run of moves equal to the identity, in any order of its commuting moves. The shortest have 8 moves (`U2 D2 R2 L2 U2 D2 R2 L2`), so this only matters from 8 moves above optimal.
- Everything else within the limit is listed, non-optimal solutions included. Among solutions of one length there is no ranking: they are sorted by length, then by their moves.

The solved cube has one solution, the empty one. Symmetric variants of a solution are different solutions and are all listed: the superflip has 4,416 optimal solutions of 20 moves.

### Output

In batch mode each cube gets a `solutions` line, then one `solution` line per solution, shortest first:

```text
solutions <index> <count> <optimal> <max> <nodes> <seconds>
solution <index> <length> <solution>
total <cubes> cubes wall <s> wall/cube <s> nodes/cube <n> threads <t> lanes <l> concurrency <c>
```

`<max>` is the length limit that was searched: the optimal length plus K, or N. `<optimal>` is `-` when the cube has no solution of at most `<max>` moves, which can only happen with `--max-length`. `<seconds>` runs from the cube's start to the end of its search. Every listed solution is replayed; a wrong one is reported as `BAD <index>` and makes the exit status 1.

For one scramble the solutions are grouped under one line per length:

```text
optimal  6 moves
listed   18 solutions up to 8 moves (verified)
6 moves: 6 solutions
  U2 D2 R2 L2 F2 B2
  ...
8 moves: 12 solutions
  U D' R2 L2 F2 B2 U D'
  ...
time     1.636 ms   (0.2 M nodes, 100 M nodes/s)
```

With `--json`, each cube is one object; for one scramble it has the same fields with `table`, `threads`, `lanes`, `scramble`, `ms` and `nodes_per_second`, without `type`, `index` and `ok`:

```json
{"type":"solutions","index":0,"count":2,"optimal":4,"max_length":4,"truncated":false,"stopped":null,"complete_length":4,"metric":"htm","by_length":[{"length":4,"count":2}],"solutions":[{"moves":"U2 D2 R2 L2","length":4},{"moves":"R2 L2 U2 D2","length":4}],"nodes":1380,"lookups":192,"seconds":0.000451741,"ok":true}
```

### The limit on the number of solutions

The number of solutions grows about 13 times per extra move, so a list is capped at `--max-solutions` solutions. A cube with more is never cut silently: its search stops, and the output says so.

| Output | A truncated list |
|---|---|
| Batch text | A line `truncated <index> <M> <complete>` after the cube's `solutions` line |
| Text for one scramble | A line `truncated: more than M solutions (--max-solutions); complete up to L moves` |
| JSON | `"truncated":true` and `"complete_length":L` |

A truncated list holds M solutions: all those of at most `<complete>` moves, and some of the next length. Raise `--max-solutions` or lower the length limit to get a complete list.

### Stopping a list

A list can take very long: every further move multiplies the search by about 13, and `--max-solutions` bounds the list, not the time. Two things end a list early and still print what was found:

- `--time-limit SECONDS` stops each cube's search that many seconds after its start. Fractions are accepted (`0.5`). It is not an error: the exit status stays 0.
- Ctrl-C (SIGINT) stops the lists being searched. The cubes of a batch that were not started are left out, the total line counts the cubes printed, and the exit status is 130. A second Ctrl-C ends the program at once. Without the list options Ctrl-C ends `solve` as before.

A stopped list is marked like a truncated one, with the reason and the largest length up to which it is complete:

| Output | A stopped list |
|---|---|
| Batch text | A line `stopped <index> time <complete>` or `stopped <index> cancelled <complete>` after the cube's `solutions` line |
| Text for one scramble | A line `stopped: time limit; complete up to L moves` or `stopped: cancelled; complete up to L moves` |
| JSON | `"stopped":"time"` or `"stopped":"cancelled"` (otherwise `null`) and `"complete_length":L` |

It holds every solution of at most `<complete>` moves and whatever was found of the longer ones. If no solution was found yet, the count is 0, `<optimal>` is `-` (`null` in JSON; for one scramble, `optimal  more than L moves`), and `<max>` is the limit as far as it is known. The search looks at the clock when a job of the cube ends and at the Ctrl-C flag once per round of its lanes, so it stops within milliseconds, not inside its inner loop.

```text
$ solve --table tables/h0 -t 4 --max-length 15 --time-limit 0.3 "R U F2 D L' B"
optimal  6 moves
listed   7145 solutions up to 15 moves (verified)
stopped: time limit; complete up to 14 moves
6 moves: 1 solution
...
```

### Limits and cost

Searches go up to 20 moves, God's number, to 26 quarter turns with `--metric qtm`, to 20 moves with `--metric atm` and `--metric stm` and to 60 clockwise turns with `--metric cw`; `--max-length` above that is refused, and `--plus K` stops there. In QTM the lengths are QTM lengths, all solutions of a cube have the same parity, and a half turn is written as one move (`U2`, never `U U`). In ATM the lengths are ATM lengths, and a loop is a run of whole axial turns that changes nothing. In STM turns of two opposite faces that are two moves (`U D`) are listed once, though `E' U2` is the same turn of both, and a loop can begin or end between the two. In CW the lengths are counts of clockwise quarter turns, a half turn is written as two (`U U`), and all solutions of a cube have the same parity, as in QTM.

A list costs more than one solution, because the search cannot stop at the first solution: it must finish the optimal length, and then each further length takes about 13 times the nodes of the one before. The table shows the 25 scrambles of each optimal length from the nissy benchmark sets on h7: nodes per cube, and the solutions of all 25 cubes together.

| Optimal length | One solution | `--all-optimal` | `--plus 1` | `--plus 2` |
|---|---|---|---|---|
| 16 moves | 0.7 M nodes | 2.0 M nodes, 27 solutions | 27 M nodes, 67 solutions | 373 M nodes, 453 solutions |
| 17 moves | 8.4 M nodes | 26 M nodes, 36 solutions | 362 M nodes, 278 solutions | not run |
| 18 moves | 63 M nodes | 344 M nodes, 140 solutions | 4,661 M nodes, 1,914 solutions | not run |

Times per cube, measured on the 48-core server with nothing else running (2026-11-20, h7 copied into RAM with transparent huge pages, 48 threads, `-c 1`, one run per cell): the 17-move scrambles took 3.8 ms for one solution, 12 ms for all optimal ones and 113 ms with `--plus 1`; the 18-move scrambles 21 ms, 107 ms and 1.41 s. The 16-move row was timed only with 16 threads while other work ran on the machine, so it is indicative: 1.5 ms, 5 ms, 33 ms and 0.37 s with `--plus 2`.

All threads work on one cube, as for a single solution (`-c 1`), or on the cubes of a batch. A search for a list does not use the solution-first job order, which only serves to find one solution sooner; pruning by table bounds is unchanged.

### Symmetric cubes

A cube with symmetries (a rotation or reflection that leaves it as it is) has its solutions in groups: the image of a solution under such a symmetry is another solution. A list then searches only one job of each group of first moves that the cube's symmetries map onto each other, and adds the images of every solution it finds. The list is the same as without this, and the search is shorter by up to the number of symmetries, 48 at most. Only the cube's own symmetries are used for this. A symmetry that takes the cube to its inverse is not, and neither are first moves that happen to reach equivalent positions: the single-solution search skips those too, but their solutions are different sequences that no symmetry gives back.

The superflip, which has all 48 symmetries, has 4,416 optimal solutions of 20 moves. Listing them on h7 with 48 threads took 6.7 G nodes and 3.1 s; without this reduction (the build before it) the same list took 260 G nodes and 98 s (48-core server with nothing else running, 2026-11-23, `-c 1`; two runs and one run). nissy-core, with the limit of its solution count removed, lists the same 4,416.

The lists were checked against brute force on short scrambles and on symmetric positions with 2 to 48 symmetries (`tests/all_solutions.rs`), and against nissy-core's lists on these sets (`solve_file h48h7 FILE 999999 K`, each solution put in the same order of commuting moves). Both programs list the same solutions: the 27, 36 and 140 optimal ones of the 16-, 17- and 18-move sets, the 67 and 278 up to one move above optimal of the 16- and 17-move sets, and the 453 up to two above of the 16-move set.

## Tune and benchmark

```sh
target/release/bench tune tables/htm-h7-base9
target/release/bench --help
```

The tune command measures how fast `solve` searches (nodes per second on random states, for about three minutes) with 8 to 48 lanes per thread, in its two modes (a batch, and one cube at a time on all threads) at 1 thread, half the threads and all threads, and writes the best lane count of each to a `<TABLE>.tune` record (the default of 24, unless another count is more than 1% faster: the measurement is no finer than that). `solve` takes the entry of its mode at the nearest thread count (nearest as a ratio: 4 threads use the entry of 8, not of 1). The best lane count depends on the CPU, mostly on its caches and on whether two threads share a core, so tune on the machine that solves, with nothing else running. A table on hugetlbfs (any mount, not only `/mnt/huge`) cannot hold small files, so its record goes to `tables/<NAME>.hugemeta.tune` in the build checkout, beside the optional `tables/<NAME>.hugemeta` metadata sidecar; rebuild on each machine so that path is local, and keep table names distinct across hugetlbfs mounts. `solve` and `bench` use a matching record unless `-l` is explicit. The built-in lane candidates end at 48, but explicit larger lane values are supported. The [measured lane study](../performance/PARALLELISM.md) has lane screens of one machine.

Records of the earlier tune command (those without the first line `# egg-solver tune 2`) are not used, and `solve -v` says so. That command counted the cubes that a stream of random states finished in six seconds, which on tables up to h9 is a handful at one thread, so its choice was close to chance; and it measured `bench stream`'s search, not the one `solve` runs. Run the tune command again to replace such a record.

The historical positional benchmark syntax remains supported. Use `bench --help` and each subcommand's help for named syntax, warm-up and measurement windows. Record the actual command with benchmark output.

## Table files

A table has pruning data and a 4 KiB metadata trailer containing k, base, distribution and checksum (and, for a [QTM](#quarter-turn-metric), [ATM](#axial-turn-metric), [STM](#slice-turn-metric) or [CW table](#clockwise-turns-only), the metric). Padding can separate data and trailer. `gen check TABLE` verifies stored integrity; a checksum alone does not prove that every bound is admissible.

| Load mode | Storage used during search | Notes |
|---|---|---|
| `--load copy` | Private RAM populated before searching | Does not keep reading the original file for lookups; still requires enough physical RAM |
| `--load map` | Read-only file mapping | Resident hugetlbfs data is RAM-backed; an ordinary file mapping can fault pages from disk |
| `--load shm` / `--shm` | Linux System V shared-memory segment | Reuse an existing segment or create one from the file |
| `--load auto` | Existing matching shared segment; otherwise the platform default | On Linux: map RAM-backed files, copy ordinary files; otherwise follow the platform default |

`EGG_SOLVER_LOAD` sets the mode. Mapping and shared-memory storage must remain unchanged while the solver uses it. Prefaulting touches mapped/shared pages at startup; `--prefault 0` defers that work until first use. Prefaulting is not a guarantee that an ordinary mapping can never be paged out.

The 1 GiB-page benchmark policy describes those recorded experiments. It is not a requirement to reserve huge pages for the small quick-start example.

Table files and shared-memory segments created before the project was renamed remain usable; the pruning data does not need to be regenerated.

## Shared memory on Linux

```sh
target/release/solve --shm-load tables/htm-h7-base9
target/release/solve --shm < testdata/random_state.txt
target/release/solve --shm-remove tables/htm-h7-base9
```

A segment persists until removal or reboot. An existing matching segment avoids reloading the table into a fresh private allocation. Metadata is checked on attachment; a mismatched segment is rejected by explicit shared mode. Keep the segment and table immutable during use.

A segment holds the table file's bytes, with the file's trailer (k, base, size, distribution and checksum) in its last 4 KiB. The trailer is written last, after the copied data's checksum is checked, so a segment without one is still loading or was interrupted. `--load auto` passes over a segment that does not match the table file and loads the file instead. A loaded segment is read-only: `ipcs -m` shows perms `400` (`600` while loading).

The segment key is the ASCII bytes "co" (`0x636f`, a legacy prefix kept for compatibility), then the table's k and base, one byte each: `ipcs -m` shows h7 base 9 as `0x636f0709` and h11 base 10 as `0x636f0b0a`. A QTM table's key has the top bit of the k byte set (`0x636f870b` for QTM h7 base 11), an ATM table's the bit below it (`0x636f4707` for ATM h7 base 7), a CW table's both (`0x636fc70e` for CW h7 base 14), and an STM table's the fourth bit from the top (`0x636f1708` for STM h7 base 8). A dense table's key has the third one as well (`0x636f6707`, `0x636f3708`). So tables of all metrics can be loaded at once. `--shm-key` (or `EGG_SOLVER_SHM_KEY`) selects another key, for example for two tables with the same k and base.

`--shm-pages 1g` requests only 1 GiB pages and fails if unavailable. The default page preference is `1g,2m,4k`; `-v` reports the selected size and fallback reasons. Huge-page allocation needs both permission (the configured huge-page group or `CAP_IPC_LOCK`) and enough free reserved pages. The program's preflight reports relevant limits: `kernel.shmmax`, `kernel.shmall` and `kernel.shmmni`, then the huge-page permission and free pool pages, or free memory for 4 KiB pages. Attaching an existing segment needs no free memory.

On a typical Linux host, the one-time root setup for huge-page segments looks like this; adapt it to the host and the loader's diagnostic:

```sh
# Permission: a group of yours as the huge-page shared-memory group
sudo sysctl vm.hugetlb_shm_group=$(id -g)
# Free pages: reserve N 1 GiB pages (or use hugepages-2048kB for 2 MiB pages)
echo N | sudo tee /sys/kernel/mm/hugepages/hugepages-1048576kB/nr_hugepages
```

A file in `/etc/sysctl.d` keeps the group setting after reboot. 1 GiB pages are most reliably reserved at boot with the kernel parameters `hugepagesz=1G hugepages=N`.

`ipcs -m` lists segments. Removal releases memory after the last process detaches. These system settings depend on the host; read the loader's diagnostic before changing them.

## Portable builds

On x86, replace the native target flags to build for another CPU:

```sh
RUSTFLAGS="-C target-cpu=x86-64-v4" cargo build --release --locked
RUSTFLAGS="-C target-cpu=x86-64-v3" cargo build --release --locked
RUSTFLAGS="-C target-cpu=x86-64" cargo build --release --locked
cargo build --release --locked --target aarch64-apple-darwin
```

The targets above require AVX-512-class features, AVX2/BMI2-class features, baseline x86-64, or Apple Silicon respectively. Cross-compilation also needs the target toolchain and linker. The portable fallback is available through the library's `scalar` feature for correctness/backend checks.

## WebAssembly

```sh
rustup target add wasm32-wasip1 wasm32-wasip1-threads
wasm/build.sh
```

This creates `wasm/dist/egg-solver.wasm` and `egg-solver-threads.wasm`. The wrapper supplies the required WASI interface for browsers and Bun:

```js
import { EggSolver } from './wasm/egg-solver.mjs';
const solver = await EggSolver.create({ wasm: 'wasm/dist/egg-solver.wasm' });
await solver.loadTable('h6');
// Or generate a small table with the recommended base:
// await solver.generateTable(4);
solver.solve("R U R' U' F2");
```

`solve` puts the selected workers on one cube and returns `{ moves, length, metric, nodes, lookups, seconds }`; `solveMany` uses independent cube lanes. `solveAll(cube, { plus, maxLength, maxSolutions, timeLimit, metric })` lists [every distinct solution](#all-solutions) up to a length (by default the optimal ones) and returns `{ solutions: [{ moves, length }], count, optimal, max_length, truncated, stopped, complete_length, by_length, metric, nodes, lookups, seconds }`. `timeLimit` (seconds) [stops the list](#stopping-a-list) with `stopped: 'time'`. With the threads build another thread can stop a running `solveAll`: `solver.cancelHandle` is `{ buffer, offset }` (the module's shared memory and its cancel word; `null` for the single-thread build), which can be posted to another thread, and the exported `cancel(handle)` there makes `solveAll` return what it found with `stopped: 'cancelled'`. Both take `{ metric: 'qtm' }` for the [quarter-turn metric](#quarter-turn-metric) (by default the table's metric: HTM for HTM tables), and `generateTable(k, base, { metric: 'qtm' })` makes a QTM table; `'atm'` in both is the [axial-turn metric](#axial-turn-metric), on ATM tables only, and `'stm'` the [slice-turn metric](#slice-turn-metric), on STM or ATM tables; `length` is in the solve's metric. `loadTable` accepts a path (Bun), a URL, a `File` or `Blob`, or the file's bytes. Inputs can be scrambles or 54-sticker facelet strings in U R F D L B face order, each face viewed from outside and read row by row (U with B at the top, D with F at the top, the side faces with U at the top); any six symbols can stand for the colors. The wrapper's facelet parser checks the representation. With the threads build, `progress(solver.progressHandle)` can be called from another thread while the solver's thread is busy (the single-thread build instead calls `solver.onProgress` with the same object while it works): it returns how much of a running `generateTable` is done, and for a running `solve` or `solveAll` the length that the current iteration searches and how many of its jobs have been taken up. `progressHandle`, like `cancelHandle`, is null in the single-thread build, whose memory no other thread sees.

### Bun

```sh
bun wasm/demo.mjs --table tables/h6 < testdata/random_state.txt
bun wasm/demo.mjs --gen 4:8 --random 5:1
bun wasm/demo.mjs --table tables/h6 --threads 8 --batch < scrambles.txt
```

The second command generates h4 with base 8 in memory and solves five random states.

### Browser

```sh
bun wasm/serve.mjs
```

Open the local URL printed by the server, or the public site, <https://egg-solver.arhan.sh/>. The page has one job. Type a scramble (also with wide moves, slices and rotations: the net then shows the cube as you hold it after them), or paint your cube's colours on an unfolded net (pick one of the six colours, then click or drag over stickers; the centres are fixed, white on top and green in front), and press **Solve**: the net gives way to a 3D cube that plays the shortest solution, one animated move at a time (an axial turn, such as `F' B2`, turns both faces at once). A slider and the moves themselves jump to any point of the solution, a play button replays it, dragging turns the cube around, and **Edit cube** returns to the net. **Random scramble** fills in 25 random turns. A cube given as its 54 stickers can be pasted into the field too.

On load the page starts with every core the browser reports and prepares its table, with no choice to make: h4 with base 8 (464 MiB) on desktops, h3 (232 MiB) on phones, tablets and devices reporting 4 GB of memory or less; if one cannot be prepared it falls back to a smaller table, down to h2 and h0. A prepared table is exported as a table file (`EggSolver.exportTable`) and kept in the browser's IndexedDB, so later visits load it, checksum checked, in about a second instead of generating it again; tables of other kinds that earlier versions of the page kept are deleted. With the WebAssembly build in Bun at 14 threads on the EPYC VM, 12 random states (all 18 moves) took a median of 3.5 s each with h4 base 8, 2.1 s with h4 base 9, 4.9 s with h3 and 7.8 s with h2; base 9 took about 90 s to build against 9 s for base 8, which is why the page uses base 8. [The h4 study](../comparisons/TABLE_ANALYSIS.md) records the base tradeoff. Most cubes take seconds; the few that need 19 or 20 moves can take minutes. While a solve runs the button reads **Stop**, which ends the solver's worker and starts a new one that reloads the saved table.

A thin bar under the selectors shows how far the page is, and only ever fills. While a table is prepared it runs once from empty to full, following the generator's steps, each weighted by the share of the time it took on an h4 table (measured in Bun with 8 threads, where the bar stayed within 4% of the share of the time; in Chromium, counting the start of the module, within 8%). While a saved table loads it follows the bytes read. While a cube is solved, the line under it names the length being tried (once the search has started on one), and the bar is an estimate, since nobody can know in advance at which length a search ends, or when in that length it finds a solution. The search tries one length after another; each takes about 14 times as long as the one before (about 300 times for two quarter turns, 28 times for an axial turn, 19 times with slices, 29 times for two clockwise turns), and the length with the solution usually has it after a small share of its jobs (a median 7%, but up to 68% in the 18 measured cubes). The bar is the time so far against that plus an estimate of what is left: the rest of the current length, and the lengths up to the usual length of a random cube (18 moves, 21 quarter turns, 14 axial turns, 16 with slices, 27 clockwise turns) up to where solutions are usually found, each length's time measured as it runs. For most random cubes it reaches 70 to 75% and then fills when the solution comes; for the few that are found late in their last length it waits near 75% for longer. The single-thread build calls out to the page whenever it has made progress (the module's `egg_solver.progress` import, `solver.onProgress` in the wrapper), and the threads build is read in its shared memory (`progress(solver.progressHandle)`), so the bar works with and without threads.

Every solution is checked on the page's own sticker model (`wasm/cube-model.mjs`), which also explains why a painted cube cannot be solved (a wrong count of a colour, an impossible piece, a twisted corner, a flipped edge or two swapped pieces) and outlines the stickers concerned. The 3D picture (`wasm/cube-3d.mjs`) is drawn in SVG without a library; `wasm/test.mjs` checks that the way it turns layers agrees with the sticker model, for all faces, wide moves and slices and for two opposite faces at once.

Two selectors under the field say what to search for. The first is how moves are counted: the half-turn metric, the [quarter-turn metric](#quarter-turn-metric), the [axial-turn metric](#axial-turn-metric), the [slice-turn metric](#slice-turn-metric) or [clockwise turns only](#clockwise-turns-only). The last four have tables of their own (h4 with base 10, 6, 7 and 12, or h3 or h2 on smaller devices), prepared when first chosen and kept separately, so a browser used for all five keeps five tables (2.3 GiB on desktops). The second is which solutions to find: one shortest solution, [all shortest solutions](#all-solutions), or all of up to 1 or 2 moves more than the shortest. In quarter turns, clockwise only or not, it offers up to 2 more instead: all solutions of a cube are odd or all are even there, so 1 more would list nothing new. A list holds up to 2000 solutions, says how many there are of each length, and any of them can be chosen and replayed. **Stop** ends a list and keeps what it found, with the length up to which it is complete (through the module's cancel word, `cancel(solver.cancelHandle)`; without threads nothing can reach a running list, so it ends by itself after a minute).

The page leaves out the rest of what the module can do: several cubes at once, a chosen thread count, other table sizes and loading a table file. Those are in the module's API (above) and in the command-line programs. In Bun with 8 threads on an 8-core Apple M2 (2026-11-16, single runs, nothing else running), QTM tables h3, h4 and h5 of base 10 took 85–91 s each to generate, against 14 s for HTM h4 base 8; QTM h4 base 11 was still generating after 7 minutes. On six random states they took 3.1–54 s (h3), 1.7–17 s (h4) and 0.6–15 s (h5) per state, against 1.9–6.9 s for HTM solves on HTM h4 base 8; a QTM solve on that HTM table took 47 s on the state the QTM h4 solved in 1.7 s. In the same setup (2026-12-29), CW tables h4 and h3 of base 12 took 8 s and 7 s to generate, and four random states 1.1–14 s (h4) and 1.2–49 s (h3) each. CW h4 of base 13 took 41 s, and the states 0.8–7.1 s; the page uses base 12 for the shorter wait.

### Tables

The wasm32 build supports h0–h6. Each Rust allocation must fit below `isize::MAX` (2 GiB), so h7 is rejected even though wasm32 has a larger overall address space. The table and the module's other allocations must also fit the host's memory limits. Large tables are normally generated with native `gen` and then loaded.

### Threads

Browser threads need `SharedArrayBuffer` and cross-origin isolation. The local server supplies the required COOP/COEP headers, and the public site, egg-solver.arhan.sh, receives them from Cloudflare because GitHub Pages cannot set headers. The solver runs in a Web Worker because its thread waits cannot run on a browser's main thread. On a host that cannot send the headers, such as a plain `github.io` deployment, the page registers `wasm/coi-sw.js`, a service worker that adds them, and reloads once; where a browser refuses it, the page uses one thread. Bun supports the threaded wrapper without those HTTP headers.

The wrapper initializes the module and worker pool. Other hosts must call the module's `_initialize` once before any other export, then `egg_solver_after_initialize` if the module exports it (modules built with Rust 1.100 or later, whose wasi-libc supplies `_initialize`). See `wasm/src/lib.rs` and the JavaScript wrapper when embedding it directly.

### Tests

`scripts/check.sh` runs the library tests in WebAssembly under wasmtime and `wasm/test.mjs` (both modules in Bun) when those tools are installed. The wasmtime runner needs wasi-threads support (wasmtime 44 or older; set `WASMTIME=path` to choose a binary). Missing tools are reported, not counted as passing.

### Performance records

Historical V8/Bun timings, generation times and engine warm-up experiments are kept under [Historical measurements](#speed). They are not predictions for a current browser or laptop. [Performance studies](../performance/README.md) indexes the measured native and WebAssembly evidence.

## Library use

`Cube::from_bytes`, symmetry-coordinate lookups and `cube_from_edge_key` return `Option` for invalid input. Table and solver internals are exposed through read-only accessors. `H48Table::from_memory` checks the metadata and allocation size; `get` returns `None` for an invalid index.

`H48Table::open_copy` loads the table into private RAM and is safe. APIs that map files or attach shared segments are `unsafe`: the backing storage must remain unchanged and untruncated while the table exists, including changes by other processes. The command-line mapped and shared modes require the same condition; `--load copy` avoids that dependence after loading. File-backed generation requires exclusive access to its output paths. [Safety](../safety/README.md) describes the undefined-behavior evidence and its scope.

The packed-coordinate and table encodings require a little-endian target; big-endian builds are rejected at compile time.

[Every distinct solution](#all-solutions) of a cube up to a length comes from `Solver::all_solutions` (one thread, the reference search) or `lanes::share::all_solutions` (all threads on one cube, or a batch), with the limits in `solutions::Options` and the list in `solutions::Solutions`.

## Historical measurements

These records were measured during development on the project's Zen 5 server and were previously kept in an earlier edition of this guide (dated 2026-11-07). Each block links the record of the commit that introduced the figures. Later source changes, lane defaults and engines can give different results; they are not predictions for another machine.

<details>
<summary>Native table sizes, generation times and solve rates (recorded 2026-11-04)</summary>

| RAM     | table | size     | generation | cubes/s, 1 core | cubes/s, 8 cores |
|---------|-------|---------:|-----------:|----------------:|-----------------:|
| 4 GB    | h6    | 1.8 GiB  | 40 s       | 1.2             | 9.3              |
| 8 GB    | h7    | 3.6 GiB  | 1 min      | 2.2             | 17               |
| 16 GB   | h8    | 7.3 GiB  | 5.5 min    | 4.0             | 29               |
| 32 GB   | h9    | 14.5 GiB | ~7 min     | ~7.5 (est.)     | ~55 (est.)       |
| 64 GB   | h10   | 29 GiB   | ~9 min     | ~14 (est.)      | ~105 (est.)      |
| 96+ GB  | h11   | 58 GiB   | ~25 min    | 25.6            | 197              |

Measured on 8 cores of a Zen 5 server (one L3 domain): generation including writing the file to a slow disk (~140 MB/s), and solves of random positions per second (an average: the hardest positions take several times longer than typical ones). h9 and h10 are estimates: their speeds follow the measured h8 -> h11 trend, and their generation costs about h8's plus the writing (h9 was generated in 4 parts, in 13 minutes). h11 is generated differently (by BFS), needs its 58 GiB of RAM to generate too, and took 4.4 minutes on 48 cores. Generation needed about the table's size in RAM plus 0.3 GB; `--parts 2` halved that, at up to twice the time. A table that does not fit in RAM is read from disk on every miss, hundreds of times slower. Source: [d4125fd](https://github.com/ArhanChaudhary/egg-solver/commit/d4125fd510afd197cc495d22f43ab1f257644d90).

</details>

<details>
<summary>Shared-memory attach time and page size (recorded 2026-11-05)</summary>

h7 attached in 0.00 s on 1 GiB pages, against 28 s to copy it from a ~140 MB/s disk, and solved as fast as from a hugetlbfs map of the same table. On 4 KiB pages the search was much slower (h7: 27% fewer solves/s at 1 thread, 32% at 48 threads, than on 1 GiB pages; attaching mapped 0.95 million pages in 0.6 s). The solver warns when a segment is on 4 KiB pages. Source: [6ae0bb2](https://github.com/ArhanChaudhary/egg-solver/commit/6ae0bb2388e3dd928bb2ad50ffe99d0de7d727e7).

```text
$ solve --shm-load /mnt/huge/h7
segment 0x636f0709 shmid 42: h7 base 9, 4.00 GiB on 1 GiB pages, loaded from /mnt/huge/h7 in 0.10s
$ ipcs -m
------ Shared Memory Segments --------
key        shmid      owner      perms      bytes      nattch     status
0x636f0709 42         super      400        4294967296 0
```

</details>

<details>
<summary>WebAssembly timings (recorded 2026-11-04 and 2026-11-05)</summary>

<a id="speed"></a>

Time per random-state cube, one at a time, mean and median of 10 cubes (h4: 5), on Zen 5 cores (8 threads: one L3 domain), in V8 (Chrome's engine; measured in Node 26) and in Bun (JavaScriptCore, Safari's engine):

| table     | size     | runs in                     | made by                    | 1 thread: V8     | 1 thread: Bun    | 8 threads: V8    | 8 threads: Bun   |
|-----------|---------:|-----------------------------|----------------------------|------------------|------------------|------------------|------------------|
| h0..h3    | ≤ 0.2 GiB| any browser                 | the module: h0 in 2.5 s    | short scrambles  |                  |                  |                  |
| h4 base 8 | 0.45 GiB | any browser                 | the module: 75 s (8 threads: 13 s) | 21.6 s, 20.7 s |          |                  |                  |
| h5        | 0.9 GiB  | desktop browsers            | `gen 5 auto`               | 19.4 s, 10.3 s   |                  |                  |                  |
| h6        | 1.8 GiB  | desktop browsers            | `gen 6 auto`               | 12.6 s, 5.0 s    | 12.2 s, 4.9 s    | 1.6 s, 0.65 s    | 1.6 s, 0.65 s    |

Loading from a file took seconds (from a local server into headless Chromium: h6 3-13 s; `verify` adds a checksum pass).

100 depth-17 cubes on h6 (14.8M nodes each), one thread, `solveMany` / `bench` batch mode, on one Zen 5 core:

| build                              | time    | Mnodes/s |
|------------------------------------|--------:|---------:|
| native x86 (AVX-512, `simd.rs`)    | 21.7 s  | 68       |
| wasm in wasmtime 44                | 122 s   | 12.2     |
| wasm in V8 (Node 26)               | 124 s   | 11.9     |
| wasm in Bun 1.4.4 (JavaScriptCore) | 127 s   | 11.7     |

The WebAssembly build was about 5.7 times slower than the native x86 build in this record, with the same solutions and node counts. NEON was only run under qemu, which says nothing about speed. Two things mattered for WebAssembly speed:

- WebAssembly has no prefetch instruction: `prefetch::read_once` is a plain load there, which starts the cache miss just as well (+53% in wasmtime, +45% in V8). Lanes still paid off: 1 lane 200.6 s, 8 lanes 123.8 s, flat up to 64; the module used 16.
- V8 (Chrome) starts new code in its baseline compiler and gives a function optimized code only from its next call: a long first solve would run slowly to its end (187.7 s instead of 129.5 s). `loadTable` and `generateTable` therefore run a short warm-up (`warmUp`, then ~0.6 s), and all exports share one copy of the search loop. JavaScriptCore (Bun, Safari) moves a running loop to optimized code: in Bun the warm-up is skipped (126.5 and 127.2 s without it, 127.0 and 127.9 s with it).

With 8 threads (`egg-solver-threads.wasm`, one L3 domain), one cube at a time got 7.2-7.8 times the one-thread speed (h6: 88.6 Mnodes/s in V8, 90.7 in Bun; in headless Chromium 0.63-0.66 s instead of 5.15 s for the same cube), and generating h4 base 8 took 13 s instead of 75 s.

Node counts matched the native ones (h5, 20 random states: identical nodes, lookups and lengths natively, in wasmtime and in V8; h6, 100 depth-17 cubes: the same in Bun). Sources: [db0b8ac](https://github.com/ArhanChaudhary/egg-solver/commit/db0b8ac510361f067f8c08497a63e50c66d7061f) and [cc43b77](https://github.com/ArhanChaudhary/egg-solver/commit/cc43b7779fc239e7d5b6f6252ff4b33fcb584280).

</details>

## Development and publishing

[Development checks](../guide/DEVELOPMENT.md) covers checks, Miri and stress runs. [Publishing](../guide/PUBLISHING.md) describes the Pages workflow and local site build. Shell completions are available through `--completions` (bash, zsh, fish, elvish and powershell).
