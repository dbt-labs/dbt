//! Fetch pinned optional packages and stage release and wheel payloads.

use crate::utils::{get_with_retry, require_https, sha256_hex};
use anyhow::{Context, Result, bail};
use clap::Args;
use dbt_dist::packages::{PackageManifest, SidecarPackage};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

#[derive(Args, Debug)]
pub struct PackagesArgs {
    #[arg(long)]
    pub target: String,
    /// Release tag version without the `v` (PEP 440, e.g. `2.1.0a2`); names the output files.
    #[arg(long)]
    pub version: String,
    #[arg(long, default_value = "https://public.cdn.getdbt.com")]
    pub cdn_url: String,
    /// Receives the libraries for CLI archives; archive it as `lib/dbt/`.
    #[arg(long)]
    pub staging_dir: PathBuf,
    /// Wheel data directory (maturin `data`); libraries land in `<dir>/data/lib/dbt/`.
    #[arg(long)]
    pub wheel_data_dir: Option<PathBuf>,
    #[arg(long, default_value = ".")]
    pub out_dir: PathBuf,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct ReleasePackages {
    pub target: String,
    pub packages: Vec<ReleasePackage>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct ReleasePackage {
    pub name: String,
    pub install_as: String,
    pub channels: Vec<String>,
    pub filename: String,
    pub sha256: String,
}

#[derive(Args, Debug)]
pub struct FetchPackageArgs {
    /// `name` of the package in the manifest.
    #[arg(long)]
    pub name: String,
    #[arg(long)]
    pub target: String,
    #[arg(long, default_value = "https://public.cdn.getdbt.com")]
    pub cdn_url: String,
    /// The library lands in `<dir>/<name>/<version>/<target>/`.
    #[arg(long)]
    pub cache_dir: PathBuf,
    /// A manifest file to read in place of the bundled `optional-packages.toml`.
    #[arg(long)]
    pub manifest: Option<PathBuf>,
}

pub fn execute(args: PackagesArgs) -> ExitCode {
    report(run(stage(args)))
}

/// Prints the path of the pinned library, which it downloads on a cache miss.
pub fn execute_fetch(args: FetchPackageArgs) -> ExitCode {
    report(run(fetch(args)).map(|library| println!("{}", library.display())))
}

fn run<T>(future: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("create package download runtime")
        .and_then(|runtime| runtime.block_on(future))
}

fn report(result: Result<()>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::FAILURE
        }
    }
}

async fn stage(args: PackagesArgs) -> Result<()> {
    require_https(&args.cdn_url)?;
    validate_filename_version(&args.version)?;
    let manifest =
        PackageManifest::bundled().map_err(|error| anyhow::anyhow!(error.to_string()))?;
    let client = cdn_client()?;
    // A reused runner may hold stale files.
    if args.staging_dir.exists() {
        fs::remove_dir_all(&args.staging_dir)?;
    }
    fs::create_dir_all(&args.staging_dir)?;
    fs::create_dir_all(&args.out_dir)?;
    let mut release = ReleasePackages {
        target: args.target.clone(),
        packages: Vec::new(),
    };
    for package in manifest.package {
        let Some(checksum) = package.checksums.get(&args.target) else {
            continue;
        };
        let decoded = download(&client, &args.cdn_url, &package, &args.target, checksum).await?;
        let temp = tempfile::tempdir()?;
        let install_as = package.filename(&args.target);
        let library = temp.path().join(&install_as);
        fs::write(&library, &decoded)?;
        if package
            .channels
            .iter()
            .any(|channel| matches!(channel.as_str(), "standalone" | "native-update" | "winget"))
        {
            fs::copy(&library, args.staging_dir.join(&install_as))?;
        }
        if package.channels.iter().any(|channel| channel == "pypi") {
            if let Some(root) = &args.wheel_data_dir {
                let destination = root
                    .join("data")
                    .join(dbt_dist::packages::LIBRARY_DIRECTORY);
                fs::create_dir_all(&destination)?;
                fs::copy(&library, destination.join(&install_as))?;
            }
        }
        // Homebrew unpacks tar.gz natively.
        let filename = format!(
            "fs-package-{}-v{}-{}.tar.gz",
            package.name, args.version, args.target
        );
        let archive_path = args.out_dir.join(&filename);
        let output = fs::File::create(&archive_path)?;
        let encoder = flate2::write::GzEncoder::new(output, flate2::Compression::default());
        let mut archive = tar::Builder::new(encoder);
        let mut header = tar::Header::new_gnu();
        header.set_size(decoded.len() as u64);
        header.set_mode(0o644);
        header.set_mtime(0);
        header.set_cksum();
        archive.append_data(&mut header, &install_as, decoded.as_slice())?;
        archive.into_inner()?.finish()?;
        release.packages.push(ReleasePackage {
            name: package.name,
            install_as,
            channels: package.channels,
            filename,
            sha256: sha256_hex(&fs::read(&archive_path)?),
        });
    }
    fs::write(
        args.out_dir.join(format!(
            "fs-packages-v{}-{}.json",
            args.version, args.target
        )),
        serde_json::to_vec_pretty(&release)?,
    )?;
    Ok(())
}

/// Downloads the library of `package` for `target` and checks the pinned checksum.
async fn download(
    client: &reqwest::Client,
    cdn_url: &str,
    package: &SidecarPackage,
    target: &str,
    checksum: &str,
) -> Result<Vec<u8>> {
    let url = format!(
        "{}/{}",
        cdn_url.trim_end_matches('/'),
        package.cdn_path(target)
    );
    let bytes = get_with_retry(client, &url).await?;
    decode_verified(&bytes, checksum).with_context(|| format!("{} ({target})", package.name))
}

/// A client that gives up on a CDN that does not connect or that stops
/// sending. It sets no limit on the whole download: a library is tens of MiB.
fn cdn_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .read_timeout(Duration::from_secs(60))
        .build()
        .context("build http client")
}

/// The library in `compressed`, if `compressed` has the pinned checksum.
fn decode_verified(compressed: &[u8], checksum: &str) -> Result<Vec<u8>> {
    if sha256_hex(compressed) != checksum {
        bail!("checksum mismatch");
    }
    let size = zstd_safe::get_frame_content_size(compressed)
        .map_err(|error| anyhow::anyhow!("invalid zstd frame: {error:?}"))?
        .context("zstd payload has no declared size")?;
    if size > 512 * 1024 * 1024 {
        bail!("optional package exceeds 512 MiB");
    }
    let mut decoded = vec![0; usize::try_from(size)?];
    let written = zstd_safe::DCtx::create()
        .decompress(decoded.as_mut_slice(), compressed)
        .map_err(|code| anyhow::anyhow!("zstd decode: {}", zstd_safe::get_error_name(code)))?;
    decoded.truncate(written);
    Ok(decoded)
}

async fn fetch(args: FetchPackageArgs) -> Result<PathBuf> {
    require_https(&args.cdn_url)?;
    let manifest = match &args.manifest {
        Some(path) => PackageManifest::parse(&fs::read_to_string(path)?),
        None => PackageManifest::bundled(),
    }
    .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    let package = manifest
        .package
        .iter()
        .find(|package| package.name == args.name)
        .with_context(|| format!("no package {:?} in the manifest", args.name))?;
    let checksum = package.checksums.get(&args.target).with_context(|| {
        format!(
            "package {:?} has no checksum for {}",
            args.name, args.target
        )
    })?;
    let directory = args
        .cache_dir
        .join(&package.name)
        .join(&package.upstream_version)
        .join(&args.target);
    let library = directory.join(package.filename(&args.target));
    if is_cached(&library, checksum) {
        return Ok(library);
    }
    let client = cdn_client()?;
    let decoded = download(&client, &args.cdn_url, package, &args.target, checksum).await?;
    fs::create_dir_all(&directory)?;
    // Rename into place, so that a reader never sees a partial library.
    let mut temp = tempfile::NamedTempFile::new_in(&directory)?;
    temp.write_all(&decoded)?;
    temp.persist(&library)?;
    fs::write(
        record_path(&library),
        format!("{checksum} {}\n", sha256_hex(&decoded)),
    )?;
    Ok(library)
}

/// The record beside a cached library: the pinned checksum it was downloaded
/// for, and the checksum of the library itself.
fn record_path(library: &Path) -> PathBuf {
    let mut name = library.as_os_str().to_owned();
    name.push(".sha256");
    PathBuf::from(name)
}

/// True if `library` is the file that was downloaded for the pinned `checksum`.
fn is_cached(library: &Path, checksum: &str) -> bool {
    let Ok(record) = fs::read_to_string(record_path(library)) else {
        return false;
    };
    let Some((pinned, decoded)) = record.trim_end().split_once(' ') else {
        return false;
    };
    pinned == checksum && fs::read(library).is_ok_and(|bytes| sha256_hex(&bytes) == decoded)
}

/// The version only names output files, which consumers look up by the release tag.
fn validate_filename_version(version: &str) -> Result<()> {
    let well_formed = version.starts_with(|c: char| c.is_ascii_digit())
        && version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'));
    if !well_formed {
        bail!("invalid --version {version:?}: expected a release tag version such as 2.1.0a2");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn compressed(library: &[u8]) -> Vec<u8> {
        let mut out = vec![0; zstd_safe::compress_bound(library.len())];
        let written = zstd_safe::compress(out.as_mut_slice(), library, 3).unwrap();
        out.truncate(written);
        out
    }

    #[test]
    fn decode_returns_the_library_for_the_pinned_checksum() {
        let bytes = compressed(b"library");
        assert_eq!(
            decode_verified(&bytes, &sha256_hex(&bytes)).unwrap(),
            b"library"
        );
    }

    #[test]
    fn decode_rejects_another_checksum() {
        let bytes = compressed(b"library");
        let error = decode_verified(&bytes, &sha256_hex(b"other")).unwrap_err();
        assert_eq!(error.to_string(), "checksum mismatch");
    }

    #[test]
    fn cache_hit_needs_the_pinned_checksum_and_an_intact_library() {
        let directory = tempfile::tempdir().unwrap();
        let library = directory.path().join("libexample.so");
        assert!(!is_cached(&library, "pinned"));

        fs::write(&library, b"library").unwrap();
        let record = format!("pinned {}\n", sha256_hex(b"library"));
        fs::write(record_path(&library), record).unwrap();
        assert!(is_cached(&library, "pinned"));
        // The pin moved to another build of the same version.
        assert!(!is_cached(&library, "other"));

        fs::write(&library, b"truncated").unwrap();
        assert!(!is_cached(&library, "pinned"));
    }
}
