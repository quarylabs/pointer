use crate::{
    Command, Result, Session, Type, Value,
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
use std::io::Write;

impl Session {
    /// Write one query's single nullable INTEGER column as Snappy Parquet.
    /// Supply a fresh sink and discard its contents on error. SQL never selects the sink.
    pub fn export_parquet(&mut self, sql: &str, sink: impl Write + Send) -> Result<()> {
        let command = self.single_command(sql)?;
        let Command::Sql(action, settings, order, lookups) = self.bind_command(command)? else {
            return Err("expected a query".into());
        };
        let Action::Statement(Statement::Read(query)) = *action else {
            return Err("expected a query".into());
        };
        let table = self.run_sql(settings, order, lookups, |session| {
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
        write_table(table, sink).map_err(|err| err.to_string())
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
