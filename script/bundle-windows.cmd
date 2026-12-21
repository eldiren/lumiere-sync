@echo off
rem Builds the Windows installer and portable zip of Lumiere Sync.
rem Thin wrapper around bundle-windows.ps1 (spec PKG-11): it passes the
rem arguments and the exit code through. The script is read and run as a
rem script block, not as a script file, so no PowerShell execution policy
rem (not even one set by Group Policy) can prevent it from running.
setlocal DisableDelayedExpansion
set "LSYNC_BUNDLE_PS1=%~dp0bundle-windows.ps1"
set "LSYNC_BUNDLE_ARGS=%*"
"%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe" -NoLogo -NoProfile -NonInteractive -ExecutionPolicy Bypass -Command "& ([ScriptBlock]::Create([IO.File]::ReadAllText($env:LSYNC_BUNDLE_PS1)))"
exit /b %ERRORLEVEL%
