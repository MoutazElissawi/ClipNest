; Build through packaging\Build_Installer.bat so PayloadDir contains the private runtime.
#ifndef PayloadDir
  #error Supply /DPayloadDir with the staged runtime directory
#endif
#ifndef AppVersion
  #define AppVersion "2.5.0"
#endif
[Setup]
AppId={{B802DB77-26F6-4806-BBF3-2AC0BE0B48E4}
AppName=ClipNest
AppVersion={#AppVersion}
AppPublisher=ClipNest
DefaultDirName={localappdata}\Programs\ClipNest
DefaultGroupName=ClipNest
PrivilegesRequired=lowest
ArchitecturesAllowed=x64
ArchitecturesInstallIn64BitMode=x64
MinVersion=10.0
WizardStyle=modern
DisableProgramGroupPage=yes
LicenseFile={#PayloadDir}\LICENSE.txt
OutputDir=..\dist
OutputBaseFilename=ClipNest-Setup-{#AppVersion}-x64
Compression=lzma2
SolidCompression=yes
; ffmpeg.exe and ffprobe.exe are 110 MB each and nearly the same: a dictionary that spans one stores the other almost free.
LZMADictionarySize=131072
LZMAUseSeparateProcess=yes
AppMutex=Local\ClipNest.Running
CloseApplications=no
RestartApplications=no
UninstallDisplayName=ClipNest
SetupIconFile={#PayloadDir}\clipnest\assets\clipnest.ico
UninstallDisplayIcon={app}\ClipNest.exe
; Never delete ClipNest's separate AppData, clips or exports.

[Tasks]
Name: "desktopicon"; Description: "Create a desktop shortcut"; GroupDescription: "Shortcuts:"; Flags: unchecked

[Files]
Source: "{#PayloadDir}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{autoprograms}\ClipNest"; Filename: "{app}\ClipNest.exe"; WorkingDir: "{app}"; IconFilename: "{app}\clipnest\assets\clipnest.ico"; AppUserModelID: "ClipNest.Desktop"
Name: "{autodesktop}\ClipNest"; Filename: "{app}\ClipNest.exe"; WorkingDir: "{app}"; Tasks: desktopicon; IconFilename: "{app}\clipnest\assets\clipnest.ico"; AppUserModelID: "ClipNest.Desktop"

[Registry]
; ClipNest writes this itself (Settings > Startup); uninstalling removes it.
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: none; ValueName: "ClipNest"; Flags: uninsdeletevalue

[Run]
Filename: "{app}\ClipNest.exe"; WorkingDir: "{app}"; Description: "Launch ClipNest"; Flags: nowait postinstall skipifsilent
