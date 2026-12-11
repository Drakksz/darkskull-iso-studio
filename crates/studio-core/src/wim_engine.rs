use crate::config::{
    make_log, JobEvent, JobSummary, LogLevel, StudioConfig, ToolPaths, WimArchiveSummary,
    WimImageInfo,
};
use crate::preflight::sha256_file;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Result of running a child process with live output streaming and cancellation support.
#[derive(Debug, Clone)]
pub struct CommandResult {
    pub exit_code: i32,
    pub stdout_lines: Vec<String>,
    pub stderr_lines: Vec<String>,
    pub cancelled: bool,
}

/// Constructs a `Command` configured to suppress console windows on Windows (`CREATE_NO_WINDOW`).
pub(crate) fn new_hidden_command(program: &Path) -> Command {
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

#[cfg(windows)]
fn kill_process_tree(pid: u32) {
    let mut cmd = Command::new("taskkill.exe");
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.args(["/F", "/T", "/PID", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let _ = cmd.status();
}

#[cfg(not(windows))]
fn kill_process_tree(_pid: u32) {}

/// Emits a `JobEvent::Log` if a sender is provided.
pub(crate) fn emit_log(tx: Option<&Sender<JobEvent>>, level: LogLevel, msg: impl Into<String>) {
    if let Some(sender) = tx {
        let _ = sender.send(JobEvent::Log(make_log(level, msg)));
    }
}

/// Emits a `JobEvent::Progress` if a sender is provided.
pub(crate) fn emit_progress(tx: Option<&Sender<JobEvent>>, stage: impl Into<String>, fraction: f32) {
    if let Some(sender) = tx {
        let _ = sender.send(JobEvent::Progress {
            stage: stage.into(),
            fraction: fraction.clamp(0.0, 1.0),
        });
    }
}

/// Reads chunks from a pipe, splits on `\r` or `\n`, decodes UTF-8 lossily, and emits lines live.
fn pump_stream<R: Read>(
    mut reader: R,
    sink: Arc<Mutex<Vec<String>>>,
    tx: Option<Sender<JobEvent>>,
    progress_ctx: Option<(String, f32, f32)>,
    is_build_script: bool,
) {
    let mut buf = [0u8; 4096];
    let mut line_buf: Vec<u8> = Vec::with_capacity(512);

    let flush_line = |raw: &[u8]| {
        let text = String::from_utf8_lossy(raw);
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        if let Ok(mut guard) = sink.lock() {
            guard.push(trimmed.to_string());
        }
        if let Some(ref sender) = tx {
            let level = classify_stream_line(trimmed);
            let _ = sender.send(JobEvent::Log(make_log(level, trimmed)));
            if let Some((ref stage, base, span)) = progress_ctx {
                if let Some(pct) = extract_percentage(trimmed) {
                    let frac = (base + span * (pct / 100.0)).clamp(0.0, 1.0);
                    let _ = sender.send(JobEvent::Progress {
                        stage: stage.clone(),
                        fraction: frac,
                    });
                }
            }
            if is_build_script {
                if let Some((stage, frac)) = parse_build_script_stage(trimmed) {
                    let _ = sender.send(JobEvent::Progress { stage, fraction: frac });
                }
            }
        }
    };

    loop {
        match reader.read(&mut buf) {
            Ok(0) => {
                if !line_buf.is_empty() {
                    flush_line(&line_buf);
                    line_buf.clear();
                }
                break;
            }
            Ok(n) => {
                for &b in &buf[..n] {
                    if b == b'\n' || b == b'\r' {
                        if !line_buf.is_empty() {
                            flush_line(&line_buf);
                            line_buf.clear();
                        }
                    } else {
                        line_buf.push(b);
                    }
                }
            }
            Err(_) => {
                if !line_buf.is_empty() {
                    flush_line(&line_buf);
                    line_buf.clear();
                }
                break;
            }
        }
    }
}

fn classify_stream_line(line: &str) -> LogLevel {
    let lower = line.to_ascii_lowercase();
    if lower.contains("[error]")
        || lower.starts_with("error:")
        || lower.contains("failed ::")
        || lower.contains("critical:")
    {
        LogLevel::Error
    } else if lower.starts_with("warning:") || lower.starts_with("aviso:") {
        LogLevel::Warning
    } else {
        LogLevel::Info
    }
}

fn extract_percentage(line: &str) -> Option<f32> {
    let bytes = line.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b'%' && idx > 0 {
            let mut start = idx;
            while start > 0 && (bytes[start - 1].is_ascii_digit() || bytes[start - 1] == b'.') {
                start -= 1;
            }
            if start < idx {
                if let Ok(val) = line[start..idx].parse::<f32>() {
                    if (0.0..=100.0).contains(&val) {
                        return Some(val);
                    }
                }
            }
        }
    }
    None
}

fn parse_build_script_stage(line: &str) -> Option<(String, f32)> {
    // Matches lines like: [23:15:07] Running :: MountSourceIso ...
    let (_, after) = line.split_once("Running :: ")?;
    let stage = after.split_whitespace().next().unwrap_or("Build").to_string();
    let frac = match stage.as_str() {
        "ValidatePrerequisites" => 0.03,
        "MountSourceIso" => 0.06,
        "CleanWorkspace" => 0.09,
        "CopyBaseMedia" => 0.12,
        "ExportProBase" => 0.18,
        "MountEdition" => 0.24,
        "OfflineUpdates" => 0.36,
        "WinSxSResetBase" => 0.45,
        "DebloatAppx" => 0.52,
        "ProvisionWinGetOffline" => 0.56,
        "DebloatCapabilitiesFeatures" => 0.60,
        "RemoveEdgeOffline" => 0.64,
        "InjectAssets" => 0.68,
        "ImportChromeDefault" => 0.71,
        "ApplyOfflineRegistry" => 0.74,
        "VerifyEdition" => 0.78,
        "CommitEdition" => 0.83,
        "DefenderOfflineUpdate" => 0.87,
        "UpdateWimMetadata" => 0.90,
        "CompressEsd" => 0.94,
        "BuildIso" => 0.97,
        "ValidateFinalIso" => 0.99,
        "PublishIso" => 1.0,
        _ => return None,
    };
    Some((stage, frac))
}

/// Spawns a child process with `CREATE_NO_WINDOW`, streams stdout + stderr live to `tx`,
/// and terminates the process tree if `cancel` becomes `true`.
pub fn run_command_streaming(
    program: &Path,
    args: &[String],
    working_dir: Option<&Path>,
    tx: Option<&Sender<JobEvent>>,
    cancel: &Arc<AtomicBool>,
) -> Result<CommandResult, String> {
    run_command_streaming_impl(program, args, working_dir, tx, None, false, cancel)
}

pub(crate) fn run_command_streaming_with_progress(
    program: &Path,
    args: &[String],
    working_dir: Option<&Path>,
    tx: Option<&Sender<JobEvent>>,
    progress: (&str, f32, f32),
    cancel: &Arc<AtomicBool>,
) -> Result<CommandResult, String> {
    let (stage, base_fraction, span_fraction) = progress;
    run_command_streaming_impl(
        program,
        args,
        working_dir,
        tx,
        Some((stage.to_string(), base_fraction, span_fraction)),
        false,
        cancel,
    )
}

fn run_command_streaming_impl(
    program: &Path,
    args: &[String],
    working_dir: Option<&Path>,
    tx: Option<&Sender<JobEvent>>,
    progress_ctx: Option<(String, f32, f32)>,
    is_build_script: bool,
    cancel: &Arc<AtomicBool>,
) -> Result<CommandResult, String> {
    let mut cmd = new_hidden_command(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(dir) = working_dir {
        cmd.current_dir(dir);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to spawn '{}': {e}", program.display()))?;

    let stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| "Failed to capture stdout pipe".to_string())?;
    let stderr_pipe = child
        .stderr
        .take()
        .ok_or_else(|| "Failed to capture stderr pipe".to_string())?;

    let stdout_lines = Arc::new(Mutex::new(Vec::new()));
    let stderr_lines = Arc::new(Mutex::new(Vec::new()));

    let out_sink = Arc::clone(&stdout_lines);
    let out_tx = tx.cloned();
    let out_prog = progress_ctx.clone();
    let out_handle = std::thread::spawn(move || {
        pump_stream(stdout_pipe, out_sink, out_tx, out_prog, is_build_script);
    });

    let err_sink = Arc::clone(&stderr_lines);
    let err_tx = tx.cloned();
    let err_handle = std::thread::spawn(move || {
        pump_stream(stderr_pipe, err_sink, err_tx, progress_ctx, is_build_script);
    });

    let mut cancelled = false;
    let mut exit_code = -1;

    loop {
        if cancel.load(Ordering::Relaxed) {
            kill_process_tree(child.id());
            let _ = child.kill();
            let _ = child.wait();
            cancelled = true;
            break;
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                exit_code = status.code().unwrap_or(-1);
                break;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(60)),
            Err(e) => {
                kill_process_tree(child.id());
                let _ = child.kill();
                let _ = out_handle.join();
                let _ = err_handle.join();
                return Err(format!("Failed polling '{}': {e}", program.display()));
            }
        }
    }

    let _ = out_handle.join();
    let _ = err_handle.join();

    let stdout_vec = stdout_lines.lock().map(|g| g.clone()).unwrap_or_default();
    let stderr_vec = stderr_lines.lock().map(|g| g.clone()).unwrap_or_default();

    Ok(CommandResult {
        exit_code,
        stdout_lines: stdout_vec,
        stderr_lines: stderr_vec,
        cancelled,
    })
}

/// RAII guard for read-only ISO mounting via PowerShell `Mount-DiskImage`.
pub(crate) struct IsoMountGuard {
    powershell: PathBuf,
    iso_path: PathBuf,
    drive_root: PathBuf,
    did_mount: bool,
}

impl IsoMountGuard {
    pub fn mount_readonly(powershell: &Path, iso_path: &Path) -> Result<Self, String> {
        if !iso_path.is_file() {
            return Err(format!("ISO file not found: '{}'", iso_path.display()));
        }

        let ps_script = r#"
$ErrorActionPreference = 'Stop'
$p = [IO.Path]::GetFullPath($env:DS_ISO_PATH)
$img = Get-DiskImage -ImagePath $p -ErrorAction SilentlyContinue
$didMount = $false
if (-not $img -or -not $img.Attached) {
    $img = Mount-DiskImage -ImagePath $p -StorageType ISO -Access ReadOnly -PassThru
    $didMount = $true
}
$dl = $null
for ($i = 0; $i -lt 40; $i++) {
    $img = Get-DiskImage -ImagePath $p -ErrorAction SilentlyContinue
    $vols = @($img | Get-Volume -ErrorAction SilentlyContinue | Where-Object { $null -ne $_.DriveLetter -and [string]$_.DriveLetter -ne '' })
    if ($vols.Count -ge 1) {
        $dl = [string]$vols[0].DriveLetter
        break
    }
    Start-Sleep -Milliseconds 250
}
if (-not $dl) {
    if ($didMount) { Dismount-DiskImage -ImagePath $p -ErrorAction SilentlyContinue | Out-Null }
    throw "Timed out waiting for drive letter after mounting ISO: $p"
}
Write-Output ("MOUNTED=" + $didMount + "|" + $dl + ":\")
"#;

        let output = new_hidden_command(powershell)
            .env("DS_ISO_PATH", iso_path)
            .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", ps_script])
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("Failed to invoke PowerShell to mount ISO: {e}"))?;

        if !output.status.success() {
            let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let out = String::from_utf8_lossy(&output.stdout).trim().to_string();
            return Err(format!(
                "Mount-DiskImage failed for '{}': {} {}",
                iso_path.display(),
                err,
                out
            ));
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        for line in stdout.lines() {
            if let Some(rest) = line.trim().strip_prefix("MOUNTED=") {
                if let Some((flag, root)) = rest.split_once('|') {
                    let did_mount = flag.eq_ignore_ascii_case("true");
                    let root_path = PathBuf::from(root.trim());
                    return Ok(Self {
                        powershell: powershell.to_path_buf(),
                        iso_path: iso_path.to_path_buf(),
                        drive_root: root_path,
                        did_mount,
                    });
                }
            }
        }

        Err(format!(
            "Unexpected Mount-DiskImage output for '{}': {}",
            iso_path.display(),
            stdout.trim()
        ))
    }

    pub fn root(&self) -> &Path {
        &self.drive_root
    }

    pub fn dismount(mut self) {
        self.dismount_inner();
    }

    fn dismount_inner(&mut self) {
        if self.did_mount {
            self.did_mount = false;
            let _ = ensure_iso_dismounted(&self.powershell, &self.iso_path);
        }
    }
}

impl Drop for IsoMountGuard {
    fn drop(&mut self) {
        self.dismount_inner();
    }
}

/// Ensures `iso_path` is completely detached in Windows Storage so in-place file replacement succeeds.
pub fn ensure_iso_dismounted(powershell: &Path, iso_path: &Path) -> Result<(), String> {
    if !iso_path.exists() || !powershell.is_file() {
        return Ok(());
    }
    let ps = r#"
$ErrorActionPreference = 'Stop'
$p = [IO.Path]::GetFullPath($env:DS_ISO_PATH)
$img = Get-DiskImage -ImagePath $p -ErrorAction SilentlyContinue
if (-not $img -or -not $img.Attached) {
    Write-Output 'DETACHED'
    exit 0
}
Dismount-DiskImage -ImagePath $p -ErrorAction Stop | Out-Null
for ($i = 0; $i -lt 20; $i++) {
    $chk = Get-DiskImage -ImagePath $p -ErrorAction SilentlyContinue
    if (-not $chk -or -not $chk.Attached) {
        Write-Output 'DETACHED'
        exit 0
    }
    Start-Sleep -Milliseconds 150
}
throw "ISO remained attached after Dismount-DiskImage: $p"
"#;
    let out = new_hidden_command(powershell)
        .env("DS_ISO_PATH", iso_path)
        .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", ps])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("Failed invoking PowerShell to dismount '{}': {e}", iso_path.display()))?;

    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        return Err(format!(
            "Failed dismounting ISO '{}': {} {}",
            iso_path.display(),
            err,
            stdout
        ));
    }
    Ok(())
}

/// RAII guard for temporary `subst.exe` drive letter mapping used by `oscdimg.exe`.
pub(crate) struct SubstDriveGuard {
    drive_colon: String,
    released: bool,
}

impl SubstDriveGuard {
    pub fn allocate(target_dir: &Path) -> Result<Self, String> {
        let subst = PathBuf::from(r"C:\Windows\System32\subst.exe");
        let target_str = target_dir.to_string_lossy().to_string();

        for letter in ['R', 'S', 'T', 'U', 'V', 'W', 'X', 'Y', 'Z', 'Q', 'P', 'N', 'M'] {
            let probe = PathBuf::from(format!("{letter}:\\"));
            if probe.exists() {
                continue;
            }
            let drive_colon = format!("{letter}:");
            let status = new_hidden_command(&subst)
                .args([&drive_colon, &target_str])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map_err(|e| format!("Failed to invoke subst.exe: {e}"))?;

            if status.success() {
                return Ok(Self {
                    drive_colon,
                    released: false,
                });
            }
        }

        Err(format!(
            "Could not allocate an unused temporary drive letter via subst.exe for '{}'",
            target_dir.display()
        ))
    }

    pub fn drive_root(&self) -> String {
        format!("{}\\", self.drive_colon)
    }

    pub fn release(mut self) {
        self.release_inner();
    }

    fn release_inner(&mut self) {
        if !self.released {
            self.released = true;
            let subst = PathBuf::from(r"C:\Windows\System32\subst.exe");
            let _ = new_hidden_command(&subst)
                .args([&self.drive_colon, "/D"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

impl Drop for SubstDriveGuard {
    fn drop(&mut self) {
        self.release_inner();
    }
}

#[derive(Default)]
struct PartialImage {
    index: u32,
    name: String,
    description: String,
    architecture: String,
    major: String,
    minor: String,
    build: String,
    sp_build: String,
    raw_version: String,
    total_bytes: u64,
}

impl PartialImage {
    fn finalize(self) -> WimImageInfo {
        let version = if !self.major.is_empty() && !self.minor.is_empty() && !self.build.is_empty() {
            if !self.sp_build.is_empty() {
                format!("{}.{}.{}.{}", self.major, self.minor, self.build, self.sp_build)
            } else {
                format!("{}.{}.{}", self.major, self.minor, self.build)
            }
        } else if !self.build.is_empty() {
            if !self.sp_build.is_empty() {
                format!("{}.{}", self.build, self.sp_build)
            } else {
                self.build
            }
        } else if !self.raw_version.is_empty() {
            if !self.sp_build.is_empty() && self.raw_version.matches('.').count() == 2 {
                format!("{}.{}", self.raw_version, self.sp_build)
            } else {
                self.raw_version
            }
        } else {
            String::new()
        };

        WimImageInfo {
            index: self.index,
            name: self.name,
            description: self.description,
            architecture: self.architecture,
            version,
            total_bytes: self.total_bytes,
        }
    }
}

fn parse_byte_count(val: &str) -> u64 {
    let digits: String = val
        .split_whitespace()
        .next()
        .unwrap_or("")
        .chars()
        .filter(|c| c.is_ascii_digit())
        .collect();
    digits.parse::<u64>().unwrap_or(0)
}

/// Parses `wimlib-imagex info <file>` output into a `WimArchiveSummary`.
pub fn parse_wimlib_info(output: &str, path: &Path, file_bytes: u64) -> WimArchiveSummary {
    let mut compression = String::from("Unknown");
    let mut images: Vec<WimImageInfo> = Vec::new();
    let mut current: Option<PartialImage> = None;
    let mut in_images = false;

    for raw_line in output.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if line.eq_ignore_ascii_case("Available Images:") {
            in_images = true;
            continue;
        }

        let Some((raw_key, raw_val)) = line.split_once(':') else {
            continue;
        };
        let key = raw_key.trim();
        let val = raw_val.trim();

        if !in_images && current.is_none() {
            if key.eq_ignore_ascii_case("Compression") && !val.is_empty() {
                compression = val.to_string();
            }
            if !key.eq_ignore_ascii_case("Index") {
                continue;
            }
        }

        if key.eq_ignore_ascii_case("Index") {
            in_images = true;
            if let Some(prev) = current.take() {
                images.push(prev.finalize());
            }
            if let Ok(idx) = val.parse::<u32>() {
                current = Some(PartialImage {
                    index: idx,
                    ..Default::default()
                });
            }
            continue;
        }

        let Some(ref mut img) = current else {
            continue;
        };

        if key.eq_ignore_ascii_case("Name")
            || (key.eq_ignore_ascii_case("Display Name") && img.name.is_empty())
        {
            img.name = val.to_string();
        } else if key.eq_ignore_ascii_case("Description")
            || (key.eq_ignore_ascii_case("Display Description") && img.description.is_empty())
        {
            img.description = val.to_string();
        } else if key.eq_ignore_ascii_case("Architecture") {
            img.architecture = val.to_string();
        } else if key.eq_ignore_ascii_case("Major Version") {
            img.major = val.to_string();
        } else if key.eq_ignore_ascii_case("Minor Version") {
            img.minor = val.to_string();
        } else if key.eq_ignore_ascii_case("Build") {
            img.build = val.to_string();
        } else if key.eq_ignore_ascii_case("Service Pack Build")
            || key.eq_ignore_ascii_case("ServicePack Build")
        {
            img.sp_build = val.to_string();
        } else if key.eq_ignore_ascii_case("Version") {
            img.raw_version = val.to_string();
        } else if key.eq_ignore_ascii_case("Total Bytes") {
            img.total_bytes = parse_byte_count(val);
        }
    }

    if let Some(last) = current.take() {
        images.push(last.finalize());
    }

    WimArchiveSummary {
        path: path.to_path_buf(),
        file_bytes,
        compression,
        images,
    }
}

fn parse_dism_wim_info(output: &str, path: &Path, file_bytes: u64) -> WimArchiveSummary {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let compression = if ext == "esd" {
        "LZMS (ESD)".to_string()
    } else {
        "LZX/XPRESS (WIM)".to_string()
    };

    let mut images: Vec<WimImageInfo> = Vec::new();
    let mut current: Option<PartialImage> = None;

    for raw_line in output.lines() {
        let line = raw_line.trim();
        let Some((raw_key, raw_val)) = line.split_once(':') else {
            continue;
        };
        let key = raw_key.trim();
        let val = raw_val.trim();

        if key.eq_ignore_ascii_case("Index") {
            if let Some(prev) = current.take() {
                images.push(prev.finalize());
            }
            if let Ok(idx) = val.parse::<u32>() {
                current = Some(PartialImage {
                    index: idx,
                    ..Default::default()
                });
            }
            continue;
        }

        let Some(ref mut img) = current else {
            continue;
        };

        if key.eq_ignore_ascii_case("Name") {
            img.name = val.to_string();
        } else if key.eq_ignore_ascii_case("Description") {
            img.description = val.to_string();
        } else if key.eq_ignore_ascii_case("Architecture") {
            img.architecture = val.to_string();
        } else if key.eq_ignore_ascii_case("Version") {
            img.raw_version = val.to_string();
        } else if key.eq_ignore_ascii_case("ServicePack Build")
            || key.eq_ignore_ascii_case("Service Pack Build")
        {
            img.sp_build = val.to_string();
        } else if key.eq_ignore_ascii_case("Size") {
            img.total_bytes = parse_byte_count(val);
        }
    }

    if let Some(last) = current.take() {
        images.push(last.finalize());
    }

    WimArchiveSummary {
        path: path.to_path_buf(),
        file_bytes,
        compression,
        images,
    }
}

fn inspect_wim_file(
    tools: &ToolPaths,
    wim_path: &Path,
    display_path: &Path,
) -> Result<WimArchiveSummary, String> {
    let file_bytes = std::fs::metadata(wim_path)
        .map_err(|e| format!("Failed to stat '{}': {e}", wim_path.display()))?
        .len();

    if let Some(ref wimlib) = tools.wimlib {
        let out = new_hidden_command(wimlib)
            .args([
                "info".to_string(),
                wim_path.to_string_lossy().to_string(),
            ])
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("Failed to run wimlib-imagex info: {e}"))?;

        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(format!(
                "wimlib-imagex info failed for '{}': {err}",
                wim_path.display()
            ));
        }

        let text = String::from_utf8_lossy(&out.stdout);
        let summary = parse_wimlib_info(&text, display_path, file_bytes);
        if summary.images.is_empty() {
            return Err(format!(
                "wimlib-imagex info returned 0 images for '{}'",
                wim_path.display()
            ));
        }
        return Ok(summary);
    }

    // Fallback to DISM /English /Get-WimInfo if wimlib-imagex.exe is missing.
    let wim_arg = format!("/WimFile:{}", wim_path.display());
    let out = new_hidden_command(&tools.dism)
        .args(["/English", "/Get-WimInfo", &wim_arg])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("Failed to run dism /Get-WimInfo: {e}"))?;

    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        return Err(format!(
            "DISM /Get-WimInfo failed for '{}': {} {}",
            wim_path.display(),
            err,
            stdout
        ));
    }

    let text = String::from_utf8_lossy(&out.stdout);
    let mut summary = parse_dism_wim_info(&text, display_path, file_bytes);

    // Enrich architecture and version per-index if list output omitted them.
    for img in &mut summary.images {
        let idx_arg = format!("/Index:{}", img.index);
        if let Ok(detail) = new_hidden_command(&tools.dism)
            .args(["/English", "/Get-WimInfo", &wim_arg, &idx_arg])
            .stdin(Stdio::null())
            .output()
        {
            if detail.status.success() {
                let dtxt = String::from_utf8_lossy(&detail.stdout);
                let parsed = parse_dism_wim_info(&dtxt, display_path, file_bytes);
                if let Some(first) = parsed.images.into_iter().next() {
                    if !first.architecture.is_empty() {
                        img.architecture = first.architecture;
                    }
                    if !first.version.is_empty() {
                        img.version = first.version;
                    }
                }
            }
        }
    }

    Ok(summary)
}

/// Inspects a `.wim`, `.esd`, `.swm`, or `.iso` (mounted read-only via PowerShell in a RAII guard).
pub fn inspect_wim_or_iso(cfg: &StudioConfig, path: &Path) -> Result<WimArchiveSummary, String> {
    if !path.is_file() {
        return Err(format!("Image file not found: '{}'", path.display()));
    }

    let tools = ToolPaths::discover(&cfg.work_root);
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    match ext.as_str() {
        "wim" | "esd" | "swm" => inspect_wim_file(&tools, path, path),
        "iso" => {
            let guard = IsoMountGuard::mount_readonly(&tools.powershell, path)?;
            let sources = guard.root().join("sources");
            let candidate = ["install.esd", "install.wim", "install.swm"]
                .iter()
                .map(|name| sources.join(name))
                .find(|p| p.is_file())
                .ok_or_else(|| {
                    format!(
                        "No sources\\install.esd or sources\\install.wim found inside '{}'",
                        path.display()
                    )
                })?;
            inspect_wim_file(&tools, &candidate, path)
        }
        _ => Err(format!(
            "Unsupported archive extension for '{}'; expected .iso, .wim, .esd, or .swm",
            path.display()
        )),
    }
}

fn normalize_wim_dest(dest_in_wim: &str) -> String {
    let replaced = dest_in_wim.trim().replace('\\', "/");
    let trimmed = replaced.trim_start_matches('/').trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_string()
    } else {
        format!("/{trimmed}")
    }
}

fn trim_trailing_dir_sep(raw: &str) -> String {
    let s = raw.trim();
    // Preserve bare drive roots like `C:\` or `C:/`
    let bytes = s.as_bytes();
    if bytes.len() == 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && (bytes[2] == b'\\' || bytes[2] == b'/') {
        return s.to_string();
    }
    s.trim_end_matches(['\\', '/']).to_string()
}

fn format_wimlib_quote(val: &str) -> Result<String, String> {
    if !val.contains('\'') {
        Ok(format!("'{val}'"))
    } else if !val.contains('"') {
        Ok(format!("\"{val}\""))
    } else {
        Err(format!(
            "Path cannot contain both single and double quotes for wimlib --command: '{val}'"
        ))
    }
}

/// Formats a safe `wimlib-imagex update --command=...` `add` directive with proper quoting.
pub fn build_wimlib_add_command(src_dir: &Path, dest_in_wim: &str) -> Result<String, String> {
    let norm_dest = normalize_wim_dest(dest_in_wim);
    let src_raw = src_dir.to_string_lossy();
    let src_clean = trim_trailing_dir_sep(&src_raw);
    if src_clean.is_empty() {
        return Err("Source path cannot be empty".to_string());
    }
    Ok(format!(
        "add {} {}",
        format_wimlib_quote(&src_clean)?,
        format_wimlib_quote(&norm_dest)?
    ))
}

/// Injects a directory or file directly into a `.wim` image via `wimlib-imagex update` (~2s, zero mount).
pub fn wimlib_inject_dir(
    cfg: &StudioConfig,
    wim_path: &Path,
    image_index: u32,
    src_dir: &Path,
    dest_in_wim: &str,
    tx: &Sender<JobEvent>,
    cancel: &Arc<AtomicBool>,
) -> JobSummary {
    let started = Instant::now();
    let job_name = "wimlib Inject Dir".to_string();

    if cancel.load(Ordering::Relaxed) {
        return JobSummary {
            job_name,
            success: false,
            duration_secs: started.elapsed().as_secs_f64(),
            output_iso: None,
            output_bytes: None,
            output_sha256: None,
            fits_8gb_rufus: None,
            message: "Cancelled before starting.".to_string(),
        };
    }

    if !wim_path.is_file() {
        return JobSummary {
            job_name,
            success: false,
            duration_secs: started.elapsed().as_secs_f64(),
            output_iso: None,
            output_bytes: None,
            output_sha256: None,
            fits_8gb_rufus: None,
            message: format!("WIM file not found: '{}'", wim_path.display()),
        };
    }

    let is_esd = wim_path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.eq_ignore_ascii_case("esd"))
        .unwrap_or(false);
    if is_esd {
        let msg = "Solid .esd archives are read-only in wimlib-imagex and cannot be mutated in-place. Use the ~45s $OEM$ Fast Patch Engine instead, or export the ESD to a writable .wim, run Inject Dir, and export back to .esd via wimlib_export_esd.".to_string();
        emit_log(Some(tx), LogLevel::Error, &msg);
        return JobSummary {
            job_name,
            success: false,
            duration_secs: started.elapsed().as_secs_f64(),
            output_iso: None,
            output_bytes: None,
            output_sha256: None,
            fits_8gb_rufus: None,
            message: msg,
        };
    }

    if !src_dir.exists() {
        return JobSummary {
            job_name,
            success: false,
            duration_secs: started.elapsed().as_secs_f64(),
            output_iso: None,
            output_bytes: None,
            output_sha256: None,
            fits_8gb_rufus: None,
            message: format!("Source path not found: '{}'", src_dir.display()),
        };
    }

    let tools = ToolPaths::discover(&cfg.work_root);
    let Some(wimlib) = tools.wimlib else {
        return JobSummary {
            job_name,
            success: false,
            duration_secs: started.elapsed().as_secs_f64(),
            output_iso: None,
            output_bytes: None,
            output_sha256: None,
            fits_8gb_rufus: None,
            message: "wimlib-imagex.exe not found in work_root\\wimlib or system PATH.".to_string(),
        };
    };

    let norm_dest = normalize_wim_dest(dest_in_wim);
    let add_cmd = match build_wimlib_add_command(src_dir, dest_in_wim) {
        Ok(cmd) => cmd,
        Err(msg) => {
            emit_log(Some(tx), LogLevel::Error, &msg);
            return JobSummary {
                job_name,
                success: false,
                duration_secs: started.elapsed().as_secs_f64(),
                output_iso: None,
                output_bytes: None,
                output_sha256: None,
                fits_8gb_rufus: None,
                message: msg,
            };
        }
    };
    let threads = cfg.features.wimlib_threads.max(1);

    emit_log(
        Some(tx),
        LogLevel::Step,
        format!(
            "[wimlib] Injecting '{}' -> '{}:{}' ({}) using {} threads...",
            src_dir.display(),
            wim_path.display(),
            image_index,
            norm_dest,
            threads
        ),
    );
    emit_progress(Some(tx), "wimlib-update", 0.1);

    let args = vec![
        "update".to_string(),
        wim_path.to_string_lossy().to_string(),
        image_index.to_string(),
        format!("--threads={threads}"),
        format!("--command={add_cmd}"),
    ];

    match run_command_streaming_with_progress(
        &wimlib,
        &args,
        None,
        Some(tx),
        ("wimlib-update", 0.1, 0.85),
        cancel,
    ) {
        Ok(res) if res.cancelled => JobSummary {
            job_name,
            success: false,
            duration_secs: started.elapsed().as_secs_f64(),
            output_iso: None,
            output_bytes: None,
            output_sha256: None,
            fits_8gb_rufus: None,
            message: "wimlib update cancelled by user.".to_string(),
        },
        Ok(res) if res.exit_code == 0 => {
            emit_progress(Some(tx), "wimlib-update", 1.0);
            let bytes = std::fs::metadata(wim_path).map(|m| m.len()).ok();
            let msg = format!(
                "Injected '{}' into '{}' (index {}, dest '{}') in {:.2}s",
                src_dir.display(),
                wim_path.display(),
                image_index,
                norm_dest,
                started.elapsed().as_secs_f64()
            );
            emit_log(Some(tx), LogLevel::Success, &msg);
            JobSummary {
                job_name,
                success: true,
                duration_secs: started.elapsed().as_secs_f64(),
                output_iso: None,
                output_bytes: bytes,
                output_sha256: None,
                fits_8gb_rufus: None,
                message: msg,
            }
        }
        Ok(res) => {
            let err_tail = res.stderr_lines.join(" | ");
            let msg = format!(
                "wimlib-imagex update failed (exit {}): {}",
                res.exit_code, err_tail
            );
            emit_log(Some(tx), LogLevel::Error, &msg);
            JobSummary {
                job_name,
                success: false,
                duration_secs: started.elapsed().as_secs_f64(),
                output_iso: None,
                output_bytes: None,
                output_sha256: None,
                fits_8gb_rufus: None,
                message: msg,
            }
        }
        Err(e) => {
            emit_log(Some(tx), LogLevel::Error, &e);
            JobSummary {
                job_name,
                success: false,
                duration_secs: started.elapsed().as_secs_f64(),
                output_iso: None,
                output_bytes: None,
                output_sha256: None,
                fits_8gb_rufus: None,
                message: e,
            }
        }
    }
}

/// Exports a WIM image to a multi-threaded solid LZMS `.esd` archive via `wimlib-imagex export`.
pub fn wimlib_export_esd(
    cfg: &StudioConfig,
    wim_path: &Path,
    image_index: u32,
    out_esd: &Path,
    tx: &Sender<JobEvent>,
    cancel: &Arc<AtomicBool>,
) -> JobSummary {
    let started = Instant::now();
    let job_name = "wimlib Export LZMS ESD".to_string();

    if cancel.load(Ordering::Relaxed) {
        return JobSummary {
            job_name,
            success: false,
            duration_secs: started.elapsed().as_secs_f64(),
            output_iso: None,
            output_bytes: None,
            output_sha256: None,
            fits_8gb_rufus: None,
            message: "Cancelled before starting.".to_string(),
        };
    }

    if !wim_path.is_file() {
        return JobSummary {
            job_name,
            success: false,
            duration_secs: started.elapsed().as_secs_f64(),
            output_iso: None,
            output_bytes: None,
            output_sha256: None,
            fits_8gb_rufus: None,
            message: format!("Source WIM/ESD not found: '{}'", wim_path.display()),
        };
    }

    let tools = ToolPaths::discover(&cfg.work_root);
    let Some(wimlib) = tools.wimlib else {
        return JobSummary {
            job_name,
            success: false,
            duration_secs: started.elapsed().as_secs_f64(),
            output_iso: None,
            output_bytes: None,
            output_sha256: None,
            fits_8gb_rufus: None,
            message: "wimlib-imagex.exe not found in work_root\\wimlib or system PATH.".to_string(),
        };
    };

    if let Some(parent) = out_esd.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            return JobSummary {
                job_name,
                success: false,
                duration_secs: started.elapsed().as_secs_f64(),
                output_iso: None,
                output_bytes: None,
                output_sha256: None,
                fits_8gb_rufus: None,
                message: format!("Failed to create output directory: {e}"),
            };
        }
    }

    // Export to a temporary sibling file so existing `out_esd` isn't appended to or corrupted on cancel.
    let tmp_esd = out_esd.with_extension("esd.tmp");
    if tmp_esd.exists() {
        let _ = std::fs::remove_file(&tmp_esd);
    }

    let threads = cfg.features.wimlib_threads.max(1);
    emit_log(
        Some(tx),
        LogLevel::Step,
        format!(
            "[wimlib] Exporting '{}:{}' -> '{}' (--solid --threads={threads})...",
            wim_path.display(),
            image_index,
            out_esd.display()
        ),
    );
    emit_progress(Some(tx), "wimlib-export-esd", 0.05);

    let args = vec![
        "export".to_string(),
        wim_path.to_string_lossy().to_string(),
        image_index.to_string(),
        tmp_esd.to_string_lossy().to_string(),
        "--solid".to_string(),
        format!("--threads={threads}"),
    ];

    let res = match run_command_streaming_with_progress(
        &wimlib,
        &args,
        None,
        Some(tx),
        ("wimlib-export-esd", 0.05, 0.85),
        cancel,
    ) {
        Ok(r) => r,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp_esd);
            emit_log(Some(tx), LogLevel::Error, &e);
            return JobSummary {
                job_name,
                success: false,
                duration_secs: started.elapsed().as_secs_f64(),
                output_iso: None,
                output_bytes: None,
                output_sha256: None,
                fits_8gb_rufus: None,
                message: e,
            };
        }
    };

    if res.cancelled {
        let _ = std::fs::remove_file(&tmp_esd);
        return JobSummary {
            job_name,
            success: false,
            duration_secs: started.elapsed().as_secs_f64(),
            output_iso: None,
            output_bytes: None,
            output_sha256: None,
            fits_8gb_rufus: None,
            message: "wimlib ESD export cancelled by user.".to_string(),
        };
    }

    if res.exit_code != 0 {
        let _ = std::fs::remove_file(&tmp_esd);
        let msg = format!(
            "wimlib-imagex export failed (exit {}): {}",
            res.exit_code,
            res.stderr_lines.join(" | ")
        );
        emit_log(Some(tx), LogLevel::Error, &msg);
        return JobSummary {
            job_name,
            success: false,
            duration_secs: started.elapsed().as_secs_f64(),
            output_iso: None,
            output_bytes: None,
            output_sha256: None,
            fits_8gb_rufus: None,
            message: msg,
        };
    }

    #[allow(clippy::permissions_set_readonly_false)]
    if out_esd.exists() {
        if let Ok(meta) = std::fs::metadata(out_esd) {
            let mut perms = meta.permissions();
            if perms.readonly() {
                perms.set_readonly(false);
                let _ = std::fs::set_permissions(out_esd, perms);
            }
        }
    }

    if let Err(e) = std::fs::rename(&tmp_esd, out_esd) {
        let _ = std::fs::remove_file(&tmp_esd);
        return JobSummary {
            job_name,
            success: false,
            duration_secs: started.elapsed().as_secs_f64(),
            output_iso: None,
            output_bytes: None,
            output_sha256: None,
            fits_8gb_rufus: None,
            message: format!("Failed to finalize '{}': {e}", out_esd.display()),
        };
    }

    emit_progress(Some(tx), "wimlib-export-esd", 0.95);
    let out_bytes = std::fs::metadata(out_esd).map(|m| m.len()).ok();
    let out_sha = sha256_file(out_esd).ok();
    emit_progress(Some(tx), "wimlib-export-esd", 1.0);

    let msg = format!(
        "Exported solid LZMS ESD to '{}' in {:.1}s",
        out_esd.display(),
        started.elapsed().as_secs_f64()
    );
    emit_log(Some(tx), LogLevel::Success, &msg);

    JobSummary {
        job_name,
        success: true,
        duration_secs: started.elapsed().as_secs_f64(),
        output_iso: None,
        output_bytes: out_bytes,
        output_sha256: out_sha,
        fits_8gb_rufus: None,
        message: msg,
    }
}

/// Runs `cfg.work_root\Build-DarkSkullV3.ps1` via PowerShell 5.1 with live log streaming,
/// then parses `Windows11-Dark-Skull-v3-Relatorio.json`.
pub fn run_full_v34_build(
    cfg: &StudioConfig,
    tx: &Sender<JobEvent>,
    cancel: &Arc<AtomicBool>,
) -> JobSummary {
    let started = Instant::now();
    let job_name = "Full Dark Skull v3.4 Build".to_string();

    if cancel.load(Ordering::Relaxed) {
        return JobSummary {
            job_name,
            success: false,
            duration_secs: started.elapsed().as_secs_f64(),
            output_iso: None,
            output_bytes: None,
            output_sha256: None,
            fits_8gb_rufus: None,
            message: "Cancelled before starting.".to_string(),
        };
    }

    let script = cfg.work_root.join("Build-DarkSkullV3.ps1");
    if !script.is_file() {
        return JobSummary {
            job_name,
            success: false,
            duration_secs: started.elapsed().as_secs_f64(),
            output_iso: None,
            output_bytes: None,
            output_sha256: None,
            fits_8gb_rufus: None,
            message: format!("Build script not found: '{}'", script.display()),
        };
    }

    let tools = ToolPaths::discover(&cfg.work_root);
    emit_log(
        Some(tx),
        LogLevel::Step,
        format!(
            "[Full Build] Launching '{}' (this full DISM/LCU/ESD pipeline typically takes 40-60 min)...",
            script.display()
        ),
    );
    emit_progress(Some(tx), "Launching Build-DarkSkullV3.ps1", 0.01);

    let args = vec![
        "-NoProfile".to_string(),
        "-ExecutionPolicy".to_string(),
        "Bypass".to_string(),
        "-File".to_string(),
        script.to_string_lossy().to_string(),
        "-SourceIso".to_string(),
        cfg.source_iso.to_string_lossy().to_string(),
        "-TargetIso".to_string(),
        cfg.target_iso.to_string_lossy().to_string(),
        "-WorkRoot".to_string(),
        cfg.work_root.to_string_lossy().to_string(),
        "-OutputDirectory".to_string(),
        cfg.output_dir.to_string_lossy().to_string(),
    ];

    let res = match run_command_streaming_impl(
        &tools.powershell,
        &args,
        Some(&cfg.work_root),
        Some(tx),
        None,
        true,
        cancel,
    ) {
        Ok(r) => r,
        Err(e) => {
            emit_log(Some(tx), LogLevel::Error, &e);
            return JobSummary {
                job_name,
                success: false,
                duration_secs: started.elapsed().as_secs_f64(),
                output_iso: None,
                output_bytes: None,
                output_sha256: None,
                fits_8gb_rufus: None,
                message: e,
            };
        }
    };

    if res.cancelled {
        emit_log(
            Some(tx),
            LogLevel::Warning,
            "Build cancelled! If DISM was mid-mount, run Rescue DISM Mounts before retrying.",
        );
        return JobSummary {
            job_name,
            success: false,
            duration_secs: started.elapsed().as_secs_f64(),
            output_iso: None,
            output_bytes: None,
            output_sha256: None,
            fits_8gb_rufus: None,
            message: "Full build cancelled by user.".to_string(),
        };
    }

    if res.exit_code != 0 {
        let err_tail = res
            .stderr_lines
            .iter()
            .rev()
            .take(4)
            .cloned()
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join(" | ");
        let msg = format!(
            "Build-DarkSkullV3.ps1 failed (exit {}): {}",
            res.exit_code, err_tail
        );
        emit_log(Some(tx), LogLevel::Error, &msg);
        return JobSummary {
            job_name,
            success: false,
            duration_secs: started.elapsed().as_secs_f64(),
            output_iso: None,
            output_bytes: None,
            output_sha256: None,
            fits_8gb_rufus: None,
            message: msg,
        };
    }

    let report_path = cfg.output_dir.join("Windows11-Dark-Skull-v3-Relatorio.json");
    let mut output_iso = if cfg.target_iso.is_file() {
        Some(cfg.target_iso.clone())
    } else {
        None
    };
    let mut output_bytes = output_iso
        .as_ref()
        .and_then(|p| std::fs::metadata(p).ok().map(|m| m.len()));
    let mut output_sha256: Option<String> = None;
    let mut fits_8gb_rufus: Option<bool> = None;
    let mut report_passed = true;

    if let Ok(raw) = std::fs::read_to_string(&report_path) {
        let clean = raw.trim_start_matches('\u{FEFF}');
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(clean) {
            if let Some(p) = val.get("OutputIso").and_then(|v| v.as_str()) {
                output_iso = Some(PathBuf::from(p));
            }
            if let Some(b) = val.get("OutputBytes").and_then(|v| v.as_u64()) {
                output_bytes = Some(b);
            }
            if let Some(h) = val.get("OutputSha256").and_then(|v| v.as_str()) {
                output_sha256 = Some(h.to_string());
            }
            if let Some(f) = val.get("Fits8GbUsbRufus").and_then(|v| v.as_bool()) {
                fits_8gb_rufus = Some(f);
            }
            if let Some(passed) = val.get("Passed").and_then(|v| v.as_bool()) {
                report_passed = passed;
            }
        }
    }

    if output_sha256.is_none() {
        if let Some(ref iso) = output_iso {
            if iso.is_file() {
                output_sha256 = sha256_file(iso).ok();
            }
        }
    }

    emit_progress(Some(tx), "VerifiedAndPublished", 1.0);
    let msg = if report_passed {
        format!(
            "Dark Skull v3.4 full build completed in {:.1}s",
            started.elapsed().as_secs_f64()
        )
    } else {
        "Build script exited 0 but Relatorio.json reported Passed=false".to_string()
    };
    emit_log(
        Some(tx),
        if report_passed {
            LogLevel::Success
        } else {
            LogLevel::Error
        },
        &msg,
    );

    JobSummary {
        job_name,
        success: report_passed,
        duration_secs: started.elapsed().as_secs_f64(),
        output_iso,
        output_bytes,
        output_sha256,
        fits_8gb_rufus,
        message: msg,
    }
}

fn is_mount_dir_key(raw_key: &str) -> bool {
    let key = raw_key.trim();
    if key.eq_ignore_ascii_case("Mount Dir") || key.eq_ignore_ascii_case("Mount Directory") {
        return true;
    }
    let lower = key.to_lowercase();
    lower == "diretório de montagem"
        || lower == "diretorio de montagem"
        || (lower.starts_with("diret") && lower.contains("montagem"))
}

/// Parses DISM `/Get-MountedWimInfo` or `/Get-MountedImageInfo` output (English or PT-BR, UTF-8 or CP850-lossy).
pub fn parse_dism_mount_dirs(output: &str) -> Vec<String> {
    let mut dirs = Vec::new();
    for line in output.lines() {
        if let Some((k, v)) = line.split_once(':') {
            if is_mount_dir_key(k) {
                let dir = v.trim();
                if !dir.is_empty() {
                    dirs.push(dir.to_string());
                }
            }
        }
    }
    dirs
}

/// Parses `reg.exe query HKLM` / `reg.exe query HKU` output for mounted `W11Dark*` top-level offline hives.
pub fn parse_stale_w11dark_hives(query_output: &str) -> Vec<String> {
    let mut hives = Vec::new();
    for line in query_output.lines() {
        let key = line.trim();
        let valid_root = key.starts_with("HKEY_LOCAL_MACHINE\\")
            || key.starts_with("HKEY_USERS\\")
            || key.starts_with("HKLM\\")
            || key.starts_with("HKU\\");
        if !valid_root || key.contains(char::is_whitespace) {
            continue;
        }
        let mut parts = key.split('\\');
        let _root = parts.next();
        let leaf = parts.next().unwrap_or("");
        if parts.next().is_none() && leaf.to_ascii_lowercase().starts_with("w11dark") {
            hives.push(key.to_string());
        }
    }
    hives
}

/// Discards all stale DISM mounts, runs `/Cleanup-Mountpoints`, unloads stale `W11Dark*`
/// offline registry hives, and dismounts attached source/target ISOs.
pub fn rescue_dism_mounts(cfg: &StudioConfig, tx: &Sender<JobEvent>) -> JobSummary {
    let started = Instant::now();
    let job_name = "Rescue DISM Mounts & Hives".to_string();
    let tools = ToolPaths::discover(&cfg.work_root);
    let dummy_cancel = Arc::new(AtomicBool::new(false));
    let mut errors: Vec<String> = Vec::new();
    let mut discarded_count = 0usize;
    let mut unloaded_hives = 0usize;
    let mut dismounted_isos = 0usize;

    emit_log(
        Some(tx),
        LogLevel::Step,
        "[Rescue 1/4] Querying mounted WIM directories via DISM...",
    );
    emit_progress(Some(tx), "Querying DISM mounts", 0.15);

    if !tools.dism.is_file() {
        errors.push(format!("dism.exe not found at '{}'", tools.dism.display()));
    } else {
        match run_command_streaming(
            &tools.dism,
            &["/English".to_string(), "/Get-MountedWimInfo".to_string()],
            None,
            Some(tx),
            &dummy_cancel,
        ) {
            Ok(info) => {
                let combined = info.stdout_lines.join("\n");
                let mount_dirs = parse_dism_mount_dirs(&combined);
                if info.exit_code != 0 && mount_dirs.is_empty() {
                    errors.push(format!(
                        "DISM /Get-MountedWimInfo exited with {}",
                        info.exit_code
                    ));
                }

                for dir in mount_dirs {
                    emit_log(
                        Some(tx),
                        LogLevel::Step,
                        format!("Discarding mounted WIM dir: {dir}"),
                    );
                    let args = vec![
                        "/English".to_string(),
                        "/Unmount-Image".to_string(),
                        format!("/MountDir:{dir}"),
                        "/Discard".to_string(),
                    ];
                    match run_command_streaming(&tools.dism, &args, None, Some(tx), &dummy_cancel)
                    {
                        Ok(r) if r.exit_code == 0 => discarded_count += 1,
                        Ok(r) => errors.push(format!(
                            "DISM /Discard '{dir}' failed (exit {})",
                            r.exit_code
                        )),
                        Err(e) => errors.push(e),
                    }
                }
            }
            Err(e) => errors.push(e),
        }

        emit_log(
            Some(tx),
            LogLevel::Step,
            "[Rescue 2/4] Running DISM /Cleanup-Mountpoints...",
        );
        emit_progress(Some(tx), "Cleaning mountpoints", 0.45);
        match run_command_streaming(
            &tools.dism,
            &["/English".to_string(), "/Cleanup-Mountpoints".to_string()],
            None,
            Some(tx),
            &dummy_cancel,
        ) {
            Ok(r) if r.exit_code == 0 => {}
            Ok(r) => errors.push(format!("DISM /Cleanup-Mountpoints failed (exit {})", r.exit_code)),
            Err(e) => errors.push(e),
        }
    }

    emit_log(
        Some(tx),
        LogLevel::Step,
        "[Rescue 3/4] Checking for stale HKLM\\W11Dark* and HKU\\W11Dark* registry hives...",
    );
    emit_progress(Some(tx), "Unloading stale registry hives", 0.70);
    let reg_exe = PathBuf::from(r"C:\Windows\System32\reg.exe");
    if !reg_exe.is_file() {
        errors.push("reg.exe not found in System32".to_string());
    } else {
        for root_hive in ["HKLM", "HKU"] {
            match new_hidden_command(&reg_exe)
                .args(["query", root_hive])
                .stdin(Stdio::null())
                .output()
            {
                Ok(q) => {
                    let text = String::from_utf8_lossy(&q.stdout);
                    for key in parse_stale_w11dark_hives(&text) {
                        emit_log(
                            Some(tx),
                            LogLevel::Warning,
                            format!("Unloading stale registry hive: {key}"),
                        );
                        match new_hidden_command(&reg_exe)
                            .args(["unload", &key])
                            .stdin(Stdio::null())
                            .output()
                        {
                            Ok(u) if u.status.success() => unloaded_hives += 1,
                            Ok(u) => {
                                let err = String::from_utf8_lossy(&u.stderr).trim().to_string();
                                let out = String::from_utf8_lossy(&u.stdout).trim().to_string();
                                errors.push(format!(
                                    "reg unload '{key}' failed: {} {}",
                                    err, out
                                ));
                            }
                            Err(e) => errors.push(format!("reg unload '{key}' failed: {e}")),
                        }
                    }
                }
                Err(e) => errors.push(format!("reg query {root_hive} failed: {e}")),
            }
        }
    }

    emit_log(
        Some(tx),
        LogLevel::Step,
        "[Rescue 4/4] Dismounting attached source/target ISOs if mounted...",
    );
    emit_progress(Some(tx), "Dismounting ISOs", 0.90);
    let candidate_iso = cfg
        .work_root
        .join("Windows11-DarkSkull-FastPatch.candidate.iso");
    for iso in [&cfg.source_iso, &cfg.target_iso, &candidate_iso] {
        if !iso.is_file() || !tools.powershell.is_file() {
            continue;
        }
        let ps = r#"
$p = [IO.Path]::GetFullPath($env:DS_ISO_PATH)
$img = Get-DiskImage -ImagePath $p -ErrorAction SilentlyContinue
if ($img -and $img.Attached) {
    Dismount-DiskImage -ImagePath $p -ErrorAction Stop | Out-Null
    Write-Output 'DISMOUNTED'
}
"#;
        match new_hidden_command(&tools.powershell)
            .env("DS_ISO_PATH", iso)
            .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", ps])
            .stdin(Stdio::null())
            .output()
        {
            Ok(out) => {
                let stdout = String::from_utf8_lossy(&out.stdout);
                if stdout.contains("DISMOUNTED") {
                    dismounted_isos += 1;
                    emit_log(
                        Some(tx),
                        LogLevel::Info,
                        format!("Dismounted ISO: {}", iso.display()),
                    );
                } else if !out.status.success() {
                    let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                    if !err.is_empty() {
                        errors.push(format!("Dismount '{}' failed: {err}", iso.display()));
                    }
                }
            }
            Err(e) => errors.push(format!("Failed querying ISO '{}': {e}", iso.display())),
        }
    }

    emit_progress(Some(tx), "Rescue complete", 1.0);
    let success = errors.is_empty();
    let msg = if success {
        format!(
            "Rescue completed: {discarded_count} WIM mount(s) discarded, {unloaded_hives} hive(s) unloaded, {dismounted_isos} ISO(s) dismounted."
        )
    } else {
        format!(
            "Rescue completed with {} warning(s): {}",
            errors.len(),
            errors.join("; ")
        )
    };
    emit_log(
        Some(tx),
        if success {
            LogLevel::Success
        } else {
            LogLevel::Warning
        },
        &msg,
    );

    JobSummary {
        job_name,
        success,
        duration_secs: started.elapsed().as_secs_f64(),
        output_iso: None,
        output_bytes: None,
        output_sha256: None,
        fits_8gb_rufus: None,
        message: msg,
    }
}

fn counter_is_zero(lines: &[&str], label: &str) -> bool {
    let mut found_zero = false;
    for line in lines {
        if let Some((_, after)) = line.split_once(label) {
            let digits: String = after
                .trim_start()
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect();
            if let Ok(val) = digits.parse::<u64>() {
                if val == 0 {
                    found_zero = true;
                } else {
                    return false;
                }
            }
        }
    }
    found_zero
}

fn is_payload_corrupt_detail_line(line: &str) -> bool {
    let mut search_from = 0usize;
    while let Some(pos) = line[search_from..].find("(p)") {
        let after_p = &line[search_from + pos + 3..];
        let trimmed = after_p.trim_start();
        // Must have at least one whitespace character between `(p)` and `CSI Payload Corrupt`
        if trimmed.len() < after_p.len() {
            if let Some(rest) = trimmed.strip_prefix("CSI Payload Corrupt") {
                let next_char = rest.chars().next();
                if !matches!(next_char, Some(c) if c.is_ascii_alphanumeric() || c == '_') {
                    return true;
                }
            }
        }
        search_from += pos + 3;
    }
    false
}

fn is_known_studio_effects_quirk(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    let Some(comp_idx) = lower.find("microsoft-windows-shell-controlcenter_") else {
        return false;
    };
    let after_comp = &lower[comp_idx..];
    let Some(ver_idx) = after_comp.find("_10.0.26100.1591_") else {
        return false;
    };
    let after_ver = &after_comp[ver_idx..];
    let icon_idx = after_ver
        .find("\\studioeffectstoasticon")
        .or_else(|| after_ver.find("/studioeffectstoasticon"));
    let Some(i_idx) = icon_idx else {
        return false;
    };
    after_ver[i_idx..].contains(".svg")
}

/// Native Rust port of the verified Win11 26H2 `ResetBase` DISM ScanHealth parser.
/// Returns `(is_upstream_quirk_only, payload_count, unknown_count)`.
pub fn test_scanhealth_log_is_upstream_quirk_only(log_text: &str) -> (bool, usize, usize) {
    let lines: Vec<&str> = log_text.lines().collect();

    let mumx_zero = counter_is_zero(&lines, "CBS MumX Corruption:");
    let cbs_mani_zero = counter_is_zero(&lines, "CBS Manifest Corruption:");
    let cbs_meta_zero = counter_is_zero(&lines, "CBS Metadata Corruption:");
    let csi_mani_zero = counter_is_zero(&lines, "CSI Manifest Corruption:");
    let csi_meta_zero = counter_is_zero(&lines, "CSI Metadata Corruption:");

    let mut payload_count = 0usize;
    let mut unknown_count = 0usize;

    for line in &lines {
        if is_payload_corrupt_detail_line(line) {
            payload_count += 1;
            if !is_known_studio_effects_quirk(line) {
                unknown_count += 1;
            }
        }
    }

    let is_quirk_only = mumx_zero
        && cbs_mani_zero
        && cbs_meta_zero
        && csi_mani_zero
        && csi_meta_zero
        && payload_count > 0
        && unknown_count == 0;

    (is_quirk_only, payload_count, unknown_count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_wimlib_info_multi_image() {
        let sample = r#"
WIM Information:
----------------
Path:           C:\Users\Drakksz\Documents\Windows.iso
GUID:           0x165915928053e70a3dd23b92fe135dcd
Version:        68864
Image Count:    2
Compression:    LZMS
Chunk Size:     131072 bytes
Part Number:    1/1
Boot Index:     0
Size:           6123456789 bytes
Attributes:     Solid, Relative path junction

Available Images:
-----------------
Index:                  1
Name:                   Windows 11 Home
Description:            Windows 11 Home
Directory Count:        31234
File Count:             145678
Total Bytes:            19234567890
Architecture:           x86_64
Major Version:          10
Minor Version:          0
Build:                  26300
Service Pack Build:     10251

Index:                  2
Name:                   Windows 11 Pro Dark Skull v3.4
Description:            Windows 11 Pro Dark Skull v3.4
Total Bytes:            21000000123
Architecture:           x86_64
Major Version:          10
Minor Version:          0
Build:                  26300
Service Pack Build:     10251
"#;

        let path = Path::new("C:\\test\\install.esd");
        let parsed = parse_wimlib_info(sample, path, 5_500_000_000);
        assert_eq!(parsed.compression, "LZMS");
        assert_eq!(parsed.file_bytes, 5_500_000_000);
        assert_eq!(parsed.images.len(), 2);

        assert_eq!(parsed.images[0].index, 1);
        assert_eq!(parsed.images[0].name, "Windows 11 Home");
        assert_eq!(parsed.images[0].architecture, "x86_64");
        assert_eq!(parsed.images[0].version, "10.0.26300.10251");
        assert_eq!(parsed.images[0].total_bytes, 19_234_567_890);

        assert_eq!(parsed.images[1].index, 2);
        assert_eq!(parsed.images[1].name, "Windows 11 Pro Dark Skull v3.4");
        assert_eq!(parsed.images[1].total_bytes, 21_000_000_123);
    }

    #[test]
    fn test_scanhealth_upstream_quirk_only_true() {
        let log = "\
2026-12-10 22:41:04, Info                  CBS    (p)\tCSI Payload Corrupt\t(n)\t\t\tamd64_microsoft-windows-shell-controlcenter_31bf3856ad364e35_10.0.26100.1591_none_b30a78578aa4fd41\\StudioEffectsToastIcon.svg
2026-12-10 22:41:04, Info                  CBS    (p)\tCSI Payload Corrupt\t(n)\t\t\tamd64_microsoft-windows-shell-controlcenter_31bf3856ad364e35_10.0.26100.1591_none_b30a78578aa4fd41\\StudioEffectsToastIcon.theme-dark.svg
2026-12-10 22:41:04, Info                  CBS    (p)\tCSI Payload Corrupt\t(n)\t\t\tamd64_microsoft-windows-shell-controlcenter_31bf3856ad364e35_10.0.26100.1591_none_b30a78578aa4fd41\\StudioEffectsToastIcon.contrast-white.svg
2026-12-10 22:41:04, Info                  CBS    (p)\tCSI Payload Corrupt\t(n)\t\t\tamd64_microsoft-windows-shell-controlcenter_31bf3856ad364e35_10.0.26100.1591_none_b30a78578aa4fd41\\StudioEffectsToastIcon.contrast-black.svg
2026-12-10 22:41:04, Info                  CBS    Total Detected Corruption:\t4
2026-12-10 22:41:04, Info                  CBS    \tCBS MumX Corruption:\t0
2026-12-10 22:41:04, Info                  CBS    \tCBS Manifest Corruption:\t0
2026-12-10 22:41:04, Info                  CBS    \tCBS Metadata Corruption:\t0
2026-12-10 22:41:04, Info                  CBS    \tCSI Manifest Corruption:\t0
2026-12-10 22:41:04, Info                  CBS    \tCSI Metadata Corruption:\t0
2026-12-10 22:41:04, Info                  CBS    \tCSI Payload Corruption:\t4
";
        let (is_quirk, payload_cnt, unknown_cnt) = test_scanhealth_log_is_upstream_quirk_only(log);
        assert!(is_quirk);
        assert_eq!(payload_cnt, 4);
        assert_eq!(unknown_cnt, 0);
    }

    #[test]
    fn test_scanhealth_real_corruption_false() {
        let log_unknown_payload = "\
2026-12-10 22:41:04, Info                  CBS    (p)\tCSI Payload Corrupt\t(n)\t\t\tamd64_microsoft-windows-shell-controlcenter_31bf3856ad364e35_10.0.26100.1591_none_b30a78578aa4fd41\\StudioEffectsToastIcon.svg
2026-12-10 22:41:04, Info                  CBS    (p)\tCSI Payload Corrupt\t(n)\t\t\tamd64_microsoft-windows-kernel-base_31bf3856ad364e35_10.0.26100.1_none_deadbeef\\ntoskrnl.exe
2026-12-10 22:41:04, Info                  CBS    \tCBS MumX Corruption:\t0
2026-12-10 22:41:04, Info                  CBS    \tCBS Manifest Corruption:\t0
2026-12-10 22:41:04, Info                  CBS    \tCBS Metadata Corruption:\t0
2026-12-10 22:41:04, Info                  CBS    \tCSI Manifest Corruption:\t0
2026-12-10 22:41:04, Info                  CBS    \tCSI Metadata Corruption:\t0
2026-12-10 22:41:04, Info                  CBS    \tCSI Payload Corruption:\t2
";
        let (is_quirk, payload_cnt, unknown_cnt) =
            test_scanhealth_log_is_upstream_quirk_only(log_unknown_payload);
        assert!(!is_quirk);
        assert_eq!(payload_cnt, 2);
        assert_eq!(unknown_cnt, 1);

        let log_manifest_corrupt = "\
2026-12-10 22:41:04, Info                  CBS    (p)\tCSI Payload Corrupt\t(n)\t\t\tamd64_microsoft-windows-shell-controlcenter_31bf3856ad364e35_10.0.26100.1591_none_b30a78578aa4fd41\\StudioEffectsToastIcon.svg
2026-12-10 22:41:04, Info                  CBS    \tCBS MumX Corruption:\t0
2026-12-10 22:41:04, Info                  CBS    \tCBS Manifest Corruption:\t1
2026-12-10 22:41:04, Info                  CBS    \tCBS Metadata Corruption:\t0
2026-12-10 22:41:04, Info                  CBS    \tCSI Manifest Corruption:\t0
2026-12-10 22:41:04, Info                  CBS    \tCSI Metadata Corruption:\t0
2026-12-10 22:41:04, Info                  CBS    \tCSI Payload Corruption:\t1
";
        let (is_quirk2, payload_cnt2, unknown_cnt2) =
            test_scanhealth_log_is_upstream_quirk_only(log_manifest_corrupt);
        assert!(!is_quirk2);
        assert_eq!(payload_cnt2, 1);
        assert_eq!(unknown_cnt2, 0);
    }

    #[test]
    fn test_wimlib_inject_dir_rejects_solid_esd() {
        let dir = tempfile::tempdir().expect("tempdir");
        let esd = dir.path().join("install.esd");
        std::fs::write(&esd, b"dummy").expect("write dummy esd");
        let src_dir = dir.path().join("src");
        std::fs::create_dir_all(&src_dir).expect("mkdir src");

        let mut cfg = StudioConfig::discover_default();
        cfg.work_root = dir.path().to_path_buf();
        let (tx, _rx) = std::sync::mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));

        let summary = wimlib_inject_dir(&cfg, &esd, 1, &src_dir, "/ProgramData/DarkSkull", &tx, &cancel);
        assert!(!summary.success);
        assert!(summary.message.contains("read-only"));
        assert!(summary.message.contains("$OEM$ Fast Patch"));
    }

    #[test]
    fn test_build_wimlib_add_command_quoting_and_spaces() {
        let cmd1 = build_wimlib_add_command(
            Path::new(r"C:\My Work\Dark Skull\Tools\"),
            r"\ProgramData\Dark Skull\My Tools\",
        )
        .expect("spaces command");
        assert_eq!(
            cmd1,
            r"add 'C:\My Work\Dark Skull\Tools' '/ProgramData/Dark Skull/My Tools'"
        );

        let cmd2 = build_wimlib_add_command(
            Path::new(r"C:\Users\D'Angelo\Tools"),
            r"/Program Files/D'Angelo App",
        )
        .expect("apostrophe command");
        assert_eq!(
            cmd2,
            r#"add "C:\Users\D'Angelo\Tools" "/Program Files/D'Angelo App""#
        );

        let root_cmd = build_wimlib_add_command(Path::new(r"R:\"), "/").expect("drive root");
        assert_eq!(root_cmd, r"add 'R:\' '/'");
    }

    #[test]
    fn test_parse_dism_mount_dirs_english_and_ptbr() {
        let sample_en = "\
Mount Dir : C:\\work\\mount1
Image File : C:\\work\\install.wim
Mount Dir : D:\\temp with spaces\\mount2
";
        assert_eq!(
            parse_dism_mount_dirs(sample_en),
            vec![
                r"C:\work\mount1".to_string(),
                r"D:\temp with spaces\mount2".to_string(),
            ]
        );

        let sample_pt = "\
Ferramenta de Gerenciamento
Diret\u{00F3}rio de Montagem : C:\\work\\mount_utf8
Diret\u{FFFD}rio de Montagem : C:\\work\\mount_cp850
Área de Trabalho : ignored
";
        assert_eq!(
            parse_dism_mount_dirs(sample_pt),
            vec![
                r"C:\work\mount_utf8".to_string(),
                r"C:\work\mount_cp850".to_string(),
            ]
        );
    }

    #[test]
    fn test_parse_stale_w11dark_hives_filters_safely() {
        let sample = "\
HKEY_LOCAL_MACHINE
    ServiceLastKnownStatus    REG_DWORD    0x2

HKEY_LOCAL_MACHINE\\SOFTWARE
HKEY_LOCAL_MACHINE\\W11DarkV3Software
HKEY_LOCAL_MACHINE\\W11DarkV3System\\SubKey
HKEY_USERS\\W11DarkV3Default
HKEY_USERS\\S-1-5-18
";
        assert_eq!(
            parse_stale_w11dark_hives(sample),
            vec![
                r"HKEY_LOCAL_MACHINE\W11DarkV3Software".to_string(),
                r"HKEY_USERS\W11DarkV3Default".to_string(),
            ]
        );
    }

    #[test]
    fn test_inspect_real_darkskull_iso_if_present() {
        let iso = Path::new(r"C:\Users\Drakksz\Documents\Windows11-26H2-Pro-DarkSkull-v3-ptBR-x64.iso");
        if !iso.is_file() {
            return;
        }
        let cfg = StudioConfig::discover_default();
        let summary = inspect_wim_or_iso(&cfg, iso).expect("inspect real DarkSkull v3.4 ISO");
        assert!(!summary.images.is_empty());
        let idx1 = &summary.images[0];
        assert_eq!(idx1.index, 1);
        assert_eq!(idx1.name, "Windows 11 Pro Dark Skull v3.4");
        assert!(
            idx1.version.contains("26300.10251"),
            "unexpected version '{}'",
            idx1.version
        );

        // Verify IsoMountGuard dismounted cleanly with 0 attached ISOs left behind
        let tools = ToolPaths::discover(&cfg.work_root);
        let out = new_hidden_command(&tools.powershell)
            .env("DS_ISO_PATH", iso)
            .args([
                "-NoProfile",
                "-ExecutionPolicy",
                "Bypass",
                "-Command",
                "$d = Get-DiskImage -ImagePath $env:DS_ISO_PATH -EA SilentlyContinue; if ($d -and $d.Attached) { 'ATTACHED' } else { 'DETACHED' }",
            ])
            .output()
            .expect("query diskimage");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("DETACHED"),
            "ISO remained attached after inspect_wim_or_iso: {stdout}"
        );
    }
}
