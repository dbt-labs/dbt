use anyhow::{Result, bail};
use bytes::Bytes;
use sha2::{Digest, Sha256};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;
use toml_edit::DocumentMut;

/// Lowercase hex sha256 of `data`; the one hashing form shared across the crate.
pub(crate) fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

/// Rejects a download base url that isn't `https://`, so wheels are never
/// fetched over an insecure transport.
pub(crate) fn require_https(base_url: &str) -> Result<()> {
    if !base_url.starts_with("https://") {
        bail!("download base url must be an https URL, got {base_url:?}");
    }
    Ok(())
}

/// Retry only on errors that may heal: timeouts, connect failures, body blips.
/// `is_request()` (builder/config errors) is excluded — it won't change on retry.
pub(crate) fn is_transient(e: &reqwest::Error) -> bool {
    e.is_timeout() || e.is_connect() || e.is_body()
}

/// Exponential backoff between HTTP retries: 500ms, 1s, 2s, 4s, …
pub(crate) fn backoff(attempt: u32) -> Duration {
    Duration::from_millis(500u64 * (1u64 << (attempt - 1)))
}

/// GETs `url`, retrying transient failures, 5xx and a body that stops part-way.
/// A 4xx (e.g. a missing file) is fatal: no retry makes the file appear.
pub(crate) async fn get_with_retry(http: &reqwest::Client, url: &str) -> Result<Bytes> {
    let max_attempts: u32 = 4;
    let mut attempt: u32 = 0;
    loop {
        attempt += 1;
        let failure = match http.get(url).send().await {
            Ok(resp) if resp.status().is_success() => match resp.bytes().await {
                Ok(bytes) => return Ok(bytes),
                // After a success status only the transport can fail the body.
                // reqwest reports it as a decode error, which `is_transient`
                // does not cover.
                Err(e) if attempt < max_attempts => format!("stopped in the body: {e}"),
                Err(e) => {
                    return Err(anyhow::Error::new(e).context(format!("read body from {url}")));
                }
            },
            Ok(resp) if resp.status().is_server_error() && attempt < max_attempts => {
                format!("got {}", resp.status())
            }
            Ok(resp) => bail!("GET {url} failed: {}", resp.status()),
            Err(e) if is_transient(&e) && attempt < max_attempts => format!("failed: {e}"),
            Err(e) => return Err(anyhow::Error::new(e).context(format!("GET {url}"))),
        };
        let delay = backoff(attempt);
        eprintln!(
            "warning: GET {url} {failure}; retrying in {}ms",
            delay.as_millis()
        );
        tokio::time::sleep(delay).await;
    }
}

/// Nearest ancestor of `CARGO_MANIFEST_DIR` whose `Cargo.toml` has a
/// `[workspace]` table. Falls back to cwd (then `.`) if no ancestor matches.
pub(crate) fn cargo_workspace_root() -> PathBuf {
    let cwd_fallback = || env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let Some(start) = env::var("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .ok()
        .or_else(|| env::current_dir().ok())
    else {
        return cwd_fallback();
    };
    let mut cur: &Path = start.as_path();
    loop {
        if has_workspace_table(cur) {
            return cur.to_path_buf();
        }
        match cur.parent() {
            Some(p) => cur = p,
            None => return cwd_fallback(),
        }
    }
}

fn has_workspace_table(dir: &Path) -> bool {
    let path = dir.join("Cargo.toml");
    let Ok(text) = fs::read_to_string(&path) else {
        return false;
    };
    text.parse::<DocumentMut>()
        .map(|doc| doc.get("workspace").is_some())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_table_is_detected() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("Cargo.toml"), "[workspace]\nmembers = []\n").unwrap();
        assert!(has_workspace_table(dir.path()));
    }

    #[test]
    fn package_only_manifest_is_not_a_workspace() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
        assert!(!has_workspace_table(dir.path()));
    }

    #[test]
    fn commented_workspace_line_is_not_detected() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("Cargo.toml"),
            "# [workspace] disabled while we split crates\n[package]\nname = \"x\"\n",
        )
        .unwrap();
        assert!(!has_workspace_table(dir.path()));
    }

    #[test]
    fn missing_manifest_is_not_a_workspace() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!has_workspace_table(dir.path()));
    }

    /// A local server that answers each connection with the next of
    /// `responses` and closes it. Returns its URL and the count it served.
    fn serve(responses: Vec<&'static [u8]>) -> (String, std::thread::JoinHandle<usize>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/library", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let mut served = 0;
            for response in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let _ = stream.read(&mut [0; 1024]);
                stream.write_all(response).unwrap();
                served += 1;
            }
            served
        });
        (url, server)
    }

    /// GETs `url` on a runtime of its own, with no proxy between.
    fn get(url: &str) -> Result<Bytes> {
        let client = reqwest::Client::builder().no_proxy().build()?;
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(get_with_retry(&client, url))
    }

    #[test]
    fn get_retries_a_body_that_stops_part_way() {
        let (url, server) = serve(vec![
            b"HTTP/1.1 200 OK\r\ncontent-length: 7\r\nconnection: close\r\n\r\nlib",
            b"HTTP/1.1 200 OK\r\ncontent-length: 7\r\nconnection: close\r\n\r\nlibrary",
        ]);
        let bytes = get(&url).unwrap();
        assert_eq!(&bytes[..], b"library");
        assert_eq!(server.join().unwrap(), 2);
    }

    #[test]
    fn get_retries_a_server_error() {
        let (url, server) = serve(vec![
            b"HTTP/1.1 503 Service Unavailable\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
            b"HTTP/1.1 200 OK\r\ncontent-length: 7\r\nconnection: close\r\n\r\nlibrary",
        ]);
        let bytes = get(&url).unwrap();
        assert_eq!(&bytes[..], b"library");
        assert_eq!(server.join().unwrap(), 2);
    }

    #[test]
    fn get_does_not_retry_a_missing_file() {
        let (url, server) = serve(vec![
            b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
        ]);
        let error = get(&url).unwrap_err();
        assert!(
            error.to_string().ends_with("failed: 404 Not Found"),
            "{error:#}"
        );
        assert_eq!(server.join().unwrap(), 1);
    }
}
