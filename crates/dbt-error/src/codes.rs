// use serde_repr::{Deserialize_repr, Serialize_repr};
use std::{collections::HashMap, fmt::Display, num::NonZeroU32};

use dbt_proc_macros::DebugNoInline;
use dbt_proc_macros::include_frontend_error_codes;
use strum_macros::{EnumString, FromRepr, IntoStaticStr};

/// Error codes for the SDF CLI.
///
/// Error codes define the general "semantic type" of a [FsError]. Each error
/// code is a 4-digit number stored as a u16 type.
#[include_frontend_error_codes]
#[repr(u16)]
#[non_exhaustive]
#[derive(
    DebugNoInline, Copy, Clone, Eq, PartialEq, FromRepr, EnumString, IntoStaticStr, Default,
)]
pub enum ErrorCode {
    // ----------------- Frontend errors [0, 999] -----------------------------
    //
    // This section contains user-facing error codes originating from the
    // frontend. Frontend error codes occupy the range [0, 999]
    //
    // **NOTE**: this section is auto-synced with
    // [dbt_frontend_common::error::ErrorCode] by way of the
    // `include_frontend_error_codes` macro. **DO NOT** manually add any error
    // codes in this range here, add them to [dbt_frontend_common::error::ErrorCode]
    // instead.

    // ----------------- CLI errors [1000, 8999] ------------------------------
    //
    // This section contains user-facing error codes originating from the CLI.
    // CLI error codes occupy the range [1000, 8999]
    //
    // Define all CLI error codes here.
    /// Default catch-all code for when you're too lazy to specify a proper code
    #[default]
    Generic = 1000,
    IoError = 1001,
    EncodingError = 1002,
    FileIoError = 1003,
    CacheError = 1004,
    InvalidConfig = 1005,
    InvalidPath = 1006,
    InvalidArgument = 1007,
    MissingArgument = 1008,
    InferenceFailed = 1009,
    InvalidTable = 1010,
    AuthenticationFailed = 1011,
    MissingClassifiers = 1012,
    SerializationError = 1013,
    RemoteError = 1014,
    ExecutionError = 1015,
    ArrowError = 1016,
    ParquetError = 1017,
    ObjectStoreError = 1018,
    LogicalPlanError = 1019,
    ResourceError = 1020,
    GenericDatafusionError = 1021,
    CyclicDependency = 1022,
    UnsupportedFileFormat = 1023,
    FileNotFound = 1024,
    MissingTable = 1025,
    InvalidType = 1026,
    MergeConflict = 1027,
    MissingSourceLocation = 1028,
    TooManyRows = 1029,
    TableMissingProvider = 1030,
    AmbiguousRenamingSpecification = 1031,
    UndefinedField = 1032,
    DuplicateColumns = 1033,
    MissingWorkspaceFile = 1034,
    InvalidEnvironment = 1035,
    DuplicateEnvironment = 1036,
    UnsupportedWorkspaceEdition = 1037,
    CredentialsError = 1038,
    LintCheckFailed = 1039,
    SubprocessError = 1040,
    FmtError = 1041,
    FunctionDefinitionError = 1042,
    BuildError = 1043,
    UnimplementedFunction = 1044,
    NoTableFoundForPrefix = 1045,

    AmbiguousSourceSchema = 1046,
    UnsupportedLogicalPlanForLocalExecution = 1047,
    DependencyNotFound = 1048,
    UnsupportedFileExtension = 1049,
    SkippedArtifact = 1050,

    // fs db errors
    FailedToCreateDatabase = 1051,
    FailedToRegisterSeedTable = 1052,
    FailedToRegisterExistingTable = 1053,
    FailedToWriteTable = 1054,

    FailedToLookupExistingTable = 1055,

    MissingTargetDirectory = 1056,
    DeprecatedConfigKey = 1057,
    ColumnTypeMismatch = 1058,
    DuplicateConfigKey = 1059,
    UnusedConfigKey = 1060,
    InvalidCsvFormat = 1061,

    /// Error code for when a model tries to reference a disabled ref or source
    DisabledDependency = 1062,

    StaleSource = 1063,

    DisabledModel = 1064,

    PackageParsingCompatibility = 1065,

    AccessDenied = 1066,

    GenericExecFailed = 1067,
    LicenseError = 1068,
    MangledRef = 1069,
    BaselineIntrospectionSyntaxInvalid = 1070,
    JinjaWarn = 1071,

    // Warn-error-options: dedicated codes for dbt-core legacy event names.
    // Each maps 1:1 to a dbt-core event so that `--warn-error-options {error: [EventName]}`
    // can target individual warning types without affecting unrelated warnings.
    DeprecatedModel = 1085,
    DeprecatedReference = 1072,
    UpcomingReferenceDeprecation = 1073,
    /// A jinja warn() call that was upgraded to an error via --warn-error-options.
    /// The warn message is stored in FsError::context.
    JinjaWarnUpgradedToError = 1074,
    SnapshotTimestampMismatch = 1075,
    PackageRedirectDeprecation = 1076,
    DepsUnpinned = 1077,
    FreshnessConfigInvalid = 1078,
    FreshnessMetadataWarning = 1079,
    PackageVersionMismatch = 1080,
    SeedColumnTypeMismatch = 1081,
    CacheInvalidationWarning = 1082,
    UnexpectedApiResponse = 1083,
    WarnStateTargetEqual = 1084,
    WEOIncludeExcludeDeprecation = 1086,
    NodeNotFoundOrDisabled = 1087,
    PackageUpdateAvailable = 1088,
    NoNodeForYamlKey = 1089,
    MacroPatchNotFound = 1090,
    InvalidConcurrentBatchesConfig = 1091,
    NoNodesForSelectionCriteria = 1092,
    MicrobatchModelNoEventTimeInputs = 1093,
    UnversionedBreakingChange = 1094,
    UnsupportedConstraintMaterialization = 1095,
    HubPackageDeprecated = 1096,
    UnusedResourceConfigPath = 1097,
    DepsScrubbedPackageName = 1098,
    DepsDuplicatePackage = 1099,
    /// A constraint is recognized by the adapter but not enforced at the database level.
    ConstraintNotEnforced = 1109,
    /// A constraint type is not supported by the adapter at all and is dropped from the rendered DDL.
    ConstraintNotSupported = 1110,

    // --------------------------------------------------------------------------------------------
    // CLI args/config [1100–1149]
    InvalidFlag = 1100,
    UnsupportedFlag = 1101,
    MissingProfile = 1102,
    ProfileInvalid = 1103,
    EnvVarMissing = 1104,
    EnvVarInvalid = 1105,
    UnsupportedFusionFeature = 1106,
    UnknownCommand = 1107,
    UnknownCliOption = 1108,

    // Project/manifest/package [1150–1199]
    ManifestLoadFailed = 1150,
    PackageResolutionFailed = 1151,
    PackageDownloadFailed = 1152,
    ProfileLoadFailed = 1153,
    GitError = 1154,
    DuplicateSourceTable = 1155,
    NoTablesInSource = 1156,
    SemanticModelDeprecated = 1157,
    PackageMissingProjectFile = 1158,
    DbtYamlValidationError = 1159,
    CleanTargetOutsideProject = 1160,
    /// A project or package defines a `unit` materialization or a
    /// `get_unit_test_sql` macro. Fusion builds unit-test SQL in Rust and never
    /// dispatches through either, so the override has no effect.
    UnitTestMacroOverrideIgnored = 1161,
    DepsInstalledPackagesFallback = 1162,
    /// A selected unit test of a LakeCompute model runs on another adapter, as that adapter's SQL.
    LakeComputeUnitTestOnDefaultAdapter = 1163,
    /// An inline `config(adapter=...)` changed a node's adapter after its parse render.
    InlineAdapterParseTargetMismatch = 1164,
    /// Two `{% docs %}` blocks with the same name in a package.
    DuplicateDocsBlock = 1165,
    /// A project function declares no return type (BigQuery infers it from
    /// the body), and analysis could not bind its body to infer one, so calls
    /// to it cannot be typed.
    FunctionReturnTypeNotInferred = 1167,
    /// Selected nodes on an adapter without static analysis, and their downstream nodes, are off.
    StaticAnalysisUnsupportedAdapter = 1171,
    /// A BigQuery non-JavaScript function sets `external_libraries`, which dbt only applies to
    /// BigQuery JavaScript functions, so the setting is ignored.
    FunctionExternalLibrariesIgnored = 1172,
    /// A column declares a `data_type` that the type parser does not know. The column is
    /// analyzed as text.
    UnknownDeclaredDataType = 1173,
    /// A model or a snapshot has `schema_origin: local` and its YAML does not declare every
    /// column with a `data_type`.
    LocalSchemaNotDeclared = 1174,
    /// A DuckDB view stored in a Quack database selects from a relation in another database,
    /// which the Quack server cannot read.
    QuackViewCrossDatabaseRef = 1175,

    // Network/HTTP [1200–1249]
    NetworkError = 1200,
    HttpTimeout = 1201,
    RateLimited = 1202,
    HttpError = 1203,
    DbtPlatformApiError = 1204,
    /// `REQUESTS_CA_BUNDLE` or `CURL_CA_BUNDLE` names a CA bundle that can't be used, so its certificates aren't trusted.
    CaBundleUnusable = 1205,

    // Auth/credentials [1250–1279]
    AuthFailed = 1250,
    CredentialMissing = 1251,
    CredentialInvalid = 1252,
    CredentialExpired = 1253,
    PermissionDenied = 1254,

    // Adapter/DB [1300–1399]
    DbConnectionFailed = 1300,
    DbAuthFailed = 1301,
    DbSyntaxInvalid = 1302,
    DbResourceExceeded = 1303,
    DbUnavailable = 1304,
    DbTxnConflict = 1305,
    DbNotFound = 1306,
    DbUnsupportedFeature = 1307,
    DbDriverFailed = 1308,
    ReplayDataInvalid = 1309,
    ReplayDataMissing = 1310,
    ShallowCloneCheckFailed = 1311,
    BigqueryMaximumBytesBilledNotEnforced = 1312,
    /// The latest refresh of a Databricks materialized view or streaming table failed or was
    /// cancelled; its config is read anyway.
    DbRefreshFailedWarning = 1313,
    /// Waiting for a Databricks materialized view or streaming table refresh to finish reached
    /// its cap; its config is read anyway.
    DbRefreshWaitTimeoutWarning = 1314,
    /// The Bridge service can't be reached right now (SQLSTATE `08R01`).
    BridgeUnavailable = 1315,
    /// The Bridge session or connection ended before the call ran (SQLSTATE `08R?6`).
    BridgeSessionLost = 1316,
    /// The Bridge session or connection ended while the call may have run (SQLSTATE `08R?7`).
    BridgeOutcomeUnknown = 1317,
    /// Bridge can't use the project's connection settings (SQLSTATE `HYR00`).
    BridgeConfig = 1318,
    /// The Bridge service failed internally (SQLSTATE `XXR*`).
    BridgeInternal = 1319,
    BigqueryTimeoutSecondsNotEnforced = 1320,
    /// dbt could not read the database session time zone.
    SessionTimeZoneUnavailable = 1321,
    BigqueryJobCreationTimeoutNotEnforced = 1322,

    // Execution/runtime [1400–1449]
    PlannerFailed = 1400,
    ExecutorFailed = 1401,
    ConcurrencyError = 1402,
    TaskTimeout = 1403,
    TaskCancelled = 1404,
    SqlMismatch = 1405,
    SidecarError = 1406,
    NoResultsToShow = 1407,
    SidecarUnsupportedFeature = 1408,
    /// Local compute read the columns of a relation that does not exist in the
    /// local database yet; no columns are returned.
    SidecarRelationNotBuilt = 1409,
    /// dbt State service degraded into fail-open: config/init/decision/cache
    /// errors that don't abort the command but indicate degraded behavior.
    StateServiceWarn = 1410,
    /// The per-node Redis lock behind `lock_with_state` could not be created,
    /// taken, or released; the run continues without it. A refused Redis
    /// login is reported as `StateRedisAuthFailed`.
    StateLockUnavailable = 1411,
    /// A heartbeat write for a held `lock_with_state` lock failed; the holder
    /// retries, but another worker may see the lock as stale in the meantime.
    /// A refused Redis login is reported as `StateHeartbeatRedisAuthFailed`.
    StateHeartbeatFailed = 1412,
    /// A held `lock_with_state` lock was reclaimed by another owner; this
    /// worker's heartbeat has stopped, but its build may still be running.
    StateHeartbeatReclaimed = 1413,
    /// A completed task's stop/info write was skipped because the start key
    /// no longer matched the owner that ran it; a reclaim already overwrote
    /// it, so the write would have clobbered the new owner's own result.
    StateStopRejected = 1414,
    /// A NO-OP's post-hook modified the target table, but the stored
    /// last-modified was not refreshed because the node has a lag tolerance;
    /// the node will be rebuilt on the next run.
    StatePostHookSkippedMetadataUpdate = 1415,
    /// dbt State stopped being called for the rest of the run after several
    /// consecutive failed requests (timeouts or an unreachable service).
    StateServiceUnavailable = 1416,
    /// Redis refused the login used by the `lock_with_state` lock while the
    /// lock was created, taken, or released; the run continues.
    StateRedisAuthFailed = 1417,
    /// Redis refused the login used by the `lock_with_state` lock while a
    /// held lock was kept alive; the run continues.
    StateHeartbeatRedisAuthFailed = 1419,
    /// Some post-hook SQL of a reused node could not be parsed, so it is
    /// assumed to write the node's target table.
    StatePostHookUnparsedSql = 1422,
    /// An on-run-end hook modified the target of a reused node, but its stored
    /// last-modified was not refreshed because the node has a lag tolerance;
    /// the node will be rebuilt on the next run.
    StateOnRunEndSkippedMetadataUpdate = 1420,
    /// dbt State could not list the files of a Snowflake stage that a model
    /// reads, so the stage is treated as modified.
    StateStageListFailed = 1421,
    /// A unit test running under local compute calls a project function that
    /// local compute cannot execute (a non-SQL language, a non-scalar kind,
    /// overloads, or dependencies on other functions or relations).
    LocalFunctionUnsupported = 1418,

    // Serialization [1450–1460]
    JsonInvalid = 1450,
    YamlInvalid = 1451,
    // --------------------------------------------------------------------------------------------
    // Jinja
    MacroUnsupportedValueType = 1500,
    JinjaError = 1501,
    MacroSyntaxInvalid = 1502,
    MacroVarNotFound = 1503,
    InvalidSeedValue = 1504,
    MacroUseIllegal = 1505,
    /// Emitted when `validate_macro_args` is enabled and a YAML-documented
    /// macro argument name or type does not match the Jinja macro definition.
    ValidateMacroArgs = 1506,
    JinjaTypeCheckFailed = 1507,
    JinjaTopLevelReturn = 1508,
    /// Emitted when a `{% snapshot %}`/`{% docs %}` block name is followed by
    /// extra characters that dbt-core's regex-based name extractor silently
    /// discards (e.g. `{% snapshot foo.sql %}`). Deprecation warning only.
    MalformedBlockName = 1509,

    // --------------------------------------------------------------------------------------------
    // Local execution
    SelectorError = 1600,
    NoNodesSelected = 1601,
    InvalidColumnSelector = 1602,
    /// An externally supplied node set replaced the computed selection.
    SelectionOverrideActive = 1603,
    /// An externally supplied node set was available but not applicable to this command.
    SelectionOverrideSkipped = 1604,
    /// The nodes actually reported by the run differ from the externally supplied node set.
    SelectionOverrideDivergence = 1605,
    /// `--empty` could not make a model's SQL read zero rows, so the model was not run.
    EmptyRewriteFailed = 1606,

    // --------------------------------------------------------------------------------------------
    // Checks
    //
    // One code per outcome rather than a shared one: `warn_error_options` targets codes, so
    // collapsing these onto `Generic` would mean upgrading or silencing a check outcome also
    // upgrades or silences every unrelated `Generic` warning in the run.
    /// A check found violations at `error` severity. Logged as an error.
    CheckFailed = 1650,
    /// A check found violations at `warn` severity.
    CheckWarned = 1651,
    /// A check had nothing in scope to evaluate.
    CheckSkipped = 1652,
    /// A check could not be evaluated (e.g. its query errored).
    CheckEvaluationFailed = 1653,
    /// The metadata a check reads is not on disk, so checks were skipped and the build
    /// proceeded. Skipped rather than failed because this is infrastructure, not a verdict on the
    /// project; `warn_error_options` can promote it where the gate must be mandatory.
    ///
    /// It was `CheckIndexUnavailable` while checks read `target/private/index`. They read the
    /// parse metadata epochs directly now, so only the name changed -- the number is the same,
    /// and an existing `warn_error_options` entry keeps working.
    CheckMetadataUnavailable = 1654,
    /// No longer emitted. The number is retained rather than reused so an old
    /// `warn_error_options` entry stays inert instead of silently promoting something else.
    ///
    /// It reported the index being turned off as the reason the gate did not run, which was true
    /// while checks read the index. They read the parse metadata now, so nothing about the index
    /// decides whether a check runs -- `--skip-checks` does, and asking to skip is not warned
    /// about. Reachable only through `--no-write-index`, which is hidden, so in practice this
    /// code could only be met by a programmatic caller.
    CheckIndexDisabled = 1655,

    // --------------------------------------------------------------------------------------------
    // Information schema
    /// `target/info_schema/` is missing, unreadable, or will not open.
    ///
    /// Distinct from `InvalidArgument`, which this case used to report: `--info <view>` is a
    /// well-formed request against state that has not been produced, so calling it a bad
    /// argument sent people to check their flags, and made a missing artifact
    /// indistinguishable from a typo'd option in anything that reads codes rather than prose.
    /// The query itself keeps `InvalidArgument` -- an unknown view or a syntax error really is
    /// the argument.
    InfoSchemaUnavailable = 1656,
    /// `--generate-info-schema` was asked for and the write failed, so `target/info_schema/`
    /// is missing or holds the previous run's tables. A warning rather than an error: the
    /// artifact is opt-in and nothing downstream reads it, so a failed write must not fail a
    /// build that otherwise succeeded. Its own code so a project that depends on the artifact
    /// -- a report, a scheduled query -- can promote just this with `warn_error_options`
    /// instead of every `Generic` warning in the run.
    InfoSchemaWriteFailed = 1657,
    /// The information schema was written from a `parse`, so the columns only `compile`,
    /// `run` or `build` fill are absent: compiled code, column types, column-level lineage
    /// and runtime results. Reports a successful write, not a failure -- and separated from
    /// `InfoSchemaWriteFailed` for that reason, since the two used one code and read
    /// identically in a log.
    InfoSchemaIncomplete = 1658,

    // --------------------------------------------------------------------------------------------
    // Project metadata index
    //
    // `target/private/index/` is not a user API and is not documented as one, but its *warnings*
    // are user-visible and no longer opt-in: `--write-index` is hidden, and the index is implied
    // on for `build`, `run` and `check` unless `--no-write-index` says otherwise. So a failure
    // here reaches everyone, and "promote it in CI" is a reasonable thing to want without also
    // promoting every `Generic` warning in the run.
    /// The index could not be written, so features that read it have nothing current to read.
    /// Checks are no longer among them: they read the parse metadata epochs, so a failed index
    /// write leaves the gate running normally.
    ///
    /// The index's *parse-tier* advisory deliberately has no code and stays on `Generic`: it
    /// fires only for `parse --write-index`, and `--write-index` is undocumented, so there is
    /// nobody to target it. A code is worth adding when someone can act on it.
    IndexWriteFailed = 1659,

    // --------------------------------------------------------------------------------------------
    // Schema cache
    /// A schema cache row read from `target/` holds IPC bytes that do not deserialize. The row
    /// is skipped, so its schema is fetched or computed again, as with a cold cache.
    SchemaCacheEntryCorrupt = 1660,

    // --------------------------------------------------------------------------------------------
    // Warehouse signals read during onboarding
    /// A read-only query run on the warehouse to size models or price their builds failed. A
    /// warning: what it would have told is missing (those models stay unsized), and the other
    /// queries' answers still count.
    WarehouseSignalQueryFailed = 1661,
    /// The warehouse couldn't be queried at all (the target has no output for it, or its
    /// connection couldn't be set up), so nothing was sized from it. Separate from
    /// `WarehouseSignalQueryFailed`: silencing transient query failures shouldn't hide that
    /// none ran.
    WarehouseSignalsUnavailable = 1662,
    /// The project being checked for onboarding didn't compile, so none of its models were
    /// checked.
    OnboardingCompileFailed = 1663,

    // --------------------------------------------------------------------------------------------
    // CLI errors
    NoLongerSupportedOption = 1700,
    NotYetSupportedOption = 1701,
    DeprecatedOption = 1702,
    DeprecatedStaticAnalysisValue = 1703,
    NotSupportedWarnErrorOption = 1704,
    /// No longer emitted. Retained so an existing `warn_error_options` entry naming it
    /// keeps resolving instead of failing as an unknown code.
    DocsGenerateWarning = 1705,
    /// A node's column facts could not be inferred, so tests that they would
    /// have let dbt skip run instead.
    TestFactsInferenceFailed = 1706,

    // --------------------------------------------------------------------------------------------
    // Format
    /// `dbt format` left a file unchanged because its rendered SQL has a segment the parser
    /// could not match. A warning, or an error under `--check`.
    FormatSkippedUnparsable = 1750,
    /// `dbt format` left a file unchanged because formatting did not converge within
    /// `runaway_limit` passes. A warning, or an error under `--check`.
    FormatSkippedLoopLimit = 1751,

    // --------------------------------------------------------------------------------------------
    // Agent skills
    /// `ai_provider` names a harness dbt has no destination directory for.
    UnknownAiProvider = 1800,
    /// Skills were found but `ai_provider` is unset, so nothing was installed.
    AiProviderUnset = 1801,
    /// A `SKILL.md` is missing required frontmatter or its `name` doesn't match its directory.
    InvalidSkill = 1802,
    /// Two or more enabled skills resolve to the same install name, so they would
    /// occupy the same directory. dbt fails rather than pick a winner; the user
    /// disables all but one (or a maintainer renames), as with duplicate model names.
    SkillNameCollision = 1803,
    /// No longer emitted. Retained so an existing `warn_error_options` entry naming it
    /// keeps resolving, and so the discriminant is not reused: dbt now recognizes its
    /// own installs by their recorded metadata and reclaims them silently, rather than
    /// warning that a copy was modified.
    SkillModifiedByUser = 1804,
    /// A skill directory dbt wanted to install into is already occupied.
    SkillDestinationOccupied = 1805,
    /// A `skill-paths` entry resolves outside the project that declared it.
    SkillPathEscapesProject = 1806,

    // --------------------------------------------------------------------------------------------
    // Experimentals
    /// An error an experimental reported. Experimentals never report under any other code.
    ExperimentalError = 1900,
    /// A warning an experimental reported. Experimentals never report under any other code.
    ExperimentalWarning = 1901,
    /// A properties file has a top-level key of a kind of node whose feature flag is off. dbt
    /// ignores what is under it.
    ExperimentalNotEnabled = 1902,

    // --------------------------------------------------------------------------------------------
    // Local execution
    SessionError = 2000,
    UnsupportedLocalExecutionDialect = 2001,

    // --------------------------------------------------------------------------------------------
    // Future changes
    /// Shared by every behavior that may change in a future release and has no code of its own.
    FutureIncompatibility = 2100,

    // --------------------------------------------------------------------------------------------
    // Error processing an .slt file
    SltParse = 3000,
    SltLimits = 3001,
    SltConfig = 3002,
    SltDatabaseError = 3003,

    // --------------------------------------------------------------------------------------------
    // Lineage
    InvalidLineageSchema = 3500,
    /// A column whose relation `--infer-schemas` inferred matches more than one
    /// candidate relation, so column lineage through it is incomplete.
    AmbiguousInferredColumn = 3501,
    /// Column lineage has no rule for a plan node or expression in a node's plan, so that
    /// node gets no lineage.
    UnsupportedLineagePlan = 3502,

    // --------------------------------------------------------------------------------------------
    // SQL frontend library
    /// The SQL frontend library could not be loaded, or does not speak a
    /// protocol this dbt does.
    FrontendLibraryUnavailable = 3600,
    /// The settings ask to call the SQL frontend directly, and this dbt is
    /// built without it: it reaches the frontend only through the library.
    FrontendNotLinked = 3601,

    InvalidDialect = 8998,
    RuntimeError = 8999,
    InvalidUserInput = 8997,
    InvalidOptions = 8996,
    OperationCanceled = 8995,

    // -----------------  ---------------------
    // CLI Internal errors [9000, 9899]
    // Everything below this line is an internal error. They will be presented
    // as bugs if surfaced to the user.
    NotSupported = 9000,
    Unknown = 9001,
    Unexpected = 9002,
    NotImplemented = 9003,
    InvalidTableNameInCLI = 9004,
    CoalesceHasOnlyNulls = 9005,
    CacheStale = 9010,
    NoFilesChanged = 9011,
    // ExitRepl is not really an error, but a special error code that is used to
    // signal the repl to exit gracefully:
    ExitRepl = 9006,
    /// Not really an error: signals that main() should exit with a specific
    /// i32 status code carried in `WrappedError::ExitCode`.
    ExitWithStatus = 9007,
    // ----------------- Internal errors from frontend [9900, 9999] -----------
    // This section contains the internal error codes from the frontend.
    //
    // **NOTE**: this section is auto-synced with
    // [dbt_frontend_common::error::ErrorCode] by way of the
    // `include_frontend_error_codes` macro. **DO NOT** manually add any error
    // codes in this range here, add them to [dbt_frontend_common::error::ErrorCode]
    // instead.
}
impl std::hash::Hash for ErrorCode {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        (*self as u16).hash(state)
    }
}

impl TryFrom<u16> for ErrorCode {
    type Error = u16;

    fn try_from(value: u16) -> Result<Self, Self::Error> {
        Self::from_repr(value).ok_or(value)
    }
}

impl Display for ErrorCode {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{:04}", *self as u16)
    }
}

impl ErrorCode {
    pub fn name(self) -> &'static str {
        self.into()
    }

    pub fn name_and_code(self) -> String {
        format!("{} (dbt{self})", self.name())
    }

    pub fn is_bug(&self) -> bool {
        (*self as u16) >= (Self::NotSupported as u16)
    }

    /// Whether this code is a cancelled operation or task rather than a failure.
    pub fn is_cancellation(&self) -> bool {
        matches!(
            self,
            ErrorCode::OperationCanceled | ErrorCode::TaskCancelled
        )
    }

    pub fn is_frontend(&self) -> bool {
        (*self as u16) < (Self::Generic as u16)
    }

    /// Returns true if this code represents a database-level error.
    ///
    /// Used to distinguish adapter/database errors from other Jinja execution
    /// errors so they can be formatted in a user-friendly way (similar to
    /// dbt-core's "Database Error in model X" format).
    pub fn is_database_error(&self) -> bool {
        matches!(
            self,
            ErrorCode::DbConnectionFailed
                | ErrorCode::DbAuthFailed
                | ErrorCode::DbSyntaxInvalid
                | ErrorCode::DbResourceExceeded
                | ErrorCode::DbUnavailable
                | ErrorCode::DbTxnConflict
                | ErrorCode::DbNotFound
                | ErrorCode::DbUnsupportedFeature
                | ErrorCode::DbDriverFailed
                | ErrorCode::BridgeUnavailable
                | ErrorCode::BridgeSessionLost
                | ErrorCode::BridgeOutcomeUnknown
                | ErrorCode::BridgeConfig
                | ErrorCode::BridgeInternal
                | ErrorCode::ExecutorFailed
        )
    }

    /// Set if this code is reported as a warning now and planned to become an error.
    pub const fn future_error(&self) -> Option<FutureError> {
        match self {
            // Each warning names a different path the user must act on, so none is hidden.
            ErrorCode::CleanTargetOutsideProject => Some(FutureError {
                issue: const { TrackingIssue::new(16929) },
                delivery: Delivery::Every,
            }),
            ErrorCode::MalformedBlockName => Some(FutureError {
                issue: const { TrackingIssue::new(16956) },
                delivery: Delivery::FirstThenSummary,
            }),
            ErrorCode::DepsDuplicatePackage => Some(FutureError {
                issue: const { TrackingIssue::new(16957) },
                delivery: Delivery::FirstThenSummary,
            }),
            _ => None,
        }
    }
}

/// An issue in the public dbt-labs/dbt repository.
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub struct TrackingIssue(NonZeroU32);

impl TrackingIssue {
    /// Panics on 0. Construct in a `const` block so that fails the build.
    pub const fn new(number: u32) -> Self {
        match NonZeroU32::new(number) {
            Some(number) => Self(number),
            None => panic!("tracking issue must be a real issue number"),
        }
    }

    pub const fn number(self) -> u32 {
        self.0.get()
    }
}

/// Displays as the issue URL.
impl Display for TrackingIssue {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "https://github.com/dbt-labs/dbt/issues/{}", self.0)
    }
}

/// How often a pending change is shown on the terminal in one invocation.
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub enum Delivery {
    /// The first occurrence, then a count in the invocation summary.
    FirstThenSummary,
    /// Every occurrence.
    Every,
}

/// A code reported as a warning by `emit_future_change` and planned to become an error.
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub struct FutureError {
    pub issue: TrackingIssue,
    pub delivery: Delivery,
}

impl FutureError {
    /// The sentence appended to the warning, with a leading space.
    pub(crate) fn notice(self) -> FutureErrorNotice {
        FutureErrorNotice(self.issue)
    }
}

/// Says a warning will become an error, and links its tracking issue.
#[derive(Debug, Copy, Clone)]
pub(crate) struct FutureErrorNotice(TrackingIssue);

impl Display for FutureErrorNotice {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(
            f,
            " This will become an error in a future release. See {}",
            self.0
        )
    }
}

impl From<dbt_frontend_common::error::ErrorCode> for ErrorCode {
    fn from(code: dbt_frontend_common::error::ErrorCode) -> Self {
        let frontend_code = code as u16;
        if frontend_code < dbt_frontend_common::error::ErrorCode::NotSupported as u16 {
            Self::try_from(frontend_code).expect("invalid cli error code: {frontend_code}")
        } else {
            // Internal errors map to the 9k range:
            Self::try_from(frontend_code + 9000).expect("invalid cli error code: {frontend_code}")
        }
    }
}
/// General warning handling. Warnings are controlled via -w from the CLI.
///
/// Warnings can be set and unset. They are usually passed as part of EvalArg.
///
/// A warning is active if its key in the Warnings hashmap is defined.
/// The value of the key can be used to provide additional info, for instance
/// for the warning capitalization_identifier:upper, use the error code for
/// capitalization_identifier as key and the string "upper" as value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Warnings {
    // todo: better representation, but good enough for now...
    pub values: HashMap<ErrorCode, String>,
}

impl Warnings {
    /// Creates an empty Warning instance.
    pub fn new() -> Self {
        Self {
            values: HashMap::new(),
        }
    }

    /// Adds an error code to the warnings.
    pub fn with_error_code(mut self, code: ErrorCode) -> Self {
        self.values.insert(code, String::new());
        self
    }

    /// Adds an error code to the warnings with a specified value.
    pub fn with_error_code_and_value(mut self, code: ErrorCode, value: String) -> Self {
        self.values.insert(code, value);
        self
    }

    /// Checks if the warnings is turned on.
    pub fn contains(&self, code: &ErrorCode) -> bool {
        self.values.contains_key(code)
    }

    /// Checks if there are no warnings.
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    /// Returns an iterator over the error codes and their corresponding values in the warnings.
    pub fn iter(&self) -> impl Iterator<Item = (&ErrorCode, &String)> {
        self.values.iter()
    }
}

impl Default for Warnings {
    /// Creates a new Warnings instance with an empty hashmap.
    fn default() -> Self {
        Warnings::new()
    }
}

#[cfg(test)]
mod tests {
    use super::{ErrorCode, TrackingIssue};

    /// `warn_error_options` lets users name `FutureIncompatibility` by number, so the number is
    /// permanent. If this fails, you renumbered it; put it back.
    #[test]
    fn future_incompatibility_code_is_pinned() {
        assert_eq!(
            ErrorCode::FutureIncompatibility.name_and_code(),
            "FutureIncompatibility (dbt2100)"
        );
    }

    #[test]
    fn tracking_issue_url_points_at_public_repo() {
        assert_eq!(
            TrackingIssue::new(16929).to_string(),
            "https://github.com/dbt-labs/dbt/issues/16929"
        );
    }

    #[test]
    fn state_service_warn_renders_name_and_code() {
        assert_eq!(
            ErrorCode::StateServiceWarn.name_and_code(),
            "StateServiceWarn (dbt1410)"
        );
    }

    #[test]
    fn state_lock_unavailable_renders_name_and_code() {
        assert_eq!(
            ErrorCode::StateLockUnavailable.name_and_code(),
            "StateLockUnavailable (dbt1411)"
        );
    }

    #[test]
    fn state_heartbeat_failed_renders_name_and_code() {
        assert_eq!(
            ErrorCode::StateHeartbeatFailed.name_and_code(),
            "StateHeartbeatFailed (dbt1412)"
        );
    }

    #[test]
    fn state_heartbeat_reclaimed_renders_name_and_code() {
        assert_eq!(
            ErrorCode::StateHeartbeatReclaimed.name_and_code(),
            "StateHeartbeatReclaimed (dbt1413)"
        );
    }

    #[test]
    fn state_service_unavailable_renders_name_and_code() {
        assert_eq!(
            ErrorCode::StateServiceUnavailable.name_and_code(),
            "StateServiceUnavailable (dbt1416)"
        );
    }

    #[test]
    fn state_stop_rejected_renders_name_and_code() {
        assert_eq!(
            ErrorCode::StateStopRejected.name_and_code(),
            "StateStopRejected (dbt1414)"
        );
    }

    #[test]
    fn state_post_hook_skipped_metadata_update_renders_name_and_code() {
        assert_eq!(
            ErrorCode::StatePostHookSkippedMetadataUpdate.name_and_code(),
            "StatePostHookSkippedMetadataUpdate (dbt1415)"
        );
    }

    #[test]
    fn state_redis_auth_failed_codes_render_name_and_code() {
        assert_eq!(
            ErrorCode::StateRedisAuthFailed.name_and_code(),
            "StateRedisAuthFailed (dbt1417)"
        );
        assert_eq!(
            ErrorCode::StateHeartbeatRedisAuthFailed.name_and_code(),
            "StateHeartbeatRedisAuthFailed (dbt1419)"
        );
    }

    #[test]
    fn state_post_hook_unparsed_sql_renders_name_and_code() {
        assert_eq!(
            ErrorCode::StatePostHookUnparsedSql.name_and_code(),
            "StatePostHookUnparsedSql (dbt1422)"
        );
    }

    #[test]
    fn state_stage_list_failed_renders_name_and_code() {
        assert_eq!(
            ErrorCode::StateStageListFailed.name_and_code(),
            "StateStageListFailed (dbt1421)"
        );
    }

    #[test]
    fn function_return_type_not_inferred_renders_name_and_code() {
        assert_eq!(
            ErrorCode::FunctionReturnTypeNotInferred.name_and_code(),
            "FunctionReturnTypeNotInferred (dbt1167)"
        );
    }

    #[test]
    fn function_external_libraries_ignored_renders_name_and_code() {
        assert_eq!(
            ErrorCode::FunctionExternalLibrariesIgnored.name_and_code(),
            "FunctionExternalLibrariesIgnored (dbt1172)"
        );
    }

    #[test]
    fn local_function_unsupported_renders_name_and_code() {
        assert_eq!(
            ErrorCode::LocalFunctionUnsupported.name_and_code(),
            "LocalFunctionUnsupported (dbt1418)"
        );
    }
}
