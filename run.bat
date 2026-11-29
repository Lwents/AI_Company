@echo off
rem Nut chay AI Company: build giao dien + backend roi bat server va mo trinh duyet.
chcp 65001 >nul
title AI Company
cd /d "%~dp0"

rem Ban dang chay se khoa file ai-company.exe (khong build lai duoc): tat no truoc.
tasklist /FI "IMAGENAME eq ai-company.exe" 2>nul | find /I "ai-company.exe" >nul
if not errorlevel 1 (
    echo Dang tat ban AI Company dang chay...
    taskkill /IM ai-company.exe /F >nul 2>&1
    timeout /t 2 /nobreak >nul
)

powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0build.ps1" -Run
echo.
echo AI Company da dung. Bam phim bat ky de dong cua so nay.
pause >nul
