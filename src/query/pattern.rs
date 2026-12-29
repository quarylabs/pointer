use super::{Input, Output, Parser, Result, SortKey, Table, Token, Type, Value};
use crate::Row;

mod program;
use program::Program;

const MAX_ROWS: usize = 32768;
const MAX_CELLS: usize = 262144;

pub(super) struct Pattern {
    partition: Option<String>,
    order: SortKey<String>,
    measures: Vec<(String, Measure)>,
    all: bool,
    symbols: Vec<String>,
    program: Program,
    anchored_start: bool,
    anchored_end: bool,
    definitions: Vec<Vec<Test>>,
}

enum Measure {
    Number,
    Classifier,
    Count,
    First(String),
    Last(String, bool),
    Scoped(String, String),
}

enum Operand {
    Column(String),
    Previous(String),
    Next(String),
    Start(String),
    Number,
    Literal(Value),
}

struct Test(Operand, Token, Operand);

impl Parser {
    fn pattern_operand(&mut self, start: Option<&str>, current: &str) -> Result<Operand> {
        let op = if self.function("prev") {
            Operand::Previous(self.ident()?)
        } else if self.function("next") {
            Operand::Next(self.ident()?)
        } else if self.function("match_number") {
            Operand::Number
        } else if self.function("last") || self.function("first") {
            let variable = self.declared_name()?;
            if !start.is_some_and(|s| s.eq_ignore_ascii_case(&variable)) {
                return Err("expected unique preceding pattern variable".into());
            }
            self.expect(Token::Period)?;
            Operand::Start(self.ident()?)
        } else if matches!(self.peek(), Token::Number(..)) {
            return Ok(Operand::Literal(Value::BigInt(
                self.nonnegative_integer()?
                    .try_into()
                    .map_err(|_| "pattern integer range")?,
            )));
        } else if let Token::SingleQuotedString(s) = self.peek() {
            let value = Value::Text(s.clone());
            self.tokens.next();
            return Ok(Operand::Literal(value));
        } else {
            let name = self.ident()?;
            if !self.eat(Token::Period) {
                return Ok(Operand::Column(name));
            }
            if !name.eq_ignore_ascii_case(current) {
                return Err("expected current pattern variable".into());
            }
            return Ok(Operand::Column(self.ident()?));
        };
        self.expect(Token::RParen)?;
        Ok(op)
    }

    fn pattern_measure(&mut self) -> Result<Measure> {
        let final_value =
            (self.at_keyword(1, "first") || self.at_keyword(1, "last")) && self.keyword("final");
        let m = if !final_value && self.function("count") {
            self.expect(Token::Mul)?;
            Measure::Count
        } else if self.function("first") {
            Measure::First(self.ident()?)
        } else if self.function("last") {
            Measure::Last(self.ident()?, final_value)
        } else if final_value {
            return Err("unsupported FINAL measure".into());
        } else if self.function("match_number") {
            Measure::Number
        } else if self.function("classifier") {
            Measure::Classifier
        } else {
            let name = self.declared_name()?;
            if self.eat(Token::Period) {
                return Ok(Measure::Scoped(name, self.ident()?));
            }
            return Ok(Measure::Last(name.to_ascii_lowercase(), false));
        };
        self.expect(Token::RParen)?;
        Ok(m)
    }

    pub(super) fn row_pattern(&mut self) -> Result<Pattern> {
        let partition = if self.keyword("partition") {
            self.require("by")?;
            Some(self.ident()?)
        } else {
            None
        };
        self.require("order")?;
        self.require("by")?;
        let key = self.ident()?;
        let order = self.sort_key(key)?;
        self.require("measures")?;
        let mut measures = vec![];
        loop {
            if measures.len() >= 16 {
                return Err("pattern measure limit".into());
            }
            let m = self.pattern_measure()?;
            self.require("as")?;
            let alias = self.ident()?;
            if measures.iter().any(|(name, _)| name == &alias) {
                return Err("duplicate measure alias".into());
            }
            measures.push((alias, m));
            if !self.eat(Token::Comma) {
                break;
            }
        }
        let all = self.keyword("all");
        if all || self.keyword("one") {
            self.require(if all { "rows" } else { "row" })?;
            self.require("per")?;
            self.require("match")?;
        }
        if self.keyword("after") {
            for word in ["match", "skip", "past", "last", "row"] {
                self.require(word)?;
            }
        }
        self.require("pattern")?;
        self.expect(Token::LParen)?;
        let anchored_start = self.eat(Token::Caret);
        let end = Token::Placeholder("$".into());
        let mut symbols = vec![];
        let program = Program::parse(self, &mut symbols, anchored_start)?;
        let anchored_end = self.eat(end);
        self.expect(Token::RParen)?;
        if !symbols.is_empty() {
            self.require("define")?;
        }
        let mut definitions = vec![];
        for index in 0..symbols.len() {
            if index != 0 {
                self.expect(Token::Comma)?;
            }
            let variable = self.declared_name()?;
            if !variable.eq_ignore_ascii_case(&symbols[index]) {
                return Err("expected pattern definition in order".into());
            }
            symbols[index] = variable;
            self.require("as")?;
            let start = (index == 1 && program.unique_start).then_some(symbols[0].as_str());
            let mut tests = vec![];
            if !self.keyword("true") {
                loop {
                    let left = self.pattern_operand(start, &symbols[index])?;
                    let Some(
                        op @ (Token::Eq
                        | Token::Neq
                        | Token::Lt
                        | Token::Gt
                        | Token::LtEq
                        | Token::GtEq),
                    ) = self.tokens.next()
                    else {
                        return Err("unsupported pattern comparison".into());
                    };
                    tests.push(Test(
                        left,
                        op,
                        self.pattern_operand(start, &symbols[index])?,
                    ));
                    if !self.keyword("and") {
                        break;
                    }
                    if tests.len() >= 8 {
                        return Err("pattern condition limit".into());
                    }
                }
            }
            definitions.push(tests);
        }
        self.expect(Token::RParen)?;
        Ok(Pattern {
            partition,
            order,
            measures,
            all,
            symbols,
            program,
            anchored_start,
            anchored_end,
            definitions,
        })
    }
}

fn slot(input: &Input<'_>, name: &str) -> Result<usize> {
    input
        .names
        .iter()
        .position(|b| b.name == name)
        .ok_or_else(|| format!("unknown pattern column {name}").into())
}

struct Cursor<'a> {
    rows: &'a [&'a Row],
    start: usize,
    pos: usize,
    number: u64,
}

struct BoundOperand<'a> {
    operand: &'a Operand,
    col: usize,
    ty: Type,
}

impl Operand {
    fn bind(&self, input: &Input<'_>) -> Result<BoundOperand<'_>> {
        let (col, ty) = match self {
            Self::Column(n) | Self::Previous(n) | Self::Next(n) | Self::Start(n) => {
                let i = slot(input, n)?;
                (i, input.columns[i])
            }
            Self::Literal(v) => (0, v.ty()),
            Self::Number => (0, Type::UBigInt),
        };
        Ok(BoundOperand {
            operand: self,
            col,
            ty,
        })
    }
}

impl BoundOperand<'_> {
    fn value<'a>(&'a self, c: &'a Cursor, number: &'a Value) -> &'a Value {
        let row = match self.operand {
            Operand::Previous(_) => c.pos.wrapping_sub(1),
            Operand::Next(_) => c.pos + 1,
            Operand::Start(_) => c.start,
            Operand::Column(_) => c.pos,
            Operand::Literal(v) => return v,
            Operand::Number => return number,
        };
        c.rows.get(row).map_or(&Value::Null, |r| &r[self.col])
    }
}

impl Test {
    fn bind(&self, input: &Input<'_>) -> Result<impl Fn(&Cursor<'_>) -> bool + '_> {
        let left = self.0.bind(input)?;
        let right = self.2.bind(input)?;
        if (left.ty == Type::Text) != (right.ty == Type::Text) {
            return Err("mixed text and integer pattern comparison".into());
        }
        Ok(move |c: &Cursor| {
            let number = Value::UBigInt(c.number);
            let a = left.value(c, &number);
            let b = right.value(c, &number);
            a.binary(&self.1, b).expect("validated pattern comparison") == Value::Bool(true)
        })
    }
}

enum Field {
    Input(usize),
    First(usize),
    Last(usize),
    Scoped(usize, usize),
    Source(usize),
    Number,
    Classifier,
    Count,
}

impl Pattern {
    pub(super) fn run(&self, input: Input<'_>) -> Result<Table> {
        if input.rows.len() > MAX_ROWS
            || input.names.len() > 64
            || input
                .columns
                .iter()
                .any(|t| !matches!(t, Type::Int | Type::BigInt | Type::Text))
        {
            return Err("pattern requires bounded INT/BIGINT/VARCHAR input".into());
        }
        // Bound the payload even when a single FIRST value fans out to every cell.
        if input
            .rows
            .iter()
            .flatten()
            .any(|v| matches!(v, Value::Text(s) if s.len() > 64))
        {
            return Err("pattern text limit".into());
        }
        let reads_start =
            self.definitions.iter().flatten().any(|Test(a, _, b)| {
                matches!(a, Operand::Start(_)) || matches!(b, Operand::Start(_))
            });
        if self.anchored_end && !self.anchored_start && self.program.repeated_tail && reads_start {
            return Err("end-anchored repetition with start-dependent tests".into());
        }
        for (i, binding) in input.names.iter().enumerate() {
            if slot(&input, &binding.name)? != i {
                return Err("duplicate pattern input".into());
            }
        }
        let part = self
            .partition
            .as_ref()
            .map(|n| slot(&input, n))
            .transpose()?;
        let key = slot(&input, &self.order.column)?;
        let definitions = self
            .definitions
            .iter()
            .map(|tests| {
                tests
                    .iter()
                    .map(|t| t.bind(&input))
                    .collect::<Result<Vec<_>>>()
            })
            .collect::<Result<Vec<_>>>()?;
        let mut fields = vec![];
        let mut data = Output::default();
        let mut types = vec![];
        let mut add = |name: &str, field: Field| {
            let mut output_name = name.to_owned();
            let mut suffix = 1;
            while data.names.contains(&output_name) {
                output_name = format!("{name}_{suffix}");
                suffix += 1;
            }
            types.push(match field {
                Field::Input(i)
                | Field::First(i)
                | Field::Last(i)
                | Field::Scoped(_, i)
                | Field::Source(i) => input.columns[i],
                Field::Count => Type::BigInt,
                Field::Number => Type::UBigInt,
                Field::Classifier => Type::Text,
            });
            data.names.push(output_name);
            fields.push(field);
        };
        if let Some(i) = part {
            add(&input.names[i].name, Field::Source(i));
        }
        if self.all && part != Some(key) {
            add(&input.names[key].name, Field::Source(key));
        }
        for (name, m) in &self.measures {
            add(
                name,
                match m {
                    Measure::Scoped(s, n) => {
                        let id = self
                            .symbols
                            .iter()
                            .position(|v| v.eq_ignore_ascii_case(s))
                            .ok_or("unknown pattern variable")?;
                        Field::Scoped(id, slot(&input, n)?)
                    }
                    Measure::First(n) => Field::First(slot(&input, n)?),
                    Measure::Last(n, true) => Field::Last(slot(&input, n)?),
                    Measure::Last(n, false) => Field::Input(slot(&input, n)?),
                    Measure::Count => Field::Count,
                    Measure::Number => Field::Number,
                    Measure::Classifier => Field::Classifier,
                },
            );
        }
        if self.all {
            for (i, binding) in input.names.iter().enumerate() {
                if Some(i) != part && i != key {
                    add(&binding.name, Field::Source(i));
                }
            }
        }
        if input.rows.len() * fields.len() > MAX_CELLS {
            return Err("pattern cell limit".into());
        }
        let mut rows: Vec<_> = input.rows.iter().collect();
        let mut steps = program::MAX_STEPS;
        let group = |a: &Row, b: &Row| {
            let Some(i) = part else {
                return std::cmp::Ordering::Equal;
            };
            match (&a[i], &b[i]) {
                (Value::Null, Value::Null) => std::cmp::Ordering::Equal,
                (Value::Null, _) => std::cmp::Ordering::Less,
                (_, Value::Null) => std::cmp::Ordering::Greater,
                (a, b) => a.compare(b).expect("validated partition key"),
            }
        };
        rows.sort_by(|a, b| {
            group(a, b).then_with(|| self.order.compare_as(&a[key], &b[key], input.columns[key]))
        });
        for partition in rows.chunk_by(|a, b| group(a, b).is_eq()) {
            let mut c = Cursor {
                rows: partition,
                start: 0,
                pos: 0,
                number: 1,
            };
            let mut search = self.program.search(partition.len(), reads_start);
            let accepts = |id: usize, c: &Cursor| definitions[id].iter().all(|test| test(c));
            let mut captured = vec![None; self.symbols.len()];
            while c.start < partition.len() && (!self.anchored_start || c.start == 0) {
                let Some(path) = search.run(&mut c, self.anchored_end, &mut steps, accepts)? else {
                    c.start += 1;
                    continue;
                };
                captured.fill(None);
                for offset in 0..path.len().max(1) {
                    let i = c.start + offset;
                    let symbol = path.get(offset).copied();
                    if let Some(id) = symbol {
                        captured[id] = Some(i);
                        if !self.all && i + 1 != c.pos {
                            continue;
                        }
                    }
                    data.rows.push(
                        fields
                            .iter()
                            .map(|f| match *f {
                                Field::Source(j) => partition[i][j].clone(),
                                Field::Count => {
                                    Value::BigInt((i + 1 - c.start).min(path.len()) as i64)
                                }
                                Field::Number => Value::UBigInt(c.number),
                                Field::Scoped(id, j) => captured[id]
                                    .map_or(Value::Null, |row| partition[row][j].clone()),
                                Field::Classifier => symbol.map_or(Value::Null, |id| {
                                    Value::Text(self.symbols[id].clone())
                                }),
                                _ if path.is_empty() => Value::Null,
                                Field::Input(j) => partition[i][j].clone(),
                                Field::First(j) => partition[c.start][j].clone(),
                                Field::Last(j) => partition[c.pos - 1][j].clone(),
                            })
                            .collect(),
                    );
                }
                c.start = c.pos.max(c.start + 1);
                c.number += 1;
            }
        }
        Ok(Table { types, data })
    }
}
