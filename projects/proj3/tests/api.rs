use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use http_body_util::BodyExt;
use proj3::{Database, api};
use serde_json::{Value, json};
use tower::ServiceExt;

struct TestDb {
    dir: PathBuf,
    router: Router,
}

impl TestDb {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("proj3-api-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let router = Self::open(&dir);
        Self { dir, router }
    }

    fn open(dir: &std::path::Path) -> Router {
        api::router(Arc::new(Database::open(dir.join("db"), 4).unwrap()))
    }

    fn restart(&mut self) {
        self.router = Self::open(&self.dir);
    }

    fn csv(&self, name: &str, content: &str) -> String {
        let path = self.dir.join(name);
        fs::write(&path, content).unwrap();
        path.display().to_string()
    }

    async fn call(&self, method: Method, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
        let body = body.map_or_else(Body::empty, |body| Body::from(body.to_string()));
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json")
            .body(body)
            .unwrap();
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap()
        };
        (status, value)
    }

    async fn create_table(&self, name: &str, columns: &[(&str, &str)]) -> String {
        let columns: Vec<_> = columns
            .iter()
            .map(|(name, kind)| json!({"name": name, "type": kind}))
            .collect();
        let (status, id) = self
            .call(
                Method::PUT,
                "/table",
                Some(json!({"name": name, "columns": columns})),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{id}");
        id.as_str().unwrap().to_owned()
    }

    async fn run(&self, definition: Value) -> (String, String) {
        let (status, id) = self
            .call(
                Method::POST,
                "/query",
                Some(json!({"queryDefinition": definition})),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{id}");
        let id = id.as_str().unwrap().to_owned();
        for _ in 0..500 {
            let (_, query) = self.call(Method::GET, &format!("/query/{id}"), None).await;
            let status = query["status"].as_str().unwrap().to_owned();
            if status == "COMPLETED" || status == "FAILED" {
                return (id, status);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("query {id} did not finish");
    }

    async fn select(&self, table: &str) -> Value {
        let (id, status) = self.run(json!({"tableName": table})).await;
        assert_eq!(status, "COMPLETED");
        let (status, result) = self
            .call(
                Method::GET,
                &format!("/result/{id}"),
                Some(json!({"flushResult": true})),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        result
    }
}

impl Drop for TestDb {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

const PEOPLE: [(&str, &str); 4] = [
    ("id", "INT64"),
    ("name", "VARCHAR"),
    ("surname", "VARCHAR"),
    ("age", "INT64"),
];

#[tokio::test]
async fn table_lifecycle() {
    let db = TestDb::new();
    assert_eq!(
        db.call(Method::GET, "/tables", None).await,
        (StatusCode::OK, json!([]))
    );

    let id = db.create_table("people", &PEOPLE).await;
    let (status, tables) = db.call(Method::GET, "/tables", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(tables, json!([{"tableId": id, "name": "people"}]));

    let (status, details) = db.call(Method::GET, &format!("/table/{id}"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        details,
        json!({"name": "people", "columns": [
            {"name": "id", "type": "INT64"},
            {"name": "name", "type": "VARCHAR"},
            {"name": "surname", "type": "VARCHAR"},
            {"name": "age", "type": "INT64"},
        ]})
    );

    let (status, error) = db
        .call(
            Method::PUT,
            "/table",
            Some(json!({"name": "people", "columns": [{"name": "x", "type": "INT64"}]})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error["problems"][0]["error"],
        "table 'people' already exists"
    );

    let uri = format!("/table/{id}");
    assert_eq!(db.call(Method::DELETE, &uri, None).await.0, StatusCode::OK);
    assert_eq!(
        db.call(Method::DELETE, &uri, None).await.0,
        StatusCode::NOT_FOUND
    );
    let (status, error) = db.call(Method::GET, &uri, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(error["message"].is_string());
    assert_eq!(db.call(Method::GET, "/tables", None).await.1, json!([]));
    assert_eq!(
        db.call(Method::DELETE, "/table/people", None).await.0,
        StatusCode::NOT_FOUND
    );

    let new_id = db.create_table("people", &PEOPLE).await;
    assert_ne!(new_id, id);
}

#[tokio::test]
async fn invalid_table_schemas_report_all_problems() {
    let db = TestDb::new();
    let (status, error) = db
        .call(
            Method::PUT,
            "/table",
            Some(json!({"name": "", "columns": [
                {"name": "a", "type": "INT64"},
                {"name": "a", "type": "VARCHAR"},
                {"name": "", "type": "BOOLEAN"},
            ]})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let problems: Vec<_> = error["problems"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["error"].as_str().unwrap())
        .collect();
    assert_eq!(
        problems,
        [
            "table name must not be empty",
            "duplicate column name 'a'",
            "column name must not be empty",
            "unknown column type 'BOOLEAN', expected INT64 or VARCHAR",
        ]
    );

    for body in [
        json!({"name": "t", "columns": []}),
        json!({"name": "t"}),
        json!({"name": "t", "columns": [{"name": "c"}]}),
        json!({"name": 5}),
    ] {
        let (status, error) = db.call(Method::PUT, "/table", Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(!error["problems"].as_array().unwrap().is_empty());
    }
    assert_eq!(db.call(Method::GET, "/tables", None).await.1, json!([]));
}

#[tokio::test]
async fn copy_and_select() {
    let db = TestDb::new();
    db.create_table("people", &PEOPLE).await;
    let path = db.csv(
        "people.csv",
        "id,name,surname,age\n1,Jan,Dzban,37\n2,Ilona,\"Jul, czuk\",33\n",
    );

    let result = db.select("people").await;
    assert_eq!(
        result,
        json!([{"rowCount": 0, "columns": [[], [], [], []]}])
    );

    let copy = json!({
        "sourceFilepath": path,
        "destinationTableName": "people",
        "doesCsvContainHeader": true,
    });
    let (copy_id, status) = db.run(copy.clone()).await;
    assert_eq!(status, "COMPLETED");
    let (_, details) = db
        .call(Method::GET, &format!("/query/{copy_id}"), None)
        .await;
    assert_eq!(
        details,
        json!({
            "queryId": copy_id,
            "status": "COMPLETED",
            "isResultAvailable": false,
            "queryDefinition": copy,
        })
    );
    let (status, _) = db
        .call(Method::GET, &format!("/result/{copy_id}"), None)
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (select_id, status) = db.run(json!({"tableName": "people"})).await;
    assert_eq!(status, "COMPLETED");
    let uri = format!("/query/{select_id}");
    assert_eq!(
        db.call(Method::GET, &uri, None).await.1["isResultAvailable"],
        true
    );

    let result_uri = format!("/result/{select_id}");
    let (status, result) = db.call(Method::GET, &result_uri, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        result,
        json!([{"rowCount": 2, "columns": [
            [1, 2], ["Jan", "Ilona"], ["Dzban", "Jul, czuk"], [37, 33]
        ]}])
    );
    let (status, result) = db
        .call(
            Method::GET,
            &result_uri,
            Some(json!({"rowLimit": 1, "flushResult": true})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        result,
        json!([{"rowCount": 1, "columns": [[1], ["Jan"], ["Dzban"], [37]]}])
    );
    assert_eq!(
        db.call(Method::GET, &result_uri, None).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        db.call(Method::GET, &uri, None).await.1["isResultAvailable"],
        false
    );

    let (status, queries) = db.call(Method::GET, "/queries", None).await;
    assert_eq!(status, StatusCode::OK);
    let ids: Vec<_> = queries
        .as_array()
        .unwrap()
        .iter()
        .map(|q| q["queryId"].as_str().unwrap())
        .collect();
    assert_eq!(ids.len(), 3);
    assert_eq!(ids[1..], [copy_id.as_str(), select_id.as_str()]);
    assert!(
        queries
            .as_array()
            .unwrap()
            .iter()
            .all(|q| q["status"] == "COMPLETED")
    );
    let (status, _) = db
        .call(Method::GET, &format!("/error/{select_id}"), None)
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn copy_with_column_mapping() {
    let db = TestDb::new();
    db.create_table(
        "mixed",
        &[
            ("id", "INT64"),
            ("age", "INT64"),
            ("name", "VARCHAR"),
            ("surname", "VARCHAR"),
        ],
    )
    .await;
    let path = db.csv("people.csv", "1,Jan,Dzban,37\n2,Ilona,Julczuk,33\n");
    let (_, status) = db
        .run(json!({
            "sourceFilepath": path,
            "destinationTableName": "mixed",
            "destinationColumns": ["id", "name", "surname", "age"],
        }))
        .await;
    assert_eq!(status, "COMPLETED");
    assert_eq!(
        db.select("mixed").await,
        json!([{"rowCount": 2, "columns": [
            [1, 2], [37, 33], ["Jan", "Ilona"], ["Dzban", "Julczuk"]
        ]}])
    );
}

#[tokio::test]
async fn failed_queries_report_errors_and_change_nothing() {
    let db = TestDb::new();
    db.create_table("t", &[("n", "INT64")]).await;
    let good = db.csv("good.csv", "1\n2\n");
    let bad = db.csv("bad.csv", "3\nfour\n");

    let (_, status) = db
        .run(json!({"sourceFilepath": good, "destinationTableName": "t"}))
        .await;
    assert_eq!(status, "COMPLETED");

    for definition in [
        json!({"sourceFilepath": bad, "destinationTableName": "t"}),
        json!({"sourceFilepath": "/nonexistent/file.csv", "destinationTableName": "t"}),
    ] {
        let (id, status) = db.run(definition.clone()).await;
        assert_eq!(status, "FAILED", "{definition}");
        let (status, error) = db.call(Method::GET, &format!("/error/{id}"), None).await;
        assert_eq!(status, StatusCode::OK);
        assert!(!error["problems"].as_array().unwrap().is_empty());
        let (status, _) = db.call(Method::GET, &format!("/result/{id}"), None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
    assert_eq!(
        db.select("t").await,
        json!([{"rowCount": 2, "columns": [[1, 2]]}])
    );
}

#[tokio::test]
async fn queries_that_do_not_match_the_metastore_are_rejected_on_submission() {
    let db = TestDb::new();
    db.create_table("t", &[("n", "INT64")]).await;
    let good = db.csv("good.csv", "1\n");
    for (definition, contexts) in [
        (
            json!({"sourceFilepath": good, "destinationTableName": "missing"}),
            json!(["missing"]),
        ),
        (
            json!({"sourceFilepath": good, "destinationTableName": "t", "destinationColumns": ["x"]}),
            json!(["x", "n"]),
        ),
        (json!({"tableName": "missing"}), json!(["missing"])),
        (
            json!({"columnClauses": [
                {"tableName": "t", "columnName": "nope"},
                {"tableName": "other", "columnName": "n"},
            ]}),
            json!(["other", "nope"]),
        ),
    ] {
        let (status, error) = db
            .call(
                Method::POST,
                "/query",
                Some(json!({"queryDefinition": definition})),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{definition}");
        let problem_contexts: Vec<_> = error["problems"]
            .as_array()
            .unwrap()
            .iter()
            .map(|problem| problem["context"].clone())
            .collect();
        assert_eq!(json!(problem_contexts), contexts, "{definition}");
    }
    assert_eq!(db.call(Method::GET, "/queries", None).await.1, json!([]));
}

#[tokio::test]
async fn select_with_column_clauses() {
    let db = TestDb::new();
    db.create_table("people", &PEOPLE).await;
    let path = db.csv(
        "people.csv",
        "1,Jan,Dzban,37\n2,Ilona,Julczuk,33\n3,Ola,Nowak,25\n",
    );
    let (_, status) = db
        .run(json!({"sourceFilepath": path, "destinationTableName": "people"}))
        .await;
    assert_eq!(status, "COMPLETED");

    let select = json!({
        "columnClauses": [
            {"tableName": "people", "columnName": "age"},
            {"tableName": "people", "columnName": "name"},
            {"tableName": "people", "columnName": "age"},
        ],
        "limitClause": {"limit": 2},
    });
    let (id, status) = db.run(select.clone()).await;
    assert_eq!(status, "COMPLETED");
    let (_, details) = db.call(Method::GET, &format!("/query/{id}"), None).await;
    assert_eq!(details["queryDefinition"], select);
    let (status, result) = db.call(Method::GET, &format!("/result/{id}"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        result,
        json!([{"rowCount": 2, "columns": [[37, 33], ["Jan", "Ilona"], [37, 33]]}])
    );
    let (_, result) = db
        .call(
            Method::GET,
            &format!("/result/{id}"),
            Some(json!({"rowLimit": 1})),
        )
        .await;
    assert_eq!(
        result,
        json!([{"rowCount": 1, "columns": [[37], ["Jan"], [37]]}])
    );

    // no columnName = all columns, null clauses are ignored
    let (id, status) = db
        .run(json!({
            "columnClauses": [{"tableName": "people"}, {"tableName": "people", "columnName": "id"}],
            "whereClause": null,
            "orderByClause": [],
            "limitClause": null,
        }))
        .await;
    assert_eq!(status, "COMPLETED");
    let (_, result) = db.call(Method::GET, &format!("/result/{id}"), None).await;
    assert_eq!(
        result,
        json!([{"rowCount": 3, "columns": [
            [1, 2, 3], ["Jan", "Ilona", "Ola"], ["Dzban", "Julczuk", "Nowak"], [37, 33, 25], [1, 2, 3]
        ]}])
    );

    let (id, _) = db
        .run(json!({"columnClauses": [{"tableName": "people", "columnName": "id"}], "limitClause": {"limit": 0}}))
        .await;
    let (_, result) = db.call(Method::GET, &format!("/result/{id}"), None).await;
    assert_eq!(result, json!([{"rowCount": 0, "columns": [[]]}]));
}

#[tokio::test]
async fn malformed_requests_are_rejected() {
    let db = TestDb::new();
    for body in [
        json!({}),
        json!({"queryDefinition": 1}),
        json!({"queryDefinition": {}}),
        json!({"queryDefinition": {"tableName": ""}}),
        json!({"queryDefinition": {"tableName": "t", "extra": 1}}),
        json!({"queryDefinition": {"destinationTableName": "t"}}),
        json!({"queryDefinition": {"tableName": "t", "sourceFilepath": "/x"}}),
        json!({"queryDefinition": {"tableName": "t", "columnClauses": []}}),
        json!({"queryDefinition": {"columnClauses": []}}),
        json!({"queryDefinition": {"limitClause": {"limit": 1}}}),
        json!({"queryDefinition": {"columnClauses": [{"columnName": "a"}]}}),
        json!({"queryDefinition": {"columnClauses": [{"tableName": "t", "columnName": ""}]}}),
        json!({"queryDefinition": {"columnClauses": [{"value": 1}]}}),
        json!({"queryDefinition": {"columnClauses": [
            {"functionName": "UPPER", "arguments": [{"tableName": "t", "columnName": "a"}]}
        ]}}),
        json!({"queryDefinition": {
            "columnClauses": [{"tableName": "t", "columnName": "a"}],
            "whereClause": {"tableName": "t", "columnName": "a"},
        }}),
        json!({"queryDefinition": {
            "columnClauses": [{"tableName": "t", "columnName": "a"}],
            "orderByClause": [{"columnIndex": 0, "ascending": true}],
        }}),
        json!({"queryDefinition": {
            "columnClauses": [{"tableName": "t", "columnName": "a"}],
            "limitClause": {"limit": -1},
        }}),
        json!({"queryDefinition": {
            "columnClauses": [{"tableName": "t", "columnName": "a"}],
            "limitClause": {},
        }}),
    ] {
        let (status, error) = db.call(Method::POST, "/query", Some(body.clone())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(!error["problems"].as_array().unwrap().is_empty(), "{body}");
    }
    assert_eq!(db.call(Method::GET, "/queries", None).await.1, json!([]));
    for uri in [
        "/query/nope",
        "/result/nope",
        "/error/nope",
        "/table/nope",
        "/nope",
    ] {
        let (status, error) = db.call(Method::GET, uri, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}");
        assert!(error["message"].is_string());
    }
}

#[tokio::test]
async fn tables_and_data_survive_restart() {
    let mut db = TestDb::new();
    let id = db
        .create_table("t", &[("n", "INT64"), ("s", "VARCHAR")])
        .await;
    let path = db.csv("t.csv", "1,a\n2,b\n");
    let (_, status) = db
        .run(json!({"sourceFilepath": path, "destinationTableName": "t"}))
        .await;
    assert_eq!(status, "COMPLETED");

    db.restart();
    assert_eq!(
        db.call(Method::GET, "/tables", None).await.1,
        json!([{"tableId": id, "name": "t"}])
    );
    assert_eq!(db.call(Method::GET, "/queries", None).await.1, json!([]));
    assert_eq!(
        db.select("t").await,
        json!([{"rowCount": 2, "columns": [[1, 2], ["a", "b"]]}])
    );
}

#[tokio::test]
async fn system_info() {
    let db = TestDb::new();
    let (status, info) = db.call(Method::GET, "/system/info", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(info["interfaceVersion"], "1.0.1");
    assert!(!info["version"].as_str().unwrap().is_empty());
    assert!(!info["author"].as_str().unwrap().is_empty());
    assert!(info["uptime"].is_u64());
}
