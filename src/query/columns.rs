use super::{AggregateKind, Expr, HashMap, HashSet, Item, Parser, Reduction, Result, Token, Value};
use crate::Binding;
use regex::Regex;

#[derive(Clone, Default)]
pub(crate) struct Renames {
    labels: HashMap<Option<String>, String>,
    last_table: Option<String>,
}

impl PartialEq for Renames {
    fn eq(&self, other: &Self) -> bool {
        self.labels.len() == other.labels.len()
            && self.labels.iter().all(|(table, label)| {
                other
                    .labels
                    .get(table)
                    .is_some_and(|s| s.eq_ignore_ascii_case(label))
            })
    }
}

impl Renames {
    fn insert(&mut self, table: Option<String>, label: String) {
        // Unqualified sources overlap any table. Updating an existing
        // source changes its label, not which inputs it matches.
        let key = if table.is_none() || self.labels.contains_key(&None) {
            self.last_table.clone()
        } else {
            table
        };
        if self.labels.insert(key.clone(), label).is_none() {
            self.last_table = key;
        }
    }

    fn get(&self, table: &Option<String>) -> Option<&String> {
        self.labels.get(table).or_else(|| self.labels.get(&None))
    }
}

#[derive(Clone, PartialEq)]
pub(crate) enum Selector {
    Star {
        rename: HashMap<String, Renames>,
        qualifier: Option<String>,
        exclude: HashSet<String>,
    },
    Regex(String),
    Names(HashSet<String>),
}

impl Parser {
    pub(crate) fn columns_selector(&mut self) -> Result<Selector> {
        let selector = if let Token::SingleQuotedString(pattern) = self.peek() {
            let pattern = pattern.clone();
            self.tokens.next();
            Selector::Regex(pattern)
        } else if self.eat(Token::LBracket) {
            let mut names = HashSet::new();
            loop {
                let Some(Token::SingleQuotedString(name)) = self.tokens.next() else {
                    return Err("expected column name string".into());
                };
                names.insert(name.to_ascii_lowercase());
                if !self.eat(Token::Comma) {
                    break;
                }
            }
            self.expect(Token::RBracket)?;
            Selector::Names(names)
        } else {
            let qualifier = if self.peek() == &Token::Mul {
                None
            } else {
                let table = self.ident()?;
                self.expect(Token::Period)?;
                Some(table)
            };
            self.expect(Token::Mul)?;
            let mut exclude = HashSet::new();
            if self.keyword("exclude") {
                let list = self.eat(Token::LParen);
                loop {
                    if !exclude.insert(self.ident()?) {
                        return Err("duplicate EXCLUDE column".into());
                    }
                    if !list || !self.eat(Token::Comma) {
                        break;
                    }
                }
                if list {
                    self.expect(Token::RParen)?;
                }
            }
            let mut rename = HashMap::<String, Renames>::new();
            if self.keyword("rename") {
                let list = self.eat(Token::LParen);
                loop {
                    let (table, column) = if let Token::SingleQuotedString(name) = self.peek() {
                        let column = name.to_ascii_lowercase();
                        self.tokens.next();
                        (None, column)
                    } else {
                        let first = self.ident()?;
                        if self.eat(Token::Period) {
                            (Some(first), self.ident()?)
                        } else {
                            (None, first)
                        }
                    };
                    self.require("as")?;
                    let label = self.declared_name()?;
                    if exclude.contains(&column) {
                        return Err(format!("column {column} in both EXCLUDE and RENAME"));
                    }
                    rename.entry(column).or_default().insert(table, label);
                    if !list || !self.eat(Token::Comma) || self.peek() == &Token::RParen {
                        break;
                    }
                }
                if list {
                    self.expect(Token::RParen)?;
                }
            }
            Selector::Star {
                qualifier,
                exclude,
                rename,
            }
        };
        self.expect(Token::RParen)?;
        Ok(selector)
    }
}

// An expression with repeated identical selectors expands in lockstep, not as a product.
fn visit(expr: &mut Expr, f: &mut impl FnMut(&mut Expr) -> Result<()>) -> Result<()> {
    use Expr::*;
    f(expr)?;
    match expr {
        Case(case) => case.visit(|x| visit(x, f))?,
        In(predicate) => predicate.visit(|x| visit(x, f))?,
        SetSeed(_, x) | Not(x) | IsNull(x, _) | Neg(x) | Abs(x) | Cast(x, _) => visit(x, f)?,
        Binary(l, _, r) | And(l, r) | Or(l, r) | NullIf(l, r) => {
            visit(l, f)?;
            visit(r, f)?;
        }
        Between(args) => {
            for arg in args.iter_mut() {
                visit(arg, f)?;
            }
        }
        Concat(args) | Like(_, args) | Coalesce(args, _) => {
            for arg in args {
                visit(arg, f)?;
            }
        }
        Regex(call) => {
            for arg in &mut call.args {
                visit(arg, f)?;
            }
        }
        _ => {}
    }
    Ok(())
}

pub(super) fn stored_names(mut aliases: Vec<String>, declared: &[String]) -> Vec<String> {
    let count = aliases.len();
    aliases.extend(declared.iter().skip(count).cloned());
    if count != 0 {
        unique_names(&mut aliases);
    }
    aliases
}

pub(super) fn may_be_suffixed(name: &str) -> bool {
    name.rsplit_once('_')
        .is_some_and(|(_, suffix)| suffix.parse::<usize>().is_ok())
}

pub(super) fn unique_names(names: &mut [String]) {
    let mut seen = HashMap::new();
    for name in names {
        let folded = name.to_ascii_lowercase();
        if seen.contains_key(&folded) {
            loop {
                let suffix = seen.get_mut(&folded).unwrap();
                *suffix += 1;
                let candidate = format!("{name}_{suffix}");
                if !seen.contains_key(&candidate.to_ascii_lowercase()) {
                    *name = candidate;
                    break;
                }
            }
        }
        seen.insert(name.to_ascii_lowercase(), 0usize);
    }
}

fn output_name(alias: Option<&str>, name: &str, regex: Option<&Regex>) -> Result<String> {
    let Some(alias) = alias else {
        return Ok(name.to_owned());
    };
    let mut chars = alias.chars();
    let mut result = String::new();
    let captures = regex.and_then(|re| re.captures(name));
    while let Some(c) = chars.next() {
        if result.len() > 1 << 20 {
            return Err("COLUMNS alias too long".into());
        }
        if c != '\\' {
            result.push(c);
            continue;
        }
        match chars.next() {
            Some('\\') => result.push('\\'),
            Some('0') => result.push_str(name),
            Some(d @ '1'..='9') => {
                if let Some(m) = captures
                    .as_ref()
                    .ok_or("no regex is supplied")?
                    .get(d as usize - '0' as usize)
                {
                    result.push_str(m.as_str());
                }
            }
            _ => return Err("Backslashes must either be escaped or followed by a number".into()),
        }
    }
    Ok(result)
}

impl Item {
    pub(super) fn visit_projection(
        &mut self,
        mut f: impl FnMut(&mut Expr) -> Result<()>,
    ) -> Result<()> {
        match self {
            Item::Expression(x, _) => visit(x, &mut f)?,
            Item::Aggregate(agg, _) => {
                visit(&mut agg.arg, &mut f)?;
                match &mut agg.kind {
                    AggregateKind::Reduce(Reduction::ArgExtreme { key, .. }) => visit(key, &mut f)?,
                    AggregateKind::Reduce(Reduction::Positional(position)) => {
                        if let Some(filter) = &mut position.filter {
                            visit(filter, &mut f)?;
                        }
                        for key in &mut position.keys {
                            visit(&mut key.column.0, &mut f)?;
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn at_slot(&self, slot: usize, name: String) -> Result<Self> {
        let mut item = match self {
            Item::Expression(x, _) => Item::Expression(x.clone(), Some(name)),
            Item::Aggregate(agg, _) => Item::Aggregate(agg.clone(), Some(name)),
            _ => unreachable!(),
        };
        item.visit_projection(|x| {
            if matches!(x, Expr::Columns(_)) {
                *x = Expr::Slot(slot);
            }
            Ok(())
        })?;
        Ok(item)
    }
}

pub(super) fn expand(items: Vec<Item>, names: &[Binding]) -> Result<Vec<Item>> {
    let mut expanded = Vec::with_capacity(items.len());
    // Bound both output width and copied expression trees, including literal payloads.
    let mut remaining = 16_384usize;
    let mut bytes = 16 * 1024 * 1024usize;
    for mut item in items {
        let mut selector = None;
        let mut cost = 0usize;
        item.visit_projection(|x| {
            cost += size_of::<Expr>();
            match x {
                Expr::Literal(Value::Text(s)) => cost += s.len(),
                Expr::Column(table, name) => {
                    cost += table.as_ref().map_or(0, String::len) + name.len()
                }
                _ => {}
            }
            let Expr::Columns(s) = x else {
                return Ok(());
            };
            if selector.as_ref().is_some_and(|other| other != s.as_ref()) {
                return Err("different COLUMNS selectors in one expression".into());
            }
            selector.get_or_insert_with(|| s.as_ref().clone());
            Ok(())
        })?;
        let Some(selector) = selector else {
            expanded.push(item);
            continue;
        };
        let alias = match &mut item {
            Item::Expression(_, alias) | Item::Aggregate(_, alias) => alias.take(),
            _ => unreachable!(),
        };
        let mut renames = HashMap::new();
        let (qualifier, mut required, include, regex) = match selector {
            Selector::Star {
                qualifier,
                exclude,
                rename,
            } => {
                if alias.is_none() && matches!(item, Item::Expression(Expr::Columns(_), _)) {
                    renames = rename;
                }
                (qualifier, exclude, false, None)
            }
            Selector::Names(set) => (None, set, true, None),
            Selector::Regex(pattern) => (
                None,
                HashSet::new(),
                false,
                Some(Regex::new(&pattern).map_err(|e| e.to_string())?),
            ),
        };
        let mut found = HashSet::new();
        let start = expanded.len();
        for binding in names {
            let Some(slot) = binding.resolve(&qualifier) else {
                continue;
            };
            let name = &binding.name;
            let folded = name.to_ascii_lowercase();
            let listed = required.get(&folded);
            if let Some(key) = listed {
                found.insert(key.clone());
            }
            if listed.is_some() != include || regex.as_ref().is_some_and(|r| !r.is_match(name)) {
                continue;
            }
            remaining = remaining.checked_sub(1).ok_or("COLUMNS expansion limit")?;
            let name = renames
                .get(&folded)
                .and_then(|entries| entries.get(&binding.table))
                .unwrap_or(name);
            let label = output_name(alias.as_deref(), name, regex.as_ref())?;
            bytes = bytes
                .checked_sub(cost + label.len())
                .ok_or("COLUMNS expansion limit")?;
            expanded.push(item.at_slot(slot, label)?);
        }
        required.retain(|n| !found.contains(n));
        if let Some(missing) = required.iter().next() {
            return Err(format!("unknown column {missing}"));
        }
        if start == expanded.len() {
            return Err("COLUMNS matched no columns".into());
        }
    }
    Ok(expanded)
}
