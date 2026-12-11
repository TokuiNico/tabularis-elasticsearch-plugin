//! Connection and query execution.
//!
//! `test_connection` and `ping` return success unconditionally — this is
//! what lets the driver show up in the Tabularis connection picker right
//! after `just dev-install`. Replace with real checks before shipping.

use crate::error::PluginError;
use crate::es::client::Client;
use crate::es::pool::SqlFlavor;
use crate::handlers::models::{ExecuteQueryResponse, Query, QueryMode};
use crate::{
    error::ErrorCode,
    es,
    rpc::{error_response, ok_response},
    utils::extractor,
};
use serde_json::{json, Value};

pub async fn test_connection(id: Value, params: &Value) -> Value {
    let endpoint = match extractor::extract_endpoint(params) {
        Some(endpoint) => endpoint,
        None => {
            return error_response(
                id,
                ErrorCode::InvalidParams,
                "url must be a non-empty string",
            )
        }
    };

    let client = match es::client::Client::connect(&endpoint).await {
        Ok(client) => client,
        Err(err) => {
            return error_response(id, err.code, &err.message);
        }
    };

    match client.ping().await {
        Ok(_) => ok_response(id, json!({"success": true})),
        Err(err) => error_response(id, err.code, &err.message),
    }
}

pub async fn ping(id: Value, params: &Value) -> Value {
    test_connection(id, params).await
}

/// Tabularis's `classify_query`: `{"kind": "select"}` for a query
/// `execute_query` runs as a read, `{"kind": "unknown"}` otherwise. It sends
/// nothing to Elasticsearch.
pub fn classify_query(id: Value, params: &Value) -> Value {
    let kind = match extractor::extract_query(params) {
        Some(text) => es::client::classify(&Query::from(text)),
        None => "unknown",
    };

    ok_response(id, json!({ "kind": kind }))
}

pub async fn execute_query(id: Value, params: &Value) -> Value {
    let endpoint = match extractor::extract_endpoint(params) {
        Some(endpoint) => endpoint,
        None => {
            return error_response(
                id,
                ErrorCode::InvalidParams,
                "url must be a non-empty string",
            )
        }
    };

    let query = match extractor::extract_query(params) {
        Some(payload) if !payload.is_empty() => Query::from(payload),
        _ => {
            return error_response(
                id,
                ErrorCode::InvalidParams,
                "query must be a non-empty string",
            )
        }
    };

    let limit = extractor::extract_limit(params);

    let client = match Client::connect(&endpoint).await {
        Ok(client) => client,
        Err(err) => {
            return error_response(id, err.code, &err.message);
        }
    };

    match QueryExecutor::new(query).execute(client, limit).await {
        Ok(result) => ok_response(id, json!(result.capped(limit))),
        Err(err) => error_response(id, err.code, &err.message),
    }
}

struct QueryExecutor {
    query: Query,
}

impl QueryExecutor {
    fn new(query: Query) -> Self {
        Self { query }
    }

    /// Run the query. Only X-Pack SQL can ask the server for fewer rows; the
    /// other modes return the server's own default amount (ES|QL 1000 rows,
    /// NLPchina 200 hits, a search its `size`, 10 by default), which the
    /// caller then cuts to `limit`.
    async fn execute(
        &self,
        client: Client,
        limit: Option<usize>,
    ) -> Result<ExecuteQueryResponse, PluginError> {
        match self.query.mode {
            QueryMode::Rest => {
                let resp = client.rest(self.query.clone()).await;
                resp.map(ExecuteQueryResponse::from_rest)
            }
            QueryMode::Esql => {
                let resp = client.execute_esql(self.query.clone()).await;
                resp.map(ExecuteQueryResponse::from)
            }
            QueryMode::None | QueryMode::Sql => match client.sql_flavor() {
                SqlFlavor::XPack => {
                    let resp = client.execute_sql(self.query.clone(), limit).await;
                    resp.map(ExecuteQueryResponse::from)
                }
                SqlFlavor::Nlpchina => {
                    let resp = client.execute_nlpchina_sql(self.query.clone()).await;
                    resp.map(ExecuteQueryResponse::from)
                }
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// `execute_query` returns at most `limit` rows and says the result was
    /// truncated, for every query mode. The `posts` index holds 3 documents.
    /// Cases: SQL, ES|QL, and `#!rest` with a `size` above the limit.
    #[test]
    fn execute_query_respects_limit() {
        crate::test_support::block_on(async {
            let cases = [
                ("sql", "SELECT * FROM posts"),
                ("esql", "#!esql\nFROM posts"),
                ("rest", "#!rest\nPOST /posts/_search\n{\"size\":3}"),
            ];

            for (name, query) in cases {
                let params = json!({
                    "params": { "database": "http://elastic:secret@123@localhost:9200" },
                    "query": query,
                    "limit": 1,
                });

                let resp = execute_query(json!(1), &params).await;

                assert_eq!(
                    resp["result"]["rows"].as_array().map(Vec::len),
                    Some(1),
                    "{name}: {resp}"
                );
                assert_eq!(resp["result"]["truncated"], true, "{name}");
            }
        })
    }

    /// `#!rest` reads beyond `_search` come back as tables. The `posts` index
    /// holds 3 documents.
    /// Cases: `_cat/indices`, `_count`, `_mapping`, `_msearch` (NDJSON body),
    /// `HEAD` on an index.
    #[test]
    fn execute_query_runs_rest_reads() {
        crate::test_support::block_on(async {
            let cases = [
                (
                    "cat json",
                    "GET /_cat/indices/posts?format=json",
                    "index",
                    json!("posts"),
                ),
                (
                    "count",
                    "POST /posts/_count\n{\"query\":{\"match_all\":{}}}",
                    "count",
                    json!(3),
                ),
                ("mapping", "GET /posts/_mapping", "posts", Value::Null),
                (
                    "msearch",
                    "POST /posts/_msearch\n{}\n{\"size\":0}\n",
                    "responses",
                    Value::Null,
                ),
                ("head", "HEAD /posts", "status", json!(200)),
            ];

            for (name, request, column, value) in cases {
                let params = json!({
                    "params": { "database": "http://elastic:secret@123@localhost:9200" },
                    "query": format!("#!rest\n{request}"),
                });

                let resp = execute_query(json!(1), &params).await;

                let columns = resp["result"]["columns"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                let at = columns.iter().position(|c| c == column);
                assert!(at.is_some(), "{name}: {resp}");
                if !value.is_null() {
                    assert_eq!(
                        resp["result"]["rows"][0][at.unwrap()],
                        value,
                        "{name}: {resp}"
                    );
                }
            }
        })
    }

    #[test]
    fn ping_success() {
        crate::test_support::block_on(async {
            let params = json!({
                "params": {
                    "database": "http://elastic:secret@123@localhost:9200"
                },
                "query": ""
            });

            let result = ping(json!(1), &params).await;

            assert_eq!(result["id"], 1);
        })
    }
}
