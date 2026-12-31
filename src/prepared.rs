use super::query::{ConflictClause, Returning, Statement};
use super::variables::{Action as SqlAction, Lookups};
use super::{Command, Expr, Output, Parser, Result, Session, Token, Type, Value};
use std::{
    collections::HashMap,
    sync::{Arc, OnceLock},
};

pub(super) type Slot = Arc<Binding>;

#[derive(Default)]
pub(super) struct Binding {
    // Only parameters use the index. Re-parsing a template preserves first-use order.
    pub(super) index: usize,
    value: OnceLock<(Type, Value)>,
    // Session variables retain the input signature as well as the runtime value.
    input: Option<InputType>,
}

impl Binding {
    pub(super) fn variable(ty: Type, value: Value, input: InputType) -> Slot {
        Arc::new(Self {
            index: 0,
            value: OnceLock::from((ty, value)),
            input: Some(input),
        })
    }

    pub(super) fn get(&self) -> Option<&(Type, Value)> {
        self.value.get()
    }

    pub(super) fn bind(&self, data: (Type, Value)) {
        self.value.get_or_init(|| data);
    }

    fn copy_from(&self, saved: &Self) {
        self.bind(saved.get().expect("resolved binding").clone());
    }
}

#[derive(Default)]
pub(super) struct Parameters {
    pub(super) returning_lookup_start: usize,
    pub(super) source_division_lookup: bool,
    pub(super) returning_parameter: bool,
    pub(super) source_membership: bool,
    pub(super) highest_position: usize,
    positional: bool,
    slots: HashMap<String, Slot>,
}

pub(super) struct InsertBinding {
    table: String,
    alias: Option<String>,
    items: Vec<Returning>,
    has_parameter: bool,
    columns: Option<Vec<String>>,
    source: super::query::Query,
    conflict: Option<Box<ConflictClause>>,
    check_values: bool,
    membership: bool,
    slots: usize,
    can_reuse: bool,
    threads: Option<Arc<OnceLock<i32>>>,
    lookups: Lookups,
}

pub(super) enum Action {
    Prepare(String, Template, Option<Box<InsertBinding>>),
    Execute(
        String,
        Vec<(Option<String>, Expr)>,
        Option<Arc<OnceLock<i32>>>,
        Lookups,
    ),
    Deallocate(String),
}

// Execution represents fixed-point literals as DOUBLE. RETURNING reuse must
// still distinguish DuckDB's DECIMAL widths and scales from each other and DOUBLE.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum InputType {
    Native(Type),
    Decimal(usize, usize),
}

impl InputType {
    pub(super) fn runtime(self) -> Type {
        match self {
            Self::Native(ty) => ty,
            Self::Decimal(..) => Type::Double,
        }
    }

    pub(super) fn of(expr: &Expr, runtime: Type) -> Self {
        match expr {
            Expr::Scalar(cell) => cell
                .lock()
                .unwrap()
                .as_ref()
                .map_or(Self::Native(runtime), |v| v.0),
            Expr::Decimal(_, width, scale) => Self::Decimal(*width, *scale),
            Expr::Literal(value) => Self::Native(value.ty()),
            Expr::SetSeed(..) => Self::Native(Type::Null),
            Expr::Random(_) => Self::Native(Type::Double),
            Expr::Cast(_, ty) => Self::Native(*ty),
            Expr::Neg(x) | Expr::Abs(x) | Expr::Floor(x) | Expr::NullIf(x, _) => {
                Self::of(x, runtime)
            }
            Expr::Case(_) | Expr::Coalesce(..) if matches!(runtime, Type::Double | Type::Mixed) => {
                let mut input = Self::Native(Type::Null);
                expr.visit_branches(|child, role| {
                    if role == super::conditional::BranchRole::Result {
                        input = input.combine(Self::of(child, Type::Double), None);
                    }
                    Some(())
                });
                input
            }
            Expr::Variable(slot) | Expr::Parameter(slot) => {
                Self::Native(slot.get().map_or(runtime, |v| v.0))
            }
            Expr::Binary(l, op, r) => {
                if matches!(
                    op,
                    Token::Eq | Token::Neq | Token::Lt | Token::Gt | Token::LtEq | Token::GtEq
                ) {
                    return Self::Native(Type::Bool);
                }
                let left = Self::of(l, Type::Mixed);
                let right = Self::of(r, Type::Mixed);
                if [left, right].contains(&Self::Native(Type::Mixed)) {
                    return Self::Native(runtime);
                }
                if *op != Token::Div && left.runtime().integer() && right.runtime().integer() {
                    use super::InferredType;
                    let operand = |expr: &Expr, input: Self| match expr {
                        Expr::Literal(Value::Int(n)) => InferredType::Literal(*n),
                        _ => InferredType::Typed(input.runtime()),
                    };
                    return Self::Native(operand(l, left).combine(operand(r, right)).resolve());
                }
                left.combine(right, Some(op))
            }
            _ => Self::Native(runtime),
        }
    }

    fn decimal_parts(self) -> Option<(usize, usize)> {
        match self {
            Self::Decimal(w, s) => Some((w, s)),
            Self::Native(Type::TinyInt) => Some((3, 0)),
            Self::Native(Type::SmallInt) => Some((5, 0)),
            Self::Native(Type::Int) => Some((10, 0)),
            Self::Native(Type::BigInt) => Some((19, 0)),
            Self::Native(Type::HugeInt) => Some((38, 0)),
            _ => None,
        }
    }

    pub(super) fn combine(self, other: Self, op: Option<&Token>) -> Self {
        use InputType::*;
        match (self, other) {
            (Native(Type::Double), _) | (_, Native(Type::Double)) => Native(Type::Double),
            (Native(Type::Float), _) | (_, Native(Type::Float)) => Native(Type::Float),
            _ if matches!(op, Some(Token::Div)) => Native(Type::Double),
            (Decimal(..), _) | (_, Decimal(..)) if matches!(op, Some(Token::DuckIntDiv)) => {
                Native(Type::Double)
            }
            (Native(Type::Null), Native(Type::Null)) if op.is_some() => Native(Type::BigInt),
            (Native(Type::Null), Decimal(..)) | (Decimal(..), Native(Type::Null))
                if op.is_some() =>
            {
                Native(Type::Null)
            }
            (Native(Type::Null), t) | (t, Native(Type::Null)) => t,
            (Native(a), Native(b)) => Native(a.common(b)),
            (Native(t), _) | (_, Native(t)) if !t.integer() => Native(t),
            _ => {
                let (lw, ls) = self.decimal_parts().unwrap();
                let (rw, rs) = other.decimal_parts().unwrap();
                if matches!(op, Some(Token::Mul)) {
                    return Decimal(lw + rw, ls + rs);
                }
                // Align the decimal points and allow for carry on addition/subtraction.
                let scale = ls.max(rs);
                let carry = usize::from(matches!(op, Some(Token::Plus | Token::Minus)));
                Decimal((lw - ls).max(rw - rs) + scale + carry, scale)
            }
        }
    }
}

struct BoundReturning {
    schema: Arc<()>,
    types: super::query::SourceParameters,
    values: Vec<Slot>,
    division: Option<Slot>,
}

pub(super) struct Template {
    tokens: Vec<Token>,
    integer_division: Option<bool>,
    returning: Option<Arc<BoundReturning>>,
}

impl Parameters {
    fn named(&self) -> bool {
        !self.positional
    }
}

impl Template {
    fn insert_returning(
        command: Command,
        params: Parameters,
    ) -> Result<Option<Box<InsertBinding>>> {
        Ok(match command {
            Command::BindError(message) => return Err(message.into()),
            Command::Sql(action, threads, _, mut lookups) => {
                let SqlAction::Statement(Statement::Insert(
                    table,
                    columns,
                    source,
                    alias,
                    conflict,
                    items,
                )) = *action
                else {
                    return Ok(None);
                };
                let can_reuse = !items.is_empty()
                    && conflict.is_none()
                    && !source.reads_table()
                    && params.returning_lookup_start == 0
                    && !params.source_division_lookup;
                let returning = if items.is_empty() {
                    vec![]
                } else {
                    lookups.variables.split_off(params.returning_lookup_start)
                };
                let check_values = params.slots.is_empty()
                    && lookups.variables.is_empty()
                    && conflict.is_none()
                    && source.is_plain_values();
                let membership = params.source_membership && !check_values;
                if membership {
                    // These slots belong only to the PREPARE binder, never EXECUTE.
                    for slot in params.slots.values() {
                        slot.bind((Type::Null, Value::Null));
                    }
                    for lookup in &lookups.variables {
                        lookup.value.bind((Type::Null, Value::Null));
                    }
                }
                Some(Box::new(InsertBinding {
                    columns,
                    source,
                    membership,
                    conflict,
                    check_values,
                    slots: params.slots.len(),
                    can_reuse,
                    threads,
                    // Source and conflict lookups can still depend on EXECUTE arguments.
                    lookups: Lookups {
                        variables: returning,
                        division: lookups.division,
                    },
                    table,
                    alias,
                    items,
                    has_parameter: params.returning_parameter,
                }))
            }
            _ => None,
        })
    }

    // Binding consumes the AST. Rebuild it from validated tokens, with fresh
    // parameter slots and statement-local settings, never from argument text.
    fn instantiate(&self, random: super::random::Connection) -> Result<(Command, Parameters)> {
        let mut parser = Parser {
            random,
            tokens: self.tokens.clone().into_iter(),
            prepared_division: self.integer_division,
            parameters: Some(Parameters::default()),
            ..Default::default()
        };
        let command = parser.sql_command()?;
        parser.expect(Token::EOF)?;
        if !parser.inputs.is_empty() {
            parser.bind_error = Some("subqueries require a query or mutation");
        }
        Ok((
            parser.bind_error.map_or(command, Command::BindError),
            parser.parameters.unwrap(),
        ))
    }
}

impl Parser {
    pub(super) fn placeholder(&mut self, key: &str) -> Result<Expr> {
        let suffix = &key[1..];
        let named = suffix.starts_with(|c: char| c.is_alphabetic() || c == '_');
        if named && self.parameters.is_none() {
            return Ok(self.lookup(Expr::Literal(Value::Text(suffix.to_owned())), true));
        }
        let params = self
            .parameters
            .as_mut()
            .ok_or("parameter outside PREPARE")?;
        if !params.slots.is_empty() && params.named() != named {
            return Err("cannot mix named and positional parameters".into());
        }
        let name = if named {
            suffix.to_ascii_lowercase()
        } else {
            let position = if key == "?" {
                params
                    .highest_position
                    .checked_add(1)
                    .ok_or("parameter index overflow")?
            } else {
                suffix
                    .parse::<std::num::NonZeroUsize>()
                    .map_err(|_| "invalid parameter index")?
                    .get()
            };
            params.positional = true;
            params.highest_position = params.highest_position.max(position);
            position.to_string()
        };
        let index = params.slots.len();
        let slot = params.slots.entry(name).or_insert_with(|| {
            Arc::new(Binding {
                index,
                ..Default::default()
            })
        });
        Ok(Expr::Parameter(slot.clone()))
    }

    pub(super) fn prepared_action(&mut self) -> Result<Option<Action>> {
        if self.keyword("prepare") {
            let name = self.ident()?;
            self.require("as")?;
            if !matches!(self.peek(), Token::Word(w) if w.quote_style.is_none() &&
                matches!(w.value.to_ascii_lowercase().as_str(), "select" | "from" | "values" | "insert" | "update" | "delete"))
            {
                return Err("expected query or data modification after AS".into());
            }
            let len = self
                .tokens
                .as_slice()
                .iter()
                .take_while(|t| **t != Token::SemiColon)
                .count();
            let template = Template {
                tokens: self.tokens.by_ref().take(len).collect(),
                returning: None,
                integer_division: None,
            };
            // Binding may initialize random streams. Only EXECUTE consumes the session seed.
            let (command, params) = template.instantiate(Default::default())?;
            let returning = if let Command::BindError(message) = command {
                self.bind_error = Some(message);
                None
            } else if template.tokens.contains(&Token::Div) {
                None
            } else {
                Template::insert_returning(command, params)?
            };
            return Ok(Some(Action::Prepare(name, template, returning)));
        }
        if self.keyword("deallocate") {
            self.keyword("prepare");
            return Ok(Some(Action::Deallocate(self.ident()?)));
        }
        if !self.keyword("execute") {
            return Ok(None);
        }
        let name = self.ident()?;
        let mut args = vec![];
        if self.eat(Token::LParen) && !self.eat(Token::RParen) {
            loop {
                let key = if self.tokens.as_slice().get(1) == Some(&Token::Assignment) {
                    let key = self.ident()?;
                    self.expect(Token::Assignment)?;
                    Some(key)
                } else {
                    None
                };
                args.push((key, self.expr(0, 0)?));
                if !self.eat(Token::Comma) {
                    break;
                }
            }
            self.expect(Token::RParen)?;
        }
        Ok(Some(Action::Execute(
            name,
            args,
            self.current_threads.take(),
            std::mem::take(&mut self.lookups),
        )))
    }
}

impl Session {
    fn bind_insert_returning(
        &mut self,
        insert: InsertBinding,
        tokens: &[Token],
    ) -> Result<Option<Arc<BoundReturning>>> {
        if insert.has_parameter {
            return Err(
                "Unexpected prepared parameter. This type of statement can't be prepared!".into(),
            );
        }
        if let Some(value) = insert.threads {
            value.get_or_init(|| self.committed.lock().unwrap().threads.count());
        }
        let division = insert.lookups.division.clone();
        let mut values = Vec::new();
        for lookup in &insert.lookups.variables {
            values.push(lookup.value.clone());
        }
        self.resolve_variables(insert.lookups)?;
        self.with_catalog(true, |catalog, _| {
            let table = catalog
                .tables
                .get(&insert.table)
                .ok_or_else(|| format!("unknown table {}", insert.table))?;
            let mut source = insert.source;
            let (signature, width, plain_values) = if insert.membership {
                let (signature, width) = source.bind_membership_source(catalog, insert.slots)?;
                (signature, width, None)
            } else {
                let signature = source.insert_parameter_types(insert.slots);
                let width = source.insert_width(signature.is_some())?;
                let rows = if insert.check_values {
                    source.take_plain_values()
                } else {
                    None
                };
                (signature, width, rows)
            };
            let slots = table.insert_slots(insert.columns.as_deref(), width)?;
            if let Some(clause) = insert.conflict {
                table.conflict_target(&clause)?;
            }
            if let Some(rows) = plain_values {
                let bind_only = rows.iter().flatten().any(|expr| {
                    expr.is_volatile()
                        || !expr.all_nodes(&|node| {
                            !matches!(node, Expr::Threads(_) | Expr::Variable(_))
                        })
                });
                for row in rows {
                    for (index, mut expr) in row.into_iter().enumerate() {
                        if bind_only {
                            expr.bind(&[], &[])?;
                            continue;
                        }
                        let slot = slots.as_ref().map_or(index, |slots| slots[index]);
                        let ty = table.column_type(slot).ok_or("wrong insert width")?;
                        expr.eval_constant()?.cast(ty)?;
                    }
                }
            }
            if insert.items.is_empty() {
                return Ok(None);
            }
            table.bind_returning(
                insert.alias.as_deref().unwrap_or(&insert.table),
                insert.items,
            )?;
            let Some(mut types) = signature else {
                return Ok(None);
            };
            if !insert.can_reuse
                || (values.is_empty() && division.is_none())
                || !types.reusable(tokens)
            {
                return Ok(None);
            }
            types.resolve(table, slots.as_deref())?;
            Ok(Some(Arc::new(BoundReturning {
                schema: table.schema.clone(),
                division,
                types,
                values,
            })))
        })
    }

    pub(super) fn run_prepared(&mut self, action: Action) -> Result<Output> {
        match action {
            Action::Prepare(name, mut template, mut returning) => {
                // Rebuilding the AST must not reinterpret operators under EXECUTE's settings.
                template.integer_division = Some(matches!(
                    self.division_mode(),
                    super::variables::DivisionMode::Integer
                ));
                if template.tokens.contains(&Token::Div) {
                    let (command, params) = template.instantiate(Default::default())?;
                    returning = Template::insert_returning(command, params)?;
                }
                if let Some(insert) = returning {
                    let insert = *insert;
                    template.returning = self.bind_insert_returning(insert, &template.tokens)?;
                }
                self.prepared.insert(name, template);
            }
            Action::Deallocate(name) => {
                self.prepared.remove(&name);
            }
            Action::Execute(name, args, threads, lookups) => {
                let template = self
                    .prepared
                    .get(&name)
                    .ok_or("unknown prepared statement")?;
                let (mut command, mut params) = template.instantiate(self.random.clone())?;
                let mut bound = template.returning.clone();
                if !params.named() && args.len() != params.slots.len() {
                    return Err("parameter count mismatch".into());
                }
                if let Some(value) = threads {
                    value.get_or_init(|| self.committed.lock().unwrap().threads.count());
                }
                self.resolve_variables(lookups)?;
                for (index, (key, mut expr)) in args.into_iter().enumerate() {
                    if key.is_some() != params.named() {
                        return Err("expected matching parameter style".into());
                    }
                    let key = key.unwrap_or_else(|| (index + 1).to_string());
                    let slot = params
                        .slots
                        .remove(&key)
                        .ok_or("unknown or duplicate parameter")?;
                    let value = expr.eval_constant()?;
                    let ty = expr.ty(&[]);
                    bound = bound
                        .filter(|b| b.types.input(slot.index) == Some(InputType::of(&expr, ty)));
                    slot.bind((ty, value));
                }
                for (name, slot) in params.slots {
                    let value = self
                        .variables
                        .get(&name)
                        .ok_or_else(|| format!("Values were not provided for parameter {name}"))?;
                    bound = bound.filter(|b| b.types.input(slot.index) == value.input);
                    slot.copy_from(value);
                }
                // A changed argument type or target schema forces a fresh bind.
                if let Some(bound) = bound
                    && let Command::Sql(action, _, _, lookups) = &mut command
                    && let SqlAction::Statement(Statement::Insert(name, ..)) = action.as_ref()
                    && lookups.variables.len() == bound.values.len()
                    && self.with_catalog(true, |catalog, _| {
                        Ok(catalog
                            .tables
                            .get(name)
                            .is_some_and(|table| Arc::ptr_eq(&table.schema, &bound.schema)))
                    })?
                {
                    if let (Some(slot), Some(saved)) = (&lookups.division, &bound.division) {
                        slot.copy_from(saved);
                    }
                    for (index, saved) in bound.values.iter().enumerate() {
                        let lookup = &lookups.variables[index];
                        lookup.value.copy_from(saved);
                    }
                    lookups.variables.clear();
                }
                return self.run(command);
            }
        }
        Ok(Output::default())
    }
}
