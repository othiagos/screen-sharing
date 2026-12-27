//! Background auto-updater backed by `GitHub` Releases with mandatory `SHA-256` verification.
//!
//! Performs a single silent startup check against published stable releases, verifies the
//! platform artifact against `SHA256SUMS.txt`, stages the payload in the user's cache directory,
//! and applies it cleanly on restart across Windows (Inno Setup and portable `.zip`) and Linux
//! (user-space binary replacement and `.deb` / `.rpm` via `pkexec`).

use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{ErrorKind, Read as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use directories::ProjectDirs;
use reqwest::header::{ACCEPT, USER_AGENT};
use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::io::AsyncWriteExt as _;

/// Default `GitHub` repository slug queried for stable releases.
pub const DEFAULT_GITHUB_REPO: &str = "othiagos/screen-sharing";

/// Default `GitHub` REST API base URL.
pub const DEFAULT_GITHUB_API_BASE: &str = "https://api.github.com";

/// Environment variable that disables the startup update check when set to `1`, `true`, or `yes`.
pub const ENV_DISABLE_AUTO_UPDATE: &str = "SCREEN_SHARE_DISABLE_AUTO_UPDATE";

/// Environment variable overriding [`DEFAULT_GITHUB_REPO`] (`owner/repo`).
pub const ENV_UPDATE_REPO: &str = "SCREEN_SHARE_UPDATE_REPO";

/// Environment variable overriding [`DEFAULT_GITHUB_API_BASE`] (useful for local QA or mocking).
pub const ENV_UPDATE_API_BASE: &str = "SCREEN_SHARE_UPDATE_API_BASE";

/// Delay after GUI startup before issuing the single background update check.
pub const STARTUP_CHECK_DELAY: Duration = Duration::from_secs(3);

const SHA256SUMS_ASSET_NAME: &str = "SHA256SUMS.txt";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const API_TIMEOUT: Duration = Duration::from_secs(20);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_CHECKSUM_FILE_BYTES: u64 = 1024 * 1024;
const MAX_ASSET_BYTES: u64 = 256 * 1024 * 1024;

/// Errors returned while checking, verifying, staging, or applying an update.
#[derive(Debug, Error)]
pub enum UpdateError {
    /// Network or HTTP client error while talking to the release endpoint.
    #[error("HTTP error while checking for updates: {0}")]
    Http(#[from] reqwest::Error),
    /// The release server returned a non-success HTTP status code.
    #[error("Unexpected HTTP status {status} from '{url}'")]
    UnexpectedStatus {
        /// Request URL that failed.
        url: String,
        /// HTTP status code returned by the server.
        status: u16,
    },
    /// The release tag or current package version is not a valid `SemVer` string.
    #[error("Invalid semantic version '{raw}': {source}")]
    InvalidVersion {
        /// Original version string that failed to parse.
        raw: String,
        /// Underlying `semver` parser error.
        #[source]
        source: semver::Error,
    },
    /// Expected release asset was not attached to the `GitHub` release.
    #[error("Release '{tag}' does not contain required asset '{asset_name}'")]
    MissingAsset {
        /// Expected asset filename.
        asset_name: String,
        /// Release tag name.
        tag: String,
    },
    /// `SHA256SUMS.txt` did not contain a valid checksum entry for the target asset.
    #[error("SHA256SUMS.txt does not contain an entry for '{asset_name}'")]
    MissingChecksum {
        /// Asset filename missing from `SHA256SUMS.txt`.
        asset_name: String,
    },
    /// Downloaded or cached file digest did not match `SHA256SUMS.txt`.
    #[error("SHA-256 mismatch for '{asset_name}': expected {expected}, got {actual}")]
    ChecksumMismatch {
        /// Asset filename whose digest mismatched.
        asset_name: String,
        /// Lowercase hex digest from `SHA256SUMS.txt`.
        expected: String,
        /// Computed lowercase hex digest of the file.
        actual: String,
    },
    /// Archive extraction failed or did not contain the expected executable.
    #[error("Failed extracting update archive: {0}")]
    Archive(String),
    /// Filesystem I/O failure while reading, writing, or replacing update artifacts.
    #[error("Filesystem error at '{}': {source}", path.display())]
    Io {
        /// Path involved in the failed I/O operation.
        path: PathBuf,
        /// Underlying OS I/O error.
        #[source]
        source: std::io::Error,
    },
    /// Applying or relaunching the staged update failed.
    #[error("Failed applying staged update: {0}")]
    ApplyFailed(String),
}

/// Detected installation method used to choose the right release artifact and apply strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallKind {
    /// Windows installation created by the Inno Setup installer (`screen-share-setup-*.exe`).
    WindowsInnoSetup,
    /// Windows portable installation extracted from `screen-share-client-*-windows-x64.zip`.
    WindowsPortable,
    /// Linux user-writable executable (e.g., `~/.local/bin/screen-share` or portable folder).
    LinuxUserSpace,
    /// Linux system-wide `.deb` package managed by `apt-get` / `dpkg`.
    LinuxDeb,
    /// Linux system-wide `.rpm` package managed by `dnf` / `zypper`.
    LinuxRpm,
}

impl InstallKind {
    /// Returns the expected release asset filename for `tag` (e.g., `"v1.1.0"`).
    #[must_use]
    pub fn asset_name(self, tag: &str) -> String {
        match self {
            Self::WindowsInnoSetup => format!("screen-share-setup-{tag}-windows-x64.exe"),
            Self::WindowsPortable => format!("screen-share-client-{tag}-windows-x64.zip"),
            Self::LinuxUserSpace => format!("screen-share-client-{tag}-linux-x64.tar.gz"),
            Self::LinuxDeb => format!("screen-share-{tag}-linux-x64.deb"),
            Self::LinuxRpm => format!("screen-share-{tag}-linux-x64.rpm"),
        }
    }

    /// Returns `true` when applying this update prompts the user for OS privileges (`pkexec`)
    /// before the running application should disconnect and exit.
    #[must_use]
    pub const fn requires_interactive_elevation(self) -> bool {
        matches!(self, Self::LinuxDeb | Self::LinuxRpm)
    }
}

/// Verified, fully downloaded update ready to be applied on restart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedUpdate {
    /// Parsed `SemVer` version of the new stable release.
    pub version: Version,
    /// Original release tag name (e.g., `"v1.2.0"`).
    pub tag_name: String,
    /// Web URL of the `GitHub` release page (used as fallback if elevation is unavailable).
    pub html_url: String,
    /// Installation strategy matching the running binary.
    pub install_kind: InstallKind,
    /// Local path to the verified installer, package, or extracted executable.
    pub staged_path: PathBuf,
}

/// Result of attempting to apply a [`StagedUpdate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyOutcome {
    /// Update was applied or handed off to the installer; the caller should quit the app now.
    QuitToRestart,
    /// User cancelled the OS privilege prompt (`pkexec`); keep the update button visible.
    CancelledByUser,
    /// Automatic elevation failed or was unavailable; opened the release page as fallback.
    OpenedReleasePage {
        /// Path of the verified downloaded package retained on disk.
        package_path: PathBuf,
    },
}

/// Configuration for [`check_and_stage_update`].
#[derive(Debug, Clone)]
pub struct UpdateConfig {
    /// REST API base URL (defaults to [`DEFAULT_GITHUB_API_BASE`]).
    pub api_base: String,
    /// `GitHub` repository slug `"owner/repo"` (defaults to [`DEFAULT_GITHUB_REPO`]).
    pub repo: String,
    /// Currently running application semantic version.
    pub current_version: Version,
    /// Target installation kind matching the running binary.
    pub install_kind: InstallKind,
    /// Directory where downloaded and staged updates are cached.
    pub cache_dir: PathBuf,
}

#[derive(Debug, Deserialize)]
struct GithubRelease {
    tag_name: String,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<GithubAsset>,
}

#[derive(Debug, Deserialize)]
struct GithubAsset {
    name: String,
    browser_download_url: String,
}

/// Returns `true` when `SCREEN_SHARE_DISABLE_AUTO_UPDATE` is enabled in the environment.
#[must_use]
pub fn is_auto_update_disabled() -> bool {
    std::env::var(ENV_DISABLE_AUTO_UPDATE).is_ok_and(|raw| {
        matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes"
        )
    })
}

/// Returns the default cache directory used to stage verified update artifacts.
#[must_use]
pub fn default_update_cache_dir() -> PathBuf {
    if let Some(dirs) = ProjectDirs::from("com", "ScreenShare", "ScreenShare") {
        return dirs.cache_dir().join("updates");
    }
    std::env::temp_dir().join("screen-share-updates")
}

/// Parses the running package's `CARGO_PKG_VERSION` as a [`Version`].
///
/// # Errors
/// Returns [`UpdateError::InvalidVersion`] if the crate version metadata is not valid `SemVer`.
pub fn current_app_version() -> Result<Version, UpdateError> {
    let raw = env!("CARGO_PKG_VERSION");
    Version::parse(raw).map_err(|source| UpdateError::InvalidVersion {
        raw: raw.to_string(),
        source,
    })
}

/// Evaluates whether a `GitHub` release tag represents a stable `SemVer` version strictly newer
/// than `current_version`.
///
/// Draft releases, `GitHub` prereleases, `SemVer` pre-release tags (such as `v2.0.0-rc.1`), and
/// versions less than or equal to `current_version` return `Ok(None)`.
///
/// # Errors
/// Returns [`UpdateError::InvalidVersion`] when a non-draft, non-prerelease tag is not valid
/// `SemVer`.
///
/// # Examples
/// ```
/// use desktop_client::updater::evaluate_release_version;
/// use semver::Version;
///
/// let current = Version::new(1, 0, 0);
/// assert_eq!(
///     evaluate_release_version("v1.1.0", false, false, &current).unwrap(),
///     Some(Version::new(1, 1, 0))
/// );
/// assert_eq!(
///     evaluate_release_version("v1.2.0-rc.1", false, false, &current).unwrap(),
///     None
/// );
/// ```
pub fn evaluate_release_version(
    tag_name: &str,
    draft: bool,
    prerelease: bool,
    current_version: &Version,
) -> Result<Option<Version>, UpdateError> {
    if draft || prerelease {
        return Ok(None);
    }
    let trimmed = tag_name.trim();
    let stripped = trimmed.strip_prefix(['v', 'V']).unwrap_or(trimmed);
    let parsed = Version::parse(stripped).map_err(|source| UpdateError::InvalidVersion {
        raw: trimmed.to_string(),
        source,
    })?;
    if !parsed.pre.is_empty() || &parsed <= current_version {
        return Ok(None);
    }
    Ok(Some(parsed))
}

/// Extracts the expected lowercase 64-character hex `SHA-256` digest for `asset_name` from a
/// `SHA256SUMS.txt` file generated by `sha256sum`.
///
/// # Examples
/// ```
/// use desktop_client::updater::parse_sha256sums_entry;
///
/// let sums = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef  screen-share.tar.gz\n";
/// assert_eq!(
///     parse_sha256sums_entry(sums, "screen-share.tar.gz").as_deref(),
///     Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
/// );
/// ```
#[must_use]
pub fn parse_sha256sums_entry(contents: &str, asset_name: &str) -> Option<String> {
    for raw_line in contents.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((digest_part, rest)) = line.split_once(char::is_whitespace) else {
            continue;
        };
        if digest_part.len() != 64 || !digest_part.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let candidate = rest.trim_start().trim_start_matches('*');
        let normalized_name = candidate.strip_prefix("./").unwrap_or(candidate);
        if normalized_name == asset_name {
            return Some(digest_part.to_ascii_lowercase());
        }
    }
    None
}

/// Computes the lowercase hex `SHA-256` digest of a file on disk using streaming I/O.
///
/// # Errors
/// Returns [`UpdateError::Io`] if opening or reading `path` fails.
pub fn compute_file_sha256_hex(path: &Path) -> Result<String, UpdateError> {
    let mut file = File::open(path).map_err(|source| UpdateError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024].into_boxed_slice();
    loop {
        let read = file.read(&mut buf).map_err(|source| UpdateError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    Ok(encode_hex_lower(&hasher.finalize()))
}

/// Verifies that the file at `path` matches `expected_hex` (`SHA-256`).
///
/// # Errors
/// Returns [`UpdateError::Io`] on read failure or [`UpdateError::ChecksumMismatch`] if the digest
/// differs.
pub fn verify_file_sha256(
    path: &Path,
    asset_name: &str,
    expected_hex: &str,
) -> Result<(), UpdateError> {
    let actual = compute_file_sha256_hex(path)?;
    let expected = expected_hex.trim().to_ascii_lowercase();
    if actual != expected {
        return Err(UpdateError::ChecksumMismatch {
            asset_name: asset_name.to_string(),
            expected,
            actual,
        });
    }
    Ok(())
}

/// Detects whether a Windows installation directory was created by Inno Setup (`unins00*.exe`)
/// or extracted from a portable `.zip`.
#[must_use]
pub fn detect_windows_install_kind_in_dir(exe_dir: &Path) -> InstallKind {
    for idx in 0..=9 {
        if exe_dir.join(format!("unins00{idx}.exe")).is_file() {
            return InstallKind::WindowsInnoSetup;
        }
    }
    InstallKind::WindowsPortable
}

/// Detects the [`InstallKind`] corresponding to the currently running executable.
#[must_use]
pub fn detect_install_kind() -> Option<InstallKind> {
    let exe = std::env::current_exe().ok()?;
    #[cfg(target_os = "windows")]
    {
        let dir = exe.parent()?;
        Some(detect_windows_install_kind_in_dir(dir))
    }
    #[cfg(target_os = "linux")]
    {
        detect_linux_install_kind_for_exe(&exe)
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        let _ = exe;
        None
    }
}

#[cfg(target_os = "linux")]
fn detect_linux_install_kind_for_exe(exe_path: &Path) -> Option<InstallKind> {
    if !exe_path.starts_with("/usr")
        && let Some(parent) = exe_path.parent()
        && is_dir_writable(parent)
    {
        return Some(InstallKind::LinuxUserSpace);
    }
    if command_exists("apt-get") || command_exists("dpkg") {
        return Some(InstallKind::LinuxDeb);
    }
    if command_exists("dnf") || command_exists("zypper") || command_exists("rpm") {
        return Some(InstallKind::LinuxRpm);
    }
    None
}

#[cfg(target_os = "linux")]
fn is_dir_writable(dir: &Path) -> bool {
    let probe = dir.join(format!(
        ".screen-share-write-probe.{}.{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let created = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe);
    if created.is_ok() {
        let _ = fs::remove_file(&probe);
        true
    } else {
        false
    }
}

#[cfg(target_os = "linux")]
fn command_exists(program: &str) -> bool {
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path_var).any(|dir| {
        let candidate = dir.join(program);
        candidate.is_file()
    })
}

/// Removes cached update subdirectories whose version is less than or equal to `current_version`.
pub fn cleanup_stale_update_artifacts(cache_dir: &Path, current_version: &Version) {
    let Ok(entries) = fs::read_dir(cache_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let stripped = name.strip_prefix(['v', 'V']).unwrap_or(&name);
        if let Ok(ver) = Version::parse(stripped)
            && &ver <= current_version
        {
            if let Err(err) = fs::remove_dir_all(&path) {
                tracing::debug!(
                    path = %path.display(),
                    %err,
                    "Could not remove stale cached update directory"
                );
            } else {
                tracing::debug!(path = %path.display(), "Removed stale cached update directory");
            }
        }
    }
}

/// Computes the `.old` backup path placed alongside `exe_path` during Windows portable updates.
#[must_use]
pub fn exe_backup_path(exe_path: &Path) -> PathBuf {
    let mut os: OsString = exe_path.as_os_str().to_os_string();
    os.push(".old");
    PathBuf::from(os)
}

/// Removes a leftover `<exe>.old` backup file for `exe_path` if it exists (best-effort).
pub fn cleanup_exe_backup_for(exe_path: &Path) {
    let backup = exe_backup_path(exe_path);
    match fs::remove_file(&backup) {
        Ok(()) => tracing::debug!(path = %backup.display(), "Removed previous executable backup"),
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => tracing::debug!(
            path = %backup.display(),
            %err,
            "Could not remove previous executable backup"
        ),
    }
}

/// Removes any `<current_exe>.old` backup left behind by a previous Windows portable auto-update.
pub fn cleanup_previous_exe_backup() {
    #[cfg(target_os = "windows")]
    if let Ok(exe) = std::env::current_exe() {
        cleanup_exe_backup_for(&exe);
    }
}

/// Checks `GitHub` Releases using runtime defaults (`othiagos/screen-sharing`, environment
/// overrides, and detected [`InstallKind`]) and stages a verified update when available.
///
/// Returns `Ok(None)` when auto-updates are disabled via [`ENV_DISABLE_AUTO_UPDATE`], the install
/// kind cannot be determined, or no newer stable release exists.
///
/// # Errors
/// Returns [`UpdateError`] if the network request, checksum verification, or staging fails.
pub async fn check_and_stage_update_default() -> Result<Option<StagedUpdate>, UpdateError> {
    if is_auto_update_disabled() {
        tracing::debug!("Auto-update check skipped ({ENV_DISABLE_AUTO_UPDATE} is set)");
        return Ok(None);
    }
    let Some(install_kind) = detect_install_kind() else {
        tracing::debug!("Auto-update check skipped: unsupported installation layout");
        return Ok(None);
    };

    let current_version = current_app_version()?;
    let cache_dir = default_update_cache_dir();
    let repo = std::env::var(ENV_UPDATE_REPO)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_GITHUB_REPO.to_string());
    let api_base = std::env::var(ENV_UPDATE_API_BASE)
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_GITHUB_API_BASE.to_string());

    let config = UpdateConfig {
        api_base,
        repo,
        current_version,
        install_kind,
        cache_dir,
    };
    check_and_stage_update(&config).await
}

/// Queries the configured release endpoint, verifies `SHA256SUMS.txt`, downloads and checks the
/// platform asset, and returns a [`StagedUpdate`] ready to apply.
///
/// # Errors
/// Returns [`UpdateError`] on HTTP failure, missing assets/checksums, `SHA-256` mismatch, archive
/// extraction errors, or filesystem I/O errors.
pub async fn check_and_stage_update(
    config: &UpdateConfig,
) -> Result<Option<StagedUpdate>, UpdateError> {
    cleanup_stale_update_artifacts(&config.cache_dir, &config.current_version);

    let client = build_http_client(&config.api_base)?;
    let api_base = config.api_base.trim_end_matches('/');
    let release_url = format!("{api_base}/repos/{}/releases/latest", config.repo);

    tracing::debug!(url = %release_url, current = %config.current_version, "Checking for updates");
    let response = client
        .get(&release_url)
        .header(ACCEPT, "application/vnd.github+json")
        .timeout(API_TIMEOUT)
        .send()
        .await?;

    if !response.status().is_success() {
        return Err(UpdateError::UnexpectedStatus {
            url: release_url,
            status: response.status().as_u16(),
        });
    }

    let release: GithubRelease = response.json().await?;
    let Some(new_version) = evaluate_release_version(
        &release.tag_name,
        release.draft,
        release.prerelease,
        &config.current_version,
    )?
    else {
        tracing::debug!(
            tag = %release.tag_name,
            draft = release.draft,
            prerelease = release.prerelease,
            current = %config.current_version,
            "No newer stable update available"
        );
        return Ok(None);
    };

    let asset_name = config.install_kind.asset_name(&release.tag_name);
    let sums_asset = release
        .assets
        .iter()
        .find(|a| a.name == SHA256SUMS_ASSET_NAME)
        .ok_or_else(|| UpdateError::MissingAsset {
            asset_name: SHA256SUMS_ASSET_NAME.to_string(),
            tag: release.tag_name.clone(),
        })?;
    let target_asset = release
        .assets
        .iter()
        .find(|a| a.name == asset_name)
        .ok_or_else(|| UpdateError::MissingAsset {
            asset_name: asset_name.clone(),
            tag: release.tag_name.clone(),
        })?;

    let sums_text = download_text_bounded(
        &client,
        &sums_asset.browser_download_url,
        MAX_CHECKSUM_FILE_BYTES,
    )
    .await?;
    let expected_sha256 = parse_sha256sums_entry(&sums_text, &asset_name).ok_or_else(|| {
        UpdateError::MissingChecksum {
            asset_name: asset_name.clone(),
        }
    })?;

    let release_dir = config.cache_dir.join(format!("v{new_version}"));
    let cached_asset_path = release_dir.join(&asset_name);

    let reused_cache = if cached_asset_path.is_file() {
        let check_path = cached_asset_path.clone();
        let check_name = asset_name.clone();
        let check_hash = expected_sha256.clone();
        tokio::task::spawn_blocking(move || {
            verify_file_sha256(&check_path, &check_name, &check_hash).is_ok()
        })
        .await
        .unwrap_or(false)
    } else {
        false
    };

    if reused_cache {
        tracing::info!(
            version = %new_version,
            asset = %asset_name,
            "Reusing previously verified cached update asset"
        );
    } else {
        tracing::info!(
            version = %new_version,
            asset = %asset_name,
            "Downloading verified update asset in background"
        );
        download_and_verify_asset(
            &client,
            &target_asset.browser_download_url,
            &release_dir,
            &asset_name,
            &expected_sha256,
        )
        .await?;
    }

    let staged_path =
        stage_verified_asset(config.install_kind, &cached_asset_path, &release_dir).await?;

    let html_url = if release.html_url.trim().is_empty() {
        format!(
            "https://github.com/{}/releases/tag/{}",
            config.repo, release.tag_name
        )
    } else {
        release.html_url
    };

    tracing::info!(
        version = %new_version,
        kind = ?config.install_kind,
        staged = %staged_path.display(),
        "Update verified and staged; ready to apply on restart"
    );

    Ok(Some(StagedUpdate {
        version: new_version,
        tag_name: release.tag_name,
        html_url,
        install_kind: config.install_kind,
        staged_path,
    }))
}

/// Applies a verified [`StagedUpdate`] using the strategy matching [`StagedUpdate::install_kind`].
///
/// # Errors
/// Returns [`UpdateError`] if spawning the installer or replacing the user-space executable fails.
pub fn apply_staged_update(staged: &StagedUpdate) -> Result<ApplyOutcome, UpdateError> {
    if !staged.staged_path.is_file() {
        return Err(UpdateError::ApplyFailed(format!(
            "Staged update artifact is missing at '{}'",
            staged.staged_path.display()
        )));
    }

    match staged.install_kind {
        InstallKind::WindowsInnoSetup => apply_windows_inno_setup(staged),
        InstallKind::WindowsPortable => apply_windows_portable(staged),
        InstallKind::LinuxUserSpace => apply_linux_user_space(staged),
        InstallKind::LinuxDeb | InstallKind::LinuxRpm => apply_linux_system_package(staged),
    }
}

/// Atomically replaces `target_exe` on Linux by copying `staged_binary` to a sibling temporary
/// file, setting `0o755` permissions, and renaming it over `target_exe` (avoiding `ETXTBSY` and
/// cross-device rename failures).
///
/// # Errors
/// Returns [`UpdateError::Io`] if copying, setting permissions, or renaming fails.
#[cfg(target_os = "linux")]
pub fn replace_linux_binary_atomically(
    staged_binary: &Path,
    target_exe: &Path,
) -> Result<(), UpdateError> {
    use std::os::unix::fs::PermissionsExt;

    let parent = target_exe.parent().unwrap_or_else(|| Path::new("."));
    let tmp_path = parent.join(format!(".screen-share.update.tmp.{}", std::process::id()));
    fs::copy(staged_binary, &tmp_path).map_err(|source| UpdateError::Io {
        path: tmp_path.clone(),
        source,
    })?;
    if let Err(source) = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o755)) {
        let _ = fs::remove_file(&tmp_path);
        return Err(UpdateError::Io {
            path: tmp_path,
            source,
        });
    }
    if let Err(source) = fs::rename(&tmp_path, target_exe) {
        let _ = fs::remove_file(&tmp_path);
        return Err(UpdateError::Io {
            path: target_exe.to_path_buf(),
            source,
        });
    }
    Ok(())
}

/// Replaces `current_exe` in-place for Windows portable installs by renaming the running binary to
/// `<current_exe>.old` and copying `staged_exe` into its place, rolling back automatically on copy
/// failure.
///
/// # Errors
/// Returns [`UpdateError::Io`] if renaming or copying fails.
pub fn replace_windows_portable_binary(
    staged_exe: &Path,
    current_exe: &Path,
) -> Result<(), UpdateError> {
    let backup = exe_backup_path(current_exe);
    match fs::remove_file(&backup) {
        Ok(()) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(source) => {
            return Err(UpdateError::Io {
                path: backup,
                source,
            });
        }
    }

    fs::rename(current_exe, &backup).map_err(|source| UpdateError::Io {
        path: current_exe.to_path_buf(),
        source,
    })?;

    if let Err(source) = fs::copy(staged_exe, current_exe) {
        let _ = fs::rename(&backup, current_exe);
        return Err(UpdateError::Io {
            path: current_exe.to_path_buf(),
            source,
        });
    }
    Ok(())
}

/// Extracts the `screen-share` binary from a Linux `.tar.gz` release archive into `dest_path`
/// with `0o755` permissions, validating entries against path traversal.
///
/// # Errors
/// Returns [`UpdateError::Io`] or [`UpdateError::Archive`] if the archive is unreadable or does
/// not contain `screen-share`.
#[cfg(target_os = "linux")]
pub fn extract_linux_binary_from_tar_gz(
    archive_path: &Path,
    dest_path: &Path,
) -> Result<(), UpdateError> {
    use std::ffi::OsStr;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Component;

    let file = File::open(archive_path).map_err(|source| UpdateError::Io {
        path: archive_path.to_path_buf(),
        source,
    })?;
    let decoder = flate2::read::GzDecoder::new(file);
    let mut archive = tar::Archive::new(decoder);

    let entries = archive
        .entries()
        .map_err(|err| UpdateError::Archive(format!("failed reading tar entries: {err}")))?;

    for entry_res in entries {
        let mut entry =
            entry_res.map_err(|err| UpdateError::Archive(format!("invalid tar entry: {err}")))?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let rel_path = entry
            .path()
            .map_err(|err| UpdateError::Archive(format!("invalid tar entry path: {err}")))?;

        let is_safe_path = rel_path
            .components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir));
        if !is_safe_path {
            continue;
        }

        if rel_path.file_name() != Some(OsStr::new(crate::install::BINARY_NAME)) {
            continue;
        }

        let parent = dest_path.parent().unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent).map_err(|source| UpdateError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
        let part_path = parent.join(format!(
            ".{}.extract.{}",
            crate::install::BINARY_NAME,
            std::process::id()
        ));
        let mut out = File::create(&part_path).map_err(|source| UpdateError::Io {
            path: part_path.clone(),
            source,
        })?;
        if let Err(source) = std::io::copy(&mut entry, &mut out) {
            let _ = fs::remove_file(&part_path);
            return Err(UpdateError::Io {
                path: part_path,
                source,
            });
        }
        drop(out);

        if let Err(source) = fs::set_permissions(&part_path, fs::Permissions::from_mode(0o755)) {
            let _ = fs::remove_file(&part_path);
            return Err(UpdateError::Io {
                path: part_path,
                source,
            });
        }
        if let Err(source) = fs::rename(&part_path, dest_path) {
            let _ = fs::remove_file(&part_path);
            return Err(UpdateError::Io {
                path: dest_path.to_path_buf(),
                source,
            });
        }
        return Ok(());
    }

    Err(UpdateError::Archive(format!(
        "binary '{}' not found inside '{}'",
        crate::install::BINARY_NAME,
        archive_path.display()
    )))
}

#[cfg(target_os = "windows")]
fn extract_windows_binary_from_zip(
    archive_path: &Path,
    dest_path: &Path,
) -> Result<(), UpdateError> {
    use std::ffi::OsStr;

    let file = File::open(archive_path).map_err(|source| UpdateError::Io {
        path: archive_path.to_path_buf(),
        source,
    })?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|err| UpdateError::Archive(format!("invalid zip archive: {err}")))?;

    for idx in 0..archive.len() {
        let mut entry = archive.by_index(idx).map_err(|err| {
            UpdateError::Archive(format!("failed reading zip entry {idx}: {err}"))
        })?;
        if entry.is_dir() {
            continue;
        }
        let Some(safe_path) = entry.enclosed_name() else {
            continue;
        };
        if safe_path.file_name() != Some(OsStr::new("screen-share.exe")) {
            continue;
        }

        let parent = dest_path.parent().unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent).map_err(|source| UpdateError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
        let part_path = parent.join(format!(".screen-share.exe.extract.{}", std::process::id()));
        let mut out = File::create(&part_path).map_err(|source| UpdateError::Io {
            path: part_path.clone(),
            source,
        })?;
        if let Err(source) = std::io::copy(&mut entry, &mut out) {
            let _ = fs::remove_file(&part_path);
            return Err(UpdateError::Io {
                path: part_path,
                source,
            });
        }
        drop(out);

        let _ = fs::remove_file(dest_path);
        if let Err(source) = fs::rename(&part_path, dest_path) {
            let _ = fs::remove_file(&part_path);
            return Err(UpdateError::Io {
                path: dest_path.to_path_buf(),
                source,
            });
        }
        return Ok(());
    }

    Err(UpdateError::Archive(format!(
        "binary 'screen-share.exe' not found inside '{}'",
        archive_path.display()
    )))
}

fn build_http_client(api_base: &str) -> Result<reqwest::Client, UpdateError> {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .user_agent(format!(
            "{}/{}",
            crate::install::BINARY_NAME,
            env!("CARGO_PKG_VERSION")
        ));
    if api_base.starts_with("http://127.0.0.1")
        || api_base.starts_with("http://localhost")
        || api_base.starts_with("http://[::1]")
    {
        builder = builder.no_proxy();
    }
    Ok(builder.build()?)
}

async fn download_text_bounded(
    client: &reqwest::Client,
    url: &str,
    max_bytes: u64,
) -> Result<String, UpdateError> {
    let mut response = client
        .get(url)
        .header(
            USER_AGENT,
            format!(
                "{}/{}",
                crate::install::BINARY_NAME,
                env!("CARGO_PKG_VERSION")
            ),
        )
        .timeout(API_TIMEOUT)
        .send()
        .await?;

    if !response.status().is_success() {
        return Err(UpdateError::UnexpectedStatus {
            url: url.to_string(),
            status: response.status().as_u16(),
        });
    }

    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if (bytes.len() as u64).saturating_add(chunk.len() as u64) > max_bytes {
            return Err(UpdateError::ApplyFailed(format!(
                "Response from '{url}' exceeded {max_bytes} byte safety limit"
            )));
        }
        bytes.extend_from_slice(&chunk);
    }
    String::from_utf8(bytes)
        .map_err(|err| UpdateError::ApplyFailed(format!("Checksum file is not valid UTF-8: {err}")))
}

async fn download_and_verify_asset(
    client: &reqwest::Client,
    url: &str,
    release_dir: &Path,
    asset_name: &str,
    expected_sha256: &str,
) -> Result<PathBuf, UpdateError> {
    fs::create_dir_all(release_dir).map_err(|source| UpdateError::Io {
        path: release_dir.to_path_buf(),
        source,
    })?;

    let final_path = release_dir.join(asset_name);
    let part_path = release_dir.join(format!("{asset_name}.part"));

    let mut response = client.get(url).timeout(DOWNLOAD_TIMEOUT).send().await?;
    if !response.status().is_success() {
        return Err(UpdateError::UnexpectedStatus {
            url: url.to_string(),
            status: response.status().as_u16(),
        });
    }

    let mut file = tokio::fs::File::create(&part_path)
        .await
        .map_err(|source| UpdateError::Io {
            path: part_path.clone(),
            source,
        })?;

    let mut hasher = Sha256::new();
    let mut total_bytes: u64 = 0;

    while let Some(chunk) = response.chunk().await? {
        total_bytes = total_bytes.saturating_add(chunk.len() as u64);
        if total_bytes > MAX_ASSET_BYTES {
            drop(file);
            let _ = fs::remove_file(&part_path);
            return Err(UpdateError::ApplyFailed(format!(
                "Asset '{asset_name}' exceeded {MAX_ASSET_BYTES} byte safety limit"
            )));
        }
        hasher.update(&chunk);
        if let Err(source) = file.write_all(&chunk).await {
            drop(file);
            let _ = fs::remove_file(&part_path);
            return Err(UpdateError::Io {
                path: part_path,
                source,
            });
        }
    }

    if let Err(source) = file.flush().await {
        drop(file);
        let _ = fs::remove_file(&part_path);
        return Err(UpdateError::Io {
            path: part_path,
            source,
        });
    }
    drop(file);

    let actual_hex = encode_hex_lower(&hasher.finalize());
    let expected_hex = expected_sha256.trim().to_ascii_lowercase();
    if actual_hex != expected_hex {
        let _ = fs::remove_file(&part_path);
        return Err(UpdateError::ChecksumMismatch {
            asset_name: asset_name.to_string(),
            expected: expected_hex,
            actual: actual_hex,
        });
    }

    let _ = fs::remove_file(&final_path);
    fs::rename(&part_path, &final_path).map_err(|source| UpdateError::Io {
        path: final_path.clone(),
        source,
    })?;
    Ok(final_path)
}

async fn stage_verified_asset(
    install_kind: InstallKind,
    cached_asset_path: &Path,
    release_dir: &Path,
) -> Result<PathBuf, UpdateError> {
    match install_kind {
        InstallKind::WindowsInnoSetup | InstallKind::LinuxDeb | InstallKind::LinuxRpm => {
            Ok(cached_asset_path.to_path_buf())
        }
        InstallKind::LinuxUserSpace => {
            #[cfg(target_os = "linux")]
            {
                let archive = cached_asset_path.to_path_buf();
                let dest = release_dir.join(crate::install::BINARY_NAME);
                let dest_ret = dest.clone();
                tokio::task::spawn_blocking(move || {
                    extract_linux_binary_from_tar_gz(&archive, &dest)
                })
                .await
                .map_err(|err| {
                    UpdateError::ApplyFailed(format!("Extraction task failed: {err}"))
                })??;
                Ok(dest_ret)
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = (cached_asset_path, release_dir);
                Err(UpdateError::ApplyFailed(
                    "Linux user-space extraction is only supported on Linux".to_string(),
                ))
            }
        }
        InstallKind::WindowsPortable => {
            #[cfg(target_os = "windows")]
            {
                let archive = cached_asset_path.to_path_buf();
                let dest = release_dir.join("screen-share.exe");
                let dest_ret = dest.clone();
                tokio::task::spawn_blocking(move || {
                    extract_windows_binary_from_zip(&archive, &dest)
                })
                .await
                .map_err(|err| {
                    UpdateError::ApplyFailed(format!("Extraction task failed: {err}"))
                })??;
                Ok(dest_ret)
            }
            #[cfg(not(target_os = "windows"))]
            {
                let _ = (cached_asset_path, release_dir);
                Err(UpdateError::ApplyFailed(
                    "Windows portable extraction is only supported on Windows".to_string(),
                ))
            }
        }
    }
}

#[cfg(target_os = "windows")]
fn apply_windows_inno_setup(staged: &StagedUpdate) -> Result<ApplyOutcome, UpdateError> {
    use std::process::{Command, Stdio};

    Command::new(&staged.staged_path)
        .args([
            "/VERYSILENT",
            "/SP-",
            "/SUPPRESSMSGBOXES",
            "/CLOSEAPPLICATIONS",
            "/NORESTART",
            "/AutoRelaunch=1",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| {
            UpdateError::ApplyFailed(format!(
                "Could not launch Windows installer '{}': {err}",
                staged.staged_path.display()
            ))
        })?;
    Ok(ApplyOutcome::QuitToRestart)
}

#[cfg(not(target_os = "windows"))]
fn apply_windows_inno_setup(_staged: &StagedUpdate) -> Result<ApplyOutcome, UpdateError> {
    Err(UpdateError::ApplyFailed(
        "Windows Inno Setup updates can only be applied on Windows".to_string(),
    ))
}

#[cfg(target_os = "windows")]
fn apply_windows_portable(staged: &StagedUpdate) -> Result<ApplyOutcome, UpdateError> {
    use std::process::{Command, Stdio};

    let current_exe = std::env::current_exe().map_err(|source| UpdateError::Io {
        path: PathBuf::from("<current_exe>"),
        source,
    })?;
    replace_windows_portable_binary(&staged.staged_path, &current_exe)?;

    Command::new(&current_exe)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| {
            UpdateError::ApplyFailed(format!(
                "Replaced executable but failed to relaunch '{}': {err}",
                current_exe.display()
            ))
        })?;
    Ok(ApplyOutcome::QuitToRestart)
}

#[cfg(not(target_os = "windows"))]
fn apply_windows_portable(_staged: &StagedUpdate) -> Result<ApplyOutcome, UpdateError> {
    Err(UpdateError::ApplyFailed(
        "Windows portable updates can only be applied on Windows".to_string(),
    ))
}

#[cfg(target_os = "linux")]
fn apply_linux_user_space(staged: &StagedUpdate) -> Result<ApplyOutcome, UpdateError> {
    use std::process::{Command, Stdio};

    let current_exe = std::env::current_exe().map_err(|source| UpdateError::Io {
        path: PathBuf::from("<current_exe>"),
        source,
    })?;
    replace_linux_binary_atomically(&staged.staged_path, &current_exe)?;

    // Refresh the user's `.desktop` launcher and hicolor icons if installed via `--install`.
    if let Ok(paths) = crate::install::InstallPaths::for_current_user(None)
        && paths.desktop_entry_path.exists()
    {
        let same_installed_bin = fs::canonicalize(&current_exe)
            .ok()
            .zip(fs::canonicalize(&paths.binary_path).ok())
            .is_some_and(|(cur, inst)| cur == inst);
        if same_installed_bin
            && let Err(err) = crate::install::install_to_paths(&current_exe, &paths, true)
        {
            tracing::debug!(
                %err,
                "Best-effort desktop integration refresh failed after update"
            );
        }
    }

    Command::new(&current_exe)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| {
            UpdateError::ApplyFailed(format!(
                "Replaced executable but failed to relaunch '{}': {err}",
                current_exe.display()
            ))
        })?;
    Ok(ApplyOutcome::QuitToRestart)
}

#[cfg(not(target_os = "linux"))]
fn apply_linux_user_space(_staged: &StagedUpdate) -> Result<ApplyOutcome, UpdateError> {
    Err(UpdateError::ApplyFailed(
        "Linux user-space updates can only be applied on Linux".to_string(),
    ))
}

#[cfg(target_os = "linux")]
fn apply_linux_system_package(staged: &StagedUpdate) -> Result<ApplyOutcome, UpdateError> {
    use std::process::{Command, Stdio};

    let open_fallback = |staged: &StagedUpdate| {
        let _ = Command::new("xdg-open")
            .arg(&staged.html_url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        Ok(ApplyOutcome::OpenedReleasePage {
            package_path: staged.staged_path.clone(),
        })
    };

    if !command_exists("pkexec") {
        tracing::warn!("pkexec not found on PATH; opening release page as fallback");
        return open_fallback(staged);
    }

    let pkg_arg = staged.staged_path.as_os_str();
    let mut cmd = Command::new("pkexec");
    match staged.install_kind {
        InstallKind::LinuxDeb => {
            cmd.args(["apt-get", "install", "-y"]).arg(pkg_arg);
        }
        InstallKind::LinuxRpm => {
            if command_exists("dnf") {
                cmd.args(["dnf", "install", "-y"]).arg(pkg_arg);
            } else if command_exists("zypper") {
                cmd.args([
                    "zypper",
                    "--non-interactive",
                    "install",
                    "--allow-unsigned-rpm",
                ])
                .arg(pkg_arg);
            } else {
                tracing::warn!("Neither dnf nor zypper found; opening release page as fallback");
                return open_fallback(staged);
            }
        }
        InstallKind::WindowsInnoSetup
        | InstallKind::WindowsPortable
        | InstallKind::LinuxUserSpace => {
            return open_fallback(staged);
        }
    }

    let status = match cmd.stdin(Stdio::null()).status() {
        Ok(status) => status,
        Err(err) => {
            tracing::warn!(%err, "Failed invoking pkexec; opening release page as fallback");
            return open_fallback(staged);
        }
    };

    match status.code() {
        Some(0) => {
            let relaunch_bin = Path::new("/usr/bin/screen-share");
            let exe = if relaunch_bin.is_file() {
                relaunch_bin.to_path_buf()
            } else {
                std::env::current_exe().unwrap_or_else(|_| relaunch_bin.to_path_buf())
            };
            Command::new(&exe)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|err| {
                    UpdateError::ApplyFailed(format!(
                        "Package updated but failed to relaunch '{}': {err}",
                        exe.display()
                    ))
                })?;
            Ok(ApplyOutcome::QuitToRestart)
        }
        // `pkexec` exits with 126 when the user dismisses the auth dialog and 127 when not authorized.
        Some(126 | 127) => {
            tracing::info!("User cancelled pkexec update elevation dialog");
            Ok(ApplyOutcome::CancelledByUser)
        }
        other => {
            tracing::warn!(
                exit_code = ?other,
                "System package update via pkexec failed; opening release page as fallback"
            );
            open_fallback(staged)
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn apply_linux_system_package(_staged: &StagedUpdate) -> Result<ApplyOutcome, UpdateError> {
    Err(UpdateError::ApplyFailed(
        "Linux system package updates can only be applied on Linux".to_string(),
    ))
}

fn encode_hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ss_upd_{label}_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("create temp updater test dir");
        dir
    }

    mod version_parsing {
        use super::*;

        #[test]
        fn accepts_strictly_newer_stable_semver_tags() {
            let current = Version::new(1, 0, 0);
            assert_eq!(
                evaluate_release_version("v1.0.1", false, false, &current).expect("parse v1.0.1"),
                Some(Version::new(1, 0, 1)),
                "leading 'v' patch bump should be accepted"
            );
            assert_eq!(
                evaluate_release_version("V1.2.0", false, false, &current).expect("parse V1.2.0"),
                Some(Version::new(1, 2, 0)),
                "leading 'V' minor bump should be accepted"
            );
            assert_eq!(
                evaluate_release_version("2.0.0", false, false, &current).expect("parse 2.0.0"),
                Some(Version::new(2, 0, 0)),
                "bare SemVer major bump should be accepted"
            );
        }

        #[test]
        fn ignores_draft_prerelease_and_older_or_equal_versions() {
            let current = Version::new(1, 2, 0);
            assert_eq!(
                evaluate_release_version("v1.3.0", true, false, &current).expect("draft release"),
                None,
                "draft releases must be ignored"
            );
            assert_eq!(
                evaluate_release_version("v1.3.0", false, true, &current)
                    .expect("github prerelease"),
                None,
                "GitHub prereleases must be ignored"
            );
            assert_eq!(
                evaluate_release_version("v1.3.0-rc.1", false, false, &current)
                    .expect("semver prerelease"),
                None,
                "SemVer pre-release tags must be ignored even if prerelease flag is false"
            );
            assert_eq!(
                evaluate_release_version("v1.2.0", false, false, &current).expect("equal version"),
                None,
                "same version must not trigger update"
            );
            assert_eq!(
                evaluate_release_version("v1.1.9", false, false, &current).expect("older version"),
                None,
                "older version must not trigger update"
            );
        }
    }

    mod checksum_verification {
        use super::*;

        #[test]
        fn parses_sha256sums_lines_and_matches_exact_asset_name() {
            let hash_a = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
            let hash_b = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
            let contents = format!(
                "# generated by CI\n\
                 {hash_a}  screen-share-v1.1.0-linux-x64.deb\n\
                 {hash_b} *./screen-share-client-v1.1.0-linux-x64.tar.gz\n"
            );

            assert_eq!(
                parse_sha256sums_entry(&contents, "screen-share-v1.1.0-linux-x64.deb").as_deref(),
                Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
                "uppercase digest should normalize to lowercase"
            );
            assert_eq!(
                parse_sha256sums_entry(&contents, "screen-share-client-v1.1.0-linux-x64.tar.gz")
                    .as_deref(),
                Some(hash_b),
                "binary-mode asterisk and './' prefix should be stripped cleanly"
            );
            assert_eq!(
                parse_sha256sums_entry(&contents, "linux-x64.deb"),
                None,
                "partial filename suffix must not match"
            );
        }

        #[test]
        fn rejects_corrupted_file_with_checksum_mismatch() {
            let dir = temp_dir("checksum_mismatch");
            let file = dir.join("payload.bin");
            fs::write(&file, b"tampered-bytes").expect("write payload");

            let wrong_hash = "0000000000000000000000000000000000000000000000000000000000000000";
            let err = verify_file_sha256(&file, "payload.bin", wrong_hash)
                .expect_err("corrupted payload must fail SHA-256 verification");
            assert!(
                matches!(err, UpdateError::ChecksumMismatch { ref asset_name, .. } if asset_name == "payload.bin"),
                "expected ChecksumMismatch error, got {err:?}"
            );

            let _ = fs::remove_dir_all(&dir);
        }

        #[test]
        fn fails_when_asset_entry_is_missing_from_sha256sums() {
            let contents =
                "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef  other.tar.gz\n";
            assert_eq!(
                parse_sha256sums_entry(contents, "screen-share-client-v1.1.0-linux-x64.tar.gz"),
                None,
                "missing asset must return None"
            );
        }
    }

    mod asset_selection {
        use super::*;

        #[test]
        fn selects_expected_asset_name_for_each_install_kind() {
            assert_eq!(
                InstallKind::WindowsInnoSetup.asset_name("v1.2.3"),
                "screen-share-setup-v1.2.3-windows-x64.exe"
            );
            assert_eq!(
                InstallKind::WindowsPortable.asset_name("v1.2.3"),
                "screen-share-client-v1.2.3-windows-x64.zip"
            );
            assert_eq!(
                InstallKind::LinuxUserSpace.asset_name("v1.2.3"),
                "screen-share-client-v1.2.3-linux-x64.tar.gz"
            );
            assert_eq!(
                InstallKind::LinuxDeb.asset_name("v1.2.3"),
                "screen-share-v1.2.3-linux-x64.deb"
            );
            assert_eq!(
                InstallKind::LinuxRpm.asset_name("v1.2.3"),
                "screen-share-v1.2.3-linux-x64.rpm"
            );
        }

        #[test]
        fn detects_windows_inno_vs_portable_from_uninstaller_presence() {
            let dir = temp_dir("win_detect");
            assert_eq!(
                detect_windows_install_kind_in_dir(&dir),
                InstallKind::WindowsPortable,
                "directory without unins00*.exe should be detected as portable"
            );

            fs::write(dir.join("unins000.exe"), b"stub").expect("write uninstaller stub");
            assert_eq!(
                detect_windows_install_kind_in_dir(&dir),
                InstallKind::WindowsInnoSetup,
                "directory containing unins000.exe should be detected as Inno Setup"
            );

            let _ = fs::remove_dir_all(&dir);
        }
    }

    mod staging_and_apply {
        use super::*;

        #[test]
        fn replaces_windows_portable_binary_and_cleans_up_backup() {
            let dir = temp_dir("win_portable_replace");
            let current_exe = dir.join("screen-share.exe");
            let staged_exe = dir.join("staged-new.exe");
            fs::write(&current_exe, b"old-win-binary").expect("write old exe");
            fs::write(&staged_exe, b"new-win-binary").expect("write new exe");

            replace_windows_portable_binary(&staged_exe, &current_exe)
                .expect("portable binary replacement should succeed");

            assert_eq!(
                fs::read(&current_exe).expect("read replaced exe"),
                b"new-win-binary",
                "current executable must contain the new binary bytes"
            );
            let backup = exe_backup_path(&current_exe);
            assert_eq!(
                fs::read(&backup).expect("read .old backup"),
                b"old-win-binary",
                "previous binary must be moved to .old backup"
            );

            cleanup_exe_backup_for(&current_exe);
            assert!(
                !backup.exists(),
                "startup backup cleanup must delete screen-share.exe.old"
            );

            let _ = fs::remove_dir_all(&dir);
        }

        #[test]
        fn cleans_up_stale_cached_updates_for_current_or_older_versions() {
            let cache_dir = temp_dir("stale_cleanup");
            let old_dir = cache_dir.join("v0.9.0");
            let cur_dir = cache_dir.join("v1.0.0");
            let newer_dir = cache_dir.join("v1.1.0");
            let unrelated_dir = cache_dir.join("notes");
            for d in [&old_dir, &cur_dir, &newer_dir, &unrelated_dir] {
                fs::create_dir_all(d).expect("create cache subdir");
                fs::write(d.join("dummy"), b"x").expect("write dummy file");
            }

            cleanup_stale_update_artifacts(&cache_dir, &Version::new(1, 0, 0));

            assert!(!old_dir.exists(), "older cached version must be removed");
            assert!(!cur_dir.exists(), "current cached version must be removed");
            assert!(newer_dir.exists(), "newer cached version must be preserved");
            assert!(
                unrelated_dir.exists(),
                "non-version directories must not be deleted"
            );

            let _ = fs::remove_dir_all(&cache_dir);
        }

        #[cfg(target_os = "linux")]
        fn build_test_tar_gz(path: &Path, binary_bytes: &[u8]) {
            let tar_gz = File::create(path).expect("create test tar.gz");
            let encoder = flate2::write::GzEncoder::new(tar_gz, flate2::Compression::default());
            let mut builder = tar::Builder::new(encoder);

            let mut header = tar::Header::new_gnu();
            header.set_size(binary_bytes.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            builder
                .append_data(
                    &mut header,
                    "screen-share-client/screen-share",
                    binary_bytes,
                )
                .expect("append binary to tar");
            let encoder = builder.into_inner().expect("finish tar");
            encoder.finish().expect("finish gzip");
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn extracts_binary_from_tar_gz_and_sets_executable_permissions() {
            use std::os::unix::fs::PermissionsExt;

            let dir = temp_dir("tar_extract");
            let archive_path = dir.join("screen-share-client-v1.1.0-linux-x64.tar.gz");
            let dest_path = dir.join("staged").join("screen-share");
            build_test_tar_gz(&archive_path, b"elf-payload-v1.1.0");

            extract_linux_binary_from_tar_gz(&archive_path, &dest_path)
                .expect("extract screen-share binary from tar.gz");

            assert_eq!(
                fs::read(&dest_path).expect("read extracted binary"),
                b"elf-payload-v1.1.0",
                "extracted binary content must match tar entry"
            );
            let mode = fs::metadata(&dest_path)
                .expect("stat extracted binary")
                .permissions()
                .mode();
            assert_eq!(
                mode & 0o777,
                0o755,
                "extracted Linux binary must be executable (0755)"
            );

            let _ = fs::remove_dir_all(&dir);
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn replaces_user_space_binary_atomically_from_staged_file() {
            use std::os::unix::fs::PermissionsExt;

            let dir = temp_dir("atomic_replace");
            let target_exe = dir.join("screen-share");
            let staged_bin = dir.join("staged-v2");
            fs::write(&target_exe, b"old-binary-v1").expect("write old exe");
            fs::write(&staged_bin, b"new-binary-v2").expect("write staged bin");

            replace_linux_binary_atomically(&staged_bin, &target_exe)
                .expect("atomic replacement should succeed");

            assert_eq!(
                fs::read(&target_exe).expect("read updated binary"),
                b"new-binary-v2",
                "target executable must contain the new version"
            );
            let mode = fs::metadata(&target_exe)
                .expect("stat updated binary")
                .permissions()
                .mode();
            assert_eq!(
                mode & 0o777,
                0o755,
                "replaced Linux binary must keep 0755 executable permissions"
            );

            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[cfg(target_os = "linux")]
    mod mock_release_check {
        use std::collections::HashMap;
        use std::sync::Arc;

        use tokio::io::AsyncReadExt as _;
        use tokio::net::TcpListener;

        use super::*;

        fn make_tar_gz_bytes(binary_bytes: &[u8]) -> Vec<u8> {
            let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            let mut builder = tar::Builder::new(encoder);
            let mut header = tar::Header::new_gnu();
            header.set_size(binary_bytes.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            builder
                .append_data(&mut header, "screen-share", binary_bytes)
                .expect("append binary to tar");
            let encoder = builder.into_inner().expect("finish tar");
            encoder.finish().expect("finish gzip")
        }

        async fn spawn_mock_release_server(
            build_routes: impl FnOnce(&str) -> HashMap<String, (&'static str, Vec<u8>)>,
        ) -> (String, tokio::task::JoinHandle<()>) {
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind local mock HTTP listener");
            let base_url = format!("http://{}", listener.local_addr().expect("mock local_addr"));
            let routes = Arc::new(build_routes(&base_url));

            let handle = tokio::spawn(async move {
                while let Ok((mut stream, _)) = listener.accept().await {
                    let routes = Arc::clone(&routes);
                    tokio::spawn(async move {
                        let mut req_buf = [0u8; 4096];
                        let Ok(n) = stream.read(&mut req_buf).await else {
                            return;
                        };
                        let req_text = String::from_utf8_lossy(&req_buf[..n]);
                        let path = req_text
                            .lines()
                            .next()
                            .and_then(|line| line.split_whitespace().nth(1))
                            .unwrap_or("/");

                        let (status_line, content_type, body): (&str, &str, &[u8]) =
                            if let Some((ct, body)) = routes.get(path) {
                                ("HTTP/1.1 200 OK", ct, body.as_slice())
                            } else {
                                ("HTTP/1.1 404 Not Found", "text/plain", b"not found")
                            };

                        let header = format!(
                            "{status_line}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(header.as_bytes()).await;
                        let _ = stream.write_all(body).await;
                        let _ = stream.shutdown().await;
                    });
                }
            });

            (base_url, handle)
        }

        fn mock_release_json(base_url: &str, asset_name: &str) -> Vec<u8> {
            serde_json::json!({
                "tag_name": "v1.5.0",
                "html_url": "https://github.com/othiagos/screen-sharing/releases/tag/v1.5.0",
                "draft": false,
                "prerelease": false,
                "assets": [
                    {
                        "name": SHA256SUMS_ASSET_NAME,
                        "browser_download_url": format!("{base_url}/assets/{SHA256SUMS_ASSET_NAME}")
                    },
                    {
                        "name": asset_name,
                        "browser_download_url": format!("{base_url}/assets/{asset_name}")
                    }
                ]
            })
            .to_string()
            .into_bytes()
        }

        #[tokio::test]
        async fn downloads_verifies_and_stages_newer_release_from_mock_api() {
            let asset_name = "screen-share-client-v1.5.0-linux-x64.tar.gz";
            let archive_bytes = make_tar_gz_bytes(b"mock-elf-v1.5.0");
            let digest = encode_hex_lower(&Sha256::digest(&archive_bytes));
            let sums_body = format!("{digest}  {asset_name}\n").into_bytes();

            let (base_url, server_task) = spawn_mock_release_server(|base| {
                HashMap::from([
                    (
                        "/repos/othiagos/screen-sharing/releases/latest".to_string(),
                        ("application/json", mock_release_json(base, asset_name)),
                    ),
                    (
                        format!("/assets/{SHA256SUMS_ASSET_NAME}"),
                        ("text/plain", sums_body),
                    ),
                    (
                        format!("/assets/{asset_name}"),
                        ("application/gzip", archive_bytes),
                    ),
                ])
            })
            .await;

            let cache_dir = temp_dir("mock_ok");
            let config = UpdateConfig {
                api_base: base_url,
                repo: DEFAULT_GITHUB_REPO.to_string(),
                current_version: Version::new(1, 0, 0),
                install_kind: InstallKind::LinuxUserSpace,
                cache_dir: cache_dir.clone(),
            };

            let staged = check_and_stage_update(&config)
                .await
                .expect("mock release check should succeed")
                .expect("mock release should stage newer version");

            assert_eq!(staged.version, Version::new(1, 5, 0));
            assert_eq!(staged.tag_name, "v1.5.0");
            assert_eq!(staged.install_kind, InstallKind::LinuxUserSpace);
            assert_eq!(
                fs::read(&staged.staged_path).expect("read staged binary"),
                b"mock-elf-v1.5.0",
                "staged binary must match archive payload"
            );

            // Second check should reuse the verified cached asset cleanly.
            let staged_again = check_and_stage_update(&config)
                .await
                .expect("second check should reuse cache")
                .expect("cached update should remain staged");
            assert_eq!(staged_again.staged_path, staged.staged_path);

            server_task.abort();
            let _ = fs::remove_dir_all(&cache_dir);
        }

        #[tokio::test]
        async fn aborts_staging_when_mock_release_checksum_is_tampered() {
            let asset_name = "screen-share-client-v1.5.0-linux-x64.tar.gz";
            let archive_bytes = make_tar_gz_bytes(b"mock-elf-v1.5.0");
            let tampered_digest =
                "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff";
            let sums_body = format!("{tampered_digest}  {asset_name}\n").into_bytes();

            let (base_url, server_task) = spawn_mock_release_server(|base| {
                HashMap::from([
                    (
                        "/repos/othiagos/screen-sharing/releases/latest".to_string(),
                        ("application/json", mock_release_json(base, asset_name)),
                    ),
                    (
                        format!("/assets/{SHA256SUMS_ASSET_NAME}"),
                        ("text/plain", sums_body),
                    ),
                    (
                        format!("/assets/{asset_name}"),
                        ("application/gzip", archive_bytes),
                    ),
                ])
            })
            .await;

            let cache_dir = temp_dir("mock_tampered");
            let config = UpdateConfig {
                api_base: base_url,
                repo: DEFAULT_GITHUB_REPO.to_string(),
                current_version: Version::new(1, 0, 0),
                install_kind: InstallKind::LinuxUserSpace,
                cache_dir: cache_dir.clone(),
            };

            let err = check_and_stage_update(&config)
                .await
                .expect_err("tampered SHA-256 must abort staging");
            assert!(
                matches!(err, UpdateError::ChecksumMismatch { .. }),
                "expected ChecksumMismatch, got {err:?}"
            );
            let release_dir = cache_dir.join("v1.5.0");
            assert!(
                !release_dir.join(asset_name).exists(),
                "tampered archive must never be committed to cache"
            );
            assert!(
                !release_dir.join(format!("{asset_name}.part")).exists(),
                "temporary .part file must be deleted on checksum mismatch"
            );
            assert!(
                !release_dir.join(crate::install::BINARY_NAME).exists(),
                "tampered release must never extract a staged binary"
            );

            server_task.abort();
            let _ = fs::remove_dir_all(&cache_dir);
        }
    }
}
