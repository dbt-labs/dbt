use std::collections::btree_map::Iter;
use std::fmt::Debug;

use dbt_adapter_core::AdapterType;
use dbt_yaml::{ShouldBe, Spanned};
use serde::Serialize;
use serde::de::DeserializeOwned;

/// Common interface for configs that have completed the resolution pipeline.
///
/// Implemented by every `Resolved*Config` config type (generated via `#[derive(Resolvable)]`) and by
/// trivially-resolved configs that implement it directly. All required fields are guaranteed
/// to be set — `enabled()` always returns `bool`, never `Option<bool>`.
///
/// The optional capability methods (`get_pre_hook`, `get_post_hook`, `get_static_analysis`)
/// default to `None` and are overridden only by config types that have those fields.
pub trait ResolvedConfig {
    fn enabled(&self) -> bool;
    fn get_pre_hook(&self) -> Option<&crate::schemas::common::Hooks> {
        None
    }
    fn get_post_hook(&self) -> Option<&crate::schemas::common::Hooks> {
        None
    }
    fn get_static_analysis(&self) -> Option<Spanned<dbt_common::io_args::StaticAnalysisKind>> {
        None
    }
}

/// Full config resolution lifecycle protocol.
///
/// Implement this on every config type that participates in the resolution pipeline.
/// The four lifecycle steps, in order:
/// 1. `default_to` — inherit unset fields from a parent config of the same type
/// 2. `apply_package_defaults` — seed package-level values (e.g. quoting) once per package
/// 3. `apply_resolve_defaults` — fill in runtime values (e.g. CLI flags) after all layers merge
/// 4. `finalize` — consume self and produce `Self::Resolved`, the post-resolution type
///
/// For configs with fields that need `Option<T>` → `T` promotion in the resolved type, use
/// `#[derive(Resolvable)]` to generate the `Resolved*Config` struct and `finalize_resolved()` helper.
/// For trivially-resolved configs (no fields to promote), implement `ResolvedConfig` directly
/// on the struct and set `type Resolved = Self`.
pub trait ResolvableConfig<T>:
    Serialize + DeserializeOwned + Default + Debug + Clone + Send + Sync
{
    /// Post-resolution type returned by `finalize()`.
    ///
    /// For configs with promoted fields use the `#[derive(Resolvable)]`-generated `Resolved*Config` struct.
    /// For trivially-resolved configs set `type Resolved = Self` and impl `ResolvedConfig` directly.
    type Resolved: Send + Sync + ResolvedConfig + Clone;

    /// Values seeded into the root config before parent→child resolution within a package
    /// (e.g. quoting, sync). Applied once per package; cross-package defaults belong in `finalize`.
    /// Use `()` for configs that need no package-level seeding.
    type PackageDefaults;

    /// Runtime values applied after all layers are merged and the root overlay is applied, just
    /// before `finalize()`. Supplied via `ProjectConfigResolver::with_resolve_defaults`.
    ///
    /// Use `()` for configs that need no post-resolution defaults.
    /// Use `StaticAnalysisKind` for configs that carry a `static_analysis` field.
    ///
    /// For fields with a fixed compile-time default (i.e. not dependent on runtime inputs),
    /// prefer the `#[resolved(promote, default = expr)]` or `#[resolved(promote)]` macro
    /// attributes on the struct instead of implementing `apply_resolve_defaults`.
    type ResolveDefaults: Default + Clone + Send + Sync;

    fn default_to(&mut self, parent: &T);

    /// Returns whether this node is enabled, defaulting to `true` if unset.
    fn get_enabled_with_default(&self) -> bool;

    /// The explicitly-configured `enabled` value, or `None` when unset. Unlike
    /// `get_enabled_with_default`, this distinguishes unset from an explicit `true`.
    fn get_enabled(&self) -> Option<bool> {
        None
    }

    /// This layer's own `+adapter`, or `None` when unset or for a type without one.
    fn get_adapter(&self) -> Option<AdapterType> {
        None
    }

    fn apply_package_defaults(&mut self, defaults: Self::PackageDefaults);

    /// Canonicalizes adapter config aliases for this layer, mirroring dbt-core's
    /// `credentials.translate_aliases` call in `_update_from_config`
    /// (`core/dbt/context/context_config.py:222`). Called once per config layer, before
    /// `default_to` merging, so an alias key in a less specific layer and its canonical key in a
    /// more specific one merge by ordinary precedence.
    ///
    /// Only covers aliases whose canonical field already exists as a typed field on `Self`
    /// (e.g. Databricks' `catalog` -> `database`): this hook runs on an already-typed `Self`, so
    /// it can move a value between two fields but cannot conjure a field for an alias that has
    /// none of its own (e.g. Databricks' `target_catalog`, or postgres/redshift's `dbname`).
    /// Those resolve only where a *raw* config-key rename is still possible before typing --
    /// currently just the inline `{{ config(...) }}` layer
    /// (`dbt_adapter_core::config_aliases::canonicalize_config_keys_except` in
    /// `ParseConfig::apply_config`) -- so the same alias authored in `dbt_project.yml` or a
    /// schema.yml `config:` block remains an unrecognized key. See
    /// `test_snapshot_target_catalog_in_project_yml_is_unrecognized_key` and
    /// `test_dbname_in_project_yml_is_unrecognized_key` (`dbt-parser/src/dbt_project_config.rs`)
    /// for the pinned, `#[ignore]`d gap.
    ///
    /// `alias_adapter` is the node's adapter (the `--adapter` override, else its untranslated
    /// `+adapter:`, else the adapter it inherits) when the target declares it, else the target's
    /// default.
    ///
    /// The aliases this hook translates are listed by [`Self::typed_alias_keys`].
    fn canonicalize_adapter_aliases(&mut self, _alias_adapter: AdapterType) {}

    /// The raw aliases `canonicalize_adapter_aliases` translates, which a raw rename must keep.
    fn typed_alias_keys() -> &'static [&'static str] {
        &[]
    }

    /// Called after all config layers (project, properties, inline) are merged and the root
    /// overlay is applied, but before `finalize()`. Use this to fill in fields that must always
    /// have a value but are not set by `apply_package_defaults` for dependency packages.
    fn apply_resolve_defaults(&mut self, _defaults: Self::ResolveDefaults) {}

    /// Forces `enabled` to `false` unconditionally.
    fn disable(&mut self);

    /// Consumes self and returns the resolved type.
    fn finalize(self) -> Self::Resolved
    where
        Self: Sized;
}

/// Yaml configs that can contain nested child configs of the same type.
pub trait TypedRecursiveConfig: Clone {
    /// Returns the type name of the config, e.g., "model", "source", etc.
    fn type_name() -> &'static str;

    /// Returns an iterator over the child configs.
    fn iter_children(&self) -> Iter<'_, String, ShouldBe<Self>>;

    /// Returns whether this level of the recursive config sets any config fields.
    /// This is just an approximation, since we can't reliably tell at this level if someone
    /// explicitly set a config field to its default.
    fn has_set_fields(&self) -> bool;
}
