-- Offline generation only. Execute from this directory in a fresh in-memory
-- DuckDB 0a7e8df597f639b8e9d582962b9ae329a76e38e9 shared library (Linux amd64,
-- Actions artifact 18036930161; see LICENSE.duckdb). The CLI adds shell functions.
-- Materialize lazy macro OIDs before auxiliary checks can affect allocation.
SELECT * FROM duckdb_functions();

SELECT CASE WHEN source_id <> '0a7e8df597' THEN error('wrong revision') END
FROM pragma_version();

-- These fields are invariant for the built-in catalog.
SELECT CASE WHEN bool_and((database_name = 'system' AND database_oid = '0'
    AND internal AND comment IS NULL AND cardinality(tags) = 0) IS TRUE) IS NOT TRUE
    THEN error('unexpected built-in metadata') END
FROM duckdb_functions();

-- Share documentation only where it matches. Keep the full overload multiset.
COPY (
    SELECT schema_name, function_name, alias_of, function_type, function_oid,
           extension_name, description, parameters, varargs, macro_definition,
           has_side_effects, examples, stability, categories,
           list({parameter_types: parameter_types, return_type: return_type}
                ORDER BY parameter_types, return_type) AS signatures
    FROM duckdb_functions()
    GROUP BY ALL
    ORDER BY ALL
) TO 'functions.jsonl' (FORMAT JSON);
