//! Anonymous usage telemetry for CLI args: what it may record about each arg,
//! and what it recorded for a parsed command line.

/// What anonymous usage telemetry may record about a CLI arg.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArgDescriptor {
    /// The value as-is. Only for bools, enums and numbers.
    Value,
    /// Whether the arg was set, not its value.
    IsSet,
    /// A hash of each value, so different values can be told apart without
    /// being seen. For selectors, names and paths.
    Hash,
    /// The number of entries, e.g. keys in `--vars`.
    Count,
    /// Each value that is in the list, ignoring case, as the list spells it;
    /// any other value only as set.
    Allowlist(&'static [&'static str]),
    /// Nothing, not even whether the arg was set.
    Never,
}

/// What telemetry records about one parsed arg, after its [ArgDescriptor] is
/// applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArgUsage {
    /// The part of the arg's value its [ArgDescriptor] allows, as text:
    ///
    /// - [ArgDescriptor::Value]: bools as `true` or `false`, fixed choices by
    ///   their canonical name, other values as given. Several values are
    ///   joined with `,`.
    /// - [ArgDescriptor::Count]: the number of keys of a map such as `--vars`,
    ///   of codes listed in `--warn-error-options`, otherwise of values given.
    /// - [ArgDescriptor::Allowlist]: the values that are in the list, joined
    ///   with `,`. Empty when none is.
    /// - [ArgDescriptor::Hash]: `h:` and the SHA-256 hex of each value, joined
    ///   with `,`.
    /// - [ArgDescriptor::IsSet]: always empty.
    pub value: String,
    /// Whether the value was given on the command line or in an environment
    /// variable. `false` when it is the arg's default.
    pub user_set: bool,
}
