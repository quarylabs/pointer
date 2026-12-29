use super::{
    Catalog, Condition, FromItem, HashMap, HashSet, Item, Join, MAX_PRODUCT_ROWS, Output, Parser,
    Relation, Result, Source, Table, Term, Token, Type, Value,
};

pub(super) struct Unpivot {
    source: FromItem,
    selectors: Vec<Selector>,
    name: String,
    value: String,
    include_nulls: bool,
}

struct Selector {
    columns: Columns,
    wrapped: bool,
    label: Option<String>,
    cast: Option<Type>,
}

enum Columns {
    One(Option<String>, String),
    AllExcept(HashSet<String>),
    Matching(String),
    Listed(HashSet<String>),
}

impl Term {
    pub(super) fn all_from(first: Source, joins: Vec<(Join, Source, Condition)>) -> Self {
        Self::Select {
            distinct: false,
            items: vec![Item::Star],
            sources: vec![FromItem { first, joins }],
            filter: None,
            group: None,
            qualify: None,
        }
    }
}

impl Parser {
    pub(super) fn simple_unpivot(&mut self, depth: u8) -> Result<Source> {
        let source = self.parse_from_item(depth)?;
        self.require("on")?;
        let selectors = self.unpivot_selectors()?;
        let (name, value) = if self.keyword("into") {
            self.require("name")?;
            let name = self.ident()?;
            if !self.keyword("values") {
                self.require("value")?;
            }
            (name, self.ident()?)
        } else {
            ("name".into(), "value".into())
        };
        Ok(Source {
            relation: Relation::Unpivot(Box::new(Unpivot {
                source,
                selectors,
                name,
                value,
                include_nulls: false,
            })),
            alias: None,
            columns: vec![],
        })
    }

    pub(super) fn standard_unpivot(
        &mut self,
        source: FromItem,
        nesting: &mut u8,
    ) -> Result<Source> {
        *nesting += 1;
        if *nesting > 24 {
            return Err("query depth limit".into());
        }
        let include_nulls = self.keyword("include");
        if include_nulls || self.keyword("exclude") {
            self.require("nulls")?;
        }
        self.expect(Token::LParen)?;
        let value = self.ident()?;
        self.require("for")?;
        let name = self.ident()?;
        self.require("in")?;
        self.expect(Token::LParen)?;
        let selectors = self.unpivot_selectors()?;
        self.expect(Token::RParen)?;
        self.expect(Token::RParen)?;
        self.source_alias(Relation::Unpivot(Box::new(Unpivot {
            source,
            selectors,
            name,
            value,
            include_nulls,
        })))
    }

    fn unpivot_selectors(&mut self) -> Result<Vec<Selector>> {
        let mut selectors = vec![];
        loop {
            let mut groups = 0;
            while self.eat(Token::LParen) {
                groups += 1;
            }
            let wrapped = self.function("columns");
            let columns = if self.eat(Token::Mul) {
                let mut except = HashSet::new();
                if self.keyword("exclude") {
                    let group = self.eat(Token::LParen);
                    loop {
                        if !except.insert(self.ident()?) {
                            return Err("duplicate UNPIVOT exclusion".into());
                        }
                        if !group || !self.eat(Token::Comma) {
                            break;
                        }
                    }
                    if group {
                        self.expect(Token::RParen)?;
                    }
                }
                Columns::AllExcept(except)
            } else if wrapped && self.eat(Token::LBracket) {
                let mut list = HashSet::new();
                loop {
                    let Some(Token::SingleQuotedString(s)) = self.tokens.next() else {
                        return Err("expected column name string".into());
                    };
                    list.insert(s.to_ascii_lowercase());
                    if !self.eat(Token::Comma) {
                        break;
                    }
                }
                self.expect(Token::RBracket)?;
                Columns::Listed(list)
            } else if wrapped {
                let Some(Token::SingleQuotedString(pattern)) = self.tokens.next() else {
                    return Err("expected UNPIVOT column selector".into());
                };
                Columns::Matching(pattern)
            } else {
                let first = self.ident()?;
                if self.eat(Token::Period) {
                    Columns::One(Some(first), self.ident()?)
                } else {
                    Columns::One(None, first)
                }
            };
            if wrapped {
                self.expect(Token::RParen)?;
            }
            let mut cast = None;
            loop {
                if cast.is_none() && self.eat(Token::DoubleColon) {
                    cast = Some(self.ty()?);
                }
                if groups == 0 {
                    break;
                }
                self.expect(Token::RParen)?;
                groups -= 1;
            }
            let label = if self.keyword("as") {
                Some(match self.tokens.next() {
                    Some(Token::Word(w)) => w.value,
                    Some(Token::SingleQuotedString(s)) => s,
                    _ => return Err("expected UNPIVOT label".into()),
                })
            } else {
                self.alias()?
            };
            selectors.push(Selector {
                columns,
                wrapped,
                label,
                cast,
            });
            if !self.eat(Token::Comma) {
                break;
            }
        }
        Ok(selectors)
    }
}

impl Columns {
    fn slots(self, names: &[String], bindings: &[crate::Binding]) -> Result<Vec<(usize, usize)>> {
        if let Self::One(qualifier, key) = self {
            let field = crate::Binding::lookup(bindings, &qualifier, &key)?
                .ok_or_else(|| format!("unknown column {key}"))?;
            return Ok(vec![field]);
        }
        let regex = if let Self::Matching(pattern) = &self {
            Some(regex::Regex::new(pattern).map_err(|e| e.to_string())?)
        } else {
            None
        };
        let mut slots = vec![];
        let mut found = HashSet::new();
        for (i, binding) in bindings.iter().enumerate() {
            let Some(slot) = binding.visible else {
                continue;
            };
            let accept = match &self {
                Self::Matching(_) => regex.as_ref().unwrap().is_match(&names[i]),
                Self::Listed(keys) | Self::AllExcept(keys) => {
                    let matched = keys.contains(&binding.name);
                    if matched {
                        found.insert(&binding.name);
                    }
                    matched == matches!(self, Self::Listed(_))
                }
                Self::One(..) => unreachable!(),
            };
            if accept {
                slots.push((i, slot));
            }
        }
        if let Self::Listed(keys) | Self::AllExcept(keys) = self
            && let Some(key) = keys.iter().find(|key| !found.contains(key))
        {
            return Err(format!("unknown column {key}").into());
        }
        if slots.is_empty() {
            return Err("UNPIVOT clause must unpivot on at least one column".into());
        }
        Ok(slots)
    }
}

fn unique(name: String, used: &mut HashSet<String>) -> String {
    if used.insert(name.to_ascii_lowercase()) {
        return name;
    }
    for i in 1.. {
        let candidate = format!("{name}_{i}");
        if used.insert(candidate.to_ascii_lowercase()) {
            return candidate;
        }
    }
    unreachable!()
}

fn cast_value(value: Value, target: Type) -> Result<Value> {
    if let Value::Bool(b) = value
        && target.integer()
    {
        return Value::Int(i32::from(b)).cast(target);
    }
    value.cast(target)
}

fn common(a: Type, b: Type) -> Result<Type> {
    let ty = match (a, b) {
        (Type::Bool, t) | (t, Type::Bool) if t.integer() => t,
        (Type::Float, t) | (t, Type::Float) if t.integer() => Type::Float,
        _ => a.common(b),
    };
    if ty == Type::Mixed {
        return Err(
            "Cannot unpivot columns of different types - an explicit cast is required".into(),
        );
    }
    Ok(ty)
}

impl Catalog {
    fn unpivot_input(&self, source: Source) -> Result<(super::Input<'_>, Vec<String>)> {
        // Bind folded names, but use declared spelling for regexes and labels.
        let declared = match &source.relation {
            Relation::Table(key) => self
                .tables
                .get(key)
                .map(|t| {
                    t.column_names
                        .iter()
                        .map(|s| (s.to_ascii_lowercase(), s.clone()))
                        .collect()
                })
                .unwrap_or_default(),
            Relation::Derived(query) => query.declared_aliases(self),
            _ => HashMap::new(),
        };
        let aliases = source.columns.clone();
        let mut input = self.scan(source, &mut None)?;
        let mut used = HashSet::new();
        let names: Vec<_> = input
            .names
            .iter()
            .enumerate()
            .map(|(i, b)| {
                unique(
                    aliases
                        .get(i)
                        .or_else(|| declared.get(&b.name))
                        .unwrap_or(&b.name)
                        .clone(),
                    &mut used,
                )
            })
            .collect();
        for (binding, name) in input.names.iter_mut().zip(&names) {
            binding.name = name.to_ascii_lowercase();
        }
        Ok((input, names))
    }

    pub(super) fn unpivot(&self, spec: Unpivot) -> Result<Table> {
        let (mut input, mut names) = self.unpivot_input(spec.source.first)?;
        for (kind, right, condition) in spec.source.joins {
            let (right, labels) = self.unpivot_input(right)?;
            input.join(kind, right, condition)?;
            if !matches!(kind, Join::Semi | Join::Anti) {
                names.extend(labels);
            }
        }
        // COLUMNS preserves each expansion's spelling. Bare selectors use the
        // first spelling of a joined name, even when a qualifier picks its slot.
        let mut first_spelling = HashMap::new();
        for (binding, name) in input.names.iter().zip(&names) {
            first_spelling.entry(&binding.name).or_insert(name);
        }
        let mut selected = HashSet::new();
        let mut fields = vec![];
        let mut value_type = Type::Null;
        for selector in spec.selectors {
            for (index, slot) in selector.columns.slots(&names, &input.names)? {
                if fields.len() == MAX_PRODUCT_ROWS {
                    return Err("UNPIVOT selector limit".into());
                }
                selected.insert(&input.names[index].name);
                value_type = common(value_type, selector.cast.unwrap_or(input.columns[slot]))?;
                let default = if selector.wrapped {
                    &names[index]
                } else {
                    first_spelling[&input.names[index].name]
                };
                fields.push((
                    slot,
                    selector.label.as_ref().unwrap_or(default).clone(),
                    selector.cast,
                ));
            }
        }
        let mut output = Output::default();
        let mut types = vec![];
        let mut keep = vec![];
        let mut used = HashSet::new();
        // DuckDB removes the first visible occurrence of each selected name.
        for binding in &input.names {
            if let Some(slot) = binding.visible
                && !selected.remove(&binding.name)
            {
                keep.push(slot);
                output.names.push(unique(binding.name.clone(), &mut used));
                types.push(input.columns[slot]);
            }
        }
        output.names.push(unique(spec.name, &mut used));
        output.names.push(unique(spec.value, &mut used));
        types.extend([Type::Text, value_type]);

        if input.rows.len().saturating_mul(fields.len()) > MAX_PRODUCT_ROWS {
            return Err("UNPIVOT row limit".into());
        }
        for row in input.rows.iter() {
            for (slot, label, cast) in &fields {
                let mut value = row[*slot].clone();
                if !spec.include_nulls && value == Value::Null {
                    continue;
                }
                if let Some(target) = cast {
                    value = cast_value(value, *target)?;
                }
                let mut result = Vec::with_capacity(types.len());
                result.extend(keep.iter().map(|&i| row[i].clone()));
                result.push(Value::Text(label.clone()));
                result.push(cast_value(value, value_type)?);
                output.rows.push(result);
            }
        }
        Ok(Table {
            types,
            data: output,
        })
    }
}
