use crate::theme::{self, palette};
use eframe::egui::{
    self, vec2, Align, Color32, CornerRadius, Frame, Layout, Margin, RichText, ScrollArea, Stroke,
    TextEdit, Ui,
};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};
use studio_core::catalog::{asset_status, known_assets, CatalogAsset};
use studio_core::config::{
    format_bytes, make_log, requires_utf8_bom, write_text_strict, JobEvent, JobSummary, Language,
    LogEntry, LogLevel, PayloadManifest, StudioConfig, ToolPaths, UsbDriveInfo, WimArchiveSummary,
    RUFUS_8GB_LIMIT_BYTES,
};
use studio_core::generator::{editable_script_catalog, generate_all_to_staging};
use studio_core::preflight::{load_manifest, CheckItem, PreflightReport};
use studio_core::runner::{cancel_job, spawn_job, JobHandle, StudioJob};
use studio_core::usb::list_usb_drives;
use studio_core::wim_engine::inspect_wim_or_iso;

const RUFUS_WARN_THRESHOLD_BYTES: u64 = 7_677_254_041; // 7.15 GiB
const MAX_LOG_ENTRIES: usize = 5000;
const BRAND_ICON_64_RGBA: &[u8] = include_bytes!("../assets/darkskull_64.rgba");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StudioTab {
    Dashboard,
    UsbRufus,
    Tweaks,
    Payloads,
    WimEngine,
    ScriptEditor,
    Preflight,
    Console,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PathPickKind {
    Folder,
    Iso,
    WimOrEsd,
    SaveEsd,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScriptEncodingState {
    Missing,
    Compliant,
    NeedsBomFix,
    NeedsLfFix,
    InvalidUtf8,
}

struct ScriptListItem {
    label: String,
    path: PathBuf,
    requires_bom: bool,
    state: ScriptEncodingState,
}

#[derive(Debug, Clone, Copy)]
enum PreflightTrigger {
    None,
    Running { verify_hashes: bool },
}

pub struct DarkSkullStudioApp {
    cfg: StudioConfig,
    tools: ToolPaths,
    active_tab: StudioTab,
    brand_icon_tex: Option<egui::TextureHandle>,

    // Background job runner state
    active_job: Option<JobHandle>,
    job_started_at: Option<Instant>,
    job_stage: String,
    job_progress: f32,
    logs: Vec<LogEntry>,
    auto_scroll_logs: bool,
    last_summary: Option<JobSummary>,
    status_banner: Option<(bool, String)>,

    // Editable path string buffers
    work_root_buf: String,
    source_iso_buf: String,
    target_iso_buf: String,
    output_dir_buf: String,
    use_base_iso_for_fast_patch: bool,

    // Pendrive / Rufus USB tab state
    usb_drives: Vec<UsbDriveInfo>,
    usb_scan_error: Option<String>,
    usb_scan_rx: Option<Receiver<Result<Vec<UsbDriveInfo>, String>>>,
    usb_scanned_once: bool,
    selected_usb_disk: Option<u32>,
    usb_iso_path_buf: String,
    usb_iso_manual_override: bool,
    confirm_usb_auto_flash: Option<UsbDriveInfo>,

    // Apps & Payloads
    manifest: Option<PayloadManifest>,
    manifest_error: Option<String>,
    catalog_assets: Vec<CatalogAsset>,

    // WIM / ESD Engine & Updates
    inspect_path_buf: String,
    inspected_wim: Option<WimArchiveSummary>,
    inspect_error: Option<String>,
    inspect_rx: Option<Receiver<Result<WimArchiveSummary, String>>>,
    inject_wim_path: String,
    inject_index: u32,
    inject_src_dir: String,
    inject_dest_in_wim: String,
    export_wim_path: String,
    export_index: u32,
    export_out_esd: String,
    staged_updates: Vec<(String, u64)>,

    // Built-in Script & Config Editor
    script_items: Vec<ScriptListItem>,
    selected_script_idx: usize,
    editor_text: String,
    editor_dirty: bool,
    editor_file_exists: bool,
    pending_switch_idx: Option<usize>,

    // Preflight & DISM Rescue
    preflight_report: Option<PreflightReport>,
    preflight_trigger: PreflightTrigger,
    pending_preflight_checks: Vec<CheckItem>,
    pending_preflight_report: Option<PreflightReport>,
}

impl DarkSkullStudioApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        Self::new_with_ctx(&cc.egui_ctx)
    }

    fn new_with_ctx(ctx: &egui::Context) -> Self {
        let cfg = StudioConfig::load_or_default();
        let tools = ToolPaths::discover(&cfg.work_root);

        let brand_icon_tex = if BRAND_ICON_64_RGBA.len() == 64 * 64 * 4 {
            let img = egui::ColorImage::from_rgba_unmultiplied([64, 64], BRAND_ICON_64_RGBA);
            Some(ctx.load_texture(
                "darkskull_brand_icon",
                img,
                egui::TextureOptions::LINEAR,
            ))
        } else {
            None
        };

        let work_root_buf = cfg.work_root.display().to_string();
        let source_iso_buf = cfg.source_iso.display().to_string();
        let target_iso_buf = cfg.target_iso.display().to_string();
        let output_dir_buf = cfg.output_dir.display().to_string();

        let default_inspect = if cfg.target_iso.is_file() {
            cfg.target_iso.display().to_string()
        } else {
            cfg.source_iso.display().to_string()
        };

        let default_wim = cfg
            .work_root
            .join("Mount")
            .parent()
            .map(|p| p.join("install.wim"))
            .unwrap_or_else(|| cfg.work_root.join("install.wim"))
            .display()
            .to_string();
        let default_inject_src = cfg.tools_dir().display().to_string();
        let default_out_esd = cfg.output_dir.join("install.esd").display().to_string();

        let mut app = Self {
            cfg,
            tools,
            active_tab: StudioTab::Dashboard,
            brand_icon_tex,
            active_job: None,
            job_started_at: None,
            job_stage: String::new(),
            job_progress: 0.0,
            logs: vec![make_log(
                LogLevel::Info,
                "DarkSkull ISO Studio v1.2 initialized (Windows 11 26H2 • Dark Skull v3.4).",
            )],
            auto_scroll_logs: true,
            last_summary: None,
            status_banner: None,
            work_root_buf,
            source_iso_buf,
            target_iso_buf: target_iso_buf.clone(),
            output_dir_buf,
            use_base_iso_for_fast_patch: false,
            usb_drives: Vec::new(),
            usb_scan_error: None,
            usb_scan_rx: None,
            usb_scanned_once: false,
            selected_usb_disk: None,
            usb_iso_path_buf: target_iso_buf,
            usb_iso_manual_override: false,
            confirm_usb_auto_flash: None,
            manifest: None,
            manifest_error: None,
            catalog_assets: known_assets(),
            inspect_path_buf: default_inspect,
            inspected_wim: None,
            inspect_error: None,
            inspect_rx: None,
            inject_wim_path: default_wim.clone(),
            inject_index: 1,
            inject_src_dir: default_inject_src,
            inject_dest_in_wim: r"\ProgramData\DarkSkull\Tools".to_string(),
            export_wim_path: default_wim,
            export_index: 1,
            export_out_esd: default_out_esd,
            staged_updates: Vec::new(),
            script_items: Vec::new(),
            selected_script_idx: 0,
            editor_text: String::new(),
            editor_dirty: false,
            editor_file_exists: false,
            pending_switch_idx: None,
            preflight_report: None,
            preflight_trigger: PreflightTrigger::None,
            pending_preflight_checks: Vec::new(),
            pending_preflight_report: None,
        };

        app.refresh_workspace_data();
        app.load_selected_script();
        app
    }

    fn lang(&self) -> Language {
        self.cfg.language
    }

    fn t<'a>(&self, pt: &'a str, en: &'a str) -> &'a str {
        match self.cfg.language {
            Language::PtBr => pt,
            Language::En => en,
        }
    }

    fn sync_cfg_paths_from_buffers(&mut self) {
        self.cfg.work_root = PathBuf::from(self.work_root_buf.trim());
        self.cfg.source_iso = PathBuf::from(self.source_iso_buf.trim());
        self.cfg.target_iso = PathBuf::from(self.target_iso_buf.trim());
        self.cfg.output_dir = PathBuf::from(self.output_dir_buf.trim());
        if !self.usb_iso_manual_override {
            self.usb_iso_path_buf = self.target_iso_buf.trim().to_string();
        }
    }

    fn refresh_workspace_data(&mut self) {
        self.sync_cfg_paths_from_buffers();
        self.tools = ToolPaths::discover(&self.cfg.work_root);
        self.refresh_manifest();
        self.refresh_staged_updates();
        self.refresh_script_catalog();
    }

    fn refresh_manifest(&mut self) {
        let mpath = self.cfg.manifest_path();
        if mpath.is_file() {
            match load_manifest(&mpath) {
                Ok(m) => {
                    self.manifest = Some(m);
                    self.manifest_error = None;
                }
                Err(err) => {
                    self.manifest = None;
                    self.manifest_error = Some(err);
                }
            }
        } else {
            self.manifest = None;
            self.manifest_error = Some(format!(
                "{}: {}",
                self.t("Manifesto não encontrado em", "Manifest not found at"),
                mpath.display()
            ));
        }
    }

    fn refresh_staged_updates(&mut self) {
        let mut found = Vec::new();
        let updates_dir = self.cfg.updates_dir();
        if updates_dir.is_dir() {
            collect_updates_recursive(&updates_dir, &updates_dir, 0, &mut found);
            found.sort_by(|a, b| a.0.cmp(&b.0));
        }
        self.staged_updates = found;
    }

    fn refresh_script_catalog(&mut self) {
        let raw = editable_script_catalog(&self.cfg);
        self.script_items = raw
            .into_iter()
            .map(|(label, path)| {
                let requires_bom = requires_utf8_bom(&path);
                let state = inspect_script_encoding(&path, requires_bom);
                ScriptListItem {
                    label,
                    path,
                    requires_bom,
                    state,
                }
            })
            .collect();
        if self.selected_script_idx >= self.script_items.len() && !self.script_items.is_empty() {
            self.selected_script_idx = 0;
        }
    }

    fn load_selected_script(&mut self) {
        let Some(item) = self.script_items.get(self.selected_script_idx) else {
            self.editor_text.clear();
            self.editor_file_exists = false;
            self.editor_dirty = false;
            return;
        };

        if item.path.is_file() {
            match std::fs::read(&item.path) {
                Ok(bytes) => {
                    let slice = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
                    let decoded = String::from_utf8_lossy(slice).replace("\r\n", "\n");
                    self.editor_text = decoded;
                    self.editor_file_exists = true;
                    self.editor_dirty = false;
                }
                Err(e) => {
                    self.editor_text = format!("// Failed to read file: {e}");
                    self.editor_file_exists = false;
                    self.editor_dirty = false;
                }
            }
        } else {
            self.editor_text.clear();
            self.editor_file_exists = false;
            self.editor_dirty = false;
        }
        self.pending_switch_idx = None;
    }

    fn save_selected_script(&mut self) -> Result<PathBuf, String> {
        let Some(item) = self.script_items.get(self.selected_script_idx) else {
            return Err("No script selected.".to_string());
        };
        let path = item.path.clone();
        let bom = requires_utf8_bom(&path);
        write_text_strict(&path, &self.editor_text, bom)?;
        self.editor_dirty = false;
        self.editor_file_exists = true;
        self.refresh_script_catalog();
        Ok(path)
    }

    fn push_log(&mut self, entry: LogEntry) {
        if self.logs.len() >= MAX_LOG_ENTRIES {
            let drain_count = self.logs.len() - MAX_LOG_ENTRIES + 1;
            self.logs.drain(0..drain_count);
        }
        self.logs.push(entry);
    }

    fn start_job(&mut self, job: StudioJob, switch_to_console: bool) {
        if self.active_job.is_some() {
            self.status_banner = Some((
                false,
                self.t(
                    "Já existe um job em execução. Cancele ou aguarde concluir.",
                    "A background job is already running. Cancel or wait for completion.",
                )
                .to_string(),
            ));
            return;
        }

        self.sync_cfg_paths_from_buffers();
        self.status_banner = None;

        match &job {
            StudioJob::RunPreflight { verify_hashes } => {
                self.preflight_trigger = PreflightTrigger::Running {
                    verify_hashes: *verify_hashes,
                };
                self.pending_preflight_checks.clear();
                self.pending_preflight_report = None;
            }
            _ => {
                self.preflight_trigger = PreflightTrigger::None;
                self.pending_preflight_report = None;
            }
        }

        let handle = spawn_job(self.cfg.clone(), job);
        self.push_log(make_log(
            LogLevel::Step,
            format!("Starting job: {}", handle.job_title),
        ));
        self.job_stage = handle.job_title.clone();
        self.job_progress = 0.02;
        self.job_started_at = Some(Instant::now());
        self.active_job = Some(handle);

        if switch_to_console {
            self.active_tab = StudioTab::Console;
        }
    }

    fn poll_background_events(&mut self) {
        let mut events = Vec::new();
        let mut disconnected = false;

        if let Some(handle) = self.active_job.as_ref() {
            loop {
                match handle.rx.try_recv() {
                    Ok(ev) => {
                        let is_fin = matches!(ev, JobEvent::Finished(_));
                        events.push(ev);
                        if is_fin {
                            break;
                        }
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }

        let mut finished_summary: Option<JobSummary> = None;
        for ev in events {
            match ev {
                JobEvent::Log(entry) => {
                    if matches!(self.preflight_trigger, PreflightTrigger::Running { .. }) {
                        if let Some(check) = parse_preflight_check_log(&entry.message) {
                            self.pending_preflight_checks.push(check);
                        }
                    }
                    self.push_log(entry);
                }
                JobEvent::Progress { stage, fraction } => {
                    self.job_stage = stage;
                    self.job_progress = fraction.clamp(0.0, 1.0);
                }
                JobEvent::PreflightReport(report) => {
                    self.pending_preflight_report = Some(*report);
                }
                JobEvent::Finished(summary) => {
                    finished_summary = Some(summary);
                }
            }
        }

        if let Some(summary) = finished_summary {
            if matches!(self.preflight_trigger, PreflightTrigger::Running { .. }) {
                self.refresh_workspace_data();
                if let Some(report) = self.pending_preflight_report.take() {
                    self.pending_preflight_checks.clear();
                    self.preflight_report = Some(report);
                } else if !self.pending_preflight_checks.is_empty() {
                    let checks = std::mem::take(&mut self.pending_preflight_checks);
                    self.preflight_report = Some(build_preflight_report_from_checks(
                        checks,
                        self.manifest.clone(),
                        &self.cfg.target_iso,
                        self.staged_updates.clone(),
                    ));
                }
            } else {
                self.pending_preflight_report = None;
                self.pending_preflight_checks.clear();
            }
            self.preflight_trigger = PreflightTrigger::None;
            self.job_progress = if summary.success { 1.0 } else { self.job_progress };
            self.status_banner = Some((summary.success, summary.message.clone()));
            self.last_summary = Some(summary);
            self.active_job = None;
            self.job_started_at = None;
            self.refresh_workspace_data();
        } else if disconnected {
            self.preflight_trigger = PreflightTrigger::None;
            self.pending_preflight_report = None;
            self.pending_preflight_checks.clear();
            self.active_job = None;
            self.job_started_at = None;
            self.push_log(make_log(
                LogLevel::Warning,
                "Job worker channel disconnected.",
            ));
        }

        // Poll async WIM/ISO inspector channel
        if let Some(rx) = &self.inspect_rx {
            match rx.try_recv() {
                Ok(Ok(summary)) => {
                    self.inspected_wim = Some(summary);
                    self.inspect_error = None;
                    self.inspect_rx = None;
                }
                Ok(Err(err)) => {
                    self.inspected_wim = None;
                    self.inspect_error = Some(err);
                    self.inspect_rx = None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.inspect_rx = None;
                }
            }
        }

        // Poll async USB drive scanner channel
        if let Some(rx) = &self.usb_scan_rx {
            match rx.try_recv() {
                Ok(Ok(drives)) => {
                    let prev_still_valid = self.selected_usb_disk.is_some_and(|num| {
                        drives.iter().any(|d| {
                            d.disk_number == num
                                && d.bus_type.eq_ignore_ascii_case("USB")
                                && !d.is_system
                                && !d.is_boot
                        })
                    });
                    if !prev_still_valid {
                        self.selected_usb_disk = drives
                            .iter()
                            .find(|d| {
                                d.bus_type.eq_ignore_ascii_case("USB")
                                    && !d.is_system
                                    && !d.is_boot
                                    && d.meets_8gb_min
                            })
                            .or_else(|| {
                                drives.iter().find(|d| {
                                    d.bus_type.eq_ignore_ascii_case("USB")
                                        && !d.is_system
                                        && !d.is_boot
                                })
                            })
                            .map(|d| d.disk_number);
                    }
                    self.usb_drives = drives;
                    self.usb_scan_error = None;
                    self.usb_scan_rx = None;
                }
                Ok(Err(err)) => {
                    self.usb_drives.clear();
                    self.usb_scan_error = Some(err);
                    self.selected_usb_disk = None;
                    self.usb_scan_rx = None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.usb_scan_rx = None;
                }
            }
        }
    }

    fn trigger_usb_scan(&mut self) {
        if self.usb_scan_rx.is_some() {
            return;
        }
        self.usb_scanned_once = true;
        self.usb_scan_error = None;
        let (tx, rx) = mpsc::channel();
        self.usb_scan_rx = Some(rx);
        if let Err(e) = std::thread::Builder::new()
            .name("ds-usb-scan".to_string())
            .spawn(move || {
                let res = list_usb_drives();
                let _ = tx.send(res);
            })
        {
            self.usb_scan_rx = None;
            self.usb_scan_error = Some(format!("Failed spawning USB scan thread: {e}"));
        }
    }

    fn open_usb_tab(&mut self) {
        self.active_tab = StudioTab::UsbRufus;
        self.sync_cfg_paths_from_buffers();
        if !self.usb_iso_manual_override || self.usb_iso_path_buf.trim().is_empty() {
            self.usb_iso_manual_override = false;
            self.usb_iso_path_buf = self.target_iso_buf.trim().to_string();
        }
        if self.usb_scan_rx.is_none() {
            self.trigger_usb_scan();
        }
    }

    fn trigger_inspect(&mut self) {
        if self.inspect_rx.is_some() {
            return;
        }
        self.sync_cfg_paths_from_buffers();
        let target = PathBuf::from(self.inspect_path_buf.trim());
        if target.as_os_str().is_empty() {
            self.inspect_error = Some(
                self.t(
                    "Informe um caminho .iso, .wim ou .esd válido.",
                    "Provide a valid .iso, .wim, or .esd path.",
                )
                .to_string(),
            );
            return;
        }
        self.inspect_error = None;
        let cfg = self.cfg.clone();
        let (tx, rx) = mpsc::channel();
        self.inspect_rx = Some(rx);
        if let Err(e) = std::thread::Builder::new()
            .name("ds-inspect".to_string())
            .spawn(move || {
                let res = inspect_wim_or_iso(&cfg, &target);
                let _ = tx.send(res);
            })
        {
            self.inspect_rx = None;
            self.inspect_error = Some(format!("Failed spawning inspect thread: {e}"));
        }
    }

    fn report_ui_error(&mut self, err: String) {
        self.status_banner = Some((false, err.clone()));
        self.push_log(make_log(LogLevel::Error, err));
    }

    fn save_config_now(&mut self) {
        self.sync_cfg_paths_from_buffers();
        self.cfg.features.enforce_mantidos();
        if self.cfg.work_root.as_os_str().is_empty() {
            self.report_ui_error(
                self.t("Work Root não pode estar vazio.", "Work Root cannot be empty.")
                    .to_string(),
            );
            return;
        }
        match self.cfg.save() {
            Ok(()) => {
                self.status_banner = Some((
                    true,
                    format!(
                        "{}: {}",
                        self.t("Configuração salva em", "Saved config to"),
                        self.cfg.config_file_path().display()
                    ),
                ));
                self.push_log(make_log(
                    LogLevel::Success,
                    format!("Config saved to '{}'", self.cfg.config_file_path().display()),
                ));
            }
            Err(e) => self.report_ui_error(e),
        }
    }

    fn sync_staging_now(&mut self) {
        self.sync_cfg_paths_from_buffers();
        self.cfg.features.enforce_mantidos();
        match generate_all_to_staging(&self.cfg) {
            Ok(files) => {
                let msg = format!(
                    "{} ({} {}).",
                    self.t(
                        "Configs e scripts Dark Skull v3.4 sincronizados no staging",
                        "Synced Dark Skull v3.4 configs & scripts to staging",
                    ),
                    files.len(),
                    self.t("arquivos", "files")
                );
                self.status_banner = Some((true, msg.clone()));
                self.push_log(make_log(LogLevel::Success, msg));
                self.refresh_script_catalog();
                if !self.editor_dirty {
                    self.load_selected_script();
                }
            }
            Err(e) => self.report_ui_error(e),
        }
    }

    fn open_output_folder(&mut self) {
        self.sync_cfg_paths_from_buffers();
        let target_dir = if self.cfg.output_dir.is_dir() {
            self.cfg.output_dir.clone()
        } else if let Some(parent) = self.cfg.target_iso.parent().filter(|p| p.is_dir()) {
            parent.to_path_buf()
        } else {
            self.cfg.work_root.clone()
        };

        if let Err(e) = std::fs::create_dir_all(&target_dir) {
            self.status_banner = Some((false, e.to_string()));
            return;
        }

        if let Err(e) = Command::new("explorer.exe").arg(&target_dir).spawn() {
            self.status_banner = Some((
                false,
                format!("Failed to open '{}': {e}", target_dir.display()),
            ));
        }
    }

    fn launch_fast_patch(&mut self) {
        self.sync_cfg_paths_from_buffers();
        self.cfg.features.enforce_mantidos();
        if let Err(e) = self.cfg.save() {
            self.report_ui_error(format!("Failed saving config before Fast Patch: {e}"));
            return;
        }
        if self.use_base_iso_for_fast_patch && self.cfg.source_iso.as_os_str().is_empty() {
            self.report_ui_error(
                self.t(
                    "Informe um caminho válido de Base ISO.",
                    "Provide a valid Base ISO path.",
                )
                .to_string(),
            );
            return;
        }
        let source_override = if self.use_base_iso_for_fast_patch {
            self.cfg.source_iso.clone()
        } else {
            PathBuf::new()
        };
        self.start_job(
            StudioJob::OemFastPatch {
                source_iso: source_override,
            },
            true,
        );
    }

    /// Tab 2 "Apply directly to ISO (~45s)": runs `cfg.save()` + `generate_all_to_staging(&cfg)`
    /// cleanly before launching `OemFastPatch`, surfacing any error visibly without starting the job.
    fn apply_tweaks_and_fast_patch(&mut self) {
        if self.active_job.is_some() {
            self.report_ui_error(
                self.t(
                    "Já existe um job em execução. Cancele ou aguarde concluir.",
                    "A background job is already running. Cancel or wait for completion.",
                )
                .to_string(),
            );
            return;
        }
        self.sync_cfg_paths_from_buffers();
        self.cfg.features.enforce_mantidos();
        match prepare_config_and_staging(&self.cfg) {
            Ok(files) => {
                self.push_log(make_log(
                    LogLevel::Success,
                    format!("Config saved & {} staging files synchronized.", files.len()),
                ));
                self.refresh_script_catalog();
                if !self.editor_dirty {
                    self.load_selected_script();
                }
                self.launch_fast_patch();
            }
            Err(e) => self.report_ui_error(e),
        }
    }

    /// Tab 5 "Save & Fast Patch ISO (~45s)": runs `cfg.save()` + `generate_all_to_staging(&cfg)` +
    /// saves the active script cleanly before launching `OemFastPatch`, surfacing any error visibly.
    fn save_script_and_fast_patch(&mut self) {
        if self.active_job.is_some() {
            self.report_ui_error(
                self.t(
                    "Já existe um job em execução. Cancele ou aguarde concluir.",
                    "A background job is already running. Cancel or wait for completion.",
                )
                .to_string(),
            );
            return;
        }
        self.sync_cfg_paths_from_buffers();
        self.cfg.features.enforce_mantidos();

        let selected_path = self
            .script_items
            .get(self.selected_script_idx)
            .map(|item| item.path.clone());
        let had_editor_edits = self.editor_dirty || !self.editor_file_exists;
        let saved_editor_text = self.editor_text.clone();
        let is_generated_script = selected_path.as_ref().is_some_and(|p| {
            [
                self.cfg.work_root.join("ei.cfg"),
                self.cfg.work_root.join("Autounattend.xml"),
                self.cfg.work_root.join("SetupComplete.cmd"),
                self.cfg.tools_dir().join("Fix-VMwareNat.ps1"),
            ]
            .iter()
            .any(|g| g == p)
        });

        match prepare_config_and_staging(&self.cfg) {
            Ok(files) => {
                self.push_log(make_log(
                    LogLevel::Success,
                    format!("Config saved & {} staging files synchronized.", files.len()),
                ));
                if had_editor_edits || !is_generated_script {
                    self.editor_text = saved_editor_text;
                    if let Err(e) = self.save_selected_script() {
                        self.report_ui_error(e);
                        return;
                    }
                } else {
                    self.refresh_script_catalog();
                    self.load_selected_script();
                }
                self.launch_fast_patch();
            }
            Err(e) => self.report_ui_error(e),
        }
    }

    fn render_sidebar(&mut self, ctx: &egui::Context) {
        egui::SidePanel::left("darkskull_sidebar")
            .resizable(false)
            .exact_width(236.0)
            .frame(
                Frame::new()
                    .fill(palette::BG_SIDEBAR)
                    .stroke(Stroke::new(1.0, palette::BORDER_SUBTLE))
                    .inner_margin(Margin::symmetric(12, 14)),
            )
            .show(ctx, |ui| {
                // Branding Header with real embedded 64x64 DarkSkull emblem
                theme::full_width_card(
                    ui,
                    Frame::new()
                        .fill(palette::BG_SURFACE)
                        .stroke(Stroke::new(1.0, palette::BORDER_WINE_GLOW))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::same(11)),
                    |ui| {
                        ui.horizontal(|ui| {
                            if let Some(tex) = &self.brand_icon_tex {
                                ui.add(
                                    egui::Image::new((tex.id(), vec2(38.0, 38.0)))
                                        .corner_radius(CornerRadius::same(6)),
                                );
                            } else {
                                let (dot_rect, _) =
                                    ui.allocate_exact_size(vec2(10.0, 32.0), egui::Sense::hover());
                                if ui.is_rect_visible(dot_rect) {
                                    ui.painter().rect_filled(
                                        dot_rect,
                                        CornerRadius::same(3),
                                        palette::ACCENT_WINE_BRIGHT,
                                    );
                                }
                            }
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.y = 1.0;
                                ui.label(
                                    RichText::new("DARK SKULL")
                                        .size(15.5)
                                        .color(palette::TEXT_PRIMARY)
                                        .strong(),
                                );
                                ui.label(
                                    RichText::new("ISO STUDIO v1.2")
                                        .size(11.0)
                                        .color(palette::ACCENT_WINE_SOFT)
                                        .strong(),
                                );
                            });
                        });
                        ui.add_space(6.0);
                        ui.horizontal_wrapped(|ui| {
                            theme::status_pill(
                                ui,
                                &format!("26H2 • {}", self.cfg.edition_build),
                                palette::ACCENT_VIOLET,
                            );
                        });
                    },
                );

                ui.add_space(10.0);

                // Live Rufus 8 GB Capacity Pill in Sidebar
                let target_size = iso_file_size(&self.cfg.target_iso);
                let (rufus_label, rufus_color) = match target_size {
                    Some(bytes) => {
                        let fits = bytes < RUFUS_8GB_LIMIT_BYTES;
                        let col = if bytes >= RUFUS_8GB_LIMIT_BYTES {
                            palette::DANGER_BRIGHT
                        } else if bytes >= RUFUS_WARN_THRESHOLD_BYTES {
                            palette::WARNING
                        } else {
                            palette::SUCCESS
                        };
                        let tag = if fits { "Rufus 8G OK" } else { ">= 7.30 GiB" };
                        (format!("{tag} • {}", format_bytes(bytes)), col)
                    }
                    None => (
                        self.t("Rufus 8G • Target N/D", "Rufus 8G • Target N/A")
                            .to_string(),
                        palette::TEXT_MUTED,
                    ),
                };
                theme::status_pill(ui, &rufus_label, rufus_color);

                ui.add_space(12.0);
                ui.label(
                    RichText::new(self.t("ESTÚDIO", "WORKSPACE"))
                        .size(10.5)
                        .color(palette::TEXT_MUTED)
                        .strong(),
                );
                ui.add_space(4.0);

                let manifest_tag = self
                    .manifest
                    .as_ref()
                    .map(|m| m.offline_installers.len().to_string());
                let log_tag = if self.active_job.is_some() {
                    Some("RUN".to_string())
                } else {
                    Some(self.logs.len().to_string())
                };

                let nav_items: [(StudioTab, &str, Option<&str>, bool); 8] = [
                    (
                        StudioTab::Dashboard,
                        self.t("Dashboard & Patch", "Dashboard & Patch"),
                        Some("~45s"),
                        false,
                    ),
                    (
                        StudioTab::UsbRufus,
                        self.t("Pendrive / Rufus USB", "USB Drive / Rufus"),
                        Some("USB"),
                        true,
                    ),
                    (
                        StudioTab::Tweaks,
                        self.t("Tweaks v3.4", "Tweaks v3.4"),
                        Some("27"),
                        false,
                    ),
                    (
                        StudioTab::Payloads,
                        self.t("Apps & Payloads", "Apps & Payloads"),
                        manifest_tag.as_deref(),
                        false,
                    ),
                    (
                        StudioTab::WimEngine,
                        self.t("WIM / ESD & Updates", "WIM / ESD & Updates"),
                        Some("wimlib"),
                        false,
                    ),
                    (
                        StudioTab::ScriptEditor,
                        self.t("Editor de Scripts", "Script Editor"),
                        if self.editor_dirty {
                            Some("BOM*")
                        } else {
                            Some("BOM")
                        },
                        false,
                    ),
                    (
                        StudioTab::Preflight,
                        self.t("Preflight & Resgate", "Preflight & Rescue"),
                        None,
                        false,
                    ),
                    (
                        StudioTab::Console,
                        self.t("Console & Logs", "Live Console"),
                        log_tag.as_deref(),
                        false,
                    ),
                ];

                let mut switch_to_tab = None;
                for (tab, label, tag, highlight_tag) in nav_items {
                    if theme::sidebar_nav_item_accent(
                        ui,
                        label,
                        tag,
                        self.active_tab == tab,
                        highlight_tag,
                    )
                    .clicked()
                    {
                        switch_to_tab = Some(tab);
                    }
                    ui.add_space(2.0);
                }
                if let Some(tab) = switch_to_tab {
                    if tab == StudioTab::UsbRufus {
                        self.open_usb_tab();
                    } else {
                        self.active_tab = tab;
                    }
                }

                // Active Job Live Card inside Sidebar
                if let Some(job_title) = self.active_job.as_ref().map(|h| h.job_title.clone()) {
                    ui.add_space(12.0);
                    let lang = self.lang();
                    let elapsed = self
                        .job_started_at
                        .map(|t| t.elapsed().as_secs_f32())
                        .unwrap_or(0.0);
                    let mut open_console = false;
                    let mut cancel_requested = false;
                    theme::full_width_card(
                        ui,
                        Frame::new()
                            .fill(palette::BG_SELECTED)
                            .stroke(Stroke::new(1.0, palette::ACCENT_WINE_BRIGHT))
                            .corner_radius(CornerRadius::same(8))
                            .inner_margin(Margin::same(10)),
                        |ui| {
                            ui.label(
                                RichText::new(tr(lang, "JOB ATIVO", "ACTIVE JOB"))
                                    .size(10.0)
                                    .color(palette::ACCENT_WINE_SOFT)
                                    .strong(),
                            );
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&job_title)
                                        .size(12.0)
                                        .color(palette::TEXT_PRIMARY)
                                        .strong(),
                                )
                                .wrap(),
                            );
                            ui.add(
                                egui::Label::new(
                                    RichText::new(format!("{} • {:.0}s", self.job_stage, elapsed))
                                        .size(11.0)
                                        .color(palette::TEXT_SECONDARY),
                                )
                                .wrap(),
                            );
                            ui.add_space(4.0);
                            theme::progress_bar(
                                ui,
                                self.job_progress,
                                palette::ACCENT_WINE_BRIGHT,
                                Some(&format!("{:.0}%", self.job_progress * 100.0)),
                            );
                            ui.add_space(6.0);
                            ui.horizontal(|ui| {
                                if theme::secondary_button(ui, tr(lang, "Ver Log", "Console"))
                                    .clicked()
                                {
                                    open_console = true;
                                }
                                if theme::danger_button(ui, tr(lang, "Parar", "Stop")).clicked() {
                                    cancel_requested = true;
                                }
                            });
                        },
                    );
                    if open_console {
                        self.active_tab = StudioTab::Console;
                    }
                    if cancel_requested {
                        if let Some(handle) = &self.active_job {
                            cancel_job(handle);
                        }
                    }
                }

                // Push Language Switcher to bottom footer
                ui.with_layout(Layout::bottom_up(Align::LEFT), |ui| {
                    ui.add_space(2.0);
                    theme::full_width_card(
                        ui,
                        Frame::new()
                            .fill(palette::BG_SURFACE)
                            .stroke(Stroke::new(1.0, palette::BORDER_SUBTLE))
                            .corner_radius(CornerRadius::same(8))
                            .inner_margin(Margin::same(8)),
                        |ui| {
                            ui.label(
                                RichText::new(self.t("IDIOMA / LANGUAGE", "LANGUAGE / IDIOMA"))
                                    .size(10.0)
                                    .color(palette::TEXT_MUTED)
                                    .strong(),
                            );
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                let is_pt = self.cfg.language == Language::PtBr;
                                let pt_btn = if is_pt {
                                    theme::accent_button(ui, "PT-BR")
                                } else {
                                    theme::secondary_button(ui, "PT-BR")
                                };
                                if pt_btn.clicked() && !is_pt {
                                    self.cfg.language = Language::PtBr;
                                    if let Err(e) = self.cfg.save() {
                                        self.status_banner = Some((false, e));
                                    }
                                }

                                let is_en = self.cfg.language == Language::En;
                                let en_btn = if is_en {
                                    theme::accent_button(ui, "EN")
                                } else {
                                    theme::secondary_button(ui, "EN")
                                };
                                if en_btn.clicked() && !is_en {
                                    self.cfg.language = Language::En;
                                    if let Err(e) = self.cfg.save() {
                                        self.status_banner = Some((false, e));
                                    }
                                }
                            });
                        },
                    );
                });
            });
    }

    fn render_top_bar(&mut self, ui: &mut Ui) {
        let (title, subtitle) = match self.active_tab {
            StudioTab::Dashboard => (
                self.t(
                    "Dashboard & Patch Rápido ($OEM$ ~45s)",
                    "Dashboard & Fast Patch ($OEM$ ~45s)",
                ),
                self.t(
                    "Injeta scripts, XML, manifest e ferramentas direto na ISO sem recompactar install.esd.",
                    "Injects scripts, XML, manifest and tools directly into the ISO without recompressing install.esd.",
                ),
            ),
            StudioTab::UsbRufus => (
                self.t(
                    "Pendrive Bootável & Auto-Configuração (USB)",
                    "Bootable USB & 1-Click Auto-Setup",
                ),
                self.t(
                    "Auto-configure seu pendrive UEFI em 1 clique, copie a ISO para o root (Ventoy), atualize scripts DarkSkull (~5s) ou abra no Rufus.",
                    "Auto-configure a UEFI USB drive in 1 click, copy the ISO to USB root (Ventoy), sync DarkSkull scripts (~5s), or launch Rufus.",
                ),
            ),
            StudioTab::Tweaks => (
                self.t(
                    "Tweaks & Perfil Dark Skull v3.4",
                    "Tweaks & Dark Skull v3.4 Profile",
                ),
                self.t(
                    "Todos os 27 recursos do Windows 11 26H2 organizados com safelist MANTIDOS protegida.",
                    "All 27 Windows 11 26H2 toggles organized with protected MANTIDOS safelist badges.",
                ),
            ),
            StudioTab::Payloads => (
                self.t(
                    "Apps Offline & Catálogo Oficial",
                    "Offline Payloads & Official Catalog",
                ),
                self.t(
                    "Inspeção do payload-manifest.json e download oficial verificado por SHA-256.",
                    "Inspect payload-manifest.json and download official SHA-256 verified tools.",
                ),
            ),
            StudioTab::WimEngine => (
                self.t(
                    "Motor WIM / ESD (wimlib-imagex) & Updates",
                    "WIM / ESD Engine (wimlib-imagex) & Updates",
                ),
                self.t(
                    "Inspeção em <1s, injeção sem montar em ~2s e exportação ESD multithread (--solid).",
                    "<1s archive inspection, ~2s mountless injection, and multi-threaded (--solid) ESD export.",
                ),
            ),
            StudioTab::ScriptEditor => (
                self.t(
                    "Editor Integrado de Scripts & XML",
                    "Built-in Script & Config Editor",
                ),
                self.t(
                    "Preservação estrita de UTF-8 BOM + CRLF (.ps1) e UTF-8 Sem-BOM + CRLF (.cmd/.xml/.cfg).",
                    "Strict UTF-8 BOM + CRLF (.ps1) and UTF-8 No-BOM + CRLF (.cmd/.xml/.cfg) enforcement.",
                ),
            ),
            StudioTab::Preflight => (
                self.t(
                    "Preflight & Resgate Emergencial DISM",
                    "Preflight Validation & DISM Rescue",
                ),
                self.t(
                    "Validação de sintaxe, encoding, tamanhos, SHA-256 e limpeza de mounts/hives travados.",
                    "Syntax, encoding, size, SHA-256 validation and stale DISM mount/hive recovery.",
                ),
            ),
            StudioTab::Console => (
                self.t(
                    "Console em Tempo Real & Resumo de Build",
                    "Live Streaming Console & Build Summary",
                ),
                self.t(
                    "Saída ao vivo dos jobs com hash SHA-256 final e verificação Rufus 8 GB.",
                    "Real-time job streaming with final SHA-256 digest and Rufus 8 GB USB gate.",
                ),
            ),
        };

        theme::full_width_card(ui, theme::toolbar_frame(), |ui| {
            let right_reserve = if self.active_job.is_some() { 196.0 } else { 104.0 };
            let left_w = (ui.available_width() - right_reserve - 12.0).max(240.0);

            ui.horizontal(|ui| {
                ui.allocate_ui_with_layout(
                    vec2(left_w, 0.0),
                    Layout::top_down(Align::LEFT),
                    |ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        ui.add(
                            egui::Label::new(
                                RichText::new(title)
                                    .size(20.0)
                                    .color(palette::TEXT_PRIMARY)
                                    .strong(),
                            )
                            .wrap(),
                        );
                        ui.add(
                            egui::Label::new(
                                RichText::new(subtitle)
                                    .size(11.5)
                                    .color(palette::TEXT_SECONDARY),
                            )
                            .wrap(),
                        );
                    },
                );

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if let Some(handle) = &self.active_job {
                        if theme::danger_button(ui, self.t("Cancelar Job", "Cancel Job")).clicked()
                        {
                            cancel_job(handle);
                        }
                        theme::status_pill(
                            ui,
                            &format!("{:.0}%", self.job_progress * 100.0),
                            palette::ACCENT_WINE_BRIGHT,
                        );
                    } else {
                        theme::status_pill(
                            ui,
                            self.t("Pronto", "Ready"),
                            palette::SUCCESS,
                        );
                    }
                });
            });

            if let Some((ok, msg)) = &self.status_banner {
                ui.add_space(6.0);
                let col = if *ok {
                    palette::SUCCESS
                } else {
                    palette::DANGER_BRIGHT
                };
                theme::full_width_card(
                    ui,
                    Frame::new()
                        .fill(Color32::from_rgba_unmultiplied(col.r(), col.g(), col.b(), 20))
                        .stroke(Stroke::new(
                            1.0,
                            Color32::from_rgba_unmultiplied(col.r(), col.g(), col.b(), 90),
                        ))
                        .corner_radius(CornerRadius::same(6))
                        .inner_margin(Margin::symmetric(10, 6)),
                    |ui| {
                        ui.add(egui::Label::new(RichText::new(msg).size(12.0).color(col)).wrap());
                    },
                );
            }
        });
    }

    // -------------------------------------------------------------------------
    // Tab 1: Dashboard & Fast Patch (~45s)
    // -------------------------------------------------------------------------
    fn render_dashboard_tab(&mut self, ui: &mut Ui) {
        let busy = self.active_job.is_some();
        let lang = self.lang();

        // Hero Fast Patch CTA + Rufus 8 GB Meter
        theme::full_width_card(ui, theme::hero_card_frame(), |ui| {
            theme::section_header(
                ui,
                tr(
                    lang,
                    "Fast Patch ISO ($OEM$, ~45s) & Portão Rufus 8 GB",
                    "Fast Patch ISO ($OEM$, ~45s) & Rufus 8 GB Gate",
                ),
                Some(tr(
                    lang,
                    "Reinjeta SetupComplete.cmd, Autounattend.xml, ei.cfg, Tools/*.ps1, Fix-VMwareNat.ps1, Ghost Uninstaller, WinMemoryCleaner, Office/Chrome XML e manifest sem tocar em install.esd.",
                    "Re-injects SetupComplete.cmd, Autounattend.xml, ei.cfg, Tools/*.ps1, Fix-VMwareNat.ps1, Ghost Uninstaller, WinMemoryCleaner, Office/Chrome XML and manifest without touching install.esd.",
                )),
            );

            ui.add_space(4.0);
            self.render_rufus_capacity_meter(ui);
            ui.add_space(10.0);

            ui.checkbox(
                &mut self.use_base_iso_for_fast_patch,
                tr(
                    lang,
                    "Forçar patch a partir da Base ISO (ignora Target ISO existente)",
                    "Force patch from Base ISO (ignore existing Target ISO)",
                ),
            );

            ui.add_space(8.0);
            let mut open_usb_requested = false;
            ui.horizontal_wrapped(|ui| {
                ui.add_enabled_ui(!busy, |ui| {
                    if theme::accent_button(
                        ui,
                        self.t(
                            "Fast Patch ISO ($OEM$, ~45s)",
                            "Fast Patch ISO ($OEM$, ~45s)",
                        ),
                    )
                    .clicked()
                    {
                        self.launch_fast_patch();
                    }
                });

                if theme::violet_button(
                    ui,
                    self.t(
                        "Auto-Configurar Pendrive (USB)",
                        "Auto-Configure USB Drive",
                    ),
                )
                .clicked()
                {
                    open_usb_requested = true;
                }

                ui.add_enabled_ui(!busy, |ui| {
                    if theme::secondary_button(
                        ui,
                        self.t(
                            "Sincronizar Configs no Staging",
                            "Sync Generated Configs to Staging",
                        ),
                    )
                    .clicked()
                    {
                        self.sync_staging_now();
                    }
                    if theme::secondary_button(
                        ui,
                        self.t(
                            "Full Build v3.4 (DISM + Updates)",
                            "Full Build v3.4 (DISM + Updates)",
                        ),
                    )
                    .clicked()
                    {
                        self.sync_cfg_paths_from_buffers();
                        self.cfg.features.enforce_mantidos();
                        if let Err(e) = self.cfg.save() {
                            self.report_ui_error(format!(
                                "Failed saving config before Full Build: {e}"
                            ));
                        } else {
                            self.start_job(StudioJob::FullV34Build, true);
                        }
                    }
                });

                if theme::secondary_button(
                    ui,
                    self.t("Abrir Pasta Output", "Open Output Folder"),
                )
                .clicked()
                {
                    self.open_output_folder();
                }

                if theme::secondary_button(ui, self.t("Salvar Config", "Save Config")).clicked() {
                    self.save_config_now();
                }
            });

            if open_usb_requested {
                self.open_usb_tab();
            }
        });

        ui.add_space(12.0);

        // Paths Card (100% full width, responsive path_picker_row with ZERO C:\Us clipping)
        theme::full_width_card(ui, theme::card_frame(), |ui| {
            theme::section_header(
                ui,
                self.t(
                    "Caminhos do Projeto & Imagens ISO",
                    "Workspace Paths & ISO Targets",
                ),
                Some(self.t(
                    "Edite ou selecione via Windows Explorer; clique em Salvar Config para persistir.",
                    "Edit or browse with Windows Explorer; click Save Config to persist.",
                )),
            );

            let mut changed = false;
            let browse_lbl = tr(lang, "Selecionar", "Browse");
            let label_w = 104.0;

            changed |= pick_path_row(
                ui,
                "Work Root",
                label_w,
                &mut self.work_root_buf,
                PathPickKind::Folder,
                browse_lbl,
            );
            changed |= pick_path_row(
                ui,
                tr(lang, "Base ISO", "Base ISO"),
                label_w,
                &mut self.source_iso_buf,
                PathPickKind::Iso,
                browse_lbl,
            );
            changed |= pick_path_row(
                ui,
                tr(lang, "Target ISO", "Target ISO"),
                label_w,
                &mut self.target_iso_buf,
                PathPickKind::Iso,
                browse_lbl,
            );
            changed |= pick_path_row(
                ui,
                "Output Dir",
                label_w,
                &mut self.output_dir_buf,
                PathPickKind::Folder,
                browse_lbl,
            );

            if changed {
                self.refresh_workspace_data();
            }
        });

        ui.add_space(12.0);

        // Toolchain Detection Card (100% full width + Rufus pill)
        theme::full_width_card(ui, theme::card_frame(), |ui| {
            theme::section_header(
                ui,
                self.t("Toolchain Detectado", "Detected Deployment Toolchain"),
                Some(self.t(
                    "Ferramentas Windows ADK, DISM, wimlib-imagex, ViVeTool e Rufus descobertas automaticamente.",
                    "Windows ADK, DISM, wimlib-imagex, ViVeTool and Rufus discovered automatically.",
                )),
            );

            let mut go_payloads = false;
            let mut go_usb = false;
            ui.horizontal_wrapped(|ui| {
                let dism_ok = self.tools.dism.is_file();
                theme::status_pill(
                    ui,
                    if dism_ok { "DISM: OK" } else { "DISM: Missing" },
                    if dism_ok {
                        palette::SUCCESS
                    } else {
                        palette::DANGER_BRIGHT
                    },
                );

                let oscdimg_ok = self.tools.oscdimg.as_ref().is_some_and(|p| p.is_file());
                theme::status_pill(
                    ui,
                    if oscdimg_ok {
                        "oscdimg.exe: OK"
                    } else {
                        "oscdimg.exe: Missing"
                    },
                    if oscdimg_ok {
                        palette::SUCCESS
                    } else {
                        palette::WARNING
                    },
                );

                let wimlib_ok = self.tools.wimlib.as_ref().is_some_and(|p| p.is_file());
                theme::status_pill(
                    ui,
                    if wimlib_ok {
                        "wimlib-imagex: OK"
                    } else {
                        "wimlib-imagex: Missing"
                    },
                    if wimlib_ok {
                        palette::SUCCESS
                    } else {
                        palette::WARNING
                    },
                );

                let vive_ok = self.tools.vivetool.as_ref().is_some_and(|p| p.is_file());
                theme::status_pill(
                    ui,
                    if vive_ok {
                        "ViVeTool: OK"
                    } else {
                        "ViVeTool: Optional"
                    },
                    if vive_ok {
                        palette::SUCCESS
                    } else {
                        palette::TEXT_MUTED
                    },
                );

                let rufus_ok = self.tools.rufus.as_ref().is_some_and(|p| p.is_file());
                theme::status_pill(
                    ui,
                    if rufus_ok {
                        "Rufus: OK"
                    } else {
                        tr(lang, "Rufus: Auto-Download", "Rufus: Auto-Download")
                    },
                    if rufus_ok {
                        palette::SUCCESS
                    } else {
                        palette::ACCENT_VIOLET
                    },
                );

                if !wimlib_ok
                    && theme::secondary_button(
                        ui,
                        self.t("Baixar wimlib no Catálogo", "Get wimlib in Catalog"),
                    )
                    .clicked()
                {
                    go_payloads = true;
                }

                if theme::secondary_button(
                    ui,
                    self.t("Auto-Configurar Pendrive (USB)", "Auto-Configure USB Drive"),
                )
                .clicked()
                {
                    go_usb = true;
                }
            });

            if go_payloads {
                self.active_tab = StudioTab::Payloads;
            }
            if go_usb {
                self.open_usb_tab();
            }

            ui.add_space(8.0);
            let rows = [
                ("DISM", self.tools.dism.display().to_string()),
                (
                    "oscdimg.exe",
                    self.tools
                        .oscdimg
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| {
                            tr(
                                lang,
                                "Não encontrado (instale o Windows ADK ou coloque oscdimg.exe no Work Root)",
                                "Not found (install Windows ADK or place oscdimg.exe in work_root)",
                            )
                            .to_string()
                        }),
                ),
                (
                    "wimlib-imagex",
                    self.tools
                        .wimlib
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| {
                            tr(
                                lang,
                                "Não encontrado (disponível via catálogo Apps & Payloads)",
                                "Not found (available via Apps & Payloads catalog)",
                            )
                            .to_string()
                        }),
                ),
                (
                    "ViVeTool",
                    self.tools
                        .vivetool
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| {
                            tr(
                                lang,
                                "Não encontrado em ProgramData\\DarkSkull\\Tools\\ViVeTool",
                                "Not found under ProgramData\\DarkSkull\\Tools\\ViVeTool",
                            )
                            .to_string()
                        }),
                ),
                (
                    "Rufus",
                    self.tools
                        .rufus
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| {
                            tr(
                                lang,
                                "Auto-download oficial disponível na aba Pendrive / Rufus USB (~1.9 MB)",
                                "Official auto-download ready in the USB Drive / Rufus tab (~1.9 MB)",
                            )
                            .to_string()
                        }),
                ),
            ];
            for (name, path) in rows {
                theme::labeled_control_row(ui, name, 118.0, |ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new(path)
                                .size(11.5)
                                .monospace()
                                .color(palette::TEXT_MUTED),
                        )
                        .wrap(),
                    );
                });
            }
        });

        if let Some(summary) = &self.last_summary {
            ui.add_space(12.0);
            self.render_job_summary_banner(ui, summary);
        }
    }

    fn render_rufus_capacity_meter(&self, ui: &mut Ui) {
        let target_bytes = iso_file_size(&self.cfg.target_iso);
        let base_bytes = iso_file_size(&self.cfg.source_iso);

        let (display_bytes, is_target) = match target_bytes {
            Some(b) => (Some(b), true),
            None => (base_bytes, false),
        };

        theme::full_width_card(
            ui,
            Frame::new()
                .fill(palette::BG_INPUT)
                .stroke(Stroke::new(1.0, palette::BORDER_SUBTLE))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(Margin::same(12)),
            |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(if is_target {
                            self.t("Target ISO (Rufus 8 GB USB)", "Target ISO (Rufus 8 GB USB)")
                        } else {
                            self.t(
                                "Target ISO ainda não gerada — mostrando Base ISO",
                                "Target ISO not built yet — showing Base ISO",
                            )
                        })
                        .size(12.5)
                        .color(palette::TEXT_PRIMARY)
                        .strong(),
                    );

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let ceiling = format_bytes(RUFUS_8GB_LIMIT_BYTES);
                        if let Some(bytes) = display_bytes {
                            let pct = (bytes as f64 / RUFUS_8GB_LIMIT_BYTES as f64) * 100.0;
                            let diff_mib = (RUFUS_8GB_LIMIT_BYTES as i64 - bytes as i64) as f64
                                / (1024.0 * 1024.0);
                            let (col, headroom) = if bytes >= RUFUS_8GB_LIMIT_BYTES {
                                (
                                    palette::DANGER_BRIGHT,
                                    format!(
                                        "{} ({:.1} MiB)",
                                        self.t("EXCEDIDO em", "EXCEEDED by"),
                                        -diff_mib
                                    ),
                                )
                            } else if bytes >= RUFUS_WARN_THRESHOLD_BYTES {
                                (
                                    palette::WARNING,
                                    format!(
                                        "+{:.1} MiB {}",
                                        diff_mib,
                                        self.t("livres", "headroom")
                                    ),
                                )
                            } else {
                                (
                                    palette::SUCCESS,
                                    format!(
                                        "+{:.1} MiB {}",
                                        diff_mib,
                                        self.t("livres", "headroom")
                                    ),
                                )
                            };
                            theme::status_pill(
                                ui,
                                &format!(
                                    "{} / {} ({:.1}%) • {}",
                                    format_bytes(bytes),
                                    ceiling,
                                    pct,
                                    headroom
                                ),
                                col,
                            );
                        } else {
                            theme::status_pill(
                                ui,
                                &format!("{} < {ceiling}", self.t("Limite", "Ceiling")),
                                palette::TEXT_MUTED,
                            );
                        }
                    });
                });

                ui.add_space(6.0);
                let (frac, bar_col, caption) = match display_bytes {
                    Some(b) => {
                        let f = (b as f32 / RUFUS_8GB_LIMIT_BYTES as f32).clamp(0.0, 1.0);
                        let col = if b >= RUFUS_8GB_LIMIT_BYTES {
                            palette::DANGER_BRIGHT
                        } else if b >= RUFUS_WARN_THRESHOLD_BYTES {
                            palette::WARNING
                        } else {
                            palette::SUCCESS
                        };
                        (
                            f,
                            col,
                            format!(
                                "{} / {}",
                                format_bytes(b),
                                format_bytes(RUFUS_8GB_LIMIT_BYTES)
                            ),
                        )
                    }
                    None => (
                        0.0,
                        palette::BORDER_STRONG,
                        self.t("Aguardando ISO...", "Waiting for ISO...").to_string(),
                    ),
                };
                theme::progress_bar(ui, frac, bar_col, Some(&caption));
            },
        );
    }

    // -------------------------------------------------------------------------
    // Tab 2: Pendrive USB (1-Click Auto-Setup, Root/Ventoy, Sync $OEM$, Rufus)
    // -------------------------------------------------------------------------
    fn render_usb_rufus_tab(&mut self, ui: &mut Ui) {
        if !self.usb_scanned_once && self.usb_scan_rx.is_none() {
            self.trigger_usb_scan();
        }

        // Auto-select the first safe >= 8 GB USB drive automatically if none is selected
        if self.selected_usb_disk.is_none() {
            self.selected_usb_disk = self
                .usb_drives
                .iter()
                .find(|d| {
                    d.bus_type.eq_ignore_ascii_case("USB")
                        && !d.is_system
                        && !d.is_boot
                        && d.meets_8gb_min
                })
                .or_else(|| {
                    self.usb_drives.iter().find(|d| {
                        d.bus_type.eq_ignore_ascii_case("USB") && !d.is_system && !d.is_boot
                    })
                })
                .map(|d| d.disk_number);
        }

        let busy = self.active_job.is_some();
        let scanning = self.usb_scan_rx.is_some();
        let lang = self.lang();
        let browse_lbl = tr(lang, "Selecionar", "Browse");

        // Card 1 (Hero Wine-Glow): 1-Click Auto-Configure USB / Copy to Root / Sync $OEM$
        theme::full_width_card(ui, theme::hero_card_frame(), |ui| {
            theme::section_header(
                ui,
                tr(
                    lang,
                    "1. Auto-Configurar Pendrive USB (1 Clique)",
                    "1. Auto-Configure USB Drive (1 Click)",
                ),
                Some(tr(
                    lang,
                    "Formate e grave bootável UEFI automaticamente, coloque a ISO no root (Ventoy) ou atualize apenas os scripts DarkSkull (~5s).",
                    "Auto-format & flash bootable UEFI, copy ISO to USB root (Ventoy), or update DarkSkull scripts directly (~5s).",
                )),
            );

            // Top Row: ISO path picker + Fits8GbUsbRufus pill + Refresh USB button
            if pick_path_row(
                ui,
                tr(lang, "ISO Alvo", "Target ISO"),
                92.0,
                &mut self.usb_iso_path_buf,
                PathPickKind::Iso,
                browse_lbl,
            ) {
                self.usb_iso_manual_override =
                    self.usb_iso_path_buf.trim() != self.target_iso_buf.trim();
            }

            let iso_path_clean = PathBuf::from(self.usb_iso_path_buf.trim());
            let iso_bytes = iso_file_size(&iso_path_clean);
            let iso_exists = iso_bytes.is_some();

            ui.add_space(6.0);
            let mut refresh_clicked = false;
            let mut reset_target_iso = false;

            let safe_count = self
                .usb_drives
                .iter()
                .filter(|d| {
                    d.bus_type.eq_ignore_ascii_case("USB")
                        && !d.is_system
                        && !d.is_boot
                        && d.meets_8gb_min
                })
                .count();

            ui.horizontal_wrapped(|ui| {
                match iso_bytes {
                    Some(bytes) => {
                        let fits = bytes < RUFUS_8GB_LIMIT_BYTES;
                        theme::status_pill(
                            ui,
                            &format!(
                                "Fits8GbUsbRufus: {} ({})",
                                if fits { "OK < 7.30 GiB" } else { ">= 7.30 GiB" },
                                format_bytes(bytes)
                            ),
                            if fits {
                                palette::SUCCESS
                            } else {
                                palette::DANGER_BRIGHT
                            },
                        );
                    }
                    None => {
                        theme::status_pill(
                            ui,
                            tr(
                                lang,
                                "ISO não encontrada — gere via Fast Patch ou selecione outro arquivo",
                                "ISO not found — run Fast Patch or browse another .iso file",
                            ),
                            palette::WARNING,
                        );
                    }
                }

                if self.usb_iso_manual_override
                    && theme::secondary_button(
                        ui,
                        tr(lang, "Usar Target ISO", "Use Target ISO"),
                    )
                    .clicked()
                {
                    reset_target_iso = true;
                }

                if scanning {
                    theme::status_pill(
                        ui,
                        tr(lang, "Consultando USB…", "Scanning USB…"),
                        palette::ACCENT_VIOLET,
                    );
                } else {
                    theme::status_pill(
                        ui,
                        &format!(
                            "{} {} • {} {}",
                            self.usb_drives.len(),
                            tr(lang, "detectado(s)", "detected"),
                            safe_count,
                            tr(lang, "pronto(s) >= 8 GB", "ready >= 8 GB")
                        ),
                        if safe_count > 0 {
                            palette::SUCCESS
                        } else {
                            palette::TEXT_MUTED
                        },
                    );
                }

                ui.add_enabled_ui(!scanning, |ui| {
                    let btn_lbl = if scanning {
                        tr(lang, "Escaneando…", "Scanning…")
                    } else {
                        tr(lang, "Atualizar Pendrives", "Refresh USB Drives")
                    };
                    if theme::secondary_button(ui, btn_lbl).clicked() {
                        refresh_clicked = true;
                    }
                });
            });

            if reset_target_iso {
                self.usb_iso_manual_override = false;
                self.usb_iso_path_buf = self.target_iso_buf.trim().to_string();
            }
            if refresh_clicked {
                self.trigger_usb_scan();
            }

            if let Some(err) = &self.usb_scan_error {
                ui.add_space(6.0);
                theme::full_width_card(
                    ui,
                    Frame::new()
                        .fill(Color32::from_rgba_unmultiplied(220, 30, 75, 22))
                        .stroke(Stroke::new(1.0, palette::DANGER_BRIGHT))
                        .corner_radius(CornerRadius::same(6))
                        .inner_margin(Margin::same(10)),
                    |ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new(err).size(12.0).color(palette::DANGER_BRIGHT),
                            )
                            .wrap(),
                        );
                    },
                );
            }

            // Live USB Pendrives List
            ui.add_space(8.0);
            if self.usb_drives.is_empty() {
                if !scanning {
                    theme::full_width_card(
                        ui,
                        Frame::new()
                            .fill(palette::BG_INPUT)
                            .stroke(Stroke::new(1.0, palette::BORDER_SUBTLE))
                            .corner_radius(CornerRadius::same(8))
                            .inner_margin(Margin::same(14)),
                        |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(tr(
                                        lang,
                                        "Nenhum pendrive USB detectado. Conecte um pendrive (>= 8 GB recomendado) e clique em \"Atualizar Pendrives\".",
                                        "No USB drive detected. Plug in a USB flash drive (>= 8 GB recommended) and click \"Refresh USB Drives\".",
                                    ))
                                    .size(12.5)
                                    .color(palette::TEXT_SECONDARY),
                                )
                                .wrap(),
                            );
                        },
                    );
                }
            } else {
                let mut picked_disk = None;
                let drives_snapshot = self.usb_drives.clone();
                for drive in &drives_snapshot {
                    if let Some(num) = self.render_usb_drive_row(ui, drive) {
                        picked_disk = Some(num);
                    }
                    ui.add_space(6.0);
                }
                if let Some(num) = picked_disk {
                    self.selected_usb_disk = Some(num);
                }
            }

            // Selected USB Drive + 3 Big 1-Click Action Buttons
            let selected_drive = self
                .usb_drives
                .iter()
                .find(|d| {
                    Some(d.disk_number) == self.selected_usb_disk
                        && d.bus_type.eq_ignore_ascii_case("USB")
                        && !d.is_system
                        && !d.is_boot
                })
                .cloned();
            let primary_letter = selected_drive.as_ref().and_then(primary_usb_drive_letter);
            let letter_tag = primary_letter
                .map(|c| format!(r"{c}:\"))
                .unwrap_or_else(|| tr(lang, "Sem letra", "No letter").to_string());

            ui.add_space(4.0);
            if selected_drive.as_ref().is_some_and(|d| d.is_ventoy) {
                let ventoy_msg = if primary_letter.is_some() {
                    format!(
                        "{} \"{}\" ({letter_tag}) {}",
                        tr(lang, "Recomendado: clique em", "Recommended: click"),
                        tr(lang, "Colocar ISO no Root", "Copy ISO to Root"),
                        tr(
                            lang,
                            "para copiar apenas a ISO sem apagar seu Ventoy.",
                            "to copy only the ISO without erasing your Ventoy drive.",
                        ),
                    )
                } else {
                    tr(
                        lang,
                        "Ventoy detectado, mas sem letra de unidade montada. Monte/atribua uma letra no Windows e clique em \"Atualizar Pendrives\" (ou use Auto-Configurar para formatar).",
                        "Ventoy detected without a mounted drive letter. Assign a letter in Windows and click \"Refresh USB Drives\" (or use Auto-Configure to reformat).",
                    )
                    .to_string()
                };
                theme::full_width_card(
                    ui,
                    Frame::new()
                        .fill(Color32::from_rgba_unmultiplied(139, 92, 246, 26))
                        .stroke(Stroke::new(1.0, palette::ACCENT_VIOLET))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::symmetric(12, 9)),
                    |ui| {
                        ui.horizontal_top(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            theme::status_pill(
                                ui,
                                tr(lang, "Ventoy Detectado!", "Ventoy Detected!"),
                                palette::ACCENT_VIOLET,
                            );
                            ui.vertical(|ui| {
                                ui.set_min_width(ui.available_width().max(0.0));
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(ventoy_msg)
                                            .size(12.0)
                                            .color(palette::TEXT_PRIMARY)
                                            .strong(),
                                    )
                                    .wrap(),
                                );
                            });
                        });
                    },
                );
                ui.add_space(8.0);
            }

            theme::full_width_card(
                ui,
                Frame::new()
                    .fill(palette::BG_INPUT)
                    .stroke(Stroke::new(1.0, palette::BORDER_STRONG))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::same(14)),
                |ui| {
                    if let Some(d) = &selected_drive {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new(tr(
                                    lang,
                                    "Pendrive Selecionado:",
                                    "Selected USB Drive:",
                                ))
                                .size(12.5)
                                .color(palette::TEXT_SECONDARY)
                                .strong(),
                            );
                            ui.label(
                                RichText::new(format!(
                                    "Disk #{} — {} ({}) • {}",
                                    d.disk_number,
                                    d.friendly_name,
                                    letter_tag,
                                    format_bytes(d.size_bytes)
                                ))
                                .size(12.5)
                                .color(palette::TEXT_PRIMARY)
                                .strong(),
                            );
                        });
                    } else {
                        ui.label(
                            RichText::new(tr(
                                lang,
                                "Selecione ou conecte um pendrive USB seguro (>= 8 GB) acima para habilitar os botões de 1 clique.",
                                "Select or connect a safe USB drive (>= 8 GB) above to enable the 1-click actions.",
                            ))
                            .size(12.5)
                            .color(palette::WARNING),
                        );
                    }

                    ui.add_space(8.0);
                    let (can_auto_flash, can_root_copy, can_root_sync) =
                        usb_action_availability(
                            busy,
                            iso_bytes,
                            selected_drive.as_ref(),
                            primary_letter,
                        );

                    let mut open_auto_modal = false;
                    let mut start_root_copy = false;
                    let mut start_root_sync = false;

                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = vec2(10.0, 8.0);

                        let auto_resp = theme::accent_button_enabled(
                            ui,
                            can_auto_flash,
                            tr(
                                lang,
                                "Auto-Configurar Pendrive (UEFI Bootável)",
                                "Auto-Configure USB Drive (UEFI Bootable)",
                            ),
                        );
                        if auto_resp.clicked() && can_auto_flash {
                            open_auto_modal = true;
                        }
                        if !can_auto_flash {
                            let auto_hint = if busy {
                                tr(
                                    lang,
                                    "Aguarde o job em andamento terminar ou cancele-o.",
                                    "Wait for the active job to finish or cancel it.",
                                )
                            } else if !iso_exists {
                                tr(
                                    lang,
                                    "Selecione uma ISO válida antes de configurar o pendrive.",
                                    "Select a valid ISO file before configuring the USB drive.",
                                )
                            } else if selected_drive.as_ref().is_some_and(|d| d.meets_8gb_min) {
                                tr(
                                    lang,
                                    "O pendrive selecionado não possui espaço para ISO + 256 MiB de boot FAT32.",
                                    "Selected USB drive is smaller than ISO + 256 MiB FAT32 boot margin.",
                                )
                            } else {
                                tr(
                                    lang,
                                    "Requer uma ISO válida e um pendrive USB >= 8 GB selecionado.",
                                    "Requires a valid ISO file and a selected >= 8 GB USB drive.",
                                )
                            };
                            auto_resp.on_hover_text(auto_hint);
                        }

                        let root_lbl = format!(
                            "{} ({letter_tag})",
                            tr(lang, "Colocar ISO no Root", "Copy ISO to Root")
                        );
                        let root_resp = theme::violet_button_enabled(ui, can_root_copy, &root_lbl);
                        if root_resp.clicked() && can_root_copy {
                            start_root_copy = true;
                        }
                        if !can_root_copy {
                            root_resp.on_hover_text(tr(
                                lang,
                                "Requer uma ISO válida e um pendrive USB com letra de unidade montada (ex: E:\\).",
                                "Requires a valid ISO file and a USB drive with a mounted letter (e.g. E:\\).",
                            ));
                        }

                        let sync_lbl = format!(
                            "{} ({letter_tag}) (~5s)",
                            tr(
                                lang,
                                "Atualizar Scripts/$OEM$ no Root",
                                "Update Scripts/$OEM$ on Root",
                            )
                        );
                        let sync_resp = theme::outlined_button_enabled(ui, can_root_sync, &sync_lbl);
                        if sync_resp.clicked() && can_root_sync {
                            start_root_sync = true;
                        }
                        if !can_root_sync {
                            sync_resp.on_hover_text(tr(
                                lang,
                                "Requer um pendrive USB com letra de unidade montada (ex: E:\\).",
                                "Requires a USB drive with a mounted drive letter (e.g. E:\\).",
                            ));
                        }
                    });

                    if selected_drive.is_some() && primary_letter.is_none() {
                        ui.add_space(6.0);
                        ui.add(
                            egui::Label::new(
                                RichText::new(tr(
                                    lang,
                                    "Pendrive sem letra montada (RAW / não formatado): 'Colocar ISO no Root' e 'Atualizar Scripts/$OEM$' ficam desabilitados; use 'Auto-Configurar Pendrive' para criar partições e formatar do zero.",
                                    "USB drive has no mounted drive letter (RAW / unformatted): 'Copy ISO to Root' and 'Update Scripts/$OEM$' are disabled; use 'Auto-Configure USB Drive' to partition and format from scratch.",
                                ))
                                .size(11.5)
                                .color(palette::WARNING),
                            )
                            .wrap(),
                        );
                    }

                    if open_auto_modal {
                        self.confirm_usb_auto_flash = selected_drive.clone();
                    }
                    if start_root_copy {
                        if let Some(letter) = primary_letter {
                            self.start_job(
                                StudioJob::CopyIsoToUsbRoot {
                                    iso_path: iso_path_clean.clone(),
                                    drive_letter: letter,
                                },
                                true,
                            );
                        }
                    }
                    if start_root_sync {
                        if let Some(letter) = primary_letter {
                            self.start_job(
                                StudioJob::SyncDarkSkullToUsbRoot {
                                    drive_letter: letter,
                                },
                                false,
                            );
                        }
                    }

                    ui.add_space(10.0);
                    let captions = [
                        (
                            tr(lang, "UEFI Auto", "UEFI Auto"),
                            palette::ACCENT_WINE_SOFT,
                            tr(
                                lang,
                                "Formata o pendrive (GPT: 1 GB FAT32 EFI + NTFS) e grava a ISO bootável automaticamente. Pede confirmação segura antes de apagar.",
                                "Formats the USB drive (GPT: 1 GB FAT32 EFI + NTFS) and writes the bootable ISO automatically. Shows a safe confirmation dialog first.",
                            ),
                        ),
                        (
                            tr(lang, "Root / Ventoy", "Root / Ventoy"),
                            palette::ACCENT_VIOLET,
                            tr(
                                lang,
                                "Copia apenas o arquivo .iso para a raiz do pendrive selecionado sem apagar outros arquivos (ideal para Ventoy).",
                                "Copies only the .iso file to the selected drive root without erasing existing files (ideal for Ventoy).",
                            ),
                        ),
                        (
                            tr(lang, "Scripts ~5s", "Scripts ~5s"),
                            palette::SUCCESS,
                            tr(
                                lang,
                                "Atualiza Autounattend.xml, ei.cfg, SetupComplete.cmd, Fix-VMwareNat.ps1 e Tools\\ direto num pendrive já gravado (~5s).",
                                "Updates Autounattend.xml, ei.cfg, SetupComplete.cmd, Fix-VMwareNat.ps1 and Tools\\ directly on an existing Windows USB (~5s).",
                            ),
                        ),
                    ];
                    for (badge, col, desc) in captions {
                        ui.horizontal_top(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            theme::status_pill(ui, badge, col);
                            ui.vertical(|ui| {
                                ui.set_min_width(ui.available_width().max(0.0));
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(desc)
                                            .size(11.5)
                                            .color(palette::TEXT_SECONDARY),
                                    )
                                    .wrap(),
                                );
                            });
                        });
                        ui.add_space(2.0);
                    }
                },
            );
        });

        ui.add_space(12.0);

        // Card 2: Optional Official Automatic Rufus (UEFI + Legacy BIOS MBR)
        theme::full_width_card(ui, theme::card_frame(), |ui| {
            let rufus_ready = self.tools.rufus.as_ref().is_some_and(|p| p.is_file());
            let iso_path_clean = PathBuf::from(self.usb_iso_path_buf.trim());
            let iso_exists = iso_file_size(&iso_path_clean).is_some();

            theme::section_header(
                ui,
                tr(
                    lang,
                    "2. Rufus Oficial Automático (Opcional — UEFI + BIOS Legacy)",
                    "2. Official Automatic Rufus (Optional — UEFI + Legacy BIOS)",
                ),
                Some(tr(
                    lang,
                    "Baixa o Rufus Portable oficial assinado (GitHub pbatard/rufus) se ausente e abre com a ISO carregada. Recomendado para BIOS antiga (MBR).",
                    "Downloads signed official Rufus Portable (GitHub pbatard/rufus) if missing and opens it with your ISO pre-selected. Useful for Legacy BIOS (MBR).",
                )),
            );

            ui.horizontal_wrapped(|ui| {
                if rufus_ready {
                    theme::status_pill(
                        ui,
                        tr(lang, "Rufus Portable Pronto", "Rufus Portable Ready"),
                        palette::SUCCESS,
                    );
                } else {
                    theme::status_pill(
                        ui,
                        tr(
                            lang,
                            "Auto-Download Oficial (~1.9 MB)",
                            "Official Auto-Download (~1.9 MB)",
                        ),
                        palette::ACCENT_VIOLET,
                    );
                }

                if let Some(rufus_path) = &self.tools.rufus {
                    if rufus_path.is_file() {
                        ui.add(
                            egui::Label::new(
                                RichText::new(rufus_path.display().to_string())
                                    .size(11.5)
                                    .monospace()
                                    .color(palette::TEXT_MUTED),
                            )
                            .wrap(),
                        );
                    }
                }
            });

            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                ui.add_enabled_ui(!busy && iso_exists, |ui| {
                    if theme::violet_button(
                        ui,
                        tr(
                            lang,
                            "Baixar & Abrir Rufus com esta ISO",
                            "Download & Launch Rufus with ISO",
                        ),
                    )
                    .clicked()
                    {
                        self.start_job(
                            StudioJob::LaunchRufusWithIso {
                                iso_path: iso_path_clean.clone(),
                            },
                            false,
                        );
                    }
                });

                if theme::secondary_button(
                    ui,
                    tr(lang, "Copiar Caminho da ISO", "Copy ISO Path"),
                )
                .clicked()
                {
                    let copied = self.usb_iso_path_buf.trim().to_string();
                    ui.ctx().copy_text(copied.clone());
                    self.status_banner = Some((
                        true,
                        format!(
                            "{}: {copied}",
                            tr(
                                lang,
                                "Caminho da ISO copiado para a área de transferência",
                                "Copied ISO path to clipboard",
                            )
                        ),
                    ));
                }

                ui.add_enabled_ui(!busy, |ui| {
                    if theme::secondary_button(
                        ui,
                        tr(lang, "Atualizar Rufus Portable", "Update Rufus Portable"),
                    )
                    .clicked()
                    {
                        self.start_job(
                            StudioJob::DownloadCatalogAsset {
                                asset_id: "rufus_portable".to_string(),
                            },
                            false,
                        );
                    }
                });
            });

            ui.add_space(10.0);
            theme::full_width_card(
                ui,
                Frame::new()
                    .fill(palette::BG_INPUT)
                    .stroke(Stroke::new(1.0, palette::BORDER_SUBTLE))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::same(14)),
                |ui| {
                    ui.label(
                        RichText::new(tr(
                            lang,
                            "Guia Rápido do Rufus (3 Passos sem Erro)",
                            "Rufus Quick Guide (3 Zero-Guesswork Steps)",
                        ))
                        .size(13.5)
                        .color(palette::ACCENT_WINE_SOFT)
                        .strong(),
                    );
                    ui.add_space(8.0);

                    theme::step_badge(
                        ui,
                        "1",
                        tr(lang, "Passo 1 — Dispositivo & ISO", "Step 1 — Device & ISO"),
                        tr(
                            lang,
                            "A ISO Dark Skull já abre selecionada no Rufus (ou clique em SELECIONAR e pressione Ctrl+V). Selecione seu pendrive >= 8 GB em Dispositivo.",
                            "The Dark Skull ISO opens pre-selected in Rufus (or click SELECT and press Ctrl+V). Choose your >= 8 GB USB drive under Device.",
                        ),
                    );
                    ui.add_space(8.0);

                    theme::step_badge(
                        ui,
                        "2",
                        tr(
                            lang,
                            "Passo 2 — GPT + NTFS (Obrigatório)",
                            "Step 2 — GPT + NTFS (Required)",
                        ),
                        tr(
                            lang,
                            "Mantenha Esquema de partição: GPT (PCs UEFI modernos) ou MBR (BIOS antiga) e Sistema de arquivos: NTFS (o install.esd tem > 4 GB FAT32; o Rufus ativa UEFI:NTFS automaticamente).",
                            "Keep Partition scheme: GPT (modern UEFI PCs) or MBR (legacy BIOS) and File system: NTFS (install.esd exceeds 4 GB FAT32; Rufus enables UEFI:NTFS automatically).",
                        ),
                    );
                    ui.add_space(8.0);

                    theme::step_badge(
                        ui,
                        "3",
                        tr(
                            lang,
                            "Passo 3 — Iniciar sem Conflito",
                            "Step 3 — Start Without Conflict",
                        ),
                        tr(
                            lang,
                            "Clique em INICIAR. Quando abrir a janela \"Experiência de usuário do Windows\" do Rufus, DESMARQUE TODAS AS CAIXAS (a Dark Skull v3.4 já possui Autounattend.xml próprio com BypassNRO, Menu Clássico e OOBE otimizado).",
                            "Click START. When Rufus opens the \"Windows User Experience\" dialog, UNCHECK ALL BOXES (Dark Skull v3.4 already ships its own Autounattend.xml with BypassNRO, Classic Menu and tuned OOBE).",
                        ),
                    );
                },
            );
        });
    }

    fn render_usb_drive_row(&self, ui: &mut Ui, drive: &UsbDriveInfo) -> Option<u32> {
        let lang = self.lang();
        let is_locked =
            drive.is_system || drive.is_boot || !drive.bus_type.eq_ignore_ascii_case("USB");
        let is_selected = self.selected_usb_disk == Some(drive.disk_number);

        let row_bg = if is_selected {
            palette::BG_SELECTED
        } else {
            palette::BG_ELEVATED
        };
        let row_border = if is_selected {
            palette::ACCENT_WINE_BRIGHT
        } else if is_locked {
            palette::BORDER_SUBTLE
        } else if drive.is_ventoy {
            palette::ACCENT_VIOLET
        } else {
            palette::BORDER_STRONG
        };

        let letters_display = format_usb_drive_letters(drive, lang);
        let mut clicked = false;

        let resp = Frame::new()
            .fill(row_bg)
            .stroke(Stroke::new(1.0, row_border))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::symmetric(12, 9))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width().max(0.0));
                let row_w = ui.available_width();

                let draw_pills = |ui: &mut Ui| {
                    if is_locked {
                        theme::status_pill(
                            ui,
                            tr(lang, "SISTEMA (BLOQUEADO)", "SYSTEM (LOCKED)"),
                            palette::DANGER_BRIGHT,
                        );
                    } else if drive.meets_8gb_min {
                        theme::status_pill(ui, "OK >= 8 GB", palette::SUCCESS);
                    } else {
                        theme::status_pill(ui, "< 8 GB", palette::DANGER_BRIGHT);
                    }

                    theme::status_pill(
                        ui,
                        &format_bytes(drive.size_bytes),
                        Color32::from_rgb(132, 180, 255),
                    );

                    if drive.is_ventoy {
                        theme::status_pill(ui, "Ventoy", palette::ACCENT_VIOLET);
                    }
                };

                let draw_info = |ui: &mut Ui| {
                    ui.add_enabled_ui(!is_locked, |ui| {
                        if ui.radio(is_selected, "").clicked() && !is_locked {
                            clicked = true;
                        }
                    });
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!(
                                    "Disk #{} — {}",
                                    drive.disk_number, drive.friendly_name
                                ))
                                .size(13.0)
                                .color(if is_locked {
                                    palette::TEXT_MUTED
                                } else {
                                    palette::TEXT_PRIMARY
                                })
                                .strong(),
                            )
                            .wrap(),
                        );
                        let labels_suffix = if drive.volume_labels.is_empty() {
                            String::new()
                        } else {
                            format!(
                                "  •  {}: {}",
                                tr(lang, "Rótulos", "Labels"),
                                drive.volume_labels.join(", ")
                            )
                        };
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!(
                                    "{}: {}  •  {}: {}  •  {}: {}{}",
                                    tr(lang, "Unidade", "Drive"),
                                    letters_display,
                                    tr(lang, "Barramento", "Bus"),
                                    drive.bus_type,
                                    tr(lang, "Tabela", "Partition"),
                                    drive.partition_style,
                                    labels_suffix,
                                ))
                                .size(11.5)
                                .monospace()
                                .color(palette::TEXT_SECONDARY),
                            )
                            .wrap(),
                        );
                    });
                };

                if row_w >= 610.0 {
                    let pills_reserve = if drive.is_ventoy { 295.0 } else { 225.0 };
                    let left_w = (row_w - pills_reserve - 8.0).max(200.0);
                    ui.horizontal(|ui| {
                        ui.allocate_ui_with_layout(
                            vec2(left_w, 0.0),
                            Layout::left_to_right(Align::Center),
                            draw_info,
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), draw_pills);
                    });
                } else {
                    ui.horizontal(draw_info);
                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        draw_pills(ui);
                    });
                }
            })
            .response;

        if !is_locked
            && resp
                .interact(egui::Sense::click())
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked()
        {
            clicked = true;
        }

        clicked.then_some(drive.disk_number)
    }

    fn render_usb_auto_flash_modal(&mut self, ctx: &egui::Context) {
        let Some(drive) = self.confirm_usb_auto_flash.clone() else {
            return;
        };

        let lang = self.lang();
        let iso_path = PathBuf::from(self.usb_iso_path_buf.trim());
        let iso_name = iso_path
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("DarkSkull-Win11.iso");
        let iso_size_str = iso_file_size(&iso_path)
            .map(format_bytes)
            .unwrap_or_else(|| tr(lang, "N/D", "N/A").to_string());
        let letters_str = format_usb_drive_letters(&drive, lang);
        let modal_w = 500.0_f32.min((ctx.screen_rect().width() - 40.0).max(320.0));

        let mut close_modal = false;
        let mut confirm_flash = false;

        let modal_resp = egui::Modal::new(egui::Id::new("usb_auto_flash_confirm_modal"))
            .backdrop_color(Color32::from_rgba_unmultiplied(5, 5, 10, 192))
            .frame(
                Frame::new()
                    .fill(palette::BG_SURFACE)
                    .stroke(Stroke::new(1.5, palette::BORDER_WINE_GLOW))
                    .corner_radius(CornerRadius::same(10))
                    .inner_margin(Margin::same(18)),
            )
            .show(ctx, |ui| {
                ui.set_width(modal_w);

                ui.horizontal_wrapped(|ui| {
                    theme::status_pill(
                        ui,
                        tr(lang, "CONFIRMAÇÃO SEGURA", "SAFETY CONFIRMATION"),
                        palette::DANGER_BRIGHT,
                    );
                    ui.label(
                        RichText::new(tr(
                            lang,
                            "Confirmar Auto-Configuração do Pendrive",
                            "Confirm USB Drive Auto-Configuration",
                        ))
                        .size(16.0)
                        .color(palette::TEXT_PRIMARY)
                        .strong(),
                    );
                });

                ui.add_space(10.0);
                theme::full_width_card(
                    ui,
                    Frame::new()
                        .fill(Color32::from_rgba_unmultiplied(190, 18, 60, 28))
                        .stroke(Stroke::new(1.0, palette::DANGER_BRIGHT))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::same(12)),
                    |ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new(tr(
                                    lang,
                                    "Todos os dados deste pendrive USB serão apagados permanentemente (formatação automática GPT: 1 GB FAT32 EFI + NTFS).",
                                    "All data on this USB flash drive will be permanently erased (automatic GPT format: 1 GB FAT32 EFI + NTFS).",
                                ))
                                .size(12.5)
                                .color(palette::ACCENT_WINE_SOFT)
                                .strong(),
                            )
                            .wrap(),
                        );
                    },
                );

                ui.add_space(10.0);
                theme::full_width_card(
                    ui,
                    Frame::new()
                        .fill(palette::BG_INPUT)
                        .stroke(Stroke::new(1.0, palette::BORDER_SUBTLE))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::same(12)),
                    |ui| {
                        let lbl_w = 108.0;
                        theme::labeled_control_row(
                            ui,
                            tr(lang, "Disco Alvo", "Target Disk"),
                            lbl_w,
                            |ui| {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(format!(
                                            "Disk #{} — {}",
                                            drive.disk_number, drive.friendly_name
                                        ))
                                        .size(12.5)
                                        .color(palette::TEXT_PRIMARY)
                                        .strong(),
                                    )
                                    .wrap(),
                                );
                            },
                        );
                        theme::labeled_control_row(
                            ui,
                            tr(lang, "Unidade", "Drive Letter"),
                            lbl_w,
                            |ui| {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&letters_str)
                                            .size(12.5)
                                            .monospace()
                                            .color(palette::TEXT_PRIMARY),
                                    )
                                    .wrap(),
                                );
                            },
                        );
                        theme::labeled_control_row(
                            ui,
                            tr(lang, "Tamanho", "Size"),
                            lbl_w,
                            |ui| {
                                ui.label(
                                    RichText::new(format_bytes(drive.size_bytes))
                                        .size(12.5)
                                        .color(palette::SUCCESS)
                                        .strong(),
                                );
                            },
                        );
                        theme::labeled_control_row(ui, "ISO", lbl_w, |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(format!("{iso_name} ({iso_size_str})"))
                                        .size(12.0)
                                        .monospace()
                                        .color(palette::TEXT_SECONDARY),
                                )
                                .wrap(),
                            );
                        });
                    },
                );

                ui.add_space(14.0);
                let can_confirm_modal =
                    self.active_job.is_none() && iso_file_size(&iso_path).is_some();
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.add_enabled_ui(can_confirm_modal, |ui| {
                        if theme::danger_button(
                            ui,
                            tr(
                                lang,
                                "Confirmar e Auto-Configurar Agora",
                                "Confirm & Auto-Configure Now",
                            ),
                        )
                        .clicked()
                        {
                            confirm_flash = true;
                        }
                    });
                    if theme::secondary_button(ui, tr(lang, "Cancelar", "Cancel")).clicked() {
                        close_modal = true;
                    }
                });
            });

        if confirm_flash && self.active_job.is_none() {
            let confirmation = format!("DISK {}", drive.disk_number);
            let disk_number = drive.disk_number;
            self.confirm_usb_auto_flash = None;
            self.start_job(
                StudioJob::FlashUsbDirect {
                    iso_path,
                    disk_number,
                    confirmation,
                },
                true,
            );
        } else if close_modal || modal_resp.should_close() {
            self.confirm_usb_auto_flash = None;
        }
    }

    // -------------------------------------------------------------------------
    // Tab 3: Tweaks & Dark Skull v3.4 (All 27 FeatureToggles)
    // -------------------------------------------------------------------------
    fn render_tweaks_tab(&mut self, ui: &mut Ui) {
        let busy = self.active_job.is_some();

        // Action Bar
        theme::full_width_card(ui, theme::toolbar_frame(), |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.add_enabled_ui(!busy, |ui| {
                    if theme::accent_button(
                        ui,
                        self.t(
                            "Aplicar Toggles & Gerar Scripts no Staging",
                            "Apply Toggles & Regenerate Staging Scripts",
                        ),
                    )
                    .clicked()
                    {
                        self.save_config_now();
                        self.sync_staging_now();
                    }

                    if theme::violet_button(
                        ui,
                        self.t(
                            "Aplicar Diretamente na ISO (~45s)",
                            "Apply directly to ISO (~45s)",
                        ),
                    )
                    .clicked()
                    {
                        self.apply_tweaks_and_fast_patch();
                    }
                });

                if theme::secondary_button(
                    ui,
                    self.t("Restaurar Padrão v3.4", "Reset v3.4 Defaults"),
                )
                .clicked()
                {
                    let threads = self.cfg.features.wimlib_threads;
                    self.cfg.features = Default::default();
                    self.cfg.features.wimlib_threads = threads;
                    self.status_banner = Some((
                        true,
                        self.t(
                            "Todos os 27 toggles restaurados para o padrão Dark Skull v3.4.",
                            "All 27 toggles reset to Dark Skull v3.4 defaults.",
                        )
                        .to_string(),
                    ));
                }
            });
        });

        ui.add_space(12.0);

        let lang = self.lang();
        // Enforce MANTIDOS invariants strictly in UI state
        self.cfg.features.keep_xbox_diagtrack = true;
        self.cfg.features.keep_default_mouse_accel = true;

        let f = &mut self.cfg.features;
        theme::responsive_two_columns(
            ui,
            940.0,
            |left_ui| {
                // Card 1: Boot & Edition
                theme::full_width_card(left_ui, theme::card_frame(), |ui| {
                    theme::section_header(
                        ui,
                        tr(
                            lang,
                            "1. Boot, Edição & Layout $OEM$",
                            "1. Boot, Edition & $OEM$ Layout",
                        ),
                        Some(tr(
                            lang,
                            "Configuração do Autounattend, ei.cfg e redução para Rufus 8 GB.",
                            "Autounattend, ei.cfg channel lock and Rufus 8 GB ISO trimming.",
                        )),
                    );
                    toggle_row(
                        ui,
                        &mut f.oem_pro_ei_cfg,
                        tr(
                            lang,
                            "ei.cfg Pro OEM + Canal Retail/OEM",
                            "ei.cfg Windows 11 Pro OEM lock",
                        ),
                        "oem_pro_ei_cfg",
                    );
                    toggle_row(
                        ui,
                        &mut f.bypass_nro_oobe,
                        tr(
                            lang,
                            "BypassNRO & OOBE offline (conta local sem telemetria)",
                            "BypassNRO & Offline OOBE (local account ready)",
                        ),
                        "bypass_nro_oobe",
                    );
                    toggle_row(
                        ui,
                        &mut f.classic_menu_specialize,
                        tr(
                            lang,
                            "Menu de Contexto Clássico 26H2 (specialize)",
                            "Win11 26H2 Classic Context Menu (specialize)",
                        ),
                        "classic_menu_specialize",
                    );
                    toggle_row(
                        ui,
                        &mut f.trim_iso_bloat_for_8gb,
                        tr(
                            lang,
                            "Remover bloat da mídia ISO (support/upgrade/lang) p/ 8 GB",
                            "Trim ISO media bloat (support/upgrade/extra langs) for 8 GB",
                        ),
                        "trim_iso_bloat_for_8gb",
                    );
                    toggle_row(
                        ui,
                        &mut f.use_oem_fast_patch_layout,
                        tr(
                            lang,
                            "Usar layout $OEM$ Fast Patch (~45s sem remontar ESD)",
                            "Use $OEM$ Fast Patch layout (~45s without remounting ESD)",
                        ),
                        "use_oem_fast_patch_layout",
                    );
                });

                left_ui.add_space(12.0);

                // Card 2: Offline Updates & Essentials
                theme::full_width_card(left_ui, theme::card_frame(), |ui| {
                    theme::section_header(
                        ui,
                        tr(
                            lang,
                            "2. Updates Offline & Essenciais",
                            "2. Offline Updates & Essentials",
                        ),
                        Some(tr(
                            lang,
                            "Integração DISM em Full Build: LCU 26H2, .NET, Defender e WinGet.",
                            "DISM Full Build slipstreaming: LCU 26H2, .NET, Defender and WinGet.",
                        )),
                    );
                    toggle_row(
                        ui,
                        &mut f.slipstream_lcu_26h2,
                        tr(
                            lang,
                            "Integrar LCU 26H2 (Build 26300.10251 .msu)",
                            "Slipstream LCU 26H2 (Build 26300.10251 .msu)",
                        ),
                        "slipstream_lcu_26h2",
                    );
                    toggle_row(
                        ui,
                        &mut f.slipstream_dotnet_cu,
                        tr(
                            lang,
                            "Integrar .NET Cumulative Update (.msu/.cab)",
                            "Slipstream .NET Cumulative Update (.msu/.cab)",
                        ),
                        "slipstream_dotnet_cu",
                    );
                    toggle_row(
                        ui,
                        &mut f.slipstream_defender_kit,
                        tr(
                            lang,
                            "Integrar Microsoft Defender Offline Kit",
                            "Slipstream Microsoft Defender Offline Kit",
                        ),
                        "slipstream_defender_kit",
                    );
                    toggle_row(
                        ui,
                        &mut f.provision_winget_offline,
                        tr(
                            lang,
                            "Provisionar WinGet v1.30.320 Offline (.msixbundle + License)",
                            "Provision WinGet v1.30.320 Offline (.msixbundle + License)",
                        ),
                        "provision_winget_offline",
                    );
                    toggle_row(
                        ui,
                        &mut f.win_sxs_reset_base,
                        tr(
                            lang,
                            "DISM /Cleanup-Image /StartComponentCleanup /ResetBase",
                            "DISM /Cleanup-Image /StartComponentCleanup /ResetBase",
                        ),
                        "win_sxs_reset_base",
                    );
                });
            },
            |right_ui| {
                // Card 3: Pre-OOBE & Preinstalled Apps
                theme::full_width_card(right_ui, theme::card_frame(), |ui| {
                    theme::section_header(
                        ui,
                        tr(
                            lang,
                            "3. Pre-OOBE & Apps Pré-Instalados",
                            "3. Pre-OOBE & Preinstalled Apps",
                        ),
                        Some(tr(
                            lang,
                            "SetupComplete.cmd, ferramentas Dark Skull e correção VMware NAT.",
                            "SetupComplete.cmd installers, Dark Skull tools and VMware NAT fix.",
                        )),
                    );
                    toggle_row(
                        ui,
                        &mut f.pre_oobe_vc_chrome_winrar,
                        tr(
                            lang,
                            "Pre-OOBE: VC++ Runtimes, Chrome Enterprise & WinRAR",
                            "Pre-OOBE: VC++ Runtimes, Chrome Enterprise & WinRAR",
                        ),
                        "pre_oobe_vc_chrome_winrar",
                    );
                    toggle_row(
                        ui,
                        &mut f.pre_oobe_sharex,
                        tr(
                            lang,
                            "Pre-OOBE: ShareX x64 (captura/screenshot)",
                            "Pre-OOBE: ShareX x64 (capture/screenshot)",
                        ),
                        "pre_oobe_sharex",
                    );
                    toggle_row(
                        ui,
                        &mut f.preinstall_ghost_uninstaller,
                        tr(
                            lang,
                            "Pré-instalar Ghost Uninstaller (Obsidian Dark)",
                            "Preinstall Ghost Uninstaller (Obsidian Dark)",
                        ),
                        "preinstall_ghost_uninstaller",
                    );
                    toggle_row(
                        ui,
                        &mut f.preinstall_win_memory_cleaner,
                        tr(
                            lang,
                            "Pré-instalar WinMemoryCleaner",
                            "Preinstall WinMemoryCleaner",
                        ),
                        "preinstall_win_memory_cleaner",
                    );
                    toggle_row(
                        ui,
                        &mut f.chrome_default_browser_pre_oobe,
                        tr(
                            lang,
                            "Chrome como Navegador Padrão no Pre-OOBE (DefaultApps)",
                            "Set Chrome Default Browser Pre-OOBE (DefaultApps)",
                        ),
                        "chrome_default_browser_pre_oobe",
                    );
                    toggle_row(
                        ui,
                        &mut f.vmware_nat_nbns_fix,
                        tr(
                            lang,
                            "VMware NAT / NBNS Fix (Fix-VMwareNat.ps1)",
                            "VMware NAT / NBNS Fix (Fix-VMwareNat.ps1)",
                        ),
                        "vmware_nat_nbns_fix",
                    );
                });

                right_ui.add_space(12.0);

                // Card 4: Shell, Privacy & RTX 4060 Gaming (+ Locked MANTIDOS Safelist)
                theme::full_width_card(right_ui, theme::card_frame(), |ui| {
                    theme::section_header(
                        ui,
                        tr(
                            lang,
                            "4. Shell, Privacidade & RTX 4060 Gaming",
                            "4. Shell, Privacy & RTX 4060 Gaming",
                        ),
                        Some(tr(
                            lang,
                            "Segurança contra UCPD.sys, remoção limpa de Edge/OneDrive e safelist MANTIDOS.",
                            "UCPD.sys-safe tweaks, clean Edge/OneDrive removal and locked MANTIDOS safelist.",
                        )),
                    );

                    // Locked MANTIDOS Safelist Badges
                    theme::full_width_card(
                        ui,
                        Frame::new()
                            .fill(Color32::from_rgba_unmultiplied(16, 185, 129, 18))
                            .stroke(Stroke::new(
                                1.0,
                                Color32::from_rgba_unmultiplied(16, 185, 129, 85),
                            ))
                            .corner_radius(CornerRadius::same(8))
                            .inner_margin(Margin::same(10)),
                        |ui| {
                            ui.horizontal_wrapped(|ui| {
                                theme::status_pill(
                                    ui,
                                    tr(lang, "MANTIDO • BLOQUEADO", "MANTIDO • LOCKED"),
                                    palette::SUCCESS,
                                );
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(tr(
                                            lang,
                                            "Xbox / DiagTrack preservado (keep_xbox_diagtrack = true)",
                                            "Xbox / DiagTrack preserved (keep_xbox_diagtrack = true)",
                                        ))
                                        .size(12.0)
                                        .color(palette::TEXT_PRIMARY),
                                    )
                                    .wrap(),
                                );
                            });
                            ui.add_space(4.0);
                            ui.horizontal_wrapped(|ui| {
                                theme::status_pill(
                                    ui,
                                    tr(lang, "MANTIDO • BLOQUEADO", "MANTIDO • LOCKED"),
                                    palette::SUCCESS,
                                );
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(tr(
                                            lang,
                                            "Aceleração padrão do mouse preservada (keep_default_mouse_accel = true)",
                                            "Default Mouse Accel preserved (keep_default_mouse_accel = true)",
                                        ))
                                        .size(12.0)
                                        .color(palette::TEXT_PRIMARY),
                                    )
                                    .wrap(),
                                );
                            });
                        },
                    );

                    ui.add_space(6.0);

                    toggle_row(
                        ui,
                        &mut f.remove_edge_keep_webview2,
                        tr(
                            lang,
                            "Remover Microsoft Edge mantendo WebView2 Runtime",
                            "Remove Microsoft Edge while keeping WebView2 Runtime",
                        ),
                        "remove_edge_keep_webview2",
                    );
                    toggle_row(
                        ui,
                        &mut f.remove_onedrive_full,
                        tr(
                            lang,
                            "Remover OneDrive completamente (Setup + Run)",
                            "Remove OneDrive completely (Setup + Run)",
                        ),
                        "remove_onedrive_full",
                    );
                    toggle_row(
                        ui,
                        &mut f.debloat_19_appx_caps_feats,
                        tr(
                            lang,
                            "Debloat 19 AppX / Capabilities / Optional Features",
                            "Debloat 19 AppX / Capabilities / Optional Features",
                        ),
                        "debloat_19_appx_caps_feats",
                    );
                    toggle_row(
                        ui,
                        &mut f.winrt_4k_lockscreen_spotlight_off,
                        tr(
                            lang,
                            "Lockscreen WinRT 4K + Windows Spotlight desativado",
                            "WinRT 4K Lockscreen + Windows Spotlight disabled",
                        ),
                        "winrt_4k_lockscreen_spotlight_off",
                    );
                    toggle_row(
                        ui,
                        &mut f.rtx_4060_hags_vrr_windowed,
                        tr(
                            lang,
                            "RTX 4060: HAGS + VRR + Otimizações Modo Janela",
                            "RTX 4060: HAGS + VRR + Windowed Game Optimizations",
                        ),
                        "rtx_4060_hags_vrr_windowed",
                    );
                    toggle_row(
                        ui,
                        &mut f.chrome_slim_policies,
                        tr(
                            lang,
                            "Políticas Chrome Slim (sem AI/Promo/Background)",
                            "Chrome Slim Policies (no AI/Promo/Background)",
                        ),
                        "chrome_slim_policies",
                    );
                    toggle_row(
                        ui,
                        &mut f.anti_bitlocker_no_reserved_storage,
                        tr(
                            lang,
                            "Anti-BitLocker automático + Sem Reserved Storage",
                            "Prevent auto-BitLocker + Disable Reserved Storage",
                        ),
                        "anti_bitlocker_no_reserved_storage",
                    );
                    toggle_row(
                        ui,
                        &mut f.cloudflare_dns_ipv4_ipv6_doh,
                        tr(
                            lang,
                            "Cloudflare DNS IPv4/IPv6 + DoH (1.1.1.1 / 1.0.0.1)",
                            "Cloudflare DNS IPv4/IPv6 + DoH (1.1.1.1 / 1.0.0.1)",
                        ),
                        "cloudflare_dns_ipv4_ipv6_doh",
                    );
                    toggle_row(
                        ui,
                        &mut f.ai_stack_clean_npm_autostart,
                        tr(
                            lang,
                            "AI Stack limpo + npm autostart sem bloat",
                            "Clean AI Stack + npm autostart setup",
                        ),
                        "ai_stack_clean_npm_autostart",
                    );
                });
            },
        );
    }

    // -------------------------------------------------------------------------
    // Tab 4: Apps & Payloads + Official Catalog Downloader
    // -------------------------------------------------------------------------
    fn render_payloads_tab(&mut self, ui: &mut Ui) {
        let busy = self.active_job.is_some();
        let lang = self.lang();
        let mut pending_download: Option<String> = None;

        // Official Catalog Downloader Cards (Responsive 2-column or 1-column)
        theme::full_width_card(ui, theme::card_frame(), |ui| {
            theme::section_header(
                ui,
                tr(
                    lang,
                    "Catálogo Oficial (Download 1-Clique + Verificação SHA-256)",
                    "Official Catalog (1-Click Downloader + SHA-256 Verification)",
                ),
                Some(tr(
                    lang,
                    "Somente fontes oficiais Microsoft e GitHub open-source — sem ativadores ou bypasses.",
                    "Strictly official Microsoft and open-source GitHub releases — zero activation bypasses.",
                )),
            );

            let render_catalog_item = |ui: &mut Ui, asset: &CatalogAsset, cfg: &StudioConfig| -> Option<String> {
                let mut dl = None;
                let staged_size = asset_status(cfg, asset);
                theme::full_width_card(
                    ui,
                    Frame::new()
                        .fill(palette::BG_ELEVATED)
                        .stroke(Stroke::new(1.0, palette::BORDER_SUBTLE))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::same(12)),
                    |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new(asset.name)
                                    .size(13.5)
                                    .color(palette::TEXT_PRIMARY)
                                    .strong(),
                            );
                            match staged_size {
                                Some(bytes) => {
                                    theme::status_pill(
                                        ui,
                                        &format!(
                                            "{} ({})",
                                            tr(lang, "No Staging", "Staged"),
                                            format_bytes(bytes)
                                        ),
                                        palette::SUCCESS,
                                    );
                                }
                                None => {
                                    theme::status_pill(
                                        ui,
                                        tr(lang, "Ausente", "Missing"),
                                        palette::WARNING,
                                    );
                                }
                            }
                        });

                        ui.add_space(4.0);
                        ui.add(
                            egui::Label::new(
                                RichText::new(asset.description)
                                    .size(12.0)
                                    .color(palette::TEXT_SECONDARY),
                            )
                            .wrap(),
                        );
                        ui.add_space(4.0);
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!(
                                    "{} -> {}",
                                    asset.source_label, asset.target_rel_path
                                ))
                                .size(11.0)
                                .monospace()
                                .color(palette::TEXT_MUTED),
                            )
                            .wrap(),
                        );
                        ui.add_space(8.0);

                        ui.add_enabled_ui(!busy, |ui| {
                            let btn_lbl = if staged_size.is_some() {
                                tr(lang, "Atualizar", "Update")
                            } else {
                                tr(lang, "Baixar", "Download")
                            };
                            if theme::accent_button(ui, btn_lbl).clicked() {
                                dl = Some(asset.id.to_string());
                            }
                        });
                    },
                );
                dl
            };

            if ui.available_width() >= 760.0 {
                let assets = &self.catalog_assets;
                for pair in assets.chunks(2) {
                    if let Some(second) = pair.get(1) {
                        ui.columns(2, |cols| {
                            cols[0].set_min_width(cols[0].available_width().max(0.0));
                            cols[1].set_min_width(cols[1].available_width().max(0.0));
                            if let Some(id) = render_catalog_item(&mut cols[0], &pair[0], &self.cfg)
                            {
                                pending_download = Some(id);
                            }
                            if let Some(id) = render_catalog_item(&mut cols[1], second, &self.cfg) {
                                pending_download = Some(id);
                            }
                        });
                    } else if let Some(id) = render_catalog_item(ui, &pair[0], &self.cfg) {
                        pending_download = Some(id);
                    }
                    ui.add_space(8.0);
                }
            } else {
                for asset in &self.catalog_assets {
                    if let Some(id) = render_catalog_item(ui, asset, &self.cfg) {
                        pending_download = Some(id);
                    }
                    ui.add_space(8.0);
                }
            }
        });

        if let Some(asset_id) = pending_download {
            self.start_job(StudioJob::DownloadCatalogAsset { asset_id }, true);
        }

        ui.add_space(12.0);

        // Live payload-manifest.json Table
        theme::full_width_card(ui, theme::card_frame(), |ui| {
            let mut reload_clicked = false;
            ui.horizontal(|ui| {
                let left_w = (ui.available_width() - 250.0).max(200.0);
                ui.allocate_ui_with_layout(
                    vec2(left_w, 0.0),
                    Layout::top_down(Align::LEFT),
                    |ui| {
                        theme::section_header(
                            ui,
                            "payload-manifest.json",
                            Some(self.t(
                                "Instaladores offline verificados para SetupComplete / Pre-OOBE / Post-OOBE.",
                                "Offline installers verified for SetupComplete / Pre-OOBE / Post-OOBE.",
                            )),
                        );
                    },
                );
                ui.with_layout(Layout::right_to_left(Align::TOP), |ui| {
                    if theme::secondary_button(ui, self.t("Recarregar", "Reload")).clicked() {
                        reload_clicked = true;
                    }
                    if let Some(m) = &self.manifest {
                        theme::status_pill(
                            ui,
                            &format!(
                                "{} {} • {}",
                                m.offline_installers.len(),
                                self.t("itens", "items"),
                                format_bytes(m.offline_installers_bytes)
                            ),
                            palette::ACCENT_VIOLET,
                        );
                    }
                });
            });
            if reload_clicked {
                self.refresh_manifest();
            }

            if let Some(err) = &self.manifest_error {
                ui.add(
                    egui::Label::new(RichText::new(err).color(palette::WARNING).size(12.0)).wrap(),
                );
            } else if let Some(manifest) = &self.manifest {
                ui.label(
                    RichText::new(format!(
                        "Schema v{} • {} • {}",
                        manifest.schema_version, manifest.edition, manifest.created_at
                    ))
                    .size(11.5)
                    .color(palette::TEXT_MUTED),
                );
                ui.add_space(8.0);

                ScrollArea::horizontal()
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        egui::Grid::new("payload_manifest_table")
                            .num_columns(7)
                            .striped(true)
                            .spacing([14.0, 6.0])
                            .show(ui, |ui| {
                                let headers = [
                                    self.t("Produto", "Product"),
                                    self.t("Arquivo", "FileName"),
                                    self.t("Fase", "Phase"),
                                    self.t("Perfil", "Profile"),
                                    self.t("Tamanho", "Size"),
                                    self.t("Assinatura", "Signature"),
                                    "SHA-256",
                                ];
                                for h in headers {
                                    ui.label(
                                        RichText::new(h)
                                            .size(11.5)
                                            .color(palette::ACCENT_WINE_SOFT)
                                            .strong(),
                                    );
                                }
                                ui.end_row();

                                for item in &manifest.offline_installers {
                                    ui.label(
                                        RichText::new(&item.product)
                                            .size(12.0)
                                            .color(palette::TEXT_PRIMARY)
                                            .strong(),
                                    );
                                    ui.label(
                                        RichText::new(&item.file_name)
                                            .size(11.5)
                                            .monospace()
                                            .color(palette::TEXT_SECONDARY),
                                    );
                                    ui.label(
                                        RichText::new(&item.phase)
                                            .size(11.5)
                                            .color(palette::TEXT_SECONDARY),
                                    );
                                    ui.label(
                                        RichText::new(&item.profile)
                                            .size(11.5)
                                            .color(palette::TEXT_MUTED),
                                    );
                                    ui.label(
                                        RichText::new(format_bytes(item.bytes))
                                            .size(11.5)
                                            .color(palette::TEXT_PRIMARY),
                                    );

                                    let sig_ok = item.sig_status.eq_ignore_ascii_case("Valid");
                                    theme::status_pill(
                                        ui,
                                        &item.sig_status,
                                        if sig_ok {
                                            palette::SUCCESS
                                        } else {
                                            palette::WARNING
                                        },
                                    );

                                    let sha_prefix: String = item.sha256.chars().take(16).collect();
                                    ui.label(
                                        RichText::new(format!("{sha_prefix}…"))
                                            .size(11.0)
                                            .monospace()
                                            .color(palette::TEXT_MUTED),
                                    )
                                    .on_hover_text(&item.sha256);

                                    ui.end_row();
                                }
                            });
                    });
            }
        });
    }

    // -------------------------------------------------------------------------
    // Tab 5: Updates & WIM/ESD Engine (wimlib + DISM)
    // -------------------------------------------------------------------------
    fn render_wim_engine_tab(&mut self, ui: &mut Ui) {
        let busy = self.active_job.is_some();
        let lang = self.lang();

        // 1. Fast ISO / WIM / ESD Inspector (<1s)
        theme::full_width_card(ui, theme::hero_card_frame(), |ui| {
            theme::section_header(
                ui,
                self.t(
                    "Inspetor Instantâneo de ISO / WIM / ESD (<1s)",
                    "Fast ISO / WIM / ESD Inspector (<1s)",
                ),
                Some(self.t(
                    "Inspecione índices, builds, arquitetura e compressão sem montar o install.wim.",
                    "Inspect image indexes, builds, architecture and compression without mounting install.wim.",
                )),
            );

            let mut inspect_clicked = false;
            ui.horizontal(|ui| {
                let avail_w = ui.available_width();
                let gap = ui.spacing().item_spacing.x;
                let browse_lbl = self.t("Arquivo…", "Browse…");
                let inspecting = self.inspect_rx.is_some();
                let inspect_lbl = if inspecting {
                    self.t("Lendo…", "Reading…")
                } else {
                    self.t("Inspecionar (<1s)", "Inspect (<1s)")
                };
                let browse_galley = ui.painter().layout_no_wrap(
                    browse_lbl.to_owned(),
                    egui::FontId::proportional(12.5),
                    Color32::PLACEHOLDER,
                );
                let inspect_galley = ui.painter().layout_no_wrap(
                    inspect_lbl.to_owned(),
                    egui::FontId::proportional(12.5),
                    Color32::PLACEHOLDER,
                );
                let browse_w = (browse_galley.size().x + 28.0).max(72.0);
                let inspect_w = (inspect_galley.size().x + 28.0).max(96.0);
                let input_outer_w = (avail_w - browse_w - inspect_w - gap * 2.0).max(160.0);
                let input_inner_w = (input_outer_w - 20.0).max(24.0);

                ui.add(
                    TextEdit::singleline(&mut self.inspect_path_buf)
                        .desired_width(input_inner_w)
                        .min_size(vec2(input_outer_w, theme::CONTROL_HEIGHT))
                        .margin(Margin::symmetric(10, 6))
                        .font(egui::TextStyle::Monospace),
                );

                if theme::secondary_button(ui, browse_lbl).clicked() {
                    if let Some(p) = rfd::FileDialog::new()
                        .add_filter("Windows ISO / WIM / ESD", &["iso", "wim", "esd"])
                        .pick_file()
                    {
                        self.inspect_path_buf = p.display().to_string();
                    }
                }

                ui.add_enabled_ui(!inspecting, |ui| {
                    if theme::accent_button(ui, inspect_lbl).clicked() {
                        inspect_clicked = true;
                    }
                });
            });
            if inspect_clicked {
                self.trigger_inspect();
            }

            if let Some(err) = &self.inspect_error {
                ui.add_space(6.0);
                ui.add(
                    egui::Label::new(
                        RichText::new(err)
                            .color(palette::DANGER_BRIGHT)
                            .size(12.0),
                    )
                    .wrap(),
                );
            }

            if let Some(summary) = &self.inspected_wim {
                ui.add_space(8.0);
                ui.horizontal_wrapped(|ui| {
                    theme::status_pill(
                        ui,
                        &format!(
                            "{} {}",
                            self.t("Compressão:", "Compression:"),
                            summary.compression
                        ),
                        palette::ACCENT_VIOLET,
                    );
                    theme::status_pill(
                        ui,
                        &format!(
                            "{} {}",
                            self.t("Arquivo:", "File:"),
                            format_bytes(summary.file_bytes)
                        ),
                        palette::ACCENT_WINE_SOFT,
                    );
                    theme::status_pill(
                        ui,
                        &format!("{} {}", summary.images.len(), self.t("índices", "indexes")),
                        palette::SUCCESS,
                    );
                });

                ui.add_space(8.0);
                ScrollArea::horizontal()
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        egui::Grid::new("wim_images_grid")
                            .num_columns(5)
                            .striped(true)
                            .spacing([14.0, 6.0])
                            .show(ui, |ui| {
                                for h in [
                                    "Index",
                                    self.t("Nome", "Name"),
                                    "Build / Version",
                                    "Arch",
                                    self.t("Tamanho Expandido", "Expanded Size"),
                                ] {
                                    ui.label(
                                        RichText::new(h)
                                            .size(11.5)
                                            .color(palette::ACCENT_WINE_SOFT)
                                            .strong(),
                                    );
                                }
                                ui.end_row();

                                for img in &summary.images {
                                    ui.label(
                                        RichText::new(img.index.to_string())
                                            .strong()
                                            .color(palette::TEXT_PRIMARY),
                                    );
                                    ui.label(RichText::new(&img.name).color(palette::TEXT_PRIMARY))
                                        .on_hover_text(&img.description);
                                    ui.label(
                                        RichText::new(&img.version)
                                            .monospace()
                                            .color(palette::TEXT_SECONDARY),
                                    );
                                    ui.label(
                                        RichText::new(&img.architecture)
                                            .color(palette::TEXT_SECONDARY),
                                    );
                                    ui.label(
                                        RichText::new(format_bytes(img.total_bytes))
                                            .color(palette::TEXT_PRIMARY),
                                    );
                                    ui.end_row();
                                }
                            });
                    });
            }
        });

        ui.add_space(12.0);

        let mut left_job: Option<StudioJob> = None;
        let mut right_job: Option<StudioJob> = None;
        let browse_lbl = tr(lang, "Abrir", "Browse");
        let save_as_lbl = tr(lang, "Salvar como", "Save as");
        let label_w = 104.0;

        theme::responsive_two_columns(
            ui,
            940.0,
            |left_ui| {
                // 2. Instant WIM Inject (~2s, No Mount!)
                theme::full_width_card(left_ui, theme::card_frame(), |ui| {
                    theme::section_header(
                        ui,
                        tr(
                            lang,
                            "Injeção Instantânea no WIM (~2s, Sem Montar!)",
                            "Instant WIM Inject (~2s, No Mount!)",
                        ),
                        Some(tr(
                            lang,
                            "Executa wimlib-imagex update para injetar pastas em segundos.",
                            "Runs wimlib-imagex update to inject folders into a WIM index in seconds.",
                        )),
                    );

                    let _ = pick_path_row(
                        ui,
                        "WIM",
                        label_w,
                        &mut self.inject_wim_path,
                        PathPickKind::WimOrEsd,
                        browse_lbl,
                    );
                    theme::labeled_control_row(ui, "Index", label_w, |ui| {
                        ui.add(egui::DragValue::new(&mut self.inject_index).range(1..=32));
                    });
                    let _ = pick_path_row(
                        ui,
                        tr(lang, "Pasta Origem", "Source Dir"),
                        label_w,
                        &mut self.inject_src_dir,
                        PathPickKind::Folder,
                        browse_lbl,
                    );
                    theme::labeled_control_row(
                        ui,
                        tr(lang, "Destino WIM", "Dest in WIM"),
                        label_w,
                        |ui| {
                            let input_outer_w = ui.available_width().max(160.0);
                            let input_inner_w = (input_outer_w - 20.0).max(24.0);
                            ui.add(
                                TextEdit::singleline(&mut self.inject_dest_in_wim)
                                    .desired_width(input_inner_w)
                                    .min_size(vec2(input_outer_w, theme::CONTROL_HEIGHT))
                                    .margin(Margin::symmetric(10, 6))
                                    .font(egui::TextStyle::Monospace),
                            );
                        },
                    );

                    ui.add_space(8.0);
                    ui.add_enabled_ui(!busy, |ui| {
                        if theme::accent_button(
                            ui,
                            tr(lang, "Injetar Pasta no WIM (~2s)", "Inject Directory (~2s)"),
                        )
                        .clicked()
                        {
                            left_job = Some(StudioJob::WimInjectDir {
                                wim_path: PathBuf::from(self.inject_wim_path.trim()),
                                index: self.inject_index,
                                src_dir: PathBuf::from(self.inject_src_dir.trim()),
                                dest_in_wim: self.inject_dest_in_wim.trim().to_string(),
                            });
                        }
                    });
                });
            },
            |right_ui| {
                // 3. Fast Multi-Threaded ESD Export (wimlib --solid)
                theme::full_width_card(right_ui, theme::card_frame(), |ui| {
                    theme::section_header(
                        ui,
                        tr(
                            lang,
                            "Exportação ESD Multithread (wimlib --solid)",
                            "Fast Multi-Threaded ESD Export (wimlib --solid)",
                        ),
                        Some(tr(
                            lang,
                            "Compressão sólida LZMS acelerada por múltiplas threads (vs DISM 60 min).",
                            "Multi-threaded LZMS solid compression (replaces slow 60-minute DISM export).",
                        )),
                    );

                    let _ = pick_path_row(
                        ui,
                        tr(lang, "WIM Origem", "Source WIM"),
                        label_w,
                        &mut self.export_wim_path,
                        PathPickKind::WimOrEsd,
                        browse_lbl,
                    );
                    theme::labeled_control_row(ui, "Index", label_w, |ui| {
                        ui.add(egui::DragValue::new(&mut self.export_index).range(1..=32));
                    });
                    theme::labeled_control_row(ui, "Threads", label_w, |ui| {
                        ui.add(egui::Slider::new(
                            &mut self.cfg.features.wimlib_threads,
                            1..=32,
                        ));
                    });
                    let _ = pick_path_row(
                        ui,
                        tr(lang, "Saída .esd", "Output .esd"),
                        label_w,
                        &mut self.export_out_esd,
                        PathPickKind::SaveEsd,
                        save_as_lbl,
                    );

                    ui.add_space(8.0);
                    ui.add_enabled_ui(!busy, |ui| {
                        if theme::violet_button(
                            ui,
                            tr(lang, "Exportar ESD (--solid)", "Export Solid ESD (--solid)"),
                        )
                        .clicked()
                        {
                            right_job = Some(StudioJob::WimExportEsd {
                                wim_path: PathBuf::from(self.export_wim_path.trim()),
                                index: self.export_index,
                                out_esd: PathBuf::from(self.export_out_esd.trim()),
                            });
                        }
                    });
                });
            },
        );

        if let Some(job) = left_job.or(right_job) {
            self.start_job(job, true);
        }

        ui.add_space(12.0);

        // 4. Staged Offline Updates Summary (Updates\)
        theme::full_width_card(ui, theme::card_frame(), |ui| {
            let mut refresh_updates = false;
            ui.horizontal(|ui| {
                let left_w = (ui.available_width() - 160.0).max(200.0);
                ui.allocate_ui_with_layout(
                    vec2(left_w, 0.0),
                    Layout::top_down(Align::LEFT),
                    |ui| {
                        theme::section_header(
                            ui,
                            self.t(
                                "Updates Offline Detectados (Updates\\)",
                                "Staged Offline Updates (Updates\\)",
                            ),
                            Some(self.t(
                                "Pacotes LCU, .NET, Defender e WinGet encontrados no diretório de staging.",
                                "LCU, .NET, Defender and WinGet packages detected in staging.",
                            )),
                        );
                    },
                );
                ui.with_layout(Layout::right_to_left(Align::TOP), |ui| {
                    if theme::secondary_button(ui, self.t("Atualizar Lista", "Refresh")).clicked() {
                        refresh_updates = true;
                    }
                });
            });
            if refresh_updates {
                self.refresh_staged_updates();
            }

            if self.staged_updates.is_empty() {
                ui.add(
                    egui::Label::new(
                        RichText::new(format!(
                            "{}: {}",
                            self.t("Nenhum pacote detectado em", "No packages detected under"),
                            self.cfg.updates_dir().display()
                        ))
                        .size(12.0)
                        .color(palette::TEXT_MUTED),
                    )
                    .wrap(),
                );
            } else {
                ScrollArea::horizontal()
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        egui::Grid::new("staged_updates_grid")
                            .num_columns(3)
                            .striped(true)
                            .spacing([14.0, 5.0])
                            .show(ui, |ui| {
                                for h in [
                                    self.t("Categoria", "Category"),
                                    self.t("Arquivo Relativo", "Relative File"),
                                    self.t("Tamanho", "Size"),
                                ] {
                                    ui.label(
                                        RichText::new(h)
                                            .size(11.5)
                                            .color(palette::ACCENT_WINE_SOFT)
                                            .strong(),
                                    );
                                }
                                ui.end_row();

                                for (rel, bytes) in &self.staged_updates {
                                    let cat = classify_update_category(rel);
                                    theme::status_pill(ui, cat, palette::ACCENT_VIOLET);
                                    ui.label(
                                        RichText::new(rel)
                                            .monospace()
                                            .size(11.5)
                                            .color(palette::TEXT_PRIMARY),
                                    );
                                    ui.label(
                                        RichText::new(format_bytes(*bytes))
                                            .size(11.5)
                                            .color(palette::TEXT_SECONDARY),
                                    );
                                    ui.end_row();
                                }
                            });
                    });
            }
        });
    }

    // -------------------------------------------------------------------------
    // Tab 6: Built-in Script & Config Editor (Strict BOM / CRLF)
    // -------------------------------------------------------------------------
    fn render_script_editor_tab(&mut self, ui: &mut Ui) {
        let busy = self.active_job.is_some();
        let avail_w = ui.available_width();

        let render_catalog = |app: &mut Self, ui: &mut Ui| {
            theme::full_width_card(ui, theme::card_frame(), |ui| {
                let mut do_sync = false;
                ui.horizontal(|ui| {
                    let left_w = (ui.available_width() - 90.0).max(160.0);
                    ui.allocate_ui_with_layout(
                        vec2(left_w, 0.0),
                        Layout::top_down(Align::LEFT),
                        |ui| {
                            theme::section_header(
                                ui,
                                app.t("Catálogo de Scripts", "Script Catalog"),
                                Some(app.t("Regras BOM/CRLF ao vivo", "Live BOM/CRLF status")),
                            );
                        },
                    );
                    ui.with_layout(Layout::right_to_left(Align::TOP), |ui| {
                        if theme::secondary_button(ui, app.t("Sync", "Sync")).clicked() {
                            do_sync = true;
                        }
                    });
                });
                if do_sync {
                    app.sync_staging_now();
                }

                ScrollArea::vertical()
                    .max_height(560.0)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width().max(0.0));
                        for idx in 0..app.script_items.len() {
                            let selected = idx == app.selected_script_idx;
                            let item = &app.script_items[idx];
                            let rule = if item.requires_bom {
                                "BOM+CRLF"
                            } else {
                                "NoBOM+CRLF"
                            };
                            let (badge_txt, badge_col) = match item.state {
                                ScriptEncodingState::Compliant => (rule, palette::SUCCESS),
                                ScriptEncodingState::Missing => (
                                    app.t("Ausente", "Missing"),
                                    palette::TEXT_MUTED,
                                ),
                                ScriptEncodingState::NeedsBomFix => ("BOM!", palette::WARNING),
                                ScriptEncodingState::NeedsLfFix => ("LF!", palette::WARNING),
                                ScriptEncodingState::InvalidUtf8 => {
                                    ("UTF8!", palette::DANGER_BRIGHT)
                                }
                            };

                            let bg = if selected {
                                palette::BG_SELECTED
                            } else {
                                palette::BG_ELEVATED
                            };
                            let border = if selected {
                                palette::ACCENT_WINE_BRIGHT
                            } else {
                                palette::BORDER_SUBTLE
                            };

                            let resp = Frame::new()
                                .fill(bg)
                                .stroke(Stroke::new(1.0, border))
                                .corner_radius(CornerRadius::same(6))
                                .inner_margin(Margin::symmetric(8, 6))
                                .show(ui, |ui| {
                                    ui.set_min_width(ui.available_width().max(0.0));
                                    ui.horizontal(|ui| {
                                        ui.vertical(|ui| {
                                            ui.spacing_mut().item_spacing.y = 1.0;
                                            let short_title = item
                                                .label
                                                .split(" (")
                                                .next()
                                                .unwrap_or(&item.label);
                                            ui.label(
                                                RichText::new(short_title)
                                                    .size(12.0)
                                                    .color(if selected {
                                                        Color32::WHITE
                                                    } else {
                                                        palette::TEXT_PRIMARY
                                                    })
                                                    .strong(),
                                            );
                                            if let Some(sub) = item.label.split(" (").nth(1) {
                                                ui.label(
                                                    RichText::new(sub.trim_end_matches(')'))
                                                        .size(10.5)
                                                        .color(palette::TEXT_MUTED),
                                                );
                                            }
                                        });
                                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                            theme::status_pill(ui, badge_txt, badge_col);
                                        });
                                    });
                                })
                                .response
                                .interact(egui::Sense::click())
                                .on_hover_cursor(egui::CursorIcon::PointingHand);

                            if resp.clicked() && idx != app.selected_script_idx {
                                if app.editor_dirty {
                                    app.pending_switch_idx = Some(idx);
                                } else {
                                    app.selected_script_idx = idx;
                                    app.load_selected_script();
                                }
                            }
                            ui.add_space(4.0);
                        }
                    });
            });
        };

        let render_editor = |app: &mut Self, ui: &mut Ui| {
            theme::full_width_card(ui, theme::card_frame(), |ui| {
                let selected_meta = app.script_items.get(app.selected_script_idx);
                if let Some(item) = selected_meta {
                    let dirty_mark = if app.editor_dirty { " *" } else { "" };
                    let expected_rule = if item.requires_bom {
                        "UTF-8 BOM + CRLF (.ps1)"
                    } else {
                        "UTF-8 No-BOM + CRLF"
                    };

                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(format!("{}{}", item.label, dirty_mark))
                                .size(14.5)
                                .color(palette::TEXT_PRIMARY)
                                .strong(),
                        );
                        theme::status_pill(ui, expected_rule, palette::ACCENT_VIOLET);
                        if !app.editor_file_exists {
                            theme::status_pill(
                                ui,
                                app.t("Novo arquivo ao salvar", "New file on save"),
                                palette::WARNING,
                            );
                        }
                    });
                    ui.add(
                        egui::Label::new(
                            RichText::new(item.path.display().to_string())
                                .size(11.0)
                                .monospace()
                                .color(palette::TEXT_MUTED),
                        )
                        .wrap(),
                    );
                }

                if let Some(target_idx) = app.pending_switch_idx {
                    ui.add_space(6.0);
                    theme::full_width_card(
                        ui,
                        Frame::new()
                            .fill(palette::BG_SELECTED)
                            .stroke(Stroke::new(1.0, palette::WARNING))
                            .corner_radius(CornerRadius::same(6))
                            .inner_margin(Margin::same(8)),
                        |ui| {
                            ui.horizontal_wrapped(|ui| {
                                ui.label(
                                    RichText::new(app.t(
                                        "Existem alterações não salvas. Descartar?",
                                        "Unsaved edits exist. Discard and switch?",
                                    ))
                                    .color(palette::WARNING)
                                    .size(12.0),
                                );
                                if theme::danger_button(ui, app.t("Descartar", "Discard"))
                                    .clicked()
                                {
                                    app.selected_script_idx = target_idx;
                                    app.load_selected_script();
                                }
                                if theme::secondary_button(ui, app.t("Cancelar", "Cancel"))
                                    .clicked()
                                {
                                    app.pending_switch_idx = None;
                                }
                            });
                        },
                    );
                }

                ui.add_space(6.0);
                let mut save_clicked = false;
                let mut reload_clicked = false;
                let mut save_patch_clicked = false;
                ui.horizontal_wrapped(|ui| {
                    if theme::accent_button(
                        ui,
                        app.t("Salvar (BOM/CRLF estrito)", "Save (Strict BOM/CRLF)"),
                    )
                    .clicked()
                    {
                        save_clicked = true;
                    }

                    if theme::secondary_button(ui, app.t("Recarregar", "Reload")).clicked() {
                        reload_clicked = true;
                    }

                    ui.add_enabled_ui(!busy, |ui| {
                        if theme::violet_button(
                            ui,
                            app.t(
                                "Salvar & Fast Patch ISO (~45s)",
                                "Save & Fast Patch ISO (~45s)",
                            ),
                        )
                        .clicked()
                        {
                            save_patch_clicked = true;
                        }
                    });

                    let line_count = app.editor_text.lines().count().max(1);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!(
                                "{} {} • {} chars",
                                line_count,
                                app.t("linhas", "lines"),
                                app.editor_text.len()
                            ))
                            .size(11.5)
                            .color(palette::TEXT_MUTED),
                        );
                    });
                });

                if save_clicked {
                    match app.save_selected_script() {
                        Ok(p) => {
                            app.status_banner = Some((
                                true,
                                format!(
                                    "{}: {}",
                                    app.t("Salvo com BOM/CRLF estrito em", "Saved strictly to"),
                                    p.display()
                                ),
                            ));
                        }
                        Err(e) => app.status_banner = Some((false, e)),
                    }
                }
                if reload_clicked {
                    app.load_selected_script();
                }
                if save_patch_clicked {
                    app.save_script_and_fast_patch();
                }

                ui.add_space(6.0);
                let editor_h = (ui.available_height() - 16.0).max(480.0);
                let min_edit_w = ui.available_width().max(540.0);
                ScrollArea::both()
                    .max_height(editor_h)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        let resp = ui.add(
                            TextEdit::multiline(&mut app.editor_text)
                                .font(egui::TextStyle::Monospace)
                                .code_editor()
                                .desired_rows(28)
                                .desired_width(min_edit_w),
                        );
                        if resp.changed() {
                            app.editor_dirty = true;
                        }
                    });
            });
        };

        if avail_w >= 900.0 {
            let left_w = 310.0;
            let gap = ui.spacing().item_spacing.x;
            let right_w = (avail_w - left_w - gap).max(320.0);
            ui.horizontal_top(|ui| {
                ui.allocate_ui_with_layout(
                    vec2(left_w, 0.0),
                    Layout::top_down(Align::LEFT),
                    |ui| render_catalog(self, ui),
                );
                ui.allocate_ui_with_layout(
                    vec2(right_w, 0.0),
                    Layout::top_down(Align::LEFT),
                    |ui| render_editor(self, ui),
                );
            });
        } else {
            render_catalog(self, ui);
            ui.add_space(12.0);
            render_editor(self, ui);
        }
    }

    // -------------------------------------------------------------------------
    // Tab 7: Preflight & DISM Rescue
    // -------------------------------------------------------------------------
    fn render_preflight_tab(&mut self, ui: &mut Ui) {
        let busy = self.active_job.is_some();
        let lang = self.lang();
        let mut left_job: Option<(StudioJob, bool)> = None;
        let mut right_job: Option<(StudioJob, bool)> = None;

        theme::responsive_two_columns(
            ui,
            900.0,
            |left_ui| {
                // Preflight Card
                theme::full_width_card(left_ui, theme::card_frame(), |ui| {
                    theme::section_header(
                        ui,
                        tr(
                            lang,
                            "Validação Preflight Dark Skull v3.4",
                            "Dark Skull v3.4 Preflight",
                        ),
                        Some(tr(
                            lang,
                            "Valida ferramentas, sintaxe PowerShell, UTF-8 BOM/CRLF, manifesto e limites Rufus 8 GB.",
                            "Checks tools, PowerShell syntax, UTF-8 BOM/CRLF, manifest and Rufus 8 GB gate.",
                        )),
                    );
                    ui.horizontal_wrapped(|ui| {
                        ui.add_enabled_ui(!busy, |ui| {
                            if theme::accent_button(
                                ui,
                                tr(lang, "Preflight Rápido", "Run Quick Preflight"),
                            )
                            .clicked()
                            {
                                left_job = Some((
                                    StudioJob::RunPreflight {
                                        verify_hashes: false,
                                    },
                                    false,
                                ));
                            }
                            if theme::violet_button(
                                ui,
                                tr(
                                    lang,
                                    "Preflight Completo (+ SHA-256)",
                                    "Run Full Preflight (+ SHA-256)",
                                ),
                            )
                            .clicked()
                            {
                                left_job = Some((
                                    StudioJob::RunPreflight {
                                        verify_hashes: true,
                                    },
                                    false,
                                ));
                            }
                        });
                    });
                });
            },
            |right_ui| {
                // Emergency DISM Rescue Card
                theme::full_width_card(right_ui, theme::hero_card_frame(), |ui| {
                    theme::section_header(
                        ui,
                        tr(
                            lang,
                            "Resgate Emergencial: Mounts & Hives DISM",
                            "Rescue Stale DISM Mounts & Hives",
                        ),
                        Some(tr(
                            lang,
                            "Descarta mounts travados, executa Cleanup-Mountpoints, descarrega hives W11Dark* e desmonta ISOs presas.",
                            "Discards hung DISM mounts, runs Cleanup-Mountpoints, unloads W11Dark* hives and dismounts stuck ISOs.",
                        )),
                    );
                    ui.add_enabled_ui(!busy, |ui| {
                        if theme::danger_button(
                            ui,
                            tr(
                                lang,
                                "Executar Resgate DISM & Hives",
                                "Rescue Stale DISM Mounts & Hives",
                            ),
                        )
                        .clicked()
                        {
                            right_job = Some((StudioJob::RescueDism, true));
                        }
                    });
                });
            },
        );

        if let Some((job, switch_console)) = left_job.or(right_job) {
            self.sync_cfg_paths_from_buffers();
            self.start_job(job, switch_console);
        }

        ui.add_space(12.0);

        // Checklist Results Table
        theme::full_width_card(ui, theme::card_frame(), |ui| {
            theme::section_header(
                ui,
                self.t("Checklist de Verificação", "Preflight Checklist Results"),
                None,
            );

            if let Some(report) = &self.preflight_report {
                let passed_cnt = report.checks.iter().filter(|c| c.passed).count();
                let failed_cnt = report.checks.len().saturating_sub(passed_cnt);
                let updates_total_bytes: u64 = report.staged_updates.iter().map(|(_, s)| *s).sum();

                ui.horizontal_wrapped(|ui| {
                    theme::status_pill(
                        ui,
                        if report.passed {
                            self.t("GERAL: APROVADO", "OVERALL: PASS")
                        } else {
                            self.t("GERAL: FALHOU", "OVERALL: FAIL")
                        },
                        if report.passed {
                            palette::SUCCESS
                        } else {
                            palette::DANGER_BRIGHT
                        },
                    );
                    theme::status_pill(
                        ui,
                        &format!(
                            "{passed_cnt} PASS • {failed_cnt} FAIL ({})",
                            report.checks.len()
                        ),
                        if failed_cnt == 0 {
                            palette::SUCCESS
                        } else {
                            palette::WARNING
                        },
                    );
                    let manifest_label = match &report.manifest {
                        Some(m) => format!(
                            "{}: {} ({} {})",
                            self.t("Manifesto", "Manifest"),
                            format_bytes(report.manifest_total_bytes),
                            m.offline_installers.len(),
                            self.t("itens", "items")
                        ),
                        None => self
                            .t("Manifesto: Ausente", "Manifest: Missing")
                            .to_string(),
                    };
                    theme::status_pill(
                        ui,
                        &manifest_label,
                        if report.manifest.is_some() {
                            palette::ACCENT_VIOLET
                        } else {
                            palette::DANGER_BRIGHT
                        },
                    );

                    let (iso_label, iso_col) =
                        match (report.target_iso_bytes, report.target_iso_fits_8gb) {
                            (Some(bytes), Some(true)) => (
                                format!("Target ISO: {} (< 7.30 GiB)", format_bytes(bytes)),
                                palette::SUCCESS,
                            ),
                            (Some(bytes), Some(false)) => (
                                format!("Target ISO: {} (>= 7.30 GiB)", format_bytes(bytes)),
                                palette::DANGER_BRIGHT,
                            ),
                            _ => (
                                self.t("Target ISO: Não gerada", "Target ISO: Not built")
                                    .to_string(),
                                palette::TEXT_MUTED,
                            ),
                        };
                    theme::status_pill(ui, &iso_label, iso_col);

                    theme::status_pill(
                        ui,
                        &format!("DISM Mounts: {}", report.dism_mount_count),
                        if report.dism_mount_count == 0 {
                            palette::SUCCESS
                        } else {
                            palette::WARNING
                        },
                    );
                    theme::status_pill(
                        ui,
                        if report.source_iso_attached {
                            self.t("Base ISO: Anexada", "Source ISO: Attached")
                        } else {
                            self.t("Base ISO: Desanexada", "Source ISO: Detached")
                        },
                        if report.source_iso_attached {
                            palette::WARNING
                        } else {
                            palette::SUCCESS
                        },
                    );
                    theme::status_pill(
                        ui,
                        &format!(
                            "Updates: {} ({})",
                            report.staged_updates.len(),
                            format_bytes(updates_total_bytes)
                        ),
                        if report.staged_updates.is_empty() {
                            palette::WARNING
                        } else {
                            palette::ACCENT_VIOLET
                        },
                    );
                });

                ui.add_space(8.0);
                let detail_col_w = (ui.available_width() - 360.0).max(280.0);
                ScrollArea::horizontal()
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        egui::Grid::new("preflight_checks_grid")
                            .num_columns(4)
                            .striped(true)
                            .spacing([12.0, 6.0])
                            .show(ui, |ui| {
                                for h in [
                                    self.t("Status", "Status"),
                                    self.t("Categoria", "Category"),
                                    self.t("Verificação", "Check"),
                                    self.t("Detalhes", "Details"),
                                ] {
                                    ui.label(
                                        RichText::new(h)
                                            .size(11.5)
                                            .color(palette::ACCENT_WINE_SOFT)
                                            .strong(),
                                    );
                                }
                                ui.end_row();

                                for item in &report.checks {
                                    theme::status_pill(
                                        ui,
                                        if item.passed { "PASS" } else { "FAIL" },
                                        if item.passed {
                                            palette::SUCCESS
                                        } else {
                                            palette::DANGER_BRIGHT
                                        },
                                    );
                                    ui.label(
                                        RichText::new(&item.category)
                                            .size(12.0)
                                            .color(palette::TEXT_SECONDARY),
                                    );
                                    ui.label(
                                        RichText::new(&item.name)
                                            .size(12.0)
                                            .color(palette::TEXT_PRIMARY)
                                            .strong(),
                                    );
                                    ui.allocate_ui_with_layout(
                                        vec2(detail_col_w, 0.0),
                                        Layout::top_down(Align::LEFT),
                                        |ui| {
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(&item.detail)
                                                        .size(11.5)
                                                        .monospace()
                                                        .color(if item.passed {
                                                            palette::TEXT_MUTED
                                                        } else {
                                                            palette::ACCENT_WINE_SOFT
                                                        }),
                                                )
                                                .wrap(),
                                            );
                                        },
                                    );
                                    ui.end_row();
                                }
                            });
                    });

                if !report.staged_updates.is_empty() {
                    ui.add_space(10.0);
                    ui.label(
                        RichText::new(self.t(
                            "Pacotes de Update em Staging (Updates\\)",
                            "Staged Update Payloads (Updates\\)",
                        ))
                        .size(12.5)
                        .color(palette::TEXT_PRIMARY)
                        .strong(),
                    );
                    ui.add_space(4.0);
                    ScrollArea::horizontal()
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            egui::Grid::new("preflight_staged_updates_grid")
                                .num_columns(3)
                                .striped(true)
                                .spacing([12.0, 5.0])
                                .show(ui, |ui| {
                                    for h in [
                                        self.t("Categoria", "Category"),
                                        self.t("Arquivo", "File"),
                                        self.t("Tamanho", "Size"),
                                    ] {
                                        ui.label(
                                            RichText::new(h)
                                                .size(11.0)
                                                .color(palette::ACCENT_WINE_SOFT)
                                                .strong(),
                                        );
                                    }
                                    ui.end_row();
                                    for (rel, bytes) in &report.staged_updates {
                                        theme::status_pill(
                                            ui,
                                            classify_update_category(rel),
                                            palette::ACCENT_VIOLET,
                                        );
                                        ui.label(
                                            RichText::new(rel)
                                                .size(11.5)
                                                .monospace()
                                                .color(palette::TEXT_PRIMARY),
                                        );
                                        ui.label(
                                            RichText::new(format_bytes(*bytes))
                                                .size(11.5)
                                                .color(palette::TEXT_SECONDARY),
                                        );
                                        ui.end_row();
                                    }
                                });
                        });
                }
            } else if let PreflightTrigger::Running { verify_hashes } = self.preflight_trigger {
                let mode = if verify_hashes { "SHA-256" } else { "Quick" };
                ui.label(
                    RichText::new(format!(
                        "{} [{mode}] ({} checks)...",
                        self.t("Executando preflight", "Running preflight"),
                        self.pending_preflight_checks.len()
                    ))
                    .size(12.5)
                    .color(palette::ACCENT_WINE_SOFT),
                );
            } else {
                ui.add(
                    egui::Label::new(
                        RichText::new(self.t(
                            "Clique em \"Preflight Rápido\" ou \"Preflight Completo (+ SHA-256)\" para validar todo o ambiente.",
                            "Click \"Run Quick Preflight\" or \"Run Full Preflight (+ SHA-256)\" to validate the workspace.",
                        ))
                        .size(12.5)
                        .color(palette::TEXT_MUTED),
                    )
                    .wrap(),
                );
            }
        });
    }

    // -------------------------------------------------------------------------
    // Tab 8: Live Console & Logs
    // -------------------------------------------------------------------------
    fn render_console_tab(&mut self, ui: &mut Ui) {
        let lang = self.lang();
        if let Some(summary) = &self.last_summary {
            self.render_job_summary_banner(ui, summary);
            ui.add_space(12.0);
        }

        theme::full_width_card(ui, theme::card_frame(), |ui| {
            let elapsed = self
                .job_started_at
                .map(|t| t.elapsed().as_secs_f64())
                .unwrap_or(0.0);

            let console_subtitle = if self.active_job.is_some() {
                format!("{} • {:.1}s", self.job_stage, elapsed)
            } else {
                format!("{} {}", self.logs.len(), self.t("linhas", "entries"))
            };
            let right_reserve = if self.active_job.is_some() { 430.0 } else { 300.0 };
            if ui.available_width() >= right_reserve + 220.0 {
                let left_w = (ui.available_width() - right_reserve).max(200.0);
                ui.horizontal(|ui| {
                    ui.allocate_ui_with_layout(
                        vec2(left_w, 0.0),
                        Layout::top_down(Align::LEFT),
                        |ui| {
                            theme::section_header(
                                ui,
                                self.t("Stream de Console", "Live Job Console"),
                                Some(&console_subtitle),
                            );
                        },
                    );

                    ui.with_layout(Layout::right_to_left(Align::TOP), |ui| {
                        if let Some(handle) = &self.active_job {
                            if theme::danger_button(
                                ui,
                                self.t("Cancelar Job", "Cancel Active Job"),
                            )
                            .clicked()
                            {
                                cancel_job(handle);
                            }
                        }

                        if theme::secondary_button(ui, self.t("Limpar", "Clear")).clicked() {
                            self.logs.clear();
                        }

                        if theme::secondary_button(ui, self.t("Copiar Log", "Copy Log")).clicked()
                        {
                            let full = self
                                .logs
                                .iter()
                                .map(|l| {
                                    format!(
                                        "[{}] [{}] {}",
                                        l.timestamp,
                                        log_level_tag(l.level),
                                        l.message
                                    )
                                })
                                .collect::<Vec<_>>()
                                .join("\r\n");
                            ui.ctx().copy_text(full);
                            self.status_banner = Some((
                                true,
                                self.t(
                                    "Log copiado para a área de transferência.",
                                    "Copied full log to clipboard.",
                                )
                                .to_string(),
                            ));
                        }

                        ui.checkbox(
                            &mut self.auto_scroll_logs,
                            tr(lang, "Auto-rolar", "Auto-scroll"),
                        );
                    });
                });
            } else {
                theme::section_header(
                    ui,
                    self.t("Stream de Console", "Live Job Console"),
                    Some(&console_subtitle),
                );
                ui.horizontal_wrapped(|ui| {
                    if let Some(handle) = &self.active_job {
                        if theme::danger_button(ui, self.t("Cancelar Job", "Cancel Active Job"))
                            .clicked()
                        {
                            cancel_job(handle);
                        }
                    }
                    if theme::secondary_button(ui, self.t("Limpar", "Clear")).clicked() {
                        self.logs.clear();
                    }
                    if theme::secondary_button(ui, self.t("Copiar Log", "Copy Log")).clicked() {
                        let full = self
                            .logs
                            .iter()
                            .map(|l| {
                                format!(
                                    "[{}] [{}] {}",
                                    l.timestamp,
                                    log_level_tag(l.level),
                                    l.message
                                )
                            })
                            .collect::<Vec<_>>()
                            .join("\r\n");
                        ui.ctx().copy_text(full);
                        self.status_banner = Some((
                            true,
                            self.t(
                                "Log copiado para a área de transferência.",
                                "Copied full log to clipboard.",
                            )
                            .to_string(),
                        ));
                    }
                    ui.checkbox(
                        &mut self.auto_scroll_logs,
                        tr(lang, "Auto-rolar", "Auto-scroll"),
                    );
                });
            }

            if self.active_job.is_some() {
                ui.add_space(6.0);
                theme::progress_bar(
                    ui,
                    self.job_progress,
                    palette::ACCENT_WINE_BRIGHT,
                    Some(&format!(
                        "{} ({:.0}% • {:.1}s)",
                        self.job_stage,
                        self.job_progress * 100.0,
                        elapsed
                    )),
                );
            }

            ui.add_space(8.0);
            let console_h = (ui.available_height() - 24.0).max(400.0);
            theme::full_width_card(
                ui,
                Frame::new()
                    .fill(palette::BG_INPUT)
                    .stroke(Stroke::new(1.0, palette::BORDER_SUBTLE))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::same(10)),
                |ui| {
                    ScrollArea::both()
                        .max_height(console_h)
                        .auto_shrink([false, false])
                        .stick_to_bottom(self.auto_scroll_logs)
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width().max(0.0));
                            for entry in &self.logs {
                                let (lvl_tag, col) = match entry.level {
                                    LogLevel::Info => ("INFO", palette::TEXT_SECONDARY),
                                    LogLevel::Step => ("STEP", palette::ACCENT_VIOLET),
                                    LogLevel::Success => ("OK  ", palette::SUCCESS),
                                    LogLevel::Warning => ("WARN", palette::WARNING),
                                    LogLevel::Error => ("ERR ", palette::DANGER_BRIGHT),
                                };

                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0;
                                    ui.label(
                                        RichText::new(format!("[{}]", entry.timestamp))
                                            .monospace()
                                            .size(11.5)
                                            .color(palette::TEXT_MUTED),
                                    );
                                    ui.label(
                                        RichText::new(lvl_tag)
                                            .monospace()
                                            .size(11.5)
                                            .color(col)
                                            .strong(),
                                    );
                                    ui.label(
                                        RichText::new(&entry.message)
                                            .monospace()
                                            .size(11.5)
                                            .color(if matches!(entry.level, LogLevel::Error) {
                                                palette::ACCENT_WINE_SOFT
                                            } else {
                                                palette::TEXT_PRIMARY
                                            }),
                                    );
                                });
                            }
                        });
                },
            );
        });
    }

    fn render_job_summary_banner(&self, ui: &mut Ui, summary: &JobSummary) {
        let accent = if summary.success {
            palette::SUCCESS
        } else {
            palette::DANGER_BRIGHT
        };

        theme::full_width_card(
            ui,
            Frame::new()
                .fill(palette::BG_SURFACE)
                .stroke(Stroke::new(1.0, accent))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(Margin::same(14)),
            |ui| {
                ui.horizontal_wrapped(|ui| {
                    theme::status_pill(
                        ui,
                        if summary.success {
                            self.t("SUCESSO", "SUCCESS")
                        } else {
                            self.t("FALHA", "FAILED")
                        },
                        accent,
                    );
                    ui.label(
                        RichText::new(format!(
                            "{} ({:.1}s)",
                            summary.job_name, summary.duration_secs
                        ))
                        .size(13.5)
                        .color(palette::TEXT_PRIMARY)
                        .strong(),
                    );

                    if let Some(fits) = summary.fits_8gb_rufus {
                        theme::status_pill(
                            ui,
                            if fits {
                                "Rufus 8 GB USB: OK (< 7.30 GiB)"
                            } else {
                                "Rufus 8 GB USB: EXCEEDED (>= 7.30 GiB)"
                            },
                            if fits {
                                palette::SUCCESS
                            } else {
                                palette::DANGER_BRIGHT
                            },
                        );
                    }
                    if let Some(bytes) = summary.output_bytes {
                        theme::status_pill(ui, &format_bytes(bytes), palette::ACCENT_VIOLET);
                    }
                });

                ui.add_space(4.0);
                ui.add(
                    egui::Label::new(
                        RichText::new(&summary.message)
                            .size(12.0)
                            .color(palette::TEXT_SECONDARY),
                    )
                    .wrap(),
                );

                if let Some(iso) = &summary.output_iso {
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("ISO: {}", iso.display()))
                                .monospace()
                                .size(11.5)
                                .color(palette::TEXT_PRIMARY),
                        )
                        .wrap(),
                    );
                }
                if let Some(sha) = &summary.output_sha256 {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(format!("SHA-256: {sha}"))
                                .monospace()
                                .size(11.5)
                                .color(palette::ACCENT_WINE_SOFT),
                        );
                        if theme::secondary_button(ui, self.t("Copiar SHA-256", "Copy SHA-256"))
                            .clicked()
                        {
                            ui.ctx().copy_text(sha.clone());
                        }
                    });
                }
            },
        );
    }
}

impl eframe::App for DarkSkullStudioApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_background_events();

        if self.active_job.is_some()
            || self.inspect_rx.is_some()
            || self.usb_scan_rx.is_some()
        {
            ctx.request_repaint_after(Duration::from_millis(100));
        }

        self.render_sidebar(ctx);

        egui::CentralPanel::default()
            .frame(
                Frame::new()
                    .fill(palette::BG_VOID)
                    .inner_margin(Margin::symmetric(18, 14)),
            )
            .show(ctx, |ui| {
                self.render_top_bar(ui);
                ui.add_space(12.0);

                ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width().max(0.0));
                        match self.active_tab {
                            StudioTab::Dashboard => self.render_dashboard_tab(ui),
                            StudioTab::UsbRufus => self.render_usb_rufus_tab(ui),
                            StudioTab::Tweaks => self.render_tweaks_tab(ui),
                            StudioTab::Payloads => self.render_payloads_tab(ui),
                            StudioTab::WimEngine => self.render_wim_engine_tab(ui),
                            StudioTab::ScriptEditor => self.render_script_editor_tab(ui),
                            StudioTab::Preflight => self.render_preflight_tab(ui),
                            StudioTab::Console => self.render_console_tab(ui),
                        }
                        ui.add_space(12.0);
                    });
            });

        self.render_usb_auto_flash_modal(ctx);
    }
}

fn usb_action_availability(
    busy: bool,
    iso_bytes: Option<u64>,
    selected_drive: Option<&UsbDriveInfo>,
    primary_letter: Option<char>,
) -> (bool, bool, bool) {
    const USB_FLASH_MARGIN_BYTES: u64 = 256 * 1024 * 1024;
    let iso_ok = iso_bytes.is_some_and(|b| b > 0);
    let can_auto_flash = !busy
        && iso_ok
        && selected_drive.is_some_and(|d| {
            d.meets_8gb_min
                && iso_bytes
                    .is_some_and(|b| d.size_bytes >= b.saturating_add(USB_FLASH_MARGIN_BYTES))
        });
    let can_root_copy = !busy && iso_ok && primary_letter.is_some();
    let can_root_sync = !busy && primary_letter.is_some();
    (can_auto_flash, can_root_copy, can_root_sync)
}

fn is_efi_stub_label(label: &str) -> bool {
    let up = label.trim().to_ascii_uppercase();
    up == "DARKSKULL_EFI"
        || up == "VTOYEFI"
        || up == "UEFI_NTFS"
        || up == "EFI"
        || up == "ESP"
        || up.contains("EFI")
}

fn primary_usb_drive_letter(drive: &UsbDriveInfo) -> Option<char> {
    let letters: Vec<char> = drive
        .drive_letters
        .iter()
        .filter_map(|tok| tok.trim().chars().find(|c| c.is_ascii_alphabetic()))
        .map(|c| c.to_ascii_uppercase())
        .collect();
    if letters.is_empty() {
        return None;
    }
    if letters.len() == 1 {
        return Some(letters[0]);
    }

    if drive.volume_labels.len() >= letters.len() {
        let aligned_labels = &drive.volume_labels[..letters.len()];
        if let Some((idx, _)) = aligned_labels.iter().enumerate().find(|(_, lbl)| {
            let up = lbl.trim().to_ascii_uppercase();
            up == "DARKSKULL_OS" || up == "VENTOY"
        }) {
            return Some(letters[idx]);
        }
        if let Some((idx, _)) = aligned_labels
            .iter()
            .enumerate()
            .find(|(_, lbl)| !is_efi_stub_label(lbl))
        {
            return Some(letters[idx]);
        }
    }

    Some(letters[0])
}

fn format_usb_drive_letters(drive: &UsbDriveInfo, lang: Language) -> String {
    if drive.drive_letters.is_empty() {
        return tr(lang, "Sem letra", "No letter").to_string();
    }
    let formatted: Vec<String> = drive
        .drive_letters
        .iter()
        .map(|raw| {
            raw.trim()
                .chars()
                .find(|c| c.is_ascii_alphabetic())
                .map(|c| format!(r"{}:\", c.to_ascii_uppercase()))
                .unwrap_or_else(|| raw.trim().to_string())
        })
        .collect();
    formatted.join(", ")
}

fn tr<'a>(lang: Language, pt: &'a str, en: &'a str) -> &'a str {
    match lang {
        Language::PtBr => pt,
        Language::En => en,
    }
}

fn log_level_tag(level: LogLevel) -> &'static str {
    match level {
        LogLevel::Info => "INFO",
        LogLevel::Step => "STEP",
        LogLevel::Success => "SUCCESS",
        LogLevel::Warning => "WARN",
        LogLevel::Error => "ERROR",
    }
}

fn iso_file_size(path: &Path) -> Option<u64> {
    std::fs::metadata(path)
        .ok()
        .filter(|m| m.is_file())
        .map(|m| m.len())
}

fn pick_path_row(
    ui: &mut Ui,
    label: &str,
    label_w: f32,
    buf: &mut String,
    kind: PathPickKind,
    btn_text: &str,
) -> bool {
    let before = buf.clone();
    if theme::path_picker_row(ui, label, label_w, buf, btn_text) {
        let picked = match kind {
            PathPickKind::Folder => rfd::FileDialog::new().pick_folder(),
            PathPickKind::Iso => rfd::FileDialog::new()
                .add_filter("Windows ISO", &["iso"])
                .pick_file(),
            PathPickKind::WimOrEsd => rfd::FileDialog::new()
                .add_filter("Windows WIM / ESD / ISO", &["wim", "esd", "iso"])
                .pick_file(),
            PathPickKind::SaveEsd => rfd::FileDialog::new()
                .add_filter("Windows ESD", &["esd"])
                .set_file_name("install.esd")
                .save_file(),
        };
        if let Some(path) = picked {
            *buf = path.display().to_string();
        }
    }
    *buf != before
}

fn toggle_row(ui: &mut Ui, value: &mut bool, label: &str, key_hint: &str) {
    ui.checkbox(value, label)
        .on_hover_text(format!("FeatureToggles::{key_hint}"));
}

fn inspect_script_encoding(path: &Path, requires_bom: bool) -> ScriptEncodingState {
    let Ok(bytes) = std::fs::read(path) else {
        return ScriptEncodingState::Missing;
    };
    let has_bom = bytes.starts_with(&[0xEF, 0xBB, 0xBF]);
    let content = if has_bom { &bytes[3..] } else { &bytes[..] };
    if std::str::from_utf8(content).is_err() {
        return ScriptEncodingState::InvalidUtf8;
    }
    if has_bom != requires_bom {
        return ScriptEncodingState::NeedsBomFix;
    }
    let has_bare_lf = content
        .iter()
        .enumerate()
        .any(|(i, &b)| b == b'\n' && (i == 0 || content[i - 1] != b'\r'));
    if has_bare_lf {
        return ScriptEncodingState::NeedsLfFix;
    }
    ScriptEncodingState::Compliant
}

fn prepare_config_and_staging(cfg: &StudioConfig) -> Result<Vec<PathBuf>, String> {
    if cfg.work_root.as_os_str().is_empty() {
        return Err("Work Root path cannot be empty.".to_string());
    }
    cfg.save()?;
    generate_all_to_staging(cfg)
}

fn build_preflight_report_from_checks(
    checks: Vec<CheckItem>,
    manifest: Option<PayloadManifest>,
    target_iso: &Path,
    staged_updates: Vec<(String, u64)>,
) -> PreflightReport {
    let passed = checks.iter().all(|c| c.passed);
    let dism_mount_count = checks
        .iter()
        .find(|c| c.name == "Active DISM WIM mounts")
        .and_then(|c| {
            if c.passed || c.detail.contains("active DISM mount") {
                parse_first_usize(&c.detail)
            } else {
                None
            }
        })
        .unwrap_or(0);
    let source_iso_attached = checks
        .iter()
        .find(|c| c.name == "Source ISO attachment state")
        .map(|c| c.detail.starts_with("Attached"))
        .unwrap_or(false);
    let target_iso_bytes = iso_file_size(target_iso);
    let target_iso_fits_8gb = target_iso_bytes.map(|b| b < RUFUS_8GB_LIMIT_BYTES);
    let manifest_total_bytes = manifest
        .as_ref()
        .map(|m| m.offline_installers.iter().map(|i| i.bytes).sum())
        .unwrap_or(0);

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

fn parse_preflight_check_log(msg: &str) -> Option<CheckItem> {
    let (passed, rest) = if let Some(r) = msg.strip_prefix("[PASS] ") {
        (true, r)
    } else if let Some(r) = msg.strip_prefix("[FAIL] ") {
        (false, r)
    } else {
        return None;
    };

    let (category, name_detail) = rest.split_once(": ")?;
    let (name, detail) = name_detail
        .split_once(" \u{2014} ")
        .or_else(|| name_detail.split_once(" - "))
        .unwrap_or((name_detail, ""));

    Some(CheckItem {
        category: category.trim().to_string(),
        name: name.trim().to_string(),
        passed,
        detail: detail.trim().to_string(),
    })
}

fn parse_first_usize(text: &str) -> Option<usize> {
    let digits: String = text
        .chars()
        .skip_while(|c| !c.is_ascii_digit())
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

fn classify_update_category(rel: &str) -> &'static str {
    let lower = rel.to_ascii_lowercase().replace('/', "\\");
    if lower.starts_with("defender\\")
        || lower.contains("defender")
        || lower.contains("mpam")
        || lower.contains("nis")
    {
        "Defender"
    } else if lower.starts_with("dotnet\\")
        || lower.contains("dotnet")
        || lower.contains("ndp")
        || (lower.contains("kb50") && lower.contains("net"))
    {
        ".NET CU"
    } else if lower.starts_with("winget\\")
        || lower.contains("winget")
        || lower.contains("desktopappinstaller")
        || lower.contains("vclibs")
        || lower.contains("windowsappruntime")
    {
        "WinGet"
    } else if lower.starts_with("lcu\\")
        || lower.ends_with(".msu")
        || lower.contains("lcu")
        || lower.contains("26300")
    {
        "LCU"
    } else {
        "Update"
    }
}

fn collect_updates_recursive(
    base_dir: &Path,
    cur_dir: &Path,
    depth: usize,
    out: &mut Vec<(String, u64)>,
) {
    if depth > 4 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(cur_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_updates_recursive(base_dir, &path, depth + 1, out);
        } else if path.is_file() {
            let rel = path
                .strip_prefix(base_dir)
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| path.display().to_string());
            let bytes = entry.metadata().map(|m| m.len()).unwrap_or(0);
            out.push((rel, bytes));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use studio_core::config::write_text_strict;

    #[test]
    fn parse_preflight_log_extracts_category_name_detail() {
        let item = parse_preflight_check_log("[PASS] Tools: oscdimg.exe \u{2014} C:\\ADK\\oscdimg.exe")
            .expect("should parse PASS log");
        assert!(item.passed);
        assert_eq!(item.category, "Tools");
        assert_eq!(item.name, "oscdimg.exe");
        assert_eq!(item.detail, "C:\\ADK\\oscdimg.exe");

        let fail = parse_preflight_check_log("[FAIL] ISO: Target Size — Exceeds 7.30 GiB")
            .expect("should parse FAIL log");
        assert!(!fail.passed);
        assert_eq!(fail.category, "ISO");
        assert_eq!(fail.name, "Target Size");
        assert_eq!(fail.detail, "Exceeds 7.30 GiB");

        assert!(parse_preflight_check_log("Normal info log").is_none());
    }

    #[test]
    fn classify_update_categories_accurately() {
        assert_eq!(classify_update_category("Defender\\defender-dism-x64.cab"), "Defender");
        assert_eq!(classify_update_category("Defender\\license.txt"), "Defender");
        assert_eq!(classify_update_category("WinGet\\Microsoft.DesktopAppInstaller_8wekyb3d8bbwe.msixbundle"), "WinGet");
        assert_eq!(classify_update_category("WinGet\\deps\\Microsoft.WindowsAppRuntime.1.8_x64.msix"), "WinGet");
        assert_eq!(classify_update_category("DotNet\\windows11.0-kb5049622-x64-ndp481.msu"), ".NET CU");
        assert_eq!(classify_update_category("LCU\\windows11.0-kb5050009-x64-26300.msu"), "LCU");
    }

    #[test]
    fn build_preflight_report_from_checks_parses_environment_and_rufus_limit() {
        let dir = std::env::temp_dir().join(format!("ds_ui_preflight_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let iso = dir.join("target.iso");
        let f = std::fs::File::create(&iso).expect("create iso");
        // Exact RUFUS_8GB_LIMIT_BYTES must FAIL strict `<` gate
        f.set_len(RUFUS_8GB_LIMIT_BYTES).expect("set_len");

        let checks = vec![
            CheckItem {
                category: "Tools".to_string(),
                name: "dism.exe".to_string(),
                passed: true,
                detail: r"C:\Windows\System32\dism.exe".to_string(),
            },
            CheckItem {
                category: "Environment".to_string(),
                name: "Active DISM WIM mounts".to_string(),
                passed: false,
                detail: "2 active DISM mount(s) detected; discard or unmount before build".to_string(),
            },
            CheckItem {
                category: "Environment".to_string(),
                name: "Source ISO attachment state".to_string(),
                passed: true,
                detail: "Attached (currently mounted; builder will reuse or dismount cleanly)".to_string(),
            },
        ];

        let report = build_preflight_report_from_checks(checks, None, &iso, vec![]);
        assert!(!report.passed);
        assert_eq!(report.dism_mount_count, 2);
        assert!(report.source_iso_attached);
        assert_eq!(report.target_iso_bytes, Some(RUFUS_8GB_LIMIT_BYTES));
        assert_eq!(report.target_iso_fits_8gb, Some(false));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prepare_config_and_staging_writes_files_and_surfaces_errors() {
        let dir = std::env::temp_dir().join(format!("ds_ui_stage_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");

        let mut cfg = StudioConfig::discover_default();
        cfg.work_root = dir.clone();
        cfg.output_dir = dir.join("outputs");
        let files = prepare_config_and_staging(&cfg).expect("prepare staging");
        assert_eq!(files.len(), 4);
        assert!(cfg.config_file_path().is_file());
        assert!(dir.join("Autounattend.xml").is_file());

        // Empty work_root must return visible error
        cfg.work_root = PathBuf::new();
        let err = prepare_config_and_staging(&cfg).expect_err("empty work_root should fail");
        assert!(err.contains("empty"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn inspect_script_encoding_validates_bom_and_crlf() {
        let base = std::env::temp_dir().join(format!("ds_ui_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("create temp dir");

        let ps1 = base.join("Test.ps1");
        write_text_strict(&ps1, "Write-Host 'OK'\nWrite-Host 'Line2'\n", true).expect("write ps1");
        assert_eq!(inspect_script_encoding(&ps1, true), ScriptEncodingState::Compliant);
        assert_eq!(inspect_script_encoding(&ps1, false), ScriptEncodingState::NeedsBomFix);

        let cmd = base.join("SetupComplete.cmd");
        write_text_strict(&cmd, "@echo off\r\nexit /b 0\r\n", false).expect("write cmd");
        assert_eq!(inspect_script_encoding(&cmd, false), ScriptEncodingState::Compliant);

        let bad_lf = base.join("bad.xml");
        std::fs::write(&bad_lf, b"<xml>\n</xml>\n").expect("write bad lf");
        assert_eq!(inspect_script_encoding(&bad_lf, false), ScriptEncodingState::NeedsLfFix);

        assert_eq!(
            inspect_script_encoding(&base.join("missing.ps1"), true),
            ScriptEncodingState::Missing
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn all_eight_tabs_render_cleanly_at_980x660_and_1280x820() {
        let ctx = egui::Context::default();
        theme::install_windows_fonts(&ctx);
        theme::apply_obsidian_theme(&ctx);

        let mut app = DarkSkullStudioApp::new_with_ctx(&ctx);
        assert!(app.brand_icon_tex.is_some());
        assert!(app.catalog_assets.iter().any(|a| a.id == "rufus_portable"));

        app.usb_scanned_once = true;
        app.usb_drives = vec![
            UsbDriveInfo {
                disk_number: 0,
                friendly_name: "NVMe SSD System".to_string(),
                size_bytes: 512 * 1024 * 1024 * 1024,
                drive_letters: vec!["C:".to_string()],
                bus_type: "NVMe".to_string(),
                partition_style: "GPT".to_string(),
                is_system: true,
                is_boot: true,
                meets_8gb_min: true,
                is_ventoy: false,
                volume_labels: vec!["Windows".to_string()],
            },
            UsbDriveInfo {
                disk_number: 2,
                friendly_name: "SanDisk Ultra USB 3.0".to_string(),
                size_bytes: 16 * 1024 * 1024 * 1024,
                drive_letters: vec!["E:".to_string()],
                bus_type: "USB".to_string(),
                partition_style: "GPT".to_string(),
                is_system: false,
                is_boot: false,
                meets_8gb_min: true,
                is_ventoy: true,
                volume_labels: vec!["Ventoy".to_string()],
            },
            UsbDriveInfo {
                disk_number: 3,
                friendly_name: "Kingston DataTraveler Dual".to_string(),
                size_bytes: 32 * 1024 * 1024 * 1024,
                drive_letters: vec!["F:".to_string(), "G:".to_string()],
                bus_type: "USB".to_string(),
                partition_style: "GPT".to_string(),
                is_system: false,
                is_boot: false,
                meets_8gb_min: true,
                is_ventoy: false,
                volume_labels: vec!["DARKSKULL_EFI".to_string(), "DARKSKULL_OS".to_string()],
            },
        ];
        app.selected_usb_disk = Some(2);

        let tabs = [
            StudioTab::Dashboard,
            StudioTab::UsbRufus,
            StudioTab::Tweaks,
            StudioTab::Payloads,
            StudioTab::WimEngine,
            StudioTab::ScriptEditor,
            StudioTab::Preflight,
            StudioTab::Console,
        ];

        let mut layout_issues = Vec::new();
        for lang in [Language::PtBr, Language::En] {
            app.cfg.language = lang;
            for (w, h) in [(980.0_f32, 660.0_f32), (1280.0_f32, 820.0_f32)] {
                for tab in tabs {
                    app.active_tab = tab;
                    let mut observed_min_w = 0.0_f32;
                    let mut observed_avail_w = 0.0_f32;
                    for _ in 0..2 {
                        let raw = egui::RawInput {
                            screen_rect: Some(egui::Rect::from_min_size(
                                egui::Pos2::ZERO,
                                vec2(w, h),
                            )),
                            ..Default::default()
                        };
                        let _ = ctx.run(raw, |ctx| {
                            app.poll_background_events();
                            app.render_sidebar(ctx);
                            egui::CentralPanel::default()
                                .frame(
                                    Frame::new()
                                        .fill(palette::BG_VOID)
                                        .inner_margin(Margin::symmetric(18, 14)),
                                )
                                .show(ctx, |ui| {
                                    observed_avail_w = ui.available_width();
                                    app.render_top_bar(ui);
                                    ui.add_space(12.0);
                                    ScrollArea::vertical()
                                        .auto_shrink([false, false])
                                        .show(ui, |ui| {
                                            ui.set_min_width(ui.available_width().max(0.0));
                                            match app.active_tab {
                                                StudioTab::Dashboard => app.render_dashboard_tab(ui),
                                                StudioTab::UsbRufus => app.render_usb_rufus_tab(ui),
                                                StudioTab::Tweaks => app.render_tweaks_tab(ui),
                                                StudioTab::Payloads => app.render_payloads_tab(ui),
                                                StudioTab::WimEngine => app.render_wim_engine_tab(ui),
                                                StudioTab::ScriptEditor => {
                                                    app.render_script_editor_tab(ui)
                                                }
                                                StudioTab::Preflight => app.render_preflight_tab(ui),
                                                StudioTab::Console => app.render_console_tab(ui),
                                            }
                                            observed_min_w = ui.min_rect().width();
                                        });
                                });
                        });
                    }
                    if observed_min_w < observed_avail_w - 2.0
                        || observed_min_w > observed_avail_w + 4.0
                    {
                        layout_issues.push(format!(
                            "{tab:?} ({lang:?} @ {w}x{h}): min_w={observed_min_w:.1}, avail_w={observed_avail_w:.1}"
                        ));
                    }
                }
            }
        }
        assert!(
            layout_issues.is_empty(),
            "Layout width issues across tabs:\n{}",
            layout_issues.join("\n")
        );
    }

    #[test]
    fn usb_iso_sync_and_rufus_status_refresh_on_job_finish() {
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;

        let dir = std::env::temp_dir().join(format!("ds_ui_usb_sync_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");

        let ctx = egui::Context::default();
        let mut app = DarkSkullStudioApp::new_with_ctx(&ctx);
        app.work_root_buf = dir.display().to_string();
        app.target_iso_buf = dir.join("CustomTarget.iso").display().to_string();
        app.refresh_workspace_data();
        assert_eq!(app.usb_iso_path_buf, app.target_iso_buf);

        // Clearing usb_iso_path_buf and reopening USB tab restores default target_iso
        app.usb_iso_manual_override = true;
        app.usb_iso_path_buf.clear();
        app.open_usb_tab();
        assert!(!app.usb_iso_manual_override);
        assert_eq!(app.usb_iso_path_buf, app.target_iso_buf);

        // Simulate DownloadCatalogAsset("rufus_portable") finishing and creating rufus-portable.exe
        let rufus_exe = dir.join("rufus").join("rufus-portable.exe");
        std::fs::create_dir_all(rufus_exe.parent().expect("parent")).expect("mkdir rufus");
        std::fs::write(&rufus_exe, b"MZ-rufus").expect("write rufus stub");

        let (tx, rx) = mpsc::channel();
        tx.send(JobEvent::Finished(JobSummary {
            job_name: "Download Asset: rufus_portable".to_string(),
            success: true,
            duration_secs: 0.2,
            output_iso: None,
            output_bytes: Some(8),
            output_sha256: None,
            fits_8gb_rufus: None,
            message: "Rufus ready".to_string(),
        }))
        .expect("send finished");

        app.active_job = Some(JobHandle {
            rx,
            cancel: Arc::new(AtomicBool::new(false)),
            job_title: "Download Asset: rufus_portable".to_string(),
        });
        app.poll_background_events();

        assert!(app.active_job.is_none());
        assert_eq!(app.tools.rufus.as_deref(), Some(rufus_exe.as_path()));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn primary_usb_drive_letter_and_formatting_prefer_data_partition() {
        let dual = UsbDriveInfo {
            disk_number: 4,
            friendly_name: "Kingston Dual".to_string(),
            size_bytes: 32 * 1024 * 1024 * 1024,
            drive_letters: vec!["F:".to_string(), "G:".to_string()],
            bus_type: "USB".to_string(),
            partition_style: "GPT".to_string(),
            is_system: false,
            is_boot: false,
            meets_8gb_min: true,
            is_ventoy: false,
            volume_labels: vec!["DARKSKULL_EFI".to_string(), "DARKSKULL_OS".to_string()],
        };
        assert_eq!(primary_usb_drive_letter(&dual), Some('G'));
        assert_eq!(
            format_usb_drive_letters(&dual, Language::PtBr),
            r"F:\, G:\"
        );

        let ventoy = UsbDriveInfo {
            disk_number: 5,
            friendly_name: "Ventoy Stick".to_string(),
            size_bytes: 16 * 1024 * 1024 * 1024,
            drive_letters: vec!["E:".to_string()],
            bus_type: "USB".to_string(),
            partition_style: "MBR".to_string(),
            is_system: false,
            is_boot: false,
            meets_8gb_min: true,
            is_ventoy: true,
            volume_labels: vec!["Ventoy".to_string(), "VTOYEFI".to_string()],
        };
        assert_eq!(primary_usb_drive_letter(&ventoy), Some('E'));

        let ventoy_multi = UsbDriveInfo {
            disk_number: 7,
            friendly_name: "Ventoy Multi + Hidden VTOYEFI".to_string(),
            size_bytes: 32 * 1024 * 1024 * 1024,
            drive_letters: vec!["E:".to_string(), "F:".to_string()],
            bus_type: "USB".to_string(),
            partition_style: "GPT".to_string(),
            is_system: false,
            is_boot: false,
            meets_8gb_min: true,
            is_ventoy: true,
            volume_labels: vec![
                "Extras".to_string(),
                "Ventoy".to_string(),
                "VTOYEFI".to_string(),
            ],
        };
        assert_eq!(primary_usb_drive_letter(&ventoy_multi), Some('F'));

        let rufus_uefi_ntfs = UsbDriveInfo {
            disk_number: 8,
            friendly_name: "Rufus UEFI_NTFS Stick".to_string(),
            size_bytes: 16 * 1024 * 1024 * 1024,
            drive_letters: vec!["G:".to_string(), "H:".to_string()],
            bus_type: "USB".to_string(),
            partition_style: "GPT".to_string(),
            is_system: false,
            is_boot: false,
            meets_8gb_min: true,
            is_ventoy: false,
            volume_labels: vec!["UEFI_NTFS".to_string(), "W11_DARKSKULL3".to_string()],
        };
        assert_eq!(primary_usb_drive_letter(&rufus_uefi_ntfs), Some('H'));

        let unformatted = UsbDriveInfo {
            disk_number: 6,
            friendly_name: "RAW USB".to_string(),
            size_bytes: 16 * 1024 * 1024 * 1024,
            drive_letters: vec![],
            bus_type: "USB".to_string(),
            partition_style: "RAW".to_string(),
            is_system: false,
            is_boot: false,
            meets_8gb_min: true,
            is_ventoy: false,
            volume_labels: vec![],
        };
        assert_eq!(primary_usb_drive_letter(&unformatted), None);
        assert_eq!(
            format_usb_drive_letters(&unformatted, Language::PtBr),
            "Sem letra"
        );
        assert_eq!(
            format_usb_drive_letters(&unformatted, Language::En),
            "No letter"
        );

        // Unformatted >= 8 GB drive keeps Auto-Configure enabled while disabling Root Copy & Sync
        let (auto_ok, root_ok, sync_ok) =
            usb_action_availability(false, Some(6_000_000_000), Some(&unformatted), None);
        assert!(auto_ok);
        assert!(!root_ok);
        assert!(!sync_ok);

        // Formatted >= 8 GB drive with primary letter enables all 3 buttons
        let (auto_f, root_f, sync_f) =
            usb_action_availability(false, Some(6_000_000_000), Some(&dual), Some('G'));
        assert!(auto_f);
        assert!(root_f);
        assert!(sync_f);

        // Busy state disables all 3 buttons
        let (auto_b, root_b, sync_b) =
            usb_action_availability(true, Some(6_000_000_000), Some(&dual), Some('G'));
        assert!(!auto_b);
        assert!(!root_b);
        assert!(!sync_b);
    }

    #[test]
    fn unformatted_letterless_usb_renders_cleanly_without_panic() {
        let ctx = egui::Context::default();
        theme::install_windows_fonts(&ctx);
        theme::apply_obsidian_theme(&ctx);

        let mut app = DarkSkullStudioApp::new_with_ctx(&ctx);
        app.usb_scanned_once = true;
        app.active_tab = StudioTab::UsbRufus;
        let raw_usb = UsbDriveInfo {
            disk_number: 9,
            friendly_name: "Unformatted USB 16GB".to_string(),
            size_bytes: 16 * 1024 * 1024 * 1024,
            drive_letters: vec![],
            bus_type: "USB".to_string(),
            partition_style: "RAW".to_string(),
            is_system: false,
            is_boot: false,
            meets_8gb_min: true,
            is_ventoy: false,
            volume_labels: vec![],
        };
        app.usb_drives = vec![raw_usb];
        app.selected_usb_disk = Some(9);

        for lang in [Language::PtBr, Language::En] {
            app.cfg.language = lang;
            for (w, h) in [(980.0_f32, 660.0_f32), (1280.0_f32, 820.0_f32)] {
                let raw = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        vec2(w, h),
                    )),
                    ..Default::default()
                };
                let _ = ctx.run(raw, |ctx| {
                    app.render_sidebar(ctx);
                    egui::CentralPanel::default().show(ctx, |ui| {
                        app.render_top_bar(ui);
                        app.render_usb_rufus_tab(ui);
                    });
                });
            }
        }
    }

    #[test]
    fn usb_auto_flash_confirmation_modal_renders_cleanly_bilingual() {
        let ctx = egui::Context::default();
        theme::install_windows_fonts(&ctx);
        theme::apply_obsidian_theme(&ctx);

        let mut app = DarkSkullStudioApp::new_with_ctx(&ctx);
        app.usb_scanned_once = true;
        app.active_tab = StudioTab::UsbRufus;
        let drive = UsbDriveInfo {
            disk_number: 3,
            friendly_name: "SanDisk Ultra Luxe 32GB USB 3.2".to_string(),
            size_bytes: 31_000_000_000,
            drive_letters: vec!["E:".to_string()],
            bus_type: "USB".to_string(),
            partition_style: "GPT".to_string(),
            is_system: false,
            is_boot: false,
            meets_8gb_min: true,
            is_ventoy: false,
            volume_labels: vec!["DARKSKULL_OS".to_string()],
        };
        app.usb_drives = vec![drive.clone()];
        app.selected_usb_disk = Some(3);
        app.confirm_usb_auto_flash = Some(drive);

        for lang in [Language::PtBr, Language::En] {
            app.cfg.language = lang;
            for (w, h) in [(980.0_f32, 660.0_f32), (1280.0_f32, 820.0_f32)] {
                let raw = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        vec2(w, h),
                    )),
                    ..Default::default()
                };
                let _ = ctx.run(raw, |ctx| {
                    app.render_usb_auto_flash_modal(ctx);
                });
                assert!(app.confirm_usb_auto_flash.is_some());
            }
        }
    }
}
