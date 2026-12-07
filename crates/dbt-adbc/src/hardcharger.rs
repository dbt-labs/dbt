// Option key constants for the Hardcharger ADBC driver (`adbc_driver_hardcharger`), from the
// driver's option list at v2.7.2.
// https://github.com/gizmodata/hardcharger-adbc/blob/73d0aa0fed2543fea2be7cfcc0188e97c183766d/python/src/adbc_driver_hardcharger/_options.py#L17-L56

/// `password` (the default, also for an access token), `external` (browser sign-in through
/// the server's identity provider) or `client_certificate` (mutual TLS, no password).
pub const AUTH_TYPE: &str = "hardcharger.auth.type";

/// An access token obtained elsewhere, sent instead of a user name and password.
pub const ACCESS_TOKEN: &str = "hardcharger.auth.access_token";

/// The command that opens the browser sign-in page, given its URL as the last argument;
/// `none` only prints the URL.
pub const OAUTH_BROWSER: &str = "hardcharger.oauth.browser";

/// `true` skips verifying the server's TLS certificate.
pub const TLS_SKIP_VERIFY: &str = "hardcharger.tls.skip_verify";

/// PEM CA certificates to trust instead of the system's.
pub const TLS_ROOT_CERTS: &str = "hardcharger.tls.root_certs";

/// PEM certificate chain presented to the server (mutual TLS).
pub const TLS_CLIENT_CERT: &str = "hardcharger.tls.client_cert";

/// PEM private key of the client certificate.
pub const TLS_CLIENT_KEY: &str = "hardcharger.tls.client_key";
