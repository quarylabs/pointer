use super::query::{Returning, Statement};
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
pub(super) struct DisplayTokens {
    occurrences: Vec<String>,
    words: Vec<(usize, &'static str)>,
    starts: Vec<(usize, &'static str)>,
    binary_ends: Vec<usize>,
    cast_types: Vec<(usize, Type)>,
}

#[derive(Default)]
pub(super) struct Parameters {
    pub(super) display: DisplayTokens,
    pub(super) omitted_alias: std::ops::Range<usize>,
    pub(super) insert_source: Option<(usize, usize)>,
    pub(super) returning_lookup_start: usize,
    pub(super) source_division_lookup: bool,
    pub(super) reads_setting: bool,
    pub(super) returning_parameter: bool,
    pub(super) source_membership: bool,
    pub(super) highest_position: usize,
    positional: bool,
    slots: HashMap<String, Slot>,
}

pub(super) struct InsertReturning {
    table: String,
    alias: Option<String>,
    items: Vec<Returning>,
    has_parameter: bool,
    columns: Option<Vec<String>>,
    source: super::query::Query,
    membership: bool,
    slots: usize,
    can_reuse: bool,
    settings: Option<super::Settings>,
    lookups: Lookups,
}

pub(super) enum Action {
    Prepare(String, Entry, Option<Box<InsertReturning>>),
    Execute(
        String,
        Vec<(Option<String>, Expr)>,
        Option<super::Settings>,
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
                expr.visit_branches(&mut |child, role| {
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
    saved: Lookups,
}

struct Template {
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
        &self,
        command: Command,
        params: &Parameters,
        result_types: &mut Value,
    ) -> Result<Option<Box<InsertReturning>>> {
        Ok(match command {
            Command::BindError(message) => return Err(message.into()),
            Command::Sql(action, settings, _, mut lookups, _) => match *action {
                SqlAction::Statement(Statement::Insert(
                    table,
                    columns,
                    source,
                    alias,
                    conflict,
                    items,
                )) if !items.is_empty() || params.source_membership => {
                    let can_reuse = conflict.is_none()
                        && params.returning_lookup_start == 0
                        && !params.source_division_lookup;
                    let returning = if items.is_empty() {
                        vec![]
                    } else {
                        lookups.variables.split_off(params.returning_lookup_start)
                    };
                    if params.source_membership {
                        // These slots belong only to the PREPARE binder, never EXECUTE.
                        for slot in params.slots.values() {
                            slot.bind((Type::Null, Value::Null));
                        }
                        for lookup in &lookups.variables {
                            lookup.value.bind((Type::Null, Value::Null));
                        }
                    }
                    Some(Box::new(InsertReturning {
                        columns,
                        source,
                        membership: params.source_membership,
                        slots: params.slots.len(),
                        can_reuse,
                        settings,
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
                SqlAction::Statement(stmt) => {
                    *result_types = Entry::result_types(
                        stmt,
                        params,
                        &self.tokens,
                        params.reads_setting
                            || !lookups.variables.is_empty()
                            || lookups.division.is_some(),
                    )
                    .unwrap_or(Value::Null);
                    None
                }
                _ => None,
            },
            _ => None,
        })
    }

    // Binding consumes the AST. Rebuild it from validated tokens, with fresh
    // parameter slots and statement-local settings, never from argument text.
    fn instantiate(
        &self,
        settings: Option<super::Settings>,
        random: super::random::Connection,
    ) -> Result<(Command, Parameters)> {
        let mut parser = Parser {
            random,
            tokens: self.tokens.clone().into_iter(),
            prepared_division: self.integer_division,
            settings,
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
    pub(super) fn display_word(&mut self, text: &'static str) {
        if let Some(params) = &mut self.parameters {
            params.display.words.push((self.tokens.len(), text));
        }
    }

    pub(super) fn display_binary(&mut self, start: usize) {
        if let Some(params) = &mut self.parameters {
            params.display.starts.push((start, "("));
            params.display.binary_ends.push(self.tokens.len());
        }
    }

    pub(super) fn display_parenthesized(&mut self, start: usize) {
        // The original parentheses already group this binary expression.
        if let Some(params) = &mut self.parameters
            && params.display.starts.last() == Some(&(start, "("))
            && params.display.binary_ends.last() == Some(&self.tokens.len())
        {
            params.display.starts.pop();
            params.display.binary_ends.pop();
        }
    }

    pub(super) fn cast_type(&mut self, postfix_start: Option<usize>) -> Result<Type> {
        let ty = self.ty()?;
        if let Some(params) = &mut self.parameters {
            if let Some(start) = postfix_start {
                params.display.starts.push((start, "CAST("));
            }
            params.display.cast_types.push((self.tokens.len(), ty));
        }
        Ok(ty)
    }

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
        params.display.occurrences.push(name.clone());
        if let Some(slot) = params.slots.get(&name) {
            return Ok(Expr::Parameter(slot.clone()));
        }
        let slot = Arc::new(Binding {
            index: params.slots.len(),
            ..Default::default()
        });
        params.slots.insert(name, slot.clone());
        Ok(Expr::Parameter(slot))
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
            let (command, params) = template.instantiate(None, Default::default())?;
            let mut result_types = Value::Null;
            let returning = if let Command::BindError(message) = command {
                self.bind_error = Some(message);
                None
            } else if template.tokens.contains(&Token::Div) {
                None
            } else {
                template.insert_returning(command, &params, &mut result_types)?
            };
            let entry = Entry::new(template, params, result_types);
            return Ok(Some(Action::Prepare(name, entry, returning)));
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
            self.settings.take(),
            std::mem::take(&mut self.lookups),
        )))
    }
}

impl Session {
    fn bind_insert_returning(
        &mut self,
        insert: InsertReturning,
        tokens: &[Token],
        result_types: &mut Value,
    ) -> Result<Option<Arc<BoundReturning>>> {
        if insert.has_parameter {
            return Err(
                "Unexpected prepared parameter. This type of statement can't be prepared!".into(),
            );
        }
        if let Some(value) = insert.settings {
            self.init_settings(&value);
        }
        let saved = self.resolve_variables(insert.lookups)?;
        self.with_catalog(true, |catalog, _| {
            let table = catalog
                .tables
                .get(&insert.table)
                .ok_or_else(|| format!("unknown table {}", insert.table))?;
            // An unqualified metadata view can resolve to a user table.
            let reusable = insert.can_reuse && !insert.source.reads_table(catalog);
            let signature = if insert.membership {
                insert
                    .source
                    .bind_membership_source(catalog, insert.slots)?
            } else {
                insert.source.insert_parameter_types(insert.slots)
            };
            if insert.items.is_empty() {
                if signature.is_some() {
                    *result_types = count_types();
                }
                return Ok(None);
            }
            let projection_types = table.bind_returning(
                insert.alias.as_deref().unwrap_or(&insert.table),
                insert.items,
            )?;
            let Some(mut types) = signature else {
                return Ok(None);
            };
            if !reusable || !types.reusable(tokens) {
                return Ok(None);
            }
            *result_types = projection_types;
            if saved.variables.is_empty() && saved.division.is_none() {
                return Ok(None);
            }
            types.resolve(table, insert.columns.as_deref())?;
            Ok(Some(Arc::new(BoundReturning {
                schema: table.schema.clone(),
                saved,
                types,
            })))
        })
    }

    pub(super) fn run_prepared(&mut self, action: Action) -> Result<Output> {
        match action {
            Action::Prepare(name, mut entry, mut returning) => {
                // Rebuilding the AST must not reinterpret operators under EXECUTE's settings.
                entry.template.integer_division = Some(matches!(
                    self.division_mode(),
                    super::variables::DivisionMode::Integer
                ));
                if entry.template.tokens.contains(&Token::Div) {
                    let (command, params) = entry.template.instantiate(None, Default::default())?;
                    returning = entry.template.insert_returning(
                        command,
                        &params,
                        &mut entry.result_types,
                    )?;
                    entry.statement = render(&entry.template, params);
                }
                if let Some(insert) = returning {
                    let insert = *insert;
                    entry.template.returning = self.bind_insert_returning(
                        insert,
                        &entry.template.tokens,
                        &mut entry.result_types,
                    )?;
                }
                self.prepared.insert(name, entry);
            }
            Action::Deallocate(name) => {
                self.prepared.remove(&name);
            }
            Action::Execute(name, args, settings, lookups) => {
                let entry = self
                    .prepared
                    .get(&name)
                    .ok_or("unknown prepared statement")?;
                let (mut command, mut params) = entry
                    .template
                    .instantiate(settings.clone(), self.random.clone())?;
                let mut bound = entry.template.returning.clone();
                if !params.named() && args.len() != params.slots.len() {
                    return Err("parameter count mismatch".into());
                }
                if let Some(value) = settings {
                    self.init_settings(&value);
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
                    && let Command::Sql(action, _, _, lookups, _) = &mut command
                    && let SqlAction::Statement(Statement::Insert(name, ..)) = action.as_ref()
                    && lookups.variables.len() == bound.saved.variables.len()
                    && self.with_catalog(true, |catalog, _| {
                        Ok(catalog
                            .tables
                            .get(name)
                            .is_some_and(|table| Arc::ptr_eq(&table.schema, &bound.schema)))
                    })?
                {
                    if let (Some(slot), Some(saved)) = (&lookups.division, &bound.saved.division) {
                        slot.copy_from(saved);
                    }
                    for (index, saved) in bound.saved.variables.iter().enumerate() {
                        let lookup = &lookups.variables[index];
                        lookup.value.copy_from(&saved.value);
                    }
                    lookups.variables.clear();
                }
                return self.run(command);
            }
        }
        Ok(Output::default())
    }
}

pub(super) type Snapshot = Arc<OnceLock<Vec<super::Row>>>;

pub(super) struct Entry {
    template: Template,
    statement: String,
    parameter_types: Value,
    result_types: Value,
}

fn count_types() -> Value {
    Value::TextList(vec![Some("BIGINT".into())])
}

impl Entry {
    fn new(template: Template, params: Parameters, result_types: Value) -> Self {
        let count = params.slots.len();
        let statement = if template.tokens.contains(&Token::Div) {
            String::new()
        } else {
            render(&template, params)
        };
        Entry {
            template,
            statement,
            result_types,
            parameter_types: if count == 0 {
                Value::Null
            } else {
                Value::TextList(vec![Some("UNKNOWN".into()); count])
            },
        }
    }

    fn result_types(
        stmt: super::query::Statement,
        params: &Parameters,
        tokens: &[Token],
        depends_on_session: bool,
    ) -> Option<Value> {
        use super::query::{Mutation, Statement};
        match stmt {
            Statement::Insert(_, _, source, ..)
                if source.insert_parameter_types(params.slots.len()).is_none() =>
            {
                None
            }
            Statement::Insert(..) => Some(count_types()),
            Statement::Mutate(
                _,
                Mutation::Update { returning, .. } | Mutation::Delete { returning, .. },
                ..,
            ) if returning.is_empty() => Some(count_types()),
            Statement::Read(query) if !depends_on_session => {
                if !params.slots.is_empty() {
                    query.bind_metadata_parameters(&params.slots, tokens)?;
                }
                // A scan of mutable database state must rebind on EXECUTE.
                // Bind against an empty catalog: no stored rows or external readers.
                let schema = super::Catalog {
                    mode: super::query::QueryMode::PreparedMetadata,
                    ..Default::default()
                };
                schema.prepared_types(query)
            }
            _ => None,
        }
    }
}

impl Session {
    pub(super) fn fill_prepared_snapshot(&self, snapshot: Option<Snapshot>) {
        if let Some(snapshot) = snapshot {
            snapshot.get_or_init(|| {
                let mut rows = Vec::with_capacity(self.prepared.len());
                for (name, entry) in &self.prepared {
                    rows.push(vec![
                        Value::Text(name.clone()),
                        Value::Text(entry.statement.clone()),
                        entry.parameter_types.clone(),
                        entry.result_types.clone(),
                    ]);
                }
                rows
            });
        }
    }
}

// Reuse the pilot's validated tokens. Linking a second SQL parser for
// formatting alone consumes several MiB of every worker's address space.
fn render(template: &Template, mut params: Parameters) -> String {
    let tokens = &template.tokens;
    use std::fmt::Write;
    const CALLS: &[&str] = &[
        "weighted_avg",
        "random",
        "abs",
        "getvariable",
        "current_setting",
        "row_number",
        "concat",
        "coalesce",
        "cast",
        "nullif",
        "if",
        "ifnull",
    ];
    const KEYWORDS: &[&str] = &[
        "select",
        "insert",
        "into",
        "values",
        "on",
        "conflict",
        "do",
        "update",
        "set",
        "delete",
        "nothing",
        "returning",
        "from",
        "where",
        "as",
        "over",
        "order",
        "by",
        "limit",
        "and",
        "or",
        "is",
        "not",
        "null",
        "true",
        "false",
        "case",
        "when",
        "then",
        "else",
        "end",
    ];
    let insert_source = params.insert_source.filter(|&(start, _)| {
        matches!(&tokens[tokens.len()-start], Token::Word(w) if w.value.eq_ignore_ascii_case("values"))
    });
    let mut words = params.display.words.into_iter().peekable();
    let mut names = params.display.occurrences.into_iter();
    // Link prefixes by token in one pass. Outer expressions finish last
    // and must print first when several begin at the same token.
    let mut heads = Vec::new();
    if !params.display.starts.is_empty() {
        heads.resize(tokens.len() + 1, 0);
    }
    for (i, (start, _)) in params.display.starts.iter_mut().enumerate() {
        *start = std::mem::replace(&mut heads[*start], i + 1);
    }
    let mut binary_ends = params.display.binary_ends.into_iter().peekable();
    let mut cast_types = params.display.cast_types.into_iter().peekable();
    let mut sql = String::new();
    let mut space = false;
    for (i, token) in tokens.iter().enumerate() {
        let remaining = tokens.len() - i;
        if params.omitted_alias.contains(&(remaining - 1)) {
            continue;
        }
        let display = words.next_if(|(end, _)| *end == remaining - 1);
        if space
            && !display.is_some_and(|(_, text)| text.starts_with(')'))
            && !matches!(
                token,
                Token::Comma | Token::RParen | Token::Period | Token::DoubleColon
            )
        {
            sql.push(' ');
        }
        // The INSERT parser records the remaining token counts around its query.
        if insert_source.is_some_and(|(start, _)| start == remaining) {
            sql.push('(');
        }
        let mut head = heads.get(remaining).copied().unwrap_or_default();
        while head != 0 {
            let (next, text) = params.display.starts[head - 1];
            sql.push_str(text);
            head = next;
        }
        if let Some((_, text)) = display {
            sql.push_str(text);
        } else if let Some((_, ty)) = cast_types.next_if(|(end, _)| *end == remaining - 1) {
            sql.push_str(&ty.sql_name().expect("parsed cast target"));
            if i > 0 && tokens[i - 1] == Token::DoubleColon {
                sql.push(')');
            }
        } else {
            match token {
                Token::DoubleColon => sql.push_str(" AS "),
                Token::Div if template.integer_division == Some(true) => sql.push_str("//"),
                Token::Neq => sql.push_str("!="),
                Token::Placeholder(_) => write!(sql, "${}", names.next().unwrap()).unwrap(),
                Token::SingleQuotedString(s) => write!(sql, "'{}'", s.replace('\'', "''")).unwrap(),
                Token::Word(w) if w.quote_style == Some('"') => {
                    write!(sql, "\"{}\"", w.value.replace('"', "\"\"")).unwrap()
                }
                Token::Word(w) if w.quote_style.is_none() => {
                    // The tokenizer also flags valid identifiers (e.g. date) as keywords.
                    let word = w.value.to_ascii_lowercase();
                    if matches!(tokens.get(i + 1), Some(Token::LParen))
                        && CALLS.contains(&word.as_str())
                    {
                        sql.push_str(match word.as_str() {
                            "cast" => "CAST",
                            "coalesce" => "COALESCE",
                            _ => &word,
                        });
                        space = false;
                        continue;
                    }
                    let alias = matches!(tokens[..i].last(), Some(Token::Word(w))
                        if w.quote_style.is_none() && w.value.eq_ignore_ascii_case("as"));
                    if !alias && KEYWORDS.contains(&word.as_str()) {
                        sql.push_str(&word.to_ascii_uppercase());
                    } else {
                        sql.push_str(&w.value);
                    }
                }
                _ => write!(sql, "{token}").unwrap(),
            }
        }
        while binary_ends.next_if_eq(&(remaining - 1)).is_some() {
            sql.push(')');
        }
        if insert_source.is_some_and(|(_, end)| end == remaining - 1) {
            sql.push(')');
        }
        space = !display.is_some_and(|(_, text)| text.ends_with('('))
            && !matches!(token, Token::LParen | Token::Period | Token::DoubleColon);
    }
    sql
}
