use anyhow::Result;
use arrow::array::StringArray;
use arrow::datatypes::{DataType, Field, Schema};
use arrow::record_batch::RecordBatch;
use parquet::arrow::ArrowWriter;
use std::path::Path;
use std::sync::Arc;

pub fn write_edge_parquet(path: &Path, pairs: &[(&str, &str)]) -> Result<()> {
    let schema = Arc::new(Schema::new(vec![
        Field::new("from", DataType::Utf8, false),
        Field::new("to", DataType::Utf8, false),
    ]));

    let from_arr = StringArray::from(pairs.iter().map(|(a, _)| *a).collect::<Vec<_>>());
    let to_arr = StringArray::from(pairs.iter().map(|(_, b)| *b).collect::<Vec<_>>());
    let batch = RecordBatch::try_new(schema.clone(), vec![Arc::new(from_arr), Arc::new(to_arr)])?;

    let file = std::fs::File::create(path)?;
    let mut writer = ArrowWriter::try_new(file, schema, None)?;
    writer.write(&batch)?;
    writer.close()?;
    Ok(())
}

/// [`write_edge_parquet`] with a third column, `views`, the same on every row: the file of
/// a load into a rel table of the code graph (`COPY T (views) FROM ...`).
pub fn write_scoped_edge_parquet(path: &Path, pairs: &[(&str, &str)], views: i64) -> Result<()> {
    let schema = Arc::new(Schema::new(vec![
        Field::new("from", DataType::Utf8, false),
        Field::new("to", DataType::Utf8, false),
        Field::new("views", DataType::Int64, false),
    ]));

    let from_arr = StringArray::from(pairs.iter().map(|(a, _)| *a).collect::<Vec<_>>());
    let to_arr = StringArray::from(pairs.iter().map(|(_, b)| *b).collect::<Vec<_>>());
    let views_arr = arrow::array::Int64Array::from(vec![views; pairs.len()]);
    let batch = RecordBatch::try_new(
        schema.clone(),
        vec![Arc::new(from_arr), Arc::new(to_arr), Arc::new(views_arr)],
    )?;

    let file = std::fs::File::create(path)?;
    let mut writer = ArrowWriter::try_new(file, schema, None)?;
    writer.write(&batch)?;
    writer.close()?;
    Ok(())
}

pub fn write_node_parquet(
    path: &Path,
    fields: &[(&str, DataType)],
    columns: Vec<Arc<dyn arrow::array::Array>>,
) -> Result<()> {
    write_batches(path, fields, std::iter::once(columns))
}

/// Rows turned into columns at a time by [`write_rows_parquet`].
const ROWS_PER_BATCH: usize = 64 * 1024;

/// [`write_node_parquet`] for a table of every symbol of a project: `columns` is asked for
/// [`ROWS_PER_BATCH`] rows at a time, so the columns of the whole table are never in
/// memory beside the rows they are made from. The file holds the same rows in the same
/// order.
pub fn write_rows_parquet<R>(
    path: &Path,
    fields: &[(&str, DataType)],
    rows: &[R],
    columns: impl Fn(&[R]) -> Vec<Arc<dyn arrow::array::Array>>,
) -> Result<()> {
    write_batches(path, fields, rows.chunks(ROWS_PER_BATCH).map(columns))
}

fn write_batches(
    path: &Path,
    fields: &[(&str, DataType)],
    batches: impl Iterator<Item = Vec<Arc<dyn arrow::array::Array>>>,
) -> Result<()> {
    let schema = Arc::new(Schema::new(
        fields
            .iter()
            .map(|(name, dtype)| Field::new(*name, dtype.clone(), true))
            .collect::<Vec<_>>(),
    ));

    let file = std::fs::File::create(path)?;
    let mut writer = ArrowWriter::try_new(file, schema.clone(), None)?;
    for columns in batches {
        writer.write(&RecordBatch::try_new(schema.clone(), columns)?)?;
    }
    writer.close()?;
    Ok(())
}
