; Swoop registers its browser native-messaging host itself on every start
; (HKCU, no admin). The uninstaller removes those registry entries again.

; swoop-host.exe runs for as long as a connected browser does. A running program
; can't be replaced, but it can be renamed. In that order: a browser starts its
; helper again as soon as it ends, and is to find the new one then.
!macro NSIS_HOOK_PREINSTALL
  Delete "$INSTDIR\swoop-host.exe.old"
  Rename "$INSTDIR\swoop-host.exe" "$INSTDIR\swoop-host.exe.old"
  !insertmacro END_BROWSER_HELPERS
!macroend

!macro END_BROWSER_HELPERS
  nsis_tauri_utils::KillProcessCurrentUser "swoop-host.exe"
  Pop $0
!macroend

; Windows may take a moment to let go of a program that has just ended.
!macro DELETE_OLD_HELPER
  Push $1
  ${For} $1 1 20
    Delete "$INSTDIR\swoop-host.exe.old"
    ${IfNot} ${FileExists} "$INSTDIR\swoop-host.exe.old"
      ${ExitFor}
    ${EndIf}
    Sleep 100
  ${Next}
  Pop $1
!macroend

; Browsers ticked on the "Browser integration" page (installer/installer.nsi):
; Swoop reads and clears this on its next start and opens its setup window.
!macro NSIS_HOOK_POSTINSTALL
  !insertmacro DELETE_OLD_HELPER
  ${If} $SwoopBrowsers != ""
    WriteRegStr HKCU "Software\Swoop" "SetupBrowsers" "$SwoopBrowsers"
  ${EndIf}
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  ExecWait '"$INSTDIR\Swoop.exe" --unregister'
  DeleteRegKey HKCU "Software\Swoop"
  ; No browser can start its helper any more now, but some may still run.
  !insertmacro END_BROWSER_HELPERS
  !insertmacro DELETE_OLD_HELPER
  Sleep 300
!macroend
