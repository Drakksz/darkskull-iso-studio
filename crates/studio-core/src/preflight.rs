use crate::config::{
    format_bytes, PayloadManifest, StudioConfig, ToolPaths, RUFUS_8GB_LIMIT_BYTES,
};
use crate::wim_engine::parse_dism_mount_dirs;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fmt::Write as FmtWrite;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use walkdir::WalkDir;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const SHA256_BUF_SIZE: usize = 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckItem {
    pub category: String,
    pub name: String,
    pub passed: bool,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreflightReport {
    pub passed: bool,
    pub checks: Vec<CheckItem>,
    pub manifest: Option<PayloadManifest>,
    pub manifest_total_bytes: u64,
    pub target_iso_bytes: Option<u64>,
    pub target_iso_fits_8gb: Option<bool>,
    pub dism_mount_count: usize,
    pub source_iso_attached: bool,
    pub staged_updates: Vec<(String, u64)>,
}

/// Computes the uppercase hexadecimal SHA-256 digest of a file using a streaming 1 MiB buffer.
pub fn sha256_file(path: &Path) -> Result<String, String> {
    let mut file = File::open(path)
        .map_err(|e| format!("Failed to open '{}' for SHA-256: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; SHA256_BUF_SIZE];

    loop {
        let read = file
            .read(&mut buf)
            .map_err(|e| format!("Failed to read '{}' for SHA-256: {e}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }

    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(&mut hex, "{byte:02X}");
    }
    Ok(hex)
}

/// Loads and deserializes `payload-manifest.json`, stripping an optional UTF-8 BOM if present.
pub fn load_manifest(path: &Path) -> Result<PayloadManifest, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("Failed to read manifest '{}': {e}", path.display()))?;
    let clean = raw.trim_start_matches('\u{FEFF}');
    serde_json::from_str::<PayloadManifest>(clean)
        .map_err(|e| format!("Failed to parse manifest '{}': {e}", path.display()))
}

/// Validates UTF-8 readability and inspects BOM + bare LF counts.
/// Returns `(has_utf8_bom, bare_lf_count)`.
pub fn validate_file_encoding(path: &Path) -> Result<(bool, usize), String> {
    let bytes = std::fs::read(path)
        .map_err(|e| format!("Failed to read '{}' for encoding check: {e}", path.display()))?;
    let has_utf8_bom = bytes.starts_with(&[0xEF, 0xBB, 0xBF]);
    let content = if has_utf8_bom {
        &bytes[3..]
    } else {
        &bytes[..]
    };

    std::str::from_utf8(content)
        .map_err(|e| format!("Invalid UTF-8 encoding in '{}': {e}", path.display()))?;

    let mut bare_lf_count = 0usize;
    for (idx, &b) in content.iter().enumerate() {
        if b == b'\n' && (idx == 0 || content[idx - 1] != b'\r') {
            bare_lf_count += 1;
        }
    }

    Ok((has_utf8_bom, bare_lf_count))
}

/// Runs all Dark Skull v3.4 preflight checks against `cfg` and returns a structured report.
pub fn run_preflight(cfg: &StudioConfig, verify_manifest_sha256: bool) -> PreflightReport {
    let mut checks = Vec::new();
    let tools = ToolPaths::discover(&cfg.work_root);

    check_tools(&tools, &mut checks);
    check_source_iso(cfg, &mut checks);
    check_powershell_scripts(cfg, &tools, &mut checks);
    check_non_bom_crlf_files(cfg, &mut checks);

    let (manifest, manifest_total_bytes) = check_manifest(cfg, verify_manifest_sha256, &mut checks);
    check_preinstalled_apps(cfg, &mut checks);
    let staged_updates = check_staged_updates(cfg, &mut checks);
    let (target_iso_bytes, target_iso_fits_8gb) = check_target_iso_gate(cfg, &mut checks);
    let dism_mount_count = check_dism_mounts(&tools, &mut checks);
    let source_iso_attached = check_source_iso_attached(cfg, &tools, &mut checks);

    let passed = checks.iter().all(|c| c.passed);

    PreflightReport {
        passed,
        checks,
        manifest,
        manifest_total_bytes,
        target_iso_bytes,
        target_iso_fits_8gb,
        dism_mount_count,
        source_iso_attached,
        staged_updates,
    }
}

fn new_hidden_command(program: &Path) -> Command {
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

fn check_tools(tools: &ToolPaths, checks: &mut Vec<CheckItem>) {
    checks.push(CheckItem {
        category: "Tools".to_string(),
        name: "dism.exe".to_string(),
        passed: tools.dism.is_file(),
        detail: if tools.dism.is_file() {
            tools.dism.display().to_string()
        } else {
            format!("Missing at {}", tools.dism.display())
        },
    });

    checks.push(match &tools.oscdimg {
        Some(p) if p.is_file() => CheckItem {
            category: "Tools".to_string(),
            name: "oscdimg.exe".to_string(),
            passed: true,
            detail: p.display().to_string(),
        },
        _ => CheckItem {
            category: "Tools".to_string(),
            name: "oscdimg.exe".to_string(),
            passed: false,
            detail: "Not found in work_root or Windows ADK Deployment Tools".to_string(),
        },
    });

    checks.push(match &tools.wimlib {
        Some(p) if p.is_file() => CheckItem {
            category: "Tools".to_string(),
            name: "wimlib-imagex.exe".to_string(),
            passed: true,
            detail: p.display().to_string(),
        },
        _ => CheckItem {
            category: "Tools".to_string(),
            name: "wimlib-imagex.exe".to_string(),
            passed: false,
            detail: "Not found in work_root\\wimlib or system PATH locations".to_string(),
        },
    });

    checks.push(match &tools.vivetool {
        Some(p) if p.is_file() => CheckItem {
            category: "Tools".to_string(),
            name: "ViVeTool.exe".to_string(),
            passed: true,
            detail: p.display().to_string(),
        },
        _ => CheckItem {
            category: "Tools".to_string(),
            name: "ViVeTool.exe".to_string(),
            passed: false,
            detail: "Not found in ProgramData\\DarkSkull\\Tools\\ViVeTool or work_root".to_string(),
        },
    });
}

fn check_source_iso(cfg: &StudioConfig, checks: &mut Vec<CheckItem>) {
    match std::fs::metadata(&cfg.source_iso) {
        Ok(meta) if meta.is_file() && meta.len() > 0 => checks.push(CheckItem {
            category: "Source".to_string(),
            name: "Source Windows ISO".to_string(),
            passed: true,
            detail: format!("{} ({})", cfg.source_iso.display(), format_bytes(meta.len())),
        }),
        Ok(_) => checks.push(CheckItem {
            category: "Source".to_string(),
            name: "Source Windows ISO".to_string(),
            passed: false,
            detail: format!("Source ISO is empty or not a regular file: {}", cfg.source_iso.display()),
        }),
        Err(e) => checks.push(CheckItem {
            category: "Source".to_string(),
            name: "Source Windows ISO".to_string(),
            passed: false,
            detail: format!("Missing '{}': {e}", cfg.source_iso.display()),
        }),
    }
}

fn collect_direct_ps1(dir: &Path, out: &mut BTreeSet<PathBuf>) {
    if !dir.is_dir() {
        return;
    }
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file()
                && path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("ps1"))
            {
                out.insert(path);
            }
        }
    }
}

fn check_powershell_scripts(cfg: &StudioConfig, tools: &ToolPaths, checks: &mut Vec<CheckItem>) {
    let mut ps1_set = BTreeSet::new();
    collect_direct_ps1(&cfg.work_root, &mut ps1_set);
    collect_direct_ps1(&cfg.tools_dir(), &mut ps1_set);
    let scripts: Vec<PathBuf> = ps1_set.into_iter().collect();

    if scripts.is_empty() {
        checks.push(CheckItem {
            category: "PowerShell Scripts".to_string(),
            name: "PowerShell .ps1 scripts".to_string(),
            passed: false,
            detail: "No .ps1 scripts found in work_root or ProgramData\\DarkSkull\\Tools".to_string(),
        });
        return;
    }

    for script in &scripts {
        let label = script
            .strip_prefix(&cfg.work_root)
            .unwrap_or(script)
            .display()
            .to_string();
        match validate_file_encoding(script) {
            Ok((true, 0)) => checks.push(CheckItem {
                category: "PowerShell Scripts".to_string(),
                name: label,
                passed: true,
                detail: "UTF-8 BOM + CRLF OK".to_string(),
            }),
            Ok((has_bom, bare_lf)) => checks.push(CheckItem {
                category: "PowerShell Scripts".to_string(),
                name: label,
                passed: false,
                detail: format!("Encoding violation: UTF-8 BOM={has_bom} (expected true), bare LF={bare_lf} (expected 0)"),
            }),
            Err(e) => checks.push(CheckItem {
                category: "PowerShell Scripts".to_string(),
                name: label,
                passed: false,
                detail: e,
            }),
        }
    }

    if !tools.powershell.is_file() {
        checks.push(CheckItem {
            category: "PowerShell AST".to_string(),
            name: format!("Parser::ParseFile ({} scripts)", scripts.len()),
            passed: false,
            detail: format!("powershell.exe missing at {}", tools.powershell.display()),
        });
        return;
    }

    match run_batched_ps_parse(&tools.powershell, &scripts) {
        Ok((0, _)) => checks.push(CheckItem {
            category: "PowerShell AST".to_string(),
            name: format!("Parser::ParseFile ({} scripts)", scripts.len()),
            passed: true,
            detail: format!("0 parse errors across {} script(s)", scripts.len()),
        }),
        Ok((err_count, details)) => checks.push(CheckItem {
            category: "PowerShell AST".to_string(),
            name: format!("Parser::ParseFile ({} scripts)", scripts.len()),
            passed: false,
            detail: format!("{err_count} parse error(s): {}", details.join(" | ")),
        }),
        Err(e) => checks.push(CheckItem {
            category: "PowerShell AST".to_string(),
            name: format!("Parser::ParseFile ({} scripts)", scripts.len()),
            passed: false,
            detail: e,
        }),
    }
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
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

fn encode_utf16le_base64(script: &str) -> String {
    let mut bytes = Vec::with_capacity(script.len() * 2);
    for unit in script.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    encode_base64(&bytes)
}

fn run_batched_ps_parse(powershell: &Path, scripts: &[PathBuf]) -> Result<(usize, Vec<String>), String> {
    let path_strings: Vec<String> = scripts
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    let json = serde_json::to_string(&path_strings)
        .map_err(|e| format!("Failed to serialize script paths for AST check: {e}"))?;
    let payload_b64 = encode_base64(json.as_bytes());

    let ps_script = concat!(
        "$ProgressPreference = 'SilentlyContinue'\n",
        "$raw = [Console]::In.ReadToEnd().Trim()\n",
        "if ($raw.Length -eq 0) { Write-Output 'TOTAL|0|0'; exit 0 }\n",
        "$json = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($raw))\n",
        "$paths = @((ConvertFrom-Json -InputObject $json))\n",
        "$total = 0\n",
        "foreach ($p in $paths) {\n",
        "    $t = $null; $e = $null\n",
        "    [void][System.Management.Automation.Language.Parser]::ParseFile($p, [ref]$t, [ref]$e)\n",
        "    $c = if ($null -eq $e) { 0 } else { @($e).Count }\n",
        "    $total += $c\n",
        "    if ($c -gt 0) {\n",
        "        $msg = (@($e) | ForEach-Object { \"L$($_.Extent.StartLineNumber): $($_.Message)\" }) -join ' ; '\n",
        "        Write-Output (\"ERR|{0}|{1}|{2}\" -f $p, $c, $msg)\n",
        "    }\n",
        "}\n",
        "Write-Output (\"TOTAL|{0}|{1}\" -f $total, $paths.Count)"
    );
    let encoded_cmd = encode_utf16le_base64(ps_script);

    let mut child = new_hidden_command(powershell)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-OutputFormat",
            "Text",
            "-EncodedCommand",
            &encoded_cmd,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Failed to launch PowerShell parser: {e}"))?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(payload_b64.as_bytes())
            .map_err(|e| format!("Failed to write script list to PowerShell stdin: {e}"))?;
    }

    let output = child
        .wait_with_output()
        .map_err(|e| format!("Failed waiting for PowerShell parser: {e}"))?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    if !output.status.success() {
        return Err(format!(
            "PowerShell ParseFile batch exited with {}: {}",
            output.status,
            stderr.trim().replace(['\r', '\n'], " ")
        ));
    }

    let mut total_errors: Option<usize> = None;
    let mut err_details = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("ERR|") {
            err_details.push(rest.to_string());
        } else if let Some(rest) = trimmed.strip_prefix("TOTAL|") {
            let mut parts = rest.split('|');
            if let Some(cnt_str) = parts.next() {
                if let Ok(cnt) = cnt_str.parse::<usize>() {
                    total_errors = Some(cnt);
                }
            }
        }
    }

    match total_errors {
        Some(total) => Ok((total, err_details)),
        None => Err(format!(
            "PowerShell ParseFile batch returned unexpected output: stdout='{}' stderr='{}'",
            stdout.trim().replace(['\r', '\n'], " "),
            stderr.trim().replace(['\r', '\n'], " ")
        )),
    }
}

fn check_non_bom_crlf_files(cfg: &StudioConfig, checks: &mut Vec<CheckItem>) {
    let required_files = [
        ("Autounattend.xml", cfg.work_root.join("Autounattend.xml")),
        ("SetupComplete.cmd", cfg.work_root.join("SetupComplete.cmd")),
        ("ei.cfg", cfg.work_root.join("ei.cfg")),
        (
            "Run-DarkSkullV3-Admin.cmd",
            cfg.work_root.join("Run-DarkSkullV3-Admin.cmd"),
        ),
        ("DarkSkull.theme", cfg.work_root.join("DarkSkull.theme")),
        (
            "Office\\Office2021-ptBR.xml",
            cfg.program_data_root()
                .join("Office")
                .join("Office2021-ptBR.xml"),
        ),
        (
            "DefaultApps-Chrome.xml",
            cfg.program_data_root().join("DefaultApps-Chrome.xml"),
        ),
        (
            "Tools\\Invoke-DarkSkullAction.cmd",
            cfg.tools_dir().join("Invoke-DarkSkullAction.cmd"),
        ),
    ];

    for (label, path) in required_files {
        if !path.is_file() {
            checks.push(CheckItem {
                category: "Encoding".to_string(),
                name: label.to_string(),
                passed: false,
                detail: format!("Missing file: {}", path.display()),
            });
            continue;
        }

        match validate_file_encoding(&path) {
            Ok((false, 0)) => checks.push(CheckItem {
                category: "Encoding".to_string(),
                name: label.to_string(),
                passed: true,
                detail: "UTF-8 No-BOM + CRLF OK".to_string(),
            }),
            Ok((has_bom, bare_lf)) => checks.push(CheckItem {
                category: "Encoding".to_string(),
                name: label.to_string(),
                passed: false,
                detail: format!(
                    "Encoding violation: UTF-8 BOM={has_bom} (expected false), bare LF={bare_lf} (expected 0)"
                ),
            }),
            Err(e) => checks.push(CheckItem {
                category: "Encoding".to_string(),
                name: label.to_string(),
                passed: false,
                detail: e,
            }),
        }
    }
}

fn resolve_manifest_item_path(cfg: &StudioConfig, rel: &str) -> PathBuf {
    let mut path = cfg.program_data_root();
    for part in rel.split(['\\', '/']) {
        if !part.is_empty() && part != "." && part != ".." {
            path.push(part);
        }
    }
    path
}

fn check_manifest(
    cfg: &StudioConfig,
    verify_manifest_sha256: bool,
    checks: &mut Vec<CheckItem>,
) -> (Option<PayloadManifest>, u64) {
    let manifest_path = cfg.manifest_path();
    let manifest = match load_manifest(&manifest_path) {
        Ok(m) => m,
        Err(e) => {
            checks.push(CheckItem {
                category: "Manifest".to_string(),
                name: "payload-manifest.json".to_string(),
                passed: false,
                detail: e,
            });
            return (None, 0);
        }
    };

    let sum_bytes: u64 = manifest.offline_installers.iter().map(|i| i.bytes).sum();
    let header_ok = !manifest.offline_installers.is_empty()
        && sum_bytes == manifest.offline_installers_bytes;
    checks.push(CheckItem {
        category: "Manifest".to_string(),
        name: "payload-manifest.json".to_string(),
        passed: header_ok,
        detail: format!(
            "Schema v{}, {} installers, total={} (header={})",
            manifest.schema_version,
            manifest.offline_installers.len(),
            format_bytes(sum_bytes),
            format_bytes(manifest.offline_installers_bytes)
        ),
    });

    for item in &manifest.offline_installers {
        let installer_path = resolve_manifest_item_path(cfg, &item.path);
        let meta = match std::fs::metadata(&installer_path) {
            Ok(m) if m.is_file() => m,
            Ok(_) => {
                checks.push(CheckItem {
                    category: "Installers".to_string(),
                    name: item.file_name.clone(),
                    passed: false,
                    detail: format!("Path is not a file: {}", installer_path.display()),
                });
                continue;
            }
            Err(e) => {
                checks.push(CheckItem {
                    category: "Installers".to_string(),
                    name: item.file_name.clone(),
                    passed: false,
                    detail: format!("Missing '{}': {e}", installer_path.display()),
                });
                continue;
            }
        };

        let actual_bytes = meta.len();
        if actual_bytes != item.bytes {
            checks.push(CheckItem {
                category: "Installers".to_string(),
                name: item.file_name.clone(),
                passed: false,
                detail: format!(
                    "Size mismatch: expected {} bytes, got {} bytes",
                    item.bytes, actual_bytes
                ),
            });
            continue;
        }

        if verify_manifest_sha256 {
            match sha256_file(&installer_path) {
                Ok(actual_sha) if actual_sha.eq_ignore_ascii_case(&item.sha256) => {
                    checks.push(CheckItem {
                        category: "Installers".to_string(),
                        name: item.file_name.clone(),
                        passed: true,
                        detail: format!("{} + SHA-256 verified", format_bytes(actual_bytes)),
                    });
                }
                Ok(actual_sha) => {
                    checks.push(CheckItem {
                        category: "Installers".to_string(),
                        name: item.file_name.clone(),
                        passed: false,
                        detail: format!(
                            "SHA-256 mismatch: expected {}, got {}",
                            item.sha256, actual_sha
                        ),
                    });
                }
                Err(e) => {
                    checks.push(CheckItem {
                        category: "Installers".to_string(),
                        name: item.file_name.clone(),
                        passed: false,
                        detail: e,
                    });
                }
            }
        } else {
            checks.push(CheckItem {
                category: "Installers".to_string(),
                name: item.file_name.clone(),
                passed: true,
                detail: format!("{} (exact size OK)", format_bytes(actual_bytes)),
            });
        }
    }

    (Some(manifest), sum_bytes)
}

fn check_preinstalled_apps(cfg: &StudioConfig, checks: &mut Vec<CheckItem>) {
    let preinstalled = [
        (
            "Preinstalled\\Ghost Uninstaller\\ghost-uninstaller.exe",
            cfg.preinstalled_dir()
                .join("Ghost Uninstaller")
                .join("ghost-uninstaller.exe"),
        ),
        (
            "Preinstalled\\WinMemoryCleaner\\WinMemoryCleaner.exe",
            cfg.preinstalled_dir()
                .join("WinMemoryCleaner")
                .join("WinMemoryCleaner.exe"),
        ),
    ];

    for (label, path) in preinstalled {
        match std::fs::metadata(&path) {
            Ok(meta) if meta.is_file() && meta.len() > 0 => checks.push(CheckItem {
                category: "Preinstalled".to_string(),
                name: label.to_string(),
                passed: true,
                detail: format_bytes(meta.len()),
            }),
            Ok(_) => checks.push(CheckItem {
                category: "Preinstalled".to_string(),
                name: label.to_string(),
                passed: false,
                detail: format!("Empty or invalid file: {}", path.display()),
            }),
            Err(e) => checks.push(CheckItem {
                category: "Preinstalled".to_string(),
                name: label.to_string(),
                passed: false,
                detail: format!("Missing '{}': {e}", path.display()),
            }),
        }
    }
}

fn check_staged_updates(cfg: &StudioConfig, checks: &mut Vec<CheckItem>) -> Vec<(String, u64)> {
    let updates_root = cfg.updates_dir();
    let folders = ["LCU", "DotNet", "Defender", "WinGet"];
    let mut staged = Vec::new();
    let mut folder_counts = Vec::new();

    for sub in folders {
        let dir = updates_root.join(sub);
        let mut count = 0usize;
        if dir.is_dir() {
            for entry in WalkDir::new(&dir).into_iter().flatten() {
                if entry.file_type().is_file() {
                    let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
                    let rel = entry
                        .path()
                        .strip_prefix(&updates_root)
                        .unwrap_or_else(|_| entry.path())
                        .display()
                        .to_string();
                    staged.push((rel, size));
                    count += 1;
                }
            }
        }
        folder_counts.push(format!("{sub}={count}"));
    }

    staged.sort_by(|a, b| a.0.cmp(&b.0));
    let total_bytes: u64 = staged.iter().map(|(_, s)| *s).sum();

    checks.push(CheckItem {
        category: "Updates".to_string(),
        name: "Staged Updates (LCU / DotNet / Defender / WinGet)".to_string(),
        passed: !staged.is_empty(),
        detail: if staged.is_empty() {
            format!("No staged update payloads found under {}", updates_root.display())
        } else {
            format!(
                "{} file(s), {} total ({})",
                staged.len(),
                format_bytes(total_bytes),
                folder_counts.join(", ")
            )
        },
    });

    staged
}

fn check_target_iso_gate(cfg: &StudioConfig, checks: &mut Vec<CheckItem>) -> (Option<u64>, Option<bool>) {
    match std::fs::metadata(&cfg.target_iso) {
        Ok(meta) if meta.is_file() => {
            let bytes = meta.len();
            let fits = bytes < RUFUS_8GB_LIMIT_BYTES;
            checks.push(CheckItem {
                category: "Target ISO".to_string(),
                name: "Rufus 8 GB USB Gate (< 7.30 GiB)".to_string(),
                passed: fits,
                detail: format!(
                    "{} ({} bytes) vs limit {} ({} bytes)",
                    format_bytes(bytes),
                    bytes,
                    format_bytes(RUFUS_8GB_LIMIT_BYTES),
                    RUFUS_8GB_LIMIT_BYTES
                ),
            });
            (Some(bytes), Some(fits))
        }
        _ => {
            checks.push(CheckItem {
                category: "Target ISO".to_string(),
                name: "Rufus 8 GB USB Gate (< 7.30 GiB)".to_string(),
                passed: true,
                detail: format!(
                    "Target ISO not yet built (gate: < {})",
                    format_bytes(RUFUS_8GB_LIMIT_BYTES)
                ),
            });
            (None, None)
        }
    }
}

fn check_dism_mounts(tools: &ToolPaths, checks: &mut Vec<CheckItem>) -> usize {
    if !tools.dism.is_file() {
        checks.push(CheckItem {
            category: "Environment".to_string(),
            name: "Active DISM WIM mounts".to_string(),
            passed: false,
            detail: "Cannot query DISM mounts: dism.exe missing".to_string(),
        });
        return 0;
    }

    match new_hidden_command(&tools.dism)
        .args(["/English", "/Get-MountedWimInfo"])
        .output()
    {
        Ok(output) => {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let mount_count = parse_dism_mount_dirs(&stdout).len();

            if !output.status.success() && mount_count == 0 {
                let stderr = String::from_utf8_lossy(&output.stderr);
                checks.push(CheckItem {
                    category: "Environment".to_string(),
                    name: "Active DISM WIM mounts".to_string(),
                    passed: false,
                    detail: format!(
                        "dism /Get-MountedWimInfo failed ({}): {} {}",
                        output.status,
                        stdout.trim().replace(['\r', '\n'], " "),
                        stderr.trim().replace(['\r', '\n'], " ")
                    ),
                });
                0
            } else {
                checks.push(CheckItem {
                    category: "Environment".to_string(),
                    name: "Active DISM WIM mounts".to_string(),
                    passed: mount_count == 0,
                    detail: if mount_count == 0 {
                        "0 active mounted images".to_string()
                    } else {
                        format!("{mount_count} active DISM mount(s) detected; discard or unmount before build")
                    },
                });
                mount_count
            }
        }
        Err(e) => {
            checks.push(CheckItem {
                category: "Environment".to_string(),
                name: "Active DISM WIM mounts".to_string(),
                passed: false,
                detail: format!("Failed to run dism.exe: {e}"),
            });
            0
        }
    }
}

fn check_source_iso_attached(
    cfg: &StudioConfig,
    tools: &ToolPaths,
    checks: &mut Vec<CheckItem>,
) -> bool {
    if !cfg.source_iso.is_file() || !tools.powershell.is_file() {
        checks.push(CheckItem {
            category: "Environment".to_string(),
            name: "Source ISO attachment state".to_string(),
            passed: true,
            detail: "Detached (source ISO unavailable or PowerShell missing)".to_string(),
        });
        return false;
    }

    let script = concat!(
        "$ProgressPreference = 'SilentlyContinue'; ",
        "try { ",
        "$p = [IO.Path]::GetFullPath($env:DARKSKULL_SOURCE_ISO); ",
        "$d = Get-DiskImage -ImagePath $p -ErrorAction Stop; ",
        "if ($d.Attached) { 'ATTACHED' } else { 'DETACHED' } ",
        "} catch { 'DETACHED' }"
    );
    let encoded = encode_utf16le_base64(script);

    let attached = match new_hidden_command(&tools.powershell)
        .env("DARKSKULL_SOURCE_ISO", &cfg.source_iso)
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
        .output()
    {
        Ok(out) => String::from_utf8_lossy(&out.stdout)
            .lines()
            .any(|l| l.trim().eq_ignore_ascii_case("ATTACHED")),
        Err(_) => false,
    };

    checks.push(CheckItem {
        category: "Environment".to_string(),
        name: "Source ISO attachment state".to_string(),
        passed: true,
        detail: if attached {
            "Attached (currently mounted; builder will reuse or dismount cleanly)".to_string()
        } else {
            "Detached".to_string()
        },
    });
    attached
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{FeatureToggles, Language};
    use tempfile::tempdir;

    #[test]
    fn test_validate_file_encoding_bom_and_crlf_variants() {
        let dir = tempdir().expect("tempdir");

        let ps1 = dir.path().join("ok.ps1");
        std::fs::write(&ps1, b"\xEF\xBB\xBFWrite-Host 'ok'\r\nexit 0\r\n").expect("write ps1");
        assert_eq!(validate_file_encoding(&ps1).expect("validate ps1"), (true, 0));

        let cmd = dir.path().join("bad.cmd");
        std::fs::write(&cmd, b"@echo off\nsetlocal\r\nexit /b 0\n").expect("write cmd");
        assert_eq!(validate_file_encoding(&cmd).expect("validate cmd"), (false, 2));

        let xml = dir.path().join("ok.xml");
        std::fs::write(&xml, b"<?xml version=\"1.0\"?>\r\n<root />\r\n").expect("write xml");
        assert_eq!(validate_file_encoding(&xml).expect("validate xml"), (false, 0));
    }

    #[test]
    fn test_sha256_file_streaming_uppercase() {
        let dir = tempdir().expect("tempdir");
        let file_path = dir.path().join("sample.bin");
        // 1.5 MiB payload to exercise multi-chunk 1 MiB streaming buffer
        let data = vec![0x41u8; 1_572_864];
        std::fs::write(&file_path, &data).expect("write sample");

        let actual = sha256_file(&file_path).expect("sha256");
        let mut expected_hasher = Sha256::new();
        expected_hasher.update(&data);
        let expected: String = expected_hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02X}"))
            .collect();
        assert_eq!(actual, expected);
        assert_eq!(actual.len(), 64);
        assert!(actual.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_lowercase()));
    }

    #[test]
    fn test_rufus_8gb_limit_bytes_gate() {
        let dir = tempdir().expect("tempdir");
        let target_iso = dir.path().join("test.iso");

        let cfg = StudioConfig {
            language: Language::PtBr,
            edition_name: "Windows 11 Pro Dark Skull v3.4".to_string(),
            edition_build: "26300.10251".to_string(),
            work_root: dir.path().to_path_buf(),
            source_iso: dir.path().join("missing-source.iso"),
            target_iso: target_iso.clone(),
            output_dir: dir.path().join("out"),
            features: FeatureToggles::default(),
        };

        // Missing target ISO -> None
        let mut checks = Vec::new();
        let (bytes, fits) = check_target_iso_gate(&cfg, &mut checks);
        assert_eq!(bytes, None);
        assert_eq!(fits, None);
        assert!(checks[0].passed);

        // Under RUFUS_8GB_LIMIT_BYTES -> Some(true)
        let f_ok = File::create(&target_iso).expect("create iso");
        f_ok.set_len(RUFUS_8GB_LIMIT_BYTES - 1).expect("set_len");
        checks.clear();
        let (bytes, fits) = check_target_iso_gate(&cfg, &mut checks);
        assert_eq!(bytes, Some(RUFUS_8GB_LIMIT_BYTES - 1));
        assert_eq!(fits, Some(true));
        assert!(checks[0].passed);

        // At exact RUFUS_8GB_LIMIT_BYTES -> Some(false) (strictly `< RUFUS_8GB_LIMIT_BYTES`)
        let f_over = File::create(&target_iso).expect("create iso");
        f_over.set_len(RUFUS_8GB_LIMIT_BYTES).expect("set_len");
        checks.clear();
        let (bytes, fits) = check_target_iso_gate(&cfg, &mut checks);
        assert_eq!(bytes, Some(RUFUS_8GB_LIMIT_BYTES));
        assert_eq!(fits, Some(false));
        assert!(!checks[0].passed);
    }

    #[test]
    fn test_manifest_verification_and_ps_parser() {
        use crate::config::write_text_strict;

        let dir = tempdir().expect("tempdir");
        let cfg = StudioConfig {
            language: Language::PtBr,
            edition_name: "Windows 11 Pro Dark Skull v3.4".to_string(),
            edition_build: "26300.10251".to_string(),
            work_root: dir.path().to_path_buf(),
            source_iso: dir.path().join("missing.iso"),
            target_iso: dir.path().join("out.iso"),
            output_dir: dir.path().join("outputs"),
            features: FeatureToggles::default(),
        };

        let payload_bytes = b"installer-payload";
        let inst_path = cfg.installers_dir().join("demo.exe");
        std::fs::create_dir_all(inst_path.parent().expect("parent")).expect("mkdir");
        std::fs::write(&inst_path, payload_bytes).expect("write installer");
        let sha = sha256_file(&inst_path).expect("sha256");

        let manifest_json = format!(
            r#"{{
  "SchemaVersion": 7,
  "Edition": "Test",
  "CreatedAt": "2026-12-11T00:00:00Z",
  "OfflineInstallersBytes": {},
  "OfflineInstallers": [
    {{
      "FileName": "demo.exe",
      "Path": "Installers\\demo.exe",
      "Product": "Demo",
      "Type": "Exe",
      "Phase": "EssentialFirst",
      "Profile": "All",
      "Arguments": "/S",
      "Bytes": {},
      "Sha256": "{sha}",
      "SigStatus": "Valid",
      "Signer": "Test"
    }}
  ]
}}"#,
            payload_bytes.len(),
            payload_bytes.len()
        );
        write_text_strict(&cfg.manifest_path(), &manifest_json, false).expect("write manifest");

        let mut checks = Vec::new();
        let (manifest_opt, total) = check_manifest(&cfg, true, &mut checks);
        assert!(manifest_opt.is_some());
        assert_eq!(total, payload_bytes.len() as u64);
        assert!(checks.iter().all(|c| c.passed), "checks failed: {checks:?}");

        let ok_ps1 = dir.path().join("valid.ps1");
        write_text_strict(&ok_ps1, "$x = 1 + 2\nWrite-Output $x\n", true).expect("write ok ps1");
        let bad_ps1 = dir.path().join("broken.ps1");
        write_text_strict(&bad_ps1, "function broken {\n", true).expect("write bad ps1");

        let ps_exe = ToolPaths::discover(dir.path()).powershell;
        if ps_exe.is_file() {
            let (err_ok, _) = run_batched_ps_parse(&ps_exe, &[ok_ps1]).expect("parse ok");
            assert_eq!(err_ok, 0);
            let (err_bad, details) = run_batched_ps_parse(&ps_exe, &[bad_ps1]).expect("parse bad");
            assert!(err_bad > 0);
            assert!(!details.is_empty());
        }
    }

    #[test]
    fn test_dism_mount_dirs_utf8_boundary_no_panic() {
        let ptbr_utf8 = "Área de Trabalho : ignored\nDiretório de Montagem : C:\\mount\\1\n";
        assert_eq!(parse_dism_mount_dirs(ptbr_utf8), vec![r"C:\mount\1"]);
    }
}
