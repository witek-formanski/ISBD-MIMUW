use std::collections::HashSet;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use proj2::ColumnData;
use serde::de::DeserializeOwned;
use serde::ser::{SerializeMap, SerializeSeq};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Map, Value};

use crate::database::{Database, QueryRecord};
use crate::executor::QueryResult;
use crate::metastore::MetastoreError;
use crate::model::{
    ColumnDef, ColumnReference, ColumnType, CopyQuery, LimitClause, Problem, QueryDefinition,
    QueryStatus, SelectQuery,
};

// PIT picks its tests by this version, v2 tests already need WHERE, ORDER BY and functions.
pub const INTERFACE_VERSION: &str = "1.0.1";
pub const AUTHOR: &str = "Witold Formański";

type Db = State<Arc<Database>>;

pub fn router(database: Arc<Database>) -> Router {
    Router::new()
        .route("/tables", get(get_tables))
        .route("/table", put(create_table))
        .route("/table/{table_id}", get(get_table).delete(delete_table))
        .route("/queries", get(get_queries))
        .route("/query", post(submit_query))
        .route("/query/{query_id}", get(get_query))
        .route("/result/{query_id}", get(get_result))
        .route("/error/{query_id}", get(get_error))
        .route("/system/info", get(system_info))
        .fallback(|| async { ApiError::NotFound("no such endpoint".into()) })
        .with_state(database)
}

pub enum ApiError {
    NotFound(String),
    BadRequest(String),
    Problems(Vec<Problem>),
    Internal(String),
}

#[derive(Serialize)]
struct Message {
    message: String,
}

#[derive(Serialize)]
struct Problems {
    problems: Vec<Problem>,
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        match self {
            Self::NotFound(message) => {
                (StatusCode::NOT_FOUND, Json(Message { message })).into_response()
            }
            Self::BadRequest(message) => {
                (StatusCode::BAD_REQUEST, Json(Message { message })).into_response()
            }
            Self::Problems(problems) => {
                (StatusCode::BAD_REQUEST, Json(Problems { problems })).into_response()
            }
            Self::Internal(message) => {
                (StatusCode::INTERNAL_SERVER_ERROR, Json(Message { message })).into_response()
            }
        }
    }
}

impl From<Vec<Problem>> for ApiError {
    fn from(problems: Vec<Problem>) -> Self {
        Self::Problems(problems)
    }
}

fn parse_body<T: DeserializeOwned>(body: &[u8]) -> Result<T, Vec<Problem>> {
    serde_json::from_slice(body)
        .map_err(|error| vec![Problem::new(format!("invalid request body: {error}"))])
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, ApiError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| ApiError::Internal("internal error".into()))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ShallowTable {
    table_id: String,
    name: String,
}

#[derive(Serialize)]
struct TableSchema {
    name: String,
    columns: Vec<ColumnDef>,
}

async fn get_tables(State(db): Db) -> Json<Vec<ShallowTable>> {
    Json(
        db.metastore()
            .tables()
            .iter()
            .map(|table| ShallowTable {
                table_id: table.id.clone(),
                name: table.name.clone(),
            })
            .collect(),
    )
}

async fn get_table(
    State(db): Db,
    Path(table_id): Path<String>,
) -> Result<Json<TableSchema>, ApiError> {
    let table = db
        .metastore()
        .table(&table_id)
        .ok_or_else(table_not_found)?;
    Ok(Json(TableSchema {
        name: table.name.clone(),
        columns: table.columns.clone(),
    }))
}

#[derive(Deserialize)]
struct CreateTableRequest {
    name: Option<String>,
    columns: Option<Vec<CreateColumnRequest>>,
}

#[derive(Deserialize)]
struct CreateColumnRequest {
    name: Option<String>,
    #[serde(rename = "type")]
    column_type: Option<String>,
}

async fn create_table(State(db): Db, body: Bytes) -> Result<Json<String>, ApiError> {
    let (name, columns) = validate_table_schema(parse_body(&body)?)?;
    let result = blocking(move || db.metastore().create_table(name, columns)).await?;
    match result {
        Ok(id) => Ok(Json(id)),
        Err(error @ MetastoreError::TableExists(_)) => {
            Err(vec![Problem::with_context(error.to_string(), "name")].into())
        }
        Err(error) => Err(ApiError::Internal(error.to_string())),
    }
}

fn validate_table_schema(
    request: CreateTableRequest,
) -> Result<(String, Vec<ColumnDef>), Vec<Problem>> {
    let mut problems = Vec::new();
    let name = request.name.unwrap_or_default();
    if name.is_empty() {
        problems.push(Problem::with_context(
            "table name must not be empty",
            "name",
        ));
    }
    let requested = request.columns.unwrap_or_default();
    if requested.is_empty() {
        problems.push(Problem::with_context(
            "table must have at least one column",
            "columns",
        ));
    }
    let mut names = HashSet::new();
    let mut columns = Vec::with_capacity(requested.len());
    for (index, column) in requested.into_iter().enumerate() {
        let context = format!("columns[{index}]");
        let name = column.name.unwrap_or_default();
        if name.is_empty() {
            problems.push(Problem::with_context(
                "column name must not be empty",
                &context,
            ));
        } else if !names.insert(name.clone()) {
            problems.push(Problem::with_context(
                format!("duplicate column name '{name}'"),
                &context,
            ));
        }
        match column
            .column_type
            .as_deref()
            .map(|t| (t, ColumnType::parse(t)))
        {
            Some((_, Some(column_type))) => columns.push(ColumnDef { name, column_type }),
            Some((other, None)) => problems.push(Problem::with_context(
                format!("unknown column type '{other}', expected INT64 or VARCHAR"),
                &context,
            )),
            None => problems.push(Problem::with_context("column type is missing", &context)),
        }
    }
    if problems.is_empty() {
        Ok((name, columns))
    } else {
        Err(problems)
    }
}

async fn delete_table(State(db): Db, Path(table_id): Path<String>) -> Result<StatusCode, ApiError> {
    match blocking(move || db.metastore().delete_table(&table_id)).await? {
        Ok(()) => Ok(StatusCode::OK),
        Err(MetastoreError::TableNotFound) => Err(table_not_found()),
        Err(error) => Err(ApiError::Internal(error.to_string())),
    }
}

fn table_not_found() -> ApiError {
    ApiError::NotFound("table not found".into())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ShallowQuery {
    query_id: String,
    status: QueryStatus,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct QueryDetails<'a> {
    query_id: &'a str,
    status: QueryStatus,
    is_result_available: bool,
    query_definition: &'a QueryDefinition,
}

async fn get_queries(State(db): Db) -> Json<Vec<ShallowQuery>> {
    Json(
        db.queries()
            .list()
            .iter()
            .map(|query| ShallowQuery {
                query_id: query.id.clone(),
                status: query.status(),
            })
            .collect(),
    )
}

async fn get_query(State(db): Db, Path(query_id): Path<String>) -> Result<Response, ApiError> {
    let query = find_query(&db, &query_id)?;
    Ok(Json(QueryDetails {
        query_id: &query.id,
        status: query.status(),
        is_result_available: query.is_result_available(),
        query_definition: &query.definition,
    })
    .into_response())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExecuteQueryRequest {
    query_definition: Option<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TableSelectRequest {
    table_name: Option<String>,
}

// Clauses stay raw JSON, so every one of them can be checked and reported separately.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ColumnSelectRequest {
    column_clauses: Option<Vec<Value>>,
    where_clause: Option<Value>,
    order_by_clause: Option<Value>,
    limit_clause: Option<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ColumnReferenceRequest {
    table_name: Option<String>,
    column_name: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LimitRequest {
    limit: Option<i64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CopyQueryRequest {
    source_filepath: Option<String>,
    destination_table_name: Option<String>,
    destination_columns: Option<Vec<String>>,
    does_csv_contain_header: Option<bool>,
}

async fn submit_query(State(db): Db, body: Bytes) -> Result<Json<String>, ApiError> {
    let request: ExecuteQueryRequest = parse_body(&body)?;
    let definition = parse_query_definition(request.query_definition)?;
    Ok(Json(db.submit(definition)?.id.clone()))
}

const SELECT_KEYS: [&str; 5] = [
    "tableName",
    "columnClauses",
    "whereClause",
    "orderByClause",
    "limitClause",
];
const COPY_KEYS: [&str; 4] = [
    "sourceFilepath",
    "destinationTableName",
    "destinationColumns",
    "doesCsvContainHeader",
];

// `oneOf` without a discriminator, so the variant is picked by its keys.
fn parse_query_definition(value: Option<Value>) -> Result<QueryDefinition, Vec<Problem>> {
    let problem = |message: &str| vec![Problem::with_context(message, "queryDefinition")];
    let Some(Value::Object(object)) = value else {
        return Err(problem("queryDefinition must be an object"));
    };
    let has_any = |keys: &[&str]| keys.iter().any(|key| object.contains_key(*key));
    match (has_any(&SELECT_KEYS), has_any(&COPY_KEYS)) {
        (true, false) => parse_select(object).map(QueryDefinition::Select),
        (false, true) => parse_copy(object).map(QueryDefinition::Copy),
        (true, true) => Err(problem(
            "queryDefinition mixes fields of SelectQuery and CopyQuery",
        )),
        (false, false) => Err(problem(
            "queryDefinition must be a SelectQuery (columnClauses, or tableName in version 1 \
             of the interface) or a CopyQuery (sourceFilepath, destinationTableName)",
        )),
    }
}

fn parse_select(object: Map<String, Value>) -> Result<SelectQuery, Vec<Problem>> {
    if object.contains_key("tableName") {
        if object.len() > 1 {
            return Err(vec![Problem::with_context(
                "tableName (version 1 of the interface) cannot be combined with columnClauses \
                 or other clauses",
                "queryDefinition",
            )]);
        }
        let request: TableSelectRequest = parse_definition(object)?;
        let table_name = required(request.table_name, "tableName")?;
        return Ok(SelectQuery::WholeTable { table_name });
    }

    let request: ColumnSelectRequest = parse_definition(object)?;
    let mut problems = Vec::new();
    for (clause, value, name) in [
        ("whereClause", request.where_clause, "WHERE"),
        ("orderByClause", request.order_by_clause, "ORDER BY"),
    ] {
        if !is_absent(value.as_ref()) {
            problems.push(Problem::with_context(
                format!(
                    "{name} is not supported: project 3 implements only column references and LIMIT"
                ),
                format!("queryDefinition.{clause}"),
            ));
        }
    }
    let clauses = request.column_clauses.unwrap_or_default();
    if clauses.is_empty() {
        problems.push(Problem::with_context(
            "columnClauses must contain at least one column",
            "queryDefinition.columnClauses",
        ));
    }
    let mut column_clauses = Vec::with_capacity(clauses.len());
    for (index, clause) in clauses.into_iter().enumerate() {
        match parse_column_reference(clause, index) {
            Ok(reference) => column_clauses.push(reference),
            Err(problem) => problems.push(problem),
        }
    }
    let limit_clause = match request.limit_clause {
        Some(value) if !value.is_null() => match parse_limit(value) {
            Ok(limit) => Some(limit),
            Err(problem) => {
                problems.push(problem);
                None
            }
        },
        _ => None,
    };
    if problems.is_empty() {
        Ok(SelectQuery::Columns {
            column_clauses,
            limit_clause,
        })
    } else {
        Err(problems)
    }
}

fn is_absent(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => true,
        Some(Value::Array(items)) => items.is_empty(),
        Some(_) => false,
    }
}

// A column reference is the only `ColumnExpression` variant with no other keys.
fn parse_column_reference(value: Value, index: usize) -> Result<ColumnReference, Problem> {
    let context = format!("queryDefinition.columnClauses[{index}]");
    let is_reference = value.as_object().is_some_and(|fields| {
        fields
            .keys()
            .all(|key| key == "tableName" || key == "columnName")
    });
    if !is_reference {
        return Err(Problem::with_context(
            "only column references ({tableName, columnName}) are supported; literals, \
             functions and operators are not part of project 3",
            context,
        ));
    }
    let request: ColumnReferenceRequest = serde_json::from_value(value).map_err(|error| {
        Problem::with_context(format!("invalid column reference: {error}"), &context)
    })?;
    let table_name = match request.table_name {
        Some(name) if !name.is_empty() => name,
        _ => {
            return Err(Problem::with_context(
                "tableName is required and must not be empty",
                format!("{context}.tableName"),
            ));
        }
    };
    if request.column_name.as_deref() == Some("") {
        return Err(Problem::with_context(
            "columnName must not be empty; leave it out to select all columns of the table",
            format!("{context}.columnName"),
        ));
    }
    Ok(ColumnReference {
        table_name,
        column_name: request.column_name,
    })
}

fn parse_limit(value: Value) -> Result<LimitClause, Problem> {
    let context = "queryDefinition.limitClause";
    let request: LimitRequest = serde_json::from_value(value)
        .map_err(|error| Problem::with_context(format!("invalid limitClause: {error}"), context))?;
    match request.limit.map(u64::try_from) {
        Some(Ok(limit)) => Ok(LimitClause { limit }),
        Some(Err(_)) => Err(Problem::with_context(
            "limit must not be negative",
            format!("{context}.limit"),
        )),
        None => Err(Problem::with_context(
            "limit is required",
            format!("{context}.limit"),
        )),
    }
}

fn parse_copy(object: Map<String, Value>) -> Result<CopyQuery, Vec<Problem>> {
    let request: CopyQueryRequest = parse_definition(object)?;
    let source = required(request.source_filepath, "sourceFilepath");
    let table = required(request.destination_table_name, "destinationTableName");
    match (source, table) {
        (Ok(source_filepath), Ok(destination_table_name)) => Ok(CopyQuery {
            source_filepath,
            destination_table_name,
            destination_columns: request.destination_columns,
            does_csv_contain_header: request.does_csv_contain_header.unwrap_or(false),
        }),
        (source, table) => Err([source.err(), table.err()]
            .into_iter()
            .flatten()
            .flatten()
            .collect()),
    }
}

fn parse_definition<T: DeserializeOwned>(object: Map<String, Value>) -> Result<T, Vec<Problem>> {
    serde_json::from_value(Value::Object(object)).map_err(|error| {
        vec![Problem::with_context(
            format!("invalid query definition: {error}"),
            "queryDefinition",
        )]
    })
}

fn required(value: Option<String>, field: &str) -> Result<String, Vec<Problem>> {
    match value {
        Some(value) if !value.is_empty() => Ok(value),
        _ => Err(vec![Problem::with_context(
            format!("{field} is required and must not be empty"),
            format!("queryDefinition.{field}"),
        )]),
    }
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GetQueryResultRequest {
    row_limit: Option<i64>,
    flush_result: Option<bool>,
}

async fn get_result(
    State(db): Db,
    Path(query_id): Path<String>,
    body: Bytes,
) -> Result<Response, ApiError> {
    let query = find_query(&db, &query_id)?;
    let request: GetQueryResultRequest = if body.iter().all(u8::is_ascii_whitespace) {
        GetQueryResultRequest::default()
    } else {
        serde_json::from_slice(&body)
            .map_err(|error| ApiError::BadRequest(format!("invalid request body: {error}")))?
    };
    let limit = match request.row_limit {
        Some(limit) if limit < 0 => {
            return Err(ApiError::BadRequest("rowLimit must not be negative".into()));
        }
        Some(limit) => usize::try_from(limit).unwrap_or(usize::MAX),
        None => usize::MAX,
    };
    let result = query
        .result()
        .map_err(|error| ApiError::BadRequest(error.to_string()))?;
    if request.flush_result == Some(true) {
        query.flush_result();
    }
    let body = blocking(move || {
        serde_json::to_vec(&ResultBody {
            result: &result,
            limit,
        })
    })
    .await?
    .map_err(|error| ApiError::Internal(error.to_string()))?;
    Ok(([(header::CONTENT_TYPE, "application/json")], body).into_response())
}

async fn get_error(State(db): Db, Path(query_id): Path<String>) -> Result<Response, ApiError> {
    let query = find_query(&db, &query_id)?;
    match query.problems() {
        Some(problems) => Ok(Json(Problems { problems }).into_response()),
        None => Err(ApiError::BadRequest("query has not failed".into())),
    }
}

fn find_query(db: &Database, query_id: &str) -> Result<Arc<QueryRecord>, ApiError> {
    db.queries()
        .get(query_id)
        .ok_or_else(|| ApiError::NotFound("query not found".into()))
}

/// Serialized straight from the batches, as a single `QueryResult` element.
struct ResultBody<'a> {
    result: &'a QueryResult,
    limit: usize,
}

impl Serialize for ResultBody<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(1))?;
        seq.serialize_element(&ResultChunk(self))?;
        seq.end()
    }
}

struct ResultChunk<'a>(&'a ResultBody<'a>);

impl Serialize for ResultChunk<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let body = self.0;
        let columns: Vec<_> = (0..body.result.columns.len())
            .map(|column| ResultColumn { body, column })
            .collect();
        let mut map = serializer.serialize_map(Some(2))?;
        map.serialize_entry("rowCount", &body.result.row_count().min(body.limit))?;
        map.serialize_entry("columns", &columns)?;
        map.end()
    }
}

struct ResultColumn<'a> {
    body: &'a ResultBody<'a>,
    column: usize,
}

impl Serialize for ResultColumn<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(None)?;
        let mut remaining = self.body.limit;
        for batch in &self.body.result.batches {
            if remaining == 0 {
                break;
            }
            let position = self.body.result.positions[self.column];
            match &batch.columns()[position].data {
                ColumnData::Int64(values) => {
                    for value in values.iter().take(remaining) {
                        seq.serialize_element(value)?;
                    }
                }
                ColumnData::Varchar(values) => {
                    for value in values.iter().take(remaining) {
                        seq.serialize_element(value)?;
                    }
                }
                ColumnData::Boolean(values) => {
                    for value in values.iter().take(remaining) {
                        seq.serialize_element(&(*value != 0))?;
                    }
                }
            }
            remaining = remaining.saturating_sub(batch.row_count());
        }
        seq.end()
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SystemInformation {
    interface_version: &'static str,
    version: &'static str,
    author: &'static str,
    uptime: u64,
}

async fn system_info(State(db): Db) -> Json<SystemInformation> {
    Json(SystemInformation {
        interface_version: INTERFACE_VERSION,
        version: env!("CARGO_PKG_VERSION"),
        author: AUTHOR,
        uptime: db.uptime().as_secs(),
    })
}
