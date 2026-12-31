Unicode true
!include "MUI2.nsh"
!include "LogicLib.nsh"

!ifndef VERSION
  !define VERSION "2.270101.1"
!endif
!ifndef FILE_VERSION
  !define FILE_VERSION "2.27.101.1"
!endif
!ifndef STAGE_DIR
  !error "STAGE_DIR must be supplied by scripts/build-windows-installer.ps1"
!endif
!ifndef OUT_FILE
  !error "OUT_FILE must be supplied by scripts/build-windows-installer.ps1"
!endif

Name "Chiron ${VERSION}"
OutFile "${OUT_FILE}"
InstallDir "$LOCALAPPDATA\Programs\Chiron Desktop"
InstallDirRegKey HKCU "Software\Chiron\Desktop" "InstallDir"
RequestExecutionLevel user
; cua-driver adds ~88 MB of pinned binaries. Solid LZMA keeps the installer
; compact; the files are still installed as ordinary files under $INSTDIR.
SetCompressor /SOLID lzma
ShowInstDetails show
ShowUninstDetails show

VIProductVersion "${FILE_VERSION}"
VIAddVersionKey /LANG=1033 "ProductName" "Chiron"
VIAddVersionKey /LANG=1033 "FileDescription" "Chiron Desktop Installer"
VIAddVersionKey /LANG=1033 "CompanyName" "Athenavi"
VIAddVersionKey /LANG=1033 "LegalCopyright" "Copyright (c) 2026 Chiron"
VIAddVersionKey /LANG=1033 "FileVersion" "${VERSION}"
VIAddVersionKey /LANG=1033 "ProductVersion" "${VERSION}"
VIAddVersionKey /LANG=1033 "OriginalFilename" "chiron-desktop-${VERSION}-win-x64-setup.exe"

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_LANGUAGE "English"

!macro CheckChironNotRunning
  nsExec::ExecToStack 'cmd /C tasklist /FI "IMAGENAME eq chiron-desktop.exe" /NH | findstr /B /C:"chiron-desktop.exe"'
  Pop $0
  Pop $1
  ${If} $0 == 0
    MessageBox MB_OK|MB_ICONSTOP "Chiron is running. Close Chiron and run this installer again."
    Abort
  ${EndIf}
!macroend

Section "Install"
  !insertmacro CheckChironNotRunning
  SetShellVarContext current
  SetOutPath "$INSTDIR"
  File "${STAGE_DIR}\chiron-desktop.exe"
  File "${STAGE_DIR}\chiron-updater.exe"
  File "${STAGE_DIR}\LICENSE"
  File "${STAGE_DIR}\THIRD_PARTY_NOTICES.md"
  SetOutPath "$INSTDIR\licenses"
  File "${STAGE_DIR}\licenses\Apache-2.0.txt"
  File "${STAGE_DIR}\licenses\BSD-2-Clause.txt"
  File "${STAGE_DIR}\licenses\BSD-3-Clause.txt"
  File "${STAGE_DIR}\licenses\cua-driver-MIT.txt"
  File "${STAGE_DIR}\licenses\cua-driver-node-runtime-NOTICE.md"
  File "${STAGE_DIR}\licenses\LGPL-3.0.txt"
  File "${STAGE_DIR}\licenses\MIT.txt"
  File "${STAGE_DIR}\licenses\MPL-2.0.txt"
  File "${STAGE_DIR}\licenses\NSIS-COPYING.txt"
  File "${STAGE_DIR}\licenses\PostgreSQL.txt"
  File "${STAGE_DIR}\licenses\README.md"
  File "${STAGE_DIR}\licenses\overrides.json"
  File "${STAGE_DIR}\licenses\pe-sign-MIT.txt"
  SetOutPath "$INSTDIR\resources\cua-driver"
  ; Keep the driver tree intact: the host resolves cua-driver.exe relative to
  ; the installed application. This is the whole staged resources\cua-driver
  ; tree (manifest, README, LICENSE, node-runtime notice, win32-x64\*); the
  ; upstream archive and Sigstore evidence are intentionally not staged.
  File /r "${STAGE_DIR}\resources\cua-driver\*.*"
  SetOutPath "$INSTDIR"
  File "${STAGE_DIR}\chiron-release-codesign.cer"
  WriteUninstaller "$INSTDIR\uninstall.exe"

  CreateDirectory "$SMPROGRAMS\Chiron"
  CreateShortCut "$SMPROGRAMS\Chiron\Chiron.lnk" "$INSTDIR\chiron-desktop.exe"
  CreateShortCut "$DESKTOP\Chiron.lnk" "$INSTDIR\chiron-desktop.exe"

  WriteRegStr HKCU "Software\Chiron\Desktop" "InstallDir" "$INSTDIR"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\ChironDesktop" "DisplayName" "Chiron"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\ChironDesktop" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\ChironDesktop" "Publisher" "Athenavi"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\ChironDesktop" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\ChironDesktop" "DisplayIcon" "$INSTDIR\chiron-desktop.exe"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\ChironDesktop" "UninstallString" '"$INSTDIR\uninstall.exe"'
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\ChironDesktop" "QuietUninstallString" '"$INSTDIR\uninstall.exe" /S'
  WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\ChironDesktop" "NoModify" 1
  WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\ChironDesktop" "NoRepair" 1
SectionEnd

Section "Uninstall"
  !insertmacro CheckChironNotRunning
  SetShellVarContext current
  Delete "$SMPROGRAMS\Chiron\Chiron.lnk"
  RMDir "$SMPROGRAMS\Chiron"
  Delete "$DESKTOP\Chiron.lnk"
  Delete "$INSTDIR\chiron-desktop.exe"
  Delete "$INSTDIR\chiron-updater.exe"
  Delete "$INSTDIR\LICENSE"
  Delete "$INSTDIR\THIRD_PARTY_NOTICES.md"
  Delete "$INSTDIR\licenses\Apache-2.0.txt"
  Delete "$INSTDIR\licenses\BSD-2-Clause.txt"
  Delete "$INSTDIR\licenses\BSD-3-Clause.txt"
  Delete "$INSTDIR\licenses\cua-driver-MIT.txt"
  Delete "$INSTDIR\licenses\cua-driver-node-runtime-NOTICE.md"
  Delete "$INSTDIR\licenses\LGPL-3.0.txt"
  Delete "$INSTDIR\licenses\MIT.txt"
  Delete "$INSTDIR\licenses\MPL-2.0.txt"
  Delete "$INSTDIR\licenses\NSIS-COPYING.txt"
  Delete "$INSTDIR\licenses\PostgreSQL.txt"
  Delete "$INSTDIR\licenses\README.md"
  Delete "$INSTDIR\licenses\overrides.json"
  Delete "$INSTDIR\licenses\pe-sign-MIT.txt"
  RMDir "$INSTDIR\licenses"
  RMDir /r "$INSTDIR\resources\cua-driver"
  RMDir "$INSTDIR\resources"
  Delete "$INSTDIR\chiron-release-codesign.cer"
  Delete "$INSTDIR\uninstall.exe"
  RMDir "$INSTDIR"
  DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\ChironDesktop"
  DeleteRegKey HKCU "Software\Chiron\Desktop"
SectionEnd
