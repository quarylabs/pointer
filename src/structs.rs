use super::{Expr, Parser, Result, Token, Type, Value};
use std::{cmp::Ordering, fmt, sync::Arc};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub(crate) struct Schema {
    pub depth: usize,
    named: bool,
    fields: Vec<(Option<String>, Type)>,
}
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Struct {
    pub(crate) schema: Arc<Schema>,
    pub(crate) values: Vec<Value>,
}
impl Schema {
    fn build(named: bool, fields: Vec<(Option<String>, Type)>) -> Type {
        let depth = 1 + fields
            .iter()
            .map(|(_, t)| t.depth())
            .max()
            .unwrap_or_default();
        if depth > 64 || fields.iter().any(|(_, t)| *t == Type::Mixed) {
            return Type::Mixed;
        }
        Type::Struct(Arc::new(Self {
            depth,
            named,
            fields,
        }))
    }
    fn find(&self, name: &str) -> Option<usize> {
        self.fields
            .iter()
            .position(|(n, _)| n.as_ref().is_some_and(|s| s.eq_ignore_ascii_case(name)))
    }
    pub fn stored(&self) -> Type {
        Self::build(
            self.named,
            self.fields
                .iter()
                .map(|(n, t)| (n.clone(), t.stored()))
                .collect(),
        )
    }
    pub fn common(&self, other: &Self) -> Type {
        let mut fields = self.fields.clone();
        if !self.named || !other.named {
            if fields.len() != other.fields.len() {
                return Type::Mixed;
            }
            for ((name, ty), (n, t)) in fields.iter_mut().zip(&other.fields) {
                if name.is_none() {
                    *name = n.clone()
                }
                *ty = ty.clone().common(t.clone())
            }
        } else {
            for (name, t) in &other.fields {
                if let Some(i) = self.find(name.as_ref().unwrap()) {
                    fields[i].1 = fields[i].1.clone().common(t.clone())
                } else {
                    fields.push((name.clone(), t.clone()))
                }
            }
        }
        Self::build(self.named || other.named, fields)
    }
    pub fn sql_name(&self) -> Result<String> {
        if self.fields.is_empty() {
            return Ok(if self.named { "STRUCT" } else { "TUPLE" }.into());
        }
        let mut fields = vec![];
        for (name, t) in &self.fields {
            let mut field = String::new();
            if let Some(n) = name {
                field.push_str(&field_sql(n));
                field.push(' ');
            }
            field.push_str(&t.sql_name()?);
            fields.push(field)
        }
        Ok(format!(
            "{}({})",
            if self.named { "STRUCT" } else { "TUPLE" },
            fields.join(", ")
        ))
    }
}
impl Struct {
    pub fn fields(&self) -> impl Iterator<Item = (Option<&str>, &Value)> {
        self.schema
            .fields
            .iter()
            .map(|f| f.0.as_deref())
            .zip(&self.values)
    }
    pub(crate) fn convert(mut self, schema: Arc<Schema>, trying: bool) -> Result<Value> {
        let named = self.schema.named && schema.named;
        if named
            && (!schema.fields.is_empty() || !self.values.is_empty())
            && !schema
                .fields
                .iter()
                .any(|(name, _)| self.schema.find(name.as_ref().unwrap()).is_some())
        {
            return Err("STRUCT to STRUCT cast must have at least one matching member".into());
        }
        if !named && self.values.len() != schema.fields.len() {
            return Err("tuple size mismatch".into());
        }
        let mut values = vec![];
        for (i, (name, t)) in schema.fields.iter().enumerate() {
            let index = if named {
                self.schema.find(name.as_ref().unwrap())
            } else {
                Some(i)
            };
            let v = index.map_or(Value::Null, |j| {
                std::mem::replace(&mut self.values[j], Value::Null)
            });
            values.push(if trying {
                v.try_cast(t.clone())?
            } else {
                v.cast(t.clone())?
            })
        }
        Ok(Value::Struct(Arc::new(Self { schema, values })))
    }
    pub(crate) fn compare(&self, b: &Self) -> Result<Ordering> {
        super::list::compare_children(&self.values, &b.values)
    }
}
impl fmt::Display for Struct {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let named = self.schema.named;
        f.write_str(if named { "{" } else { "(" })?;
        for (i, (name, v)) in self.fields().enumerate() {
            if i > 0 {
                f.write_str(", ")?
            }
            if let Some(n) = name {
                write!(f, "'{}': ", n.replace('\\', "\\\\").replace('\'', "\\'"))?
            }
            super::list::display_child(f, v)?;
        }
        if !named && self.values.len() == 1 {
            f.write_str(",")?
        }
        f.write_str(if named { "}" } else { ")" })
    }
}

pub(super) enum StructFn {
    Pack(bool, Vec<Option<String>>),
    Modify { replace: bool, slots: Vec<usize> },
    Extract,
    ExtractAt,
    Subscript,
    Field(usize),
    Concat(Vec<usize>),
    Search(Box<TupleSearch>),
}

#[derive(Clone)]
pub(super) struct TupleSearch {
    position: bool,
    target: Type,
    slots: Vec<usize>,
}

impl TupleSearch {
    fn new(position: bool) -> Self {
        Self {
            position,
            target: Type::Null,
            slots: vec![],
        }
    }

    fn common(field: &Type, target: &Type) -> Type {
        match (field, target) {
            (Type::Bool, t) | (t, Type::Bool) if t.integer() => t.clone(),
            _ => field.clone().common(target.clone()),
        }
    }

    fn bind(&mut self, args: &[Expr], columns: &[Type]) -> Result<Type> {
        let [tuple, needle] = args else {
            return Err("expected tuple and search value".into());
        };
        let schema = match tuple.ty(columns) {
            Type::Null => return Ok(Type::Null),
            Type::Struct(s) if !s.named => s,
            _ => return Err("tuple search requires an unnamed struct".into()),
        };
        // Widen once across all compatible fields, then retain original tuple indices.
        self.target = needle.ty(columns);
        for (_, field) in &schema.fields {
            let common = Self::common(field, &self.target);
            if common != Type::Mixed {
                self.target = common;
            }
        }
        self.slots = schema
            .fields
            .iter()
            .enumerate()
            .filter_map(|(i, (_, field))| {
                (Self::common(field, &self.target) == self.target).then_some(i)
            })
            .collect();
        Ok(if self.position { Type::Int } else { Type::Bool })
    }

    fn cast(&self, value: Value) -> Result<Value> {
        if let Value::Bool(b) = value
            && self.target != Type::Bool
        {
            return Value::Int(i32::from(b)).cast_to(&self.target);
        }
        value.cast_to(&self.target)
    }

    fn eval(&self, args: &[Expr], row: &[Value]) -> Result<Value> {
        let tuple = match args[0].eval(row)? {
            Value::Null => return Ok(Value::Null),
            Value::Struct(s) => s,
            _ => return Err("expected tuple".into()),
        };
        let needle = self.cast(args[1].eval(row)?)?;
        if !self.position && needle == Value::Null {
            return Ok(Value::Null);
        }
        for &i in &self.slots {
            let field = self.cast(tuple.values[i].clone())?;
            let found = match (&field, &needle) {
                (Value::Null, Value::Null) => true,
                (Value::Null, _) | (_, Value::Null) => false,
                _ => field.compare(&needle)?.is_eq(),
            };
            if found {
                return Ok(if self.position {
                    Value::Int((i + 1) as i32)
                } else {
                    Value::Bool(true)
                });
            }
        }
        Ok(if self.position {
            Value::Null
        } else {
            Value::Bool(false)
        })
    }
}

impl Parser {
    fn field_name(&mut self) -> Result<String> {
        match self.tokens.next() {
            Some(Token::Word(w)) => Ok(w.value),
            Some(Token::SingleQuotedString(s)) => Ok(s),
            _ => Err("expected field name".into()),
        }
    }
    pub(super) fn struct_type(&mut self, depth: u8, tuple: bool) -> Result<Type> {
        if !self.eat(Token::LParen) {
            return Schema::checked(!tuple, vec![]);
        }
        let mut fields = vec![];
        loop {
            let name = if tuple {
                None
            } else {
                Some(self.field_name()?)
            };
            fields.push((name, self.nested_type(depth + 1)?));
            if !self.eat(Token::Comma) {
                break;
            }
        }
        self.expect(Token::RParen)?;
        Schema::checked(!tuple, fields)
    }
    pub(super) fn struct_expr(&mut self, depth: u8) -> Result<Option<Expr>> {
        let brace = self.eat(Token::LBrace);
        let replace = self.function("struct_update");
        let modify = replace || self.function("struct_insert");
        let named = brace || modify || self.function("struct_pack");
        let op = if named || self.function("row") {
            StructFn::Pack(named, vec![])
        } else if self.function("struct_extract") {
            StructFn::Extract
        } else if self.function("struct_extract_at") {
            StructFn::ExtractAt
        } else if self.function("struct_concat") {
            StructFn::Concat(vec![])
        } else if self.function("struct_contains") {
            StructFn::Search(Box::new(TupleSearch::new(false)))
        } else if self.function("struct_position") {
            StructFn::Search(Box::new(TupleSearch::new(true)))
        } else {
            return Ok(None);
        };
        let end = if brace { Token::RBrace } else { Token::RParen };
        let base = if modify {
            let expr = self.expr(0, depth + 1)?;
            self.expect(Token::Comma)?;
            Some(expr)
        } else {
            None
        };
        let mut args = vec![];
        let mut keys = vec![];
        while self.peek() != &end {
            let name = if named {
                let name = self.field_name()?;
                if brace {
                    self.expect(Token::Colon)?
                } else if !self.eat(Token::Assignment) {
                    self.expect(Token::RArrow)?
                }
                Some(name)
            } else {
                None
            };
            keys.push(name);
            args.push(self.expr(0, depth + 1)?);
            if !self.eat(Token::Comma) || self.peek() == &end {
                break;
            }
        }
        self.expect(end)?;
        if args.is_empty() && (modify || !matches!(op, StructFn::Pack(..))) {
            return Err("expected struct arguments".into());
        }
        let op = if matches!(op, StructFn::Pack(..)) {
            StructFn::Pack(named, keys)
        } else {
            op
        };
        let expr = Expr::StructCall(op, args, Type::Null);
        Ok(Some(if let Some(base) = base {
            Expr::StructCall(
                StructFn::Modify {
                    replace,
                    slots: vec![],
                },
                vec![base, expr],
                Type::Null,
            )
        } else {
            expr
        }))
    }
}
impl Schema {
    fn checked(named: bool, fields: Vec<(Option<String>, Type)>) -> Result<Type> {
        let mut seen = std::collections::HashSet::new();
        for (key, _) in &fields {
            if let Some(name) = key
                && !seen.insert(name.to_ascii_lowercase())
            {
                return Err(format!("duplicate struct field {name}").into());
            }
        }
        match Self::build(named, fields) {
            Type::Mixed => Err("invalid struct type or nesting depth".into()),
            t => Ok(t),
        }
    }
}

fn field_sql(name: &str) -> String {
    if name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        name.to_owned()
    } else {
        format!("\"{}\"", name.replace('"', "\"\""))
    }
}

impl StructFn {
    pub(super) fn default_sql(&self, args: &[Expr]) -> Result<String> {
        let call = |name: &str| -> Result<String> {
            let parts = args
                .iter()
                .map(Expr::default_sql)
                .collect::<Result<Vec<_>>>()?;
            Ok(format!("{name}({})", parts.join(", ")))
        };
        let named_fields = |keys: &[Option<String>], fields: &[Expr]| {
            keys.iter()
                .zip(fields)
                .map(|(name, expr)| {
                    let key = name.as_deref().ok_or("missing struct field name")?;
                    Ok(format!("{} := {}", field_sql(key), expr.default_sql()?))
                })
                .collect::<Result<Vec<_>>>()
                .map(|fields| fields.join(", "))
        };
        match self {
            Self::Pack(true, keys) => Ok(format!("struct_pack({})", named_fields(keys, args)?)),
            Self::Modify { replace, .. } => {
                let [base, Expr::StructCall(Self::Pack(true, keys), changes, _)] = args else {
                    return Err("invalid struct modification".into());
                };
                let name = if *replace {
                    "struct_update"
                } else {
                    "struct_insert"
                };
                Ok(format!(
                    "{name}({}, {})",
                    base.default_sql()?,
                    named_fields(keys, changes)?
                ))
            }
            Self::Field(index) => Ok(format!(
                "struct_extract_at({}, {})",
                args[0].default_sql()?,
                index + 1
            )),
            Self::Pack(false, _) => call("row"),
            Self::Concat(_) => call("struct_concat"),
            Self::Search(search) if search.position => call("struct_position"),
            Self::Search(_) => call("struct_contains"),
            Self::Extract | Self::ExtractAt | Self::Subscript => {
                let [base, key] = args else {
                    return Err("expected struct and field".into());
                };
                let (base, key) = (base.default_sql()?, key.default_sql()?);
                if matches!(self, Self::Subscript) {
                    return Ok(format!("({base})[{key}]"));
                }
                let name = if matches!(self, Self::ExtractAt) {
                    "struct_extract_at"
                } else {
                    "struct_extract"
                };
                Ok(format!("{name}({base}, {key})"))
            }
        }
    }

    pub(super) fn bind(&mut self, args: &[Expr], columns: &[Type]) -> Result<Type> {
        match self {
            Self::Search(search) => search.bind(args, columns),
            Self::Modify { replace, slots } => {
                let (Type::Struct(base), Type::Struct(changes)) =
                    (args[0].ty(columns), args[1].ty(columns))
                else {
                    return Err("expected struct".into());
                };
                if !base.named {
                    return Err("expected named struct".into());
                }
                let mut fields = base.fields.clone();
                for (key, ty) in &changes.fields {
                    if let Some(i) = base.find(key.as_ref().unwrap()) {
                        if !*replace {
                            return Err("duplicate struct field".into());
                        }
                        fields[i].1 = ty.clone();
                        slots.push(i);
                    } else {
                        slots.push(fields.len());
                        fields.push((key.clone(), ty.clone()));
                    }
                }
                Schema::checked(true, fields)
            }
            Self::Pack(named, keys) => Schema::checked(
                *named,
                keys.iter()
                    .cloned()
                    .zip(args.iter().map(|e| e.ty(columns)))
                    .collect(),
            ),
            Self::Concat(widths) => {
                let mut fields = vec![];
                let mut named = true;
                for arg in args {
                    let Type::Struct(schema) = arg.ty(columns) else {
                        return Err("expected struct".into());
                    };
                    if !schema.fields.is_empty() {
                        if !fields.is_empty() && named != schema.named {
                            return Err("cannot concatenate named and unnamed fields".into());
                        }
                        named = schema.named;
                    }
                    widths.push(schema.fields.len());
                    fields.extend(schema.fields.iter().cloned());
                }
                Schema::checked(named, fields)
            }
            Self::Extract | Self::ExtractAt | Self::Subscript => {
                let [arg, key] = args else {
                    return Err("expected struct and field".into());
                };
                let Type::Struct(schema) = arg.ty(columns) else {
                    return Err("expected struct".into());
                };
                let index = match key {
                    Expr::Literal(Value::Text(name))
                        if schema.named && !matches!(self, Self::ExtractAt) =>
                    {
                        schema.find(name)
                    }
                    Expr::Literal(Value::Int(n))
                        if *n > 0 && (!schema.named || matches!(self, Self::ExtractAt)) =>
                    {
                        Some(*n as usize - 1)
                    }
                    _ => return Err("expected constant struct key or tuple index".into()),
                };
                let Some((index, (_, ty))) =
                    index.and_then(|i| schema.fields.get(i).map(|f| (i, f)))
                else {
                    return Err("unknown struct field".into());
                };
                *self = Self::Field(index);
                Ok(ty.clone())
            }
            Self::Field(_) => unreachable!(),
        }
    }
    pub(super) fn eval(&self, args: &[Expr], ty: &Type, row: &[Value]) -> Result<Value> {
        if let Self::Search(search) = self {
            return search.eval(args, row);
        }
        if let Self::Field(index) = self {
            return match args[0].eval(row)? {
                Value::Null => Ok(Value::Null),
                Value::Struct(s) => s
                    .values
                    .get(*index)
                    .cloned()
                    .ok_or_else(|| "missing struct field".into()),
                _ => Err("expected struct".into()),
            };
        }
        let Type::Struct(schema) = ty else {
            return Err("expected struct type".into());
        };
        let mut values = Vec::with_capacity(schema.fields.len());
        if let Self::Modify { slots, .. } = self {
            match args[0].eval(row)? {
                Value::Struct(s) => values = Arc::unwrap_or_clone(s).values,
                Value::Null => (),
                _ => return Err("expected struct".into()),
            }
            values.resize(schema.fields.len(), Value::Null);
            let Value::Struct(changes) = args[1].eval(row)? else {
                return Err("expected struct".into());
            };
            for (i, v) in slots.iter().zip(Arc::unwrap_or_clone(changes).values) {
                values[*i] = v
            }
        } else if let Self::Concat(widths) = self {
            for (arg, width) in args.iter().zip(widths) {
                match arg.eval(row)? {
                    Value::Struct(s) => values.extend(Arc::unwrap_or_clone(s).values),
                    Value::Null => values.resize(values.len() + width, Value::Null),
                    _ => return Err("expected struct".into()),
                }
            }
        } else {
            for (arg, (_, ty)) in args.iter().zip(&schema.fields) {
                values.push(arg.eval(row)?.cast_to(ty)?)
            }
        }
        Ok(Value::Struct(Arc::new(Struct {
            schema: schema.clone(),
            values,
        })))
    }
}
