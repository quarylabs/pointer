use super::{Catalog, HashSet, Output, Result, Table, Type, Value};
use bytes::Bytes;
use parquet::{
    basic::{Compression, ConvertedType as C, LogicalType, Type as P},
    column::reader::{ColumnReader::*, ColumnReaderImpl},
    data_type::DataType,
    file::reader::{FileReader, SerializedFileReader},
    schema::types::ColumnDescriptor,
};

const INVALID: &str = "invalid Parquet fixture";
const SCHEMA: &str = "unsupported Parquet schema";
const LIMIT: &str = "Parquet fixture limit";

pub(super) fn read(catalog: &Catalog, path: &str) -> Result<Table> {
    let reader = catalog
        .parquet
        .as_ref()
        .ok_or("Parquet fixtures disabled")?;
    let input = reader(path).map_err(|e| format!("Parquet fixture: {e}"))?;
    if !input.starts_with(b"PAR1") || !input.ends_with(b"PAR1") {
        return Err(INVALID.into());
    }
    let file = SerializedFileReader::new(Bytes::from(input))
        .map_err(|_| "Parquet metadata read failed")?;
    let meta = file.metadata().file_metadata();
    let count = usize::try_from(meta.num_rows()).map_err(|_| INVALID)?;
    let columns = meta.schema_descr().columns();
    if columns.is_empty() || columns.len() > 2048 {
        return Err(LIMIT.into());
    }
    let mut names = Vec::new();
    let mut seen = HashSet::new();
    for col in columns {
        let name = col.name().to_ascii_lowercase();
        if col.path().parts().len() != 1 || col.max_rep_level() != 0 || !seen.insert(name.clone()) {
            return Err(SCHEMA.into());
        }
        names.push(name);
    }
    let types = columns
        .iter()
        .map(|col| column_type(col))
        .collect::<Result<Vec<_>>>()?;
    let mut rows = Vec::new();
    if catalog.schema_only {
        return Ok(Table {
            types,
            data: Output { names, rows },
        });
    }
    if count > 1_000_000 / columns.len() {
        return Err(LIMIT.into());
    }
    let mut budget = 16 * 1024 * 1024usize;
    for i in 0..file.num_row_groups() {
        let group = file.get_row_group(i).map_err(|_| INVALID)?;
        let n = usize::try_from(group.metadata().num_rows()).map_err(|_| INVALID)?;
        let start = rows.len();
        if n > count - start || group.num_columns() != columns.len() {
            return Err(INVALID.into());
        }
        rows.resize_with(start + n, || Vec::with_capacity(columns.len()));
        for (j, col) in columns.iter().enumerate() {
            let chunk = group.metadata().column(j);
            if chunk.file_path().is_some() {
                return Err("external Parquet chunk disallowed".into());
            }
            if chunk.num_values() != n as i64 || chunk.uncompressed_size() < 0 {
                return Err(INVALID.into());
            }
            if chunk.uncompressed_size() > 16 * 1024 * 1024 {
                return Err(LIMIT.into());
            }
            if !matches!(
                chunk.compression(),
                Compression::UNCOMPRESSED
                    | Compression::SNAPPY
                    | Compression::GZIP(_)
                    | Compression::ZSTD(_)
            ) {
                return Err("unsupported Parquet compression".into());
            }
            let out = &mut rows[start..];
            let optional = col.max_def_level() == 1;
            match group.get_column_reader(j).map_err(|_| INVALID)? {
                BoolColumnReader(r) => decode(r, optional, out, |v| Ok(Value::Bool(v)))?,
                FloatColumnReader(r) => decode(r, optional, out, |v| Ok(Value::Float(v)))?,
                DoubleColumnReader(r) => decode(r, optional, out, |v| Ok(Value::Real(v)))?,
                Int32ColumnReader(r) => decode(r, optional, out, |v| {
                    if types[j] == Type::Null {
                        return Err("non-null value in Parquet UNKNOWN column".into());
                    }
                    match col.converted_type() {
                        C::UINT_8 if u8::try_from(v).is_err() => return Err(INVALID.into()),
                        C::UINT_16 if u16::try_from(v).is_err() => return Err(INVALID.into()),
                        C::INT_8 if i8::try_from(v).is_err() => return Err(INVALID.into()),
                        C::INT_16 if i16::try_from(v).is_err() => return Err(INVALID.into()),
                        _ => {}
                    }
                    Ok(Value::Int(v))
                })?,
                Int64ColumnReader(r) => decode(r, optional, out, |v| {
                    Ok(Value::Int(
                        i32::try_from(v).map_err(|_| "Parquet integer out of range")?,
                    ))
                })?,
                ByteArrayColumnReader(r) => decode(r, optional, out, |v| {
                    binary(v.data(), &types[j], &mut budget)
                })?,
                FixedLenByteArrayColumnReader(r) => decode(r, optional, out, |v| {
                    binary(v.data(), &types[j], &mut budget)
                })?,
                _ => return Err(SCHEMA.into()),
            }
        }
    }
    if rows.len() != count {
        return Err(INVALID.into());
    }
    catalog
        .parquet_scans
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    Ok(Table {
        types,
        data: Output { names, rows },
    })
}

fn binary(bytes: &[u8], ty: &Type, budget: &mut usize) -> Result<Value> {
    *budget = budget.checked_sub(bytes.len()).ok_or(LIMIT)?;
    if *ty == Type::Text {
        Ok(Value::Text(
            std::str::from_utf8(bytes)
                .map_err(|_| "invalid Parquet UTF-8")?
                .to_owned(),
        ))
    } else {
        Ok(Value::Blob(bytes.into()))
    }
}

fn column_type(col: &ColumnDescriptor) -> Result<Type> {
    if matches!(col.logical_type_ref(), Some(LogicalType::Unknown))
        && col.physical_type() == P::INT32
        && col.converted_type() == C::NONE
        && col.max_def_level() == 1
    {
        return Ok(Type::Null);
    }
    if !matches!(
        col.logical_type_ref(),
        None | Some(LogicalType::Integer(_) | LogicalType::String | LogicalType::Enum)
    ) {
        return Err(SCHEMA.into());
    }
    Ok(match (col.physical_type(), col.converted_type()) {
        (P::BOOLEAN, C::NONE) => Type::Bool,
        (P::INT32, C::NONE | C::INT_32 | C::INT_16 | C::INT_8 | C::UINT_8 | C::UINT_16)
        | (P::INT64, C::NONE | C::INT_64) => Type::Int,
        (P::FLOAT, C::NONE) => Type::Float,
        (P::DOUBLE, C::NONE) => Type::Double,
        (P::BYTE_ARRAY, C::UTF8 | C::ENUM) => Type::Text,
        (P::BYTE_ARRAY | P::FIXED_LEN_BYTE_ARRAY, C::NONE) => Type::Blob,
        _ => return Err(SCHEMA.into()),
    })
}

// Flat optional columns store one definition level per row, but only non-null values.
fn decode<T: DataType>(
    mut reader: ColumnReaderImpl<T>,
    optional: bool,
    rows: &mut [Vec<Value>],
    mut convert: impl FnMut(T::T) -> Result<Value>,
) -> Result<()> {
    let mut levels = Vec::new();
    let mut values = Vec::new();
    for batch in rows.chunks_mut(1024) {
        levels.clear();
        let (read, _, _) = reader
            .read_records(
                batch.len(),
                optional.then_some(&mut levels),
                None,
                &mut values,
            )
            .map_err(|_| INVALID)?;
        if read != batch.len() || (optional && levels.len() != read) {
            return Err(INVALID.into());
        }
        let mut iter = values.drain(..);
        for (i, row) in batch.iter_mut().enumerate() {
            row.push(if optional && levels[i] == 0 {
                Value::Null
            } else {
                convert(iter.next().ok_or(INVALID)?)?
            });
        }
        if iter.next().is_some() {
            return Err(INVALID.into());
        }
    }
    levels.clear();
    if reader
        .read_records(1, optional.then_some(&mut levels), None, &mut values)
        .map_err(|_| INVALID)?
        .0
        != 0
    {
        return Err(INVALID.into());
    }
    Ok(())
}
