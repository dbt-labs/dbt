//! Optional private artifact transport. Public URLs remain the artifact identity.

use std::collections::HashMap;
use std::io::Read;
use std::path::Path;
use std::sync::{Arc, Mutex as SyncMutex, OnceLock};
use std::time::{Duration, Instant};

use aws_config::BehaviorVersion;
use aws_sdk_s3::Client;
use aws_sdk_s3::config::http::HttpResponse;
use aws_sdk_s3::config::interceptors::{
    BeforeDeserializationInterceptorContextRef, BeforeTransmitInterceptorContextRef,
    FinalizerInterceptorContextRef,
};
use aws_sdk_s3::config::{ConfigBag, Intercept, Region, RuntimeComponents};
use aws_sdk_s3::config::{retry::RetryConfig, timeout::TimeoutConfig};
use aws_sdk_s3::error::{BoxError, ConnectorError, ProvideErrorMetadata, SdkError};
use aws_sdk_s3::operation::get_object::GetObjectError;
use aws_sdk_s3::operation::{RequestId, RequestIdExt};
use dbt_common::tracing::dbt_emit::emit_info_log_message;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;
use tracing::Instrument;

pub const SOURCE_FAILURE: &str = "DBT_ARTIFACT_SOURCE_FAILED";
const S3_ATTEMPT_FAILURE_PREFIX: &str = "artifact_download_attempt_failed ";
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(45);
const MAX_DOWNLOAD_ATTEMPTS: u32 = 3;
const SDK_MAX_ATTEMPTS: u32 = 2;
const CONFIG_LIMIT: u64 = 64 * 1024;
const PRODUCTION_CDN_HOST: &str = "public.cdn.getdbt.com";
const STAGING_CDN_HOST: &str = "public.staging.cdn.getdbt.com";

fn production_cdn_host() -> String {
    PRODUCTION_CDN_HOST.into()
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Scope {
    pub environment: String,
    pub cloud: String,
    pub region: String,
    pub deployment: String,
    pub account: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    version: u32,
    force_cloudfront: bool,
    scopes: Vec<Rule>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rule {
    environment: String,
    cloud: String,
    region: String,
    deployment: String,
    // An empty or missing list includes all accounts in this scope.
    #[serde(default)]
    accounts: Vec<String>,
    enabled: bool,
    buckets: Vec<Source>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Hash)]
#[serde(deny_unknown_fields)]
pub struct Source {
    bucket: String,
    region: String,
    #[serde(default = "production_cdn_host")]
    cdn_host: String,
}

impl Source {
    fn is_valid(&self) -> bool {
        let valid_bucket = (3..=63).contains(&self.bucket.len())
            && self
                .bucket
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.')
            && self.bucket.starts_with(|c: char| c.is_ascii_alphanumeric())
            && self.bucket.ends_with(|c: char| c.is_ascii_alphanumeric())
            && !self.bucket.contains("..")
            && !self.bucket.contains(".-")
            && !self.bucket.contains("-.")
            && self.bucket.parse::<std::net::Ipv4Addr>().is_err();
        let valid_region = !self.region.is_empty()
            && self
                .region
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        valid_bucket
            && valid_region
            && matches!(
                self.cdn_host.as_str(),
                PRODUCTION_CDN_HOST | STAGING_CDN_HOST
            )
    }

    fn matches_url(&self, url: &str) -> bool {
        url::Url::parse(url)
            .ok()
            .is_some_and(|url| url.host_str() == Some(self.cdn_host.as_str()))
    }
}

impl Rule {
    fn matches(&self, scope: &Scope) -> bool {
        self.environment == scope.environment
            && self.cloud == scope.cloud
            && self.region == scope.region
            && self.deployment == scope.deployment
            && (self.accounts.is_empty() || self.accounts.contains(&scope.account))
    }

    fn source(&self) -> Option<Source> {
        if self.environment.is_empty()
            || !matches!(self.cloud.as_str(), "aws" | "azure" | "gcp")
            || self.region.is_empty()
            || self.deployment.is_empty()
            || self.buckets.iter().any(|source| !source.is_valid())
        {
            return None;
        }
        let source_region = if self.cloud == "aws" {
            self.region.as_str()
        } else {
            "us-east-1"
        };
        let mut matching = self
            .buckets
            .iter()
            .filter(|source| source.region == source_region);
        let source = matching.next()?;
        // Multiple buckets in one region are ambiguous; CloudFront is the fallback.
        if matching.next().is_some() {
            return None;
        }
        Some(source.clone())
    }
}

/// Re-open the path on every attempt, including projected-volume symlink updates.
pub fn source_from_file(path: &Path, scope: &Scope, force_cloudfront: bool) -> Option<Source> {
    if force_cloudfront {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(CONFIG_LIMIT + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > CONFIG_LIMIT {
        return None;
    }
    let config: Config = serde_json::from_slice(&bytes).ok()?;
    if config.version != 1 || config.force_cloudfront {
        return None;
    }
    let mut matching = config.scopes.iter().filter(|rule| rule.matches(scope));
    let rule = matching.next()?;
    // Overlapping rules are ambiguous, even if one would enable S3. This includes
    // an account listed in one rule and covered by another rule's empty list.
    if matching.next().is_some() || !rule.enabled {
        return None;
    }
    rule.source()
}

#[allow(clippy::disallowed_methods)]
fn configured_source() -> Option<Source> {
    let force = std::env::var("DBT_ARTIFACT_FORCE_CLOUDFRONT").unwrap_or_default();
    let scope: Scope = serde_json::from_str(&std::env::var("DBT_ARTIFACT_SCOPE").ok()?).ok()?;
    let path = std::env::var("DBT_ARTIFACT_SOURCE_CONFIG").ok()?;
    source_from_file(Path::new(&path), &scope, !force.is_empty() && force != "0")
}

fn artifact_key(url: &str) -> Option<String> {
    let url = url::Url::parse(url).ok()?;
    if url.scheme() != "https"
        || !matches!(url.host_str(), Some(PRODUCTION_CDN_HOST | STAGING_CDN_HOST))
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    let key = percent_encoding::percent_decode_str(url.path().strip_prefix('/')?)
        .decode_utf8()
        .ok()?
        .into_owned();
    let binary_key = key.strip_prefix("fs/cli/").is_some_and(|filename| {
        let archive = filename.strip_suffix(".sha256").unwrap_or(filename);
        let version = archive
            .strip_prefix("fs-v")
            .or_else(|| archive.strip_prefix("fs-db-runner-v"));
        archive.ends_with(".tar.gz")
            && version.is_some_and(|value| value.starts_with(|c: char| c.is_ascii_digit()))
            && filename
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'+' | b'-' | b'_'))
    });
    if key == "fs/versions.json" || binary_key {
        if key
            .split('/')
            .any(|part| part == ".." || part == "." || part.is_empty())
        {
            return None;
        }
        Some(key)
    } else {
        None
    }
}

fn configured_source_for_url(url: &str) -> Option<(String, Source)> {
    let key = artifact_key(url)?;
    let source = configured_source()?;
    if !source.matches_url(url) {
        return None;
    }
    Some((key, source))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DownloadError(pub &'static str);

impl std::fmt::Display for DownloadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{SOURCE_FAILURE}: {}", self.0)
    }
}
impl std::error::Error for DownloadError {}

fn expected_checksum(checksum: &str) -> Result<String, DownloadError> {
    let expected = checksum.split_whitespace().next().unwrap_or_default();
    if expected.len() != 64 || !expected.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(DownloadError("invalid_checksum"));
    }
    Ok(expected.to_ascii_lowercase())
}

pub fn verify_checksum(bytes: &[u8], checksum: &str) -> Result<(), DownloadError> {
    if format!("{:x}", Sha256::digest(bytes)) != expected_checksum(checksum)? {
        return Err(DownloadError("checksum_mismatch"));
    }
    Ok(())
}

/// Record a public artifact transport result without logging request URLs or credentials.
pub fn record_download(
    artifact: &str,
    source: &str,
    duration: Duration,
    bytes: usize,
    reason: Option<&str>,
) {
    let Some(key) = artifact_key(artifact) else {
        return;
    };
    record_download_result(&key, source, None, duration, bytes, reason);
}

fn artifact_type(key: &str) -> &'static str {
    if key.ends_with("/versions.json") {
        "manifest"
    } else if key.ends_with(".sha256") {
        "checksum"
    } else if key.contains("/cli/fs-db-runner") {
        "runner"
    } else {
        "main"
    }
}

fn record_download_result(
    key: &str,
    source: &str,
    s3: Option<(&Source, u32)>,
    duration: Duration,
    bytes: usize,
    reason: Option<&str>,
) {
    let artifact_type = artifact_type(key);
    let (bucket, region, attempts) = s3.map_or(("", "", String::new()), |(source, attempts)| {
        (
            source.bucket.as_str(),
            source.region.as_str(),
            format!(" attempts={attempts}"),
        )
    });
    let duration_ms = duration.as_millis();
    let result = if reason.is_none() {
        "success"
    } else {
        "failure"
    };
    let reason = reason.unwrap_or("");
    emit_info_log_message(format!(
        "artifact_download source={source} artifact_type={artifact_type} result={result} bucket={bucket:?} region={region:?} key={key:?} bytes={bytes} duration_ms={duration_ms} reason={reason:?}{attempts}"
    ));
}

struct Transport {
    runtime: tokio::runtime::Runtime,
    clients: Arc<Mutex<HashMap<Source, Client>>>,
}

fn transport() -> Result<&'static Transport, DownloadError> {
    static TRANSPORT: OnceLock<Result<Transport, DownloadError>> = OnceLock::new();
    TRANSPORT
        .get_or_init(|| {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .thread_name("artifact-download")
                .build()
                .map_err(|_| DownloadError("runtime"))?;
            Ok(Transport {
                runtime,
                clients: Arc::default(),
            })
        })
        .as_ref()
        .map_err(|e| *e)
}

struct S3Failure<'a> {
    reason: &'static str,
    retryable: Option<bool>,
    stage: &'static str,
    sdk_variant: &'static str,
    connector_kind: &'static str,
    http_status: Option<u16>,
    s3_code: Option<&'a str>,
    request_id: Option<&'a str>,
    extended_request_id: Option<&'a str>,
}

type RequestFailureKind = (&'static str, &'static str, &'static str);

impl<'a> S3Failure<'a> {
    fn request(
        raw: Option<&'a HttpResponse>,
        s3_code: Option<&'a str>,
        (sdk_variant, connector_kind, reason): RequestFailureKind,
    ) -> Self {
        let http_status = raw.map(|response| response.status().as_u16());
        Self {
            reason: classify_s3_response(s3_code, http_status).unwrap_or(reason),
            retryable: None,
            stage: "request",
            sdk_variant,
            connector_kind,
            http_status,
            s3_code,
            request_id: raw.and_then(|response| response.headers().get("x-amz-request-id")),
            extended_request_id: raw.and_then(|response| response.headers().get("x-amz-id-2")),
        }
    }
}

fn classify_s3_response(code: Option<&str>, status: Option<u16>) -> Option<&'static str> {
    Some(match (code, status) {
        // Without ListBucket, S3 also returns AccessDenied for a missing key.
        (Some("AccessDenied"), _) => "access_denied_or_missing",
        (
            Some("InvalidAccessKeyId" | "ExpiredToken" | "InvalidToken" | "SignatureDoesNotMatch"),
            _,
        ) => "auth",
        (Some("NoSuchKey" | "NoSuchBucket"), _) => "missing_object",
        (Some("ServiceUnavailable" | "InternalError"), _) => "server_error",
        (Some("SlowDown" | "Throttling" | "ThrottlingException"), _) => "throttled",
        (Some("RequestTimeout" | "RequestTimeoutException"), _) => "sdk_timeout",
        (_, Some(429)) => "throttled",
        (_, Some(408)) => "sdk_timeout",
        (_, Some(500..=599)) => "server_error",
        _ => return None,
    })
}

fn s3_download_error(reason: &'static str) -> DownloadError {
    // Keep the failure reasons that callers can read from the CLI error.
    DownloadError(match reason {
        "access_denied_or_missing" | "auth" | "missing_object" | "body" | "checksum_mismatch" => {
            reason
        }
        "sdk_timeout" | "dispatch_timeout" => "timeout",
        _ => "request",
    })
}

fn get_object_download_error(error: &SdkError<GetObjectError>) -> DownloadError {
    let code = error
        .as_service_error()
        .and_then(ProvideErrorMetadata::code);
    let status = error
        .raw_response()
        .map(|response| response.status().as_u16());
    let reason = classify_s3_response(code, status).unwrap_or_else(|| match error {
        SdkError::TimeoutError(_) => "sdk_timeout",
        SdkError::DispatchFailure(error) if error.is_timeout() => "dispatch_timeout",
        _ => "request",
    });
    s3_download_error(reason)
}

fn classify_get_object_error(error: &SdkError<GetObjectError>) -> S3Failure<'_> {
    let raw = error.raw_response();
    let s3_code = error.as_service_error().and_then(|error| error.code());
    let kind = match error {
        SdkError::ConstructionFailure(_) => ("construction", "", "request"),
        SdkError::TimeoutError(_) => SDK_TIMEOUT,
        SdkError::DispatchFailure(error) => connector_failure(error.as_connector_error()),
        SdkError::ResponseError(_) => ("response", "", "response"),
        SdkError::ServiceError(_) => ("service", "", "request"),
        _ => ("unknown", "", "request"),
    };
    S3Failure::request(raw, s3_code, kind)
}

const SDK_TIMEOUT: RequestFailureKind = ("timeout", "", "sdk_timeout");

fn connector_failure(error: Option<&ConnectorError>) -> RequestFailureKind {
    match error {
        Some(error) if error.is_timeout() => ("dispatch", "timeout", "dispatch_timeout"),
        Some(error) if error.is_io() => ("dispatch", "io", "dispatch_io"),
        Some(error) if error.is_user() => ("dispatch", "user", "request_setup"),
        Some(error) if error.as_other().is_some() => ("dispatch", "other", "dispatch_transient"),
        Some(_) => ("dispatch", "other", "dispatch_other"),
        None => ("other", "", "request_setup"),
    }
}

fn is_body_checksum_error(error: &dyn std::error::Error) -> bool {
    let mut source = error.source();
    while let Some(error) = source {
        if error.is::<aws_smithy_checksums::body::validate::Error>() {
            return true;
        }
        source = error.source();
    }
    false
}

fn safe_s3_field(value: Option<&str>) -> &str {
    value
        .filter(|value| {
            value.len() <= 256
                && value.bytes().all(|b| {
                    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'+' | b'/' | b'=')
                })
        })
        .unwrap_or("")
}

fn record_attempt_failure(
    source: &Source,
    key: &str,
    attempt: u32,
    duration: Duration,
    failure: &S3Failure<'_>,
) {
    let mut details = serde_json::json!({
        "source": "s3",
        "artifact_type": artifact_type(key),
        "bucket": source.bucket,
        "region": source.region,
        "key": key,
        "attempt": attempt,
        "max_attempts": MAX_DOWNLOAD_ATTEMPTS,
        "duration_ms": duration.as_millis(),
        "reason": failure.reason,
        "stage": failure.stage,
        "sdk_variant": failure.sdk_variant,
        "connector_kind": failure.connector_kind,
        "http_status": failure.http_status,
        "s3_code": safe_s3_field(failure.s3_code),
        "request_id": safe_s3_field(failure.request_id),
        "extended_request_id": safe_s3_field(failure.extended_request_id),
    });
    if let Some(retryable) = failure.retryable {
        details["retryable"] = retryable.into();
    }
    emit_info_log_message(format!("{S3_ATTEMPT_FAILURE_PREFIX}{details}"));
}

#[derive(Debug)]
struct ActiveAttempt {
    started: Instant,
    response: Option<ResponseMetadata>,
    reading_body: bool,
}

#[derive(Debug)]
struct ResponseMetadata {
    http_status: u16,
    request_id: String,
    extended_request_id: String,
}

impl ActiveAttempt {
    fn timeout_failure(&self, kind: RequestFailureKind) -> S3Failure<'_> {
        let mut failure = S3Failure::request(None, None, kind);
        if let Some(response) = &self.response {
            failure.http_status = Some(response.http_status);
            failure.request_id = Some(&response.request_id);
            failure.extended_request_id = Some(&response.extended_request_id);
        }
        if self.reading_body {
            failure.stage = "body";
            failure.retryable = Some(false);
        }
        failure
    }
}

#[derive(Debug, Default)]
struct AttemptState {
    count: u32,
    active: Option<ActiveAttempt>,
}

#[derive(Debug)]
struct DownloadAttempts {
    source: Source,
    key: String,
    state: SyncMutex<AttemptState>,
}

impl DownloadAttempts {
    fn count(&self) -> u32 {
        self.state.lock().unwrap().count
    }

    fn start(&self, started: Instant) {
        let mut state = self.state.lock().unwrap();
        state.count += 1;
        state.active = Some(ActiveAttempt {
            started,
            response: None,
            reading_body: false,
        });
    }

    fn record_response(&self, response: &HttpResponse) {
        let mut state = self.state.lock().unwrap();
        if let Some(attempt) = &mut state.active {
            attempt.response = Some(ResponseMetadata {
                http_status: response.status().as_u16(),
                request_id: safe_s3_field(response.request_id()).to_owned(),
                extended_request_id: safe_s3_field(response.extended_request_id()).to_owned(),
            });
        }
    }

    fn start_body(&self) {
        let mut state = self.state.lock().unwrap();
        if let Some(attempt) = &mut state.active {
            attempt.reading_body = true;
        }
    }

    fn take_active(&self) -> Option<(u32, ActiveAttempt)> {
        let mut state = self.state.lock().unwrap();
        let attempt = state.active.take()?;
        Some((state.count, attempt))
    }

    fn record_failure(&self, failure: &S3Failure<'_>) {
        if let Some((count, attempt)) = self.take_active() {
            self.log_failure(count, attempt.started.elapsed(), failure);
        }
    }

    fn record_deadline(&self) {
        if let Some((count, attempt)) = self.take_active() {
            let failure = attempt.timeout_failure(("deadline", "", "timeout"));
            self.log_failure(count, attempt.started.elapsed(), &failure);
        }
    }

    fn log_failure(&self, count: u32, duration: Duration, failure: &S3Failure<'_>) {
        record_attempt_failure(&self.source, &self.key, count, duration, failure);
    }
}

#[derive(Debug)]
struct GetObjectAttemptInterceptor(Arc<DownloadAttempts>);

impl Intercept for GetObjectAttemptInterceptor {
    fn name(&self) -> &'static str {
        "GetObjectAttemptInterceptor"
    }

    fn read_before_attempt(
        &self,
        _: &BeforeTransmitInterceptorContextRef<'_>,
        _: &RuntimeComponents,
        config: &mut ConfigBag,
    ) -> Result<(), BoxError> {
        // The SDK can skip the completion hook when an attempt times out.
        if let Some((count, attempt)) = self.0.take_active() {
            let duration = config
                .load::<TimeoutConfig>()
                .and_then(TimeoutConfig::operation_attempt_timeout)
                .unwrap_or_else(|| attempt.started.elapsed());
            let failure = attempt.timeout_failure(SDK_TIMEOUT);
            self.0.log_failure(count, duration, &failure);
        }
        self.0.start(Instant::now());
        Ok(())
    }

    fn read_after_transmit(
        &self,
        context: &BeforeDeserializationInterceptorContextRef<'_>,
        _: &RuntimeComponents,
        _: &mut ConfigBag,
    ) -> Result<(), BoxError> {
        // Save the headers before the SDK reads a possible error body.
        self.0.record_response(context.response());
        Ok(())
    }

    fn read_after_attempt(
        &self,
        context: &FinalizerInterceptorContextRef<'_>,
        _: &RuntimeComponents,
        _: &mut ConfigBag,
    ) -> Result<(), BoxError> {
        if let Some(Err(error)) = context.output_or_error() {
            let raw = context.response();
            let s3_code = error
                .as_operation_error()
                .and_then(|error| error.downcast_ref::<GetObjectError>())
                .and_then(ProvideErrorMetadata::code);
            let kind = if error.is_operation_error() {
                ("service", "", "request")
            } else if error.is_timeout_error() {
                SDK_TIMEOUT
            } else if error.is_response_error() || raw.is_some() {
                ("response", "", "response")
            } else {
                connector_failure(error.as_connector_error())
            };
            self.0
                .record_failure(&S3Failure::request(raw, s3_code, kind));
        }
        Ok(())
    }
}

async fn s3_client(clients: &Mutex<HashMap<Source, Client>>, source: &Source) -> Client {
    let mut clients = clients.lock().await;
    if let Some(client) = clients.get(source) {
        client.clone()
    } else {
        // The SDK's shared identity cache refreshes temporary credentials.
        let config = aws_config::defaults(BehaviorVersion::latest())
            .region(Region::new(source.region.clone()))
            .retry_config(RetryConfig::standard().with_max_attempts(SDK_MAX_ATTEMPTS))
            .timeout_config(
                TimeoutConfig::builder()
                    .operation_timeout(Duration::from_secs(30))
                    .operation_attempt_timeout(Duration::from_secs(15))
                    .build(),
            )
            .load()
            .await;
        let client = Client::new(&config);
        // Bound the cache when a source configuration changes repeatedly.
        if clients.len() >= 8 {
            clients.clear();
        }
        clients.insert(source.clone(), client.clone());
        client
    }
}

async fn download(
    clients: Arc<Mutex<HashMap<Source, Client>>>,
    source: Source,
    key: String,
    timeout: Duration,
) -> Result<Vec<u8>, DownloadError> {
    let started = Instant::now();
    let attempts = Arc::new(DownloadAttempts {
        source,
        key,
        state: SyncMutex::default(),
    });
    let result = tokio::time::timeout(timeout, async {
        let client = s3_client(&clients, &attempts.source).await;
        let mut body_retry = false;
        loop {
            let previous_attempts = attempts.count();
            let request_started = Instant::now();
            let mut request = client
                .get_object()
                .bucket(&attempts.source.bucket)
                .key(&attempts.key)
                .customize()
                .interceptor(GetObjectAttemptInterceptor(attempts.clone()));
            // A body retry shares the original download's request budget.
            let remaining = MAX_DOWNLOAD_ATTEMPTS - previous_attempts;
            if remaining < SDK_MAX_ATTEMPTS {
                request = request.config_override(
                    aws_sdk_s3::config::Builder::new()
                        .retry_config(RetryConfig::standard().with_max_attempts(remaining)),
                );
            }
            let mut response = match request.send().await {
                Ok(response) => response,
                Err(error) => {
                    if attempts.count() == previous_attempts {
                        attempts.start(request_started);
                    }
                    if let Some((count, attempt)) = attempts.take_active() {
                        let failure = if matches!(error, SdkError::TimeoutError(_)) {
                            attempt.timeout_failure(SDK_TIMEOUT)
                        } else {
                            classify_get_object_error(&error)
                        };
                        attempts.log_failure(count, attempt.started.elapsed(), &failure);
                        return Err(s3_download_error(failure.reason));
                    }
                    return Err(get_object_download_error(&error));
                }
            };
            attempts.start_body();
            let error = match std::mem::take(&mut response.body).collect().await {
                Ok(body) => return Ok(body.into_bytes().to_vec()),
                Err(error) => error,
            };
            let checksum_error = is_body_checksum_error(&error);
            let failure = S3Failure {
                reason: if checksum_error {
                    "checksum_mismatch"
                } else {
                    "body"
                },
                retryable: Some(!checksum_error),
                stage: "body",
                sdk_variant: "body",
                connector_kind: "",
                http_status: None,
                s3_code: None,
                request_id: response.request_id(),
                extended_request_id: response.extended_request_id(),
            };
            attempts.record_failure(&failure);
            if checksum_error || body_retry || attempts.count() >= MAX_DOWNLOAD_ATTEMPTS {
                return Err(s3_download_error(failure.reason));
            }
            body_retry = true;
            let delay = 50 + rand::random_range(0..=25);
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        attempts.record_deadline();
        Err(DownloadError("timeout"))
    });
    record_download_result(
        &attempts.key,
        "s3",
        Some((&attempts.source, attempts.count())),
        started.elapsed(),
        result.as_ref().map_or(0, |bytes| bytes.len()),
        result.as_ref().err().map(|error| error.0),
    );
    result
}

/// None means use the caller's existing public transport. No credentials are loaded.
pub async fn fetch(url: &str) -> Option<Result<Vec<u8>, DownloadError>> {
    let (key, source) = configured_source_for_url(url)?;
    Some(match transport() {
        Ok(transport) => transport
            .runtime
            .spawn(
                download(transport.clients.clone(), source, key, DOWNLOAD_TIMEOUT)
                    .in_current_span(),
            )
            .await
            .unwrap_or(Err(DownloadError("runtime"))),
        Err(error) => Err(error),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tracing_subscriber::prelude::*;

    #[test]
    fn classifies_s3_request_failures() {
        use aws_sdk_s3::error::ErrorMetadata;
        use aws_sdk_s3::primitives::SdkBody;

        for (code, status, reason) in [
            (Some("AccessDenied"), 403, "access_denied_or_missing"),
            (Some("ExpiredToken"), 400, "auth"),
            (Some("InvalidAccessKeyId"), 403, "auth"),
            (Some("InvalidToken"), 403, "auth"),
            (Some("NoSuchKey"), 404, "missing_object"),
            (Some("NoSuchBucket"), 404, "missing_object"),
            (Some("SlowDown"), 503, "throttled"),
            (Some("ServiceUnavailable"), 503, "server_error"),
            (Some("InternalError"), 503, "server_error"),
            (Some("RequestTimeout"), 503, "sdk_timeout"),
            (None, 429, "throttled"),
            (None, 503, "server_error"),
            (None, 500, "server_error"),
            (None, 408, "sdk_timeout"),
            (None, 400, "request"),
        ] {
            let mut metadata = ErrorMetadata::builder();
            if let Some(code) = code {
                metadata = metadata.code(code);
            }
            let error = SdkError::service_error(
                GetObjectError::generic(metadata.build()),
                HttpResponse::new(status.try_into().unwrap(), SdkBody::empty()),
            );
            let failure = classify_get_object_error(&error);
            assert_eq!((failure.sdk_variant, failure.reason), ("service", reason));
            assert_eq!(failure.http_status, Some(status));
            assert_eq!(failure.s3_code, code);
            assert_eq!(get_object_download_error(&error), s3_download_error(reason));
        }

        let test_error = || std::io::Error::other("test");
        for (error, variant, connector_kind, reason) in [
            (
                SdkError::construction_failure(test_error()),
                "construction",
                "",
                "request",
            ),
            (
                SdkError::timeout_error(test_error()),
                "timeout",
                "",
                "sdk_timeout",
            ),
            (
                SdkError::dispatch_failure(ConnectorError::io(test_error().into())),
                "dispatch",
                "io",
                "dispatch_io",
            ),
            (
                SdkError::dispatch_failure(ConnectorError::timeout(test_error().into())),
                "dispatch",
                "timeout",
                "dispatch_timeout",
            ),
            (
                SdkError::dispatch_failure(ConnectorError::user(test_error().into())),
                "dispatch",
                "user",
                "request_setup",
            ),
            (
                SdkError::dispatch_failure(ConnectorError::other(test_error().into(), None)),
                "dispatch",
                "other",
                "dispatch_other",
            ),
            (
                SdkError::response_error(
                    test_error(),
                    HttpResponse::new(200u16.try_into().unwrap(), SdkBody::empty()),
                ),
                "response",
                "",
                "response",
            ),
        ] {
            let failure = classify_get_object_error(&error);
            assert_eq!(
                (failure.sdk_variant, failure.connector_kind, failure.reason),
                (variant, connector_kind, reason)
            );
            assert_eq!(get_object_download_error(&error), s3_download_error(reason));
        }
    }

    #[derive(Clone, Default)]
    struct Messages(Arc<std::sync::Mutex<Vec<String>>>);

    impl tracing::field::Visit for Messages {
        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            if field.name() == "message" {
                self.0.lock().unwrap().push(value.to_owned());
            }
        }

        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            if field.name() == "message" {
                self.0.lock().unwrap().push(format!("{value:?}"));
            }
        }
    }

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Messages {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            event.record(&mut self.clone());
        }
    }

    #[test]
    fn download_messages_preserve_provenance_without_structured_fields() {
        let messages = Messages::default();
        let source = Source {
            bucket: "private-test".into(),
            region: "us-east-1".into(),
            cdn_host: production_cdn_host(),
        };
        let subscriber = tracing_subscriber::registry().with(messages.clone());
        tracing::subscriber::with_default(subscriber, || {
            for (key, artifact_type) in [
                ("fs/versions.json", "manifest"),
                ("fs/cli/fs-v2.0.2-linux.tar.gz", "main"),
                ("fs/cli/fs-db-runner-v2.0.2-linux.tar.gz", "runner"),
                ("fs/cli/fs-v2.0.2-linux.tar.gz.sha256", "checksum"),
            ] {
                record_download_result(
                    key,
                    "s3",
                    Some((&source, 1)),
                    Duration::from_millis(42),
                    123,
                    None,
                );
                let captured = messages.0.lock().unwrap();
                let message = captured.last().unwrap();
                for expected in [
                    "artifact_download source=s3".to_string(),
                    format!("artifact_type={artifact_type}"),
                    "result=success".into(),
                    "bucket=\"private-test\"".into(),
                    "region=\"us-east-1\"".into(),
                    format!("key={key:?}"),
                    "bytes=123".into(),
                    "duration_ms=42".into(),
                ] {
                    assert!(message.contains(&expected), "{message}");
                }
            }
            record_download_result(
                "fs/versions.json",
                "s3",
                Some((&source, 1)),
                Duration::ZERO,
                0,
                Some("auth"),
            );
            record_download(
                "https://public.cdn.getdbt.com/fs/versions.json",
                "cloudfront",
                Duration::ZERO,
                123,
                None,
            );
        });
        let captured = messages.0.lock().unwrap();
        assert_eq!(captured.len(), 6);
        assert!(captured[4].contains("source=s3 artifact_type=manifest result=failure"));
        assert!(captured[4].contains("reason=\"auth\""));
        assert!(captured[5].contains("source=cloudfront artifact_type=manifest result=success"));
        assert!(captured[5].contains("key=\"fs/versions.json\""));
        assert!(!captured[5].contains("private-test"));
    }

    #[test]
    fn unsupported_public_urls_are_not_recorded() {
        let messages = Messages::default();
        let subscriber = tracing_subscriber::registry().with(messages.clone());
        tracing::subscriber::with_default(subscriber, || {
            for url in [
                "https://public.cdn.getdbt.com/fs/versions.json?token=secret",
                "https://user:secret@public.cdn.getdbt.com/fs/versions.json",
                "https://public.cdn.getdbt.com/fs/cli/fs-v2.0.2%0Aforged-linux.tar.gz",
                "https://public.cdn.getdbt.com/fs/install/install.sh",
                "https://public.cdn.getdbt.com/fs/install/install.ps1",
            ] {
                record_download(url, "cloudfront", Duration::ZERO, 1, None);
            }
        });
        let captured = messages.0.lock().unwrap();
        assert!(captured.is_empty(), "{captured:?}");
    }

    fn scope() -> Scope {
        Scope {
            environment: "prod".into(),
            cloud: "aws".into(),
            region: "us-east-1".into(),
            deployment: "local".into(),
            account: "1".into(),
        }
    }
    fn config() -> serde_json::Value {
        json!({"version":1,"force_cloudfront":false,"scopes":[{"environment":"prod","cloud":"aws","region":"us-east-1","deployment":"local","accounts":[],"enabled":true,"buckets":[{"bucket":"private-test","region":"us-east-1"}]}]})
    }

    #[test]
    fn empty_or_missing_account_list_matches_all_accounts_in_the_same_scope() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");

        for environment in ["dev", "staging", "prod"] {
            for omit_accounts in [false, true] {
                let mut matching_scope = scope();
                matching_scope.environment = environment.into();
                let mut value = config();
                value["scopes"][0]["environment"] = json!(environment);
                if omit_accounts {
                    value["scopes"][0]
                        .as_object_mut()
                        .unwrap()
                        .remove("accounts");
                }
                std::fs::write(&path, value.to_string()).unwrap();

                for account in ["1", "2", "999999"] {
                    matching_scope.account = account.into();
                    assert!(source_from_file(&path, &matching_scope, false).is_some());
                }

                for mismatched_scope in [
                    Scope {
                        environment: "other".into(),
                        ..matching_scope.clone()
                    },
                    Scope {
                        cloud: "azure".into(),
                        ..matching_scope.clone()
                    },
                    Scope {
                        region: "us-west-2".into(),
                        ..matching_scope.clone()
                    },
                    Scope {
                        deployment: "other".into(),
                        ..matching_scope.clone()
                    },
                ] {
                    assert!(source_from_file(&path, &mismatched_scope, false).is_none());
                }
            }
        }
    }

    #[test]
    fn nonempty_account_list_limits_production_accounts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut value = config();
        value["scopes"][0]["accounts"] = json!(["1"]);
        std::fs::write(&path, value.to_string()).unwrap();

        assert!(source_from_file(&path, &scope(), false).is_some());
        let other_account = Scope {
            account: "2".into(),
            ..scope()
        };
        assert!(source_from_file(&path, &other_account, false).is_none());
    }

    #[test]
    fn account_in_empty_and_listed_rules_uses_cloudfront() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut value = config();
        let mut listed = value["scopes"][0].clone();
        listed["accounts"] = json!(["1"]);
        listed["buckets"][0]["bucket"] = json!("private-listed");
        value["scopes"].as_array_mut().unwrap().push(listed);
        std::fs::write(&path, value.to_string()).unwrap();

        // The overlap selects CloudFront, so one account cannot get its own bucket.
        assert!(source_from_file(&path, &scope(), false).is_none());
        let other_account = Scope {
            account: "2".into(),
            ..scope()
        };
        assert_eq!(
            source_from_file(&path, &other_account, false).map(|source| source.bucket),
            Some("private-test".to_string())
        );
    }

    #[test]
    fn malformed_account_lists_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");

        for accounts in [json!(null), json!("1"), json!([1])] {
            let mut value = config();
            value["scopes"][0]["accounts"] = accounts;
            std::fs::write(&path, value.to_string()).unwrap();

            assert!(source_from_file(&path, &scope(), false).is_none());
        }
    }

    #[test]
    fn controls_reload_and_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        assert!(source_from_file(&path, &scope(), false).is_none());

        for omit_accounts in [false, true] {
            let mut enabled_config = config();
            if omit_accounts {
                enabled_config["scopes"][0]
                    .as_object_mut()
                    .unwrap()
                    .remove("accounts");
            }
            std::fs::write(&path, enabled_config.to_string()).unwrap();
            assert!(source_from_file(&path, &scope(), false).is_some());
            assert!(source_from_file(&path, &scope(), true).is_none());
            for mutation in [
                "global",
                "disabled",
                "overlap",
                "region",
                "duplicate_region",
                "bucket",
                "account",
                "invalid",
            ] {
                let mut value = enabled_config.clone();
                match mutation {
                    "global" => value["force_cloudfront"] = json!(true),
                    "disabled" => value["scopes"][0]["enabled"] = json!(false),
                    "overlap" => {
                        let duplicate = value["scopes"][0].clone();
                        value["scopes"].as_array_mut().unwrap().push(duplicate);
                    }
                    "region" => value["scopes"][0]["buckets"][0]["region"] = json!("us-west-2"),
                    "duplicate_region" => {
                        let duplicate = value["scopes"][0]["buckets"][0].clone();
                        value["scopes"][0]["buckets"]
                            .as_array_mut()
                            .unwrap()
                            .push(duplicate);
                    }
                    "bucket" => value["scopes"][0]["buckets"][0]["bucket"] = json!("INVALID"),
                    "account" => value["scopes"][0]["accounts"] = json!(["2"]),
                    _ => value["version"] = json!(2),
                }
                std::fs::write(&path, value.to_string()).unwrap();
                assert!(
                    source_from_file(&path, &scope(), false).is_none(),
                    "{mutation}"
                );
            }
        }
        std::fs::write(&path, "invalid").unwrap();
        assert!(source_from_file(&path, &scope(), false).is_none());
    }

    #[test]
    fn oversized_config_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut valid = config().to_string();
        valid.push_str(&" ".repeat(CONFIG_LIMIT as usize - valid.len()));
        std::fs::write(&path, &valid).unwrap();
        assert!(source_from_file(&path, &scope(), false).is_some());

        std::fs::write(&path, format!("{valid}unexpected trailing content")).unwrap();
        assert!(source_from_file(&path, &scope(), false).is_none());
    }

    #[test]
    fn selects_the_required_regional_bucket() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut value = config();
        value["scopes"][0]["buckets"] = json!([
            {"bucket":"private-east","region":"us-east-1"},
            {"bucket":"private-west","region":"us-west-2"}
        ]);

        std::fs::write(&path, value.to_string()).unwrap();
        assert_eq!(
            source_from_file(&path, &scope(), false),
            Some(Source {
                bucket: "private-east".into(),
                region: "us-east-1".into(),
                cdn_host: production_cdn_host(),
            })
        );

        let mut west_scope = scope();
        west_scope.region = "us-west-2".into();
        value["scopes"][0]["region"] = json!("us-west-2");
        std::fs::write(&path, value.to_string()).unwrap();
        assert_eq!(
            source_from_file(&path, &west_scope, false),
            Some(Source {
                bucket: "private-west".into(),
                region: "us-west-2".into(),
                cdn_host: production_cdn_host(),
            })
        );

        let mut azure_scope = scope();
        azure_scope.cloud = "azure".into();
        azure_scope.region = "eastus2".into();
        value["scopes"][0]["cloud"] = json!("azure");
        value["scopes"][0]["region"] = json!("eastus2");
        std::fs::write(&path, value.to_string()).unwrap();
        assert_eq!(
            source_from_file(&path, &azure_scope, false),
            Some(Source {
                bucket: "private-east".into(),
                region: "us-east-1".into(),
                cdn_host: production_cdn_host(),
            })
        );
    }

    #[test]
    fn staging_cdn_requires_an_explicit_matching_source() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut value = config();
        std::fs::write(&path, value.to_string()).unwrap();
        let production = source_from_file(&path, &scope(), false).unwrap();
        let staging_url = "https://public.staging.cdn.getdbt.com/fs/versions.json";
        assert!(artifact_key(staging_url).is_some());
        assert!(!production.matches_url(staging_url));

        value["scopes"][0]["buckets"][0]["cdn_host"] = json!(STAGING_CDN_HOST);
        std::fs::write(&path, value.to_string()).unwrap();
        let staging = source_from_file(&path, &scope(), false).unwrap();
        assert!(staging.matches_url(staging_url));
        assert!(!staging.matches_url("https://public.cdn.getdbt.com/fs/versions.json"));

        value["scopes"][0]["buckets"][0]["cdn_host"] = json!("untrusted.example.com");
        std::fs::write(&path, value.to_string()).unwrap();
        assert!(source_from_file(&path, &scope(), false).is_none());
    }

    #[test]
    fn only_artifact_urls_are_redirected_and_keys_are_decoded_once() {
        assert_eq!(
            artifact_key("https://public.cdn.getdbt.com/fs/cli/fs-v2.0.2%2Bbuild-linux.tar.gz"),
            Some("fs/cli/fs-v2.0.2+build-linux.tar.gz".into())
        );
        assert_eq!(
            artifact_key(
                "https://public.cdn.getdbt.com/fs/cli/fs-db-runner-v2.0.2-linux.tar.gz.sha256"
            ),
            Some("fs/cli/fs-db-runner-v2.0.2-linux.tar.gz.sha256".into())
        );
        for url in [
            "http://public.cdn.getdbt.com/fs/versions.json",
            "https://example.com/fs/versions.json",
            "https://public.cdn.getdbt.com/fs/install/install.sh",
            "https://public.cdn.getdbt.com/fs/cli/fs-v2.0.2-linux.zip",
            "https://public.cdn.getdbt.com/fs/cli/fs-v2.0.2-linux.tar.gz/other",
            "https://public.cdn.getdbt.com/fs/cli/fs-v2.0.2%0Aforged-linux.tar.gz",
            "https://public.cdn.getdbt.com/fs/adbc/snowflake/adbc_driver_snowflake-1.0%2Bdbt-linux.so.zst",
            "https://public.cdn.getdbt.com/fs/adbc/snowflake/driver.zst",
            "https://public.cdn.getdbt.com/fs/adbc/snowflake/latest.json",
            "https://public.cdn.getdbt.com/fs/adbc/snowflake/adbc_driver_snowflake-1.0/other.zst",
            "https://public.cdn.getdbt.com/fs/adbc/a%2F..%2Fb",
            "https://public.cdn.getdbt.com/fs/versions.json?token=secret",
        ] {
            assert!(artifact_key(url).is_none(), "{url}");
        }
    }

    #[test]
    fn verifies_payload_and_checksum_format() {
        let hash = format!("{:x}", Sha256::digest(b"trusted"));
        assert!(verify_checksum(b"trusted", &format!("{hash}  archive.tar.gz\n")).is_ok());
        assert_eq!(
            verify_checksum(b"corrupt", &hash),
            Err(DownloadError("checksum_mismatch"))
        );
        assert_eq!(
            verify_checksum(b"trusted", ""),
            Err(DownloadError("invalid_checksum"))
        );
    }

    async fn download_from_test_s3(
        responses: Vec<String>,
        download_timeout: Option<Duration>,
        attempt_timeout: Option<Duration>,
    ) -> (Result<Vec<u8>, DownloadError>, Messages, Vec<String>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", server.local_addr().unwrap());
        let (download_done, mut wait_for_download) = tokio::sync::oneshot::channel();
        let response_count = responses.len();
        let requests = tokio::spawn(async move {
            let mut requests = Vec::new();
            let mut stalled_streams = Vec::new();
            for response in responses {
                let (mut stream, _) = server.accept().await.unwrap();
                let mut request = Vec::new();
                let mut buffer = [0; 1024];
                while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                    let size = stream.read(&mut buffer).await.unwrap();
                    assert!(size > 0);
                    request.extend_from_slice(&buffer[..size]);
                }
                stream.write_all(response.as_bytes()).await.unwrap();
                requests.push(String::from_utf8(request).unwrap().to_ascii_lowercase());
                if attempt_timeout.is_some()
                    || (download_timeout.is_some() && requests.len() == response_count)
                {
                    stalled_streams.push(stream);
                }
            }
            if !stalled_streams.is_empty() {
                let _ = (&mut wait_for_download).await;
            }
            requests
        });
        let mut timeout_config = TimeoutConfig::builder();
        timeout_config.set_operation_attempt_timeout(attempt_timeout);
        let config = aws_sdk_s3::config::Builder::new()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::new("us-east-1"))
            .credentials_provider(aws_sdk_s3::config::Credentials::new(
                "test-access",
                "test-secret",
                Some("test-session".into()),
                None,
                "test",
            ))
            .endpoint_url(endpoint)
            .force_path_style(true)
            .retry_config(
                RetryConfig::standard()
                    .with_max_attempts(SDK_MAX_ATTEMPTS)
                    .with_initial_backoff(Duration::from_millis(1)),
            )
            .timeout_config(timeout_config.build())
            .build();
        let (result, messages) =
            download_from_test_client(config, download_timeout.unwrap_or(DOWNLOAD_TIMEOUT)).await;
        let _ = download_done.send(());
        let requests = tokio::time::timeout(Duration::from_secs(2), requests)
            .await
            .expect("downloader did not make all expected requests")
            .unwrap();
        (result, messages, requests)
    }

    async fn download_from_test_client(
        config: aws_sdk_s3::Config,
        timeout: Duration,
    ) -> (Result<Vec<u8>, DownloadError>, Messages) {
        use tracing::instrument::WithSubscriber;
        let source = Source {
            bucket: "private-test".into(),
            region: "us-east-1".into(),
            cdn_host: production_cdn_host(),
        };
        let clients = Arc::new(Mutex::new(HashMap::from([(
            source.clone(),
            Client::from_conf(config),
        )])));
        let messages = Messages::default();
        let result = download(
            clients,
            source,
            "fs/cli/fs-v2.0.2+build-linux.tar.gz".into(),
            timeout,
        )
        .with_subscriber(tracing_subscriber::registry().with(messages.clone()))
        .await;
        (result, messages)
    }

    const TEST_DOWNLOAD_OK: &str =
        "HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\ntrusted";

    fn stalled_s3_error(request_id: &str) -> String {
        format!(
            "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 100\r\nx-amz-request-id: {request_id}\r\nx-amz-id-2: test-extended+id/==\r\n\r\n<Error>"
        )
    }

    #[tokio::test]
    async fn logs_missing_credential_token_as_request_setup_failure() {
        use aws_config::provider_config::ProviderConfig;
        use aws_config::web_identity_token::{
            StaticConfiguration, WebIdentityTokenCredentialsProvider,
        };

        let dir = tempfile::tempdir().unwrap();
        let region = Region::new("us-east-1");
        let provider_config = ProviderConfig::without_region().with_region(Some(region.clone()));
        let credentials = WebIdentityTokenCredentialsProvider::builder()
            .configure(&provider_config)
            .static_configuration(StaticConfiguration {
                web_identity_token_file: dir.path().join("missing-token"),
                role_arn: "arn:aws:iam::000000000000:role/test".into(),
                session_name: "test".into(),
            })
            .build();
        let config = aws_sdk_s3::config::Builder::new()
            .behavior_version(BehaviorVersion::latest())
            .region(region)
            .endpoint_url("http://127.0.0.1:1")
            .credentials_provider(credentials)
            .retry_config(RetryConfig::standard().with_max_attempts(SDK_MAX_ATTEMPTS))
            .build();
        let (result, messages) = download_from_test_client(config, Duration::from_secs(2)).await;
        assert_eq!(result, Err(DownloadError("request")));

        let captured = messages.0.lock().unwrap();
        let mut failures = captured
            .iter()
            .filter_map(|message| message.strip_prefix(S3_ATTEMPT_FAILURE_PREFIX));
        let failure: serde_json::Value = serde_json::from_str(failures.next().unwrap()).unwrap();
        assert_eq!(failure["reason"], "request_setup");
        assert_eq!(failure["sdk_variant"], "other");
        assert_eq!(failure["connector_kind"], "");
        assert_eq!(failure["stage"], "request");
        assert_eq!(failure["attempt"], 1);
        assert!(failure["http_status"].is_null());
        assert!(failures.next().is_none());
    }

    #[tokio::test]
    async fn sdk_signs_temporary_credentials_and_preserves_object_keys() {
        let (result, messages, requests) =
            download_from_test_s3(vec![TEST_DOWNLOAD_OK.into()], None, None).await;
        assert_eq!(result.unwrap(), b"trusted");
        assert!(requests[0].contains("/private-test/fs/cli/fs-v2.0.2%2bbuild-linux.tar.gz"));
        for request in requests {
            assert!(request.contains("authorization: aws4-hmac-sha256"));
            assert!(request.contains("x-amz-security-token: test-session"));
            assert!(!request.contains("test-secret"));
        }
        let captured = messages.0.lock().unwrap();
        let downloads: Vec<_> = captured
            .iter()
            .filter(|message| message.starts_with("artifact_download "))
            .collect();
        assert_eq!(downloads.len(), 1);
        for message in downloads {
            for expected in [
                "source=s3 artifact_type=main result=success",
                "bucket=\"private-test\"",
                "region=\"us-east-1\"",
                "key=\"fs/cli/fs-v2.0.2+build-linux.tar.gz\"",
                "bytes=7",
                "attempts=1",
            ] {
                assert!(message.contains(expected), "{message}");
            }
            assert!(!message.contains("test-secret"));
            assert!(!message.contains("test-session"));
        }
    }

    fn test_s3_error(status: &str, code: &str) -> String {
        let body = format!(
            "<Error><Code>{code}</Code><Message>https://example.com/?token=secret</Message></Error>"
        );
        format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\nx-amz-request-id: test-request\r\nx-amz-id-2: test-extended+id/==\r\n\r\n{body}",
            body.len(),
        )
    }

    #[tokio::test]
    async fn retries_s3_download_up_to_three_attempts() {
        let server_error = test_s3_error("500 Internal Server Error", "InternalError");
        let throttled = test_s3_error("503 Service Unavailable", "SlowDown");
        let incomplete_headers = "HTTP/1.1 200 OK\r\nContent-Length: 7\r\n";
        let truncated_body = "HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\nx-amz-request-id: test-body\r\n\r\nshort";
        let access_denied = test_s3_error("403 Forbidden", "AccessDenied");
        let bad_checksum = "HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\nx-amz-checksum-crc32: AAAAAA==\r\n\r\ntrusted";
        for (responses, expected, failures) in [
            (
                vec![incomplete_headers.into(), TEST_DOWNLOAD_OK.into()],
                Ok(b"trusted".to_vec()),
                vec!["dispatch_transient"],
            ),
            (
                vec![
                    server_error.clone(),
                    truncated_body.into(),
                    TEST_DOWNLOAD_OK.into(),
                ],
                Ok(b"trusted".to_vec()),
                vec!["server_error", "body"],
            ),
            (
                vec![server_error.clone(), throttled.clone()],
                Err(DownloadError("request")),
                vec!["server_error", "throttled"],
            ),
            (
                vec![server_error.clone(), truncated_body.into(), throttled],
                Err(DownloadError("request")),
                vec!["server_error", "body", "throttled"],
            ),
            (
                vec![truncated_body.into(), server_error, TEST_DOWNLOAD_OK.into()],
                Ok(b"trusted".to_vec()),
                vec!["body", "server_error"],
            ),
            (
                vec![truncated_body.into(), truncated_body.into()],
                Err(DownloadError("body")),
                vec!["body", "body"],
            ),
            (
                vec![access_denied],
                Err(DownloadError("access_denied_or_missing")),
                vec!["access_denied_or_missing"],
            ),
            (
                vec![bad_checksum.into()],
                Err(DownloadError("checksum_mismatch")),
                vec!["checksum_mismatch"],
            ),
        ] {
            let attempts = responses.len();
            let (result, messages, requests) = download_from_test_s3(responses, None, None).await;
            assert_eq!(result, expected);
            assert_eq!(requests.len(), attempts);
            let captured = messages.0.lock().unwrap();
            let failures_logged: Vec<_> = captured
                .iter()
                .filter_map(|message| message.strip_prefix(S3_ATTEMPT_FAILURE_PREFIX))
                .collect();
            assert_eq!(failures_logged.len(), failures.len());
            for (index, (payload, reason)) in failures_logged.iter().zip(failures).enumerate() {
                let details: serde_json::Value = serde_json::from_str(payload).unwrap();
                assert_eq!(details["source"], "s3");
                assert_eq!(details["artifact_type"], "main");
                assert_eq!(details["attempt"], json!(index + 1));
                assert_eq!(details["max_attempts"], 3);
                assert_eq!(details["reason"], reason);
                match reason {
                    "body" => assert_eq!(details["retryable"], true),
                    "checksum_mismatch" => assert_eq!(details["retryable"], false),
                    _ => assert!(details.get("retryable").is_none()),
                }
                if reason == "server_error" {
                    assert_eq!(details["sdk_variant"], "service");
                    assert_eq!(details["http_status"], 500);
                    assert_eq!(details["s3_code"], "InternalError");
                    assert_eq!(details["request_id"], "test-request");
                    assert_eq!(details["extended_request_id"], "test-extended+id/==");
                }
                for secret in [
                    "http://",
                    "https://",
                    "token=secret",
                    "test-access",
                    "test-secret",
                    "test-session",
                ] {
                    assert!(!payload.contains(secret), "{payload}");
                }
            }
            let summary = captured
                .iter()
                .find(|message| message.starts_with("artifact_download "))
                .unwrap();
            assert!(
                summary.contains(&format!("attempts={attempts}")),
                "{summary}"
            );
        }
    }

    #[tokio::test]
    async fn logs_bare_s3_server_errors_without_guessing_retryability() {
        for (status, label) in [(501, "Not Implemented"), (503, "Service Unavailable")] {
            let mut responses = vec![format!(
                "HTTP/1.1 {status} {label}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )];
            let expected = if status == 503 {
                responses.push(TEST_DOWNLOAD_OK.into());
                Ok(b"trusted".to_vec())
            } else {
                Err(DownloadError("request"))
            };
            let expected_attempts = responses.len();
            let (result, messages, requests) = download_from_test_s3(responses, None, None).await;
            assert_eq!(result, expected);
            assert_eq!(requests.len(), expected_attempts);
            let captured = messages.0.lock().unwrap();
            let mut failures = captured
                .iter()
                .filter_map(|message| message.strip_prefix(S3_ATTEMPT_FAILURE_PREFIX));
            let failure: serde_json::Value =
                serde_json::from_str(failures.next().unwrap()).unwrap();
            assert_eq!(failure["reason"], "server_error");
            assert_eq!(failure["http_status"], status);
            assert_eq!(failure["s3_code"], "");
            assert!(failure.get("retryable").is_none());
            assert!(failures.next().is_none());
            let summary = captured
                .iter()
                .find(|message| message.starts_with("artifact_download "))
                .unwrap();
            assert!(summary.contains(&format!("attempts={expected_attempts}")));
        }
    }

    #[tokio::test]
    async fn logs_sdk_attempt_timeouts_before_retry_and_on_final_failure() {
        let (result, messages, requests) = download_from_test_s3(
            vec![String::new(), String::new()],
            None,
            Some(Duration::from_millis(250)),
        )
        .await;
        assert_eq!(result, Err(DownloadError("timeout")));
        assert_eq!(requests.len(), 2);
        let captured = messages.0.lock().unwrap();
        let failures: Vec<serde_json::Value> = captured
            .iter()
            .filter_map(|message| message.strip_prefix(S3_ATTEMPT_FAILURE_PREFIX))
            .map(|payload| serde_json::from_str(payload).unwrap())
            .collect();
        assert_eq!(failures.len(), 2);
        assert_eq!(failures[0]["duration_ms"], 250);
        for (index, failure) in failures.iter().enumerate() {
            assert_eq!(failure["attempt"], json!(index + 1));
            assert_eq!(failure["stage"], "request");
            assert_eq!(failure["sdk_variant"], "timeout");
            assert_eq!(failure["reason"], "sdk_timeout");
            assert!(failure["http_status"].is_null());
            assert_eq!(failure["request_id"], "");
            assert!(failure.get("retryable").is_none());
        }
    }

    #[tokio::test]
    async fn logs_response_headers_when_sdk_times_out_reading_an_error() {
        let (result, messages, requests) = download_from_test_s3(
            vec![
                stalled_s3_error("first-request"),
                stalled_s3_error("second-request"),
            ],
            None,
            Some(Duration::from_millis(250)),
        )
        .await;
        assert_eq!(result, Err(DownloadError("timeout")));
        assert_eq!(requests.len(), 2);
        let captured = messages.0.lock().unwrap();
        let failures: Vec<serde_json::Value> = captured
            .iter()
            .filter_map(|message| message.strip_prefix(S3_ATTEMPT_FAILURE_PREFIX))
            .map(|payload| serde_json::from_str(payload).unwrap())
            .collect();
        assert_eq!(failures.len(), 2);
        for (index, (failure, request_id)) in failures
            .iter()
            .zip(["first-request", "second-request"])
            .enumerate()
        {
            assert_eq!(failure["attempt"], json!(index + 1));
            assert_eq!(failure["stage"], "request");
            assert_eq!(failure["reason"], "sdk_timeout");
            assert_eq!(failure["http_status"], 503);
            assert_eq!(failure["request_id"], request_id);
            assert_eq!(failure["extended_request_id"], "test-extended+id/==");
        }
    }

    #[tokio::test]
    async fn logs_stage_and_request_ids_when_download_deadline_stops_an_attempt() {
        for (response, stage, status, request_id, extended_request_id) in [
            (String::new(), "request", None, "", ""),
            (
                stalled_s3_error("test-error-request"),
                "request",
                Some(503),
                "test-error-request",
                "test-extended+id/==",
            ),
            (
                "HTTP/1.1 200 OK\r\nContent-Length: 7\r\nx-amzn-requestid: test-request\r\nx-amz-id-2: test-extended+id/==\r\n\r\nshort".into(),
                "body",
                Some(200),
                "test-request",
                "test-extended+id/==",
            ),
        ] {
            let (result, messages, requests) =
                download_from_test_s3(vec![response], Some(Duration::from_secs(1)), None)
                    .await;
            assert_eq!(result, Err(DownloadError("timeout")));
            assert_eq!(requests.len(), 1);
            let captured = messages.0.lock().unwrap();
            let payload = captured
                .iter()
                .find_map(|message| message.strip_prefix(S3_ATTEMPT_FAILURE_PREFIX))
                .unwrap();
            let failure: serde_json::Value = serde_json::from_str(payload).unwrap();
            assert_eq!(failure["attempt"], 1);
            assert_eq!(failure["max_attempts"], 3);
            assert_eq!(failure["reason"], "timeout");
            assert_eq!(failure["sdk_variant"], "deadline");
            assert_eq!(failure["stage"], stage);
            assert_eq!(failure["http_status"], json!(status));
            assert_eq!(failure["request_id"], request_id);
            assert_eq!(failure["extended_request_id"], extended_request_id);
            if stage == "body" {
                assert_eq!(failure["retryable"], false);
            } else {
                assert!(failure.get("retryable").is_none());
            }
        }
    }
}
