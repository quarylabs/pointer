use super::{Cursor, Parser, Result, Token};

const MAX_CODE: usize = 2048;
const MAX_CHOICES: usize = 262144;
pub(super) const MAX_STEPS: usize = 8_388_608;

enum Expr {
    Symbol(usize),
    Sequence(Vec<Expr>),
    Choice(Vec<Expr>),
    Repeat(Box<Expr>, usize, Option<usize>, bool),
}

impl Expr {
    fn nullable(&self) -> bool {
        match self {
            Self::Symbol(_) => false,
            Self::Sequence(terms) => terms.iter().all(Self::nullable),
            Self::Choice(branches) => branches.iter().any(Self::nullable),
            Self::Repeat(inner, min, ..) => *min == 0 || inner.nullable(),
        }
    }
}

impl Parser {
    fn optional_mark(&mut self) -> bool {
        self.eat(Token::Question) || self.eat(Token::Placeholder("?".into()))
    }

    fn quantified(&mut self, atom: Expr) -> Result<Expr> {
        let (min, max) = if self.eat(Token::Plus) {
            (1, None)
        } else if self.eat(Token::Mul) {
            (0, None)
        } else if self.optional_mark() {
            (0, Some(1))
        } else if self.eat(Token::LBrace) {
            let omitted = self.peek() == &Token::Comma;
            let min = if omitted {
                0
            } else {
                self.nonnegative_integer()?
            };
            let max = if !self.eat(Token::Comma) {
                Some(min)
            } else if !omitted && self.peek() == &Token::RBrace {
                None
            } else {
                Some(self.nonnegative_integer()?)
            };
            self.expect(Token::RBrace)?;
            if min > 64 || max.is_some_and(|n| n == 0 || n < min || n > 1024) {
                return Err("pattern repetition limit".into());
            }
            (min, max)
        } else {
            return Ok(atom);
        };
        Ok(Expr::Repeat(Box::new(atom), min, max, self.optional_mark()))
    }

    fn group_expr(
        &mut self,
        symbols: &mut Vec<String>,
        depth: usize,
        atoms: &mut usize,
    ) -> Result<Expr> {
        if depth > 16 {
            return Err("pattern nesting limit".into());
        }
        let mut branches = vec![];
        loop {
            let mut terms = vec![];
            while matches!(self.peek(), Token::Word(_) | Token::LParen) {
                *atoms += 1;
                if *atoms > 128 {
                    return Err("pattern length limit".into());
                }
                let atom = if self.eat(Token::LParen) {
                    let group = self.group_expr(symbols, depth + 1, atoms)?;
                    self.expect(Token::RParen)?;
                    group
                } else {
                    let name = self.declared_name()?;
                    if name.is_empty() || name.len() > 64 {
                        return Err("pattern symbol length".into());
                    }
                    let id = symbols
                        .iter()
                        .position(|s| s.eq_ignore_ascii_case(&name))
                        .unwrap_or_else(|| {
                            symbols.push(name);
                            symbols.len() - 1
                        });
                    Expr::Symbol(id)
                };
                terms.push(self.quantified(atom)?);
            }
            if terms.is_empty() && (!branches.is_empty() || self.peek() == &Token::Pipe) {
                return Err("expected pattern branch".into());
            }
            branches.push(Expr::Sequence(terms));
            if !self.eat(Token::Pipe) {
                break;
            }
        }
        Ok(if branches.len() == 1 {
            branches.pop().unwrap()
        } else {
            Expr::Choice(branches)
        })
    }
}

enum Op {
    Take(usize, usize),
    Split(usize, usize),
    Accept,
}

pub(super) struct Program {
    code: Vec<Op>,
    entry: usize,
    pub(super) unique_start: bool,
    pub(super) repeated_tail: bool,
}

impl Program {
    pub(super) fn parse(
        parser: &mut Parser,
        symbols: &mut Vec<String>,
        anchored_start: bool,
    ) -> Result<Self> {
        let expr = parser.group_expr(symbols, 0, &mut 0)?;
        let anchored_end = parser.peek() == &Token::Placeholder("$".into());
        if matches!(expr, Expr::Choice(_)) && (anchored_start || anchored_end) {
            return Err("group alternatives inside anchors".into());
        }
        if !anchored_start && !anchored_end && matches!(&expr, Expr::Sequence(v) if v.is_empty()) {
            return Err("expected pattern".into());
        }
        // Only the original A B and A B+ shapes can navigate to a fixed start.
        let tail = match &expr {
            Expr::Sequence(terms) => match terms.as_slice() {
                [Expr::Symbol(0), Expr::Symbol(1)] => Some(false),
                [Expr::Symbol(0), Expr::Repeat(inner, 1, None, false)]
                    if matches!(**inner, Expr::Symbol(1)) =>
                {
                    Some(true)
                }
                _ => None,
            },
            _ => None,
        };
        let mut program = Self {
            code: vec![Op::Accept],
            entry: 0,
            unique_start: tail.is_some(),
            repeated_tail: tail == Some(true),
        };
        program.entry = program.compile(&expr, 0, &mut 0)?;
        Ok(program)
    }

    fn emit(&mut self, op: Op) -> Result<usize> {
        if self.code.len() >= MAX_CODE {
            return Err("pattern program limit".into());
        }
        self.code.push(op);
        Ok(self.code.len() - 1)
    }

    // Build backwards so alternatives share their continuation.
    fn compile(&mut self, expr: &Expr, mut next: usize, visits: &mut usize) -> Result<usize> {
        *visits += 1;
        if *visits > MAX_CODE * 4 {
            return Err("pattern expansion limit".into());
        }
        match expr {
            Expr::Symbol(id) => return self.emit(Op::Take(*id, next)),
            Expr::Sequence(terms) => {
                for term in terms.iter().rev() {
                    next = self.compile(term, next, visits)?;
                }
            }
            Expr::Choice(branches) => {
                let mut iter = branches.iter().rev();
                let mut choice = self.compile(iter.next().unwrap(), next, visits)?;
                for branch in iter {
                    let first = self.compile(branch, next, visits)?;
                    choice = self.emit(Op::Split(first, choice))?;
                }
                next = choice;
            }
            Expr::Repeat(inner, min, max, lazy) => {
                let split = |body| {
                    if *lazy {
                        Op::Split(next, body)
                    } else {
                        Op::Split(body, next)
                    }
                };
                let mut required = *min;
                if let Some(max) = max {
                    let mut optional = next;
                    for _ in *min..*max {
                        let body = self.compile(inner, optional, visits)?;
                        optional = self.emit(split(body))?;
                    }
                    next = optional;
                } else {
                    let loop_pc = self.emit(Op::Accept)?;
                    let body = self.compile(inner, loop_pc, visits)?;
                    self.code[loop_pc] = split(body);
                    // A mandatory empty iteration must not mark the optional
                    // loop body as already visited at the same row.
                    next = if required == 0 || inner.nullable() {
                        loop_pc
                    } else {
                        required -= 1;
                        body
                    };
                }
                for _ in 0..required {
                    next = self.compile(inner, next, visits)?;
                }
            }
        }
        Ok(next)
    }

    pub(super) fn search(&self, rows: usize, reads_start: bool) -> Search<'_> {
        let stride = self.code.len().div_ceil(64);
        Search {
            program: self,
            reads_start,
            seen: vec![0; stride * (rows + 1)],
            stride,
            high: 0,
            choices: vec![],
            path: vec![],
        }
    }
}

pub(super) struct Search<'a> {
    program: &'a Program,
    reads_start: bool,
    seen: Vec<u64>,
    stride: usize,
    high: usize,
    choices: Vec<(usize, usize)>,
    path: Vec<usize>,
}

impl Search<'_> {
    pub(super) fn run(
        &mut self,
        c: &mut Cursor,
        end: bool,
        steps: &mut usize,
        accepts: impl Fn(usize, &Cursor) -> bool,
    ) -> Result<Option<&[usize]>> {
        self.path.clear();
        self.choices.clear();
        let mut pc = self.program.entry;
        c.pos = c.start;
        loop {
            *steps = steps.checked_sub(1).ok_or("pattern work limit")?;
            self.high = self.high.max(c.pos);
            let word = &mut self.seen[c.pos * self.stride + pc / 64];
            let mask = 1 << (pc % 64);
            if *word & mask == 0 {
                // The first visit has priority. This also cuts nullable cycles.
                *word |= mask;
                match self.program.code[pc] {
                    Op::Accept if !end || c.pos == c.rows.len() => {
                        // A new match number may change tests on lookahead rows.
                        self.seen[c.pos * self.stride..(self.high + 1) * self.stride].fill(0);
                        self.high = c.pos;
                        return Ok(Some(&self.path));
                    }
                    Op::Take(id, next) if c.pos < c.rows.len() && accepts(id, c) => {
                        self.path.push(id);
                        c.pos += 1;
                        pc = next;
                        continue;
                    }
                    Op::Split(first, second) => {
                        if self.choices.len() >= MAX_CHOICES {
                            return Err("pattern choice limit".into());
                        }
                        self.choices.push((second, c.pos));
                        pc = first;
                        continue;
                    }
                    _ => {}
                }
            }
            let Some((resume, pos)) = self.choices.pop() else {
                // Failed states remain dead across starts unless DEFINE reads the start.
                if self.reads_start {
                    self.seen[c.start * self.stride..(self.high + 1) * self.stride].fill(0);
                    self.high = c.start;
                }
                return Ok(None);
            };
            pc = resume;
            c.pos = pos;
            self.path.truncate(pos - c.start);
        }
    }
}
