[Setup]
AppId={{8F6E6E91-9A2B-4F3A-9D5E-1234567890AB}
AppName=Local Drive
AppVersion=0.1.10
AppPublisher=local-drive
DefaultDirName={localappdata}\Programs\local-drive
DefaultGroupName=Local Drive
UninstallDisplayName=Local Drive
UninstallDisplayIcon={app}\icon.ico
SetupIconFile=..\assets\icon.ico
OutputDir=..\..\dist
OutputBaseFilename=local-drive-windows-x86_64-setup
Compression=lzma
SolidCompression=yes
PrivilegesRequired=lowest
WizardStyle=modern

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "创建桌面快捷方式"; GroupDescription: "附加任务:"

[Files]
Source: "..\..\target\x86_64-pc-windows-msvc\release\local-drive.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\assets\icon.ico"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{group}\Local Drive"; Filename: "{app}\local-drive.exe"; IconFilename: "{app}\icon.ico"
Name: "{group}\卸载 Local Drive"; Filename: "{uninstallexe}"
Name: "{autodesktop}\Local Drive"; Filename: "{app}\local-drive.exe"; IconFilename: "{app}\icon.ico"; Tasks: desktopicon

[Run]
Filename: "{app}\local-drive.exe"; Description: "立即启动 Local Drive"; Flags: nowait postinstall skipifsilent

[UninstallRun]
Filename: "{app}\local-drive.exe"; Parameters: "uninstall --purge"; Flags: runhidden; RunOnceId: "LocalDriveCleanup"
