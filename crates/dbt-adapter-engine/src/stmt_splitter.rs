use std::fmt::Debug;

use dbt_adapter_core::AdapterType;

/// Trait for SQL statement splitting functionality
pub trait StmtSplitter: Send + Sync + Debug {
    /// Split a SQL string into individual statements
    ///
    /// The implementation should:
    /// - Split the SQL into individual statements based on delimiters
    /// - Handle dialect-specific syntax correctly
    /// - Return subslices of `sql` with the delimiters and the surrounding
    ///   whitespace of the input removed.
    fn split<'i>(&self, sql: &'i str, adapter_type: AdapterType) -> Vec<&'i str>;

    /// Determine if a SQL string is either empty or only contains a comment
    fn is_empty(&self, sql: &str, adapter_type: AdapterType) -> bool;

    /// Drop the trailing statement terminator from a rendered node body so it
    /// can be spliced into a wrapping query.
    ///
    /// `sql` is returned untouched unless it holds exactly one non-empty
    /// statement: multi-statement bodies keep their terminators, and so do
    /// bodies that are entirely empty or comment-only.
    fn strip_trailing_statement_terminator<'i>(
        &self,
        sql: &'i str,
        adapter_type: AdapterType,
    ) -> &'i str {
        // Skip splitting, which dominates the cost of this call.
        if !sql.contains(';') {
            return sql;
        }

        let mut statements = self
            .split(sql, adapter_type)
            .into_iter()
            .filter(|stmt| !self.is_empty(stmt, adapter_type));

        match (statements.next(), statements.next()) {
            // Rewrite only when a terminator was actually dropped, so a body
            // without one keeps its original whitespace byte for byte.
            (Some(only), None) if only != sql.trim() => only,
            _ => sql,
        }
    }
}
