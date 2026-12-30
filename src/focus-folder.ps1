$ErrorActionPreference = 'Stop'
$folder = $env:TURBO_REVEAL_FOLDER
if (!$folder) { exit }
$shell = New-Object -ComObject Shell.Application
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class TurboFolderWindow {
    [DllImport("user32.dll")] public static extern bool IsIconic(IntPtr w);
    [DllImport("user32.dll")] public static extern bool ShowWindowAsync(IntPtr w, int mode);
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr w);
    [DllImport("user32.dll")] public static extern int GetWindowLong(IntPtr w, int index);
    [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr w, IntPtr after, int x, int y, int cx, int cy, uint flags);
}
'@
for ($attempt = 0; $attempt -lt 16; $attempt++) {
    foreach ($view in $shell.Windows()) {
        try {
            if ([IO.Path]::GetFileName($view.FullName) -ne 'explorer.exe') { continue }
            if ($view.Document.Folder.Self.Path.TrimEnd('\') -ne $folder.TrimEnd('\')) { continue }
            $window = [IntPtr]$view.HWND
            if ([TurboFolderWindow]::IsIconic($window)) {
                [void][TurboFolderWindow]::ShowWindowAsync($window, 9)
                Start-Sleep -Milliseconds 80
            }
            # Foreground activation may be restricted for background engines. Raise the
            # window without taking keyboard input or changing an existing pinned state.
            if (([TurboFolderWindow]::GetWindowLong($window, -20) -band 8) -eq 0) {
                if ([TurboFolderWindow]::SetWindowPos($window, [IntPtr](-1), 0, 0, 0, 0, 0x53)) {
                    try { Start-Sleep -Milliseconds 900 }
                    finally { [void][TurboFolderWindow]::SetWindowPos($window, [IntPtr](-2), 0, 0, 0, 0, 0x13) }
                }
            }
            [void][TurboFolderWindow]::SetForegroundWindow($window)
            exit
        } catch { continue }
    }
    Start-Sleep -Milliseconds 120
}
