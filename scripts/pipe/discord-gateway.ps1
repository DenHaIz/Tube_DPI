$sw = [Diagnostics.Stopwatch]::StartNew()
try {
  $ws = New-Object System.Net.WebSockets.ClientWebSocket
  $ct = (New-Object System.Threading.CancellationTokenSource 6000).Token
  $ws.ConnectAsync([Uri]'wss://gateway.discord.gg/?v=10&encoding=json', $ct).Wait()
  $buf = New-Object byte[] 8192
  $seg = New-Object ArraySegment[byte] -ArgumentList (, $buf)
  $r = $ws.ReceiveAsync($seg, $ct).Result
  $hello = [Text.Encoding]::UTF8.GetString($buf, 0, $r.Count)
  $out = [Text.Encoding]::UTF8.GetBytes('{"op":1,"d":null}')
  $ws.SendAsync((New-Object ArraySegment[byte] -ArgumentList (, $out)), 'Text', $true, $ct).Wait()
  $r = $ws.ReceiveAsync($seg, $ct).Result
  $ack = [Text.Encoding]::UTF8.GetString($buf, 0, $r.Count)
  "gateway ok {0}ms hello={1} ack={2}" -f $sw.ElapsedMilliseconds, $hello.Substring(0, [Math]::Min(30, $hello.Length)), $ack
} catch { "gateway FAIL {0}ms {1}" -f $sw.ElapsedMilliseconds, $_.Exception.GetBaseException().Message }
