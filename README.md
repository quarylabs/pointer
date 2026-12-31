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

Expected rows: 3 (insert count), then tea with 3.0 and cake with 9.0. The library exposes
`Session::execute` (batch) and `Session::execute_one` (one statement).

## Scope

The sqlparser DuckDB tokenizer feeds a subset parser with precedence climbing.
Column names bind to row slots before projection. The catalog, typed values,
casts and row executor are Rust. Tables support TINYINT (i8), SMALLINT (i16),
INT (i32), BIGINT (i64), HUGEINT (i128), FLOAT, DOUBLE,
VARCHAR, BOOLEAN and NULL; inserts cast all rows before appending. Queries support
arithmetic, / vs //, % (zero divisor raises an integer error or yields floating-point NaN),
abs, comparisons, IS [NOT] NULL/UNKNOWN/TRUE/FALSE, IS [NOT] DISTINCT FROM, simple WHERE, aliases,
comma products, VALUES, derived queries and UNION ALL. ORDER BY accepts
output names (including names from other UNION ALL branches) and one-based
positions, or ALL for every output column in order, with ASC/DESC and
NULLS FIRST/LAST (default last). Use `SET default_null_order='nulls_first'`
or `RESET default_null_order` to change the session default. The alias
`null_order`, SET SESSION, PRAGMA assignments and direction-dependent modes
(`sqlite`/`mysql` and `postgres`) are supported. Explicit NULLS clauses
override the setting per key. This also applies to window ORDER BY.
Pointer has only a session default, so unlike DuckDB, unqualified assignments
and resets affect the same setting as SET SESSION and RESET SESSION.
Quote "all" to sort by a column of that name.
Single, ungrouped SELECTs without aggregates or windows also accept scalar
sort expressions such as `ORDER BY CAST(a AS INTEGER)`. Inside expressions,
input columns take precedence over SELECT aliases. Bare names still refer to
output columns. Computed keys are not output columns or ordinal targets.
After sorting the combined result, OFFSET skips rows and LIMIT caps the
remaining rows. Both accept nonnegative integers, alone or in either order.
Instead of LIMIT, use `FETCH FIRST [count] ROWS ONLY` (NEXT and ROW also
work). The count defaults to one. OFFSET accepts an optional ROW or ROWS.

WITH definitions are local to their query and can reference earlier definitions.
They support column aliases, nested scopes, CREATE TABLE AS WITH and INSERT INTO
… WITH. Only referenced definitions run; both MATERIALIZED and NOT MATERIALIZED
use the same materializing executor.

WITH RECURSIVE supports one anchor and one recursive member joined by UNION ALL.
Each iteration reads the preceding iteration's rows and casts its output to the
anchor types. The result must finish within 10,000 steps and one million rows;
an outer LIMIT does not stop recursion early. No recursive UNION DISTINCT,
USING KEY, mutual recursion or ORDER BY/LIMIT on the recursive union itself.

`SET integer_division=true` binds `/` like `//`: integer operands truncate
toward zero, while decimal literals still divide as floating-point values.
PREPARE keeps the mode from preparation; EXECUTE arguments use the current mode.
SET and SET SESSION override the shared SET GLOBAL value (initially false);
RESET removes the override. Built-in FDIV and WEIGHTED_AVG (WAVG) always
use floating division internally.

`sql_auto_complete('select strp')` is a table function returning ranked
`suggestion`, byte offset `suggestion_start`, `suggestion_type`, edit score
`suggestion_score` (BIGINT here), and nullable `extra_char`. It recognizes
partial SQL without executing it. User tables and columns reflect the current
transaction; built-in suggestions use [pinned DuckDB metadata](src/query/autocomplete/README.md)
and do not imply Pointer implements those functions. The optional
`max_suggestion_count` and `max_exact_suggestion_count` take nonnegative
integer literals. No filesystem completion or extension loading. Very long
or deeply nested inputs, unusual literals and malformed SQL may produce
incomplete or different suggestions.

Queries can start with FROM. Omit SELECT for all columns (`FROM items`),
or put the projection before WHERE (`FROM items SELECT label WHERE price > 1`).

Searched and simple CASE support nested results, optional ELSE (default NULL)
and first-match evaluation. Simple CASE accepts lists and comparisons such as
`CASE i WHEN < 0, 2 THEN 1 ELSE 0 END`. IF, IFNULL, COALESCE and NULLIF are
also supported. Conditional branches bind before evaluation; only the selected
result is evaluated. Numeric results widen to a common type. WHERE and WHEN
accept numeric predicates (zero is false); JOIN ON requires booleans.

range(end), range(start, end) and range(start, end, step) exclude the end.
The generate_series table function takes the same integer arguments but includes
the end when reached exactly. NULL bounds or steps produce no rows.
Step defaults to one and can be negative but not zero. Ranges and intermediate
join products, and materialized UNION ALL results before LIMIT, are capped at
one million rows. Expressions support three-valued AND and OR, with AND
binding more tightly than OR.
IN and NOT IN accept parenthesized scalar expressions, bracketed list literals
and uncorrelated single-column SELECT or VALUES queries. A match wins over a NULL
in the candidates. Otherwise a NULL makes the result unknown, except that
bracketed lists ignore NULL elements and an empty list or subquery never matches,
even for a NULL probe. Subqueries are materialized once per enclosing query
or UPDATE/DELETE. Correlated and multi-column membership are unsupported.
Parenthesized SELECT, FROM and VALUES expressions require one column. Zero rows
produce a typed NULL, one returns its value, and more than one raises an error
after ORDER BY and LIMIT. EXISTS tests for any rows regardless of width.
Both are uncorrelated. EXISTS skips unused SELECT expressions but retains
predicates, sort keys, DISTINCT and UNION ALL projections. Simple constant
CASE and IF conditions can discard scalar results in unreachable branches
without skipping binding or predicate checks.
CONCAT accepts one or more arguments and skips NULLs, returning an empty string if all are NULL.
Text (VARCHAR, TEXT or STRING) supports LIKE and ILIKE, their NOT forms,
and optional ESCAPE. Patterns match the entire value: `_` consumes one
Unicode scalar, `%` any sequence. ESCAPE takes one byte or an empty string
to disable escaping (the default). ILIKE uses simple lowercase, not collation.
Each comma-separated source can chain CROSS JOIN or INNER, LEFT, RIGHT,
FULL, SEMI and ANTI JOIN with ON or USING (key, ...). Nested loops test candidate pairs before
outer join NULL padding and WHERE filtering. SEMI and ANTI return only left
columns. NATURAL joins use all shared visible column names as USING keys
and require at least one shared name. USING matches all listed keys by equality and emits each key once
in its left position for * and bare references (right value for RIGHT,
coalesced for FULL). Qualified columns and table.* retain both inputs.
No lateral references, hash joins or filter pushdown.

String filters support NOT, regexp_matches (search) and regexp_full_match.
regexp_extract returns one capture (default 0, constant index 0–9);
regexp_extract_all returns a VARCHAR list, with NULL for unmatched groups.
regexp_replace supports backslash-number captures and replaces the first
match by default. regexp_escape quotes literal text. Patterns may be columns.
Literal flags: i/c (case), l (literal), s or m/n/p (dot matches or excludes
newlines), g (global replacement), k (keep input on failed single extraction).
The Rust regex crate implements a subset of DuckDB's RE2 behavior; syntax,
limits and diagnostics can differ. No byte-mode \C, named struct extraction,
or general list operations.

Each SELECT can group by one input column after filtering. COUNT(*), COUNT(),
COUNT(expr), MIN(expr), MAX(expr), numeric SUM(expr) and PRODUCT(expr) can
project alongside expressions of the group key. Constants can accompany
aggregates with or without GROUP BY.
Each of these single-expression aggregates accepts DISTINCT independently, per group
or across the filtered input without GROUP BY. NULL inputs are ignored;
with no non-NULL inputs COUNT returns zero and the others return NULL.

Grouped and ungrouped queries also support numeric AVG, WEIGHTED_AVG and STDDEV_SAMP (DOUBLE),
BOOL_AND, BOOL_OR, FIRST, LAST, ANY_VALUE, ARG_MIN, ARG_MAX and STRING_AGG.
These return NULL on empty input. STDDEV_SAMP ignores NULLs and returns NULL
for fewer than two observations. FIRST and LAST include NULLs; ANY_VALUE
takes the first non-NULL value. These three accept independent input orderings
and filters, e.g. `first(v ORDER BY k DESC NULLS LAST, id) FILTER (WHERE active)`.
Values and keys are evaluated even on rows excluded by the aggregate
filter, so invalid casts still raise errors. Without ORDER BY they use
encounter order. With ORDER BY all three keep the first row on equal keys;
add a unique final key to break ties. ARG_MIN and ARG_MAX ignore
rows with either argument NULL and keep the first tie. STRING_AGG skips NULL
values and accepts a literal separator (default comma, NULL yields NULL);
output is limited to 64 MiB per aggregate across groups. Only FIRST, LAST
and ANY_VALUE accept aggregate-local ORDER BY. None of these additional
functions accept DISTINCT.

All aggregates accept FILTER (WHERE predicate) or FILTER (predicate)
after evaluating their arguments but before checking DISTINCT. False and NULL
skip that aggregate only; groups remain even if no rows match.

Range and generate_series values and counts use BIGINT. Integer and boolean
sums use checked HUGEINT. Floating sums and all products use DOUBLE.

Integer literals start at INT and widen as needed. In integer arithmetic a
literal that fits a TINYINT or SMALLINT operand adopts its width, unlike
an explicit INT cast. CASE, COALESCE and VALUES also distinguish fitting
literals from typed integers during type inference. In VALUES a leading
integer literal resolves to INT before later rows are considered. BOOLEAN-to-integer
and integer-to-BOOLEAN casts are not supported. Integer arithmetic checks overflow
at the wider operand width; integer comparisons and grouping stay exact.

Ungrouped SELECT items can use ROW_NUMBER(), RANK(), DENSE_RANK() and PERCENT_RANK() with
inline OVER (optional PARTITION BY and ORDER BY expression lists). Ranking
runs after WHERE and before outer ordering and LIMIT. NULL keys group together
and sort last by default in either direction. ROW_NUMBER breaks ties in input
order; RANK leaves gaps after ties and DENSE_RANK does not. These return INT.
PERCENT_RANK returns DOUBLE: (rank − 1) / (partition size − 1), or zero
for a singleton. Use a derived table to rank grouped results. Named windows
and frames are not supported.

QUALIFY filters ranked rows before outer ordering and LIMIT. It can reference
input columns, explicit SELECT aliases and inline rankings not in the output.
Input names take precedence over bare aliases; use alias.name to disambiguate.
At least one ranking function must appear in this SELECT or its QUALIFY.

```sql
SELECT i FROM range(10) t(i)
QUALIFY row_number() OVER (PARTITION BY i % 2 ORDER BY i DESC) = 1
ORDER BY i;
```

CREATE TABLE AS SELECT materializes the query with its output names and
inferred column types, even for empty results. Use AS to name computed columns;
duplicate names and incompatible mixed types are rejected. Untyped NULL
columns default to INT. Successful creation returns one BIGINT `Count` row
with the number of rows stored (zero for an empty result). With CREATE TABLE
IF NOT EXISTS ... AS, an existing table skips execution after binding and
returns the Count column with no rows. Plain column definitions emit no rows.

CREATE OR REPLACE TABLE accepts either a typed definition or AS SELECT.
The query can read the old table. Only a fully validated replacement
overwrites its schema, defaults and rows, subject to transaction rollback.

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
do not leave partial changes. DROP TABLE [IF EXISTS] name [CASCADE] removes
the table and its constraints. CASCADE has the same effect as plain DROP
for these tables; foreign keys and other cross-table dependencies are unsupported.
UPDATE ... FROM uses the same sources and joins as SELECT. Alias the source
for a self join. SET and WHERE see the original target and source rows.
The target/source product is limited to one million pairs. For duplicate
matches, all assignments are evaluated but only the last matching source
row supplies values. Do not rely on a particular order in DuckDB.

DELETE ... USING accepts the same sources. Each matching target row is
deleted, counted or returned once, even for duplicate source matches.
Without WHERE, any nonempty source matches all target rows. Single integer
column equalities use a set of non-NULL keys; other predicates use the
same bounded product as UPDATE FROM.

INSERT, UPDATE and DELETE accept RETURNING with
scalar expressions, aliases and wildcards. Results use cast, default-filled
inserted rows, final updated rows or the original deleted rows. A failed
projection leaves the whole statement unapplied. Without RETURNING, each
mutation returns one BIGINT named `Count`, including zero for no matches.
UPDATE counts matches even when values do not change. UPDATE FROM counts
every matching pair, including repeated matches for one target.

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

`ON CONFLICT (key, ...) DO UPDATE SET x = x + excluded.x WHERE ...`
matches a complete PRIMARY KEY or UNIQUE constraint. Omit the target only
when there is a single key. Bare names and the target table (or its AS alias)
refer to the original row; excluded contains the proposed values after casts
and defaults. The first input per non-null key wins, before WHERE. A false
or NULL condition skips the update, never a new insert. All assignments see
the same original row. All constraints are checked before publishing changes.
Explicit targets also work with DO NOTHING; partial indexes are unsupported.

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
For INSERT it also binds RETURNING against the current target schema;
parameters are not allowed in that projection. Qualify columns with the
table name, or with the target alias when using ON CONFLICT with an alias.
INSERT sources containing IN predicates are bound against the catalog
at PREPARE without running their subqueries. Invalid names and subquery
widths therefore do not replace an existing statement.
For plain INSERTs with a known source signature (including literal and
direct parameter VALUES), RETURNING keeps the variable values bound at
PREPARE. A different argument type, changed target schema, ON CONFLICT,
table-backed SELECT, or unresolved source such as SELECT ? uses the
current values instead. Unlike DuckDB, unrelated catalog changes do not
invalidate the binding.
EXECUTE binds scalar arguments as typed values and resolves tables and
columns against the current transaction. Preparing the same name replaces it.

Inspect the current connection with `SELECT * FROM duckdb_prepared_statements()`
or `SELECT * FROM pg_catalog.pg_prepared_statements` (also unqualified).
Both read a statement-local snapshot, never execute a template or expose
EXECUTE arguments. Each distinct parameter contributes one UNKNOWN entry;
no parameters gives NULL. Result types use the pilot's schema for independent
queries and bind INSERT RETURNING against the target schema visible at PREPARE
without inserting rows or evaluating the projection. Parameterized reads, mutable
scans, unresolved projections, UPDATE/DELETE RETURNING and INSERT RETURNING
with ON CONFLICT or an unbound SELECT source report NULL. A known SQL NULL type
appears as '"NULL"' inside the list. Known changed-row counts report BIGINT. SQL formatting reuses
the validated tokens and source boundaries, not a byte-for-byte DuckDB pretty printer.

Commits merge concurrent appends and changes to disjoint rows. Conflicting
row or schema writes are checked optimistically at commit, not necessarily at
the statement where DuckDB reports them. No savepoints or durability.

Session variables are local to the connection and survive rollback. For example,
`SET VARIABLE x = 6 * 7; SELECT getvariable('X'); RESET VARIABLE x;` returns
42 from the SELECT. Names are ASCII case-insensitive. Missing names return
NULL from `getvariable`; a missing named `$x` parameter is an error. The
`$x := expr` shorthand is also supported. Assignments evaluate once and
can take a parenthesized single-column SELECT, FROM-first or VALUES query
(zero rows means NULL; multiple rows fail). LIMIT and OFFSET accept
variable expressions in either order. Named prepared parameters default
to the session variable unless supplied explicitly. Positional parameters do not.

`SET threads = 4`, `SET GLOBAL worker_threads TO '4'` and `PRAGMA threads=4`
set a database-wide limit shared by connections, independent of rollback.
Read it with `current_setting('threads')` (INT in this pilot). RESET or SET
to DEFAULT restores Rust's available parallelism at database creation, capped
at 64. The pilot accepts integer counts from 1 to 64.

`preserve_insertion_order` defaults to true. SET (or SET GLOBAL) and
PRAGMA change the database default. SET SESSION overrides it for one
connection. RESET SESSION or SET SESSION to DEFAULT removes the override;
unqualified RESET restores the global default. Neither scope rolls back.
`current_setting('preserve_insertion_order')` returns the effective BOOLEAN.
When false, top-level UNION ALL without ORDER BY can append the smaller result to the
larger one, including for INSERT and CREATE TABLE AS. This may change which
rows LIMIT selects. Use ORDER BY when order matters.

Range generation and non-aggregate, ungrouped filtering and projection
partition inputs of at least 32,768 rows into ordered slices when the array
of row headers fits in 8 MiB. Larger arrays stay on the calling thread to
avoid contention from allocating individual row buffers. The connection
processes one slice; all connections share up to `threads - 1` scoped helpers.
Changes apply to new reservations, not in-flight work. At 1, no helpers run
for new queries. Joins, aggregation and sorting remain serial. This is separate
from the test runner's concurrent connections.

This is a materializing prototype for small trusted inputs. No durable storage,
optimizer, multi-key grouping or extensions.
Types are checked mostly at evaluation, not planned statically. Decimal literals
use f64, FLOAT casts round through f32, UNION ALL checks width but only
partially applies type promotion, and identifier, cast and error behavior are incomplete.
Prefer AS for aliases. No performance or general SQL compatibility claim.

Numeric SQL literals allow single underscores between digits, including in
fractions and exponents (`1_2.3_4e+0_2`). In a SELECT list, `1__2` instead
means `1 AS __2`. This syntax does not change casts from strings.

## Reproduce the pilot

On Linux with stable Rust (edition 2024, 1.88+), GNU timeout and util-linux prlimit:

```sh
cargo test --locked
rev=0a7e8df597f639b8e9d582962b9ae329a76e38e9
curl -fsSL "https://codeload.github.com/duckdb/duckdb/tar.gz/$rev" |
  tar xz "duckdb-$rev/test/sql" "duckdb-$rev/data/csv"
cargo run --locked --bin score -- "duckdb-$rev/test/sql" --fixture-root "duckdb-$rev/data/csv" > score.tsv
```

Only the scorer with an explicit fixture root enables local CSV reads (Linux
5.6+ with openat2). Point it at the trusted pin's data/csv directory. The
CLI and default sessions have no file reader. Only single quoted literal
paths starting with `{DATA_DIR}/csv/` or `data/csv/` and ending in `.csv`
are supported. No URLs, globs, traversal, links, mount crossings, or writes.
Inputs must be regular UTF-8 files up to 4 MiB, 200,000 fields and 2,048
columns. Invalid input and unsupported options are errors, not skipped rows.

`SELECT * FROM read_csv('data/csv/people.csv')`, `read_csv_auto` and their
`FROM` shorthand use the same native reader. Set `quote` and `escape` to
one byte each or an empty string to disable. Both default to double quotes;
with detection, an omitted escape follows the quote. Equal markers allow
doubled quotes; a distinct escape consumes the next character only inside
quotes. Embedded line breaks are preserved. To require one record ending
set `new_line` to `\n`, `\r` or `\r\n`. Other options are `header`, `delim`
(`sep`, `delimiter`), `skip` (physical lines), `nullstr`, `allow_quoted_nulls`,
`all_varchar`, `columns={'id':'int','name':'varchar'}` and `auto_detect`.
Detection starts with the first unquoted comma, semicolon, pipe or tab
in the first nonempty record. At most one space can precede an opening
quote. If scanning fails without a specified delimiter, detection retries
other separators before skipping any records. Without a schema, positive
skip or forced header, it can recognize a single-field preamble
followed by at least two consistent multi-column records. This is not
DuckDB's full dialect search. Header inference treats an all-text/null
first row as a header, followed by whole-column INT, DOUBLE, BOOLEAN
or VARCHAR inference. Wider integers
and dates remain text. Use explicit options for ambiguous inputs.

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
unsupported). Named and default connections share the current database.

The scorer starts in memory. A single-line `load {TEST_DIR}/name.db` replaces
all connections with a fresh database, even for a repeated name. The label
is never a host path: after loop expansion, only dot-separated nonempty
alphanumeric, underscore or hyphen components ending in `.db` or `.duckdb`
are accepted. Storage is a private anonymous temporary file.
`restart` requires such a load. It disconnects named sessions, clears variables
and prepared statements, discards open transactions and writes committed tables (including
declared names, types, default values and expressions, constraints and rows).
It rebuilds a new catalog from the file and restores the thread limit. Clean
completion also flushes before disposal. This is a private paged snapshot
(MessagePack metadata and typed values, packed INT, non-null BIGINT and all-NULL pages),
not a DuckDB file, WAL or crash recovery. No existing files, modes, storage
versions or lifecycle operations inside parallel workers are supported.
Neither directive counts as a SQL check.

Outside a transaction, the connection that loaded the temporary database
can run `CHECKPOINT` to replace its private snapshot with committed data.
`SELECT * FROM pragma_database_size()` reports the latest physical checkpoint
across connections, even in a transaction, not pending changes.
The name is `temporary` or `memory`;
the size is the file length in bytes (zero without a file). On Unix,
`total_blocks` and `used_blocks` count the file's allocated 512-byte units
as reported by the OS. There is no internal free list (`free_blocks = 0`).
Block fields are NULL without a file or on non-Unix targets. WAL and memory
metrics are NULL. These are not DuckDB storage pages or a durability guarantee.

Sequential `loop i start end` (nonnegative i32 bounds, exclusive end) and
`foreach name value ...` can nest and run in the same session until `endloop`.
Bindings replace `{name}` or `${name}` in SQL and load labels. Foreach supports literal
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
`windows`, `notwindows`, `notmingw` and `notmusl`. No automatic reload or forced
storage satisfies `skip_reload`, `noforcestorage` and `no_force_storage`.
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
| Ranking and prepared statements | 62/6173 | 2/905 | 64/7078 |
| Catalog inspection and BETWEEN | 66/6173 | 2/905 | 68/7078 |
| Through regular expressions | 74/6173 | 2/905 | 76/7078 |
| Through integer series | 82/6173 | 2/905 | 84/7078 |
| Through session variables | 86/6173 | 3/905 | 89/7078 |
| Private temporary loads and restarts | 113/6173 | 6/905 | 119/7078 |
| Wide integers and aggregates on current pilot | 131/6173 | 11/905 | 142/7078 |
| Conditional expressions | 138/6173 | 10/905 | 148/7078 |

The paired run for conditional expressions measured 131 regular and 10 slow
passes on main, matching its CI results. Seven regular files gained passes;
no files regressed. Slow counts can vary under the worker limits.
Whole-file counts are not a percentage of DuckDB functionality.
Some files (including test_filter_pushdown_duplicate, test_rename_col and
case_insensitive_caps) check only statement success, not query results.
