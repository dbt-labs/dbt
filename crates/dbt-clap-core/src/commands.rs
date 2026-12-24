use std::any::Any;
use std::borrow::Cow;
use std::fmt;

use clap::error::ErrorKind;
use dbt_common::FsResult;
use dbt_common::io_args::{EvalArgs, FsCommand, Phases, StaticAnalysisKind, SystemArgs};
use dbt_common::telemetry_command::TelemetryCommand;
use strum_macros::{Display, IntoStaticStr};

use crate::telemetry::{self, ArgDescriptor::*};
use crate::{
    BuildArgs, CheckArgs, CleanArgs, CloneArgs, CommonArgs, CompileArgs, CompletionsArgs,
    DebugArgs, DepsArgs, DocsArgs, FreshnessArgs, InitArgs, InternalArgs, ListArgs, LoginArgs,
    ManArgs, ParseArgs, RetryArgs, RunArgs, RunOperationArgs, SeedArgs, ShowArgs, SnapshotArgs,
    SourceArgs, StateArgs, TestArgs,
};

#[derive(clap::Subcommand, Debug, Clone, Display, IntoStaticStr)]
pub enum CoreCommand {
    /// Initialize a new dbt project
    Init(InitArgs),
    /// Install package dependencies
    Deps(DepsArgs),
    /// Parse models
    Parse(ParseArgs),
    /// List selected nodes
    List(ListArgs),
    /// List selected nodes (alias for list)
    Ls(ListArgs),
    /// Compile models
    Compile(CompileArgs),
    /// Run project quality checks against the dbt metadata index
    Check(CheckArgs),
    /// Run models
    Run(RunArgs),
    /// Run the named macro with any supplied arguments
    RunOperation(RunOperationArgs),
    /// Test models
    Test(TestArgs),
    /// Seed models
    Seed(SeedArgs),
    /// Run snapshot models
    Snapshot(SnapshotArgs),
    /// Show a preview of the selected nodes
    Show(ShowArgs),
    /// Build seeds, models and tests
    Build(BuildArgs),
    /// Remove target directories
    Clean(CleanArgs),
    /// Run sources subcommands
    Source(SourceArgs),
    /// Check freshness of resources
    Freshness(FreshnessArgs),
    /// Create clones of selected nodes
    Clone(CloneArgs),
    /// Create reference documentation
    Man(ManArgs),
    /// Profile connection debugging
    Debug(DebugArgs),
    /// Retry failed nodes from the previous run
    Retry(RetryArgs),
    /// Generate and serve documentation
    Docs(DocsArgs),
    /// Authenticate with dbt platform
    Login(LoginArgs),
    /// dbt State utilities
    State(StateArgs),
    /// Generate shell completion scripts
    #[clap(hide = true)]
    Completions(CompletionsArgs),
    /// Undocumented plumbing commands
    #[clap(hide = true)]
    Internal(InternalArgs),
}

impl CoreCommand {
    pub const fn as_command(&self) -> FsCommand {
        use CoreCommand::*;
        match self {
            Init(..) => FsCommand::Init,
            Deps(..) => FsCommand::Deps,
            Parse(..) => FsCommand::Parse,
            List(..) => FsCommand::List,
            Ls(..) => FsCommand::List,
            Compile(..) => FsCommand::Compile,
            Check(..) => FsCommand::Check,
            Run(..) => FsCommand::Run,
            RunOperation(..) => FsCommand::RunOperation,
            Seed(..) => FsCommand::Seed,
            Snapshot(..) => FsCommand::Snapshot,
            Test(..) => FsCommand::Test,
            Build(..) => FsCommand::Build,
            Clone(..) => FsCommand::Clone,
            Clean(..) => FsCommand::Clean,
            Source(..) => FsCommand::Source,
            Freshness(..) => FsCommand::Freshness,
            Show(..) => FsCommand::Show,
            Man(..) => FsCommand::Man,
            Debug(..) => FsCommand::Debug,
            Retry(..) => FsCommand::Retry,
            Docs(..) => FsCommand::Docs,
            Login(..) => FsCommand::Login,
            State(..) => FsCommand::State,
            Completions(..) => FsCommand::Completions,
            Internal(..) => FsCommand::Internal,
        }
    }

    pub const fn name(&self) -> &'static str {
        self.as_command().as_str()
    }

    pub fn common_args(&self) -> &CommonArgs {
        use CoreCommand::*;
        match self {
            Init(args) => &args.common_args,
            Deps(args) => &args.common_args,
            List(args) => &args.common_args,
            Ls(args) => &args.common_args,
            Parse(args) => &args.common_args,
            Compile(args) => &args.common_args,
            Check(args) => &args.common_args,
            Run(args) => &args.common_args,
            RunOperation(args) => &args.common_args,
            Seed(args) => &args.common_args,
            Snapshot(args) => &args.common_args,
            Test(args) => &args.common_args,
            Build(args) => &args.common_args,
            Clone(args) => &args.common_args,
            Clean(args) => &args.common_args,
            Source(args) => args.common_args(),
            Freshness(args) => &args.common_args,
            Show(args) => &args.common_args,
            Man(args) => &args.common_args,
            Debug(args) => &args.common_args,
            Retry(args) => &args.common_args,
            Docs(args) => &args.common_args,
            Login(args) => &args.common_args,
            State(args) => &args.common_args,
            Completions(args) => &args.common_args,
            Internal(args) => args.common_args(),
        }
    }

    pub fn static_analysis(&self) -> Option<StaticAnalysisKind> {
        use CoreCommand::*;
        match self {
            Init(_) => None,
            Deps(_) => None,
            Parse(_) => None,
            List(_) => None,
            Ls(_) => None,
            Compile(compile_args) => compile_args.static_analysis,
            Check(check_args) => check_args.static_analysis,
            Run(run_args) => run_args.static_analysis,
            RunOperation(_) => None,
            Test(test_args) => test_args.static_analysis,
            Seed(seed_args) => seed_args.static_analysis,
            Snapshot(snapshot_args) => snapshot_args.static_analysis,
            Show(show_args) => show_args.static_analysis,
            Build(build_args) => build_args.static_analysis,
            Clean(_) => None,
            Source(_) => None,
            Freshness(_) => None,
            Clone(_) => None,
            Man(_) => None,
            Debug(_) => None,
            Retry(retry_args) => retry_args.static_analysis,
            Docs(_) => None,
            Login(_) => None,
            State(_) => None,
            Completions(_) => None,
            Internal(_) => None,
        }
    }

    /// Returns whether the command was invoked with `--full-refresh`, for the
    /// commands that support the flag; `false` for all others.
    pub fn full_refresh(&self) -> bool {
        use CoreCommand::*;
        match self {
            Compile(compile_args) => compile_args.full_refresh,
            Run(run_args) => run_args.full_refresh,
            Seed(seed_args) => seed_args.full_refresh,
            Build(build_args) => build_args.full_refresh,
            Clone(clone_args) => clone_args.full_refresh,
            _ => false,
        }
    }
}

pub trait AbstractExtensionCommand: Send + Sync + fmt::Debug + Any {
    /// The canonical name of the command as used on the command line.
    fn name(&self) -> &'static str;

    /// Format anonymous telemetry from this command's typed arguments.
    fn telemetry_command(&self) -> TelemetryCommand;

    // virtualized support for Clone, and Display
    fn clone_box(&self) -> Box<dyn AbstractExtensionCommand>;
    fn display_fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;

    // fn as_any<'a>(&'a self) -> &'a dyn Any;
    fn as_any(&self) -> &dyn Any;
    fn as_any_mut(&mut self) -> &mut dyn Any;
    fn into_any(self: Box<Self>) -> Box<dyn Any>;

    /// Command must be executed within the context of a dbt project.
    ///
    /// Some commands operate without project context, while others must be run in a project
    /// directory.
    fn is_project_command(&self) -> bool;

    // TODO: this list of required methods should eventually shrink as we improve the design
    fn to_eval_args(&self, common_args: &CommonArgs, system_arg: SystemArgs) -> FsResult<EvalArgs>;
    fn common_args(&self) -> CommonArgs;
    fn stage(&self) -> Phases;
    fn as_command(&self) -> FsCommand;
    fn extend_cli_options(&self, options: &mut Vec<String>);
    fn sample_select(&self) -> Option<Vec<String>>;
    fn sample_exclude(&self) -> Option<Vec<String>>;
}

#[allow(clippy::large_enum_variant)] // the CoreCommand is expected to be much larger than a [Box].
pub enum Command {
    Core(CoreCommand),
    Extension(Box<dyn AbstractExtensionCommand>),
}

impl Command {
    pub fn name(&self) -> &'static str {
        match self {
            Command::Core(cmd) => cmd.name(),
            Command::Extension(cmd) => cmd.name(),
        }
    }

    pub fn telemetry_command(&self) -> TelemetryCommand {
        match self {
            Self::Core(command) => TelemetryCommand::bare_static(command.into()),
            Self::Extension(command) => command.telemetry_command(),
        }
    }
}

impl Clone for Command {
    fn clone(&self) -> Self {
        use Command::*;
        match self {
            Core(cmd) => Core(cmd.clone()),
            Extension(cmd) => Extension(cmd.clone_box()),
        }
    }
}

impl fmt::Debug for Command {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Command::Core(cmd) => write!(f, "Core({cmd:?})"),
            Command::Extension(cmd) => {
                let cmd = &cmd as &dyn fmt::Debug;
                write!(f, "Extension({cmd:?})")
            }
        }
    }
}

impl fmt::Display for Command {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Command::Core(cmd) => <CoreCommand as fmt::Display>::fmt(cmd, f),
            Command::Extension(cmd) => cmd.display_fmt(f),
        }
    }
}

pub trait ExtensionCommandParser: Send + Sync {
    /// Convert the `ArgMatches` that `clap` generated into a [Box<dyn ExtensionCommand>].
    #[allow(clippy::wrong_self_convention)]
    fn from_arg_matches_mut(
        &self,
        _arg_matches: &mut clap::ArgMatches,
    ) -> Result<Box<dyn AbstractExtensionCommand>, clap::Error> {
        Err(clap::Error::raw(
            ErrorKind::MissingSubcommand,
            "a subcommand is required but one was not provided",
        ))
    }

    /// Append to the [`clap::Command`] used to parse a command line invocation
    /// that supports extension commands.
    fn augment_subcommands(&self, app: clap::Command) -> clap::Command {
        app
    }

    /// Test whether this parser can parse a specific extension subcommand
    fn has_subcommand(&self, name: &str) -> bool;

    /// [telemetry::ArgDescriptor] for the arg ids these commands add, keyed by
    /// clap arg id. Ids the core commands already describe must not be repeated.
    fn arg_descriptors(&self) -> Cow<'static, [(&'static str, telemetry::ArgDescriptor)]>;
}

pub struct CommandParser {
    extension_command_parser: Box<dyn ExtensionCommandParser>,
}

impl CommandParser {
    pub fn new(extension_command_parser: Box<dyn ExtensionCommandParser>) -> Self {
        Self {
            extension_command_parser,
        }
    }

    /// Convert the `ArgMatches` that `clap` generated into a [Command].
    pub fn from_arg_matches_mut(
        &self,
        arg_matches: &mut clap::ArgMatches,
    ) -> Result<Command, clap::Error> {
        let res = <CoreCommand as clap::FromArgMatches>::from_arg_matches(arg_matches);
        match res {
            Ok(_) => {
                // Ignore the successfully parsed result and repeat the parsing,
                // but mutating arg_matches this time to ensure matches are consumed.
                let core_command =
                    <CoreCommand as clap::FromArgMatches>::from_arg_matches_mut(arg_matches)?;
                Ok(Command::Core(core_command))
            }
            Err(err) => {
                if err.kind() == ErrorKind::InvalidSubcommand {
                    let extension_command = self
                        .extension_command_parser
                        .from_arg_matches_mut(arg_matches)?;
                    Ok(Command::Extension(extension_command))
                } else {
                    Err(err)
                }
            }
        }
    }

    /// Append to [`clap::Command`] so it can instantiate `Command` via
    /// [`CommandParser::from_arg_matches_mut`]
    pub fn augment_subcommands(&self, app: clap::Command) -> clap::Command {
        let app = <CoreCommand as clap::Subcommand>::augment_subcommands(app);
        self.extension_command_parser.augment_subcommands(app)
    }

    /// Test whether we can parse a specific subcommand
    pub fn has_subcommand(&self, name: &str) -> bool {
        <CoreCommand as clap::Subcommand>::has_subcommand(name)
            || self.extension_command_parser.has_subcommand(name)
    }

    /// [telemetry::ArgDescriptor] for every arg of the core and extension
    /// commands, keyed by clap arg id.
    pub fn arg_descriptors(&self) -> Cow<'static, [(&'static str, telemetry::ArgDescriptor)]> {
        /// [telemetry::ArgDescriptor] for every arg of the core commands, keyed by clap arg id.
        ///
        /// Selectors, paths and names are [telemetry::ArgDescriptor::Hash]. Ids, URLs,
        /// credentials and other free-form strings are [telemetry::ArgDescriptor::IsSet] or
        /// stricter; SQL and other user code is [telemetry::ArgDescriptor::Never]. An id shared
        /// by several args takes the strictest class any of them needs.
        const CORE_ARG_DESCRIPTORS: &[(&str, telemetry::ArgDescriptor)] = &[
            ("aggregate_tests", Value),
            ("all", Value),
            ("antlr_arena_limit_bytes", Value),
            ("antlr_parser_cache_hard_limit_bytes", Value),
            ("antlr_parser_cache_threshold_bytes", Value),
            ("antlr_parser_recursion_limit", Value),
            ("baseline", Value),
            ("beta_use_query_cache", Value),
            ("cache_selected_only", Value),
            ("check_all", Value),
            ("classify_with_warehouse_tags", Value),
            ("compile", Value),
            ("compute", Value),
            ("convert_views", Value),
            ("debug", Value),
            ("default_static_analysis", Value),
            ("defer", Value),
            ("dirty", Value),
            ("dry_run", Value),
            ("empty", Value),
            ("exclude_resource_type", Value),
            ("export_saved_queries", Value),
            ("export_to_otlp", Value),
            ("fail_fast", Value),
            ("favor_state", Value),
            ("force_node_selection", Value),
            ("full_refresh", Value),
            ("generate_info_schema", Value),
            ("history_days", Value),
            ("include_unverified", Value),
            ("indirect_selection", Value),
            ("internal_package_mode", Value),
            ("introspect", Value),
            ("json", Value),
            ("legacy_compile", Value),
            ("limit", Value),
            ("lock", Value),
            ("log_cache_events", Value),
            ("log_file_max_bytes", Value),
            ("log_format", Value),
            ("log_format_file", Value),
            ("log_level", Value),
            ("log_level_file", Value),
            ("macro_debugging", Value),
            ("manage_state", Value),
            ("maximum_seed_size_mib", Value),
            ("no_cache_selected_only", Value),
            ("no_compile", Value),
            ("no_debug", Value),
            ("no_defer", Value),
            ("no_deps", Value),
            ("_no_empty", Value),
            ("no_fail_fast", Value),
            ("no_favor_state", Value),
            ("no_generate_info_schema", Value),
            ("no_introspect", Value),
            ("no_log_cache_events", Value),
            ("no_macro_debugging", Value),
            ("no_manage_state", Value),
            ("no_open", Value),
            ("no_parallel", Value),
            ("no_partial_load", Value),
            ("no_partial_parse", Value),
            ("no_partial_parse_file_diff", Value),
            ("no_populate_cache", Value),
            ("no_print", Value),
            ("no_quiet", Value),
            ("no_rewrite", Value),
            ("no_send_anonymous_usage_stats", Value),
            ("no_static_parser", Value),
            ("no_use_colors", Value),
            ("no_use_colors_file", Value),
            ("no_use_experimental_parser", Value),
            ("no_use_fast_test_edges", Value),
            ("no_use_v2_parser", Value),
            ("no_version_check", Value),
            ("no_warn_error", Value),
            ("no_write_index", Value),
            ("no_write_json", Value),
            ("no_write_lineage", Value),
            ("output", Value),
            ("partial_load", Value),
            ("partial_parse", Value),
            ("partial_parse_file_diff", Value),
            ("phase", Value),
            ("populate_cache", Value),
            ("port", Value),
            ("pre_schema", Value),
            ("print", Value),
            ("printer_width", Value),
            ("quiet", Value),
            ("require_hub_verified_downloads", Value),
            ("run_cache_mode", Value),
            ("schema", Value),
            ("send_anonymous_usage_stats", Value),
            ("shell", Value),
            ("show", Value),
            ("show_all_deprecations", Value),
            ("skip_checks", Value),
            ("skip_generic_tests", Value),
            ("skip_private_deps", Value),
            ("skip_profile_setup", Value),
            ("skip_redundant_tests", Value),
            ("skip_semantic_manifest_validation", Value),
            ("skip_unreferenced_table_check", Value),
            ("skip_write_msgpack_if_exist", Value),
            ("snowflake", Value),
            ("static_analysis", Value),
            ("static_parser", Value),
            ("store_failures", Value),
            ("summary", Value),
            ("switch", Value),
            ("threads", Value),
            ("time_machine_mode", Value),
            ("time_machine_ordering", Value),
            ("unchecked", Value),
            ("upgrade", Value),
            ("use_colors", Value),
            ("use_colors_file", Value),
            ("use_experimental_parser", Value),
            ("use_fast_test_edges", Value),
            ("use_v2_compatible_package_downloads", Value),
            ("use_v2_parser", Value),
            ("v2_upgrade", Value),
            ("validate", Value),
            ("verbose", Value),
            ("verify_partial_load", Value),
            ("verify_partial_parse", Value),
            ("version_check", Value),
            ("warehouse_size", Value),
            ("warn_error", Value),
            ("write_catalog", Value),
            ("write_index", Value),
            ("write_json", Value),
            ("write_lineage", Value),
            ("write_metadata", Value),
            ("yes", Value),
            ("adapter", IsSet),
            // A bool on `debug`. An extension command uses the id for free-form values.
            ("connection", IsSet),
            ("duckdb_cdn_base", IsSet),
            ("event_time_end", IsSet),
            ("event_time_start", IsSet),
            ("host", IsSet),
            ("info", IsSet),
            ("invocation_id", IsSet),
            ("output_keys", IsSet),
            ("package_manager", IsSet),
            ("parent_span_id", IsSet),
            ("query_id", IsSet),
            ("resource_type", IsSet),
            ("sample", IsSet),
            ("task_cache_url", IsSet),
            ("add_package", Hash),
            ("check_names", Hash),
            ("dbt_replay", Hash),
            ("defer_state", Hash),
            ("exclude", Hash),
            ("files", Hash),
            ("fs_record", Hash),
            ("fs_replay", Hash),
            ("index_dir", Hash),
            ("info_schema_dir", Hash),
            ("internal_packages_install_path", Hash),
            ("log_file", Hash),
            ("log_path", Hash),
            ("MACRO", Hash),
            ("metadata_dir", Hash),
            ("node_targets", Hash),
            ("otel_file_name", Hash),
            ("otel_parquet_file_name", Hash),
            ("output_dir", Hash),
            ("packages_install_path", Hash),
            ("partial_parse_file_path", Hash),
            ("path", Hash),
            ("profile", Hash),
            ("profiles_dir", Hash),
            ("project_dir", Hash),
            ("project_name", Hash),
            ("record_timing_info", Hash),
            ("run_results", Hash),
            ("sampled", Hash),
            ("select", Hash),
            ("selector", Hash),
            ("state", Hash),
            ("target", Hash),
            ("target_path", Hash),
            ("time_machine_path", Hash),
            ("beta_features", Count),
            ("vars", Count),
            ("warn_error_options", Count),
            // Mirrors `dbt_skills::AiProvider::ALL`.
            (
                "ai_provider",
                Allowlist(&["claude", "codex", "cursor", "gemini", "openai", "wizard"]),
            ),
            ("with_sample", Allowlist(&["default"])),
            ("args", Never),
            ("inline", Never),
            ("sql", Never),
        ];

        let extension = self.extension_command_parser.arg_descriptors();
        if extension.is_empty() {
            return Cow::Borrowed(CORE_ARG_DESCRIPTORS);
        }
        let mut all = CORE_ARG_DESCRIPTORS.to_vec();
        all.extend_from_slice(&extension);
        Cow::Owned(all)
    }
}
