Unicode true
!include "LogicLib.nsh"
!include "x64.nsh"

!ifndef STAGE_DIR
  !error "Define STAGE_DIR as the intact stage-dev-package.cjs output directory."
!endif
!ifndef OUTPUT_FILE
  !error "Define OUTPUT_FILE as the output installer path."
!endif

!define PRODUCT "Morrow Mail Rust Development"
!define INSTALL_PATH "$LOCALAPPDATA\${PRODUCT}"
!define UNINSTALL_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\MorrowMailRustDevelopment"
!define LAUNCHER "morrow-desktop-windows.exe"
!define UNINSTALLER "Uninstall.exe"
!define UPGRADE_WRITER "morrow-startup-upgrade-fixture.exe"

Name "${PRODUCT}"
OutFile "${OUTPUT_FILE}"
InstallDir "${INSTALL_PATH}"
RequestExecutionLevel user
Page instfiles
UninstPage uninstConfirm
UninstPage instfiles

!macro Fail MESSAGE
  DetailPrint "${MESSAGE}"
  MessageBox MB_OK|MB_ICONSTOP "${MESSAGE}" /SD IDOK
  SetErrorLevel 1
  Abort
!macroend

!macro Init
  ${IfNot} ${IsNativeAMD64}
    !insertmacro Fail "This development fixture requires native Windows x64."
  ${EndIf}
  SetShellVarContext current
  SetRegView 64
  ${If} $LOCALAPPDATA == ""
    !insertmacro Fail "Could not resolve the current user's Local AppData directory."
  ${EndIf}
!macroend

Function .onInit
  !insertmacro Init
  StrCpy $INSTDIR "${INSTALL_PATH}"
FunctionEnd

Section "Install"
  # Probe for the key itself, including an empty or incomplete registration.
  System::Call 'advapi32::RegOpenKeyExW(p 0x80000001, w "${UNINSTALL_KEY}", i 0, i 0x101, *p .r0) i.r1'
  ${If} $1 == 0
    System::Call 'advapi32::RegCloseKey(p r0)'
  ${EndIf}
  ${If} $1 != 2
    !insertmacro Fail "The development uninstall key already exists or could not be checked."
  ${EndIf}

  # A single create also rejects existing files, junctions and concurrent installs.
  System::Call 'kernel32::CreateDirectoryW(w "$INSTDIR", p 0) i.r0'
  ${If} $0 == 0
    !insertmacro Fail "The development install folder already exists or could not be created: $INSTDIR"
  ${EndIf}
  SetOutPath "$INSTDIR"
  ClearErrors
  WriteUninstaller "$INSTDIR\${UNINSTALLER}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayName" "${PRODUCT}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayIcon" "$INSTDIR\${LAUNCHER}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "UninstallString" '"$INSTDIR\${UNINSTALLER}"'
  ${If} ${Errors}
    System::Call 'kernel32::SetCurrentDirectoryW(w "$LOCALAPPDATA")'
    DeleteRegKey HKCU "${UNINSTALL_KEY}"
    Delete "$INSTDIR\${UNINSTALLER}"
    RMDir "$INSTDIR"
    !insertmacro Fail "Could not register the development fixture. Check $INSTDIR and its uninstall key before retrying."
  ${EndIf}

  File "${STAGE_DIR}\morrow-template-list.exe"
  File "${STAGE_DIR}\morrow-local-folder-list.exe"
  File "${STAGE_DIR}\morrow-mcp-native.exe"
!ifdef INCLUDE_STARTUP_UPGRADE
  File "${STAGE_DIR}\${UPGRADE_WRITER}"
!endif
  File /r "${STAGE_DIR}\app"
  File /r "${STAGE_DIR}\licenses"
  SetOutPath "$INSTDIR"
  File "${STAGE_DIR}\${LAUNCHER}"
  ${If} ${Errors}
    !insertmacro Fail "Could not extract the whole fixture. Run the registered uninstaller before retrying."
  ${EndIf}
SectionEnd

Function un.onInit
  !insertmacro Init
  ReadRegStr $0 HKCU "${UNINSTALL_KEY}" "InstallLocation"
  ${If} $INSTDIR != "${INSTALL_PATH}"
  ${OrIf} $0 != "${INSTALL_PATH}"
  ${OrIf} $EXEPATH == "${INSTALL_PATH}\${UNINSTALLER}"
    !insertmacro Fail "Run the registered uninstaller from the dedicated development installation."
  ${EndIf}
  StrCpy $INSTDIR "${INSTALL_PATH}"
FunctionEnd

# Refuse reparse points before recursive deletion can follow a redirected path.
Function un.CheckTree
  System::Call 'kernel32::GetFileAttributesW(w r0) i.r1'
  IntOp $1 $1 & 0x410
  ${If} $1 == 0
    Return
  ${EndIf}
  ${If} $1 != 16
    !insertmacro Fail "Could not safely remove the development installation. Check this path: $0"
  ${EndIf}
  ClearErrors
  FindFirst $1 $2 "$0\*"
  ${If} ${Errors}
    !insertmacro Fail "Could not read the development installation folder: $0"
  ${EndIf}
  ${Do}
    ${If} $2 != "."
    ${AndIf} $2 != ".."
      Push $0
      Push $1
      StrCpy $0 "$0\$2"
      Call un.CheckTree
      Pop $1
      Pop $0
    ${EndIf}
    ClearErrors
    FindNext $1 $2
  ${LoopUntil} ${Errors}
  FindClose $1
FunctionEnd

Section "Uninstall"
  System::Call 'kernel32::SetCurrentDirectoryW(w "$LOCALAPPDATA") i.r0'
  ${If} $0 == 0
    !insertmacro Fail "Could not leave the development install folder for removal."
  ${EndIf}
  StrCpy $0 "$INSTDIR"
  Call un.CheckTree

  # Delete the launcher first so a running copy stops removal before assets are touched.
  ClearErrors
  Delete "$INSTDIR\${LAUNCHER}"
  ${If} ${Errors}
    !insertmacro Fail "Close the development launcher and retry. Windows could not remove its executable."
  ${EndIf}
  Delete "$INSTDIR\morrow-template-list.exe"
  Delete "$INSTDIR\morrow-local-folder-list.exe"
  Delete "$INSTDIR\morrow-mcp-native.exe"
!ifdef INCLUDE_STARTUP_UPGRADE
  Delete "$INSTDIR\${UPGRADE_WRITER}"
!endif
  IfFileExists "$INSTDIR\app\." 0 +2
    RMDir /r "$INSTDIR\app"
  IfFileExists "$INSTDIR\licenses\." 0 +2
    RMDir /r "$INSTDIR\licenses"
  ${If} ${Errors}
    !insertmacro Fail "Could not remove the fixture files. Close applications using them and retry."
  ${EndIf}

  Delete "$INSTDIR\${UNINSTALLER}"
  ${IfNot} ${Errors}
    RMDir "$INSTDIR"
  ${EndIf}
  ${If} ${Errors}
    ${IfNot} ${FileExists} "$INSTDIR\${UNINSTALLER}"
      System::Call 'kernel32::CopyFileW(w "$EXEPATH", w "$INSTDIR\${UNINSTALLER}", i 1) i.r0'
      ${If} $0 == 0
        !insertmacro Fail "Could not remove $INSTDIR or restore its uninstaller."
      ${EndIf}
    ${EndIf}
    !insertmacro Fail "Could not remove the development install folder. Check for remaining files in $INSTDIR."
  ${EndIf}
  DeleteRegKey HKCU "${UNINSTALL_KEY}"
  ${If} ${Errors}
    !insertmacro Fail "Removed the fixture files but could not remove the dedicated development uninstall key."
  ${EndIf}
SectionEnd
