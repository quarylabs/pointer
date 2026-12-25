# Pointer

A native Rust pilot for a small slice of DuckDB SQL, **not** a drop-in replacement.
The CLI reads a batch from stdin in one in-memory session. Results are tab-separated,
without headers or escaping. No native DuckDB library, alternate engine or SQL subprocess.

```sh
cargo run --locked <<'SQL'
CREATE TABLE items(id INTEGER, price DOUBLE, label VARCHAR);
INSERT INTO items VALUES (1, 1.5, 'tea'), (2, NULL, 'water'), (3, 4.5, 'cake');
SELECT label, price * 2 AS total FROM items WHERE price > 1;
SQL
```

Expected rows: tea with 3.0 and cake with 9.0. The library exposes
`Session::execute` (batch) and `Session::execute_one` (one statement).

## Scope

The sqlparser DuckDB tokenizer feeds a subset parser with precedence climbing.
Column names bind to row slots before projection. The catalog, typed values,
casts and row executor are Rust. Tables support INT (i32), FLOAT, DOUBLE,
VARCHAR, BOOLEAN and NULL; inserts cast all rows before appending. Queries support
arithmetic, / vs //, % (NULL for a zero divisor), abs, comparisons, IS [NOT] NULL, simple WHERE, aliases,
comma products, VALUES, derived queries and UNION ALL. ORDER BY accepts
output names (including names from other UNION ALL branches) and one-based
positions, or ALL for every output column in order, with ASC/DESC and
NULLS FIRST/LAST (default last). Quote "all" to sort by a column of that name.
A nonnegative integer LIMIT applies after sorting the combined result.

range(end), range(start, end) and range(start, end, step) exclude the end.
Step defaults to one and can be negative but not zero. Ranges and intermediate
join products, and materialized UNION ALL results before LIMIT, are capped at
one million rows. WHERE supports three-valued AND.
Each comma-separated source can chain CROSS JOIN or INNER, LEFT, RIGHT,
FULL, SEMI and ANTI JOIN with ON. Nested loops test candidate pairs before
outer join NULL padding and WHERE filtering. SEMI and ANTI return only left
columns. No USING, lateral references, hash joins or filter pushdown.
Each SELECT can group by one input column after filtering. COUNT(*), COUNT(),
COUNT(expr), MIN(expr) and numeric SUM(expr) can project alongside expressions
of the group key or constants when grouped. Range values, counts and integer
sums use checked INT, not DuckDB's wider result types. Floating sums use DOUBLE.

Ungrouped SELECT items can use ROW_NUMBER(), RANK() and DENSE_RANK() with
inline OVER (optional PARTITION BY and ORDER BY expression lists). Ranking
runs after WHERE and before outer ordering and LIMIT. NULL keys group together
and sort last by default in either direction. ROW_NUMBER breaks ties in input
order; RANK leaves gaps after ties and DENSE_RANK does not. Results use INT
in this pilot. Use a derived table to rank grouped results or filter ranks.
Named windows, frames and QUALIFY are not supported.

CREATE TABLE AS SELECT materializes the query with its output names and
inferred column types, even for empty results. Use AS to name computed columns;
duplicate names and incompatible mixed types are rejected. Untyped NULL
columns default to INT.

SHOW TABLES lists the current transaction's tables in name order. DESCRIBE
table_name (also DESC or SHOW) returns column_name, column_type, null, key,
default and extra in declaration order. Use a parenthesized inspection as a
source, e.g. SELECT column_name FROM (DESCRIBE items). Only named tables in
the default schema are supported, not DESCRIBE SELECT or file paths.

ALTER TABLE can rename tables or columns, add or drop columns, change a
column type (optionally USING an expression), and set or drop constant
defaults. Added columns backfill existing rows. INSERT with a column list
uses defaults for omitted columns, otherwise NULL. UPDATE and DELETE accept
optional WHERE filters. Assignments read the original row, and failed casts
do not leave partial changes. DROP TABLE accepts IF EXISTS.
UPDATE ... FROM uses the same sources and joins as SELECT. Alias the source
for a self join. SET and WHERE see the original target and source rows.
The target/source product is limited to one million pairs. For duplicate
matches, all assignments are evaluated but only the last matching source
row supplies values. Do not rely on a particular order in DuckDB.

CREATE TABLE accepts inline and composite PRIMARY KEY and UNIQUE constraints
and column NOT NULL. Any NULL component is invalid for primary keys and
exempts a row from a UNIQUE check. ALTER TABLE ADD PRIMARY KEY checks existing
data. Key columns can be renamed but not dropped or retyped. Constraint names
are accepted but not stored. Writes check the final rows using temporary hash
sets, not persistent indexes; repeated single-row inserts can be quadratic.
Concurrent writes that would create duplicate keys fail at commit.
INSERT ... ON CONFLICT DO NOTHING skips rows conflicting with stored keys or
earlier accepted rows in input order. It requires a PRIMARY KEY or UNIQUE
constraint. Cast and NOT NULL failures still reject the whole statement.
Explicit conflict targets and DO UPDATE are not supported.

Each `Session::default()` creates an isolated database. `session.connect()`
opens a second connection to the same database, not to the caller's uncommitted
state. Statements autocommit individually unless enclosed in BEGIN and COMMIT
or ROLLBACK (each optionally followed by TRANSACTION). BEGIN snapshots the
catalog and rows. Writes copy affected tables on demand. Parse and execution
errors abort the transaction; COMMIT then rolls back, as does disconnecting.

Prepared statements are private to each connection. For example:
`PREPARE p AS SELECT $1, $1 IS NULL; EXECUTE p(NULL); DEALLOCATE p;`.
SELECT, VALUES, INSERT, UPDATE and DELETE accept expression parameters:
`?` in occurrence order, one-based `$1` or `?1`, or named `$x` with
`EXECUTE p(x := 42)`. Do not mix named and positional parameters.
PREPARE validates syntax and stores tokens, not a cached query plan.
EXECUTE binds scalar arguments as typed values and resolves tables and
columns against the current transaction. Preparing the same name replaces it.

Commits merge concurrent appends and changes to disjoint rows. Conflicting
row or schema writes are checked optimistically at commit, not necessarily at
the statement where DuckDB reports them. No savepoints or durability.

`SET threads = 4`, `SET GLOBAL worker_threads TO '4'` and `PRAGMA threads=4`
set a database-wide limit shared by connections, independent of rollback.
Read it with `current_setting('threads')` (INT in this pilot). RESET or SET
to DEFAULT restores Rust's available parallelism at database creation, capped
at 64. The pilot accepts integer counts from 1 to 64.

Range generation and non-aggregate, ungrouped filtering and projection
partition inputs of at least 32,768 rows into ordered slices when the array
of row headers fits in 8 MiB. Larger arrays stay on the calling thread to
avoid contention from allocating individual row buffers. The connection
processes one slice; all connections share up to `threads - 1` scoped helpers.
Changes apply to new reservations, not in-flight work. At 1, no helpers run
for new queries. Joins, aggregation and sorting remain serial. This is separate
from the test runner's concurrent connections.

This is a materializing prototype for small trusted inputs. No persistence,
optimizer, multi-key grouping or extensions.
Types are checked mostly at evaluation, not planned statically. Decimal literals
use f64, FLOAT casts round through f32, UNION ALL checks width but does not
infer a common type, and identifier, cast and error behavior are incomplete.
Prefer AS for aliases. No performance or general SQL compatibility claim.

## Reproduce the pilot

On Linux with stable Rust (edition 2024, 1.88+), GNU timeout and util-linux prlimit:

```sh
cargo test --locked
rev=0a7e8df597f639b8e9d582962b9ae329a76e38e9
curl -fsSL "https://codeload.github.com/duckdb/duckdb/tar.gz/$rev" |
  tar xz "duckdb-$rev/test/sql" "duckdb-$rev/data/csv" "duckdb-$rev/data/parquet-testing"
cargo run --locked --bin score -- "duckdb-$rev/test/sql" --fixture-root "duckdb-$rev/data/csv" --parquet-root "duckdb-$rev/data/parquet-testing" > score.tsv
```

Only the scorer with an explicit fixture root enables local CSV reads (Linux
5.6+ with openat2). Point it at the trusted pin's data/csv directory. The
CLI and default sessions have no file reader. Only single quoted literal
paths starting with `{DATA_DIR}/csv/` or `data/csv/` and ending in `.csv`
are supported. No URLs, globs, traversal, links, mount crossings, or writes.
Inputs must be regular UTF-8 files up to 4 MiB, 200,000 fields and 2,048
columns. Invalid input and unsupported options are errors, not skipped rows.

`SELECT * FROM read_csv('data/csv/people.csv')`, `read_csv_auto` and their
`FROM` shorthand use the same native reader. It handles double quotes,
doubled escapes, embedded newlines, and the options `header`, `delim`
(`sep`, `delimiter`), `skip` (physical lines), `nullstr`, `allow_quoted_nulls`,
`all_varchar`, `columns={'id':'int','name':'varchar'}` and `auto_detect`.
Detection is approximate: first unquoted comma, semicolon, pipe or tab
on the first nonempty line, an all-text/null first row as header, then
whole-column INT, DOUBLE, BOOLEAN or VARCHAR inference. Wider integers
and dates remain text. Use explicit options for ambiguous inputs.

Parquet is a separate opt-in: point `--parquet-root` at the trusted pin's
`data/parquet-testing`. The same Linux lookup restrictions and 4 MiB file cap
apply, with literal `{DATA_DIR}/parquet-testing/` or `data/parquet-testing/`
paths ending in `.parquet` (case-insensitive extension). Use
`SELECT * FROM read_parquet('data/parquet-testing/aws2.parquet')`,
`parquet_scan`, or a single-quoted path as the source. FROM shorthand works too.
A Parquet requirement needs a subsequent literal fixture path in SQL and a
completed scan. The reader cannot satisfy writer-only workloads.
Missing or unsupported inputs are not verified SQL errors.

The Rust Parquet decoder materializes all row groups, without pushdown.
Flat required or optional columns can contain booleans, floats, doubles,
integers fitting the pilot's INT (signed up to INT64, unsigned 8/16-bit),
UTF-8 strings or binary blobs. Optional INT32 columns annotated UNKNOWN
must contain only nulls. Uncompressed, Snappy, gzip and Zstandard pages
are supported, including delta-encoded UTF-8 strings. Text values are
validated even when a query would filter them out.
Limits are 2,048 columns, one million cells, 16 MiB per declared uncompressed
column chunk and 16 MiB total decoded text and binary data. Nested types,
decimals, dates, scan options and writes are out of scope.

The scorer inventories every .test and .test_slow recursively and checks the
two totals. Use the pinned tree, not just any directory with matching counts.
Each file runs in a separate Rust worker (256 MiB address space, 2 CPU seconds,
3 wall seconds). Only the harness uses process isolation. TSV reports the path,
passed record prefix, blank-line-delimited block count excluding comment-only
blocks, and PASS or the first failure. A comment can also delimit a single-line
loop or require directive. Counts are physical blocks, not expanded
iterations: a failure inside a loop reports the failing block and current
bindings, not the number of SQL commands executed. Read/worker errors are nonpasses
with unknown totals. CI compares whole-file passes against a fresh base run,
fails on regressions and uploads TSVs.

Only nonempty, fully checked files pass. Supported records: statement ok, single
queries with I/R/T width markers and tab-separated rows (nosort/none or rowsort/sort),
and statement error with an exact supported runtime message (integer overflow
or invalid numeric cast). Parse errors never satisfy expected errors.
A third statement token selects a named connection. A third query token
selects a named connection unless it is a sort style (valuesort remains
unsupported). Named and default connections share one database per file.
Sequential `loop i start end` (nonnegative i32 bounds, exclusive end) and
`foreach name value ...` can nest and run in the same session until `endloop`.
Bindings replace `{name}` or `${name}` in SQL only. Foreach supports literal
tokens, comma-separated tuples and the pinned signed, unsigned, integral,
numeric and alltypes collections.

`concurrentloop i start end` runs each iteration on its own scoped thread and
connection to the file's database. Workers inherit outer bindings but not
uncommitted changes. Sequential loops may run inside a worker. All workers
must finish successfully before the next record runs. Autocommit reads on
shared connections use snapshots; autocommit writes and commit publication
take the catalog lock. Scheduling and commit order are unspecified.
Nested parallel loops, named connections inside workers, more than 64 workers,
`concurrentforeach`, empty loops, exclusions, dynamic collections and control
flow like `continue` are nonpasses.
Single-line `require` checks use the worker target for `64bit`, `linux`,
`windows`, `notwindows`, `notmingw` and `notmusl`. One in-memory database per
file satisfies `skip_reload`, `noforcestorage` and `no_force_storage`.
Unmet or unknown requirements fail rather than skip. A file or loop body
with only requirements cannot pass.
Other directives including skips, labels, hashes and unsupported
expectations are nonpasses. Comparison uses exact text, NULL, boolean forms,
integer parsing and DuckDB's floating tolerance. This conservative subset can
reject valid upstream results; it does not implement the full SQLLogicTest runner.
See LICENSE.duckdb for upstream attribution.

| Stage | .test | .test_slow | Combined |
|---|---:|---:|---:|
| Arithmetic | 2/6173 | 0/905 | 2/7078 |
| In-memory pilot | 7/6173 | 0/905 | 7/7078 |
| Ordering, limits, range and aggregates | 12/6173 | 0/905 | 12/7078 |
| Table creation from queries and grouping | 19/6173 | 0/905 | 19/7078 |
| Explicit joins and ORDER BY ALL | 25/6173 | 0/905 | 25/7078 |
| Table changes and row mutations | 35/6173 | 0/905 | 35/7078 |
| Row reuse and bounded top-N sorting | 36/6173 | 0/905 | 36/7078 |
| Including sequential loops and platform requirements | 37/6173 | 0/905 | 37/7078 |
| Named connections and transactions | 51/6173 | 2/905 | 53/7078 |
| Concurrent loops | 52/6173 | 2/905 | 54/7078 |
| Query thread controls | 53/6173 | 2/905 | 55/7078 |
| Primary keys and uniqueness | 59/6173 | 2/905 | 61/7078 |

Whole-file counts are not a percentage of DuckDB functionality.
Some files (including test_filter_pushdown_duplicate, test_rename_col and
case_insensitive_caps) check only statement success, not query results.
