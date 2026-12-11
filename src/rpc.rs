//! JSON-RPC dispatch and response helpers.

use crate::{error::ErrorCode, handlers};
use serde_json::{json, Value};

/// Parse one JSON-RPC line and return the response value (serialised
/// downstream by `main.rs`). Never panics — parse errors and method
/// failures are surfaced as JSON-RPC error responses.
pub async fn handle_line(line: &str) -> Value {
    let request: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(err) => {
            return error_response(
                Value::Null,
                ErrorCode::ParseError,
                &format!("parse error: {err}"),
            )
        }
    };

    let id = request.get("id").cloned().unwrap_or(Value::Null);
    let method = request
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let params = request.get("params").cloned().unwrap_or(Value::Null);

    match method.as_str() {
        "initialize" => ok_response(id, json!({"success": true})),
        "ping" => handlers::query::ping(id, &params).await,
        "test_connection" => handlers::query::test_connection(id, &params).await,

        // // Metadata — return empty arrays so the driver loads cleanly.
        "get_databases" => ok_response(id, json!([])),
        "get_tables" => handlers::metadata::get_tables(id, &params).await,
        "get_columns" => handlers::metadata::get_columns(id, &params).await,
        "get_routines" => ok_response(id, json!([])),
        "get_views" => ok_response(id, json!([])),

        // Elasticsearch don't have foreign key and index, but need return empty [] for FE stuff
        "get_foreign_keys" => ok_response(id, json!([])),
        "get_indexes" => ok_response(id, json!([])),

        // // Query execution — critical but needs a real driver.
        "execute_query" => handlers::query::execute_query(id, &params).await,
        "classify_query" => handlers::query::classify_query(id, &params),
        // "explain_query" => handlers::query::explain_query(id, &params).await,

        // // CRUD.
        // "insert_record" => handlers::crud::insert_record(id, &params),
        // "update_record" => handlers::crud::update_record(id, &params),
        // "delete_record" => handlers::crud::delete_record(id, &params),

        // // DDL.
        // "get_create_table_sql" => handlers::ddl::get_create_table_sql(id, &params),
        // "get_add_column_sql" => handlers::ddl::get_add_column_sql(id, &params),
        // "get_alter_column_sql" => handlers::ddl::get_alter_column_sql(id, &params),
        // "get_create_index_sql" => handlers::ddl::get_create_index_sql(id, &params),
        // "get_create_foreign_key_sql" => handlers::ddl::get_create_foreign_key_sql(id, &params),
        // "drop_index" => handlers::ddl::drop_index(id, &params),
        // "drop_foreign_key" => handlers::ddl::drop_foreign_key(id, &params),
        other => not_implemented(id, other),
    }
}

pub fn ok_response(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "result": result,
        "id": id,
    })
}

pub fn error_response(id: Value, code: ErrorCode, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "error": { "code": code.value(), "message": message },
        "id": id,
    })
}

pub fn not_implemented(id: Value, method: &str) -> Value {
    error_response(
        id,
        ErrorCode::MethodNotFound,
        &format!("method '{method}' is not implemented by this plugin yet"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tabularis asks for the databases of a connection before it lists
    /// anything. Elasticsearch has none (the URL is the whole address), so
    /// the answer is an empty list rather than "not implemented", which
    /// would fail the connection.
    #[test]
    fn get_databases_is_an_empty_list() {
        crate::test_support::block_on(async {
            let line = r#"{"jsonrpc":"2.0","method":"get_databases","params":{},"id":1}"#;

            let resp = handle_line(line).await;

            assert_eq!(resp["result"], json!([]), "{resp}");
        })
    }

    /// Tabularis's read-only gates ask `classify_query` before running a
    /// query and only let `select` through. A query is `select` exactly when
    /// `execute_query` would run it as a read; the driver refuses the rest,
    /// so they must not pass as reads either.
    #[test]
    fn classify_query_marks_only_what_the_driver_runs_as_a_read() {
        crate::test_support::block_on(async {
            let cases = [
                ("#!rest\nPOST /x/_search\n{\"size\":0}", "select"),
                ("#!rest\nGET /_search", "select"),
                ("#!rest\nDELETE /x", "unknown"),
                ("#!rest\nPOST /x/_doc\n{\"a\":1}", "unknown"),
                ("#!rest\nPOST /x/_delete_by_query\n{}", "unknown"),
                ("SELECT * FROM \"x\"", "select"),
                ("#!sql\nSHOW TABLES", "select"),
                ("DELETE FROM x WHERE a = 1", "unknown"),
                ("#!esql\nFROM x | LIMIT 1", "select"),
            ];

            for (query, kind) in cases {
                let line = json!({
                    "jsonrpc": "2.0",
                    "method": "classify_query",
                    "params": {"params": {"database": "http://127.0.0.1:1"}, "query": query},
                    "id": 1,
                })
                .to_string();

                let resp = handle_line(&line).await;

                assert_eq!(resp["result"], json!({ "kind": kind }), "{query:?}: {resp}");
            }
        })
    }
}
