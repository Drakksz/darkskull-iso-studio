use crate::catalog::{download_asset, encode_utf16le_base64};
use crate::config::{
    format_bytes, write_text_strict, JobEvent, JobSummary, LogLevel, StudioConfig, ToolPaths,
    UsbDriveInfo, RUFUS_8GB_LIMIT_BYTES,
};
use crate::wim_engine::{
    emit_log, emit_progress, new_hidden_command, run_command_streaming, IsoMountGuard,
};
use serde_json::{Map, Value};
use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::{Duration, Instant};

const USB_FLASH_MARGIN_BYTES: u64 = 256 * 1024 * 1024;
const FAT32_MAX_FILE_BYTES: u64 = u32::MAX as u64;
const DRIVE_LETTER_CANDIDATES: [char; 11] = ['W', 'V', 'U', 'T', 'S', 'R', 'Q', 'P', 'O', 'N', 'M'];

struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.0.is_file() {
            let _ = fs::remove_file(&self.0);
        }
    }
}

fn default_powershell_path(cfg: Option<&StudioConfig>) -> PathBuf {
    if let Some(c) = cfg {
        let p = ToolPaths::discover(&c.work_root).powershell;
        if p.is_file() {
            return p;
        }
    }
    let sys_ps = PathBuf::from(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe");
    if sys_ps.is_file() {
        sys_ps
    } else {
        PathBuf::from("powershell.exe")
    }
}

fn clean_abs_path(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

fn make_usb_fail_summary(job_name: &str, started: Instant, msg: impl Into<String>) -> JobSummary {
    JobSummary {
        job_name: job_name.to_string(),
        success: false,
        duration_secs: started.elapsed().as_secs_f64(),
        output_iso: None,
        output_bytes: None,
        output_sha256: None,
        fits_8gb_rufus: None,
        message: msg.into(),
    }
}

fn get_field<'a>(obj: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a Value> {
    for key in keys {
        if let Some(v) = obj.get(*key) {
            return Some(v);
        }
    }
    None
}

fn extract_u64_field(obj: &Map<String, Value>, keys: &[&str]) -> Option<u64> {
    let val = get_field(obj, keys)?;
    match val {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.trim().parse::<u64>().ok(),
        _ => None,
    }
}

fn extract_bool_field(obj: &Map<String, Value>, keys: &[&str]) -> bool {
    match get_field(obj, keys) {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_u64().unwrap_or(0) != 0,
        Some(Value::String(s)) => matches!(s.trim().to_ascii_lowercase().as_str(), "true" | "1"),
        _ => false,
    }
}

fn extract_string_field(obj: &Map<String, Value>, keys: &[&str]) -> String {
    match get_field(obj, keys) {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

fn extract_bus_type(obj: &Map<String, Value>) -> String {
    match get_field(obj, &["bus_type", "BusType"]) {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Number(n)) => match n.as_u64() {
            Some(7) => "USB".to_string(),
            Some(11) => "SATA".to_string(),
            Some(17) => "NVMe".to_string(),
            Some(8) => "RAID".to_string(),
            Some(3) => "ATA".to_string(),
            Some(10) => "SAS".to_string(),
            Some(other) => format!("BusType({other})"),
            None => String::new(),
        },
        _ => String::new(),
    }
}

fn extract_partition_style(obj: &Map<String, Value>) -> String {
    match get_field(obj, &["partition_style", "PartitionStyle"]) {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Number(n)) => match n.as_u64() {
            Some(0) => "RAW".to_string(),
            Some(1) => "MBR".to_string(),
            Some(2) => "GPT".to_string(),
            Some(other) => format!("Style({other})"),
            None => "RAW".to_string(),
        },
        _ => "RAW".to_string(),
    }
}

fn normalize_drive_letter_token(raw: &str) -> Option<String> {
    let ch = raw.trim().chars().find(|c| c.is_ascii_alphabetic())?;
    Some(format!("{}:", ch.to_ascii_uppercase()))
}

fn extract_drive_letters(obj: &Map<String, Value>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    match get_field(obj, &["drive_letters", "DriveLetters", "DriveLetter"]) {
        Some(Value::Array(arr)) => {
            for item in arr {
                if let Some(s) = item.as_str() {
                    if let Some(norm) = normalize_drive_letter_token(s) {
                        if seen.insert(norm.clone()) {
                            out.push(norm);
                        }
                    }
                }
            }
        }
        Some(Value::String(s)) => {
            for part in s.split([',', ';', ' ']) {
                if let Some(norm) = normalize_drive_letter_token(part) {
                    if seen.insert(norm.clone()) {
                        out.push(norm);
                    }
                }
            }
        }
        _ => {}
    }
    out
}

/// Parses PowerShell JSON output from `Get-Disk` + `Get-Partition` into `Vec<UsbDriveInfo>`,
/// strictly filtering out non-USB internal disks (NVMe/SATA/RAID).
pub fn parse_usb_drives_json(raw: &str) -> Result<Vec<UsbDriveInfo>, String> {
    let clean = raw.trim().trim_start_matches('\u{FEFF}');
    if clean.is_empty() || clean.eq_ignore_ascii_case("null") {
        return Ok(Vec::new());
    }

    let parsed: Value = serde_json::from_str(clean)
        .map_err(|e| format!("Failed parsing USB drive JSON output: {e}"))?;

    let items: Vec<&Value> = match &parsed {
        Value::Null => return Ok(Vec::new()),
        Value::Array(arr) => arr.iter().collect(),
        Value::Object(_) => vec![&parsed],
        _ => {
            return Err("Unexpected non-object JSON returned from USB disk query".to_string());
        }
    };

    let mut drives = Vec::new();
    for item in items {
        let obj = item
            .as_object()
            .ok_or_else(|| "USB disk JSON array contained a non-object element".to_string())?;

        let bus_type = extract_bus_type(obj);
        if !bus_type.eq_ignore_ascii_case("USB") {
            continue;
        }

        let disk_number_u64 = extract_u64_field(obj, &["disk_number", "DiskNumber", "Number"])
            .ok_or_else(|| "USB disk JSON object missing numeric disk_number/Number".to_string())?;
        let disk_number = u32::try_from(disk_number_u64)
            .map_err(|_| format!("Disk number {disk_number_u64} exceeds u32 range"))?;

        let friendly_name = {
            let name = extract_string_field(obj, &["friendly_name", "FriendlyName"]);
            if name.is_empty() {
                format!("USB Disk {disk_number}")
            } else {
                name
            }
        };
        let size_bytes = extract_u64_field(obj, &["size_bytes", "SizeBytes", "Size"]).unwrap_or(0);
        let drive_letters = extract_drive_letters(obj);
        let partition_style = extract_partition_style(obj);
        let is_system = extract_bool_field(obj, &["is_system", "IsSystem"]);
        let is_boot = extract_bool_field(obj, &["is_boot", "IsBoot"]);
        let meets_8gb_min = size_bytes >= RUFUS_8GB_LIMIT_BYTES;

        drives.push(UsbDriveInfo {
            disk_number,
            friendly_name,
            size_bytes,
            drive_letters,
            bus_type: "USB".to_string(),
            partition_style,
            is_system,
            is_boot,
            meets_8gb_min,
        });
    }

    drives.sort_by_key(|d| d.disk_number);
    Ok(drives)
}

/// Queries Windows Storage via hidden PowerShell (`CREATE_NO_WINDOW`) for connected USB disks
/// and their assigned partition drive letters. Never returns internal NVMe/SATA/RAID disks.
pub fn list_usb_drives() -> Result<Vec<UsbDriveInfo>, String> {
    let powershell = default_powershell_path(None);
    let ps_script = concat!(
        "$ProgressPreference = 'SilentlyContinue'; ",
        "$ErrorActionPreference = 'Stop'; ",
        "$disks = @(Get-Disk | Where-Object { [string]$_.BusType -eq 'USB' }); ",
        "$out = @(); ",
        "foreach ($d in $disks) { ",
        "  $letters = @(Get-Partition -DiskNumber $d.Number -ErrorAction SilentlyContinue | ",
        "    Where-Object { $_.DriveLetter -and ([string]$_.DriveLetter -match '^[A-Za-z]$') } | ",
        "    ForEach-Object { ([string]$_.DriveLetter).ToUpper() + ':' }); ",
        "  $out += [PSCustomObject]@{ ",
        "    disk_number = [uint32]$d.Number; ",
        "    friendly_name = [string]$d.FriendlyName; ",
        "    size_bytes = [uint64]$d.Size; ",
        "    drive_letters = $letters; ",
        "    bus_type = [string]$d.BusType; ",
        "    partition_style = [string]$d.PartitionStyle; ",
        "    is_system = [bool]$d.IsSystem; ",
        "    is_boot = [bool]$d.IsBoot ",
        "  }; ",
        "} ",
        "if ($out.Count -eq 0) { Write-Output '[]' } else { ConvertTo-Json -InputObject $out -Depth 4 -Compress }"
    );
    let encoded = encode_utf16le_base64(ps_script);

    let output = new_hidden_command(&powershell)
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
        .output()
        .map_err(|e| format!("Failed invoking PowerShell to list USB drives: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        return Err(format!(
            "PowerShell Get-Disk USB query failed ({}): {} {}",
            output.status,
            stderr.trim(),
            stdout.trim()
        ));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_usb_drives_json(&stdout)
}

/// Ensures official Rufus Portable is available under `cfg.work_root` (discovering an existing
/// installation first, otherwise downloading & Authenticode-verifying `rufus_portable` via catalog).
pub fn ensure_rufus_portable(
    cfg: &StudioConfig,
    tx: &Sender<JobEvent>,
    cancel: &Arc<AtomicBool>,
) -> Result<PathBuf, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("Operation cancelled by user.".to_string());
    }

    if let Some(existing) = ToolPaths::discover(&cfg.work_root).rufus {
        if existing.is_file() {
            emit_log(
                Some(tx),
                LogLevel::Info,
                format!("Found Rufus Portable at {}", existing.display()),
            );
            return Ok(existing);
        }
    }

    emit_log(
        Some(tx),
        LogLevel::Step,
        "Rufus Portable not found locally; downloading official pbatard/rufus portable release...",
    );
    download_asset(cfg, "rufus_portable", tx, cancel)
}

fn copy_to_clipboard_best_effort(text: &str) -> bool {
    let sys_clip = Path::new(r"C:\Windows\System32\clip.exe");
    let program = if sys_clip.is_file() {
        sys_clip
    } else {
        Path::new("clip.exe")
    };
    let mut cmd = new_hidden_command(program);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    if let Ok(mut child) = cmd.spawn() {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(text.as_bytes());
        }
        if let Ok(status) = child.wait() {
            return status.success();
        }
    }
    false
}

fn format_rufus_start_process_args(iso_path: &Path) -> String {
    let escaped = iso_path.to_string_lossy().replace('"', "\\\"");
    format!("-i \"{escaped}\"")
}

fn spawn_rufus_detached(
    rufus: &Path,
    iso_path: &Path,
    powershell: &Path,
) -> Result<(), String> {
    match Command::new(rufus).arg("-i").arg(iso_path).spawn() {
        Ok(_child) => Ok(()),
        Err(err) => {
            // If Studio runs non-elevated and Rufus's manifest requires UAC elevation (error 740),
            // ShellExecute via Start-Process handles the elevation prompt cleanly.
            // Pass a single pre-quoted string (PS 5.1 ArgumentList arrays do not auto-quote spaces).
            #[cfg(windows)]
            if err.raw_os_error() == Some(740) {
                let ps = concat!(
                    "$ErrorActionPreference = 'Stop'; ",
                    "Start-Process -FilePath $env:DARKSKULL_RUFUS -ArgumentList $env:DARKSKULL_RUFUS_ARGS"
                );
                let encoded = encode_utf16le_base64(ps);
                let arg_str = format_rufus_start_process_args(iso_path);
                let output = new_hidden_command(powershell)
                    .env("DARKSKULL_RUFUS", rufus)
                    .env("DARKSKULL_RUFUS_ARGS", &arg_str)
                    .args([
                        "-NoProfile",
                        "-NonInteractive",
                        "-ExecutionPolicy",
                        "Bypass",
                        "-EncodedCommand",
                        &encoded,
                    ])
                    .stdin(Stdio::null())
                    .output()
                    .map_err(|e| format!("Failed invoking Start-Process for Rufus: {e}"))?;
                if output.status.success() {
                    return Ok(());
                }
                let stderr = String::from_utf8_lossy(&output.stderr);
                return Err(format!(
                    "Failed launching Rufus with UAC elevation ({}): {}",
                    output.status,
                    stderr.trim()
                ));
            }

            Err(format!(
                "Failed spawning Rufus '{}' with ISO '{}': {err}",
                rufus.display(),
                iso_path.display()
            ))
        }
    }
}

/// Validates `iso_path`, guarantees official Rufus Portable is available, copies `iso_path` to the
/// clipboard best-effort, launches Rufus detached with `-i <iso_path>`, and logs the 3-step guide.
pub fn launch_rufus_with_iso(
    cfg: &StudioConfig,
    iso_path: &Path,
    tx: &Sender<JobEvent>,
    cancel: &Arc<AtomicBool>,
) -> JobSummary {
    let started = Instant::now();
    let job_name = "Launch Rufus with ISO".to_string();

    if cancel.load(Ordering::Relaxed) {
        let msg = "Launch Rufus cancelled by user.".to_string();
        emit_log(Some(tx), LogLevel::Warning, &msg);
        return make_usb_fail_summary(&job_name, started, msg);
    }

    if !iso_path.is_file() {
        let msg = format!("ISO file does not exist or is not a file: '{}'", iso_path.display());
        emit_log(Some(tx), LogLevel::Error, &msg);
        return make_usb_fail_summary(&job_name, started, msg);
    }

    let iso_bytes = match fs::metadata(iso_path) {
        Ok(m) if m.len() > 0 => m.len(),
        Ok(_) => {
            let msg = format!("ISO file is empty (0 bytes): '{}'", iso_path.display());
            emit_log(Some(tx), LogLevel::Error, &msg);
            return make_usb_fail_summary(&job_name, started, msg);
        }
        Err(e) => {
            let msg = format!("Failed reading ISO metadata '{}': {e}", iso_path.display());
            emit_log(Some(tx), LogLevel::Error, &msg);
            return make_usb_fail_summary(&job_name, started, msg);
        }
    };

    let clean_iso = clean_abs_path(iso_path);
    let fits_8gb = iso_bytes < RUFUS_8GB_LIMIT_BYTES;

    emit_progress(Some(tx), "Preparing Rufus Portable", 0.15);
    let rufus = match ensure_rufus_portable(cfg, tx, cancel) {
        Ok(p) => p,
        Err(err) => {
            emit_log(Some(tx), LogLevel::Error, &err);
            return make_usb_fail_summary(&job_name, started, err);
        }
    };

    if cancel.load(Ordering::Relaxed) {
        let msg = "Launch Rufus cancelled by user.".to_string();
        emit_log(Some(tx), LogLevel::Warning, &msg);
        return make_usb_fail_summary(&job_name, started, msg);
    }

    emit_progress(Some(tx), "Copying ISO path & spawning Rufus", 0.65);
    let iso_text = clean_iso.to_string_lossy().to_string();
    if copy_to_clipboard_best_effort(&iso_text) {
        emit_log(
            Some(tx),
            LogLevel::Info,
            format!("ISO path copied to Windows clipboard: {iso_text}"),
        );
    } else {
        emit_log(
            Some(tx),
            LogLevel::Info,
            "Clipboard copy via clip.exe skipped/unavailable (passing ISO directly via -i).",
        );
    }

    let powershell = default_powershell_path(Some(cfg));
    if let Err(err) = spawn_rufus_detached(&rufus, &clean_iso, &powershell) {
        emit_log(Some(tx), LogLevel::Error, &err);
        return make_usb_fail_summary(&job_name, started, err);
    }

    emit_log(
        Some(tx),
        LogLevel::Step,
        format!(
            "Rufus 1/3: Select Pendrive >= 8 GB (ISO is {}; 8 GB Rufus gate: {})",
            format_bytes(iso_bytes),
            if fits_8gb { "PASS" } else { "EXCEEDS 7.30 GiB" }
        ),
    );
    emit_log(
        Some(tx),
        LogLevel::Step,
        "Rufus 2/3: Partition scheme = GPT | Target system = UEFI (non CSM) | File system = NTFS",
    );
    emit_log(
        Some(tx),
        LogLevel::Step,
        "Rufus 3/3: Click INICIAR (START) and UNCHECK Rufus Windows User Experience / OOBE / BypassNRO overrides — Dark Skull v3.4 already includes Autounattend.xml.",
    );

    let msg = format!(
        "Rufus Portable launched ({}) with ISO '{}' pre-selected (-i).",
        rufus.display(),
        clean_iso.display()
    );
    emit_progress(Some(tx), "Rufus launched", 1.0);
    emit_log(Some(tx), LogLevel::Success, &msg);

    JobSummary {
        job_name,
        success: true,
        duration_secs: started.elapsed().as_secs_f64(),
        output_iso: Some(clean_iso),
        output_bytes: Some(iso_bytes),
        output_sha256: None,
        fits_8gb_rufus: Some(fits_8gb),
        message: msg,
    }
}

/// Pure safety validator guarding destructive USB flashing against wrong confirmations,
/// non-USB internal drives (NVMe/SATA/RAID), system/boot disks, and undersized media.
pub fn validate_usb_flash_target(
    drive: &UsbDriveInfo,
    iso_bytes: u64,
    confirmation: &str,
) -> Result<(), String> {
    let trimmed_conf = confirmation.trim();
    let disk_phrase = format!("DISK {}", drive.disk_number);
    if !trimmed_conf.eq_ignore_ascii_case("GRAVAR")
        && !trimmed_conf.eq_ignore_ascii_case("FLASH")
        && !trimmed_conf.eq_ignore_ascii_case(&disk_phrase)
    {
        return Err(format!(
            "Safety confirmation required: type 'GRAVAR', 'FLASH', or '{}' to authorize formatting Disk {}.",
            disk_phrase, drive.disk_number
        ));
    }

    if !drive.bus_type.eq_ignore_ascii_case("USB") {
        return Err(format!(
            "Refusing Disk {} ({}): BusType is '{}', only 'USB' removable drives are allowed.",
            drive.disk_number, drive.friendly_name, drive.bus_type
        ));
    }

    if drive.is_system || drive.is_boot {
        return Err(format!(
            "Refusing Disk {} ({}): marked as System={} Boot={} — internal OS disks are protected.",
            drive.disk_number, drive.friendly_name, drive.is_system, drive.is_boot
        ));
    }

    let required_bytes = iso_bytes.saturating_add(USB_FLASH_MARGIN_BYTES);
    if drive.size_bytes < required_bytes {
        return Err(format!(
            "USB Disk {} ({}) capacity {} is smaller than required {} (ISO {} + 256 MiB FAT32 boot margin).",
            drive.disk_number,
            drive.friendly_name,
            format_bytes(drive.size_bytes),
            format_bytes(required_bytes),
            format_bytes(iso_bytes)
        ));
    }

    Ok(())
}

/// Generates a deterministic CRLF `diskpart.exe` script creating a dual-partition UEFI GPT USB:
/// 1 GiB FAT32 `DARKSKULL_EFI` (`efi_letter`) + remaining NTFS `DARKSKULL_OS` (`data_letter`).
pub fn build_dual_partition_diskpart_script(
    disk_number: u32,
    efi_letter: char,
    data_letter: char,
) -> String {
    let efi = efi_letter.to_ascii_uppercase();
    let data = data_letter.to_ascii_uppercase();
    [
        format!("select disk {disk_number}"),
        "clean".to_string(),
        "convert gpt".to_string(),
        "create partition primary size=1024".to_string(),
        "format fs=fat32 quick label=\"DARKSKULL_EFI\"".to_string(),
        format!("assign letter={efi}"),
        "create partition primary".to_string(),
        "format fs=ntfs quick label=\"DARKSKULL_OS\"".to_string(),
        format!("assign letter={data}"),
        "exit".to_string(),
    ]
    .join("\r\n")
        + "\r\n"
}

fn allocate_two_free_drive_letters_from_used(used: &[char]) -> Result<(char, char), String> {
    let used_upper: BTreeSet<char> = used.iter().map(|c| c.to_ascii_uppercase()).collect();
    let mut free = DRIVE_LETTER_CANDIDATES
        .iter()
        .copied()
        .filter(|c| !used_upper.contains(c));
    match (free.next(), free.next()) {
        (Some(efi), Some(data)) => Ok((efi, data)),
        _ => Err(
            "Unable to allocate 2 free drive letters in W..M range for dual-partition USB flash."
                .to_string(),
        ),
    }
}

fn allocate_two_free_drive_letters(powershell: &Path) -> Result<(char, char), String> {
    let mut used = BTreeSet::new();

    for ch in 'A'..='Z' {
        let root = format!("{ch}:\\");
        if Path::new(&root).exists() {
            used.insert(ch);
        }
    }

    let ps = concat!(
        "$ProgressPreference = 'SilentlyContinue'; ",
        "$ErrorActionPreference = 'SilentlyContinue'; ",
        "$letters = @(); ",
        "$letters += ([System.IO.DriveInfo]::GetDrives() | ForEach-Object { $_.Name.Substring(0,1).ToUpper() }); ",
        "$letters += (Get-Partition | Where-Object { $_.DriveLetter -and ([string]$_.DriveLetter -match '^[A-Za-z]$') } | ForEach-Object { ([string]$_.DriveLetter).ToUpper() }); ",
        "$letters += (Get-PSDrive -PSProvider FileSystem | ForEach-Object { $_.Name.Substring(0,1).ToUpper() }); ",
        "($letters | Sort-Object -Unique) -join ''"
    );
    let encoded = encode_utf16le_base64(ps);

    if let Ok(output) = new_hidden_command(powershell)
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
        .output()
    {
        if output.status.success() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            for ch in stdout.chars() {
                if ch.is_ascii_alphabetic() {
                    used.insert(ch.to_ascii_uppercase());
                }
            }
        }
    }

    let used_vec: Vec<char> = used.into_iter().collect();
    allocate_two_free_drive_letters_from_used(&used_vec)
}

fn wait_for_volume_root(letter: char, cancel: &Arc<AtomicBool>) -> Result<PathBuf, String> {
    let root = PathBuf::from(format!("{}:\\", letter.to_ascii_uppercase()));
    for _ in 0..100 {
        if cancel.load(Ordering::Relaxed) {
            return Err("USB flash cancelled while waiting for formatted volume.".to_string());
        }
        if root.is_dir() {
            return Ok(root);
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    Err(format!(
        "Timed out waiting for formatted USB volume '{}' to come online.",
        root.display()
    ))
}

fn is_robocopy_success(exit_code: i32) -> bool {
    (0..8).contains(&exit_code)
}

fn run_robocopy_checked(
    robocopy: &Path,
    args: &[String],
    label: &str,
    tx: &Sender<JobEvent>,
    cancel: &Arc<AtomicBool>,
) -> Result<(), String> {
    let res = run_command_streaming(robocopy, args, None, Some(tx), cancel)?;
    if res.cancelled {
        return Err(format!("USB flash cancelled during robocopy ({label})."));
    }
    if !is_robocopy_success(res.exit_code) {
        return Err(format!(
            "robocopy.exe ({label}) failed with exit code {}.",
            res.exit_code
        ));
    }
    Ok(())
}

/// Directly formats the selected USB disk with dual GPT partitions (`DARKSKULL_EFI` FAT32 +
/// `DARKSKULL_OS` NTFS) and copies the bootable Windows 11 ISO contents using RAII ISO mount
/// and temporary script cleanup guards.
pub fn write_iso_to_usb_direct(
    cfg: &StudioConfig,
    iso_path: &Path,
    disk_number: u32,
    confirmation: &str,
    tx: &Sender<JobEvent>,
    cancel: &Arc<AtomicBool>,
) -> JobSummary {
    let started = Instant::now();
    let job_name = format!("Flash USB Direct (Disk {disk_number})");

    if cancel.load(Ordering::Relaxed) {
        let msg = "Direct USB flash cancelled by user.".to_string();
        emit_log(Some(tx), LogLevel::Warning, &msg);
        return make_usb_fail_summary(&job_name, started, msg);
    }

    if !iso_path.is_file() {
        let msg = format!("ISO file does not exist or is not a file: '{}'", iso_path.display());
        emit_log(Some(tx), LogLevel::Error, &msg);
        return make_usb_fail_summary(&job_name, started, msg);
    }

    let iso_bytes = match fs::metadata(iso_path) {
        Ok(m) if m.len() > 0 => m.len(),
        Ok(_) => {
            let msg = format!("ISO file is empty (0 bytes): '{}'", iso_path.display());
            emit_log(Some(tx), LogLevel::Error, &msg);
            return make_usb_fail_summary(&job_name, started, msg);
        }
        Err(e) => {
            let msg = format!("Failed reading ISO metadata '{}': {e}", iso_path.display());
            emit_log(Some(tx), LogLevel::Error, &msg);
            return make_usb_fail_summary(&job_name, started, msg);
        }
    };
    let clean_iso = clean_abs_path(iso_path);
    let fits_8gb = iso_bytes < RUFUS_8GB_LIMIT_BYTES;

    emit_log(
        Some(tx),
        LogLevel::Step,
        format!(
            "[1/5] Re-querying live USB drives and validating Disk {disk_number} ({} ISO)...",
            format_bytes(iso_bytes)
        ),
    );
    emit_progress(Some(tx), "Validating target USB drive", 0.05);

    let live_drives = match list_usb_drives() {
        Ok(d) => d,
        Err(e) => {
            emit_log(Some(tx), LogLevel::Error, &e);
            return make_usb_fail_summary(&job_name, started, e);
        }
    };

    let target_drive = match live_drives.iter().find(|d| d.disk_number == disk_number) {
        Some(d) => d.clone(),
        None => {
            let msg = format!(
                "USB Disk {disk_number} not found among live USB drives (internal disks are blocked)."
            );
            emit_log(Some(tx), LogLevel::Error, &msg);
            return make_usb_fail_summary(&job_name, started, msg);
        }
    };

    if let Err(err) = validate_usb_flash_target(&target_drive, iso_bytes, confirmation) {
        emit_log(Some(tx), LogLevel::Error, &err);
        return make_usb_fail_summary(&job_name, started, err);
    }

    emit_log(
        Some(tx),
        LogLevel::Info,
        format!(
            "Validated target: Disk {} '{}' ({})",
            target_drive.disk_number,
            target_drive.friendly_name,
            format_bytes(target_drive.size_bytes)
        ),
    );

    if cancel.load(Ordering::Relaxed) {
        let msg = "Direct USB flash cancelled before partitioning.".to_string();
        emit_log(Some(tx), LogLevel::Warning, &msg);
        return make_usb_fail_summary(&job_name, started, msg);
    }

    let powershell = default_powershell_path(Some(cfg));
    let (efi_letter, data_letter) = match allocate_two_free_drive_letters(&powershell) {
        Ok(pair) => pair,
        Err(err) => {
            emit_log(Some(tx), LogLevel::Error, &err);
            return make_usb_fail_summary(&job_name, started, err);
        }
    };

    emit_log(
        Some(tx),
        LogLevel::Step,
        format!(
            "[2/5] Partitioning Disk {disk_number} via diskpart.exe: {efi_letter}:\\ (FAT32 DARKSKULL_EFI 1 GiB) + {data_letter}:\\ (NTFS DARKSKULL_OS)..."
        ),
    );
    emit_progress(Some(tx), "Partitioning & formatting USB", 0.15);

    let stamp = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0);
    let script_path = std::env::temp_dir().join(format!(
        "darkskull_diskpart_{}_{}_{}.txt",
        std::process::id(),
        disk_number,
        stamp
    ));
    let script_body = build_dual_partition_diskpart_script(disk_number, efi_letter, data_letter);
    if let Err(err) = write_text_strict(&script_path, &script_body, false) {
        emit_log(Some(tx), LogLevel::Error, &err);
        return make_usb_fail_summary(&job_name, started, err);
    }
    let _script_guard = TempFileGuard(script_path.clone());

    let diskpart = {
        let sys_dp = PathBuf::from(r"C:\Windows\System32\diskpart.exe");
        if sys_dp.is_file() {
            sys_dp
        } else {
            PathBuf::from("diskpart.exe")
        }
    };
    let dp_args = vec![
        "/s".to_string(),
        script_path.to_string_lossy().to_string(),
    ];
    let dp_res = match run_command_streaming(&diskpart, &dp_args, None, Some(tx), cancel) {
        Ok(r) => r,
        Err(err) => {
            emit_log(Some(tx), LogLevel::Error, &err);
            return make_usb_fail_summary(&job_name, started, err);
        }
    };
    if dp_res.cancelled {
        let msg = "Direct USB flash cancelled during diskpart.".to_string();
        emit_log(Some(tx), LogLevel::Warning, &msg);
        return make_usb_fail_summary(&job_name, started, msg);
    }
    if dp_res.exit_code != 0 {
        let msg = format!(
            "diskpart.exe failed (exit code {}). Direct USB flashing requires Administrator elevation; run Studio as Admin or use Rufus Portable.",
            dp_res.exit_code
        );
        emit_log(Some(tx), LogLevel::Error, &msg);
        return make_usb_fail_summary(&job_name, started, msg);
    }

    let efi_root = match wait_for_volume_root(efi_letter, cancel) {
        Ok(p) => p,
        Err(err) => {
            emit_log(Some(tx), LogLevel::Error, &err);
            return make_usb_fail_summary(&job_name, started, err);
        }
    };
    let data_root = match wait_for_volume_root(data_letter, cancel) {
        Ok(p) => p,
        Err(err) => {
            emit_log(Some(tx), LogLevel::Error, &err);
            return make_usb_fail_summary(&job_name, started, err);
        }
    };

    emit_log(
        Some(tx),
        LogLevel::Step,
        format!("[3/5] Mounting ISO read-only: '{}'...", clean_iso.display()),
    );
    emit_progress(Some(tx), "Mounting ISO read-only", 0.35);

    let iso_guard = match IsoMountGuard::mount_readonly(&powershell, &clean_iso) {
        Ok(g) => g,
        Err(err) => {
            emit_log(Some(tx), LogLevel::Error, &err);
            return make_usb_fail_summary(&job_name, started, err);
        }
    };

    let iso_root = iso_guard.root().to_path_buf();
    let robocopy = {
        let sys_rc = PathBuf::from(r"C:\Windows\System32\robocopy.exe");
        if sys_rc.is_file() {
            sys_rc
        } else {
            PathBuf::from("robocopy.exe")
        }
    };

    emit_log(
        Some(tx),
        LogLevel::Step,
        format!(
            "[4/5] Copying UEFI boot files (bootmgr.efi, efi\\, boot\\, sources\\boot.wim) to FAT32 {}...",
            efi_root.display()
        ),
    );
    emit_progress(Some(tx), "Copying UEFI FAT32 boot partition", 0.45);

    let boot_wim_src = iso_root.join("sources").join("boot.wim");
    if !iso_root.join("efi").is_dir() || !boot_wim_src.is_file() {
        let msg = format!(
            "Mounted ISO '{}' is missing mandatory UEFI boot files (efi\\ or sources\\boot.wim).",
            iso_root.display()
        );
        emit_log(Some(tx), LogLevel::Error, &msg);
        return make_usb_fail_summary(&job_name, started, msg);
    }

    if let Ok(meta) = fs::metadata(&boot_wim_src) {
        if meta.len() > FAT32_MAX_FILE_BYTES {
            let msg = format!(
                "sources\\boot.wim ({}) exceeds FAT32 4 GiB file limit.",
                format_bytes(meta.len())
            );
            emit_log(Some(tx), LogLevel::Error, &msg);
            return make_usb_fail_summary(&job_name, started, msg);
        }
    }

    let common_flags = [
        "/A-:R".to_string(),
        "/R:2".to_string(),
        "/W:1".to_string(),
        "/NFL".to_string(),
        "/NDL".to_string(),
        "/NJH".to_string(),
        "/NJS".to_string(),
        "/NP".to_string(),
    ];

    if iso_root.join("bootmgr.efi").is_file() {
        let mut args = vec![
            iso_root.to_string_lossy().to_string(),
            efi_root.to_string_lossy().to_string(),
            "bootmgr.efi".to_string(),
        ];
        args.extend(common_flags.clone());
        if let Err(err) = run_robocopy_checked(&robocopy, &args, "bootmgr.efi -> EFI", tx, cancel) {
            emit_log(Some(tx), LogLevel::Error, &err);
            return make_usb_fail_summary(&job_name, started, err);
        }
    }

    {
        let mut args = vec![
            iso_root.join("efi").to_string_lossy().to_string(),
            efi_root.join("efi").to_string_lossy().to_string(),
            "/E".to_string(),
        ];
        args.extend(common_flags.clone());
        if let Err(err) = run_robocopy_checked(&robocopy, &args, "efi\\ -> EFI", tx, cancel) {
            emit_log(Some(tx), LogLevel::Error, &err);
            return make_usb_fail_summary(&job_name, started, err);
        }
    }

    if iso_root.join("boot").is_dir() {
        let mut args = vec![
            iso_root.join("boot").to_string_lossy().to_string(),
            efi_root.join("boot").to_string_lossy().to_string(),
            "/E".to_string(),
        ];
        args.extend(common_flags.clone());
        if let Err(err) = run_robocopy_checked(&robocopy, &args, "boot\\ -> EFI", tx, cancel) {
            emit_log(Some(tx), LogLevel::Error, &err);
            return make_usb_fail_summary(&job_name, started, err);
        }
    }

    {
        let mut args = vec![
            iso_root.join("sources").to_string_lossy().to_string(),
            efi_root.join("sources").to_string_lossy().to_string(),
            "boot.wim".to_string(),
        ];
        args.extend(common_flags.clone());
        if let Err(err) = run_robocopy_checked(&robocopy, &args, "boot.wim -> EFI", tx, cancel) {
            emit_log(Some(tx), LogLevel::Error, &err);
            return make_usb_fail_summary(&job_name, started, err);
        }
    }

    emit_log(
        Some(tx),
        LogLevel::Step,
        format!(
            "[5/5] Copying full Windows ISO media (install.esd, $OEM$, Autounattend.xml, ei.cfg) to NTFS {}...",
            data_root.display()
        ),
    );
    emit_progress(Some(tx), "Copying NTFS OS partition", 0.68);

    {
        let mut args = vec![
            iso_root.to_string_lossy().to_string(),
            data_root.to_string_lossy().to_string(),
            "/E".to_string(),
        ];
        args.extend(common_flags);
        if let Err(err) = run_robocopy_checked(&robocopy, &args, "Full ISO -> NTFS", tx, cancel) {
            emit_log(Some(tx), LogLevel::Error, &err);
            return make_usb_fail_summary(&job_name, started, err);
        }
    }

    emit_progress(Some(tx), "Dismounting ISO & cleaning up", 0.96);
    iso_guard.dismount();
    drop(_script_guard);

    let msg = format!(
        "Bootable Dark Skull USB ready on Disk {} ({}): EFI FAT32 {} + OS NTFS {}.",
        disk_number,
        target_drive.friendly_name,
        efi_root.display(),
        data_root.display()
    );
    emit_progress(Some(tx), "USB flash complete", 1.0);
    emit_log(Some(tx), LogLevel::Success, &msg);

    JobSummary {
        job_name,
        success: true,
        duration_secs: started.elapsed().as_secs_f64(),
        output_iso: Some(clean_iso),
        output_bytes: Some(iso_bytes),
        output_sha256: None,
        fits_8gb_rufus: Some(fits_8gb),
        message: msg,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{FeatureToggles, Language};
    use tempfile::tempdir;

    fn sample_usb_drive() -> UsbDriveInfo {
        UsbDriveInfo {
            disk_number: 3,
            friendly_name: "SanDisk Ultra USB 3.0".to_string(),
            size_bytes: 16_000_000_000,
            drive_letters: vec!["F:".to_string()],
            bus_type: "USB".to_string(),
            partition_style: "GPT".to_string(),
            is_system: false,
            is_boot: false,
            meets_8gb_min: true,
        }
    }

    #[test]
    fn test_validate_usb_flash_rejects_system_and_non_usb() {
        let iso_bytes = 6_000_000_000;

        let mut nvme = sample_usb_drive();
        nvme.bus_type = "NVMe".to_string();
        let err_bus = validate_usb_flash_target(&nvme, iso_bytes, "GRAVAR")
            .expect_err("NVMe disk must be rejected");
        assert!(err_bus.contains("USB"));

        let mut sata = sample_usb_drive();
        sata.bus_type = "SATA".to_string();
        assert!(validate_usb_flash_target(&sata, iso_bytes, "GRAVAR").is_err());

        let mut sys_usb = sample_usb_drive();
        sys_usb.is_system = true;
        let err_sys = validate_usb_flash_target(&sys_usb, iso_bytes, "GRAVAR")
            .expect_err("System disk must be rejected");
        assert!(err_sys.contains("System=true"));

        let mut boot_usb = sample_usb_drive();
        boot_usb.is_boot = true;
        let err_boot = validate_usb_flash_target(&boot_usb, iso_bytes, "DISK 3")
            .expect_err("Boot disk must be rejected");
        assert!(err_boot.contains("Boot=true"));
    }

    #[test]
    fn test_validate_usb_flash_rejects_wrong_confirmation() {
        let drive = sample_usb_drive();
        let iso_bytes = 6_000_000_000;

        assert!(validate_usb_flash_target(&drive, iso_bytes, "").is_err());
        assert!(validate_usb_flash_target(&drive, iso_bytes, "YES").is_err());
        assert!(validate_usb_flash_target(&drive, iso_bytes, "DISK 2").is_err());
        assert!(validate_usb_flash_target(&drive, iso_bytes, "GRAVAR!").is_err());
        assert!(validate_usb_flash_target(&drive, iso_bytes, "FLASH!").is_err());
    }

    #[test]
    fn test_validate_usb_flash_accepts_valid_usb() {
        let drive = sample_usb_drive();
        let iso_bytes = 6_500_000_000;

        validate_usb_flash_target(&drive, iso_bytes, "GRAVAR")
            .expect("GRAVAR confirmation should succeed");
        validate_usb_flash_target(&drive, iso_bytes, "  gravar  ")
            .expect("case-insensitive gravar should succeed");
        validate_usb_flash_target(&drive, iso_bytes, "FLASH")
            .expect("FLASH confirmation should succeed");
        validate_usb_flash_target(&drive, iso_bytes, "  flash  ")
            .expect("case-insensitive flash should succeed");
        validate_usb_flash_target(&drive, iso_bytes, "DISK 3")
            .expect("DISK 3 confirmation should succeed");
        validate_usb_flash_target(&drive, iso_bytes, "disk 3")
            .expect("case-insensitive disk 3 should succeed");

        let mut too_small = sample_usb_drive();
        too_small.size_bytes = iso_bytes + 128 * 1024 * 1024;
        assert!(
            validate_usb_flash_target(&too_small, iso_bytes, "GRAVAR").is_err(),
            "must require 256 MiB FAT32 boot margin"
        );
    }

    #[test]
    fn test_build_dual_partition_diskpart_script() {
        let script = build_dual_partition_diskpart_script(4, 'w', 'v');
        assert!(!script.starts_with('\u{FEFF}'));
        assert!(script.contains("\r\n"));
        let lines: Vec<&str> = script.lines().collect();
        assert_eq!(
            lines,
            vec![
                "select disk 4",
                "clean",
                "convert gpt",
                "create partition primary size=1024",
                "format fs=fat32 quick label=\"DARKSKULL_EFI\"",
                "assign letter=W",
                "create partition primary",
                "format fs=ntfs quick label=\"DARKSKULL_OS\"",
                "assign letter=V",
                "exit",
            ]
        );
    }

    #[test]
    fn test_parse_usb_drives_json() {
        assert!(parse_usb_drives_json("").expect("empty").is_empty());
        assert!(parse_usb_drives_json("[]").expect("empty array").is_empty());
        assert!(parse_usb_drives_json("null").expect("null").is_empty());

        let single_ps = r#"{
            "disk_number": 3,
            "friendly_name": "Kingston DataTraveler 3.0",
            "size_bytes": 15600000000,
            "drive_letters": ["g", "H:"],
            "bus_type": "USB",
            "partition_style": "GPT",
            "is_system": false,
            "is_boot": false
        }"#;
        let single = parse_usb_drives_json(single_ps).expect("single usb");
        assert_eq!(single.len(), 1);
        assert_eq!(single[0].disk_number, 3);
        assert_eq!(single[0].drive_letters, vec!["G:", "H:"]);
        assert!(single[0].meets_8gb_min);

        let mixed = format!(
            r#"[
                {{
                    "Number": 0,
                    "FriendlyName": "KINGSTON NVMe",
                    "Size": 1000204886016,
                    "DriveLetters": ["C:"],
                    "BusType": "NVMe",
                    "PartitionStyle": "GPT",
                    "IsSystem": true,
                    "IsBoot": true
                }},
                {{
                    "Number": 1,
                    "FriendlyName": "Small USB 4GB",
                    "Size": 4000000000,
                    "DriveLetters": "F",
                    "BusType": "USB",
                    "PartitionStyle": "MBR",
                    "IsSystem": false,
                    "IsBoot": false
                }},
                {{
                    "Number": 2,
                    "FriendlyName": "USB Exact Ceiling",
                    "Size": {RUFUS_8GB_LIMIT_BYTES},
                    "DriveLetters": [],
                    "BusType": 7,
                    "PartitionStyle": 2,
                    "IsSystem": false,
                    "IsBoot": false
                }}
            ]"#
        );
        let single_null_letters = r#"{
            "disk_number": 5,
            "friendly_name": null,
            "size_bytes": 16000000000,
            "drive_letters": null,
            "bus_type": "USB",
            "partition_style": null,
            "is_system": false,
            "is_boot": false
        }"#;
        let single_null = parse_usb_drives_json(single_null_letters).expect("single usb with nulls");
        assert_eq!(single_null.len(), 1);
        assert_eq!(single_null[0].disk_number, 5);
        assert_eq!(single_null[0].friendly_name, "USB Disk 5");
        assert!(single_null[0].drive_letters.is_empty());
        assert_eq!(single_null[0].partition_style, "RAW");

        let parsed = parse_usb_drives_json(&mixed).expect("mixed array");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].disk_number, 1);
        assert_eq!(parsed[0].drive_letters, vec!["F:"]);
        assert!(!parsed[0].meets_8gb_min);
        assert_eq!(parsed[1].disk_number, 2);
        assert_eq!(parsed[1].bus_type, "USB");
        assert_eq!(parsed[1].partition_style, "GPT");
        assert!(parsed[1].meets_8gb_min);
    }

    #[test]
    fn test_allocate_two_free_drive_letters_and_missing_iso_guard() {
        let (efi, data) =
            allocate_two_free_drive_letters_from_used(&['C', 'D', 'W', 'U']).expect("letters");
        assert_eq!((efi, data), ('V', 'T'));

        let all_used = ['W', 'V', 'U', 'T', 'S', 'R', 'Q', 'P', 'O', 'N'];
        assert!(allocate_two_free_drive_letters_from_used(&all_used).is_err());

        let dir = tempdir().expect("tempdir");
        let cfg = StudioConfig {
            language: Language::PtBr,
            edition_name: "Windows 11 Pro Dark Skull v3.4".to_string(),
            edition_build: "26300.10251".to_string(),
            work_root: dir.path().to_path_buf(),
            source_iso: dir.path().join("src.iso"),
            target_iso: dir.path().join("missing.iso"),
            output_dir: dir.path().join("outputs"),
            features: FeatureToggles::default(),
        };
        let (tx, _rx) = std::sync::mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let summary = launch_rufus_with_iso(&cfg, &cfg.target_iso, &tx, &cancel);
        assert!(!summary.success);
        assert!(summary.message.contains("does not exist"));
    }

    #[test]
    fn test_format_rufus_start_process_args_quotes_spaces_and_robocopy_exit_codes() {
        let spaced = Path::new(r"C:\My Folder\Windows 11 Dark Skull (x64).iso");
        assert_eq!(
            format_rufus_start_process_args(spaced),
            r#"-i "C:\My Folder\Windows 11 Dark Skull (x64).iso""#
        );

        for code in 0..8 {
            assert!(is_robocopy_success(code), "robocopy code {code} should succeed");
        }
        assert!(!is_robocopy_success(-1));
        assert!(!is_robocopy_success(8));
        assert!(!is_robocopy_success(16));
    }

    #[test]
    fn test_list_usb_drives_live_excludes_internal_disks() {
        let drives = list_usb_drives().expect("list_usb_drives should succeed on Windows");
        for drive in &drives {
            assert!(drive.bus_type.eq_ignore_ascii_case("USB"));
            assert_eq!(
                drive.meets_8gb_min,
                drive.size_bytes >= RUFUS_8GB_LIMIT_BYTES
            );
        }
    }
}
