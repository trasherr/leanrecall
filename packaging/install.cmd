@echo off
setlocal EnableExtensions
set "SRC=%~dp0"
if not defined LEANRECALL_INSTALL_DIR set "LEANRECALL_INSTALL_DIR=%LOCALAPPDATA%\Programs\LeanRecall"
set "DEST=%LEANRECALL_INSTALL_DIR%"

if not exist "%DEST%" mkdir "%DEST%" || exit /b 1

for %%F in (leanrecalld.exe caption.exe enrich.exe leanrecall-launch.vbs config.example.toml config.install.toml) do (
  if not exist "%SRC%%%F" (
    echo Missing %%F next to install.cmd
    exit /b 1
  )
  copy /Y "%SRC%%%F" "%DEST%\%%F" >nul || exit /b 1
)

if not exist "%DEST%\config.toml" (
  copy /Y "%SRC%config.install.toml" "%DEST%\config.toml" >nul || exit /b 1
  echo Created "%DEST%\config.toml" from config.install.toml
)

if exist "%SRC%README.md" copy /Y "%SRC%README.md" "%DEST%\README.md" >nul

echo.
echo LeanRecall installed to:
echo   %DEST%
echo.
echo Starting LeanRecall and opening http://127.0.0.1:8083/ ...
start "" wscript.exe "%DEST%\leanrecall-launch.vbs"
echo.
echo To run it later, double-click leanrecall-launch.vbs in that folder.
echo To uninstall, delete the folder and (optionally) %%LOCALAPPDATA%%\LeanRecall.
echo.
endlocal
