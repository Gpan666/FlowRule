; FlowRule Windows 安装包（NSIS）
;
; 由 .github/workflows/release.yml 调用 makensis 编译：
;     makensis -DVERSION=1.0.0 -DSTAGE_DIR=<绝对路径> -DICON_FILE=<绝对路径> tools\ci\installer.nsi
;
; 三个参数都传绝对路径（CI 里仓库根目录已知），避免 NSIS 把相对路径按编译器
; 工作目录解析导致 "can't open file"。
;   VERSION     版本号，写进产物名与「显示版本」
;   STAGE_DIR   待打包目录（FlowRule.exe + WinDivert/WebView2 三件套）
;   ICON_FILE   应用图标（ico）
;
; 注意：本文件必须以 UTF-8 with BOM 保存（见 .gitattributes 的 *.nsi -text），
; 否则 NSIS 会按系统 ANSI 解析，中文界面乱码。

!ifndef VERSION
  !define VERSION "0.0.0"
!endif
!ifndef STAGE_DIR
  !define STAGE_DIR "dist\stage"
!endif
!ifndef ICON_FILE
  !define ICON_FILE "crates\rl-app\icons\icon.ico"
!endif
!ifndef OUT_FILE
  !define OUT_FILE "dist\FlowRule-v${VERSION}-win-x64-setup.exe"
!endif

Unicode true
Name "FlowRule"
OutFile "${OUT_FILE}"
InstallDir "$PROGRAMFILES64\FlowRule"
InstallDirRegKey HKLM "Software\FlowRule" "InstallDir"
RequestExecutionLevel admin
SetCompressor /SOLID lzma
ShowInstDetails show
ShowUninstDetails show

!define MUI_ABORTWARNING
!define MUI_ICON "${ICON_FILE}"
!define MUI_UNICON "${ICON_FILE}"
!include "MUI2.nsh"
!include "FileFunc.nsh"

!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "SimpChinese"

Section "安装主程序"
  SetOutPath "$INSTDIR"
  ; 主程序与运行时文件必须同目录：WinDivert.dll 从自身所在目录加载 WinDivert64.sys 驱动，
  ; WebView2Loader.dll 同理。少任何一个都会导致启动失败。
  File "${STAGE_DIR}\FlowRule.exe"
  File "${STAGE_DIR}\WinDivert.dll"
  File "${STAGE_DIR}\WinDivert64.sys"
  File "${STAGE_DIR}\WebView2Loader.dll"

  SetOutPath "$SMPROGRAMS\FlowRule"
  CreateShortCut "$SMPROGRAMS\FlowRule\FlowRule.lnk" "$INSTDIR\FlowRule.exe"
  CreateShortCut "$SMPROGRAMS\FlowRule\卸载.lnk" "$INSTDIR\uninstall.exe"
  CreateShortCut "$DESKTOP\FlowRule.lnk" "$INSTDIR\FlowRule.exe"

  WriteUninstaller "$INSTDIR\uninstall.exe"

  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\FlowRule" "DisplayName" "FlowRule 网络带宽管理"
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\FlowRule" "DisplayVersion" "${VERSION}"
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\FlowRule" "Publisher" "MOSS"
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\FlowRule" "InstallLocation" "$INSTDIR"
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\FlowRule" "UninstallString" '"$INSTDIR\uninstall.exe"'
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\FlowRule" "QuietUninstallString" '"$INSTDIR\uninstall.exe" /S'
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\FlowRule" "DisplayIcon" "$INSTDIR\FlowRule.exe"
  WriteRegDWORD HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\FlowRule" "NoModify" 1
  WriteRegDWORD HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\FlowRule" "NoRepair" 1

  WriteRegStr HKLM "Software\FlowRule" "InstallDir" "$INSTDIR"
SectionEnd

Section "Uninstall"
  Delete "$INSTDIR\FlowRule.exe"
  Delete "$INSTDIR\WinDivert.dll"
  Delete "$INSTDIR\WinDivert64.sys"
  Delete "$INSTDIR\WebView2Loader.dll"
  Delete "$INSTDIR\uninstall.exe"
  RMDir "$INSTDIR"

  Delete "$SMPROGRAMS\FlowRule\FlowRule.lnk"
  Delete "$SMPROGRAMS\FlowRule\卸载.lnk"
  RMDir "$SMPROGRAMS\FlowRule"
  Delete "$DESKTOP\FlowRule.lnk"

  DeleteRegKey HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\FlowRule"
  DeleteRegKey HKLM "Software\FlowRule"
SectionEnd
