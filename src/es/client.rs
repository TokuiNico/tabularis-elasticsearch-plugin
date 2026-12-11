use super::pool;
use super::pool::{Endpoint, SqlFlavor, Version};
use crate::error::PluginError;
use crate::es::models::{EsqlResponse, Index, IndexMapping, SearchResponse, SqlResponse};
use crate::handlers::models::{Query, QueryMode};
use crate::utils::identifiers;
use elasticsearch::http::headers::HeaderMap;
use elasticsearch::http::request::{JsonBody, NdBody};
use elasticsearch::http::Method;
use elasticsearch::{
    cat::CatIndicesParts, http::StatusCode, indices::IndicesGetMappingParts, Elasticsearch,
};
use percent_encoding::percent_decode_str;
use serde_json::{json, Value};
use std::collections::HashMap;

#[derive(Debug)]
pub struct Client {
    es: Elasticsearch,
    version: Option<Version>,
}

impl Client {
    pub async fn connect(endpoint: &Endpoint) -> Result<Self, PluginError> {
        let (transport, version) = pool::get_transport(endpoint).await?;

        Ok(Self {
            es: Elasticsearch::new(transport),
            version,
        })
    }

    /// Which `_sql` contract this server speaks.
    pub fn sql_flavor(&self) -> SqlFlavor {
        SqlFlavor::for_version(self.version)
    }

    pub async fn ping(&self) -> Result<(), PluginError> {
        let response = self.es.ping().send().await?;

        if response.status_code() != StatusCode::OK {
            return Err(PluginError::internal(
                response.text().await.unwrap_or_default(),
            ));
        }

        Ok(())
    }

    pub async fn get_indices(&self) -> Result<Vec<Index>, PluginError> {
        let response = self
            .es
            .cat()
            .indices(CatIndicesParts::None)
            .format("json")
            .s(&["index"])
            .send()
            .await?;

        if response.status_code() != StatusCode::OK {
            return Err(PluginError::internal(
                response.text().await.unwrap_or_default(),
            ));
        }

        Ok(response.json().await?)
    }

    pub async fn get_mapping(
        &self,
        index: &str,
    ) -> Result<HashMap<String, IndexMapping>, PluginError> {
        let response = self
            .es
            .indices()
            .get_mapping(IndicesGetMappingParts::Index(&[index]))
            .send()
            .await?;

        if response.status_code() != StatusCode::OK {
            return Err(PluginError::internal(
                response.text().await.unwrap_or_default(),
            ));
        }

        Ok(response.json().await?)
    }

    /// Run an X-Pack SQL statement, fetching at most `limit` rows.
    ///
    /// When rows remain, the server keeps a cursor open for the next page.
    /// The plugin never asks for one, so it closes the cursor right away
    /// instead of leaving it to time out on the server.
    pub async fn execute_sql(
        self,
        query: Query,
        limit: Option<usize>,
    ) -> Result<SqlResponse, PluginError> {
        let resp = self
            .es
            .sql()
            .query()
            .body(sql_body(&query.body, self.version, limit))
            .send()
            .await?;
        if resp.status_code() != StatusCode::OK {
            return Err(PluginError::internal(resp.text().await.unwrap_or_default()));
        }

        let result: SqlResponse = resp.json().await?;

        if let Some(cursor) = &result.cursor {
            // Best effort: the rows are already here, and an unclosed cursor
            // still expires on the server.
            let _ = self
                .es
                .sql()
                .clear_cursor()
                .body(json!({ "cursor": cursor }))
                .send()
                .await;
        }

        Ok(result)
    }

    /// Run a statement through the NLPchina `sql` plugin.
    ///
    /// It reads the statement from the request body rather than from a JSON
    /// envelope, rejects a quoted index name, and answers with an ordinary
    /// search response. It also runs `DELETE`, so only reads are sent.
    pub async fn execute_nlpchina_sql(self, query: Query) -> Result<SearchResponse, PluginError> {
        if !is_read_statement(&query.body) {
            return Err(PluginError::invalid_params(
                "This driver is read-only: only SELECT, SHOW and DESCRIBE statements are run.",
            ));
        }

        let statement = identifiers::strip_identifier_quotes(&query.body);

        let resp = self
            .es
            .send::<String, ()>(
                Method::Post,
                "/_sql",
                HeaderMap::new(),
                None,
                Some(statement),
                None,
            )
            .await?;

        if resp.status_code() != StatusCode::OK {
            return Err(PluginError::internal(resp.text().await.unwrap_or_default()));
        }

        Ok(resp.json().await?)
    }

    pub async fn execute_esql(&self, query: Query) -> Result<EsqlResponse, PluginError> {
        let resp = self
            .es
            .esql()
            .query()
            .body(json!({"query": query.body}))
            .send()
            .await?;
        if resp.status_code() != StatusCode::OK {
            return Err(PluginError::internal(resp.text().await.unwrap_or_default()));
        }

        Ok(resp.json().await?)
    }

    /// Run a `#!rest` request: the first line is `METHOD /path`, the rest
    /// its body. Only requests that [`rest_request`] accepts as reads go out.
    ///
    /// The answer is the response's JSON, or its text as a JSON string when it
    /// is not JSON (`_cat` without `format=json`). A `HEAD` request answers
    /// `{"status": <code>}`, since its status is all it returns.
    pub async fn rest(self, query: Query) -> Result<Value, PluginError> {
        let request = rest_request(&query.body)?;
        let query_params = (!request.query.is_empty()).then_some(&request.query);

        let response = match request.body {
            RestBody::Empty => {
                self.es
                    .send::<(), _>(
                        request.method,
                        &request.path,
                        HeaderMap::new(),
                        query_params,
                        None,
                        None,
                    )
                    .await?
            }
            RestBody::Json(body) => {
                self.es
                    .send(
                        request.method,
                        &request.path,
                        HeaderMap::new(),
                        query_params,
                        Some(JsonBody::from(body)),
                        None,
                    )
                    .await?
            }
            RestBody::Ndjson(lines) => {
                self.es
                    .send(
                        request.method,
                        &request.path,
                        HeaderMap::new(),
                        query_params,
                        Some(NdBody::new(lines.into_iter().map(JsonBody::from).collect())),
                        None,
                    )
                    .await?
            }
        };

        let status = response.status_code();
        if request.method == Method::Head {
            return Ok(json!({ "status": status.as_u16() }));
        }

        let text = response.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(PluginError::internal(format!(
                "Unexpected status code {status} {text}"
            )));
        }

        Ok(serde_json::from_str(&text).unwrap_or(Value::String(text)))
    }

    pub async fn translate_sql(&self, query: &str) -> Result<Value, PluginError> {
        let response = self
            .es
            .sql()
            .translate()
            .body(json!({ "query": query }))
            .send()
            .await?;

        if response.status_code() != StatusCode::OK {
            return Err(PluginError::internal(
                response.text().await.unwrap_or_default(),
            ));
        }

        Ok(response.json().await?)
    }
}

/// The X-Pack `_sql` request body. On servers that support it (6.7 on), a
/// multi-value field returns its first value instead of failing the whole
/// query with "Arrays (returned by [x]) are not supported". With a `limit`,
/// the first page holds at most that many rows.
fn sql_body(statement: &str, version: Option<Version>, limit: Option<usize>) -> Value {
    let mut body = json!({ "query": statement });

    if let Some(limit) = limit {
        body["fetch_size"] = json!(limit);
    }

    if version.is_none_or(|v| v >= (6, 7)) {
        body["field_multi_value_leniency"] = json!(true);
    }

    body
}

/// A `#!rest` request that [`rest_request`] accepted as a read.
#[derive(Debug)]
struct RestRequest {
    method: Method,
    /// The path as written, still percent-encoded, without the query string.
    path: String,
    query: Vec<(String, String)>,
    body: RestBody,
}

#[derive(Debug)]
enum RestBody {
    Empty,
    Json(Value),
    /// One JSON value per line, for `_msearch` and `_msearch/template`.
    Ndjson(Vec<Value>),
}

/// `POST` endpoints that only read, as the path segments they end with;
/// `{id}` stands for a document id. Elasticsearch takes `POST` for writes as
/// well as for reads that carry a body, so `POST` reaches only these. Each
/// may follow up to three target segments (index, ES 5–6 type, document id),
/// none starting with `_`: on ES 8, `POST /<index>/_doc/_search` indexes a
/// document with id `_search` instead of searching.
///
/// Endpoints that open something on the server (`_async_search`, `_pit`) are
/// left out.
const READ_ONLY_POST: &[&[&str]] = &[
    &["_search"],
    &["_msearch"],
    &["_count"],
    &["_mget"],
    // ES 7+: `/<index>/_explain/<id>`; ES 5–6: `/<index>/<type>/<id>/_explain`.
    &["_explain", "{id}"],
    &["_explain"],
    &["_validate", "query"],
    &["_field_caps"],
    &["_termvectors"],
    &["_termvectors", "{id}"],
    &["_mtermvectors"],
    &["_analyze"],
    &["_search", "template"],
    &["_msearch", "template"],
    &["_render", "template"],
    &["_search", "scroll"],
    &["_rank_eval"],
    &["_sql"],
    &["_sql", "translate"],
    // X-Pack SQL on ES 6.3–6.8.
    &["_xpack", "sql"],
    &["_xpack", "sql", "translate"],
    // ES|QL.
    &["_query"],
];

/// Parse a `#!rest` body (`METHOD /path`, then an optional JSON body) and
/// accept it only when it cannot change the cluster:
///
/// - The path must be plain: no `..`, `.` or empty segment (`//`), no `\`,
///   also when percent-encoded, and no `#`.
/// - `GET` and `HEAD` go to any such path; Elasticsearch never changes state
///   on them.
/// - `POST` goes only to the endpoints in [`READ_ONLY_POST`].
/// - Every other method is refused.
/// - A path through the SQL plugins (`_sql`, `_nlpcn`) carries only reads, in
///   the `sql` parameter or the body, whatever the method: the NLPchina plugin
///   runs `DELETE` even on `GET`.
fn rest_request(text: &str) -> Result<RestRequest, PluginError> {
    let refuse = |reason: String| Err(PluginError::invalid_params(reason));

    let (header, body) = text.split_once('\n').unwrap_or((text, ""));

    let (method, target) = header
        .trim()
        .split_once(char::is_whitespace)
        .map(|(m, t)| (m, t.trim()))
        .ok_or_else(|| PluginError::invalid_params("Invalid request line"))?;

    if target.contains(char::is_whitespace) || target.contains('#') {
        return refuse(format!("Invalid path: {target}"));
    }

    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let segments = path_segments(path)
        .ok_or_else(|| PluginError::invalid_params(format!("Invalid path: {path}")))?;

    let method = match method.to_ascii_uppercase().as_str() {
        "GET" => Method::Get,
        "HEAD" => Method::Head,
        "POST" if is_read_only_post(&segments) => Method::Post,
        "POST" => {
            return refuse(format!(
                "This driver is read-only: POST {path} may change the cluster. POST is only sent to search-like endpoints such as _search, _count and _msearch."
            ))
        }
        other => {
            return refuse(format!(
                "This driver is read-only: {other} is not sent. Only GET, HEAD and POST to search-like endpoints are."
            ))
        }
    };

    let query: Vec<(String, String)> = url::form_urlencoded::parse(query.as_bytes())
        .into_owned()
        .collect();

    let body = rest_body(body, &segments)?;

    if segments.iter().any(|s| s == "_sql" || s == "_nlpcn") {
        let statements = query
            .iter()
            .filter(|(k, _)| k == "sql")
            .map(|(_, v)| v.as_str())
            .chain(body_statements(&body));
        for statement in statements {
            if !is_read_statement(statement) {
                return refuse(
                    "This driver is read-only: only SELECT, SHOW and DESCRIBE statements are run."
                        .to_string(),
                );
            }
        }
    }

    Ok(RestRequest {
        method,
        path: path.to_string(),
        query,
        body,
    })
}

/// The decoded segments of a path, or `None` when the path is not plain: it
/// does not start with `/`, or a segment is empty (`//`, a trailing `/`), is
/// not UTF-8, or holds `..`, `/` or `\` (once decoded), or is `.`. The root
/// `/` has no segments.
fn path_segments(path: &str) -> Option<Vec<String>> {
    let rest = path.strip_prefix('/')?;
    if rest.is_empty() {
        return Some(Vec::new());
    }

    rest.split('/')
        .map(|raw| {
            let segment = percent_decode_str(raw).decode_utf8().ok()?;
            let plain = !segment.is_empty()
                && segment != "."
                && !segment.contains("..")
                && !segment.contains(['/', '\\']);
            plain.then(|| segment.into_owned())
        })
        .collect()
}

/// Whether a `POST` to these path segments only reads: they end with an
/// endpoint in [`READ_ONLY_POST`], after at most three target segments that
/// do not start with `_`.
fn is_read_only_post(segments: &[String]) -> bool {
    READ_ONLY_POST.iter().any(|endpoint| {
        let Some(split) = segments.len().checked_sub(endpoint.len()) else {
            return false;
        };
        let (target, tail) = segments.split_at(split);

        target.len() <= 3
            && target.iter().all(|s| !s.starts_with('_'))
            && tail.iter().zip(endpoint.iter()).all(|(s, e)| match *e {
                "{id}" => !s.starts_with('_'),
                e => s == e,
            })
    })
}

/// The request body: empty, one JSON value, or one JSON value per line for
/// the multi-search endpoints. Anything else is refused rather than sent.
fn rest_body(body: &str, segments: &[String]) -> Result<RestBody, PluginError> {
    let invalid = |e: serde_json::Error| PluginError::invalid_params(format!("Invalid body: {e}"));

    if body.trim().is_empty() {
        return Ok(RestBody::Empty);
    }

    if segments.iter().any(|s| s == "_msearch") {
        return body
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(serde_json::from_str)
            .collect::<Result<_, _>>()
            .map(RestBody::Ndjson)
            .map_err(invalid);
    }

    serde_json::from_str(body)
        .map(RestBody::Json)
        .map_err(invalid)
}

/// The SQL statements a body hands to a SQL plugin: the body itself when it
/// is a JSON string, else its `query` (X-Pack) and `sql` (NLPchina) fields.
fn body_statements(body: &RestBody) -> Vec<&str> {
    match body {
        RestBody::Json(Value::String(s)) => vec![s.as_str()],
        RestBody::Json(Value::Object(o)) => ["query", "sql"]
            .iter()
            .filter_map(|k| o.get(*k)?.as_str())
            .collect(),
        _ => Vec::new(),
    }
}

/// What Tabularis's read-only gates should make of a query: `"select"` for
/// what [`crate::handlers::query::execute_query`] would run as a read,
/// `"unknown"` for everything else, which those gates block or ask about.
///
/// It applies the same guards the executor does, without a request:
/// `#!rest` goes through [`rest_request`]; SQL goes through
/// [`is_read_statement`] whichever flavour runs it, since telling X-Pack from
/// NLPchina needs the server version and X-Pack SQL cannot write anyway;
/// ES|QL cannot write.
pub fn classify(query: &Query) -> &'static str {
    let read = match query.mode {
        QueryMode::Rest => rest_request(&query.body).is_ok(),
        QueryMode::Esql => !query.body.trim().is_empty(),
        QueryMode::None | QueryMode::Sql => is_read_statement(&query.body),
    };

    if read {
        "select"
    } else {
        "unknown"
    }
}

/// Whether a statement only reads, judged by its first word. Anything else,
/// including a statement that opens with a comment, counts as a write.
fn is_read_statement(statement: &str) -> bool {
    let first_word = statement
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();

    matches!(first_word.as_str(), "SELECT" | "SHOW" | "DESCRIBE" | "DESC")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug)]
    struct TestCase {
        q: Query,
    }

    /// Nothing listens here, so a request fails at connect time.
    const UNREACHABLE: &str = "http://127.0.0.1:1";

    /// The X-Pack SQL request asks the server to return the first value of a
    /// multi-value field instead of failing with "Arrays (returned by [x])
    /// are not supported", on servers that know the option (6.7 on) and on
    /// servers whose version could not be read (treated as current).
    /// Cases: 7.17, 6.7, 6.6, unknown.
    #[test]
    fn sql_body_sets_multi_value_leniency() {
        let cases = [
            ("7.17", Some((7, 17)), true),
            ("6.7", Some((6, 7)), true),
            ("6.6", Some((6, 6)), false),
            ("unknown", None, true),
        ];

        for (name, version, lenient) in cases {
            let body = sql_body("SELECT 1", version, None);
            assert_eq!(body["query"], "SELECT 1", "{name}");
            assert_eq!(
                body.get("field_multi_value_leniency").is_some(),
                lenient,
                "{name}"
            );
        }
    }

    /// With a row limit, the X-Pack SQL request asks for at most that many
    /// rows (`fetch_size`) instead of the server's default page of 1000.
    #[test]
    fn sql_body_sets_fetch_size_from_limit() {
        assert_eq!(
            sql_body("SELECT 1", Some((7, 17)), Some(100))["fetch_size"],
            100
        );
        assert!(sql_body("SELECT 1", Some((7, 17)), None)
            .get("fetch_size")
            .is_none());
    }

    /// When rows remain, `execute_sql` closes the cursor the server opened
    /// for them: asking for the next page with it fails. The `posts` index
    /// holds 3 documents.
    #[test]
    fn execute_sql_closes_cursor() {
        crate::test_support::block_on(async {
            let client = Client::connect(&Endpoint::from_url(
                "http://elastic:secret@123@localhost:9200",
            ))
            .await
            .expect("client");
            let q = Query {
                mode: QueryMode::Sql,
                body: "SELECT * FROM posts".to_string(),
            };

            let resp = client.execute_sql(q, Some(1)).await.expect("query");
            let cursor = resp.cursor.expect("cursor for the remaining rows");

            let client = Client::connect(&Endpoint::from_url(
                "http://elastic:secret@123@localhost:9200",
            ))
            .await
            .expect("client");
            let next_page = client
                .es
                .sql()
                .query()
                .body(json!({ "cursor": cursor }))
                .send()
                .await
                .expect("request");
            assert_ne!(next_page.status_code(), StatusCode::OK);
        })
    }

    /// The NLPchina `_sql` plugin also runs `DELETE`, so only statements that
    /// read are sent to it; the manifest promises a read-only driver.
    /// Cases: reads in mixed case and with leading whitespace, then writes
    /// and anything not recognisably a read.
    #[test]
    fn nlpchina_accepts_only_reads() {
        let cases = [
            ("SELECT * FROM idx", true),
            ("  select count(*) from idx", true),
            ("\nSHOW TABLES", true),
            ("DESCRIBE idx", true),
            ("DELETE FROM idx WHERE a = 1", false),
            ("delete from idx", false),
            ("UPDATE idx SET a = 1", false),
            ("-- note\nSELECT 1", false),
            ("", false),
        ];

        for (statement, read) in cases {
            assert_eq!(is_read_statement(statement), read, "{statement:?}");
        }
    }

    /// `#!rest` requests and whether they only read. `classify` and the guard
    /// in [`Client::rest`] are both checked against this table.
    const REST_CASES: &[(&str, bool)] = &[
        // GET and HEAD go to any plain path.
        ("GET /", true),
        ("GET /_cat/indices/statistics-thingnario?format=json", true),
        ("GET /statistics-thingnario/_mapping", true),
        ("GET /_cluster/health", true),
        ("GET /posts/_doc/1", true),
        ("get /posts/_search\n{\"size\":1}", true),
        ("HEAD /posts", true),
        ("GET /%3Clogs-%7Bnow%7D%3E/_search", true),
        ("GET /_msearch\n{}\n{\"query\":{\"match_all\":{}}}\n", true),
        // POST to the read-only endpoints, with and without a target.
        ("POST /_search\n{}", true),
        ("POST /posts/_search?size=1\n{}", true),
        ("POST /posts/post/_search\n{}", true),
        ("POST /posts,logs-*/_search\n{}", true),
        ("POST /_msearch\n{}\n{\"query\":{\"match_all\":{}}}\n", true),
        ("POST /posts/_msearch/template\n{}\n{\"id\":\"t\"}\n", true),
        (
            "POST /statistics-thingnario/_count\n{\"query\":{\"term\":{\"plantNo\":\"KAP\"}}}",
            true,
        ),
        ("POST /_mget\n{\"docs\":[]}", true),
        ("POST /posts/_explain/1\n{}", true),
        ("POST /posts/post/1/_explain\n{}", true),
        ("POST /posts/_validate/query\n{}", true),
        ("POST /posts/_field_caps?fields=*", true),
        ("POST /posts/_termvectors/1\n{}", true),
        ("POST /posts/_mtermvectors\n{}", true),
        ("POST /_analyze\n{\"text\":\"a b\"}", true),
        ("POST /posts/_search/template\n{}", true),
        ("POST /_render/template\n{}", true),
        ("POST /_search/scroll\n{\"scroll_id\":\"x\"}", true),
        ("POST /posts/_rank_eval\n{}", true),
        ("POST /_sql?format=json\n{\"query\":\"SELECT 1\"}", true),
        ("POST /_sql/translate\n{\"query\":\"SELECT 1\"}", true),
        ("POST /_xpack/sql\n{\"query\":\"SELECT 1\"}", true),
        ("POST /_query\n{\"query\":\"FROM posts\"}", true),
        ("GET /_sql?sql=SELECT%20*%20FROM%20posts", true),
        // POST to anything else, even when it only reads.
        ("POST /posts/_doc\n{}", false),
        ("POST /posts/_doc/1\n{}", false),
        ("POST /posts/_doc/_search\n{}", false),
        ("POST /posts/_create/1\n{}", false),
        ("POST /posts/_update/1\n{}", false),
        ("POST /posts/post/1/_update\n{}", false),
        ("POST /_bulk\n{}", false),
        ("POST /posts/_update_by_query\n{}", false),
        ("POST /posts/_delete_by_query\n{}", false),
        ("POST /_reindex\n{}", false),
        ("POST /posts/_refresh", false),
        ("POST /posts/_flush", false),
        ("POST /posts/_forcemerge", false),
        ("POST /posts/_cache/clear", false),
        ("POST /posts/_open", false),
        ("POST /posts/_close", false),
        ("POST /alias/_rollover", false),
        ("POST /posts/_shrink/small", false),
        ("POST /posts/_split/big", false),
        ("POST /posts/_clone/copy", false),
        ("POST /_aliases\n{}", false),
        ("POST /_index_template/t\n{}", false),
        ("POST /_template/t\n{}", false),
        ("POST /_snapshot/repo/snap", false),
        ("POST /_ingest/pipeline/p\n{}", false),
        ("POST /_security/user/u\n{}", false),
        ("POST /_security/_query/api_key\n{}", false),
        ("POST /_cluster/settings\n{}", false),
        ("POST /_cluster/reroute", false),
        ("POST /_tasks/_cancel", false),
        ("POST /_async_search\n{}", false),
        ("POST /posts/_pit?keep_alive=1m", false),
        ("POST /_sql/close\n{}", false),
        ("POST /a/b/c/d/_search\n{}", false),
        // Methods other than GET, HEAD and POST.
        ("PUT /posts", false),
        ("PUT /posts/_search\n{}", false),
        ("DELETE /posts", false),
        ("DELETE /_search/scroll\n{\"scroll_id\":\"x\"}", false),
        ("PATCH /posts/_search", false),
        ("OPTIONS /", false),
        // Paths that are not plain.
        ("GET /posts/../_search", false),
        ("POST /posts/../_search\n{}", false),
        ("GET /posts/%2e%2e/_search", false),
        ("POST /posts/%2E%2E/_search\n{}", false),
        ("GET /posts/./_search", false),
        ("POST //_search\n{}", false),
        ("POST /posts//_search\n{}", false),
        ("POST /posts/_search/\n{}", false),
        ("POST /posts%2F_doc/_search\n{}", false),
        ("POST /posts/%5Fdoc/_search\n{}", false),
        ("GET /posts\\_search", false),
        ("GET posts/_search", false),
        ("GET /posts/_search#x", false),
        ("GET", false),
        // The SQL plugins only get reads, whatever the method.
        ("GET /_sql?sql=DELETE%20FROM%20posts", false),
        ("GET /_sql?format=json&sql=delete+from+posts", false),
        ("POST /_sql\n{\"sql\":\"DELETE FROM posts\"}", false),
        ("POST /_sql\n\"DELETE FROM posts\"", false),
        ("POST /_sql\nDELETE FROM posts", false),
        ("GET /_nlpcn/sql?sql=DELETE%20FROM%20posts", false),
        // A body that is not JSON is not sent.
        ("POST /posts/_search\n{not json", false),
    ];

    /// `classify` answers `select` for exactly the `#!rest` requests the
    /// guard lets through.
    #[test]
    fn classify_rest_follows_the_table() {
        for (text, read) in REST_CASES {
            let q = Query {
                mode: QueryMode::Rest,
                body: text.to_string(),
            };
            let expected = if *read { "select" } else { "unknown" };
            assert_eq!(classify(&q), expected, "{text:?}");
        }
    }

    /// `Client::rest` refuses a request that is not a read before anything
    /// goes on the wire (`InvalidParams`), and sends one that is (which then
    /// fails to connect, since nothing listens there).
    #[test]
    fn rest_guard_follows_the_table() {
        crate::test_support::block_on(async {
            for (text, read) in REST_CASES {
                let client = Client::connect(&Endpoint::from_url(UNREACHABLE))
                    .await
                    .expect("client");
                let q = Query {
                    mode: QueryMode::Rest,
                    body: text.to_string(),
                };

                let err = client.rest(q).await.expect_err(text);
                let refused = err.code == crate::error::ErrorCode::InvalidParams;
                assert_eq!(refused, !read, "{text:?}: {}", err.message);
            }
        })
    }

    #[test]
    fn get_mapping_success() {
        crate::test_support::block_on(async {
            let client = Client::connect(&Endpoint::from_url(
                "http://elastic:secret@123@localhost:9200",
            ))
            .await;
            assert!(client.is_ok(), "{:?}", client);

            let index_name = "posts";
            let resp = client.unwrap().get_mapping(index_name).await;
            assert!(resp.is_ok(), "{:?}", resp);
        })
    }

    #[test]
    fn execute_sql_success() {
        crate::test_support::block_on(async {
            let tcs = [TestCase {
                q: Query {
                    mode: QueryMode::Sql,
                    body: r"SELECT * FROM posts".to_string(),
                },
            }];

            for tc in tcs {
                let client = Client::connect(&Endpoint::from_url(
                    "http://elastic:secret@123@localhost:9200",
                ))
                .await;
                assert!(client.is_ok(), "{:?}", client);

                let resp = client.unwrap().execute_sql(tc.q, None).await;
                assert!(resp.is_ok(), "{:?}", resp);
            }
        })
    }

    #[test]
    fn execute_esql_success() {
        crate::test_support::block_on(async {
            let tcs = [
                TestCase {
                    q: Query {
                        mode: QueryMode::Esql,
                        body: "FROM posts | WHERE author LIKE \"*Erwin*\" | KEEP author, content"
                            .to_string(),
                    },
                },
                TestCase {
                    q: Query {
                        mode: QueryMode::Esql,
                        body:
                            "FROM posts \n| WHERE author LIKE \"*Erwin*\" \n| KEEP author, content"
                                .to_string(),
                    },
                },
            ];

            for tc in tcs {
                let client = Client::connect(&Endpoint::from_url(
                    "http://elastic:secret@123@localhost:9200",
                ))
                .await;
                assert!(client.is_ok(), "{:?}", client);

                let resp = client.unwrap().execute_esql(tc.q).await;
                assert!(resp.is_ok(), "{:?}", resp);
            }
        })
    }

    #[test]
    fn execute_rest_search_success() {
        crate::test_support::block_on(async {
            let tcs = [
                TestCase {
                    q: Query {
                        mode: QueryMode::Rest,
                        body: "POST /posts/_search\n{\"_source\":[\"author\",\"content\"],\"query\":{\"wildcard\":{\"author\":{\"value\":\"*Erwin*\"}}}}"
                            .to_string(),
                    },
                },
            ];

            for tc in tcs {
                let client = Client::connect(&Endpoint::from_url(
                    "http://elastic:secret@123@localhost:9200",
                ))
                .await;
                assert!(client.is_ok(), "{:?}", client);

                let resp = client.unwrap().rest(tc.q).await;
                assert!(resp.is_ok(), "{:?}", resp);
            }
        })
    }
}
