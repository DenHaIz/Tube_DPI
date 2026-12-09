param([string]$Dir = "$env:USERPROFILE\tdpi-edge")
# Headless Edge (Chromium TLS + QUIC, like Chrome and Discord) loads pages through the running bypass.
$edge = @("${env:ProgramFiles(x86)}\Microsoft\Edge\Application\msedge.exe", "$env:ProgramFiles\Microsoft\Edge\Application\msedge.exe") | Where-Object { Test-Path $_ } | Select-Object -First 1
if (-not $edge) { 'no edge'; exit 1 }
New-Item -ItemType Directory -Force $Dir | Out-Null
$urls = @(
  @{ n = 'youtube'; u = 'https://www.youtube.com/' },
  @{ n = 'discord_app'; u = 'https://discord.com/app' },
  @{ n = 'discord_api'; u = 'https://discord.com/api/v10/gateway' },
  @{ n = 'ytimg'; u = 'https://i.ytimg.com/vi/jNQXAC9IVRw/hqdefault.jpg' }
)
foreach ($x in $urls) {
  $out = Join-Path $Dir "$($x.n).html"
  $log = Join-Path $Dir "$($x.n).netlog.json"
  $prof = Join-Path $Dir "profile-$($x.n)"
  Remove-Item $out, $log -ErrorAction SilentlyContinue
  $sw = [Diagnostics.Stopwatch]::StartNew()
  $p = Start-Process $edge -ArgumentList @('--headless=new', '--disable-gpu', "--user-data-dir=`"$prof`"", '--no-first-run', '--window-size=1280,800',
      "--log-net-log=`"$log`"", '--net-log-capture-mode=Default', '--virtual-time-budget=15000', '--timeout=25000', '--dump-dom', $x.u) `
      -RedirectStandardOutput $out -PassThru -WindowStyle Hidden
  if (-not $p.WaitForExit(40000)) { Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue; $to = ' TIMEOUT' } else { $to = '' }
  $len = (Get-Item $out -ErrorAction SilentlyContinue).Length
  $quic = 0; $errs = @()
  if (Test-Path $log) {
    $t = Get-Content $log -Raw
    $quic = ([regex]::Matches($t, 'QUIC_SESSION')).Count
    $errs = [regex]::Matches($t, '"net_error":(-\d+)') | ForEach-Object { $_.Groups[1].Value } | Group-Object | ForEach-Object { "$($_.Name)x$($_.Count)" }
  }
  "{0,-12} {1,6} ms  dom {2,8} B  quic_events {3,4}  errors {4}{5}" -f $x.n, $sw.ElapsedMilliseconds, $len, $quic, ($errs -join ','), $to
}
