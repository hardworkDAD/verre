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
using System.Collections.Generic;
using System.Text;

public static class VerreWindowStyle {
    private delegate bool VisitWindow(IntPtr handle, IntPtr data);
    [DllImport("user32.dll")]
    private static extern bool EnumWindows(VisitWindow callback, IntPtr data);
    [DllImport("user32.dll")]
    private static extern uint GetWindowThreadProcessId(IntPtr handle, out uint process);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    private static extern int GetWindowText(IntPtr handle, StringBuilder name, int capacity);
    [DllImport("user32.dll")]
    private static extern bool IsWindowVisible(IntPtr handle);
    [DllImport("user32.dll", EntryPoint = "GetWindowLongW", SetLastError = true)]
    public static extern int ReadStyle(IntPtr handle, int index);


    public static IntPtr FindCaptionedWindow(uint process) {
        IntPtr match = IntPtr.Zero;
        EnumWindows((handle, data) => {
            uint owner;
            GetWindowThreadProcessId(handle, out owner);
            if (owner != process || !IsWindowVisible(handle)) return true;
            var title = new StringBuilder(256);
            GetWindowText(handle, title, title.Capacity);
            if (!String.Equals(title.ToString(), "Verre", StringComparison.Ordinal)) return true;
            match = handle;
            return false;
        }, IntPtr.Zero);
        return match;
    }
}
'@

$oldHome = $env:VERRE_HOME
$oldVerify = $env:VERRE_VERIFY_NATIVE_CAPTION
$process = $null
try {
    $env:VERRE_HOME = $TestHome
    $env:VERRE_VERIFY_NATIVE_CAPTION = "1"
    New-Item -ItemType Directory -Path $TestHome -Force | Out-Null
    '{"prefs":{"local":{"theme":"light","themeId":"parchment","themeBg":"#f5edd8"}}}' |
        Set-Content -Encoding utf8 -LiteralPath (Join-Path $TestHome 'state.json')
    $process = Start-Process -FilePath $App -PassThru
    $timer = [Diagnostics.Stopwatch]::StartNew()
    do {
        Start-Sleep -Milliseconds 250
        $process.Refresh()
        if ($process.HasExited) { throw "Verre exited before showing a window: $($process.ExitCode)" }
        # WebView2 also creates popup/helper HWNDs. Verify the actual Verre window by PID and title.
        $handle = [VerreWindowStyle]::FindCaptionedWindow([uint32]$process.Id)
    } while ($handle -eq [IntPtr]::Zero -and $timer.Elapsed.TotalSeconds -lt 30)

    if ($handle -eq [IntPtr]::Zero) { throw 'Verre did not show its main window within 30 seconds' }
    $style = [VerreWindowStyle]::ReadStyle($handle, -16) # GWL_STYLE
    # WS_CAPTION | WS_SYSMENU | WS_THICKFRAME | WS_MINIMIZEBOX | WS_MAXIMIZEBOX
    $required = 0x00CF0000
    if (($style -band $required) -ne $required) {
        throw ('Missing native Windows caption or frame: style 0x{0:X8}' -f $style)
    }
    Write-Host 'Native Windows title bar, system menu and resize frame verified'
    if ([Environment]::OSVersion.Version.Build -ge 22000) {
        $trace = Join-Path $TestHome 'windows-caption-check.log'
        $timer.Restart()
        $matched = $false
        do {
            if (Test-Path -LiteralPath $trace) {
                $matched = (Get-Content -LiteralPath $trace) -contains '00d8edf5 00000000'
            }
            if (!$matched) { Start-Sleep -Milliseconds 250 }
        } while (!$matched -and $timer.Elapsed.TotalSeconds -lt 10)
        if (!$matched) { throw 'DWM did not accept the expected parchment caption and text COLORREFs' }
        Write-Host 'Windows DWM accepted the parchment caption and contrasting text'
    }
} finally {
    if ($process -and !$process.HasExited) {
        [void]$process.CloseMainWindow()
        if (!$process.WaitForExit(3000)) {
            Stop-Process -Id $process.Id -Force
            [void]$process.WaitForExit(5000)
        }
    }
    $env:VERRE_HOME = $oldHome
    $env:VERRE_VERIFY_NATIVE_CAPTION = $oldVerify
}
