param(
    [Parameter(Mandatory = $true)]
    [string]$App,
    [Parameter(Mandatory = $true)]
    [string]$TestHome
)

$ErrorActionPreference = 'Stop'
Add-Type @'
using System;
using System.Runtime.InteropServices;

public static class VerreWindowStyle {
    [DllImport("user32.dll", EntryPoint = "GetWindowLongW", SetLastError = true)]
    public static extern int ReadStyle(IntPtr handle, int index);
}
'@

$oldHome = $env:VERRE_HOME
$process = $null
try {
    $env:VERRE_HOME = $TestHome
    $process = Start-Process -FilePath $App -PassThru
    $timer = [Diagnostics.Stopwatch]::StartNew()
    do {
        Start-Sleep -Milliseconds 250
        $process.Refresh()
        if ($process.HasExited) { throw "Verre exited before showing a window: $($process.ExitCode)" }
        $handle = $process.MainWindowHandle
    } while ($handle -eq [IntPtr]::Zero -and $timer.Elapsed.TotalSeconds -lt 30)

    if ($handle -eq [IntPtr]::Zero) { throw 'Verre did not show a native window' }
    $style = [VerreWindowStyle]::ReadStyle($handle, -16) # GWL_STYLE
    # WS_CAPTION | WS_SYSMENU | WS_THICKFRAME | WS_MINIMIZEBOX | WS_MAXIMIZEBOX
    $required = 0x00CF0000
    if (($style -band $required) -ne $required) {
        throw ('Missing native Windows caption or frame: style 0x{0:X8}' -f $style)
    }
    Write-Host 'Native Windows title bar, system menu and resize frame verified'
} finally {
    if ($process -and !$process.HasExited) {
        [void]$process.CloseMainWindow()
        if (!$process.WaitForExit(3000)) {
            Stop-Process -Id $process.Id -Force
            [void]$process.WaitForExit(5000)
        }
    }
    $env:VERRE_HOME = $oldHome
}
