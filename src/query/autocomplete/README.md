# Autocomplete inputs

Both data files are derived from DuckDB
`0a7e8df597f639b8e9d582962b9ae329a76e38e9` (see LICENSE.duckdb).
They contain no SQL test cases, prefixes, rankings or completion results.
Neither building nor running Pointer needs DuckDB.

* Copy `src/include/duckdb/parser/peg/inlined_grammar.gram` unchanged.
  The Rust recognizer compiles this once, replacing lexical rules with token
  checks and interpreting the two parameterized rules (List and Parens).
  Memoizing a rule at a token position is valid because possible terminals
  accumulate across failed alternatives, not just the winning parse.
* To refresh `catalog.txt`, use the pinned Linux CLI in a fresh in-memory
  database, with the pinned source tree at `duck/`. Run the following SQL
  with `duckdb -list -noheader` and save stdout. The source settings include
  aliases and debug options not exposed by the settings table. DuckDB groups
  aggregates, windows and scalar macros with scalar functions for completion.
  User table and column names instead come from Pointer at query time.

```sql
WITH options AS (FROM read_json_auto('duck/src/common/settings.json')),
names AS (
    SELECT CASE function_type
             WHEN 'pragma' THEN 'pragma_function'
             WHEN 'table' THEN 'table_function'
             WHEN 'table_macro' THEN 'table_function'
             ELSE 'scalar_function'
           END AS kind, function_name AS label
    FROM duckdb_functions() WHERE function_type != 'copy'
    UNION SELECT 'table', view_name FROM duckdb_views()
    UNION SELECT 'type', type_name FROM duckdb_types()
    UNION SELECT 'setting', name FROM duckdb_settings()
    UNION SELECT 'setting', name FROM options
    UNION SELECT 'setting', unnest(aliases) FROM options
    UNION SELECT 'schema', schema_name FROM duckdb_schemas()
    UNION SELECT 'catalog', database_name FROM duckdb_databases()
)
SELECT kind || ' ' || label FROM names ORDER BY 1;
```
