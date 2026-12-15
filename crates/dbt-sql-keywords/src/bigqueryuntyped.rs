pub use crate::generated::bigqueryuntyped::*;

/// Keywords that can be a bare function name, but not a bare column name.
///
/// Empty: this dialect does not have this keyword category.
pub static FUNC_NAME_KEYWORDS: &[&str] = &[];

/// Keywords that can be a bare type name, but not a bare column name.
///
/// Empty: this dialect does not have this keyword category.
pub static TYPE_NAME_KEYWORDS: &[&str] = &[];
