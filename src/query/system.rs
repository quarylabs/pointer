mod keywords;
mod optimizers;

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
        name: "duckdb_optimizers",
        columns: &[("name", Type::Text)],
        rows: |_| {
            Ok(optimizers::NAMES
                .iter()
                .map(|&name| vec![Value::Text(name.into())])
                .collect())
        },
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
