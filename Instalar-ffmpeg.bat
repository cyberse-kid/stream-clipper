@echo off
chcp 65001 >nul
title Instalar ffmpeg para Stream Clipper
echo ==================================================
echo   Instalador de ffmpeg para Stream Clipper
echo ==================================================
echo.
echo Este programa instalara ffmpeg, que Stream Clipper
echo necesita para cortar los videos.
echo.
where ffmpeg >nul 2>nul
if %errorlevel%==0 (
    echo ffmpeg ya esta instalado en este equipo.
    echo No hace falta hacer nada. Ya puedes abrir StreamClipper.exe
    echo.
    pause
    exit /b 0
)
where winget >nul 2>nul
if not %errorlevel%==0 (
    echo No se encontro "winget" en este equipo.
    goto manual
)
echo Instalando ffmpeg, espera unos minutos...
echo.
winget install --id Gyan.FFmpeg -e --accept-source-agreements --accept-package-agreements
if not %errorlevel%==0 (
    echo.
    echo La instalacion fallo.
    goto manual
)
echo.
echo ==================================================
echo   Listo, ffmpeg se instalo correctamente.
echo   IMPORTANTE: CIERRA Stream Clipper si esta abierto
echo   y vuelve a abrirlo para que reconozca ffmpeg.
echo ==================================================
echo.
pause
exit /b 0

:manual
echo.
echo Alternativa manual:
echo  1. Descarga ffmpeg desde https://www.gyan.dev/ffmpeg/builds/
echo     (el archivo "release essentials" .zip)
echo  2. Descomprimelo en una carpeta, por ejemplo C:\ffmpeg
echo  3. En Stream Clipper, en "Carpeta de ffmpeg", escribe la
echo     ruta de la carpeta "bin" (por ejemplo C:\ffmpeg\bin).
echo.
pause
exit /b 1
