Unicode true
!include "MUI2.nsh"
!include "x64.nsh"
!include "WinVer.nsh"
!include "FileFunc.nsh"

Name "StampVector"
OutFile "${OUTPUT}"
InstallDir "$LOCALAPPDATA\Programs\StampVector"
InstallDirRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\StampVector" "InstallLocation"
RequestExecutionLevel user
SetCompressor /SOLID lzma
!define MUI_ICON "${APP_ICON}"
!define MUI_UNICON "${APP_ICON}"
VIProductVersion "${VERSION}.0"
VIAddVersionKey /LANG=1033 "ProductName" "StampVector"
VIAddVersionKey /LANG=1033 "FileDescription" "StampVector installer"
VIAddVersionKey /LANG=1033 "FileVersion" "${VERSION}"
VIAddVersionKey /LANG=1033 "LegalCopyright" "StampVector / OpenVector contributors"

!define MUI_FINISHPAGE_RUN "$INSTDIR\StampVector.exe"
!define MUI_FINISHPAGE_RUN_TEXT "Запустить StampVector"

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "Russian"

!macro CheckAndCloseRunningApp msg
  FindWindow $0 "StampVectorWin2D" ""
  StrCmp $0 0 +10
    MessageBox MB_YESNO|MB_ICONQUESTION "${msg}" IDYES +2
      Abort
    SendMessage $0 16 0 0
    Sleep 500
    FindWindow $0 "StampVectorWin2D" ""
    StrCmp $0 0 +4
      ExecWait 'taskkill /F /IM StampVector.exe'
      Sleep 400
!macroend

Function .onInit
  ${IfNot} ${RunningX64}
    MessageBox MB_OK|MB_ICONSTOP "Для работы StampVector требуется 64-разрядная версия Windows."
    Abort
  ${EndIf}
  ${IfNot} ${AtLeastWin7}
    MessageBox MB_OK|MB_ICONSTOP "Для работы StampVector требуется Windows 7 или новее."
    Abort
  ${EndIf}
  !insertmacro CheckAndCloseRunningApp "Программа StampVector сейчас запущена.$\r$\nЗакрыть её и продолжить установку (обновление)?"
FunctionEnd

Function un.onInit
  !insertmacro CheckAndCloseRunningApp "Программа StampVector сейчас запущена.$\r$\nЗакрыть её и продолжить удаление?"
FunctionEnd

!macro RegisterContextExt ext
  WriteRegStr HKCU "Software\Classes\SystemFileAssociations\${ext}\shell\OpenInStampVector" "" "Открыть в SV"
  WriteRegStr HKCU "Software\Classes\SystemFileAssociations\${ext}\shell\OpenInStampVector" "Icon" "$INSTDIR\StampVector.exe,0"
  WriteRegStr HKCU "Software\Classes\SystemFileAssociations\${ext}\shell\OpenInStampVector\command" "" '"$INSTDIR\StampVector.exe" "%1"'
!macroend

!macro UnregisterContextExt ext
  DeleteRegKey HKCU "Software\Classes\SystemFileAssociations\${ext}\shell\OpenInStampVector"
!macroend

Section "StampVector"
  SetShellVarContext current
  SetRegView 64
  SetOutPath "$INSTDIR"
  File /r "${STAGE}/*"
  WriteUninstaller "$INSTDIR\Uninstall.exe"
  CreateDirectory "$SMPROGRAMS\StampVector"
  CreateShortcut "$SMPROGRAMS\StampVector\StampVector.lnk" "$INSTDIR\StampVector.exe"
  CreateShortcut "$SMPROGRAMS\StampVector\Uninstall.lnk" "$INSTDIR\Uninstall.exe"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\StampVector" "DisplayName" "StampVector"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\StampVector" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\StampVector" "Publisher" "StampVector"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\StampVector" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\StampVector" "DisplayIcon" "$INSTDIR\StampVector.exe"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\StampVector" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\StampVector" "NoModify" 1
  WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\StampVector" "NoRepair" 1
  ${GetSize} "$INSTDIR" "/S=0K" $0 $1 $2
  WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\StampVector" "EstimatedSize" $0

  ; Context menu "Открыть в SV" for supported raster and PDF formats (Windows 10/11 per-user)
  !insertmacro RegisterContextExt ".png"
  !insertmacro RegisterContextExt ".jpg"
  !insertmacro RegisterContextExt ".jpeg"
  !insertmacro RegisterContextExt ".bmp"
  !insertmacro RegisterContextExt ".tif"
  !insertmacro RegisterContextExt ".tiff"
  !insertmacro RegisterContextExt ".gif"
  !insertmacro RegisterContextExt ".pdf"

  WriteRegStr HKCU "Software\Classes\Applications\StampVector.exe" "FriendlyAppName" "StampVector"
  WriteRegStr HKCU "Software\Classes\Applications\StampVector.exe\shell\open" "FriendlyAppName" "Открыть в SV"
  WriteRegStr HKCU "Software\Classes\Applications\StampVector.exe\shell\open\command" "" '"$INSTDIR\StampVector.exe" "%1"'
  System::Call 'shell32::SHChangeNotify(i 0x08000000, i 0, p 0, p 0)'
SectionEnd

Function un.DeletePackageFile
  Exch $0
  Push $1
retry:
  StrCpy $1 20
attempt:
  ClearErrors
  Delete "$0"
  IfErrors 0 removed
  ; Allow brief file locks without hiding a persistent deletion failure.
  IntOp $1 $1 - 1
  IntCmp $1 0 blocked
  Sleep 100
  Goto attempt
blocked:
  MessageBox MB_RETRYCANCEL|MB_ICONEXCLAMATION "Не удалось удалить или заменить файл:$\r$\n$0$\r$\n$\r$\nЗакройте StampVector и нажмите «Повтор», либо «Отмена» для выхода." /SD IDCANCEL IDRETRY retry
  SetErrorLevel 1
  Quit
removed:
  Pop $1
  Pop $0
FunctionEnd

Section "Uninstall"
  SetShellVarContext current
  SetRegView 64
  ; Generated from the staged package. Never recursively delete the install
  ; directory: user-created files and per-user preferences must survive.
  !include "${UNINSTALL_INCLUDE}"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir "$INSTDIR"
  Delete "$SMPROGRAMS\StampVector\StampVector.lnk"
  Delete "$SMPROGRAMS\StampVector\Uninstall.lnk"
  RMDir "$SMPROGRAMS\StampVector"
  DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\StampVector"
  !insertmacro UnregisterContextExt ".png"
  !insertmacro UnregisterContextExt ".jpg"
  !insertmacro UnregisterContextExt ".jpeg"
  !insertmacro UnregisterContextExt ".bmp"
  !insertmacro UnregisterContextExt ".tif"
  !insertmacro UnregisterContextExt ".tiff"
  !insertmacro UnregisterContextExt ".gif"
  !insertmacro UnregisterContextExt ".pdf"
  DeleteRegKey HKCU "Software\Classes\Applications\StampVector.exe"
  System::Call 'shell32::SHChangeNotify(i 0x08000000, i 0, p 0, p 0)'
SectionEnd
