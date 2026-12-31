use super::{Catalog, HashSet, Parser, Result, Statement, Table, Token};
use std::sync::{Arc, atomic::Ordering};

const MAX_VIEW_EXPANSIONS: usize = 1024;

#[derive(Clone)]
pub(crate) struct View {
    pub(super) display_name: String,
    tokens: Vec<Token>,
    integer_division: Option<bool>,
    aliases: Vec<String>,
}

impl Parser {
    pub(super) fn create_view(&mut self, replace: bool) -> Result<Statement> {
        let if_missing = self.keyword("if");
        if if_missing {
            self.require("not")?;
            self.require("exists")?;
            if replace {
                return Err("cannot combine OR REPLACE and IF NOT EXISTS".into());
            }
        }
        let display_name = self.declared_name()?;
        let aliases = self.declared_columns()?;
        self.require("as")?;
        let wrapped = self.eat(Token::LParen);
        let mut tokens: Vec<_> = self
            .tokens
            .as_slice()
            .iter()
            .take_while(|t| **t != Token::SemiColon)
            .cloned()
            .collect();
        self.query(0)?;
        if wrapped {
            self.expect(Token::RParen)?;
            tokens.pop();
        }
        Ok(Statement::CreateView(
            display_name.to_ascii_lowercase(),
            View {
                display_name,
                tokens,
                integer_division: self.prepared_division,
                aliases,
            },
            replace,
            if_missing,
        ))
    }
}

impl Catalog {
    pub(super) fn relation_exists(&self, name: &str) -> bool {
        self.tables.contains_key(name) || self.views.contains_key(name)
    }

    pub(super) fn define_view(
        &mut self,
        name: String,
        view: View,
        replace: bool,
        if_missing: bool,
    ) -> Result<()> {
        if self.relation_exists(&name) {
            if if_missing {
                return Ok(());
            }
            if !replace || self.tables.contains_key(&name) {
                return Err("Catalog Error: relation already exists".into());
            }
        }
        // Bind the candidate against itself, without publishing failed replacements.
        let mut scope = self.clone();
        scope.schema_only = true;
        let view = Arc::new(view);
        scope.views.insert(name.clone(), view.clone());
        scope.expand_view(&name, &view, 1)?;
        self.views.insert(name, view);
        Ok(())
    }

    pub(super) fn rename_view(&mut self, name: String, display_name: String) -> Result<()> {
        let new = display_name.to_ascii_lowercase();
        if !self.views.contains_key(&name) {
            return Err(format!(
                "Catalog Error: View with name {name} does not exist"
            ));
        }
        if new != name && self.relation_exists(&new) {
            return Err("Catalog Error: Could not rename view: name already exists".into());
        }
        self.check_view_cycle(&new, &self.views[&name])?;
        let mut view = self.views.remove(&name).unwrap();
        Arc::make_mut(&mut view).display_name = display_name;
        self.views.insert(new, view);
        Ok(())
    }

    pub(super) fn drop_view(&mut self, name: String, if_exists: bool) -> Result<()> {
        if self.tables.contains_key(&name) {
            return Err("cannot drop a table with DROP VIEW".into());
        }
        if self.views.remove(&name).is_none() && !if_exists {
            return Err(format!(
                "Catalog Error: View with name {name} does not exist"
            ));
        }
        Ok(())
    }

    fn parse_view(&self, view: &View, depth: u8) -> Result<(super::Query, Parser)> {
        // Reparse the stored tokens so statement-local settings aren't frozen at CREATE.
        let mut parser = Parser {
            // Binding a predicate can initialize streams even without reading rows.
            random: if self.schema_only {
                Default::default()
            } else {
                self.view_random.clone().unwrap_or_default()
            },
            // The slash operator is fixed at CREATE, unlike current_setting.
            prepared_division: view.integer_division,
            tokens: view.tokens.clone().into_iter(),
            ..Default::default()
        };
        let query = parser.query(depth)?;
        Ok((query, parser))
    }

    fn view_query(&self, view: &View, depth: u8) -> Result<super::Query> {
        let (query, parser) = self.parse_view(view, depth)?;
        if let Some(value) = parser.current_threads {
            value.get_or_init(|| self.threads.count());
        }
        if let Some(order) = parser.current_null_order {
            order.get_or_init(|| self.view_null_order);
        }
        if let Some(variables) = &self.view_variables {
            parser.lookups.bind_division(|| self.view_division);
            parser.lookups.resolve(variables)?;
        }
        Ok(query)
    }

    // Only follow free view names: an absent base table need not prevent a rename.
    pub(crate) fn check_view_cycle(&self, name: &str, view: &View) -> Result<()> {
        let mut pending = vec![view];
        let mut seen = HashSet::new();
        while let Some(current) = pending.pop() {
            for input in self.parse_view(current, 0)?.0.dependencies().0 {
                if input == name {
                    return Err("recursive view reference".into());
                }
                if let Some(source) = self.views.get(&input)
                    && seen.insert(input)
                {
                    pending.push(source);
                }
            }
        }
        Ok(())
    }

    pub(super) fn view_schema(&self, name: &str, view: &View, depth: u8) -> Result<Table> {
        let mut scope = self.clone();
        scope.schema_only = true;
        let mut table = scope.expand_view(name, view, depth)?;
        let aliases = self.parse_view(view, depth)?.0.declared_aliases(self);
        for (i, column) in table.data.names.iter_mut().enumerate() {
            if let Some(alias) = view.aliases.get(i).or_else(|| aliases.get(column))
                && alias.eq_ignore_ascii_case(column)
            {
                column.clone_from(alias);
            }
        }
        Ok(table)
    }

    fn check_expansion(&self, name: &str) -> Result<()> {
        if self.view_expansions.fetch_add(1, Ordering::Relaxed) >= MAX_VIEW_EXPANSIONS {
            return Err("view expansion limit exceeded".into());
        }
        if self.active_views.iter().any(|v| v == name) {
            return Err("recursive view reference".into());
        }
        Ok(())
    }

    // Only a bare range is safe to page before evaluation. In particular,
    // predicates, windows and even an inner OFFSET change which rows win.
    pub(super) fn range_view_page(
        &self,
        source: &super::Source,
        offset: usize,
        limit: usize,
    ) -> Result<Option<Table>> {
        let super::Relation::Table(name, depth) = &source.relation else {
            return Ok(None);
        };
        let Some(view) = self
            .views
            .get(name)
            .filter(|_| !self.ctes.contains_key(name))
        else {
            return Ok(None);
        };
        let mut query = self.view_query(view, depth + 1)?;
        if !query.ctes.is_empty()
            || !query.inputs.is_empty()
            || !query.order.is_empty()
            || query.limit.is_some()
            || query.offset.is_some()
        {
            return Ok(None);
        }
        let Some(inner) = super::Query::direct_source(&mut query.terms) else {
            return Ok(None);
        };
        let super::Relation::Range(kind, args, _) = &mut inner.relation else {
            return Ok(None);
        };
        self.check_expansion(name)?;
        if source.columns.len() > 1 || view.aliases.len() > 1 || inner.columns.len() > 1 {
            return Err("too many column aliases".into());
        }
        let (start, step, len) = super::range_bounds(*kind, args)?;
        let offset = (offset as i128).min(len);
        let count = (len - offset).min(limit as i128);
        let mut table = super::range_rows(
            *kind,
            start + offset * step,
            step,
            count,
            &self.threads,
            None,
        )?;
        if let Some(alias) = source
            .columns
            .first()
            .or_else(|| view.aliases.first())
            .or_else(|| inner.columns.first())
        {
            table.data.names[0] = alias.to_ascii_lowercase();
        }
        Ok(Some(table))
    }

    pub(super) fn expand_view(&self, name: &str, view: &View, depth: u8) -> Result<Table> {
        self.check_expansion(name)?;
        let mut scope = self.clone();
        scope.active_views.push(name.to_owned());
        scope.ctes.clear();
        let query = self.view_query(view, depth)?;
        let mut table = scope.query(query)?;
        table.promote_wide_doubles()?;
        let names = &mut table.data.names;
        if view.aliases.len() > names.len() {
            return Err("too many column aliases".into());
        }
        for (name, alias) in names.iter_mut().zip(&view.aliases) {
            *name = alias.to_ascii_lowercase();
        }
        let mut seen = HashSet::new();
        for column in names {
            column.make_ascii_lowercase();
            if !seen.insert(column.clone()) {
                let mut suffix = 1;
                while !seen.insert(format!("{column}_{suffix}")) {
                    suffix += 1;
                }
                *column = format!("{column}_{suffix}");
            }
        }
        Ok(table)
    }
}

#[test]
fn binding_a_sorted_view_returns_only_schema() {
    let mut db = crate::Session::default();
    db.execute(
        "create table t as select 3 as i;
        create view v as select * from t order by i limit 1",
    )
    .unwrap();
    let mut scope = db.committed.lock().unwrap().clone();
    scope.schema_only = true;
    let bound = scope.expand_view("v", &scope.views["v"], 1).unwrap();
    assert_eq!(bound.data.names, ["i"]);
    assert!(bound.data.rows.is_empty());
}
