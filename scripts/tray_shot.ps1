param([string]$Out = "$env:USERPROFILE\tdpi\tray.png")
# Opens the Tube DPI tray menu (posts a right-click to the tray-icon window) and takes a screenshot.
Add-Type @'
using System;
using System.Runtime.InteropServices;
using System.Text;
public static class W {
  [DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
  [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
  [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr h, uint m, IntPtr w, IntPtr l);
  [DllImport("user32.dll")] public static extern int GetSystemMetrics(int i);
  public delegate bool EnumProc(IntPtr h, IntPtr p);
  [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc f, IntPtr p);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern int GetClassName(IntPtr h, StringBuilder s, int n);
  [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
  public static IntPtr Find(uint pid) {
    IntPtr found = IntPtr.Zero;
    EnumWindows((h, p) => {
      var sb = new StringBuilder(64); GetClassName(h, sb, 64);
      uint wp; GetWindowThreadProcessId(h, out wp);
      if (sb.ToString() == "tray_icon_app" && wp == pid) { found = h; return false; }
      return true;
    }, IntPtr.Zero);
    return found;
  }
}
'@
[W]::SetProcessDPIAware() | Out-Null
Add-Type -AssemblyName System.Drawing, System.Windows.Forms
$proc = Get-Process TubeDPI -ErrorAction Stop | Select-Object -First 1
$h = [W]::Find([uint32]$proc.Id)
if ($h -eq [IntPtr]::Zero) { 'no tray window' | Out-File "$Out.txt"; exit 1 }
$sw = [W]::GetSystemMetrics(0); $sh = [W]::GetSystemMetrics(1)
[W]::SetCursorPos($sw - 300, $sh - 60) | Out-Null
[W]::PostMessage($h, 6002, [IntPtr]::Zero, [IntPtr]0x205) | Out-Null
Start-Sleep -Milliseconds 1500
$bmp = New-Object System.Drawing.Bitmap $sw, $sh
$g = [System.Drawing.Graphics]::FromImage($bmp)
$g.CopyFromScreen(0, 0, 0, 0, $bmp.Size)
$bmp.Save($Out, [System.Drawing.Imaging.ImageFormat]::Png)
[System.Windows.Forms.SendKeys]::SendWait('{ESC}')
"ok $sw x $sh" | Out-File "$Out.txt"
