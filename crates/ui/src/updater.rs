//! Zero-dependency native Windows (`WinHttp`) auto-update checker & `.msi` installer launcher
//! backed by GitHub Releases (`aliumutidiz/frame-rust`).

use std::ffi::c_void;
use std::fs;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use windows::Win32::Networking::WinHttp::{
    WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_FLAG_SECURE, WINHTTP_OPTION_REDIRECT_POLICY,
    WINHTTP_OPTION_REDIRECT_POLICY_DISALLOW_HTTPS_TO_HTTP, WINHTTP_QUERY_CONTENT_LENGTH,
    WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE, WinHttpAddRequestHeaders,
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable,
    WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest,
    WinHttpSetOption,
};
use windows::core::PCWSTR;

/// GitHub repository queried for official releases.
pub const GITHUB_REPO_OWNER: &str = "aliumutidiz";
/// GitHub repository name queried for official releases.
pub const GITHUB_REPO_NAME: &str = "frame-rust";
/// Current compiled application version (`Cargo.toml`).
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Result of checking GitHub Releases for a newer version.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateCheckResult {
    /// Currently running application version (e.g. `"1.0.0"`).
    pub current_version: String,
    /// Latest release tag reported by GitHub (e.g. `"v1.1.0"`).
    pub latest_version: Option<String>,
    /// True strictly when `latest_version > current_version`.
    pub update_available: bool,
    /// Direct download URL for the preferred `.msi` installer (if attached to the release).
    pub msi_url: Option<String>,
    /// Suggested filename for the `.msi` installer.
    pub msi_name: Option<String>,
    /// Reported `.msi` asset size in bytes (from GitHub Releases metadata), if available.
    pub msi_size_bytes: Option<u64>,
    /// Expected lowercase SHA-256 hex digest for the `.msi` asset (from GitHub `digest`), if present.
    pub msi_sha256: Option<String>,
    /// Direct download URL for `SHA256SUMS.txt` attached to the release, if present.
    pub sha256_sums_url: Option<String>,
    /// GitHub Release HTML page URL.
    pub release_url: Option<String>,
    /// Short human-readable summary of release notes.
    pub release_notes: String,
    /// Non-empty when the network check failed.
    pub error: Option<String>,
}

/// Live streaming download/install progress event pushed to the Update Modal UI.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateDownloadProgress {
    /// `"connecting"` | `"downloading"` | `"verifying"` | `"launching"` | `"error"`
    pub stage: String,
    /// Progress percentage (`0..=100`).
    pub percent: u8,
    /// Bytes downloaded so far.
    pub downloaded_bytes: u64,
    /// Total expected bytes (`0` if server omitted `Content-Length`).
    pub total_bytes: u64,
    /// Human-readable status text.
    pub message: String,
}

#[derive(Debug, Deserialize)]
struct GithubRelease {
    tag_name: String,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    assets: Vec<GithubAsset>,
}

#[derive(Debug, Deserialize)]
struct GithubAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    digest: Option<String>,
}

/// Parsed SemVer core + pre-release flag (`major.minor.patch[-pre]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SemVer {
    /// Major version component.
    pub major: u32,
    /// Minor version component.
    pub minor: u32,
    /// Patch version component.
    pub patch: u32,
    /// True if a `-alpha`/`-beta`/`-rc` suffix was present.
    pub is_prerelease: bool,
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.major, self.minor, self.patch, !self.is_prerelease).cmp(&(
            other.major,
            other.minor,
            other.patch,
            !other.is_prerelease,
        ))
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Parses a SemVer string such as `"v1.0.0"`, `"0.2.1-beta"`, or `"1.2.3"`.
#[must_use]
pub fn parse_semver(raw: &str) -> Option<SemVer> {
    let trimmed = raw.trim().trim_start_matches(['v', 'V']);
    let (core, is_prerelease) = match trimmed.split_once('-') {
        Some((c, _)) => (c, true),
        None => (trimmed, false),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts.next()?.parse::<u32>().ok()?;
    let patch = parts.next().unwrap_or("0").parse::<u32>().ok()?;
    Some(SemVer {
        major,
        minor,
        patch,
        is_prerelease,
    })
}

/// Queries GitHub Releases API for the latest official `frame-rust` release.
#[must_use]
pub fn check_for_updates() -> UpdateCheckResult {
    let path = format!("/repos/{GITHUB_REPO_OWNER}/{GITHUB_REPO_NAME}/releases/latest");
    match winhttp_https_get_bytes("api.github.com", &path, true) {
        Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            parse_github_release_json(&text, CURRENT_VERSION)
        }
        Err(err) => UpdateCheckResult {
            current_version: CURRENT_VERSION.to_string(),
            latest_version: None,
            update_available: false,
            msi_url: None,
            msi_name: None,
            msi_size_bytes: None,
            msi_sha256: None,
            sha256_sums_url: None,
            release_url: Some(format!(
                "https://github.com/{GITHUB_REPO_OWNER}/{GITHUB_REPO_NAME}/releases"
            )),
            release_notes: String::new(),
            error: Some(err),
        },
    }
}

/// Parses a GitHub Releases API JSON payload and compares it against `current_version`.
#[must_use]
pub fn parse_github_release_json(json: &str, current_version: &str) -> UpdateCheckResult {
    let parsed: GithubRelease = match serde_json::from_str(json) {
        Ok(r) => r,
        Err(err) => {
            return UpdateCheckResult {
                current_version: current_version.to_string(),
                latest_version: None,
                update_available: false,
                msi_url: None,
                msi_name: None,
                msi_size_bytes: None,
                msi_sha256: None,
                sha256_sums_url: None,
                release_url: Some(format!(
                    "https://github.com/{GITHUB_REPO_OWNER}/{GITHUB_REPO_NAME}/releases"
                )),
                release_notes: String::new(),
                error: Some(format!("failed to parse GitHub release metadata: {err}")),
            };
        }
    };

    if parsed.draft {
        return UpdateCheckResult {
            current_version: current_version.to_string(),
            latest_version: None,
            update_available: false,
            msi_url: None,
            msi_name: None,
            msi_size_bytes: None,
            msi_sha256: None,
            sha256_sums_url: None,
            release_url: Some(parsed.html_url),
            release_notes: String::new(),
            error: None,
        };
    }

    let current_sv = parse_semver(current_version);
    let latest_sv = parse_semver(&parsed.tag_name).map(|mut sv| {
        if parsed.prerelease {
            sv.is_prerelease = true;
        }
        sv
    });
    let update_available = match (current_sv, latest_sv) {
        (Some(cur), Some(lat)) => lat > cur,
        _ => false,
    };

    let msi_asset = parsed
        .assets
        .iter()
        .find(|a| a.name.to_ascii_lowercase().ends_with(".msi"));
    let sha256_sums_asset = parsed
        .assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case("SHA256SUMS.txt"));
    let msi_sha256 = msi_asset
        .and_then(|a| a.digest.as_deref())
        .and_then(parse_github_sha256_digest);

    let summary_notes: String = parsed
        .body
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .take(8)
        .collect::<Vec<_>>()
        .join("\n");

    UpdateCheckResult {
        current_version: current_version.to_string(),
        latest_version: Some(parsed.tag_name),
        update_available,
        msi_url: msi_asset.map(|a| a.browser_download_url.clone()),
        msi_name: msi_asset.map(|a| a.name.clone()),
        msi_size_bytes: msi_asset.and_then(|a| (a.size > 0).then_some(a.size)),
        msi_sha256,
        sha256_sums_url: sha256_sums_asset.map(|a| a.browser_download_url.clone()),
        release_url: if parsed.html_url.is_empty() {
            Some(format!(
                "https://github.com/{GITHUB_REPO_OWNER}/{GITHUB_REPO_NAME}/releases"
            ))
        } else {
            Some(parsed.html_url)
        },
        release_notes: summary_notes,
        error: None,
    }
}

/// Extracts a lowercase 64-character SHA-256 hex digest from GitHub's asset `digest` field
/// (formatted as `"sha256:<64 hex chars>"`).
fn parse_github_sha256_digest(raw: &str) -> Option<String> {
    let hex = raw.trim().strip_prefix("sha256:")?.trim();
    if hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(hex.to_ascii_lowercase())
    } else {
        None
    }
}

/// Parses a `SHA256SUMS.txt` file (handling UTF-8 BOM, spaces, or `*` binary marker)
/// and returns the expected lowercase SHA-256 hex digest for `asset_name`.
#[must_use]
pub fn parse_sha256sums_for_asset(sums_text: &str, asset_name: &str) -> Option<String> {
    let cleaned = sums_text.trim_start_matches('\u{feff}');
    for line in cleaned.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(hash) = parts.next() else {
            continue;
        };
        let Some(name_raw) = parts.next() else {
            continue;
        };
        let name = name_raw.trim_start_matches('*');
        if hash.len() == 64
            && hash.bytes().all(|b| b.is_ascii_hexdigit())
            && name.eq_ignore_ascii_case(asset_name)
        {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

/// Downloads a verified `.msi` installer from GitHub Releases into a per-run staging directory
/// without launching it yet (so the caller can shut down all running executables cleanly first).
///
/// Strictly requires a matching SHA-256 digest from either `expected_sha256` (GitHub asset
/// `digest`) or the release's `SHA256SUMS.txt` (`sha256_sums_url`); otherwise refuses installation.
pub fn download_msi_with_progress<F>(
    msi_url: &str,
    msi_name: Option<&str>,
    expected_size_bytes: Option<u64>,
    expected_sha256: Option<&str>,
    sha256_sums_url: Option<&str>,
    mut on_progress: F,
) -> Result<PathBuf, String>
where
    F: FnMut(UpdateDownloadProgress),
{
    let expected_total = expected_size_bytes.unwrap_or(0);
    on_progress(UpdateDownloadProgress {
        stage: "connecting".to_string(),
        percent: 0,
        downloaded_bytes: 0,
        total_bytes: expected_total,
        message: "Connecting to GitHub Releases…".to_string(),
    });

    let (host, path) = match parse_trusted_github_https_url(msi_url) {
        Ok(v) => v,
        Err(err) => {
            on_progress(UpdateDownloadProgress {
                stage: "error".to_string(),
                percent: 0,
                downloaded_bytes: 0,
                total_bytes: expected_total,
                message: err.clone(),
            });
            return Err(err);
        }
    };

    let safe_name = msi_name
        .and_then(|n| Path::new(n).file_name().and_then(|f| f.to_str()))
        .filter(|n| n.to_ascii_lowercase().ends_with(".msi"))
        .unwrap_or("frame-rust-update.msi");

    // Resolve expected SHA-256 digest from release metadata or `SHA256SUMS.txt`.
    let resolved_expected_sha256 = if let Some(d) = expected_sha256
        .map(str::trim)
        .filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        d.to_ascii_lowercase()
    } else if let Some(sums_url) = sha256_sums_url {
        let (shost, spath) = parse_trusted_github_https_url(sums_url).inspect_err(|err| {
            on_progress(UpdateDownloadProgress {
                stage: "error".to_string(),
                percent: 0,
                downloaded_bytes: 0,
                total_bytes: expected_total,
                message: err.clone(),
            });
        })?;
        let sums_bytes = winhttp_https_get_bytes(&shost, &spath, false).map_err(|err| {
            let msg = format!("failed to fetch SHA256SUMS.txt: {err}");
            on_progress(UpdateDownloadProgress {
                stage: "error".to_string(),
                percent: 0,
                downloaded_bytes: 0,
                total_bytes: expected_total,
                message: msg.clone(),
            });
            msg
        })?;
        let sums_text = String::from_utf8_lossy(&sums_bytes);
        parse_sha256sums_for_asset(&sums_text, safe_name).ok_or_else(|| {
            let msg = format!("SHA256SUMS.txt does not contain a valid digest for `{safe_name}`");
            on_progress(UpdateDownloadProgress {
                stage: "error".to_string(),
                percent: 0,
                downloaded_bytes: 0,
                total_bytes: expected_total,
                message: msg.clone(),
            });
            msg
        })?
    } else {
        let msg =
            "refusing update install: release lacks SHA-256 digest or SHA256SUMS.txt".to_string();
        on_progress(UpdateDownloadProgress {
            stage: "error".to_string(),
            percent: 0,
            downloaded_bytes: 0,
            total_bytes: expected_total,
            message: msg.clone(),
        });
        return Err(msg);
    };

    let mut last_emit = Instant::now() - Duration::from_secs(1);
    let mut last_pct: u8 = 255;
    let bytes = match winhttp_https_get_bytes_streaming(
        &host,
        &path,
        false,
        expected_total,
        |downloaded, total| {
            let pct = downloaded
                .saturating_mul(95)
                .checked_div(total)
                .map_or(0, |v| v.min(95) as u8);
            if pct != last_pct || last_emit.elapsed() >= Duration::from_millis(60) {
                last_pct = pct;
                last_emit = Instant::now();
                on_progress(UpdateDownloadProgress {
                    stage: "downloading".to_string(),
                    percent: pct.max(1),
                    downloaded_bytes: downloaded,
                    total_bytes: total,
                    message: "Downloading Windows installer…".to_string(),
                });
            }
        },
    ) {
        Ok(b) => b,
        Err(err) => {
            on_progress(UpdateDownloadProgress {
                stage: "error".to_string(),
                percent: 0,
                downloaded_bytes: 0,
                total_bytes: expected_total,
                message: err.clone(),
            });
            return Err(err);
        }
    };

    let final_total = bytes.len() as u64;
    on_progress(UpdateDownloadProgress {
        stage: "verifying".to_string(),
        percent: 97,
        downloaded_bytes: final_total,
        total_bytes: final_total,
        message: "Verifying Windows Installer package & SHA-256…".to_string(),
    });

    // Verify Windows Installer OLE Compound File magic (`D0 CF 11 E0 A1 B1 1A E1`).
    if bytes.len() < 8 || bytes[..8] != [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1] {
        let err = "downloaded update file is not a valid Windows .msi installer".to_string();
        on_progress(UpdateDownloadProgress {
            stage: "error".to_string(),
            percent: 0,
            downloaded_bytes: final_total,
            total_bytes: final_total,
            message: err.clone(),
        });
        return Err(err);
    }

    let actual_sha256 = sha256_hex(&bytes);
    if !constant_time_eq(
        actual_sha256.as_bytes(),
        resolved_expected_sha256.as_bytes(),
    ) {
        let err = format!(
            "SHA-256 verification failed for `{safe_name}` (expected {resolved_expected_sha256}, got {actual_sha256})"
        );
        on_progress(UpdateDownloadProgress {
            stage: "error".to_string(),
            percent: 0,
            downloaded_bytes: final_total,
            total_bytes: final_total,
            message: err.clone(),
        });
        return Err(err);
    }

    let dir = update_staging_dir();
    fs::create_dir_all(&dir)
        .map_err(|e| format!("failed to create update dir `{}`: {e}", dir.display()))?;
    let dest = dir.join(safe_name);
    let tmp_dest = dir.join(format!("{safe_name}.tmp.{}", std::process::id()));
    fs::write(&tmp_dest, &bytes)
        .map_err(|e| format!("failed to save installer `{}`: {e}", tmp_dest.display()))?;
    let _ = fs::remove_file(&dest);
    fs::rename(&tmp_dest, &dest)
        .map_err(|e| format!("failed to finalize installer `{}`: {e}", dest.display()))?;
    let _ = fs::write(
        dir.join(format!("{safe_name}.sha256")),
        &resolved_expected_sha256,
    );

    on_progress(UpdateDownloadProgress {
        stage: "launching".to_string(),
        percent: 100,
        downloaded_bytes: final_total,
        total_bytes: final_total,
        message: "Closing frame-rust to install update…".to_string(),
    });

    Ok(dest)
}

/// Returns a per-user, per-process staging directory for update downloads under
/// `%LOCALAPPDATA%\frame-rust\updates\run-<pid>` (falling back to `%TEMP%` if unset).
fn update_staging_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .map(|p| p.join("frame-rust").join("updates"))
        .unwrap_or_else(|| std::env::temp_dir().join("frame-rust-updates"));
    base.join(format!("run-{}", std::process::id()))
}

/// PowerShell helper script run detached (`CREATE_NO_WINDOW`) after `frame-rust.exe` tears down
/// its workers, tray, and mutex. Waits for `FRAME_UPDATE_PID` and any remaining `frame-tools`
/// processes to exit so zero files are locked, runs `msiexec.exe /i <msi> /passive /norestart`,
/// and automatically relaunches the upgraded `frame-rust.exe`.
const DETACHED_MSI_UPDATER_PS1: &str = r#"$ErrorActionPreference = 'SilentlyContinue'
$waitPid = 0
[void][int]::TryParse($env:FRAME_UPDATE_PID, [ref]$waitPid)
$msiPath = $env:FRAME_UPDATE_MSI
$currentExe = $env:FRAME_UPDATE_EXE
$defaultExe = $env:FRAME_UPDATE_DEFAULT_EXE
$logPath = $env:FRAME_UPDATE_LOG

function Write-Log([string]$msg) {
  if ($logPath) {
    $ts = (Get-Date).ToString('yyyy-MM-dd HH:mm:ss')
    Add-Content -Path $logPath -Value "[$ts] $msg" -Encoding UTF8
  }
}

Write-Log "Updater started (waitPid=$waitPid, msi=$msiPath)"

# 1. Wait for frame-rust.exe (waitPid) to exit cleanly (up to 15s) so file locks release.
if ($waitPid -gt 0) {
  for ($i = 0; $i -lt 150; $i++) {
    $proc = Get-Process -Id $waitPid -ErrorAction SilentlyContinue
    if (-not $proc) { break }
    Start-Sleep -Milliseconds 100
  }
}

# 2. Ensure any leftover frame-tools.exe worker has exited before msiexec touches bin/.
for ($i = 0; $i -lt 40; $i++) {
  $workers = Get-Process -Name 'frame-tools' -ErrorAction SilentlyContinue
  if (-not $workers) { break }
  if ($i -eq 15) {
    foreach ($w in $workers) { Stop-Process -Id $w.Id -Force -ErrorAction SilentlyContinue }
  }
  Start-Sleep -Milliseconds 100
}
Start-Sleep -Milliseconds 300

# 3. Verify SHA-256 again right before running msiexec (reduces local TOCTOU risk).
$expectedSha256 = $env:FRAME_UPDATE_SHA256
$exitCode = -1
if ($msiPath -and (Test-Path -LiteralPath $msiPath -PathType Leaf)) {
  try {
    if (-not $expectedSha256) {
      Write-Log "Refusing MSI install: missing expected SHA-256"
      exit 1
    }
    $actualSha256 = (Get-FileHash -LiteralPath $msiPath -Algorithm SHA256).Hash.ToLower()
    if ($actualSha256 -ne $expectedSha256.ToLower()) {
      Write-Log "Refusing MSI install: SHA-256 mismatch (expected $expectedSha256, got $actualSha256)"
      Remove-Item -LiteralPath $msiPath -Force -ErrorAction SilentlyContinue
      exit 1
    }
    $quotedMsi = '"' + $msiPath.Replace('"', '""') + '"'
    $msiArgs = @('/i', $quotedMsi, '/passive', '/norestart')
    if ($env:FRAME_UPDATE_MSI_LOG) {
      $quotedLog = '"' + $env:FRAME_UPDATE_MSI_LOG.Replace('"', '""') + '"'
      $msiArgs += @('/l*v', $quotedLog)
    }
    Write-Log "Launching msiexec.exe $($msiArgs -join ' ')"
    $p = Start-Process -FilePath 'msiexec.exe' -ArgumentList $msiArgs -Wait -PassThru
    if ($p) { $exitCode = $p.ExitCode }
    Write-Log "msiexec exited with code $exitCode"
    if ($exitCode -eq 0) {
      Remove-Item -LiteralPath $msiPath -Force -ErrorAction SilentlyContinue
    }
  } catch {
    Write-Log "msiexec failed: $_"
  }
} else {
  Write-Log "MSI path missing or not found: $msiPath"
}

# 4. Relaunch the upgraded frame-rust.exe automatically.
$targetExe = $null
if ($defaultExe -and (Test-Path -LiteralPath $defaultExe)) {
  $targetExe = $defaultExe
} elseif ($currentExe -and (Test-Path -LiteralPath $currentExe)) {
  $targetExe = $currentExe
}
if ($targetExe) {
  Write-Log "Relaunching $targetExe"
  Start-Process -FilePath $targetExe -WorkingDirectory (Split-Path -Parent $targetExe)
}
"#;

/// Win32 creation flags for the detached windowless updater helper.
///
/// IMPORTANT: Never combine `CREATE_NO_WINDOW` (0x0800_0000) with `DETACHED_PROCESS` (0x0000_0008):
/// `CreateProcessW` rejects that combination with `ERROR_INVALID_PARAMETER` (87).
#[cfg(windows)]
const UPDATER_CREATION_FLAGS: u32 = 0x0800_0000 | 0x0000_0200; // CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP

fn resolve_powershell_exe() -> PathBuf {
    if let Some(sys_root) = std::env::var_os("SystemRoot") {
        let full = PathBuf::from(sys_root)
            .join("System32")
            .join("WindowsPowerShell")
            .join("v1.0")
            .join("powershell.exe");
        if full.is_file() {
            return full;
        }
    }
    PathBuf::from("powershell.exe")
}

/// Spawns a detached, windowless updater helper that waits for `wait_pid` (`frame-rust.exe`)
/// and any `frame-tools.exe` workers to exit, runs `msiexec.exe /i <msi> /passive /norestart`,
/// and automatically relaunches the upgraded `frame-rust.exe`.
///
/// Must be called ONLY right before `frame-rust.exe` terminates (after stopping workers,
/// closing UI/tray, and dropping the single-instance mutex).
pub fn launch_detached_msi_upgrade(
    msi_path: &Path,
    wait_pid: u32,
    relaunch_exe: Option<&Path>,
) -> Result<(), String> {
    let canonical_msi = fs::canonicalize(msi_path).map_err(|e| {
        format!(
            "failed to canonicalize MSI path `{}`: {e}",
            msi_path.display()
        )
    })?;
    let meta = fs::symlink_metadata(&canonical_msi)
        .map_err(|e| format!("failed to inspect MSI `{}`: {e}", canonical_msi.display()))?;
    if !meta.is_file() || meta.file_type().is_symlink() {
        return Err("refusing non-regular MSI installer file".to_string());
    }
    let msi_ext_ok = canonical_msi
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("msi"));
    if !msi_ext_ok {
        return Err("refusing installer path without .msi extension".to_string());
    }
    let msi_for_ps = strip_extended_length_prefix(&canonical_msi);

    let dir = canonical_msi
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(update_staging_dir);
    let sidecar_name = canonical_msi
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| "invalid MSI filename".to_string())?;
    let expected_sha256 = fs::read_to_string(dir.join(format!("{sidecar_name}.sha256")))
        .map_err(|_| "missing verified SHA-256 sidecar for update installer".to_string())?
        .trim()
        .to_ascii_lowercase();
    if expected_sha256.len() != 64 || !expected_sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("invalid SHA-256 sidecar for update installer".to_string());
    }

    fs::create_dir_all(&dir)
        .map_err(|e| format!("failed to prepare updater dir `{}`: {e}", dir.display()))?;
    let script_path = dir.join(format!("apply-update-{}.ps1", std::process::id()));
    let _ = fs::remove_file(&script_path);
    {
        use std::io::Write;
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&script_path)
            .map_err(|e| format!("failed to create updater script: {e}"))?;
        f.write_all(DETACHED_MSI_UPDATER_PS1.as_bytes())
            .map_err(|e| format!("failed to write updater script: {e}"))?;
    }

    let default_exe = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .map(|base| {
            base.join("Programs")
                .join("frame-rust")
                .join("frame-rust.exe")
        });
    let logs_dir = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .map(|base| base.join("frame-rust").join("logs"));
    if let Some(ref ld) = logs_dir {
        let _ = fs::create_dir_all(ld);
    }
    let log_path = logs_dir.as_ref().map(|d| d.join("update.log"));
    let msi_log_path = logs_dir.as_ref().map(|d| d.join("msi-upgrade.log"));

    let mut cmd = Command::new(resolve_powershell_exe());
    cmd.args([
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-WindowStyle",
        "Hidden",
        "-File",
    ])
    .arg(strip_extended_length_prefix(&script_path))
    .stdin(std::process::Stdio::null())
    .stdout(std::process::Stdio::null())
    .stderr(std::process::Stdio::null())
    .env("FRAME_UPDATE_PID", wait_pid.to_string())
    .env("FRAME_UPDATE_MSI", msi_for_ps)
    .env("FRAME_UPDATE_SHA256", expected_sha256);
    if let Some(exe) = relaunch_exe {
        cmd.env("FRAME_UPDATE_EXE", exe);
    }
    if let Some(def_exe) = default_exe {
        cmd.env("FRAME_UPDATE_DEFAULT_EXE", def_exe);
    }
    if let Some(lp) = log_path {
        cmd.env("FRAME_UPDATE_LOG", lp);
    }
    if let Some(mlp) = msi_log_path {
        cmd.env("FRAME_UPDATE_MSI_LOG", mlp);
    }
    #[cfg(windows)]
    {
        cmd.creation_flags(UPDATER_CREATION_FLAGS);
    }

    cmd.spawn()
        .map_err(|e| format!("failed to launch detached updater: {e}"))?;
    Ok(())
}

fn strip_extended_length_prefix(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

fn parse_trusted_github_https_url(url: &str) -> Result<(String, String), String> {
    let rest = url
        .trim()
        .strip_prefix("https://")
        .ok_or_else(|| "update URL must use HTTPS".to_string())?;
    if rest.contains(['\\', ' ', '\r', '\n', '\0']) {
        return Err("invalid characters in update URL".to_string());
    }
    let (host, path) = rest
        .split_once('/')
        .ok_or_else(|| "invalid update URL".to_string())?;
    if host.contains('@') || host.contains(':') || host.is_empty() {
        return Err(format!("invalid update host `{host}`"));
    }
    if path.contains("..") {
        return Err("invalid traversal sequence in update URL".to_string());
    }
    let host_lc = host.to_ascii_lowercase();
    let full_path = format!("/{path}");
    let allowed = match host_lc.as_str() {
        "github.com" => {
            let expected_prefix = format!(
                "/{}/{}/releases/download/",
                GITHUB_REPO_OWNER.to_ascii_lowercase(),
                GITHUB_REPO_NAME.to_ascii_lowercase()
            );
            full_path.to_ascii_lowercase().starts_with(&expected_prefix)
        }
        "objects.githubusercontent.com" | "release-assets.githubusercontent.com" => true,
        _ => false,
    };
    if !allowed {
        return Err(format!("refusing untrusted update URL `{url}`"));
    }
    Ok((host.to_string(), full_path))
}

struct OwnedWinHttp(*mut c_void);

impl OwnedWinHttp {
    fn new(ptr: *mut c_void) -> Option<Self> {
        if ptr.is_null() { None } else { Some(Self(ptr)) }
    }
}

impl Drop for OwnedWinHttp {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: Valid WinHTTP handle closed once on drop.
            unsafe {
                let _ = WinHttpCloseHandle(self.0);
            }
        }
    }
}

fn encode_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn winhttp_https_get_bytes(host: &str, path: &str, github_api: bool) -> Result<Vec<u8>, String> {
    winhttp_https_get_bytes_streaming(host, path, github_api, 0, |_, _| {})
}

fn winhttp_https_get_bytes_streaming<F>(
    host: &str,
    path: &str,
    github_api: bool,
    fallback_total: u64,
    mut on_chunk: F,
) -> Result<Vec<u8>, String>
where
    F: FnMut(u64, u64),
{
    let ua = encode_wide(concat!(
        "frame-rust/",
        env!("CARGO_PKG_VERSION"),
        " (Windows NT 10.0; Win64; x64)"
    ));
    let host_w = encode_wide(host);
    let verb_w = encode_wide("GET");
    let path_w = encode_wide(path);

    // SAFETY: Standard WinHTTP session -> connection -> HTTPS request wrapped in RAII handles.
    let session = OwnedWinHttp::new(unsafe {
        WinHttpOpen(
            PCWSTR::from_raw(ua.as_ptr()),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        )
    })
    .ok_or_else(|| "WinHttpOpen failed".to_string())?;

    // SAFETY: Valid WinHTTP session handle and NUL-terminated UTF-16 host string.
    let connect = OwnedWinHttp::new(unsafe {
        WinHttpConnect(session.0, PCWSTR::from_raw(host_w.as_ptr()), 443, 0)
    })
    .ok_or_else(|| format!("WinHttpConnect({host}) failed"))?;

    // SAFETY: Valid WinHTTP connection handle; HTTPS flag enabled.
    let request = OwnedWinHttp::new(unsafe {
        WinHttpOpenRequest(
            connect.0,
            PCWSTR::from_raw(verb_w.as_ptr()),
            PCWSTR::from_raw(path_w.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        )
    })
    .ok_or_else(|| "WinHttpOpenRequest failed".to_string())?;

    // Follow GitHub release CDN redirects while strictly blocking HTTPS->HTTP downgrades.
    let policy_bytes = WINHTTP_OPTION_REDIRECT_POLICY_DISALLOW_HTTPS_TO_HTTP.to_le_bytes();
    // SAFETY: `policy_bytes` is a valid 4-byte `u32` matching `WINHTTP_OPTION_REDIRECT_POLICY`.
    unsafe {
        let _ = WinHttpSetOption(
            Some(request.0),
            WINHTTP_OPTION_REDIRECT_POLICY,
            Some(&policy_bytes),
        );
    }

    if github_api {
        let hdr = encode_wide("Accept: application/vnd.github+json\r\n");
        // SAFETY: Valid WinHTTP request handle and UTF-16 header slice.
        unsafe {
            let _ = WinHttpAddRequestHeaders(request.0, &hdr[..hdr.len() - 1], 0);
        }
    }

    // SAFETY: Sends prepared HTTPS GET request and awaits response headers.
    unsafe {
        WinHttpSendRequest(request.0, None, None, 0, 0, 0)
            .map_err(|e| format!("HTTPS request failed: {e}"))?;
        WinHttpReceiveResponse(request.0, std::ptr::null_mut())
            .map_err(|e| format!("HTTPS response failed: {e}"))?;
    }

    // Reject non-2xx HTTP status codes cleanly.
    let mut status_code: u32 = 0;
    let mut status_code_size: u32 = std::mem::size_of::<u32>() as u32;
    // SAFETY: `status_code` is a valid 4-byte `u32` buffer matching `WINHTTP_QUERY_FLAG_NUMBER`.
    if unsafe {
        WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some((&mut status_code as *mut u32).cast()),
            &mut status_code_size,
            std::ptr::null_mut(),
        )
    }
    .is_ok()
        && !(200..300).contains(&status_code)
    {
        return Err(format!("{host} returned HTTP {status_code}"));
    }

    // Query server-reported Content-Length for accurate progress percentages.
    let mut content_len: u32 = 0;
    let mut content_len_size: u32 = std::mem::size_of::<u32>() as u32;
    // SAFETY: `content_len` is a valid 4-byte `u32` buffer matching `WINHTTP_QUERY_FLAG_NUMBER`.
    let total_bytes = if unsafe {
        WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_CONTENT_LENGTH | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some((&mut content_len as *mut u32).cast()),
            &mut content_len_size,
            std::ptr::null_mut(),
        )
    }
    .is_ok()
        && content_len > 0
    {
        u64::from(content_len)
    } else {
        fallback_total
    };

    let mut out = if total_bytes > 0 && total_bytes <= 64 * 1024 * 1024 {
        Vec::with_capacity(total_bytes as usize)
    } else {
        Vec::new()
    };
    const MAX_BYTES: usize = 64 * 1024 * 1024;
    const CHUNK_CAP: usize = 32 * 1024;
    let mut chunk = vec![0u8; CHUNK_CAP];
    loop {
        let mut avail: u32 = 0;
        // SAFETY: Valid request handle and writable `avail`.
        unsafe {
            WinHttpQueryDataAvailable(request.0, &mut avail)
                .map_err(|e| format!("WinHttpQueryDataAvailable failed: {e}"))?;
        }
        if avail == 0 {
            break;
        }
        let to_read = (avail as usize).min(CHUNK_CAP);
        if out.len().saturating_add(to_read) > MAX_BYTES {
            return Err("downloaded update exceeded 64 MiB safety limit".to_string());
        }
        let mut read: u32 = 0;
        // SAFETY: Valid buffer slice for `to_read` bytes.
        unsafe {
            WinHttpReadData(
                request.0,
                chunk.as_mut_ptr().cast(),
                to_read as u32,
                &mut read,
            )
            .map_err(|e| format!("WinHttpReadData failed: {e}"))?;
        }
        if read == 0 {
            break;
        }
        out.extend_from_slice(&chunk[..read as usize]);
        on_chunk(out.len() as u64, total_bytes);
    }
    Ok(out)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Minimal zero-dependency FIPS 180-4 SHA-256 returning lowercase hex.
fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a_2f98,
        0x7137_4491,
        0xb5c0_fbcf,
        0xe9b5_dba5,
        0x3956_c25b,
        0x59f1_11f1,
        0x923f_82a4,
        0xab1c_5ed5,
        0xd807_aa98,
        0x1283_5b01,
        0x2431_85be,
        0x550c_7dc3,
        0x72be_5d74,
        0x80de_b1fe,
        0x9bdc_06a7,
        0xc19b_f174,
        0xe49b_69c1,
        0xefbe_4786,
        0x0fc1_9dc6,
        0x240c_a1cc,
        0x2de9_2c6f,
        0x4a74_84aa,
        0x5cb0_a9dc,
        0x76f9_88da,
        0x983e_5152,
        0xa831_c66d,
        0xb003_27c8,
        0xbf59_7fc7,
        0xc6e0_0bf3,
        0xd5a7_9147,
        0x06ca_6351,
        0x1429_2967,
        0x27b7_0a85,
        0x2e1b_2138,
        0x4d2c_6dfc,
        0x5338_0d13,
        0x650a_7354,
        0x766a_0abb,
        0x81c2_c92e,
        0x9272_2c85,
        0xa2bf_e8a1,
        0xa81a_664b,
        0xc24b_8b70,
        0xc76c_51a3,
        0xd192_e819,
        0xd699_0624,
        0xf40e_3585,
        0x106a_a070,
        0x19a4_c116,
        0x1e37_6c08,
        0x2748_774c,
        0x34b0_bcb5,
        0x391c_0cb3,
        0x4ed8_aa4a,
        0x5b9c_ca4f,
        0x682e_6ff3,
        0x748f_82ee,
        0x78a5_636f,
        0x84c8_7814,
        0x8cc7_0208,
        0x90be_fffa,
        0xa450_6ceb,
        0xbef9_a3f7,
        0xc671_78f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0u32; 64];
    for chunk in padded.as_chunks::<64>().0 {
        for (i, slot) in w.iter_mut().take(16).enumerate() {
            let j = i * 4;
            *slot = u32::from_be_bytes([chunk[j], chunk[j + 1], chunk[j + 2], chunk[j + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = String::with_capacity(64);
    for word in h {
        use std::fmt::Write;
        let _ = write!(&mut out, "{word:08x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_ordering_handles_prerelease_and_major_bumps() {
        let beta = parse_semver("v0.2.1-beta").unwrap();
        let stable_same = parse_semver("0.2.1").unwrap();
        let v1 = parse_semver("v1.0.0").unwrap();
        let v1_1 = parse_semver("1.1.0").unwrap();

        assert!(stable_same > beta);
        assert!(v1 > stable_same);
        assert!(v1_1 > v1);
    }

    #[test]
    fn parses_github_release_payload_and_selects_msi_asset() {
        let sample = r###"{
            "tag_name": "v1.1.0",
            "html_url": "https://github.com/aliumutidiz/frame-rust/releases/tag/v1.1.0",
            "body": "## Highlights\n- Faster startup\n- New shaders",
            "prerelease": false,
            "draft": false,
            "assets": [
                {
                    "name": "frame-rust-v1.1.0-win64-portable.zip",
                    "browser_download_url": "https://github.com/aliumutidiz/frame-rust/releases/download/v1.1.0/frame-rust-v1.1.0-win64-portable.zip"
                },
                {
                    "name": "frame-rust-v1.1.0-win64-setup.msi",
                    "browser_download_url": "https://github.com/aliumutidiz/frame-rust/releases/download/v1.1.0/frame-rust-v1.1.0-win64-setup.msi",
                    "size": 6098944
                }
            ]
        }"###;
        let res = parse_github_release_json(sample, "1.0.0");
        assert!(res.update_available);
        assert_eq!(res.latest_version.as_deref(), Some("v1.1.0"));
        assert_eq!(
            res.msi_name.as_deref(),
            Some("frame-rust-v1.1.0-win64-setup.msi")
        );
        assert_eq!(res.msi_size_bytes, Some(6_098_944));
        assert!(res.msi_url.as_deref().unwrap().ends_with(".msi"));

        let up_to_date = parse_github_release_json(sample, "1.1.0");
        assert!(!up_to_date.update_available);
    }

    #[test]
    fn rejects_untrusted_update_hosts() {
        assert!(
            parse_trusted_github_https_url(
                "https://github.com/aliumutidiz/frame-rust/releases/download/v2.3.1/app.msi"
            )
            .is_ok()
        );
        assert!(
            parse_trusted_github_https_url(
                "https://github.com/evil/other-repo/releases/download/v1/a.msi"
            )
            .is_err()
        );
        assert!(
            parse_trusted_github_https_url("https://github.com/aliumutidiz/frame-rust/a.msi")
                .is_err()
        );
        assert!(parse_trusted_github_https_url("https://evil.example.com/a.msi").is_err());
        assert!(
            parse_trusted_github_https_url(
                "http://github.com/aliumutidiz/frame-rust/releases/download/v1/a.msi"
            )
            .is_err()
        );
        assert!(
            parse_trusted_github_https_url(
                "https://github.com/aliumutidiz/frame-rust/releases/download/../a.msi"
            )
            .is_err()
        );
    }

    #[test]
    fn sha256_and_sha256sums_parser_match_standard_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let sums = "\u{feff}ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad  frame-rust-v2.3.1-win64-setup.msi\n";
        assert_eq!(
            parse_sha256sums_for_asset(sums, "frame-rust-v2.3.1-win64-setup.msi").as_deref(),
            Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
        );
        assert!(parse_sha256sums_for_asset(sums, "other.msi").is_none());
    }

    #[test]
    fn detached_updater_script_waits_for_pid_runs_passive_msi_and_relaunches() {
        assert!(DETACHED_MSI_UPDATER_PS1.contains("FRAME_UPDATE_PID"));
        assert!(DETACHED_MSI_UPDATER_PS1.contains("frame-tools"));
        assert!(DETACHED_MSI_UPDATER_PS1.contains("'/passive'"));
        assert!(DETACHED_MSI_UPDATER_PS1.contains("'/norestart'"));
        assert!(DETACHED_MSI_UPDATER_PS1.contains("Start-Process -FilePath $targetExe"));
    }

    #[cfg(windows)]
    #[test]
    fn spawns_windowless_powershell_with_exact_updater_creation_flags() {
        let dir = std::env::temp_dir().join(format!("frame-rust-upd-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let script = dir.join("probe.ps1");
        let marker = dir.join("ok.txt");
        fs::write(
            &script,
            "Set-Content -Path $env:FRAME_TEST_MARKER -Value 'ok' -NoNewline",
        )
        .unwrap();

        let mut cmd = Command::new(resolve_powershell_exe());
        cmd.args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-WindowStyle",
            "Hidden",
            "-File",
        ])
        .arg(&script)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .env("FRAME_TEST_MARKER", &marker)
        .creation_flags(UPDATER_CREATION_FLAGS);

        let mut child = cmd
            .spawn()
            .expect("CreateProcessW must accept UPDATER_CREATION_FLAGS");
        let status = child.wait().expect("probe powershell exited");
        assert!(status.success(), "probe powershell status: {status}");
        assert_eq!(fs::read_to_string(&marker).unwrap_or_default(), "ok");
        let _ = fs::remove_dir_all(&dir);
    }
}
