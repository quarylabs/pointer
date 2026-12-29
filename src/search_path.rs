use crate::{Result, Session, attachment::Selection};

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Setting {
    Schema,
    SearchPath,
}

impl Setting {
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "schema" => Some(Self::Schema),
            "search_path" => Some(Self::SearchPath),
            _ => None,
        }
    }
}

pub(super) struct Entry {
    pub database: Option<String>,
    pub schema: String,
}

fn quote(name: &str) -> String {
    if name.contains(['.', ',', '"']) {
        format!("\"{}\"", name.replace('"', "\"\""))
    } else {
        name.to_owned()
    }
}

impl Entry {
    fn render(&self) -> String {
        let schema = quote(&self.schema);
        match &self.database {
            Some(db) => format!("{}.{schema}", quote(db)),
            None => schema,
        }
    }
}

// Quotes can start and end mid-component; only unquoted separators split names.
fn parse(text: &str) -> Result<Vec<Entry>> {
    let mut chars = text.chars().peekable();
    let mut entries = Vec::new();
    while chars.peek().is_some() {
        let mut database = None;
        loop {
            let mut part = String::new();
            let mut quoted = false;
            let dot = loop {
                match chars.next() {
                    None if quoted => {
                        return Err("Parser Error: Unterminated quote in qualified name!".into());
                    }
                    None => break false,
                    Some('"') if quoted && chars.next_if_eq(&'"').is_some() => part.push('"'),
                    Some('"') => quoted = !quoted,
                    Some(',') if !quoted => break false,
                    Some('.') if !quoted => break true,
                    Some(c) => part.push(c),
                }
            };
            if part.is_empty() {
                return Err("Parser Error: Unexpected dot - empty CatalogSearchEntry".into());
            }
            if !dot {
                entries.push(Entry {
                    database,
                    schema: part,
                });
                break;
            }
            if database.replace(part).is_some() {
                return Err("nested schemas are not supported".into());
            }
        }
    }
    Ok(entries)
}

impl Session {
    pub(super) fn current_schema(&self) -> &str {
        self.selected
            .as_ref()
            .map_or("main", |s| &s.entries[0].schema)
    }

    pub(super) fn path_setting(&self, setting: Setting) -> String {
        if setting == Setting::Schema {
            return quote(self.current_schema());
        }
        self.selected.as_ref().map_or_else(String::new, |s| {
            s.entries
                .iter()
                .map(Entry::render)
                .collect::<Vec<_>>()
                .join(",")
        })
    }

    pub(super) fn set_path(&mut self, text: Option<String>, setting: Setting) -> Result<()> {
        let entries = parse(text.as_deref().unwrap_or_default())?;
        if setting == Setting::Schema
            && let Some(text) = &text
            && entries.len() != 1
        {
            if entries.is_empty() {
                return Err("Parser Error: Unexpected dot - empty CatalogSearchEntry".into());
            }
            return Err(format!(
                "Parser Error: Failed to convert entry \"{}\" to CatalogSearchEntry - expected a single entry",
                text
            ));
        }
        self.select_entries(entries, setting)
    }

    pub(super) fn select_entries(
        &mut self,
        mut entries: Vec<Entry>,
        setting: Setting,
    ) -> Result<()> {
        if entries.is_empty() {
            self.check_switch(&self.committed)?;
            self.selected = None;
            return Ok(());
        }
        let default = self
            .selected
            .as_ref()
            .and_then(|s| s.entries[0].database.as_ref());
        for entry in &mut entries {
            let missing = || {
                let setting = if setting == Setting::Schema {
                    "schema"
                } else {
                    "search_path"
                };
                format!(
                    "Catalog Error: SET {setting}: No catalog + schema named \"{}\" found.",
                    entry.render()
                )
            };
            let catalog = match &entry.database {
                Some(name) => self.lookup_catalog(name).ok_or_else(missing)?,
                None => self.active_catalog().clone(),
            };
            if self.schema_exists(&catalog, &entry.schema.to_ascii_lowercase()) {
                if entry.database.is_none() {
                    entry.database = default.cloned();
                }
            } else if entry.database.is_none() && self.lookup_catalog(&entry.schema).is_some() {
                entry.database = Some(std::mem::replace(&mut entry.schema, "main".into()));
            } else {
                return Err(missing());
            }
        }
        let name = entries[0]
            .database
            .clone()
            .unwrap_or_else(|| self.current_database());
        // Unqualified entries were validated in the previous default catalog.
        let previous = self.current_database();
        if !name.eq_ignore_ascii_case(&previous) {
            for entry in &mut entries {
                entry.database.get_or_insert_with(|| previous.clone());
            }
        }
        let catalog = self.lookup_catalog(&name).unwrap();
        self.check_switch(&catalog)?;
        self.selected = Some(Selection {
            name,
            entries,
            catalog,
        });
        Ok(())
    }
}
