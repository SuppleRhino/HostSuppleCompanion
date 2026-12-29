Unicode true
RequestExecutionLevel admin

!include "MUI2.nsh"
!include "nsDialogs.nsh"
!include "LogicLib.nsh"

!define APP_NAME "Supple Companion Host"
!define APP_VERSION "0.3.0"
!define SERVICE_NAME "SuppleCompanionHost"
!define SERVICE_DISPLAY "Supple Companion Host"
!define DEFAULT_PORT 47832
!define UNINST_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\SuppleCompanionHost"

Name "${APP_NAME}"
OutFile "..\release\HostSuppleCompanion-Setup-${APP_VERSION}.exe"
InstallDir "$PROGRAMFILES64\${APP_NAME}"
InstallDirRegKey HKLM "${UNINST_KEY}" "InstallLocation"
ShowInstDetails show
ShowUninstDetails show

Var ProgDataRoot
Var DataDir
Var InitCode
Var InitOutput
Var ServiceCode

; Grafana Cloud page state
Var GrafanaCheckbox
Var GrafanaEndpointEdit
Var GrafanaInstanceEdit
Var GrafanaTokenEdit
Var GrafanaTestButton
Var GrafanaStatusLabel
Var ExistingOtlpEnabled
Var ExistingOtlpEndpoint
Var ExistingOtlpInstance
Var OtlpEndpointValue
Var OtlpInstanceValue
Var OtlpTokenValue
Var OtlpAction
Var OtlpTestStatus
Var FinishText
Var UserName

!define MUI_ABORTWARNING
!define MUI_FINISHPAGE_SHOWREADME "$DataDir\connection.txt"
!define MUI_FINISHPAGE_SHOWREADME_TEXT "Show connection details (URL and token)"
!define MUI_FINISHPAGE_SHOWREADME_NOTCHECKED
!define MUI_FINISHPAGE_TEXT "$FinishText$\r$\n$\r$\nClick Finish to close Setup."

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
Page custom GrafanaPageCreate GrafanaPageLeave
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "English"

Function .onInit
  ReadEnvStr $ProgDataRoot "ProgramData"
  StrCmp $ProgDataRoot "" 0 +2
  StrCpy $ProgDataRoot "C:\ProgramData"
  StrCpy $DataDir "$ProgDataRoot\SuppleCompanionHost"

  StrCpy $OtlpAction "none"
  StrCpy $OtlpTestStatus "none"
  StrCpy $OtlpEndpointValue ""
  StrCpy $OtlpInstanceValue ""
  StrCpy $OtlpTokenValue ""
  StrCpy $FinishText ""

  ; Extract the host binary to the plugin directory so the Grafana page can read
  ; existing config and run otlp-check before any files are installed.
  InitPluginsDir
  File /oname=$PLUGINSDIR\supple-companion-host.exe "..\target\release\supple-companion-host.exe"

  StrCpy $0 "enabled"
  Call ReadOtlpInfo
  StrCpy $ExistingOtlpEnabled $1
  StrCpy $0 "endpoint"
  Call ReadOtlpInfo
  StrCpy $ExistingOtlpEndpoint $1
  StrCpy $0 "instance"
  Call ReadOtlpInfo
  StrCpy $ExistingOtlpInstance $1

  StrCpy $OtlpEndpointValue $ExistingOtlpEndpoint
  StrCpy $OtlpInstanceValue $ExistingOtlpInstance
FunctionEnd

; Reads one otlp-info field. Input: $0 = field. Output: $1 = value (trimmed).
Function ReadOtlpInfo
  nsExec::ExecToStack '"$PLUGINSDIR\supple-companion-host.exe" otlp-info --field $0'
  Pop $2
  Pop $1
  StrCmp $2 "0" +2
  StrCpy $1 ""
  goto trim_loop
  trim_loop:
  StrCpy $3 $1 1 -1
  StrCmp $3 "$\r" 0 +3
  StrCpy $1 $1 -1
  Goto trim_loop
  StrCmp $3 "$\n" 0 +3
  StrCpy $1 $1 -1
  Goto trim_loop
FunctionEnd

Function GrafanaUpdateFields
  ${NSD_GetState} $GrafanaCheckbox $0
  ${If} $0 == ${BST_CHECKED}
    EnableWindow $GrafanaEndpointEdit 1
    EnableWindow $GrafanaInstanceEdit 1
    EnableWindow $GrafanaTokenEdit 1
    EnableWindow $GrafanaTestButton 1
  ${Else}
    EnableWindow $GrafanaEndpointEdit 0
    EnableWindow $GrafanaInstanceEdit 0
    EnableWindow $GrafanaTokenEdit 0
    EnableWindow $GrafanaTestButton 0
  ${EndIf}
FunctionEnd

Function GrafanaCheckboxClicked
  Call GrafanaUpdateFields
FunctionEnd

; Reads the dialog fields into $OtlpEndpointValue / $OtlpInstanceValue / $OtlpTokenValue.
Function GrafanaReadFields
  ${NSD_GetText} $GrafanaEndpointEdit $OtlpEndpointValue
  ${NSD_GetText} $GrafanaInstanceEdit $OtlpInstanceValue
  ${NSD_GetText} $GrafanaTokenEdit $OtlpTokenValue
FunctionEnd

; Runs otlp-check against the entered endpoint/instance/token.
; Output: $0 = exit code ("0" = OK), $1 = multi-line output.
Function GrafanaRunCheck
  StrCpy $0 "1"
  StrCpy $1 ""
  FileOpen $2 "$PLUGINSDIR\supple-otlp.token" w
  FileWrite $2 $OtlpTokenValue
  FileClose $2
  nsExec::ExecToStack '"$PLUGINSDIR\supple-companion-host.exe" otlp-check --endpoint "$OtlpEndpointValue" --instance-id "$OtlpInstanceValue" --token-file "$PLUGINSDIR\supple-otlp.token"'
  Pop $0
  Pop $1
  Delete "$PLUGINSDIR\supple-otlp.token"
  StrCmp $0 "timeout" 0 +3
  StrCpy $0 "1"
  StrCpy $1 "The connection test timed out."
FunctionEnd

Function GrafanaTestClicked
  Call GrafanaReadFields
  ${If} $OtlpEndpointValue == ""
  ${OrIf} $OtlpInstanceValue == ""
  ${OrIf} $OtlpTokenValue == ""
    ${NSD_SetText} $GrafanaStatusLabel "Enter the endpoint, instance ID and access token, then test again."
    Return
  ${EndIf}
  Call GrafanaRunCheck
  ${If} $0 == "0"
    ${NSD_SetText} $GrafanaStatusLabel "Connection OK: metrics and logs accepted."
  ${Else}
    ${NSD_SetText} $GrafanaStatusLabel "Connection failed. See the dialog for details."
    MessageBox MB_ICONEXCLAMATION "The Grafana Cloud connection test failed:$\r$\n$\r$\n$1"
  ${EndIf}
FunctionEnd

Function GrafanaPageCreate
  !insertmacro MUI_HEADER_TEXT "Grafana Cloud (optional)" "Send metrics and logs to your Grafana Cloud stack, or keep everything local."

  nsDialogs::Create 1018
  Pop $0
  ${If} $0 == error
    Abort
  ${EndIf}

  ${NSD_CreateCheckBox} 0 4u 100% 12u "Send metrics and logs to Grafana Cloud (OTLP)"
  Pop $GrafanaCheckbox
  ${NSD_OnClick} $GrafanaCheckbox GrafanaCheckboxClicked

  ${NSD_CreateLabel} 0 19u 100% 17u "Optional. Paste the OTLP endpoint, instance ID and access policy token (scopes metrics:write and logs:write) from your Grafana Cloud stack's OpenTelemetry tile. Leave the token empty on an upgrade to keep the existing token when the endpoint and instance ID are unchanged. Traces and profiles are never sent."
  Pop $0

  ${NSD_CreateLabel} 0 39u 100% 10u "OTLP endpoint (for example https://otlp-gateway-prod-us-east-0.grafana.net/otlp)"
  Pop $0
  ${NSD_CreateText} 0 50u 100% 12u ""
  Pop $GrafanaEndpointEdit

  ${NSD_CreateLabel} 0 66u 100% 10u "Instance ID (numeric, from the same tile)"
  Pop $0
  ${NSD_CreateText} 0 77u 100% 12u ""
  Pop $GrafanaInstanceEdit

  ${NSD_CreateLabel} 0 93u 100% 10u "Access policy token (metrics:write, logs:write)"
  Pop $0
  ${NSD_CreatePassword} 0 104u 100% 12u ""
  Pop $GrafanaTokenEdit

  ${NSD_CreateButton} 0 122u 56u 13u "Test connection"
  Pop $GrafanaTestButton
  ${NSD_OnClick} $GrafanaTestButton GrafanaTestClicked

  ${NSD_CreateLabel} 62u 122u 100% 22u ""
  Pop $GrafanaStatusLabel

  ${If} $ExistingOtlpEnabled == "1"
    ${NSD_Check} $GrafanaCheckbox
    ${NSD_SetText} $GrafanaEndpointEdit "$ExistingOtlpEndpoint"
    ${NSD_SetText} $GrafanaInstanceEdit "$ExistingOtlpInstance"
    ${NSD_SetText} $GrafanaStatusLabel "Existing Grafana Cloud settings found. Leave the token empty to keep them."
  ${EndIf}
  Call GrafanaUpdateFields

  nsDialogs::Show
FunctionEnd

Function GrafanaPageLeave
  ${NSD_GetState} $GrafanaCheckbox $0
  ${If} $0 != ${BST_CHECKED}
    ${If} $ExistingOtlpEnabled == "1"
      StrCpy $OtlpAction "disable"
      StrCpy $OtlpTestStatus "disabled"
    ${Else}
      StrCpy $OtlpAction "none"
      StrCpy $OtlpTestStatus "none"
    ${EndIf}
    Return
  ${EndIf}

  Call GrafanaReadFields

  ; Upgrade with unchanged endpoint/instance and blank token: keep existing settings.
  ${If} $ExistingOtlpEnabled == "1"
  ${AndIf} $OtlpTokenValue == ""
  ${AndIf} $OtlpEndpointValue == $ExistingOtlpEndpoint
  ${AndIf} $OtlpInstanceValue == $ExistingOtlpInstance
    StrCpy $OtlpAction "keep"
    StrCpy $OtlpTestStatus "kept"
    Return
  ${EndIf}

  ${If} $OtlpEndpointValue == ""
  ${OrIf} $OtlpInstanceValue == ""
  ${OrIf} $OtlpTokenValue == ""
    MessageBox MB_ICONEXCLAMATION "Enter the OTLP endpoint, instance ID and access token, or clear the checkbox to install without Grafana Cloud."
    Abort
  ${EndIf}

  check_again:
    Call GrafanaRunCheck
    ${If} $0 == "0"
      ${NSD_SetText} $GrafanaStatusLabel "Connection OK: metrics and logs accepted."
      StrCpy $OtlpAction "save"
      StrCpy $OtlpTestStatus "connected"
      Return
    ${EndIf}

    MessageBox MB_ICONEXCLAMATION|MB_RETRYCANCEL "The Grafana Cloud connection test failed:$\r$\n$\r$\n$1$\r$\n$\r$\nRetry, or Cancel to choose another option." IDRETRY check_again IDCANCEL failed_choice
    Goto failed_choice

  failed_choice:
    ; Yes: install anyway, No: skip Grafana, Cancel: go back and edit (fallthrough = No).
    MessageBox MB_ICONQUESTION|MB_YESNOCANCEL "What do you want to do?$\r$\n$\r$\nYes: install anyway and save these settings (exports start once connectivity is fixed).$\r$\nNo: install without Grafana Cloud (local history only).$\r$\nCancel: go back and edit the details." IDYES continue_anyway IDCANCEL go_back
    StrCpy $OtlpAction "skip"
    StrCpy $OtlpTestStatus "skipped"
    Return

  continue_anyway:
    StrCpy $OtlpAction "save"
    StrCpy $OtlpTestStatus "saved_failed"
    Return

  go_back:
    Abort
FunctionEnd

Function RestrictFileAcl
  ; $0 = file path to restrict to SYSTEM, Administrators and the installing user.
  ReadEnvStr $UserName "USERNAME"
  ${If} $UserName == ""
    nsExec::ExecToStack 'icacls "$0" /inheritance:r /grant:r "*S-1-5-18:(F)" "*S-1-5-32-544:(F)"'
  ${Else}
    nsExec::ExecToStack 'icacls "$0" /inheritance:r /grant:r "*S-1-5-18:(F)" "*S-1-5-32-544:(F)" "$UserName:(F)"'
  ${EndIf}
  Pop $1
  Pop $2
FunctionEnd

Section "Install" SecMain
  SetShellVarContext all
  SetOutPath "$INSTDIR"

  DetailPrint "Checking for an existing service..."
  nsExec::ExecToStack 'sc.exe query ${SERVICE_NAME}'
  Pop $ServiceCode
  Pop $InitOutput
  StrCmp $ServiceCode "0" 0 no_existing_service
    DetailPrint "Stopping existing service..."
    nsExec::ExecToStack 'sc.exe stop ${SERVICE_NAME}'
    Pop $ServiceCode
    Pop $InitOutput
    Sleep 1200
    nsExec::ExecToStack 'sc.exe delete ${SERVICE_NAME}'
    Pop $ServiceCode
    Pop $InitOutput
    Sleep 800
  no_existing_service:

  File "..\target\release\supple-companion-host.exe"
  File "..\Host_Checker.ps1"
  File "..\README.md"
  WriteUninstaller "$INSTDIR\Uninstall.exe"

  CreateDirectory "$DataDir"

  DetailPrint "Creating host configuration and access token..."
  nsExec::ExecToStack '"$INSTDIR\supple-companion-host.exe" init'
  Pop $InitCode
  Pop $InitOutput
  DetailPrint "$InitOutput"
  StrCmp $InitCode "0" init_ok
    MessageBox MB_ICONSTOP "Could not create the host configuration. Setup will stop."
    Abort
  init_ok:

  ; Apply the Grafana Cloud choice from the custom page.
  StrCmp $OtlpAction "save" otlp_save
  StrCmp $OtlpAction "disable" otlp_disable
  Goto otlp_done
  otlp_save:
    DetailPrint "Saving Grafana Cloud settings..."
    FileOpen $0 "$PLUGINSDIR\supple-otlp.token2" w
    FileWrite $0 $OtlpTokenValue
    FileClose $0
    nsExec::ExecToStack '"$INSTDIR\supple-companion-host.exe" init --otlp-endpoint "$OtlpEndpointValue" --otlp-instance-id "$OtlpInstanceValue" --otlp-token-file "$PLUGINSDIR\supple-otlp.token2"'
    Pop $InitCode
    Pop $InitOutput
    Delete "$PLUGINSDIR\supple-otlp.token2"
    StrCmp $InitCode "0" otlp_done
      MessageBox MB_ICONEXCLAMATION "The host was installed but the Grafana Cloud settings could not be saved.$\r$\n$InitOutput"
    Goto otlp_done
  otlp_disable:
    DetailPrint "Turning off Grafana Cloud export..."
    nsExec::ExecToStack '"$INSTDIR\supple-companion-host.exe" init --otlp-disable'
    Pop $InitCode
    Pop $InitOutput
  otlp_done:

  DetailPrint "Restricting access to configuration files..."
  StrCpy $0 "$DataDir\config.json"
  Call RestrictFileAcl
  StrCpy $0 "$DataDir\connection.txt"
  Call RestrictFileAcl

  ; Finish page summary.
  StrCmp $OtlpTestStatus "connected" finish_connected
  StrCmp $OtlpTestStatus "saved_failed" finish_saved_failed
  StrCmp $OtlpTestStatus "skipped" finish_skipped
  StrCmp $OtlpTestStatus "kept" finish_kept
  StrCmp $OtlpTestStatus "disabled" finish_disabled
  StrCpy $FinishText "Grafana Cloud: not configured (local history only)."
  Goto finish_done
  finish_connected:
    StrCpy $FinishText "Grafana Cloud: connected (metrics + logs accepted)."
    Goto finish_done
  finish_saved_failed:
    StrCpy $FinishText "Grafana Cloud: settings saved, but the connection test failed.$\r$\nFix the connection and run otlp-test (or Host_Checker.ps1 -TestOtlp)."
    Goto finish_done
  finish_skipped:
    StrCpy $FinishText "Grafana Cloud: not configured (connection test skipped; local history only)."
    Goto finish_done
  finish_kept:
    StrCpy $FinishText "Grafana Cloud: existing settings kept."
    Goto finish_done
  finish_disabled:
    StrCpy $FinishText "Grafana Cloud: turned off (local history only)."
  finish_done:
  DetailPrint "$FinishText"

  DetailPrint "Installing Windows service..."
  nsExec::ExecToStack 'sc.exe create ${SERVICE_NAME} binPath= "\"$INSTDIR\supple-companion-host.exe\" service" start= auto DisplayName= "${SERVICE_DISPLAY}"'
  Pop $ServiceCode
  Pop $InitOutput
  StrCmp $ServiceCode "0" service_created
    MessageBox MB_ICONSTOP "Could not install the Windows service.$\r$\n$InitOutput"
    Abort
  service_created:

  DetailPrint "Adding firewall rule for local network access..."
  nsExec::ExecToStack 'netsh advfirewall firewall delete rule name="${APP_NAME}"'
  Pop $ServiceCode
  Pop $InitOutput
  nsExec::ExecToStack 'netsh advfirewall firewall add rule name="${APP_NAME}" dir=in action=allow protocol=TCP localport=${DEFAULT_PORT} profile=private,domain program="$INSTDIR\supple-companion-host.exe"'
  Pop $ServiceCode
  Pop $InitOutput
  StrCmp $ServiceCode "0" firewall_ok
    MessageBox MB_ICONEXCLAMATION "Could not add the firewall rule. Allow TCP port ${DEFAULT_PORT} on the private network manually.$\r$\n$InitOutput"
  firewall_ok:

  DetailPrint "Starting service..."
  nsExec::ExecToStack 'sc.exe start ${SERVICE_NAME}'
  Pop $ServiceCode
  Pop $InitOutput
  StrCmp $ServiceCode "0" service_started
    MessageBox MB_ICONSTOP "The service was installed but did not start.$\r$\n$InitOutput$\r$\nCheck $DataDir\host.log."
    Abort
  service_started:
  Sleep 1000
  nsExec::ExecToStack 'sc.exe query ${SERVICE_NAME}'
  Pop $ServiceCode
  Pop $InitOutput
  DetailPrint "$InitOutput"

  WriteRegStr HKLM "${UNINST_KEY}" "DisplayName" "${APP_NAME}"
  WriteRegStr HKLM "${UNINST_KEY}" "DisplayVersion" "${APP_VERSION}"
  WriteRegStr HKLM "${UNINST_KEY}" "Publisher" "Supple Companion"
  WriteRegStr HKLM "${UNINST_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKLM "${UNINST_KEY}" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteRegDWORD HKLM "${UNINST_KEY}" "NoModify" 1
  WriteRegDWORD HKLM "${UNINST_KEY}" "NoRepair" 1
SectionEnd

Section "Uninstall"
  SetShellVarContext all
  ReadEnvStr $ProgDataRoot "ProgramData"
  StrCmp $ProgDataRoot "" 0 +2
  StrCpy $ProgDataRoot "C:\ProgramData"
  StrCpy $DataDir "$ProgDataRoot\SuppleCompanionHost"

  nsExec::ExecToStack 'sc.exe query ${SERVICE_NAME}'
  Pop $ServiceCode
  Pop $InitOutput
  StrCmp $ServiceCode "0" 0 uninstall_no_service
    nsExec::ExecToStack 'sc.exe stop ${SERVICE_NAME}'
    Pop $ServiceCode
    Pop $InitOutput
    Sleep 1500
    nsExec::ExecToStack 'sc.exe delete ${SERVICE_NAME}'
    Pop $ServiceCode
    Pop $InitOutput
    Sleep 1000
  uninstall_no_service:
  nsExec::ExecToStack 'netsh advfirewall firewall delete rule name="${APP_NAME}"'
  Pop $ServiceCode
  Pop $InitOutput

  Delete "$INSTDIR\supple-companion-host.exe"
  Delete "$INSTDIR\Host_Checker.ps1"
  Delete "$INSTDIR\README.md"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir "$INSTDIR"
  DeleteRegKey HKLM "${UNINST_KEY}"

  MessageBox MB_ICONINFORMATION "The host service was removed. Data and configuration in $DataDir were kept."
SectionEnd
