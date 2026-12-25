use super::{Catalog, Expr, GroupKey, HashSet, Parser, Query, Result, Token, Type, Value};
use std::sync::{Arc, OnceLock};

type Column = Arc<OnceLock<(Type, Vec<Value>)>>;

// Each enclosing query runs its uncorrelated inputs once, against its own snapshot.
pub(crate) struct Input {
    query: Query,
    column: Column,
}

impl Input {
    pub(crate) fn materialize(self, catalog: &Catalog) -> Result<()> {
        let table = catalog.query(self.query)?;
        let [ty] = table.types.as_slice() else {
            return Err("IN query must return one column".into());
        };
        let data = table.data.rows.into_iter().flatten().collect();
        self.column
            .set((*ty, data))
            .map_err(|_| "repeated IN input".into())
    }
}

enum Candidates {
    Expressions(Vec<Expr>),
    List(Vec<Expr>),
    Query(Column),
    Bound(HashSet<GroupKey>),
}

pub(crate) struct Predicate {
    probe: Expr,
    candidates: Candidates,
    negated: bool,
    ty: Type,
}

impl Parser {
    pub(crate) fn membership(&mut self, probe: Expr, depth: u8) -> Result<Expr> {
        let negated = self.keyword("not");
        self.require("in")?;
        let list = self.eat(Token::LBracket);
        if !list {
            self.expect(Token::LParen)?;
        }
        let candidates = if !list && (self.at_keyword(0, "select") || self.at_keyword(0, "values"))
        {
            self.outer_depth += depth + 1;
            let query = self.query(self.query_depth + 1)?;
            self.outer_depth -= depth + 1;
            self.expect(Token::RParen)?;
            let column = Column::default();
            self.inputs.push(Input {
                query,
                column: column.clone(),
            });
            Candidates::Query(column)
        } else {
            let end = if list { Token::RBracket } else { Token::RParen };
            let mut items = vec![];
            if !list || self.peek() != &end {
                loop {
                    items.push(self.expr(0, depth + 1)?);
                    if !self.eat(Token::Comma) || self.peek() == &end {
                        break;
                    }
                }
            }
            self.expect(end)?;
            if list {
                Candidates::List(items)
            } else {
                Candidates::Expressions(items)
            }
        };
        Ok(Expr::In(Box::new(Predicate {
            probe,
            candidates,
            negated,
            ty: Type::Null,
        })))
    }
}

fn comparison_type(left: Type, right: Type) -> Result<Type> {
    use Type::*;
    let ty = match (left, right) {
        (Null, t) | (t, Null) => t,
        (Text, t) | (t, Text) => t,
        (Bool, t) | (t, Bool) => t,
        (Float, Int) | (Int, Float) => Float,
        (a, b) => a.common(b),
    };
    if ty == Mixed {
        return Err("incompatible IN types".into());
    }
    Ok(ty)
}

fn coerce(value: Value, ty: Type) -> Result<Value> {
    match value {
        Value::Bool(b) if ty != Type::Bool => Value::Int(i32::from(b)).cast(ty),
        Value::Text(s) if ty == Type::Bool => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "t" | "yes" | "y" | "1" => Ok(Value::Bool(true)),
            "false" | "f" | "no" | "n" | "0" => Ok(Value::Bool(false)),
            _ => Err("invalid boolean cast".into()),
        },
        v => v.cast(ty),
    }
}

impl Predicate {
    pub(crate) fn depends_only_on(&self, slot: usize) -> bool {
        self.probe.depends_only_on(slot)
            && match &self.candidates {
                Candidates::Query(_) | Candidates::Bound(_) => true,
                Candidates::Expressions(xs) | Candidates::List(xs) => {
                    xs.iter().all(|x| x.depends_only_on(slot))
                }
            }
    }

    pub(crate) fn bind(
        &mut self,
        names: &[(Option<String>, String)],
        columns: &[Type],
    ) -> Result<()> {
        self.probe.bind(names, columns)?;
        let mut ty = self.probe.ty(columns);
        match &mut self.candidates {
            Candidates::Query(column) => {
                let (other, values) = column.get().ok_or("unresolved IN query")?;
                if ty != Type::Null
                    && *other != Type::Null
                    && (ty == Type::Text) != (*other == Type::Text)
                    && !matches!(self.probe, Expr::Literal(Value::Text(_)))
                {
                    return Err("IN subquery requires an explicit cast".into());
                }
                ty = comparison_type(ty, *other)?;
                let mut keys = HashSet::new();
                for value in values {
                    keys.insert(GroupKey::new(&coerce(value.clone(), ty)?));
                }
                self.candidates = Candidates::Bound(keys);
            }
            Candidates::Bound(_) => {
                return Ok(());
            }
            Candidates::Expressions(xs) | Candidates::List(xs) => {
                for x in xs {
                    x.bind(names, columns)?;
                    ty = comparison_type(ty, x.ty(columns))?;
                }
            }
        }
        self.ty = ty;
        Ok(())
    }

    pub(crate) fn eval(&self, row: &[Value], filter: bool) -> Result<Value> {
        let probe = coerce(self.probe.eval(row)?, self.ty)?;
        let (matched, unknown) = match &self.candidates {
            Candidates::Query(_) => return Err("unbound IN query".into()),
            Candidates::Bound(keys) => (
                probe != Value::Null && keys.contains(&GroupKey::new(&probe)),
                !keys.is_empty() && (probe == Value::Null || keys.contains(&GroupKey::Null)),
            ),
            Candidates::Expressions(xs) | Candidates::List(xs) => {
                let mut matched = false;
                let mut unknown = probe == Value::Null;
                for x in xs {
                    let value = coerce(x.eval(row)?, self.ty)?;
                    if value == Value::Null {
                        // list_contains ignores NULL elements, unlike SQL IN (...).
                        unknown |= matches!(self.candidates, Candidates::Expressions(_));
                    } else if probe != Value::Null {
                        matched |= probe.compare(&value)?.is_eq();
                        // In a filter, a matching disjunct settles the row.
                        if filter
                            && matched
                            && matches!(self.candidates, Candidates::Expressions(_))
                        {
                            break;
                        }
                    }
                }
                (matched, unknown)
            }
        };
        if !matched && unknown {
            Ok(Value::Null)
        } else {
            Ok(Value::Bool(matched != self.negated))
        }
    }
}
