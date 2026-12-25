use super::{Catalog, Expr, GroupKey, HashSet, Parser, Query, Result, Token, Type, Value};
use std::sync::{Arc, OnceLock};

type Column = Arc<OnceLock<(Type, Vec<Value>)>>;

pub(crate) type Scalar = Arc<OnceLock<(Type, Value)>>;

#[derive(Clone)]
enum Target {
    Membership(Column),
    Scalar(Scalar),
    Exists(Scalar),
}

// Each enclosing query runs its uncorrelated inputs once, against its own snapshot.
#[derive(Clone)]
pub(crate) struct Input {
    pub(super) query: Query,
    target: Target,
}

impl Input {
    pub(crate) fn materialize(self, catalog: &Catalog) -> Result<()> {
        let membership = matches!(self.target, Target::Membership(_));
        let table = catalog.query_with_aliases(self.query, false, &mut vec![], membership)?;
        let column = match self.target {
            Target::Exists(cell) => {
                return cell
                    .set((Type::Bool, Value::Bool(!table.data.rows.is_empty())))
                    .map_err(|_| "repeated EXISTS input".into());
            }
            Target::Scalar(cell) => {
                let [ty] = table.types.as_slice() else {
                    return Err("scalar subquery must return one column".into());
                };
                if table.data.rows.len() > 1 {
                    return Err(
                        "More than one row returned by a subquery used as an expression".into(),
                    );
                }
                if *ty == Type::Mixed {
                    return Err("scalar subquery requires a common type".into());
                }
                let value = table
                    .data
                    .rows
                    .into_iter()
                    .flatten()
                    .next()
                    .unwrap_or(Value::Null);
                let ty = ty.clone();
                return cell
                    .set((ty.clone(), value.cast(ty)?))
                    .map_err(|_| "repeated scalar input".into());
            }
            Target::Membership(column) => column,
        };
        let [ty] = table.types.as_slice() else {
            return Err("IN query must return one column".into());
        };
        let data = table.data.rows.into_iter().flatten().collect();
        column
            .set((ty.clone(), data))
            .map_err(|_| "repeated IN input".into())
    }
}

#[derive(Clone)]
enum Candidates {
    Expressions(Vec<Expr>),
    List(Vec<Expr>, Type),
    Query(Column),
    Bound(HashSet<GroupKey>),
}

#[derive(Clone)]
pub(crate) struct Predicate {
    probe: Expr,
    candidates: Candidates,
    negated: bool,
    ty: Type,
}

impl Parser {
    pub(crate) fn starts_query(&self, offset: usize) -> bool {
        self.at_keyword(offset, "select")
            || self.at_keyword(offset, "values")
            || self.at_keyword(offset, "with")
    }

    fn nested_input(&mut self, depth: u8) -> Result<Query> {
        self.outer_depth += depth + 1;
        let query = self.query(self.query_depth + 1)?;
        self.outer_depth -= depth + 1;
        self.expect(Token::RParen)?;
        Ok(query)
    }

    pub(crate) fn scalar_input(&mut self, depth: u8, exists: bool) -> Result<Expr> {
        let query = self.nested_input(depth)?;
        let cell = Scalar::default();
        let target = if exists {
            Target::Exists(cell.clone())
        } else {
            Target::Scalar(cell.clone())
        };
        self.inputs.push(Input { query, target });
        Ok(Expr::Scalar(cell))
    }

    pub(crate) fn membership(&mut self, probe: Expr, depth: u8) -> Result<Expr> {
        let negated = self.keyword("not");
        self.require("in")?;
        let list = self.eat(Token::LBracket);
        if !list {
            self.expect(Token::LParen)?;
        }
        let candidates = if !list && self.starts_query(0) {
            let query = self.nested_input(depth)?;
            let column = Column::default();
            self.inputs.push(Input {
                query,
                target: Target::Membership(column.clone()),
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
                Candidates::List(items, Type::Null)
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

pub(super) fn coerce(value: Value, ty: Type) -> Result<Value> {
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
                Candidates::Expressions(xs) | Candidates::List(xs, _) => {
                    xs.iter().all(|x| x.depends_only_on(slot))
                }
            }
    }

    pub(crate) fn bind(&mut self, names: &[crate::Binding], columns: &[Type]) -> Result<()> {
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
                ty = comparison_type(ty, other.clone())?;
                let mut keys = HashSet::new();
                for value in values {
                    keys.insert(GroupKey::new(
                        &coerce(value.clone(), ty.clone())?,
                        ty.clone(),
                    ));
                }
                self.candidates = Candidates::Bound(keys);
            }
            Candidates::Bound(_) => {
                return Ok(());
            }
            Candidates::List(xs, element) => {
                // List construction coerces literals before list_contains sees the probe.
                let mut has_strings = false;
                for x in xs {
                    x.bind(names, columns)?;
                    if matches!(x, Expr::Literal(Value::Text(_))) {
                        has_strings = true;
                        continue;
                    }
                    let next = x.ty(columns);
                    if *element != Type::Null
                        && next != Type::Null
                        && (*element == Type::Text) != (next == Type::Text)
                    {
                        return Err("incompatible list elements".into());
                    }
                    *element = comparison_type(element.clone(), next)?;
                }
                if *element == Type::Null && has_strings {
                    *element = Type::Text;
                }
                ty = comparison_type(ty, element.clone())?;
            }
            Candidates::Expressions(xs) => {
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
        let probe = coerce(self.probe.eval(row)?, self.ty.clone())?;
        let (matched, unknown) = match &self.candidates {
            Candidates::Query(_) => return Err("unbound IN query".into()),
            Candidates::Bound(keys) => (
                probe != Value::Null && keys.contains(&GroupKey::new(&probe, self.ty.clone())),
                !keys.is_empty() && (probe == Value::Null || keys.contains(&GroupKey::Null)),
            ),
            Candidates::Expressions(xs) | Candidates::List(xs, _) => {
                let mut matched = false;
                let mut unknown = !xs.is_empty() && probe == Value::Null;
                for x in xs {
                    let mut value = x.eval(row)?;
                    if let Candidates::List(_, element) = &self.candidates {
                        value = coerce(value, element.clone())?;
                    }
                    let value = coerce(value, self.ty.clone())?;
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
