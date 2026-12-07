use std::collections::HashMap;
use std::io;
use std::panic::{self, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::Semaphore;
use uuid::Uuid;

use crate::executor::{self, Output, QueryResult};
use crate::metastore::Metastore;
use crate::model::{Problem, QueryDefinition, QueryStatus};
use crate::planner;

pub struct Database {
    metastore: Metastore,
    queries: QueryRegistry,
    started_at: Instant,
    /// Queries waiting for a permit stay CREATED. The semaphore is fair, so they run in order.
    execution_permits: Arc<Semaphore>,
}

impl Database {
    pub fn open(data_dir: impl Into<PathBuf>, parallel_queries: usize) -> io::Result<Self> {
        Ok(Self {
            metastore: Metastore::open(data_dir)?,
            queries: QueryRegistry::default(),
            started_at: Instant::now(),
            execution_permits: Arc::new(Semaphore::new(parallel_queries.max(1))),
        })
    }

    /// At least 2, so that one long COPY can't block everything on a single CPU.
    pub fn default_parallel_queries() -> usize {
        std::thread::available_parallelism().map_or(2, |cpus| cpus.get().max(2))
    }

    pub fn metastore(&self) -> &Metastore {
        &self.metastore
    }

    pub fn queries(&self) -> &QueryRegistry {
        &self.queries
    }

    pub fn uptime(&self) -> Duration {
        self.started_at.elapsed()
    }

    /// Must be called inside a Tokio runtime.
    pub fn submit(
        self: &Arc<Self>,
        definition: QueryDefinition,
    ) -> Result<Arc<QueryRecord>, Vec<Problem>> {
        // only to return errors as 400 right away, the query is planned again when it runs
        planner::plan(&definition, &self.metastore)?;
        let record = self.queries.register(definition);
        let database = Arc::clone(self);
        let task_record = Arc::clone(&record);
        tokio::spawn(async move {
            let permit = Arc::clone(&database.execution_permits)
                .acquire_owned()
                .await
                .expect("the semaphore is never closed");
            tokio::task::spawn_blocking(move || {
                database.run(&task_record);
                drop(permit);
            });
        });
        Ok(record)
    }

    pub fn run(&self, record: &QueryRecord) {
        let outcome = panic::catch_unwind(AssertUnwindSafe(|| {
            record.set_status(QueryStatus::Planning);
            // the table may have been deleted since submission
            let plan = planner::plan(&record.definition, &self.metastore)?;
            record.set_status(QueryStatus::Running);
            executor::execute(plan, &self.metastore)
        }));
        let mut state = record.lock();
        match outcome {
            Ok(Ok(output)) => {
                state.status = QueryStatus::Completed;
                if let Output::Rows(result) = output {
                    state.result = ResultSlot::Available(Arc::new(result));
                }
            }
            Ok(Err(problems)) => {
                state.status = QueryStatus::Failed;
                state.problems = problems;
            }
            Err(_) => {
                state.status = QueryStatus::Failed;
                state.problems = vec![Problem::new("internal error while running the query")];
            }
        }
    }
}

#[derive(Default)]
pub struct QueryRegistry {
    inner: Mutex<RegistryInner>,
}

#[derive(Default)]
struct RegistryInner {
    order: Vec<Arc<QueryRecord>>,
    by_id: HashMap<String, Arc<QueryRecord>>,
}

impl QueryRegistry {
    pub fn register(&self, definition: QueryDefinition) -> Arc<QueryRecord> {
        let record = Arc::new(QueryRecord {
            id: Uuid::new_v4().to_string(),
            definition,
            state: Mutex::new(QueryState {
                status: QueryStatus::Created,
                result: ResultSlot::None,
                problems: Vec::new(),
            }),
        });
        let mut inner = self.lock();
        inner.order.push(Arc::clone(&record));
        inner.by_id.insert(record.id.clone(), Arc::clone(&record));
        record
    }

    pub fn list(&self) -> Vec<Arc<QueryRecord>> {
        self.lock().order.clone()
    }

    pub fn get(&self, id: &str) -> Option<Arc<QueryRecord>> {
        self.lock().by_id.get(id).cloned()
    }

    fn lock(&self) -> MutexGuard<'_, RegistryInner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

pub struct QueryRecord {
    pub id: String,
    pub definition: QueryDefinition,
    state: Mutex<QueryState>,
}

struct QueryState {
    status: QueryStatus,
    result: ResultSlot,
    problems: Vec<Problem>,
}

enum ResultSlot {
    None,
    Available(Arc<QueryResult>),
    Flushed,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ResultError {
    NotFinished,
    Failed,
    NoResult,
    Flushed,
}

impl std::fmt::Display for ResultError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NotFinished => "query has not finished yet",
            Self::Failed => "query failed, its errors are available at /error/{queryId}",
            Self::NoResult => "query does not produce a result",
            Self::Flushed => "result has already been flushed",
        })
    }
}

impl QueryRecord {
    pub fn status(&self) -> QueryStatus {
        self.lock().status
    }

    pub fn is_result_available(&self) -> bool {
        matches!(self.lock().result, ResultSlot::Available(_))
    }

    pub fn result(&self) -> Result<Arc<QueryResult>, ResultError> {
        let state = self.lock();
        match (&state.result, state.status) {
            (ResultSlot::Available(result), _) => Ok(Arc::clone(result)),
            (ResultSlot::Flushed, _) => Err(ResultError::Flushed),
            (ResultSlot::None, QueryStatus::Completed) => Err(ResultError::NoResult),
            (ResultSlot::None, QueryStatus::Failed) => Err(ResultError::Failed),
            (ResultSlot::None, _) => Err(ResultError::NotFinished),
        }
    }

    pub fn flush_result(&self) {
        let mut state = self.lock();
        if matches!(state.result, ResultSlot::Available(_)) {
            state.result = ResultSlot::Flushed;
        }
    }

    pub fn problems(&self) -> Option<Vec<Problem>> {
        let state = self.lock();
        (state.status == QueryStatus::Failed).then(|| state.problems.clone())
    }

    fn set_status(&self, status: QueryStatus) {
        self.lock().status = status;
    }

    fn lock(&self) -> MutexGuard<'_, QueryState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ColumnDef, ColumnType, SelectQuery};

    async fn wait_until_finished(record: &QueryRecord) -> QueryStatus {
        for _ in 0..500 {
            let status = record.status();
            if matches!(status, QueryStatus::Completed | QueryStatus::Failed) {
                return status;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("query {} did not finish", record.id);
    }

    #[tokio::test]
    async fn queries_wait_for_a_permit_and_are_planned_again() {
        let dir = std::env::temp_dir().join(format!("proj3-database-{}", Uuid::new_v4()));
        let database = Arc::new(Database::open(&dir, 1).unwrap());
        let column = ColumnDef {
            name: "n".into(),
            column_type: ColumnType::Int64,
        };
        let table_id = database
            .metastore()
            .create_table("t".into(), vec![column])
            .unwrap();
        let select = QueryDefinition::Select(SelectQuery::WholeTable {
            table_name: "t".into(),
        });

        // like a long query holding the only permit
        let busy = Arc::clone(&database.execution_permits)
            .acquire_owned()
            .await
            .unwrap();
        let waiting = [
            database.submit(select.clone()).unwrap(),
            database.submit(select.clone()).unwrap(),
        ];
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            waiting
                .iter()
                .all(|record| record.status() == QueryStatus::Created)
        );

        // valid when submitted, but the table is gone by the time they are planned
        database.metastore().delete_table(&table_id).unwrap();
        let Err(rejected) = database.submit(select) else {
            panic!("a query on a deleted table must be rejected");
        };
        assert_eq!(rejected[0].error, "table does not exist");
        drop(busy);
        for record in &waiting {
            assert_eq!(wait_until_finished(record).await, QueryStatus::Failed);
            assert_eq!(record.problems().unwrap()[0].error, "table does not exist");
        }
        assert_eq!(database.queries().list().len(), 2);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
