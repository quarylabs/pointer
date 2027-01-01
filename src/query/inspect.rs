use super::{Catalog, Expr, Item, Output, Parser, Query, Result, Table, Term, Token, Type, Value};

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
                && let Some(table) = catalog.tables.get(name)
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
        if self.keyword("tables") {
            return Ok(Term::ShowTables);
        }
        let mut name = self.ident()?;
        if self.eat(Token::Period) {
            if name != "main" {
                return Err(format!("unknown schema {name}"));
            }
            name = self.ident()?;
        }
        Ok(Term::Describe(name))
    }
}

impl Catalog {
    pub(super) fn storage_info(&self, name: &str) -> Result<Table> {
        let name = name.strip_prefix("main.").unwrap_or(name);
        let stored = self
            .tables
            .get(name)
            .ok_or_else(|| format!("Catalog Error: Table with name {name} does not exist!"))?;
        let schema = [
            ("row_group_id", Type::BigInt),
            ("column_name", Type::Text),
            ("column_id", Type::BigInt),
            ("column_path", Type::Text),
            ("segment_id", Type::BigInt),
            ("segment_type", Type::Text),
            ("start", Type::BigInt),
            ("count", Type::BigInt),
            ("compression", Type::Text),
            ("stats", Type::Null),
            ("has_updates", Type::Bool),
            ("persistent", Type::Bool),
            ("block_id", Type::BigInt),
            ("block_offset", Type::BigInt),
            ("additional_block_ids", Type::Null),
        ];
        let (names, types) = schema.into_iter().map(|(n, t)| (n.to_owned(), t)).unzip();
        let mut data = Output {
            names,
            rows: vec![],
        };
        // The live table is one row vector. Columns share its extent, with
        // inline NULLs and no separate validity segments or update chains.
        let rows = &stored.table.data.rows;
        if !self.schema_only && !rows.is_empty() {
            for (i, ty) in stored.table.types.iter().enumerate() {
                data.rows.push(vec![
                    Value::BigInt(0),
                    Value::Text(stored.column_names[i].clone()),
                    Value::BigInt(i as i64),
                    Value::Text(format!("[{i}]")),
                    Value::BigInt(0),
                    Value::Text(ty.sql_name()?),
                    Value::BigInt(0),
                    Value::BigInt(rows.len() as i64),
                    Value::Text("Uncompressed".into()),
                    Value::Null,
                    Value::Bool(false),
                    Value::Bool(false),
                    Value::Null,
                    Value::Null,
                    Value::Null,
                ]);
            }
        }
        Ok(Table { types, data })
    }

    pub(super) fn show_tables(&self) -> Table {
        let mut names: Vec<_> = if self.schema_only {
            vec![]
        } else {
            self.tables
                .values()
                .map(|t| t.display_name.clone())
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

    pub(super) fn describe(&self, name: &str) -> Result<Table> {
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
            .tables
            .get(name)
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
            Self::Extremum(kind, args, _) => {
                let args = args
                    .iter()
                    .map(Self::default_sql)
                    .collect::<Result<Vec<_>>>()?;
                format!("{}({})", kind.name(), args.join(", "))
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
            Self::IsTruth(x, expected, not) => format!(
                "({} IS {}{})",
                x.default_sql()?,
                if *not { "NOT " } else { "" },
                if *expected { "TRUE" } else { "FALSE" }
            ),
            Self::Distinct(l, r, not) => format!(
                "({} IS {}DISTINCT FROM {})",
                l.default_sql()?,
                if *not { "NOT " } else { "" },
                r.default_sql()?
            ),
            Self::IsNull(x, not) => format!(
                "({} IS {}NULL)",
                x.default_sql()?,
                if *not { "NOT " } else { "" }
            ),
            Self::Setting(crate::threads::Setting::Threads, _) => {
                "current_setting('threads')".into()
            }
            Self::Setting(crate::threads::Setting::PreserveInsertionOrder, _) => {
                "current_setting('preserve_insertion_order')".into()
            }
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
