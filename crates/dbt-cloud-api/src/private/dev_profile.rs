//! The authenticated user's development profile, without credential fields.

use serde::{Deserialize, Serialize};

use crate::apis::{Error, ResponseContent, configuration};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ResponseStatus {
    #[serde(default)]
    pub code: Option<i64>,
    #[serde(default)]
    pub user_message: Option<String>,
    #[serde(default)]
    pub developer_message: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DevelopmentProfileError {
    #[serde(default)]
    pub status: Option<ResponseStatus>,
}

impl DevelopmentProfileError {
    pub fn user_message(&self) -> Option<&str> {
        self.status.as_ref()?.user_message.as_deref()
    }
}

/// A development profile containing only non-secret adapter fields.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DevelopmentProfile {
    pub account_id: i64,
    pub account_identifier: String,
    pub project_id: i64,
    pub environment_id: i64,
    pub dbt_version: String,
    pub adapter_type: String,
    pub target_name: String,
    /// A `profiles.yml` document with a `user` profile and optional `config` block.
    pub profile: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DevelopmentProfileResponse {
    #[serde(default)]
    pub status: Option<ResponseStatus>,
    pub data: DevelopmentProfile,
}

#[derive(Debug, Clone)]
pub struct FetchedDevelopmentProfile {
    pub profile: DevelopmentProfile,
    pub cache_control: Option<String>,
}

pub async fn get_development_profile(
    configuration: &configuration::Configuration,
    account_id: i64,
    project_id: i64,
) -> Result<FetchedDevelopmentProfile, Error<DevelopmentProfileError>> {
    let uri_str = format!(
        "{}/api/private/accounts/{}/projects/{}/development-profile/",
        configuration.base_path, account_id, project_id
    );
    let mut req_builder = configuration.client.request(reqwest::Method::GET, &uri_str);

    if let Some(ref user_agent) = configuration.user_agent {
        req_builder = req_builder.header(reqwest::header::USER_AGENT, user_agent.clone());
    }
    if let Some(ref token) = configuration.bearer_access_token {
        req_builder = req_builder.bearer_auth(token.to_owned());
    };

    let req = req_builder.build()?;
    let resp = configuration.client.execute(req).await?;

    let status = resp.status();
    let cache_control = resp
        .headers()
        .get(reqwest::header::CACHE_CONTROL)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let content = resp.text().await?;

    if !status.is_success() {
        let entity: Option<DevelopmentProfileError> = serde_json::from_str(&content).ok();
        return Err(Error::ResponseError(ResponseContent {
            status,
            content,
            entity,
        }));
    }

    let parsed: DevelopmentProfileResponse = serde_json::from_str(&content)?;
    Ok(FetchedDevelopmentProfile {
        profile: parsed.data,
        cache_control,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    const BODY: &str = r#"{
        "status": {"code": 200, "is_success": true, "user_message": "Success!"},
        "data": {
            "account_id": 1, "account_identifier": "acct", "project_id": 2,
            "environment_id": 3, "dbt_version": "latest",
            "adapter_type": "snowflake", "target_name": "default",
            "profile": {
                "user": {"target": "default", "outputs": {"default": {
                    "type": "snowflake", "account": "dbt", "database": "analytics",
                    "schema": "dbt_analyst", "threads": 4
                }}},
                "config": {"send_anonymous_usage_stats": false}
            }
        },
        "extra": {}, "error_code": null
    }"#;

    async fn serve_once(
        status_line: &'static str,
        headers: &'static str,
        body: &'static str,
    ) -> (String, tokio::task::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let n = socket.read(&mut buf).await.unwrap();
            let request = String::from_utf8_lossy(&buf[..n]).into_owned();
            let response = format!(
                "HTTP/1.1 {status_line}\r\n{headers}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            request
        });
        (format!("http://{addr}"), handle)
    }

    fn config(base_path: String) -> configuration::Configuration {
        configuration::Configuration {
            base_path,
            bearer_access_token: Some("tok".to_owned()),
            ..Default::default()
        }
    }

    #[dbt_runtime::test]
    async fn parses_body_and_passes_cache_control_through() {
        let (base, request) =
            serve_once("200 OK", "Cache-Control: private, max-age=7200\r\n", BODY).await;
        let fetched = get_development_profile(&config(base), 1, 2).await.unwrap();
        assert_eq!(fetched.profile.adapter_type, "snowflake");
        assert_eq!(fetched.profile.target_name, "default");
        assert_eq!(
            fetched.cache_control.as_deref(),
            Some("private, max-age=7200")
        );
        let request = request.await.unwrap();
        assert!(
            request.starts_with("GET /api/private/accounts/1/projects/2/development-profile/ "),
            "{request}"
        );
        assert!(request.to_lowercase().contains("authorization: bearer tok"));
        assert!(!request.contains("include_related"));
    }

    #[dbt_runtime::test]
    async fn missing_cache_control_is_none() {
        let (base, _) = serve_once("200 OK", "", BODY).await;
        let fetched = get_development_profile(&config(base), 1, 2).await.unwrap();
        assert_eq!(fetched.cache_control, None);
    }

    async fn error_status(status_line: &'static str) -> (u16, Option<String>) {
        let body = r#"{"status": {"code": 0, "user_message": "nope"}}"#;
        let (base, _) = serve_once(status_line, "", body).await;
        match get_development_profile(&config(base), 1, 2).await {
            Err(Error::ResponseError(content)) => (
                content.status.as_u16(),
                content
                    .entity
                    .and_then(|e| e.user_message().map(str::to_owned)),
            ),
            other => panic!("expected response error, got {other:?}"),
        }
    }

    #[dbt_runtime::test]
    async fn maps_error_statuses_with_user_message() {
        for (line, code) in [
            ("404 Not Found", 404),
            ("401 Unauthorized", 401),
            ("403 Forbidden", 403),
            ("500 Internal Server Error", 500),
        ] {
            assert_eq!(error_status(line).await, (code, Some("nope".to_owned())));
        }
    }

    #[dbt_runtime::test]
    async fn unparseable_error_body_still_reports_status() {
        let (base, _) = serve_once("502 Bad Gateway", "", "<html>").await;
        match get_development_profile(&config(base), 1, 2).await {
            Err(Error::ResponseError(content)) => {
                assert_eq!(content.status.as_u16(), 502);
                assert!(content.entity.is_none());
            }
            other => panic!("expected response error, got {other:?}"),
        }
    }
}
