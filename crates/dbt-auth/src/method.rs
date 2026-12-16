use std::fmt;

/// The kind of credential a profile authenticates with, across all platforms.
///
/// Grow this list as needed.
///
/// Each platform auth IR (byproduct of profile.yml parsing) maps its variants
/// to one of these. Use it to explain an authentication failure in errors,
/// not to configure the driver.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub enum AuthMethod {
    /// A user name and password.
    Password,
    /// A user name and password with a second factor.
    PasswordMfa,
    /// A private key that signs a token for the user.
    KeyPair,
    /// The user signs in through a web browser.
    Browser,
    /// An OAuth refresh token exchanged for access tokens.
    OAuthRefreshToken,
    /// An OAuth client ID and secret exchanged for access tokens (machine to machine).
    OAuthClientCredentials,
    /// A short-lived access token used as given. It is not refreshed.
    AccessToken,
    /// A long-lived token or API key issued by the platform.
    PersonalAccessToken,
    /// A service account key.
    ServiceAccount,
    /// Credentials found in the environment: SDK default chains, CLI logins or
    /// environment variables.
    Ambient,
    /// A managed identity of the host resource.
    ManagedIdentity,
    /// A token from an external identity provider exchanged for platform credentials.
    WorkloadIdentityFederation,
    /// A cloud access key ID and secret, with or without a session token.
    CloudAccessKey,
    /// A named profile of the cloud CLI configuration.
    CloudProfile,
    /// Kerberos.
    Kerberos,
    /// A dbt platform credential.
    PlatformToken,
    /// No credentials are presented.
    NoCredentials,
}

impl AuthMethod {
    pub const ALL: [AuthMethod; 17] = [
        AuthMethod::Password,
        AuthMethod::PasswordMfa,
        AuthMethod::KeyPair,
        AuthMethod::Browser,
        AuthMethod::OAuthRefreshToken,
        AuthMethod::OAuthClientCredentials,
        AuthMethod::AccessToken,
        AuthMethod::PersonalAccessToken,
        AuthMethod::ServiceAccount,
        AuthMethod::Ambient,
        AuthMethod::ManagedIdentity,
        AuthMethod::WorkloadIdentityFederation,
        AuthMethod::CloudAccessKey,
        AuthMethod::CloudProfile,
        AuthMethod::Kerberos,
        AuthMethod::PlatformToken,
        AuthMethod::NoCredentials,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            AuthMethod::Password => "password",
            AuthMethod::PasswordMfa => "password_mfa",
            AuthMethod::KeyPair => "key_pair",
            AuthMethod::Browser => "browser",
            AuthMethod::OAuthRefreshToken => "oauth_refresh_token",
            AuthMethod::OAuthClientCredentials => "oauth_client_credentials",
            AuthMethod::AccessToken => "access_token",
            AuthMethod::PersonalAccessToken => "personal_access_token",
            AuthMethod::ServiceAccount => "service_account",
            AuthMethod::Ambient => "ambient",
            AuthMethod::ManagedIdentity => "managed_identity",
            AuthMethod::WorkloadIdentityFederation => "workload_identity_federation",
            AuthMethod::CloudAccessKey => "cloud_access_key",
            AuthMethod::CloudProfile => "cloud_profile",
            AuthMethod::Kerberos => "kerberos",
            AuthMethod::PlatformToken => "platform_token",
            AuthMethod::NoCredentials => "no_credentials",
        }
    }

    pub fn parse(s: &str) -> Option<AuthMethod> {
        AuthMethod::ALL.into_iter().find(|m| m.as_str() == s)
    }
}

impl fmt::Display for AuthMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn as_str_round_trips() {
        for method in AuthMethod::ALL {
            assert_eq!(AuthMethod::parse(method.as_str()), Some(method));
        }
        assert_eq!(AuthMethod::parse("unknown"), None);
    }
}
