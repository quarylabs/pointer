use super::{Expr, GroupKey, HashSet, Parser, Result, Token, Value};
use crate::Row;

const DUPLICATE_PRIMARY: &str = "Constraint Error: Duplicate key violates primary key constraint";

#[derive(Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
enum Kind {
    Primary,
    Unique,
    NotNull,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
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
        let columns = self.key_columns()?;
        Ok(Some(Definition { kind, columns }))
    }

    pub(super) fn key_columns(&mut self) -> Result<Vec<String>> {
        self.expect(Token::LParen)?;
        let mut columns = vec![self.ident()?];
        while self.eat(Token::Comma) {
            columns.push(self.ident()?);
        }
        self.expect(Token::RParen)?;
        Ok(columns)
    }

    pub(super) fn column_constraints(
        &mut self,
        name: &str,
        defs: &mut Vec<Definition>,
        references: &mut Vec<super::foreign::Reference>,
    ) -> Result<Option<Expr>> {
        let mut default = None;
        loop {
            let named = self.constraint_name()?;
            if self.at_keyword(0, "references") {
                references.push(self.reference(vec![name.to_owned()])?);
                continue;
            }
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
                return Err(format!("duplicate key column {name}"));
            }
            columns.push(slot);
        }
        Ok(Constraint {
            kind: self.kind,
            columns,
        })
    }
}

impl Constraint {
    pub(super) fn definition(&self, names: &[String]) -> Definition {
        Definition {
            kind: self.kind,
            columns: self.columns.iter().map(|&i| names[i].clone()).collect(),
        }
    }

    pub(super) fn matches_reference(&self, columns: Option<&[usize]>) -> bool {
        match columns {
            None => self.primary(),
            Some(slots) => self.kind != Kind::NotNull && self.columns == slots,
        }
    }

    pub(super) fn columns(&self) -> &[usize] {
        &self.columns
    }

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

    pub(super) fn has_null(&self, row: &Row) -> bool {
        self.columns.iter().any(|&i| matches!(row[i], Value::Null))
    }

    pub(super) fn key(&self, row: &Row) -> Vec<GroupKey> {
        self.columns
            .iter()
            .map(|&i| GroupKey::new(&row[i]))
            .collect()
    }

    pub(super) fn check_insert(&self, stored: &[Row], incoming: &[Row]) -> Result<()> {
        // A dense integer batch is already unique. Check its interval against
        // the validated table without rebuilding a key set for either side.
        if self.primary()
            && let &[slot] = self.columns.as_slice()
            && let Some((first, rest)) = incoming.split_first()
            && let Value::Int(start) = first[slot]
            && let Some(end) = rest.iter().try_fold(start, |prev, row| match row[slot] {
                Value::Int(n) if prev.checked_add(1) == Some(n) => Some(n),
                _ => None,
            })
        {
            if stored
                .iter()
                .any(|row| matches!(row[slot], Value::Int(n) if (start..=end).contains(&n)))
            {
                return Err(DUPLICATE_PRIMARY.into());
            }
            return Ok(());
        }
        self.check(stored.iter().chain(incoming))
    }

    pub(super) fn check<'a>(&self, rows: impl Iterator<Item = &'a Row>) -> Result<()> {
        let mut seen = HashSet::new();
        for row in rows {
            if self.has_null(row) {
                if self.kind == Kind::Unique {
                    continue;
                }
                return Err("Constraint Error: NOT NULL constraint failed".into());
            }
            if self.kind == Kind::NotNull {
                continue;
            }
            if !seen.insert(self.key(row)) {
                return Err(if self.primary() {
                    DUPLICATE_PRIMARY
                } else {
                    "Constraint Error: Duplicate key violates unique constraint"
                }
                .into());
            }
        }
        Ok(())
    }
}

pub(super) fn conflict_target<'a>(
    constraints: &'a [Constraint],
    slots: &[usize],
) -> Result<&'a Constraint> {
    let mut keys = constraints.iter().filter(|key| key.kind != Kind::NotNull);
    if slots.is_empty() {
        let key = keys
            .next()
            .ok_or("ON CONFLICT requires a PRIMARY KEY or UNIQUE constraint")?;
        if keys.next().is_some() {
            return Err("Binder Error: Conflict target has to be provided for a DO UPDATE operation when the table has multiple UNIQUE/PRIMARY KEY constraints".into());
        }
        return Ok(key);
    }
    keys.find(|key| key.columns.len() == slots.len() && slots.iter().all(|&i| key.includes(i)))
        .ok_or_else(|| "Binder Error: The specified columns as conflict target are not referenced by a UNIQUE/PRIMARY KEY CONSTRAINT".into())
}

pub(super) fn check_required(constraints: &[Constraint], rows: &[Row]) -> Result<()> {
    for constraint in constraints {
        if constraint.kind != Kind::Unique && rows.iter().any(|row| constraint.has_null(row)) {
            return Err("Constraint Error: NOT NULL constraint failed".into());
        }
    }
    Ok(())
}

pub(super) fn skip_conflicts(
    constraints: &[Constraint],
    stored: &[Row],
    rows: &mut Vec<Row>,
) -> Result<()> {
    check_required(constraints, rows)?;
    let mut indexes = vec![];
    for constraint in constraints {
        if constraint.kind != Kind::NotNull {
            let seen: HashSet<_> = stored
                .iter()
                .filter(|row| !constraint.has_null(row))
                .map(|row| constraint.key(row))
                .collect();
            indexes.push((constraint, seen));
        }
    }
    if indexes.is_empty() {
        return Err("ON CONFLICT requires a PRIMARY KEY or UNIQUE constraint".into());
    }

    // A rejected row must not reserve any of its other keys.
    let mut pending = Vec::with_capacity(indexes.len());
    rows.retain(|row| {
        pending.clear();
        for (i, (constraint, seen)) in indexes.iter().enumerate() {
            if !constraint.has_null(row) {
                let key = constraint.key(row);
                if seen.contains(&key) {
                    return false;
                }
                pending.push((i, key));
            }
        }
        for (i, key) in pending.drain(..) {
            indexes[i].1.insert(key);
        }
        true
    });
    Ok(())
}
