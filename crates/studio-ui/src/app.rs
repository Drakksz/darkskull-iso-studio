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
    LogEntry, LogLevel, PayloadManifest, StudioConfig, ToolPaths, WimArchiveSummary,
    RUFUS_8GB_LIMIT_BYTES,
};
use studio_core::generator::{editable_script_catalog, generate_all_to_staging};
use studio_core::preflight::{load_manifest, CheckItem, PreflightReport};
use studio_core::runner::{cancel_job, spawn_job, JobHandle, StudioJob};
use studio_core::wim_engine::inspect_wim_or_iso;

const RUFUS_WARN_THRESHOLD_BYTES: u64 = 7_677_254_041; // 7.15 GiB
const MAX_LOG_ENTRIES: usize = 5000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StudioTab {
    Dashboard,
    Tweaks,
    Payloads,
    WimEngine,
    ScriptEditor,
    Preflight,
    Console,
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
    pub fn new(_cc: &eframe::CreationContext<'_>) -> Self {
        let cfg = StudioConfig::load_or_default();
        let tools = ToolPaths::discover(&cfg.work_root);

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
            active_job: None,
            job_started_at: None,
            job_stage: String::new(),
            job_progress: 0.0,
            logs: vec![make_log(
                LogLevel::Info,
                "DarkSkull ISO Studio v1.0 initialized (Windows 11 26H2 • Dark Skull v3.4).",
            )],
            auto_scroll_logs: true,
            last_summary: None,
            status_banner: None,
            work_root_buf,
            source_iso_buf,
            target_iso_buf,
            output_dir_buf,
            use_base_iso_for_fast_patch: false,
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
            .exact_width(220.0)
            .frame(
                Frame::new()
                    .fill(palette::BG_SIDEBAR)
                    .stroke(Stroke::new(1.0, palette::BORDER_SUBTLE))
                    .inner_margin(Margin::symmetric(12, 14)),
            )
            .show(ctx, |ui| {
                // Branding Header
                Frame::new()
                    .fill(palette::BG_SURFACE)
                    .stroke(Stroke::new(1.0, palette::BORDER_WINE_GLOW))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::same(11))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let (dot_rect, _) =
                                ui.allocate_exact_size(vec2(10.0, 28.0), egui::Sense::hover());
                            if ui.is_rect_visible(dot_rect) {
                                ui.painter().rect_filled(
                                    dot_rect,
                                    CornerRadius::same(3),
                                    palette::ACCENT_WINE_BRIGHT,
                                );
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
                                    RichText::new("ISO STUDIO v1.0")
                                        .size(11.0)
                                        .color(palette::ACCENT_WINE_SOFT)
                                        .strong(),
                                );
                            });
                        });
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            theme::status_pill(
                                ui,
                                &format!("26H2 • {}", self.cfg.edition_build),
                                palette::ACCENT_VIOLET,
                            );
                        });
                    });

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

                let nav_items: [(StudioTab, &str, Option<&str>); 7] = [
                    (
                        StudioTab::Dashboard,
                        self.t("Dashboard & Patch", "Dashboard & Patch"),
                        Some("~45s"),
                    ),
                    (
                        StudioTab::Tweaks,
                        self.t("Tweaks v3.4", "Tweaks v3.4"),
                        Some("27"),
                    ),
                    (
                        StudioTab::Payloads,
                        self.t("Apps & Payloads", "Apps & Payloads"),
                        manifest_tag.as_deref(),
                    ),
                    (
                        StudioTab::WimEngine,
                        self.t("WIM / ESD & Updates", "WIM / ESD & Updates"),
                        Some("wimlib"),
                    ),
                    (
                        StudioTab::ScriptEditor,
                        self.t("Editor de Scripts", "Script Editor"),
                        if self.editor_dirty {
                            Some("BOM*")
                        } else {
                            Some("BOM")
                        },
                    ),
                    (
                        StudioTab::Preflight,
                        self.t("Preflight & Resgate", "Preflight & Rescue"),
                        None,
                    ),
                    (
                        StudioTab::Console,
                        self.t("Console & Logs", "Live Console"),
                        log_tag.as_deref(),
                    ),
                ];

                for (tab, label, tag) in nav_items {
                    if theme::sidebar_nav_item(ui, label, tag, self.active_tab == tab).clicked() {
                        self.active_tab = tab;
                    }
                    ui.add_space(2.0);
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
                    Frame::new()
                        .fill(palette::BG_SELECTED)
                        .stroke(Stroke::new(1.0, palette::ACCENT_WINE_BRIGHT))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::same(10))
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new(tr(lang, "JOB ATIVO", "ACTIVE JOB"))
                                    .size(10.0)
                                    .color(palette::ACCENT_WINE_SOFT)
                                    .strong(),
                            );
                            ui.label(
                                RichText::new(&job_title)
                                    .size(12.0)
                                    .color(palette::TEXT_PRIMARY)
                                    .strong(),
                            );
                            ui.label(
                                RichText::new(format!("{} • {:.0}s", self.job_stage, elapsed))
                                    .size(11.0)
                                    .color(palette::TEXT_SECONDARY),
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
                        });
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
                    Frame::new()
                        .fill(palette::BG_SURFACE)
                        .stroke(Stroke::new(1.0, palette::BORDER_SUBTLE))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::same(8))
                        .show(ui, |ui| {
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
                        });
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

        theme::toolbar_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 1.0;
                    ui.label(
                        RichText::new(title)
                            .size(16.5)
                            .color(palette::TEXT_PRIMARY)
                            .strong(),
                    );
                    ui.label(
                        RichText::new(subtitle)
                            .size(11.5)
                            .color(palette::TEXT_SECONDARY),
                    );
                });

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if let Some(handle) = &self.active_job {
                        if theme::danger_button(ui, self.t("Cancelar Job", "Cancel Job")).clicked() {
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
                Frame::new()
                    .fill(Color32::from_rgba_unmultiplied(col.r(), col.g(), col.b(), 20))
                    .stroke(Stroke::new(
                        1.0,
                        Color32::from_rgba_unmultiplied(col.r(), col.g(), col.b(), 90),
                    ))
                    .corner_radius(CornerRadius::same(6))
                    .inner_margin(Margin::symmetric(10, 5))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(msg).size(12.0).color(col));
                        });
                    });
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
        theme::hero_card_frame().show(ui, |ui| {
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

            ui.horizontal_wrapped(|ui| {
                ui.checkbox(
                    &mut self.use_base_iso_for_fast_patch,
                    tr(
                        lang,
                        "Forçar patch a partir da Base ISO (ignora Target ISO existente)",
                        "Force patch from Base ISO (ignore existing Target ISO)",
                    ),
                );
            });

            ui.add_space(6.0);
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
                    if theme::violet_button(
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
                            self.report_ui_error(format!("Failed saving config before Full Build: {e}"));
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
        });

        ui.add_space(10.0);

        // Paths Card
        theme::card_frame().show(ui, |ui| {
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

            egui::Grid::new("dashboard_paths_grid")
                .num_columns(3)
                .spacing([8.0, 8.0])
                .show(ui, |ui| {
                    let browse_lbl = tr(lang, "Selecionar", "Browse");
                    changed |= path_picker_row(
                        ui,
                        "Work Root",
                        &mut self.work_root_buf,
                        true,
                        browse_lbl,
                    );
                    ui.end_row();

                    changed |= path_picker_row(
                        ui,
                        tr(lang, "Base ISO", "Base ISO"),
                        &mut self.source_iso_buf,
                        false,
                        browse_lbl,
                    );
                    ui.end_row();

                    changed |= path_picker_row(
                        ui,
                        tr(lang, "Target ISO", "Target ISO"),
                        &mut self.target_iso_buf,
                        false,
                        browse_lbl,
                    );
                    ui.end_row();

                    changed |= path_picker_row(
                        ui,
                        "Output Dir",
                        &mut self.output_dir_buf,
                        true,
                        browse_lbl,
                    );
                    ui.end_row();
                });

            if changed {
                self.refresh_workspace_data();
            }
        });

        ui.add_space(10.0);

        // Toolchain Detection Card
        theme::card_frame().show(ui, |ui| {
            theme::section_header(
                ui,
                self.t("Toolchain Detectado", "Detected Deployment Toolchain"),
                Some(self.t(
                    "Ferramentas Windows ADK, DISM, wimlib-imagex e ViVeTool descobertas automaticamente.",
                    "Windows ADK, DISM, wimlib-imagex and ViVeTool discovered automatically.",
                )),
            );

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

                if !wimlib_ok
                    && theme::secondary_button(
                        ui,
                        self.t("Baixar wimlib no Catálogo", "Get wimlib in Catalog"),
                    )
                    .clicked()
                {
                    self.active_tab = StudioTab::Payloads;
                }
            });

            ui.add_space(6.0);
            egui::Grid::new("tool_paths_details")
                .num_columns(2)
                .spacing([12.0, 4.0])
                .show(ui, |ui| {
                    let rows = [
                        ("DISM", self.tools.dism.display().to_string()),
                        (
                            "oscdimg.exe",
                            self.tools
                                .oscdimg
                                .as_ref()
                                .map(|p| p.display().to_string())
                                .unwrap_or_else(|| "Not found (install Windows ADK or place oscdimg.exe in work_root)".to_string()),
                        ),
                        (
                            "wimlib-imagex",
                            self.tools
                                .wimlib
                                .as_ref()
                                .map(|p| p.display().to_string())
                                .unwrap_or_else(|| "Not found (available via Apps & Payloads catalog)".to_string()),
                        ),
                        (
                            "ViVeTool",
                            self.tools
                                .vivetool
                                .as_ref()
                                .map(|p| p.display().to_string())
                                .unwrap_or_else(|| "Not found under ProgramData\\DarkSkull\\Tools\\ViVeTool".to_string()),
                        ),
                    ];
                    for (name, path) in rows {
                        ui.label(RichText::new(name).size(12.0).color(palette::TEXT_SECONDARY).strong());
                        ui.label(RichText::new(path).size(11.5).monospace().color(palette::TEXT_MUTED));
                        ui.end_row();
                    }
                });
        });

        if let Some(summary) = &self.last_summary {
            ui.add_space(10.0);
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

        Frame::new()
            .fill(palette::BG_INPUT)
            .stroke(Stroke::new(1.0, palette::BORDER_SUBTLE))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::same(10))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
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
            });
    }

    // -------------------------------------------------------------------------
    // Tab 2: Tweaks & Dark Skull v3.4 (All 27 FeatureToggles)
    // -------------------------------------------------------------------------
    fn render_tweaks_tab(&mut self, ui: &mut Ui) {
        let busy = self.active_job.is_some();

        // Action Bar
        theme::toolbar_frame().show(ui, |ui| {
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

        ui.add_space(10.0);

        let lang = self.lang();
        // Enforce MANTIDOS invariants strictly in UI state
        self.cfg.features.keep_xbox_diagtrack = true;
        self.cfg.features.keep_default_mouse_accel = true;

        ui.columns(2, |cols| {
            // Card 1: Boot & Edition
            theme::card_frame().show(&mut cols[0], |ui| {
                theme::section_header(
                    ui,
                    tr(lang, "1. Boot, Edição & Layout $OEM$", "1. Boot, Edition & $OEM$ Layout"),
                    Some(tr(
                        lang,
                        "Configuração do Autounattend, ei.cfg e redução para Rufus 8 GB.",
                        "Autounattend, ei.cfg channel lock and Rufus 8 GB ISO trimming.",
                    )),
                );
                toggle_row(
                    ui,
                    &mut self.cfg.features.oem_pro_ei_cfg,
                    tr(lang, "ei.cfg Pro OEM + Canal Retail/OEM", "ei.cfg Windows 11 Pro OEM lock"),
                    "oem_pro_ei_cfg",
                );
                toggle_row(
                    ui,
                    &mut self.cfg.features.bypass_nro_oobe,
                    tr(
                        lang,
                        "BypassNRO & OOBE offline (conta local sem telemetria)",
                        "BypassNRO & Offline OOBE (local account ready)",
                    ),
                    "bypass_nro_oobe",
                );
                toggle_row(
                    ui,
                    &mut self.cfg.features.classic_menu_specialize,
                    tr(
                        lang,
                        "Menu de Contexto Clássico 26H2 (specialize)",
                        "Win11 26H2 Classic Context Menu (specialize)",
                    ),
                    "classic_menu_specialize",
                );
                toggle_row(
                    ui,
                    &mut self.cfg.features.trim_iso_bloat_for_8gb,
                    tr(
                        lang,
                        "Remover bloat da mídia ISO (support/upgrade/lang) p/ 8 GB",
                        "Trim ISO media bloat (support/upgrade/extra langs) for 8 GB",
                    ),
                    "trim_iso_bloat_for_8gb",
                );
                toggle_row(
                    ui,
                    &mut self.cfg.features.use_oem_fast_patch_layout,
                    tr(
                        lang,
                        "Usar layout $OEM$ Fast Patch (~45s sem remontar ESD)",
                        "Use $OEM$ Fast Patch layout (~45s without remounting ESD)",
                    ),
                    "use_oem_fast_patch_layout",
                );
            });

            cols[0].add_space(10.0);

            // Card 2: Offline Updates & Essentials
            theme::card_frame().show(&mut cols[0], |ui| {
                theme::section_header(
                    ui,
                    tr(lang, "2. Updates Offline & Essenciais", "2. Offline Updates & Essentials"),
                    Some(tr(
                        lang,
                        "Integração DISM em Full Build: LCU 26H2, .NET, Defender e WinGet.",
                        "DISM Full Build slipstreaming: LCU 26H2, .NET, Defender and WinGet.",
                    )),
                );
                toggle_row(
                    ui,
                    &mut self.cfg.features.slipstream_lcu_26h2,
                    tr(
                        lang,
                        "Integrar LCU 26H2 (Build 26300.10251 .msu)",
                        "Slipstream LCU 26H2 (Build 26300.10251 .msu)",
                    ),
                    "slipstream_lcu_26h2",
                );
                toggle_row(
                    ui,
                    &mut self.cfg.features.slipstream_dotnet_cu,
                    tr(
                        lang,
                        "Integrar .NET Cumulative Update (.msu/.cab)",
                        "Slipstream .NET Cumulative Update (.msu/.cab)",
                    ),
                    "slipstream_dotnet_cu",
                );
                toggle_row(
                    ui,
                    &mut self.cfg.features.slipstream_defender_kit,
                    tr(
                        lang,
                        "Integrar Microsoft Defender Offline Kit",
                        "Slipstream Microsoft Defender Offline Kit",
                    ),
                    "slipstream_defender_kit",
                );
                toggle_row(
                    ui,
                    &mut self.cfg.features.provision_winget_offline,
                    tr(
                        lang,
                        "Provisionar WinGet v1.30.320 Offline (.msixbundle + License)",
                        "Provision WinGet v1.30.320 Offline (.msixbundle + License)",
                    ),
                    "provision_winget_offline",
                );
                toggle_row(
                    ui,
                    &mut self.cfg.features.win_sxs_reset_base,
                    tr(
                        lang,
                        "DISM /Cleanup-Image /StartComponentCleanup /ResetBase",
                        "DISM /Cleanup-Image /StartComponentCleanup /ResetBase",
                    ),
                    "win_sxs_reset_base",
                );
            });

            // Card 3: Pre-OOBE & Preinstalled Apps
            theme::card_frame().show(&mut cols[1], |ui| {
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
                    &mut self.cfg.features.pre_oobe_vc_chrome_winrar,
                    tr(
                        lang,
                        "Pre-OOBE: VC++ Runtimes, Chrome Enterprise & WinRAR",
                        "Pre-OOBE: VC++ Runtimes, Chrome Enterprise & WinRAR",
                    ),
                    "pre_oobe_vc_chrome_winrar",
                );
                toggle_row(
                    ui,
                    &mut self.cfg.features.pre_oobe_sharex,
                    tr(
                        lang,
                        "Pre-OOBE: ShareX x64 (captura/screenshot)",
                        "Pre-OOBE: ShareX x64 (capture/screenshot)",
                    ),
                    "pre_oobe_sharex",
                );
                toggle_row(
                    ui,
                    &mut self.cfg.features.preinstall_ghost_uninstaller,
                    tr(
                        lang,
                        "Pré-instalar Ghost Uninstaller (Obsidian Dark)",
                        "Preinstall Ghost Uninstaller (Obsidian Dark)",
                    ),
                    "preinstall_ghost_uninstaller",
                );
                toggle_row(
                    ui,
                    &mut self.cfg.features.preinstall_win_memory_cleaner,
                    tr(
                        lang,
                        "Pré-instalar WinMemoryCleaner",
                        "Preinstall WinMemoryCleaner",
                    ),
                    "preinstall_win_memory_cleaner",
                );
                toggle_row(
                    ui,
                    &mut self.cfg.features.chrome_default_browser_pre_oobe,
                    tr(
                        lang,
                        "Chrome como Navegador Padrão no Pre-OOBE (DefaultApps)",
                        "Set Chrome Default Browser Pre-OOBE (DefaultApps)",
                    ),
                    "chrome_default_browser_pre_oobe",
                );
                toggle_row(
                    ui,
                    &mut self.cfg.features.vmware_nat_nbns_fix,
                    tr(
                        lang,
                        "VMware NAT / NBNS Fix (Fix-VMwareNat.ps1)",
                        "VMware NAT / NBNS Fix (Fix-VMwareNat.ps1)",
                    ),
                    "vmware_nat_nbns_fix",
                );
            });

            cols[1].add_space(10.0);

            // Card 4: Shell, Privacy & RTX 4060 Gaming (+ Locked MANTIDOS Safelist)
            theme::card_frame().show(&mut cols[1], |ui| {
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
                Frame::new()
                    .fill(Color32::from_rgba_unmultiplied(16, 185, 129, 18))
                    .stroke(Stroke::new(
                        1.0,
                        Color32::from_rgba_unmultiplied(16, 185, 129, 85),
                    ))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::same(8))
                    .show(ui, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            theme::status_pill(
                                ui,
                                tr(lang, "MANTIDO • BLOQUEADO", "MANTIDO • LOCKED"),
                                palette::SUCCESS,
                            );
                            ui.label(
                                RichText::new(tr(
                                    lang,
                                    "Xbox / DiagTrack preservado (keep_xbox_diagtrack = true)",
                                    "Xbox / DiagTrack preserved (keep_xbox_diagtrack = true)",
                                ))
                                .size(12.0)
                                .color(palette::TEXT_PRIMARY),
                            );
                        });
                        ui.add_space(4.0);
                        ui.horizontal_wrapped(|ui| {
                            theme::status_pill(
                                ui,
                                tr(lang, "MANTIDO • BLOQUEADO", "MANTIDO • LOCKED"),
                                palette::SUCCESS,
                            );
                            ui.label(
                                RichText::new(tr(
                                    lang,
                                    "Aceleração padrão do mouse preservada (keep_default_mouse_accel = true)",
                                    "Default Mouse Accel preserved (keep_default_mouse_accel = true)",
                                ))
                                .size(12.0)
                                .color(palette::TEXT_PRIMARY),
                            );
                        });
                    });

                ui.add_space(6.0);

                toggle_row(
                    ui,
                    &mut self.cfg.features.remove_edge_keep_webview2,
                    tr(
                        lang,
                        "Remover Microsoft Edge mantendo WebView2 Runtime",
                        "Remove Microsoft Edge while keeping WebView2 Runtime",
                    ),
                    "remove_edge_keep_webview2",
                );
                toggle_row(
                    ui,
                    &mut self.cfg.features.remove_onedrive_full,
                    tr(
                        lang,
                        "Remover OneDrive completamente (Setup + Run)",
                        "Remove OneDrive completely (Setup + Run)",
                    ),
                    "remove_onedrive_full",
                );
                toggle_row(
                    ui,
                    &mut self.cfg.features.debloat_19_appx_caps_feats,
                    tr(
                        lang,
                        "Debloat 19 AppX / Capabilities / Optional Features",
                        "Debloat 19 AppX / Capabilities / Optional Features",
                    ),
                    "debloat_19_appx_caps_feats",
                );
                toggle_row(
                    ui,
                    &mut self.cfg.features.winrt_4k_lockscreen_spotlight_off,
                    tr(
                        lang,
                        "Lockscreen WinRT 4K + Windows Spotlight desativado",
                        "WinRT 4K Lockscreen + Windows Spotlight disabled",
                    ),
                    "winrt_4k_lockscreen_spotlight_off",
                );
                toggle_row(
                    ui,
                    &mut self.cfg.features.rtx_4060_hags_vrr_windowed,
                    tr(
                        lang,
                        "RTX 4060: HAGS + VRR + Otimizações Modo Janela",
                        "RTX 4060: HAGS + VRR + Windowed Game Optimizations",
                    ),
                    "rtx_4060_hags_vrr_windowed",
                );
                toggle_row(
                    ui,
                    &mut self.cfg.features.chrome_slim_policies,
                    tr(
                        lang,
                        "Políticas Chrome Slim (sem AI/Promo/Background)",
                        "Chrome Slim Policies (no AI/Promo/Background)",
                    ),
                    "chrome_slim_policies",
                );
                toggle_row(
                    ui,
                    &mut self.cfg.features.anti_bitlocker_no_reserved_storage,
                    tr(
                        lang,
                        "Anti-BitLocker automático + Sem Reserved Storage",
                        "Prevent auto-BitLocker + Disable Reserved Storage",
                    ),
                    "anti_bitlocker_no_reserved_storage",
                );
                toggle_row(
                    ui,
                    &mut self.cfg.features.cloudflare_dns_ipv4_ipv6_doh,
                    tr(
                        lang,
                        "Cloudflare DNS IPv4/IPv6 + DoH (1.1.1.1 / 1.0.0.1)",
                        "Cloudflare DNS IPv4/IPv6 + DoH (1.1.1.1 / 1.0.0.1)",
                    ),
                    "cloudflare_dns_ipv4_ipv6_doh",
                );
                toggle_row(
                    ui,
                    &mut self.cfg.features.ai_stack_clean_npm_autostart,
                    tr(
                        lang,
                        "AI Stack limpo + npm autostart sem bloat",
                        "Clean AI Stack + npm autostart setup",
                    ),
                    "ai_stack_clean_npm_autostart",
                );
            });
        });
    }

    // -------------------------------------------------------------------------
    // Tab 3: Apps & Payloads + Official Catalog Downloader
    // -------------------------------------------------------------------------
    fn render_payloads_tab(&mut self, ui: &mut Ui) {
        let busy = self.active_job.is_some();
        let lang = self.lang();
        let mut pending_download: Option<String> = None;

        // Official Catalog Downloader Cards
        theme::card_frame().show(ui, |ui| {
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

            ui.columns(2, |cols| {
                for (idx, asset) in self.catalog_assets.iter().enumerate() {
                    let col = &mut cols[idx % 2];
                    let staged_size = asset_status(&self.cfg, asset);

                    Frame::new()
                        .fill(palette::BG_ELEVATED)
                        .stroke(Stroke::new(1.0, palette::BORDER_SUBTLE))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::same(10))
                        .show(col, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(asset.name)
                                        .size(13.5)
                                        .color(palette::TEXT_PRIMARY)
                                        .strong(),
                                );
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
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
                            });

                            ui.add_space(3.0);
                            ui.label(
                                RichText::new(asset.description)
                                    .size(11.5)
                                    .color(palette::TEXT_SECONDARY),
                            );
                            ui.add_space(3.0);
                            ui.label(
                                RichText::new(format!(
                                    "{} -> {}",
                                    asset.source_label, asset.target_rel_path
                                ))
                                .size(10.5)
                                .monospace()
                                .color(palette::TEXT_MUTED),
                            );
                            ui.add_space(6.0);

                            ui.horizontal(|ui| {
                                ui.add_enabled_ui(!busy, |ui| {
                                    let btn_lbl = if staged_size.is_some() {
                                        tr(lang, "Atualizar", "Update")
                                    } else {
                                        tr(lang, "Baixar", "Download")
                                    };
                                    if theme::accent_button(ui, btn_lbl).clicked() {
                                        pending_download = Some(asset.id.to_string());
                                    }
                                });
                            });
                        });
                    col.add_space(8.0);
                }
            });
        });

        if let Some(asset_id) = pending_download {
            self.start_job(StudioJob::DownloadCatalogAsset { asset_id }, true);
        }

        ui.add_space(10.0);

        // Live payload-manifest.json Table
        theme::card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                theme::section_header(
                    ui,
                    "payload-manifest.json",
                    Some(self.t(
                        "Instaladores offline verificados para SetupComplete / Pre-OOBE / Post-OOBE.",
                        "Offline installers verified for SetupComplete / Pre-OOBE / Post-OOBE.",
                    )),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if theme::secondary_button(ui, self.t("Recarregar", "Reload")).clicked() {
                        self.refresh_manifest();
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

            if let Some(err) = &self.manifest_error {
                ui.label(RichText::new(err).color(palette::WARNING).size(12.0));
            } else if let Some(manifest) = &self.manifest {
                ui.label(
                    RichText::new(format!(
                        "Schema v{} • {} • {}",
                        manifest.schema_version, manifest.edition, manifest.created_at
                    ))
                    .size(11.5)
                    .color(palette::TEXT_MUTED),
                );
                ui.add_space(6.0);

                ScrollArea::horizontal().show(ui, |ui| {
                    egui::Grid::new("payload_manifest_table")
                        .num_columns(7)
                        .striped(true)
                        .spacing([12.0, 6.0])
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
                                ui.label(RichText::new(&item.phase).size(11.5).color(palette::TEXT_SECONDARY));
                                ui.label(RichText::new(&item.profile).size(11.5).color(palette::TEXT_MUTED));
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
    // Tab 4: Updates & WIM/ESD Engine (wimlib + DISM)
    // -------------------------------------------------------------------------
    fn render_wim_engine_tab(&mut self, ui: &mut Ui) {
        let busy = self.active_job.is_some();
        let lang = self.lang();

        // 1. Fast ISO / WIM / ESD Inspector (<1s)
        theme::hero_card_frame().show(ui, |ui| {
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

            ui.horizontal(|ui| {
                ui.add(
                    TextEdit::singleline(&mut self.inspect_path_buf)
                        .desired_width((ui.available_width() - 230.0).max(160.0))
                        .font(egui::TextStyle::Monospace),
                );

                if theme::secondary_button(ui, self.t("Arquivo…", "Browse…")).clicked() {
                    if let Some(p) = rfd::FileDialog::new()
                        .add_filter("Windows ISO / WIM / ESD", &["iso", "wim", "esd"])
                        .pick_file()
                    {
                        self.inspect_path_buf = p.display().to_string();
                    }
                }

                let inspecting = self.inspect_rx.is_some();
                ui.add_enabled_ui(!inspecting, |ui| {
                    let lbl = if inspecting {
                        self.t("Lendo…", "Reading…")
                    } else {
                        self.t("Inspecionar (<1s)", "Inspect (<1s)")
                    };
                    if theme::accent_button(ui, lbl).clicked() {
                        self.trigger_inspect();
                    }
                });
            });

            if let Some(err) = &self.inspect_error {
                ui.add_space(6.0);
                ui.label(RichText::new(err).color(palette::DANGER_BRIGHT).size(12.0));
            }

            if let Some(summary) = &self.inspected_wim {
                ui.add_space(8.0);
                ui.horizontal_wrapped(|ui| {
                    theme::status_pill(
                        ui,
                        &format!("{} {}", self.t("Compressão:", "Compression:"), summary.compression),
                        palette::ACCENT_VIOLET,
                    );
                    theme::status_pill(
                        ui,
                        &format!("{} {}", self.t("Arquivo:", "File:"), format_bytes(summary.file_bytes)),
                        palette::ACCENT_WINE_SOFT,
                    );
                    theme::status_pill(
                        ui,
                        &format!("{} {}", summary.images.len(), self.t("índices", "indexes")),
                        palette::SUCCESS,
                    );
                });

                ui.add_space(6.0);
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
                            ui.label(RichText::new(img.index.to_string()).strong().color(palette::TEXT_PRIMARY));
                            ui.label(RichText::new(&img.name).color(palette::TEXT_PRIMARY))
                                .on_hover_text(&img.description);
                            ui.label(RichText::new(&img.version).monospace().color(palette::TEXT_SECONDARY));
                            ui.label(RichText::new(&img.architecture).color(palette::TEXT_SECONDARY));
                            ui.label(RichText::new(format_bytes(img.total_bytes)).color(palette::TEXT_PRIMARY));
                            ui.end_row();
                        }
                    });
            }
        });

        ui.add_space(10.0);

        ui.columns(2, |cols| {
            // 2. Instant WIM Inject (~2s, No Mount!)
            theme::card_frame().show(&mut cols[0], |ui| {
                theme::section_header(
                    ui,
                    self.t(
                        "Injeção Instantânea no WIM (~2s, Sem Montar!)",
                        "Instant WIM Inject (~2s, No Mount!)",
                    ),
                    Some(self.t(
                        "Executa wimlib-imagex update para injetar pastas em segundos.",
                        "Runs wimlib-imagex update to inject folders into a WIM index in seconds.",
                    )),
                );

                egui::Grid::new("wim_inject_grid")
                    .num_columns(3)
                    .spacing([6.0, 6.0])
                    .show(ui, |ui| {
                        let browse_lbl = tr(lang, "Abrir", "Browse");
                        let _ = path_picker_row(
                            ui,
                            "WIM",
                            &mut self.inject_wim_path,
                            false,
                            browse_lbl,
                        );
                        ui.end_row();

                        ui.label(RichText::new("Index").size(12.0).color(palette::TEXT_SECONDARY));
                        ui.add(egui::DragValue::new(&mut self.inject_index).range(1..=32));
                        ui.label("");
                        ui.end_row();

                        let _ = path_picker_row(
                            ui,
                            tr(lang, "Pasta Origem", "Source Dir"),
                            &mut self.inject_src_dir,
                            true,
                            browse_lbl,
                        );
                        ui.end_row();

                        ui.label(RichText::new(tr(lang, "Destino WIM", "Dest in WIM")).size(12.0).color(palette::TEXT_SECONDARY));
                        ui.add(
                            TextEdit::singleline(&mut self.inject_dest_in_wim)
                                .desired_width(210.0)
                                .font(egui::TextStyle::Monospace),
                        );
                        ui.label("");
                        ui.end_row();
                    });

                ui.add_space(8.0);
                ui.add_enabled_ui(!busy, |ui| {
                    if theme::accent_button(
                        ui,
                        self.t("Injetar Pasta no WIM (~2s)", "Inject Directory (~2s)"),
                    )
                    .clicked()
                    {
                        self.start_job(
                            StudioJob::WimInjectDir {
                                wim_path: PathBuf::from(self.inject_wim_path.trim()),
                                index: self.inject_index,
                                src_dir: PathBuf::from(self.inject_src_dir.trim()),
                                dest_in_wim: self.inject_dest_in_wim.trim().to_string(),
                            },
                            true,
                        );
                    }
                });
            });

            // 3. Fast Multi-Threaded ESD Export (wimlib --solid)
            theme::card_frame().show(&mut cols[1], |ui| {
                theme::section_header(
                    ui,
                    self.t(
                        "Exportação ESD Multithread (wimlib --solid)",
                        "Fast Multi-Threaded ESD Export (wimlib --solid)",
                    ),
                    Some(self.t(
                        "Compressão sólida LZMS acelerada por múltiplas threads (vs DISM 60 min).",
                        "Multi-threaded LZMS solid compression (replaces slow 60-minute DISM export).",
                    )),
                );

                egui::Grid::new("wim_export_grid")
                    .num_columns(3)
                    .spacing([6.0, 6.0])
                    .show(ui, |ui| {
                        let browse_lbl = tr(lang, "Abrir", "Browse");
                        let _ = path_picker_row(
                            ui,
                            tr(lang, "WIM Origem", "Source WIM"),
                            &mut self.export_wim_path,
                            false,
                            browse_lbl,
                        );
                        ui.end_row();

                        ui.label(RichText::new("Index").size(12.0).color(palette::TEXT_SECONDARY));
                        ui.add(egui::DragValue::new(&mut self.export_index).range(1..=32));
                        ui.label("");
                        ui.end_row();

                        ui.label(RichText::new("Threads").size(12.0).color(palette::TEXT_SECONDARY));
                        ui.add(egui::Slider::new(&mut self.cfg.features.wimlib_threads, 1..=32));
                        ui.label("");
                        ui.end_row();

                        ui.label(RichText::new(self.t("Saída .esd", "Output .esd")).size(12.0).color(palette::TEXT_SECONDARY));
                        ui.add(
                            TextEdit::singleline(&mut self.export_out_esd)
                                .desired_width(210.0)
                                .font(egui::TextStyle::Monospace),
                        );
                        if theme::secondary_button(ui, self.t("Salvar como", "Save as")).clicked() {
                            if let Some(p) = rfd::FileDialog::new()
                                .add_filter("Windows ESD", &["esd"])
                                .set_file_name("install.esd")
                                .save_file()
                            {
                                self.export_out_esd = p.display().to_string();
                            }
                        }
                        ui.end_row();
                    });

                ui.add_space(8.0);
                ui.add_enabled_ui(!busy, |ui| {
                    if theme::violet_button(
                        ui,
                        self.t("Exportar ESD (--solid)", "Export Solid ESD (--solid)"),
                    )
                    .clicked()
                    {
                        self.start_job(
                            StudioJob::WimExportEsd {
                                wim_path: PathBuf::from(self.export_wim_path.trim()),
                                index: self.export_index,
                                out_esd: PathBuf::from(self.export_out_esd.trim()),
                            },
                            true,
                        );
                    }
                });
            });
        });

        ui.add_space(10.0);

        // 4. Staged Offline Updates Summary (Updates\)
        theme::card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                theme::section_header(
                    ui,
                    self.t("Updates Offline Detectados (Updates\\)", "Staged Offline Updates (Updates\\)"),
                    Some(self.t(
                        "Pacotes LCU, .NET, Defender e WinGet encontrados no diretório de staging.",
                        "LCU, .NET, Defender and WinGet packages detected in staging.",
                    )),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if theme::secondary_button(ui, self.t("Atualizar Lista", "Refresh")).clicked() {
                        self.refresh_staged_updates();
                    }
                });
            });

            if self.staged_updates.is_empty() {
                ui.label(
                    RichText::new(format!(
                        "{}: {}",
                        self.t("Nenhum pacote detectado em", "No packages detected under"),
                        self.cfg.updates_dir().display()
                    ))
                    .size(12.0)
                    .color(palette::TEXT_MUTED),
                );
            } else {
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
                            ui.label(RichText::new(rel).monospace().size(11.5).color(palette::TEXT_PRIMARY));
                            ui.label(RichText::new(format_bytes(*bytes)).size(11.5).color(palette::TEXT_SECONDARY));
                            ui.end_row();
                        }
                    });
            }
        });
    }

    // -------------------------------------------------------------------------
    // Tab 5: Built-in Script & Config Editor (Strict BOM / CRLF)
    // -------------------------------------------------------------------------
    fn render_script_editor_tab(&mut self, ui: &mut Ui) {
        let busy = self.active_job.is_some();

        ui.columns(2, |cols| {
            // Left column: Script catalog list
            cols[0].set_max_width(340.0);
            theme::card_frame().show(&mut cols[0], |ui| {
                ui.horizontal(|ui| {
                    theme::section_header(
                        ui,
                        self.t("Catálogo de Scripts", "Script Catalog"),
                        Some(self.t("Regras BOM/CRLF ao vivo", "Live BOM/CRLF status")),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if theme::secondary_button(ui, self.t("Sync", "Sync")).clicked() {
                            self.sync_staging_now();
                        }
                    });
                });

                ScrollArea::vertical().max_height(560.0).show(ui, |ui| {
                    for idx in 0..self.script_items.len() {
                        let selected = idx == self.selected_script_idx;
                        let item = &self.script_items[idx];
                        let rule = if item.requires_bom {
                            "BOM+CRLF"
                        } else {
                            "NoBOM+CRLF"
                        };
                        let (badge_txt, badge_col) = match item.state {
                            ScriptEncodingState::Compliant => (rule, palette::SUCCESS),
                            ScriptEncodingState::Missing => (
                                self.t("Ausente", "Missing"),
                                palette::TEXT_MUTED,
                            ),
                            ScriptEncodingState::NeedsBomFix => ("BOM!", palette::WARNING),
                            ScriptEncodingState::NeedsLfFix => ("LF!", palette::WARNING),
                            ScriptEncodingState::InvalidUtf8 => ("UTF8!", palette::DANGER_BRIGHT),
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

                        if resp.clicked() && idx != self.selected_script_idx {
                            if self.editor_dirty {
                                self.pending_switch_idx = Some(idx);
                            } else {
                                self.selected_script_idx = idx;
                                self.load_selected_script();
                            }
                        }
                        ui.add_space(4.0);
                    }
                });
            });

            // Right column: Monospace editor
            theme::card_frame().show(&mut cols[1], |ui| {
                let selected_meta = self.script_items.get(self.selected_script_idx);
                if let Some(item) = selected_meta {
                    let dirty_mark = if self.editor_dirty { " *" } else { "" };
                    let expected_rule = if item.requires_bom {
                        "UTF-8 BOM + CRLF (.ps1)"
                    } else {
                        "UTF-8 No-BOM + CRLF"
                    };

                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(format!("{}{}", item.label, dirty_mark))
                                .size(14.0)
                                .color(palette::TEXT_PRIMARY)
                                .strong(),
                        );
                        theme::status_pill(ui, expected_rule, palette::ACCENT_VIOLET);
                        if !self.editor_file_exists {
                            theme::status_pill(
                                ui,
                                self.t("Novo arquivo ao salvar", "New file on save"),
                                palette::WARNING,
                            );
                        }
                    });
                    ui.label(
                        RichText::new(item.path.display().to_string())
                            .size(11.0)
                            .monospace()
                            .color(palette::TEXT_MUTED),
                    );
                }

                if let Some(target_idx) = self.pending_switch_idx {
                    ui.add_space(6.0);
                    Frame::new()
                        .fill(palette::BG_SELECTED)
                        .stroke(Stroke::new(1.0, palette::WARNING))
                        .corner_radius(CornerRadius::same(6))
                        .inner_margin(Margin::same(8))
                        .show(ui, |ui| {
                            ui.horizontal_wrapped(|ui| {
                                ui.label(
                                    RichText::new(self.t(
                                        "Existem alterações não salvas. Descartar?",
                                        "Unsaved edits exist. Discard and switch?",
                                    ))
                                    .color(palette::WARNING)
                                    .size(12.0),
                                );
                                if theme::danger_button(ui, self.t("Descartar", "Discard")).clicked() {
                                    self.selected_script_idx = target_idx;
                                    self.load_selected_script();
                                }
                                if theme::secondary_button(ui, self.t("Cancelar", "Cancel")).clicked() {
                                    self.pending_switch_idx = None;
                                }
                            });
                        });
                }

                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    if theme::accent_button(
                        ui,
                        self.t("Salvar (BOM/CRLF estrito)", "Save (Strict BOM/CRLF)"),
                    )
                    .clicked()
                    {
                        match self.save_selected_script() {
                            Ok(p) => {
                                self.status_banner = Some((
                                    true,
                                    format!(
                                        "{}: {}",
                                        self.t("Salvo com BOM/CRLF estrito em", "Saved strictly to"),
                                        p.display()
                                    ),
                                ));
                            }
                            Err(e) => self.status_banner = Some((false, e)),
                        }
                    }

                    if theme::secondary_button(ui, self.t("Recarregar", "Reload")).clicked() {
                        self.load_selected_script();
                    }

                    ui.add_enabled_ui(!busy, |ui| {
                        if theme::violet_button(
                            ui,
                            self.t(
                                "Salvar & Fast Patch ISO (~45s)",
                                "Save & Fast Patch ISO (~45s)",
                            ),
                        )
                        .clicked()
                        {
                            self.save_script_and_fast_patch();
                        }
                    });

                    let line_count = self.editor_text.lines().count().max(1);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!(
                                "{} {} • {} chars",
                                line_count,
                                self.t("linhas", "lines"),
                                self.editor_text.len()
                            ))
                            .size(11.5)
                            .color(palette::TEXT_MUTED),
                        );
                    });
                });

                ui.add_space(6.0);
                ScrollArea::both().max_height(500.0).show(ui, |ui| {
                    let resp = ui.add(
                        TextEdit::multiline(&mut self.editor_text)
                            .font(egui::TextStyle::Monospace)
                            .code_editor()
                            .desired_rows(28)
                            .desired_width(f32::INFINITY),
                    );
                    if resp.changed() {
                        self.editor_dirty = true;
                    }
                });
            });
        });
    }

    // -------------------------------------------------------------------------
    // Tab 6: Preflight & DISM Rescue
    // -------------------------------------------------------------------------
    fn render_preflight_tab(&mut self, ui: &mut Ui) {
        let busy = self.active_job.is_some();

        ui.columns(2, |cols| {
            // Preflight Card
            theme::card_frame().show(&mut cols[0], |ui| {
                theme::section_header(
                    ui,
                    self.t("Validação Preflight Dark Skull v3.4", "Dark Skull v3.4 Preflight"),
                    Some(self.t(
                        "Valida ferramentas, sintaxe PowerShell, UTF-8 BOM/CRLF, manifesto e limites Rufus 8 GB.",
                        "Checks tools, PowerShell syntax, UTF-8 BOM/CRLF, manifest and Rufus 8 GB gate.",
                    )),
                );
                ui.horizontal_wrapped(|ui| {
                    ui.add_enabled_ui(!busy, |ui| {
                        if theme::accent_button(
                            ui,
                            self.t("Preflight Rápido", "Run Quick Preflight"),
                        )
                        .clicked()
                        {
                            self.sync_cfg_paths_from_buffers();
                            self.start_job(
                                StudioJob::RunPreflight {
                                    verify_hashes: false,
                                },
                                false,
                            );
                        }
                        if theme::violet_button(
                            ui,
                            self.t("Preflight Completo (+ SHA-256)", "Run Full Preflight (+ SHA-256)"),
                        )
                        .clicked()
                        {
                            self.sync_cfg_paths_from_buffers();
                            self.start_job(
                                StudioJob::RunPreflight {
                                    verify_hashes: true,
                                },
                                false,
                            );
                        }
                    });
                });
            });

            // Emergency DISM Rescue Card
            theme::hero_card_frame().show(&mut cols[1], |ui| {
                theme::section_header(
                    ui,
                    self.t(
                        "Resgate Emergencial: Mounts & Hives DISM",
                        "Rescue Stale DISM Mounts & Hives",
                    ),
                    Some(self.t(
                        "Descarta mounts travados, executa Cleanup-Mountpoints, descarrega hives W11Dark* e desmonta ISOs presas.",
                        "Discards hung DISM mounts, runs Cleanup-Mountpoints, unloads W11Dark* hives and dismounts stuck ISOs.",
                    )),
                );
                ui.add_enabled_ui(!busy, |ui| {
                    if theme::danger_button(
                        ui,
                        self.t(
                            "Executar Resgate DISM & Hives",
                            "Rescue Stale DISM Mounts & Hives",
                        ),
                    )
                    .clicked()
                    {
                        self.sync_cfg_paths_from_buffers();
                        self.start_job(StudioJob::RescueDism, true);
                    }
                });
            });
        });

        ui.add_space(10.0);

        // Checklist Results Table
        theme::card_frame().show(ui, |ui| {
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

                    let (iso_label, iso_col) = match (report.target_iso_bytes, report.target_iso_fits_8gb) {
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
                ScrollArea::horizontal().show(ui, |ui| {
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
                                ui.label(RichText::new(&item.category).size(12.0).color(palette::TEXT_SECONDARY));
                                ui.label(
                                    RichText::new(&item.name)
                                        .size(12.0)
                                        .color(palette::TEXT_PRIMARY)
                                        .strong(),
                                );
                                ui.label(
                                    RichText::new(&item.detail)
                                        .size(11.5)
                                        .monospace()
                                        .color(if item.passed {
                                            palette::TEXT_MUTED
                                        } else {
                                            palette::ACCENT_WINE_SOFT
                                        }),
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
                    ScrollArea::horizontal().show(ui, |ui| {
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
                ui.label(
                    RichText::new(self.t(
                        "Clique em \"Preflight Rápido\" ou \"Preflight Completo (+ SHA-256)\" para validar todo o ambiente.",
                        "Click \"Run Quick Preflight\" or \"Run Full Preflight (+ SHA-256)\" to validate the workspace.",
                    ))
                    .size(12.5)
                    .color(palette::TEXT_MUTED),
                );
            }
        });
    }

    // -------------------------------------------------------------------------
    // Tab 7: Live Console & Logs
    // -------------------------------------------------------------------------
    fn render_console_tab(&mut self, ui: &mut Ui) {
        let lang = self.lang();
        if let Some(summary) = &self.last_summary {
            self.render_job_summary_banner(ui, summary);
            ui.add_space(10.0);
        }

        theme::card_frame().show(ui, |ui| {
            let elapsed = self
                .job_started_at
                .map(|t| t.elapsed().as_secs_f64())
                .unwrap_or(0.0);

            ui.horizontal_wrapped(|ui| {
                theme::section_header(
                    ui,
                    self.t("Stream de Console", "Live Job Console"),
                    Some(&if self.active_job.is_some() {
                        format!("{} • {:.1}s", self.job_stage, elapsed)
                    } else {
                        format!("{} {}", self.logs.len(), self.t("linhas", "entries"))
                    }),
                );

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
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
            });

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
            Frame::new()
                .fill(palette::BG_INPUT)
                .stroke(Stroke::new(1.0, palette::BORDER_SUBTLE))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(Margin::same(10))
                .show(ui, |ui| {
                    ScrollArea::both()
                        .max_height(480.0)
                        .stick_to_bottom(self.auto_scroll_logs)
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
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
                });
        });
    }

    fn render_job_summary_banner(&self, ui: &mut Ui, summary: &JobSummary) {
        let accent = if summary.success {
            palette::SUCCESS
        } else {
            palette::DANGER_BRIGHT
        };

        Frame::new()
            .fill(palette::BG_SURFACE)
            .stroke(Stroke::new(1.0, accent))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::same(12))
            .show(ui, |ui| {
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
                ui.label(
                    RichText::new(&summary.message)
                        .size(12.0)
                        .color(palette::TEXT_SECONDARY),
                );

                if let Some(iso) = &summary.output_iso {
                    ui.label(
                        RichText::new(format!("ISO: {}", iso.display()))
                            .monospace()
                            .size(11.5)
                            .color(palette::TEXT_PRIMARY),
                    );
                }
                if let Some(sha) = &summary.output_sha256 {
                    ui.horizontal(|ui| {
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
            });
    }
}

impl eframe::App for DarkSkullStudioApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_background_events();

        if self.active_job.is_some() || self.inspect_rx.is_some() {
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
                ui.add_space(10.0);

                ScrollArea::vertical().show(ui, |ui| {
                    match self.active_tab {
                        StudioTab::Dashboard => self.render_dashboard_tab(ui),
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
    }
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

fn path_picker_row(
    ui: &mut Ui,
    label: &str,
    buf: &mut String,
    pick_folder: bool,
    btn_text: &str,
) -> bool {
    let mut changed = false;
    ui.label(
        RichText::new(label)
            .size(12.5)
            .color(palette::TEXT_SECONDARY)
            .strong(),
    );
    let resp = ui.add(
        TextEdit::singleline(buf)
            .desired_width(480.0)
            .font(egui::TextStyle::Monospace),
    );
    if resp.changed() {
        changed = true;
    }
    if theme::secondary_button(ui, btn_text).clicked() {
        let picked = if pick_folder {
            rfd::FileDialog::new().pick_folder()
        } else {
            rfd::FileDialog::new()
                .add_filter("Windows ISO", &["iso"])
                .add_filter("WIM / ESD", &["wim", "esd"])
                .pick_file()
        };
        if let Some(path) = picked {
            *buf = path.display().to_string();
            changed = true;
        }
    }
    changed
}

fn toggle_row(ui: &mut Ui, value: &mut bool, label: &str, key_hint: &str) {
    ui.horizontal(|ui| {
        ui.checkbox(value, label)
            .on_hover_text(format!("FeatureToggles::{key_hint}"));
    });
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
}
