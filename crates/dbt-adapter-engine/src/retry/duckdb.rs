/// AWS's `athena` DuckDB extension can fail a statement that names a relation its
/// catalog cache did not have when the statement was planned (seen right after
/// `CREATE VIEW` or `athena_execute`), and asks for the statement to run again.
pub(super) fn is_stale_catalog_plan(message: &str) -> bool {
    message.contains("was not known to this catalog when the statement was planned")
}
