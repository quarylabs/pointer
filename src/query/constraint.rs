use super::{Expr, GroupKey, Parser, Result, Token, Value};
use crate::{Conflict, Error, KeyKind, Row, Violation};
use std::collections::HashMap;

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Primary,
    Unique,
    NotNull,
}

#[derive(Clone)]
pub(crate) struct Constraint<C = usize> {
    kind: Kind,
    columns: Vec<C>,
}

pub(crate) type Definition = Constraint<String>;

impl<C> Constraint<C> {
    pub(super) fn primary(&self) -> bool {
        self.kind == Kind::Primary
    }
}

impl Parser {
    fn key_kind(&mut self) -> Result<Option<Kind>> {
        if self.keyword("primary") {
            self.require("key")?;
            Ok(Some(Kind::Primary))
        } else if self.keyword("unique") {
            Ok(Some(Kind::Unique))
        } else {
            Ok(None)
        }
    }

    fn constraint_name(&mut self) -> Result<bool> {
        let named = self.keyword("constraint");
        if named {
            self.ident()?;
        }
        Ok(named)
    }

    pub(super) fn table_key(&mut self) -> Result<Option<Definition>> {
        let named = self.constraint_name()?;
        let Some(kind) = self.key_kind()? else {
            if named {
                return Err("expected table constraint".into());
            }
            return Ok(None);
        };
        self.expect(Token::LParen)?;
        let mut columns = vec![self.ident()?];
        while self.eat(Token::Comma) {
            columns.push(self.ident()?);
        }
        self.expect(Token::RParen)?;
        Ok(Some(Definition { kind, columns }))
    }

    pub(super) fn column_constraints(
        &mut self,
        name: &str,
        defs: &mut Vec<Definition>,
    ) -> Result<Option<Expr>> {
        let mut default = None;
        loop {
            let named = self.constraint_name()?;
            let kind = if let Some(kind) = self.key_kind()? {
                kind
            } else if self.keyword("not") {
                self.require("null")?;
                Kind::NotNull
            } else if named {
                return Err("expected column constraint".into());
            } else if let Some(expr) = self.column_default()? {
                if default.replace(expr).is_some() {
                    return Err("multiple defaults".into());
                }
                continue;
            } else {
                return Ok(default);
            };
            defs.push(Definition {
                kind,
                columns: vec![name.to_owned()],
            });
        }
    }
}

impl Definition {
    pub(super) fn bind(self, names: &[String]) -> Result<Constraint> {
        let mut columns = vec![];
        for name in self.columns {
            let slot = names
                .iter()
                .position(|n| n == &name)
                .ok_or_else(|| format!("unknown column {name}"))?;
            if columns.contains(&slot) {
                return Err(format!("duplicate key column {name}").into());
            }
            columns.push(slot);
        }
        Ok(Constraint {
            kind: self.kind,
            columns,
        })
    }
}

// Each chunk probes committed indexes, checks NULLs, then appends to
// local indexes. Preserve this order while scanning one constraint at a time.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Phase {
    Committed,
    NotNull,
    Local,
}

#[derive(Default)]
pub(super) struct InsertFailure(Option<(usize, Phase, Error)>);

impl InsertFailure {
    fn record(&mut self, ends: &[usize], row: usize, phase: Phase, error: impl FnOnce() -> Error) {
        let chunk = ends.partition_point(|&end| end <= row);
        if self
            .0
            .as_ref()
            .is_none_or(|(first, step, _)| (chunk, &phase) < (*first, step))
        {
            self.0 = Some((chunk, phase, error()));
        }
    }

    pub(super) fn finish(self) -> Result<()> {
        self.0.map_or(Ok(()), |(_, _, error)| Err(error))
    }
}

pub(super) enum Check<'a> {
    Insert {
        start: usize,
        ends: &'a [usize],
        is_local: &'a dyn Fn(usize) -> bool,
        failure: &'a mut InsertFailure,
    },
    Update(&'a [usize]),
    Build,
    Commit,
}

impl Constraint {
    pub(super) fn includes(&self, slot: usize) -> bool {
        self.columns.contains(&slot)
    }

    pub(super) fn requires_value(&self, slot: usize) -> bool {
        self.kind != Kind::Unique && self.includes(slot)
    }

    pub(super) fn indexes(&self, slot: usize) -> bool {
        self.kind != Kind::NotNull && self.includes(slot)
    }

    pub(super) fn drop_column(&mut self, slot: usize) -> bool {
        if self.includes(slot) {
            return false;
        }
        for column in &mut self.columns {
            if *column > slot {
                *column -= 1;
            }
        }
        true
    }

    pub(super) fn check<'a>(
        &self,
        table: &str,
        names: &[String],
        rows: impl Iterator<Item = &'a Row> + Clone,
        mut check: Check<'_>,
    ) -> Result<()> {
        // Strict order across the entire write proves uniqueness without a key map.
        // On disorder or NULL, keep the original iterator for conflict diagnostics.
        if self.primary()
            && let &[slot] = self.columns.as_slice()
        {
            let mut previous = None;
            if rows.clone().all(|row| match row[slot] {
                Value::Int(n) => previous.replace(n).is_none_or(|last| last < n),
                _ => false,
            }) {
                return Ok(());
            }
        }
        // Every primary key needs an entry; avoid rehashing large appends.
        let mut seen = HashMap::with_capacity(if self.primary() {
            rows.size_hint().0
        } else {
            0
        });
        let mut batch_duplicate = None;
        for (index, row) in rows.enumerate() {
            if let Some(&slot) = self
                .columns
                .iter()
                .find(|&&i| matches!(row[i], Value::Null))
            {
                if self.kind == Kind::Unique {
                    continue;
                }
                let error = || {
                    Error::Constraint(Violation::NotNull {
                        table: table.to_owned(),
                        column: names[slot].clone(),
                    })
                };
                if let Check::Insert {
                    start,
                    ends,
                    failure,
                    ..
                } = &mut check
                {
                    failure.record(ends, index - *start, Phase::NotNull, error);
                    continue;
                }
                return Err(error());
            }
            if self.kind == Kind::NotNull {
                continue;
            }
            let key: Vec<_> = self
                .columns
                .iter()
                .map(|&i| GroupKey::new(&row[i]))
                .collect();
            if let Some(previous) = seen.insert(key, index) {
                // Duplicates within a single write fail while building the new keys,
                // unlike a lookup that collides with an existing row.
                let conflict = match &mut check {
                    Check::Insert {
                        start,
                        ends,
                        is_local,
                        failure,
                    } => {
                        let (phase, conflict) = if is_local(previous) {
                            (Phase::Local, Conflict::Batch)
                        } else {
                            (Phase::Committed, Conflict::Existing)
                        };
                        failure.record(ends, index - *start, phase, || {
                            self.duplicate(names, row, conflict)
                        });
                        if conflict == Conflict::Existing {
                            break;
                        }
                        continue;
                    }
                    Check::Update(indices)
                        if indices.binary_search(&previous).is_ok()
                            && indices.binary_search(&index).is_ok() =>
                    {
                        Conflict::Batch
                    }
                    Check::Update(_) => Conflict::Existing,
                    Check::Commit => Conflict::Commit,
                    Check::Build => Conflict::Build,
                };
                // Stored keys are verified before the incoming keys are appended.
                if conflict == Conflict::Batch {
                    batch_duplicate.get_or_insert(row);
                    continue;
                }
                return Err(self.duplicate(names, row, conflict));
            }
        }
        if let Some(row) = batch_duplicate {
            return Err(self.duplicate(names, row, Conflict::Batch));
        }
        Ok(())
    }

    fn duplicate(&self, names: &[String], row: &Row, conflict: Conflict) -> Error {
        let key = self
            .columns
            .iter()
            .map(|&i| (names[i].clone(), row[i].to_string()))
            .collect();
        Error::Constraint(Violation::Duplicate {
            kind: if self.primary() {
                KeyKind::Primary
            } else {
                KeyKind::Unique
            },
            key,
            conflict,
        })
    }
}
