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
casts and row executor are Rust. Tables support TINYINT (i8), SMALLINT (i16),
INT (i32), BIGINT (i64), HUGEINT (i128), UTINYINT (u8), USMALLINT (u16),
UINTEGER (u32), UBIGINT (u64), UHUGEINT (u128), BIGNUM (VARINT), DECIMAL, FLOAT, DOUBLE,
DATE, TIMESTAMP, VARCHAR, BOOLEAN and NULL; inserts cast all rows before appending. Queries support
arithmetic, / vs //, % (zero divisor errors for unsigned pairs, DECIMAL and BIGNUM integer arithmetic, otherwise NULL), abs, comparisons, IS [NOT] NULL, simple WHERE, aliases,
comma products, VALUES, derived queries and UNION ALL. ORDER BY accepts
output names (including names from other UNION ALL branches) and one-based
positions, or ALL for every output column in order. Single, ungrouped
nonaggregate SELECTs can also sort by input names not projected; output
names take precedence. Keys accept ASC/DESC and
NULLS FIRST/LAST (default last). Use `SET default_null_order='nulls_first'`
or `RESET default_null_order` to change the session default. The alias
`null_order`, SET SESSION, PRAGMA assignments and direction-dependent modes
(`sqlite`/`mysql` and `postgres`) are supported. Explicit NULLS clauses
override the setting per key. A nonnegative
integer LIMIT applies after sorting the combined result.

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
payload budget. No fixed-size arrays, string-to-list parsing, UNNEST,
lambda expressions or aggregate-local ordering.

Named STRUCTs preserve field order and spelling; keys bind case-insensitively.
Use `{x: 1, y: [2]}` or `struct_pack(x := 1, y := [2])`, and read fields with
`s.x`, `s['x']`, STRUCT_EXTRACT or one-based STRUCT_EXTRACT_AT. STRUCT_INSERT,
STRUCT_UPDATE and STRUCT_CONCAT return new values. ROW and tuple literals
produce positional TUPLEs. Named casts align matching keys and fill missing
fields with NULL; tuple casts match by position. LISTs and STRUCTs can nest
within the same depth and computed payload limits. No dynamic field keys,
string-to-struct parsing, star expansion of structs or UNNEST.

Searched and simple CASE support nested results, optional ELSE (default NULL)
and first-match evaluation. Simple CASE accepts lists and comparisons such as
`CASE i WHEN < 0, 2 THEN 1 ELSE 0 END`. IF, IFNULL, COALESCE and NULLIF are
also supported. Conditional branches bind before evaluation; only the selected
result is evaluated. Numeric results widen to a common type. WHERE and WHEN
accept numeric predicates (zero is false); JOIN ON requires booleans.

range(end), range(start, end) and range(start, end, step) exclude the end.
Step defaults to one and can be negative but not zero. Ranges and intermediate
join products are capped at one million rows. WHERE supports three-valued AND.
Each comma-separated source can chain CROSS JOIN or INNER, LEFT, RIGHT,
FULL, SEMI and ANTI JOIN with ON. Nested loops test candidate pairs before
outer join NULL padding and WHERE filtering. SEMI and ANTI return only left
columns. No USING, lateral references, hash joins or filter pushdown.
Each SELECT can group by one input column after filtering. COUNT(*), COUNT(),
COUNT(expr), COUNT(DISTINCT expr), MIN(expr), MAX(expr) and numeric SUM(expr)
can project alongside expressions of the group key or constants when grouped.
Range values and counts use BIGINT.
BIGNUM sums retain arbitrary precision. UHUGEINT sums accumulate in checked UHUGEINT, other integer and boolean
sums in checked HUGEINT, floating sums in DOUBLE.
SUM, MIN and MAX return NULL for empty or all-NULL inputs. COUNT(DISTINCT expr)
counts unique non-NULL keys separately in each group. CONCAT accepts one or
more scalar arguments, skips NULLs and returns text (empty for all NULLs).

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
DATE_PART(['year', 'month', 'day'], d) returns an ordered STRUCT. A NULL
input returns NULL; infinite inputs yield NULL fields. DAYNAME and MONTHNAME
use English names. STRFTIME accepts a DATE or TIMESTAMP and a nonempty
literal format in either order. Calendar fields include %Y %y %m %d %j
%a %A %b %h %B, weeks %G %V %U %W and weekdays %w %u. Use %H %I %p %M %S
for time, %g %f %n for fractions (microsecond precision), %c %x %X %T for
ISO combinations and %% for a percent sign. A dash suppresses padding on
%d %m %y %H %I %M %S %j. Without time zones, %z emits +00 and %Z is empty.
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
UHUGEINT with a signed type. Integer arithmetic checks overflow; integer
comparisons and grouping stay exact unless promoted to DOUBLE. Decimal and exponent text casts use
integer digits and round halves away from zero. Floating-point casts to
integers round ties to even. Radix prefixes and separators in numeric
strings are not supported.

CREATE TABLE AS SELECT materializes the query with its output names and
inferred column types, even for empty results. Use AS to name computed columns;
duplicate names and incompatible mixed types are rejected. Untyped NULL
columns default to INT.

ALTER TABLE can rename tables or columns, add or drop columns, change a
column type (optionally USING an expression), and set or drop constant
defaults. Added columns backfill existing rows. INSERT with a column list
uses defaults for omitted columns, otherwise NULL. UPDATE and DELETE accept
optional WHERE filters. Assignments read the original row, and failed casts
do not leave partial changes. DROP TABLE accepts IF EXISTS.

This is a materializing prototype for small trusted inputs. No persistence,
transactions, optimizer, multi-key grouping or extensions.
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
blocks, and PASS or the first failure. Blocks are a diagnostic count, not an
expansion of unsupported loops or directives. Read/worker errors are nonpasses
with unknown totals. CI compares whole-file passes against a fresh base run,
fails on regressions and uploads TSVs.

Only nonempty, fully checked files pass. Supported records: statement ok, single
queries with I/R/T width markers and tab-separated rows or one value per line in row-major order (nosort or rowsort),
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
Other directives including skips, requirements, labels, hashes and unsupported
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
| Wider integers and aggregate types | 38/6173 | 1/905 | 39/7078 |
| Conditional expressions | 41/6173 | 1/905 | 42/7078 |
| Grouped inserts | 41/6173 | 2/905 | 43/7078 |

Both the default debug run and a separate release run pass all 14 records in
`insert_from_many_groups.test_slow` under the same worker limits. The executor
borrows stored rows for scans and reduces simple column aggregates directly.
Ordered integer and text keys can be deduplicated in one pass; unordered keys
use hashing. Text grouping uses length then bytes to detect ordered runs, not
to change the lexical comparisons used by MIN, MAX or ORDER BY.

The empty repository had no measured baseline. These 43 files cover
251 records, not a representative percentage of DuckDB functionality.
Some files (including test_filter_pushdown_duplicate, test_rename_col and
case_insensitive_caps) check only statement success, not query results.
