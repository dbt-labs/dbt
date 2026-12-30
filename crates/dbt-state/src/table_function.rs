//! Resolves the tables that table-valued function calls read, through the
//! dbt State service's `ExtractTableReferences` RPC.
//!
//! The service decides which functions it can resolve, and to which table.
//! Any incomplete result fails the whole resolution, and the caller runs the
//! node without State.

use std::collections::BTreeSet;

use dbt_common::collections::SccHashMap;
use dbt_common::tracing::dbt_emit::emit_debug_log_message;
use dbt_frontend_common::table_functions::TableFunctionReference;

use crate::proto::query_cache::{ExtractTableReferencesRequest, SqlTableReferences};
use crate::service_client::RunCacheServiceClient;

/// A table that the service resolved a call to.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ResolvedTableFunctionSource {
    pub catalog: String,
    pub schema: String,
    pub table: String,
}

/// `(dialect, default_catalog, default_schema, call sql)`.
type ResolutionKey = (String, String, String, String);

/// Run-scoped memo of resolved calls: the sources a call resolved to, or
/// `None` if the service could not resolve it. Only results of successful
/// RPCs are stored.
#[derive(Default)]
pub struct TableFunctionResolutions {
    resolved: SccHashMap<ResolutionKey, Option<BTreeSet<ResolvedTableFunctionSource>>>,
}

/// Every source the calls read, or `None` if any call cannot be resolved.
///
/// All calls are qualified with the node's defaults, the ones its submit
/// request sends, including calls found in the views it reads. An unqualified
/// call in a view with other defaults then names a different table than the
/// service derives from that view, and the service runs the node without
/// State.
pub async fn resolve_table_functions(
    client: &dyn RunCacheServiceClient,
    resolutions: &TableFunctionResolutions,
    dialect: &str,
    default_catalog: &str,
    default_schema: &str,
    calls: &BTreeSet<TableFunctionReference>,
) -> Option<BTreeSet<ResolvedTableFunctionSource>> {
    let mut sources = BTreeSet::new();
    // Calls not in the memo yet, all sent in one request.
    let mut pending: Vec<&str> = Vec::new();
    for call in calls {
        let Some(sql) = call.sql.as_deref() else {
            emit_debug_log_message(format!(
                "dbt State service: the call text of `{}` is unknown, so the table it reads cannot be resolved",
                call.name
            ));
            return None;
        };
        let key = resolution_key(dialect, default_catalog, default_schema, sql);
        match resolutions
            .resolved
            .read_sync(&key, |_, found| found.clone())
        {
            Some(Some(found)) => sources.extend(found),
            Some(None) => return None,
            None => pending.push(sql),
        }
    }
    if pending.is_empty() {
        return Some(sources);
    }
    let request = ExtractTableReferencesRequest {
        dialect: dialect.to_string(),
        sqls: pending
            .iter()
            .map(|sql| format!("SELECT * FROM {sql}"))
            .collect(),
        default_catalog: default_catalog.to_string(),
        default_schema: Some(default_schema.to_string()),
    };
    let response = match client.extract_table_references(request).await {
        Ok(response) => response,
        Err(err) => {
            emit_debug_log_message(format!(
                "dbt State service: could not resolve the tables read by table-valued functions: {err}"
            ));
            return None;
        }
    };
    if response.results.len() != pending.len() {
        emit_debug_log_message(format!(
            "dbt State service: expected {} table reference results, got {}",
            pending.len(),
            response.results.len()
        ));
        return None;
    }
    let mut all_resolved = true;
    for (sql, result) in pending.iter().zip(&response.results) {
        let found = resolved_sources(result);
        match &found {
            Some(found) => sources.extend(found.iter().cloned()),
            None => {
                emit_debug_log_message(format!(
                    "dbt State service could not resolve the table read by `{sql}`"
                ));
                all_resolved = false;
            }
        }
        let key = resolution_key(dialect, default_catalog, default_schema, sql);
        resolutions.resolved.upsert_sync(key, found);
    }
    all_resolved.then_some(sources)
}

fn resolution_key(
    dialect: &str,
    default_catalog: &str,
    default_schema: &str,
    sql: &str,
) -> ResolutionKey {
    (
        dialect.to_string(),
        default_catalog.to_string(),
        default_schema.to_string(),
        sql.to_string(),
    )
}

/// The sources of one result, or `None` unless it is complete: parsed, with
/// no unresolved reference, and at least one reference of three parts.
fn resolved_sources(result: &SqlTableReferences) -> Option<BTreeSet<ResolvedTableFunctionSource>> {
    if !result.parsed || !result.unresolved_references.is_empty() || result.references.is_empty() {
        return None;
    }
    result
        .references
        .iter()
        .map(|reference| match reference.parts.as_slice() {
            [catalog, schema, table] => Some(ResolvedTableFunctionSource {
                catalog: catalog.clone(),
                schema: schema.clone(),
                table: table.clone(),
            }),
            _ => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use async_trait::async_trait;

    use super::*;
    use crate::proto::query_cache::{
        ConfirmExecutionRequest, ConfirmExecutionResponse, ExtractTableReferencesResponse,
        SubmitEnrichedSqlRequest, SubmitSqlResponse, SubmitValuesRequest, TableReference,
    };
    use crate::service_client::{ClientVersionStatus, RunCacheServiceError};

    type Reply = Result<ExtractTableReferencesResponse, RunCacheServiceError>;

    /// Records each request and answers with the queued replies, in order.
    struct MockClient {
        requests: Mutex<Vec<ExtractTableReferencesRequest>>,
        replies: Mutex<VecDeque<Reply>>,
    }

    impl MockClient {
        fn new(replies: impl IntoIterator<Item = Reply>) -> Self {
            Self {
                requests: Mutex::default(),
                replies: Mutex::new(replies.into_iter().collect()),
            }
        }

        fn requests(&self) -> Vec<ExtractTableReferencesRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl RunCacheServiceClient for MockClient {
        async fn validate_client_version(
            &self,
        ) -> Result<ClientVersionStatus, RunCacheServiceError> {
            Err(RunCacheServiceError::Disabled)
        }

        async fn submit_enriched_sql(
            &self,
            _request: SubmitEnrichedSqlRequest,
        ) -> Result<SubmitSqlResponse, RunCacheServiceError> {
            Err(RunCacheServiceError::Disabled)
        }

        async fn submit_values(
            &self,
            _request: SubmitValuesRequest,
        ) -> Result<SubmitSqlResponse, RunCacheServiceError> {
            Err(RunCacheServiceError::Disabled)
        }

        async fn confirm_execution(
            &self,
            _request: ConfirmExecutionRequest,
        ) -> Result<ConfirmExecutionResponse, RunCacheServiceError> {
            Err(RunCacheServiceError::Disabled)
        }

        async fn extract_table_references(
            &self,
            request: ExtractTableReferencesRequest,
        ) -> Result<ExtractTableReferencesResponse, RunCacheServiceError> {
            self.requests.lock().unwrap().push(request);
            self.replies
                .lock()
                .unwrap()
                .pop_front()
                .expect("no reply queued")
        }
    }

    fn call(sql: Option<&str>) -> TableFunctionReference {
        TableFunctionReference {
            name: "table_changes".to_string(),
            sql: sql.map(str::to_string),
        }
    }

    /// A parsed result with these references, each given by its parts.
    fn result(references: &[&[&str]]) -> SqlTableReferences {
        SqlTableReferences {
            parsed: true,
            references: references
                .iter()
                .map(|parts| TableReference {
                    parts: parts.iter().map(|p| p.to_string()).collect(),
                    fqn: String::new(),
                })
                .collect(),
            unresolved_references: vec![],
        }
    }

    fn reply(results: Vec<SqlTableReferences>) -> Reply {
        Ok(ExtractTableReferencesResponse { results })
    }

    fn source(catalog: &str, schema: &str, table: &str) -> ResolvedTableFunctionSource {
        ResolvedTableFunctionSource {
            catalog: catalog.to_string(),
            schema: schema.to_string(),
            table: table.to_string(),
        }
    }

    async fn resolve(
        client: &MockClient,
        resolutions: &TableFunctionResolutions,
        calls: &[TableFunctionReference],
    ) -> Option<BTreeSet<ResolvedTableFunctionSource>> {
        let calls = calls.iter().cloned().collect();
        resolve_table_functions(client, resolutions, "databricks", "cat", "sch", &calls).await
    }

    #[dbt_runtime::test]
    async fn resolves_every_call() {
        let client = MockClient::new([reply(vec![
            result(&[&["a", "b", "c"]]),
            result(&[&["cat", "sch", "t"]]),
        ])]);
        let found = resolve(
            &client,
            &TableFunctionResolutions::default(),
            &[
                call(Some("table_changes('a.b.c', 1)")),
                call(Some("table_changes('t', 1)")),
            ],
        )
        .await;
        assert_eq!(
            found,
            Some(BTreeSet::from([
                source("a", "b", "c"),
                source("cat", "sch", "t"),
            ]))
        );
        let requests = client.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].dialect, "databricks");
        assert_eq!(
            requests[0].sqls,
            [
                "SELECT * FROM table_changes('a.b.c', 1)",
                "SELECT * FROM table_changes('t', 1)",
            ]
        );
        assert_eq!(requests[0].default_catalog, "cat");
        assert_eq!(requests[0].default_schema.as_deref(), Some("sch"));
    }

    #[dbt_runtime::test]
    async fn sends_only_calls_not_yet_resolved() {
        let client = MockClient::new([
            reply(vec![result(&[&["cat", "sch", "a"]])]),
            reply(vec![result(&[&["cat", "sch", "b"]])]),
        ]);
        let resolutions = TableFunctionResolutions::default();
        let a = call(Some("table_changes('a', 1)"));
        let b = call(Some("table_changes('b', 1)"));
        assert_eq!(
            resolve(&client, &resolutions, std::slice::from_ref(&a)).await,
            Some(BTreeSet::from([source("cat", "sch", "a")]))
        );
        assert_eq!(
            resolve(&client, &resolutions, &[a, b]).await,
            Some(BTreeSet::from([
                source("cat", "sch", "a"),
                source("cat", "sch", "b"),
            ]))
        );
        let requests = client.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1].sqls, ["SELECT * FROM table_changes('b', 1)"]);

        // Every call is memoized now, so no request is sent.
        let calls = [
            call(Some("table_changes('a', 1)")),
            call(Some("table_changes('b', 1)")),
        ];
        assert!(resolve(&client, &resolutions, &calls).await.is_some());
        assert_eq!(client.requests().len(), 2);
    }

    #[dbt_runtime::test]
    async fn an_unresolved_call_is_memoized() {
        let unresolved = SqlTableReferences {
            unresolved_references: vec!["my_udtf(1)".to_string()],
            ..result(&[])
        };
        let client = MockClient::new([reply(vec![unresolved])]);
        let resolutions = TableFunctionResolutions::default();
        let calls = [call(Some("my_udtf(1)"))];
        assert_eq!(resolve(&client, &resolutions, &calls).await, None);
        assert_eq!(resolve(&client, &resolutions, &calls).await, None);
        assert_eq!(client.requests().len(), 1);
    }

    #[dbt_runtime::test]
    async fn fails_closed() {
        let one_call = [call(Some("table_changes('t', 1)"))];
        let cases: Vec<(&str, Vec<Reply>)> = vec![
            ("result count mismatch", vec![reply(vec![])]),
            (
                "not parsed",
                vec![reply(vec![SqlTableReferences {
                    parsed: false,
                    ..result(&[&["cat", "sch", "t"]])
                }])],
            ),
            (
                "unresolved references",
                vec![reply(vec![SqlTableReferences {
                    unresolved_references: vec!["x".to_string()],
                    ..result(&[&["cat", "sch", "t"]])
                }])],
            ),
            ("no references", vec![reply(vec![result(&[])])]),
            (
                "two-part reference",
                vec![reply(vec![result(&[&["sch", "t"]])])],
            ),
            ("rpc error", vec![Err(RunCacheServiceError::Disabled)]),
        ];
        for (case, replies) in cases {
            let client = MockClient::new(replies);
            let found = resolve(&client, &TableFunctionResolutions::default(), &one_call).await;
            assert_eq!(found, None, "{case}");
        }

        // A call without its text is never sent.
        let client = MockClient::new([]);
        let calls = [call(None)];
        let found = resolve(&client, &TableFunctionResolutions::default(), &calls).await;
        assert_eq!(found, None);
        assert!(client.requests().is_empty());

        // One unresolved call fails the others with it.
        let client = MockClient::new([reply(vec![result(&[&["cat", "sch", "t"]]), result(&[])])]);
        let calls = [
            call(Some("table_changes('t', 1)")),
            call(Some("table_changes('u', 1)")),
        ];
        let found = resolve(&client, &TableFunctionResolutions::default(), &calls).await;
        assert_eq!(found, None);
    }
}
