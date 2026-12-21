@echo off
rem Builds all Windows and Linux packages of Lumiere Sync into dist\.
rem Thin wrapper around bundle-all.sh: finds the bash of Git for Windows (not
rem the one of WSL) and passes the arguments and the exit code through.
setlocal DisableDelayedExpansion
set "LSYNC_BASH="
for %%G in (git.exe) do set "LSYNC_GIT=%%~dp$PATH:G"
if defined LSYNC_GIT for %%B in ("%LSYNC_GIT%..\bin\bash.exe" "%LSYNC_GIT%..\..\bin\bash.exe") do if not defined LSYNC_BASH if exist "%%~fB" set "LSYNC_BASH=%%~fB"
if not defined LSYNC_BASH if exist "%ProgramFiles%\Git\bin\bash.exe" set "LSYNC_BASH=%ProgramFiles%\Git\bin\bash.exe"
if not defined LSYNC_BASH (
    echo error: Git for Windows is missing. Nothing was built. 1>&2
    echo       install with: winget install --id Git.Git -e 1>&2
    exit /b 1
)
"%LSYNC_BASH%" "%~dp0bundle-all.sh" %*
exit /b %ERRORLEVEL%
