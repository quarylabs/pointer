use super::{Catalog, HashMap, Mutex, Parser, Result, Session, Token};
use std::sync::Arc;

pub(super) type SharedCatalog = Arc<Mutex<Catalog>>;
pub(super) type Attachments = Arc<Mutex<HashMap<String, SharedCatalog>>>;

pub(super) enum Action {
    Attach(String),
    Detach { name: String, if_exists: bool },
    Use(String),
}

impl Parser {
    fn catalog_name(&mut self) -> Result<String> {
        if self.at_identifier()
            && let Some(Token::Word(word)) = self.tokens.next()
        {
            return Ok(word.value);
        }
        Err("expected database name".into())
    }

    pub(super) fn catalog_action(&mut self) -> Result<Option<Action>> {
        if self.keyword("attach") {
            self.keyword("database");
            if !matches!(self.tokens.next(), Some(Token::SingleQuotedString(path)) if path == ":memory:")
            {
                return Err("only ATTACH ':memory:' is supported".into());
            }
            self.require("as")?;
            return Ok(Some(Action::Attach(self.catalog_name()?)));
        }
        if self.keyword("detach") {
            self.keyword("database");
            let if_exists =
                self.keyword_at(1, "exists") && self.keyword("if") && self.keyword("exists");
            return Ok(Some(Action::Detach {
                name: self.catalog_name()?,
                if_exists,
            }));
        }
        if self.keyword("use") {
            let name = if let Token::SingleQuotedString(name) = self.peek() {
                let name = name.clone();
                self.tokens.next();
                name
            } else {
                self.catalog_name()?
            };
            return Ok(Some(Action::Use(name)));
        }
        Ok(None)
    }
}

impl Session {
    fn resolve_catalog(&self, name: &str) -> Result<SharedCatalog> {
        if name.eq_ignore_ascii_case(self.committed.lock().unwrap().database_name()) {
            return Ok(self.committed.clone());
        }
        self.attachments
            .lock()
            .unwrap()
            .get(&name.to_ascii_lowercase())
            .cloned()
            .ok_or_else(|| format!("Catalog \"{name}\" does not exist!"))
    }

    // USE selects a name, not a permanent handle: peers can replace the attachment.
    pub(super) fn active_catalog(&self) -> Result<SharedCatalog> {
        self.selected.as_deref().map_or_else(
            || Ok(self.committed.clone()),
            |name| self.resolve_catalog(name),
        )
    }

    pub(super) fn current_database(&self) -> String {
        // DuckDB preserves the spelling in USE, not the original ATTACH.
        self.selected.as_ref().map_or_else(
            || self.committed.lock().unwrap().database_name().into(),
            Clone::clone,
        )
    }

    pub(super) fn change_catalog(&mut self, action: Action) -> Result<()> {
        match action {
            Action::Attach(name) => {
                let key = name.to_ascii_lowercase();
                let root = self.committed.lock().unwrap();
                if matches!(key.as_str(), "" | "main" | "system" | "temp") {
                    return Err(format!("reserved database name {name}"));
                }
                let mut attached = self.attachments.lock().unwrap();
                if key == root.database_name() || attached.contains_key(&key) {
                    return Err(format!("database {name} already exists"));
                }
                let catalog = Catalog {
                    attached_name: Some(name),
                    csv: root.csv.clone(),
                    threads: root.threads.clone(),
                    ..Default::default()
                };
                attached.insert(key, Arc::new(Mutex::new(catalog)));
            }
            Action::Detach { name, if_exists } => {
                if self.current_database().eq_ignore_ascii_case(&name) {
                    return Err(format!(
                        "Cannot detach database \"{name}\" because it is the default database. Select a different database using `USE` to allow detaching this database"
                    ));
                }
                if name.eq_ignore_ascii_case(self.committed.lock().unwrap().database_name()) {
                    return Err("detaching the original database is unsupported".into());
                }
                let removed = self
                    .attachments
                    .lock()
                    .unwrap()
                    .remove(&name.to_ascii_lowercase());
                if removed.is_none() && !if_exists {
                    return Err(format!(
                        "Failed to detach database with name \"{name}\": database not found"
                    ));
                }
            }
            Action::Use(name) => {
                self.resolve_catalog(&name)?;
                self.selected = Some(name);
            }
        }
        Ok(())
    }
}
