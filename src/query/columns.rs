use super::{AggregateKind, Expr, HashMap, HashSet, Item, Parser, Reduction, Result, Token, Value};
use crate::Binding;
use regex::Regex;

#[derive(Clone, PartialEq)]
pub(crate) enum Selector {
    Star {
        qualifier: Option<String>,
        exclude: HashSet<String>,
        replace: HashMap<String, Replacement>,
    },
    Regex(String),
    Names(HashSet<String>),
}

#[derive(Clone)]
pub(crate) struct Replacement {
    target: String,
    expr: Expr,
    syntax: Vec<Token>,
}

// Compare source syntax, never evaluated values (including signed zero,
// parameters and materialized IN subqueries).
impl PartialEq for Replacement {
    fn eq(&self, other: &Self) -> bool {
        self.syntax == other.syntax
    }
}

fn closing_paren(tokens: &[Token]) -> Option<usize> {
    if tokens.first() != Some(&Token::LParen) {
        return None;
    }
    let mut depth = 0;
    for (i, token) in tokens.iter().enumerate() {
        match token {
            Token::LParen => depth += 1,
            Token::RParen => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

impl Parser {
    // Stop at the outer AS, not one inside a cast or subquery.
    fn replacement_syntax(&self) -> Result<Vec<Token>> {
        let tokens = self.tokens.as_slice();
        let mut depth = 0;
        for (i, token) in tokens.iter().enumerate() {
            match token {
                Token::LParen => depth += 1,
                Token::RParen if depth == 0 => break,
                Token::RParen => depth -= 1,
                _ if depth == 0 && self.at_keyword(i, "as") => {
                    let mut expr = &tokens[..i];
                    while closing_paren(expr) == Some(expr.len().saturating_sub(1)) {
                        expr = &expr[1..expr.len() - 1];
                    }
                    let mut syntax = expr.to_vec();
                    for token in &mut syntax {
                        if let Token::Word(w) = token
                            && w.quote_style.is_none()
                        {
                            w.value.make_ascii_lowercase();
                        }
                    }
                    return Ok(syntax);
                }
                _ => {}
            }
        }
        Err("expected AS in REPLACE".into())
    }

    pub(crate) fn columns_selector(&mut self, depth: u8) -> Result<Selector> {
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
            let mut replace = HashMap::new();
            if self.keyword("replace") {
                // REPLACE (a + b AS a) and REPLACE (a + b) AS a are both valid.
                let tokens = self.tokens.as_slice();
                let list = closing_paren(tokens)
                    .is_some_and(|i| tokens.get(i + 1) == Some(&Token::RParen));
                if list {
                    self.tokens.next();
                }
                // Replacements are ordinary expressions, not another expansion.
                let projection = self.projection_columns.take();
                let outer = self.replacement_depth.replace(self.query_depth);
                loop {
                    let syntax = self.replacement_syntax()?;
                    let expr = self.expr(0, depth)?;
                    self.require("as")?;
                    let target = self.declared_name()?;
                    let name = target.to_ascii_lowercase();
                    if exclude.contains(&name)
                        || replace
                            .insert(
                                name,
                                Replacement {
                                    target,
                                    expr,
                                    syntax,
                                },
                            )
                            .is_some()
                    {
                        return Err("duplicate or excluded REPLACE column".into());
                    }
                    if !list || !self.eat(Token::Comma) || self.peek() == &Token::RParen {
                        break;
                    }
                }
                self.replacement_depth = outer;
                self.projection_columns = projection;
                if list {
                    self.expect(Token::RParen)?;
                }
            }
            Selector::Star {
                qualifier,
                exclude,
                replace,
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
        SetSeed(_, x) | Not(x) | IsNull(x, _) | Neg(x) | Abs(x) | Floor(x) | Cast(x, _) => {
            visit(x, f)?
        }
        Slash(l, _, r) | Binary(l, _, r) | And(l, r) | Or(l, r) | NullIf(l, r) => {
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
        Columns(_) | Column(..) | Slot(_) | Literal(_) | Scalar(_) | Random(_) | Parameter(_)
        | Variable(_) | Threads(_) => {}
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

// Capture values are unknown until the source binds. Literal parts of
// the alias can still rule out unrelated ORDER BY keys before execution.
pub(super) fn alias_may_match(alias: &str, name: &str) -> bool {
    let Some((prefix, rest)) = alias.split_once('\\') else {
        return alias.eq_ignore_ascii_case(name);
    };
    let Some((start, tail)) = name.as_bytes().split_at_checked(prefix.len()) else {
        return false;
    };
    if !start.eq_ignore_ascii_case(prefix.as_bytes()) {
        return false;
    }
    if alias.contains("\\\\") {
        return true;
    }
    let last = rest.rsplit('\\').next().unwrap_or_default();
    let suffix = last.as_bytes().get(1..).unwrap_or_default();
    tail.len() >= suffix.len() && tail[tail.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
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

fn node_cost(x: &Expr) -> usize {
    size_of::<Expr>()
        + match x {
            Expr::Literal(Value::Text(s)) => s.len(),
            Expr::Column(table, name) => table.as_ref().map_or(0, String::len) + name.len(),
            _ => 0,
        }
}

impl Item {
    fn replacement_label(&self) -> Option<String> {
        match self {
            Item::Expression(expr, _) => expr.default_sql().ok(),
            Item::Aggregate(agg, _) => {
                let function = match agg.kind {
                    AggregateKind::Min => "min",
                    AggregateKind::Max => "max",
                    AggregateKind::Count => "count",
                    AggregateKind::Sum => "sum",
                    AggregateKind::Product => "product",
                    AggregateKind::Reduce(Reduction::Avg { .. }) => "avg",
                    AggregateKind::Reduce(Reduction::BoolAnd) => "bool_and",
                    AggregateKind::Reduce(Reduction::BoolOr) => "bool_or",
                    _ => return None,
                };
                let distinct = if agg.distinct { "DISTINCT " } else { "" };
                Some(format!(
                    "{function}({distinct}{})",
                    agg.arg.default_sql().ok()?
                ))
            }
            _ => None,
        }
    }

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
                    AggregateKind::Reduce(Reduction::WeightedAvg {
                        weight,
                        denominator,
                        ..
                    }) => {
                        visit(weight, &mut f)?;
                        if let Some(args) = denominator {
                            visit(&mut args.0, &mut f)?;
                            visit(&mut args.1, &mut f)?;
                        }
                    }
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

    fn projection_alias(&mut self) -> &mut Option<String> {
        match self {
            Item::Expression(_, alias) | Item::Aggregate(_, alias) => alias,
            _ => unreachable!(),
        }
    }

    fn substitute(&self, name: &str, slot: usize) -> Result<Self> {
        let mut item = match self {
            Item::Expression(x, _) => Item::Expression(x.clone(), None),
            Item::Aggregate(agg, _) => Item::Aggregate(agg.clone(), None),
            _ => unreachable!(),
        };
        item.visit_projection(|x| {
            if let Expr::Columns(selector) = x {
                // Each occurrence owns its own materialized subquery inputs.
                *x = match selector.as_ref() {
                    Selector::Star { replace, .. } if replace.contains_key(name) => {
                        replace[name].expr.clone()
                    }
                    _ => Expr::Slot(slot),
                };
            }
            if let Expr::Random(stream) = x {
                std::sync::Arc::make_mut(stream);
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
        let mut occurrences = 0;
        item.visit_projection(|x| {
            cost += node_cost(x);
            let Expr::Columns(s) = x else {
                return Ok(());
            };
            occurrences += 1;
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
        let alias = item.projection_alias().take();
        let mut replacements = HashMap::new();
        let (qualifier, mut required, include, regex) = match selector {
            Selector::Star {
                qualifier,
                exclude,
                replace,
            } => {
                replacements = replace;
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
            let replacement = replacements.get_mut(&folded);
            // A replacement consumes its name once even across multiple sources.
            if replacement.is_some() && !found.insert(folded.clone()) {
                continue;
            }
            remaining = remaining.checked_sub(1).ok_or("COLUMNS expansion limit")?;
            let mut copy_cost = cost;
            let original = Expr::Slot(slot);
            let (value, target) = if let Some(r) = replacement {
                visit(&mut r.expr, &mut |x| {
                    copy_cost += occurrences * node_cost(x);
                    Ok(())
                })?;
                (&r.expr, &r.target)
            } else {
                (&original, name)
            };
            bytes = bytes
                .checked_sub(copy_cost)
                .ok_or("COLUMNS expansion limit")?;
            let mut output = item.substitute(&folded, slot)?;
            // A bare replacement keeps its target. Wrapped expressions inherit a
            // column reference's name, or render the substituted expression.
            let label = match (value, alias.as_deref()) {
                (Expr::Slot(_), _) => output_name(alias.as_deref(), name, regex.as_ref())?,
                (_, None) if matches!(item, Item::Expression(Expr::Columns(_), _)) => {
                    target.clone()
                }
                (Expr::Column(_, column), alias) => output_name(alias, column, None)?,
                (_, Some(alias)) => alias.to_owned(),
                (_, None) => output.replacement_label().unwrap_or_else(|| target.clone()),
            };
            bytes = bytes
                .checked_sub(label.len())
                .ok_or("COLUMNS expansion limit")?;
            *output.projection_alias() = Some(label);
            expanded.push(output);
        }
        if let Some(missing) = replacements.keys().find(|n| !found.contains(*n)) {
            return Err(format!("unknown REPLACE column {missing}"));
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
