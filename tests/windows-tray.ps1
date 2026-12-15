#Requires -Version 7.4
# Pass the path to a portable Windows build with libunwind.dll beside it.
param([Parameter(Mandatory)][string]$Exe)
$ErrorActionPreference = 'Stop'
$Exe = (Resolve-Path -LiteralPath $Exe).Path
if (Get-NetTCPConnection -State Listen | Where-Object LocalPort -eq 45874) {
    throw 'Exit the running instance of LAN Transfer before testing.'
}
$config = [IO.Directory]::CreateTempSubdirectory('lan-tray-test-')
$process = $null
try {
    Set-Content -LiteralPath (Join-Path $config.FullName 'settings.json') -Value '{"receive":false,"check_updates":false,"close_to_tray":true}'
    $process = Start-Process -FilePath $Exe -ArgumentList '--hidden' -PassThru -Environment @{
        LAN_TRANSFER_CONFIG_DIR = $config.FullName
    }
    Start-Sleep -Seconds 3
    # Winit can keep an untitled helper window even when the main one is hidden.
    if ($process.HasExited -or (Get-Process -Id $process.Id).MainWindowTitle -eq '邻传') {
        throw 'Expected startup in the tray.'
    }
    $busy = 0
    foreach ($cycle in 1..5) {
        $client = [Net.Sockets.TcpClient]::new('127.0.0.1', 45874)
        try {
            $client.GetStream().Write([Text.Encoding]::ASCII.GetBytes('LANT-SHOW'), 0, 9)
        } finally {
            $client.Dispose()
        }
        Start-Sleep -Milliseconds (500 * $cycle)
        $window = Get-Process -Id $process.Id
        if ($window.MainWindowTitle -ne '邻传' -or !$window.CloseMainWindow()) {
            throw "Could not open and close the window in cycle $cycle"
        }
        Start-Sleep -Milliseconds 650
        $hidden = Get-Process -Id $process.Id
        if ($hidden.MainWindowTitle -eq '邻传') { throw 'Window still visible' }
        $before = $hidden.CPU
        Start-Sleep -Seconds 2
        $used = (Get-Process -Id $process.Id).CPU - $before
        "Cycle $cycle - $used CPU seconds in 2 seconds"
        if ($used -gt 0.4) { $busy++ }
    }
    if ($busy) { throw "High idle CPU in $busy cycles" }
} finally {
    if ($process -and !$process.HasExited) {
        Stop-Process -InputObject $process
        $process.WaitForExit()
    }
    # Only this script's isolated settings file and empty temporary directory.
    $settings = Join-Path $config.FullName 'settings.json'
    if (Test-Path -LiteralPath $settings) { Remove-Item -LiteralPath $settings }
    $config.Delete()
}
