#ifndef PayloadDir
  #error Supply /DPayloadDir with the staged Rust preview directory
#endif
#ifndef AppVersion
  #error Supply /DAppVersion with the Cargo package version
#endif

[Setup]
AppId={{E939452E-0175-434D-B9B4-E21514A891E4}
AppName=ClipNest Rust Preview
AppVersion={#AppVersion}
AppPublisher=ClipNest
DefaultDirName={localappdata}\Programs\Rust ClipNest
DefaultGroupName=ClipNest Rust Preview
DisableDirPage=yes
DisableProgramGroupPage=yes
UsePreviousAppDir=no
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
WizardStyle=modern
LicenseFile={#PayloadDir}\notices\LICENSE.txt
Compression=lzma2
CompressionThreads=2
SolidCompression=yes
AppMutex=Local\ClipNest.Running
CloseApplications=no
RestartApplications=no
UninstallDisplayIcon={app}\ClipNest3.exe
SetupIconFile={#PayloadDir}\clipnest.ico
OutputBaseFilename=ClipNest-Rust-Preview-{#AppVersion}-x64

[Tasks]
Name: "desktopicon"; Description: "Create a desktop shortcut"; Flags: unchecked

[Files]
Source: "{#PayloadDir}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{autoprograms}\ClipNest Rust Preview"; Filename: "{app}\ClipNest3.exe"; WorkingDir: "{app}"; IconFilename: "{app}\clipnest.ico"
Name: "{autodesktop}\ClipNest Rust Preview"; Filename: "{app}\ClipNest3.exe"; WorkingDir: "{app}"; IconFilename: "{app}\clipnest.ico"; Tasks: desktopicon

[UninstallDelete]
Type: files; Name: "{app}\engine\bin\64bit\clipnest3-host.exe"

[Code]
function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  SelectedDir, PreviewDir: String;
begin
  SelectedDir := RemoveBackslashUnlessRoot(ExpandFileName(ExpandConstant('{app}')));
  PreviewDir := ExpandConstant('{localappdata}\Programs\Rust ClipNest');
  if CompareText(SelectedDir, PreviewDir) <> 0 then
    Result := 'The Rust preview must be installed in its own Rust ClipNest folder.'
  else
    Result := '';
end;
