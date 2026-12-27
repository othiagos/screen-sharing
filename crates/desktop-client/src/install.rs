//! Native OS desktop integration (`--install` / `--uninstall`) and CLI argument parsing.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
#[cfg(target_os = "linux")]
use std::{
    fs,
    io::ErrorKind,
    process::{Command, Stdio},
};

use directories::BaseDirs;
use thiserror::Error;

use crate::config::AppConfig;

/// Canonical application identifier shared by GPUI (`app_id`), `.desktop`, and hicolor icons.
pub const APP_ID: &str = "com.screenshare.client";

/// Installed executable name on Linux (`screen-share`).
pub const BINARY_NAME: &str = "screen-share";

const DESKTOP_TEMPLATE: &str =
    include_str!("../../../packaging/linux/com.screenshare.client.desktop");

#[cfg(target_os = "linux")]
const ICON_32_PNG: &[u8] = include_bytes!("../icons/32x32.png");
#[cfg(target_os = "linux")]
const ICON_128_PNG: &[u8] = include_bytes!("../icons/128x128.png");
#[cfg(target_os = "linux")]
const ICON_256_PNG: &[u8] = include_bytes!("../icons/icon.png");

/// Errors returned while parsing CLI installer flags or modifying desktop integration files.
#[derive(Debug, Error)]
pub enum InstallError {
    /// Invalid or conflicting command-line arguments.
    #[error("{0}\n\nRun `screen-share --help` for usage.")]
    InvalidArguments(String),
    /// Unable to locate the current user's home/XDG directories.
    #[error("Could not determine the user home/XDG directories")]
    HomeDirUnavailable,
    /// Unable to resolve the path of the running executable.
    #[error("Could not determine current executable path: {0}")]
    CurrentExe(#[source] std::io::Error),
    /// Filesystem error while installing or uninstalling files.
    #[error("Filesystem error at '{}': {source}", path.display())]
    Io {
        /// File or directory path involved in the failed operation.
        path: PathBuf,
        /// Underlying OS I/O error.
        #[source]
        source: std::io::Error,
    },
    /// Platform does not use the embedded CLI self-installer (e.g., Windows uses Inno Setup).
    #[error("{0}")]
    UnsupportedPlatform(&'static str),
}

/// Top-level action resolved from command-line arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliAction {
    /// Launch the normal GPUI desktop application.
    RunGui,
    /// Install the executable, desktop entry, and icons for the current user (Linux).
    Install {
        /// Optional custom installation prefix (defaults to `~/.local` / XDG user dirs).
        prefix: Option<PathBuf>,
    },
    /// Remove the installed executable, desktop entry, and icons (Linux).
    Uninstall {
        /// Optional custom installation prefix (defaults to `~/.local` / XDG user dirs).
        prefix: Option<PathBuf>,
        /// Also remove persisted `config.json` and TOFU fingerprints.
        purge_config: bool,
    },
    /// Print CLI usage information and exit.
    PrintHelp,
    /// Print executable version and exit.
    PrintVersion,
}

/// Target filesystem paths managed by the Linux user-space installer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallPaths {
    /// Installed executable path (`<bin_dir>/screen-share`).
    pub binary_path: PathBuf,
    /// `FreeDesktop` applications directory (`<data_dir>/applications`).
    pub applications_dir: PathBuf,
    /// `FreeDesktop` launcher entry (`<applications_dir>/com.screenshare.client.desktop`).
    pub desktop_entry_path: PathBuf,
    /// `FreeDesktop` hicolor icon theme root (`<data_dir>/icons/hicolor`).
    pub hicolor_dir: PathBuf,
    /// 32x32 PNG icon destination.
    pub icon_32_path: PathBuf,
    /// 128x128 PNG icon destination.
    pub icon_128_path: PathBuf,
    /// 256x256 PNG icon destination.
    pub icon_256_path: PathBuf,
    /// Persisted user configuration path (`config.json`).
    pub config_path: PathBuf,
}

impl InstallPaths {
    /// Computes installation paths under an explicit `prefix` (`<prefix>/bin` and `<prefix>/share`).
    #[must_use]
    pub fn from_prefix(prefix: &Path, config_path: PathBuf) -> Self {
        Self::from_dirs(&prefix.join("bin"), &prefix.join("share"), config_path)
    }

    fn from_dirs(bin_dir: &Path, data_dir: &Path, config_path: PathBuf) -> Self {
        let applications_dir = data_dir.join("applications");
        let hicolor_dir = data_dir.join("icons").join("hicolor");
        let icon_file = format!("{APP_ID}.png");

        Self {
            binary_path: bin_dir.join(BINARY_NAME),
            desktop_entry_path: applications_dir.join(format!("{APP_ID}.desktop")),
            applications_dir,
            icon_32_path: hicolor_dir.join("32x32").join("apps").join(&icon_file),
            icon_128_path: hicolor_dir.join("128x128").join("apps").join(&icon_file),
            icon_256_path: hicolor_dir.join("256x256").join("apps").join(&icon_file),
            hicolor_dir,
            config_path,
        }
    }

    /// Resolves installation paths for the current user (honoring `prefix_override` or XDG defaults).
    ///
    /// # Errors
    /// Returns [`InstallError::HomeDirUnavailable`] if user directories cannot be resolved.
    pub fn for_current_user(prefix_override: Option<&Path>) -> Result<Self, InstallError> {
        let config_path = AppConfig::default_path();
        if let Some(prefix) = prefix_override {
            return Ok(Self::from_prefix(prefix, config_path));
        }

        let base = BaseDirs::new().ok_or(InstallError::HomeDirUnavailable)?;
        let bin_dir = base.executable_dir().map_or_else(
            || base.home_dir().join(".local").join("bin"),
            Path::to_path_buf,
        );
        let data_dir = base.data_local_dir();
        Ok(Self::from_dirs(&bin_dir, data_dir, config_path))
    }
}

/// Summary returned after installing Screen Share into the user's OS launcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallReport {
    /// Final installed executable path.
    pub binary_path: PathBuf,
    /// Written `.desktop` launcher file path.
    pub desktop_entry_path: PathBuf,
    /// `true` if the binary was copied/replaced, `false` if already running from the destination.
    pub binary_copied: bool,
    /// Whether the installed binary's parent directory is present in the current shell `$PATH`.
    pub bin_dir_in_path: bool,
}

/// Summary returned after uninstalling Screen Share desktop integration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UninstallReport {
    /// Files removed during uninstallation.
    pub removed_files: Vec<PathBuf>,
    /// Whether `config.json` was removed (`--purge-config`).
    pub config_purged: bool,
    /// Path of the user's configuration file (removed or preserved).
    pub config_path: PathBuf,
}

/// Parses command-line arguments (excluding `argv[0]`) into a [`CliAction`].
///
/// # Errors
/// Returns [`InstallError::InvalidArguments`] on unknown flags, conflicting options, or missing values.
pub fn parse_cli_args<I, S>(args: I) -> Result<CliAction, InstallError>
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
{
    let mut mode: Option<&'static str> = None;
    let mut prefix: Option<PathBuf> = None;
    let mut purge_config = false;

    let mut iter = args.into_iter().map(Into::into);
    while let Some(raw_arg) = iter.next() {
        let Some(arg) = raw_arg.to_str() else {
            return Err(InstallError::InvalidArguments(format!(
                "Unrecognized non-UTF-8 argument: '{}'",
                raw_arg.to_string_lossy()
            )));
        };

        match arg {
            "-h" | "--help" => return Ok(CliAction::PrintHelp),
            "-V" | "--version" => return Ok(CliAction::PrintVersion),
            "--install" => {
                if mode.is_some_and(|m| m != "install") {
                    return Err(InstallError::InvalidArguments(
                        "Cannot combine --install and --uninstall".to_string(),
                    ));
                }
                mode = Some("install");
            }
            "--uninstall" => {
                if mode.is_some_and(|m| m != "uninstall") {
                    return Err(InstallError::InvalidArguments(
                        "Cannot combine --install and --uninstall".to_string(),
                    ));
                }
                mode = Some("uninstall");
            }
            "--purge-config" => {
                purge_config = true;
            }
            "--prefix" => {
                let Some(val) = iter.next() else {
                    return Err(InstallError::InvalidArguments(
                        "Missing directory value after --prefix".to_string(),
                    ));
                };
                if val.is_empty() {
                    return Err(InstallError::InvalidArguments(
                        "--prefix directory cannot be empty".to_string(),
                    ));
                }
                prefix = Some(PathBuf::from(val));
            }
            other if other.starts_with("--prefix=") => {
                let val = &other["--prefix=".len()..];
                if val.is_empty() {
                    return Err(InstallError::InvalidArguments(
                        "--prefix directory cannot be empty".to_string(),
                    ));
                }
                prefix = Some(PathBuf::from(val));
            }
            unknown => {
                return Err(InstallError::InvalidArguments(format!(
                    "Unknown argument '{unknown}'"
                )));
            }
        }
    }

    match mode {
        None => {
            if prefix.is_some() || purge_config {
                return Err(InstallError::InvalidArguments(
                    "--prefix and --purge-config require --install or --uninstall".to_string(),
                ));
            }
            Ok(CliAction::RunGui)
        }
        Some("install") => {
            if purge_config {
                return Err(InstallError::InvalidArguments(
                    "--purge-config can only be used with --uninstall".to_string(),
                ));
            }
            Ok(CliAction::Install { prefix })
        }
        Some("uninstall") => Ok(CliAction::Uninstall {
            prefix,
            purge_config,
        }),
        Some(_) => Ok(CliAction::RunGui),
    }
}

/// Returns CLI usage text printed for `-h` / `--help`.
#[must_use]
pub fn cli_help_text() -> &'static str {
    "Screen Share — Native low-latency QUIC screen sharing client\n\n\
USAGE:\n    \
    screen-share [OPTIONS]\n\n\
OPTIONS:\n    \
    --install                Install Screen Share into the current user's desktop launcher (Linux)\n    \
    --uninstall              Remove Screen Share from the current user's desktop launcher (Linux)\n    \
    --prefix <DIR>           Override installation prefix (default: ~/.local)\n    \
    --purge-config           Also delete saved config.json and TOFU pins when uninstalling\n    \
    -h, --help               Print this help message\n    \
    -V, --version            Print version information"
}

/// Returns the formatted binary name and version string for `-V` / `--version`.
#[must_use]
pub fn cli_version_text() -> String {
    format!("{BINARY_NAME} {}", env!("CARGO_PKG_VERSION"))
}

/// Escapes an executable path for the `FreeDesktop` `.desktop` `Exec=` key.
fn escape_desktop_exec_arg(path: &str) -> String {
    const RESERVED: &[char] = &[
        ' ', '\t', '\n', '\r', '"', '\'', '\\', '>', '<', '~', '|', '&', ';', '$', '*', '?', '#',
        '(', ')', '`', '%',
    ];
    let needs_quoting = path.is_empty() || path.chars().any(|c| RESERVED.contains(&c));
    if !needs_quoting {
        return path.to_string();
    }

    let mut escaped = String::with_capacity(path.len() + 4);
    escaped.push('"');
    for ch in path.chars() {
        match ch {
            '"' | '`' | '$' => {
                escaped.push('\\');
                escaped.push(ch);
            }
            '\\' => escaped.push_str("\\\\"),
            '%' => escaped.push_str("%%"),
            other => escaped.push(other),
        }
    }
    escaped.push('"');
    escaped
}

/// Escapes a path for `FreeDesktop` `.desktop` `string` values (`TryExec=`).
fn escape_desktop_string(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '\n' => escaped.push_str("\\n"),
            '\t' => escaped.push_str("\\t"),
            '\r' => escaped.push_str("\\r"),
            other => escaped.push(other),
        }
    }
    escaped
}

/// Renders the embedded `FreeDesktop` `.desktop` entry pointing `Exec=` and `TryExec=` to
/// `executable_path` (required on Linux GUI sessions where `~/.local/bin` is not in `$PATH`).
#[must_use]
pub fn render_desktop_entry(executable_path: &Path) -> String {
    let path_str = executable_path.to_string_lossy();
    let exec_val = escape_desktop_exec_arg(&path_str);
    let try_exec_val = escape_desktop_string(&path_str);

    let mut out = String::with_capacity(DESKTOP_TEMPLATE.len() + path_str.len() * 2);
    for line in DESKTOP_TEMPLATE.lines() {
        if line.starts_with("Exec=") {
            out.push_str("Exec=");
            out.push_str(&exec_val);
        } else if line.starts_with("TryExec=") {
            out.push_str("TryExec=");
            out.push_str(&try_exec_val);
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    out
}

/// Installs the currently running executable and desktop integration for the current user.
///
/// # Errors
/// Returns [`InstallError::UnsupportedPlatform`] on non-Linux platforms, or [`InstallError::Io`] /
/// [`InstallError::CurrentExe`] if installation fails.
pub fn install_current_user(prefix_override: Option<&Path>) -> Result<InstallReport, InstallError> {
    #[cfg(target_os = "linux")]
    {
        let source_exe = std::env::current_exe().map_err(InstallError::CurrentExe)?;
        let paths = InstallPaths::for_current_user(prefix_override)?;
        install_to_paths(&source_exe, &paths, true)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = prefix_override;
        Err(InstallError::UnsupportedPlatform(
            "On Windows, run the Inno Setup installer (screen-share-setup-*.exe) to install Screen Share.",
        ))
    }
}

/// Uninstalls Screen Share's desktop integration for the current user.
///
/// # Errors
/// Returns [`InstallError::UnsupportedPlatform`] on non-Linux platforms, or [`InstallError::Io`]
/// if removal fails.
pub fn uninstall_current_user(
    prefix_override: Option<&Path>,
    purge_config: bool,
) -> Result<UninstallReport, InstallError> {
    #[cfg(target_os = "linux")]
    {
        let paths = InstallPaths::for_current_user(prefix_override)?;
        uninstall_from_paths(&paths, purge_config, true)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (prefix_override, purge_config);
        Err(InstallError::UnsupportedPlatform(
            "On Windows, uninstall Screen Share via Settings -> Apps (or the Inno Setup uninstaller).",
        ))
    }
}

/// Installs `source_exe`, desktop entry, and hicolor icons into explicit Linux `paths`.
///
/// # Errors
/// Returns [`InstallError::Io`] if creating directories, copying the executable, or writing
/// integration files fails.
#[cfg(target_os = "linux")]
pub fn install_to_paths(
    source_exe: &Path,
    paths: &InstallPaths,
    refresh_caches: bool,
) -> Result<InstallReport, InstallError> {
    use std::os::unix::fs::PermissionsExt;

    let bin_dir = paths.binary_path.parent().unwrap_or_else(|| Path::new("."));
    create_dir_all_checked(bin_dir)?;

    let same_file = fs::canonicalize(source_exe)
        .ok()
        .zip(fs::canonicalize(&paths.binary_path).ok())
        .is_some_and(|(src, dst)| src == dst);

    let binary_copied = if same_file {
        false
    } else {
        // Write to a sibling temp file + atomic rename to avoid ETXTBSY when upgrading a live app.
        let tmp_path = bin_dir.join(format!(".{BINARY_NAME}.tmp.{}", std::process::id()));
        fs::copy(source_exe, &tmp_path).map_err(|source| InstallError::Io {
            path: tmp_path.clone(),
            source,
        })?;
        if let Err(source) = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o755)) {
            let _ = fs::remove_file(&tmp_path);
            return Err(InstallError::Io {
                path: tmp_path,
                source,
            });
        }
        if let Err(source) = fs::rename(&tmp_path, &paths.binary_path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(InstallError::Io {
                path: paths.binary_path.clone(),
                source,
            });
        }
        true
    };

    write_file_checked(&paths.icon_32_path, ICON_32_PNG)?;
    write_file_checked(&paths.icon_128_path, ICON_128_PNG)?;
    write_file_checked(&paths.icon_256_path, ICON_256_PNG)?;

    let desktop_contents = render_desktop_entry(&paths.binary_path);
    write_file_checked(&paths.desktop_entry_path, desktop_contents.as_bytes())?;

    if refresh_caches {
        refresh_linux_desktop_caches(paths);
    }

    Ok(InstallReport {
        binary_path: paths.binary_path.clone(),
        desktop_entry_path: paths.desktop_entry_path.clone(),
        binary_copied,
        bin_dir_in_path: is_dir_in_path(bin_dir),
    })
}

/// Removes installed binary, desktop entry, icons, and optionally `config.json` from `paths`.
///
/// # Errors
/// Returns [`InstallError::Io`] if removing an existing file fails for a reason other than
/// `NotFound`.
#[cfg(target_os = "linux")]
pub fn uninstall_from_paths(
    paths: &InstallPaths,
    purge_config: bool,
    refresh_caches: bool,
) -> Result<UninstallReport, InstallError> {
    let mut removed_files = Vec::new();
    let targets = [
        &paths.binary_path,
        &paths.desktop_entry_path,
        &paths.icon_32_path,
        &paths.icon_128_path,
        &paths.icon_256_path,
    ];
    for target in targets {
        if remove_file_if_exists(target)? {
            removed_files.push(target.clone());
        }
    }

    let mut config_purged = false;
    if purge_config && remove_file_if_exists(&paths.config_path)? {
        config_purged = true;
        removed_files.push(paths.config_path.clone());
        if let Some(parent) = paths.config_path.parent() {
            let _ = fs::remove_dir(parent);
        }
    }

    if refresh_caches {
        refresh_linux_desktop_caches(paths);
    }

    Ok(UninstallReport {
        removed_files,
        config_purged,
        config_path: paths.config_path.clone(),
    })
}

#[cfg(target_os = "linux")]
fn create_dir_all_checked(dir: &Path) -> Result<(), InstallError> {
    fs::create_dir_all(dir).map_err(|source| InstallError::Io {
        path: dir.to_path_buf(),
        source,
    })
}

#[cfg(target_os = "linux")]
fn write_file_checked(path: &Path, bytes: &[u8]) -> Result<(), InstallError> {
    if let Some(parent) = path.parent() {
        create_dir_all_checked(parent)?;
    }
    fs::write(path, bytes).map_err(|source| InstallError::Io {
        path: path.to_path_buf(),
        source,
    })
}

#[cfg(target_os = "linux")]
fn remove_file_if_exists(path: &Path) -> Result<bool, InstallError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(source) => Err(InstallError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

#[cfg(target_os = "linux")]
fn refresh_linux_desktop_caches(paths: &InstallPaths) {
    let _ = Command::new("update-desktop-database")
        .arg(&paths.applications_dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let _ = Command::new("gtk-update-icon-cache")
        .args(["-f", "-t"])
        .arg(&paths.hicolor_dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

#[cfg(target_os = "linux")]
fn is_dir_in_path(dir: &Path) -> bool {
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    let canonical_dir = fs::canonicalize(dir).ok();
    std::env::split_paths(&path_var).any(|entry| {
        entry == dir
            || canonical_dir
                .as_ref()
                .is_some_and(|c| fs::canonicalize(&entry).ok().as_ref() == Some(c))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    mod cli_parsing {
        use super::*;

        #[test]
        fn returns_run_gui_when_no_arguments_provided() {
            let action = parse_cli_args(Vec::<&str>::new()).expect("empty args should parse");
            assert_eq!(
                action,
                CliAction::RunGui,
                "no flags should launch the GUI normally"
            );
        }

        #[test]
        fn parses_install_with_optional_prefix() {
            assert_eq!(
                parse_cli_args(["--install"]).expect("parse --install"),
                CliAction::Install { prefix: None },
                "bare --install should use default prefix"
            );
            assert_eq!(
                parse_cli_args(["--install", "--prefix", "/tmp/custom"])
                    .expect("parse --install --prefix"),
                CliAction::Install {
                    prefix: Some(PathBuf::from("/tmp/custom")),
                },
                "separate --prefix value should be captured"
            );
            assert_eq!(
                parse_cli_args(["--install", "--prefix=/opt/screen-share"])
                    .expect("parse --prefix="),
                CliAction::Install {
                    prefix: Some(PathBuf::from("/opt/screen-share")),
                },
                "equals-form --prefix= should be captured"
            );
        }

        #[test]
        fn parses_uninstall_with_prefix_and_purge_config() {
            let action =
                parse_cli_args(["--uninstall", "--prefix", "/tmp/custom", "--purge-config"])
                    .expect("parse --uninstall with options");
            assert_eq!(
                action,
                CliAction::Uninstall {
                    prefix: Some(PathBuf::from("/tmp/custom")),
                    purge_config: true,
                },
                "uninstall should accept both --prefix and --purge-config"
            );
        }

        #[test]
        fn parses_help_and_version_flags() {
            assert_eq!(
                parse_cli_args(["-h"]).expect("parse -h"),
                CliAction::PrintHelp
            );
            assert_eq!(
                parse_cli_args(["--help"]).expect("parse --help"),
                CliAction::PrintHelp
            );
            assert_eq!(
                parse_cli_args(["-V"]).expect("parse -V"),
                CliAction::PrintVersion
            );
            assert_eq!(
                parse_cli_args(["--version"]).expect("parse --version"),
                CliAction::PrintVersion
            );
        }

        #[test]
        fn rejects_unknown_flags_and_missing_prefix_value() {
            assert!(
                matches!(
                    parse_cli_args(["--bogus"]),
                    Err(InstallError::InvalidArguments(_))
                ),
                "unknown flag must fail with InvalidArguments"
            );
            assert!(
                matches!(
                    parse_cli_args(["--install", "--prefix"]),
                    Err(InstallError::InvalidArguments(_))
                ),
                "dangling --prefix must fail with InvalidArguments"
            );
            assert!(
                matches!(
                    parse_cli_args(["--install", "--uninstall"]),
                    Err(InstallError::InvalidArguments(_))
                ),
                "conflicting --install and --uninstall must fail"
            );
            assert!(
                matches!(
                    parse_cli_args(["--install", "--purge-config"]),
                    Err(InstallError::InvalidArguments(_))
                ),
                "--purge-config with --install must fail"
            );
        }
    }

    mod desktop_entry {
        use super::*;

        #[test]
        fn rewrites_exec_and_try_exec_with_absolute_path() {
            let rendered = render_desktop_entry(Path::new("/home/alice/.local/bin/screen-share"));
            assert!(
                rendered.contains("Exec=/home/alice/.local/bin/screen-share\n"),
                "Exec= must point to the absolute installed path"
            );
            assert!(
                rendered.contains("TryExec=/home/alice/.local/bin/screen-share\n"),
                "TryExec= must point to the absolute installed path"
            );
        }

        #[test]
        fn quotes_exec_path_containing_spaces_or_reserved_chars() {
            let rendered =
                render_desktop_entry(Path::new("/home/alice smith/.local/bin/screen-share"));
            assert!(
                rendered.contains("Exec=\"/home/alice smith/.local/bin/screen-share\"\n"),
                "Exec= must quote paths containing whitespace per `FreeDesktop` spec"
            );
            assert!(
                rendered.contains("TryExec=/home/alice smith/.local/bin/screen-share\n"),
                "TryExec= is a single desktop string and must not be wrapped in quotes"
            );
        }

        #[test]
        fn preserves_startup_wm_class_icon_and_localized_metadata() {
            let rendered = render_desktop_entry(Path::new("/usr/bin/screen-share"));
            assert!(
                rendered.contains("Name=Screen Share\n"),
                "display name must be Screen Share"
            );
            assert!(
                rendered.contains("Icon=com.screenshare.client\n"),
                "icon name must match com.screenshare.client"
            );
            assert!(
                rendered.contains("StartupWMClass=com.screenshare.client\n"),
                "StartupWMClass must match GPUI app_id"
            );
            assert!(
                rendered.contains("Comment[pt_BR]=") && rendered.contains("Comment[es]="),
                "localized desktop comments must be preserved"
            );
        }
    }

    #[cfg(target_os = "linux")]
    mod linux_installer {
        use std::os::unix::fs::PermissionsExt;

        use super::*;

        fn temp_workspace(label: &str) -> PathBuf {
            let dir = std::env::temp_dir().join(format!("ss_{label}_{}", uuid::Uuid::new_v4()));
            fs::create_dir_all(&dir).expect("create temp test workspace");
            dir
        }

        #[test]
        fn installs_binary_desktop_entry_and_hicolor_icons_into_prefix() {
            let root = temp_workspace("install");
            let fake_src = root.join("build-bin");
            fs::write(&fake_src, b"fake-elf-v1").expect("write fake binary");

            let prefix = root.join("prefix");
            let config_path = root.join("cfg").join("config.json");
            let paths = InstallPaths::from_prefix(&prefix, config_path);

            let report = install_to_paths(&fake_src, &paths, false).expect("install into prefix");
            assert!(report.binary_copied, "fresh install must copy the binary");
            assert_eq!(
                fs::read(&paths.binary_path).expect("read installed binary"),
                b"fake-elf-v1"
            );
            let mode = fs::metadata(&paths.binary_path)
                .expect("stat installed binary")
                .permissions()
                .mode();
            assert_eq!(
                mode & 0o777,
                0o755,
                "installed binary must have 0755 permissions"
            );

            let desktop =
                fs::read_to_string(&paths.desktop_entry_path).expect("read .desktop file");
            assert!(
                desktop.contains(&format!("Exec={}\n", paths.binary_path.display())),
                "installed .desktop must point Exec= at installed binary"
            );
            assert_eq!(
                fs::read(&paths.icon_32_path).expect("read 32px icon"),
                ICON_32_PNG
            );
            assert_eq!(
                fs::read(&paths.icon_128_path).expect("read 128px icon"),
                ICON_128_PNG
            );
            assert_eq!(
                fs::read(&paths.icon_256_path).expect("read 256px icon"),
                ICON_256_PNG
            );

            let _ = fs::remove_dir_all(&root);
        }

        #[test]
        fn upgrades_existing_installation_atomically_without_duplicates_or_config_loss() {
            let root = temp_workspace("upgrade");
            let src_v1 = root.join("screen-share-v1");
            let src_v2 = root.join("screen-share-v2");
            fs::write(&src_v1, b"binary-v1").expect("write v1");
            fs::write(&src_v2, b"binary-v2").expect("write v2");

            let prefix = root.join("prefix");
            let config_path = root.join("cfg").join("config.json");
            fs::create_dir_all(config_path.parent().expect("cfg parent")).expect("create cfg dir");
            fs::write(&config_path, r#"{"nickname":"KeepMe"}"#).expect("write config");

            let paths = InstallPaths::from_prefix(&prefix, config_path.clone());
            install_to_paths(&src_v1, &paths, false).expect("install v1");
            install_to_paths(&src_v2, &paths, false).expect("upgrade to v2");

            assert_eq!(
                fs::read(&paths.binary_path).expect("read upgraded binary"),
                b"binary-v2",
                "upgrade must atomically replace binary contents"
            );
            let desktop_files: Vec<_> = fs::read_dir(&paths.applications_dir)
                .expect("read applications dir")
                .flatten()
                .collect();
            assert_eq!(
                desktop_files.len(),
                1,
                "upgrade must not leave duplicate .desktop entries"
            );
            assert_eq!(
                fs::read_to_string(&config_path).expect("read preserved config"),
                r#"{"nickname":"KeepMe"}"#,
                "upgrade must preserve existing config.json"
            );

            // Re-running install from the already-installed binary skips self-copy cleanly.
            let self_report =
                install_to_paths(&paths.binary_path, &paths, false).expect("self-repair install");
            assert!(
                !self_report.binary_copied,
                "running --install from installed binary must skip binary self-copy"
            );

            let _ = fs::remove_dir_all(&root);
        }

        #[test]
        fn uninstalls_cleanly_preserving_config_by_default() {
            let root = temp_workspace("uninstall_keep");
            let fake_src = root.join("build-bin");
            fs::write(&fake_src, b"fake-elf").expect("write fake binary");

            let prefix = root.join("prefix");
            let config_path = root.join("cfg").join("config.json");
            fs::create_dir_all(config_path.parent().expect("cfg parent")).expect("create cfg dir");
            fs::write(&config_path, r#"{"nickname":"KeepMe"}"#).expect("write config");

            let paths = InstallPaths::from_prefix(&prefix, config_path.clone());
            install_to_paths(&fake_src, &paths, false).expect("install");

            let report =
                uninstall_from_paths(&paths, false, false).expect("uninstall preserving config");
            assert!(!paths.binary_path.exists(), "binary must be removed");
            assert!(
                !paths.desktop_entry_path.exists(),
                ".desktop file must be removed"
            );
            assert!(!paths.icon_256_path.exists(), "icons must be removed");
            assert!(
                !report.config_purged && config_path.exists(),
                "config.json must be preserved when purge_config is false"
            );

            // Second uninstall must succeed idempotently.
            let second = uninstall_from_paths(&paths, false, false).expect("idempotent uninstall");
            assert!(
                second.removed_files.is_empty(),
                "second uninstall should report zero removed files"
            );

            let _ = fs::remove_dir_all(&root);
        }

        #[test]
        fn purges_config_only_when_purge_config_is_requested() {
            let root = temp_workspace("uninstall_purge");
            let fake_src = root.join("build-bin");
            fs::write(&fake_src, b"fake-elf").expect("write fake binary");

            let prefix = root.join("prefix");
            let config_path = root.join("cfg").join("config.json");
            fs::create_dir_all(config_path.parent().expect("cfg parent")).expect("create cfg dir");
            fs::write(&config_path, r#"{"nickname":"DeleteMe"}"#).expect("write config");

            let paths = InstallPaths::from_prefix(&prefix, config_path.clone());
            install_to_paths(&fake_src, &paths, false).expect("install");

            let report = uninstall_from_paths(&paths, true, false).expect("uninstall with purge");
            assert!(report.config_purged, "config_purged flag must be true");
            assert!(
                !config_path.exists(),
                "config.json must be deleted when --purge-config is passed"
            );

            let _ = fs::remove_dir_all(&root);
        }
    }
}
