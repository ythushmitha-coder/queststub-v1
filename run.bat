@echo off
cd /d "%~dp0"
where py >nul 2>nul && ( py -3 questtool.py & goto :eof )
where python >nul 2>nul && ( python questtool.py & goto :eof )
echo Python 3.9 or newer was not found.
echo Install it from https://www.python.org/downloads/ (tick "Add python.exe to PATH"), then run this again.
pause
