// Names of Database options --------------------------------------------

pub const DATABASE: &str = "adbc.snowflake.sql.db";
pub const SCHEMA: &str = "adbc.snowflake.sql.schema";
pub const WAREHOUSE: &str = "adbc.snowflake.sql.warehouse";
pub const ROLE: &str = "adbc.snowflake.sql.role";
pub const REGION: &str = "adbc.snowflake.sql.region";
pub const ACCOUNT: &str = "adbc.snowflake.sql.account";
/// The protocol to use for the connection.
///
/// "http" or "https".
pub const PROTOCOL: &str = "adbc.snowflake.sql.uri.protocol";
pub const PORT: &str = "adbc.snowflake.sql.uri.port";
pub const HOST: &str = "adbc.snowflake.sql.uri.host";
/// The auth type to use for the connection.
///
/// Examples: auth_type::{DEFAULT, OAUTH, ...}.
pub const AUTH_TYPE: &str = "adbc.snowflake.sql.auth_type";
pub const LOGIN_TIMEOUT: &str = "adbc.snowflake.sql.client_option.login_timeout";
pub const REQUEST_TIMEOUT: &str = "adbc.snowflake.sql.client_option.request_timeout";
pub const JWT_EXPIRE_TIMEOUT: &str = "adbc.snowflake.sql.client_option.jwt_expire_timeout";
pub const CLIENT_TIMEOUT: &str = "adbc.snowflake.sql.client_option.client_timeout";
pub const AUTH_CLIENT_TIMEOUT: &str = "adbc.snowflake.sql.client_option.auth_client_timeout";
/// Max retries per HTTP request
/// Retrying also stops when [REQUEST_TIMEOUT] (non-login requests) / [LOGIN_TIMEOUT] runs out
pub const MAX_RETRY_COUNT: &str = "adbc.snowflake.sql.client_option.max_retry_count";
pub const USE_HIGH_PRECISION: &str = "adbc.snowflake.sql.client_option.use_high_precision";
/// When "true", TIME and TIMESTAMP_* columns come back in the coarsest Arrow
/// time unit that holds every fractional digit of their scale, e.g.
/// milliseconds for TIMESTAMP_NTZ(1). The default ("false") uses the unit of
/// scale / 3 digits and drops the digits beyond it, e.g. seconds for
/// TIMESTAMP_NTZ(1).
pub const LOSSLESS_TIME_UNIT: &str = "adbc.snowflake.sql.client_option.lossless_time_unit";
pub const APPLICATION_NAME: &str = "adbc.snowflake.sql.client_option.app_name";
pub const SSL_SKIP_VERIFY: &str = "adbc.snowflake.sql.client_option.tls_skip_verify";
pub const OCSP_FAIL_OPEN_MODE: &str = "adbc.snowflake.sql.client_option.ocsp_fail_open_mode";
pub const AUTH_TOKEN: &str = "adbc.snowflake.sql.client_option.auth_token";
/// The OAuth client id and secret for auth_type::OAUTH_AUTHORIZATION_CODE.
///
/// Distinct from [CLIENT_ID] and [CLIENT_SECRET], which are used with
/// [REFRESH_TOKEN].
///
/// The driver rejects empty values, so set both to
/// [OAUTH_LOCAL_APPLICATION] to use Snowflake's built-in client.
/// <https://github.com/snowflakedb/gosnowflake/issues/1867>
pub const OAUTH_CLIENT_ID: &str = "adbc.snowflake.sql.client_option.oauth_client_id";
pub const OAUTH_CLIENT_SECRET: &str = "adbc.snowflake.sql.client_option.oauth_client_secret";
/// Client id and secret of Snowflake's built-in "OAuth for local
/// applications" client.
/// <https://docs.snowflake.com/en/user-guide/oauth-local-applications>
pub const OAUTH_LOCAL_APPLICATION: &str = "LOCAL_APPLICATION";
pub const AUTH_OKTA_URL: &str = "adbc.snowflake.sql.client_option.okta_url";
pub const KEEP_SESSION_ALIVE: &str = "adbc.snowflake.sql.client_option.keep_session_alive";
pub const JWT_PRIVATE_KEY: &str = "adbc.snowflake.sql.client_option.jwt_private_key";
pub const JWT_PRIVATE_KEY_PKCS8_VALUE: &str =
    "adbc.snowflake.sql.client_option.jwt_private_key_pkcs8_value";
pub const JWT_PRIVATE_KEY_PKCS8_PASSWORD: &str =
    "adbc.snowflake.sql.client_option.jwt_private_key_pkcs8_password";
pub const DISABLE_TELEMETRY: &str = "adbc.snowflake.sql.client_option.disable_telemetry";
/// When enabled, a prefetch slot is held until the consumer drains the chunk's
/// channel, so at most `prefetch_concurrency` chunks are in flight at once.
pub const BOUNDED_PREFETCH: &str = "adbc.snowflake.sql.client_option.bounded_prefetch";
pub const LOG_TRACING: &str = "adbc.snowflake.sql.client_option.tracing";
pub const CLIENT_CONFIG_FILE: &str = "adbc.snowflake.sql.client_option.config_file";

/// The identity provider to use for Workload Identity Federation (WIF) auth.
///
/// One of "OIDC", "AWS", "GCP", "AZURE". Must be set when auth_type is
/// auth_type::WORKLOAD_IDENTITY.
pub const WORKLOAD_IDENTITY_PROVIDER: &str = "adbc.snowflake.sql.client_option.identity_provider";
/// The Entra resource to request a token for. Only valid when
/// WORKLOAD_IDENTITY_PROVIDER is "AZURE"; Snowflake's default resource is used if unset.
pub const WORKLOAD_IDENTITY_ENTRA_RESOURCE: &str =
    "adbc.snowflake.sql.client_option.identity_provider_entra_resource";

// WARN: Do not set both of these for one runtime
// Turn on caching for username password MFA tokens
pub const CLIENT_CACHE_MFA_TOKEN: &str = "adbc.snowflake.sql.client_option.cache_mfa_token";
// Turns on caching for several methods: externalbrowser, (later) OAuth-related methods
pub const CLIENT_STORE_TEMP_CREDS: &str = "adbc.snowflake.sql.client_option.store_temp_creds";

// Session Param Keys
// https://docs.snowflake.com/en/sql-reference/parameters
pub const S3_STAGE_VPCE_DNS_NAME_PARAM_KEY: &str = "s3_stage_vpce_dns_name";
pub const QUERY_TAG_PARAM_KEY: &str = "query_tag";

pub mod auth_type {
    /// General username password authentication
    pub const DEFAULT: &str = "auth_snowflake";
    /// OAuth authentication
    pub const OAUTH: &str = "auth_oauth";
    /// Browser-based OAuth authorization code flow. Requires
    /// [super::OAUTH_CLIENT_ID], [super::OAUTH_CLIENT_SECRET] and
    /// [super::ROLE].
    pub const OAUTH_AUTHORIZATION_CODE: &str = "auth_oauth_authorization_code";
    /// Use a browser to access an FED and perform SSO authentication
    pub const EXTERNAL_BROWSER: &str = "auth_ext_browser";
    /// Native okta URL to perform SSO authentication on Okta
    pub const OKTA: &str = "auth_okta";
    /// Use Jwt to perform authentication
    pub const JWT: &str = "auth_jwt";
    /// Username and password with mfa
    pub const USERNAME_PASSWORD_MFA: &str = "auth_mfa";
    /// Snowflake Programmatic Access Token (PAT)
    pub const PROGRAMMATIC_ACCESS_TOKEN: &str = "auth_pat";
    /// Workload Identity Federation (WIF)
    pub const WORKLOAD_IDENTITY: &str = "auth_wif";
}

// Names of Connection options --------------------------------------------

// USE_HIGH_PRECISION can be a database option, but it is also a connection option.

/// dbt-specific fields that were added to support native Snowflake oauth
pub const CLIENT_ID: &str = "adbc.snowflake.sql.client_option.client_id";
pub const CLIENT_SECRET: &str = "adbc.snowflake.sql.client_option.client_secret";
pub const REFRESH_TOKEN: &str = "adbc.snowflake.sql.client_option.refresh_token";

// Names of schema metadata keys -----------------------------------------

pub mod schema_metadata {
    pub const QUERY_ID: &str = "SNOWFLAKE_QUERY_ID";
    /// DML counts the server reports for the statement. A key is absent when the server did
    /// not report that count, which is not the same as 0.
    pub const NUM_ROWS_INSERTED: &str = "SNOWFLAKE:num_rows_inserted";
    pub const NUM_ROWS_UPDATED: &str = "SNOWFLAKE:num_rows_updated";
    pub const NUM_ROWS_DELETED: &str = "SNOWFLAKE:num_rows_deleted";
    pub const NUM_DML_DUPLICATES: &str = "SNOWFLAKE:num_dml_duplicates";
}
