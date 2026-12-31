# egg-solver documentation

Use the native solver with a table you generate once and keep in RAM. The command-line solver reads scrambles; the browser interface also accepts facelet strings.

## Start here

| You want to… | Read |
|---|---|
| Build and solve your first cube | [Quick start](guide/QUICKSTART.md) |
| Choose a table and understand memory use | [Tables and memory](guide/OVERVIEW.md) |
| Find a command or option | [User guide](reference/USER_GUIDE.md) |
| Solve in the quarter-turn metric (a half turn is two moves) | [User guide: quarter-turn metric](reference/USER_GUIDE.md#quarter-turn-metric) |
| Solve in the axial-turn metric (turns of two opposite faces together are one move) | [User guide: axial-turn metric](reference/USER_GUIDE.md#axial-turn-metric) |
| Solve in the slice-turn metric (turns of the slices M, E and S are moves too) | [User guide: slice-turn metric](reference/USER_GUIDE.md#slice-turn-metric) |
| Solve with clockwise quarter turns only | [User guide: clockwise turns only](reference/USER_GUIDE.md#clockwise-turns-only) |
| Solve with move sequences of your own as the moves | [User guide: generators of your own](reference/USER_GUIDE.md#generators-of-your-own) |
| List every optimal solution, or every solution up to a length | [User guide: all solutions](reference/USER_GUIDE.md#all-solutions) |
| Compare measured solver performance | [Benchmarks](comparisons/README.md) |
| See how fast egg-solver is (time and nodes per solve, ns per node) | [Speed](performance/SPEED.md) |
| Understand lanes and parallel search | [How it works](guide/HOW_IT_WORKS.md) and [parallelism measurements](performance/PARALLELISM.md) |
| Review correctness and safety checks | [Safety](safety/README.md) |

## Evidence and development

The [benchmark catalog](BENCHMARK_CATALOG.md) lists measured studies and their raw records. [Experiment history](history/DELETED_EXPERIMENTS.md) preserves earlier work, including rejected ideas. Historical records keep their original dates and source versions; they are not current usage instructions.

See [reproduction](reproduce/README.md) to check recorded results, [publishing](guide/PUBLISHING.md) to build the documentation site, and [provenance](PROVENANCE.md) for source identities and evidence scope. Markdown is the editable source; `index.html` is the offline entry point.
