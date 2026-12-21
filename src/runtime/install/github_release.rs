//! GitHub Release-driven installer for agent harnesses and adapter binaries: resolve the release,
//! glob-match the asset, download, optionally checksum-verify, extract, and `chmod +x` into
//! `dest_dir`. A directory-bundle archive instead unpacks whole into a versioned release under
//! the managed bundles root, and `dest_dir` gets a symlink to its executable. No shell is
//! spawned, so reqwest's timeout bounds the whole install.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::io::Cursor;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::dev_gates::{GITHUB_API_BASE_ENV, fixture_string};
use crate::error::{Result, StackError};
use crate::fs_util::{acquire_exclusive_lock_file, prune_release_dirs, replace_symlink_atomically};
use crate::runtime::install::agent_registry::ArchiveKind;
use crate::runtime::install::managed_bundles_dir;
use crate::runtime::net_rate_limit;

const GITHUB_API_BASE: &str = "https://api.github.com";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
const USER_AGENT: &str = concat!("acp-stack/", env!("CARGO_PKG_VERSION"));
const HEADER_RETRY_AFTER: &str = "retry-after";
const HEADER_RATELIMIT_REMAINING: &str = "x-ratelimit-remaining";
const HEADER_RATELIMIT_RESET: &str = "x-ratelimit-reset";
const BUNDLE_LOCK_FILE_NAME: &str = ".lock";
const BUNDLE_RELEASES_DIR_NAME: &str = "releases";
const BUNDLE_STAGING_PREFIX: &str = ".staging-";
const BUNDLE_UNPACK_DIR_NAME: &str = "unpacked";
const BUNDLE_REPLACED_DIR_NAME: &str = "replaced";
/// Bundle modes: open to every user because the Agent can run as a separate workload user.
const BUNDLE_DIR_MODE: u32 = 0o755;
const BUNDLE_EXECUTABLE_MODE: u32 = 0o755;
const BUNDLE_FILE_MODE: u32 = 0o644;
const SHA256_HEX_LEN: usize = 64;
/// Unit tests serve caller archives from a loopback HTTP fixture.
const GIVEN_ARCHIVE_SCHEMES: &[&str] = if cfg!(test) {
    &["https", "http"]
} else {
    &["https"]
};

fn github_api_base() -> String {
    if let Some(value) = fixture_string(GITHUB_API_BASE_ENV) {
        return value.trim_end_matches('/').to_owned();
    }
    GITHUB_API_BASE.to_owned()
}

/// True when the resolved base is canonical `api.github.com`. `GITHUB_TOKEN` MUST only be
/// forwarded when this holds: a redirected base must never receive the operator's PAT.
fn base_is_upstream(base: &str) -> bool {
    base.trim_end_matches('/')
        .eq_ignore_ascii_case(GITHUB_API_BASE)
}

#[derive(Debug, Clone)]
pub struct GithubReleaseInstall<'a> {
    pub repo: &'a str,
    pub asset_pattern: &'a str,
    pub archive: ArchiveKind,
    pub archive_binary_name: Option<&'a str>,
    pub bundle_binary_path: Option<&'a str>,
    pub binary_name: &'a str,
    pub checksums_asset: Option<&'a str>,
}

/// An archive a caller hands over for one component, with the size and sha256 it must have.
#[derive(Clone, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GivenArchive {
    /// HTTPS URL fetched without credentials of the runtime's own.
    pub url: String,
    /// Hex sha256 of the archive bytes.
    pub sha256: String,
    pub byte_size: u64,
}

impl GivenArchive {
    /// The only part of the URL logs and errors carry: a presigned query embeds credentials.
    pub fn host(&self) -> String {
        reqwest::Url::parse(&self.url)
            .ok()
            .and_then(|url| url.host_str().map(str::to_owned))
            .unwrap_or_default()
    }

    pub fn validate(&self, component: &str) -> Result<()> {
        let invalid = |field: &'static str, reason: &str| StackError::InvalidParam {
            field,
            reason: format!("{component}: {reason}"),
        };
        let url_ok = reqwest::Url::parse(&self.url).is_ok_and(|url| {
            GIVEN_ARCHIVE_SCHEMES.contains(&url.scheme()) && url.host_str().is_some()
        });
        if !url_ok {
            return Err(invalid("archive.url", "must be an https URL with a host"));
        }
        if self.sha256.len() != SHA256_HEX_LEN
            || !self.sha256.chars().all(|c| c.is_ascii_hexdigit())
        {
            return Err(invalid("archive.sha256", "must be 64 hex characters"));
        }
        if self.byte_size == 0 {
            return Err(invalid("archive.byte_size", "must be positive"));
        }
        Ok(())
    }
}

impl std::fmt::Debug for GivenArchive {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("GivenArchive")
            .field("host", &self.host())
            .field("sha256", &self.sha256)
            .field("byte_size", &self.byte_size)
            .finish()
    }
}

/// Outcome of one github_release install; `log` is newline-separated so it persists directly into
/// `installer_runs.stdout`.
#[derive(Debug, Clone)]
pub struct GithubReleaseOutcome {
    pub binary_path: PathBuf,
    pub log: String,
    pub asset_name: String,
    pub release_tag: String,
}

/// The raw tag of the latest published release, for comparing an install against upstream.
pub fn latest_release_tag(repo: &str) -> Result<String> {
    let client = build_client("")?;
    // Resolve the base ONCE: reading the env twice would let a concurrent mutation flip the token
    // decision between the read that authorizes it and the read that builds the URL.
    let base = github_api_base();
    let token = if base_is_upstream(&base) {
        resolve_token()
    } else {
        None
    };
    let release = fetch_release(&client, &base, repo, None, token.as_deref())?;
    Ok(release.tag_name)
}

pub fn install(
    spec: GithubReleaseInstall<'_>,
    version: Option<&str>,
    dest_dir: &Path,
    home: &Path,
    _agent_env: &HashMap<String, String>,
) -> Result<GithubReleaseOutcome> {
    let mut log = LogBuf::new();
    let client = build_client("")?;
    // Resolve the base ONCE: the token decision and the URL target must read the same value.
    let base = github_api_base();
    let token = if base_is_upstream(&base) {
        resolve_token()
    } else {
        None
    };

    let release = fetch_release(&client, &base, spec.repo, version, token.as_deref())?;
    log.line(format!(
        "resolved {} release `{}`",
        spec.repo, release.tag_name
    ));

    let resolved_pattern = if spec.asset_pattern.contains("{arch}") {
        let arch = host_arch_token()?;
        spec.asset_pattern.replace("{arch}", arch)
    } else {
        spec.asset_pattern.to_owned()
    };
    let asset = pick_asset(&release.assets, &resolved_pattern, spec.repo)?;
    log.line(format!(
        "matched asset `{}` ({} bytes)",
        asset.name, asset.size
    ));

    let asset_bytes = download_bytes(
        &client,
        &asset.browser_download_url,
        token.as_deref(),
        spec.repo,
    )?;
    log.line(format!("downloaded {} bytes", asset_bytes.len()));

    if let Some(checksums_name) = spec.checksums_asset {
        let checksums_asset = release
            .assets
            .iter()
            .find(|a| a.name == checksums_name)
            .ok_or_else(|| StackError::GithubReleaseAssetNotFound {
                repo: spec.repo.to_owned(),
                pattern: checksums_name.to_owned(),
            })?;
        let checksums_bytes = download_bytes(
            &client,
            &checksums_asset.browser_download_url,
            token.as_deref(),
            spec.repo,
        )?;
        verify_checksum(spec.repo, &asset.name, &asset_bytes, &checksums_bytes)?;
        log.line(format!("verified sha256 against `{checksums_name}`"));
    }

    let binary_path = place_asset(
        &spec,
        &asset_bytes,
        &release.tag_name,
        dest_dir,
        home,
        &mut log,
    )?;
    Ok(GithubReleaseOutcome {
        binary_path,
        log: log.into_string(),
        asset_name: asset.name,
        release_tag: release.tag_name,
    })
}

/// Install an archive a caller hands over, skipping the release lookup: the caller names the
/// version and vouches for the bytes by sha256 and size. `spec.repo` labels errors only.
pub fn install_given_archive(
    spec: GithubReleaseInstall<'_>,
    archive: &GivenArchive,
    version: &str,
    dest_dir: &Path,
    home: &Path,
) -> Result<GithubReleaseOutcome> {
    let mut log = LogBuf::new();
    let host = archive.host();
    let started = std::time::Instant::now();
    let bytes = match read_placed_archive(archive, home) {
        Some(bytes) => {
            crate::runtime::install::log_install_phase(spec.binary_name, "archive_read", started);
            log.line(format!("read and verified {} placed bytes", bytes.len()));
            bytes
        }
        None => {
            let bytes = download_given_archive(archive, &host)?;
            crate::runtime::install::log_install_phase(spec.binary_name, "archive_fetch", started);
            log.line(format!(
                "downloaded and verified {} bytes from {host}",
                bytes.len()
            ));
            bytes
        }
    };
    let started = std::time::Instant::now();
    let binary_path = place_asset(&spec, &bytes, version, dest_dir, home, &mut log)?;
    crate::runtime::install::log_install_phase(spec.binary_name, "extract", started);
    Ok(GithubReleaseOutcome {
        binary_path,
        log: log.into_string(),
        asset_name: host,
        release_tag: version.to_owned(),
    })
}

/// The archive a provisioning step placed under its sha256, when the bytes there are exactly the
/// ones `archive` names. Anything else falls back to the download, so a missing, partial, or
/// substituted file costs only the download it was meant to save.
fn read_placed_archive(archive: &GivenArchive, home: &Path) -> Option<Vec<u8>> {
    let path = crate::runtime::install::placed_agent_archives_dir(home)
        .join(archive.sha256.to_ascii_lowercase());
    let read = || -> std::io::Result<Option<Vec<u8>>> {
        use std::io::Read;
        let file = fs::File::open(&path)?;
        let length = file.metadata()?.len();
        if length != archive.byte_size {
            tracing::warn!(path = %path.display(), length, expected = archive.byte_size, "placed agent archive has the wrong size; downloading it");
            return Ok(None);
        }
        let mut bytes = Vec::new();
        file.take(archive.byte_size.saturating_add(1))
            .read_to_end(&mut bytes)?;
        Ok(Some(bytes))
    };
    let bytes = match read() {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return None,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "placed agent archive is unreadable; downloading it");
            return None;
        }
    };
    match verify_archive_bytes(archive, &bytes) {
        Ok(()) => Some(bytes),
        Err(reason) => {
            tracing::warn!(path = %path.display(), %reason, "placed agent archive does not match; downloading it");
            None
        }
    }
}

/// Whether `bytes` are exactly `archive`'s declared size and sha256.
fn verify_archive_bytes(archive: &GivenArchive, bytes: &[u8]) -> std::result::Result<(), String> {
    if bytes.len() as u64 != archive.byte_size {
        return Err(format!(
            "the body is not the expected {} bytes",
            archive.byte_size
        ));
    }
    let actual = format!("{:x}", Sha256::digest(bytes));
    if !actual.eq_ignore_ascii_case(&archive.sha256) {
        return Err(format!(
            "sha256 {actual} does not match the expected {}",
            archive.sha256
        ));
    }
    Ok(())
}

/// Fetch with no runtime credentials, bounded by the declared size, and verified before any
/// filesystem write. Errors carry the host alone because a presigned URL embeds credentials.
fn download_given_archive(archive: &GivenArchive, host: &str) -> Result<Vec<u8>> {
    use std::io::Read;
    let fetch_failed = |reason: String| StackError::AgentArchiveFetch {
        host: host.to_owned(),
        reason,
    };
    let rejected = |reason: String| StackError::AgentArchiveRejected {
        host: host.to_owned(),
        reason,
    };
    // Redirects keep the initial URL's scheme rule.
    let client = crate::http_client::blocking_client_builder()
        .timeout(REQUEST_TIMEOUT)
        .user_agent(USER_AGENT)
        .https_only(!GIVEN_ARCHIVE_SCHEMES.contains(&"http"))
        .build()
        .map_err(|source| fetch_failed(crate::error::report(&source)))?;
    let response = client
        .get(&archive.url)
        .send()
        .and_then(reqwest::blocking::Response::error_for_status)
        .map_err(|source| fetch_failed(crate::error::report(&source.without_url())))?;
    if let Some(length) = response.content_length()
        && length != archive.byte_size
    {
        return Err(rejected(format!(
            "the server announced {length} bytes, expected {}",
            archive.byte_size
        )));
    }
    let mut bytes = Vec::new();
    response
        .take(archive.byte_size.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|source| fetch_failed(format!("reading the body failed: {}", source.kind())))?;
    verify_archive_bytes(archive, &bytes).map_err(rejected)?;
    Ok(bytes)
}

/// Place verified archive bytes the way `spec` lays them out, returning the binary's path.
fn place_asset(
    spec: &GithubReleaseInstall<'_>,
    asset_bytes: &[u8],
    release_tag: &str,
    dest_dir: &Path,
    home: &Path,
    log: &mut LogBuf,
) -> Result<PathBuf> {
    fs::create_dir_all(dest_dir).map_err(|source| StackError::GithubReleaseArchiveExtract {
        repo: spec.repo.to_owned(),
        reason: format!(
            "failed to create destination dir {}: {source}",
            dest_dir.display()
        ),
    })?;
    let binary_path = dest_dir.join(spec.binary_name);
    let archive_binary_name = spec.archive_binary_name.unwrap_or(spec.binary_name);

    if let Some(bundle_binary_path) = spec.bundle_binary_path {
        let target = install_bundle(&BundleInstall {
            bytes: asset_bytes,
            root: &managed_bundles_dir(home).join(spec.binary_name),
            bundle_binary_path,
            release_tag,
            link: &binary_path,
            repo: spec.repo,
        })?;
        log.line(format!(
            "unpacked tar.gz bundle; {} links to {}",
            binary_path.display(),
            target.display()
        ));
    } else {
        // A bundle install leaves a symlink here, and the raw and zip writes would follow it into
        // the versioned release instead of replacing it.
        remove_symlink(&binary_path, spec.repo)?;
        match spec.archive {
            ArchiveKind::None => {
                write_binary(&binary_path, asset_bytes, spec.repo)?;
                log.line(format!("wrote raw binary to {}", binary_path.display()));
            }
            ArchiveKind::TarGz => {
                extract_tar_gz(
                    asset_bytes,
                    dest_dir,
                    archive_binary_name,
                    spec.binary_name,
                    spec.repo,
                )?;
                log.line(format!(
                    "extracted tar.gz; binary at {}",
                    binary_path.display()
                ));
            }
            ArchiveKind::Zip => {
                extract_zip(
                    asset_bytes,
                    dest_dir,
                    archive_binary_name,
                    spec.binary_name,
                    spec.repo,
                )?;
                log.line(format!(
                    "extracted zip; binary at {}",
                    binary_path.display()
                ));
            }
        }
        set_executable(&binary_path, spec.repo)?;
    }
    Ok(binary_path)
}

/// Shared blocking-HTTP client factory for every GitHub Releases caller; `repo` only labels the
/// construction failure.
pub(crate) fn build_client(repo: &str) -> Result<reqwest::blocking::Client> {
    crate::http_client::blocking_client_builder()
        .timeout(REQUEST_TIMEOUT)
        .user_agent(USER_AGENT)
        .build()
        .map_err(|source| StackError::GithubReleaseFetch {
            repo: repo.to_owned(),
            source,
            body: None,
        })
}

fn resolve_token() -> Option<String> {
    std::env::var("GITHUB_TOKEN")
        .ok()
        .filter(|v| !v.trim().is_empty())
}

fn fetch_release(
    client: &reqwest::blocking::Client,
    base: &str,
    repo: &str,
    version: Option<&str>,
    token: Option<&str>,
) -> Result<ReleaseResponse> {
    let Some(tag) = version else {
        let url = format!("{base}/repos/{repo}/releases/latest");
        return fetch_release_at(client, &url, repo, token);
    };
    let by_tag = |tag: &str| {
        let url = format!("{base}/repos/{repo}/releases/tags/{tag}");
        fetch_release_at(client, &url, repo, token)
    };
    // A pin is written with or without the tag's leading `v`, so a tag GitHub does not know is
    // asked for once more in the other spelling.
    match (by_tag(tag), other_tag_spelling(tag)) {
        (Err(error), Some(other)) if is_not_found(&error) => match by_tag(&other) {
            Err(second) if is_not_found(&second) => Err(error),
            result => result,
        },
        (result, _) => result,
    }
}

fn other_tag_spelling(tag: &str) -> Option<String> {
    let starts_with_digit = |value: &str| value.starts_with(|c: char| c.is_ascii_digit());
    match tag.strip_prefix('v') {
        Some(rest) if starts_with_digit(rest) => Some(rest.to_owned()),
        None if starts_with_digit(tag) => Some(format!("v{tag}")),
        _ => None,
    }
}

fn is_not_found(error: &StackError) -> bool {
    matches!(
        error,
        StackError::GithubReleaseFetch { source, .. }
            if source.status() == Some(reqwest::StatusCode::NOT_FOUND)
    )
}

fn fetch_release_at(
    client: &reqwest::blocking::Client,
    url: &str,
    repo: &str,
    token: Option<&str>,
) -> Result<ReleaseResponse> {
    acquire_for_url(url)?;
    let mut request = client
        .get(url)
        .header("Accept", "application/vnd.github+json");
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    let response = send_checked(request, repo)?;
    response
        .json::<ReleaseResponse>()
        .map_err(|source| StackError::GithubReleaseFetch {
            repo: repo.to_owned(),
            source,
            body: None,
        })
}

/// Send `request`, feed the rate-limit circuit, and turn a non-2xx answer into a fetch error
/// that keeps the response body.
fn send_checked(
    request: reqwest::blocking::RequestBuilder,
    repo: &str,
) -> Result<reqwest::blocking::Response> {
    let response = request
        .send()
        .map_err(|source| StackError::GithubReleaseFetch {
            repo: repo.to_owned(),
            source,
            body: None,
        })?;
    observe_rate_limit(&response);
    if let Err(source) = response.error_for_status_ref() {
        return Err(StackError::GithubReleaseFetch {
            repo: repo.to_owned(),
            source,
            body: Some(crate::http_client::blocking_error_response_body(response)),
        });
    }
    Ok(response)
}

/// Pace requests to quota-bearing domains before they leave the process; unparseable URLs pass
/// through and fail at `send()` with the caller's typed error.
fn acquire_for_url(url: &str) -> Result<()> {
    match reqwest::Url::parse(url)
        .ok()
        .as_ref()
        .and_then(|parsed| parsed.host_str().map(str::to_owned))
    {
        Some(host) => net_rate_limit::acquire(&host),
        None => Ok(()),
    }
}

/// Feed rate-limit responses to the per-domain circuit before the caller turns them into errors.
fn observe_rate_limit(response: &reqwest::blocking::Response) {
    let status = response.status();
    let headers = response.headers();
    if !is_rate_limit_response(status, headers) {
        return;
    }
    let Some(host) = response.url().host_str() else {
        return;
    };
    let now_epoch = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .ok();
    net_rate_limit::report_rate_limited(host, rate_limit_retry_after(headers, now_epoch));
}

/// GitHub signals rate limiting three ways: 429; 403 with `x-ratelimit-remaining: 0`; and
/// secondary limits as 403 with `Retry-After` while quota remains. A plain 403 (private repo, bad
/// token) matches none of these and must not open the circuit.
fn is_rate_limit_response(
    status: reqwest::StatusCode,
    headers: &reqwest::header::HeaderMap,
) -> bool {
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        return true;
    }
    if status != reqwest::StatusCode::FORBIDDEN {
        return false;
    }
    header_u64(headers, HEADER_RATELIMIT_REMAINING) == Some(0)
        || header_u64(headers, HEADER_RETRY_AFTER).is_some()
}

fn rate_limit_retry_after(
    headers: &reqwest::header::HeaderMap,
    now_epoch: Option<u64>,
) -> Option<Duration> {
    if let Some(secs) = header_u64(headers, HEADER_RETRY_AFTER) {
        return Some(Duration::from_secs(secs));
    }
    // `x-ratelimit-reset` is a unix timestamp, not a relative wait.
    let reset_epoch = header_u64(headers, HEADER_RATELIMIT_RESET)?;
    Some(Duration::from_secs(reset_epoch.saturating_sub(now_epoch?)))
}

fn header_u64(headers: &reqwest::header::HeaderMap, name: &str) -> Option<u64> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
}

fn download_bytes(
    client: &reqwest::blocking::Client,
    url: &str,
    token: Option<&str>,
    repo: &str,
) -> Result<Vec<u8>> {
    acquire_for_url(url)?;
    let mut request = client.get(url).header("Accept", "application/octet-stream");
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    Ok(send_checked(request, repo)?
        .bytes()
        .map_err(|source| StackError::GithubReleaseFetch {
            repo: repo.to_owned(),
            source,
            body: None,
        })?
        .to_vec())
}

fn pick_asset(assets: &[ReleaseAsset], pattern: &str, repo: &str) -> Result<ReleaseAsset> {
    let matches: Vec<&ReleaseAsset> = assets
        .iter()
        .filter(|asset| glob_match(pattern, &asset.name))
        .collect();
    match matches.len() {
        0 => Err(StackError::GithubReleaseAssetNotFound {
            repo: repo.to_owned(),
            pattern: pattern.to_owned(),
        }),
        1 => Ok(matches[0].clone()),
        n => Err(StackError::GithubReleaseAssetAmbiguous {
            repo: repo.to_owned(),
            pattern: pattern.to_owned(),
            matches: n,
        }),
    }
}

/// Map `std::env::consts::ARCH` to the GitHub-Release naming token, failing fast rather than
/// silently downloading a wrong-arch binary.
fn host_arch_token() -> Result<&'static str> {
    match std::env::consts::ARCH {
        "x86_64" => Ok("x86_64"),
        "aarch64" => Ok("aarch64"),
        other => Err(StackError::UnsupportedHostArch {
            arch: leak_arch(other),
        }),
    }
}

/// `consts::ARCH` is already `&'static str`, but Rust cannot see that through the match.
fn leak_arch(_arch: &str) -> &'static str {
    std::env::consts::ARCH
}

fn verify_checksum(
    repo: &str,
    asset_name: &str,
    asset_bytes: &[u8],
    checksums_bytes: &[u8],
) -> Result<()> {
    let mut hasher = Sha256::new();
    hasher.update(asset_bytes);
    let actual = format!("{:x}", hasher.finalize());

    let body = std::str::from_utf8(checksums_bytes).map_err(|err| {
        StackError::GithubReleaseArchiveExtract {
            repo: repo.to_owned(),
            reason: format!("checksums asset is not UTF-8: {err}"),
        }
    })?;

    // `<sha256>  <filename>` per line, with an optional `*` before the filename for binary mode.
    let expected = body
        .lines()
        .find_map(|line| parse_checksum_line(line, asset_name))
        .ok_or_else(|| StackError::GithubReleaseArchiveExtract {
            repo: repo.to_owned(),
            reason: format!("asset `{asset_name}` not listed in checksums file"),
        })?;

    if !expected.eq_ignore_ascii_case(&actual) {
        return Err(StackError::GithubReleaseChecksumMismatch {
            repo: repo.to_owned(),
            asset: asset_name.to_owned(),
            expected,
            actual,
        });
    }
    Ok(())
}

fn parse_checksum_line(line: &str, asset_name: &str) -> Option<String> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let mut parts = line.split_whitespace();
    let digest = parts.next()?;
    let mut name = parts.next()?;
    if let Some(stripped) = name.strip_prefix('*') {
        name = stripped;
    }
    if name == asset_name {
        Some(digest.to_owned())
    } else {
        None
    }
}

fn remove_symlink(path: &Path, repo: &str) -> Result<()> {
    let is_symlink = fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_symlink());
    if !is_symlink {
        return Ok(());
    }
    fs::remove_file(path).map_err(|source| StackError::GithubReleaseArchiveExtract {
        repo: repo.to_owned(),
        reason: format!(
            "failed to remove the existing link at {}: {source}",
            path.display()
        ),
    })
}

fn write_binary(path: &Path, bytes: &[u8], repo: &str) -> Result<()> {
    fs::write(path, bytes).map_err(|source| StackError::GithubReleaseArchiveExtract {
        repo: repo.to_owned(),
        reason: format!("failed to write binary to {}: {source}", path.display()),
    })
}

fn extract_tar_gz(
    bytes: &[u8],
    dest_dir: &Path,
    archive_binary_name: &str,
    binary_name: &str,
    repo: &str,
) -> Result<()> {
    let decoder = flate2::read::GzDecoder::new(bytes);
    let mut archive = tar::Archive::new(decoder);
    archive.set_preserve_permissions(true);
    let entries = archive
        .entries()
        .map_err(|source| StackError::GithubReleaseArchiveExtract {
            repo: repo.to_owned(),
            reason: format!("failed to read tar entries: {source}"),
        })?;
    let mut found = false;
    for entry in entries {
        let mut entry = entry.map_err(|source| StackError::GithubReleaseArchiveExtract {
            repo: repo.to_owned(),
            reason: format!("tar entry read failed: {source}"),
        })?;
        let path = entry
            .path()
            .map_err(|source| StackError::GithubReleaseArchiveExtract {
                repo: repo.to_owned(),
                reason: format!("tar entry path read failed: {source}"),
            })?
            .into_owned();
        // A directory or symlink entry can share the binary's leaf name;
        // unpacking one would plant a non-regular file at the destination.
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let leaf = match path.file_name() {
            Some(name) => name.to_owned(),
            None => continue,
        };
        if leaf == std::ffi::OsStr::new(archive_binary_name) {
            let dest = dest_dir.join(binary_name);
            entry
                .unpack(&dest)
                .map_err(|source| StackError::GithubReleaseArchiveExtract {
                    repo: repo.to_owned(),
                    reason: format!("failed to unpack `{archive_binary_name}` from tar: {source}"),
                })?;
            found = true;
            break;
        }
    }
    if !found {
        return Err(StackError::GithubReleaseArchiveExtract {
            repo: repo.to_owned(),
            reason: format!("`{archive_binary_name}` not found in tar archive"),
        });
    }
    Ok(())
}

fn extract_zip(
    bytes: &[u8],
    dest_dir: &Path,
    archive_binary_name: &str,
    binary_name: &str,
    repo: &str,
) -> Result<()> {
    let cursor = Cursor::new(bytes);
    let mut archive =
        zip::ZipArchive::new(cursor).map_err(|source| StackError::GithubReleaseArchiveExtract {
            repo: repo.to_owned(),
            reason: format!("failed to open zip: {source}"),
        })?;
    for i in 0..archive.len() {
        let mut entry =
            archive
                .by_index(i)
                .map_err(|source| StackError::GithubReleaseArchiveExtract {
                    repo: repo.to_owned(),
                    reason: format!("zip entry read failed: {source}"),
                })?;
        if entry.is_dir() {
            continue;
        }
        let entry_name = match entry.enclosed_name() {
            Some(p) => p.to_path_buf(),
            None => continue,
        };
        let leaf = match entry_name.file_name() {
            Some(n) => n.to_owned(),
            None => continue,
        };
        if leaf == std::ffi::OsStr::new(archive_binary_name) {
            let dest = dest_dir.join(binary_name);
            let mut out = fs::File::create(&dest).map_err(|source| {
                StackError::GithubReleaseArchiveExtract {
                    repo: repo.to_owned(),
                    reason: format!("failed to create destination {}: {source}", dest.display()),
                }
            })?;
            std::io::copy(&mut entry, &mut out).map_err(|source| {
                StackError::GithubReleaseArchiveExtract {
                    repo: repo.to_owned(),
                    reason: format!("failed to extract `{archive_binary_name}` from zip: {source}"),
                }
            })?;
            return Ok(());
        }
    }
    Err(StackError::GithubReleaseArchiveExtract {
        repo: repo.to_owned(),
        reason: format!("`{archive_binary_name}` not found in zip archive"),
    })
}

struct BundleInstall<'a> {
    bytes: &'a [u8],
    /// Per-binary root holding the lock and the `releases/` directory.
    root: &'a Path,
    bundle_binary_path: &'a str,
    release_tag: &'a str,
    link: &'a Path,
    repo: &'a str,
}

/// Unpack a tar.gz bundle into `<root>/releases/<tag>/` and atomically point `link` at its
/// executable, keeping the release `link` pointed at before. Returns the link target.
fn install_bundle(bundle: &BundleInstall<'_>) -> Result<PathBuf> {
    let extract_failed = |reason: String| StackError::GithubReleaseArchiveExtract {
        repo: bundle.repo.to_owned(),
        reason,
    };
    if !is_single_normal_component(bundle.release_tag) {
        return Err(extract_failed(format!(
            "release tag `{}` is not usable as a directory name",
            bundle.release_tag
        )));
    }
    let releases = bundle.root.join(BUNDLE_RELEASES_DIR_NAME);
    fs::create_dir_all(&releases).map_err(|source| StackError::DirectoryCreate {
        path: releases.clone(),
        source,
    })?;
    // Serializes concurrent installs of the same bundle across processes; the daemon and a CLI
    // update can otherwise race on the release swap and prune.
    let _lock = acquire_exclusive_lock_file(&bundle.root.join(BUNDLE_LOCK_FILE_NAME))?;

    let staging = tempfile::Builder::new()
        .prefix(BUNDLE_STAGING_PREFIX)
        .tempdir_in(&releases)
        .map_err(|source| extract_failed(format!("failed to create staging dir: {source}")))?;
    let unpacked = staging.path().join(BUNDLE_UNPACK_DIR_NAME);
    tar::Archive::new(flate2::read::GzDecoder::new(bundle.bytes))
        .unpack(&unpacked)
        .map_err(|source| extract_failed(format!("failed to unpack tar bundle: {source}")))?;
    open_bundle_modes(&unpacked)
        .map_err(|source| extract_failed(format!("failed to set the bundle's modes: {source}")))?;
    let staged_binary = unpacked.join(bundle.bundle_binary_path);
    // An archive symlink standing in for a parent directory could resolve the path outside the
    // bundle, so the real location must stay under the unpack dir.
    let inside_bundle = fs::canonicalize(&staged_binary)
        .ok()
        .zip(fs::canonicalize(&unpacked).ok())
        .is_some_and(|(binary, unpacked)| binary.starts_with(unpacked));
    if !inside_bundle
        || !fs::symlink_metadata(&staged_binary).is_ok_and(|metadata| metadata.is_file())
    {
        return Err(extract_failed(format!(
            "`{}` not found as a regular file inside the tar bundle",
            bundle.bundle_binary_path
        )));
    }
    set_executable(&staged_binary, bundle.repo)?;

    let release_dir = releases.join(bundle.release_tag);
    if fs::symlink_metadata(&release_dir).is_ok() {
        // Reinstalling the linked tag: move it aside instead of deleting it in place, so the live
        // link dangles only between two renames and the old copy goes when staging drops.
        let replaced = staging.path().join(BUNDLE_REPLACED_DIR_NAME);
        fs::rename(&release_dir, &replaced).map_err(|source| {
            extract_failed(format!(
                "failed to move stale release {} aside: {source}",
                release_dir.display()
            ))
        })?;
    }
    fs::rename(&unpacked, &release_dir).map_err(|source| {
        extract_failed(format!(
            "failed to move bundle into {}: {source}",
            release_dir.display()
        ))
    })?;
    let previous = previous_bundle_release(bundle.link, &releases);
    let target = release_dir.join(bundle.bundle_binary_path);
    replace_symlink_atomically(&target, bundle.link)?;
    drop(staging);
    prune_release_dirs(
        &releases,
        OsStr::new(bundle.release_tag),
        previous.as_deref(),
    );
    Ok(target)
}

/// The release directory name `link` currently resolves into, or `None` when it points anywhere
/// else (another install method's link, a regular file, nothing).
fn previous_bundle_release(link: &Path, releases: &Path) -> Option<std::ffi::OsString> {
    let target = fs::read_link(link).ok()?;
    match target.strip_prefix(releases).ok()?.components().next()? {
        Component::Normal(name) => Some(name.to_owned()),
        _ => None,
    }
}

fn is_single_normal_component(value: &str) -> bool {
    let mut components = Path::new(value).components();
    matches!(
        (components.next(), components.next()),
        (Some(Component::Normal(_)), None)
    )
}

/// Archives can carry owner-only modes and implied directories take the umask, so the unpacked
/// tree is normalized. Symlinks are skipped: their targets may lie outside the bundle.
#[cfg(unix)]
fn open_bundle_modes(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let metadata = fs::symlink_metadata(path)?;
    let mode = if metadata.is_dir() {
        BUNDLE_DIR_MODE
    } else if metadata.is_file() && metadata.permissions().mode() & 0o111 != 0 {
        BUNDLE_EXECUTABLE_MODE
    } else if metadata.is_file() {
        BUNDLE_FILE_MODE
    } else {
        return Ok(());
    };
    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    if metadata.is_dir() {
        for entry in fs::read_dir(path)? {
            open_bundle_modes(&entry?.path())?;
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn open_bundle_modes(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

#[cfg(unix)]
fn set_executable(path: &Path, repo: &str) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = fs::metadata(path)
        .map_err(|source| StackError::GithubReleaseArchiveExtract {
            repo: repo.to_owned(),
            reason: format!("failed to stat {}: {source}", path.display()),
        })?
        .permissions();
    let mode = perms.mode() | 0o111;
    perms.set_mode(mode);
    fs::set_permissions(path, perms).map_err(|source| StackError::GithubReleaseArchiveExtract {
        repo: repo.to_owned(),
        reason: format!(
            "failed to set executable bit on {}: {source}",
            path.display()
        ),
    })
}

#[cfg(not(unix))]
fn set_executable(_path: &Path, _repo: &str) -> Result<()> {
    Ok(())
}

/// Byte-wise glob where `*` matches any possibly-empty sequence and everything else is literal.
fn glob_match(pattern: &str, target: &str) -> bool {
    let pattern = pattern.as_bytes();
    let target = target.as_bytes();
    glob_match_inner(pattern, target)
}

fn glob_match_inner(pattern: &[u8], target: &[u8]) -> bool {
    let mut p_idx = 0;
    let mut t_idx = 0;
    let mut star_p: Option<usize> = None;
    let mut star_t: usize = 0;
    while t_idx < target.len() {
        if p_idx < pattern.len() && pattern[p_idx] == b'*' {
            star_p = Some(p_idx);
            star_t = t_idx;
            p_idx += 1;
        } else if p_idx < pattern.len() && pattern[p_idx] == target[t_idx] {
            p_idx += 1;
            t_idx += 1;
        } else if let Some(sp) = star_p {
            p_idx = sp + 1;
            star_t += 1;
            t_idx = star_t;
        } else {
            return false;
        }
    }
    while p_idx < pattern.len() && pattern[p_idx] == b'*' {
        p_idx += 1;
    }
    p_idx == pattern.len()
}

#[derive(Debug, Deserialize)]
struct ReleaseResponse {
    tag_name: String,
    assets: Vec<ReleaseAsset>,
}

#[derive(Debug, Clone, Deserialize)]
struct ReleaseAsset {
    name: String,
    browser_download_url: String,
    size: u64,
}

#[derive(Debug, Default)]
struct LogBuf {
    lines: Vec<String>,
}

impl LogBuf {
    fn new() -> Self {
        Self::default()
    }
    fn line<S: Into<String>>(&mut self, line: S) {
        self.lines.push(line.into());
    }
    fn into_string(self) -> String {
        self.lines.join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&str, &str)]) -> reqwest::header::HeaderMap {
        let mut map = reqwest::header::HeaderMap::new();
        for (name, value) in pairs {
            map.insert(
                reqwest::header::HeaderName::from_bytes(name.as_bytes()).expect("header name"),
                value.parse().expect("header value"),
            );
        }
        map
    }

    #[test]
    fn rate_limit_classification_catches_all_github_shapes() {
        use reqwest::StatusCode;
        assert!(is_rate_limit_response(
            StatusCode::TOO_MANY_REQUESTS,
            &headers(&[])
        ));
        assert!(is_rate_limit_response(
            StatusCode::FORBIDDEN,
            &headers(&[(HEADER_RATELIMIT_REMAINING, "0")]),
        ));
        // Secondary/abuse limit: 403 + Retry-After while primary quota remains.
        assert!(is_rate_limit_response(
            StatusCode::FORBIDDEN,
            &headers(&[
                (HEADER_RETRY_AFTER, "60"),
                (HEADER_RATELIMIT_REMAINING, "42")
            ]),
        ));
        // Plain 403 (private repo, bad token) must not open the circuit.
        assert!(!is_rate_limit_response(
            StatusCode::FORBIDDEN,
            &headers(&[(HEADER_RATELIMIT_REMAINING, "42")]),
        ));
        assert!(!is_rate_limit_response(
            StatusCode::NOT_FOUND,
            &headers(&[])
        ));
    }

    #[test]
    fn retry_after_header_wins_over_reset_epoch() {
        let map = headers(&[(HEADER_RETRY_AFTER, "90"), (HEADER_RATELIMIT_RESET, "2000")]);
        assert_eq!(
            rate_limit_retry_after(&map, Some(1000)),
            Some(Duration::from_secs(90)),
        );
    }

    #[test]
    fn reset_epoch_converts_to_relative_wait() {
        let map = headers(&[(HEADER_RATELIMIT_RESET, "2000")]);
        assert_eq!(
            rate_limit_retry_after(&map, Some(1500)),
            Some(Duration::from_secs(500)),
        );
        // A reset in the past saturates to zero rather than underflowing.
        assert_eq!(
            rate_limit_retry_after(&map, Some(3000)),
            Some(Duration::from_secs(0)),
        );
        assert_eq!(rate_limit_retry_after(&map, None), None);
    }

    #[test]
    fn unparseable_rate_limit_headers_yield_no_retry_hint() {
        let map = headers(&[(HEADER_RETRY_AFTER, "Wed, 21 Oct 2026 07:28:00 GMT")]);
        assert_eq!(rate_limit_retry_after(&map, Some(1000)), None);
    }

    #[test]
    fn glob_match_literal() {
        assert!(glob_match(
            "codex-x86_64-linux.tar.gz",
            "codex-x86_64-linux.tar.gz"
        ));
        assert!(!glob_match(
            "codex-x86_64-linux.tar.gz",
            "codex-aarch64-linux.tar.gz"
        ));
    }

    #[test]
    fn glob_match_with_star() {
        assert!(glob_match("codex-*-linux*", "codex-x86_64-linux.tar.gz"));
        assert!(glob_match(
            "codex-*-linux*",
            "codex-aarch64-unknown-linux-musl.tar.gz"
        ));
        assert!(!glob_match("codex-*-linux*", "codex-x86_64-darwin.tar.gz"));
    }

    #[test]
    fn glob_match_trailing_star_matches_empty() {
        assert!(glob_match("codex*", "codex"));
        assert!(glob_match("codex*", "codex-x86_64"));
    }

    #[test]
    fn glob_match_leading_star() {
        assert!(glob_match("*linux*", "codex-x86_64-linux.tar.gz"));
        assert!(!glob_match("*darwin*", "codex-x86_64-linux.tar.gz"));
    }

    #[test]
    fn parse_checksum_line_handles_binary_mode_marker() {
        let parsed = parse_checksum_line("abc123  *codex.tar.gz", "codex.tar.gz");
        assert_eq!(parsed.as_deref(), Some("abc123"));
    }

    #[test]
    fn parse_checksum_line_handles_plain_marker() {
        let parsed = parse_checksum_line("abc123  codex.tar.gz", "codex.tar.gz");
        assert_eq!(parsed.as_deref(), Some("abc123"));
    }

    #[test]
    fn parse_checksum_line_ignores_unrelated_entries() {
        assert!(parse_checksum_line("abc123  other.tar.gz", "codex.tar.gz").is_none());
    }

    #[test]
    fn parse_checksum_line_ignores_comments_and_blanks() {
        assert!(parse_checksum_line("# header", "codex").is_none());
        assert!(parse_checksum_line("   ", "codex").is_none());
    }

    #[test]
    fn pick_asset_ambiguous_match_is_reported() {
        let assets = vec![
            ReleaseAsset {
                name: "codex-x86_64-linux.tar.gz".into(),
                browser_download_url: "https://example.invalid/a".into(),
                size: 1,
            },
            ReleaseAsset {
                name: "codex-x86_64-linux.zip".into(),
                browser_download_url: "https://example.invalid/b".into(),
                size: 1,
            },
        ];
        let err =
            pick_asset(&assets, "codex-x86_64-linux*", "openai/codex").expect_err("ambiguous");
        match err {
            StackError::GithubReleaseAssetAmbiguous { matches, .. } => assert_eq!(matches, 2),
            other => panic!("expected ambiguous, got {other:?}"),
        }
    }

    #[test]
    fn pick_asset_no_match_is_reported() {
        let assets = vec![ReleaseAsset {
            name: "codex-x86_64-linux.tar.gz".into(),
            browser_download_url: "https://example.invalid/a".into(),
            size: 1,
        }];
        let err =
            pick_asset(&assets, "codex-aarch64-linux*", "openai/codex").expect_err("no match");
        assert!(matches!(err, StackError::GithubReleaseAssetNotFound { .. }));
    }

    #[test]
    fn verify_checksum_accepts_matching_digest() {
        let asset_bytes = b"hello";
        let mut hasher = Sha256::new();
        hasher.update(asset_bytes);
        let digest = format!("{:x}", hasher.finalize());
        let checksums = format!("{digest}  asset.bin\n");
        verify_checksum("repo", "asset.bin", asset_bytes, checksums.as_bytes()).expect("ok");
    }

    #[test]
    fn verify_checksum_rejects_mismatch() {
        let asset_bytes = b"hello";
        let checksums =
            "0000000000000000000000000000000000000000000000000000000000000000  asset.bin";
        let err = verify_checksum("repo", "asset.bin", asset_bytes, checksums.as_bytes())
            .expect_err("mismatch");
        assert!(matches!(
            err,
            StackError::GithubReleaseChecksumMismatch { .. }
        ));
    }

    #[test]
    fn extract_tar_gz_can_rename_platform_binary() {
        let mut tar_bytes = Vec::new();
        {
            let encoder =
                flate2::write::GzEncoder::new(&mut tar_bytes, flate2::Compression::default());
            let mut builder = tar::Builder::new(encoder);
            let payload = b"#!/bin/sh\n";
            let mut header = tar::Header::new_gnu();
            header.set_size(payload.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            builder
                .append_data(&mut header, "codex-x86_64-unknown-linux-musl", &payload[..])
                .expect("tar entry should append");
            let encoder = builder.into_inner().expect("tar should finish");
            encoder.finish().expect("gzip should finish");
        }

        let tempdir = tempfile::tempdir().expect("tempdir");
        extract_tar_gz(
            &tar_bytes,
            tempdir.path(),
            "codex-x86_64-unknown-linux-musl",
            "codex",
            "openai/codex",
        )
        .expect("platform binary should extract");

        assert_eq!(
            std::fs::read(tempdir.path().join("codex")).expect("codex binary should exist"),
            b"#!/bin/sh\n"
        );
    }

    #[test]
    fn extract_tar_gz_skips_non_file_entries_matching_binary_name() {
        let mut tar_bytes = Vec::new();
        {
            let encoder =
                flate2::write::GzEncoder::new(&mut tar_bytes, flate2::Compression::default());
            let mut builder = tar::Builder::new(encoder);

            // Symlink entry sharing the binary's leaf name, ahead of the real file.
            let mut link_header = tar::Header::new_gnu();
            link_header.set_entry_type(tar::EntryType::Symlink);
            link_header.set_size(0);
            link_header.set_cksum();
            builder
                .append_link(&mut link_header, "aliases/codex", "/etc/passwd")
                .expect("symlink entry should append");

            let payload = b"#!/bin/sh\n";
            let mut header = tar::Header::new_gnu();
            header.set_size(payload.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            builder
                .append_data(&mut header, "bin/codex", &payload[..])
                .expect("tar entry should append");
            let encoder = builder.into_inner().expect("tar should finish");
            encoder.finish().expect("gzip should finish");
        }

        let tempdir = tempfile::tempdir().expect("tempdir");
        extract_tar_gz(&tar_bytes, tempdir.path(), "codex", "codex", "openai/codex")
            .expect("regular-file entry should extract");

        let dest = tempdir.path().join("codex");
        let metadata = std::fs::symlink_metadata(&dest).expect("dest should exist");
        assert!(
            metadata.is_file(),
            "destination must be the regular file, not the symlink entry"
        );
        assert_eq!(std::fs::read(&dest).expect("read dest"), b"#!/bin/sh\n");
    }

    const BUNDLE_REPO: &str = "earendil-works/pi";
    const BUNDLE_BINARY_PATH: &str = "pi/pi";

    fn bundle_tar_gz(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut tar_bytes = Vec::new();
        {
            let encoder =
                flate2::write::GzEncoder::new(&mut tar_bytes, flate2::Compression::default());
            let mut builder = tar::Builder::new(encoder);
            for (path, payload) in entries {
                let mut header = tar::Header::new_gnu();
                header.set_size(payload.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                builder
                    .append_data(&mut header, path, *payload)
                    .expect("tar entry should append");
            }
            let encoder = builder.into_inner().expect("tar should finish");
            encoder.finish().expect("gzip should finish");
        }
        tar_bytes
    }

    fn pi_bundle() -> Vec<u8> {
        bundle_tar_gz(&[
            (BUNDLE_BINARY_PATH, b"#!/bin/sh\n"),
            ("pi/package.json", b"{}"),
            ("pi/theme/dark.json", b"{}"),
        ])
    }

    struct BundleFixture {
        home: tempfile::TempDir,
    }

    impl BundleFixture {
        fn new() -> Self {
            let home = tempfile::tempdir().expect("tempdir");
            fs::create_dir_all(home.path().join("bin")).expect("bin dir");
            Self { home }
        }

        fn root(&self) -> PathBuf {
            self.home.path().join("bundles").join("pi")
        }

        fn releases(&self) -> PathBuf {
            self.root().join(BUNDLE_RELEASES_DIR_NAME)
        }

        fn link(&self) -> PathBuf {
            self.home.path().join("bin").join("pi")
        }

        fn install(&self, bytes: &[u8], release_tag: &str) -> Result<PathBuf> {
            install_bundle(&BundleInstall {
                bytes,
                root: &self.root(),
                bundle_binary_path: BUNDLE_BINARY_PATH,
                release_tag,
                link: &self.link(),
                repo: BUNDLE_REPO,
            })
        }

        fn release_names(&self) -> Vec<String> {
            let mut names: Vec<String> = fs::read_dir(self.releases())
                .expect("read releases")
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }
    }

    #[cfg(unix)]
    #[test]
    fn bundle_install_unpacks_the_whole_archive_and_links_the_binary() {
        use std::os::unix::fs::PermissionsExt;
        let fixture = BundleFixture::new();

        let target = fixture.install(&pi_bundle(), "v1.0.0").expect("bundle");

        let release = fixture.releases().join("v1.0.0");
        assert_eq!(target, release.join(BUNDLE_BINARY_PATH));
        assert_eq!(fs::read_link(fixture.link()).expect("link"), target);
        assert!(release.join("pi/package.json").is_file());
        assert!(release.join("pi/theme/dark.json").is_file());
        let mode = fs::metadata(&target).expect("stat").permissions().mode();
        assert_ne!(mode & 0o111, 0, "bundle binary must be executable");
        assert_eq!(fixture.release_names(), ["v1.0.0"]);
    }

    #[cfg(unix)]
    #[test]
    fn bundle_install_replaces_a_regular_file_at_the_link() {
        let fixture = BundleFixture::new();
        fs::write(fixture.link(), b"single-file binary").expect("old binary");

        let target = fixture.install(&pi_bundle(), "v1.0.0").expect("bundle");

        let metadata = fs::symlink_metadata(fixture.link()).expect("link");
        assert!(metadata.file_type().is_symlink());
        assert_eq!(fs::read_link(fixture.link()).expect("link"), target);
    }

    #[test]
    fn bundle_install_without_the_binary_fails_and_leaves_the_link() {
        let fixture = BundleFixture::new();
        fs::write(fixture.link(), b"old").expect("old binary");
        let bytes = bundle_tar_gz(&[("pi/package.json", b"{}")]);

        let err = fixture
            .install(&bytes, "v1.0.0")
            .expect_err("missing binary");

        assert!(
            matches!(err, StackError::GithubReleaseArchiveExtract { ref reason, .. } if reason.contains("pi/pi")),
            "{err:?}"
        );
        assert_eq!(fs::read(fixture.link()).expect("link"), b"old");
        assert!(
            fixture.release_names().is_empty(),
            "no release or staging dir may remain"
        );
    }

    #[cfg(unix)]
    #[test]
    fn bundle_install_skips_entries_that_climb_out_of_the_bundle() {
        fn contains_file_named(dir: &Path, name: &str) -> bool {
            fs::read_dir(dir).expect("read dir").flatten().any(|entry| {
                let path = entry.path();
                entry.file_name() == name
                    || (path.is_dir() && !path.is_symlink() && contains_file_named(&path, name))
            })
        }
        let mut tar_bytes = Vec::new();
        {
            let encoder =
                flate2::write::GzEncoder::new(&mut tar_bytes, flate2::Compression::default());
            let mut builder = tar::Builder::new(encoder);
            // `append_data` refuses `..`, so the hostile name goes straight into the header.
            let escape = b"../../escape";
            let mut header = tar::Header::new_gnu();
            header.as_gnu_mut().expect("gnu header").name[..escape.len()].copy_from_slice(escape);
            header.set_size(1);
            header.set_mode(0o644);
            header.set_entry_type(tar::EntryType::Regular);
            header.set_cksum();
            builder.append(&header, &b"x"[..]).expect("raw entry");
            let payload = b"#!/bin/sh\n";
            let mut header = tar::Header::new_gnu();
            header.set_size(payload.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            builder
                .append_data(&mut header, BUNDLE_BINARY_PATH, &payload[..])
                .expect("binary entry");
            let encoder = builder.into_inner().expect("tar should finish");
            encoder.finish().expect("gzip should finish");
        }
        let fixture = BundleFixture::new();

        fixture.install(&tar_bytes, "v1.0.0").expect("bundle");

        assert!(!contains_file_named(fixture.home.path(), "escape"));
    }

    #[cfg(unix)]
    #[test]
    fn bundle_install_keeps_only_the_new_and_previous_release() {
        let fixture = BundleFixture::new();

        for tag in ["v1.0.0", "v2.0.0", "v3.0.0"] {
            fixture.install(&pi_bundle(), tag).expect("bundle");
        }

        assert_eq!(fixture.release_names(), ["v2.0.0", "v3.0.0"]);
        assert_eq!(
            fs::read_link(fixture.link()).expect("link"),
            fixture.releases().join("v3.0.0").join(BUNDLE_BINARY_PATH)
        );
    }

    #[cfg(unix)]
    #[test]
    fn bundle_install_reinstalling_the_linked_tag_replaces_it() {
        let fixture = BundleFixture::new();
        fixture.install(&pi_bundle(), "v1.0.0").expect("bundle");
        fixture.install(&pi_bundle(), "v2.0.0").expect("bundle");
        let refreshed = bundle_tar_gz(&[
            (BUNDLE_BINARY_PATH, b"#!/bin/sh\n"),
            ("pi/package.json", b"{\"refreshed\":true}"),
        ]);

        let target = fixture.install(&refreshed, "v2.0.0").expect("reinstall");

        assert_eq!(fs::read_link(fixture.link()).expect("link"), target);
        assert!(target.is_file());
        let release = fixture.releases().join("v2.0.0");
        assert_eq!(
            fs::read(release.join("pi/package.json")).expect("package.json"),
            b"{\"refreshed\":true}"
        );
        assert!(
            !release.join("pi/theme").exists(),
            "the old copy must be gone"
        );
        assert_eq!(fixture.release_names(), ["v2.0.0"]);
    }

    #[cfg(unix)]
    #[test]
    fn bundle_install_rejects_a_binary_reached_through_an_escaping_symlink() {
        use std::os::unix::fs::PermissionsExt;
        let outside = tempfile::tempdir().expect("outside");
        let outside_binary = outside.path().join("pi");
        fs::write(&outside_binary, b"#!/bin/sh\n").expect("outside binary");
        fs::set_permissions(&outside_binary, fs::Permissions::from_mode(0o644)).expect("chmod");
        let mut tar_bytes = Vec::new();
        {
            let encoder =
                flate2::write::GzEncoder::new(&mut tar_bytes, flate2::Compression::default());
            let mut builder = tar::Builder::new(encoder);
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_size(0);
            builder
                .append_link(&mut header, "pi", outside.path())
                .expect("symlink entry");
            let encoder = builder.into_inner().expect("tar should finish");
            encoder.finish().expect("gzip should finish");
        }
        let fixture = BundleFixture::new();

        let err = fixture
            .install(&tar_bytes, "v1.0.0")
            .expect_err("escaping binary");

        assert!(
            matches!(err, StackError::GithubReleaseArchiveExtract { .. }),
            "{err:?}"
        );
        assert!(fs::symlink_metadata(fixture.link()).is_err());
        let mode = fs::metadata(&outside_binary)
            .expect("stat")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o644, "the outside file must not be chmodded");
    }

    #[test]
    fn bundle_install_rejects_a_tag_that_is_not_one_path_component() {
        let fixture = BundleFixture::new();
        for tag in ["../v1", "team/v1", ".", ""] {
            let err = fixture.install(&pi_bundle(), tag).expect_err(tag);
            assert!(
                matches!(err, StackError::GithubReleaseArchiveExtract { .. }),
                "{err:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn previous_bundle_release_ignores_links_outside_the_releases_dir() {
        let fixture = BundleFixture::new();
        std::os::unix::fs::symlink(fixture.home.path().join("elsewhere/pi"), fixture.link())
            .expect("foreign link");

        assert_eq!(
            previous_bundle_release(&fixture.link(), &fixture.releases()),
            None
        );
    }

    fn expect_fetch_body(result: Result<impl std::fmt::Debug>, status: &str) -> String {
        let error = result.expect_err("non-2xx must fail");
        let StackError::GithubReleaseFetch { body, .. } = &error else {
            panic!("unexpected error: {error}");
        };
        let display = error.to_string();
        assert!(display.contains(status), "{display}");
        body.clone().expect("body kept")
    }

    #[test]
    fn non_success_release_and_asset_responses_keep_the_redacted_body() {
        use axum::http::StatusCode;
        use axum::routing::get;

        let router = axum::Router::new()
            .route(
                "/repos/acme/tool/releases/latest",
                get(|| async {
                    (
                        StatusCode::NOT_FOUND,
                        r#"{"message":"Not Found","token":"sk-githubrelease0123456789"}"#,
                    )
                }),
            )
            .route(
                "/download/tool.tar.gz",
                get(|| async {
                    (
                        StatusCode::BAD_GATEWAY,
                        "y".repeat(2 * crate::redaction::HTTP_ERROR_BODY_MAX_BYTES),
                    )
                }),
            );
        let server = crate::http_client::test_server::spawn(router);
        let client = build_client("").expect("client");

        let release_body = expect_fetch_body(
            fetch_release(&client, &server.base_url(), "acme/tool", None, None),
            "404",
        );
        assert!(release_body.contains("Not Found"), "{release_body}");
        assert!(!release_body.contains("sk-githubrelease"), "{release_body}");

        let asset_body = expect_fetch_body(
            download_bytes(
                &client,
                &server.url("/download/tool.tar.gz"),
                None,
                "acme/tool",
            ),
            "502",
        );
        assert!(asset_body.contains("[truncated"), "{asset_body}");
    }

    #[test]
    fn a_pin_written_without_the_leading_v_resolves_the_v_tagged_release() {
        use axum::routing::get;

        let router = axum::Router::new().route(
            "/repos/acme/tool/releases/tags/v1.5.2",
            get(|| async { r#"{"tag_name":"v1.5.2","assets":[]}"# }),
        );
        let server = crate::http_client::test_server::spawn(router);
        let client = build_client("").expect("client");

        let release = fetch_release(
            &client,
            &server.base_url(),
            "acme/tool",
            Some("1.5.2"),
            None,
        )
        .expect("the v-tagged release");
        assert_eq!(release.tag_name, "v1.5.2");

        // A version neither spelling knows reports the tag the pin named.
        let error = fetch_release(
            &client,
            &server.base_url(),
            "acme/tool",
            Some("9.9.9"),
            None,
        )
        .expect_err("unknown version");
        assert!(error.to_string().contains("/tags/9.9.9"), "{error}");
    }
}
