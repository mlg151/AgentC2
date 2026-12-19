; electron-builder generates this installation key from com.agentc2.desktop.
!define AGENTC2_ELECTRON_KEY "Software\cf6d1f6b-0024-5d00-b01f-5ec2a9df8b26"

!macro NSIS_HOOK_PREINSTALL
  Push $R0
  Push $R1
  Push $R2
  Push $R3
  Push $R4
  Push $R5
  ReadRegStr $R0 HKCU "${AGENTC2_ELECTRON_KEY}" "InstallLocation"
  ${If} $R0 != ""
  ${AndIf} ${FileExists} "$R0\AgentC2.exe"
  ${AndIf} ${FileExists} "$R0\resources\app.asar"
  ${AndIf} ${FileExists} "$R0\Uninstall AgentC2.exe"
    ; Keep the installed executable path and let the deployed uninstaller remove
    ; its own binaries and registration, using its update mode to keep app data.
    !insertmacro CheckIfAppIsRunning "$R0\AgentC2.exe" "AgentC2"
    SetOutPath "$TEMP"
    ; The old update path stages files using Rename. Its temporary directory
    ; must be on the installed volume even if the user's normal TEMP is not.
    ${GetParent} "$R0" $R3
    ClearErrors
    GetTempFileName $R2 "$R3"
    ${If} ${Errors}
      !insertmacro WriteErrorToConsole "Could not create a staging path beside the existing AgentC2 installation.$\n"
      SetErrorLevel 1
      Abort
    ${EndIf}
    Delete "$R2"
    CreateDirectory "$R2"
    CopyFiles /SILENT "$R0\Uninstall AgentC2.exe" "$R2"
    ${If} ${Errors}
      !insertmacro WriteErrorToConsole "Could not stage the existing AgentC2 uninstaller.$\n"
      SetErrorLevel 1
      Abort
    ${EndIf}
    ReadEnvStr $R4 "TMP"
    ReadEnvStr $R5 "TEMP"
    System::Call 'kernel32::SetEnvironmentVariableW(w "TMP", w "$R2") i'
    System::Call 'kernel32::SetEnvironmentVariableW(w "TEMP", w "$R2") i'
    ClearErrors
    ExecWait '"$R2\Uninstall AgentC2.exe" /S /currentuser --updated --keep-shortcuts _?=$R0' $R1
    ${If} ${Errors}
      StrCpy $R1 1
    ${EndIf}
    System::Call 'kernel32::SetEnvironmentVariableW(w "TMP", w "$R4") i'
    System::Call 'kernel32::SetEnvironmentVariableW(w "TEMP", w "$R5") i'
    Delete "$R2\Uninstall AgentC2.exe"
    RMDir "$R2"
    ${If} $R1 != 0
    ${OrIf} ${FileExists} "$R0\resources\app.asar"
      !insertmacro WriteErrorToConsole "Could not remove the Electron AgentC2 binaries (uninstaller exit $R1). Close AgentC2 and retry the update.$\n"
      SetErrorLevel 1
      Abort
    ${EndIf}
    StrCpy $INSTDIR $R0
    SetOutPath "$INSTDIR"
  ${EndIf}
  Pop $R5
  Pop $R4
  Pop $R3
  Pop $R2
  Pop $R1
  Pop $R0
!macroend
