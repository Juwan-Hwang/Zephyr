; Zephyr NSIS installer hooks.
; The MSI's counterpart is windows/service.wxs (a WiX fragment).

; Stop every core the Zephyr TUN service runs (src/service_mode.rs, crates/service)
; before files are replaced or removed, whichever way the installer was
; started (the app's updater or a download). The service lets the accounts
; that installed it send this control code without elevation (its security
; descriptor grants them user-defined controls); for anyone else, or without
; the service, sc.exe just fails and the result is ignored. The code matches
; CONTROL_STOP_CORES in the service.
!macro ZEPHYR_STOP_SERVICE_CORES
  nsExec::Exec '"$SYSDIR\sc.exe" control ZephyrService 128'
  Pop $R1
!macroend

!macro NSIS_HOOK_PREINSTALL
  !insertmacro ZEPHYR_STOP_SERVICE_CORES
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  !insertmacro ZEPHYR_STOP_SERVICE_CORES
!macroend

; Remove the logon task Zephyr registers for start at sign-in. The task name
; matches task_name() in src/autostart.rs. This runs after the uninstaller's
; "Zephyr is running" check, so cancelling there keeps the task, and not in
; update mode, which keeps start at sign-in across an update the same way
; the template keeps the Run entry (it deletes that entry itself otherwise).
;
; Outside update mode the TUN service is offered for removal too: removing it
; needs administrator rights, so Windows asks. Only when the service is
; actually registered (a file at that path alone proves nothing about who put
; it there), only when the user asked to delete the app data as well (a full
; removal), and not for a silent or passive uninstall. A new installer that
; replaces this version runs this uninstaller first, interactively unless it
; was itself passive, and with the app data kept by default: that must not
; take the service (and its allowed accounts) away. Declined or not offered,
; the service stays installed. That is harmless: it only starts
; a core for the accounts that installed it, when one of them asks, and
; nothing asks once the app is gone. It can still be removed later with
; "zephyr-service.exe uninstall" from an elevated prompt.
!macro NSIS_HOOK_POSTUNINSTALL
  ${If} $UpdateMode <> 1
    ReadEnvStr $R0 USERNAME
    ReadEnvStr $R2 USERDOMAIN
    ; Only this account's task; the bare name is used only when the user
    ; name is unknown, as task_name() does.
    ${If} $R0 == ""
      StrCpy $R3 "Zephyr Autostart"
    ${ElseIf} $R2 == ""
      StrCpy $R3 "Zephyr Autostart ($R0)"
    ${Else}
      StrCpy $R3 "Zephyr Autostart ($R0@$R2)"
    ${EndIf}
    nsExec::Exec '"$SYSDIR\schtasks.exe" /Delete /TN "$R3" /F'
    Pop $R1

    ${IfNot} ${Silent}
    ${AndIf} $PassiveMode <> 1
    ${AndIf} $DeleteAppDataCheckboxState = 1
      ; The binary the service is registered with (`"<path>" run`), read
      ; from its service key: only an administrator can register it, and its
      ; folder is admin-only once installed.
      ReadRegStr $R4 HKLM "SYSTEM\CurrentControlSet\Services\ZephyrService" "ImagePath"
      StrCpy $R5 $R4 1
      ${If} $R5 == '"'
        StrCpy $R4 $R4 "" 1
        ; Up to the closing quote (StrFunc's StrLoc is installer-only).
        StrCpy $R6 0
        ${Do}
          StrCpy $R5 $R4 1 $R6
          ${If} $R5 == '"'
          ${OrIf} $R5 == ""
            ${ExitDo}
          ${EndIf}
          IntOp $R6 $R6 + 1
        ${Loop}
        ${If} $R5 == '"'
          StrCpy $R4 $R4 $R6
          ${If} ${FileExists} "$R4"
            ExecShellWait "runas" "$R4" "uninstall" SW_HIDE
          ${EndIf}
        ${EndIf}
      ${EndIf}
    ${EndIf}
  ${EndIf}
!macroend
