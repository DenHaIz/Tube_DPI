; Tube DPI installer hooks.
; Before install and uninstall: close Tube DPI and its winws2 (only from this folder) and unload the
; WinDivert driver, so files can be replaced and the "app is running" check passes. The app runs
; elevated (also from the autostart task), so the user may not see it in the tray or Task Manager.
; 64-bit PowerShell via Sysnative: the 32-bit one cannot read paths of 64-bit processes.
!macro TubeDpiStop
  nsExec::Exec `"$WINDIR\Sysnative\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -NonInteractive -ExecutionPolicy Bypass -Command "Get-Process TubeDPI,winws2 -ErrorAction SilentlyContinue | Where-Object { $$_.Path -like '$INSTDIR\*' } | Stop-Process -Force"`
  Sleep 1000
  nsExec::Exec `"$SYSDIR\sc.exe" stop WinDivert`
!macroend

!macro NSIS_HOOK_PREINSTALL
  !insertmacro TubeDpiStop
!macroend

; Uninstall: also remove the autostart task (runs with highest privileges) and update leftovers.
; Updates over an existing install ($UpdateMode = 1) keep the task.
!macro NSIS_HOOK_PREUNINSTALL
  !insertmacro TubeDpiStop
  ${If} $UpdateMode <> 1
    nsExec::Exec `"$SYSDIR\schtasks.exe" /Delete /TN "Tube DPI" /F`
    RMDir /r "$INSTDIR\WebView2"
  ${EndIf}
  RMDir /r "$INSTDIR\update"
!macroend
