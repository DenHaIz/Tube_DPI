; Tube DPI uninstall: remove the autostart task (runs with highest privileges) and update leftovers.
; Updates over an existing install ($UpdateMode = 1) keep the task.
!macro NSIS_HOOK_PREUNINSTALL
  ${If} $UpdateMode <> 1
    nsExec::Exec 'schtasks /Delete /TN "Tube DPI" /F'
  ${EndIf}
  RMDir /r "$INSTDIR\update"
!macroend
