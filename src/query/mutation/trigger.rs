use super::super::{MAX_PRODUCT_ROWS, NullOrder, Relation, Statement};
use super::{Arc, Catalog, Expr, Output, Parser, Result, Token, Value};
use crate::Row;
use std::collections::{HashMap, HashSet};

#[derive(Clone)]
enum Field {
    Literal(Value),
    New(String),
}

#[derive(Clone)]
enum Action {
    Values(Vec<Field>),
    Select(Vec<Token>),
}

#[derive(Clone)]
pub(crate) struct Trigger {
    name: String,
    before: bool,
    pub(crate) integer_division: bool,
    each_row: bool,
    destination: String,
    dependencies: HashMap<String, Arc<()>>,
    action: Action,
}

impl Parser {
    pub(in crate::query) fn create_trigger(&mut self) -> Result<Statement> {
        let name = self.ident()?;
        let before = self.keyword("before");
        if !before {
            self.require("after")?;
        }
        self.require("insert")?;
        self.require("on")?;
        let table = self.ident()?;
        let mut each_row = false;
        if self.keyword("for") {
            self.require("each")?;
            each_row = self.keyword("row");
            if !each_row {
                self.require("statement")?;
            }
        }
        if before && each_row {
            return Err("BEFORE ROW unsupported".into());
        }
        self.require("insert")?;
        self.require("into")?;
        let destination = self.ident()?;
        let action = if self.at_keyword(0, "select") {
            let mut tokens = vec![];
            while !matches!(self.peek(), Token::SemiColon | Token::EOF) {
                tokens.push(self.tokens.next().unwrap());
            }
            Action::Select(tokens)
        } else {
            self.require("values")?;
            self.expect(Token::LParen)?;
            let mut fields = vec![];
            loop {
                fields.push(match self.expr(0, 0)? {
                    Expr::Literal(v) => Field::Literal(v),
                    Expr::Column(Some(alias), col) if each_row && alias == "new" => Field::New(col),
                    _ => return Err("expected literal or NEW column".into()),
                });
                if !self.eat(Token::Comma) {
                    break;
                }
            }
            self.expect(Token::RParen)?;
            if each_row && !fields.iter().any(|f| matches!(f, Field::New(_))) {
                return Err("row trigger must reference NEW".into());
            }
            Action::Values(fields)
        };
        Ok(Statement::Trigger(
            table,
            Trigger {
                name,
                before,
                integer_division: false,
                each_row,
                destination,
                dependencies: HashMap::new(),
                action,
            },
        ))
    }
}

#[derive(Default)]
pub(crate) struct TriggerScope {
    fields: HashMap<String, (super::Type, Value)>,
    referenced_new: bool,
    reads: HashSet<String>,
}

impl TriggerScope {
    pub(crate) fn new_column(&mut self, column: String) -> Result<Expr> {
        let (ty, value) = self
            .fields
            .get(&column)
            .ok_or_else(|| format!("unknown NEW column {column}"))?;
        self.referenced_new = true;
        Ok(Expr::NewColumn(column, Box::new((*ty, value.clone()))))
    }

    pub(in crate::query) fn record_source(
        &mut self,
        relation: &Relation,
        alias: Option<&str>,
    ) -> Result<()> {
        if alias == Some("new") || matches!(relation, Relation::Table(name) if name == "new") {
            return Err("NEW cannot be a trigger SELECT source or alias".into());
        }
        match relation {
            Relation::Table(name) => {
                self.reads.insert(name.clone());
            }
            Relation::DatabaseSize => return Err("database metadata in trigger unsupported".into()),
            _ => {}
        }
        Ok(())
    }
}

impl Catalog {
    pub(in crate::query) fn check_trigger_change(
        &self,
        name: &str,
        change: &super::Mutation,
    ) -> Result<()> {
        use super::Mutation;
        if matches!(change, Mutation::Update { .. } | Mutation::Delete(..)) {
            return Ok(());
        }
        for (source, table) in &self.tables {
            if source == name && matches!(change, Mutation::DropTable { .. }) {
                continue;
            }
            if !table.triggers.is_empty()
                && (source == name
                    || table
                        .triggers
                        .iter()
                        .any(|t| t.dependencies.contains_key(name)))
            {
                return Err("schema change affects insert trigger".into());
            }
        }
        Ok(())
    }

    fn check_trigger(&self, source: &str, trigger: &Trigger) -> Result<()> {
        for (name, schema) in &trigger.dependencies {
            if !self
                .tables
                .get(name)
                .is_some_and(|t| Arc::ptr_eq(schema, &t.schema))
            {
                return Err(format!(
                    "transaction conflict: trigger dependency {name} changed"
                ));
            }
        }
        let mut pending = vec![&trigger.destination];
        let mut visited = HashSet::new();
        while let Some(name) = pending.pop() {
            if name == source {
                return Err("recursive trigger".into());
            }
            if visited.insert(name) {
                let table = self.tables.get(name).ok_or("missing trigger destination")?;
                pending.extend(table.triggers.iter().map(|t| &t.destination));
            }
        }
        Ok(())
    }

    // A commit may combine independently valid DDL into a cycle or stale binding.
    pub(crate) fn validate_triggers(&self) -> Result<()> {
        for (name, table) in &self.tables {
            for trigger in table.triggers.iter() {
                self.check_trigger(name, trigger)?;
            }
        }
        Ok(())
    }

    // Binding consumes the query, so rebuild it against the current staged snapshot.
    fn select_action(
        &self,
        tokens: Vec<Token>,
        integer_division: bool,
        source: &super::Table,
        row: Option<&Row>,
        null_order: NullOrder,
    ) -> Result<(super::Table, HashSet<String>)> {
        let mut scope = TriggerScope::default();
        if let Some(values) = row {
            for ((name, ty), value) in source.data.names.iter().zip(&source.types).zip(values) {
                scope
                    .fields
                    .insert(name.to_ascii_lowercase(), (*ty, value.clone()));
            }
        }
        let mut parser = Parser {
            tokens: tokens.into_iter(),
            prepared_division: Some(integer_division),
            trigger_scope: Some(Box::new(scope)),
            ..Default::default()
        };
        let query = parser.query(0)?;
        if let Some(error) = parser.bind_error {
            return Err(error.into());
        }
        if parser.peek() != &Token::EOF
            || !parser.lookups.is_empty()
            || parser.current_threads.is_some()
        {
            return Err("unsupported trigger SELECT clause or session setting".into());
        }
        if let Some(order) = parser.current_null_order {
            order.get_or_init(|| null_order);
        }
        let scope = parser.trigger_scope.unwrap();
        if row.is_some() && !scope.referenced_new {
            return Err("row trigger must reference NEW".into());
        }
        Ok((
            self.query_for_destination(query, crate::query::Destination::Insert, None)?,
            scope.reads,
        ))
    }

    pub(in crate::query) fn install_trigger(
        &mut self,
        name: String,
        mut trigger: Trigger,
        null_order: NullOrder,
    ) -> Result<()> {
        if self.checkpoint.is_some() {
            return Err("trigger persistence unsupported".into());
        }
        let dest = self
            .tables
            .get(&trigger.destination)
            .ok_or("unknown trigger destination")?;
        let source = self.tables.get(&name).ok_or("unknown trigger source")?;
        trigger
            .dependencies
            .insert(trigger.destination.clone(), dest.schema.clone());
        match &trigger.action {
            Action::Select(tokens) => {
                let mut scope = self.clone();
                scope.schema_only = true;
                let row = trigger
                    .each_row
                    .then(|| vec![Value::Null; source.table.types.len()]);
                let (result, reads) = scope.select_action(
                    tokens.clone(),
                    trigger.integer_division,
                    &source.table,
                    row.as_ref(),
                    null_order,
                )?;
                for read in reads {
                    let table = self.tables.get(&read).ok_or("unknown trigger input")?;
                    trigger.dependencies.insert(read, table.schema.clone());
                }
                if result.types.len() != dest.table.types.len() {
                    return Err("wrong trigger insert width".into());
                }
            }
            Action::Values(fields) => {
                if dest.table.types.len() != fields.len() {
                    return Err("wrong trigger insert width".into());
                }
                for field in fields {
                    if let Field::New(col) = field
                        && !source.table.data.names.contains(col)
                    {
                        return Err(format!("unknown NEW column {col}"));
                    }
                }
            }
        }
        self.check_trigger(&name, &trigger)?;
        let source = self.tables.get_mut(&name).unwrap();
        if source
            .triggers
            .iter()
            .any(|t| t.each_row != trigger.each_row)
        {
            return Err("Not implemented Error: cannot mix row and statement triggers".into());
        }
        let pos = source
            .triggers
            .binary_search_by(|t| t.name.cmp(&trigger.name));
        let Err(pos) = pos else {
            return Err("duplicate trigger".into());
        };
        let source = Arc::make_mut(source);
        Arc::make_mut(&mut source.triggers).insert(pos, trigger);
        Ok(())
    }

    // Check the firing paths before evaluating even an empty or fallible source.
    // A statement action between two row actions does not break the cascade.
    pub(in crate::query) fn check_trigger_insert<'a>(
        &'a self,
        name: &'a str,
        returning: bool,
    ) -> Result<()> {
        let mut pending = vec![(name, false)];
        let mut visited = HashSet::new();
        while let Some((table, under_row)) = pending.pop() {
            if !visited.insert((table, under_row)) {
                continue;
            }
            for t in self.tables[table].triggers.iter() {
                if t.each_row && table == name && returning {
                    return Err(
                        "Not implemented Error: RETURNING with FOR EACH ROW triggers unsupported"
                            .into(),
                    );
                }
                if t.each_row && under_row {
                    return Err("Not implemented Error: cascading row triggers unsupported".into());
                }
                pending.push((&t.destination, under_row || t.each_row));
            }
        }
        Ok(())
    }

    pub(in crate::query) fn triggered_append(
        &mut self,
        name: &str,
        depth: usize,
        null_order: NullOrder,
        prepare: impl FnOnce(&Catalog) -> Result<super::PreparedInsert>,
    ) -> Result<Output> {
        if depth >= 32 {
            return Err("trigger depth limit".into());
        }
        let source = self
            .tables
            .get(name)
            .ok_or("unknown trigger destination")?
            .clone();
        let triggers = source.triggers.clone();
        for t in triggers.iter().filter(|t| t.before) {
            self.fire_insert(t, &source.table, &[], depth, null_order)?;
        }
        drop(source);
        let insert = prepare(self)?;
        let added = insert.rows.len();
        if added != 0 {
            let table = Arc::make_mut(self.tables.get_mut(name).unwrap());
            table.expand(added)?;
            table.append(insert.rows)?;
        }
        for t in triggers.iter().filter(|t| !t.before) {
            let source = self.tables[name].clone();
            let start = source.table.data.rows.len() - added;
            self.fire_insert(
                t,
                &source.table,
                &source.table.data.rows[start..],
                depth,
                null_order,
            )?;
        }
        Ok(insert.output)
    }

    fn fire_insert(
        &mut self,
        t: &Trigger,
        source: &super::Table,
        new: &[Row],
        depth: usize,
        null_order: NullOrder,
    ) -> Result<()> {
        self.triggered_append(&t.destination, depth + 1, null_order, |catalog| {
            let dest = &catalog.tables[&t.destination];
            let mut data = Output {
                names: dest.table.data.names.clone(),
                rows: vec![],
            };
            // One set of NEW rows forms one nested INSERT, even with duplicates.
            let mut evaluate = |input: Option<&Row>| -> Result<()> {
                let fields = match &t.action {
                    Action::Select(tokens) => {
                        let (result, _) = catalog.select_action(
                            tokens.clone(),
                            t.integer_division,
                            source,
                            input,
                            null_order,
                        )?;
                        if result.types.len() != dest.table.types.len() {
                            return Err("wrong trigger insert width".into());
                        }
                        if data.rows.len().saturating_add(result.data.rows.len()) > MAX_PRODUCT_ROWS
                        {
                            return Err("trigger result limit".into());
                        }
                        data.rows.extend(result.data.rows);
                        return Ok(());
                    }
                    Action::Values(fields) => fields,
                };
                let mut row = vec![];
                for field in fields {
                    row.push(match field {
                        Field::Literal(v) => v.clone(),
                        Field::New(col) => {
                            let slot = source
                                .data
                                .names
                                .iter()
                                .position(|n| n == col)
                                .ok_or("unknown NEW column")?;
                            input.ok_or("expected NEW row")?[slot].clone()
                        }
                    });
                }
                data.rows.push(row);
                Ok(())
            };
            if t.each_row {
                for row in new {
                    evaluate(Some(row))?;
                }
            } else {
                evaluate(None)?;
            }
            dest.prepare_insert(&t.destination, None, data, None, vec![])
        })?;
        Ok(())
    }
}

#[test]
fn empty_insert_keeps_compact_pages_and_fires_statement_trigger() {
    let mut db = crate::Session::default();
    db.execute(
        "create table s as select i from range(3) r(i);
         create table t(v varchar);
         insert into t select concat('n', i) from s;
         create table l(i int);
         create trigger a after insert on t insert into l values(1);
         insert into t select 'empty' where false",
    )
    .unwrap();
    assert!(db.committed.lock().unwrap().tables["t"].batch.is_some());
    assert_eq!(
        db.execute_one("select * from l").unwrap().rows,
        [vec![Value::Int(1)]]
    );
}
