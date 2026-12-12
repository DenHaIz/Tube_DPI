param($ws = 'disabled', $only = '')
$ErrorActionPreference = 'Continue'
function Call($json) {
  $p = New-Object System.IO.Pipes.NamedPipeClientStream('.', 'TubeDPI-service', [System.IO.Pipes.PipeAccessRights]0x0012008B, 'None', 'Impersonation', 'None')
  $p.Connect(3000)
  $w = New-Object System.IO.StreamWriter($p); $w.AutoFlush = $true
  $r = New-Object System.IO.StreamReader($p)
  $w.WriteLine($json); $l = $r.ReadLine(); $p.Dispose(); $l
}
function C($u, $extra) { (& curl.exe -s -o NUL -w '%{http_code}/%{size_download}B/%{time_total}s' -m 8 $extra $u) }
$opts = '{"game_filter":"disabled","game_tcp":"1024-65535","game_udp":"1024-65535","youtube_ws":"' + $ws + '"}'
$ids = Get-ChildItem 'C:\Program Files\Tube DPI\engine\general*.bat' | % { $_.BaseName }
foreach ($id in $ids) {
  if ($only -and $id -notlike "*$only*") { continue }
  $res = Call ('{"cmd":"start","id":"' + $id + '","options":' + $opts + '}')
  Start-Sleep -Milliseconds 1800
  $page = (& curl.exe -s -m 8 'https://www.youtube.com/watch?v=jNQXAC9IVRw') -join ''
  $h = [regex]::Match($page, 'rr\d+---sn-[a-z0-9-]+\.googlevideo\.com').Value
  $v = if ($h) { C "https://$h/generate_204" } else { 'nohost' }
  '{0,-30} yt={1}KB host={2} video={3} thumb={4} dc={5} {6}' -f $id, [int]($page.Length/1024), $h, $v, (C 'https://i.ytimg.com/vi/jNQXAC9IVRw/hqdefault.jpg'), (C 'https://discord.com/api/v9/gateway'), ($(if ($res -notmatch '"ok":true') { $res }))
}
