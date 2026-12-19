; electron-builder generates this installation key from com.agentc2.desktop.
!define AGENTC2_ELECTRON_KEY "Software\cf6d1f6b-0024-5d00-b01f-5ec2a9df8b26"

!macro NSIS_HOOK_PREINSTALL
  Push $R0
  Push $R1
  ReadRegStr $R0 HKCU "${AGENTC2_ELECTRON_KEY}" "InstallLocation"
  ${If} $R0 != ""
  ${AndIf} ${FileExists} "$R0\AgentC2.exe"
  ${AndIf} ${FileExists} "$R0\resources\app.asar"
  ${AndIf} ${FileExists} "$R0\Uninstall AgentC2.exe"
    ; Keep the installed executable path and let the deployed uninstaller remove
    ; its own binaries and registration, using its update mode to keep app data.
    !insertmacro CheckIfAppIsRunning "$R0\AgentC2.exe" "AgentC2"
    InitPluginsDir
    SetOutPath "$TEMP"
    ClearErrors
    CopyFiles /SILENT "$R0\Uninstall AgentC2.exe" "$PLUGINSDIR"
    ${If} ${Errors}
      SetErrorLevel 1
      Abort "Could not prepare the existing AgentC2 installation for update."
    ${EndIf}
    ClearErrors
    ExecWait '"$PLUGINSDIR\Uninstall AgentC2.exe" /S /currentuser --updated --keep-shortcuts _?=$R0' $R1
    ${If} ${Errors}
    ${OrIf} $R1 != 0
    ${OrIf} ${FileExists} "$R0\resources\app.asar"
      SetErrorLevel 1
      Abort "Could not remove the existing AgentC2 binaries. Close AgentC2 and retry the update."
    ${EndIf}
    StrCpy $INSTDIR $R0
    SetOutPath "$INSTDIR"
  ${EndIf}
  Pop $R1
  Pop $R0
!macroend
