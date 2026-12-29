use super::{Input, Output, Parser, Result, SortKey, Table, Token, Type, Value};
use crate::Row;

const MAX_ROWS: usize = 32768;
const MAX_CELLS: usize = 262144;

pub(super) struct Pattern {
    partition: Option<String>,
    order: SortKey<String>,
    measures: Vec<(String, Measure)>,
    all: bool,
    symbols: Vec<String>,
    repeat_last: bool,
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
    Literal(i64),
}

struct Test(Operand, Token, Operand);

impl Parser {
    fn pattern_operand(&mut self, start: Option<&str>) -> Result<Operand> {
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
            return Ok(Operand::Literal(
                self.nonnegative_integer()?
                    .try_into()
                    .map_err(|_| "pattern integer range")?,
            ));
        } else {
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
        let mut symbols = vec![self.declared_name()?];
        if matches!(self.peek(), Token::Word(_)) {
            symbols.push(self.declared_name()?);
        }
        if symbols.iter().any(|s| s.is_empty() || s.len() > 64) {
            return Err("pattern symbol length".into());
        }
        let repeat_last = self.eat(Token::Plus);
        self.expect(Token::RParen)?;
        self.require("define")?;
        let mut definitions = vec![];
        for index in 0..symbols.len() {
            if index == 1 && symbols[1].eq_ignore_ascii_case(&symbols[0]) {
                symbols[1] = symbols[0].clone();
                break;
            }
            if index != 0 {
                self.expect(Token::Comma)?;
            }
            let variable = self.declared_name()?;
            if !variable.eq_ignore_ascii_case(&symbols[index]) {
                return Err("expected pattern definition in order".into());
            }
            symbols[index] = variable;
            self.require("as")?;
            let start = (index == 1).then_some(symbols[0].as_str());
            let mut tests = vec![];
            if !self.keyword("true") {
                loop {
                    let left = self.pattern_operand(start)?;
                    let Some(op @ (Token::Eq | Token::Lt | Token::Gt | Token::LtEq | Token::GtEq)) =
                        self.tokens.next()
                    else {
                        return Err("unsupported pattern comparison".into());
                    };
                    tests.push(Test(left, op, self.pattern_operand(start)?));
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
            repeat_last,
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

impl Operand {
    fn bind(&self, input: &Input<'_>) -> Result<impl Fn(&Cursor<'_>) -> Option<i128> + '_> {
        let col = match self {
            Self::Column(n) | Self::Previous(n) | Self::Next(n) | Self::Start(n) => slot(input, n)?,
            _ => 0,
        };
        Ok(move |c: &Cursor| {
            let row = match self {
                Self::Previous(_) => c.pos.checked_sub(1)?,
                Self::Next(_) => c.pos + 1,
                Self::Start(_) => c.start,
                Self::Column(_) => c.pos,
                Self::Literal(v) => return Some((*v).into()),
                Self::Number => return Some(c.number.into()),
            };
            c.rows.get(row)?[col].integer()
        })
    }
}

impl Test {
    fn bind(&self, input: &Input<'_>) -> Result<impl Fn(&Cursor<'_>) -> bool + '_> {
        let left = self.0.bind(input)?;
        let right = self.2.bind(input)?;
        Ok(move |c: &Cursor| {
            let Some((a, b)) = left(c).zip(right(c)) else {
                return false;
            };
            match self.1 {
                Token::Eq => a == b,
                Token::Lt => a < b,
                Token::Gt => a > b,
                Token::LtEq => a <= b,
                Token::GtEq => a >= b,
                _ => unreachable!(),
            }
        })
    }
}

enum Field {
    Input(usize),
    First(usize),
    Last(usize),
    Tail(usize),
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
                .any(|t| !matches!(t, Type::Int | Type::BigInt))
        {
            return Err("pattern requires bounded INT/BIGINT input".into());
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
                Field::Input(i) | Field::First(i) | Field::Last(i) | Field::Tail(i) => {
                    input.columns[i]
                }
                Field::Count => Type::BigInt,
                Field::Number => Type::UBigInt,
                Field::Classifier => Type::Text,
            });
            data.names.push(output_name);
            fields.push(field);
        };
        if let Some(i) = part {
            add(&input.names[i].name, Field::Input(i));
        }
        if self.all && part != Some(key) {
            add(&input.names[key].name, Field::Input(key));
        }
        for (name, m) in &self.measures {
            add(
                name,
                match m {
                    Measure::Scoped(s, n) => {
                        let j = slot(&input, n)?;
                        if s.eq_ignore_ascii_case(&self.symbols[0]) {
                            if self.definitions.len() == 1 {
                                Field::Input(j)
                            } else {
                                Field::First(j)
                            }
                        } else if self
                            .symbols
                            .get(1)
                            .is_some_and(|v| v.eq_ignore_ascii_case(s))
                        {
                            Field::Tail(j)
                        } else {
                            return Err("unknown pattern variable".into());
                        }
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
                    add(&binding.name, Field::Input(i));
                }
            }
        }
        if input.rows.len() * fields.len() > MAX_CELLS {
            return Err("pattern cell limit".into());
        }
        let mut rows: Vec<_> = input.rows.iter().collect();
        let group = |r: &Row| part.and_then(|i| r[i].integer());
        rows.sort_by(|a, b| {
            group(a)
                .cmp(&group(b))
                .then_with(|| self.order.compare_as(&a[key], &b[key], input.columns[key]))
        });
        for partition in rows.chunk_by(|a, b| group(a) == group(b)) {
            let mut c = Cursor {
                rows: partition,
                start: 0,
                pos: 0,
                number: 1,
            };
            let accepts = |c: &Cursor| {
                let symbol = usize::from(c.pos != c.start && definitions.len() == 2);
                c.pos < partition.len() && definitions[symbol].iter().all(|test| test(c))
            };
            // Only the last symbol may repeat; no choices or backtracking.
            while c.start < partition.len() {
                c.pos = c.start;
                while c.pos - c.start < self.symbols.len() && accepts(&c) {
                    c.pos += 1;
                }
                if c.pos - c.start < self.symbols.len() {
                    c.start += 1;
                    continue;
                }
                if self.repeat_last {
                    while accepts(&c) {
                        c.pos += 1;
                    }
                }
                let first = if self.all { c.start } else { c.pos - 1 };
                for i in first..c.pos {
                    let symbol = usize::from(i > c.start && self.symbols.len() == 2);
                    data.rows.push(
                        fields
                            .iter()
                            .map(|f| match *f {
                                Field::Input(j) => partition[i][j].clone(),
                                Field::Tail(_) if i == c.start => Value::Null,
                                Field::Tail(j) => partition[i][j].clone(),
                                Field::First(j) => partition[c.start][j].clone(),
                                Field::Last(j) => partition[c.pos - 1][j].clone(),
                                Field::Count => Value::BigInt((i - c.start + 1) as i64),
                                Field::Number => Value::UBigInt(c.number),
                                Field::Classifier => Value::Text(self.symbols[symbol].clone()),
                            })
                            .collect(),
                    );
                }
                c.start = c.pos;
                c.number += 1;
            }
        }
        Ok(Table { types, data })
    }
}
