mod coordinate_systems;
mod keywords;

use super::{Catalog, Output, Result, Table, Type, Value};
use crate::Row;

pub(super) struct SystemTable {
    pub(super) name: &'static str,
    columns: &'static [(&'static str, Type)],
    rows: fn(&Catalog) -> Result<Vec<Row>>,
}

pub(super) const TABLES: &[SystemTable] = &[
    SystemTable {
        name: "duckdb_keywords",
        columns: &[
            ("keyword_name", Type::Text),
            ("keyword_category", Type::Text),
        ],
        rows: |_| {
            Ok(keywords::CATEGORIES
                .iter()
                .flat_map(|&(category, words)| {
                    words.split_ascii_whitespace().map(move |word| {
                        vec![Value::Text(word.into()), Value::Text(category.into())]
                    })
                })
                .collect())
        },
    },
    SystemTable {
        name: "duckdb_grammar_extensions",
        columns: &[
            ("name", Type::Text),
            ("description", Type::Text),
            ("active", Type::Bool),
        ],
        // The embedded grammar has no registered extensions. "shell" belongs to DuckDB's CLI.
        rows: |_| Ok(Vec::new()),
    },
    SystemTable {
        name: "duckdb_coordinate_systems",
        columns: &[
            ("database_name", Type::Text),
            ("database_oid", Type::BigInt),
            ("schema_name", Type::Text),
            ("schema_oid", Type::BigInt),
            ("crs_oid", Type::BigInt),
            ("crs_name", Type::Text),
            ("auth_name", Type::Text),
            ("auth_code", Type::Text),
            ("projjson", Type::Text),
            ("wkt2_2019", Type::Text),
        ],
        rows: |_| Ok(coordinate_systems::rows()),
    },
];

impl SystemTable {
    pub(super) fn scan(&self, catalog: &Catalog, schema_only: bool) -> Result<Table> {
        let (names, types) = self
            .columns
            .iter()
            .map(|&(name, ty)| (name.to_owned(), ty))
            .unzip();
        let rows = if schema_only {
            Vec::new()
        } else {
            (self.rows)(catalog)?
        };
        Ok(Table {
            types,
            data: Output { names, rows },
        })
    }
}
