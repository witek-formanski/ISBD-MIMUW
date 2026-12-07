use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use crate::metastore::{Metastore, Table};
use crate::model::{ColumnDef, ColumnReference, CopyQuery, Problem, QueryDefinition, SelectQuery};

#[derive(Debug)]
pub enum Plan {
    Select(SelectPlan),
    Copy(CopyPlan),
}

#[derive(Debug)]
pub struct SelectPlan {
    pub table: Arc<Table>,
    /// Table column for each result column, can repeat.
    pub columns: Vec<usize>,
    pub limit: Option<u64>,
}

#[derive(Debug)]
pub struct CopyPlan {
    pub source: PathBuf,
    pub has_header: bool,
    pub table_id: String,
    pub table_name: String,
    pub columns: Vec<ColumnDef>,
    /// Target table column for each CSV column, `None` skips it.
    pub targets: Vec<Option<usize>>,
    /// If false, records may have more fields than `targets` and the rest is ignored.
    pub exact_field_count: bool,
}

pub fn plan(definition: &QueryDefinition, metastore: &Metastore) -> Result<Plan, Vec<Problem>> {
    match definition {
        QueryDefinition::Select(query) => plan_select(query, metastore).map(Plan::Select),
        QueryDefinition::Copy(query) => plan_copy(query, metastore).map(Plan::Copy),
    }
}

fn plan_select(query: &SelectQuery, metastore: &Metastore) -> Result<SelectPlan, Vec<Problem>> {
    match query {
        SelectQuery::WholeTable { table_name } => {
            let table = find_table(metastore, table_name)?;
            Ok(SelectPlan {
                columns: (0..table.columns.len()).collect(),
                table,
                limit: None,
            })
        }
        SelectQuery::Columns {
            column_clauses,
            limit_clause,
        } => {
            let (table, columns) = resolve_column_clauses(column_clauses, metastore)?;
            Ok(SelectPlan {
                table,
                columns,
                limit: limit_clause.map(|clause| clause.limit),
            })
        }
    }
}

fn resolve_column_clauses(
    clauses: &[ColumnReference],
    metastore: &Metastore,
) -> Result<(Arc<Table>, Vec<usize>), Vec<Problem>> {
    let Some(first) = clauses.first() else {
        return Err(vec![Problem::with_context(
            "SELECT needs at least one column",
            "columnClauses",
        )]);
    };
    let mut problems = Vec::new();
    let mut same_table = Vec::with_capacity(clauses.len());
    for clause in clauses {
        if clause.table_name == first.table_name {
            same_table.push(clause);
        } else {
            problems.push(Problem::with_context(
                format!(
                    "a SELECT reads one table, but columns come from '{}' and '{}'",
                    first.table_name, clause.table_name
                ),
                &clause.table_name,
            ));
        }
    }
    let table = match metastore.table_by_name(&first.table_name) {
        Some(table) => table,
        None => {
            problems.push(Problem::with_context(
                "table does not exist",
                &first.table_name,
            ));
            return Err(problems);
        }
    };
    let mut columns = Vec::with_capacity(clauses.len());
    for clause in same_table {
        let Some(name) = &clause.column_name else {
            columns.extend(0..table.columns.len());
            continue;
        };
        match table.columns.iter().position(|column| column.name == *name) {
            Some(index) => columns.push(index),
            None => problems.push(Problem::with_context(
                format!("table '{}' has no such column", table.name),
                name,
            )),
        }
    }
    if problems.is_empty() {
        Ok((table, columns))
    } else {
        Err(problems)
    }
}

fn plan_copy(query: &CopyQuery, metastore: &Metastore) -> Result<CopyPlan, Vec<Problem>> {
    let table = find_table(metastore, &query.destination_table_name)?;
    let (targets, exact_field_count) = match query.destination_columns.as_deref() {
        None | Some([]) => ((0..table.columns.len()).map(Some).collect(), true),
        Some(names) => (map_columns(&table, names)?, false),
    };
    Ok(CopyPlan {
        source: PathBuf::from(&query.source_filepath),
        has_header: query.does_csv_contain_header,
        table_id: table.id.clone(),
        table_name: table.name.clone(),
        columns: table.columns.clone(),
        targets,
        exact_field_count,
    })
}

fn find_table(metastore: &Metastore, name: &str) -> Result<Arc<Table>, Vec<Problem>> {
    metastore
        .table_by_name(name)
        .ok_or_else(|| vec![Problem::with_context("table does not exist", name)])
}

/// An empty name skips the CSV column. Every table column needs exactly one source, as there
/// are no NULLs or default values.
fn map_columns(table: &Table, names: &[String]) -> Result<Vec<Option<usize>>, Vec<Problem>> {
    let positions: HashMap<&str, usize> = table
        .columns
        .iter()
        .enumerate()
        .map(|(index, column)| (column.name.as_str(), index))
        .collect();
    let mut problems = Vec::new();
    let mut used = vec![false; table.columns.len()];
    let mut targets = Vec::with_capacity(names.len());
    for name in names {
        if name.is_empty() {
            targets.push(None);
            continue;
        }
        match positions.get(name.as_str()) {
            Some(&index) if used[index] => problems.push(Problem::with_context(
                "column is listed more than once in destinationColumns",
                name,
            )),
            Some(&index) => {
                used[index] = true;
                targets.push(Some(index));
            }
            None => problems.push(Problem::with_context(
                format!("table '{}' has no such column", table.name),
                name,
            )),
        }
    }
    for (column, used) in table.columns.iter().zip(used) {
        if !used {
            problems.push(Problem::with_context(
                "destinationColumns does not give a source for this table column",
                &column.name,
            ));
        }
    }
    if problems.is_empty() {
        Ok(targets)
    } else {
        Err(problems)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ColumnType;

    fn metastore() -> (Metastore, PathBuf) {
        let dir = std::env::temp_dir().join(format!("proj3-planner-{}", uuid::Uuid::new_v4()));
        let metastore = Metastore::open(&dir).unwrap();
        let columns = ["id", "age", "name"]
            .into_iter()
            .map(|name| ColumnDef {
                name: name.into(),
                column_type: if name == "name" {
                    ColumnType::Varchar
                } else {
                    ColumnType::Int64
                },
            })
            .collect();
        metastore.create_table("people".into(), columns).unwrap();
        (metastore, dir)
    }

    fn copy(columns: Option<&[&str]>) -> QueryDefinition {
        QueryDefinition::Copy(CopyQuery {
            source_filepath: "/data/people.csv".into(),
            destination_table_name: "people".into(),
            destination_columns: columns.map(|c| c.iter().map(|s| s.to_string()).collect()),
            does_csv_contain_header: true,
        })
    }

    #[test]
    fn copy_without_mapping_is_positional() {
        let (metastore, dir) = metastore();
        let Plan::Copy(plan) = plan(&copy(None), &metastore).unwrap() else {
            panic!("expected COPY plan");
        };
        assert_eq!(plan.targets, [Some(0), Some(1), Some(2)]);
        assert!(plan.exact_field_count);
        assert!(plan.has_header);
        assert_eq!(plan.table_name, "people");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn copy_mapping_reorders_and_skips_columns() {
        let (metastore, dir) = metastore();
        let mapping = ["name", "", "id", "age"];
        let Plan::Copy(plan) = plan(&copy(Some(&mapping)), &metastore).unwrap() else {
            panic!("expected COPY plan");
        };
        assert_eq!(plan.targets, [Some(2), None, Some(0), Some(1)]);
        assert!(!plan.exact_field_count);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn copy_mapping_errors_are_collected() {
        let (metastore, dir) = metastore();
        let problems = plan(&copy(Some(&["id", "id", "nope"])), &metastore).unwrap_err();
        let contexts: Vec<_> = problems.iter().filter_map(|p| p.context.clone()).collect();
        assert_eq!(contexts, ["id", "nope", "age", "name"]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn whole_table(name: &str) -> QueryDefinition {
        QueryDefinition::Select(SelectQuery::WholeTable {
            table_name: name.into(),
        })
    }

    // empty column name = no columnName
    fn columns(clauses: &[(&str, &str)], limit: Option<u64>) -> QueryDefinition {
        QueryDefinition::Select(SelectQuery::Columns {
            column_clauses: clauses
                .iter()
                .map(|&(table, column)| ColumnReference {
                    table_name: table.into(),
                    column_name: (!column.is_empty()).then(|| column.into()),
                })
                .collect(),
            limit_clause: limit.map(|limit| crate::model::LimitClause { limit }),
        })
    }

    fn select_plan(definition: &QueryDefinition, metastore: &Metastore) -> SelectPlan {
        match plan(definition, metastore) {
            Ok(Plan::Select(plan)) => plan,
            other => panic!("expected a SELECT plan, got {other:?}"),
        }
    }

    #[test]
    fn unknown_tables_fail_planning() {
        let (metastore, dir) = metastore();
        let missing = [Problem::with_context("table does not exist", "missing")];
        assert_eq!(
            plan(&whole_table("missing"), &metastore).unwrap_err(),
            missing
        );
        assert_eq!(
            plan(&columns(&[("missing", "id")], None), &metastore).unwrap_err(),
            missing
        );
        assert!(plan(&whole_table("people"), &metastore).is_ok());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn select_forms_resolve_columns() {
        let (metastore, dir) = metastore();
        let plan = select_plan(&whole_table("people"), &metastore);
        assert_eq!(plan.columns, [0, 1, 2]);
        assert_eq!(plan.limit, None);

        let definition = columns(
            &[("people", "name"), ("people", "id"), ("people", "name")],
            Some(5),
        );
        let plan = select_plan(&definition, &metastore);
        assert_eq!(plan.columns, [2, 0, 2]);
        assert_eq!(plan.limit, Some(5));

        let plan = select_plan(
            &columns(&[("people", "age"), ("people", "")], None),
            &metastore,
        );
        assert_eq!(plan.columns, [1, 0, 1, 2]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn column_clause_errors_are_collected() {
        let (metastore, dir) = metastore();
        let definition = columns(
            &[
                ("people", "id"),
                ("people", "nope"),
                ("other", "id"),
                ("people", "x"),
            ],
            None,
        );
        let problems = plan(&definition, &metastore).unwrap_err();
        let contexts: Vec<_> = problems.iter().filter_map(|p| p.context.clone()).collect();
        assert_eq!(contexts, ["other", "nope", "x"]);
        assert_eq!(
            plan(&columns(&[], None), &metastore).unwrap_err()[0].error,
            "SELECT needs at least one column"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}
