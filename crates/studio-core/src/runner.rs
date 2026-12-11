use crate::catalog::download_asset;
use crate::config::{format_bytes, JobEvent, JobSummary, LogLevel, StudioConfig};
use crate::oem_patcher::run_oem_fast_patch;
use crate::preflight::{run_preflight, sha256_file};
use crate::usb::{
    copy_iso_to_usb_root, launch_rufus_with_iso, sync_darkskull_to_usb_root,
    write_iso_to_usb_direct,
};
use crate::wim_engine::{
    emit_log, emit_progress, rescue_dism_mounts, run_full_v34_build, wimlib_export_esd,
    wimlib_inject_dir,
};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::time::Instant;

#[derive(Debug, Clone)]
pub enum StudioJob {
    OemFastPatch {
        source_iso: PathBuf,
    },
    FullV34Build,
    RescueDism,
    WimInjectDir {
        wim_path: PathBuf,
        index: u32,
        src_dir: PathBuf,
        dest_in_wim: String,
    },
    WimExportEsd {
        wim_path: PathBuf,
        index: u32,
        out_esd: PathBuf,
    },
    DownloadCatalogAsset {
        asset_id: String,
    },
    RunPreflight {
        verify_hashes: bool,
    },
    LaunchRufusWithIso {
        iso_path: PathBuf,
    },
    FlashUsbDirect {
        iso_path: PathBuf,
        disk_number: u32,
        confirmation: String,
    },
    CopyIsoToUsbRoot {
        iso_path: PathBuf,
        drive_letter: char,
    },
    SyncDarkSkullToUsbRoot {
        drive_letter: char,
    },
}

pub struct JobHandle {
    pub rx: Receiver<JobEvent>,
    pub cancel: Arc<AtomicBool>,
    pub job_title: String,
}

fn title_for_job(job: &StudioJob) -> String {
    match job {
        StudioJob::OemFastPatch { .. } => "Fast $OEM$ ISO Patch (~45s)".to_string(),
        StudioJob::FullV34Build => "Full Dark Skull v3.4 Build".to_string(),
        StudioJob::RescueDism => "Rescue DISM Mounts & Hives".to_string(),
        StudioJob::WimInjectDir { .. } => "wimlib Inject Dir".to_string(),
        StudioJob::WimExportEsd { .. } => "wimlib Export LZMS ESD".to_string(),
        StudioJob::DownloadCatalogAsset { asset_id } => format!("Download Asset: {asset_id}"),
        StudioJob::RunPreflight { .. } => "Preflight Validation".to_string(),
        StudioJob::LaunchRufusWithIso { .. } => "Launch Rufus with ISO".to_string(),
        StudioJob::FlashUsbDirect { disk_number, .. } => {
            format!("Flash USB Direct (Disk {disk_number})")
        }
        StudioJob::CopyIsoToUsbRoot { drive_letter, .. } => {
            format!("Copy ISO to USB Root ({}:\\)", drive_letter.to_ascii_uppercase())
        }
        StudioJob::SyncDarkSkullToUsbRoot { drive_letter } => {
            format!("Sync Dark Skull to USB ({}:\\)", drive_letter.to_ascii_uppercase())
        }
    }
}

/// Spawns a background worker thread for the given `StudioJob` and returns a `JobHandle`
/// streaming live `JobEvent` logs, progress updates, and the final `JobSummary`.
pub fn spawn_job(cfg: StudioConfig, job: StudioJob) -> JobHandle {
    let (tx, rx) = mpsc::channel::<JobEvent>();
    let tx_fallback = tx.clone();
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_worker = Arc::clone(&cancel);
    let job_title = title_for_job(&job);
    let thread_title = job_title.clone();

    let spawn_res = std::thread::Builder::new()
        .name(format!("ds-job-{}", thread_title.replace(' ', "-")))
        .spawn(move || {
            let summary = match job {
                StudioJob::OemFastPatch { source_iso } => {
                    let override_path = if source_iso.as_os_str().is_empty() {
                        None
                    } else {
                        Some(source_iso)
                    };
                    run_oem_fast_patch(&cfg, override_path, &tx, &cancel_worker)
                }
                StudioJob::FullV34Build => run_full_v34_build(&cfg, &tx, &cancel_worker),
                StudioJob::RescueDism => rescue_dism_mounts(&cfg, &tx),
                StudioJob::WimInjectDir {
                    wim_path,
                    index,
                    src_dir,
                    dest_in_wim,
                } => wimlib_inject_dir(
                    &cfg,
                    &wim_path,
                    index,
                    &src_dir,
                    &dest_in_wim,
                    &tx,
                    &cancel_worker,
                ),
                StudioJob::WimExportEsd {
                    wim_path,
                    index,
                    out_esd,
                } => wimlib_export_esd(&cfg, &wim_path, index, &out_esd, &tx, &cancel_worker),
                StudioJob::DownloadCatalogAsset { asset_id } => {
                    let started = Instant::now();
                    match download_asset(&cfg, &asset_id, &tx, &cancel_worker) {
                        Ok(path) => {
                            let bytes = std::fs::metadata(&path).map(|m| m.len()).ok();
                            let sha = if path.is_file() {
                                sha256_file(&path).ok()
                            } else {
                                None
                            };
                            emit_progress(Some(&tx), "Asset ready", 1.0);
                            let msg = format!(
                                "Catalog asset '{asset_id}' ready at '{}' ({})",
                                path.display(),
                                bytes.map(format_bytes).unwrap_or_else(|| "dir".to_string())
                            );
                            emit_log(Some(&tx), LogLevel::Success, &msg);
                            JobSummary {
                                job_name: thread_title.clone(),
                                success: true,
                                duration_secs: started.elapsed().as_secs_f64(),
                                output_iso: None,
                                output_bytes: bytes,
                                output_sha256: sha,
                                fits_8gb_rufus: None,
                                message: msg,
                            }
                        }
                        Err(err) => {
                            emit_log(Some(&tx), LogLevel::Error, &err);
                            JobSummary {
                                job_name: thread_title.clone(),
                                success: false,
                                duration_secs: started.elapsed().as_secs_f64(),
                                output_iso: None,
                                output_bytes: None,
                                output_sha256: None,
                                fits_8gb_rufus: None,
                                message: err,
                            }
                        }
                    }
                }
                StudioJob::RunPreflight { verify_hashes } => {
                    let started = Instant::now();
                    if cancel_worker.load(Ordering::Relaxed) {
                        let msg = "Preflight cancelled by user.".to_string();
                        emit_log(Some(&tx), LogLevel::Warning, &msg);
                        JobSummary {
                            job_name: thread_title.clone(),
                            success: false,
                            duration_secs: started.elapsed().as_secs_f64(),
                            output_iso: None,
                            output_bytes: None,
                            output_sha256: None,
                            fits_8gb_rufus: None,
                            message: msg,
                        }
                    } else {
                        emit_log(
                            Some(&tx),
                            LogLevel::Step,
                            format!(
                                "Running Dark Skull v3.4 preflight checks (verify_hashes={verify_hashes})..."
                            ),
                        );
                        emit_progress(Some(&tx), "Running preflight", 0.25);

                        let report = run_preflight(&cfg, verify_hashes);
                        let total = report.checks.len().max(1);
                        let mut cancelled = false;
                        for (idx, item) in report.checks.iter().enumerate() {
                            if cancel_worker.load(Ordering::Relaxed) {
                                cancelled = true;
                                break;
                            }
                            let lvl = if item.passed {
                                LogLevel::Info
                            } else {
                                LogLevel::Error
                            };
                            let detail_clean = item.detail.replace(['\r', '\n'], " ");
                            emit_log(
                                Some(&tx),
                                lvl,
                                format!(
                                    "[{}] {}: {} — {}",
                                    if item.passed { "PASS" } else { "FAIL" },
                                    item.category,
                                    item.name,
                                    detail_clean
                                ),
                            );
                            emit_progress(
                                Some(&tx),
                                &item.name,
                                0.25 + 0.70 * ((idx + 1) as f32 / total as f32),
                            );
                        }

                        if cancelled {
                            let msg = "Preflight cancelled by user.".to_string();
                            emit_log(Some(&tx), LogLevel::Warning, &msg);
                            JobSummary {
                                job_name: thread_title.clone(),
                                success: false,
                                duration_secs: started.elapsed().as_secs_f64(),
                                output_iso: None,
                                output_bytes: None,
                                output_sha256: None,
                                fits_8gb_rufus: None,
                                message: msg,
                            }
                        } else {
                            let passed_cnt = report.checks.iter().filter(|c| c.passed).count();
                            let failed_cnt = report.checks.len().saturating_sub(passed_cnt);
                            let _ = tx.send(JobEvent::PreflightReport(Box::new(report.clone())));
                            emit_progress(Some(&tx), "Preflight complete", 1.0);

                            let msg = format!(
                                "Preflight finished: {passed_cnt} passed, {failed_cnt} failed (overall={})",
                                if report.passed { "PASS" } else { "FAIL" }
                            );
                            emit_log(
                                Some(&tx),
                                if report.passed {
                                    LogLevel::Success
                                } else {
                                    LogLevel::Warning
                                },
                                &msg,
                            );

                            JobSummary {
                                job_name: thread_title.clone(),
                                success: report.passed,
                                duration_secs: started.elapsed().as_secs_f64(),
                                output_iso: if cfg.target_iso.is_file() {
                                    Some(cfg.target_iso.clone())
                                } else {
                                    None
                                },
                                output_bytes: report.target_iso_bytes,
                                output_sha256: None,
                                fits_8gb_rufus: report.target_iso_fits_8gb,
                                message: msg,
                            }
                        }
                    }
                }
                StudioJob::LaunchRufusWithIso { iso_path } => {
                    launch_rufus_with_iso(&cfg, &iso_path, &tx, &cancel_worker)
                }
                StudioJob::FlashUsbDirect {
                    iso_path,
                    disk_number,
                    confirmation,
                } => write_iso_to_usb_direct(
                    &cfg,
                    &iso_path,
                    disk_number,
                    &confirmation,
                    &tx,
                    &cancel_worker,
                ),
                StudioJob::CopyIsoToUsbRoot {
                    iso_path,
                    drive_letter,
                } => copy_iso_to_usb_root(&cfg, &iso_path, drive_letter, &tx, &cancel_worker),
                StudioJob::SyncDarkSkullToUsbRoot { drive_letter } => {
                    sync_darkskull_to_usb_root(&cfg, drive_letter, &tx, &cancel_worker)
                }
            };

            let _ = tx.send(JobEvent::Finished(summary));
        });

    if let Err(e) = spawn_res {
        let msg = format!("Failed to spawn background worker thread: {e}");
        emit_log(Some(&tx_fallback), LogLevel::Error, &msg);
        let _ = tx_fallback.send(JobEvent::Finished(JobSummary {
            job_name: job_title.clone(),
            success: false,
            duration_secs: 0.0,
            output_iso: None,
            output_bytes: None,
            output_sha256: None,
            fits_8gb_rufus: None,
            message: msg,
        }));
    }

    JobHandle {
        rx,
        cancel,
        job_title,
    }
}

/// Signals cooperative cancellation to the running job (killing any active child process tree).
pub fn cancel_job(handle: &JobHandle) {
    handle.cancel.store(true, Ordering::SeqCst);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{FeatureToggles, Language};
    use tempfile::tempdir;

    #[test]
    fn test_run_preflight_emits_structured_report_and_all_logs() {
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

        let handle = spawn_job(cfg, StudioJob::RunPreflight { verify_hashes: false });
        let mut check_logs = 0usize;
        let mut got_report = None;
        let mut got_summary = None;

        while let Ok(ev) = handle.rx.recv() {
            match ev {
                JobEvent::Log(entry) => {
                    if entry.message.starts_with("[PASS] ") || entry.message.starts_with("[FAIL] ") {
                        check_logs += 1;
                    }
                }
                JobEvent::PreflightReport(rep) => {
                    got_report = Some(rep);
                }
                JobEvent::Finished(sum) => {
                    got_summary = Some(sum);
                    break;
                }
                JobEvent::Progress { .. } => {}
            }
        }

        let report = got_report.expect("PreflightReport event should be emitted");
        let summary = got_summary.expect("Finished event should be emitted");
        assert_eq!(check_logs, report.checks.len());
        assert_eq!(summary.success, report.passed);
    }

    #[test]
    fn test_run_preflight_real_workspace_contract_if_present() {
        let cfg = StudioConfig::discover_default();
        if !cfg.work_root.join("Autounattend.xml").is_file() || !cfg.manifest_path().is_file() {
            return;
        }
        let handle = spawn_job(cfg, StudioJob::RunPreflight { verify_hashes: false });
        let mut logged = Vec::new();
        let mut got_report = None;

        while let Ok(ev) = handle.rx.recv() {
            match ev {
                JobEvent::Log(entry) => {
                    if entry.message.starts_with("[PASS] ") || entry.message.starts_with("[FAIL] ") {
                        logged.push(entry.message);
                    }
                }
                JobEvent::PreflightReport(rep) => got_report = Some(rep),
                JobEvent::Finished(_) => break,
                JobEvent::Progress { .. } => {}
            }
        }

        let report = got_report.expect("PreflightReport event should arrive");
        assert_eq!(logged.len(), report.checks.len());
        assert!(report.manifest.is_some());
        assert!(report.manifest_total_bytes > 0);
        assert!(!report.staged_updates.is_empty());
        for (idx, line) in logged.iter().enumerate() {
            assert!(!line.contains('\n') && !line.contains('\r'));
            let expected_prefix = if report.checks[idx].passed { "[PASS] " } else { "[FAIL] " };
            assert!(line.starts_with(expected_prefix));
            assert!(line.contains(&report.checks[idx].category));
            assert!(line.contains(&report.checks[idx].name));
        }
    }

    #[test]
    fn test_usb_root_jobs_wire_titles_and_guard_safely() {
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

        let copy_handle = spawn_job(
            cfg.clone(),
            StudioJob::CopyIsoToUsbRoot {
                iso_path: dir.path().join("missing.iso"),
                drive_letter: 'e',
            },
        );
        assert_eq!(copy_handle.job_title, "Copy ISO to USB Root (E:\\)");
        let mut copy_summary = None;
        while let Ok(ev) = copy_handle.rx.recv() {
            if let JobEvent::Finished(sum) = ev {
                copy_summary = Some(sum);
                break;
            }
        }
        let copy_summary = copy_summary.expect("CopyIsoToUsbRoot should emit Finished");
        assert!(!copy_summary.success);
        assert!(copy_summary.message.contains("does not exist"));

        let sync_handle = spawn_job(
            cfg,
            StudioJob::SyncDarkSkullToUsbRoot { drive_letter: 'c' },
        );
        assert_eq!(sync_handle.job_title, "Sync Dark Skull to USB (C:\\)");
        let mut sync_summary = None;
        while let Ok(ev) = sync_handle.rx.recv() {
            if let JobEvent::Finished(sum) = ev {
                sync_summary = Some(sum);
                break;
            }
        }
        let sync_summary = sync_summary.expect("SyncDarkSkullToUsbRoot should emit Finished");
        assert!(!sync_summary.success);
        assert!(sync_summary.message.contains("C:\\"));
    }
}
