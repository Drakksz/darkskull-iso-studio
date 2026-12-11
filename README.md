# DarkSkull ISO Studio (`v1.1.0`)

<img src="crates/studio-ui/assets/darkskull_256.png" width="128" alt="DarkSkull ISO Studio Icon" />

Native Windows 11 **Obsidian Dark & Wine-Red** ISO/WIM/ESD studio, **45-second `$OEM$` Fast Patcher**, `wimlib-imagex` engine, **1-click Bootable USB / Auto-Rufus Creator**, and **Dark Skull v3.4** builder written in pure Rust (`eframe` / `egui`).

---

## What's New in `v1.1.0`

- **New Tab — Pendrive / Rufus USB**:
  - **Live USB Drive Detection**: Enumerates connected USB flash drives (`>= 8 GB` capacity guard, automatically locks system/boot disks against accidental formatting).
  - **Method 1 (Recommended) — Official Auto-Rufus (1 Click)**: Automatically downloads signed official **Rufus 4.16 Portable** (`~1.9 MB` from `pbatard/rufus`, Authenticode + `rufus.app` verified) if missing and launches it with your Dark Skull ISO pre-loaded (`-i <iso>`), alongside a clear **3-step illustrated guide** (`GPT + NTFS` + uncheck Rufus User Experience prompts so Dark Skull `Autounattend.xml` stays conflict-free).
  - **Method 2 (No External Tools) — Native UEFI Direct Flasher**: Formats the selected `>= 8 GB` USB drive as GPT with dual partitions (`1 GB FAT32` UEFI boot + `NTFS` ISO payload for `> 4 GB` `install.esd`) after explicit destructive-write confirmation.
- **Custom DarkSkull Windows Icon & Branding**: Embedded `darkskull.ico` taskbar/executable icon + `64x64` RGBA sidebar brand crest.
- **Responsive Fluent 2 Obsidian Layout**: 100% full-width cards (`full_width_card`), zero-clipping responsive path inputs (`path_picker_row`), automatic 2-column / 1-column stacking at `980x660`+, WCAG AA dark-on-amber/emerald progress bar contrast, and crisp unchecked checkbox borders.

---

## Why `$OEM$` Fast Patch (`~45s`) + `wimlib-imagex`?

Traditional offline Windows ISO builders re-open `install.esd`, mount via DISM, edit a few scripts/XMLs, and re-run solid LZMS compression — taking **45 to 60+ minutes** for every minor tweak.

**DarkSkull ISO Studio** separates immutable OS payload layers from mutable automation & provisioning layers:

- **Fast Patch ISO (`~45s`)**: Leaves `install.esd` untouched and injects `SetupComplete.cmd`, `Autounattend.xml`, `ei.cfg`, `payload-manifest.json`, `Office2021-ptBR.xml`, `DefaultApps-Chrome.xml`, and all `Tools\*.ps1` scripts directly through `sources\$OEM$\` + `oscdimg.exe` UEFI/BIOS bootable mastering.
- **`wimlib-imagex` Direct Engine**: Inspects `.iso` / `.wim` / `.esd` metadata in `< 1s`, injects directories into a `.wim` index in `~2s` **without mounting**, and performs multi-threaded `--solid` ESD exports (`1..=32` threads).
- **Full Build v3.4 (`DISM + Updates`)**: Available whenever you need full offline LCU / `.NET` / Defender / WinGet slipstreaming and `WinSxS /ResetBase`.

---

## Built-In Dark Skull v3.4 Engineering (PT-BR & EN)

| Layer | Highlights |
| --- | --- |
| **Windows 11 26H2 Base** | Build `26300.10251`, `ei.cfg` Pro Edition lock, `BypassNRO`, Win11 26H2 Classic Context Menu (`specialize`), ISO bloat trimming |
| **Rufus 8 GB USB Gate** | Live capacity meter enforcing `< 7.30 GiB` (`7,838,315,315` bytes) with headroom indicator, SHA-256 verification, and 1-click Auto-Rufus / Native UEFI USB flasher |
| **Offline Updates** | LCU 26H2, `.NET` Cumulative Update, Microsoft Defender Offline Kit, WinGet `v1.30.320` Offline, `WinSxS /ResetBase` |
| **Pre-OOBE & Tooling** | VC++ / Chrome / WinRAR, ShareX, **Ghost Uninstaller**, **WinMemoryCleaner**, Chrome Pre-OOBE default browser, **VMware NAT NBNS Fix** (`Fix-VMwareNat.ps1`) |
| **Shell, Privacy & RTX 4060** | Edge removal keeping **WebView2**, full OneDrive removal, 19-item AppX/Capability debloat, 4K lockscreen/Spotlight off, HAGS + VRR + Windowed optimizations, Chrome slim policies, Cloudflare IPv4/IPv6 DoH, Anti-BitLocker / Reserved Storage off |
| **Safelist (*MANTIDOS*)** | Strictly preserves **Xbox (`DiagTrack`)** and **Default Mouse Acceleration**, respects `UCPD.sys` traps, uses SIDs (`*S-1-5-32-544`, `*S-1-5-18`, `*S-1-5-32-545`) for PT-BR Admin ACLs, and enforces **UTF-8 BOM + CRLF** on `.ps1` and **UTF-8 No-BOM + CRLF** on `.cmd`/`.xml`/`.cfg`/`.theme`/`.conf` |
| **Official & Legitimate Only** | Exclusively official Microsoft and open-source tools (`Office ODT AUTOACTIVATE="0"`, zero activation/license bypasses) |

---

## Studio Workspace Tabs

1. **Dashboard & Patch (`~45s`)** — Full-width responsive path pickers (`Work Root`, `Base ISO`, `Target ISO`, `Output Dir`), toolchain detection pills (`DISM`, `oscdimg.exe`, `wimlib-imagex`, `ViVeTool`, `Rufus`), live Rufus 8 GB capacity bar, and 1-click Fast Patch / Flash to USB / Full Build CTAs.
2. **Pendrive / Rufus USB** — Live USB drive detection (`>= 8 GB` & system-disk lock), **Method 1**: 1-click official **Rufus 4.16 Portable** auto-download & launch with ISO + 3-step illustrated guide, and **Method 2**: native dual-partition GPT UEFI (`FAT32 + NTFS`) direct USB flasher with confirmation guard.
3. **Tweaks v3.4** — All 27 `FeatureToggles` grouped into 4 responsive cards with locked *MANTIDOS* safelist badges and 1-click staging regeneration or direct `~45s` ISO patch.
4. **Apps & Payloads** — Live `payload-manifest.json` inspection table (`Product`, `FileName`, `Phase`, `Profile`, `Size`, `Signature`, `SHA-256`) + 1-click Official Catalog Downloader (`Ghost Uninstaller`, `WinMemoryCleaner`, `ShareX`, `WinGet`, `Defender Kit`, `wimlib-imagex`, `Rufus Portable`).
5. **WIM / ESD & Updates** — `<1s` ISO/WIM/ESD image inspector, `~2s` mountless `wimlib update` directory injection, multi-threaded `--solid` ESD exporter, and staged `Updates\` scanner.
6. **Editor de Scripts** — Built-in monospace (`Consolas`) editor with live UTF-8 BOM/CRLF badges, strict encoding-preserving save (`write_text_strict`), and 1-click **Save & Fast Patch ISO (`~45s`)**.
7. **Preflight & Resgate** — Quick & Full (+ SHA-256) preflight validation checklist + emergency **Rescue Stale DISM Mounts & Hives** recovery tool.
8. **Console & Logs** — Streaming color-coded monospace log console, active stage progress bar, job cancel button, copy/clear controls, and `JobSummary` SHA-256 + Rufus 8 GB badge.

---

## Build Instructions (Windows 11 x64)

### Prerequisites
- Rust toolchain (`stable-x86_64-pc-windows-msvc`, Rust `>= 1.85` / edition 2021)
- Windows 11 (optional deployment tools discovered automatically if installed: `dism.exe`, `oscdimg.exe` from Windows ADK, `wimlib-imagex.exe`, `ViVeTool.exe`)

### Build & Test

```powershell
# Run workspace unit tests
cargo test --workspace

# Build optimized release binary
cargo build --release --workspace
```

The release executable is output to:
`target\release\darkskull-iso-studio.exe` (includes Windows UAC `requireAdministrator` manifest for DISM/ISO/WIM operations).

---

## License

MIT License — see [LICENSE](LICENSE).
