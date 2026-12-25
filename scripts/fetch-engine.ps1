# Downloads the pinned Flowseal zapret-discord-youtube source tree (winws2 / zapret2 engine,
# strategies, lua, lists, fakes) into engine and verifies its SHA-256.
# Release 2.0.0 ships zapret2 1.0.7; this commit on main adds zapret2 1.0.9 and the stock wssize_fixer.
# winws2.exe must match the official bol-van/zapret2 v1.0.9 binary (sha256sum.txt of that release).
# ASCII only: Windows PowerShell 5.1 reads BOM-less scripts in the ANSI code page.

$ErrorActionPreference = 'Stop'
$Commit  = '25e5ea9d7ac0938bbfbce8e13537cb15f14d227e'
$Version = '2.0.0+25e5ea9'
$Sha256  = 'D78CF31E08256E69FA30F0977DEFABE3FBABBFC51DD3F6EC24BAA9BB5F9E75A4'
$Winws2  = '9F03A077DDF22CC5704176BD5C2BCBF54246F83BF3F04D001301F91E2408ED2D'
$Url     = "https://github.com/Flowseal/zapret-discord-youtube/archive/$Commit.zip"

$root   = Split-Path -Parent $PSScriptRoot
$engine = Join-Path $root 'engine'
$tmp    = Join-Path $env:TEMP "tube-dpi-engine-$Version"
$zip    = "$tmp.zip"

if (Test-Path (Join-Path $engine 'bin\winws2.exe')) {
    $have = Get-Content (Join-Path $engine 'VERSION') -ErrorAction SilentlyContinue
    if ($have -eq $Version) { Write-Host "engine $Version already present"; return }
}

[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
& "$env:SystemRoot\System32\curl.exe" -sSfL --retry 3 -o $zip $Url
if ($LASTEXITCODE -ne 0) { throw "download failed: curl $LASTEXITCODE" }
$hash = (Get-FileHash $zip -Algorithm SHA256).Hash
if ($hash -ne $Sha256) { throw "SHA-256 mismatch: $hash" }

if (Test-Path $tmp) { Remove-Item -Recurse -Force $tmp }
Expand-Archive $zip -DestinationPath $tmp
$src = Get-ChildItem $tmp -Directory | Select-Object -First 1
$exe = (Get-FileHash (Join-Path $src.FullName 'bin\winws2.exe') -Algorithm SHA256).Hash
if ($exe -ne $Winws2) { throw "winws2.exe SHA-256 mismatch: $exe" }

if (Test-Path $engine) { Remove-Item -Recurse -Force $engine }
New-Item -ItemType Directory -Force $engine | Out-Null
foreach ($d in 'bin', 'lua', 'lists') { Copy-Item -Recurse (Join-Path $src.FullName $d) (Join-Path $engine $d) }
Copy-Item (Join-Path $src.FullName 'general*.bat') $engine
Set-Content -Path (Join-Path $engine 'VERSION') -Value $Version -Encoding ascii

Remove-Item -Recurse -Force $tmp
Remove-Item -Force $zip
Write-Host "engine $Version -> $engine"
