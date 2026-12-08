# Подпись релиза новым ключом со сменой ключа (APK Signature Scheme v3).
#
#   .\tools\sign-release.ps1 -Apk client\build\outputs\apk\release\client-release.apk -Out TubePlayer-X.Y.apk
#
# APK подписывается двумя ключами: старым отладочным (Android 8.x, где смены ключа нет) и новым keys\tube-release.jks
# (Android 9+), с цепочкой keys\tube.lineage — доказательством, что старый ключ передал права новому. Установленные
# копии обновляются поверх без потери данных; на Android 9+ после такого обновления APK только со старым ключом
# не ставится (--set-rollback false).
#
# Пароль нового ключа — из переменной TUBE_RELEASE_PASSWORD, иначе скрипт его спросит. В файлы и git он не пишется.
# Цепочка создаётся один раз (при первом запуске) и дальше переиспользуется — храните её вместе с ключом.
param(
    [Parameter(Mandatory = $true)][string]$Apk,
    [Parameter(Mandatory = $true)][string]$Out
)
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
Push-Location $root
try {
    . .\env.ps1
    $signer = Join-Path $root '.toolchain\android-sdk\build-tools\36.0.0\apksigner.bat'
    $debug = Join-Path $root '.toolchain\android-user-home\debug.keystore'
    $release = Join-Path $root 'keys\tube-release.jks'
    $lineage = Join-Path $root 'keys\tube.lineage'
    if (-not (Test-Path $release)) { throw "Нет ключа $release" }

    if (-not $env:TUBE_RELEASE_PASSWORD) {
        $secure = Read-Host 'Пароль ключа tube-release.jks' -AsSecureString
        $bstr = [Runtime.InteropServices.Marshal]::SecureStringToBSTR($secure)
        try { $env:TUBE_RELEASE_PASSWORD = [Runtime.InteropServices.Marshal]::PtrToStringBSTR($bstr) }
        finally { [Runtime.InteropServices.Marshal]::ZeroFreeBSTR($bstr) }
    }

    if (-not (Test-Path $lineage)) {
        Write-Host 'Создаю цепочку смены ключа (один раз)...'
        & $signer rotate --out $lineage `
            --old-signer --ks $debug --ks-pass pass:android `
            --set-installed-data true --set-shared-uid true --set-permission true --set-rollback false --set-auth true `
            --new-signer --ks $release --ks-pass env:TUBE_RELEASE_PASSWORD
        if ($LASTEXITCODE -ne 0) { throw 'apksigner rotate не удался' }
    }

    & $signer sign --ks $debug --ks-pass pass:android `
        --next-signer --ks $release --ks-pass env:TUBE_RELEASE_PASSWORD `
        --lineage $lineage --rotation-min-sdk-version 28 `
        --out $Out $Apk
    if ($LASTEXITCODE -ne 0) { throw 'apksigner sign не удался' }

    & $signer verify --verbose --print-certs $Out | Select-String -Pattern 'Verified using|Signer #|SHA-256 digest'
    if ($LASTEXITCODE -ne 0) { throw 'Проверка подписи не прошла' }
    Write-Host "Готово: $Out"
}
finally {
    Pop-Location
}
