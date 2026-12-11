use crate::config::{
    format_bytes, requires_utf8_bom, write_text_strict, JobEvent, JobSummary, LogLevel,
    StudioConfig, ToolPaths, RUFUS_8GB_LIMIT_BYTES,
};
use crate::generator::{
    generate_autounattend_xml, generate_ei_cfg, generate_fix_vmware_nat_ps1,
    generate_setup_complete_cmd,
};
use crate::preflight::sha256_file;
use crate::wim_engine::{
    emit_log, emit_progress, ensure_iso_dismounted, run_command_streaming, IsoMountGuard,
    SubstDriveGuard,
};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::Instant;
use walkdir::WalkDir;

const BOOT_ORDER_CONTENT: &str = "\
bootmgr\r\n\
bootmgr.efi\r\n\
boot\\BCD\r\n\
boot\\boot.sdi\r\n\
boot\\etfsboot.com\r\n\
efi\\microsoft\\boot\\efisys.bin\r\n\
sources\\boot.wim\r\n\
efi\\boot\\bootx64.efi\r\n";

#[allow(clippy::permissions_set_readonly_false)]
fn clear_readonly_single(path: &Path) {
    if let Ok(meta) = std::fs::metadata(path) {
        let mut perms = meta.permissions();
        if perms.readonly() {
            perms.set_readonly(false);
            let _ = std::fs::set_permissions(path, perms);
        }
    }
}

fn remove_path_robust(path: &Path) {
    if path.is_dir() {
        let _ = clear_readonly_recursive(path);
        let _ = std::fs::remove_dir_all(path);
    } else if path.is_file() {
        clear_readonly_single(path);
        let _ = std::fs::remove_file(path);
    }
}

struct TempArtifactsGuard {
    paths_to_remove: Vec<PathBuf>,
}

impl TempArtifactsGuard {
    fn new(paths: Vec<PathBuf>) -> Self {
        Self {
            paths_to_remove: paths,
        }
    }

    fn cleanup(&self) {
        for path in &self.paths_to_remove {
            remove_path_robust(path);
        }
    }
}

impl Drop for TempArtifactsGuard {
    fn drop(&mut self) {
        self.cleanup();
    }
}

/// Maps a path relative to `C:\Windows` into Windows Setup's native `sources\$OEM$\$$\...` overlay.
pub fn oem_windows_dest(media_dir: &Path, rel_under_windows: &str) -> PathBuf {
    let mut out = media_dir.join("sources").join("$OEM$").join("$$");
    for seg in rel_under_windows
        .replace('/', "\\")
        .split('\\')
        .filter(|s| !s.is_empty())
    {
        out.push(seg);
    }
    out
}

/// Maps a path relative to `C:\` into Windows Setup's native `sources\$OEM$\$1\...` overlay.
pub fn oem_system_drive_dest(media_dir: &Path, rel_under_drive: &str) -> PathBuf {
    let mut out = media_dir.join("sources").join("$OEM$").join("$1");
    for seg in rel_under_drive
        .replace('/', "\\")
        .split('\\')
        .filter(|s| !s.is_empty())
    {
        out.push(seg);
    }
    out
}

/// Builds the exact `oscdimg.exe` argument vector for a dual BIOS + UEFI UDF 1.02 bootable ISO.
pub fn build_oscdimg_args(
    short_media_root: &str,
    boot_order_file: &Path,
    out_iso: &Path,
) -> Result<Vec<String>, String> {
    let trimmed = short_media_root.trim();
    if trimmed.is_empty() {
        return Err("short_media_root cannot be empty".to_string());
    }
    let normalized = trimmed.replace('/', "\\");
    let root_with_slash = if normalized.ends_with('\\') {
        normalized.clone()
    } else {
        format!("{normalized}\\")
    };

    let bios_boot = format!("{root_with_slash}boot\\etfsboot.com");
    let uefi_boot = format!("{root_with_slash}efi\\microsoft\\boot\\efisys.bin");
    let boot_data = format!("-bootdata:2#p0,e,b{bios_boot}#pEF,e,b{uefi_boot}");

    let is_drive_root = {
        let b = root_with_slash.as_bytes();
        b.len() == 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\'
    };
    // Legacy oscdimg 2.56 treats `\"` inside quoted directory args with spaces as an escaped quote (Error 123).
    // Drive roots like `R:\` require the trailing backslash; non-root paths with spaces must omit it.
    let source_root_arg = if !is_drive_root && root_with_slash.contains(' ') {
        root_with_slash.trim_end_matches('\\').to_string()
    } else {
        root_with_slash
    };

    Ok(vec![
        "-m".to_string(),
        "-o".to_string(),
        "-h".to_string(),
        "-u2".to_string(),
        "-udfver102".to_string(),
        "-lW11_DARKSKULL3".to_string(),
        format!("-yo{}", boot_order_file.display()),
        boot_data,
        source_root_arg,
        out_iso.to_string_lossy().to_string(),
    ])
}

fn make_fail_summary(started: Instant, msg: impl Into<String>) -> JobSummary {
    JobSummary {
        job_name: "Fast $OEM$ ISO Patch (~45s)".to_string(),
        success: false,
        duration_secs: started.elapsed().as_secs_f64(),
        output_iso: None,
        output_bytes: None,
        output_sha256: None,
        fits_8gb_rufus: None,
        message: msg.into(),
    }
}

#[allow(clippy::permissions_set_readonly_false)]
fn clear_readonly_recursive(root: &Path) -> Result<usize, String> {
    let mut cleared = 0usize;
    for entry in WalkDir::new(root) {
        let entry = entry.map_err(|e| format!("WalkDir failed on '{}': {e}", root.display()))?;
        let path = entry.path();
        if let Ok(meta) = std::fs::metadata(path) {
            let mut perms = meta.permissions();
            if perms.readonly() {
                perms.set_readonly(false);
                std::fs::set_permissions(path, perms)
                    .map_err(|e| format!("Failed clearing ReadOnly on '{}': {e}", path.display()))?;
                cleared += 1;
            }
        }
    }
    Ok(cleared)
}

fn copy_text_or_binary(src: &Path, dst: &Path) -> Result<(), String> {
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("create_dir_all '{}' failed: {e}", parent.display()))?;
    }
    let ext = src
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    if matches!(
        ext.as_str(),
        "ps1" | "cmd" | "xml" | "cfg" | "json" | "txt" | "theme" | "conf"
    ) {
        if let Ok(text) = std::fs::read_to_string(src) {
            return write_text_strict(dst, &text, requires_utf8_bom(dst));
        }
    }

    clear_readonly_single(dst);
    std::fs::copy(src, dst)
        .map(|_| ())
        .map_err(|e| format!("copy '{}' -> '{}' failed: {e}", src.display(), dst.display()))
}

fn copy_dir_recursive(src_dir: &Path, dst_dir: &Path) -> Result<usize, String> {
    let mut count = 0usize;
    for entry in WalkDir::new(src_dir) {
        let entry = entry.map_err(|e| format!("WalkDir '{}' failed: {e}", src_dir.display()))?;
        let rel = entry
            .path()
            .strip_prefix(src_dir)
            .map_err(|e| format!("strip_prefix failed: {e}"))?;
        let target = dst_dir.join(rel);
        if entry.file_type().is_dir() {
            std::fs::create_dir_all(&target)
                .map_err(|e| format!("create_dir_all '{}' failed: {e}", target.display()))?;
        } else if entry.file_type().is_file() {
            copy_text_or_binary(entry.path(), &target)?;
            count += 1;
        }
    }
    Ok(count)
}

fn atomic_publish_iso(candidate: &Path, target: &Path) -> Result<(), String> {
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Failed creating target dir '{}': {e}", parent.display()))?;
    }

    if target.exists() {
        clear_readonly_single(target);
    }

    if std::fs::rename(candidate, target).is_ok() {
        return Ok(());
    }

    // Cross-volume fallback: stage into sibling `.tmp` on destination volume then replace.
    let tmp_dest = target.with_extension("iso.publishing.tmp");
    if tmp_dest.exists() {
        clear_readonly_single(&tmp_dest);
        let _ = std::fs::remove_file(&tmp_dest);
    }
    if let Err(e) = std::fs::copy(candidate, &tmp_dest) {
        let _ = std::fs::remove_file(&tmp_dest);
        return Err(format!(
            "Failed copying candidate ISO '{}' -> '{}': {e}",
            candidate.display(),
            tmp_dest.display()
        ));
    }
    if target.exists() {
        clear_readonly_single(target);
        std::fs::remove_file(target)
            .map_err(|e| format!("Failed removing existing '{}': {e}", target.display()))?;
    }
    std::fs::rename(&tmp_dest, target).map_err(|e| {
        let _ = std::fs::remove_file(&tmp_dest);
        format!("Failed finalizing '{}': {e}", target.display())
    })?;
    let _ = std::fs::remove_file(candidate);
    Ok(())
}

/// Populates Windows native `sources\$OEM$\` overlay inside `media_dir` cleanly without wiping
/// sibling payload directories (such as pre-existing `Installers\`, `SophiaScript\`, `AIStack\`).
pub fn stage_oem_overlay(
    cfg: &StudioConfig,
    media_dir: &Path,
    tx: Option<&Sender<JobEvent>>,
) -> Result<usize, String> {
    let mut staged_count = 0usize;

    // a. sources\$OEM$\$$\Setup\Scripts\SetupComplete.cmd
    let setup_src = cfg.work_root.join("SetupComplete.cmd");
    let setup_content = if setup_src.is_file() {
        std::fs::read_to_string(&setup_src)
            .map_err(|e| format!("Failed reading '{}': {e}", setup_src.display()))?
    } else {
        emit_log(
            tx,
            LogLevel::Info,
            "SetupComplete.cmd missing in work_root; generating clean Dark Skull v3.4 template.",
        );
        generate_setup_complete_cmd(&cfg.features)
    };
    let setup_dest = oem_windows_dest(media_dir, "Setup\\Scripts\\SetupComplete.cmd");
    write_text_strict(&setup_dest, &setup_content, false)?;
    staged_count += 1;

    // b. sources\$OEM$\$1\ProgramData\DarkSkull\Tools\* + ViVeTool\
    let tools_src = cfg.tools_dir();
    let tools_dest = oem_system_drive_dest(media_dir, "ProgramData\\DarkSkull\\Tools");
    let mut saw_vmware_nat = false;

    if tools_src.is_dir() {
        if let Ok(entries) = std::fs::read_dir(&tools_src) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_file() {
                    if let Some(fname) = path.file_name() {
                        if fname.to_string_lossy().eq_ignore_ascii_case("Fix-VMwareNat.ps1") {
                            saw_vmware_nat = true;
                        }
                        copy_text_or_binary(&path, &tools_dest.join(fname))?;
                        staged_count += 1;
                    }
                }
            }
        }

        let vivetool_src = tools_src.join("ViVeTool");
        if vivetool_src.is_dir() {
            staged_count += copy_dir_recursive(&vivetool_src, &tools_dest.join("ViVeTool"))?;
        }
    }

    if cfg.features.vmware_nat_nbns_fix && !saw_vmware_nat {
        let vmware_dest = tools_dest.join("Fix-VMwareNat.ps1");
        write_text_strict(&vmware_dest, &generate_fix_vmware_nat_ps1(), true)?;
        staged_count += 1;
    }

    // c. Office\, DefaultApps-Chrome.xml, payload-manifest.json
    let pd_root = cfg.program_data_root();
    let office_src_dir = pd_root.join("Office");
    if office_src_dir.is_dir() {
        staged_count += copy_dir_recursive(
            &office_src_dir,
            &oem_system_drive_dest(media_dir, "ProgramData\\DarkSkull\\Office"),
        )?;
    }

    let oem_configs = [
        (
            pd_root.join("DefaultApps-Chrome.xml"),
            oem_system_drive_dest(media_dir, "ProgramData\\DarkSkull\\DefaultApps-Chrome.xml"),
        ),
        (
            cfg.manifest_path(),
            oem_system_drive_dest(media_dir, "ProgramData\\DarkSkull\\payload-manifest.json"),
        ),
    ];

    for (src, dst) in oem_configs {
        if src.is_file() {
            copy_text_or_binary(&src, &dst)?;
            staged_count += 1;
        }
    }

    // d. DarkSkull.theme & Wallpapers (Windows\Resources\Themes, Default user Themes, Web\Wallpaper\DarkSkull, and ProgramData\DarkSkull)
    let theme_src = [
        cfg.work_root.join("DarkSkull.theme"),
        pd_root.join("DarkSkull.theme"),
    ]
    .into_iter()
    .find(|p| p.is_file());

    if let Some(theme_path) = theme_src {
        for dst in [
            oem_windows_dest(media_dir, "Resources\\Themes\\DarkSkull.theme"),
            oem_system_drive_dest(
                media_dir,
                "Users\\Default\\AppData\\Local\\Microsoft\\Windows\\Themes\\DarkSkull.theme",
            ),
            oem_system_drive_dest(media_dir, "ProgramData\\DarkSkull\\DarkSkull.theme"),
        ] {
            copy_text_or_binary(&theme_path, &dst)?;
            staged_count += 1;
        }
    }

    let mut wallpaper_sources: Vec<PathBuf> = Vec::new();
    for wp_dir in [cfg.work_root.join("wallpapers"), pd_root.join("wallpapers")] {
        if wp_dir.is_dir() {
            if let Ok(entries) = std::fs::read_dir(&wp_dir) {
                for entry in entries.flatten() {
                    let p = entry.path();
                    if p.is_file()
                        && p.extension()
                            .and_then(|s| s.to_str())
                            .is_some_and(|ext| {
                                matches!(
                                    ext.to_ascii_lowercase().as_str(),
                                    "jpg" | "jpeg" | "png" | "bmp"
                                )
                            })
                    {
                        wallpaper_sources.push(p);
                    }
                }
            }
        }
    }
    for direct_wp in [
        pd_root.join("Dark-Skull-Bloom-Stealth-4K.jpg"),
        pd_root.join("Dark-Skull-Windows-v2.jpg"),
        cfg.work_root.join("Dark-Skull-Bloom-Stealth-4K.jpg"),
        cfg.work_root.join("Dark-Skull-Windows-v2.jpg"),
    ] {
        if direct_wp.is_file() {
            wallpaper_sources.push(direct_wp);
        }
    }

    let mut seen_wp_names = std::collections::BTreeSet::new();
    for wp in wallpaper_sources {
        if let Some(fname) = wp.file_name().and_then(|n| n.to_str()) {
            let key = fname.to_ascii_lowercase();
            if seen_wp_names.insert(key) {
                let win_wp = oem_windows_dest(media_dir, &format!("Web\\Wallpaper\\DarkSkull\\{fname}"));
                copy_text_or_binary(&wp, &win_wp)?;
                let pd_wp = oem_system_drive_dest(media_dir, &format!("ProgramData\\DarkSkull\\{fname}"));
                copy_text_or_binary(&wp, &pd_wp)?;
                staged_count += 2;
            }
        }
    }

    // e. Preinstalled portable executables
    if cfg.features.preinstall_ghost_uninstaller {
        let ghost_src = cfg
            .preinstalled_dir()
            .join("Ghost Uninstaller")
            .join("ghost-uninstaller.exe");
        if ghost_src.is_file() {
            let ghost_dst = oem_system_drive_dest(
                media_dir,
                "Program Files\\Ghost Uninstaller\\ghost-uninstaller.exe",
            );
            copy_text_or_binary(&ghost_src, &ghost_dst)?;
            staged_count += 1;
        }
    }

    if cfg.features.preinstall_win_memory_cleaner {
        let wmc_src = cfg
            .preinstalled_dir()
            .join("WinMemoryCleaner")
            .join("WinMemoryCleaner.exe");
        if wmc_src.is_file() {
            let wmc_dst = oem_system_drive_dest(
                media_dir,
                "Program Files\\WinMemoryCleaner\\WinMemoryCleaner.exe",
            );
            copy_text_or_binary(&wmc_src, &wmc_dst)?;
            staged_count += 1;
        }
    }

    Ok(staged_count)
}

/// THE ~45-SECOND FAST PATCH ENGINE (zero WIM mount, zero 60-minute LZMS recompression).
/// Patches `Autounattend.xml`, `sources\ei.cfg`, and Windows native `sources\$OEM$\` overlays
/// over an existing ISO while preserving `sources\install.esd` untouched.
pub fn run_oem_fast_patch(
    cfg: &StudioConfig,
    source_iso_override: Option<PathBuf>,
    tx: &Sender<JobEvent>,
    cancel: &Arc<AtomicBool>,
) -> JobSummary {
    let started = Instant::now();

    if cancel.load(Ordering::Relaxed) {
        return make_fail_summary(started, "Cancelled before starting.");
    }

    let input_iso = source_iso_override.unwrap_or_else(|| {
        if cfg.target_iso.is_file() {
            cfg.target_iso.clone()
        } else {
            cfg.source_iso.clone()
        }
    });

    if !input_iso.is_file() {
        let msg = format!("Input ISO not found: '{}'", input_iso.display());
        emit_log(Some(tx), LogLevel::Error, &msg);
        return make_fail_summary(started, msg);
    }

    let tools = ToolPaths::discover(&cfg.work_root);
    let Some(oscdimg) = tools.oscdimg.clone() else {
        let msg = "oscdimg.exe not found in work_root or Windows ADK Deployment Tools.";
        emit_log(Some(tx), LogLevel::Error, msg);
        return make_fail_summary(started, msg);
    };

    let media_dir = cfg.work_root.join("studio-fast-media");
    let candidate_iso = cfg
        .work_root
        .join("Windows11-DarkSkull-FastPatch.candidate.iso");
    let boot_order_file = cfg.work_root.join("studio-fast-boot-order.txt");

    // Pre-clean stale artifacts from any interrupted run.
    for stale in [&media_dir, &candidate_iso, &boot_order_file] {
        remove_path_robust(stale);
    }

    if let Err(e) = std::fs::create_dir_all(&media_dir) {
        let msg = format!("Failed creating staging dir '{}': {e}", media_dir.display());
        emit_log(Some(tx), LogLevel::Error, &msg);
        return make_fail_summary(started, msg);
    }

    // Declared BEFORE SubstDriveGuard so SubstDriveGuard drops first (subst /D), then temp cleanup runs.
    let temp_guard = TempArtifactsGuard::new(vec![
        media_dir.clone(),
        candidate_iso.clone(),
        boot_order_file.clone(),
    ]);

    // [Stage 1/6] Mount input ISO read-only and copy media tree (keeping sources\install.esd untouched).
    emit_log(
        Some(tx),
        LogLevel::Step,
        format!(
            "[Stage 1/6] Mounting '{}' read-only and copying ISO media tree (install.esd untouched)...",
            input_iso.display()
        ),
    );
    emit_progress(Some(tx), "Copying ISO media", 0.05);

    {
        let iso_guard = match IsoMountGuard::mount_readonly(&tools.powershell, &input_iso) {
            Ok(g) => g,
            Err(e) => {
                emit_log(Some(tx), LogLevel::Error, &e);
                return make_fail_summary(started, e);
            }
        };

        let robocopy = PathBuf::from(r"C:\Windows\System32\robocopy.exe");
        let src_root = iso_guard.root().to_string_lossy().to_string();
        let dst_dir = media_dir.to_string_lossy().to_string();

        let mut robo_args = vec![src_root, dst_dir, "/E".to_string()];
        if cfg.features.trim_iso_bloat_for_8gb {
            robo_args.extend([
                "/XD".to_string(),
                "support".to_string(),
                "_manifest".to_string(),
                "__chunk_data".to_string(),
                "sxs".to_string(),
                "/XF".to_string(),
                "__chunk_data".to_string(),
                "credits.txt".to_string(),
                "credits.htm".to_string(),
                "chs_*".to_string(),
                "cht_*".to_string(),
                "jpn_*".to_string(),
                "kor_*".to_string(),
            ]);
        }
        robo_args.extend([
            "/R:1".to_string(),
            "/W:1".to_string(),
            "/NFL".to_string(),
            "/NDL".to_string(),
            "/NJH".to_string(),
            "/NJS".to_string(),
            "/NP".to_string(),
        ]);

        let robo_res = match run_command_streaming(&robocopy, &robo_args, None, Some(tx), cancel) {
            Ok(r) => r,
            Err(e) => {
                emit_log(Some(tx), LogLevel::Error, &e);
                return make_fail_summary(started, e);
            }
        };

        if robo_res.cancelled {
            return make_fail_summary(started, "Cancelled during robocopy media copy.");
        }
        if robo_res.exit_code < 0 || robo_res.exit_code >= 8 {
            let msg = format!(
                "robocopy.exe failed with exit code {}",
                robo_res.exit_code
            );
            emit_log(Some(tx), LogLevel::Error, &msg);
            return make_fail_summary(started, msg);
        }

        if let Err(e) = clear_readonly_recursive(&media_dir) {
            emit_log(Some(tx), LogLevel::Error, &e);
            return make_fail_summary(started, e);
        }

        // Explicitly dismount now so `cfg.target_iso` (if it was the input ISO) is unlocked before publish!
        iso_guard.dismount();
    }

    if cancel.load(Ordering::Relaxed) {
        return make_fail_summary(started, "Cancelled after media copy.");
    }

    // [Stage 2/6] Write Autounattend.xml and sources\ei.cfg.
    emit_log(
        Some(tx),
        LogLevel::Step,
        "[Stage 2/6] Writing Autounattend.xml and sources\\ei.cfg (UTF-8 No-BOM + CRLF)...",
    );
    emit_progress(Some(tx), "Writing Unattend & ei.cfg", 0.35);

    let unattend_src = cfg.work_root.join("Autounattend.xml");
    let unattend_content = if unattend_src.is_file() {
        match std::fs::read_to_string(&unattend_src) {
            Ok(s) => s,
            Err(e) => {
                let msg = format!("Failed reading '{}': {e}", unattend_src.display());
                emit_log(Some(tx), LogLevel::Error, &msg);
                return make_fail_summary(started, msg);
            }
        }
    } else {
        emit_log(
            Some(tx),
            LogLevel::Info,
            "Autounattend.xml missing in work_root; generating clean Dark Skull v3.4 template.",
        );
        generate_autounattend_xml(&cfg.features)
    };
    if let Err(e) = write_text_strict(&media_dir.join("Autounattend.xml"), &unattend_content, false)
    {
        emit_log(Some(tx), LogLevel::Error, &e);
        return make_fail_summary(started, e);
    }

    let eicfg_src = cfg.work_root.join("ei.cfg");
    let eicfg_content = if eicfg_src.is_file() {
        match std::fs::read_to_string(&eicfg_src) {
            Ok(s) => s,
            Err(e) => {
                let msg = format!("Failed reading '{}': {e}", eicfg_src.display());
                emit_log(Some(tx), LogLevel::Error, &msg);
                return make_fail_summary(started, msg);
            }
        }
    } else {
        emit_log(
            Some(tx),
            LogLevel::Info,
            "ei.cfg missing in work_root; generating clean Dark Skull v3.4 template.",
        );
        generate_ei_cfg(&cfg.features)
    };
    if let Err(e) =
        write_text_strict(&media_dir.join("sources").join("ei.cfg"), &eicfg_content, false)
    {
        emit_log(Some(tx), LogLevel::Error, &e);
        return make_fail_summary(started, e);
    }

    if cancel.load(Ordering::Relaxed) {
        return make_fail_summary(started, "Cancelled after Unattend/ei.cfg injection.");
    }

    // [Stage 3/6] Populate Windows native sources\$OEM$\ overlay directory.
    emit_log(
        Some(tx),
        LogLevel::Step,
        "[Stage 3/6] Populating sources\\$OEM$\\ overlay (SetupComplete, Tools, ViVeTool, Office/Chrome XML, Theme/Wallpaper, Preinstalled)...",
    );
    emit_progress(Some(tx), "Populating $OEM$ overlay", 0.48);

    let tools_copied = match stage_oem_overlay(cfg, &media_dir, Some(tx)) {
        Ok(n) => n,
        Err(e) => {
            emit_log(Some(tx), LogLevel::Error, &e);
            return make_fail_summary(started, e);
        }
    };

    emit_log(
        Some(tx),
        LogLevel::Info,
        format!("Staged {tools_copied} $OEM$ payload/tool file(s) without touching install.esd."),
    );

    if cancel.load(Ordering::Relaxed) {
        return make_fail_summary(started, "Cancelled after $OEM$ staging.");
    }

    // [Stage 4/6] Allocate subst drive and build dual BIOS+UEFI UDF 1.02 ISO via oscdimg.exe.
    emit_log(
        Some(tx),
        LogLevel::Step,
        "[Stage 4/6] Allocating temporary subst drive and building UDF 1.02 BIOS+UEFI ISO via oscdimg.exe...",
    );
    emit_progress(Some(tx), "Building ISO via oscdimg", 0.62);

    if !media_dir.join("boot").join("etfsboot.com").is_file() {
        let msg = "Missing boot\\etfsboot.com inside staged media tree.";
        emit_log(Some(tx), LogLevel::Error, msg);
        return make_fail_summary(started, msg);
    }
    if !media_dir
        .join("efi")
        .join("microsoft")
        .join("boot")
        .join("efisys.bin")
        .is_file()
    {
        let msg = "Missing efi\\microsoft\\boot\\efisys.bin inside staged media tree.";
        emit_log(Some(tx), LogLevel::Error, msg);
        return make_fail_summary(started, msg);
    }

    if let Err(e) = write_text_strict(&boot_order_file, BOOT_ORDER_CONTENT, false) {
        emit_log(Some(tx), LogLevel::Error, &e);
        return make_fail_summary(started, e);
    }

    {
        let subst_guard = match SubstDriveGuard::allocate(&media_dir) {
            Ok(g) => g,
            Err(e) => {
                emit_log(Some(tx), LogLevel::Error, &e);
                return make_fail_summary(started, e);
            }
        };

        // Map cfg.work_root onto an ASCII subst drive so ANSI oscdimg.exe handles spaces/non-ASCII work_root paths.
        let work_subst = SubstDriveGuard::allocate(&cfg.work_root).ok();
        let (osc_boot_order, osc_candidate_iso) = match &work_subst {
            Some(ws) => {
                let root = PathBuf::from(ws.drive_root());
                (
                    root.join("studio-fast-boot-order.txt"),
                    root.join("Windows11-DarkSkull-FastPatch.candidate.iso"),
                )
            }
            None => {
                if !cfg.work_root.to_string_lossy().is_ascii() {
                    let msg = format!(
                        "oscdimg.exe requires an ASCII subst drive letter when work_root contains non-ASCII characters ('{}'), and no free drive letter was available.",
                        cfg.work_root.display()
                    );
                    emit_log(Some(tx), LogLevel::Error, &msg);
                    return make_fail_summary(started, msg);
                }
                (boot_order_file.clone(), candidate_iso.clone())
            }
        };

        let osc_args = match build_oscdimg_args(
            &subst_guard.drive_root(),
            &osc_boot_order,
            &osc_candidate_iso,
        ) {
            Ok(a) => a,
            Err(e) => {
                emit_log(Some(tx), LogLevel::Error, &e);
                return make_fail_summary(started, e);
            }
        };

        let osc_res = match run_command_streaming(&oscdimg, &osc_args, None, Some(tx), cancel) {
            Ok(r) => r,
            Err(e) => {
                emit_log(Some(tx), LogLevel::Error, &e);
                return make_fail_summary(started, e);
            }
        };

        if let Some(ws) = work_subst {
            ws.release();
        }
        subst_guard.release();

        if osc_res.cancelled {
            return make_fail_summary(started, "Cancelled during oscdimg.exe ISO build.");
        }
        if osc_res.exit_code != 0 {
            let err_tail = osc_res.stderr_lines.join(" | ");
            let msg = format!(
                "oscdimg.exe failed with exit code {}: {}",
                osc_res.exit_code, err_tail
            );
            emit_log(Some(tx), LogLevel::Error, &msg);
            return make_fail_summary(started, msg);
        }
    }

    if cancel.load(Ordering::Relaxed) {
        return make_fail_summary(started, "Cancelled before SHA-256 verification.");
    }

    // [Stage 5/6] Compute SHA-256 and check 8 GB Rufus gate.
    emit_log(
        Some(tx),
        LogLevel::Step,
        "[Stage 5/6] Computing SHA-256 and verifying 8 GB Rufus USB size gate (< 7.30 GiB)...",
    );
    emit_progress(Some(tx), "Hashing & verifying size", 0.85);

    let final_bytes = match std::fs::metadata(&candidate_iso) {
        Ok(m) => m.len(),
        Err(e) => {
            let msg = format!("Failed reading candidate ISO metadata: {e}");
            emit_log(Some(tx), LogLevel::Error, &msg);
            return make_fail_summary(started, msg);
        }
    };

    let final_sha256 = match sha256_file(&candidate_iso) {
        Ok(h) => h,
        Err(e) => {
            emit_log(Some(tx), LogLevel::Error, &e);
            return make_fail_summary(started, e);
        }
    };
    let fits_8gb = final_bytes < RUFUS_8GB_LIMIT_BYTES;

    if cancel.load(Ordering::Relaxed) {
        return make_fail_summary(started, "Cancelled before publishing target ISO.");
    }

    // [Stage 6/6] Atomic publish to cfg.target_iso, update SHA256SUMS-v3.txt, clean staging.
    emit_log(
        Some(tx),
        LogLevel::Step,
        format!(
            "[Stage 6/6] Publishing '{}' ({}) and updating SHA256SUMS-v3.txt...",
            cfg.target_iso.display(),
            format_bytes(final_bytes)
        ),
    );
    emit_progress(Some(tx), "Publishing ISO", 0.94);

    if let Err(e) = ensure_iso_dismounted(&tools.powershell, &cfg.target_iso) {
        emit_log(Some(tx), LogLevel::Error, &e);
        return make_fail_summary(started, e);
    }

    if let Err(e) = atomic_publish_iso(&candidate_iso, &cfg.target_iso) {
        emit_log(Some(tx), LogLevel::Error, &e);
        return make_fail_summary(started, e);
    }

    let iso_file_name = cfg
        .target_iso
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("Windows11-26H2-Pro-DarkSkull-v3-ptBR-x64.iso");
    let sums_path = cfg.output_dir.join("SHA256SUMS-v3.txt");
    let sums_line = format!("{final_sha256} *{iso_file_name}\r\n");
    if let Err(e) = write_text_strict(&sums_path, &sums_line, false) {
        emit_log(
            Some(tx),
            LogLevel::Warning,
            format!("ISO published, but failed writing '{}': {e}", sums_path.display()),
        );
    }

    drop(temp_guard);
    emit_progress(Some(tx), "Completed", 1.0);

    let duration_secs = started.elapsed().as_secs_f64();
    let msg = format!(
        "Fast $OEM$ Patch completed in {duration_secs:.1}s -> {} ({}, Rufus 8GB fit: {}), SHA256={final_sha256}",
        cfg.target_iso.display(),
        format_bytes(final_bytes),
        if fits_8gb { "YES" } else { "NO - exceeds 7.30 GiB" }
    );
    emit_log(
        Some(tx),
        if fits_8gb {
            LogLevel::Success
        } else {
            LogLevel::Warning
        },
        &msg,
    );

    JobSummary {
        job_name: "Fast $OEM$ ISO Patch (~45s)".to_string(),
        success: true,
        duration_secs,
        output_iso: Some(cfg.target_iso.clone()),
        output_bytes: Some(final_bytes),
        output_sha256: Some(final_sha256),
        fits_8gb_rufus: Some(fits_8gb),
        message: msg,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_oem_relative_destination_mapping() {
        let media = Path::new(r"C:\work\studio-fast-media");

        let setup_cmd = oem_windows_dest(media, r"\Setup\Scripts\SetupComplete.cmd");
        assert_eq!(
            setup_cmd,
            media
                .join("sources")
                .join("$OEM$")
                .join("$$")
                .join("Setup")
                .join("Scripts")
                .join("SetupComplete.cmd")
        );

        let tools_ps1 = oem_system_drive_dest(media, "ProgramData/DarkSkull/Tools/Fix-VMwareNat.ps1");
        assert_eq!(
            tools_ps1,
            media
                .join("sources")
                .join("$OEM$")
                .join("$1")
                .join("ProgramData")
                .join("DarkSkull")
                .join("Tools")
                .join("Fix-VMwareNat.ps1")
        );

        let ghost_exe = oem_system_drive_dest(
            media,
            r"Program Files\Ghost Uninstaller\ghost-uninstaller.exe",
        );
        assert_eq!(
            ghost_exe,
            media
                .join("sources")
                .join("$OEM$")
                .join("$1")
                .join("Program Files")
                .join("Ghost Uninstaller")
                .join("ghost-uninstaller.exe")
        );
    }

    #[test]
    fn test_build_oscdimg_args_udf102_dual_boot() {
        let order = Path::new(r"C:\work\studio-fast-boot-order.txt");
        let out_iso = Path::new(r"C:\work\candidate.iso");
        let args = build_oscdimg_args("R:", order, out_iso).expect("valid args");

        assert_eq!(
            args,
            vec![
                "-m",
                "-o",
                "-h",
                "-u2",
                "-udfver102",
                "-lW11_DARKSKULL3",
                r"-yoC:\work\studio-fast-boot-order.txt",
                r"-bootdata:2#p0,e,bR:\boot\etfsboot.com#pEF,e,bR:\efi\microsoft\boot\efisys.bin",
                r"R:\",
                r"C:\work\candidate.iso",
            ]
        );
    }

    #[test]
    fn test_build_oscdimg_args_handles_spaces_in_paths() {
        let order = Path::new(r"C:\My Work\boot order.txt");
        let out_iso = Path::new(r"C:\My Out\Dark Skull.iso");
        let args = build_oscdimg_args(r"C:\My Media\", order, out_iso).expect("valid space args");
        assert_eq!(args[6], r"-yoC:\My Work\boot order.txt");
        assert_eq!(
            args[7],
            r"-bootdata:2#p0,e,bC:\My Media\boot\etfsboot.com#pEF,e,bC:\My Media\efi\microsoft\boot\efisys.bin"
        );
        assert_eq!(args[8], r"C:\My Media");
        assert_eq!(args[9], r"C:\My Out\Dark Skull.iso");
    }

    #[test]
    fn test_stage_oem_overlay_mirrors_all_assets_and_preserves_siblings() {
        use crate::config::{FeatureToggles, Language};
        use crate::preflight::validate_file_encoding;
        use tempfile::tempdir;

        let dir = tempdir().expect("tempdir");
        let mut cfg = StudioConfig {
            language: Language::PtBr,
            edition_name: "Windows 11 Pro Dark Skull v3.4".to_string(),
            edition_build: "26300.10251".to_string(),
            work_root: dir.path().to_path_buf(),
            source_iso: dir.path().join("Windows.iso"),
            target_iso: dir.path().join("out.iso"),
            output_dir: dir.path().join("outputs"),
            features: FeatureToggles::default(),
        };
        cfg.features.enforce_mantidos();

        // Populate staging workspace
        write_text_strict(&cfg.tools_dir().join("FirstLogon-DarkSkull.ps1"), "Write-Host 'hi'\n", true)
            .expect("ps1");
        write_text_strict(&cfg.tools_dir().join("Launch-Toolbox.cmd"), "@echo off\n", false).expect("cmd");
        write_text_strict(
            &cfg.program_data_root().join("Office").join("Office2021-ptBR.xml"),
            "<Configuration />\n",
            false,
        )
        .expect("office xml");
        write_text_strict(
            &cfg.program_data_root().join("DefaultApps-Chrome.xml"),
            "<DefaultAssociations />\n",
            false,
        )
        .expect("chrome xml");
        write_text_strict(&cfg.manifest_path(), "{}\n", false).expect("manifest");
        write_text_strict(
            &cfg.work_root.join("DarkSkull.theme"),
            "[Theme]\nDisplayName=Dark Skull\n",
            false,
        )
        .expect("theme");
        let wp_dir = cfg.work_root.join("wallpapers");
        std::fs::create_dir_all(&wp_dir).expect("mkdir wp");
        std::fs::write(wp_dir.join("Dark-Skull-Bloom-Stealth-4K.jpg"), b"JPEGDATA").expect("wp");

        // Pre-existing Installers\ inside media_dir $OEM$ must NOT be wiped
        let media_dir = dir.path().join("media");
        let existing_installer = oem_system_drive_dest(&media_dir, "ProgramData\\DarkSkull\\Installers\\VC_redist.x64.exe");
        std::fs::create_dir_all(existing_installer.parent().expect("p")).expect("mkdir");
        std::fs::write(&existing_installer, b"KEEP_ME").expect("keep");

        let count = stage_oem_overlay(&cfg, &media_dir, None).expect("stage_oem_overlay");
        assert!(count >= 9);
        assert!(existing_installer.is_file());
        assert_eq!(std::fs::read(&existing_installer).expect("read"), b"KEEP_ME");

        assert!(oem_windows_dest(&media_dir, "Setup\\Scripts\\SetupComplete.cmd").is_file());
        assert!(oem_windows_dest(&media_dir, "Resources\\Themes\\DarkSkull.theme").is_file());
        assert!(oem_windows_dest(&media_dir, "Web\\Wallpaper\\DarkSkull\\Dark-Skull-Bloom-Stealth-4K.jpg").is_file());

        let pd_theme = oem_system_drive_dest(&media_dir, "ProgramData\\DarkSkull\\DarkSkull.theme");
        assert!(pd_theme.is_file());
        assert_eq!(validate_file_encoding(&pd_theme).expect("theme enc"), (false, 0));

        let pd_ps1 = oem_system_drive_dest(&media_dir, "ProgramData\\DarkSkull\\Tools\\FirstLogon-DarkSkull.ps1");
        assert_eq!(validate_file_encoding(&pd_ps1).expect("ps1 enc"), (true, 0));

        assert!(oem_system_drive_dest(&media_dir, "ProgramData\\DarkSkull\\Office\\Office2021-ptBR.xml").is_file());
        assert!(oem_system_drive_dest(&media_dir, "ProgramData\\DarkSkull\\DefaultApps-Chrome.xml").is_file());
        assert!(oem_system_drive_dest(&media_dir, "ProgramData\\DarkSkull\\payload-manifest.json").is_file());
        assert!(oem_system_drive_dest(&media_dir, "ProgramData\\DarkSkull\\Dark-Skull-Bloom-Stealth-4K.jpg").is_file());
    }

    #[test]
    #[allow(clippy::permissions_set_readonly_false)]
    fn test_temp_guard_and_atomic_publish_handle_readonly() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ro_dir = dir.path().join("studio-fast-media");
        std::fs::create_dir_all(&ro_dir).expect("mkdir");
        let ro_file = ro_dir.join("bootmgr");
        std::fs::write(&ro_file, b"ro").expect("write");
        let mut p = std::fs::metadata(&ro_file).expect("meta").permissions();
        p.set_readonly(true);
        std::fs::set_permissions(&ro_file, p).expect("set readonly");

        {
            let _guard = TempArtifactsGuard::new(vec![ro_dir.clone()]);
        }
        assert!(!ro_dir.exists(), "TempArtifactsGuard must delete ReadOnly files");

        let candidate = dir.path().join("candidate.iso");
        let target = dir.path().join("target.iso");
        std::fs::write(&candidate, b"NEW_ISO").expect("write cand");
        std::fs::write(&target, b"OLD_ISO").expect("write target");
        let mut tp = std::fs::metadata(&target).expect("meta").permissions();
        tp.set_readonly(true);
        std::fs::set_permissions(&target, tp).expect("set target readonly");

        atomic_publish_iso(&candidate, &target).expect("atomic publish over readonly");
        assert_eq!(std::fs::read(&target).expect("read target"), b"NEW_ISO");
    }
}
