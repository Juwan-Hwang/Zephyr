; Zephyr NSIS installer hooks.

; Remove the logon task Zephyr registers for start at sign-in. The task name
; matches task_name() in src/autostart.rs. This runs after the uninstaller's
; "Zephyr is running" check, so cancelling there keeps the task, and not in
; update mode, which keeps start at sign-in across an update the same way
; the template keeps the Run entry (it deletes that entry itself otherwise).
!macro NSIS_HOOK_POSTUNINSTALL
  ${If} $UpdateMode <> 1
    ReadEnvStr $R0 USERNAME
    ReadEnvStr $R2 USERDOMAIN
    ${If} $R2 == ""
      StrCpy $R3 "Zephyr Autostart ($R0)"
    ${Else}
      StrCpy $R3 "Zephyr Autostart ($R0@$R2)"
    ${EndIf}
    nsExec::Exec '"$SYSDIR\schtasks.exe" /Delete /TN "$R3" /F'
    Pop $R1
    nsExec::Exec '"$SYSDIR\schtasks.exe" /Delete /TN "Zephyr Autostart" /F'
    Pop $R1
  ${EndIf}
!macroend
