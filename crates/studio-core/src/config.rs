use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Rufus 8 GB USB safe ceiling (`7.30 GiB` = `7_838_315_315` bytes).
pub const RUFUS_8GB_LIMIT_BYTES: u64 = 7_838_315_315;

/// Default base Windows 11 26H2 ISO SHA-256 (untouched reference).
pub const DEFAULT_BASE_ISO_SHA256: &str =
    "DE35A866CE9714B421036F472B8E64BF32BF84D6F5997C8A1BFFA4941069BA22";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Language {
    #[default]
    PtBr,
    En,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LogLevel {
    Info,
    Step,
    Success,
    Warning,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogEntry {
    pub timestamp: String,
    pub level: LogLevel,
    pub message: String,
}

#[derive(Debug, Clone)]
pub enum JobEvent {
    Log(LogEntry),
    Progress { stage: String, fraction: f32 },
    PreflightReport(Box<crate::preflight::PreflightReport>),
    Finished(JobSummary),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobSummary {
    pub job_name: String,
    pub success: bool,
    pub duration_secs: f64,
    pub output_iso: Option<PathBuf>,
    pub output_bytes: Option<u64>,
    pub output_sha256: Option<String>,
    pub fits_8gb_rufus: Option<bool>,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsbDriveInfo {
    pub disk_number: u32,
    pub friendly_name: String,
    pub size_bytes: u64,
    pub drive_letters: Vec<String>,
    pub bus_type: String,
    pub partition_style: String,
    pub is_system: bool,
    pub is_boot: bool,
    pub meets_8gb_min: bool,
    #[serde(default)]
    pub is_ventoy: bool,
    #[serde(default)]
    pub volume_labels: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolPaths {
    pub dism: PathBuf,
    pub oscdimg: Option<PathBuf>,
    pub wimlib: Option<PathBuf>,
    pub vivetool: Option<PathBuf>,
    pub rufus: Option<PathBuf>,
    pub curl: PathBuf,
    pub powershell: PathBuf,
}

fn find_on_path(exe_name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(exe_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

impl ToolPaths {
    pub fn discover(work_root: &Path) -> Self {
        let dism = PathBuf::from(r"C:\Windows\System32\dism.exe");
        let curl = PathBuf::from(r"C:\Windows\System32\curl.exe");
        let powershell = PathBuf::from(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe");

        let oscdimg_candidates = [
            work_root.join("oscdimg.exe"),
            PathBuf::from(r"C:\Program Files (x86)\Windows Kits\10\Assessment and Deployment Kit\Deployment Tools\amd64\Oscdimg\oscdimg.exe"),
            PathBuf::from(r"C:\Program Files\Windows Kits\10\Assessment and Deployment Kit\Deployment Tools\amd64\Oscdimg\oscdimg.exe"),
        ];
        let oscdimg = oscdimg_candidates
            .into_iter()
            .find(|p| p.is_file())
            .or_else(|| find_on_path("oscdimg.exe"));

        let wimlib_candidates = [
            work_root.join("wimlib").join("wimlib-imagex.exe"),
            work_root.join("tools").join("wimlib").join("wimlib-imagex.exe"),
            PathBuf::from(r"C:\Program Files\wimlib\wimlib-imagex.exe"),
            PathBuf::from("wimlib-imagex.exe"),
        ];
        let wimlib = wimlib_candidates
            .into_iter()
            .find(|p| p.is_file())
            .or_else(|| find_on_path("wimlib-imagex.exe"));

        let vivetool_candidates = [
            work_root
                .join("ProgramData")
                .join("DarkSkull")
                .join("Tools")
                .join("ViVeTool")
                .join("ViVeTool.exe"),
            work_root.join("ViVeTool.exe"),
        ];
        let vivetool = vivetool_candidates.into_iter().find(|p| p.is_file());

        let rufus_candidates = [
            work_root.join("rufus").join("rufus-portable.exe"),
            work_root.join("tools").join("rufus").join("rufus-portable.exe"),
            work_root.join("rufus.exe"),
            PathBuf::from(r"C:\Program Files\Rufus\rufus.exe"),
        ];
        let rufus = rufus_candidates
            .into_iter()
            .find(|p| p.is_file())
            .or_else(|| find_on_path("rufus.exe"));

        Self {
            dism,
            oscdimg,
            wimlib,
            vivetool,
            rufus,
            curl,
            powershell,
        }
    }
}

/// All Dark Skull v3.4 improvements toggleable and injectable directly from DarkSkull ISO Studio.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FeatureToggles {
    // Edition & Boot
    pub oem_pro_ei_cfg: bool,
    pub bypass_nro_oobe: bool,
    pub classic_menu_specialize: bool,
    pub trim_iso_bloat_for_8gb: bool,

    // Offline Updates & Windows Essentials
    pub slipstream_lcu_26h2: bool,
    pub slipstream_dotnet_cu: bool,
    pub slipstream_defender_kit: bool,
    pub provision_winget_offline: bool,
    pub win_sxs_reset_base: bool,

    // Pre-OOBE & Preinstalled Apps
    pub pre_oobe_vc_chrome_winrar: bool,
    pub pre_oobe_sharex: bool,
    pub preinstall_ghost_uninstaller: bool,
    pub preinstall_win_memory_cleaner: bool,
    pub chrome_default_browser_pre_oobe: bool,
    pub vmware_nat_nbns_fix: bool,

    // Shell, Privacy & Gaming (MANTIDOS preserved!)
    pub remove_edge_keep_webview2: bool,
    pub remove_onedrive_full: bool,
    pub debloat_19_appx_caps_feats: bool,
    pub winrt_4k_lockscreen_spotlight_off: bool,
    pub keep_xbox_diagtrack: bool,
    pub keep_default_mouse_accel: bool,
    pub rtx_4060_hags_vrr_windowed: bool,
    pub chrome_slim_policies: bool,
    pub anti_bitlocker_no_reserved_storage: bool,
    pub cloudflare_dns_ipv4_ipv6_doh: bool,
    pub ai_stack_clean_npm_autostart: bool,

    // Fast Patch architecture
    pub use_oem_fast_patch_layout: bool,
    pub wimlib_threads: u32,
}

impl FeatureToggles {
    /// Enforces locked Dark Skull v3.4 MANTIDOS invariants (Xbox/DiagTrack & default mouse accel).
    pub fn enforce_mantidos(&mut self) {
        self.keep_xbox_diagtrack = true;
        self.keep_default_mouse_accel = true;
    }
}

impl Default for FeatureToggles {
    fn default() -> Self {
        Self {
            oem_pro_ei_cfg: true,
            bypass_nro_oobe: true,
            classic_menu_specialize: true,
            trim_iso_bloat_for_8gb: true,

            slipstream_lcu_26h2: true,
            slipstream_dotnet_cu: true,
            slipstream_defender_kit: true,
            provision_winget_offline: true,
            win_sxs_reset_base: true,

            pre_oobe_vc_chrome_winrar: true,
            pre_oobe_sharex: true,
            preinstall_ghost_uninstaller: true,
            preinstall_win_memory_cleaner: true,
            chrome_default_browser_pre_oobe: true,
            vmware_nat_nbns_fix: true,

            remove_edge_keep_webview2: true,
            remove_onedrive_full: true,
            debloat_19_appx_caps_feats: true,
            winrt_4k_lockscreen_spotlight_off: true,
            keep_xbox_diagtrack: true,
            keep_default_mouse_accel: true,
            rtx_4060_hags_vrr_windowed: true,
            chrome_slim_policies: true,
            anti_bitlocker_no_reserved_storage: true,
            cloudflare_dns_ipv4_ipv6_doh: true,
            ai_stack_clean_npm_autostart: true,

            use_oem_fast_patch_layout: true,
            wimlib_threads: std::thread::available_parallelism()
                .map(|n| n.get() as u32)
                .unwrap_or(8),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StudioConfig {
    pub language: Language,
    pub edition_name: String,
    pub edition_build: String,
    pub work_root: PathBuf,
    pub source_iso: PathBuf,
    pub target_iso: PathBuf,
    pub output_dir: PathBuf,
    pub features: FeatureToggles,
}

impl StudioConfig {
    pub fn discover_default() -> Self {
        let default_work = PathBuf::from(r"C:\Users\Drakksz\Documents\Codex\2026-11-30\t\work\darkskull-v3");
        let work_root = if default_work.is_dir() {
            default_work
        } else {
            std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
        };

        let source_iso = PathBuf::from(r"C:\Users\Drakksz\Documents\Windows.iso");
        let target_iso = PathBuf::from(r"C:\Users\Drakksz\Documents\Windows11-26H2-Pro-DarkSkull-v3-ptBR-x64.iso");
        let default_out = PathBuf::from(r"C:\Users\Drakksz\Documents\Codex\2026-11-30\t\outputs");
        let output_dir = if default_out.is_dir() {
            default_out
        } else {
            work_root.join("outputs")
        };

        Self {
            language: Language::PtBr,
            edition_name: "Windows 11 Pro Dark Skull v3.4".to_string(),
            edition_build: "26300.10251".to_string(),
            work_root,
            source_iso,
            target_iso,
            output_dir,
            features: FeatureToggles::default(),
        }
    }

    pub fn config_file_path(&self) -> PathBuf {
        self.work_root.join("darkskull-studio-config.json")
    }

    pub fn load_or_default() -> Self {
        let def = Self::discover_default();
        let cfg_path = def.config_file_path();
        if let Ok(raw) = std::fs::read_to_string(&cfg_path) {
            let clean = raw.trim_start_matches('\u{FEFF}');
            if let Ok(mut parsed) = serde_json::from_str::<Self>(clean) {
                parsed.features.enforce_mantidos();
                return parsed;
            }
        }
        def
    }

    pub fn save(&self) -> Result<(), String> {
        let path = self.config_file_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let mut normalized = self.clone();
        normalized.features.enforce_mantidos();
        let json = serde_json::to_string_pretty(&normalized).map_err(|e| e.to_string())?;
        write_text_strict(&path, &json, false)
    }

    pub fn program_data_root(&self) -> PathBuf {
        self.work_root.join("ProgramData").join("DarkSkull")
    }

    pub fn tools_dir(&self) -> PathBuf {
        self.program_data_root().join("Tools")
    }

    pub fn installers_dir(&self) -> PathBuf {
        self.program_data_root().join("Installers")
    }

    pub fn manifest_path(&self) -> PathBuf {
        self.program_data_root().join("payload-manifest.json")
    }

    pub fn updates_dir(&self) -> PathBuf {
        self.work_root.join("Updates")
    }

    pub fn preinstalled_dir(&self) -> PathBuf {
        self.work_root.join("Preinstalled")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct PayloadManifest {
    pub schema_version: u32,
    pub edition: String,
    pub created_at: String,
    pub offline_installers_bytes: u64,
    pub offline_installers: Vec<PayloadItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct PayloadItem {
    pub file_name: String,
    pub path: String,
    pub product: String,
    #[serde(rename = "Type")]
    pub item_type: String,
    pub phase: String,
    pub profile: String,
    pub arguments: String,
    pub bytes: u64,
    pub sha256: String,
    pub sig_status: String,
    pub signer: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WimImageInfo {
    pub index: u32,
    pub name: String,
    pub description: String,
    pub architecture: String,
    pub version: String,
    pub total_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WimArchiveSummary {
    pub path: PathBuf,
    pub file_bytes: u64,
    pub compression: String,
    pub images: Vec<WimImageInfo>,
}

pub fn format_bytes(bytes: u64) -> String {
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const KIB: f64 = 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{} B", bytes)
    }
}

pub fn now_hms() -> String {
    chrono::Local::now().format("%H:%M:%S").to_string()
}

pub fn make_log(level: LogLevel, msg: impl Into<String>) -> LogEntry {
    LogEntry {
        timestamp: now_hms(),
        level,
        message: msg.into(),
    }
}

/// Normalize line endings to CRLF and write UTF-8 with or without BOM strictly per Dark Skull rules.
pub fn write_text_strict(path: &Path, content: &str, with_bom: bool) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create_dir_all failed: {e}"))?;
    }
    let clean = content.trim_start_matches('\u{FEFF}');
    let normalized = clean.replace("\r\n", "\n").replace('\r', "\n").replace('\n', "\r\n");
    let mut out = Vec::with_capacity(normalized.len() + 3);
    if with_bom {
        out.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
    }
    out.extend_from_slice(normalized.as_bytes());
    std::fs::write(path, out).map_err(|e| format!("write '{}' failed: {e}", path.display()))
}

/// Determine whether a file path requires UTF-8 BOM (`.ps1`) or UTF-8 No-BOM (`.cmd`/`.xml`/`.cfg`/`.theme`/`.conf`/`.json`).
pub fn requires_utf8_bom(path: &Path) -> bool {
    path.extension()
        .and_then(|s| s.to_str())
        .map(|ext| ext.eq_ignore_ascii_case("ps1"))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_language_default_and_bom_rules() {
        assert_eq!(Language::default(), Language::PtBr);
        assert!(requires_utf8_bom(Path::new("Build.PS1")));
        assert!(!requires_utf8_bom(Path::new("SetupComplete.cmd")));
        assert!(!requires_utf8_bom(Path::new("DarkSkull.theme")));
        assert!(!requires_utf8_bom(Path::new("Autounattend.xml")));
    }

    #[test]
    fn test_config_save_enforces_mantidos_and_no_bom_crlf() {
        let dir = tempdir().expect("tempdir");
        let mut cfg = StudioConfig::discover_default();
        cfg.work_root = dir.path().to_path_buf();
        cfg.features.keep_xbox_diagtrack = false;
        cfg.features.keep_default_mouse_accel = false;
        cfg.save().expect("save");

        let raw = std::fs::read(cfg.config_file_path()).expect("read config");
        assert!(!raw.starts_with(&[0xEF, 0xBB, 0xBF]));
        let parsed: StudioConfig =
            serde_json::from_slice(&raw).expect("parse saved config");
        assert!(parsed.features.keep_xbox_diagtrack);
        assert!(parsed.features.keep_default_mouse_accel);
    }
}
