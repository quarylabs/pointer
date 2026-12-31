use super::{
    Catalog, Expr, Item, Output, Parser, Query, Result, Table, TableName, Term, Type, Value,
};

impl Query {
    // CTAS binds folded aliases but stores their declared spelling.
    pub(super) fn declared_aliases(
        &self,
        catalog: &Catalog,
    ) -> std::collections::HashMap<String, String> {
        let mut aliases = std::collections::HashMap::new();
        if let Some(Term::Select { items, sources, .. }) = self.terms.first() {
            if let [source] = sources.as_slice()
                && source.joins.is_empty()
                && let super::Relation::Table(name, ..) = &source.first.relation
                && let Some(table) = catalog.lookup_table(name)
            {
                for item in items {
                    match item {
                        Item::Star | Item::QualifiedStar(_) => {
                            for column in table.column_names.iter().skip(source.first.columns.len())
                            {
                                aliases.insert(column.to_ascii_lowercase(), column.clone());
                            }
                        }
                        Item::Expression(Expr::Column(_, name), None) => {
                            if let Some(column) = table
                                .column_names
                                .iter()
                                .skip(source.first.columns.len())
                                .find(|n| n.eq_ignore_ascii_case(name))
                            {
                                aliases.insert(name.clone(), column.clone());
                            }
                        }
                        _ => {}
                    }
                }
            }
            for item in items {
                if let Item::Expression(_, Some(name)) | Item::Aggregate(_, Some(name)) = item {
                    aliases.insert(name.to_ascii_lowercase(), name.clone());
                }
            }
        }
        aliases
    }
}
impl Parser {
    pub(super) fn inspection(&mut self) -> Result<Term> {
        if self.keyword("all") {
            self.keyword("tables");
            self.prefixes.push(crate::attachment::Prefix::AllCatalogs);
            return Ok(Term::ShowAllTables);
        }
        if self.keyword("tables") {
            return Ok(Term::ShowTables);
        }
        Ok(Term::Describe(self.table_name()?))
    }
}

impl Catalog {
    pub(super) fn show_all_tables(&self) -> Result<Table> {
        let mut entries = Vec::new();
        if !self.schema_only {
            let others = self.scope.iter().flat_map(|scope| scope.others.values());
            for catalog in std::iter::once(self).chain(others) {
                for (key, stored) in &catalog.tables {
                    let schema = catalog
                        .schemas
                        .get(key.schema.as_ref())
                        .map_or(key.schema.as_ref(), String::as_str);
                    entries.push((
                        (
                            catalog.database_name(),
                            schema,
                            stored.display_name.as_str(),
                        ),
                        stored,
                    ));
                }
            }
            entries.sort_unstable_by_key(|(name, _)| *name);
        }
        let mut rows = Vec::with_capacity(entries.len());
        for ((database, schema, name), stored) in entries {
            let types = stored
                .table
                .types
                .iter()
                .map(|ty| ty.sql_name().map(Some))
                .collect::<Result<_>>()?;
            rows.push(vec![
                Value::Text(database.into()),
                Value::Text(schema.into()),
                Value::Text(name.into()),
                Value::TextList(stored.column_names.iter().cloned().map(Some).collect()),
                Value::TextList(types),
                Value::Bool(false),
            ]);
        }
        Ok(Table {
            types: vec![
                Type::Text,
                Type::Text,
                Type::Text,
                Type::TextList,
                Type::TextList,
                Type::Bool,
            ],
            data: Output {
                names: [
                    "database",
                    "schema",
                    "name",
                    "column_names",
                    "column_types",
                    "temporary",
                ]
                .map(String::from)
                .into(),
                rows,
            },
        })
    }

    pub(super) fn show_tables(&self) -> Table {
        let mut names: Vec<_> = if self.schema_only {
            vec![]
        } else {
            self.selected_catalog()
                .tables
                .iter()
                .filter(|(name, _)| name.schema.as_ref() == "main")
                .map(|(_, t)| t.display_name.clone())
                .collect()
        };
        names.sort_unstable();
        Table {
            types: vec![Type::Text],
            data: Output {
                names: vec!["name".into()],
                rows: names.into_iter().map(|n| vec![Value::Text(n)]).collect(),
            },
        }
    }

    pub(super) fn describe(&self, name: &TableName) -> Result<Table> {
        let mut data = Output {
            names: [
                "column_name",
                "column_type",
                "null",
                "key",
                "default",
                "extra",
            ]
            .map(String::from)
            .into(),
            rows: vec![],
        };
        let stored = self
            .lookup_table(name)
            .ok_or_else(|| format!("Catalog Error: Table with name {name} does not exist!"))?;
        let types = vec![Type::Text; data.names.len()];
        if self.schema_only {
            return Ok(Table { types, data });
        }
        for (i, ty) in stored.table.types.iter().enumerate() {
            let mut nullable = true;
            let mut key = None;
            for constraint in &stored.constraints {
                nullable &= !constraint.requires_value(i);
                if constraint.indexes(i) {
                    if constraint.primary() {
                        key = Some("PRI");
                        break;
                    }
                    key = Some("UNI");
                }
            }
            data.rows.push(vec![
                Value::Text(stored.column_names[i].clone()),
                Value::Text(ty.sql_name()?),
                Value::Text(if nullable { "YES" } else { "NO" }.into()),
                key.map_or(Value::Null, |k| Value::Text(k.into())),
                stored.default_sql[i]
                    .clone()
                    .map_or(Value::Null, Value::Text),
                Value::Null,
            ]);
        }
        Ok(Table { types, data })
    }
}

impl Type {
    fn sql_name(&self) -> Result<String> {
        Ok(match self {
            Self::Bool => "BOOLEAN",
            Self::TinyInt => "TINYINT",
            Self::SmallInt => "SMALLINT",
            Self::Int => "INTEGER",
            Self::BigInt => "BIGINT",
            Self::HugeInt => "HUGEINT",
            Self::Float => "FLOAT",
            Self::Double => "DOUBLE",
            Self::Text => "VARCHAR",
            Self::TextList => "VARCHAR[]",
            Self::Null | Self::Mixed => return Err("invalid stored type".into()),
        }
        .into())
    }
}

impl Expr {
    // Store the expression, not its evaluated insert value (including DEFAULT NULL).
    pub(crate) fn default_sql(&self) -> Result<String> {
        Ok(match self {
            Self::In(p) => p.default_sql()?,
            Self::Case(case) => case.default_sql()?,
            Self::Concat(args) | Self::Coalesce(args, _) => {
                let name = if matches!(self, Self::Concat(_)) {
                    "concat"
                } else {
                    "COALESCE"
                };
                let args = args
                    .iter()
                    .map(Self::default_sql)
                    .collect::<Result<Vec<_>>>()?;
                format!("{name}({})", args.join(", "))
            }
            Self::NullIf(x, y) => format!("NULLIF({}, {})", x.default_sql()?, y.default_sql()?),
            Self::Literal(Value::Text(s)) => format!("'{}'", s.replace('\'', "''")),
            Self::Literal(Value::Bool(b)) => b.to_string().to_ascii_uppercase(),
            Self::Literal(v) => v.to_string(),
            Self::Like(op, args) => {
                let input = args[0].default_sql()?;
                let pattern = args[1].default_sql()?;
                let op = op.sql_operator();
                if let Some(escape) = args.get(2) {
                    format!("({input} {op} {pattern} ESCAPE {})", escape.default_sql()?)
                } else {
                    format!("({input} {op} {pattern})")
                }
            }
            Self::Regex(call) => {
                let args = call
                    .args
                    .iter()
                    .map(Self::default_sql)
                    .collect::<Result<Vec<_>>>()?;
                format!("{}({})", call.name(), args.join(", "))
            }
            Self::Neg(x) => {
                let operand = x.default_sql()?;
                if operand.starts_with('-') {
                    format!("-({operand})")
                } else {
                    format!("-{operand}")
                }
            }
            Self::Floor(x) => format!("floor({})", x.default_sql()?),
            Self::Random(_) | Self::SetSeed(..) => {
                return Err("volatile defaults unsupported".into());
            }
            Self::Abs(x) => format!("abs({})", x.default_sql()?),
            Self::Cast(x, ty) => format!("CAST({} AS {})", x.default_sql()?, ty.sql_name()?),
            Self::Slash(l, _, r) => format!("({} / {})", l.default_sql()?, r.default_sql()?),
            Self::Binary(l, op, r) => format!("({} {op} {})", l.default_sql()?, r.default_sql()?),
            Self::And(l, r) => format!("({} AND {})", l.default_sql()?, r.default_sql()?),
            Self::Or(l, r) => format!("({} OR {})", l.default_sql()?, r.default_sql()?),
            Self::Between(args) => {
                let [value, lower, upper] = args.as_ref();
                format!(
                    "({} BETWEEN {} AND {})",
                    value.default_sql()?,
                    lower.default_sql()?,
                    upper.default_sql()?
                )
            }
            Self::Not(x) => format!("(NOT {})", x.default_sql()?),
            Self::IsNull(x, not) => format!(
                "({} IS {}NULL)",
                x.default_sql()?,
                if *not { "NOT " } else { "" }
            ),
            Self::Threads(_) => "current_setting('threads')".into(),
            Self::Variable(slot) => {
                let (_, value) = slot.get().ok_or("invalid column default")?;
                match value {
                    Value::Float(_) => format!("CAST({value} AS FLOAT)"),
                    _ => Self::Literal(value.clone()).default_sql()?,
                }
            }
            Self::Column(..) | Self::Slot(_) | Self::Parameter(_) | Self::Scalar(_) => {
                return Err("invalid column default".into());
            }
        })
    }
}

#[test]
fn only_variable_slots_render_as_defaults() {
    let slot = std::sync::Arc::new(std::sync::OnceLock::from((Type::Int, Value::Int(7))));
    assert_eq!(Expr::Variable(slot.clone()).default_sql().unwrap(), "7");
    assert!(Expr::Parameter(slot).default_sql().is_err());
}

#[test]
fn defaults_reject_parameters() {
    let parameter = Expr::Parameter(Default::default());
    assert_eq!(
        parameter.default_sql().unwrap_err(),
        "invalid column default"
    );
}
