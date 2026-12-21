@echo off
rem Build the Storj helper. Pure Go: no C toolchain is needed.
rem Usage: build.cmd [output-dir]   (default: bin next to this script)
setlocal
set "HERE=%~dp0"
set "OUT=%~1"
if "%OUT%"=="" set "OUT=%HERE%bin"
if not exist "%OUT%" mkdir "%OUT%" || exit /b 1
for %%I in ("%OUT%") do set "OUT=%%~fI"
set CGO_ENABLED=0
pushd "%HERE%" || exit /b 1
go build -trimpath -ldflags "-s -w" -o "%OUT%\lsync-storj.exe" .
set "RC=%ERRORLEVEL%"
popd
if not "%RC%"=="0" exit /b %RC%
echo built %OUT%\lsync-storj.exe
