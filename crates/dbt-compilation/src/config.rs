/// Common configuration for compilation pipeline
#[derive(Clone)]
pub struct CompilationConfig {
    /// Disables local compute checks
    pub disable_local_compute_checks: bool,
    /// When hydrating schemas, use the resolver state's view of the world
    pub use_resolver_state_deps: bool,
    /// When true, disables checking versions
    pub no_version_check: bool,
    /// When true, the schedule used when initializing
    /// a schema store is for all nodes in the project.
    pub use_full_schema_store: bool,
    /// Whether to return freed heap memory to the OS after parsing
    pub release_free_heap_after_parse: bool,
}

impl Default for CompilationConfig {
    fn default() -> Self {
        Self {
            disable_local_compute_checks: false,
            use_resolver_state_deps: false,
            no_version_check: false,
            use_full_schema_store: false,
            release_free_heap_after_parse: true,
        }
    }
}
