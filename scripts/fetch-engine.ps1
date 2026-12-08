# Downloads the pinned Flowseal zapret-discord-youtube release (winws2 / zapret2 engine,
# strategies, lua, lists, fakes) into desktop\engine and verifies its SHA-256.
# ASCII only: Windows PowerShell 5.1 reads BOM-less scripts in the ANSI code page.

$ErrorActionPreference = 'Stop'
$Version = '2.0.0'
$Sha256  = 'D684DD566FF286A4C4FC5615E06455058859F01E98142E2853468A9509AC3D70'
$Url     = "https://github.com/Flowseal/zapret-discord-youtube/releases/download/$Version/zapret-discord-youtube-$Version.zip"

$root   = Split-Path -Parent $PSScriptRoot
$engine = Join-Path $root 'engine'
$tmp    = Join-Path $env:TEMP "tube-dpi-engine-$Version"
$zip    = "$tmp.zip"

if (Test-Path (Join-Path $engine 'bin\winws2.exe')) {
    $have = Get-Content (Join-Path $engine 'VERSION') -ErrorAction SilentlyContinue
    if ($have -eq $Version) { Write-Host "engine $Version already present"; return }
}

[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
Invoke-WebRequest -Uri $Url -OutFile $zip -UseBasicParsing
$hash = (Get-FileHash $zip -Algorithm SHA256).Hash
if ($hash -ne $Sha256) { throw "SHA-256 mismatch: $hash" }

if (Test-Path $tmp) { Remove-Item -Recurse -Force $tmp }
Expand-Archive $zip -DestinationPath $tmp
$src = Get-ChildItem $tmp -Directory | Select-Object -First 1

if (Test-Path $engine) { Remove-Item -Recurse -Force $engine }
New-Item -ItemType Directory -Force $engine | Out-Null
foreach ($d in 'bin', 'lua', 'lists') { Copy-Item -Recurse (Join-Path $src.FullName $d) (Join-Path $engine $d) }
Copy-Item (Join-Path $src.FullName 'general*.bat') $engine
Set-Content -Path (Join-Path $engine 'VERSION') -Value $Version -Encoding ascii

Remove-Item -Recurse -Force $tmp
Remove-Item -Force $zip
Write-Host "engine $Version -> $engine"
