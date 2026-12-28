@echo off
setlocal EnableExtensions
set "SRC=%~dp0"
if not defined LEANRECALL_INSTALL_DIR set "LEANRECALL_INSTALL_DIR=%LOCALAPPDATA%\Programs\LeanRecall"
set "DEST=%LEANRECALL_INSTALL_DIR%"

if not exist "%DEST%" mkdir "%DEST%" || exit /b 1

for %%F in (leanrecalld.exe caption.exe enrich.exe) do (
  if not exist "%SRC%%%F" (
    echo Missing %%F next to install.cmd
    exit /b 1
  )
  copy /Y "%SRC%%%F" "%DEST%\%%F" >nul || exit /b 1
)

if not exist "%DEST%\config.toml" (
  if not exist "%SRC%config.example.toml" (
    echo Missing config.example.toml next to install.cmd
    exit /b 1
  )
  copy /Y "%SRC%config.example.toml" "%DEST%\config.toml" >nul || exit /b 1
  echo Created "%DEST%\config.toml" from config.example.toml
)

if exist "%SRC%README.md" copy /Y "%SRC%README.md" "%DEST%\README.md" >nul

echo.
echo LeanRecall installed to:
echo   %DEST%
echo.
echo Next steps:
echo   1. Edit "%DEST%\config.toml" as needed (set [caption].enabled = false to skip AI captions).
echo   2. Run: "%DEST%\leanrecalld.exe" --config "%DEST%\config.toml"
echo   3. Open http://127.0.0.1:8083/ in your browser.
echo.
endlocal
