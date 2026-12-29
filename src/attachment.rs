use super::{Catalog, HashMap, Mutex, Parser, Result, Session, Token};
use std::sync::Arc;

pub(super) type SharedCatalog = Arc<Mutex<Catalog>>;
pub(super) type Attachments = Arc<Mutex<HashMap<String, SharedCatalog>>>;

pub(super) struct Selection {
    name: String,
    schema: String,
    catalog: SharedCatalog,
}

pub(super) enum Action {
    Attach(String),
    Use(String, String),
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
        if self.keyword("use") {
            let name = if let Token::SingleQuotedString(name) = self.peek() {
                let name = name.clone();
                self.tokens.next();
                name
            } else {
                self.catalog_name()?
            };
            let schema = if self.eat(Token::Period) {
                self.catalog_name()?.to_ascii_lowercase()
            } else {
                "main".into()
            };
            return Ok(Some(Action::Use(name, schema)));
        }
        Ok(None)
    }
}

impl Session {
    pub(super) fn selected_schema(&self) -> &str {
        self.selected.as_ref().map_or("main", |s| &s.schema)
    }

    pub(super) fn active_catalog(&self) -> &SharedCatalog {
        self.selected
            .as_ref()
            .map_or(&self.committed, |s| &s.catalog)
    }

    pub(super) fn current_database(&self) -> String {
        // DuckDB preserves the spelling in USE, not the original ATTACH.
        self.selected.as_ref().map_or_else(
            || self.committed.lock().unwrap().database_name().into(),
            |s| s.name.clone(),
        )
    }

    pub(super) fn lookup_catalog(&self, name: &str) -> Option<SharedCatalog> {
        if name.eq_ignore_ascii_case(self.committed.lock().unwrap().database_name()) {
            return Some(self.committed.clone());
        }
        self.attachments
            .lock()
            .unwrap()
            .get(&name.to_ascii_lowercase())
            .cloned()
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
                    threads: root.threads.clone(),
                    ..Default::default()
                };
                attached.insert(key, Arc::new(Mutex::new(catalog)));
            }
            Action::Use(name, schema) => {
                let catalog = self
                    .lookup_catalog(&name)
                    .ok_or_else(|| format!("unknown database {name}"))?;
                if !catalog.lock().unwrap().has_schema(&schema) {
                    return Err(format!("unknown schema {name}.{schema}"));
                }
                self.selected = Some(Selection {
                    name,
                    schema,
                    catalog,
                });
            }
        }
        Ok(())
    }
}

pub(super) enum Prefix {
    Either(String),
    Catalog(String),
}

// Only installed while evaluating one statement. The target catalog supplies
// its own tables; other catalogs are read through immutable snapshots.
#[derive(Clone)]
pub(super) struct Scope {
    pub target: String,
    pub selected: String,
    pub schema: String,
    pub others: HashMap<String, Catalog>,
}
