use crate::{
    Command, Output, Parser, Result, Session, Token, Type, Value,
    query::{Statement, Table},
    variables::Action,
};
use parquet::{
    basic::{Compression, Repetition, Type as PhysicalType},
    data_type::Int32Type,
    errors::{ParquetError, Result as ParquetResult},
    file::{properties::WriterProperties, writer::SerializedFileWriter},
    schema::types::Type as Schema,
};
use sqlparser::{
    dialect::DuckDbDialect,
    tokenizer::{Location, Tokenizer},
};
use std::io::Write;

// Tokenizer columns count Unicode characters, not UTF-8 bytes.
fn byte_offset(sql: &str, location: Location) -> Result<usize> {
    let mut chars = sql.char_indices();
    for _ in 1..location.line {
        chars
            .find(|(_, c)| *c == '\n')
            .ok_or("invalid COPY query line")?;
    }
    chars
        .nth(location.column as usize - 1)
        .map(|(offset, _)| offset)
        .ok_or_else(|| "invalid COPY query column".into())
}

impl Parser {
    fn parquet_query_end(&mut self) -> Result<()> {
        let mut depth = 0;
        for token in self.tokens.by_ref() {
            match token {
                Token::LParen => depth += 1,
                Token::RParen if depth == 0 => return Ok(()),
                Token::RParen => depth -= 1,
                Token::SemiColon => break,
                _ => {}
            }
        }
        Err("expected a single parenthesized COPY query".into())
    }

    fn parquet_destination(&mut self, destination: &str) -> Result<()> {
        self.require("to")?;
        let Some(Token::SingleQuotedString(target)) = self.tokens.next() else {
            return Err("expected a quoted COPY destination".into());
        };
        let explicit_format = self.eat(Token::LParen);
        if explicit_format {
            self.require("format")?;
            self.require("parquet")?;
            self.expect(Token::RParen)?;
        }
        self.eat(Token::SemiColon);
        if self.peek() != &Token::EOF {
            return Err("expected exactly one COPY statement".into());
        }
        if target.is_empty() || target != destination {
            return Err("unbound COPY destination".into());
        }
        if !explicit_format
            && !target
                .rsplit_once('.')
                .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("parquet"))
        {
            return Err("expected FORMAT PARQUET or a .parquet destination".into());
        }
        Ok(())
    }
}

impl Session {
    /// Execute one COPY (query) TO statement into a fresh in-memory buffer.
    /// The destination is an exact, opaque name, valid only for this call.
    pub fn copy_to_parquet(
        &mut self,
        sql: &str,
        destination: &str,
        sink: &mut Vec<u8>,
    ) -> Result<Output> {
        if !sink.is_empty() {
            return Err("COPY requires an empty output buffer".into());
        }
        let tokens = Tokenizer::new(&DuckDbDialect {}, sql)
            .tokenize_with_location()
            .map_err(|err| err.to_string())
            .inspect_err(|_| self.abort())?;
        let (locations, tokens): (Vec<_>, Vec<_>) = tokens
            .into_iter()
            .filter(|t| !matches!(t.token, Token::Whitespace(_)))
            .map(|t| (t.span.start, t.token))
            .unzip();
        let mut parser = Parser {
            tokens: tokens.into_iter(),
            ..Default::default()
        };
        parser.require("copy")?;
        parser.expect(Token::LParen)?;
        if !parser.starts_query(0) {
            return Err("expected a query".into());
        }
        // Parse the original query in the caller's session, not the envelope parser.
        let start = byte_offset(sql, locations[2])?;
        parser.parquet_query_end().inspect_err(|_| self.abort())?;
        let end = byte_offset(sql, locations[locations.len() - parser.tokens.len() - 1])?;
        let command = self.single_command(&sql[start..end])?;
        parser.parquet_destination(destination)?;
        let mut bytes = Vec::new();
        let count = self.write_parquet(command, &mut bytes)?;
        *sink = bytes;
        Ok(Output {
            names: vec!["Count".into()],
            rows: vec![vec![Value::BigInt(count as i64)]],
        })
    }

    /// Write one query's single nullable INTEGER column as Snappy Parquet.
    /// Supply a fresh sink and discard its contents on error. SQL never selects the sink.
    pub fn export_parquet(&mut self, sql: &str, sink: impl Write + Send) -> Result<()> {
        let command = self.single_command(sql)?;
        self.write_parquet(command, sink).map(|_| ())
    }

    fn write_parquet(&mut self, command: Command, sink: impl Write + Send) -> Result<usize> {
        let Command::Sql(action, threads, order, lookups) = self.bind_command(command)? else {
            return Err("expected a query".into());
        };
        let Action::Statement(Statement::Read(query)) = *action else {
            return Err("expected a query".into());
        };
        let table = self.run_sql(threads, order, lookups, |session| {
            session.with_catalog(true, |catalog, _| {
                let aliases = query.declared_aliases(catalog);
                let mut table = catalog.query(query)?;
                for name in &mut table.data.names {
                    if let Some(alias) = aliases.get(name) {
                        name.clone_from(alias);
                    }
                }
                Ok(table)
            })
        })?;
        let count = table.data.rows.len();
        write_table(table, sink).map_err(|err| err.to_string())?;
        Ok(count)
    }
}

fn write_table(table: Table, sink: impl Write + Send) -> ParquetResult<()> {
    let ([Type::Int], [name]) = (table.types.as_slice(), table.data.names.as_slice()) else {
        return Err(ParquetError::General("expected one INTEGER column".into()));
    };
    let field = Schema::primitive_type_builder(name, PhysicalType::INT32)
        .with_repetition(Repetition::OPTIONAL)
        .build()?;
    let schema = Schema::group_type_builder("schema")
        .with_fields(vec![field.into()])
        .build()?;
    let properties = WriterProperties::builder()
        .set_compression(Compression::SNAPPY)
        .build();
    let mut file = SerializedFileWriter::new(sink, schema.into(), properties.into())?;
    for rows in table.data.rows.chunks(65_536) {
        let mut values = Vec::with_capacity(rows.len());
        let mut levels = Vec::with_capacity(rows.len());
        for row in rows {
            match row.as_slice() {
                [Value::Null] => levels.push(0),
                [Value::Int(value)] => {
                    levels.push(1);
                    values.push(*value);
                }
                _ => return Err(ParquetError::General("invalid INTEGER row".into())),
            }
        }
        let mut group = file.next_row_group()?;
        let mut column = group
            .next_column()?
            .ok_or_else(|| ParquetError::General("missing INTEGER column".into()))?;
        column
            .typed::<Int32Type>()
            .write_batch(&values, Some(&levels), None)?;
        column.close()?;
        group.close()?;
    }
    file.close()?;
    Ok(())
}
