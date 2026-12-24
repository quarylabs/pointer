use super::{Expr, Output, Parser, Result, Session, Token, Type, Value};

pub(super) struct Table {
    types: Vec<Type>,
    data: Output,
}

pub(super) enum Statement {
    Create(String, Vec<String>, Vec<Type>),
    Insert(String, Query),
    Read(Query),
}
pub(super) type Query = Vec<Term>;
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
}
pub(super) struct Source {
    relation: Relation,
    alias: Option<String>,
    columns: Vec<String>,
}
enum Relation {
    Table(String),
    Derived(Query),
}

impl Parser {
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
        Ok(terms)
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
        } else if self.keyword("values") {
            Relation::Derived(vec![self.values()?])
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
        for term in q {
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
            if result.names.is_empty() {
                result.names = data.names
            } else if result.names.len() != data.names.len() {
                return Err("UNION width mismatch".into());
            }
            result.rows.extend(data.rows);
        }
        Ok(result)
    }
    fn scan(&self, source: Source) -> Result<Output> {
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
        };
        if source.columns.len() > data.names.len() {
            return Err("too many column aliases".into());
        }
        for (i, name) in data.names.iter_mut().enumerate() {
            if let Some(alias) = source.columns.get(i) {
                *name = alias.clone()
            }
            if let Some(q) = &qualifier {
                *name = format!("{q}.{name}")
            }
        }
        Ok(data)
    }
    fn select(
        &self,
        items: Vec<Item>,
        sources: Vec<Source>,
        mut filter: Option<Expr>,
    ) -> Result<Output> {
        let mut input = Output {
            names: vec![],
            rows: vec![vec![]],
        };
        for source in sources {
            let right = self.scan(source)?;
            if input.rows.len().saturating_mul(right.rows.len()) > 1_000_000 {
                return Err("cross product limit".into());
            }
            input.names.extend(right.names);
            input.rows = input
                .rows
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
            x.bind(&input.names)?
        }
        let mut out = Output::default();
        let mut exprs = vec![];
        for item in items {
            match item {
                Item::Star => {
                    if input.names.is_empty() {
                        return Err("star requires a source".into());
                    }
                    for (i, n) in input.names.iter().enumerate() {
                        out.names.push(short(n));
                        exprs.push(Expr::Slot(i));
                    }
                }
                Item::Expression(mut x, alias) => {
                    out.names.push(alias.unwrap_or_else(|| match &x {
                        Expr::Column(n) => short(n),
                        _ => format!("expr{}", exprs.len()),
                    }));
                    x.bind(&input.names)?;
                    exprs.push(x);
                }
            }
        }
        for row in input.rows {
            if let Some(x) = &filter {
                match x.eval(&row)? {
                    Value::Bool(true) => {}
                    Value::Bool(false) | Value::Null => continue,
                    _ => return Err("expected boolean filter".into()),
                }
            }
            out.rows
                .push(exprs.iter().map(|x| x.eval(&row)).collect::<Result<_>>()?);
        }
        Ok(out)
    }
}
fn short(name: &str) -> String {
    name.rsplit('.').next().unwrap().to_owned()
}
