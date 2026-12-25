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

pub(super) enum Check<'a> {
    Insert(usize),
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
        rows: impl Iterator<Item = &'a Row>,
        check: Check<'_>,
    ) -> Result<()> {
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
                return Err(Error::Constraint(Violation::NotNull {
                    table: table.to_owned(),
                    column: names[slot].clone(),
                }));
            }
            if self.kind == Kind::NotNull {
                continue;
            }
            let key: Vec<_> = self
                .columns
                .iter()
                .map(|&i| GroupKey::new(&row[i], row[i].ty()))
                .collect();
            if let Some(previous) = seen.insert(key, index) {
                // Duplicates within a single write fail while building the new keys,
                // unlike a lookup that collides with an existing row.
                let conflict = match check {
                    Check::Insert(existing) if previous >= existing => Conflict::Batch,
                    Check::Update(indices)
                        if indices.binary_search(&previous).is_ok()
                            && indices.binary_search(&index).is_ok() =>
                    {
                        Conflict::Batch
                    }
                    Check::Insert(_) | Check::Update(_) => Conflict::Existing,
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
