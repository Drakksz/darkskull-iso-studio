use crate::config::{write_text_strict, FeatureToggles, StudioConfig};
use std::path::PathBuf;

fn normalize_crlf(text: &str) -> String {
    text.trim_start_matches('\u{FEFF}')
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\n', "\r\n")
}

/// Generates `sources\ei.cfg` for Windows 11 26H2 Setup (UTF-8 No-BOM + CRLF).
pub fn generate_ei_cfg(features: &FeatureToggles) -> String {
    if features.oem_pro_ei_cfg {
        "[EditionID]\r\nProfessional\r\n[Channel]\r\nRetail\r\n[VL]\r\n0\r\n".to_string()
    } else {
        "[Channel]\r\nRetail\r\n[VL]\r\n0\r\n".to_string()
    }
}

/// Generates Windows 11 26H2 x64 `Autounattend.xml` (`pt-BR`) with LabConfig bypasses,
/// optional `specialize` commands (`BypassNRO` and ViVeTool classic context menu), and `FirstLogonCommands`.
pub fn generate_autounattend_xml(features: &FeatureToggles) -> String {
    let mut xml = String::with_capacity(4096);
    xml.push_str("<?xml version=\"1.0\" encoding=\"utf-8\"?>\r\n");
    xml.push_str("<!-- Windows 11 26H2 x64 (pt-BR) - Dark Skull v3.4 -->\r\n");
    xml.push_str("<unattend xmlns=\"urn:schemas-microsoft-com:unattend\" xmlns:wcm=\"http://schemas.microsoft.com/WMIConfig/2002/State\">\r\n");

    // windowsPE pass: hardware requirement LabConfig bypasses
    xml.push_str("  <settings pass=\"windowsPE\">\r\n");
    xml.push_str("    <component name=\"Microsoft-Windows-Setup\" processorArchitecture=\"amd64\" publicKeyToken=\"31bf3856ad364e35\" language=\"neutral\" versionScope=\"nonSxS\">\r\n");
    xml.push_str("      <RunSynchronous>\r\n");
    let lab_bypasses = [
        ("Dark Skull: Bypass TPM check", "BypassTPMCheck"),
        ("Dark Skull: Bypass Secure Boot check", "BypassSecureBootCheck"),
        ("Dark Skull: Bypass RAM check", "BypassRAMCheck"),
        ("Dark Skull: Bypass CPU check", "BypassCPUCheck"),
        ("Dark Skull: Bypass Storage check", "BypassStorageCheck"),
    ];
    for (idx, (desc, key)) in lab_bypasses.iter().enumerate() {
        let order = idx + 1;
        xml.push_str("        <RunSynchronousCommand wcm:action=\"add\">\r\n");
        xml.push_str(&format!("          <Order>{order}</Order>\r\n"));
        xml.push_str(&format!("          <Description>{desc}</Description>\r\n"));
        xml.push_str(&format!(
            "          <Path>reg.exe add \"HKLM\\SYSTEM\\Setup\\LabConfig\" /v {key} /t REG_DWORD /d 1 /f</Path>\r\n"
        ));
        xml.push_str("        </RunSynchronousCommand>\r\n");
    }
    xml.push_str("      </RunSynchronous>\r\n");
    xml.push_str("    </component>\r\n");
    xml.push_str("  </settings>\r\n");

    // specialize pass: BypassNRO + ViVeTool 26H2 classic context menu
    if features.bypass_nro_oobe || features.classic_menu_specialize {
        xml.push_str("  <settings pass=\"specialize\">\r\n");
        xml.push_str("    <component name=\"Microsoft-Windows-Deployment\" processorArchitecture=\"amd64\" publicKeyToken=\"31bf3856ad364e35\" language=\"neutral\" versionScope=\"nonSxS\">\r\n");
        xml.push_str("      <RunSynchronous>\r\n");
        let mut order = 1u32;
        if features.bypass_nro_oobe {
            xml.push_str("        <RunSynchronousCommand wcm:action=\"add\">\r\n");
            xml.push_str(&format!("          <Order>{order}</Order>\r\n"));
            xml.push_str("          <Description>Dark Skull: Habilitar BypassNRO para criar usuario local na instalacao (pt-BR)</Description>\r\n");
            xml.push_str("          <Path>reg.exe add \"HKLM\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\OOBE\" /v BypassNRO /t REG_DWORD /d 1 /f</Path>\r\n");
            xml.push_str("        </RunSynchronousCommand>\r\n");
            order += 1;
        }
        if features.classic_menu_specialize {
            xml.push_str("        <RunSynchronousCommand wcm:action=\"add\">\r\n");
            xml.push_str(&format!("          <Order>{order}</Order>\r\n"));
            xml.push_str("          <Description>Dark Skull v3.4: Desativar feature 60813048 (menu de contexto classico 26H2 no primeiro boot)</Description>\r\n");
            xml.push_str("          <Path>C:\\ProgramData\\DarkSkull\\Tools\\ViVeTool\\ViVeTool.exe /disable /id:60813048 /store:both</Path>\r\n");
            xml.push_str("        </RunSynchronousCommand>\r\n");
        }
        xml.push_str("      </RunSynchronous>\r\n");
        xml.push_str("    </component>\r\n");
        xml.push_str("  </settings>\r\n");
    }

    // oobeSystem pass: OOBE settings & FirstLogon-DarkSkull.ps1 launcher
    let hide_online = if features.bypass_nro_oobe {
        "true"
    } else {
        "false"
    };
    xml.push_str("  <settings pass=\"oobeSystem\">\r\n");
    xml.push_str("    <component name=\"Microsoft-Windows-Shell-Setup\" processorArchitecture=\"amd64\" publicKeyToken=\"31bf3856ad364e35\" language=\"neutral\" versionScope=\"nonSxS\">\r\n");
    xml.push_str("      <OOBE>\r\n");
    xml.push_str("        <HideEULAPage>true</HideEULAPage>\r\n");
    xml.push_str("        <HideLocalAccountScreen>false</HideLocalAccountScreen>\r\n");
    xml.push_str("        <HideOEMRegistrationScreen>true</HideOEMRegistrationScreen>\r\n");
    xml.push_str(&format!("        <HideOnlineAccountScreens>{hide_online}</HideOnlineAccountScreens>\r\n"));
    xml.push_str("        <HideWirelessSetupInOOBE>true</HideWirelessSetupInOOBE>\r\n");
    xml.push_str("        <ProtectYourPC>3</ProtectYourPC>\r\n");
    xml.push_str("      </OOBE>\r\n");
    xml.push_str("      <FirstLogonCommands>\r\n");
    xml.push_str("        <SynchronousCommand wcm:action=\"add\">\r\n");
    xml.push_str("          <Order>1</Order>\r\n");
    xml.push_str("          <Description>Dark Skull v3.4: Wallpaper, Sophia Script, Offline Apps e Online Apps (pt-BR)</Description>\r\n");
    xml.push_str("          <CommandLine>cmd.exe /c start \"Dark Skull v3 Setup\" cmd.exe /c \"powershell.exe -NoProfile -ExecutionPolicy Bypass -File &quot;C:\\ProgramData\\DarkSkull\\Tools\\FirstLogon-DarkSkull.ps1&quot; || pause\"</CommandLine>\r\n");
    xml.push_str("          <RequiresUserInput>false</RequiresUserInput>\r\n");
    xml.push_str("        </SynchronousCommand>\r\n");
    xml.push_str("      </FirstLogonCommands>\r\n");
    xml.push_str("    </component>\r\n");
    xml.push_str("  </settings>\r\n");
    xml.push_str("</unattend>\r\n");

    xml
}

/// Generates pre-OOBE `SetupComplete.cmd` (UTF-8 No-BOM + CRLF, without `compact.exe`, using universal SIDs).
pub fn generate_setup_complete_cmd(features: &FeatureToggles) -> String {
    let mut lines: Vec<String> = vec![
        "@echo off".into(),
        "setlocal".into(),
        r#"set "DSROOT=%ProgramData%\DarkSkull""#.into(),
        r#"set "INST=%DSROOT%\Installers""#.into(),
        r#"set "LOGDIR=%DSROOT%\Logs""#.into(),
        r#"set "LOGFILE=%LOGDIR%\setupcomplete.log""#.into(),
        r#"if not exist "%LOGDIR%" mkdir "%LOGDIR%""#.into(),
        String::new(),
        r#"echo [%DATE% %TIME%] Dark Skull v3.4 SetupComplete (Pre-OOBE machine installs) >> "%LOGFILE%""#.into(),
        r#"set "DISM_ASSOC_RC=-1""#.into(),
        String::new(),
    ];

    if features.bypass_nro_oobe {
        lines.push(":: Garantir BypassNRO para criar usuario local na instalacao (OOBE)".into());
        lines.push(r#"reg.exe ADD "HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\OOBE" /v BypassNRO /t REG_DWORD /d 1 /f >> "%LOGFILE%" 2>&1"#.into());
        lines.push(String::new());
    }

    if features.pre_oobe_vc_chrome_winrar {
        lines.push(":: 1. Visual C++ x64 e x86 (antes de qualquer app / explorer)".into());
        lines.push(r#"if exist "%INST%\VC_redist.x64.exe" ("#.into());
        lines.push(r#"    echo [%DATE% %TIME%] Instalando VC_redist.x64.exe... >> "%LOGFILE%""#.into());
        lines.push(r#"    start "" /wait "%INST%\VC_redist.x64.exe" /install /quiet /norestart"#.into());
        lines.push(r#"    echo [%DATE% %TIME%] VC_redist.x64 ExitCode=%errorlevel% >> "%LOGFILE%""#.into());
        lines.push(")".into());
        lines.push(r#"if exist "%INST%\VC_redist.x86.exe" ("#.into());
        lines.push(r#"    echo [%DATE% %TIME%] Instalando VC_redist.x86.exe... >> "%LOGFILE%""#.into());
        lines.push(r#"    start "" /wait "%INST%\VC_redist.x86.exe" /install /quiet /norestart"#.into());
        lines.push(r#"    echo [%DATE% %TIME%] VC_redist.x86 ExitCode=%errorlevel% >> "%LOGFILE%""#.into());
        lines.push(")".into());
        lines.push(String::new());

        lines.push(":: 2. Google Chrome Enterprise x64 + Import-DefaultAppAssociations ANTES do UCPD bloquear UserChoice no logon".into());
        lines.push(r#"if not exist "%INST%\googlechromestandaloneenterprise64.msi" goto :AFTER_CHROME"#.into());
        lines.push(r#"echo [%DATE% %TIME%] Instalando Google Chrome Enterprise 64-bit... >> "%LOGFILE%""#.into());
        lines.push(r#"start "" /wait "%SystemRoot%\System32\msiexec.exe" /i "%INST%\googlechromestandaloneenterprise64.msi" /qn /norestart /l*v "%LOGDIR%\googlechromestandaloneenterprise64.msi.log""#.into());
        lines.push(r#"echo [%DATE% %TIME%] Chrome MSI ExitCode=%errorlevel% >> "%LOGFILE%""#.into());
        if features.chrome_default_browser_pre_oobe {
            lines.push(r#"if not exist "%DSROOT%\DefaultApps-Chrome.xml" goto :AFTER_CHROME"#.into());
            lines.push(r#"echo [%DATE% %TIME%] Aplicando DefaultApps-Chrome.xml via DISM... >> "%LOGFILE%""#.into());
            lines.push(r#""%SystemRoot%\System32\dism.exe" /Online /Import-DefaultAppAssociations:"%DSROOT%\DefaultApps-Chrome.xml" >> "%LOGFILE%" 2>&1"#.into());
            lines.push(r#"set "DISM_ASSOC_RC=%errorlevel%""#.into());
            lines.push(r#"echo [%DATE% %TIME%] DISM DefaultAppAssociations ExitCode=%DISM_ASSOC_RC% >> "%LOGFILE%""#.into());
        }
        lines.push(":AFTER_CHROME".into());
        lines.push(String::new());

        lines.push(":: 3. WinRAR x64 pt-BR".into());
        lines.push(r#"if exist "%INST%\winrar-x64.exe" ("#.into());
        lines.push(r#"    echo [%DATE% %TIME%] Instalando WinRAR x64... >> "%LOGFILE%""#.into());
        lines.push(r#"    start "" /wait "%INST%\winrar-x64.exe" /S"#.into());
        lines.push(r#"    echo [%DATE% %TIME%] WinRAR ExitCode=%errorlevel% >> "%LOGFILE%""#.into());
        lines.push(")".into());
        lines.push(String::new());
    } else if features.chrome_default_browser_pre_oobe {
        lines.push(":: Import-DefaultAppAssociations (Chrome pre-OOBE)".into());
        lines.push(r#"if not exist "%DSROOT%\DefaultApps-Chrome.xml" goto :AFTER_CHROME_ASSOC"#.into());
        lines.push(r#"echo [%DATE% %TIME%] Aplicando DefaultApps-Chrome.xml via DISM... >> "%LOGFILE%""#.into());
        lines.push(r#""%SystemRoot%\System32\dism.exe" /Online /Import-DefaultAppAssociations:"%DSROOT%\DefaultApps-Chrome.xml" >> "%LOGFILE%" 2>&1"#.into());
        lines.push(r#"set "DISM_ASSOC_RC=%errorlevel%""#.into());
        lines.push(r#"echo [%DATE% %TIME%] DISM DefaultAppAssociations ExitCode=%DISM_ASSOC_RC% >> "%LOGFILE%""#.into());
        lines.push(":AFTER_CHROME_ASSOC".into());
        lines.push(String::new());
    }

    if features.pre_oobe_sharex {
        lines.push(":: 4. ShareX x64".into());
        lines.push(r#"if exist "%INST%\ShareX-22.5.0-setup-x64.exe" ("#.into());
        lines.push(r#"    echo [%DATE% %TIME%] Instalando ShareX 22.5.0 x64... >> "%LOGFILE%""#.into());
        lines.push(r#"    start "" /wait "%INST%\ShareX-22.5.0-setup-x64.exe" /VERYSILENT /SUPPRESSMSGBOXES /NORESTART /SP- /MERGETASKS="!run""#.into());
        lines.push(r#"    echo [%DATE% %TIME%] ShareX ExitCode=%errorlevel% >> "%LOGFILE%""#.into());
        lines.push(")".into());
        lines.push(String::new());
    }

    if features.anti_bitlocker_no_reserved_storage {
        lines.push(":: 5. Desativar Reserved Storage e desativar hibernacao apenas em chassis desktop (preserva notebooks/bateria)".into());
        lines.push(r#"echo [%DATE% %TIME%] Desativando Reserved Storage... >> "%LOGFILE%""#.into());
        lines.push(r#""%SystemRoot%\System32\dism.exe" /Online /Set-ReservedStorageState /State:Disabled >> "%LOGFILE%" 2>&1"#.into());
        lines.push(r#""%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -ExecutionPolicy Bypass -Command "$p=@(8,9,10,11,12,14,18,21,30,31,32); $e=@(Get-CimInstance Win32_SystemEnclosure -EA 0); $b=@(Get-CimInstance Win32_Battery -EA 0); $lap=($e | Where-Object { $_.ChassisTypes | Where-Object { $_ -in $p } }).Count -gt 0; if ($e.Count -gt 0 -and -not $lap -and $b.Count -eq 0) { & powercfg.exe /h off; Write-Output 'Hibernate disabled (desktop chassis)' } else { Write-Output 'Hibernate preserved (laptop/battery or unknown chassis)' }" >> "%LOGFILE%" 2>&1"#.into());
        lines.push(String::new());
    }

    lines.push(r#":: 6. Proteger ACLs de C:\ProgramData\DarkSkull\Tools usando SIDs universais (pt-BR safe)"#.into());
    lines.push(r#"if exist "%DSROOT%\Tools" "%SystemRoot%\System32\icacls.exe" "%DSROOT%\Tools" /inheritance:r /grant "*S-1-5-32-544:(OI)(CI)F" /grant "*S-1-5-18:(OI)(CI)F" /grant "*S-1-5-32-545:(OI)(CI)RX" >> "%LOGFILE%" 2>&1"#.into());
    lines.push(String::new());

    lines.push(":: 7. Flag para FirstLogon-DarkSkull.ps1 pular instalacoes de maquina ja concluidas".into());
    lines.push("(".into());
    lines.push(r#"    echo done %DATE% %TIME%"#.into());
    lines.push(r#"    echo CHROME_ASSOC_RC=%DISM_ASSOC_RC%"#.into());
    lines.push(r#") > "%LOGDIR%\setupcomplete-done.flag""#.into());
    lines.push(String::new());

    lines.push(":: 8. Fallback RunOnce apenas se a instalacao ocorrer sem Autounattend.xml (evita corrida com FirstLogonCommands)".into());
    lines.push(r#"if not exist "%SystemRoot%\Panther\Unattend.xml" ("#.into());
    lines.push(r#"    reg.exe ADD "HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\RunOnce" /v "!DarkSkullFirstLogon" /t REG_SZ /d "cmd.exe /c \"powershell.exe -NoProfile -ExecutionPolicy Bypass -File \"C:\ProgramData\DarkSkull\Tools\FirstLogon-DarkSkull.ps1\" ^|^| pause\"" /f >> "%LOGFILE%" 2>&1"#.into());
    lines.push(")".into());
    lines.push(String::new());

    lines.push(r#"echo [%DATE% %TIME%] Dark Skull v3.4 SetupComplete finalizado >> "%LOGFILE%""#.into());
    lines.push("endlocal".into());
    lines.push("exit /b 0".into());

    let mut joined = lines.join("\r\n");
    joined.push_str("\r\n");
    joined
}

/// Generates Dark Skull v3.4 `Fix-VMwareNat.ps1` (returned with CRLF line endings; write with UTF-8 BOM).
pub fn generate_fix_vmware_nat_ps1() -> String {
    const SCRIPT: &str = r#"#Requires -Version 5.1
#Requires -RunAsAdministrator
[CmdletBinding()]
param(
    [switch]$Quiet,
    [switch]$NoPause,
    [switch]$WhatIfOnly,
    [switch]$ScheduleIfPending,
    [switch]$ForceSchedulePostReboot,
    [switch]$FromScheduledTask,
    [int]$WaitSeconds = 15
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Continue'

$darkSkullRoot = 'C:\ProgramData\DarkSkull'
$logDir        = Join-Path $darkSkullRoot 'Logs'
$logFile       = Join-Path $logDir 'vmware-nat-fix.log'
$taskName      = 'DarkSkull-VMwareNatPostReboot'

if (-not (Test-Path -LiteralPath $logDir)) {
    New-Item -ItemType Directory -Path $logDir -Force | Out-Null
}

function Write-NatLog {
    param(
        [string]$Message,
        [string]$Color = 'Gray'
    )
    $line = '[{0}] {1}' -f (Get-Date -Format 'yyyy-MM-dd HH:mm:ss'), $Message
    Add-Content -LiteralPath $logFile -Value $line -Encoding UTF8 -ErrorAction SilentlyContinue
    if (-not $Quiet) {
        Write-Host "  $Message" -ForegroundColor $Color
    }
}

function Register-PostRebootNatTask {
    param([string]$ScriptPath)
    if ($WhatIfOnly) {
        Write-NatLog "[WhatIf] Agendaria tarefa de pos-boot '$taskName'." 'Yellow'
        return
    }
    try {
        $action = New-ScheduledTaskAction -Execute "$env:SystemRoot\System32\WindowsPowerShell\v1.0\powershell.exe" `
            -Argument ('-NoProfile -WindowStyle Hidden -ExecutionPolicy Bypass -File "{0}" -Quiet -NoPause -FromScheduledTask -WaitSeconds 30' -f $ScriptPath)
        $trigger   = New-ScheduledTaskTrigger -AtStartup
        $principal = New-ScheduledTaskPrincipal -UserId 'SYSTEM' -LogonType ServiceAccount -RunLevel Highest
        $settings  = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -ExecutionTimeLimit (New-TimeSpan -Minutes 5)
        Register-ScheduledTask -TaskName $taskName -Action $action -Trigger $trigger -Principal $principal -Settings $settings -Force | Out-Null
        Write-NatLog "Tarefa pos-boot '$taskName' registrada para garantir correcao apos reinicio." 'Cyan'
    } catch {
        Write-NatLog ("Aviso ao registrar tarefa pos-boot '{0}': {1}" -f $taskName, $_.Exception.Message) 'Yellow'
    }
}

function Unregister-PostRebootNatTask {
    if ($WhatIfOnly) { return }
    try {
        if (Get-ScheduledTask -TaskName $taskName -ErrorAction SilentlyContinue) {
            Unregister-ScheduledTask -TaskName $taskName -Confirm:$false -ErrorAction SilentlyContinue
            Write-NatLog "Tarefa pos-boot '$taskName' removida apos aplicacao bem-sucedida." 'DarkGray'
        }
    } catch { }
}

function Merge-IniCsvExclusions {
    param(
        [string]$IniPath,
        [string[]]$RequiredItems
    )
    if (-not (Test-Path -LiteralPath $IniPath -PathType Leaf)) { return $false }
    $rawBytes = [IO.File]::ReadAllBytes($IniPath)
    $hasBom   = ($rawBytes.Length -ge 3 -and $rawBytes[0] -eq 0xEF -and $rawBytes[1] -eq 0xBB -and $rawBytes[2] -eq 0xBF)
    $enc      = New-Object System.Text.UTF8Encoding($hasBom)
    $text     = $enc.GetString($rawBytes)
    $lines    = @($text -split "`r?`n")
    $changed  = $false

    foreach ($key in @('OocExclusions', 'SmartTrimExclusions')) {
        $foundIdx = -1
        for ($i = 0; $i -lt $lines.Count; $i++) {
            if ($lines[$i] -match ("^\s*{0}\s*=" -f [regex]::Escape($key))) {
                $foundIdx = $i
                break
            }
        }
        if ($foundIdx -ge 0) {
            $rhs = ($lines[$foundIdx] -split '=', 2)[1]
            $cur = New-Object System.Collections.Generic.List[string]
            foreach ($tok in ($rhs -split ',')) {
                $trimmed = $tok.Trim()
                if ($trimmed.Length -gt 0 -and -not ($cur -contains $trimmed)) {
                    $cur.Add($trimmed)
                }
            }
            $added = $false
            foreach ($req in $RequiredItems) {
                $exists = $false
                foreach ($c in $cur) {
                    if ($c.Equals($req, [StringComparison]::OrdinalIgnoreCase)) { $exists = $true; break }
                }
                if (-not $exists) {
                    $cur.Add($req)
                    $added = $true
                }
            }
            if ($added) {
                $lines[$foundIdx] = '{0}={1}' -f $key, ($cur -join ',')
                $changed = $true
            }
        }
    }

    if ($changed) {
        if ($WhatIfOnly) {
            Write-NatLog "[WhatIf] Atualizaria OocExclusions/SmartTrimExclusions em $IniPath." 'Yellow'
            return $true
        }
        $stamp = Get-Date -Format 'yyyyMMdd_HHmmss'
        $bak   = '{0}.bak_{1}' -f $IniPath, $stamp
        Copy-Item -LiteralPath $IniPath -Destination $bak -Force
        [IO.File]::WriteAllText($IniPath, ($lines -join "`r`n"), $enc)
        Write-NatLog "Process Lasso atualizado: $IniPath (backup: $(Split-Path -Leaf $bak))" 'Green'
        return $true
    }
    Write-NatLog "Process Lasso ja possui exclusoes VMware: $IniPath" 'DarkGray'
    return $false
}

Write-NatLog '=== Dark Skull v3.4 - Correcao NAT VMware Workstation (NBNS / VMnet8 / Firewall / Process Lasso) ===' 'Cyan'

$dhcpConf = 'C:\ProgramData\VMware\vmnetdhcp.conf'
$deadline = (Get-Date).AddSeconds([Math]::Max(0, $WaitSeconds))
while ((Get-Date) -lt $deadline) {
    $hasConf = Test-Path -LiteralPath $dhcpConf -PathType Leaf
    $hasNat  = $null -ne (Get-Service -Name 'VMware NAT Service' -ErrorAction SilentlyContinue)
    $hasAd   = $null -ne (Get-NetAdapter -Name '*VMnet8*' -IncludeHidden -ErrorAction SilentlyContinue | Select-Object -First 1)
    if ($hasConf -and $hasNat -and $hasAd) { break }
    Start-Sleep -Seconds 2
}

$natSvc   = Get-Service -Name 'VMware NAT Service' -ErrorAction SilentlyContinue
$dhcpSvc  = Get-Service -Name 'VMnetDHCP' -ErrorAction SilentlyContinue
$hasConf  = Test-Path -LiteralPath $dhcpConf -PathType Leaf
$vmnet8   = @(Get-NetAdapter -Name '*VMnet8*' -IncludeHidden -ErrorAction SilentlyContinue)

if (-not $hasConf -and $null -eq $natSvc -and $vmnet8.Count -eq 0) {
    Write-NatLog 'VMware Workstation / servicos NAT ainda nao detectados neste sistema.' 'Yellow'
    if ($ScheduleIfPending) {
        Register-PostRebootNatTask -ScriptPath $MyInvocation.MyCommand.Path
    }
    if (-not $Quiet -and -not $NoPause) {
        Write-Host ''
        $null = Read-Host '  Pressione Enter para voltar'
    }
    exit 0
}

$pendingRebootNeedsTask = $false
if (-not $hasConf -or $null -eq $natSvc -or $vmnet8.Count -eq 0) {
    $pendingRebootNeedsTask = $true
}

# 1. Stop VMware NAT & DHCP services and terminate hung vmnat.exe if needed
foreach ($svcName in @('VMware NAT Service', 'VMnetDHCP')) {
    $s = Get-Service -Name $svcName -ErrorAction SilentlyContinue
    if ($null -ne $s -and $s.Status -ne 'Stopped') {
        if ($WhatIfOnly) {
            Write-NatLog "[WhatIf] Pararia servico '$svcName'." 'Yellow'
        } else {
            Write-NatLog "Parando servico '$svcName'..." 'Gray'
            try { Stop-Service -Name $svcName -Force -ErrorAction SilentlyContinue } catch { }
            $waitEnd = (Get-Date).AddSeconds(10)
            while ((Get-Date) -lt $waitEnd) {
                $sNow = Get-Service -Name $svcName -ErrorAction SilentlyContinue
                if ($null -eq $sNow -or $sNow.Status -eq 'Stopped') { break }
                Start-Sleep -Milliseconds 500
            }
        }
    }
}

foreach ($procName in @('vmnat', 'vmnetdhcp')) {
    $procs = @(Get-Process -Name $procName -ErrorAction SilentlyContinue)
    if ($procs.Count -gt 0) {
        if ($WhatIfOnly) {
            Write-NatLog "[WhatIf] Encerraria processo travado '$procName.exe' (Count=$($procs.Count))." 'Yellow'
        } else {
            Write-NatLog "Encerrando processo '$procName.exe' travado..." 'Yellow'
            $procs | Stop-Process -Force -ErrorAction SilentlyContinue
            Start-Sleep -Milliseconds 500
        }
    }
}

# 2. Patch C:\ProgramData\VMware\vmnetdhcp.conf (subnet-agnostic NBNS fix, UTF-8 No-BOM + CRLF)
if ($hasConf) {
    $utf8NoBom = New-Object System.Text.UTF8Encoding($false)
    $confText  = [IO.File]::ReadAllText($dhcpConf, $utf8NoBom)
    $confLines = @($confText -split "`r?`n")
    $nbnsCount = 0
    for ($i = 0; $i -lt $confLines.Count; $i++) {
        if ($confLines[$i] -match '^([ \t]*)(option[ \t]+netbios-name-servers[ \t]+[^;]+;.*)$') {
            $confLines[$i] = '{0}# Disabled to prevent vmnat.exe NBNS timer infinite-loop bug: {1}' -f $Matches[1], $Matches[2]
            $nbnsCount++
        }
    }
    if ($nbnsCount -gt 0) {
        if ($WhatIfOnly) {
            Write-NatLog "[WhatIf] Desativaria $nbnsCount linha(s) 'option netbios-name-servers' em $dhcpConf." 'Yellow'
        } else {
            $stamp = Get-Date -Format 'yyyyMMdd_HHmmss'
            $bak   = '{0}.bak_{1}' -f $dhcpConf, $stamp
            Copy-Item -LiteralPath $dhcpConf -Destination $bak -Force
            [IO.File]::WriteAllText($dhcpConf, ($confLines -join "`r`n"), $utf8NoBom)
            Write-NatLog "vmnetdhcp.conf corrigido: $nbnsCount linha(s) netbios-name-servers desativada(s) (backup: $(Split-Path -Leaf $bak))." 'Green'
        }
    } else {
        Write-NatLog 'vmnetdhcp.conf ja esta corrigido (nenhuma linha option netbios-name-servers ativa).' 'Green'
    }
} else {
    Write-NatLog "Aviso: $dhcpConf nao encontrado." 'Yellow'
}

# 3. Configure automatic crash recovery on VMware NAT Service & VMnetDHCP
foreach ($svcName in @('VMware NAT Service', 'VMnetDHCP')) {
    if ($null -ne (Get-Service -Name $svcName -ErrorAction SilentlyContinue)) {
        if ($WhatIfOnly) {
            Write-NatLog "[WhatIf] Configuraria recuperacao automatica (reset=60, restart/1000 x3) em '$svcName'." 'Yellow'
        } else {
            & "$env:SystemRoot\System32\sc.exe" failure $svcName reset= 60 actions= restart/1000/restart/1000/restart/1000 2>&1 | Out-Null
            Write-NatLog "Recuperacao automatica configurada em '$svcName' (reset=60s, restart=1000ms x3)." 'Green'
        }
    }
}

# 4. Disable IPv6 (ms_tcpip6) on VMware Network Adapter VMnet8
if ($vmnet8.Count -gt 0) {
    foreach ($ad in $vmnet8) {
        $bind = Get-NetAdapterBinding -Name $ad.Name -ComponentID 'ms_tcpip6' -ErrorAction SilentlyContinue
        if ($null -ne $bind -and $bind.Enabled) {
            if ($WhatIfOnly) {
                Write-NatLog "[WhatIf] Desativaria IPv6 (ms_tcpip6) em '$($ad.Name)'." 'Yellow'
            } else {
                try {
                    Disable-NetAdapterBinding -Name $ad.Name -ComponentID 'ms_tcpip6' -Confirm:$false -ErrorAction Stop
                    Write-NatLog "IPv6 (ms_tcpip6) desativado em '$($ad.Name)'." 'Green'
                } catch {
                    Write-NatLog ("Aviso ao desativar IPv6 em '{0}': {1}" -f $ad.Name, $_.Exception.Message) 'Yellow'
                }
            }
        } elseif ($null -ne $bind) {
            Write-NatLog "IPv6 (ms_tcpip6) ja desativado em '$($ad.Name)'." 'Green'
        }
    }
} else {
    Write-NatLog 'Adaptador VMware Network Adapter VMnet8 nao encontrado ainda.' 'Yellow'
}

# 5. Windows Firewall Allow rules (Inbound + Outbound) for vmnat.exe & vmnetdhcp.exe
$fwTargets = @(
    @{ Path = 'C:\Windows\SysWOW64\vmnat.exe';     OutName = 'VMware NAT Service (SysWOW64)';     InName = 'VMware NAT Service (SysWOW64) In' },
    @{ Path = 'C:\Windows\SysWOW64\vmnetdhcp.exe'; OutName = 'VMware DHCP Service (SysWOW64)';    InName = 'VMware DHCP Service (SysWOW64) In' },
    @{ Path = 'C:\Windows\System32\vmnat.exe';     OutName = 'VMware NAT Service (System32)';     InName = 'VMware NAT Service (System32) In' },
    @{ Path = 'C:\Windows\System32\vmnetdhcp.exe'; OutName = 'VMware DHCP Service (System32)';    InName = 'VMware DHCP Service (System32) In' }
)
foreach ($fw in $fwTargets) {
    if (-not (Test-Path -LiteralPath $fw.Path -PathType Leaf)) { continue }
    foreach ($spec in @(
        @{ DisplayName = $fw.OutName; Direction = 'Outbound' },
        @{ DisplayName = $fw.InName;  Direction = 'Inbound' }
    )) {
        $existing = @(Get-NetFirewallRule -DisplayName $spec.DisplayName -ErrorAction SilentlyContinue)
        if ($existing.Count -eq 0) {
            if ($WhatIfOnly) {
                Write-NatLog "[WhatIf] Criaria regra Firewall '$($spec.DisplayName)' ($($spec.Direction) Allow -> $($fw.Path))." 'Yellow'
            } else {
                try {
                    New-NetFirewallRule -DisplayName $spec.DisplayName -Direction $spec.Direction -Action Allow `
                        -Program $fw.Path -Profile Any -Enabled True -ErrorAction Stop | Out-Null
                    Write-NatLog "Firewall liberado: $($spec.DisplayName) ($($spec.Direction))." 'Green'
                } catch {
                    Write-NatLog ("Aviso regra Firewall '{0}': {1}" -f $spec.DisplayName, $_.Exception.Message) 'Yellow'
                }
            }
        } else {
            Write-NatLog "Regra Firewall ja existe: $($spec.DisplayName)." 'DarkGray'
        }
    }
}

# 6. Start VMnetDHCP + VMware NAT Service and renew VMnet8 IP (without WINS)
foreach ($svcName in @('VMnetDHCP', 'VMware NAT Service')) {
    $s = Get-Service -Name $svcName -ErrorAction SilentlyContinue
    if ($null -ne $s) {
        if ($WhatIfOnly) {
            Write-NatLog "[WhatIf] Iniciaria servico '$svcName' (atual: $($s.Status))." 'Yellow'
        } else {
            try {
                if ($s.Status -ne 'Running') { Start-Service -Name $svcName -ErrorAction Stop }
                $sCheck = Get-Service -Name $svcName -ErrorAction SilentlyContinue
                Write-NatLog "Servico '$svcName': $($sCheck.Status)." 'Green'
            } catch {
                Write-NatLog ("Aviso ao iniciar '{0}': {1}" -f $svcName, $_.Exception.Message) 'Yellow'
            }
        }
    }
}

if ($vmnet8.Count -gt 0 -and -not $WhatIfOnly) {
    foreach ($ad in $vmnet8) {
        try {
            & "$env:SystemRoot\System32\ipconfig.exe" /release "$($ad.Name)" 2>&1 | Out-Null
            & "$env:SystemRoot\System32\ipconfig.exe" /renew "$($ad.Name)" 2>&1 | Out-Null
            Write-NatLog "IP renovado em '$($ad.Name)' (sem WINS NBNS)." 'Green'
        } catch {
            Write-NatLog ("Aviso ao renovar IP em '{0}': {1}" -f $ad.Name, $_.Exception.Message) 'Yellow'
        }
    }
}

# 7. Process Lasso (prolasso.ini) exclusions if installed
$lassoCandidates = New-Object System.Collections.Generic.List[string]
$globalLasso = 'C:\ProgramData\ProcessLasso\config\prolasso.ini'
if (Test-Path -LiteralPath $globalLasso -PathType Leaf) { $lassoCandidates.Add($globalLasso) }
foreach ($uDir in @(Get-ChildItem -LiteralPath "$env:SystemDrive\Users" -Directory -ErrorAction SilentlyContinue)) {
    if ($uDir.Name -in @('Public', 'Default', 'Default User', 'All Users')) { continue }
    $uIni = Join-Path $uDir.FullName 'AppData\Roaming\ProcessLasso\config\prolasso.ini'
    if (Test-Path -LiteralPath $uIni -PathType Leaf) { $lassoCandidates.Add($uIni) }
}
$lassoModified = $false
foreach ($ini in $lassoCandidates) {
    if (Merge-IniCsvExclusions -IniPath $ini -RequiredItems @('vmnat.exe', 'vmnetdhcp.exe', 'vmware-vmx.exe')) {
        $lassoModified = $true
    }
}
if ($lassoModified -and -not $WhatIfOnly) {
    $govSvc = Get-Service -Name 'ProcessGovernor' -ErrorAction SilentlyContinue
    if ($null -ne $govSvc -and $govSvc.Status -eq 'Running') {
        try {
            Restart-Service -Name 'ProcessGovernor' -Force -ErrorAction Stop
            Write-NatLog 'Servico ProcessGovernor reiniciado para aplicar exclusoes VMware.' 'Green'
        } catch {
            Write-NatLog ("Aviso ao reiniciar ProcessGovernor: {0}" -f $_.Exception.Message) 'Yellow'
        }
    } else {
        $govProc = @(Get-Process -Name 'ProcessGovernor' -ErrorAction SilentlyContinue)
        if ($govProc.Count -gt 0) {
            $govPath = $govProc[0].Path
            $govProc | Stop-Process -Force -ErrorAction SilentlyContinue
            Start-Sleep -Milliseconds 800
            if ($govPath -and (Test-Path -LiteralPath $govPath -PathType Leaf)) {
                Start-Process -FilePath $govPath -WindowStyle Hidden -ErrorAction SilentlyContinue
                Write-NatLog 'ProcessGovernor reiniciado para aplicar exclusoes VMware.' 'Green'
            }
        }
    }
}

# 8. Manage post-reboot task
if ($ForceSchedulePostReboot -or ($ScheduleIfPending -and $pendingRebootNeedsTask)) {
    Register-PostRebootNatTask -ScriptPath $MyInvocation.MyCommand.Path
} elseif ($FromScheduledTask -and -not $pendingRebootNeedsTask) {
    Unregister-PostRebootNatTask
} elseif (-not $pendingRebootNeedsTask -and -not $ScheduleIfPending) {
    Unregister-PostRebootNatTask
}

Write-NatLog '=== Correcao NAT VMware concluida! (Nao clique em "Restore Defaults" no Virtual Network Editor) ===' 'Green'

if (-not $Quiet -and -not $NoPause) {
    Write-Host ''
    $null = Read-Host '  Pressione Enter para voltar'
}
exit 0
"#;
    normalize_crlf(SCRIPT)
}

/// Writes generated Dark Skull v3.4 deployment files into the configured staging workspace
/// using strict UTF-8 BOM/No-BOM and CRLF rules.
pub fn generate_all_to_staging(cfg: &StudioConfig) -> Result<Vec<PathBuf>, String> {
    let mut written = Vec::new();

    let ei_path = cfg.work_root.join("ei.cfg");
    write_text_strict(&ei_path, &generate_ei_cfg(&cfg.features), false)?;
    written.push(ei_path);

    let unattend_path = cfg.work_root.join("Autounattend.xml");
    write_text_strict(
        &unattend_path,
        &generate_autounattend_xml(&cfg.features),
        false,
    )?;
    written.push(unattend_path);

    let setup_path = cfg.work_root.join("SetupComplete.cmd");
    write_text_strict(
        &setup_path,
        &generate_setup_complete_cmd(&cfg.features),
        false,
    )?;
    written.push(setup_path);

    if cfg.features.vmware_nat_nbns_fix {
        let vmware_nat_path = cfg.tools_dir().join("Fix-VMwareNat.ps1");
        write_text_strict(&vmware_nat_path, &generate_fix_vmware_nat_ps1(), true)?;
        written.push(vmware_nat_path);
    }

    Ok(written)
}

/// Returns friendly labels and paths for all editable Dark Skull v3.4 scripts and config files.
pub fn editable_script_catalog(cfg: &StudioConfig) -> Vec<(String, PathBuf)> {
    vec![
        (
            "Autounattend.xml (Unattend Setup)".to_string(),
            cfg.work_root.join("Autounattend.xml"),
        ),
        (
            "ei.cfg (Edition / Channel)".to_string(),
            cfg.work_root.join("ei.cfg"),
        ),
        (
            "SetupComplete.cmd (Pre-OOBE)".to_string(),
            cfg.work_root.join("SetupComplete.cmd"),
        ),
        (
            "Build-DarkSkullV3.ps1 (ISO Builder)".to_string(),
            cfg.work_root.join("Build-DarkSkullV3.ps1"),
        ),
        (
            "Set-DarkSkullOfflineV3.ps1 (Offline Registry)".to_string(),
            cfg.work_root.join("Set-DarkSkullOfflineV3.ps1"),
        ),
        (
            "FirstLogon-DarkSkull.ps1 (Post-OOBE First Logon)".to_string(),
            cfg.tools_dir().join("FirstLogon-DarkSkull.ps1"),
        ),
        (
            "Install-OnlineApps.ps1 (Online Apps)".to_string(),
            cfg.tools_dir().join("Install-OnlineApps.ps1"),
        ),
        (
            "Fix-VMwareNat.ps1 (VMware NAT / NBNS Fix)".to_string(),
            cfg.tools_dir().join("Fix-VMwareNat.ps1"),
        ),
        (
            "Deploy-AIStack.ps1 (AI Stack Deployer)".to_string(),
            cfg.tools_dir().join("Deploy-AIStack.ps1"),
        ),
        (
            "Apply-SophiaDarkSkull.ps1 (Sophia Tweaks)".to_string(),
            cfg.tools_dir().join("Apply-SophiaDarkSkull.ps1"),
        ),
        (
            "DarkSkull-Toolbox.ps1 (Main Toolbox)".to_string(),
            cfg.tools_dir().join("DarkSkull-Toolbox.ps1"),
        ),
        (
            "DarkSkull-RamCleaner.ps1 (RAM Cleaner)".to_string(),
            cfg.tools_dir().join("DarkSkull-RamCleaner.ps1"),
        ),
        (
            "DarkSkull-DiskCleaner.ps1 (Disk Cleaner)".to_string(),
            cfg.tools_dir().join("DarkSkull-DiskCleaner.ps1"),
        ),
        (
            "DarkSkull-AppUninstaller.ps1 (App Uninstaller)".to_string(),
            cfg.tools_dir().join("DarkSkull-AppUninstaller.ps1"),
        ),
        (
            "DarkSkull-Maintenance.ps1 (System Maintenance)".to_string(),
            cfg.tools_dir().join("DarkSkull-Maintenance.ps1"),
        ),
        (
            "AutoClean-Temp.ps1 (Temp AutoClean)".to_string(),
            cfg.tools_dir().join("AutoClean-Temp.ps1"),
        ),
        (
            "Office2021-ptBR.xml (Office ODT Config)".to_string(),
            cfg.program_data_root()
                .join("Office")
                .join("Office2021-ptBR.xml"),
        ),
        (
            "DefaultApps-Chrome.xml (Chrome Associations)".to_string(),
            cfg.program_data_root().join("DefaultApps-Chrome.xml"),
        ),
        (
            "payload-manifest.json (Offline Payload Manifest)".to_string(),
            cfg.manifest_path(),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Language;
    use crate::preflight::validate_file_encoding;
    use tempfile::tempdir;

    #[test]
    fn test_generate_ei_cfg_variants() {
        let mut features = FeatureToggles::default();
        let pro = generate_ei_cfg(&features);
        assert_eq!(
            pro,
            "[EditionID]\r\nProfessional\r\n[Channel]\r\nRetail\r\n[VL]\r\n0\r\n"
        );

        features.oem_pro_ei_cfg = false;
        let picker = generate_ei_cfg(&features);
        assert!(!picker.contains("[EditionID]"));
        assert_eq!(picker, "[Channel]\r\nRetail\r\n[VL]\r\n0\r\n");
    }

    #[test]
    fn test_generate_autounattend_xml_features() {
        let mut features = FeatureToggles::default();
        let full = generate_autounattend_xml(&features);
        assert!(full.contains("BypassNRO"));
        assert!(full.contains(r"C:\ProgramData\DarkSkull\Tools\ViVeTool\ViVeTool.exe /disable /id:60813048 /store:both"));
        assert!(full.contains("FirstLogon-DarkSkull.ps1"));
        assert!(full.contains("|| pause"));
        assert!(full.contains("pt-BR"));
        assert!(!full.starts_with('\u{FEFF}'));
        assert!(!full.replace("\r\n", "").contains('\n'));

        features.classic_menu_specialize = false;
        let no_vive = generate_autounattend_xml(&features);
        assert!(no_vive.contains("BypassNRO"));
        assert!(!no_vive.contains("ViVeTool.exe"));

        features.bypass_nro_oobe = false;
        let no_spec = generate_autounattend_xml(&features);
        assert!(!no_spec.contains("<settings pass=\"specialize\">"));
    }

    #[test]
    fn test_generate_setup_complete_cmd_invariants() {
        let features = FeatureToggles::default();
        let cmd = generate_setup_complete_cmd(&features);
        assert!(!cmd.to_ascii_lowercase().contains("compact.exe"));
        assert!(cmd.contains("VC_redist.x64.exe"));
        assert!(cmd.contains("VC_redist.x86.exe"));
        assert!(cmd.contains("googlechromestandaloneenterprise64.msi"));
        assert!(cmd.contains("DefaultApps-Chrome.xml"));
        assert!(cmd.contains("winrar-x64.exe"));
        assert!(cmd.contains("ShareX-22.5.0-setup-x64.exe"));
        assert!(cmd.contains("Set-ReservedStorageState /State:Disabled"));
        assert!(cmd.contains("powercfg.exe /h off"));
        assert!(cmd.contains("*S-1-5-32-544:(OI)(CI)F"));
        assert!(cmd.contains("*S-1-5-18:(OI)(CI)F"));
        assert!(cmd.contains("*S-1-5-32-545:(OI)(CI)RX"));
        assert!(!cmd.contains("BUILTIN\\Administrators"));
        assert!(cmd.contains("setupcomplete-done.flag"));
        assert!(cmd.contains("CHROME_ASSOC_RC=%DISM_ASSOC_RC%"));
        assert!(cmd.contains(r#"if not exist "%SystemRoot%\Panther\Unattend.xml""#));
        assert!(cmd.contains("!DarkSkullFirstLogon"));
        assert!(cmd.contains("^|^| pause"));
        assert!(!cmd.replace("\r\n", "").contains('\n'));
    }

    #[test]
    fn test_generate_fix_vmware_nat_ps1_content() {
        let ps1 = generate_fix_vmware_nat_ps1();
        assert!(ps1.contains("vmnetdhcp.conf"));
        assert!(ps1.contains("netbios-name-servers"));
        assert!(ps1.contains("sc.exe"));
        assert!(ps1.contains("restart/1000/restart/1000/restart/1000"));
        assert!(ps1.contains("ms_tcpip6"));
        assert!(ps1.contains("New-NetFirewallRule"));
        assert!(ps1.contains("prolasso.ini"));
        assert!(ps1.contains("DarkSkull-VMwareNatPostReboot"));
        assert!(!ps1.replace("\r\n", "").contains('\n'));
    }

    #[test]
    fn test_generate_all_to_staging_bom_and_crlf() {
        let dir = tempdir().expect("tempdir");
        let cfg = StudioConfig {
            language: Language::PtBr,
            edition_name: "Windows 11 Pro Dark Skull v3.4".to_string(),
            edition_build: "26300.10251".to_string(),
            work_root: dir.path().to_path_buf(),
            source_iso: dir.path().join("Windows.iso"),
            target_iso: dir.path().join("out.iso"),
            output_dir: dir.path().join("outputs"),
            features: FeatureToggles::default(),
        };

        let written = generate_all_to_staging(&cfg).expect("generate_all_to_staging");
        assert_eq!(written.len(), 4);

        for path in &written {
            let (has_bom, bare_lf) = validate_file_encoding(path).expect("encoding");
            assert_eq!(bare_lf, 0, "bare LF in {}", path.display());
            if path.extension().and_then(|e| e.to_str()) == Some("ps1") {
                assert!(has_bom, "expected UTF-8 BOM for {}", path.display());
            } else {
                assert!(!has_bom, "expected NO BOM for {}", path.display());
            }
        }

        let catalog = editable_script_catalog(&cfg);
        assert_eq!(catalog.len(), 19);
    }
}
