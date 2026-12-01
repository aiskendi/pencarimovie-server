@echo off
rem Starts the PencariMovie engine so it does NOT live inside an agent/session
rem shell (those get killed when the session ends - this has taken the server
rem down three times). Double-click it, or copy it into
rem   %APPDATA%\Microsoft\Windows\Start Menu\Programs\Startup
rem to have it start at every logon. The cd is absolute on purpose: %~dp0 would
rem point at the Startup folder after a copy.
cd /d "C:\Users\ewangtlex\Desktop\pencarimovie"
start "" "target-verify\release\pencarimovie-server.exe" --no-open
