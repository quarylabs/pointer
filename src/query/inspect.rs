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
                if let Item::Expression(_, Some(name))
                | Item::Aggregate(_, Some(name))
                | Item::Window(_, Some(name)) = item
                {
                    aliases.insert(name.to_ascii_lowercase(), name.clone());
                }
            }
        }
        aliases
    }
}
pub(super) enum Format {
    Describe,
    TableInfo,
}

pub(super) fn table_info_name(mut arg: Expr) -> Result<String> {
    let name = match arg {
        Expr::Column(Some(schema), name) => format!("{schema}.{name}"),
        Expr::Column(None, name) => name,
        _ => match arg.eval_constant()? {
            Value::Text(name) => name,
            _ => return Err("pragma_table_info requires a VARCHAR table name".into()),
        },
    };
    // This is a qualified name inside a string, not SQL: spaces belong to the name.
    let mut chars = name.chars().peekable();
    let mut parts = vec![];
    loop {
        let mut part = String::new();
        if chars.next_if_eq(&'"').is_some() {
            loop {
                match chars.next() {
                    Some('"') if chars.next_if_eq(&'"').is_none() => break,
                    Some(c) => part.push(c),
                    None => return Err("Unterminated quote".into()),
                }
            }
            if part.is_empty() {
                return Err("Zero-length delimited identifier".into());
            }
        } else {
            while let Some(c) = chars.next_if(|c| *c != '.') {
                if c == '"' {
                    return Err("Unexpected quote in the middle of an identifier".into());
                }
                part.push(c);
            }
            if part.is_empty() {
                return Err("Zero-length identifier in qualified name".into());
            }
        }
        parts.push(part.to_ascii_lowercase());
        match chars.next() {
            None => break,
            Some('.') if parts.len() < 3 => (),
            Some('.') => return Err("too many qualified name components".into()),
            _ => return Err("Unexpected character after a quoted identifier".into()),
        }
    }
    let table = parts.pop().unwrap();
    match parts.as_slice() {
        [] => Ok(table),
        [s] if s == "main" || s == "memory" => Ok(table),
        [db, s] if db == "memory" && s == "main" => Ok(table),
        _ => Err(format!("Catalog Error: unknown schema for {name}")),
    }
}

impl Parser {
    pub(super) fn table_info_arg(&mut self) -> Result<Expr> {
        let start = self.inputs.len();
        let arg = self.expr(0, 0)?;
        if self.inputs.len() != start {
            return Err("pragma_table_info cannot contain subqueries".into());
        }
        Ok(arg)
    }

    pub(crate) fn table_info_pragma(&mut self) -> Result<super::Statement> {
        let assignment = self.eat(Token::Eq);
        if !assignment {
            self.expect(Token::LParen)?;
        }
        let arg = self.table_info_arg()?;
        if !assignment {
            self.expect(Token::RParen)?;
        }
        Ok(super::Statement::Read(Query {
            terms: vec![Term::TableInfo(arg)],
            ..Query::default()
        }))
    }

    pub(super) fn inspection(&mut self, depth: u8) -> Result<Term> {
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
        Ok(Term::Describe(name, depth))
    }
}

impl Catalog {
    pub(super) fn show_tables(&self) -> Table {
        let mut names: Vec<_> = if self.schema_only {
            vec![]
        } else {
            self.tables
                .values()
                .map(|t| t.display_name.clone())
                .chain(self.views.values().map(|v| v.display_name.clone()))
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

    pub(super) fn table_info(&self, arg: Expr, depth: u8) -> Result<Table> {
        self.describe(&table_info_name(arg)?, depth, Format::TableInfo)
    }

    pub(super) fn describe(&self, name: &str, depth: u8, format: Format) -> Result<Table> {
        let (names, types) = match format {
            Format::Describe => (
                [
                    "column_name",
                    "column_type",
                    "null",
                    "key",
                    "default",
                    "extra",
                ],
                vec![Type::Text; 6],
            ),
            Format::TableInfo => (
                ["cid", "name", "type", "notnull", "dflt_value", "pk"],
                vec![
                    Type::Int,
                    Type::Text,
                    Type::Text,
                    Type::Bool,
                    Type::Text,
                    Type::Bool,
                ],
            ),
        };
        let mut data = Output {
            names: names.map(String::from).into(),
            rows: vec![],
        };
        let stored = self.tables.get(name);
        let schema;
        let (columns, column_types) = if let Some(view) = self.views.get(name) {
            schema = self.view_schema(name, view, depth + 1)?;
            (&schema.data.names, &schema.types)
        } else if let Some(table) = stored {
            (&table.column_names, &table.table.types)
        } else {
            return Err(format!(
                "Catalog Error: Table with name {name} does not exist!"
            ));
        };
        if self.schema_only {
            return Ok(Table { types, data });
        }
        for (i, (column, ty)) in columns.iter().zip(column_types).enumerate() {
            let mut not_null = false;
            let mut primary = false;
            let mut unique = false;
            let mut default = Value::Null;
            if let Some(table) = stored {
                default = table.default_sql[i]
                    .clone()
                    .map_or(Value::Null, Value::Text);
                for constraint in &table.constraints {
                    not_null |= constraint.requires_value(i);
                    if constraint.indexes(i) {
                        primary |= constraint.primary();
                        unique = true;
                    }
                }
            }
            let name = Value::Text(column.clone());
            let ty = Value::Text(ty.sql_name()?);
            data.rows.push(match format {
                Format::TableInfo => vec![
                    Value::Int(i as i32),
                    name,
                    ty,
                    Value::Bool(not_null),
                    default,
                    Value::Bool(primary),
                ],
                Format::Describe => vec![
                    name,
                    ty,
                    Value::Text(if not_null { "NO" } else { "YES" }.into()),
                    if primary {
                        Value::Text("PRI".into())
                    } else if unique {
                        Value::Text("UNI".into())
                    } else {
                        Value::Null
                    },
                    default,
                    Value::Null,
                ],
            });
        }
        Ok(Table { types, data })
    }
}

impl Type {
    fn sql_name(&self) -> Result<String> {
        Ok(match self {
            Self::Bool => "BOOLEAN",
            Self::Null => "\"NULL\"",
            Self::TinyInt => "TINYINT",
            Self::SmallInt => "SMALLINT",
            Self::Int => "INTEGER",
            Self::BigInt => "BIGINT",
            Self::HugeInt => "HUGEINT",
            Self::Float => "FLOAT",
            Self::Double => "DOUBLE",
            Self::Text => "VARCHAR",
            Self::TextList => "VARCHAR[]",
            Self::Mixed => return Err("unsupported mixed column types".into()),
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
            Self::Literal(Value::Bool(b)) => b.to_string(),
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
