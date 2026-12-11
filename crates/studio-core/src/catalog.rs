use crate::config::{
    format_bytes, make_log, write_text_strict, JobEvent, LogLevel, StudioConfig, ToolPaths,
};
use crate::preflight::{load_manifest, sha256_file};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::{Duration, Instant};
use walkdir::WalkDir;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const DEFENDER_KIT_URL: &str = "https://go.microsoft.com/fwlink/?linkid=2144531";
const WIMLIB_ZIP_URL: &str = "https://wimlib.net/downloads/wimlib-1.14.5-windows-x86_64-bin.zip";

#[derive(Debug, Clone)]
pub struct CatalogAsset {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    pub target_rel_path: &'static str,
    pub source_label: &'static str,
}

#[derive(Debug, Clone)]
struct GithubAsset {
    name: String,
    download_url: String,
    size: u64,
    sha256: Option<String>,
}

#[derive(Debug, Clone)]
struct GithubRelease {
    tag_name: String,
    assets: Vec<GithubAsset>,
}

struct TempPathGuard(PathBuf);

impl Drop for TempPathGuard {
    fn drop(&mut self) {
        if self.0.is_dir() {
            let _ = fs::remove_dir_all(&self.0);
        } else if self.0.is_file() {
            let _ = fs::remove_file(&self.0);
        }
    }
}

/// Returns the catalog of official downloadable Dark Skull v3.4 binaries, tools, and update kits.
pub fn known_assets() -> Vec<CatalogAsset> {
    vec![
        CatalogAsset {
            id: "ghost_uninstaller",
            name: "Ghost Uninstaller",
            description: "Preinstalled clean app/leftover uninstaller (GitHub Drakksz/ghost-uninstaller + SHA256SUMS.txt verification).",
            target_rel_path: r"Preinstalled\Ghost Uninstaller\ghost-uninstaller.exe",
            source_label: "GitHub Drakksz/ghost-uninstaller (latest + SHA-256)",
        },
        CatalogAsset {
            id: "win_memory_cleaner",
            name: "WinMemoryCleaner",
            description: "Preinstalled Windows memory optimizer (GitHub IgorMundstein/WinMemoryCleaner + checksums.txt verification).",
            target_rel_path: r"Preinstalled\WinMemoryCleaner\WinMemoryCleaner.exe",
            source_label: "GitHub IgorMundstein/WinMemoryCleaner (latest + SHA-256)",
        },
        CatalogAsset {
            id: "sharex",
            name: "ShareX x64 Setup",
            description: "Pre-OOBE screenshot/capture suite installer (GitHub ShareX/ShareX latest setup-x64.exe).",
            target_rel_path: r"ProgramData\DarkSkull\Installers\ShareX-22.5.0-setup-x64.exe",
            source_label: "GitHub ShareX/ShareX (latest setup-x64.exe)",
        },
        CatalogAsset {
            id: "winget_offline",
            name: "WinGet Offline Provisioning Kit",
            description: "Microsoft.DesktopAppInstaller msixbundle + License1.xml + x64 dependencies from microsoft/winget-cli latest.",
            target_rel_path: r"Updates\WinGet\Microsoft.DesktopAppInstaller_8wekyb3d8bbwe.msixbundle",
            source_label: "GitHub microsoft/winget-cli (latest offline bundle + deps)",
        },
        CatalogAsset {
            id: "defender_kit",
            name: "Microsoft Defender Offline Update Kit",
            description: "Official Microsoft Security Intelligence DISM package (defender-dism-x64.cab + DefenderUpdateWinImage.ps1).",
            target_rel_path: r"Updates\Defender\defender-dism-x64.cab",
            source_label: "Microsoft Official (go.microsoft.com fwlink 2144531)",
        },
        CatalogAsset {
            id: "wimlib",
            name: "wimlib-imagex 1.14.5 (x64)",
            description: "Fast multithreaded WIM/ESD compression and extraction toolkit (wimlib-imagex.exe + libwim-15.dll).",
            target_rel_path: r"wimlib\wimlib-imagex.exe",
            source_label: "wimlib.net Official (1.14.5 Windows x86_64)",
        },
        CatalogAsset {
            id: "rufus_portable",
            name: "Rufus Portable (USB Bootavel)",
            description: "Official Rufus portable USB creator (GitHub pbatard/rufus latest + Authenticode verification + rufus.app).",
            target_rel_path: r"rufus\rufus-portable.exe",
            source_label: "GitHub pbatard/rufus (latest portable)",
        },
    ]
}

fn resolve_rel_path(root: &Path, rel: &str) -> PathBuf {
    let mut out = root.to_path_buf();
    for seg in rel.split(['\\', '/']) {
        if !seg.is_empty() && seg != "." && seg != ".." {
            out.push(seg);
        }
    }
    out
}

/// Returns the file size in bytes if the catalog asset already exists on disk under `cfg.work_root`.
pub fn asset_status(cfg: &StudioConfig, asset: &CatalogAsset) -> Option<u64> {
    let target = resolve_rel_path(&cfg.work_root, asset.target_rel_path);
    fs::metadata(target)
        .ok()
        .filter(|m| m.is_file())
        .map(|m| m.len())
}

/// Downloads (and verifies/extracts) the requested official asset into `cfg.work_root`,
/// streaming log and progress events over `tx` while respecting `cancel`.
pub fn download_asset(
    cfg: &StudioConfig,
    asset_id: &str,
    tx: &Sender<JobEvent>,
    cancel: &Arc<AtomicBool>,
) -> Result<PathBuf, String> {
    check_cancelled(cancel)?;
    let asset = known_assets()
        .into_iter()
        .find(|a| a.id == asset_id)
        .ok_or_else(|| format!("Unknown catalog asset id '{asset_id}'"))?;

    let tools = ToolPaths::discover(&cfg.work_root);
    let curl = if tools.curl.is_file() {
        tools.curl.clone()
    } else {
        PathBuf::from("curl.exe")
    };
    let powershell = if tools.powershell.is_file() {
        tools.powershell.clone()
    } else {
        PathBuf::from("powershell.exe")
    };

    emit_log(
        tx,
        LogLevel::Step,
        format!("Starting catalog download: {} ({})", asset.name, asset.source_label),
    );
    emit_progress(tx, asset.name, 0.02);

    let target_path = resolve_rel_path(&cfg.work_root, asset.target_rel_path);

    let result = match asset_id {
        "ghost_uninstaller" => download_github_verified_exe(
            &curl,
            GithubVerifiedExeSpec {
                repo: "Drakksz/ghost-uninstaller",
                exe_asset_name: "ghost-uninstaller.exe",
                checksum_asset_name: "SHA256SUMS.txt",
                target_path: &target_path,
                display_name: asset.name,
            },
            tx,
            cancel,
        ),
        "win_memory_cleaner" => download_github_verified_exe(
            &curl,
            GithubVerifiedExeSpec {
                repo: "IgorMundstein/WinMemoryCleaner",
                exe_asset_name: "WinMemoryCleaner.exe",
                checksum_asset_name: "checksums.txt",
                target_path: &target_path,
                display_name: asset.name,
            },
            tx,
            cancel,
        ),
        "sharex" => download_sharex(&curl, cfg, &target_path, asset.name, tx, cancel),
        "winget_offline" => download_winget_offline(&curl, &powershell, cfg, &target_path, tx, cancel),
        "defender_kit" => download_defender_kit(&curl, &powershell, cfg, &target_path, tx, cancel),
        "wimlib" => download_wimlib(&curl, &powershell, cfg, &target_path, tx, cancel),
        "rufus_portable" => download_rufus_portable(
            &curl,
            &powershell,
            &target_path,
            asset.name,
            tx,
            cancel,
        ),
        _ => Err(format!("Unsupported catalog asset id '{asset_id}'")),
    };

    match &result {
        Ok(p) => {
            let size_label = fs::metadata(p)
                .map(|m| format_bytes(m.len()))
                .unwrap_or_else(|_| "unknown size".to_string());
            emit_progress(tx, asset.name, 1.0);
            emit_log(
                tx,
                LogLevel::Success,
                format!("{} ready at {} ({})", asset.name, p.display(), size_label),
            );
        }
        Err(err) => {
            emit_log(
                tx,
                LogLevel::Error,
                format!("{} failed: {err}", asset.name),
            );
        }
    }

    result
}

fn check_cancelled(cancel: &Arc<AtomicBool>) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) {
        Err("Download cancelled by user.".to_string())
    } else {
        Ok(())
    }
}

fn emit_log(tx: &Sender<JobEvent>, level: LogLevel, msg: impl Into<String>) {
    let _ = tx.send(JobEvent::Log(make_log(level, msg)));
}

fn emit_progress(tx: &Sender<JobEvent>, stage: impl Into<String>, fraction: f32) {
    let _ = tx.send(JobEvent::Progress {
        stage: stage.into(),
        fraction: fraction.clamp(0.0, 1.0),
    });
}

fn new_hidden_command(program: &Path) -> Command {
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

fn make_temp_dir(prefix: &str) -> Result<TempPathGuard, String> {
    let stamp = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0);
    let pid = std::process::id();
    let dir = std::env::temp_dir().join(format!("darkskull_{prefix}_{pid}_{stamp}"));
    fs::create_dir_all(&dir)
        .map_err(|e| format!("Failed to create temp directory '{}': {e}", dir.display()))?;
    Ok(TempPathGuard(dir))
}

fn fetch_text_with_curl(
    curl: &Path,
    url: &str,
    cancel: &Arc<AtomicBool>,
) -> Result<String, String> {
    use std::io::Read;

    check_cancelled(cancel)?;
    let mut child = new_hidden_command(curl)
        .args([
            "-sS",
            "-fL",
            "--retry",
            "3",
            "--connect-timeout",
            "15",
            "-H",
            "User-Agent: DarkSkull-ISO-Studio/1.0",
            "-H",
            "Accept: application/vnd.github+json",
            url,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Failed to execute curl.exe for '{url}': {e}"))?;

    let stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| "Failed to capture curl stdout".to_string())?;
    let stderr_pipe = child
        .stderr
        .take()
        .ok_or_else(|| "Failed to capture curl stderr".to_string())?;

    let out_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let mut r = stdout_pipe;
        let _ = r.read_to_end(&mut buf);
        buf
    });
    let err_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let mut r = stderr_pipe;
        let _ = r.read_to_end(&mut buf);
        buf
    });

    let status = loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = out_handle.join();
            let _ = err_handle.join();
            return Err("Download cancelled by user.".to_string());
        }
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => std::thread::sleep(Duration::from_millis(80)),
            Err(e) => {
                let _ = child.kill();
                let _ = out_handle.join();
                let _ = err_handle.join();
                return Err(format!("Failed polling curl.exe for '{url}': {e}"));
            }
        }
    };

    let stdout_bytes = out_handle.join().unwrap_or_default();
    let stderr_bytes = err_handle.join().unwrap_or_default();

    check_cancelled(cancel)?;
    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr_bytes);
        return Err(format!(
            "HTTP request to '{url}' failed ({}): {}",
            status,
            stderr.trim()
        ));
    }

    String::from_utf8(stdout_bytes)
        .map_err(|e| format!("Invalid UTF-8 response from '{url}': {e}"))
}

fn fetch_github_release(
    curl: &Path,
    repo: &str,
    cancel: &Arc<AtomicBool>,
) -> Result<GithubRelease, String> {
    let url = format!("https://api.github.com/repos/{repo}/releases/latest");
    let raw = fetch_text_with_curl(curl, &url, cancel)?;
    let json: Value = serde_json::from_str(&raw)
        .map_err(|e| format!("Failed to parse GitHub release JSON for '{repo}': {e}"))?;

    let tag_name = json
        .get("tag_name")
        .and_then(|v| v.as_str())
        .unwrap_or("latest")
        .to_string();

    let assets_arr = json
        .get("assets")
        .and_then(|v| v.as_array())
        .ok_or_else(|| format!("GitHub release '{repo}' JSON missing 'assets' array"))?;

    let mut assets = Vec::with_capacity(assets_arr.len());
    for item in assets_arr {
        if let (Some(name), Some(download_url)) = (
            item.get("name").and_then(|v| v.as_str()),
            item.get("browser_download_url").and_then(|v| v.as_str()),
        ) {
            let size = item.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
            let sha256 = item
                .get("digest")
                .and_then(|v| v.as_str())
                .and_then(|d| d.strip_prefix("sha256:"))
                .filter(|h| h.len() == 64 && h.chars().all(|c| c.is_ascii_hexdigit()))
                .map(|h| h.to_ascii_uppercase());
            assets.push(GithubAsset {
                name: name.to_string(),
                download_url: download_url.to_string(),
                size,
                sha256,
            });
        }
    }

    Ok(GithubRelease { tag_name, assets })
}

struct DownloadRequest<'a> {
    url: &'a str,
    dest: &'a Path,
    expected_bytes: Option<u64>,
    stage: &'a str,
    progress_base: f32,
    progress_span: f32,
}

struct GithubVerifiedExeSpec<'a> {
    repo: &'a str,
    exe_asset_name: &'a str,
    checksum_asset_name: &'a str,
    target_path: &'a Path,
    display_name: &'a str,
}

fn download_file_with_curl(
    curl: &Path,
    req: DownloadRequest<'_>,
    tx: &Sender<JobEvent>,
    cancel: &Arc<AtomicBool>,
) -> Result<(), String> {
    let DownloadRequest {
        url,
        dest,
        expected_bytes,
        stage,
        progress_base,
        progress_span,
    } = req;
    check_cancelled(cancel)?;
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create directory '{}': {e}", parent.display()))?;
    }

    let part_name = format!(
        "{}.part",
        dest.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("download.tmp")
    );
    let part_path = dest.with_file_name(part_name);
    let _ = fs::remove_file(&part_path);
    let _part_guard = TempPathGuard(part_path.clone());

    let mut child = new_hidden_command(curl)
        .args([
            "-sS",
            "-fL",
            "--retry",
            "3",
            "--connect-timeout",
            "20",
            "-A",
            "DarkSkull-ISO-Studio/1.0",
            "-o",
        ])
        .arg(&part_path)
        .arg(url)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Failed to spawn curl.exe for '{url}': {e}"))?;

    let mut last_log = Instant::now();
    loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            return Err("Download cancelled by user.".to_string());
        }

        match child.try_wait() {
            Ok(Some(status)) => {
                let mut err_buf = String::new();
                if let Some(mut stderr) = child.stderr.take() {
                    use std::io::Read;
                    let _ = stderr.read_to_string(&mut err_buf);
                }
                if !status.success() {
                    return Err(format!(
                        "curl failed downloading '{url}' ({}): {}",
                        status,
                        err_buf.trim()
                    ));
                }
                break;
            }
            Ok(None) => {
                let downloaded = fs::metadata(&part_path).map(|m| m.len()).unwrap_or(0);
                if let Some(total) = expected_bytes.filter(|&t| t > 0) {
                    let ratio = (downloaded as f32 / total as f32).clamp(0.0, 0.99);
                    emit_progress(tx, stage, progress_base + progress_span * ratio);
                }
                if last_log.elapsed() >= Duration::from_secs(2) && downloaded > 0 {
                    let msg = match expected_bytes.filter(|&t| t > 0) {
                        Some(total) => format!(
                            "Downloading {}: {} / {}",
                            stage,
                            format_bytes(downloaded),
                            format_bytes(total)
                        ),
                        None => format!("Downloading {}: {}", stage, format_bytes(downloaded)),
                    };
                    emit_log(tx, LogLevel::Info, msg);
                    last_log = Instant::now();
                }
                std::thread::sleep(Duration::from_millis(200));
            }
            Err(e) => {
                let _ = child.kill();
                return Err(format!("Failed polling curl.exe for '{url}': {e}"));
            }
        }
    }

    if !part_path.is_file() || fs::metadata(&part_path).map(|m| m.len()).unwrap_or(0) == 0 {
        return Err(format!("Downloaded file from '{url}' is empty"));
    }

    if dest.exists() {
        fs::remove_file(dest)
            .map_err(|e| format!("Failed replacing existing '{}': {e}", dest.display()))?;
    }
    fs::rename(&part_path, dest).map_err(|e| {
        format!(
            "Failed finalizing downloaded file '{}' -> '{}': {e}",
            part_path.display(),
            dest.display()
        )
    })?;

    Ok(())
}

fn normalize_manifest_filename(token: &str) -> String {
    let cleaned = token
        .trim()
        .trim_start_matches('*')
        .trim_start_matches("./")
        .trim_start_matches(".\\");
    Path::new(cleaned)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(cleaned)
        .to_ascii_lowercase()
}

/// Parses a `SHA256SUMS.txt` or `checksums.txt` manifest (GNU or BSD format) and extracts
/// the uppercase 64-hex SHA-256 digest matching `target_filename`.
pub fn parse_sha256_manifest(text: &str, target_filename: &str) -> Option<String> {
    let wanted = target_filename.trim().to_ascii_lowercase();
    for raw_line in text.lines() {
        let line = raw_line.trim().trim_start_matches('\u{FEFF}');
        if line.is_empty() || line.starts_with('#') {
            continue;
        }

        // BSD/OpenSSL style: `SHA256 (file.exe) = <64-hex>`
        if let Some(after_prefix) = line
            .strip_prefix("SHA256 (")
            .or_else(|| line.strip_prefix("sha256 ("))
        {
            if let Some((fname, hash_rhs)) = after_prefix.split_once(") = ") {
                let hash_trim = hash_rhs.trim();
                if hash_trim.len() == 64
                    && hash_trim.chars().all(|c| c.is_ascii_hexdigit())
                    && normalize_manifest_filename(fname) == wanted
                {
                    return Some(hash_trim.to_ascii_uppercase());
                }
            }
        }

        // Standard GNU sha256sum style: `<64-hex>  [*|./]filename with optional spaces`
        if line.len() > 65
            && line.is_char_boundary(64)
            && line.as_bytes()[64].is_ascii_whitespace()
        {
            let hash_part = &line[..64];
            if hash_part.chars().all(|c| c.is_ascii_hexdigit()) {
                let rest = &line[64..];
                if normalize_manifest_filename(rest) == wanted {
                    return Some(hash_part.to_ascii_uppercase());
                }
            }
        }
    }
    None
}

/// Updates `payload-manifest.json` (if it already exists) when an offline installer under
/// `ProgramData\DarkSkull\Installers\` is downloaded or updated via the catalog.
pub fn sync_manifest_entry_for_file(cfg: &StudioConfig, installer_path: &Path) -> Result<bool, String> {
    let manifest_path = cfg.manifest_path();
    if !manifest_path.is_file() || !installer_path.is_file() {
        return Ok(false);
    }

    let mut manifest = load_manifest(&manifest_path)?;
    let pd_root = cfg.program_data_root();
    let rel_norm = installer_path
        .strip_prefix(&pd_root)
        .ok()
        .map(|p| p.to_string_lossy().replace('/', "\\"));
    let file_name = installer_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");

    let mut matched = false;
    let actual_bytes = fs::metadata(installer_path)
        .map_err(|e| format!("Failed reading metadata for '{}': {e}", installer_path.display()))?
        .len();
    let actual_sha = sha256_file(installer_path)?;

    for item in &mut manifest.offline_installers {
        let path_matches = rel_norm
            .as_ref()
            .is_some_and(|r| item.path.replace('/', "\\").eq_ignore_ascii_case(r));
        let name_matches = !file_name.is_empty() && item.file_name.eq_ignore_ascii_case(file_name);
        if path_matches || name_matches {
            item.bytes = actual_bytes;
            item.sha256 = actual_sha.clone();
            matched = true;
        }
    }

    if !matched {
        return Ok(false);
    }

    manifest.offline_installers_bytes = manifest.offline_installers.iter().map(|i| i.bytes).sum();
    let json = serde_json::to_string_pretty(&manifest)
        .map_err(|e| format!("Failed serializing updated manifest: {e}"))?;
    write_text_strict(&manifest_path, &json, false)?;
    Ok(true)
}

fn download_github_verified_exe(
    curl: &Path,
    spec: GithubVerifiedExeSpec<'_>,
    tx: &Sender<JobEvent>,
    cancel: &Arc<AtomicBool>,
) -> Result<PathBuf, String> {
    let GithubVerifiedExeSpec {
        repo,
        exe_asset_name,
        checksum_asset_name,
        target_path,
        display_name,
    } = spec;
    emit_log(tx, LogLevel::Info, format!("Querying latest GitHub release for {repo}..."));
    let release = fetch_github_release(curl, repo, cancel)?;
    emit_log(
        tx,
        LogLevel::Info,
        format!("Found release {} for {repo}", release.tag_name),
    );

    let exe_asset = release
        .assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case(exe_asset_name))
        .ok_or_else(|| format!("Asset '{exe_asset_name}' not found in {repo} {}", release.tag_name))?;

    let checksum_asset = release
        .assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case(checksum_asset_name))
        .ok_or_else(|| {
            format!(
                "Checksum file '{checksum_asset_name}' not found in {repo} {}",
                release.tag_name
            )
        })?;

    let checksum_text = fetch_text_with_curl(curl, &checksum_asset.download_url, cancel)?;
    let expected_sha = parse_sha256_manifest(&checksum_text, &exe_asset.name).ok_or_else(|| {
        format!(
            "Could not find SHA-256 entry for '{}' inside '{}'",
            exe_asset.name, checksum_asset.name
        )
    })?;
    emit_log(
        tx,
        LogLevel::Info,
        format!("Expected SHA-256 ({}): {}", checksum_asset.name, expected_sha),
    );

    let temp_dir = make_temp_dir("gh_exe")?;
    let staged_tmp = temp_dir.0.join(&exe_asset.name);

    download_file_with_curl(
        curl,
        DownloadRequest {
            url: &exe_asset.download_url,
            dest: &staged_tmp,
            expected_bytes: Some(exe_asset.size),
            stage: display_name,
            progress_base: 0.10,
            progress_span: 0.75,
        },
        tx,
        cancel,
    )?;

    emit_log(tx, LogLevel::Step, format!("Verifying SHA-256 of {}...", exe_asset.name));
    let actual_sha = sha256_file(&staged_tmp)?;
    if !actual_sha.eq_ignore_ascii_case(&expected_sha) {
        return Err(format!(
            "SHA-256 mismatch for {}: expected {}, got {}",
            exe_asset.name, expected_sha, actual_sha
        ));
    }
    emit_log(tx, LogLevel::Success, format!("SHA-256 verified: {actual_sha}"));

    move_file_replace(&staged_tmp, target_path)?;
    Ok(target_path.to_path_buf())
}

fn download_sharex(
    curl: &Path,
    cfg: &StudioConfig,
    target_path: &Path,
    display_name: &str,
    tx: &Sender<JobEvent>,
    cancel: &Arc<AtomicBool>,
) -> Result<PathBuf, String> {
    emit_log(tx, LogLevel::Info, "Querying latest GitHub release for ShareX/ShareX...");
    let release = fetch_github_release(curl, "ShareX/ShareX", cancel)?;

    let asset = release
        .assets
        .iter()
        .find(|a| a.name.to_ascii_lowercase().ends_with("setup-x64.exe"))
        .or_else(|| {
            release.assets.iter().find(|a| {
                let lower = a.name.to_ascii_lowercase();
                lower.ends_with("setup.exe") && !lower.contains("portable")
            })
        })
        .ok_or_else(|| {
            format!(
                "No setup-x64.exe installer found in ShareX/ShareX {}",
                release.tag_name
            )
        })?;

    emit_log(
        tx,
        LogLevel::Info,
        format!(
            "Downloading ShareX {} ({}, {}) -> {}",
            release.tag_name,
            asset.name,
            format_bytes(asset.size),
            target_path.display()
        ),
    );

    let temp_dir = make_temp_dir("sharex")?;
    let staged_tmp = temp_dir.0.join(&asset.name);

    download_file_with_curl(
        curl,
        DownloadRequest {
            url: &asset.download_url,
            dest: &staged_tmp,
            expected_bytes: Some(asset.size),
            stage: display_name,
            progress_base: 0.05,
            progress_span: 0.85,
        },
        tx,
        cancel,
    )?;

    check_cancelled(cancel)?;
    let actual_sha = sha256_file(&staged_tmp)?;
    if let Some(expected_sha) = &asset.sha256 {
        if !actual_sha.eq_ignore_ascii_case(expected_sha) {
            return Err(format!(
                "SHA-256 mismatch for {}: expected {}, got {}",
                asset.name, expected_sha, actual_sha
            ));
        }
        emit_log(
            tx,
            LogLevel::Success,
            format!("ShareX SHA-256 verified against GitHub digest: {actual_sha}"),
        );
    } else {
        emit_log(tx, LogLevel::Info, format!("ShareX SHA-256: {actual_sha}"));
    }

    move_file_replace(&staged_tmp, target_path)?;
    if sync_manifest_entry_for_file(cfg, target_path)? {
        emit_log(
            tx,
            LogLevel::Info,
            format!(
                "Updated payload-manifest.json entry for {}",
                target_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("ShareX")
            ),
        );
    }

    Ok(target_path.to_path_buf())
}

fn download_winget_offline(
    curl: &Path,
    powershell: &Path,
    cfg: &StudioConfig,
    target_bundle_path: &Path,
    tx: &Sender<JobEvent>,
    cancel: &Arc<AtomicBool>,
) -> Result<PathBuf, String> {
    emit_log(
        tx,
        LogLevel::Info,
        "Querying latest GitHub release for microsoft/winget-cli...",
    );
    let release = fetch_github_release(curl, "microsoft/winget-cli", cancel)?;
    emit_log(
        tx,
        LogLevel::Info,
        format!("Found winget-cli release {}", release.tag_name),
    );

    let bundle_asset = release
        .assets
        .iter()
        .find(|a| {
            a.name
                .eq_ignore_ascii_case("Microsoft.DesktopAppInstaller_8wekyb3d8bbwe.msixbundle")
        })
        .ok_or_else(|| {
            format!(
                "msixbundle missing in microsoft/winget-cli {}",
                release.tag_name
            )
        })?;

    let license_asset = release
        .assets
        .iter()
        .find(|a| a.name.to_ascii_lowercase().ends_with("license1.xml"))
        .ok_or_else(|| {
            format!(
                "License1.xml missing in microsoft/winget-cli {}",
                release.tag_name
            )
        })?;

    let deps_asset = release
        .assets
        .iter()
        .find(|a| {
            a.name
                .eq_ignore_ascii_case("DesktopAppInstaller_Dependencies.zip")
        })
        .ok_or_else(|| {
            format!(
                "DesktopAppInstaller_Dependencies.zip missing in microsoft/winget-cli {}",
                release.tag_name
            )
        })?;

    let winget_dir = cfg.updates_dir().join("WinGet");
    let deps_dir = winget_dir.join("deps");
    fs::create_dir_all(&deps_dir)
        .map_err(|e| format!("Failed creating WinGet deps dir '{}': {e}", deps_dir.display()))?;

    let temp_dir = make_temp_dir("winget")?;
    let tmp_bundle = temp_dir.0.join(&bundle_asset.name);
    let tmp_license = temp_dir.0.join(&license_asset.name);
    let tmp_deps_zip = temp_dir.0.join(&deps_asset.name);
    let tmp_deps_extract = temp_dir.0.join("deps_extracted");

    download_file_with_curl(
        curl,
        DownloadRequest {
            url: &bundle_asset.download_url,
            dest: &tmp_bundle,
            expected_bytes: Some(bundle_asset.size),
            stage: "WinGet msixbundle",
            progress_base: 0.05,
            progress_span: 0.45,
        },
        tx,
        cancel,
    )?;

    // Verify bundle SHA-256 via published .txt hash asset or GitHub release asset digest
    let mut bundle_verified = false;
    if let Some(txt_asset) = release.assets.iter().find(|a| {
        a.name
            .eq_ignore_ascii_case("Microsoft.DesktopAppInstaller_8wekyb3d8bbwe.txt")
    }) {
        if let Ok(hash_txt) = fetch_text_with_curl(curl, &txt_asset.download_url, cancel) {
            let expected = hash_txt.trim();
            if expected.len() == 64 && expected.chars().all(|c| c.is_ascii_hexdigit()) {
                let actual = sha256_file(&tmp_bundle)?;
                if !actual.eq_ignore_ascii_case(expected) {
                    return Err(format!(
                        "SHA-256 mismatch for {}: expected {}, got {}",
                        bundle_asset.name, expected, actual
                    ));
                }
                emit_log(tx, LogLevel::Success, format!("WinGet bundle SHA-256 verified: {actual}"));
                bundle_verified = true;
            }
        }
    }
    if !bundle_verified {
        if let Some(expected) = &bundle_asset.sha256 {
            let actual = sha256_file(&tmp_bundle)?;
            if !actual.eq_ignore_ascii_case(expected) {
                return Err(format!(
                    "SHA-256 mismatch for {}: expected {}, got {}",
                    bundle_asset.name, expected, actual
                ));
            }
            emit_log(tx, LogLevel::Success, format!("WinGet bundle SHA-256 verified: {actual}"));
        }
    }

    download_file_with_curl(
        curl,
        DownloadRequest {
            url: &license_asset.download_url,
            dest: &tmp_license,
            expected_bytes: Some(license_asset.size),
            stage: "WinGet License1.xml",
            progress_base: 0.50,
            progress_span: 0.05,
        },
        tx,
        cancel,
    )?;

    download_file_with_curl(
        curl,
        DownloadRequest {
            url: &deps_asset.download_url,
            dest: &tmp_deps_zip,
            expected_bytes: Some(deps_asset.size),
            stage: "WinGet Dependencies ZIP",
            progress_base: 0.55,
            progress_span: 0.30,
        },
        tx,
        cancel,
    )?;

    emit_log(tx, LogLevel::Step, "Extracting x64 dependencies from DesktopAppInstaller_Dependencies.zip...");
    extract_zip_with_powershell(powershell, &tmp_deps_zip, &tmp_deps_extract, cancel)?;
    check_cancelled(cancel)?;

    let mut x64_deps = Vec::new();
    for entry in WalkDir::new(&tmp_deps_extract).into_iter().flatten() {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();
        if ext != "appx" && ext != "msix" {
            continue;
        }
        let rel_lower = path
            .strip_prefix(&tmp_deps_extract)
            .unwrap_or(path)
            .to_string_lossy()
            .to_ascii_lowercase();
        let is_x64 = rel_lower.contains("\\x64\\")
            || rel_lower.contains("/x64/")
            || rel_lower.starts_with("x64\\")
            || rel_lower.starts_with("x64/")
            || rel_lower.contains("_x64.")
            || rel_lower.contains("_x64_");
        let is_x86 = rel_lower.contains("\\x86\\")
            || rel_lower.contains("/x86/")
            || rel_lower.starts_with("x86\\")
            || rel_lower.starts_with("x86/")
            || rel_lower.contains("_x86_")
            || rel_lower.contains("_x86.");
        if is_x64 && !rel_lower.contains("arm64") && !is_x86 {
            x64_deps.push(path.to_path_buf());
        }
    }

    if x64_deps.is_empty() {
        return Err("No x64 .appx/.msix dependencies found inside DesktopAppInstaller_Dependencies.zip".to_string());
    }

    // Remove previous License1.xml and stale deps before writing fresh release artifacts
    if let Ok(entries) = fs::read_dir(&winget_dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_file()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.to_ascii_lowercase().ends_with("license1.xml"))
            {
                let _ = fs::remove_file(&p);
            }
        }
    }
    if let Ok(entries) = fs::read_dir(&deps_dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_file() {
                let _ = fs::remove_file(&p);
            }
        }
    }

    move_file_replace(&tmp_bundle, target_bundle_path)?;
    let target_license = winget_dir.join(&license_asset.name);
    move_file_replace(&tmp_license, &target_license)?;

    for dep in &x64_deps {
        if let Some(fname) = dep.file_name() {
            let dst = deps_dir.join(fname);
            fs::copy(dep, &dst).map_err(|e| {
                format!(
                    "Failed copying WinGet dependency '{}' -> '{}': {e}",
                    dep.display(),
                    dst.display()
                )
            })?;
        }
    }

    emit_log(
        tx,
        LogLevel::Success,
        format!(
            "WinGet offline kit staged: msixbundle + {} + {} x64 dependency package(s)",
            license_asset.name,
            x64_deps.len()
        ),
    );
    Ok(target_bundle_path.to_path_buf())
}

fn download_defender_kit(
    curl: &Path,
    powershell: &Path,
    cfg: &StudioConfig,
    target_cab_path: &Path,
    tx: &Sender<JobEvent>,
    cancel: &Arc<AtomicBool>,
) -> Result<PathBuf, String> {
    let temp_dir = make_temp_dir("defender")?;
    let zip_path = temp_dir.0.join("defender-update-kit-x64.zip");
    let extract_dir = temp_dir.0.join("extracted");

    download_file_with_curl(
        curl,
        DownloadRequest {
            url: DEFENDER_KIT_URL,
            dest: &zip_path,
            expected_bytes: None,
            stage: "Microsoft Defender Update Kit",
            progress_base: 0.05,
            progress_span: 0.70,
        },
        tx,
        cancel,
    )?;

    emit_log(tx, LogLevel::Step, "Extracting Microsoft Defender DISM kit...");
    emit_progress(tx, "Extracting Defender kit", 0.80);
    extract_zip_with_powershell(powershell, &zip_path, &extract_dir, cancel)?;
    check_cancelled(cancel)?;

    let defender_dir = cfg.updates_dir().join("Defender");
    fs::create_dir_all(&defender_dir).map_err(|e| {
        format!(
            "Failed creating Defender updates directory '{}': {e}",
            defender_dir.display()
        )
    })?;

    let mut cab_found = false;
    for entry in WalkDir::new(&extract_dir).into_iter().flatten() {
        if !entry.file_type().is_file() {
            continue;
        }
        let fname = match entry.file_name().to_str() {
            Some(s) => s,
            None => continue,
        };
        if fname.eq_ignore_ascii_case("defender-dism-x64.cab") {
            move_file_replace(entry.path(), target_cab_path)?;
            cab_found = true;
        } else if fname.eq_ignore_ascii_case("DefenderUpdateWinImage.ps1")
            || fname.eq_ignore_ascii_case("license.txt")
        {
            let dst = defender_dir.join(fname);
            let _ = move_file_replace(entry.path(), &dst);
        }
    }

    if !cab_found || !target_cab_path.is_file() {
        return Err("Extracted Defender archive did not contain defender-dism-x64.cab".to_string());
    }

    Ok(target_cab_path.to_path_buf())
}

fn download_wimlib(
    curl: &Path,
    powershell: &Path,
    cfg: &StudioConfig,
    target_exe_path: &Path,
    tx: &Sender<JobEvent>,
    cancel: &Arc<AtomicBool>,
) -> Result<PathBuf, String> {
    let temp_dir = make_temp_dir("wimlib")?;
    let zip_path = temp_dir.0.join("wimlib-1.14.5-windows-x86_64-bin.zip");
    let extract_dir = temp_dir.0.join("extracted");

    download_file_with_curl(
        curl,
        DownloadRequest {
            url: WIMLIB_ZIP_URL,
            dest: &zip_path,
            expected_bytes: None,
            stage: "wimlib 1.14.5 x64",
            progress_base: 0.05,
            progress_span: 0.65,
        },
        tx,
        cancel,
    )?;

    emit_log(tx, LogLevel::Step, "Extracting wimlib-imagex 1.14.5...");
    emit_progress(tx, "Extracting wimlib", 0.78);
    extract_zip_with_powershell(powershell, &zip_path, &extract_dir, cancel)?;
    check_cancelled(cancel)?;

    let exe_src = WalkDir::new(&extract_dir)
        .into_iter()
        .flatten()
        .find(|e| {
            e.file_type().is_file()
                && e.file_name()
                    .to_str()
                    .is_some_and(|n| n.eq_ignore_ascii_case("wimlib-imagex.exe"))
        })
        .map(|e| e.into_path())
        .ok_or_else(|| "wimlib-imagex.exe not found inside extracted wimlib archive".to_string())?;

    let src_root = exe_src
        .parent()
        .ok_or_else(|| "Invalid wimlib extracted root path".to_string())?;
    let wimlib_dir = cfg.work_root.join("wimlib");
    copy_dir_recursive(src_root, &wimlib_dir)?;

    if !target_exe_path.is_file() {
        return Err(format!(
            "wimlib extraction finished but '{}' is missing",
            target_exe_path.display()
        ));
    }

    Ok(target_exe_path.to_path_buf())
}

const RUFUS_FALLBACK_URL: &str =
    "https://github.com/pbatard/rufus/releases/download/v4.16/rufus-4.16p.exe";

/// Matches official Rufus portable executable names (`^rufus-.*p\.exe$`).
fn is_rufus_portable_asset_name(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.contains(['/', '\\', '\r', '\n']) {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower.starts_with("rufus-") && lower.ends_with("p.exe")
}

fn select_rufus_portable_asset(assets: &[GithubAsset]) -> Option<&GithubAsset> {
    assets
        .iter()
        .find(|a| {
            let lower = a.name.to_ascii_lowercase();
            is_rufus_portable_asset_name(&a.name)
                && !lower.contains("arm")
                && !lower.contains("_x86")
        })
        .or_else(|| assets.iter().find(|a| is_rufus_portable_asset_name(&a.name)))
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "PascalCase")]
struct AuthenticodeInfo {
    status: String,
    #[serde(default)]
    signer: String,
    #[serde(default)]
    status_message: String,
}

fn parse_authenticode_json(raw: &str) -> Result<String, String> {
    let clean = raw.trim().trim_start_matches('\u{FEFF}');
    if clean.is_empty() {
        return Err("Empty output from Get-AuthenticodeSignature".to_string());
    }
    let info: AuthenticodeInfo = serde_json::from_str(clean)
        .map_err(|e| format!("Failed parsing Get-AuthenticodeSignature JSON: {e}"))?;
    if info.status.eq_ignore_ascii_case("Valid") {
        let signer = if info.signer.trim().is_empty() {
            "Valid Authenticode signature".to_string()
        } else {
            info.signer.trim().to_string()
        };
        Ok(signer)
    } else {
        Err(format!(
            "Authenticode verification failed (Status={}): {}",
            info.status,
            info.status_message.trim()
        ))
    }
}

pub(crate) fn verify_authenticode_valid(
    powershell: &Path,
    file_path: &Path,
    cancel: &Arc<AtomicBool>,
) -> Result<String, String> {
    check_cancelled(cancel)?;
    if !file_path.is_file() {
        return Err(format!(
            "Cannot verify Authenticode signature; missing '{}'",
            file_path.display()
        ));
    }
    let ps = concat!(
        "$ProgressPreference = 'SilentlyContinue'; ",
        "$ErrorActionPreference = 'Stop'; ",
        "$sig = Get-AuthenticodeSignature -LiteralPath $env:DARKSKULL_AUTH_FILE; ",
        "$signer = if ($sig.SignerCertificate) { [string]$sig.SignerCertificate.Subject } else { '' }; ",
        "[PSCustomObject]@{ Status = [string]$sig.Status; Signer = $signer; StatusMessage = [string]$sig.StatusMessage } | ConvertTo-Json -Compress"
    );
    let encoded = encode_utf16le_base64(ps);

    let mut child = new_hidden_command(powershell)
        .env("DARKSKULL_AUTH_FILE", file_path)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-OutputFormat",
            "Text",
            "-EncodedCommand",
            &encoded,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Failed spawning PowerShell Get-AuthenticodeSignature: {e}"))?;

    let stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| "Failed capturing Get-AuthenticodeSignature stdout".to_string())?;
    let stderr_pipe = child
        .stderr
        .take()
        .ok_or_else(|| "Failed capturing Get-AuthenticodeSignature stderr".to_string())?;

    let out_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let mut r = stdout_pipe;
        let _ = std::io::Read::read_to_end(&mut r, &mut buf);
        buf
    });
    let err_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let mut r = stderr_pipe;
        let _ = std::io::Read::read_to_end(&mut r, &mut buf);
        buf
    });

    let status = loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = out_handle.join();
            let _ = err_handle.join();
            return Err("Download cancelled by user.".to_string());
        }
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => std::thread::sleep(Duration::from_millis(80)),
            Err(e) => {
                let _ = child.kill();
                let _ = out_handle.join();
                let _ = err_handle.join();
                return Err(format!("Failed polling PowerShell Authenticode check: {e}"));
            }
        }
    };

    let stdout_bytes = out_handle.join().unwrap_or_default();
    let stderr_bytes = err_handle.join().unwrap_or_default();
    check_cancelled(cancel)?;

    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr_bytes);
        return Err(format!(
            "PowerShell Get-AuthenticodeSignature failed ({}): {}",
            status,
            stderr.trim()
        ));
    }

    let stdout = String::from_utf8_lossy(&stdout_bytes);
    parse_authenticode_json(&stdout)
}

fn download_rufus_portable(
    curl: &Path,
    powershell: &Path,
    target_path: &Path,
    display_name: &str,
    tx: &Sender<JobEvent>,
    cancel: &Arc<AtomicBool>,
) -> Result<PathBuf, String> {
    emit_log(
        tx,
        LogLevel::Info,
        "Querying latest GitHub release for pbatard/rufus...",
    );

    let (download_url, expected_bytes, expected_sha, asset_name) =
        match fetch_github_release(curl, "pbatard/rufus", cancel) {
            Ok(release) => {
                if let Some(asset) = select_rufus_portable_asset(&release.assets) {
                    emit_log(
                        tx,
                        LogLevel::Info,
                        format!(
                            "Selected Rufus {} portable asset: {} ({})",
                            release.tag_name,
                            asset.name,
                            format_bytes(asset.size)
                        ),
                    );
                    (
                        asset.download_url.clone(),
                        Some(asset.size),
                        asset.sha256.clone(),
                        asset.name.clone(),
                    )
                } else {
                    emit_log(
                        tx,
                        LogLevel::Warning,
                        format!(
                            "No ^rufus-.*p\\.exe$ asset found in pbatard/rufus {}; falling back to {RUFUS_FALLBACK_URL}",
                            release.tag_name
                        ),
                    );
                    (
                        RUFUS_FALLBACK_URL.to_string(),
                        None,
                        None,
                        "rufus-4.16p.exe".to_string(),
                    )
                }
            }
            Err(err) => {
                check_cancelled(cancel)?;
                emit_log(
                    tx,
                    LogLevel::Warning,
                    format!(
                        "Failed querying pbatard/rufus latest release ({err}); falling back to {RUFUS_FALLBACK_URL}"
                    ),
                );
                (
                    RUFUS_FALLBACK_URL.to_string(),
                    None,
                    None,
                    "rufus-4.16p.exe".to_string(),
                )
            }
        };

    let temp_dir = make_temp_dir("rufus")?;
    let staged_tmp = temp_dir.0.join(&asset_name);

    download_file_with_curl(
        curl,
        DownloadRequest {
            url: &download_url,
            dest: &staged_tmp,
            expected_bytes,
            stage: display_name,
            progress_base: 0.08,
            progress_span: 0.72,
        },
        tx,
        cancel,
    )?;

    check_cancelled(cancel)?;
    if let Some(expected) = &expected_sha {
        let actual_sha = sha256_file(&staged_tmp)?;
        if !actual_sha.eq_ignore_ascii_case(expected) {
            return Err(format!(
                "SHA-256 mismatch for {asset_name}: expected {expected}, got {actual_sha}"
            ));
        }
        emit_log(
            tx,
            LogLevel::Success,
            format!("Rufus SHA-256 verified against GitHub digest: {actual_sha}"),
        );
    }

    emit_log(
        tx,
        LogLevel::Step,
        format!("Verifying Authenticode signature of {asset_name}..."),
    );
    emit_progress(tx, "Verifying Authenticode signature", 0.88);
    let signer = verify_authenticode_valid(powershell, &staged_tmp, cancel)?;
    emit_log(
        tx,
        LogLevel::Success,
        format!("Rufus Authenticode signature valid: {signer}"),
    );

    move_file_replace(&staged_tmp, target_path)?;

    let rufus_app_marker = target_path.with_file_name("rufus.app");
    fs::write(&rufus_app_marker, b"").map_err(|e| {
        format!(
            "Failed creating rufus.app marker '{}': {e}",
            rufus_app_marker.display()
        )
    })?;
    emit_log(
        tx,
        LogLevel::Info,
        format!(
            "Created portable rufus.app marker at {}",
            rufus_app_marker.display()
        ),
    );

    Ok(target_path.to_path_buf())
}

pub(crate) fn encode_utf16le_base64(script: &str) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut bytes = Vec::with_capacity(script.len() * 2);
    for unit in script.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((triple >> 6) & 0x3F) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(triple & 0x3F) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn extract_zip_with_powershell(
    powershell: &Path,
    zip_path: &Path,
    dest_dir: &Path,
    cancel: &Arc<AtomicBool>,
) -> Result<(), String> {
    check_cancelled(cancel)?;
    if dest_dir.exists() {
        fs::remove_dir_all(dest_dir)
            .map_err(|e| format!("Failed cleaning '{}': {e}", dest_dir.display()))?;
    }
    fs::create_dir_all(dest_dir)
        .map_err(|e| format!("Failed creating '{}': {e}", dest_dir.display()))?;

    let ps = concat!(
        "$ProgressPreference = 'SilentlyContinue'; ",
        "$ErrorActionPreference = 'Stop'; ",
        "Expand-Archive -LiteralPath $env:DARKSKULL_ZIP -DestinationPath $env:DARKSKULL_DEST -Force"
    );
    let encoded = encode_utf16le_base64(ps);

    let mut child = new_hidden_command(powershell)
        .env("DARKSKULL_ZIP", zip_path)
        .env("DARKSKULL_DEST", dest_dir)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-OutputFormat",
            "Text",
            "-EncodedCommand",
            &encoded,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Failed spawning PowerShell Expand-Archive: {e}"))?;

    loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            return Err("Download cancelled by user.".to_string());
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    let mut err = String::new();
                    if let Some(mut stderr) = child.stderr.take() {
                        use std::io::Read;
                        let _ = stderr.read_to_string(&mut err);
                    }
                    return Err(format!(
                        "PowerShell Expand-Archive failed ({}): {}",
                        status,
                        err.trim()
                    ));
                }
                return Ok(());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(150)),
            Err(e) => {
                let _ = child.kill();
                return Err(format!("Failed polling PowerShell Expand-Archive: {e}"));
            }
        }
    }
}

fn move_file_replace(src: &Path, dst: &Path) -> Result<(), String> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed creating '{}': {e}", parent.display()))?;
    }
    if dst.exists() {
        fs::remove_file(dst)
            .map_err(|e| format!("Failed removing existing '{}': {e}", dst.display()))?;
    }
    match fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(_) => {
            // Fallback across volumes/drives (e.g. %TEMP% on C:\ vs work_root on D:\)
            fs::copy(src, dst).map_err(|e| {
                format!(
                    "Failed copying '{}' -> '{}': {e}",
                    src.display(),
                    dst.display()
                )
            })?;
            let _ = fs::remove_file(src);
            Ok(())
        }
    }
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    fs::create_dir_all(dst).map_err(|e| format!("Failed creating '{}': {e}", dst.display()))?;
    for entry in WalkDir::new(src).into_iter().flatten() {
        let rel = match entry.path().strip_prefix(src) {
            Ok(r) if !r.as_os_str().is_empty() => r,
            _ => continue,
        };
        let target = dst.join(rel);
        if entry.file_type().is_dir() {
            fs::create_dir_all(&target)
                .map_err(|e| format!("Failed creating '{}': {e}", target.display()))?;
        } else if entry.file_type().is_file() {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("Failed creating '{}': {e}", parent.display()))?;
            }
            fs::copy(entry.path(), &target).map_err(|e| {
                format!(
                    "Failed copying '{}' -> '{}': {e}",
                    entry.path().display(),
                    target.display()
                )
            })?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{FeatureToggles, Language};
    use tempfile::tempdir;

    #[test]
    fn test_known_assets_and_status() {
        let assets = known_assets();
        let ids: Vec<&str> = assets.iter().map(|a| a.id).collect();
        assert_eq!(
            ids,
            vec![
                "ghost_uninstaller",
                "win_memory_cleaner",
                "sharex",
                "winget_offline",
                "defender_kit",
                "wimlib",
                "rufus_portable",
            ]
        );

        let dir = tempdir().expect("tempdir");
        let cfg = StudioConfig {
            language: Language::PtBr,
            edition_name: "Windows 11 Pro Dark Skull v3.4".to_string(),
            edition_build: "26300.10251".to_string(),
            work_root: dir.path().to_path_buf(),
            source_iso: dir.path().join("Windows.iso"),
            target_iso: dir.path().join("out.iso"),
            output_dir: dir.path().join("outputs"),
            features: FeatureToggles::default(),
        };

        let ghost = &assets[0];
        assert_eq!(asset_status(&cfg, ghost), None);

        let ghost_path = dir
            .path()
            .join("Preinstalled")
            .join("Ghost Uninstaller")
            .join("ghost-uninstaller.exe");
        fs::create_dir_all(ghost_path.parent().expect("parent")).expect("mkdir");
        fs::write(&ghost_path, b"MZ-test").expect("write");
        assert_eq!(asset_status(&cfg, ghost), Some(7));
    }

    #[test]
    fn test_parse_sha256_manifest() {
        let sample = "\u{FEFF}SHA256 Checksums:\r\n\
                      6b1cfa7c90d1a317195713d569be5d0dc94fe9fa85bf1dea9b55ebb234ef1fa7  ghost-uninstaller.exe\r\n\
                      504b4139870664579a4578728903a1064d4f9fb68afb1db8e2f7d4bbc9f10712 *./GhostUninstaller-Setup.exe\r\n\
                      0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef  Tool With Spaces.exe\r\n\
                      SHA256 (My Tool.exe) = fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210\r\n";
        assert_eq!(
            parse_sha256_manifest(sample, "ghost-uninstaller.exe").as_deref(),
            Some("6B1CFA7C90D1A317195713D569BE5D0DC94FE9FA85BF1DEA9B55EBB234EF1FA7")
        );
        assert_eq!(
            parse_sha256_manifest(sample, "GhostUninstaller-Setup.exe").as_deref(),
            Some("504B4139870664579A4578728903A1064D4F9FB68AFB1DB8E2F7D4BBC9F10712")
        );
        assert_eq!(
            parse_sha256_manifest(sample, "Tool With Spaces.exe").as_deref(),
            Some("0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF")
        );
        assert_eq!(
            parse_sha256_manifest(sample, "My Tool.exe").as_deref(),
            Some("FEDCBA9876543210FEDCBA9876543210FEDCBA9876543210FEDCBA9876543210")
        );
        assert_eq!(parse_sha256_manifest(sample, "missing.exe"), None);
    }

    #[test]
    fn test_sync_manifest_entry_updates_bytes_and_sha256() {
        let dir = tempdir().expect("tempdir");
        let cfg = StudioConfig {
            language: Language::PtBr,
            edition_name: "Windows 11 Pro Dark Skull v3.4".to_string(),
            edition_build: "26300.10251".to_string(),
            work_root: dir.path().to_path_buf(),
            source_iso: dir.path().join("Windows.iso"),
            target_iso: dir.path().join("out.iso"),
            output_dir: dir.path().join("outputs"),
            features: FeatureToggles::default(),
        };

        let sharex_path = cfg.installers_dir().join("ShareX-22.5.0-setup-x64.exe");
        fs::create_dir_all(sharex_path.parent().expect("parent")).expect("mkdir");
        let new_bytes = b"updated-sharex-binary-v2";
        fs::write(&sharex_path, new_bytes).expect("write sharex");
        let expected_sha = sha256_file(&sharex_path).expect("sha");

        let manifest_json = r#"{
  "SchemaVersion": 7,
  "Edition": "Test",
  "CreatedAt": "2026-12-11T00:00:00Z",
  "OfflineInstallersBytes": 100,
  "OfflineInstallers": [
    {
      "FileName": "ShareX-22.5.0-setup-x64.exe",
      "Path": "Installers\\ShareX-22.5.0-setup-x64.exe",
      "Product": "ShareX",
      "Type": "Exe",
      "Phase": "EssentialFirst",
      "Profile": "All",
      "Arguments": "/VERYSILENT",
      "Bytes": 100,
      "Sha256": "0000000000000000000000000000000000000000000000000000000000000000",
      "SigStatus": "Valid",
      "Signer": "Ember Swan"
    }
  ]
}"#;
        write_text_strict(&cfg.manifest_path(), manifest_json, false).expect("write manifest");

        assert!(sync_manifest_entry_for_file(&cfg, &sharex_path).expect("sync"));
        let updated = load_manifest(&cfg.manifest_path()).expect("reload");
        assert_eq!(updated.offline_installers_bytes, new_bytes.len() as u64);
        assert_eq!(updated.offline_installers[0].bytes, new_bytes.len() as u64);
        assert_eq!(updated.offline_installers[0].sha256, expected_sha);
    }

    #[test]
    fn test_download_asset_respects_cancel_before_network() {
        let dir = tempdir().expect("tempdir");
        let cfg = StudioConfig {
            language: Language::PtBr,
            edition_name: "Windows 11 Pro Dark Skull v3.4".to_string(),
            edition_build: "26300.10251".to_string(),
            work_root: dir.path().to_path_buf(),
            source_iso: dir.path().join("Windows.iso"),
            target_iso: dir.path().join("out.iso"),
            output_dir: dir.path().join("outputs"),
            features: FeatureToggles::default(),
        };
        let (tx, _rx) = std::sync::mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(true));
        let err = download_asset(&cfg, "wimlib", &tx, &cancel).expect_err("should cancel");
        assert!(err.contains("cancelled"));
    }

    #[test]
    fn test_rufus_portable_asset_selection_and_authenticode_parser() {
        assert!(is_rufus_portable_asset_name("rufus-4.16p.exe"));
        assert!(is_rufus_portable_asset_name("rufus-4.6p.exe"));
        assert!(!is_rufus_portable_asset_name("rufus-4.16.exe"));
        assert!(!is_rufus_portable_asset_name("rufus-4.16_arm64.exe"));
        assert!(!is_rufus_portable_asset_name("rufus-4.16p.exe.sig"));

        let assets = vec![
            GithubAsset {
                name: "rufus-4.16.exe".to_string(),
                download_url: "https://example.test/rufus-4.16.exe".to_string(),
                size: 100,
                sha256: None,
            },
            GithubAsset {
                name: "rufus-4.16_arm64.exe".to_string(),
                download_url: "https://example.test/arm64.exe".to_string(),
                size: 100,
                sha256: None,
            },
            GithubAsset {
                name: "rufus-4.16p.exe".to_string(),
                download_url: "https://example.test/rufus-4.16p.exe".to_string(),
                size: 200,
                sha256: None,
            },
        ];
        let picked = select_rufus_portable_asset(&assets).expect("portable asset");
        assert_eq!(picked.name, "rufus-4.16p.exe");

        let ok_json = r#"{"Status":"Valid","Signer":"CN=Akeo Consulting","StatusMessage":"Signature verified."}"#;
        assert_eq!(
            parse_authenticode_json(ok_json).expect("valid"),
            "CN=Akeo Consulting"
        );

        let bad_json = r#"{"Status":"NotSigned","Signer":"","StatusMessage":"File is not signed."}"#;
        let err = parse_authenticode_json(bad_json).expect_err("must fail unsigned");
        assert!(err.contains("NotSigned"));
    }
}
