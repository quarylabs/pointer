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
                return Err(format!("unknown schema {name}").into());
            }
            name = self.ident()?;
        }
        Ok(Term::Describe(name))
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
    pub(crate) fn sql_name(&self) -> Result<String> {
        Ok(match self {
            Self::Bool => "BOOLEAN",
            Self::Date => "DATE",
            Self::TinyInt => "TINYINT",
            Self::SmallInt => "SMALLINT",
            Self::Int => "INTEGER",
            Self::BigInt => "BIGINT",
            Self::HugeInt => "HUGEINT",
            Self::UTinyInt => "UTINYINT",
            Self::USmallInt => "USMALLINT",
            Self::UInt => "UINTEGER",
            Self::UBigInt => "UBIGINT",
            Self::UHugeInt => "UHUGEINT",
            Self::BigNum => "BIGNUM",
            Self::Float => "FLOAT",
            Self::Double => "DOUBLE",
            Self::Decimal(w, s) => return Ok(format!("DECIMAL({w},{s})")),
            Self::Text => "VARCHAR",
            Self::Timestamp => "TIMESTAMP",
            Self::Struct(schema) => return schema.sql_name(),
            Self::List(..) => return Ok(format!("{}[]", self.child()?.sql_name()?)),
            Self::Null => r#""NULL""#,
            Self::Mixed => return Err("invalid stored type".into()),
        }
        .into())
    }
}

impl Expr {
    // Store the expression, not its evaluated insert value (including DEFAULT NULL).
    pub(crate) fn default_sql(&self) -> Result<String> {
        Ok(match self {
            Self::Case(case) => case.default_sql()?,
            Self::TypeOf(x, _) => format!("typeof({})", x.default_sql()?),
            Self::StructCall(function, args, _) => function.default_sql(args)?,
            Self::ListCall(function, args, _) => {
                use crate::list::ListFn::*;
                let args = args
                    .iter()
                    .map(Self::default_sql)
                    .collect::<Result<Vec<_>>>()?;
                let name = match function {
                    Pack => "list_value",
                    Extract => "list_extract",
                    Slice {
                        open_start,
                        open_end,
                    } if *open_start || *open_end => {
                        let start = if *open_start { "" } else { &args[1] };
                        let end = if !open_end {
                            &args[2]
                        } else if args.len() == 4 {
                            "-"
                        } else {
                            ""
                        };
                        let step = args.get(3).map_or(String::new(), |s| format!(":{s}"));
                        return Ok(format!("({})[{start}:{end}{step}]", args[0]));
                    }
                    Slice { .. } => "list_slice",
                    Length => "array_length",
                    Contains => "list_contains",
                    Position => "list_position",
                    Append => "list_append",
                    Prepend => "list_prepend",
                    Concat => "list_concat",
                    Pipe => return Ok(format!("({})", args.join(" || "))),
                    Reverse => "list_reverse",
                    Flatten => "flatten",
                };
                format!("{name}({})", args.join(", "))
            }
            Self::Calendar(function, args) => {
                use crate::date::{Calendar, TruncUnit};
                let rendered = args
                    .iter()
                    .map(Self::default_sql)
                    .collect::<Result<Vec<_>>>()?;
                let args = rendered.join(", ");
                match function {
                    Calendar::Make => format!("make_date({args})"),
                    Calendar::Finite => format!("isfinite({args})"),
                    Calendar::Infinite => format!("isinf({args})"),
                    Calendar::LastDay => format!("last_day({args})"),
                    Calendar::DayName => format!("dayname({args})"),
                    Calendar::MonthName => format!("monthname({args})"),
                    Calendar::Strftime(pattern) => {
                        let pattern = pattern.as_ref().map_or_else(
                            || "NULL".to_string(),
                            |s| format!("'{}'", s.replace('\'', "''")),
                        );
                        format!("strftime({args}, {pattern})")
                    }
                    Calendar::Parts(_, schema) => {
                        let names = schema.field_names().collect::<Vec<_>>().join("', '");
                        format!("date_part(['{names}'], {args})")
                    }
                    Calendar::Compare(..) => return Err("column comparison in default".into()),
                    Calendar::Part(unit) => format!("date_part('{}', {args})", unit.sql_name()),
                    Calendar::Trunc(TruncUnit::Literal(unit)) => {
                        format!("date_trunc('{}', {args})", unit.sql_name())
                    }
                    Calendar::Trunc(_) => {
                        format!("date_trunc({}, {})", rendered[1], rendered[0])
                    }
                    Calendar::Diff(unit) => format!("date_diff('{}', {args})", unit.sql_name()),
                }
            }
            Self::Numeric(function, args, _) => {
                use crate::numeric::NumericFn;
                let args = args
                    .iter()
                    .map(Self::default_sql)
                    .collect::<Result<Vec<_>>>()?;
                let name = match function {
                    NumericFn::Positive => return Ok(format!("(+({}))", args[0])),
                    NumericFn::BitCount => "bit_count",
                    NumericFn::Factorial => "factorial",
                    NumericFn::Binom => "binom",
                    NumericFn::Gcd => "gcd",
                    NumericFn::Lcm => "lcm",
                    NumericFn::Sign => "sign",
                    NumericFn::SignBit => "signbit",
                    NumericFn::DecimalDivision => "decimal_division",
                    NumericFn::Floor => "floor",
                    NumericFn::Ceil => "ceil",
                    NumericFn::Trunc => "trunc",
                    NumericFn::Even => "even",
                    NumericFn::Pow => "pow",
                    NumericFn::Sqrt => "sqrt",
                    NumericFn::Cbrt => "cbrt",
                    NumericFn::Exp => "exp",
                    NumericFn::Sin => "sin",
                    NumericFn::Cos => "cos",
                    NumericFn::Tan => "tan",
                    NumericFn::Atan => "atan",
                    NumericFn::Atan2 => "atan2",
                };
                format!("{name}({})", args.join(", "))
            }
            Self::TextCall(function, args) => {
                use crate::text::TextFn;
                let args = args
                    .iter()
                    .map(Self::default_sql)
                    .collect::<Result<Vec<_>>>()?;
                let name = match function {
                    TextFn::Concat => return Ok(format!("({} || {})", args[0], args[1])),
                    TextFn::BitLength => "bit_length",
                    TextFn::Prefix => "prefix",
                    TextFn::Suffix => "suffix",
                    TextFn::Contains => "contains",
                    TextFn::Instr => "instr",
                    TextFn::Length => "length",
                    TextFn::Upper => "upper",
                    TextFn::Lower => "lower",
                    TextFn::Repeat => "repeat",
                    TextFn::Replace => "replace",
                };
                format!("{name}({})", args.join(", "))
            }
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
            Self::Literal(Value::Struct(record)) => {
                let items = record
                    .fields()
                    .map(|(_, v)| Self::Literal(v.clone()).default_sql())
                    .collect::<Result<Vec<_>>>()?
                    .join(", ");
                format!("CAST(row({items}) AS {})", record.schema.sql_name()?)
            }
            Self::Literal(Value::Float(n)) if n.is_finite() => format!("CAST({n:?} AS FLOAT)"),
            Self::Literal(Value::Float(n)) => format!("CAST('{n}' AS FLOAT)"),
            Self::Literal(Value::Real(n)) if !n.is_finite() => format!("CAST('{n}' AS DOUBLE)"),
            Self::Literal(Value::List(list)) => {
                let items = list
                    .as_slice()
                    .iter()
                    .map(|v| Self::Literal(v.clone()).default_sql())
                    .collect::<Result<Vec<_>>>()?
                    .join(", ");
                let mut leaf = &list.ty;
                while let Type::List(child) = leaf {
                    leaf = child;
                }
                if *leaf == Type::Null {
                    format!("[{items}]")
                } else {
                    format!("CAST([{items}] AS {})", list.ty.sql_name()?)
                }
            }
            Self::Literal(Value::Text(s)) => format!("'{}'", s.replace('\'', "''")),
            Self::Literal(Value::Bool(b)) => b.to_string().to_ascii_uppercase(),
            Self::Literal(Value::Timestamp(t)) => format!("TIMESTAMP '{t}'"),
            Self::Literal(Value::Date(d)) => format!("DATE '{d}'"),
            Self::Literal(Value::Decimal(d)) => {
                // Both leading zeros and a trailing point affect inferred precision.
                let digits = d.coefficient.magnitude().to_string();
                let mut literal = format!("{digits:0>width$}", width = d.width as usize);
                literal.insert(literal.len() - d.scale as usize, '.');
                if d.coefficient.sign() == num_bigint::Sign::Minus {
                    literal.insert(0, '-');
                }
                literal
            }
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
            Self::Abs(x) => format!("abs({})", x.default_sql()?),
            Self::Cast(x, ty, fallible) => format!(
                "{}CAST({} AS {})",
                if *fallible { "TRY_" } else { "" },
                x.default_sql()?,
                ty.sql_name()?
            ),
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
                let (ty, value) = slot.get().ok_or("invalid column default")?;
                if matches!(value, Value::Null) && matches!(ty, Type::Struct(_) | Type::List(_)) {
                    return Ok(format!("CAST(NULL AS {})", ty.sql_name()?));
                }
                match ty {
                    Type::TinyInt | Type::SmallInt | Type::BigInt | Type::HugeInt => {
                        format!("CAST({value} AS {})", ty.sql_name()?)
                    }
                    _ => Self::Literal(value.clone()).default_sql()?,
                }
            }
            Self::Column(..) | Self::Slot(_) | Self::Parameter(_) => {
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
        parameter.default_sql().unwrap_err().to_string(),
        "invalid column default"
    );
}
