@echo off
setlocal
for /f "usebackq tokens=*" %%i in (`"%ProgramFiles(x86)%\Microsoft Visual Studio\Installer\vswhere.exe" -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath`) do set "VS=%%i"
if not defined VS exit /b 1
call "%VS%\Common7\Tools\VsDevCmd.bat" -arch=x86 -host_arch=x64 || exit /b 1
cd /d "%~dp0"
if not exist Output mkdir Output
cl /nologo /std:c++17 /O2 /MT /EHsc /LD /W4 /FoOutput\Transfer.obj Transfer.cpp d3d11.lib dcomp.lib ole32.lib windowscodecs.lib /link /OUT:Output\VoxFlowMotion.dll /DEF:Transfer.def
if errorlevel 1 exit /b 1
cl /nologo /std:c++17 /O2 /MT /EHsc /W4 /FoOutput\MotionTest.obj /FeOutput\MotionTest.exe MotionTest.cpp user32.lib d3d11.lib dcomp.lib ole32.lib windowscodecs.lib
if errorlevel 1 exit /b 1
Output\MotionTest.exe
exit /b %errorlevel%
