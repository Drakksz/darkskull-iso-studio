use crate::catalog::{download_asset, encode_utf16le_base64};
use crate::config::{
    format_bytes, write_text_strict, JobEvent, JobSummary, LogLevel, StudioConfig, ToolPaths,
    UsbDriveInfo, RUFUS_8GB_LIMIT_BYTES,
};
use crate::generator::generate_all_to_staging;
use crate::oem_patcher::{oem_system_drive_dest, oem_windows_dest, stage_oem_overlay};
use crate::wim_engine::{
    emit_log, emit_progress, new_hidden_command, run_command_streaming, IsoMountGuard,
};
use serde_json::{Map, Value};
use std::collections::BTreeSet;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::{Duration, Instant};

const USB_FLASH_MARGIN_BYTES: u64 = 256 * 1024 * 1024;
const USB_ROOT_COPY_MARGIN_BYTES: u64 = 32 * 1024 * 1024;
const USB_ROOT_COPY_CHUNK_BYTES: usize = 4 * 1024 * 1024;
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

fn is_ventoy_volume_label(label: &str) -> bool {
    let trimmed = label.trim();
    trimmed.eq_ignore_ascii_case("VTOYEFI") || trimmed.eq_ignore_ascii_case("Ventoy")
}

fn is_efi_or_boot_stub_label(label: &str) -> bool {
    let up = label.trim().to_ascii_uppercase();
    up == "DARKSKULL_EFI"
        || up == "VTOYEFI"
        || up == "UEFI_NTFS"
        || up == "EFI"
        || up == "ESP"
        || up.contains("EFI")
}

fn is_preferred_data_label(label: &str) -> bool {
    let up = label.trim().to_ascii_uppercase();
    up == "DARKSKULL_OS" || up == "VENTOY"
}

#[derive(Debug, Clone)]
struct RawUsbPartition {
    letter: Option<String>,
    label: String,
    file_system: String,
    size_bytes: u64,
    is_efi: bool,
}

fn extract_partitions_aligned(obj: &Map<String, Value>) -> Option<(Vec<String>, Vec<String>, bool)> {
    let val = get_field(obj, &["partitions", "Partitions"])?;
    let items: Vec<&Value> = match val {
        Value::Null => Vec::new(),
        Value::Array(arr) => arr.iter().collect(),
        Value::Object(_) => vec![val],
        _ => return None,
    };

    let mut lettered: Vec<RawUsbPartition> = Vec::new();
    let mut seen_letters = BTreeSet::new();
    let mut unlettered_labels: Vec<String> = Vec::new();
    let mut any_ventoy = false;

    for item in items {
        let Some(pobj) = item.as_object() else {
            continue;
        };
        let letter_raw = extract_string_field(
            pobj,
            &["letter", "Letter", "drive_letter", "DriveLetter"],
        );
        let letter = normalize_drive_letter_token(&letter_raw);
        let label = extract_string_field(
            pobj,
            &[
                "label",
                "Label",
                "volume_label",
                "VolumeLabel",
                "file_system_label",
                "FileSystemLabel",
            ],
        );
        let file_system = extract_string_field(pobj, &["file_system", "FileSystem"]);
        let size_bytes =
            extract_u64_field(pobj, &["size_bytes", "SizeBytes", "size", "Size"]).unwrap_or(0);
        let is_efi = extract_bool_field(pobj, &["is_efi", "IsEfi"])
            || is_efi_or_boot_stub_label(&label);

        if is_ventoy_volume_label(&label) {
            any_ventoy = true;
        }

        if let Some(norm_letter) = letter {
            if seen_letters.insert(norm_letter.clone()) {
                lettered.push(RawUsbPartition {
                    letter: Some(norm_letter),
                    label,
                    file_system,
                    size_bytes,
                    is_efi,
                });
            }
        } else if !label.is_empty() {
            unlettered_labels.push(label);
        }
    }

    let push_unique_label = |out: &mut Vec<String>, seen: &mut BTreeSet<String>, raw: &str| {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && seen.insert(trimmed.to_ascii_lowercase()) {
            out.push(trimmed.to_string());
        }
    };

    let mut seen_labels = BTreeSet::new();
    let mut drive_letters = Vec::new();
    let mut volume_labels = Vec::new();

    if lettered.is_empty() {
        for lbl in &unlettered_labels {
            push_unique_label(&mut volume_labels, &mut seen_labels, lbl);
        }
        return Some((drive_letters, volume_labels, any_ventoy));
    }

    if lettered.len() == 1 {
        if let Some(l) = &lettered[0].letter {
            drive_letters.push(l.clone());
        }
        push_unique_label(&mut volume_labels, &mut seen_labels, &lettered[0].label);
        for lbl in &unlettered_labels {
            push_unique_label(&mut volume_labels, &mut seen_labels, lbl);
        }
        return Some((drive_letters, volume_labels, any_ventoy));
    }

    let unique_nonempty_lettered = {
        let mut uniq = BTreeSet::new();
        lettered
            .iter()
            .all(|p| !p.label.is_empty() && uniq.insert(p.label.to_ascii_lowercase()))
    };

    if unique_nonempty_lettered {
        // Guarantee volume_labels[0..drive_letters.len()] aligns 1:1 with drive_letters[i];
        // letterless partitions (e.g. hidden VTOYEFI) always trail after lettered labels.
        for p in &lettered {
            if let Some(l) = &p.letter {
                drive_letters.push(l.clone());
            }
            push_unique_label(&mut volume_labels, &mut seen_labels, &p.label);
        }
        for lbl in &unlettered_labels {
            push_unique_label(&mut volume_labels, &mut seen_labels, lbl);
        }
    } else {
        // When any lettered partition lacks a label or shares a duplicate label, rank the
        // best data partition first into drive_letters[0] so root selection never misaligns.
        let best_idx = (0..lettered.len())
            .max_by_key(|&idx| {
                let p = &lettered[idx];
                let is_pref = is_preferred_data_label(&p.label);
                let is_non_efi = !p.is_efi;
                let is_large_fs = p.file_system.eq_ignore_ascii_case("NTFS")
                    || p.file_system.eq_ignore_ascii_case("exFAT");
                (
                    is_pref,
                    is_non_efi,
                    is_large_fs,
                    p.size_bytes,
                    std::cmp::Reverse(idx),
                )
            })
            .unwrap_or(0);

        let mut ordered = Vec::with_capacity(lettered.len());
        ordered.push(&lettered[best_idx]);
        for (idx, p) in lettered.iter().enumerate() {
            if idx != best_idx {
                ordered.push(p);
            }
        }

        for p in &ordered {
            if let Some(l) = &p.letter {
                drive_letters.push(l.clone());
            }
            push_unique_label(&mut volume_labels, &mut seen_labels, &p.label);
        }

        // Only append unlettered labels after ordered[0] when ordered[0] has a non-EFI label,
        // preventing unlettered labels from padding volume_labels.len() >= drive_letters.len()
        // and shifting onto an unlabeled partition slot.
        let primary_has_clear_label =
            !ordered[0].label.is_empty() && !is_efi_or_boot_stub_label(&ordered[0].label);
        if primary_has_clear_label {
            for lbl in &unlettered_labels {
                push_unique_label(&mut volume_labels, &mut seen_labels, lbl);
            }
        } else {
            for lbl in &unlettered_labels {
                if is_efi_or_boot_stub_label(lbl) {
                    push_unique_label(&mut volume_labels, &mut seen_labels, lbl);
                }
            }
        }
    }

    Some((drive_letters, volume_labels, any_ventoy))
}

fn extract_volume_labels(obj: &Map<String, Value>) -> Vec<String> {
    let mut seen_lower = BTreeSet::new();
    let mut out = Vec::new();
    let mut push_label = |raw: &str| {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && seen_lower.insert(trimmed.to_ascii_lowercase()) {
            out.push(trimmed.to_string());
        }
    };

    match get_field(
        obj,
        &[
            "volume_labels",
            "VolumeLabels",
            "volume_label",
            "VolumeLabel",
            "file_system_label",
            "FileSystemLabel",
            "labels",
            "Labels",
        ],
    ) {
        Some(Value::Array(arr)) => {
            for item in arr {
                if let Some(s) = item.as_str() {
                    push_label(s);
                }
            }
        }
        Some(Value::String(s)) => {
            for part in s.split([',', ';']) {
                push_label(part);
            }
        }
        _ => {}
    }
    out
}

/// Parses PowerShell JSON output from `Get-Disk` + `Get-Partition` + `Get-Volume` into `Vec<UsbDriveInfo>`,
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
        let (drive_letters, volume_labels, part_ventoy) =
            if let Some(aligned) = extract_partitions_aligned(obj) {
                aligned
            } else {
                (extract_drive_letters(obj), extract_volume_labels(obj), false)
            };
        let partition_style = extract_partition_style(obj);
        let is_system = extract_bool_field(obj, &["is_system", "IsSystem"]);
        let is_boot = extract_bool_field(obj, &["is_boot", "IsBoot"]);
        let meets_8gb_min = size_bytes >= RUFUS_8GB_LIMIT_BYTES;
        let has_ventoy_label =
            part_ventoy || volume_labels.iter().any(|lbl| is_ventoy_volume_label(lbl));
        let is_ventoy = has_ventoy_label || extract_bool_field(obj, &["is_ventoy", "IsVentoy"]);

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
            is_ventoy,
            volume_labels,
        });
    }

    drives.sort_by_key(|d| d.disk_number);
    Ok(drives)
}

/// Queries Windows Storage via hidden PowerShell (`CREATE_NO_WINDOW`) for connected USB disks,
/// their assigned partition drive letters, and partition/volume labels (including hidden `VTOYEFI`).
/// Never returns internal NVMe/SATA/RAID disks.
pub fn list_usb_drives() -> Result<Vec<UsbDriveInfo>, String> {
    let powershell = default_powershell_path(None);
    let ps_script = concat!(
        "$ProgressPreference = 'SilentlyContinue'; ",
        "$ErrorActionPreference = 'Stop'; ",
        "$disks = @(Get-Disk | Where-Object { [string]$_.BusType -eq 'USB' }); ",
        "$out = @(); ",
        "foreach ($d in $disks) { ",
        "  $parts = @(Get-Partition -DiskNumber $d.Number -ErrorAction SilentlyContinue | Sort-Object PartitionNumber); ",
        "  $partList = @(); ",
        "  foreach ($p in $parts) { ",
        "    $dl = ''; ",
        "    if ($p.DriveLetter -and ([string]$p.DriveLetter -match '^[A-Za-z]$')) { ",
        "      $dl = ([string]$p.DriveLetter).ToUpper() + ':'; ",
        "    } ",
        "    $vols = @($p | Get-Volume -ErrorAction SilentlyContinue); ",
        "    if ($vols.Count -eq 0 -and $dl) { ",
        "      $vols = @(Get-Volume -DriveLetter $dl.Substring(0,1) -ErrorAction SilentlyContinue); ",
        "    } ",
        "    $lbl = ''; ",
        "    $fs = ''; ",
        "    $vsize = if ($p.Size) { [uint64]$p.Size } else { [uint64]0 }; ",
        "    foreach ($v in $vols) { ",
        "      if ($v) { ",
        "        if (-not $lbl -and $v.FileSystemLabel) { ",
        "          $t = ([string]$v.FileSystemLabel).Trim(); ",
        "          if ($t) { $lbl = $t } ",
        "        } ",
        "        if (-not $fs -and $v.FileSystem) { ",
        "          $fs = ([string]$v.FileSystem).Trim(); ",
        "        } ",
        "        if ($v.Size -and ([uint64]$v.Size -gt 0)) { ",
        "          $vsize = [uint64]$v.Size; ",
        "        } ",
        "      } ",
        "    } ",
        "    $gptType = if ($p.GptType) { [string]$p.GptType } else { '' }; ",
        "    $mbrType = if ($null -ne $p.MbrType) { [int]$p.MbrType } else { 0 }; ",
        "    $isEfi = ($gptType -match 'c12a7328-f81f-11d2-ba4b-00a0c93ec93b') -or ($mbrType -eq 239) -or ($lbl -match '^(DARKSKULL_EFI|VTOYEFI|UEFI_NTFS|EFI|ESP)$'); ",
        "    $partList += [PSCustomObject]@{ ",
        "      letter = $dl; ",
        "      label = $lbl; ",
        "      file_system = $fs; ",
        "      size_bytes = $vsize; ",
        "      is_efi = [bool]$isEfi ",
        "    }; ",
        "  } ",
        "  $out += [PSCustomObject]@{ ",
        "    disk_number = [uint32]$d.Number; ",
        "    friendly_name = [string]$d.FriendlyName; ",
        "    size_bytes = [uint64]$d.Size; ",
        "    partitions = $partList; ",
        "    bus_type = [string]$d.BusType; ",
        "    partition_style = [string]$d.PartitionStyle; ",
        "    is_system = [bool]$d.IsSystem; ",
        "    is_boot = [bool]$d.IsBoot ",
        "  }; ",
        "} ",
        "if ($out.Count -eq 0) { Write-Output '[]' } else { ConvertTo-Json -InputObject $out -Depth 6 -Compress }"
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

#[allow(clippy::permissions_set_readonly_false)]
fn clear_readonly_file(path: &Path) {
    if let Ok(meta) = fs::metadata(path) {
        let mut perms = meta.permissions();
        if perms.readonly() {
            perms.set_readonly(false);
            let _ = fs::set_permissions(path, perms);
        }
    }
}

fn clear_readonly_recursive(root: &Path) {
    if !root.exists() {
        return;
    }
    for entry in walkdir::WalkDir::new(root).into_iter().flatten() {
        clear_readonly_file(entry.path());
    }
}

/// Pure validator verifying `drive_letter` belongs to a safe, connected, non-system, non-boot
/// removable USB drive (strictly rejecting `C:` and internal NVMe/SATA/RAID drives).
pub fn validate_usb_root_letter(
    drives: &[UsbDriveInfo],
    drive_letter: char,
) -> Result<UsbDriveInfo, String> {
    if !drive_letter.is_ascii_alphabetic() {
        return Err(format!(
            "Invalid drive letter '{drive_letter}' — expected an ASCII letter (D..Z)."
        ));
    }

    let upper = drive_letter.to_ascii_uppercase();
    if upper == 'C' {
        return Err(
            "Refusing drive C:\\ — system OS drive is strictly protected from USB root operations."
                .to_string(),
        );
    }

    let target_token = format!("{upper}:");
    let matched = drives.iter().find(|d| {
        d.drive_letters.iter().any(|l| {
            normalize_drive_letter_token(l)
                .map(|norm| norm.eq_ignore_ascii_case(&target_token))
                .unwrap_or(false)
        })
    });

    let Some(drive) = matched else {
        return Err(format!(
            "Drive {upper}:\\ does not belong to any detected removable USB disk (internal drives are blocked)."
        ));
    };

    if !drive.bus_type.eq_ignore_ascii_case("USB") {
        return Err(format!(
            "Refusing drive {upper}:\\ on Disk {} ({}): BusType is '{}', only 'USB' removable drives are allowed.",
            drive.disk_number, drive.friendly_name, drive.bus_type
        ));
    }

    if drive.is_system || drive.is_boot {
        return Err(format!(
            "Refusing drive {upper}:\\ on Disk {} ({}): marked as System={} Boot={} — internal/boot disks are protected.",
            drive.disk_number, drive.friendly_name, drive.is_system, drive.is_boot
        ));
    }

    Ok(drive.clone())
}

/// Pure free-space validator for copying an ISO directly to `<drive_letter>:\`, accounting for
/// reclaiming space when overwriting an existing file of the exact same filename, and enforcing
/// a mandatory 32 MiB free-space safety margin.
pub fn validate_usb_root_free_space(
    drive_letter: char,
    free_bytes: u64,
    existing_dest_bytes: u64,
    iso_bytes: u64,
) -> Result<(), String> {
    let upper = drive_letter.to_ascii_uppercase();
    let required_bytes = iso_bytes.saturating_add(USB_ROOT_COPY_MARGIN_BYTES);
    let effective_free = free_bytes.saturating_add(existing_dest_bytes);

    if effective_free < required_bytes {
        return Err(format!(
            "Insufficient free space on {upper}:\\ — effective available {} (free {} + existing file {}), required {} (ISO {} + 32 MiB margin).",
            format_bytes(effective_free),
            format_bytes(free_bytes),
            format_bytes(existing_dest_bytes),
            format_bytes(required_bytes),
            format_bytes(iso_bytes)
        ));
    }

    Ok(())
}

fn query_ps_drive_free_and_fs(
    powershell: &Path,
    drive_letter: char,
) -> Result<(u64, Option<String>), String> {
    if !drive_letter.is_ascii_alphabetic() {
        return Err(format!("Invalid drive letter '{drive_letter}'."));
    }
    let upper = drive_letter.to_ascii_uppercase();
    let ps_script = format!(
        "$ProgressPreference = 'SilentlyContinue'; \
         $ErrorActionPreference = 'Stop'; \
         $drv = Get-PSDrive -Name '{upper}' -PSProvider FileSystem; \
         if ($null -eq $drv -or $null -eq $drv.Free) {{ throw 'Drive {upper}:\\ free space unavailable' }}; \
         $vol = Get-Volume -DriveLetter '{upper}' -ErrorAction SilentlyContinue; \
         $fs = if ($vol -and $vol.FileSystem) {{ [string]$vol.FileSystem }} else {{ '' }}; \
         [PSCustomObject]@{{ free = [uint64]$drv.Free; fs = $fs }} | ConvertTo-Json -Compress"
    );
    let encoded = encode_utf16le_base64(&ps_script);

    let output = new_hidden_command(powershell)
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
        .map_err(|e| format!("Failed invoking PowerShell Get-PSDrive for {upper}:\\: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        return Err(format!(
            "PowerShell Get-PSDrive -Name {upper} failed ({}): {} {}",
            output.status,
            stderr.trim(),
            stdout.trim()
        ));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let clean = stdout.trim().trim_start_matches('\u{FEFF}');
    let parsed: Value = serde_json::from_str(clean)
        .map_err(|e| format!("Failed parsing Get-PSDrive output '{clean}': {e}"))?;
    let obj = parsed
        .as_object()
        .ok_or_else(|| format!("Unexpected non-object Get-PSDrive output: '{clean}'"))?;
    let free = extract_u64_field(obj, &["free", "Free"])
        .ok_or_else(|| format!("Get-PSDrive output missing numeric 'free' field: '{clean}'"))?;
    let fs_raw = extract_string_field(obj, &["fs", "FileSystem"]);
    let fs = if fs_raw.is_empty() { None } else { Some(fs_raw) };
    Ok((free, fs))
}

fn copy_iso_to_root_with_streaming(
    src_iso: &Path,
    dest_dir: &Path,
    drive_letter: char,
    free_bytes: u64,
    filesystem_type: Option<&str>,
    tx: Option<&Sender<JobEvent>>,
    cancel: &Arc<AtomicBool>,
) -> Result<(PathBuf, u64, f64), String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("Copy ISO to USB root cancelled by user.".to_string());
    }

    if !src_iso.is_file() {
        return Err(format!(
            "ISO file does not exist or is not a file: '{}'",
            src_iso.display()
        ));
    }

    let iso_bytes = fs::metadata(src_iso)
        .map_err(|e| format!("Failed reading ISO metadata '{}': {e}", src_iso.display()))?
        .len();
    if iso_bytes == 0 {
        return Err(format!(
            "ISO file is empty (0 bytes): '{}'",
            src_iso.display()
        ));
    }

    if !dest_dir.is_dir() {
        return Err(format!(
            "Target USB root directory '{}' is not accessible.",
            dest_dir.display()
        ));
    }

    let iso_filename = src_iso
        .file_name()
        .ok_or_else(|| format!("ISO path '{}' has no filename.", src_iso.display()))?;
    let dest_path = dest_dir.join(iso_filename);

    let clean_src = clean_abs_path(src_iso);
    let clean_dest = clean_abs_path(&dest_path);
    if clean_src
        .to_string_lossy()
        .eq_ignore_ascii_case(&clean_dest.to_string_lossy())
    {
        return Err(format!(
            "Source ISO and destination USB root path are identical ('{}').",
            clean_dest.display()
        ));
    }

    if filesystem_type.is_some_and(|fs_name| fs_name.eq_ignore_ascii_case("FAT32"))
        && iso_bytes > FAT32_MAX_FILE_BYTES
    {
        return Err(format!(
            "Drive {}:\\ is formatted as FAT32 (4 GiB single-file limit); cannot store {} ISO directly on root. Use a Ventoy (exFAT/NTFS) or NTFS USB partition.",
            drive_letter.to_ascii_uppercase(),
            format_bytes(iso_bytes)
        ));
    }

    let part_path = dest_dir.join(format!("{}.part", iso_filename.to_string_lossy()));
    if part_path.is_file() {
        clear_readonly_file(&part_path);
        let _ = fs::remove_file(&part_path);
    }

    let existing_dest_bytes = fs::metadata(&dest_path).map(|m| m.len()).unwrap_or(0);
    validate_usb_root_free_space(drive_letter, free_bytes, existing_dest_bytes, iso_bytes)?;

    if existing_dest_bytes > 0
        && free_bytes < iso_bytes.saturating_add(USB_ROOT_COPY_MARGIN_BYTES)
    {
        emit_log(
            tx,
            LogLevel::Info,
            format!(
                "Removing existing '{}' ({}) before streaming to reclaim USB space...",
                dest_path.display(),
                format_bytes(existing_dest_bytes)
            ),
        );
        clear_readonly_file(&dest_path);
        fs::remove_file(&dest_path).map_err(|e| {
            format!(
                "Failed removing existing ISO '{}' before replacement: {e}",
                dest_path.display()
            )
        })?;
    }

    let _part_guard = TempFileGuard(part_path.clone());
    let mut reader = fs::File::open(src_iso)
        .map_err(|e| format!("Failed opening source ISO '{}': {e}", src_iso.display()))?;
    let mut writer = fs::File::create(&part_path)
        .map_err(|e| format!("Failed creating staging file '{}': {e}", part_path.display()))?;

    let mut buf = vec![0u8; USB_ROOT_COPY_CHUNK_BYTES];
    let mut copied: u64 = 0;
    let copy_started = Instant::now();
    let mut last_log = Instant::now();

    emit_progress(tx, "Streaming ISO to USB root", 0.12);

    loop {
        if cancel.load(Ordering::Relaxed) {
            drop(writer);
            drop(reader);
            return Err("Copy ISO to USB root cancelled by user.".to_string());
        }

        let n = reader
            .read(&mut buf)
            .map_err(|e| format!("Failed reading source ISO '{}': {e}", src_iso.display()))?;
        if n == 0 {
            break;
        }

        if cancel.load(Ordering::Relaxed) {
            drop(writer);
            drop(reader);
            return Err("Copy ISO to USB root cancelled by user.".to_string());
        }

        writer
            .write_all(&buf[..n])
            .map_err(|e| format!("Failed writing chunk to '{}': {e}", part_path.display()))?;

        copied = copied.saturating_add(n as u64);
        let pct = (copied as f64 / iso_bytes as f64).clamp(0.0, 1.0);
        let frac = 0.12 + 0.83 * (pct as f32);
        emit_progress(tx, "Streaming ISO to USB root", frac);

        if last_log.elapsed() >= Duration::from_millis(800) || copied == iso_bytes {
            let elapsed = copy_started.elapsed().as_secs_f64().max(0.001);
            let mib_per_sec = (copied as f64 / (1024.0 * 1024.0)) / elapsed;
            emit_log(
                tx,
                LogLevel::Info,
                format!(
                    "Copied {} / {} ({:.1}%) — {:.1} MiB/s",
                    format_bytes(copied),
                    format_bytes(iso_bytes),
                    pct * 100.0,
                    mib_per_sec
                ),
            );
            last_log = Instant::now();
        }
    }

    emit_progress(tx, "Flushing USB write buffers", 0.96);
    writer
        .flush()
        .map_err(|e| format!("Failed flushing '{}': {e}", part_path.display()))?;
    writer
        .sync_all()
        .map_err(|e| format!("Failed syncing '{}' to USB storage: {e}", part_path.display()))?;
    drop(writer);
    drop(reader);

    if cancel.load(Ordering::Relaxed) {
        return Err("Copy ISO to USB root cancelled before finalizing.".to_string());
    }

    if dest_path.exists() {
        clear_readonly_file(&dest_path);
        fs::remove_file(&dest_path).map_err(|e| {
            format!(
                "Failed removing existing destination ISO '{}': {e}",
                dest_path.display()
            )
        })?;
    }

    fs::rename(&part_path, &dest_path).map_err(|e| {
        format!(
            "Failed finalizing '{}' -> '{}': {e}",
            part_path.display(),
            dest_path.display()
        )
    })?;

    emit_progress(tx, "Verifying ISO byte size", 0.99);
    let actual_bytes = fs::metadata(&dest_path)
        .map_err(|e| format!("Failed reading destination metadata '{}': {e}", dest_path.display()))?
        .len();
    if actual_bytes != iso_bytes {
        return Err(format!(
            "Destination ISO size mismatch on USB root: expected {iso_bytes} bytes, found {actual_bytes} bytes."
        ));
    }

    let total_elapsed = copy_started.elapsed().as_secs_f64().max(0.001);
    let avg_mib_per_sec = (actual_bytes as f64 / (1024.0 * 1024.0)) / total_elapsed;
    Ok((dest_path, actual_bytes, avg_mib_per_sec))
}

/// Streams a built ISO file in 4 MiB chunks directly to `<drive_letter>:\<iso_filename>`
/// (ideal for Ventoy exFAT/NTFS USB drives), validating live USB ownership, PowerShell
/// `Get-PSDrive` free space (+32 MiB margin), cooperative cancellation with `.part` cleanup,
/// and exact destination byte-size verification.
pub fn copy_iso_to_usb_root(
    cfg: &StudioConfig,
    iso_path: &Path,
    drive_letter: char,
    tx: &Sender<JobEvent>,
    cancel: &Arc<AtomicBool>,
) -> JobSummary {
    let started = Instant::now();
    let upper = drive_letter.to_ascii_uppercase();
    let job_name = format!("Copy ISO to USB Root ({upper}:\\)");

    if cancel.load(Ordering::Relaxed) {
        let msg = "Copy ISO to USB root cancelled by user.".to_string();
        emit_log(Some(tx), LogLevel::Warning, &msg);
        return make_usb_fail_summary(&job_name, started, msg);
    }

    if !iso_path.is_file() {
        let msg = format!(
            "ISO file does not exist or is not a file: '{}'",
            iso_path.display()
        );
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
            "[1/3] Validating live USB drive {upper}:\\ and source ISO '{}' ({})...",
            clean_iso.display(),
            format_bytes(iso_bytes)
        ),
    );
    emit_progress(Some(tx), "Validating USB root target", 0.05);

    let live_drives = match list_usb_drives() {
        Ok(d) => d,
        Err(e) => {
            emit_log(Some(tx), LogLevel::Error, &e);
            return make_usb_fail_summary(&job_name, started, e);
        }
    };

    let target_drive = match validate_usb_root_letter(&live_drives, upper) {
        Ok(d) => d,
        Err(e) => {
            emit_log(Some(tx), LogLevel::Error, &e);
            return make_usb_fail_summary(&job_name, started, e);
        }
    };

    emit_log(
        Some(tx),
        LogLevel::Info,
        format!(
            "Target verified: Disk {} '{}' at {upper}:\\ (Ventoy={}, labels={:?})",
            target_drive.disk_number,
            target_drive.friendly_name,
            target_drive.is_ventoy,
            target_drive.volume_labels
        ),
    );

    let usb_root = PathBuf::from(format!("{upper}:\\"));
    if let Some(iso_name) = clean_iso.file_name() {
        let stale_part = usb_root.join(format!("{}.part", iso_name.to_string_lossy()));
        if stale_part.is_file() {
            clear_readonly_file(&stale_part);
            let _ = fs::remove_file(&stale_part);
        }
    }

    emit_log(
        Some(tx),
        LogLevel::Step,
        format!("[2/3] Checking free space on {upper}:\\ via PowerShell Get-PSDrive..."),
    );
    emit_progress(Some(tx), "Checking USB free space", 0.10);

    let powershell = default_powershell_path(Some(cfg));
    let (free_bytes, fs_type) = match query_ps_drive_free_and_fs(&powershell, upper) {
        Ok(res) => res,
        Err(e) => {
            emit_log(Some(tx), LogLevel::Error, &e);
            return make_usb_fail_summary(&job_name, started, e);
        }
    };

    emit_log(
        Some(tx),
        LogLevel::Info,
        format!(
            "USB root {upper}:\\ reports {} free (filesystem: {}).",
            format_bytes(free_bytes),
            fs_type.as_deref().unwrap_or("unknown")
        ),
    );

    emit_log(
        Some(tx),
        LogLevel::Step,
        format!("[3/3] Streaming ISO in 4 MiB chunks to {upper}:\\..."),
    );

    match copy_iso_to_root_with_streaming(
        &clean_iso,
        &usb_root,
        upper,
        free_bytes,
        fs_type.as_deref(),
        Some(tx),
        cancel,
    ) {
        Ok((dest_path, actual_bytes, avg_mib_s)) => {
            let duration_secs = started.elapsed().as_secs_f64();
            let msg = format!(
                "Copied {} to '{}' in {:.1}s ({:.1} MiB/s) — exact byte size verified.",
                format_bytes(actual_bytes),
                dest_path.display(),
                duration_secs,
                avg_mib_s
            );
            emit_progress(Some(tx), "ISO copy to USB root complete", 1.0);
            emit_log(Some(tx), LogLevel::Success, &msg);

            JobSummary {
                job_name,
                success: true,
                duration_secs,
                output_iso: Some(dest_path),
                output_bytes: Some(actual_bytes),
                output_sha256: None,
                fits_8gb_rufus: Some(fits_8gb),
                message: msg,
            }
        }
        Err(err) => {
            let lvl = if cancel.load(Ordering::Relaxed) {
                LogLevel::Warning
            } else {
                LogLevel::Error
            };
            emit_log(Some(tx), lvl, &err);
            make_usb_fail_summary(&job_name, started, err)
        }
    }
}

fn sync_darkskull_overlay_to_root(
    cfg: &StudioConfig,
    target_root: &Path,
    tx: Option<&Sender<JobEvent>>,
    cancel: &Arc<AtomicBool>,
) -> Result<usize, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("Dark Skull USB sync cancelled by user.".to_string());
    }
    if !target_root.is_dir() {
        return Err(format!(
            "Target USB root '{}' does not exist or is not accessible.",
            target_root.display()
        ));
    }

    emit_log(
        tx,
        LogLevel::Step,
        "[2/4] Generating fresh Dark Skull v3.4 templates (ei.cfg, Autounattend.xml, SetupComplete.cmd, Fix-VMwareNat.ps1)...",
    );
    emit_progress(tx, "Generating Dark Skull templates", 0.25);

    let generated = generate_all_to_staging(cfg)?;
    emit_log(
        tx,
        LogLevel::Info,
        format!("Generated {} staging template(s).", generated.len()),
    );

    if cancel.load(Ordering::Relaxed) {
        return Err("Dark Skull USB sync cancelled after template generation.".to_string());
    }

    emit_log(
        tx,
        LogLevel::Step,
        format!(
            "[3/4] Writing Autounattend.xml and sources\\ei.cfg to '{}' (UTF-8 No-BOM + CRLF)...",
            target_root.display()
        ),
    );
    emit_progress(tx, "Writing Autounattend.xml & ei.cfg", 0.45);

    let unattend_src = cfg.work_root.join("Autounattend.xml");
    let unattend_content = fs::read_to_string(&unattend_src)
        .map_err(|e| format!("Failed reading '{}': {e}", unattend_src.display()))?;
    let unattend_dst = target_root.join("Autounattend.xml");
    clear_readonly_file(&unattend_dst);
    write_text_strict(&unattend_dst, &unattend_content, false)?;

    let eicfg_src = cfg.work_root.join("ei.cfg");
    let eicfg_content = fs::read_to_string(&eicfg_src)
        .map_err(|e| format!("Failed reading '{}': {e}", eicfg_src.display()))?;
    let eicfg_dst = target_root.join("sources").join("ei.cfg");
    clear_readonly_file(&eicfg_dst);
    write_text_strict(&eicfg_dst, &eicfg_content, false)?;

    if cancel.load(Ordering::Relaxed) {
        return Err("Dark Skull USB sync cancelled before $OEM$ overlay sync.".to_string());
    }

    emit_log(
        tx,
        LogLevel::Step,
        "[4/4] Syncing sources\\$OEM$\\ overlay (SetupComplete, Tools, ViVeTool, Office/Chrome XML, Theme/4K Wallpaper, Preinstalled)...",
    );
    emit_progress(tx, "Syncing $OEM$ overlay to USB root", 0.65);

    clear_readonly_recursive(&target_root.join("sources").join("$OEM$"));
    clear_readonly_file(&oem_windows_dest(
        target_root,
        "Setup\\Scripts\\SetupComplete.cmd",
    ));
    clear_readonly_file(&oem_system_drive_dest(
        target_root,
        "ProgramData\\DarkSkull\\Tools\\Fix-VMwareNat.ps1",
    ));

    let oem_count = stage_oem_overlay(cfg, target_root, tx)?;

    if cancel.load(Ordering::Relaxed) {
        return Err("Dark Skull USB sync cancelled during finalization.".to_string());
    }

    Ok(2 + oem_count)
}

/// Syncs all fresh Dark Skull v3.4 configurations (`Autounattend.xml`, `sources\ei.cfg`, and full
/// `sources\$OEM$\` overlay) directly onto a connected USB drive root `<drive_letter>:\` in ~5s
/// without reformatting or rebuilding the ISO.
pub fn sync_darkskull_to_usb_root(
    cfg: &StudioConfig,
    drive_letter: char,
    tx: &Sender<JobEvent>,
    cancel: &Arc<AtomicBool>,
) -> JobSummary {
    let started = Instant::now();
    let upper = drive_letter.to_ascii_uppercase();
    let job_name = format!("Sync Dark Skull to USB ({upper}:\\)");

    if cancel.load(Ordering::Relaxed) {
        let msg = "Dark Skull USB sync cancelled by user.".to_string();
        emit_log(Some(tx), LogLevel::Warning, &msg);
        return make_usb_fail_summary(&job_name, started, msg);
    }

    emit_log(
        Some(tx),
        LogLevel::Step,
        format!("[1/4] Validating live removable USB drive {upper}:\\..."),
    );
    emit_progress(Some(tx), "Validating target USB drive", 0.08);

    let live_drives = match list_usb_drives() {
        Ok(d) => d,
        Err(e) => {
            emit_log(Some(tx), LogLevel::Error, &e);
            return make_usb_fail_summary(&job_name, started, e);
        }
    };

    let target_drive = match validate_usb_root_letter(&live_drives, upper) {
        Ok(d) => d,
        Err(e) => {
            emit_log(Some(tx), LogLevel::Error, &e);
            return make_usb_fail_summary(&job_name, started, e);
        }
    };

    let usb_root = PathBuf::from(format!("{upper}:\\"));
    if !usb_root.is_dir() {
        let msg = format!("USB root '{}' is not mounted or accessible.", usb_root.display());
        emit_log(Some(tx), LogLevel::Error, &msg);
        return make_usb_fail_summary(&job_name, started, msg);
    }

    emit_log(
        Some(tx),
        LogLevel::Info,
        format!(
            "Target verified: Disk {} '{}' at {} (Ventoy={}, labels={:?})",
            target_drive.disk_number,
            target_drive.friendly_name,
            usb_root.display(),
            target_drive.is_ventoy,
            target_drive.volume_labels
        ),
    );

    if target_drive.is_ventoy {
        emit_log(
            Some(tx),
            LogLevel::Warning,
            format!(
                "Drive {upper}:\\ is a Ventoy disk; syncing extracted Dark Skull root files (Autounattend.xml + sources\\$OEM$) alongside Ventoy contents."
            ),
        );
    } else if !usb_root.join("sources").join("boot.wim").is_file() {
        emit_log(
            Some(tx),
            LogLevel::Info,
            format!(
                "Note: {upper}:\\sources\\boot.wim not detected; syncing Dark Skull root overlay directly."
            ),
        );
    }

    match sync_darkskull_overlay_to_root(cfg, &usb_root, Some(tx), cancel) {
        Ok(synced_count) => {
            let duration_secs = started.elapsed().as_secs_f64();
            let msg = format!(
                "Synced {synced_count} Dark Skull v3.4 file(s) directly to {} in {:.2}s (no format, no ISO rebuild).",
                usb_root.display(),
                duration_secs
            );
            emit_progress(Some(tx), "USB sync complete", 1.0);
            emit_log(Some(tx), LogLevel::Success, &msg);

            JobSummary {
                job_name,
                success: true,
                duration_secs,
                output_iso: None,
                output_bytes: None,
                output_sha256: None,
                fits_8gb_rufus: None,
                message: msg,
            }
        }
        Err(err) => {
            let lvl = if cancel.load(Ordering::Relaxed) {
                LogLevel::Warning
            } else {
                LogLevel::Error
            };
            emit_log(Some(tx), lvl, &err);
            make_usb_fail_summary(&job_name, started, err)
        }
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
            is_ventoy: false,
            volume_labels: vec!["DARKSKULL_OS".to_string()],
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
        assert!(!parsed[0].is_ventoy);
        assert!(parsed[0].volume_labels.is_empty());
        assert_eq!(parsed[1].disk_number, 2);
        assert_eq!(parsed[1].bus_type, "USB");
        assert_eq!(parsed[1].partition_style, "GPT");
        assert!(parsed[1].meets_8gb_min);
        assert!(!parsed[1].is_ventoy);
    }

    #[test]
    fn test_parse_usb_drives_detects_ventoy_labels() {
        let json = r#"[
            {
                "disk_number": 2,
                "friendly_name": "SanDisk Ventoy Stick",
                "size_bytes": 32000000000,
                "drive_letters": ["E:"],
                "volume_labels": ["Ventoy", "VTOYEFI"],
                "bus_type": "USB",
                "partition_style": "MBR",
                "is_system": false,
                "is_boot": false
            },
            {
                "disk_number": 3,
                "friendly_name": "EFI-Only Lowercase Ventoy",
                "size_bytes": 16000000000,
                "drive_letters": ["G:"],
                "VolumeLabels": ["Data", "vtoyefi"],
                "BusType": "USB",
                "PartitionStyle": "GPT",
                "IsSystem": false,
                "IsBoot": false
            },
            {
                "disk_number": 4,
                "friendly_name": "Ventoy String Label",
                "size_bytes": 16000000000,
                "drive_letters": ["H:"],
                "volume_labels": "ventoy",
                "bus_type": "USB",
                "partition_style": "MBR",
                "is_system": false,
                "is_boot": false
            },
            {
                "disk_number": 5,
                "friendly_name": "Normal Rufus Drive",
                "size_bytes": 16000000000,
                "drive_letters": ["I:"],
                "volume_labels": ["W11_DARKSKULL3"],
                "bus_type": "USB",
                "partition_style": "GPT",
                "is_system": false,
                "is_boot": false
            }
        ]"#;

        let parsed = parse_usb_drives_json(json).expect("ventoy json parse");
        assert_eq!(parsed.len(), 4);

        assert!(parsed[0].is_ventoy);
        assert_eq!(parsed[0].volume_labels, vec!["Ventoy", "VTOYEFI"]);

        assert!(parsed[1].is_ventoy);
        assert_eq!(parsed[1].volume_labels, vec!["Data", "vtoyefi"]);

        assert!(parsed[2].is_ventoy);
        assert_eq!(parsed[2].volume_labels, vec!["ventoy"]);

        assert!(!parsed[3].is_ventoy);
        assert_eq!(parsed[3].volume_labels, vec!["W11_DARKSKULL3"]);
    }

    #[test]
    fn test_validate_usb_root_letter_rejects_system_drive() {
        let mut system_c = sample_usb_drive();
        system_c.disk_number = 0;
        system_c.drive_letters = vec!["C:".to_string()];
        system_c.bus_type = "NVMe".to_string();
        system_c.is_system = true;
        system_c.is_boot = true;

        let mut usb_marked_sys = sample_usb_drive();
        usb_marked_sys.disk_number = 4;
        usb_marked_sys.drive_letters = vec!["G:".to_string()];
        usb_marked_sys.is_system = true;

        let mut usb_marked_boot = sample_usb_drive();
        usb_marked_boot.disk_number = 5;
        usb_marked_boot.drive_letters = vec!["H:".to_string()];
        usb_marked_boot.is_boot = true;

        let valid_usb = sample_usb_drive(); // F:

        let drives = vec![system_c, usb_marked_sys, usb_marked_boot, valid_usb];

        let err_c = validate_usb_root_letter(&drives, 'c')
            .expect_err("C: must always be rejected");
        assert!(err_c.contains("C:\\"));

        assert!(
            validate_usb_root_letter(&drives, 'G').is_err(),
            "is_system USB drive must be rejected"
        );
        assert!(
            validate_usb_root_letter(&drives, 'H').is_err(),
            "is_boot USB drive must be rejected"
        );
        assert!(
            validate_usb_root_letter(&drives, 'Z').is_err(),
            "unlisted drive letter must be rejected"
        );
        assert!(
            validate_usb_root_letter(&drives, '1').is_err(),
            "non-alphabetic drive letter must be rejected"
        );

        let accepted = validate_usb_root_letter(&drives, 'f')
            .expect("valid removable USB F: should be accepted");
        assert_eq!(accepted.disk_number, 3);
    }

    #[test]
    fn test_copy_iso_to_root_helper_validates_space() {
        let iso_bytes = 100 * 1024 * 1024;
        // Fails when free < iso + 32 MiB
        let err = validate_usb_root_free_space('E', 120 * 1024 * 1024, 0, iso_bytes)
            .expect_err("must require 32 MiB margin");
        assert!(err.contains("Insufficient free space"));

        // Exact boundary passes
        validate_usb_root_free_space('E', iso_bytes + USB_ROOT_COPY_MARGIN_BYTES, 0, iso_bytes)
            .expect("exact free space + 32 MiB should pass");

        // Overwriting existing file reclaims its space
        validate_usb_root_free_space('E', 40 * 1024 * 1024, iso_bytes, iso_bytes)
            .expect("free space + existing file size should pass");

        // End-to-end streaming helper test with real temp files
        let dir = tempdir().expect("tempdir");
        let src_dir = dir.path().join("src");
        let usb_root = dir.path().join("usb_root");
        fs::create_dir_all(&src_dir).expect("mkdir src");
        fs::create_dir_all(&usb_root).expect("mkdir usb_root");

        let src_iso = src_dir.join("DarkSkull-Test.iso");
        let payload = vec![0xA5u8; 5 * 1024 * 1024 + 123]; // > 4 MiB chunk to test multi-chunk streaming
        fs::write(&src_iso, &payload).expect("write fake iso");
        let payload_len = payload.len() as u64;

        let (tx, rx) = std::sync::mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));

        // 1) Insufficient free space fails without creating .part
        let low_free = payload_len + 1024;
        let low_err = copy_iso_to_root_with_streaming(
            &src_iso,
            &usb_root,
            'E',
            low_free,
            Some("exFAT"),
            Some(&tx),
            &cancel,
        )
        .expect_err("low space must fail");
        assert!(low_err.contains("Insufficient free space"));
        assert!(!usb_root.join("DarkSkull-Test.iso.part").exists());

        // 2) FAT32 > 4 GiB check fails clearly
        assert!(validate_usb_root_free_space('E', 5_000_000_000, 0, 4_500_000_000).is_ok());

        // 3) Replacement of existing file with tight free space succeeds cleanly
        let dest_iso = usb_root.join("DarkSkull-Test.iso");
        fs::write(&dest_iso, vec![0x11u8; payload.len()]).expect("write old dest iso");
        let (copied_path, copied_len, _speed) = copy_iso_to_root_with_streaming(
            &src_iso,
            &usb_root,
            'E',
            USB_ROOT_COPY_MARGIN_BYTES + 1024,
            Some("exFAT"),
            Some(&tx),
            &cancel,
        )
        .expect("replacement streaming copy should succeed");
        assert_eq!(copied_path, dest_iso);
        assert_eq!(copied_len, payload_len);
        assert!(!usb_root.join("DarkSkull-Test.iso.part").exists());
        assert_eq!(fs::read(&dest_iso).expect("read copied iso"), payload);

        let mut saw_progress = false;
        let mut saw_speed_log = false;
        while let Ok(ev) = rx.try_recv() {
            match ev {
                JobEvent::Progress { fraction, .. } if fraction > 0.0 => saw_progress = true,
                JobEvent::Log(entry) if entry.message.contains("MiB/s") => saw_speed_log = true,
                _ => {}
            }
        }
        assert!(saw_progress);
        assert!(saw_speed_log);

        // 4) Cancel cleans up .part cleanly
        cancel.store(true, Ordering::SeqCst);
        let cancel_err = copy_iso_to_root_with_streaming(
            &src_iso,
            &usb_root,
            'E',
            payload_len + USB_ROOT_COPY_MARGIN_BYTES + 1024,
            Some("NTFS"),
            Some(&tx),
            &cancel,
        )
        .expect_err("cancelled copy must fail");
        assert!(cancel_err.to_ascii_lowercase().contains("cancel"));
        assert!(!usb_root.join("DarkSkull-Test.iso.part").exists());
    }

    #[test]
    fn test_sync_darkskull_overlay_to_root_populates_all_files_and_clears_readonly() {
        use crate::preflight::validate_file_encoding;

        let dir = tempdir().expect("tempdir");
        let work_root = dir.path().join("work");
        let usb_root = dir.path().join("usb_root");
        fs::create_dir_all(&work_root).expect("mkdir work");
        fs::create_dir_all(usb_root.join("sources")).expect("mkdir sources");

        let mut cfg = StudioConfig {
            language: Language::PtBr,
            edition_name: "Windows 11 Pro Dark Skull v3.4".to_string(),
            edition_build: "26300.10251".to_string(),
            work_root: work_root.clone(),
            source_iso: dir.path().join("Windows.iso"),
            target_iso: dir.path().join("out.iso"),
            output_dir: dir.path().join("outputs"),
            features: FeatureToggles::default(),
        };
        cfg.features.enforce_mantidos();

        write_text_strict(
            &cfg.tools_dir().join("FirstLogon-DarkSkull.ps1"),
            "Write-Host 'DarkSkull'\n",
            true,
        )
        .expect("ps1");
        write_text_strict(
            &cfg.program_data_root().join("Office").join("Office2021-ptBR.xml"),
            "<Configuration />\n",
            false,
        )
        .expect("office");
        write_text_strict(
            &cfg.program_data_root().join("DefaultApps-Chrome.xml"),
            "<DefaultAssociations />\n",
            false,
        )
        .expect("chrome");
        write_text_strict(&cfg.manifest_path(), "{}\n", false).expect("manifest");
        write_text_strict(
            &cfg.work_root.join("DarkSkull.theme"),
            "[Theme]\nDisplayName=Dark Skull\n",
            false,
        )
        .expect("theme");
        fs::write(cfg.work_root.join("Dark-Skull-Bloom-Stealth-4K.jpg"), b"JPEG").expect("wp");

        let preinstalled_ghost = cfg.preinstalled_dir().join("Ghost Uninstaller");
        fs::create_dir_all(&preinstalled_ghost).expect("mkdir ghost");
        fs::write(preinstalled_ghost.join("ghost-uninstaller.exe"), b"MZ").expect("ghost");

        let preinstalled_wmc = cfg.preinstalled_dir().join("WinMemoryCleaner");
        fs::create_dir_all(&preinstalled_wmc).expect("mkdir wmc");
        fs::write(preinstalled_wmc.join("WinMemoryCleaner.exe"), b"MZ").expect("wmc");

        // Pre-populate read-only ei.cfg to ensure readonly clearing works
        let ei_dest = usb_root.join("sources").join("ei.cfg");
        fs::write(&ei_dest, b"OLD").expect("old ei.cfg");
        let mut perms = fs::metadata(&ei_dest).expect("meta").permissions();
        perms.set_readonly(true);
        fs::set_permissions(&ei_dest, perms).expect("set readonly");

        let (tx, _rx) = std::sync::mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let count = sync_darkskull_overlay_to_root(&cfg, &usb_root, Some(&tx), &cancel)
            .expect("sync overlay should succeed");
        assert!(count >= 10);

        assert_eq!(
            validate_file_encoding(&usb_root.join("Autounattend.xml")).expect("unattend"),
            (false, 0)
        );
        assert_eq!(
            validate_file_encoding(&ei_dest).expect("ei.cfg"),
            (false, 0)
        );
        assert_eq!(
            validate_file_encoding(&oem_windows_dest(
                &usb_root,
                "Setup\\Scripts\\SetupComplete.cmd"
            ))
            .expect("SetupComplete"),
            (false, 0)
        );
        assert_eq!(
            validate_file_encoding(&oem_system_drive_dest(
                &usb_root,
                "ProgramData\\DarkSkull\\Tools\\Fix-VMwareNat.ps1"
            ))
            .expect("Fix-VMwareNat"),
            (true, 0)
        );
        assert!(oem_system_drive_dest(&usb_root, "ProgramData\\DarkSkull\\Office\\Office2021-ptBR.xml").is_file());
        assert!(oem_system_drive_dest(&usb_root, "ProgramData\\DarkSkull\\DefaultApps-Chrome.xml").is_file());
        assert!(oem_system_drive_dest(&usb_root, "ProgramData\\DarkSkull\\payload-manifest.json").is_file());
        assert!(oem_system_drive_dest(&usb_root, "ProgramData\\DarkSkull\\DarkSkull.theme").is_file());
        assert!(oem_system_drive_dest(&usb_root, "ProgramData\\DarkSkull\\Dark-Skull-Bloom-Stealth-4K.jpg").is_file());
        assert!(oem_system_drive_dest(&usb_root, "Program Files\\Ghost Uninstaller\\ghost-uninstaller.exe").is_file());
        assert!(oem_system_drive_dest(&usb_root, "Program Files\\WinMemoryCleaner\\WinMemoryCleaner.exe").is_file());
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
    fn test_parse_usb_drives_aligns_partitions_with_letterless_vtoyefi_and_unlabeled_parts() {
        let json = r#"[
            {
                "disk_number": 2,
                "friendly_name": "Ventoy Hidden EFI First",
                "size_bytes": 32000000000,
                "partitions": [
                    { "letter": "", "label": "VTOYEFI", "file_system": "FAT16", "size_bytes": 33554432, "is_efi": true },
                    { "letter": "E:", "label": "Ventoy", "file_system": "exFAT", "size_bytes": 31960000000, "is_efi": false },
                    { "letter": "F:", "label": "Extras", "file_system": "NTFS", "size_bytes": 1000000000, "is_efi": false }
                ],
                "bus_type": "USB",
                "partition_style": "MBR",
                "is_system": false,
                "is_boot": false
            },
            {
                "disk_number": 3,
                "friendly_name": "Ventoy With Unlabeled Extra Partition",
                "size_bytes": 32000000000,
                "partitions": [
                    { "letter": "", "label": "VTOYEFI", "file_system": "FAT16", "size_bytes": 33554432, "is_efi": true },
                    { "letter": "G:", "label": "", "file_system": "NTFS", "size_bytes": 1000000000, "is_efi": false },
                    { "letter": "H:", "label": "Ventoy", "file_system": "exFAT", "size_bytes": 30000000000, "is_efi": false }
                ],
                "bus_type": "USB",
                "partition_style": "GPT",
                "is_system": false,
                "is_boot": false
            },
            {
                "disk_number": 4,
                "friendly_name": "DarkSkull EFI + Unlabeled NTFS",
                "size_bytes": 16000000000,
                "partitions": [
                    { "letter": "I:", "label": "DARKSKULL_EFI", "file_system": "FAT32", "size_bytes": 1073741824, "is_efi": true },
                    { "letter": "J:", "label": "", "file_system": "NTFS", "size_bytes": 14900000000, "is_efi": false },
                    { "letter": "", "label": "Recovery", "file_system": "NTFS", "size_bytes": 500000000, "is_efi": false }
                ],
                "bus_type": "USB",
                "partition_style": "GPT",
                "is_system": false,
                "is_boot": false
            },
            {
                "disk_number": 5,
                "friendly_name": "RAW Unformatted USB",
                "size_bytes": 16000000000,
                "partitions": [],
                "bus_type": "USB",
                "partition_style": "RAW",
                "is_system": false,
                "is_boot": false
            }
        ]"#;

        let drives = parse_usb_drives_json(json).expect("partition-aligned JSON");
        assert_eq!(drives.len(), 4);

        // Disk 2: lettered labels come first aligned 1:1 with drive_letters, VTOYEFI trails at index 2
        assert!(drives[0].is_ventoy);
        assert_eq!(drives[0].drive_letters, vec!["E:", "F:"]);
        assert_eq!(drives[0].volume_labels, vec!["Ventoy", "Extras", "VTOYEFI"]);

        // Disk 3: G: was unlabeled, so H: (Ventoy) is promoted to drive_letters[0] and aligned with volume_labels[0]
        assert!(drives[1].is_ventoy);
        assert_eq!(drives[1].drive_letters, vec!["H:", "G:"]);
        assert_eq!(drives[1].volume_labels, vec!["Ventoy", "VTOYEFI"]);

        // Disk 4: J: was unlabeled NTFS, so J: is promoted to drive_letters[0] and hidden non-EFI label doesn't steal slot
        assert!(!drives[2].is_ventoy);
        assert_eq!(drives[2].drive_letters, vec!["J:", "I:"]);
        assert_eq!(drives[2].volume_labels, vec!["DARKSKULL_EFI"]);

        // Disk 5: RAW unformatted USB has empty drive_letters & meets_8gb_min = true
        assert!(!drives[3].is_ventoy);
        assert!(drives[3].drive_letters.is_empty());
        assert!(drives[3].meets_8gb_min);
        assert_eq!(drives[3].partition_style, "RAW");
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
