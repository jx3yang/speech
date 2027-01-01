@echo off
rem Runs cargo from C:\Projects\.tools, or the installed one when that is missing.
for %%T in ("%~dp0..\..\.tools" "%~dp0..\..\..\.tools") do if exist "%%~fT\cargo\bin\cargo.exe" set "TOOLS=%%~fT"
if defined TOOLS (
  set "CARGO_HOME=%TOOLS%\cargo"
  set "RUSTUP_HOME=%TOOLS%\rustup"
  set "PATH=%TOOLS%\cargo\bin;%PATH%"
)
cargo %*
