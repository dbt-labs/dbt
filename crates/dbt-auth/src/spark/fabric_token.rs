//! Microsoft Entra ID access tokens for the Fabric Livy API.
//!
//! The Spark driver gets its own token for each request. Session reuse calls
//! the Livy API outside the driver, to list and create named sessions, so dbt
//! gets a token too. It must be for the same identity as the driver's: a
//! session belongs to the identity that created it, and Fabric refuses
//! statements from any other. Each credential follows the driver's choice of
//! azidentity credential:
//! https://github.com/dbt-labs/adbc-spark/blob/28463385dc130c2428059031b1a93ee8af43f60e/go/internal/livyimpl/client.go#L90-L130

use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::Deserialize;

use super::{FabricAuthType, ManagedIdentityType};
use crate::AuthError;

const DEFAULT_AUTHORITY_HOST: &str = "https://login.microsoftonline.com";
const IMDS_ENDPOINT: &str = "http://169.254.169.254/metadata/identity/oauth2/token";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// How long `default` waits for the managed identity endpoint before trying
/// the Azure CLI, like azidentity's probe of IMDS in its default chain.
const IMDS_PROBE_TIMEOUT: Duration = Duration::from_secs(1);
/// `az` can be slow to start, but a run shouldn't wait on it for long.
const AZ_CLI_TIMEOUT: Duration = Duration::from_secs(30);

/// An access token and the object ID (`oid`) of the identity it was issued to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FabricToken {
    pub access_token: String,
    /// Fabric reports a session's owner as this ID (`submitterId`).
    pub object_id: String,
}

/// Gets a token for `scope` with the credential the driver would use.
pub(super) fn acquire(auth: &FabricAuthType<'_>, scope: &str) -> Result<FabricToken, AuthError> {
    let access_token = match auth {
        FabricAuthType::Cli => az_cli(scope)?,
        FabricAuthType::ClientSecret {
            tenant_id,
            client_id,
            client_secret,
        } => client_secret_token(tenant_id, client_id, client_secret, scope)?,
        FabricAuthType::Environment => environment(scope)?,
        FabricAuthType::ManagedIdentity(identity) => {
            let client_id = match identity {
                ManagedIdentityType::System => None,
                ManagedIdentityType::User { client_id } => Some(*client_id),
            };
            managed_identity(client_id, scope, REQUEST_TIMEOUT)?
        }
        FabricAuthType::Default => default_chain(scope)?,
    };
    let object_id = object_id(&access_token)?;
    Ok(FabricToken {
        access_token,
        object_id,
    })
}

/// `DefaultAzureCredential`'s order: environment, workload identity, managed
/// identity, Azure CLI. A credential azidentity would pick but this module
/// doesn't support (a certificate, username/password or workload identity) is
/// an error, never a fall through to a later credential: that would give a
/// token for a different identity than the driver's.
fn default_chain(scope: &str) -> Result<String, AuthError> {
    let set = |name: &str| std::env::var_os(name).is_some_and(|v| !v.is_empty());
    let client_configured = set("AZURE_TENANT_ID") && set("AZURE_CLIENT_ID");
    if client_configured && set("AZURE_CLIENT_SECRET") {
        return environment(scope);
    }
    let unsupported = if !client_configured {
        None
    } else if set("AZURE_CLIENT_CERTIFICATE_PATH")
        || (set("AZURE_USERNAME") && set("AZURE_PASSWORD"))
    {
        Some("certificate and username/password environment credentials")
    } else if set("AZURE_FEDERATED_TOKEN_FILE") {
        Some("workload identity credentials")
    } else {
        None
    };
    if let Some(unsupported) = unsupported {
        return Err(AuthError::config(format!(
            "{unsupported} are not supported for session reuse"
        )));
    }
    match managed_identity(None, scope, IMDS_PROBE_TIMEOUT) {
        Ok(token) => Ok(token),
        Err(_) => az_cli(scope),
    }
}

/// `EnvironmentCredential` with a client secret. Certificates and
/// username/password are not supported.
fn environment(scope: &str) -> Result<String, AuthError> {
    let var = |name: &str| {
        std::env::var(name)
            .ok()
            .filter(|v| !v.is_empty())
            .ok_or_else(|| {
                AuthError::config(format!(
                    "{name} is not set; session reuse supports only the client secret \
                 form of the environment credential"
                ))
            })
    };
    let tenant_id = var("AZURE_TENANT_ID")?;
    let client_id = var("AZURE_CLIENT_ID")?;
    let client_secret = var("AZURE_CLIENT_SECRET")?;
    client_secret_token(&tenant_id, &client_id, &client_secret, scope)
}

#[derive(Deserialize)]
struct OAuthToken {
    access_token: String,
}

fn agent(timeout: Duration) -> ureq::Agent {
    ureq::Agent::config_builder()
        .tls_config(dbt_adbc::install::build_tls_config())
        .http_status_as_error(false)
        .timeout_global(Some(timeout))
        .build()
        .into()
}

/// The client credentials grant, like azidentity's `ClientSecretCredential`.
fn client_secret_token(
    tenant_id: &str,
    client_id: &str,
    client_secret: &str,
    scope: &str,
) -> Result<String, AuthError> {
    let authority = std::env::var("AZURE_AUTHORITY_HOST")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| DEFAULT_AUTHORITY_HOST.to_string());
    let url = format!(
        "{}/{tenant_id}/oauth2/v2.0/token",
        authority.trim_end_matches('/')
    );
    let response = agent(REQUEST_TIMEOUT).post(&url).send_form([
        ("grant_type", "client_credentials"),
        ("client_id", client_id),
        ("client_secret", client_secret),
        ("scope", scope),
    ]);
    read_token(response, "client secret token request")
}

/// azidentity's `ManagedIdentityCredential` for App Service, Functions and
/// Container Apps (`IDENTITY_ENDPOINT`), otherwise the VM metadata service.
fn managed_identity(
    client_id: Option<&str>,
    scope: &str,
    timeout: Duration,
) -> Result<String, AuthError> {
    let resource = resource(scope);
    let agent = agent(timeout);
    let request = match (
        std::env::var("IDENTITY_ENDPOINT"),
        std::env::var("IDENTITY_HEADER"),
    ) {
        (Ok(endpoint), Ok(header)) => agent
            .get(&endpoint)
            .header("X-IDENTITY-HEADER", &header)
            .query("api-version", "2019-08-01"),
        _ => agent
            .get(IMDS_ENDPOINT)
            .header("Metadata", "true")
            .query("api-version", "2018-02-01"),
    };
    let mut request = request.query("resource", resource);
    if let Some(client_id) = client_id {
        request = request.query("client_id", client_id);
    }
    read_token(request.call(), "managed identity token request")
}

fn read_token(
    response: Result<ureq::http::Response<ureq::Body>, ureq::Error>,
    what: &str,
) -> Result<String, AuthError> {
    let mut response = response.map_err(|e| AuthError::config(format!("{what} failed: {e}")))?;
    let status = response.status();
    if !status.is_success() {
        let body = response.body_mut().read_to_string().unwrap_or_default();
        return Err(AuthError::config(format!(
            "{what} failed: HTTP {status}: {body}"
        )));
    }
    let token: OAuthToken = response
        .body_mut()
        .read_json()
        .map_err(|e| AuthError::config(format!("{what}: unreadable response: {e}")))?;
    Ok(token.access_token)
}

/// azidentity's `AzureCLICredential`: `az account get-access-token`.
fn az_cli(scope: &str) -> Result<String, AuthError> {
    let args = [
        "account",
        "get-access-token",
        "--output",
        "json",
        "--resource",
        resource(scope),
    ];
    // On Windows `az` is a batch file, which only cmd.exe can run.
    let mut command = if cfg!(windows) {
        let mut command = Command::new("cmd");
        command.arg("/c").arg("az");
        command
    } else {
        Command::new("az")
    };
    command.args(args);
    let output = output_within(command, AZ_CLI_TIMEOUT)
        .map_err(|e| AuthError::config(format!("could not run the Azure CLI (az): {e}")))?;
    if !output.status.success() {
        return Err(AuthError::config(format!(
            "az account get-access-token failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct CliToken {
        access_token: String,
    }
    let token: CliToken = serde_json::from_slice(&output.stdout)?;
    Ok(token.access_token)
}

/// Runs `command` and returns its output, or kills it after `timeout`. Its
/// output must fit the pipe buffers (a token response does): nothing reads
/// them before it exits.
fn output_within(mut command: Command, timeout: Duration) -> std::io::Result<Output> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let deadline = Instant::now() + timeout;
    while child.try_wait()?.is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("no answer within {}s", timeout.as_secs()),
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    child.wait_with_output()
}

/// The resource a `.default` scope names, for credentials that take a
/// resource rather than a scope.
fn resource(scope: &str) -> &str {
    scope.strip_suffix("/.default").unwrap_or(scope)
}

/// The `oid` claim of a JWT access token.
fn object_id(token: &str) -> Result<String, AuthError> {
    let payload = token
        .split('.')
        .nth(1)
        .ok_or_else(|| AuthError::config("the access token is not a JWT"))?;
    let payload = URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .map_err(|e| AuthError::config(format!("the access token is not a JWT: {e}")))?;
    #[derive(Deserialize)]
    struct Claims {
        oid: Option<String>,
    }
    let claims: Claims = serde_json::from_slice(&payload)?;
    claims
        .oid
        .filter(|oid| !oid.is_empty())
        .ok_or_else(|| AuthError::config("the access token has no 'oid' claim"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jwt(claims: &str) -> String {
        format!("e30.{}.sig", URL_SAFE_NO_PAD.encode(claims))
    }

    #[test]
    fn reads_the_object_id_of_a_token() {
        let token = jwt(r#"{"oid":"9b4a12ca-0000","tid":"t"}"#);
        assert_eq!(object_id(&token).unwrap(), "9b4a12ca-0000");
        assert!(object_id(&jwt(r#"{"tid":"t"}"#)).is_err());
        assert!(object_id("not-a-jwt").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_command_that_takes_too_long_is_stopped() {
        let mut quick = Command::new("sh");
        quick.args(["-c", "echo token"]);
        let output = output_within(quick, Duration::from_secs(10)).unwrap();
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "token");

        let mut slow = Command::new("sh");
        slow.args(["-c", "sleep 10"]);
        let err = output_within(slow, Duration::from_millis(100)).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
    }

    #[test]
    fn a_default_scope_names_its_resource() {
        assert_eq!(
            resource("https://api.fabric.microsoft.com/.default"),
            "https://api.fabric.microsoft.com"
        );
        assert_eq!(resource("https://example.com"), "https://example.com");
    }
}
