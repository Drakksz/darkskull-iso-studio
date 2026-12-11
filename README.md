# DarkSkull ISO Studio (`v1.0.0`)

Native Windows 11 **Obsidian Dark & Wine-Red** ISO/WIM/ESD studio, **45-second `$OEM$` Fast Patcher**, `wimlib-imagex` engine, and **Dark Skull v3.4** builder written in pure Rust (`eframe` / `egui`).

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
| **Rufus 8 GB USB Gate** | Live capacity meter enforcing `< 7.30 GiB` (`7,838,315,315` bytes) with headroom indicator & SHA-256 verification |
| **Offline Updates** | LCU 26H2, `.NET` Cumulative Update, Microsoft Defender Offline Kit, WinGet `v1.30.320` Offline, `WinSxS /ResetBase` |
| **Pre-OOBE & Tooling** | VC++ / Chrome / WinRAR, ShareX, **Ghost Uninstaller**, **WinMemoryCleaner**, Chrome Pre-OOBE default browser, **VMware NAT NBNS Fix** (`Fix-VMwareNat.ps1`) |
| **Shell, Privacy & RTX 4060** | Edge removal keeping **WebView2**, full OneDrive removal, 19-item AppX/Capability debloat, 4K lockscreen/Spotlight off, HAGS + VRR + Windowed optimizations, Chrome slim policies, Cloudflare IPv4/IPv6 DoH, Anti-BitLocker / Reserved Storage off |
| **Safelist (*MANTIDOS*)** | Strictly preserves **Xbox (`DiagTrack`)** and **Default Mouse Acceleration**, respects `UCPD.sys` traps, uses SIDs (`*S-1-5-32-544`, `*S-1-5-18`, `*S-1-5-32-545`) for PT-BR Admin ACLs, and enforces **UTF-8 BOM + CRLF** on `.ps1` and **UTF-8 No-BOM + CRLF** on `.cmd`/`.xml`/`.cfg`/`.theme`/`.conf` |
| **Official & Legitimate Only** | Exclusively official Microsoft and open-source tools (`Office ODT AUTOACTIVATE="0"`, zero activation/license bypasses) |

---

## Studio Workspace Tabs

1. **Dashboard & Fast Patch (`~45s`)** — Path pickers (`Work Root`, `Base ISO`, `Target ISO`, `Output Dir`), toolchain detection pills (`DISM`, `oscdimg.exe`, `wimlib-imagex`, `ViVeTool`), live Rufus 8 GB capacity bar, and 1-click Fast Patch / Full Build CTAs.
2. **Tweaks & Dark Skull v3.4** — All 27 `FeatureToggles` grouped into 4 cards with locked *MANTIDOS* safelist badges and 1-click staging regeneration or direct `~45s` ISO patch.
3. **Apps & Payloads** — Live `payload-manifest.json` inspection table (`Product`, `FileName`, `Phase`, `Profile`, `Size`, `Signature`, `SHA-256`) + 1-click Official Catalog Downloader (`Ghost Uninstaller`, `WinMemoryCleaner`, `ShareX`, `WinGet`, `Defender Kit`, `wimlib-imagex`).
4. **Updates & WIM/ESD Engine** — `<1s` ISO/WIM/ESD image inspector, `~2s` mountless `wimlib update` directory injection, multi-threaded `--solid` ESD exporter, and staged `Updates\` scanner.
5. **Script & Config Editor** — Built-in monospace (`Consolas`) editor with live UTF-8 BOM/CRLF badges, strict encoding-preserving save (`write_text_strict`), and 1-click **Save & Fast Patch ISO (`~45s`)**.
6. **Preflight & DISM Rescue** — Quick & Full (+ SHA-256) preflight validation checklist + emergency **Rescue Stale DISM Mounts & Hives** recovery tool.
7. **Live Console & Logs** — Streaming color-coded monospace log console, active stage progress bar, job cancel button, copy/clear controls, and `JobSummary` SHA-256 + Rufus 8 GB badge.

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
