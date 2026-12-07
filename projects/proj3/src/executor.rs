use std::fs::File;
use std::io::{self, BufReader, BufWriter};

use proj2::{BATCH_SIZE, Batch, Column, ColumnData, FileReader, FileWriter, VarcharColumn};

use crate::csv::{CsvError, CsvReader, CsvRecord};
use crate::metastore::{Metastore, MetastoreError};
use crate::model::{ColumnDef, ColumnType, Problem};
use crate::planner::{CopyPlan, Plan, SelectPlan};

/// Batches keep every needed table column once, `positions` maps result columns to them.
#[derive(Debug)]
pub struct QueryResult {
    pub columns: Vec<ColumnDef>,
    pub batches: Vec<Batch>,
    pub positions: Vec<usize>,
}

impl QueryResult {
    pub fn row_count(&self) -> usize {
        self.batches.iter().map(Batch::row_count).sum()
    }
}

#[derive(Debug)]
pub enum Output {
    Done,
    Rows(QueryResult),
}

pub fn execute(plan: Plan, metastore: &Metastore) -> Result<Output, Vec<Problem>> {
    match plan {
        Plan::Select(plan) => execute_select(&plan).map(Output::Rows),
        Plan::Copy(plan) => execute_copy(&plan, metastore).map(|()| Output::Done),
    }
    .map_err(|problem| vec![problem])
}

fn execute_select(plan: &SelectPlan) -> Result<QueryResult, Problem> {
    let table = &plan.table;
    let fields: Vec<_> = table.columns.iter().map(ColumnDef::field).collect();
    let mut needed = plan.columns.clone();
    needed.sort_unstable();
    needed.dedup();
    let positions = plan
        .columns
        .iter()
        .map(|column| needed.binary_search(column).expect("column is in `needed`"))
        .collect();
    let mut row_budget = plan.limit.map_or(usize::MAX, |limit| {
        usize::try_from(limit).unwrap_or(usize::MAX)
    });

    let mut batches = Vec::new();
    for file in table.files() {
        if row_budget == 0 {
            break;
        }
        let context = || file.path().display().to_string();
        let read_error = |error: io::Error| {
            Problem::with_context(format!("cannot read table data: {error}"), context())
        };
        let mut reader =
            FileReader::new(BufReader::new(File::open(file.path()).map_err(read_error)?))
                .map_err(read_error)?;
        if reader.schema() != fields {
            return Err(Problem::with_context(
                "data file does not match the table schema",
                context(),
            ));
        }
        while row_budget > 0 {
            let Some(mut batch) = reader.next_batch().map_err(read_error)? else {
                break;
            };
            if needed.len() < fields.len() {
                batch = keep_columns(&batch, &needed);
            }
            if batch.row_count() > row_budget {
                batch = first_rows(&batch, row_budget);
            }
            row_budget -= batch.row_count();
            batches.push(batch);
        }
    }
    Ok(QueryResult {
        columns: plan
            .columns
            .iter()
            .map(|&index| table.columns[index].clone())
            .collect(),
        batches,
        positions,
    })
}

fn keep_columns(batch: &Batch, columns: &[usize]) -> Batch {
    let kept = columns
        .iter()
        .map(|&index| batch.columns()[index].clone())
        .collect();
    Batch::with_row_count(kept, batch.row_count()).expect("columns come from a valid batch")
}

fn first_rows(batch: &Batch, rows: usize) -> Batch {
    let columns = batch
        .columns()
        .iter()
        .map(|column| {
            let data = match &column.data {
                ColumnData::Int64(values) => ColumnData::Int64(values[..rows].to_vec()),
                ColumnData::Boolean(values) => ColumnData::Boolean(values[..rows].to_vec()),
                ColumnData::Varchar(values) => {
                    ColumnData::Varchar(values.iter().take(rows).collect())
                }
            };
            Column::new(&column.name, data)
        })
        .collect();
    Batch::with_row_count(columns, rows).expect("columns come from a valid batch")
}

/// The new file is added to the table only after the whole CSV is read, so COPY is all or nothing.
fn execute_copy(plan: &CopyPlan, metastore: &Metastore) -> Result<(), Problem> {
    let source = plan.source.display().to_string();
    let csv_file = File::open(&plan.source).map_err(|error| {
        Problem::with_context(format!("cannot open the CSV file: {error}"), &source)
    })?;
    let mut csv = CsvReader::new(BufReader::new(csv_file));
    let mut record = CsvRecord::new();
    let csv_error = |error: CsvError| Problem::with_context(error.to_string(), &source);
    let storage_error =
        |error: io::Error| Problem::new(format!("cannot write table data: {error}"));

    if plan.has_header {
        csv.read_record(&mut record).map_err(csv_error)?;
    }

    let (data_file, file) = metastore.new_data_file().map_err(storage_error)?;
    let fields: Vec<_> = plan.columns.iter().map(ColumnDef::field).collect();
    let mut writer = FileWriter::new(BufWriter::new(file), &fields).map_err(storage_error)?;
    let mut builder = BatchBuilder::new(&plan.columns);
    let mut rows = 0u64;

    while csv.read_record(&mut record).map_err(csv_error)? {
        let line = csv.record_line();
        let field_count_ok = if plan.exact_field_count {
            record.len() == plan.targets.len()
        } else {
            record.len() >= plan.targets.len()
        };
        if !field_count_ok {
            return Err(Problem::with_context(
                format!(
                    "CSV line {line}: expected {} fields, found {}",
                    plan.targets.len(),
                    record.len()
                ),
                &source,
            ));
        }
        for (value, target) in record.iter().zip(&plan.targets) {
            if let Some(column) = *target {
                builder.push(column, value).map_err(|message| {
                    Problem::with_context(format!("CSV line {line}: {message}"), &source)
                })?;
            }
        }
        builder.rows += 1;
        rows += 1;
        if builder.rows == BATCH_SIZE {
            writer.write_batch(&builder.take()).map_err(storage_error)?;
        }
    }
    if builder.rows > 0 {
        writer.write_batch(&builder.take()).map_err(storage_error)?;
    }
    let file = writer
        .finish()
        .and_then(|writer| writer.into_inner().map_err(io::IntoInnerError::into_error))
        .map_err(storage_error)?;
    file.sync_all().map_err(storage_error)?;
    drop(file);

    if rows == 0 {
        return Ok(());
    }
    metastore
        .append_files(&plan.table_id, vec![(data_file, rows)])
        .map_err(|error| match error {
            MetastoreError::TableNotFound => Problem::with_context(
                "table was deleted while the COPY was running",
                &plan.table_name,
            ),
            error => Problem::new(error.to_string()),
        })
}

enum ColumnBuilder {
    Int64(Vec<i64>),
    Varchar(VarcharColumn),
}

struct BatchBuilder<'a> {
    columns: &'a [ColumnDef],
    builders: Vec<ColumnBuilder>,
    rows: usize,
}

impl<'a> BatchBuilder<'a> {
    fn new(columns: &'a [ColumnDef]) -> Self {
        Self {
            columns,
            builders: columns.iter().map(|c| Self::empty(c.column_type)).collect(),
            rows: 0,
        }
    }

    fn empty(column_type: ColumnType) -> ColumnBuilder {
        match column_type {
            ColumnType::Int64 => ColumnBuilder::Int64(Vec::with_capacity(BATCH_SIZE)),
            ColumnType::Varchar => {
                ColumnBuilder::Varchar(VarcharColumn::with_capacity(BATCH_SIZE, 0))
            }
        }
    }

    fn push(&mut self, column: usize, value: &str) -> Result<(), String> {
        match &mut self.builders[column] {
            ColumnBuilder::Int64(values) => values.push(value.trim().parse().map_err(|_| {
                format!(
                    "value '{value}' of column '{}' is not a valid INT64",
                    self.columns[column].name
                )
            })?),
            ColumnBuilder::Varchar(values) => values.push(value),
        }
        Ok(())
    }

    fn take(&mut self) -> Batch {
        let columns = self
            .columns
            .iter()
            .zip(&mut self.builders)
            .map(|(def, builder)| {
                let data = match std::mem::replace(builder, Self::empty(def.column_type)) {
                    ColumnBuilder::Int64(values) => ColumnData::Int64(values),
                    ColumnBuilder::Varchar(values) => ColumnData::Varchar(values),
                };
                Column::new(&def.name, data)
            })
            .collect();
        self.rows = 0;
        Batch::new(columns).expect("every column gets one value per row")
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use proj2::CellRef;

    use super::*;
    use crate::model::{ColumnReference, CopyQuery, LimitClause, QueryDefinition, SelectQuery};
    use crate::planner;

    struct Fixture {
        dir: PathBuf,
        metastore: Metastore,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("proj3-exec-{}", uuid::Uuid::new_v4()));
            let metastore = Metastore::open(dir.join("db")).unwrap();
            let columns = vec![
                ColumnDef {
                    name: "id".into(),
                    column_type: ColumnType::Int64,
                },
                ColumnDef {
                    name: "name".into(),
                    column_type: ColumnType::Varchar,
                },
            ];
            metastore.create_table("t".into(), columns).unwrap();
            Self { dir, metastore }
        }

        fn run(&self, definition: QueryDefinition) -> Result<Output, Vec<Problem>> {
            execute(
                planner::plan(&definition, &self.metastore)?,
                &self.metastore,
            )
        }

        fn copy(&self, csv: &str, header: bool, mapping: Option<&[&str]>) -> Result<(), String> {
            let path = self.dir.join(format!("{}.csv", uuid::Uuid::new_v4()));
            fs::write(&path, csv).unwrap();
            self.run(QueryDefinition::Copy(CopyQuery {
                source_filepath: path.display().to_string(),
                destination_table_name: "t".into(),
                destination_columns: mapping.map(|m| m.iter().map(|s| s.to_string()).collect()),
                does_csv_contain_header: header,
            }))
            .map(|_| ())
            .map_err(|problems| problems[0].error.clone())
        }

        fn select_query(&self, query: SelectQuery) -> QueryResult {
            match self.run(QueryDefinition::Select(query)) {
                Ok(Output::Rows(result)) => result,
                other => panic!("SELECT should return rows, got {other:?}"),
            }
        }

        fn select(&self) -> Vec<(i64, String)> {
            let result = self.select_query(SelectQuery::WholeTable {
                table_name: "t".into(),
            });
            let mut rows = Vec::new();
            for batch in &result.batches {
                for row in 0..batch.row_count() {
                    let (Some(CellRef::Int64(id)), Some(CellRef::Varchar(name))) =
                        (batch.cell(0, row), batch.cell(1, row))
                    else {
                        panic!("unexpected cell types");
                    };
                    rows.push((id, name.to_owned()));
                }
            }
            rows
        }

        fn data_files(&self) -> usize {
            fs::read_dir(self.dir.join("db/files")).unwrap().count()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn copy_then_select_round_trip() {
        let fixture = Fixture::new();
        assert!(fixture.select().is_empty());
        fixture
            .copy(
                "id,name\n1,Ala\n-2,\"ma, \"\"kota\"\"\"\n 3 ,\n",
                true,
                None,
            )
            .unwrap();
        assert_eq!(
            fixture.select(),
            [
                (1, "Ala".into()),
                (-2, "ma, \"kota\"".into()),
                (3, String::new())
            ]
        );
        fixture.copy("4,x", false, None).unwrap();
        assert_eq!(fixture.select().len(), 4);
        assert_eq!(fixture.data_files(), 2);
    }

    #[test]
    fn copy_spanning_many_batches() {
        let fixture = Fixture::new();
        let rows = 3 * BATCH_SIZE + 5;
        let csv: String = (0..rows).map(|i| format!("{i},name {i}\n")).collect();
        fixture.copy(&csv, false, None).unwrap();
        let result = fixture.select();
        assert_eq!(result.len(), rows);
        assert_eq!(
            result[rows - 1],
            ((rows - 1) as i64, format!("name {}", rows - 1))
        );
        assert_eq!(
            fixture.metastore.table_by_name("t").unwrap().row_count(),
            rows as u64
        );
    }

    #[test]
    fn copy_with_mapping() {
        let fixture = Fixture::new();
        fixture
            .copy(
                "x,Ala,1,extra\ny,Ola,2,extra\n",
                false,
                Some(&["", "name", "id"]),
            )
            .unwrap();
        assert_eq!(fixture.select(), [(1, "Ala".into()), (2, "Ola".into())]);
    }

    #[test]
    fn failed_copy_leaves_no_data() {
        let fixture = Fixture::new();
        fixture.copy("1,a\n", false, None).unwrap();

        let error = fixture.copy("2,b\nthree,c\n", false, None).unwrap_err();
        assert_eq!(
            error,
            "CSV line 2: value 'three' of column 'id' is not a valid INT64"
        );
        let error = fixture.copy("2,b\n3\n", false, None).unwrap_err();
        assert_eq!(error, "CSV line 2: expected 2 fields, found 1");
        let error = fixture.copy("2,\"b\n", false, None).unwrap_err();
        assert_eq!(error, "CSV line 1: unterminated quoted field");
        let error = fixture
            .run(QueryDefinition::Copy(CopyQuery {
                source_filepath: "/nonexistent/file.csv".into(),
                destination_table_name: "t".into(),
                destination_columns: None,
                does_csv_contain_header: false,
            }))
            .unwrap_err();
        assert!(error[0].error.starts_with("cannot open the CSV file"));

        assert_eq!(fixture.select(), [(1, "a".into())]);
        assert_eq!(fixture.data_files(), 1);
    }

    fn result_column(result: &QueryResult, column: usize) -> Vec<String> {
        let position = result.positions[column];
        result
            .batches
            .iter()
            .flat_map(|batch| {
                (0..batch.row_count()).map(move |row| match batch.cell(position, row) {
                    Some(CellRef::Int64(value)) => value.to_string(),
                    Some(CellRef::Varchar(value)) => value.to_owned(),
                    other => panic!("unexpected cell {other:?}"),
                })
            })
            .collect()
    }

    #[test]
    fn select_projects_columns_and_stops_at_the_limit() {
        let fixture = Fixture::new();
        let rows = BATCH_SIZE + 10;
        for file in 0..3 {
            let csv: String = (0..rows)
                .map(|row| format!("{},n{row}\n", file * rows + row))
                .collect();
            fixture.copy(&csv, false, None).unwrap();
        }
        let select = |columns: &[&str], limit: Option<u64>| {
            fixture.select_query(SelectQuery::Columns {
                column_clauses: columns
                    .iter()
                    .map(|&name| ColumnReference {
                        table_name: "t".into(),
                        column_name: Some(name.into()),
                    })
                    .collect(),
                limit_clause: limit.map(|limit| LimitClause { limit }),
            })
        };

        let result = select(&["name", "id", "name"], Some(rows as u64 + 3));
        assert_eq!(result.row_count(), rows + 3);
        assert_eq!(result.positions, [1, 0, 1]);
        assert!(
            result
                .batches
                .iter()
                .all(|batch| batch.columns().len() == 2)
        );
        let names = result_column(&result, 0);
        assert_eq!(names, result_column(&result, 2));
        assert_eq!(names[rows + 2], "n2");
        assert_eq!(result_column(&result, 1)[rows + 2], (rows + 2).to_string());

        let result = select(&["name"], None);
        assert_eq!(result.row_count(), 3 * rows);
        assert_eq!(result.batches[0].schema()[0].name, "name");
        assert_eq!(select(&["id"], Some(0)).row_count(), 0);
        assert_eq!(select(&["id"], Some(u64::MAX)).row_count(), 3 * rows);
    }

    #[test]
    fn empty_copy_adds_no_file() {
        let fixture = Fixture::new();
        fixture.copy("id,name\n", true, None).unwrap();
        fixture.copy("", true, None).unwrap();
        assert!(fixture.select().is_empty());
        assert_eq!(fixture.data_files(), 0);
    }
}
