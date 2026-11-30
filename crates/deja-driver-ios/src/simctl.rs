use crate::error::{IosDriverError, Result};
pub use crate::process::validate_udid;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;
use tracing::debug;

const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

/// Optional environment overrides for `xcrun simctl` commands (used to strip Maestro/Java from
/// `PATH` in tests or pin `DEVELOPER_DIR` without mutating process-global environment).
#[derive(Debug, Clone, Default)]
pub struct SimctlEnv {
    pub env_path: Option<OsString>,
    pub developer_dir: Option<OsString>,
}

/// Wrapper around `xcrun simctl` with optional environment overrides.
#[derive(Debug, Clone, Default)]
pub struct Simctl {
    env: SimctlEnv,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimRuntime {
    pub identifier: String,
    pub normalized: String,
    pub name: String,
    pub version: String,
    pub is_available: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimDevice {
    pub udid: String,
    pub name: String,
    pub state: String,
    pub is_available: bool,
    pub runtime_identifier: String,
    pub runtime_normalized: String,
    pub device_type_identifier: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawRuntimesOutput {
    runtimes: Vec<RawRuntime>,
}

#[derive(Debug, Deserialize)]
struct RawRuntime {
    identifier: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    version: String,
    #[serde(rename = "isAvailable", default)]
    is_available: bool,
}

#[derive(Debug, Deserialize)]
struct RawDevicesOutput {
    devices: BTreeMap<String, Vec<RawDevice>>,
}

#[derive(Debug, Deserialize)]
struct RawDevice {
    udid: String,
    name: String,
    state: String,
    #[serde(rename = "isAvailable", default)]
    is_available: bool,
    #[serde(rename = "deviceTypeIdentifier")]
    device_type_identifier: Option<String>,
}

/// Validates an Apple bundle identifier (reverse-DNS format, no path/shell/control characters).
pub fn validate_bundle_id(bundle_id: &str) -> Result<String> {
    if bundle_id.is_empty() || bundle_id.len() > 255 || !bundle_id.contains('.') {
        return Err(IosDriverError::InvalidBundleId(bundle_id.to_string()));
    }
    for segment in bundle_id.split('.') {
        if segment.is_empty()
            || !segment
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(IosDriverError::InvalidBundleId(bundle_id.to_string()));
        }
    }
    Ok(bundle_id.to_string())
}

/// Normalizes Apple CoreSimulator runtime identifiers into a canonical `<platform>-<version>` string.
///
/// Examples:
/// - `com.apple.CoreSimulator.SimRuntime.iOS-27-2` -> `"ios-27.2"`
/// - `com.apple.CoreSimulator.SimRuntime.iOS-27-2-iPhone19-4` -> `"ios-27.2"`
/// - `SimRuntime.iOS-18-3-1` -> `"ios-18.3.1"`
/// - `"ios-27.2"` / `"iOS 27.2"` -> `"ios-27.2"`
pub fn normalize_runtime_identifier(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let suffix = trimmed
        .strip_prefix("com.apple.CoreSimulator.SimRuntime.")
        .or_else(|| trimmed.strip_prefix("SimRuntime."))
        .unwrap_or(trimmed);

    let Some(sep_idx) = suffix
        .bytes()
        .position(|b| b == b'-' || b.is_ascii_whitespace())
    else {
        return suffix.to_ascii_lowercase();
    };
    let platform = suffix[..sep_idx].trim();
    let rest = suffix[sep_idx + 1..].trim_start_matches(['-', ' ', '\t']);
    if platform.is_empty() || rest.is_empty() {
        return suffix.to_ascii_lowercase();
    }

    let mut version_parts: Vec<&str> = Vec::new();
    for token in rest.split(|c: char| c == '-' || c.is_ascii_whitespace()) {
        if token.is_empty() {
            continue;
        }
        if token.bytes().all(|b| b.is_ascii_digit()) {
            version_parts.push(token);
        } else if token.contains('.')
            && token
                .split('.')
                .all(|seg| !seg.is_empty() && seg.bytes().all(|b| b.is_ascii_digit()))
        {
            version_parts.extend(token.split('.'));
        } else {
            // Stop at device-specific suffixes such as `-iPhone19-4` or build qualifiers.
            break;
        }
    }

    if version_parts.is_empty() {
        return suffix.to_ascii_lowercase();
    }

    format!(
        "{}-{}",
        platform.to_ascii_lowercase(),
        version_parts.join(".")
    )
}

/// Normalizes an iOS/CoreSimulator runtime identifier (`DEJA-55`).
///
/// Delegates to [`normalize_runtime_identifier`] so runtime normalization is consistent across
/// device listings, cache keys, and CLI diagnostics.
pub fn normalize_ios_runtime_identifier(raw: &str) -> String {
    normalize_runtime_identifier(raw)
}

/// Resolves the normalized runtime version (for example `"ios-27.2"`) for a specific simulator
/// `udid` from a parsed `simctl list devices -j` slice (case-insensitive UDID match).
pub fn find_device_runtime_version(devices: &[SimDevice], udid: &str) -> Result<String> {
    let canonical = validate_udid(udid)?;
    let device = devices
        .iter()
        .find(|dev| dev.udid.eq_ignore_ascii_case(&canonical))
        .ok_or_else(|| {
            IosDriverError::InvalidArgument(format!(
                "simulator `{canonical}` not found in simctl device list"
            ))
        })?;
    let raw = if !device.runtime_identifier.trim().is_empty() {
        device.runtime_identifier.as_str()
    } else {
        device.runtime_normalized.as_str()
    };
    let normalized = normalize_ios_runtime_identifier(raw);
    if normalized.is_empty() {
        return Err(IosDriverError::InvalidArgument(format!(
            "simulator `{canonical}` has an empty runtime identifier"
        )));
    }
    Ok(normalized)
}

/// Maps Maestro/Déjà privacy permission actions onto `xcrun simctl privacy` actions (fail-closed).
pub fn map_privacy_action(raw: &str) -> Result<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "allow" | "grant" => Ok("grant"),
        "deny" | "revoke" => Ok("revoke"),
        "unset" | "reset" => Ok("reset"),
        _ => Err(IosDriverError::InvalidArgument(format!(
            "unsupported iOS privacy action `{raw}` (expected allow, deny, or unset)"
        ))),
    }
}

/// Maps Maestro/Déjà privacy permission keys onto `xcrun simctl privacy` services (fail-closed).
pub fn map_privacy_service(raw: &str) -> Result<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "all" => Ok("all"),
        "calendar" => Ok("calendar"),
        "contacts-limited" | "contacts_limited" => Ok("contacts-limited"),
        "contacts" => Ok("contacts"),
        "location" => Ok("location"),
        "location-always" | "location_always" => Ok("location-always"),
        "photos-add" | "photos_add" => Ok("photos-add"),
        "photos" => Ok("photos"),
        "media-library" | "media_library" | "medialibrary" => Ok("media-library"),
        "microphone" => Ok("microphone"),
        "motion" => Ok("motion"),
        "reminders" => Ok("reminders"),
        "siri" => Ok("siri"),
        _ => Err(IosDriverError::InvalidArgument(format!(
            "unsupported iOS privacy service `{raw}`"
        ))),
    }
}

/// Validates media paths for `xcrun simctl addmedia` (non-empty list of existing, regular,
/// non-symlink UTF-8 file paths that do not start with `-`).
pub fn validate_media_paths(paths: &[PathBuf]) -> Result<Vec<String>> {
    if paths.is_empty() {
        return Err(IosDriverError::InvalidArgument(
            "add_media requires at least one file path".to_string(),
        ));
    }
    let mut validated = Vec::with_capacity(paths.len());
    for path in paths {
        let path_str = path.to_str().ok_or_else(|| {
            IosDriverError::InvalidPath(format!("non-UTF-8 media path: {}", path.display()))
        })?;
        if path_str.is_empty() || path_str.starts_with('-') || path_str.contains('\0') {
            return Err(IosDriverError::InvalidPath(format!(
                "invalid media path: {path_str}"
            )));
        }
        let meta = std::fs::symlink_metadata(path).map_err(|source| {
            IosDriverError::InvalidPath(format!(
                "media file does not exist or cannot be stat'd ({}): {source}",
                path.display()
            ))
        })?;
        if meta.file_type().is_symlink() {
            return Err(IosDriverError::InvalidPath(format!(
                "refusing symlink media file: {}",
                path.display()
            )));
        }
        if !meta.is_file() {
            return Err(IosDriverError::InvalidPath(format!(
                "media path is not a regular file: {}",
                path.display()
            )));
        }
        validated.push(path_str.to_string());
    }
    Ok(validated)
}

/// Validates a URL for `xcrun simctl openurl` (non-empty, no control/NUL/CR/LF bytes, valid
/// RFC 3986 scheme parsed by `reqwest::Url`).
pub fn validate_open_link_url(url: &str) -> Result<String> {
    if url.bytes().any(|b| matches!(b, b'\0' | b'\r' | b'\n')) {
        return Err(IosDriverError::InvalidArgument(
            "URL must not contain NUL, CR, or LF characters".to_string(),
        ));
    }
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') {
        return Err(IosDriverError::InvalidArgument(format!(
            "invalid URL `{url}`"
        )));
    }
    let parsed = reqwest::Url::parse(trimmed).map_err(|err| {
        IosDriverError::InvalidArgument(format!("invalid URL `{trimmed}`: {err}"))
    })?;
    if parsed.scheme().is_empty() {
        return Err(IosDriverError::InvalidArgument(format!(
            "URL `{trimmed}` is missing a scheme"
        )));
    }
    Ok(trimmed.to_string())
}

pub fn validate_env_key(key: &str) -> Result<()> {
    let mut bytes = key.bytes();
    let Some(first) = bytes.next() else {
        return Err(IosDriverError::InvalidArgument(
            "empty environment variable name".to_string(),
        ));
    };
    if !(first.is_ascii_alphabetic() || first == b'_')
        || !bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return Err(IosDriverError::InvalidArgument(key.to_string()));
    }
    Ok(())
}

pub fn validate_launch_arg_key(key: &str) -> Result<()> {
    if key.is_empty()
        || key.trim_start_matches('-').is_empty()
        || !key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'.')
    {
        return Err(IosDriverError::InvalidArgument(key.to_string()));
    }
    Ok(())
}

/// Validates all `simctl launch` inputs (bundle ID, launch argument keys/values, and environment
/// variable keys/values) up front without mutating simulator state.
pub fn validate_launch_inputs(
    bundle_id: &str,
    args: &BTreeMap<String, String>,
    env: &BTreeMap<String, String>,
) -> Result<String> {
    let bundle = validate_bundle_id(bundle_id)?;
    for (k, v) in env {
        validate_env_key(k)?;
        if v.contains('\0') {
            return Err(IosDriverError::InvalidArgument(format!(
                "environment variable `{k}` value must not contain NUL bytes"
            )));
        }
    }
    for (k, v) in args {
        validate_launch_arg_key(k)?;
        if v.contains('\0') {
            return Err(IosDriverError::InvalidArgument(format!(
                "launch argument `{k}` value must not contain NUL bytes"
            )));
        }
    }
    Ok(bundle)
}

impl Simctl {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_env(env: SimctlEnv) -> Self {
        Self { env }
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new("xcrun");
        cmd.arg("simctl").stdin(Stdio::null()).kill_on_drop(true);
        if let Some(ref path) = self.env.env_path {
            cmd.env("PATH", path);
        }
        if let Some(ref dev_dir) = self.env.developer_dir {
            cmd.env("DEVELOPER_DIR", dev_dir);
        }
        cmd
    }

    async fn run_simctl(&self, args: &[&str]) -> Result<std::process::Output> {
        let mut cmd = self.command();
        cmd.args(args);
        debug!(
            subcommand = args.first().copied().unwrap_or(""),
            arg_count = args.len(),
            "running xcrun simctl"
        );
        let output = cmd
            .output()
            .await
            .map_err(|source| IosDriverError::CommandSpawn {
                program: "xcrun".to_string(),
                source,
            })?;
        if !output.status.success() {
            return Err(IosDriverError::CommandFailed {
                program: "xcrun simctl".to_string(),
                args: args.join(" "),
                status: output.status.code(),
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
            });
        }
        Ok(output)
    }

    pub async fn list_runtimes(&self) -> Result<Vec<SimRuntime>> {
        let output = self.run_simctl(&["list", "runtimes", "-j"]).await?;
        parse_runtimes_json(&output.stdout)
    }

    pub async fn list_devices(&self) -> Result<Vec<SimDevice>> {
        let output = self.run_simctl(&["list", "devices", "-j"]).await?;
        parse_devices_json(&output.stdout)
    }

    pub async fn device_runtime_version(&self, udid: &str) -> Result<String> {
        let canonical = validate_udid(udid)?;
        let devices = self.list_devices().await?;
        find_device_runtime_version(&devices, &canonical)
    }

    pub async fn clear_keychain(&self, udid: &str) -> Result<()> {
        let canonical = validate_udid(udid)?;
        self.run_simctl(&["keychain", &canonical, "reset"]).await?;
        Ok(())
    }

    pub async fn set_permissions(
        &self,
        udid: &str,
        bundle_id: &str,
        perms: &BTreeMap<String, String>,
    ) -> Result<()> {
        let canonical = validate_udid(udid)?;
        let bundle = validate_bundle_id(bundle_id)?;
        if perms.is_empty() {
            return Ok(());
        }

        // Validate every permission entry up front before mutating simulator privacy state,
        // applying `"all"` first so specific service entries can override it deterministically.
        let mut validated: Vec<(&'static str, &'static str)> = Vec::with_capacity(perms.len());
        for (raw_service, raw_action) in perms {
            let service = map_privacy_service(raw_service)?;
            let action = map_privacy_action(raw_action)?;
            validated.push((service, action));
        }
        validated.sort_by_key(|(service, _)| if *service == "all" { 0u8 } else { 1u8 });

        for (service, action) in validated {
            self.run_simctl(&["privacy", &canonical, action, service, &bundle])
                .await?;
        }
        Ok(())
    }

    pub async fn add_media(&self, udid: &str, paths: &[PathBuf]) -> Result<()> {
        let canonical = validate_udid(udid)?;
        let validated_paths = validate_media_paths(paths)?;
        let mut args: Vec<&str> = Vec::with_capacity(2 + validated_paths.len());
        args.push("addmedia");
        args.push(&canonical);
        for p in &validated_paths {
            args.push(p.as_str());
        }
        self.run_simctl(&args).await?;
        Ok(())
    }

    pub async fn open_link(&self, udid: &str, url: &str) -> Result<()> {
        let canonical = validate_udid(udid)?;
        let validated_url = validate_open_link_url(url)?;
        self.run_simctl(&["openurl", &canonical, &validated_url])
            .await?;
        Ok(())
    }

    /// Enables or disables iOS Simulator Reduce Motion (`com.apple.Accessibility ReduceMotionEnabled`)
    /// so UIKit and SwiftUI respect reduced motion without breaking animation completion callbacks.
    pub async fn set_reduce_motion(&self, udid: &str, enabled: bool) -> Result<()> {
        let canonical = validate_udid(udid)?;
        let value = if enabled { "1" } else { "0" };
        self.run_simctl(&[
            "spawn",
            &canonical,
            "defaults",
            "write",
            "com.apple.Accessibility",
            "ReduceMotionEnabled",
            "-int",
            value,
        ])
        .await?;
        Ok(())
    }

    pub async fn ensure_booted(&self, udid: &str) -> Result<()> {
        let canonical = validate_udid(udid)?;
        // `simctl bootstatus <udid> -b` boots the simulator if Shutdown and waits cleanly
        // until ready if already Booting or Booted, avoiding any check-then-boot race.
        self.run_simctl(&["bootstatus", &canonical, "-b"]).await?;
        Ok(())
    }

    pub async fn shutdown_device(&self, udid: &str) -> Result<()> {
        let canonical = validate_udid(udid)?;
        let mut cmd = self.command();
        cmd.args(["shutdown", &canonical]);
        let output = cmd
            .output()
            .await
            .map_err(|source| IosDriverError::CommandSpawn {
                program: "xcrun".to_string(),
                source,
            })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if !stderr.contains("Unable to shutdown device in current state: Shutdown") {
                return Err(IosDriverError::CommandFailed {
                    program: "xcrun simctl".to_string(),
                    args: format!("shutdown {canonical}"),
                    status: output.status.code(),
                    stderr: stderr.trim().to_string(),
                });
            }
        }
        Ok(())
    }

    pub async fn install_app(&self, udid: &str, app_path: &Path) -> Result<()> {
        let canonical = validate_udid(udid)?;
        if !app_path.is_dir() || app_path.extension().and_then(|s| s.to_str()) != Some("app") {
            return Err(IosDriverError::InvalidPath(format!(
                "expected existing .app bundle directory, got {}",
                app_path.display()
            )));
        }
        let path_str = app_path.to_str().ok_or_else(|| {
            IosDriverError::InvalidPath(format!("non-UTF-8 app path: {}", app_path.display()))
        })?;
        self.run_simctl(&["install", &canonical, path_str]).await?;
        Ok(())
    }

    pub async fn terminate_app(&self, udid: &str, bundle_id: &str) -> Result<()> {
        let canonical = validate_udid(udid)?;
        let bundle = validate_bundle_id(bundle_id)?;
        let mut cmd = self.command();
        cmd.args(["terminate", &canonical, &bundle]);
        let output = cmd
            .output()
            .await
            .map_err(|source| IosDriverError::CommandSpawn {
                program: "xcrun".to_string(),
                source,
            })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            // Exit status 3 / "found nothing to terminate" is expected when the app is not running.
            if output.status.code() != Some(3)
                && !stderr.contains("found nothing to terminate")
                && !stderr.contains("No matching processes")
            {
                return Err(IosDriverError::CommandFailed {
                    program: "xcrun simctl".to_string(),
                    args: format!("terminate {canonical} {bundle}"),
                    status: output.status.code(),
                    stderr: stderr.trim().to_string(),
                });
            }
        }
        Ok(())
    }

    pub async fn launch_app(
        &self,
        udid: &str,
        bundle_id: &str,
        args: &BTreeMap<String, String>,
        env: &BTreeMap<String, String>,
    ) -> Result<Option<u32>> {
        let canonical = validate_udid(udid)?;
        let bundle = validate_launch_inputs(bundle_id, args, env)?;

        let mut cmd = self.command();
        cmd.args(["launch", &canonical, &bundle]);
        for (k, v) in env {
            cmd.env(format!("SIMCTL_CHILD_{k}"), v);
        }
        for (k, v) in args {
            let flag = if k.starts_with('-') {
                k.clone()
            } else {
                format!("-{k}")
            };
            cmd.arg(flag).arg(v);
        }

        let output = cmd
            .output()
            .await
            .map_err(|source| IosDriverError::CommandSpawn {
                program: "xcrun".to_string(),
                source,
            })?;
        if !output.status.success() {
            return Err(IosDriverError::CommandFailed {
                program: "xcrun simctl".to_string(),
                args: format!("launch {canonical} {bundle}"),
                status: output.status.code(),
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
            });
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let pid = stdout
            .trim()
            .rsplit(':')
            .next()
            .and_then(|s| s.trim().parse::<u32>().ok());
        Ok(pid)
    }

    pub async fn screenshot(&self, udid: &str, output_path: &Path) -> Result<Vec<u8>> {
        let canonical = validate_udid(udid)?;
        if let Some(parent) = output_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|source| IosDriverError::Io {
                context: format!("create screenshot directory {}", parent.display()),
                source,
            })?;
        }
        let path_str = output_path.to_str().ok_or_else(|| {
            IosDriverError::InvalidPath(format!(
                "non-UTF-8 screenshot path: {}",
                output_path.display()
            ))
        })?;
        self.run_simctl(&["io", &canonical, "screenshot", "--type=png", path_str])
            .await?;

        let bytes = tokio::fs::read(output_path)
            .await
            .map_err(|source| IosDriverError::Io {
                context: format!("read screenshot {}", output_path.display()),
                source,
            })?;
        verify_png_header(&bytes)?;
        Ok(bytes)
    }

    pub async fn clear_state(&self, udid: &str, bundle_id: &str) -> Result<()> {
        let cancel = CancellationToken::new();
        self.clear_state_cancellable(udid, bundle_id, &cancel).await
    }

    /// Terminates `bundle_id` and resolves its private `data` container plus any App Group
    /// containers so callers can execute and supervise the blocking wipe with their own ownership
    /// lifecycle.
    pub(crate) async fn prepare_clear_state_targets(
        &self,
        udid: &str,
        bundle_id: &str,
        cancel: &CancellationToken,
    ) -> Result<ClearStateTargets> {
        let canonical = validate_udid(udid)?;
        let bundle = validate_bundle_id(bundle_id)?;
        if cancel.is_cancelled() {
            return Err(IosDriverError::Cancelled);
        }

        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(IosDriverError::Cancelled),
            res = self.terminate_app(&canonical, &bundle) => res?,
        }

        let container_args = ["get_app_container", &canonical, &bundle, "data"];
        let output = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(IosDriverError::Cancelled),
            res = self.run_simctl(&container_args) => res?,
        };
        let container_raw = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if container_raw.is_empty() {
            return Err(IosDriverError::InvalidPath(
                "simctl get_app_container returned an empty path".to_string(),
            ));
        }

        let group_containers = self
            .list_app_group_containers(&canonical, &bundle, cancel)
            .await?;

        if cancel.is_cancelled() {
            return Err(IosDriverError::Cancelled);
        }

        Ok(ClearStateTargets {
            canonical_udid: canonical,
            data_container: PathBuf::from(container_raw),
            group_containers,
        })
    }

    /// Terminates `bundle_id` and wipes both its confined CoreSimulator private `data` container
    /// (`Documents/`, `Library/`, `tmp/`) AND any App Group containers reported by
    /// `xcrun simctl get_app_container <udid> <bundle_id> groups`, cooperatively cancelling any
    /// in-progress directory wipe and awaiting the blocking worker to finish BEFORE returning
    /// `IosDriverError::Cancelled` so no background deletion can race a subsequent app launch.
    pub async fn clear_state_cancellable(
        &self,
        udid: &str,
        bundle_id: &str,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let targets = self
            .prepare_clear_state_targets(udid, bundle_id, cancel)
            .await?;
        wipe_state_targets_cancellable(targets, cancel).await
    }

    /// Terminates `bundle_id` and copies its persistent state (private `data` container
    /// `Documents/`, `Library/`, `tmp/` plus every App Group container's children except the
    /// container-manager metadata plist) into the absolute, not-yet-existing directory `dest`.
    /// See [`snapshot_state_targets`] for the layout.
    pub async fn snapshot_app_state_cancellable(
        &self,
        udid: &str,
        bundle_id: &str,
        dest: &Path,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let targets = self
            .prepare_clear_state_targets(udid, bundle_id, cancel)
            .await?;
        snapshot_state_targets(&targets, dest, cancel).await
    }

    /// Terminates `bundle_id`, re-resolves its containers, validates the snapshot at `src`, wipes
    /// the app state exactly like [`Self::clear_state_cancellable`], then copies the snapshot back.
    /// Fails before wiping anything when `src` references an App Group the app no longer has.
    pub async fn restore_app_state_cancellable(
        &self,
        udid: &str,
        bundle_id: &str,
        src: &Path,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let targets = self
            .prepare_clear_state_targets(udid, bundle_id, cancel)
            .await?;
        let copies = plan_restore_copies(&targets, src)?;
        wipe_state_targets_cancellable(targets, cancel).await?;
        run_restore_copies(&copies, cancel).await
    }

    async fn list_app_group_containers(
        &self,
        canonical_udid: &str,
        bundle_id: &str,
        cancel: &CancellationToken,
    ) -> Result<Vec<(String, PathBuf)>> {
        if cancel.is_cancelled() {
            return Err(IosDriverError::Cancelled);
        }
        let mut cmd = self.command();
        cmd.args(["get_app_container", canonical_udid, bundle_id, "groups"]);
        let output = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(IosDriverError::Cancelled),
            res = cmd.output() => res.map_err(|source| IosDriverError::CommandSpawn {
                program: "xcrun".to_string(),
                source,
            })?,
        };
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let lower = stderr.to_ascii_lowercase();
            // Apps without any App Group entitlements report empty/missing group containers.
            if lower.contains("no group")
                || lower.contains("no such file")
                || lower.contains("not found")
                || lower.contains("no container")
            {
                return Ok(Vec::new());
            }
            return Err(IosDriverError::CommandFailed {
                program: "xcrun simctl".to_string(),
                args: format!("get_app_container {canonical_udid} {bundle_id} groups"),
                status: output.status.code(),
                stderr: stderr.trim().to_string(),
            });
        }
        parse_app_group_container_entries(&String::from_utf8_lossy(&output.stdout))
    }
}

/// Wipes `targets` on a blocking worker, cooperatively cancelling it and awaiting its exit BEFORE
/// returning `IosDriverError::Cancelled` so no background deletion can race a later app launch.
async fn wipe_state_targets_cancellable(
    targets: ClearStateTargets,
    cancel: &CancellationToken,
) -> Result<()> {
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let mut cancel_on_drop = WipeCancelOnDrop::new(Arc::clone(&cancel_flag));
    let flag_for_worker = Arc::clone(&cancel_flag);
    let mut handle =
        tokio::task::spawn_blocking(move || clear_state_targets_sync(&targets, &flag_for_worker));

    tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            cancel_flag.store(true, Ordering::SeqCst);
            let _ = handle.await;
            cancel_on_drop.disarm();
            Err(IosDriverError::Cancelled)
        }
        res = &mut handle => {
            cancel_on_drop.disarm();
            res.map_err(|err| {
                IosDriverError::InvalidPath(format!("clear_state task failed: {err}"))
            })??;
            Ok(())
        }
    }
}

/// Resolved private `data` and App Group containers ready for confined state wiping.
#[derive(Debug, Clone)]
pub(crate) struct ClearStateTargets {
    pub canonical_udid: String,
    pub data_container: PathBuf,
    /// `(group_id, container_path)` pairs reported by `get_app_container ... groups`.
    pub group_containers: Vec<(String, PathBuf)>,
}

/// Synchronously wipes the private `data` container and every App Group container in `targets`
/// while observing cooperative cancellation via `cancelled`.
pub(crate) fn clear_state_targets_sync(
    targets: &ClearStateTargets,
    cancelled: &AtomicBool,
) -> Result<()> {
    clear_app_data_container_cancellable(
        &targets.data_container,
        &targets.canonical_udid,
        cancelled,
    )?;
    for (_, group_path) in &targets.group_containers {
        clear_app_group_container_cancellable(group_path, &targets.canonical_udid, cancelled)?;
    }
    Ok(())
}

struct WipeCancelOnDrop {
    flag: Arc<AtomicBool>,
    disarmed: bool,
}

impl WipeCancelOnDrop {
    fn new(flag: Arc<AtomicBool>) -> Self {
        Self {
            flag,
            disarmed: false,
        }
    }

    fn disarm(&mut self) {
        self.disarmed = true;
    }
}

impl Drop for WipeCancelOnDrop {
    fn drop(&mut self) {
        if !self.disarmed {
            self.flag.store(true, Ordering::SeqCst);
        }
    }
}

const CONTAINER_METADATA_PLIST: &str = ".com.apple.mobile_container_manager.metadata.plist";
const DATA_CONTAINER_SUBDIRS: [&str; 3] = ["Documents", "Library", "tmp"];

/// Validates an App Group identifier as a safe single path component for checkpoint snapshot
/// layouts (`groups/<group_id>/`): non-empty, at most 255 bytes, ASCII alphanumerics plus `.`,
/// `-`, `_`, and never `.` or `..`.
pub fn validate_app_group_id(group_id: &str) -> Result<()> {
    let valid = !group_id.is_empty()
        && group_id.len() <= 255
        && group_id != "."
        && group_id != ".."
        && group_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'));
    if valid {
        Ok(())
    } else {
        Err(IosDriverError::InvalidPath(format!(
            "unsafe App Group identifier `{group_id}`"
        )))
    }
}

/// Requires `path` to be absolute and, when it exists, to not itself be a symlink (ancestors may
/// be symlinks, e.g. `/var` -> `/private/var`). Returns its metadata when present.
fn checkpoint_dir_metadata(path: &Path, what: &str) -> Result<Option<std::fs::Metadata>> {
    if !path.is_absolute() {
        return Err(IosDriverError::InvalidPath(format!(
            "{what} must be an absolute path: {}",
            path.display()
        )));
    }
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(IosDriverError::InvalidPath(format!(
            "refusing symlink {what} {}",
            path.display()
        ))),
        Ok(meta) => Ok(Some(meta)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(IosDriverError::Io {
            context: format!("stat {what} {}", path.display()),
            source,
        }),
    }
}

/// Like [`checkpoint_dir_metadata`] but additionally requires an existing entry to be a real
/// directory. Returns `false` when `path` does not exist.
fn checkpoint_dir_exists(path: &Path, what: &str) -> Result<bool> {
    match checkpoint_dir_metadata(path, what)? {
        Some(meta) if meta.is_dir() => Ok(true),
        Some(_) => Err(IosDriverError::InvalidPath(format!(
            "{what} is not a directory: {}",
            path.display()
        ))),
        None => Ok(false),
    }
}

/// Refuses symlinks, canonicalizes `container_path`, and enforces `verify` confinement.
fn canonical_confined_container(
    container_path: &Path,
    canonical_udid: &str,
    what: &str,
    verify: fn(&Path, &str) -> Result<()>,
) -> Result<PathBuf> {
    if !checkpoint_dir_exists(container_path, what)? {
        return Err(IosDriverError::InvalidPath(format!(
            "{what} does not exist: {}",
            container_path.display()
        )));
    }
    let canonical = std::fs::canonicalize(container_path).map_err(|source| IosDriverError::Io {
        context: format!("canonicalize {what} {}", container_path.display()),
        source,
    })?;
    verify(&canonical, canonical_udid)?;
    Ok(canonical)
}

/// Returns the canonical `<canonical_container>/<name>` subdirectory when it exists as a real,
/// confined directory, `None` when absent, and an error for symlinks or non-directories.
fn confined_container_subdir(canonical_container: &Path, name: &str) -> Result<Option<PathBuf>> {
    let subdir = canonical_container.join(name);
    if !checkpoint_dir_exists(&subdir, "container subdir")? {
        return Ok(None);
    }
    let canonical_sub = std::fs::canonicalize(&subdir).map_err(|source| IosDriverError::Io {
        context: format!("canonicalize container subdir {}", subdir.display()),
        source,
    })?;
    if !canonical_sub.starts_with(canonical_container) {
        return Err(IosDriverError::InvalidPath(format!(
            "container subdir escaped confinement: {}",
            canonical_sub.display()
        )));
    }
    Ok(Some(canonical_sub))
}

/// Creates one snapshot directory owner-only (`0700`): snapshots hold real app data such as
/// sessions, whatever directory the caller put them in.
fn create_checkpoint_dir(path: &Path) -> Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path).map_err(|source| IosDriverError::Io {
        context: format!("create checkpoint directory {}", path.display()),
        source,
    })
}

/// Copies `targets` into the absolute, not-yet-existing directory `dest` (created here; its
/// parent directories are created when missing) using APFS clones (`/bin/cp -c -R`, which falls
/// back to a regular copy on non-APFS volumes). Symlinks are copied as links, never followed.
///
/// Layout:
/// - `data/{Documents,Library,tmp}`: the private data container subdirectories that exist.
/// - `groups/<group_id>/...`: every App Group container's top-level entries except
///   `.com.apple.mobile_container_manager.metadata.plist`.
///
/// On failure (including cancellation) the partially written `dest` is removed best-effort.
pub(crate) async fn snapshot_state_targets(
    targets: &ClearStateTargets,
    dest: &Path,
    cancel: &CancellationToken,
) -> Result<()> {
    if checkpoint_dir_metadata(dest, "checkpoint destination")?.is_some() {
        return Err(IosDriverError::InvalidPath(format!(
            "checkpoint destination already exists: {}",
            dest.display()
        )));
    }
    let canonical_udid = validate_udid(&targets.canonical_udid)?;

    // Validate and plan every copy before creating anything.
    let data_container = canonical_confined_container(
        &targets.data_container,
        &canonical_udid,
        "app container",
        verify_container_confinement,
    )?;
    let mut copies: Vec<(PathBuf, PathBuf)> = Vec::new();
    for name in DATA_CONTAINER_SUBDIRS {
        if let Some(sub) = confined_container_subdir(&data_container, name)? {
            copies.push((sub, dest.join("data").join(name)));
        }
    }
    let mut group_ids = std::collections::BTreeSet::new();
    for (group_id, group_path) in &targets.group_containers {
        validate_app_group_id(group_id)?;
        if !group_ids.insert(group_id.as_str()) {
            return Err(IosDriverError::InvalidPath(format!(
                "duplicate App Group identifier `{group_id}` in simctl output"
            )));
        }
        let group_container = canonical_confined_container(
            group_path,
            &canonical_udid,
            "App Group container",
            verify_app_group_confinement,
        )?;
        let entries = std::fs::read_dir(&group_container).map_err(|source| IosDriverError::Io {
            context: format!("read App Group container {}", group_container.display()),
            source,
        })?;
        for entry_res in entries {
            let entry = entry_res.map_err(|source| IosDriverError::Io {
                context: format!("iterate App Group container {}", group_container.display()),
                source,
            })?;
            let name = entry.file_name();
            if name == CONTAINER_METADATA_PLIST {
                continue;
            }
            copies.push((
                group_container.join(&name),
                dest.join("groups").join(group_id).join(&name),
            ));
        }
    }

    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(|source| IosDriverError::Io {
            context: format!("create checkpoint parent {}", parent.display()),
            source,
        })?;
    }
    create_checkpoint_dir(dest)?;

    let res = async {
        create_checkpoint_dir(&dest.join("data"))?;
        create_checkpoint_dir(&dest.join("groups"))?;
        for group_id in &group_ids {
            create_checkpoint_dir(&dest.join("groups").join(group_id))?;
        }
        for (src, dst) in &copies {
            clone_copy(src, dst, cancel).await?;
        }
        Ok(())
    }
    .await;
    if res.is_err() {
        let _ = tokio::fs::remove_dir_all(dest).await;
    }
    res
}

/// A validated restore copy: the contents of `src` (a snapshot directory) go into the existing
/// or to-be-created confined container directory `dst`.
#[derive(Debug, Clone)]
pub(crate) struct RestoreCopy {
    src: PathBuf,
    dst: PathBuf,
}

/// Validates the snapshot at `src` against freshly resolved `targets` WITHOUT mutating anything,
/// returning the copies to run after the wipe. Missing snapshot subdirectories are skipped; a
/// snapshot App Group the app no longer reports is an error.
pub(crate) fn plan_restore_copies(
    targets: &ClearStateTargets,
    src: &Path,
) -> Result<Vec<RestoreCopy>> {
    if !checkpoint_dir_exists(src, "checkpoint source")? {
        return Err(IosDriverError::InvalidPath(format!(
            "checkpoint source does not exist: {}",
            src.display()
        )));
    }
    let canonical_udid = validate_udid(&targets.canonical_udid)?;
    let data_container = canonical_confined_container(
        &targets.data_container,
        &canonical_udid,
        "app container",
        verify_container_confinement,
    )?;

    let mut copies = Vec::new();
    let data_src = src.join("data");
    if checkpoint_dir_exists(&data_src, "checkpoint data directory")? {
        for name in DATA_CONTAINER_SUBDIRS {
            let sub_src = data_src.join(name);
            if checkpoint_dir_exists(&sub_src, "checkpoint data subdir")? {
                copies.push(RestoreCopy {
                    src: sub_src,
                    dst: data_container.join(name),
                });
            }
        }
    }

    let groups_src = src.join("groups");
    if checkpoint_dir_exists(&groups_src, "checkpoint groups directory")? {
        let current: BTreeMap<&str, &PathBuf> = targets
            .group_containers
            .iter()
            .map(|(id, path)| (id.as_str(), path))
            .collect();
        let entries = std::fs::read_dir(&groups_src).map_err(|source| IosDriverError::Io {
            context: format!("read checkpoint groups {}", groups_src.display()),
            source,
        })?;
        for entry_res in entries {
            let entry = entry_res.map_err(|source| IosDriverError::Io {
                context: format!("iterate checkpoint groups {}", groups_src.display()),
                source,
            })?;
            let name = entry.file_name();
            let group_id = name.to_str().ok_or_else(|| {
                IosDriverError::InvalidPath(format!(
                    "non-UTF-8 App Group directory in checkpoint {}",
                    groups_src.display()
                ))
            })?;
            validate_app_group_id(group_id)?;
            let group_src = groups_src.join(group_id);
            if !checkpoint_dir_exists(&group_src, "checkpoint App Group directory")? {
                continue;
            }
            let Some(group_path) = current.get(group_id) else {
                return Err(IosDriverError::InvalidPath(format!(
                    "checkpoint App Group `{group_id}` is no longer reported for this app"
                )));
            };
            if std::fs::symlink_metadata(group_src.join(CONTAINER_METADATA_PLIST)).is_ok() {
                return Err(IosDriverError::InvalidPath(format!(
                    "checkpoint App Group `{group_id}` must not contain the container metadata plist"
                )));
            }
            let group_container = canonical_confined_container(
                group_path,
                &canonical_udid,
                "App Group container",
                verify_app_group_confinement,
            )?;
            copies.push(RestoreCopy {
                src: group_src,
                dst: group_container,
            });
        }
    }
    Ok(copies)
}

/// Copies each planned snapshot directory's CONTENTS (`<src>/.`) into its container directory,
/// creating a missing (already confinement-checked) target directory first.
pub(crate) async fn run_restore_copies(
    copies: &[RestoreCopy],
    cancel: &CancellationToken,
) -> Result<()> {
    for copy in copies {
        if !checkpoint_dir_exists(&copy.dst, "restore target")? {
            create_checkpoint_dir(&copy.dst)?;
        }
        clone_copy(&copy.src.join("."), &copy.dst, cancel).await?;
    }
    Ok(())
}

/// Runs `/bin/cp -c -R <src> <dst>` (APFS clone with regular-copy fallback; `-R` without `-H`/`-L`
/// copies symlinks as links). On cancellation the child is killed AND reaped before returning
/// `IosDriverError::Cancelled`; dropping the future kills it via `kill_on_drop`.
async fn clone_copy(src: &Path, dst: &Path, cancel: &CancellationToken) -> Result<()> {
    if cancel.is_cancelled() {
        return Err(IosDriverError::Cancelled);
    }
    debug!("cloning checkpoint entry with /bin/cp -c -R");
    let mut child = Command::new("/bin/cp")
        .arg("-c")
        .arg("-R")
        .arg(src)
        .arg(dst)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|source| IosDriverError::CommandSpawn {
            program: "/bin/cp".to_string(),
            source,
        })?;
    let mut stderr_pipe = child.stderr.take();
    let mut stderr = Vec::new();
    let waited = tokio::select! {
        biased;
        _ = cancel.cancelled() => None,
        (status, ()) = async {
            let drain = async {
                if let Some(pipe) = stderr_pipe.as_mut() {
                    let _ = pipe.read_to_end(&mut stderr).await;
                }
            };
            tokio::join!(child.wait(), drain)
        } => Some(status),
    };
    let Some(status) = waited else {
        let _ = child.kill().await;
        return Err(IosDriverError::Cancelled);
    };
    let status = status.map_err(|source| IosDriverError::Io {
        context: "wait for /bin/cp".to_string(),
        source,
    })?;
    if !status.success() {
        return Err(IosDriverError::CommandFailed {
            program: "/bin/cp".to_string(),
            args: format!("-c -R {} {}", src.display(), dst.display()),
            status: status.code(),
            stderr: String::from_utf8_lossy(&stderr).trim().to_string(),
        });
    }
    Ok(())
}

pub fn parse_runtimes_json(bytes: &[u8]) -> Result<Vec<SimRuntime>> {
    let raw: RawRuntimesOutput =
        serde_json::from_slice(bytes).map_err(|source| IosDriverError::Json {
            context: "parse simctl list runtimes -j".to_string(),
            source,
        })?;
    Ok(raw
        .runtimes
        .into_iter()
        .map(|rt| {
            let normalized = normalize_runtime_identifier(&rt.identifier);
            SimRuntime {
                identifier: rt.identifier,
                normalized,
                name: rt.name,
                version: rt.version,
                is_available: rt.is_available,
            }
        })
        .collect())
}

pub fn parse_devices_json(bytes: &[u8]) -> Result<Vec<SimDevice>> {
    let raw: RawDevicesOutput =
        serde_json::from_slice(bytes).map_err(|source| IosDriverError::Json {
            context: "parse simctl list devices -j".to_string(),
            source,
        })?;
    let mut devices = Vec::new();
    for (runtime_identifier, list) in raw.devices {
        let runtime_normalized = normalize_runtime_identifier(&runtime_identifier);
        for dev in list {
            devices.push(SimDevice {
                udid: dev.udid,
                name: dev.name,
                state: dev.state,
                is_available: dev.is_available,
                runtime_identifier: runtime_identifier.clone(),
                runtime_normalized: runtime_normalized.clone(),
                device_type_identifier: dev.device_type_identifier,
            });
        }
    }
    Ok(devices)
}

pub fn verify_png_header(bytes: &[u8]) -> Result<()> {
    if bytes.len() < PNG_MAGIC.len() || &bytes[..PNG_MAGIC.len()] != PNG_MAGIC {
        return Err(IosDriverError::InvalidScreenshot(format!(
            "expected PNG header, got {} bytes",
            bytes.len()
        )));
    }
    Ok(())
}

/// Path-confined simulator data container wipe.
///
/// Refuses symlinks, verifies the canonical container path lies directly under
/// `.../CoreSimulator/Devices/<UDID>/data/Containers/Data/Application/<container-id>`,
/// wipes ONLY children inside `Documents/`, `Library/`, and `tmp/`, and preserves
/// `.com.apple.mobile_container_manager.metadata.plist` and the top-level directories.
pub fn clear_app_data_container(container_path: &Path, udid: &str) -> Result<()> {
    clear_app_data_container_cancellable(container_path, udid, &AtomicBool::new(false))
}

/// Cooperative cancellation variant of [`clear_app_data_container`] that checks `cancelled`
/// before each directory and child entry removal and returns `IosDriverError::Cancelled` promptly.
pub fn clear_app_data_container_cancellable(
    container_path: &Path,
    udid: &str,
    cancelled: &AtomicBool,
) -> Result<()> {
    let canonical_udid = validate_udid(udid)?;
    if cancelled.load(Ordering::SeqCst) {
        return Err(IosDriverError::Cancelled);
    }

    let meta = std::fs::symlink_metadata(container_path).map_err(|source| IosDriverError::Io {
        context: format!("stat app container {}", container_path.display()),
        source,
    })?;
    if meta.file_type().is_symlink() {
        return Err(IosDriverError::InvalidPath(format!(
            "refusing symlink app container {}",
            container_path.display()
        )));
    }
    if !meta.is_dir() {
        return Err(IosDriverError::InvalidPath(format!(
            "app container is not a directory: {}",
            container_path.display()
        )));
    }

    let canonical_container =
        std::fs::canonicalize(container_path).map_err(|source| IosDriverError::Io {
            context: format!("canonicalize app container {}", container_path.display()),
            source,
        })?;

    verify_container_confinement(&canonical_container, &canonical_udid)?;

    for subdir_name in ["Documents", "Library", "tmp"] {
        if cancelled.load(Ordering::SeqCst) {
            return Err(IosDriverError::Cancelled);
        }
        let subdir = canonical_container.join(subdir_name);
        clear_confined_subdir_children(&canonical_container, &subdir, cancelled)?;
    }

    Ok(())
}

/// Removes a single top-level entry from a verified container directory without manual path-based
/// recursion:
/// - Symlinks and non-directory files are unlinked directly via `std::fs::remove_file` (never
///   following the symlink target).
/// - Directories are removed via `std::fs::remove_dir_all`, which uses OS directory-handle
///   traversal (`O_NOFOLLOW` + `openat`/`unlinkat` on Unix) so replaced subdirectories/symlinks
///   cannot redirect deletion outside the container.
fn remove_top_level_entry_cancellable(
    entry: &std::fs::DirEntry,
    cancelled: &AtomicBool,
) -> Result<()> {
    if cancelled.load(Ordering::SeqCst) {
        return Err(IosDriverError::Cancelled);
    }
    let path = entry.path();
    let file_type = match entry.file_type() {
        Ok(ft) => ft,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(source) => {
            return Err(IosDriverError::Io {
                context: format!("stat container entry {}", path.display()),
                source,
            });
        }
    };

    if file_type.is_symlink() || !file_type.is_dir() {
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(source) => Err(IosDriverError::Io {
                context: format!("remove container file {}", path.display()),
                source,
            }),
        }
    } else {
        match std::fs::remove_dir_all(&path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(source) => Err(IosDriverError::Io {
                context: format!("remove container directory {}", path.display()),
                source,
            }),
        }
    }
}

/// Parses `xcrun simctl get_app_container <udid> <bundle_id> groups` output (`<group_id>\t<path>`
/// or `<group_id> <path>` per line) into absolute container paths.
pub fn parse_app_group_containers(stdout: &str) -> Result<Vec<PathBuf>> {
    Ok(parse_app_group_container_entries(stdout)?
        .into_iter()
        .map(|(_, path)| path)
        .collect())
}

/// Like [`parse_app_group_containers`] but keeps each line's App Group identifier, returning
/// `(group_id, absolute_container_path)` pairs in output order.
pub fn parse_app_group_container_entries(stdout: &str) -> Result<Vec<(String, PathBuf)>> {
    let mut entries = Vec::new();
    for raw_line in stdout.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let (id_part, path_part) = if let Some((lhs, rhs)) = line.split_once('\t') {
            (lhs.trim(), rhs.trim())
        } else if let Some(idx) = line.find(char::is_whitespace) {
            (line[..idx].trim(), line[idx..].trim())
        } else {
            return Err(IosDriverError::InvalidPath(format!(
                "malformed simctl app group container line: {line}"
            )));
        };
        if path_part.is_empty() || !path_part.starts_with('/') {
            return Err(IosDriverError::InvalidPath(format!(
                "expected absolute App Group container path, got `{path_part}`"
            )));
        }
        entries.push((id_part.to_string(), PathBuf::from(path_part)));
    }
    Ok(entries)
}

/// Path-confined simulator App Group container wipe with cooperative cancellation.
///
/// Refuses symlinks, verifies the canonical path lies directly under
/// `.../CoreSimulator/Devices/<UDID>/data/Containers/Shared/AppGroup/<container-id>`,
/// preserves `.com.apple.mobile_container_manager.metadata.plist` and top-level `Documents/`,
/// `Library/`, and `tmp/` directories while wiping their children AND any custom app-created
/// shared files/directories placed directly in the App Group root.
pub fn clear_app_group_container_cancellable(
    container_path: &Path,
    udid: &str,
    cancelled: &AtomicBool,
) -> Result<()> {
    let canonical_udid = validate_udid(udid)?;
    if cancelled.load(Ordering::SeqCst) {
        return Err(IosDriverError::Cancelled);
    }

    let meta = std::fs::symlink_metadata(container_path).map_err(|source| IosDriverError::Io {
        context: format!("stat App Group container {}", container_path.display()),
        source,
    })?;
    if meta.file_type().is_symlink() {
        return Err(IosDriverError::InvalidPath(format!(
            "refusing symlink App Group container {}",
            container_path.display()
        )));
    }
    if !meta.is_dir() {
        return Err(IosDriverError::InvalidPath(format!(
            "App Group container is not a directory: {}",
            container_path.display()
        )));
    }

    let canonical_container =
        std::fs::canonicalize(container_path).map_err(|source| IosDriverError::Io {
            context: format!(
                "canonicalize App Group container {}",
                container_path.display()
            ),
            source,
        })?;

    verify_app_group_confinement(&canonical_container, &canonical_udid)?;

    let entries = std::fs::read_dir(&canonical_container).map_err(|source| IosDriverError::Io {
        context: format!("read App Group container {}", canonical_container.display()),
        source,
    })?;

    for entry_res in entries {
        if cancelled.load(Ordering::SeqCst) {
            return Err(IosDriverError::Cancelled);
        }
        let entry = entry_res.map_err(|source| IosDriverError::Io {
            context: format!(
                "iterate App Group container {}",
                canonical_container.display()
            ),
            source,
        })?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str == ".com.apple.mobile_container_manager.metadata.plist" {
            continue;
        }
        let child_path = entry.path();
        if matches!(name_str.as_ref(), "Documents" | "Library" | "tmp") {
            clear_confined_subdir_children(&canonical_container, &child_path, cancelled)?;
        } else {
            remove_top_level_entry_cancellable(&entry, cancelled)?;
        }
    }

    Ok(())
}

fn clear_confined_subdir_children(
    canonical_container: &Path,
    subdir: &Path,
    cancelled: &AtomicBool,
) -> Result<()> {
    if cancelled.load(Ordering::SeqCst) {
        return Err(IosDriverError::Cancelled);
    }
    let sub_meta = match std::fs::symlink_metadata(subdir) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(source) => {
            return Err(IosDriverError::Io {
                context: format!("stat container subdir {}", subdir.display()),
                source,
            });
        }
    };

    if sub_meta.file_type().is_symlink() {
        return Err(IosDriverError::InvalidPath(format!(
            "refusing symlink subdir {}",
            subdir.display()
        )));
    }
    if !sub_meta.is_dir() {
        return Err(IosDriverError::InvalidPath(format!(
            "expected directory for container subdir {}",
            subdir.display()
        )));
    }

    let canonical_sub = std::fs::canonicalize(subdir).map_err(|source| IosDriverError::Io {
        context: format!("canonicalize container subdir {}", subdir.display()),
        source,
    })?;
    if !canonical_sub.starts_with(canonical_container) {
        return Err(IosDriverError::InvalidPath(format!(
            "container subdir escaped confinement: {}",
            canonical_sub.display()
        )));
    }

    let entries = std::fs::read_dir(&canonical_sub).map_err(|source| IosDriverError::Io {
        context: format!("read container subdir {}", canonical_sub.display()),
        source,
    })?;

    for entry_res in entries {
        if cancelled.load(Ordering::SeqCst) {
            return Err(IosDriverError::Cancelled);
        }
        let entry = entry_res.map_err(|source| IosDriverError::Io {
            context: format!("iterate container subdir {}", canonical_sub.display()),
            source,
        })?;
        remove_top_level_entry_cancellable(&entry, cancelled)?;
    }
    Ok(())
}

fn verify_app_group_confinement(canonical_container: &Path, canonical_udid: &str) -> Result<()> {
    let components: Vec<String> = canonical_container
        .components()
        .filter_map(|c| match c {
            Component::Normal(os) => Some(os.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();

    // Expected tail: CoreSimulator / Devices / <UDID> / data / Containers / Shared / AppGroup / <container-uuid>
    let expected_prefix_len = 7;
    if components.len() < expected_prefix_len + 1 {
        return Err(IosDriverError::InvalidPath(format!(
            "App Group container path outside CoreSimulator Devices/<UDID>: {}",
            canonical_container.display()
        )));
    }

    let tail = &components[components.len() - (expected_prefix_len + 1)..];
    let matches_layout = tail[0] == "CoreSimulator"
        && tail[1] == "Devices"
        && tail[2].eq_ignore_ascii_case(canonical_udid)
        && tail[3] == "data"
        && tail[4] == "Containers"
        && tail[5] == "Shared"
        && tail[6] == "AppGroup"
        && !tail[7].is_empty()
        && tail[7] != "."
        && tail[7] != "..";

    if !matches_layout {
        return Err(IosDriverError::InvalidPath(format!(
            "App Group container path failed CoreSimulator confinement for UDID {canonical_udid}: {}",
            canonical_container.display()
        )));
    }
    Ok(())
}

fn verify_container_confinement(canonical_container: &Path, canonical_udid: &str) -> Result<()> {
    let components: Vec<String> = canonical_container
        .components()
        .filter_map(|c| match c {
            Component::Normal(os) => Some(os.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();

    // Expected tail: CoreSimulator / Devices / <UDID> / data / Containers / Data / Application / <container-uuid>
    let expected_prefix_len = 7;
    if components.len() < expected_prefix_len + 1 {
        return Err(IosDriverError::InvalidPath(format!(
            "container path outside CoreSimulator Devices/<UDID>: {}",
            canonical_container.display()
        )));
    }

    let tail = &components[components.len() - (expected_prefix_len + 1)..];
    let matches_layout = tail[0] == "CoreSimulator"
        && tail[1] == "Devices"
        && tail[2].eq_ignore_ascii_case(canonical_udid)
        && tail[3] == "data"
        && tail[4] == "Containers"
        && tail[5] == "Data"
        && tail[6] == "Application"
        && !tail[7].is_empty()
        && tail[7] != "."
        && tail[7] != "..";

    if !matches_layout {
        return Err(IosDriverError::InvalidPath(format!(
            "container path failed CoreSimulator confinement for UDID {canonical_udid}: {}",
            canonical_container.display()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        SimDevice, clear_app_data_container, find_device_runtime_version, map_privacy_action,
        map_privacy_service, normalize_ios_runtime_identifier, normalize_runtime_identifier,
        parse_devices_json, parse_runtimes_json, validate_bundle_id, validate_media_paths,
        validate_open_link_url, verify_png_header,
    };
    use std::path::PathBuf;

    const TEST_UDID: &str = "BA555783-AC7E-46E3-B749-34F9499B2C2B";

    fn unique_temp_dir(prefix: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "deja-simctl-{prefix}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ))
    }

    #[test]
    fn runtime_normalization_handles_standard_and_device_suffixed_ids() {
        for (raw, expected) in [
            ("com.apple.CoreSimulator.SimRuntime.iOS-27-2", "ios-27.2"),
            (
                "com.apple.CoreSimulator.SimRuntime.iOS-27-2-iPhone19-4",
                "ios-27.2",
            ),
            ("SimRuntime.iOS-18-3-1", "ios-18.3.1"),
            ("ios-27.2", "ios-27.2"),
            ("iOS 27.2", "ios-27.2"),
            ("iOS 18.3.1", "ios-18.3.1"),
            ("iOS-27.2-iPhone19-4", "ios-27.2"),
            (
                "com.apple.CoreSimulator.SimRuntime.watchOS-11-0",
                "watchos-11.0",
            ),
        ] {
            assert_eq!(normalize_runtime_identifier(raw), expected, "raw={raw}");
            assert_eq!(normalize_ios_runtime_identifier(raw), expected, "raw={raw}");
        }
    }

    #[test]
    fn finds_device_runtime_version_case_insensitively() {
        let devices = vec![SimDevice {
            udid: TEST_UDID.to_string(),
            name: "iPhone 17".to_string(),
            state: "Booted".to_string(),
            is_available: true,
            runtime_identifier: "com.apple.CoreSimulator.SimRuntime.iOS-27-2-iPhone19-4"
                .to_string(),
            runtime_normalized: "ios-27.2".to_string(),
            device_type_identifier: None,
        }];
        assert_eq!(
            find_device_runtime_version(&devices, &TEST_UDID.to_ascii_lowercase()).unwrap(),
            "ios-27.2"
        );
        assert!(find_device_runtime_version(&devices, "not-a-udid").is_err());
        assert!(
            find_device_runtime_version(&devices, "DA910389-DF0B-4254-BB78-7164E0E27609").is_err()
        );
    }

    #[test]
    fn privacy_action_and_service_mapping_fail_closed() {
        assert_eq!(map_privacy_action("allow").unwrap(), "grant");
        assert_eq!(map_privacy_action("GRANT").unwrap(), "grant");
        assert_eq!(map_privacy_action("deny").unwrap(), "revoke");
        assert_eq!(map_privacy_action("revoke").unwrap(), "revoke");
        assert_eq!(map_privacy_action("unset").unwrap(), "reset");
        assert_eq!(map_privacy_action("reset").unwrap(), "reset");
        assert!(map_privacy_action("prompt").is_err());
        assert!(map_privacy_action("").is_err());

        for (raw, expected) in [
            ("all", "all"),
            ("calendar", "calendar"),
            ("contacts-limited", "contacts-limited"),
            ("contacts_limited", "contacts-limited"),
            ("contacts", "contacts"),
            ("location", "location"),
            ("location-always", "location-always"),
            ("location_always", "location-always"),
            ("photos-add", "photos-add"),
            ("photos_add", "photos-add"),
            ("photos", "photos"),
            ("media-library", "media-library"),
            ("media_library", "media-library"),
            ("medialibrary", "media-library"),
            ("microphone", "microphone"),
            ("motion", "motion"),
            ("reminders", "reminders"),
            ("siri", "siri"),
        ] {
            assert_eq!(map_privacy_service(raw).unwrap(), expected, "raw={raw}");
        }
        assert!(map_privacy_service("camera-unknown").is_err());
        assert!(map_privacy_service("").is_err());
    }

    #[test]
    fn validates_media_paths_and_open_link_urls() {
        assert!(validate_media_paths(&[]).is_err());
        assert!(validate_media_paths(&[PathBuf::from("-flag.png")]).is_err());

        let root = unique_temp_dir("media");
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("photo.png");
        std::fs::write(&file, b"fake").unwrap();
        assert_eq!(
            validate_media_paths(std::slice::from_ref(&file)).unwrap(),
            vec![file.to_string_lossy().into_owned()]
        );
        assert!(validate_media_paths(std::slice::from_ref(&root)).is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let link = root.join("sym.png");
            symlink(&file, &link).unwrap();
            assert!(validate_media_paths(&[link]).is_err());
        }

        let _ = std::fs::remove_dir_all(&root);

        assert_eq!(
            validate_open_link_url("https://example.com/checkout?id=1").unwrap(),
            "https://example.com/checkout?id=1"
        );
        assert_eq!(
            validate_open_link_url("myapp://cart/42").unwrap(),
            "myapp://cart/42"
        );
        for bad in [
            "",
            "   ",
            "no-scheme",
            "-flag",
            "https://example.com/\nnewline",
            "https://example.com/\rcr",
            "https://example.com/\0nul",
        ] {
            assert!(
                validate_open_link_url(bad).is_err(),
                "expected err for {bad:?}"
            );
        }
    }

    #[test]
    fn parses_simctl_runtimes_and_devices_json() {
        let runtimes_json = br#"{
          "runtimes": [
            {
              "identifier": "com.apple.CoreSimulator.SimRuntime.iOS-27-2",
              "name": "iOS 27.2",
              "version": "27.2",
              "isAvailable": true
            }
          ]
        }"#;
        let runtimes = parse_runtimes_json(runtimes_json).expect("runtimes parse");
        assert_eq!(runtimes.len(), 1);
        assert_eq!(runtimes[0].normalized, "ios-27.2");

        let devices_json = br#"{
          "devices": {
            "com.apple.CoreSimulator.SimRuntime.iOS-27-2-iPhone19-4": [
              {
                "udid": "BA555783-AC7E-46E3-B749-34F9499B2C2B",
                "name": "iPhone 17 (deja)",
                "state": "Shutdown",
                "isAvailable": true,
                "deviceTypeIdentifier": "com.apple.CoreSimulator.SimDeviceType.iPhone-17"
              }
            ]
          }
        }"#;
        let devices = parse_devices_json(devices_json).expect("devices parse");
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].runtime_normalized, "ios-27.2");
        assert_eq!(devices[0].udid, TEST_UDID);
    }

    #[test]
    fn bundle_id_validation() {
        assert!(validate_bundle_id("dev.deja.ios.checkout").is_ok());
        assert!(validate_bundle_id("dev.deja.ios.runner-host").is_ok());
        for bad in [
            "",
            "nodots",
            ".leading",
            "trailing.",
            "a..b",
            "a/b.c",
            "a b.c",
        ] {
            assert!(validate_bundle_id(bad).is_err(), "expected err for `{bad}`");
        }
    }

    #[test]
    fn png_header_check() {
        assert!(verify_png_header(b"\x89PNG\r\n\x1a\nrest").is_ok());
        assert!(verify_png_header(b"not a png").is_err());
    }

    #[test]
    fn clear_app_data_container_wipes_children_and_preserves_metadata() {
        let root = unique_temp_dir("wipe");
        let container = root
            .join("CoreSimulator")
            .join("Devices")
            .join(TEST_UDID)
            .join("data")
            .join("Containers")
            .join("Data")
            .join("Application")
            .join("11111111-2222-3333-4444-555555555555");

        std::fs::create_dir_all(container.join("Documents/nested")).unwrap();
        std::fs::create_dir_all(container.join("Library/Preferences")).unwrap();
        std::fs::create_dir_all(container.join("tmp")).unwrap();
        std::fs::write(container.join("Documents/nested/user.txt"), b"hello").unwrap();
        std::fs::write(container.join("Library/Preferences/app.plist"), b"prefs").unwrap();
        std::fs::write(container.join("tmp/scratch"), b"tmp").unwrap();
        let metadata = container.join(".com.apple.mobile_container_manager.metadata.plist");
        std::fs::write(&metadata, b"keep-me").unwrap();

        clear_app_data_container(&container, TEST_UDID).expect("clear_state should succeed");

        assert!(metadata.exists(), "metadata plist must be preserved");
        assert!(container.join("Documents").is_dir());
        assert!(container.join("Library").is_dir());
        assert!(container.join("tmp").is_dir());
        assert_eq!(
            std::fs::read_dir(container.join("Documents"))
                .unwrap()
                .count(),
            0
        );
        assert_eq!(
            std::fs::read_dir(container.join("Library"))
                .unwrap()
                .count(),
            0
        );
        assert_eq!(std::fs::read_dir(container.join("tmp")).unwrap().count(), 0);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn clear_app_data_container_refuses_wrong_udid_and_outside_paths() {
        let root = unique_temp_dir("wrong-udid");
        let container = root
            .join("CoreSimulator")
            .join("Devices")
            .join("DA910389-DF0B-4254-BB78-7164E0E27609")
            .join("data")
            .join("Containers")
            .join("Data")
            .join("Application")
            .join("11111111-2222-3333-4444-555555555555");
        std::fs::create_dir_all(container.join("Documents")).unwrap();
        std::fs::write(container.join("Documents/keep.txt"), b"untouched").unwrap();

        assert!(clear_app_data_container(&container, TEST_UDID).is_err());
        assert!(container.join("Documents/keep.txt").exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn clear_app_data_container_refuses_symlinks() {
        use std::os::unix::fs::symlink;

        let root = unique_temp_dir("symlink");
        let outside = root.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), b"keep").unwrap();

        let container = root
            .join("CoreSimulator")
            .join("Devices")
            .join(TEST_UDID)
            .join("data")
            .join("Containers")
            .join("Data")
            .join("Application")
            .join("22222222-2222-3333-4444-555555555555");
        std::fs::create_dir_all(&container).unwrap();
        symlink(&outside, container.join("Documents")).unwrap();

        assert!(clear_app_data_container(&container, TEST_UDID).is_err());
        assert!(outside.join("secret.txt").exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn validate_launch_inputs_rejects_bad_keys_and_nul_values() {
        use super::validate_launch_inputs;
        use std::collections::BTreeMap;

        let mut ok_args = BTreeMap::new();
        ok_args.insert("DEJA_FIXTURE_ORDER".to_string(), "WC-2027".to_string());
        ok_args.insert("-flag.name".to_string(), "1".to_string());
        let mut ok_env = BTreeMap::new();
        ok_env.insert("VALID_ENV_1".to_string(), "value".to_string());
        assert!(validate_launch_inputs("dev.deja.ios.checkout", &ok_args, &ok_env).is_ok());

        for bad_arg_key in ["", "-", "--", "bad key", "k=v"] {
            let mut args = BTreeMap::new();
            args.insert(bad_arg_key.to_string(), "val".to_string());
            assert!(
                validate_launch_inputs("dev.deja.ios.checkout", &args, &BTreeMap::new()).is_err(),
                "expected invalid arg key `{bad_arg_key}`"
            );
        }

        let mut nul_arg = BTreeMap::new();
        nul_arg.insert("KEY".to_string(), "bad\0val".to_string());
        assert!(
            validate_launch_inputs("dev.deja.ios.checkout", &nul_arg, &BTreeMap::new()).is_err()
        );

        for bad_env_key in ["", "1BAD", "BAD-KEY", "BAD KEY"] {
            let mut env = BTreeMap::new();
            env.insert(bad_env_key.to_string(), "val".to_string());
            assert!(
                validate_launch_inputs("dev.deja.ios.checkout", &BTreeMap::new(), &env).is_err(),
                "expected invalid env key `{bad_env_key}`"
            );
        }

        let mut nul_env = BTreeMap::new();
        nul_env.insert("GOOD_KEY".to_string(), "bad\0val".to_string());
        assert!(
            validate_launch_inputs("dev.deja.ios.checkout", &BTreeMap::new(), &nul_env).is_err()
        );
    }

    #[test]
    fn clear_app_data_container_cancellable_stops_immediately_when_cancelled() {
        use super::clear_app_data_container_cancellable;
        use crate::error::IosDriverError;
        use std::sync::atomic::AtomicBool;

        let root = unique_temp_dir("cancel-wipe");
        let container = root
            .join("CoreSimulator")
            .join("Devices")
            .join(TEST_UDID)
            .join("data")
            .join("Containers")
            .join("Data")
            .join("Application")
            .join("33333333-2222-3333-4444-555555555555");
        std::fs::create_dir_all(container.join("Documents")).unwrap();
        let keep = container.join("Documents/keep.txt");
        std::fs::write(&keep, b"untouched").unwrap();

        let cancelled = AtomicBool::new(true);
        let err = clear_app_data_container_cancellable(&container, TEST_UDID, &cancelled)
            .expect_err("cancelled wipe must return Cancelled");
        assert!(matches!(err, IosDriverError::Cancelled));
        assert!(keep.exists(), "cancelled wipe must not delete entries");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn parses_app_group_containers_and_wipes_confined_app_groups() {
        use super::{clear_app_group_container_cancellable, parse_app_group_containers};
        use std::sync::atomic::AtomicBool;

        let root = unique_temp_dir("app-group");
        let group_container = root
            .join("CoreSimulator")
            .join("Devices")
            .join(TEST_UDID)
            .join("data")
            .join("Containers")
            .join("Shared")
            .join("AppGroup")
            .join("55555555-2222-3333-4444-555555555555");
        std::fs::create_dir_all(group_container.join("Library/Preferences")).unwrap();
        std::fs::create_dir_all(group_container.join("SharedCache/sub")).unwrap();
        std::fs::write(
            group_container.join("Library/Preferences/group.dev.deja.plist"),
            b"prefs",
        )
        .unwrap();
        std::fs::write(group_container.join("shared.sqlite"), b"db").unwrap();
        std::fs::write(group_container.join("SharedCache/sub/item"), b"cache").unwrap();
        let metadata = group_container.join(".com.apple.mobile_container_manager.metadata.plist");
        std::fs::write(&metadata, b"keep-meta").unwrap();

        let parsed = parse_app_group_containers(&format!(
            "group.dev.deja.one\t{}\ngroup.dev.deja.two   /tmp/other\n\n",
            group_container.display()
        ))
        .expect("parse app groups");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0], group_container);
        assert_eq!(parsed[1], PathBuf::from("/tmp/other"));
        assert!(parse_app_group_containers("").unwrap().is_empty());
        assert!(parse_app_group_containers("malformed-without-path").is_err());
        assert!(parse_app_group_containers("group.id\trelative/path").is_err());

        clear_app_group_container_cancellable(&group_container, TEST_UDID, &AtomicBool::new(false))
            .expect("app group wipe should succeed");
        assert!(metadata.exists(), "metadata plist must be preserved");
        assert!(group_container.join("Library").is_dir());
        assert_eq!(
            std::fs::read_dir(group_container.join("Library"))
                .unwrap()
                .count(),
            0
        );
        assert!(!group_container.join("shared.sqlite").exists());
        assert!(!group_container.join("SharedCache").exists());

        // Reject outside-simulator path or wrong UDID.
        let outside = root.join("outside-group");
        std::fs::create_dir_all(&outside).unwrap();
        assert!(
            clear_app_group_container_cancellable(&outside, TEST_UDID, &AtomicBool::new(false))
                .is_err()
        );
        assert!(
            clear_app_group_container_cancellable(
                &group_container,
                "DA910389-DF0B-4254-BB78-7164E0E27609",
                &AtomicBool::new(false)
            )
            .is_err()
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn clear_state_cancellable_wipes_both_data_and_app_group_containers() {
        use super::{Simctl, SimctlEnv};
        use std::ffi::OsString;
        use std::os::unix::fs::PermissionsExt;
        use tokio_util::sync::CancellationToken;

        let root = unique_temp_dir("clear-state-groups");
        let bin_dir = root.join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();

        let data_container = root
            .join("CoreSimulator")
            .join("Devices")
            .join(TEST_UDID)
            .join("data")
            .join("Containers")
            .join("Data")
            .join("Application")
            .join("11111111-2222-3333-4444-555555555555");
        let group_container = root
            .join("CoreSimulator")
            .join("Devices")
            .join(TEST_UDID)
            .join("data")
            .join("Containers")
            .join("Shared")
            .join("AppGroup")
            .join("66666666-2222-3333-4444-555555555555");

        std::fs::create_dir_all(data_container.join("Documents")).unwrap();
        std::fs::write(data_container.join("Documents/user.txt"), b"private").unwrap();
        std::fs::create_dir_all(group_container.join("Library/Preferences")).unwrap();
        std::fs::write(
            group_container.join("Library/Preferences/group.dev.deja.plist"),
            b"shared",
        )
        .unwrap();
        std::fs::write(group_container.join("shared.db"), b"sqlite").unwrap();

        let xcrun_path = bin_dir.join("xcrun");
        std::fs::write(
            &xcrun_path,
            format!(
                r#"#!/bin/sh
if [ "$2" = "get_app_container" ] && [ "$5" = "data" ]; then
  echo "{data}"
  exit 0
fi
if [ "$2" = "get_app_container" ] && [ "$5" = "groups" ]; then
  printf 'group.dev.deja.shared\t%s\n' "{group}"
  exit 0
fi
exit 0
"#,
                data = data_container.display(),
                group = group_container.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&xcrun_path, std::fs::Permissions::from_mode(0o755)).unwrap();

        let simctl = Simctl::with_env(SimctlEnv {
            env_path: Some(OsString::from(bin_dir.as_os_str())),
            developer_dir: None,
        });
        let cancel = CancellationToken::new();
        simctl
            .clear_state_cancellable(TEST_UDID, "dev.deja.ios.checkout", &cancel)
            .await
            .expect("clear_state should wipe both private data and App Group");

        assert!(!data_container.join("Documents/user.txt").exists());
        assert!(
            !group_container
                .join("Library/Preferences/group.dev.deja.plist")
                .exists()
        );
        assert!(!group_container.join("shared.db").exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn clear_containers_handles_nested_dirs_and_external_symlinks_without_following() {
        use super::{clear_app_data_container_cancellable, clear_app_group_container_cancellable};
        use std::os::unix::fs::symlink;
        use std::sync::atomic::AtomicBool;

        let root =
            std::env::temp_dir().join(format!("deja-simctl-symlink-safe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);

        let outside_dir = root.join("outside_secret_dir");
        let outside_nested_file = outside_dir.join("keep.txt");
        let outside_single_file = root.join("outside_keep.txt");
        std::fs::create_dir_all(&outside_dir).unwrap();
        std::fs::write(&outside_nested_file, b"must-survive-dir").unwrap();
        std::fs::write(&outside_single_file, b"must-survive-file").unwrap();

        let data_container = root
            .join("CoreSimulator/Devices")
            .join(TEST_UDID)
            .join("data/Containers/Data/Application/77777777-2222-3333-4444-555555555555");
        let docs = data_container.join("Documents");
        std::fs::create_dir_all(docs.join("nested/sub/deep")).unwrap();
        std::fs::write(docs.join("nested/sub/deep/item.txt"), b"wipe-me").unwrap();
        symlink(&outside_dir, docs.join("nested/escape_dir_link")).unwrap();
        symlink(&outside_dir, docs.join("top_escape_dir_link")).unwrap();
        symlink(&outside_single_file, docs.join("top_escape_file_link")).unwrap();

        let group_container = root
            .join("CoreSimulator/Devices")
            .join(TEST_UDID)
            .join("data/Containers/Shared/AppGroup/88888888-2222-3333-4444-555555555555");
        std::fs::create_dir_all(group_container.join("custom/deep")).unwrap();
        std::fs::write(group_container.join("custom/deep/a.txt"), b"wipe").unwrap();
        symlink(&outside_dir, group_container.join("custom/escape_link")).unwrap();
        symlink(&outside_dir, group_container.join("root_escape_link")).unwrap();

        let flag = AtomicBool::new(false);
        clear_app_data_container_cancellable(&data_container, TEST_UDID, &flag)
            .expect("wipe data container");
        clear_app_group_container_cancellable(&group_container, TEST_UDID, &flag)
            .expect("wipe app group container");

        // All container entries & symlinks must be removed.
        assert!(!docs.join("nested").exists());
        assert!(std::fs::symlink_metadata(docs.join("top_escape_dir_link")).is_err());
        assert!(std::fs::symlink_metadata(docs.join("top_escape_file_link")).is_err());
        assert!(!group_container.join("custom").exists());
        assert!(std::fs::symlink_metadata(group_container.join("root_escape_link")).is_err());

        // External symlink targets MUST remain completely untouched.
        assert_eq!(
            std::fs::read(&outside_nested_file).unwrap(),
            b"must-survive-dir"
        );
        assert_eq!(
            std::fs::read(&outside_single_file).unwrap(),
            b"must-survive-file"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn set_reduce_motion_invokes_simctl_spawn_defaults_write() {
        use super::{Simctl, SimctlEnv};
        use std::ffi::OsString;
        use std::os::unix::fs::PermissionsExt;

        let root =
            std::env::temp_dir().join(format!("deja-simctl-reduce-motion-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let bin_dir = root.join("bin");
        let log_file = root.join("simctl.log");
        std::fs::create_dir_all(&bin_dir).unwrap();

        let xcrun_path = bin_dir.join("xcrun");
        std::fs::write(
            &xcrun_path,
            format!(
                "#!/bin/sh\necho \"$@\" >> \"{}\"\nexit 0\n",
                log_file.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&xcrun_path, std::fs::Permissions::from_mode(0o755)).unwrap();

        let simctl = Simctl::with_env(SimctlEnv {
            env_path: Some(OsString::from(bin_dir.as_os_str())),
            developer_dir: None,
        });
        simctl
            .set_reduce_motion(TEST_UDID, true)
            .await
            .expect("enable reduce motion");
        simctl
            .set_reduce_motion(TEST_UDID, false)
            .await
            .expect("disable reduce motion");

        let logged = std::fs::read_to_string(&log_file).unwrap();
        assert!(logged.contains(&format!(
            "simctl spawn {TEST_UDID} defaults write com.apple.Accessibility ReduceMotionEnabled -int 1"
        )));
        assert!(logged.contains(&format!(
            "simctl spawn {TEST_UDID} defaults write com.apple.Accessibility ReduceMotionEnabled -int 0"
        )));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn parses_app_group_container_entries_and_validates_group_ids() {
        use super::{parse_app_group_container_entries, validate_app_group_id};

        let entries = parse_app_group_container_entries(
            "group.dev.deja.one\t/sim/AppGroup/A\ngroup.dev.deja.two   /sim/AppGroup/B\n\n",
        )
        .expect("parse app group entries");
        assert_eq!(
            entries,
            vec![
                (
                    "group.dev.deja.one".to_string(),
                    PathBuf::from("/sim/AppGroup/A")
                ),
                (
                    "group.dev.deja.two".to_string(),
                    PathBuf::from("/sim/AppGroup/B")
                ),
            ]
        );
        assert!(parse_app_group_container_entries("").unwrap().is_empty());
        assert!(parse_app_group_container_entries("no-path").is_err());
        assert!(parse_app_group_container_entries("group.id\trelative").is_err());

        for ok in ["group.dev.deja.shared", "group.A-b_c.1"] {
            assert!(validate_app_group_id(ok).is_ok(), "{ok} should be valid");
        }
        for bad in [
            "",
            ".",
            "..",
            "group/evil",
            "../x",
            "group id",
            "group\0id",
            "grüppe",
        ] {
            assert!(
                validate_app_group_id(bad).is_err(),
                "{bad:?} must be rejected"
            );
        }
        assert!(validate_app_group_id(&"a".repeat(256)).is_err());
    }

    #[cfg(unix)]
    fn write_fake_container_xcrun(bin_dir: &std::path::Path, data: &std::path::Path, groups: &str) {
        use std::os::unix::fs::PermissionsExt;

        let xcrun_path = bin_dir.join("xcrun");
        std::fs::write(
            &xcrun_path,
            format!(
                r#"#!/bin/sh
if [ "$2" = "get_app_container" ] && [ "$5" = "data" ]; then
  echo "{data}"
  exit 0
fi
if [ "$2" = "get_app_container" ] && [ "$5" = "groups" ]; then
  printf '{groups}'
  exit 0
fi
exit 0
"#,
                data = data.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&xcrun_path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn snapshot_and_restore_round_trip_data_and_app_group_containers() {
        use super::{Simctl, SimctlEnv};
        use crate::error::IosDriverError;
        use std::ffi::OsString;
        use std::os::unix::fs::symlink;
        use tokio_util::sync::CancellationToken;

        const META: &str = ".com.apple.mobile_container_manager.metadata.plist";
        const GROUP: &str = "group.dev.deja.shared";

        let root = unique_temp_dir("checkpoint-round-trip");
        let bin_dir = root.join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let devices = root.join("CoreSimulator/Devices").join(TEST_UDID);
        let data =
            devices.join("data/Containers/Data/Application/11111111-2222-3333-4444-555555555555");
        let group =
            devices.join("data/Containers/Shared/AppGroup/66666666-2222-3333-4444-555555555555");
        let outside_dir = root.join("outside");
        std::fs::create_dir_all(&outside_dir).unwrap();
        std::fs::write(outside_dir.join("secret.txt"), b"outside").unwrap();

        std::fs::create_dir_all(data.join("Documents/nested")).unwrap();
        std::fs::create_dir_all(data.join("Library/Preferences")).unwrap();
        std::fs::create_dir_all(data.join("tmp")).unwrap();
        std::fs::write(data.join("Documents/user.txt"), b"v1").unwrap();
        std::fs::write(data.join("Documents/nested/deep.txt"), b"deep-v1").unwrap();
        std::fs::write(data.join("Library/Preferences/app.plist"), b"prefs-v1").unwrap();
        std::fs::write(data.join("tmp/scratch"), b"tmp-v1").unwrap();
        std::fs::write(data.join(META), b"data-meta").unwrap();
        symlink(&outside_dir, data.join("Documents/escape_link")).unwrap();

        std::fs::create_dir_all(group.join("Library/Preferences")).unwrap();
        std::fs::write(group.join("Library/Preferences/group.plist"), b"gprefs-v1").unwrap();
        std::fs::write(group.join("shared.db"), b"db-v1").unwrap();
        std::fs::write(group.join(META), b"group-meta-v1").unwrap();
        symlink(&outside_dir, group.join("root_escape_link")).unwrap();

        write_fake_container_xcrun(
            &bin_dir,
            &data,
            &format!("{GROUP}\\t{}\\n", group.display()),
        );
        let simctl = Simctl::with_env(SimctlEnv {
            env_path: Some(OsString::from(bin_dir.as_os_str())),
            developer_dir: None,
        });
        let cancel = CancellationToken::new();
        let bundle = "dev.deja.ios.checkout";
        let snap = root.join("checkpoints/one");

        simctl
            .snapshot_app_state_cancellable(TEST_UDID, bundle, &snap, &cancel)
            .await
            .expect("snapshot app state");
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&snap).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "the snapshot root must be owner-only");
        }

        // Layout: data subdirs + group children without the metadata plist.
        assert_eq!(
            std::fs::read(snap.join("data/Documents/user.txt")).unwrap(),
            b"v1"
        );
        assert_eq!(
            std::fs::read(snap.join("data/Library/Preferences/app.plist")).unwrap(),
            b"prefs-v1"
        );
        assert_eq!(
            std::fs::read(snap.join("data/tmp/scratch")).unwrap(),
            b"tmp-v1"
        );
        assert!(!snap.join("data").join(META).exists());
        let snap_group = snap.join("groups").join(GROUP);
        assert_eq!(
            std::fs::read(snap_group.join("shared.db")).unwrap(),
            b"db-v1"
        );
        assert_eq!(
            std::fs::read(snap_group.join("Library/Preferences/group.plist")).unwrap(),
            b"gprefs-v1"
        );
        assert!(std::fs::symlink_metadata(snap_group.join(META)).is_err());
        let snap_root_link = snap_group.join("root_escape_link");
        assert!(
            std::fs::symlink_metadata(&snap_root_link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read_link(&snap_root_link).unwrap(), outside_dir);
        // Symlinks are copied as links, never followed.
        let snap_link = snap.join("data/Documents/escape_link");
        assert!(
            std::fs::symlink_metadata(&snap_link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read_link(&snap_link).unwrap(), outside_dir);

        // Existing or relative destinations are refused.
        assert!(matches!(
            simctl
                .snapshot_app_state_cancellable(TEST_UDID, bundle, &snap, &cancel)
                .await,
            Err(IosDriverError::InvalidPath(_))
        ));
        assert!(matches!(
            simctl
                .snapshot_app_state_cancellable(
                    TEST_UDID,
                    bundle,
                    std::path::Path::new("rel/ckpt"),
                    &cancel
                )
                .await,
            Err(IosDriverError::InvalidPath(_))
        ));

        // Mutate the live app state after the snapshot.
        std::fs::write(data.join("Documents/user.txt"), b"v2").unwrap();
        std::fs::write(data.join("Documents/added.txt"), b"new").unwrap();
        std::fs::remove_dir_all(data.join("Documents/nested")).unwrap();
        std::fs::remove_dir_all(data.join("tmp")).unwrap();
        std::fs::remove_file(group.join("shared.db")).unwrap();
        std::fs::write(group.join("added-shared"), b"new").unwrap();
        std::fs::write(group.join(META), b"group-meta-v2").unwrap();

        simctl
            .restore_app_state_cancellable(TEST_UDID, bundle, &snap, &cancel)
            .await
            .expect("restore app state");

        assert_eq!(
            std::fs::read(data.join("Documents/user.txt")).unwrap(),
            b"v1"
        );
        assert_eq!(
            std::fs::read(data.join("Documents/nested/deep.txt")).unwrap(),
            b"deep-v1"
        );
        assert!(!data.join("Documents/added.txt").exists());
        assert!(
            !data.join("Documents/Documents").exists(),
            "restore must not nest"
        );
        assert_eq!(
            std::fs::read(data.join("Library/Preferences/app.plist")).unwrap(),
            b"prefs-v1"
        );
        assert!(
            !data.join("Library/Library").exists(),
            "restore must not nest"
        );
        assert_eq!(std::fs::read(data.join("tmp/scratch")).unwrap(), b"tmp-v1");
        assert_eq!(std::fs::read(data.join(META)).unwrap(), b"data-meta");
        let restored_link = data.join("Documents/escape_link");
        assert!(
            std::fs::symlink_metadata(&restored_link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read_link(&restored_link).unwrap(), outside_dir);

        assert_eq!(std::fs::read(group.join("shared.db")).unwrap(), b"db-v1");
        assert_eq!(
            std::fs::read(group.join("Library/Preferences/group.plist")).unwrap(),
            b"gprefs-v1"
        );
        assert!(
            !group.join("Library/Library").exists(),
            "restore must not nest"
        );
        assert!(!group.join("added-shared").exists());
        let restored_root_link = group.join("root_escape_link");
        assert!(
            std::fs::symlink_metadata(&restored_root_link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            std::fs::read_link(&restored_root_link).unwrap(),
            outside_dir
        );
        assert_eq!(
            std::fs::read(group.join(META)).unwrap(),
            b"group-meta-v2",
            "restore must preserve the live container metadata plist"
        );
        assert_eq!(
            std::fs::read(outside_dir.join("secret.txt")).unwrap(),
            b"outside"
        );
        assert_eq!(std::fs::read_dir(&outside_dir).unwrap().count(), 1);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn restore_refuses_snapshot_group_missing_from_app_without_wiping() {
        use super::{Simctl, SimctlEnv};
        use crate::error::IosDriverError;
        use std::ffi::OsString;
        use tokio_util::sync::CancellationToken;

        let root = unique_temp_dir("checkpoint-missing-group");
        let bin_dir = root.join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let devices = root.join("CoreSimulator/Devices").join(TEST_UDID);
        let data =
            devices.join("data/Containers/Data/Application/11111111-2222-3333-4444-555555555555");
        let group =
            devices.join("data/Containers/Shared/AppGroup/66666666-2222-3333-4444-555555555555");
        std::fs::create_dir_all(data.join("Documents")).unwrap();
        std::fs::write(data.join("Documents/live.txt"), b"live").unwrap();
        std::fs::create_dir_all(&group).unwrap();
        std::fs::write(group.join("live-shared"), b"live").unwrap();

        // Snapshot captured a group the reinstalled app no longer has.
        let snap = root.join("snap");
        std::fs::create_dir_all(snap.join("data/Documents")).unwrap();
        std::fs::write(snap.join("data/Documents/live.txt"), b"old").unwrap();
        std::fs::create_dir_all(snap.join("groups/group.dev.deja.gone")).unwrap();
        std::fs::write(snap.join("groups/group.dev.deja.gone/f"), b"old").unwrap();

        write_fake_container_xcrun(
            &bin_dir,
            &data,
            &format!("group.dev.deja.current\\t{}\\n", group.display()),
        );
        let simctl = Simctl::with_env(SimctlEnv {
            env_path: Some(OsString::from(bin_dir.as_os_str())),
            developer_dir: None,
        });
        let cancel = CancellationToken::new();
        let err = simctl
            .restore_app_state_cancellable(TEST_UDID, "dev.deja.ios.checkout", &snap, &cancel)
            .await
            .expect_err("missing snapshot group must fail");
        assert!(
            matches!(&err, IosDriverError::InvalidPath(msg) if msg.contains("group.dev.deja.gone")),
            "unexpected error: {err:?}"
        );
        // Validation happens before the wipe: live state is untouched.
        assert_eq!(
            std::fs::read(data.join("Documents/live.txt")).unwrap(),
            b"live"
        );
        assert_eq!(std::fs::read(group.join("live-shared")).unwrap(), b"live");

        // A relative or symlinked source is refused before any wipe as well.
        assert!(
            simctl
                .restore_app_state_cancellable(
                    TEST_UDID,
                    "dev.deja.ios.checkout",
                    std::path::Path::new("rel/snap"),
                    &cancel
                )
                .await
                .is_err()
        );
        let snap_link = root.join("snap-link");
        std::os::unix::fs::symlink(&snap, &snap_link).unwrap();
        assert!(
            simctl
                .restore_app_state_cancellable(
                    TEST_UDID,
                    "dev.deja.ios.checkout",
                    &snap_link,
                    &cancel
                )
                .await
                .is_err()
        );
        assert_eq!(
            std::fs::read(data.join("Documents/live.txt")).unwrap(),
            b"live"
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
