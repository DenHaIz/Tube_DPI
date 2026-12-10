; Tube DPI installer hooks.
; Since 1.1 the privileged part runs as the "TubeDPI" Windows service (installed here, with the admin rights
; the installer already has); the app itself runs without admin rights for every user.

; Before install and uninstall: stop the service, close Tube DPI and its winws2 (only from this folder) and
; unload the WinDivert driver, so files can be replaced and the "app is running" check passes.
; 64-bit PowerShell via Sysnative: the 32-bit one cannot read paths of 64-bit processes.
!macro TubeDpiStop
  nsExec::Exec `"$SYSDIR\sc.exe" stop TubeDPI`
  Sleep 1500
  nsExec::Exec `"$WINDIR\Sysnative\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -NonInteractive -ExecutionPolicy Bypass -Command "Get-Process TubeDPI,winws2 -ErrorAction SilentlyContinue | Where-Object { $$_.Path -like '$INSTDIR\*' } | Stop-Process -Force"`
  Sleep 1000
  nsExec::Exec `"$SYSDIR\sc.exe" stop WinDivert`
!macroend

!macro NSIS_HOOK_PREINSTALL
  !insertmacro TubeDpiStop
!macroend

; Service: admin rights are needed only here; it also moves the old autostart task to HKLM\...\Run and
; lets users edit their site lists.
!macro NSIS_HOOK_POSTINSTALL
  nsExec::Exec `"$INSTDIR\TubeDPI.exe" --install-service`
!macroend

; Uninstall (not an update over an existing install, $UpdateMode = 1): remove the service and autostart,
; WebView2 caches of every user (with "delete app data" — also settings and logs), files the app created
; at runtime (user site lists in engine\lists) and update leftovers.
!macro NSIS_HOOK_PREUNINSTALL
  ${If} $UpdateMode <> 1
    ${If} $DeleteAppDataCheckboxState = 1
      nsExec::Exec `"$INSTDIR\TubeDPI.exe" --uninstall-service --purge --settings`
    ${Else}
      nsExec::Exec `"$INSTDIR\TubeDPI.exe" --uninstall-service --purge`
    ${EndIf}
  ${EndIf}
  !insertmacro TubeDpiStop
  ${If} $UpdateMode <> 1
    nsExec::Exec `"$SYSDIR\schtasks.exe" /Delete /TN "Tube DPI" /F`
    RMDir /r "$INSTDIR\WebView2"
    RMDir /r "$INSTDIR\engine"
  ${EndIf}
  RMDir /r "$INSTDIR\update"
!macroend
