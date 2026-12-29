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
INT (i32), BIGINT (i64), HUGEINT (i128), UTINYINT (u8), USMALLINT (u16),
UINTEGER (u32), UBIGINT (u64), UHUGEINT (u128), BIGNUM (VARINT), DECIMAL, FLOAT, DOUBLE,
DATE, TIMESTAMP, VARCHAR, BOOLEAN and NULL; inserts cast all rows before appending. Queries support
arithmetic, / vs //, % (zero divisor errors for unsigned pairs, DECIMAL and BIGNUM integer arithmetic, otherwise NULL), abs, comparisons, IS [NOT] NULL, simple WHERE, aliases,
comma products, VALUES, derived queries and UNION ALL. ORDER BY accepts
output names (including names from other UNION ALL branches) and one-based
positions, or ALL for every output column in order. Single, ungrouped
nonaggregate SELECTs without DISTINCT can also sort by unprojected input
names; output names take precedence. Keys accept ASC/DESC and
NULLS FIRST/LAST (default last). Use `SET default_null_order='nulls_first'`
or `RESET default_null_order` to change the session default. The alias
`null_order`, SET SESSION, PRAGMA assignments and direction-dependent modes
(`sqlite`/`mysql` and `postgres`) are supported. Explicit NULLS clauses
override the setting per key. This also applies to window ORDER BY.
Pointer has only a session default, so unlike DuckDB, unqualified assignments
and resets affect the same setting as SET SESSION and RESET SESSION.
Quote "all" to sort by a column of that name.
After sorting the combined result, OFFSET skips rows and LIMIT caps the
remaining rows. Both accept nonnegative integers, alone or in either order.

Queries can start with FROM. Omit SELECT for all columns (`FROM items`),
or put the projection before WHERE (`FROM items SELECT label WHERE price > 1`).

Variable-length LISTs use a common child type, e.g. `INTEGER[]` or
`VARCHAR[][]`. Construct them with `[1, NULL, 3]`, `ARRAY[...]` or LIST_VALUE.
Indexing starts at one; negative indexes count from the end. Slices include
both endpoints (`a[2:4]`, `a[:-:-1]`). LENGTH, ARRAY_LENGTH, LIST_EXTRACT,
LIST_SLICE, LIST_CONTAINS, LIST_POSITION, LIST_APPEND, LIST_PREPEND,
LIST_REVERSE, FLATTEN and LIST_CONCAT are supported. CONCAT skips NULL
lists while `||` propagates them. LIST and ARRAY_AGG collect rows in input
order, including NULLs, and return NULL on empty input. Lists compare
lexicographically with NULL children last. Nesting is limited to 64 levels;
computed projections and individual LIST aggregates have a 32 MiB list
payload budget. LIST_REDUCE (aliases REDUCE and ARRAY_REDUCE) folds a list
left to right: `list_reduce(xs, lambda acc, x, i: acc + x * i, 0)`.
The one-based index parameter and initial value are optional. Without an
initial value the first element starts the fold and empty lists error.
LIST_TRANSFORM (aliases LIST_APPLY, ARRAY_TRANSFORM, ARRAY_APPLY and APPLY)
evaluates a lambda for every element including NULLs, preserving order:
`list_apply(xs, lambda x, i: x + i)`. The one-based index is optional.
LIST_FILTER (aliases ARRAY_FILTER and FILTER) keeps elements whose lambda
returns true. List comprehensions combine filtering and transformation:
`[x + i FOR x, i IN xs IF x > 0]`. The index and IF clause are optional.
Both expressions see the original position, even after filtering.
Modern `lambda x: x + 1` works in all modes. For deprecated arrows such as
`list_filter(xs, x -> x > 0)` and `reduce(xs, (a, b) -> a + b)`, use
`SET lambda_syntax='ENABLE_SINGLE_ARROW'`. The default and `DISABLE_SINGLE_ARROW`
reject them. Session settings override SET GLOBAL until RESET lambda_syntax.
This does not implement JSON arrow operators or deprecation warnings.
Lambda bodies can capture columns and nest up to eight levels. No fixed-size
arrays, string-to-list parsing, UNNEST, other lambda functions or
aggregate-local ordering.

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
CONCAT accepts one or more arguments and skips NULLs, returning an empty string if all are NULL.
Text (VARCHAR, TEXT or STRING) supports LIKE and ILIKE, their NOT forms,
and optional ESCAPE. Patterns match the entire value: `_` consumes one
Unicode scalar, `%` any sequence. ESCAPE takes one byte or an empty string
to disable escaping (the default). ILIKE uses simple lowercase, not collation.
Each comma-separated source can chain CROSS JOIN or INNER, LEFT, RIGHT,
FULL, SEMI and ANTI JOIN with ON or USING (key, ...). Nested loops test candidate pairs before
outer join NULL padding and WHERE filtering. SEMI and ANTI return only left
columns. USING matches all listed keys by equality and emits each key once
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
limits and diagnostics can differ. No byte-mode \C or named struct extraction.

Each SELECT can group by one input column after filtering. COUNT(*), COUNT(),
COUNT(expr), MIN(expr), MAX(expr), numeric SUM(expr) and PRODUCT(expr) can
project alongside expressions of the group key or constants when grouped.
Each of these single-expression aggregates accepts DISTINCT independently, per group
or across the filtered input without GROUP BY. NULL inputs are ignored;
with no non-NULL inputs COUNT returns zero and the others return NULL.

Grouped and ungrouped queries also support numeric AVG (DOUBLE),
BOOL_AND, BOOL_OR, FIRST, LAST, ANY_VALUE, ARG_MIN, ARG_MAX and STRING_AGG.
These return NULL on empty input. FIRST and LAST include NULLs in encounter
order; ANY_VALUE takes the first non-NULL value. ARG_MIN and ARG_MAX ignore
rows with either argument NULL and keep the first tie. STRING_AGG skips NULL
values and accepts a literal separator (default comma, NULL yields NULL);
output is limited to 64 MiB per aggregate across groups. No aggregate-local
ORDER BY, FILTER or DISTINCT for these additional functions.

Range and generate_series values and counts use BIGINT. UHUGEINT sums use
checked UHUGEINT; other integer and boolean sums use checked HUGEINT.
BIGNUM sums retain arbitrary precision. Floating sums and all products use DOUBLE.

For VARCHAR (also STRING), `||` propagates NULL, as do the text functions.
PREFIX (STARTS_WITH or `^@`), SUFFIX (ENDS_WITH) and CONTAINS match case
sensitively. INSTR and STRPOS take the string before the needle;
POSITION(needle IN string) reverses those arguments. Positions count Unicode
scalar values from one, or return zero for no match. LENGTH (LEN, CHAR_LENGTH,
CHARACTER_LENGTH) counts those same values; BIT_LENGTH counts UTF-8 bits.
UPPER/UCASE and LOWER/LCASE use Rust Unicode mappings, which can differ from
DuckDB for special cases. REPEAT, growing REPLACE and `||` limit results to
16 MiB. Only text overloads are supported.

Numeric calls include BIT_COUNT (signed storage width), GCD, LCM,
FACTORIAL (also postfix !), BINOM, SIGN, SIGNBIT, FLOOR, CEIL/CEILING, unary TRUNC,
EVEN, POW/POWER (also ^), SQRT, CBRT, EXP, SIN, COS, TAN, ATAN and ATAN2.
FACTORIAL and BINOM accept up to INTEGER and check HUGEINT overflow.
ADD, SUBTRACT, MULTIPLY, DIVIDE and MOD use the existing operators
(+, -, *, // and % respectively). TYPEOF reports the inferred SQL type
without evaluating its argument. No configurable IEEE mode.

Fixed-point literals such as 1.20 use DECIMAL(3,2); scientific notation uses
DOUBLE. DECIMAL (also DEC or NUMERIC) defaults to (18,3), or scale zero
when only a width is given. Precision is limited to 65,535 digits in this
pilot. The executor stores a signed BigInt coefficient with width and scale.
Addition, subtraction, multiplication, remainder, comparisons and grouping
stay exact for decimals and integers. Small products can overflow DuckDB's
checked 18-digit tier. SUM keeps the scale and checks the final result at
width 38 (input width plus 20 for wide decimals).

Casts round halves away from zero before checking the destination range.
DECIMAL_DIVISION(a, b[, scale]) rounds ties to even and accepts an optional
nonnegative integer literal scale. Ordinary / and // on decimals use DOUBLE.
Mixed floating arithmetic is approximate. Configurable max_decimal_width
and general mixed BIGNUM/DECIMAL arithmetic are not implemented.

Integer literals start at INT and widen as needed, reaching BIGNUM beyond
128 bits. BIGNUM uses Rust's num-bigint for exact integer comparisons and
arithmetic (+, -, *, //, %). Mixed floating operations use DOUBLE.
BIGNUM text accepts a sign and decimal point but no whitespace or exponent;
halfway values round away from zero, while FLOAT and DOUBLE round ties to even.
Conversions back to fixed integers and DOUBLE check range. TRY_CAST returns
NULL for recognized conversion failures, not errors evaluating the input or
unsupported casts. This does not implement TRY(expr).

DATE stores signed days from 1970-01-01 in the proleptic Gregorian calendar.
It accepts DATE literals and casts, including BC years, epoch and infinities.
Adding or subtracting INTEGER days checks the finite range; subtracting dates
returns BIGINT days. MAKE_DATE, LAST_DAY, ISFINITE, ISINF, EXTRACT and
constant-unit DATE_PART support calendar queries, including ISO weeks.
DATE_DIFF counts year, quarter and month boundaries, whole weeks, or fixed
units from days through microseconds. A text cast can include a local clock
(HH:MM[:SS[.fraction]]). TIMESTAMP (alias DATETIME) stores signed microseconds
from the Unix epoch. Excess fractional digits round to nearest, ties to even.
The local clock is preserved for accepted zone suffixes such as Z or +05:30.
DATE converts to midnight; converting back drops the time. Calendar functions
also accept TIMESTAMP. TIME, TIMESTAMPTZ, other timestamp precisions and
INTERVAL arithmetic aren't supported.

In fixed-width integer arithmetic a
literal that fits a TINYINT, SMALLINT or unsigned operand adopts its width,
unlike an explicit INT cast. Mixing signed and unsigned integer operands
widens arithmetic to a signed type covering both ranges, or DOUBLE for
UHUGEINT with a signed type. CASE, COALESCE and VALUES distinguish fitting
literals from typed integers. A leading integer literal in VALUES resolves
to INT before later rows. BOOLEAN casts to and from unsigned integers are
supported, but not signed integers. Integer arithmetic checks overflow;
integer comparisons and grouping stay exact unless promoted to DOUBLE.
Decimal and exponent text casts use
integer digits and round halves away from zero. Floating-point casts to
integers round ties to even. Radix prefixes and separators in numeric
strings are not supported.

Ungrouped SELECT items can use ROW_NUMBER(), RANK() and DENSE_RANK() with
inline OVER (optional PARTITION BY and ORDER BY expression lists). Ranking
runs after WHERE and before outer ordering and LIMIT. NULL keys group together
and sort last by default in either direction. ROW_NUMBER breaks ties in input
order; RANK leaves gaps after ties and DENSE_RANK does not. Results use INT
in this pilot. Use a derived table to rank grouped results. Named windows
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
EXECUTE binds scalar arguments as typed values and resolves tables and
columns against the current transaction. Preparing the same name replaces it.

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
Types are checked mostly at evaluation, not planned statically. FLOAT casts round through f32, UNION ALL checks width but only
partially applies type promotion, and identifier, cast and error behavior are incomplete.
Prefer AS for aliases. No performance or general SQL compatibility claim.

## Reproduce the pilot

On Linux with stable Rust (edition 2024, 1.88+), GNU timeout and util-linux prlimit:

```sh
cargo test --locked
rev=0a7e8df597f639b8e9d582962b9ae329a76e38e9
curl -fsSL "https://codeload.github.com/duckdb/duckdb/tar.gz/$rev" |
  tar xz "duckdb-$rev/test/sql"
cargo run --locked --bin score -- "duckdb-$rev/test/sql" > score.tsv
```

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
queries with I/R/T width markers and tab-separated rows or one value per line in row-major order (nosort/none or rowsort/sort),
and statement error with a single explicit numeric or temporal diagnostic.
`Session::execute_one_detailed` distinguishes checked numeric faults (range,
overflow, conversion and integer division by zero) from all other errors.
The runner checks an exact class, detail, full diagnostic or overflow category.
It also recognizes a limited `<REGEX>:` subset: a complete detail after `.*`,
or a class and a multiword detail phrase separated by `.*`, with optional
leading/trailing `.*`. For decimal conversions it also checks an explicit
cast failure prefix or two ordered literal phrases after the error class.
Only literal ASCII letters, digits and spaces are
supported within these phrases. Blank expectations, wildcard-only patterns,
parse errors and unsupported features never satisfy expected errors.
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
It rebuilds a new catalog from the file and restores the thread limit and global
lambda syntax setting. Clean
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
integer parsing, exact decimal digits ignoring fractional zero padding, and DuckDB's floating tolerance. This conservative subset can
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
