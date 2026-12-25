# Turns Windows' virus scanner on for files as they are opened and written, which GitHub turns off on its runners.
Get-MpPreference | Select-Object DisableRealtimeMonitoring,ExclusionPath,ExclusionProcess,DisableIOAVProtection,DisableBehaviorMonitoring | Format-List
Get-MpPreference | ForEach-Object { foreach ($p in $_.ExclusionPath) { Remove-MpPreference -ExclusionPath $p }; foreach ($p in $_.ExclusionProcess) { Remove-MpPreference -ExclusionProcess $p } }
Set-MpPreference -DisableRealtimeMonitoring $false -DisableBehaviorMonitoring $false -DisableIOAVProtection $false -DisableScriptScanning $false
Start-Sleep 10
Get-MpComputerStatus | Select-Object RealTimeProtectionEnabled,OnAccessProtectionEnabled,BehaviorMonitorEnabled | Format-List
if (-not (Get-MpComputerStatus).OnAccessProtectionEnabled) { exit 1 }
