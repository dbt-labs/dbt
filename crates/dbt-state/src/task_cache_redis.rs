use async_trait::async_trait;
use chrono::{Duration, Utc};
use redis::aio::{ConnectionLike, MultiplexedConnection};
use redis::cluster::ClusterClient;
use redis::cluster_async::ClusterConnection;
use redis::{Client, TlsCertificates};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use tokio::sync::Mutex;
use tokio::time::Duration as TokioDuration;

use dbt_common::ErrorCode;
use dbt_common::tracing::dbt_emit::{emit_info_log_message, emit_warn_log_message};
use dbt_schemas_core::dbt_cloud::ResolvedCloudConfig;

use crate::task_cache::{
    BACKOFF_FACTOR, BUFFER_TIME, INITIAL_DELAY, MAX_DELAY, TaskCache, TaskState, TaskValue,
    TaskValues,
};

const EXPIRATION_TIME: i64 = 30 * 24 * 60 * 60; // 30 days in seconds

/// Opens a fresh connection with the login the cache was created with.
enum FreshConnection {
    Single(Client),
    Cluster(ClusterClient),
    #[cfg(test)]
    Fake {
        opened: Arc<std::sync::atomic::AtomicUsize>,
        error: Option<String>,
    },
}

impl FreshConnection {
    /// The error from opening a fresh connection, or `None` if it opens or
    /// gives no answer in time.
    async fn error(&self) -> Option<String> {
        #[cfg(test)]
        if let Self::Fake { opened, error } = self {
            opened.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(TokioDuration::from_millis(20)).await;
            return error.clone();
        }
        let attempt = async {
            match self {
                Self::Single(client) => client.get_multiplexed_tokio_connection().await.err(),
                Self::Cluster(client) => client.get_async_connection().await.err(),
                #[cfg(test)]
                Self::Fake { .. } => None,
            }
        };
        tokio::time::timeout(LOGIN_CHECK_TIMEOUT, attempt)
            .await
            .ok()
            .flatten()
            .map(|e| e.to_string())
    }
}

/// The login check behind every heartbeat of one cache. Heartbeats that fail
/// together share one fresh connection and its answer, so an outage is not
/// met with a connection per held lock.
struct SharedLoginCheck {
    fresh_connection: FreshConnection,
    reuse_for: TokioDuration,
    last: Mutex<Option<(tokio::time::Instant, Option<String>)>>,
}

impl SharedLoginCheck {
    fn new(fresh_connection: FreshConnection, reuse_for: TokioDuration) -> Self {
        Self {
            fresh_connection,
            reuse_for,
            last: Mutex::new(None),
        }
    }

    /// The error from a fresh connection: the last answer while its check
    /// started less than `reuse_for` ago, otherwise a new one. Callers that arrive while a
    /// connection is being opened wait for its answer.
    async fn error(&self) -> Option<String> {
        let mut last = self.last.lock().await;
        if let Some((started_at, answer)) = last.as_ref()
            && started_at.elapsed() < self.reuse_for
        {
            return answer.clone();
        }
        let started_at = tokio::time::Instant::now();
        let answer = self.fresh_connection.error().await;
        *last = Some((started_at, answer.clone()));
        answer
    }
}

pub struct TaskCacheRedis<T: ConnectionLike> {
    connection: Mutex<T>,
    login_check: SharedLoginCheck,
    project_id: String,
    environment_id: String,
    account_id: String,
    key_prefix: String,
}

impl TaskCacheRedis<MultiplexedConnection> {
    /// Get a TaskCacheRedis instance for a non-cluster redis
    pub async fn new_single(
        uri: &str,
        key_prefix: &str,
        cloud_config: Option<&ResolvedCloudConfig>,
    ) -> Result<Self, String> {
        let client =
            Client::open(uri).map_err(|e| format!("Failed to create Redis client: {e}"))?;
        let connection = client
            .get_multiplexed_tokio_connection()
            .await
            .map_err(|e| format!("Failed to get Redis connection: {e}"))?;

        let project_id = cloud_config
            .and_then(|c| c.project_id.clone())
            .ok_or_else(|| {
                String::from("cloud config project_id is required for redis task cache")
            })?;
        let environment_id = cloud_config
            .and_then(|c| c.environment_id.clone())
            .ok_or_else(|| {
                String::from("cloud config environment_id is required for redis task cache")
            })?;
        let account_id = cloud_config
            .and_then(|c| c.account_identifier.clone())
            .ok_or_else(|| {
                String::from("cloud config account_identifier is required for redis task cache")
            })?;

        Ok(Self {
            connection: Mutex::new(connection),
            login_check: SharedLoginCheck::new(
                FreshConnection::Single(client),
                LOGIN_CHECK_INTERVAL,
            ),
            project_id,
            environment_id,
            account_id,
            key_prefix: key_prefix.to_string(),
        })
    }
}

impl TaskCacheRedis<ClusterConnection> {
    /// Get a TaskCacheRedis instance for a redis cluster
    pub async fn new_cluster(
        uri: &str,
        tls_check_hostnames: bool,
        key_prefix: &str,
        tls_ca_data: Option<String>,
        cloud_config: Option<&ResolvedCloudConfig>,
    ) -> Result<Self, String> {
        let mut builder = ClusterClient::builder(vec![uri.to_string()])
            .danger_accept_invalid_hostnames(!tls_check_hostnames);
        if let Some(ca_data) = &tls_ca_data {
            builder = builder.certs(TlsCertificates {
                root_cert: Some(ca_data.as_bytes().to_vec()),
                client_tls: None,
            });
        }
        let client = builder
            .build()
            .map_err(|e| format!("Failed to create Redis client: {e}"))?;
        let connection = client
            .get_async_connection()
            .await
            .map_err(|e| format!("Failed to get Redis connection: {e}"))?;

        let project_id = cloud_config
            .and_then(|c| c.project_id.clone())
            .ok_or_else(|| {
                String::from("cloud config project_id is required for redis task cache")
            })?;
        let environment_id = cloud_config
            .and_then(|c| c.environment_id.clone())
            .ok_or_else(|| {
                String::from("cloud config environment_id is required for redis task cache")
            })?;
        let account_id = cloud_config
            .and_then(|c| c.account_identifier.clone())
            .ok_or_else(|| {
                String::from("cloud config account_identifier is required for redis task cache")
            })?;

        Ok(Self {
            connection: Mutex::new(connection),
            login_check: SharedLoginCheck::new(
                FreshConnection::Cluster(client),
                LOGIN_CHECK_INTERVAL,
            ),
            project_id,
            environment_id,
            account_id,
            key_prefix: key_prefix.to_string(),
        })
    }
}

impl<T: ConnectionLike> TaskCacheRedis<T> {
    /// Stamps `value.timestamp` after acquiring the connection, then writes
    /// it. The deadline we promise must reflect when the write actually
    /// goes out, not how long we waited behind other traffic on the
    /// connection this is shared with every waiter's poll.
    ///
    /// The write is conditioned on the start key still holding
    /// `expected_start_json`: returns `Ok(false)` instead of writing if some
    /// other owner has since reclaimed the task, so a worker evicted as
    /// stale can't keep clobbering the new owner's heartbeat with its own.
    async fn set_heartbeat_value(
        &self,
        task_id: &str,
        value: &mut TaskValue,
        delay: Duration,
        expected_start_json: &str,
    ) -> Result<bool, String> {
        let mut con = self.connection.lock().await;
        value.timestamp = heartbeat_deadline(Utc::now(), delay);
        let heartbeat_json = serde_json::to_string(value).map_err(|e| e.to_string())?;
        let start_key = self.key(task_id, "start");
        let heartbeat_key = self.key(task_id, "heartbeat");

        cas_then_set(
            &mut *con,
            &start_key,
            expected_start_json,
            &[(&heartbeat_key, &heartbeat_json)],
        )
        .await
    }

    /// Get a single value for an already fully-qualified key (see [`Self::key`]).
    async fn _get_json_value(&self, full_key: &str) -> Result<Option<TaskValue>, String> {
        let mut con = self.connection.lock().await;

        let results: (Option<String>, i32) = redis::pipe()
            .get(full_key)
            .expire(full_key, EXPIRATION_TIME)
            .query_async(&mut *con)
            .await
            .map_err(|e| e.to_string())?;

        results
            .0
            .map(|v| serde_json::from_str(&v).map_err(|e| e.to_string()))
            .transpose()
    }

    /// Get multiple values for a given list of keys.
    async fn get_json_values(&self, keys: &[String]) -> Result<Vec<Option<TaskValue>>, String> {
        let mut con = self.connection.lock().await;

        // Use MGET to fetch all keys in one go
        let values: Vec<Option<String>> = redis::cmd("MGET")
            .arg(keys)
            .query_async(&mut *con)
            .await
            .map_err(|e| e.to_string())?;
        // Reset expiration for all keys that exist
        for key in keys {
            let exists: bool = redis::cmd("EXISTS")
                .arg(key)
                .query_async(&mut *con)
                .await
                .map_err(|e| e.to_string())?;

            if exists {
                redis::cmd("EXPIRE")
                    .arg(key)
                    .arg(EXPIRATION_TIME)
                    .query_async::<bool>(&mut *con)
                    .await
                    .map_err(|e| e.to_string())?;
            }
        }

        // Deserialize each value into an Option<TaskValue>
        values
            .into_iter()
            .map(|value| {
                value
                    .map(|v| serde_json::from_str(&v).map_err(|e| e.to_string()))
                    .transpose()
            })
            .collect()
    }

    fn key(&self, task_id: &str, suffix: &str) -> String {
        // NOTE:
        // The key_prefix is used in cloud dev envs to namespace keys to
        // developer environments because a shared redis cluster is used
        //
        // keys use task_id as the hash tag for cluster-wise multi-key operations:
        // https://redis.io/docs/latest/operate/oss_and_stack/reference/cluster-spec/#hash-tags
        format!(
            "{}fs-orc:{}:{}:{}/node/{{{}}}/{}",
            self.key_prefix, self.account_id, self.environment_id, self.project_id, task_id, suffix,
        )
    }
}

/// CAS helper shared by every write that's gated on a *different* key than
/// the one(s) being written: reads `cas_key`, and only if its value equals
/// `expected_json` applies `writes` (each becomes `SET key value EX
/// EXPIRATION_TIME`) atomically, returning whether the CAS succeeded.
///
/// Used by `set_heartbeat_value` and `stop_task`, both of which gate a write
/// on the task's `start` key still matching the value its owner acquired the
/// lock with. Not used by `try_start_task` or `try_cleanup_task`: both of
/// those CAS against the very key they then write (or delete), a different
/// shape than "check one key, write others".
async fn cas_then_set<C: ConnectionLike>(
    con: &mut C,
    cas_key: &str,
    expected_json: &str,
    writes: &[(&str, &str)],
) -> Result<bool, String> {
    let mut lua = String::from("if redis.call('GET', KEYS[1]) == ARGV[1] then\n");
    for i in 0..writes.len() {
        let idx = i + 2;
        lua.push_str(&format!(
            "redis.call('SET', KEYS[{idx}], ARGV[{idx}], 'EX', {EXPIRATION_TIME})\n"
        ));
    }
    lua.push_str("return 1\nelse\nreturn 0\nend");

    let script = redis::Script::new(&lua);
    let mut invocation = script.prepare_invoke();
    invocation.key(cas_key).arg(expected_json);
    for (write_key, write_value) in writes {
        invocation.key(*write_key).arg(*write_value);
    }

    let result: i32 = invocation
        .invoke_async(con)
        .await
        .map_err(|e| e.to_string())?;

    Ok(result == 1)
}

/// Deadline a heartbeat write promises: the next tick, plus extra slack so a
/// slow write under connection contention isn't mistaken for a dead holder.
fn heartbeat_deadline(now: chrono::DateTime<Utc>, delay: Duration) -> chrono::DateTime<Utc> {
    let contention_buffer = Duration::microseconds(delay.num_microseconds().unwrap() / 4);
    now + delay + contention_buffer
}

/// How long a failed heartbeat write waits before retrying. Independent of
/// the success-path backoff (`delay`): that backoff can grow to MAX_DELAY,
/// and retrying at that pace after a failure could land after the deadline
/// our last successful write promised, letting a waiter think we're dead.
const HEARTBEAT_RETRY_DELAY: Duration = Duration::seconds(1);

/// How long to sleep before the next heartbeat attempt. A failure always
/// retries at the short, fixed `HEARTBEAT_RETRY_DELAY`, never at `delay`
/// itself, since `delay` may already have backed off well past what a
/// waiter will tolerate.
fn heartbeat_sleep_duration(delay: Duration, write_succeeded: bool) -> Duration {
    if write_succeeded {
        delay
    } else {
        HEARTBEAT_RETRY_DELAY
    }
}

/// The backoff for the *next* attempt. Only grows after a success; a
/// failure leaves it untouched so the retry doesn't inherit a backoff that
/// has already grown past what the last successful write promised.
fn next_heartbeat_delay(delay: Duration, write_succeeded: bool) -> Duration {
    if !write_succeeded {
        return delay;
    }
    let max = MAX_DELAY.num_microseconds().unwrap();
    let cur = delay.num_microseconds().unwrap();
    Duration::microseconds((cur * BACKOFF_FACTOR).min(max))
}

/// Whether this write's outcome is worth a log line: only the edges of a
/// failure streak (the first failure, and the recovery after one), not every
/// retry in between. A sustained Redis outage would otherwise log once per
/// second per held lock for as long as it lasts.
fn should_emit_heartbeat_warning(was_failing: bool, write_succeeded: bool) -> bool {
    write_succeeded == was_failing
}

const LOGIN_CHECK_TIMEOUT: TokioDuration = TokioDuration::from_secs(5);

/// Shortest gap between two login checks in one failure streak.
const LOGIN_CHECK_INTERVAL: TokioDuration = TokioDuration::from_secs(30);

/// Whether a failed heartbeat write should be followed by a login check on a
/// fresh connection. A cluster connection drops a node whose reconnect is
/// refused and reports only that no connection is left, so the write error
/// alone cannot tell a refused login from an outage.
fn login_check_due(
    warned: Option<ErrorCode>,
    err: &str,
    since_last_check: Option<TokioDuration>,
) -> bool {
    warned != Some(ErrorCode::StateHeartbeatRedisAuthFailed)
        && redis_warning_code(ErrorCode::StateHeartbeatFailed, err)
            == ErrorCode::StateHeartbeatFailed
        && since_last_check.is_none_or(|gap| gap >= LOGIN_CHECK_INTERVAL)
}

/// The code to warn with for a failed heartbeat write, if any. `warned` is
/// the code this failure streak has already warned with, and `login_check`
/// is the error from a fresh connection, when one was tried and failed. A
/// streak warns on its first failure, and once more if a later failure turns
/// out to be a refused login.
fn heartbeat_failure_warning(
    warned: Option<ErrorCode>,
    err: &str,
    login_check: Option<&str>,
) -> Option<ErrorCode> {
    let code = redis_warning_code(ErrorCode::StateHeartbeatFailed, err);
    let code = match login_check {
        Some(check) if code == ErrorCode::StateHeartbeatFailed => redis_warning_code(code, check),
        _ => code,
    };
    match warned {
        None => Some(code),
        Some(ErrorCode::StateHeartbeatFailed)
            if code == ErrorCode::StateHeartbeatRedisAuthFailed =>
        {
            Some(code)
        }
        Some(_) => None,
    }
}

/// A login check running beside the heartbeat, and the failed write it is for.
/// The write is warned about once the check answers, so the retries never
/// wait on it.
struct LoginCheck {
    failure: String,
    answer: tokio::task::JoinHandle<Option<String>>,
}

/// Waits out the delay before the next heartbeat write. Returns the login
/// check's answer if it arrives during the wait; the wait is `delay` either way.
async fn wait_for_retry(
    delay: TokioDuration,
    login_check: Option<&mut tokio::task::JoinHandle<Option<String>>>,
) -> Option<Option<String>> {
    let sleep = tokio::time::sleep(delay);
    tokio::pin!(sleep);
    let Some(login_check) = login_check else {
        sleep.await;
        return None;
    };
    tokio::select! {
        _ = &mut sleep => None,
        answer = login_check => {
            sleep.await;
            Some(answer.ok().flatten())
        }
    }
}

/// Warns about a failed heartbeat write, unless this failure streak has
/// already warned with the same code.
fn warn_heartbeat_failure(warned: &mut Option<ErrorCode>, err: &str, login_check: Option<&str>) {
    let Some(code) = heartbeat_failure_warning(*warned, err, login_check) else {
        return;
    };
    let detail = match login_check {
        Some(check) if code == ErrorCode::StateHeartbeatRedisAuthFailed => {
            format!("{err} (a fresh connection failed: {check})")
        }
        _ => err.to_string(),
    };
    emit_warn_log_message(
        code,
        format!("Heartbeat write failed, retrying silently until it recovers: {detail}"),
    );
    *warned = Some(code);
}

/// The code to warn with for a Redis failure: `default`, unless the error
/// text says Redis refused the login. A refused heartbeat write has its own
/// code, so each refusal follows only the rules written for its `default`.
pub fn redis_warning_code(default: ErrorCode, err: &str) -> ErrorCode {
    // Full phrases only: the text can carry a key built from a node name.
    const LOGIN_REFUSED: [&str; 3] = [
        "Password authentication failed",
        "WRONGPASS: invalid username-password pair",
        "NOAUTH: Authentication required",
    ];
    if !LOGIN_REFUSED.iter().any(|phrase| err.contains(phrase)) {
        return default;
    }
    match default {
        ErrorCode::StateHeartbeatFailed => ErrorCode::StateHeartbeatRedisAuthFailed,
        _ => ErrorCode::StateRedisAuthFailed,
    }
}

#[async_trait]
impl<T: ConnectionLike + Sync + Send + 'static> TaskCache for TaskCacheRedis<T> {
    async fn check_connection(&self) -> Result<(), String> {
        let mut con = self.connection.lock().await;
        redis::cmd("PING")
            .query_async::<String>(&mut *con)
            .await
            .map_err(|e| format!("Failed to connect to Redis: {e}"))?;
        Ok(())
    }

    async fn try_start_task(
        &self,
        key: &str,
        new_value: &TaskValue,
        old_value: &Option<TaskValue>,
    ) -> Result<bool, String> {
        let key = self.key(key, "start");
        let expected_value = old_value
            .as_ref()
            .map(|v| serde_json::to_string(v).map_err(|e| e.to_string()))
            .transpose()?
            .unwrap_or_else(|| "null".to_string());

        let lua = format!(
            "
            local current = redis.call('GET', KEYS[1])
            if current == false or current == ARGV[1] then
                redis.call('SET', KEYS[1], ARGV[2], 'EX', {EXPIRATION_TIME})
                return 1
            else
                return 0
            end
        "
        );

        let script = redis::Script::new(&lua);
        let result: i32 = script
            .key(&key)
            .arg(expected_value)
            .arg(serde_json::to_string(&new_value).map_err(|e| e.to_string())?)
            .invoke_async(&mut *self.connection.lock().await)
            .await
            .map_err(|e| e.to_string())?;

        Ok(result == 1)
    }

    async fn stop_task(
        &self,
        key: &str,
        value: &TaskValue,
        info: &crate::task_cache::TaskInfo,
        expected_start: &TaskValue,
    ) -> Result<(), String> {
        let start_key = self.key(key, "start");
        let stop_key = self.key(key, "stop");
        let info_key = self.key(key, "info");

        let expected_start_json =
            serde_json::to_string(expected_start).map_err(|e| e.to_string())?;
        let stop_json = serde_json::to_string(value).map_err(|e| e.to_string())?;
        let info_json = serde_json::to_string(info).map_err(|e| e.to_string())?;

        let wrote = cas_then_set(
            &mut *self.connection.lock().await,
            &start_key,
            &expected_start_json,
            &[(&stop_key, &stop_json), (&info_key, &info_json)],
        )
        .await?;

        if !wrote {
            // Another owner has since reclaimed this task; our completion is
            // stale and would have overwritten theirs.
            emit_warn_log_message(
                ErrorCode::StateStopRejected,
                format!(
                    "Discarded stale completion for task {key}: lock was reclaimed by another owner"
                ),
            );
        }

        Ok(())
    }

    async fn get_task_state(&self, task_id: &str) -> Result<(TaskState, TaskValues), String> {
        let keys = [
            self.key(task_id, "start"),
            self.key(task_id, "stop"),
            self.key(task_id, "heartbeat"),
        ];
        let values = self.get_json_values(&keys).await?;
        assert!(values.len() == 3, "Expected 3 values, got {}", values.len());

        let raw_start = values[0].as_ref();
        let raw_stop = values[1].as_ref();
        let raw_heartbeat = values[2].as_ref();

        let now = Utc::now();

        // Determine the expected owner_id from the start entry
        let expected_owner = match raw_start {
            Some(start_val) => &start_val.owner_id,
            None => {
                // If there's no start entry, we can't determine the owner
                return Ok((TaskState::NotStarted, (None, None, None)));
            }
        };

        // Validate owner_id for each entry
        // TODO: redundant validation on raw_start
        let start = raw_start
            .and_then(|val| val.validate_owner(expected_owner))
            .cloned();
        let stop = raw_stop
            .and_then(|val| val.validate_owner(expected_owner))
            .cloned();
        // If owner != expected_owner, then heartbeat is None
        let heartbeat = raw_heartbeat
            .and_then(|val| val.validate_owner(expected_owner))
            .cloned();

        let state = match (start.as_ref(), heartbeat.as_ref(), stop.as_ref()) {
            // Task has not started
            (None, _, _) => TaskState::NotStarted,

            // Task has started and completed
            (Some(start_val), maybe_hb_val, Some(stop_val)) => {
                if stop_val.timestamp >= start_val.timestamp {
                    TaskState::Completed
                } else if let Some(hb_val) = maybe_hb_val {
                    if now > hb_val.timestamp + BUFFER_TIME {
                        TaskState::Stale
                    } else {
                        TaskState::InProgress
                    }
                } else {
                    // If heartbeat is not set, then we should not be in progress
                    TaskState::Stale
                }
            }

            // Task has started, has heartbeat, but has not finished
            (Some(_), Some(hb_val), None) => {
                if now > hb_val.timestamp + BUFFER_TIME {
                    TaskState::Stale
                } else {
                    TaskState::InProgress
                }
            }

            // Task has started, no heartbeat
            (Some(start_val), None, None) => {
                if now > start_val.timestamp + BUFFER_TIME {
                    TaskState::Stale
                } else {
                    TaskState::InProgress
                }
            }
        };

        // If the state is Stale, we should include the raw stop value if it exists
        let task_values = if state == TaskState::Stale && raw_stop.is_some() {
            // Use the raw stop value even if owner validation failed previously
            let raw_stop_cloned = raw_stop.cloned();
            (start, heartbeat, raw_stop_cloned)
        } else {
            (start, heartbeat, stop)
        };

        Ok((state, task_values))
    }

    async fn start_heartbeat(
        self: Arc<Self>,
        key: &str,
        value: &TaskValue,
        start_value: &TaskValue,
        stop_signal: Arc<AtomicBool>,
    ) -> Result<(), String> {
        let task_id = key.to_string();
        let mut value = value.clone();
        let expected_start_json = serde_json::to_string(start_value).map_err(|e| e.to_string())?;
        let task_cache = self;

        tokio::spawn(async move {
            let mut delay = INITIAL_DELAY;
            let mut warned: Option<ErrorCode> = None;
            let mut last_login_check: Option<tokio::time::Instant> = None;
            let mut login_check: Option<LoginCheck> = None;

            loop {
                if stop_signal.load(Ordering::Relaxed) {
                    break;
                }

                let write_result = task_cache
                    .set_heartbeat_value(&task_id, &mut value, delay, &expected_start_json)
                    .await;
                let write_succeeded = matches!(&write_result, Ok(true));

                match &write_result {
                    Ok(true) => {
                        if let Some(check) = login_check.take() {
                            check.answer.abort();
                            warn_heartbeat_failure(&mut warned, &check.failure, None);
                        }
                        if should_emit_heartbeat_warning(warned.is_some(), true) {
                            emit_info_log_message("Heartbeat writes recovered");
                        }
                    }
                    Ok(false) => {
                        // Another owner reclaimed this task; further writes would
                        // only fight over a lock we no longer hold.
                        emit_warn_log_message(
                            ErrorCode::StateHeartbeatReclaimed,
                            "Heartbeat stopped: this worker's lock was reclaimed by another owner",
                        );
                    }
                    Err(_) if login_check.is_some() => {}
                    Err(err) => {
                        let since_last_check = last_login_check.map(|at| at.elapsed());
                        if login_check_due(warned, err, since_last_check) {
                            last_login_check = Some(tokio::time::Instant::now());
                            let task_cache = task_cache.clone();
                            login_check = Some(LoginCheck {
                                failure: err.clone(),
                                answer: tokio::spawn(async move {
                                    task_cache.login_check.error().await
                                }),
                            });
                        } else {
                            warn_heartbeat_failure(&mut warned, err, None);
                        }
                    }
                }
                if write_succeeded {
                    warned = None;
                    last_login_check = None;
                }

                if matches!(&write_result, Ok(false)) {
                    break;
                }

                let retry_wait = TokioDuration::from_micros(
                    heartbeat_sleep_duration(delay, write_succeeded)
                        .num_microseconds()
                        .unwrap() as u64,
                );
                let answer = wait_for_retry(
                    retry_wait,
                    login_check.as_mut().map(|check| &mut check.answer),
                )
                .await;
                let answered = answer.and_then(|answer| Some((answer, login_check.take()?)));
                if let Some((answer, check)) = answered {
                    warn_heartbeat_failure(&mut warned, &check.failure, answer.as_deref());
                }
                delay = next_heartbeat_delay(delay, write_succeeded);
            }

            if let Some(check) = login_check {
                check.answer.abort();
                warn_heartbeat_failure(&mut warned, &check.failure, None);
            }
        });

        Ok(())
    }

    /// get the heartbeat value for the task.
    async fn get_heartbeat(&self, key: &str) -> Result<TaskValue, String> {
        let key = self.key(key, "heartbeat");
        self._get_json_value(&key)
            .await?
            .ok_or_else(|| format!("No heartbeat value found for key: {key}"))
    }

    /// get the heartbeat value for the task.
    async fn get_start(&self, key: &str) -> Result<TaskValue, String> {
        let key = self.key(key, "start");
        self._get_json_value(&key)
            .await?
            .ok_or_else(|| format!("No start value found for key: {key}"))
    }
    async fn get_stop(&self, key: &str) -> Result<TaskValue, String> {
        let key = self.key(key, "stop");
        self._get_json_value(&key)
            .await?
            .ok_or_else(|| format!("No stop value found for key: {key}"))
    }

    async fn stop_heartbeat(&self, stop_signal: Arc<AtomicBool>) {
        //simply stop the heartbeat
        stop_signal.store(true, Ordering::Relaxed);
    }

    async fn try_cleanup_task(
        &self,
        key: &str,
        old_value: &Option<TaskValue>,
    ) -> Result<(), String> {
        let mut con = self.connection.lock().await;
        let key = self.key(key, "start");

        let serialized_value = serde_json::to_string(&old_value).map_err(|e| e.to_string())?;

        let lua = r#"
            if redis.call('GET', KEYS[1]) == ARGV[1] then
                redis.call('DEL', KEYS[1])
                return 1
            else
                return 0
            end
        "#;

        let result: i32 = redis::Script::new(lua)
            .key(&key)
            .arg(serialized_value)
            .invoke_async(&mut *con)
            .await
            .map_err(|e| e.to_string())?;

        if result != 1 {
            // This is for tests only, so using tracing directly is fine
            tracing::debug!("old value updated during clean up")
        }
        Ok(())
    }

    async fn get_info(&self, key: &str) -> Result<Option<crate::task_cache::TaskInfo>, String> {
        let mut con = self.connection.lock().await;
        let full_key = self.key(key, "info");

        let results: (Option<String>, i32) = redis::pipe()
            .get(&full_key)
            .expire(&full_key, EXPIRATION_TIME)
            .query_async(&mut *con)
            .await
            .map_err(|e| e.to_string())?;

        results
            .0
            .map(|v| serde_json::from_str(&v).map_err(|e| e.to_string()))
            .transpose()
    }

    async fn invalidate_task(&self, key: &str) -> Result<(), String> {
        let mut con = self.connection.lock().await;

        // Delete all four keys atomically
        redis::pipe()
            .atomic()
            .del(self.key(key, "start"))
            .del(self.key(key, "stop"))
            .del(self.key(key, "heartbeat"))
            .del(self.key(key, "info"))
            .query_async::<()>(&mut *con)
            .await
            .map_err(|e| format!("Failed to invalidate task {}: {}", key, e))
    }

    async fn clear_all(&self) -> Result<(), String> {
        let mut con = self.connection.lock().await;

        // Build the pattern to match all keys for this project/environment/account
        let pattern = format!(
            "{}fs-orc:{}:{}:{}/*",
            self.key_prefix, self.account_id, self.environment_id, self.project_id
        );

        // Use SCAN to find all matching keys (safer than KEYS for large datasets)
        let mut cursor = 0u64;
        let mut all_keys: Vec<String> = Vec::new();

        loop {
            let (new_cursor, keys): (u64, Vec<String>) = redis::cmd("SCAN")
                .arg(cursor)
                .arg("MATCH")
                .arg(&pattern)
                .arg("COUNT")
                .arg(1000)
                .query_async(&mut *con)
                .await
                .map_err(|e| format!("Failed to scan keys: {e}"))?;

            all_keys.extend(keys);
            cursor = new_cursor;

            if cursor == 0 {
                break;
            }
        }

        // Delete all found keys
        if !all_keys.is_empty() {
            redis::cmd("DEL")
                .arg(&all_keys)
                .query_async::<()>(&mut *con)
                .await
                .map_err(|e| format!("Failed to delete keys: {e}"))?;
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heartbeat_deadline_adds_a_quarter_of_the_delay_as_buffer() {
        let now = Utc::now();
        let deadline = heartbeat_deadline(now, Duration::seconds(8));
        assert_eq!(deadline - now, Duration::seconds(10));
    }

    #[test]
    fn heartbeat_deadline_buffer_grows_with_backoff() {
        let now = Utc::now();
        let short_margin = heartbeat_deadline(now, INITIAL_DELAY) - now - INITIAL_DELAY;
        let long_margin = heartbeat_deadline(now, MAX_DELAY) - now - MAX_DELAY;
        assert!(
            long_margin > short_margin,
            "a longer backoff should tolerate more jitter, not the same fixed buffer"
        );
    }

    #[test]
    fn failed_write_retries_fast_regardless_of_backoff() {
        assert_eq!(
            heartbeat_sleep_duration(MAX_DELAY, false),
            HEARTBEAT_RETRY_DELAY
        );
    }

    #[test]
    fn successful_write_sleeps_the_current_backoff() {
        assert_eq!(heartbeat_sleep_duration(INITIAL_DELAY, true), INITIAL_DELAY);
    }

    #[test]
    fn failed_write_does_not_grow_the_backoff() {
        assert_eq!(next_heartbeat_delay(INITIAL_DELAY, false), INITIAL_DELAY);
    }

    #[test]
    fn successful_write_doubles_the_backoff_up_to_the_max() {
        let doubled =
            Duration::microseconds(INITIAL_DELAY.num_microseconds().unwrap() * BACKOFF_FACTOR);
        assert_eq!(next_heartbeat_delay(INITIAL_DELAY, true), doubled);
        assert_eq!(next_heartbeat_delay(MAX_DELAY, true), MAX_DELAY);
    }

    #[test]
    fn first_failure_after_a_healthy_streak_warns() {
        assert!(should_emit_heartbeat_warning(false, false));
    }

    #[test]
    fn repeated_failures_do_not_warn_again() {
        assert!(!should_emit_heartbeat_warning(true, false));
    }

    #[test]
    fn recovery_after_a_failure_streak_warns() {
        assert!(should_emit_heartbeat_warning(true, true));
    }

    #[test]
    fn repeated_successes_do_not_warn() {
        assert!(!should_emit_heartbeat_warning(false, true));
    }

    const DEFAULT_CODES: [ErrorCode; 2] = [
        ErrorCode::StateLockUnavailable,
        ErrorCode::StateHeartbeatFailed,
    ];

    #[test]
    fn refused_login_warns_with_the_auth_code_for_where_it_happened() {
        for err in [
            "Failed to get Redis connection: Password authentication failed- AuthenticationFailed",
            "WRONGPASS: invalid username-password pair or user is disabled",
            "NOAUTH: Authentication required.",
        ] {
            assert_eq!(
                redis_warning_code(ErrorCode::StateLockUnavailable, err),
                ErrorCode::StateRedisAuthFailed,
                "{err}"
            );
            assert_eq!(
                redis_warning_code(ErrorCode::StateHeartbeatFailed, err),
                ErrorCode::StateHeartbeatRedisAuthFailed,
                "{err}"
            );
        }
    }

    #[test]
    fn refused_login_is_recognized_from_the_redis_client_errors() {
        let errors = [
            redis::RedisError::from((
                redis::ErrorKind::AuthenticationFailed,
                "Password authentication failed",
            )),
            redis::make_extension_error(
                "WRONGPASS".to_string(),
                Some("invalid username-password pair or user is disabled.".to_string()),
            ),
            redis::make_extension_error(
                "NOAUTH".to_string(),
                Some("Authentication required.".to_string()),
            ),
        ];
        for err in errors {
            assert_eq!(
                redis_warning_code(ErrorCode::StateLockUnavailable, &err.to_string()),
                ErrorCode::StateRedisAuthFailed,
                "{err}"
            );
        }
    }

    #[test]
    fn a_heartbeat_streak_warns_again_when_a_later_failure_is_a_refused_login() {
        let refused = "Password authentication failed- AuthenticationFailed";

        let first = heartbeat_failure_warning(None, "broken pipe", None);
        assert_eq!(first, Some(ErrorCode::StateHeartbeatFailed));
        assert_eq!(heartbeat_failure_warning(first, "broken pipe", None), None);

        let second = heartbeat_failure_warning(first, refused, None);
        assert_eq!(second, Some(ErrorCode::StateHeartbeatRedisAuthFailed));
        assert_eq!(heartbeat_failure_warning(second, refused, None), None);
        assert_eq!(heartbeat_failure_warning(second, "broken pipe", None), None);
    }

    #[test]
    fn a_dropped_cluster_connection_warns_by_what_a_fresh_login_says() {
        let dropped = "No connections found for multi-node operation- ClusterConnectionNotFound";
        let refused = "Failed to create initial connections - IoError: Password authentication failed- AuthenticationFailed";
        let unreachable =
            "Failed to create initial connections - IoError: Connection refused (os error 61)";

        assert_eq!(
            heartbeat_failure_warning(None, dropped, Some(refused)),
            Some(ErrorCode::StateHeartbeatRedisAuthFailed)
        );
        let outage = heartbeat_failure_warning(None, dropped, Some(unreachable));
        assert_eq!(outage, Some(ErrorCode::StateHeartbeatFailed));
        assert_eq!(heartbeat_failure_warning(outage, dropped, None), None);
        assert_eq!(
            heartbeat_failure_warning(outage, dropped, Some(refused)),
            Some(ErrorCode::StateHeartbeatRedisAuthFailed)
        );
    }

    #[test]
    fn login_is_checked_on_the_first_failure_then_at_most_every_interval() {
        let dropped = "No connections found for multi-node operation- ClusterConnectionNotFound";
        let failed = Some(ErrorCode::StateHeartbeatFailed);

        assert!(login_check_due(None, dropped, None));
        assert!(!login_check_due(
            failed,
            dropped,
            Some(TokioDuration::from_secs(1))
        ));
        assert!(login_check_due(failed, dropped, Some(LOGIN_CHECK_INTERVAL)));
    }

    #[tokio::test]
    async fn a_slow_login_check_does_not_delay_the_next_heartbeat_write() {
        let retry = TokioDuration::from_millis(50);
        let mut slow = tokio::spawn(async {
            tokio::time::sleep(TokioDuration::from_secs(5)).await;
            Some("refused".to_string())
        });

        let started = tokio::time::Instant::now();
        let answer = wait_for_retry(retry, Some(&mut slow)).await;

        assert_eq!(answer, None);
        assert!(started.elapsed() < TokioDuration::from_secs(1));
        slow.abort();
    }

    #[tokio::test]
    async fn a_login_check_that_answers_during_the_wait_is_reported() {
        let retry = TokioDuration::from_millis(50);
        let mut quick = tokio::spawn(async { Some("refused".to_string()) });

        let started = tokio::time::Instant::now();
        let answer = wait_for_retry(retry, Some(&mut quick)).await;

        assert_eq!(answer, Some(Some("refused".to_string())));
        assert!(started.elapsed() >= retry);
    }

    fn fake_login_check(
        reuse_for: TokioDuration,
    ) -> (Arc<SharedLoginCheck>, Arc<std::sync::atomic::AtomicUsize>) {
        let opened = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let fresh_connection = FreshConnection::Fake {
            opened: opened.clone(),
            error: Some("Password authentication failed".to_string()),
        };
        (
            Arc::new(SharedLoginCheck::new(fresh_connection, reuse_for)),
            opened,
        )
    }

    #[tokio::test]
    async fn heartbeats_failing_together_share_one_login_check() {
        let (login_check, opened) = fake_login_check(LOGIN_CHECK_INTERVAL);

        let heartbeats: Vec<_> = (0..64)
            .map(|_| {
                let login_check = login_check.clone();
                tokio::spawn(async move { login_check.error().await })
            })
            .collect();
        for heartbeat in heartbeats {
            assert_eq!(
                heartbeat.await.unwrap().as_deref(),
                Some("Password authentication failed")
            );
        }

        assert_eq!(opened.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_heartbeat_failing_soon_after_reuses_the_last_login_check() {
        let (login_check, opened) = fake_login_check(LOGIN_CHECK_INTERVAL);

        let first = login_check.error().await;
        let second = login_check.error().await;

        assert_eq!(first, second);
        assert_eq!(opened.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn the_login_is_checked_again_once_the_last_answer_is_old() {
        let (login_check, opened) = fake_login_check(TokioDuration::from_millis(20));

        login_check.error().await;
        tokio::time::sleep(TokioDuration::from_millis(60)).await;
        login_check.error().await;

        assert_eq!(opened.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_login_answer_ages_from_when_its_check_started() {
        // The fake connection takes 20 ms, so the second check comes 45 ms
        // after the first one started and 25 ms after it answered.
        let (login_check, opened) = fake_login_check(TokioDuration::from_millis(40));

        login_check.error().await;
        tokio::time::sleep(TokioDuration::from_millis(25)).await;
        login_check.error().await;

        assert_eq!(opened.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn login_is_not_checked_once_the_refusal_is_known() {
        let dropped = "No connections found for multi-node operation- ClusterConnectionNotFound";
        let refused = "WRONGPASS: invalid username-password pair or user is disabled";

        assert!(!login_check_due(None, refused, None));
        assert!(!login_check_due(
            Some(ErrorCode::StateHeartbeatRedisAuthFailed),
            dropped,
            Some(LOGIN_CHECK_INTERVAL)
        ));
    }

    #[test]
    fn other_redis_failures_keep_their_code() {
        for err in [
            "Failed to get Redis connection: Connection refused (os error 111)",
            "timed out",
            "broken pipe",
            "Failed to invalidate task model.shop.stg_noauth_events: broken pipe",
            "Failed to invalidate task model.shop.STG_NOAUTH_EVENTS: broken pipe",
            "Failed to invalidate task model.shop.wrongpass_audit: timed out",
            "Failed to invalidate task model.shop.NOAUTH: broken pipe",
            "Failed to invalidate task model.shop.WRONGPASS: timed out",
        ] {
            for default in DEFAULT_CODES {
                assert_eq!(redis_warning_code(default, err), default, "{err}");
            }
        }
    }
}
