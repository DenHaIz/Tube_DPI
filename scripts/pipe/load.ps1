param($sec = 120)
$a = Get-Process TubeDPI, winws2 | Select-Object Id, ProcessName, SessionId, CPU
$wv = Get-CimInstance Win32_Process -Filter "name='msedgewebview2.exe'" | Where-Object { $_.CommandLine -match 'Tube DPI' }
$wa = $wv | ForEach-Object { Get-Process -Id $_.ProcessId -ErrorAction SilentlyContinue } | Measure-Object CPU -Sum
Start-Sleep $sec
foreach ($x in $a) {
  $y = Get-Process -Id $x.Id -ErrorAction SilentlyContinue
  if (-not $y) { "{0} pid={1} GONE" -f $x.ProcessName, $x.Id; continue }
  "{0,-8} pid={1,-6} s={2} cpu={3:N2}s/{4}s mem={5:N0}MB priv={6:N0}MB handles={7} threads={8}" -f $x.ProcessName, $x.Id, $x.SessionId, ($y.CPU - $x.CPU), $sec, ($y.WS / 1MB), ($y.PrivateMemorySize64 / 1MB), $y.Handles, $y.Threads.Count
}
$wb = $wv | ForEach-Object { Get-Process -Id $_.ProcessId -ErrorAction SilentlyContinue }
"webview2 procs={0} cpu={1:N2}s mem={2:N0}MB" -f ($wb | Measure-Object).Count, (($wb | Measure-Object CPU -Sum).Sum - $wa.Sum), (($wb | Measure-Object WorkingSet64 -Sum).Sum / 1MB)
