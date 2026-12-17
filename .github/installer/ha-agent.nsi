Unicode true

; Build with:
;   makensis.exe /DVERSION=0.1.6 /DSOURCE_DIR=<release dir> /DOUTFILE=<output exe> ha-agent.nsi

!include "MUI2.nsh"
!include "LogicLib.nsh"

!ifndef VERSION
  !define VERSION "0.0.0"
!endif
!ifndef SOURCE_DIR
  !define SOURCE_DIR "..\..\ha-agent\target\release"
!endif
!ifndef OUTFILE
  !define OUTFILE "MssqlHA_Agent_${VERSION}_x64-setup.exe"
!endif

Name "MssqlHA Agent ${VERSION}"
OutFile "${OUTFILE}"
InstallDir "$PROGRAMFILES64\MssqlHA Agent"
InstallDirRegKey HKLM "Software\MssqlHA Agent" "InstallDir"
RequestExecutionLevel admin
SetCompressor /SOLID lzma

!define MUI_ABORTWARNING
!define MUI_FINISHPAGE_NOAUTOCLOSE
!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"

Section "MssqlHA Agent (required)" SecAgent
  SectionIn RO
  SetOutPath "$INSTDIR"

  ; Stop a previous service so its executable can be replaced during upgrades.
  DetailPrint "Stopping existing MssqlHAAgent service (if any)..."
  nsExec::ExecToLog 'sc.exe stop MssqlHAAgent'
  Sleep 2000

  DetailPrint "Copying Agent binaries..."
  File /oname=ha-agent.exe "${SOURCE_DIR}\ha-agent.exe"
  File /oname=ha-updater.exe "${SOURCE_DIR}\ha-updater.exe"

  DetailPrint "Installing MssqlHAAgent Windows service..."
  nsExec::ExecToStack '"$INSTDIR\ha-agent.exe" install --port 18630'
  Pop $0
  Pop $1
  DetailPrint "$1"
  ${If} $0 != 0
    MessageBox MB_ICONSTOP "Failed to install MssqlHAAgent service.$\r$\n$1"
    Abort
  ${EndIf}

  WriteUninstaller "$INSTDIR\uninstall.exe"
  WriteRegStr HKLM "Software\MssqlHA Agent" "InstallDir" "$INSTDIR"
  WriteRegStr HKLM "Software\MssqlHA Agent" "Version" "${VERSION}"
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\MssqlHAAgent" "DisplayName" "MssqlHA Agent"
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\MssqlHAAgent" "DisplayVersion" "${VERSION}"
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\MssqlHAAgent" "Publisher" "MssqlHA"
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\MssqlHAAgent" "InstallLocation" "$INSTDIR"
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\MssqlHAAgent" "UninstallString" '"$INSTDIR\uninstall.exe"'
  WriteRegDWORD HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\MssqlHAAgent" "NoModify" 1
  WriteRegDWORD HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\MssqlHAAgent" "NoRepair" 1
SectionEnd

Section "Uninstall"
  DetailPrint "Stopping and removing MssqlHAAgent service..."
  IfFileExists "$INSTDIR\ha-agent.exe" 0 no_uninstall
  nsExec::ExecToLog '"$INSTDIR\ha-agent.exe" uninstall'
no_uninstall:
  Sleep 2000

  Delete "$INSTDIR\ha-agent.exe"
  Delete "$INSTDIR\ha-updater.exe"
  Delete "$INSTDIR\uninstall.exe"
  RMDir "$INSTDIR"

  DeleteRegKey HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\MssqlHAAgent"
  DeleteRegKey HKLM "Software\MssqlHA Agent"
SectionEnd
