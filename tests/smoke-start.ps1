<#
.SYNOPSIS
  Starts Partferry.exe, checks that it is still running after a while and
  prints the Windows event log entries of a crash (.NET exception text).
#>
param([Parameter(Mandatory)] [string] $Exe, [int] $Seconds = 20)
$ErrorActionPreference = 'Stop'
$Exe = (Resolve-Path $Exe).Path
$since = Get-Date
$p = Start-Process -FilePath $Exe -PassThru
Start-Sleep -Seconds $Seconds
if (-not $p.HasExited) {
    Write-Host "Partferry läuft nach $Seconds s noch (Fenster: '$($p.MainWindowTitle)')." -ForegroundColor Green
    Stop-Process -Id $p.Id -Force
    exit 0
}
Write-Host "Partferry wurde beendet (Code 0x$('{0:X8}' -f $p.ExitCode))." -ForegroundColor Red
Start-Sleep -Seconds 3
Get-WinEvent -FilterHashtable @{ LogName = 'Application'; StartTime = $since } -ErrorAction SilentlyContinue |
    Where-Object { $_.ProviderName -in '.NET Runtime', 'Application Error', 'Windows Error Reporting' } |
    ForEach-Object { "---- $($_.ProviderName) ----`n$($_.Message)" } | Out-Host
$crash = Join-Path $env:LOCALAPPDATA 'Partferry\crash.log'
if (Test-Path $crash) { Write-Host '---- crash.log ----'; Get-Content $crash | Out-Host }
exit 1
