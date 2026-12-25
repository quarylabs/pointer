use super::{Expr, Output, Parser, Result, Session, Token, Type, Value};

const MAX_PRODUCT_ROWS: usize = 1_000_000;

pub(super) struct Table {
    types: Vec<Type>,
    data: Output,
}

pub(super) enum Statement {
    Create(String, Vec<String>, Vec<Type>),
    Insert(String, Query),
    Read(Query),
}
#[derive(Default)]
pub(super) struct Query {
    terms: Vec<Term>,
    order: Vec<SortKey>,
    limit: Option<usize>,
}
struct SortKey {
    column: SortColumn,
    descending: bool,
    nulls_first: bool,
}
enum SortColumn {
    Name(String),
    Position(usize),
}

impl SortKey {
    fn resolve(&self, branches: &[Vec<String>]) -> Result<usize> {
        match &self.column {
            SortColumn::Position(n) if (1..=branches[0].len()).contains(n) => Ok(n - 1),
            SortColumn::Position(_) => Err("ORDER BY position out of range".into()),
            SortColumn::Name(name) => {
                let mut slot = None;
                for names in branches {
                    for (i, n) in names.iter().enumerate() {
                        if n == name && slot.replace(i).is_some_and(|old| old != i) {
                            return Err(format!("ambiguous ORDER BY column {name}"));
                        }
                    }
                }
                slot.ok_or_else(|| format!("unknown ORDER BY column {name}"))
            }
        }
    }

    fn compare(&self, a: &Value, b: &Value) -> std::cmp::Ordering {
        let (a_null, b_null) = (a == &Value::Null, b == &Value::Null);
        if a_null || b_null {
            return if self.nulls_first {
                b_null.cmp(&a_null)
            } else {
                a_null.cmp(&b_null)
            };
        }
        let order = a.compare(b).expect("validated sort column");
        if self.descending {
            order.reverse()
        } else {
            order
        }
    }
}
pub(super) enum Term {
    Values(Vec<Vec<Expr>>),
    Select {
        items: Vec<Item>,
        sources: Vec<Source>,
        filter: Option<Expr>,
    },
}
pub(super) enum Item {
    Star,
    Expression(Expr, Option<String>),
    Aggregate(Aggregate, Option<String>),
}
pub(super) enum Aggregate {
    Count(Option<Expr>),
    Min(Expr),
}
impl Aggregate {
    fn update(&self, state: &mut Value, row: &[Value]) -> Result<()> {
        match self {
            Self::Count(arg) => {
                if let Some(x) = arg
                    && x.eval(row)? == Value::Null
                {
                    return Ok(());
                }
                *state = state.clone().binary(&Token::Plus, Value::Int(1))?;
            }
            Self::Min(x) => {
                let value = x.eval(row)?;
                if value != Value::Null && (*state == Value::Null || value.compare(state)?.is_lt())
                {
                    *state = value;
                }
            }
        }
        Ok(())
    }
}
pub(super) struct Source {
    relation: Relation,
    alias: Option<String>,
    columns: Vec<String>,
}
enum Relation {
    Table(String),
    Derived(Query),
    Range(Expr),
}

impl Parser {
    fn function(&mut self, name: &str) -> bool {
        matches!(self.tokens.as_slice().get(1), Some(Token::LParen))
            && self.keyword(name)
            && self.eat(Token::LParen)
    }
    pub(super) fn require(&mut self, k: &str) -> Result<()> {
        if self.keyword(k) {
            Ok(())
        } else {
            Err(format!("expected {k}"))
        }
    }
    pub(super) fn ident(&mut self) -> Result<String> {
        match self.tokens.next() {
            Some(Token::Word(w)) => Ok(w.value.to_ascii_lowercase()),
            _ => Err("expected identifier".into()),
        }
    }
    fn alias(&mut self) -> Result<Option<String>> {
        if self.keyword("as")
            || matches!(self.peek(),Token::Word(w) if w.quote_style.is_some() || w.keyword==sqlparser::keywords::Keyword::NoKeyword)
        {
            Ok(Some(self.ident()?))
        } else {
            Ok(None)
        }
    }
    pub(super) fn statement(&mut self) -> Result<Statement> {
        if self.keyword("create") {
            self.require("table")?;
            let name = self.ident()?;
            self.expect(Token::LParen)?;
            let mut names = vec![];
            let mut types = vec![];
            loop {
                let col = self.ident()?;
                if names.contains(&col) {
                    return Err(format!("duplicate column {col}"));
                }
                names.push(col);
                types.push(self.ty()?);
                if !self.eat(Token::Comma) {
                    break;
                }
            }
            self.expect(Token::RParen)?;
            Ok(Statement::Create(name, names, types))
        } else if self.keyword("insert") {
            self.require("into")?;
            Ok(Statement::Insert(self.ident()?, self.query(0)?))
        } else {
            Ok(Statement::Read(self.query(0)?))
        }
    }
    fn query(&mut self, depth: u8) -> Result<Query> {
        if depth > 24 {
            return Err("query depth limit".into());
        }
        let mut terms = vec![];
        loop {
            if self.keyword("values") {
                terms.push(self.values()?)
            } else {
                self.require("select")?;
                let mut items = vec![];
                loop {
                    if self.eat(Token::Mul) {
                        items.push(Item::Star)
                    } else if self.function("count") {
                        let arg = if self.eat(Token::Mul) || self.peek() == &Token::RParen {
                            None
                        } else {
                            Some(self.expr(0, 0)?)
                        };
                        self.expect(Token::RParen)?;
                        items.push(Item::Aggregate(Aggregate::Count(arg), self.alias()?))
                    } else if self.function("min") {
                        let arg = self.expr(0, 0)?;
                        self.expect(Token::RParen)?;
                        items.push(Item::Aggregate(Aggregate::Min(arg), self.alias()?))
                    } else {
                        items.push(Item::Expression(self.expr(0, 0)?, self.alias()?))
                    }
                    if !self.eat(Token::Comma) {
                        break;
                    }
                }
                let mut sources = vec![];
                if self.keyword("from") {
                    loop {
                        sources.push(self.source(depth)?);
                        if !self.eat(Token::Comma) {
                            break;
                        }
                    }
                }
                let filter = if self.keyword("where") {
                    Some(self.expr(0, 0)?)
                } else {
                    None
                };
                terms.push(Term::Select {
                    items,
                    sources,
                    filter,
                });
            }
            if !self.keyword("union") {
                break;
            }
            self.require("all")?;
        }
        let mut order = vec![];
        if self.keyword("order") {
            self.require("by")?;
            loop {
                let column = if matches!(self.peek(), Token::Number(..)) {
                    SortColumn::Position(self.nonnegative_integer()?)
                } else {
                    SortColumn::Name(self.ident()?)
                };
                let descending = !self.keyword("asc") && self.keyword("desc");
                let nulls_first = self.keyword("nulls")
                    && if self.keyword("first") {
                        true
                    } else {
                        self.require("last")?;
                        false
                    };
                order.push(SortKey {
                    column,
                    descending,
                    nulls_first,
                });
                if !self.eat(Token::Comma) {
                    break;
                }
            }
        }
        let limit = self
            .keyword("limit")
            .then(|| self.nonnegative_integer())
            .transpose()?;
        Ok(Query {
            terms,
            order,
            limit,
        })
    }
    fn nonnegative_integer(&mut self) -> Result<usize> {
        if let Some(Token::Number(n, false)) = self.tokens.next()
            && let Ok(n) = n.parse::<i64>()
            && let Ok(n) = usize::try_from(n)
        {
            return Ok(n);
        }
        Err("expected nonnegative integer".into())
    }
    fn values(&mut self) -> Result<Term> {
        let mut rows = vec![];
        loop {
            self.expect(Token::LParen)?;
            let mut row = vec![];
            loop {
                row.push(self.expr(0, 0)?);
                if !self.eat(Token::Comma) {
                    break;
                }
            }
            self.expect(Token::RParen)?;
            rows.push(row);
            if !matches!(self.tokens.as_slice(), [Token::Comma, Token::LParen, ..]) {
                break;
            }
            self.tokens.next();
        }
        Ok(Term::Values(rows))
    }
    fn source(&mut self, depth: u8) -> Result<Source> {
        let relation = if self.eat(Token::LParen) {
            let q = self.query(depth + 1)?;
            self.expect(Token::RParen)?;
            Relation::Derived(q)
        } else if self.function("range") {
            let end = self.expr(0, 0)?;
            self.expect(Token::RParen)?;
            Relation::Range(end)
        } else if self.keyword("values") {
            Relation::Derived(Query {
                terms: vec![self.values()?],
                ..Query::default()
            })
        } else {
            Relation::Table(self.ident()?)
        };
        let alias = self.alias()?;
        let mut columns = vec![];
        if alias.is_some() && self.eat(Token::LParen) {
            loop {
                columns.push(self.ident()?);
                if !self.eat(Token::Comma) {
                    break;
                }
            }
            self.expect(Token::RParen)?;
        }
        Ok(Source {
            relation,
            alias,
            columns,
        })
    }
}

impl Session {
    pub(super) fn run(&mut self, stmt: Statement) -> Result<Output> {
        match stmt {
            Statement::Read(q) => return self.query(q),
            Statement::Create(name, names, types) => {
                if self.tables.contains_key(&name) {
                    return Err(format!("table {name} already exists"));
                }
                self.tables.insert(
                    name,
                    Table {
                        types,
                        data: Output {
                            names,
                            rows: vec![],
                        },
                    },
                );
            }
            Statement::Insert(name, q) => {
                let mut data = self.query(q)?;
                let table = self
                    .tables
                    .get_mut(&name)
                    .ok_or_else(|| format!("unknown table {name}"))?;
                if table.types.len() != data.names.len() {
                    return Err("wrong insert width".into());
                }
                for row in &mut data.rows {
                    for (v, t) in row.iter_mut().zip(&table.types) {
                        *v = v.clone().cast(*t)?;
                    }
                }
                table.data.rows.extend(data.rows);
            }
        }
        Ok(Output::default())
    }
    fn query(&self, q: Query) -> Result<Output> {
        let mut result = Output::default();
        let mut branches: Vec<Vec<String>> = vec![];
        for term in q.terms {
            let data = match term {
                Term::Values(rows) => {
                    let width = rows[0].len();
                    let mut data = Output {
                        names: (0..width).map(|i| format!("col{i}")).collect(),
                        rows: vec![],
                    };
                    for row in rows {
                        if row.len() != width {
                            return Err("inconsistent VALUES width".into());
                        }
                        data.rows
                            .push(row.iter().map(|x| x.eval(&[])).collect::<Result<_>>()?);
                    }
                    data
                }
                Term::Select {
                    items,
                    sources,
                    filter,
                } => self.select(items, sources, filter)?,
            };
            if branches
                .first()
                .is_some_and(|names| names.len() != data.names.len())
            {
                return Err("UNION width mismatch".into());
            }
            branches.push(data.names);
            result.rows.extend(data.rows);
        }
        if !q.order.is_empty() {
            let mut keys = vec![];
            for key in q.order {
                let slot = key.resolve(&branches)?;
                // UNION ALL and VALUES may contain mixed types. Reject incomparable
                // keys before handing an infallible comparator to sort_by.
                let mut sample = None;
                for value in result
                    .rows
                    .iter()
                    .map(|row| &row[slot])
                    .filter(|v| **v != Value::Null)
                {
                    value.compare(sample.get_or_insert(value))?;
                }
                keys.push((slot, key));
            }
            result.rows.sort_by(|a, b| {
                keys.iter()
                    .map(|(i, key)| key.compare(&a[*i], &b[*i]))
                    .find(|ord| !ord.is_eq())
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
        }
        if let Some(limit) = q.limit {
            result.rows.truncate(limit);
        }
        result.names = branches.remove(0);
        Ok(result)
    }
    fn scan(&self, source: Source) -> Result<(Output, Option<String>)> {
        let (mut data, qualifier) = match source.relation {
            Relation::Table(n) => (
                self.tables
                    .get(&n)
                    .ok_or_else(|| format!("unknown table {n}"))?
                    .data
                    .clone(),
                source.alias.or(Some(n)),
            ),
            Relation::Derived(q) => (self.query(q)?, source.alias),
            Relation::Range(bound) => {
                let end = match bound.eval(&[])? {
                    Value::Int(n) => n.max(0),
                    Value::Null => 0,
                    _ => return Err("expected integer range bound".into()),
                };
                if end as usize > MAX_PRODUCT_ROWS {
                    return Err("range limit".into());
                }
                (
                    Output {
                        names: vec!["range".into()],
                        rows: (0..end).map(|n| vec![Value::Int(n)]).collect(),
                    },
                    source.alias.or_else(|| Some("range".into())),
                )
            }
        };
        if source.columns.len() > data.names.len() {
            return Err("too many column aliases".into());
        }
        for (i, name) in data.names.iter_mut().enumerate() {
            if let Some(alias) = source.columns.get(i) {
                *name = alias.clone()
            }
        }
        Ok((data, qualifier))
    }
    fn select(
        &self,
        items: Vec<Item>,
        sources: Vec<Source>,
        mut filter: Option<Expr>,
    ) -> Result<Output> {
        let mut names = vec![];
        let mut rows: Vec<super::Row> = vec![vec![]];
        for (index, source) in sources.into_iter().enumerate() {
            let (right, q) = self.scan(source)?;
            if rows.len().saturating_mul(right.rows.len()) > MAX_PRODUCT_ROWS {
                return Err("cross product limit".into());
            }
            names.extend(right.names.into_iter().map(|n| (q.clone(), n)));
            if index == 0 {
                rows = right.rows;
                continue;
            }
            rows = rows
                .iter()
                .flat_map(|l| {
                    right
                        .rows
                        .iter()
                        .map(move |r| l.iter().chain(r).cloned().collect())
                })
                .collect();
        }
        if let Some(x) = &mut filter {
            x.bind(&names)?
        }
        let mut out = Output::default();
        let mut exprs = vec![];
        let mut aggregates = vec![];
        let mut states = vec![];
        for item in items {
            match item {
                Item::Aggregate(mut agg, alias) => {
                    out.names
                        .push(alias.unwrap_or_else(|| format!("expr{}", aggregates.len())));
                    match &mut agg {
                        Aggregate::Count(arg) => {
                            if let Some(x) = arg {
                                x.bind(&names)?;
                            }
                            states.push(Value::Int(0));
                        }
                        Aggregate::Min(x) => {
                            x.bind(&names)?;
                            states.push(Value::Null);
                        }
                    }
                    aggregates.push(agg);
                }
                Item::Star => {
                    if names.is_empty() {
                        return Err("star requires a source".into());
                    }
                    for (i, (_, n)) in names.iter().enumerate() {
                        out.names.push(n.clone());
                        exprs.push(Expr::Slot(i));
                    }
                }
                Item::Expression(mut x, alias) => {
                    out.names.push(alias.unwrap_or_else(|| match &x {
                        Expr::Column(_, n) => n.clone(),
                        _ => format!("expr{}", exprs.len()),
                    }));
                    x.bind(&names)?;
                    exprs.push(x);
                }
            }
        }
        if !aggregates.is_empty() && !exprs.is_empty() {
            return Err("mixed aggregate and scalar projections not supported".into());
        }
        for row in rows {
            if let Some(x) = &filter {
                match x.eval(&row)? {
                    Value::Bool(true) => {}
                    Value::Bool(false) | Value::Null => continue,
                    _ => return Err("expected boolean filter".into()),
                }
            }
            if aggregates.is_empty() {
                out.rows
                    .push(exprs.iter().map(|x| x.eval(&row)).collect::<Result<_>>()?);
            } else {
                for (agg, state) in aggregates.iter().zip(&mut states) {
                    agg.update(state, &row)?;
                }
            }
        }
        if !aggregates.is_empty() {
            out.rows.push(states);
        }
        Ok(out)
    }
}
