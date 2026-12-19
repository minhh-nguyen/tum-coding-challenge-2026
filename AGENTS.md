# AGENTS.md

## Scope & hard rules

- My username is `minhh-nguyen`
- You can only edit the `src/user.rs`, you are not allow to edit other files
- You are not allowed to commit by yourself
- The entire submission is **`src/user.rs`** (single file uploaded). Put all code/helpers there; do not edit `src/table.rs`, `src/query.rs`, or `src/main.rs` (needed locally, not uploaded).
- `Cargo.toml`: Rust 2024, **std only, no dependencies**. Do not add crates.
- Must compile for the competition: `cargo build --release --target wasm32-wasip2`. The local machine may need `rustup target add wasm32-wasip2` first. Release build must succeed before finishing.
- Keep code clean, simple, and understandable; optimize for maximum estimation accuracy (competition target: top 10).
- Leaderboard is in `https://contest.tumuchdata.club/`

## How the submission works

- `build_statistics(table, statistics)` fills a **zero-initialized 16384-byte** buffer, without seeing queries. `estimate(statistics, query)` returns `(lower, upper)`.
- Official evaluation runs build and estimate in **separate processes**: only the 16 KiB statistics survive. No global/static carryover, no shared state. `estimate` must be a pure read of `statistics` + `query` (driver hands it a frozen copy).
- Table has exactly **5 columns** (`table.columns[0..5]`, `&[u32]` equal length). Any column can be filter (`c`), group (`g`), or sum (`s`), and one column can serve multiple roles. Statistics must work for all role assignments.
- Serialize integers explicitly (e.g. `to_le_bytes`/`from_le_bytes`); respect the 16384-byte budget.
- Code must be compiled successfully in `WASM` before submit.

## Workloads & scoring

- **Filter**: `g` unique (one group per row), `y=0`, positive sums → answer is `#rows with c > x`.
- **Group**: `y=0`, positive sums → answer is `#distinct g among rows with c > x` (needs filter/group correlation).
- **Having**: general `SELECT g ... WHERE c > x GROUP BY g HAVING SUM(s) > y` (also filter/group/sum correlations).
- Per-query score: `0` if `l > t` or `u < t` (miss, also if `l > u`); else `1 + (t+1)/(t+1 + (u-l))`. Workload score = `50 * mean` (max 100); total = sum of 3 workloads (max 300).
- Sample local data: ~4985 rows, 5 regular columns plus sample special columns `row_id` (unique 0..n-1) and `one` (constant 1); hidden workloads use similar real-world data. Statistics must handle arbitrary columns generically.
- Column file format: 4-byte little-endian count followed by `count` little-endian `u32` values.
- **The objective is the total score summed over all 3 workloads (max 300), not never missing**: a miss only costs points on that query/workload. One workload's score may drop slightly as long as the total score increases compared with the previous version. Always compare the total before and after a change with `make run_all`, and keep the change only if the total goes up.

## Commands

- Run all local workloads: `make run_all` (or `cargo run --release -- queries/*.txt`)
- Run one workload: `make run QUERY=queries/having.txt` (choices: `filter.txt`, `group.txt`, `having.txt`)
- Override statistics size locally: `STATISTICS_LIMIT=16384 make run_all` (default 16384; official limit is fixed 16384).
- No test suite; `make run_all` reports every query's true cardinality, estimate, score, hit rate, and timing. Verify the Wasm release build after changes.
