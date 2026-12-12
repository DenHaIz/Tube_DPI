param($json = '{"cmd":"update","show":false}')
$p = New-Object System.IO.Pipes.NamedPipeClientStream('.', 'TubeDPI-service', [System.IO.Pipes.PipeAccessRights]0x0012008B, 'None', 'Impersonation', 'None')
$p.Connect(3000)
$w = New-Object System.IO.StreamWriter($p); $w.AutoFlush = $true
$r = New-Object System.IO.StreamReader($p)
$w.WriteLine($json); $r.ReadLine(); $p.Dispose()
