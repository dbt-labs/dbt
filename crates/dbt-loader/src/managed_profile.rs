//! Resolving connection config for a target whose settings are not held in a
//! local `profiles.yml`.
use async_trait::async_trait;
use dbt_common::{ErrorCode, FsError, fs_err};

pub const MANAGED_TARGET_TYPE: &str = "managed";

/// Appended to errors when resolving managed credentials needs a login.
pub const MANAGED_LOGIN_HINT: &str = "To use managed credentials, please run `dbt login`.";

#[derive(Debug, Clone)]
pub struct ManagedProfileRequest {
    pub project_id: i64,
    /// The project's dbt platform account, when configured.
    pub account_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ManagedProfile {
    pub target_name: String,
    /// The output block as it appears under `outputs:`; holds no secrets.
    pub config: dbt_yaml::Mapping,
}

#[derive(Debug)]
pub enum ManagedProfileError {
    /// There are no usable dbt platform credentials; `dbt login` fixes it.
    LoginRequired,
    Other(Box<FsError>),
}

impl From<Box<FsError>> for ManagedProfileError {
    fn from(e: Box<FsError>) -> Self {
        Self::Other(e)
    }
}

pub type ManagedProfileResult<T> = Result<T, ManagedProfileError>;

#[async_trait]
pub trait ManagedProfileResolver: Send + Sync {
    /// When `false`, a missing `profiles.yml` is reported without consulting it.
    fn is_available(&self) -> bool {
        true
    }

    async fn resolve(&self, request: ManagedProfileRequest)
    -> ManagedProfileResult<ManagedProfile>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct UnsupportedManagedProfileResolver;

#[async_trait]
impl ManagedProfileResolver for UnsupportedManagedProfileResolver {
    fn is_available(&self) -> bool {
        false
    }

    async fn resolve(
        &self,
        _request: ManagedProfileRequest,
    ) -> ManagedProfileResult<ManagedProfile> {
        Err(fs_err!(
            ErrorCode::InvalidConfig,
            "this build does not support resolving connection config without a local `profiles.yml`"
        )
        .into())
    }
}
