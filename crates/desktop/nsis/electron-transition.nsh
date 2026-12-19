; electron-builder generates this installation key from com.agentc2.desktop.
!define AGENTC2_ELECTRON_KEY "Software\cf6d1f6b-0024-5d00-b01f-5ec2a9df8b26"
Var AgentC2LegacyDirectory

!macro NSIS_HOOK_PREINSTALL
  Push $R1
  Push $R2
  Push $R3
  Push $R4
  Push $R5
  ReadRegStr $AgentC2LegacyDirectory HKCU "${AGENTC2_ELECTRON_KEY}" "InstallLocation"
  ${If} $AgentC2LegacyDirectory != ""
  ${AndIf} ${FileExists} "$AgentC2LegacyDirectory\AgentC2.exe"
  ${AndIf} ${FileExists} "$AgentC2LegacyDirectory\resources\app.asar"
  ${AndIf} ${FileExists} "$AgentC2LegacyDirectory\Uninstall AgentC2.exe"
    ; Keep the installed executable path and let the deployed uninstaller remove
    ; its own binaries and registration, using its update mode to keep app data.
    ; This macro uses $R0 through $R3 for its Restart Manager session.
    !insertmacro CheckIfAppIsRunning "$AgentC2LegacyDirectory\AgentC2.exe" "AgentC2"
    SetOutPath "$TEMP"
    ; The old update path stages files using Rename. Its temporary directory
    ; must be on the installed volume even if the user's normal TEMP is not.
    ${GetParent} "$AgentC2LegacyDirectory" $R3
    ClearErrors
    GetTempFileName $R2 "$R3"
    ${If} ${Errors}
      SetErrorLevel 31
      Abort "Could not create a staging path beside the existing AgentC2 installation."
    ${EndIf}
    Delete "$R2"
    CreateDirectory "$R2"
    CopyFiles /SILENT "$AgentC2LegacyDirectory\Uninstall AgentC2.exe" "$R2"
    ${If} ${Errors}
      SetErrorLevel 32
      Abort "Could not stage the existing AgentC2 uninstaller."
    ${EndIf}
    ReadEnvStr $R4 "TMP"
    ReadEnvStr $R5 "TEMP"
    System::Call 'kernel32::SetEnvironmentVariableW(w "TMP", w "$R2") i'
    System::Call 'kernel32::SetEnvironmentVariableW(w "TEMP", w "$R2") i'
    ClearErrors
    ExecWait '"$R2\Uninstall AgentC2.exe" /S /currentuser --updated --keep-shortcuts _?=$AgentC2LegacyDirectory' $R1
    ${If} ${Errors}
      StrCpy $R1 1
    ${EndIf}
    System::Call 'kernel32::SetEnvironmentVariableW(w "TMP", w "$R4") i'
    System::Call 'kernel32::SetEnvironmentVariableW(w "TEMP", w "$R5") i'
    Delete "$R2\Uninstall AgentC2.exe"
    RMDir "$R2"
    ${If} $R1 != 0
    ${OrIf} ${FileExists} "$AgentC2LegacyDirectory\resources\app.asar"
      SetErrorLevel 33
      Abort "Could not remove the Electron AgentC2 binaries (uninstaller exit $R1). Close AgentC2 and retry the update."
    ${EndIf}
    StrCpy $INSTDIR $AgentC2LegacyDirectory
    SetOutPath "$INSTDIR"
  ${EndIf}
  Pop $R5
  Pop $R4
  Pop $R3
  Pop $R2
  Pop $R1
!macroend
