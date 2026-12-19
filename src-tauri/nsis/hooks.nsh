!macro NSIS_HOOK_POSTINSTALL
  ExecWait '"$INSTDIR\FluxDown.exe" --register-host'
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  ExecWait '"$INSTDIR\FluxDown.exe" --unregister-host'
!macroend
