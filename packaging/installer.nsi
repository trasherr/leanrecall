Unicode true
!include "MUI2.nsh"

!define APPNAME "LeanRecall"
!define VERSION "0.1.0"
!define APPEXE "leanrecalld.exe"
!define LAUNCHER "leanrecall-launch.vbs"
!define UNINSTKEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\LeanRecall"

!ifndef PROJECT_ROOT
  !define PROJECT_ROOT ".."
!endif
!ifndef OUT_FILE
  !define OUT_FILE "${PROJECT_ROOT}\dist\LeanRecall-Setup-${VERSION}.exe"
!endif

Name "${APPNAME} ${VERSION}"
OutFile "${OUT_FILE}"
InstallDir "$LOCALAPPDATA\Programs\LeanRecall"
InstallDirRegKey HKCU "Software\LeanRecall" "InstallDir"
RequestExecutionLevel user
SetCompressor /SOLID lzma

VIProductVersion "0.1.0.0"
VIAddVersionKey "ProductName" "${APPNAME}"
VIAddVersionKey "FileDescription" "${APPNAME} Setup"
VIAddVersionKey "CompanyName" "${APPNAME}"
VIAddVersionKey "FileVersion" "${VERSION}"
VIAddVersionKey "ProductVersion" "${VERSION}"
VIAddVersionKey "LegalCopyright" ""

!define MUI_ABORTWARNING
!define MUI_FINISHPAGE_RUN
!define MUI_FINISHPAGE_RUN_FUNCTION LaunchLeanRecall
!define MUI_FINISHPAGE_RUN_TEXT "Run ${APPNAME} now (opens the browser UI)"
!define MUI_FINISHPAGE_SHOWREADME "$INSTDIR\README.md"
!define MUI_FINISHPAGE_SHOWREADME_TEXT "Show README"
!define MUI_FINISHPAGE_SHOWREADME_NOTCHECKED

!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "English"

Function .onInit
  SetShellVarContext current
FunctionEnd

Function LaunchLeanRecall
  ExecShell "open" "$SYSDIR\wscript.exe" '"$INSTDIR\${LAUNCHER}"'
FunctionEnd

Section "Install"
  SetShellVarContext current

  ; Stop an older copy so the executables can be replaced.
  IfFileExists "$INSTDIR\${APPEXE}" 0 no_stop
    nsExec::ExecToLog '"$SYSDIR\taskkill.exe" /F /IM leanrecalld.exe'
    Pop $0
    nsExec::ExecToLog '"$SYSDIR\taskkill.exe" /F /IM caption.exe'
    Pop $0
    nsExec::ExecToLog '"$SYSDIR\taskkill.exe" /F /IM enrich.exe'
    Pop $0
  no_stop:

  SetOutPath "$INSTDIR"
  File "${PROJECT_ROOT}\target\release\leanrecalld.exe"
  File "${PROJECT_ROOT}\target\release\caption.exe"
  File "${PROJECT_ROOT}\target\release\enrich.exe"
  File "${PROJECT_ROOT}\packaging\${LAUNCHER}"
  File "${PROJECT_ROOT}\config.example.toml"
  File "${PROJECT_ROOT}\packaging\config.install.toml"
  File "${PROJECT_ROOT}\README.md"

  ; First install gets a working config; upgrades keep the user's config.toml.
  IfFileExists "$INSTDIR\config.toml" cfg_exists
    CopyFiles /SILENT "$INSTDIR\config.install.toml" "$INSTDIR\config.toml"
  cfg_exists:

  WriteUninstaller "$INSTDIR\Uninstall.exe"

  CreateShortCut "$DESKTOP\LeanRecall.lnk" "$WINDIR\System32\wscript.exe" '"$INSTDIR\${LAUNCHER}"' "$INSTDIR\${APPEXE}" 0
  CreateShortCut "$SMPROGRAMS\LeanRecall.lnk" "$WINDIR\System32\wscript.exe" '"$INSTDIR\${LAUNCHER}"' "$INSTDIR\${APPEXE}" 0
  CreateShortCut "$SMPROGRAMS\Uninstall LeanRecall.lnk" "$INSTDIR\Uninstall.exe"

  WriteRegStr HKCU "Software\LeanRecall" "InstallDir" "$INSTDIR"
  WriteRegStr HKCU "${UNINSTKEY}" "DisplayName" "${APPNAME}"
  WriteRegStr HKCU "${UNINSTKEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "${UNINSTKEY}" "Publisher" "${APPNAME}"
  WriteRegStr HKCU "${UNINSTKEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${UNINSTKEY}" "DisplayIcon" "$INSTDIR\${APPEXE}"
  WriteRegStr HKCU "${UNINSTKEY}" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteRegStr HKCU "${UNINSTKEY}" "QuietUninstallString" '"$INSTDIR\Uninstall.exe" /S'
  WriteRegDWORD HKCU "${UNINSTKEY}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINSTKEY}" "NoRepair" 1
SectionEnd

Section "Uninstall"
  SetShellVarContext current

  nsExec::ExecToLog '"$SYSDIR\taskkill.exe" /F /IM leanrecalld.exe'
  Pop $0
  nsExec::ExecToLog '"$SYSDIR\taskkill.exe" /F /IM caption.exe'
  Pop $0
  nsExec::ExecToLog '"$SYSDIR\taskkill.exe" /F /IM enrich.exe'
  Pop $0

  Delete "$DESKTOP\LeanRecall.lnk"
  Delete "$SMPROGRAMS\LeanRecall.lnk"
  Delete "$SMPROGRAMS\Uninstall LeanRecall.lnk"

  Delete "$INSTDIR\leanrecalld.exe"
  Delete "$INSTDIR\caption.exe"
  Delete "$INSTDIR\enrich.exe"
  Delete "$INSTDIR\${LAUNCHER}"
  Delete "$INSTDIR\config.example.toml"
  Delete "$INSTDIR\config.install.toml"
  Delete "$INSTDIR\README.md"
  Delete "$INSTDIR\Uninstall.exe"
  ; config.toml is kept so settings survive a reinstall.
  RMDir "$INSTDIR"

  DeleteRegKey HKCU "${UNINSTKEY}"
  DeleteRegKey HKCU "Software\LeanRecall"
SectionEnd
