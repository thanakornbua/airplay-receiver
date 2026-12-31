# Builds the app and packs it into a Windows installer, using only parts of Windows itself
# (makecab and the Windows Installer database). Writes target\AirPlayReceiver-<version>-x64.msi.
param([switch]$SkipBuild)
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot
$triple = 'x86_64-pc-windows-gnullvm'
$version = [regex]::Match((Get-Content "$root\Cargo.toml" -Raw), '(?m)^version = "([\d.]+)"').Groups[1].Value
$msi = "$root\target\AirPlayReceiver-$version-x64.msi"
$work = "$root\target\msi"

if (-not $SkipBuild) {
    # Keeps the builder's user name out of the program.
    $remap = "target.$triple.rustflags=['--remap-path-prefix=$env:USERPROFILE=~']"
    Push-Location $root
    cmd /c "cargo build --release --config `"$remap`" 2>&1"
    $code = $LASTEXITCODE
    Pop-Location
    if ($code) { throw 'The build failed.' }
}

# key, source, folder key, name
$files = @(
    @('app', "target\$triple\release\airplay-receiver.exe", 'main', 'airplay-receiver.exe'),
    @('gpl', 'LICENSE', 'main', 'LICENSE.txt'),
    @('third', 'THIRD-PARTY.md', 'main', 'THIRD-PARTY.md'),
    @('geist', 'licenses\Geist-OFL.txt', 'main', 'Geist-OFL.txt'),
    @('lucide', 'licenses\Lucide-ISC.txt', 'main', 'Lucide-ISC.txt'),
    @('avcodec', 'vendor\ffmpeg\avcodec-62.dll', 'ffmpeg', 'avcodec-62.dll'),
    @('avutil', 'vendor\ffmpeg\avutil-60.dll', 'ffmpeg', 'avutil-60.dll'),
    @('swresample', 'vendor\ffmpeg\swresample-6.dll', 'ffmpeg', 'swresample-6.dll'),
    @('lgpl', 'vendor\ffmpeg\LICENSE.txt', 'ffmpeg', 'LICENSE.txt')
)

New-Item -ItemType Directory -Force $work | Out-Null
$ddf = @('.Set Cabinet=on', '.Set Compress=on', '.Set CompressionType=LZX', '.Set CompressionMemory=21',
    '.Set MaxDiskSize=0', '.Set DiskDirectory1=.', '.Set CabinetNameTemplate=app.cab', '.Set RptFileName=nul', '.Set InfFileName=nul')
$ddf += $files | ForEach-Object { "`"$root\$($_[1])`" $($_[0])" }
$ddf | Out-File "$work\app.ddf" -Encoding ascii
Push-Location $work
makecab /V1 /F app.ddf | Out-Null
$code = $LASTEXITCODE
Pop-Location
if ($code) { throw 'makecab failed.' }

function Call($object, $name, $arguments, $kind = 'InvokeMethod') {
    $object.GetType().InvokeMember($name, $kind, $null, $object, $arguments)
}
$installer = New-Object -ComObject WindowsInstaller.Installer
if (Test-Path $msi) { Remove-Item $msi }
$db = Call $installer 'OpenDatabase' @($msi, 3)
function Sql($text, $values) {
    $view = Call $db 'OpenView' @($text)
    $record = $null
    if ($values) {
        $record = Call $installer 'CreateRecord' @($values.Count)
        for ($i = 0; $i -lt $values.Count; $i++) {
            $v = $values[$i]
            if ($null -eq $v) { continue }
            if ($v -is [IO.FileInfo]) { [void](Call $record 'SetStream' @(($i + 1), $v.FullName)) }
            elseif ($v -is [int]) { [void](Call $record 'IntegerData' @(($i + 1), $v) 'SetProperty') }
            else { [void](Call $record 'StringData' @(($i + 1), "$v") 'SetProperty') }
        }
    }
    [void](Call $view 'Execute' @($record))
    [void](Call $view 'Close' $null)
}
function Add-Rows($table, $columns, $rows) {
    $names = ($columns | ForEach-Object { "``$_``" }) -join ', '
    $marks = ($columns | ForEach-Object { '?' }) -join ', '
    foreach ($row in $rows) { Sql "INSERT INTO ``$table`` ($names) VALUES ($marks)" $row }
}

$s = 'CHAR(72)'; $l = 'CHAR(255)'
@(
    "Property (Property $s NOT NULL, Value LONGCHAR NOT NULL LOCALIZABLE PRIMARY KEY Property)",
    "Directory (Directory $s NOT NULL, Directory_Parent $s, DefaultDir $l NOT NULL LOCALIZABLE PRIMARY KEY Directory)",
    "Component (Component $s NOT NULL, ComponentId CHAR(38), Directory_ $s NOT NULL, Attributes SHORT NOT NULL, Condition $l, KeyPath $s PRIMARY KEY Component)",
    "Feature (Feature CHAR(38) NOT NULL, Feature_Parent CHAR(38), Title CHAR(64) LOCALIZABLE, Description $l LOCALIZABLE, Display SHORT, Level SHORT NOT NULL, Directory_ $s, Attributes SHORT NOT NULL PRIMARY KEY Feature)",
    "FeatureComponents (Feature_ CHAR(38) NOT NULL, Component_ $s NOT NULL PRIMARY KEY Feature_, Component_)",
    "File (File $s NOT NULL, Component_ $s NOT NULL, FileName $l NOT NULL LOCALIZABLE, FileSize LONG NOT NULL, Version $s, Language CHAR(20), Attributes SHORT, Sequence SHORT NOT NULL PRIMARY KEY File)",
    "Media (DiskId SHORT NOT NULL, LastSequence SHORT NOT NULL, DiskPrompt CHAR(64) LOCALIZABLE, Cabinet $l, VolumeLabel CHAR(32), Source $s PRIMARY KEY DiskId)",
    "Icon (Name $s NOT NULL, Data OBJECT NOT NULL PRIMARY KEY Name)",
    "Shortcut (Shortcut $s NOT NULL, Directory_ $s NOT NULL, Name CHAR(128) NOT NULL LOCALIZABLE, Component_ $s NOT NULL, Target $s NOT NULL, Arguments $l, Description $l LOCALIZABLE, Hotkey SHORT, Icon_ $s, IconIndex SHORT, ShowCmd SHORT, WkDir $s PRIMARY KEY Shortcut)",
    "Upgrade (UpgradeCode CHAR(38) NOT NULL, VersionMin CHAR(20), VersionMax CHAR(20), Language $l, Attributes LONG NOT NULL, Remove $l, ActionProperty $s NOT NULL PRIMARY KEY UpgradeCode, VersionMin, VersionMax, Language, Attributes)",
    "LaunchCondition (Condition $l NOT NULL, Description $l NOT NULL LOCALIZABLE PRIMARY KEY Condition)",
    "CustomAction (Action $s NOT NULL, Type SHORT NOT NULL, Source $s, Target $l PRIMARY KEY Action)",
    "InstallExecuteSequence (Action $s NOT NULL, Condition $l, Sequence SHORT PRIMARY KEY Action)",
    "InstallUISequence (Action $s NOT NULL, Condition $l, Sequence SHORT PRIMARY KEY Action)",
    "AdminExecuteSequence (Action $s NOT NULL, Condition $l, Sequence SHORT PRIMARY KEY Action)"
) | ForEach-Object {
    # The database wants every name in backquotes; keywords stay bare.
    $table, $rest = $_ -split ' \(', 2
    $body, $keys = ($rest -replace '\)$') -split ' PRIMARY KEY '
    $columns = ($body -split ', ' | ForEach-Object { $n, $t = $_ -split ' ', 2; "``$n`` $t" }) -join ', '
    $keys = ($keys -split ', ' | ForEach-Object { "``$_``" }) -join ', '
    Sql "CREATE TABLE ``$table`` ($columns PRIMARY KEY $keys)"
}

# These three never change; Windows uses them to recognise the app when it updates.
$upgrade = '{6E0E9C0B-52B7-4C0C-9B6E-6B1D5B9E7A41}'
$components = @{ main = '{B2C9F7C4-0C5E-4B53-A3F5-2D9B7C0A8E12}'; ffmpeg = '{0D8A6E3F-7B14-4E1C-8C7A-95F2E4B6D023}' }

Add-Rows 'Property' @('Property', 'Value') @(
    @('ProductCode', [guid]::NewGuid().ToString('B').ToUpper()), @('UpgradeCode', $upgrade),
    @('ProductName', 'AirPlay Receiver'), @('ProductVersion', $version), @('ProductLanguage', '1033'),
    @('Manufacturer', 'Thanakorn Buathongtanakarn'), @('ALLUSERS', '1'), @('ARPPRODUCTICON', 'app.ico'),
    @('ARPNOMODIFY', '1'), @('REINSTALLMODE', 'amus'), @('SecureCustomProperties', 'NEWERFOUND;OLDERFOUND'))
Add-Rows 'Directory' @('Directory', 'Directory_Parent', 'DefaultDir') @(
    @('TARGETDIR', $null, 'SourceDir'), @('ProgramFiles64Folder', 'TARGETDIR', '.'), @('ProgramMenuFolder', 'TARGETDIR', '.'),
    @('INSTALLDIR', 'ProgramFiles64Folder', 'AIRPLAY|AirPlay Receiver'), @('FFMPEGDIR', 'INSTALLDIR', 'ffmpeg'))
Add-Rows 'Component' @('Component', 'ComponentId', 'Directory_', 'Attributes', 'KeyPath') @(
    @('main', $components.main, 'INSTALLDIR', 256, 'app'), @('ffmpeg', $components.ffmpeg, 'FFMPEGDIR', 256, 'avcodec'))
Add-Rows 'Feature' @('Feature', 'Title', 'Display', 'Level', 'Directory_', 'Attributes') @(, @('all', 'AirPlay Receiver', 1, 1, 'INSTALLDIR', 0))
Add-Rows 'FeatureComponents' @('Feature_', 'Component_') @(@('all', 'main'), @('all', 'ffmpeg'))
$n = 0
$shortNames = @{ app = 'AIRPLAY.EXE'; third = 'THIRD.MD'; geist = 'GEIST.TXT'; lucide = 'LUCIDE.TXT'; avcodec = 'AVCODEC.DLL'; avutil = 'AVUTIL.DLL'; swresample = 'SWRESAMP.DLL' }
foreach ($f in $files) {
    $n++
    $item = Get-Item "$root\$($f[1])"
    $v = $item.VersionInfo
    $fileVersion = if ($item.Extension -eq '.dll') { "$($v.FileMajorPart).$($v.FileMinorPart).$($v.FileBuildPart).$($v.FilePrivatePart)" }
    $name = if ($shortNames[$f[0]]) { "$($shortNames[$f[0]])|$($f[3])" } else { $f[3] }
    Add-Rows 'File' @('File', 'Component_', 'FileName', 'FileSize', 'Version', 'Attributes', 'Sequence') @(, @($f[0], $f[2], $name, [int]$item.Length, $fileVersion, 512, $n))
}
Add-Rows 'Media' @('DiskId', 'LastSequence', 'Cabinet') @(, @(1, $n, '#app.cab'))
Add-Rows 'Icon' @('Name', 'Data') @(, @('app.ico', (Get-Item "$root\assets\app.ico")))
Add-Rows 'Shortcut' @('Shortcut', 'Directory_', 'Name', 'Component_', 'Target', 'Description', 'Icon_', 'IconIndex', 'ShowCmd', 'WkDir') @(
    , @('menu', 'ProgramMenuFolder', 'AIRPLAY|AirPlay Receiver', 'main', '[#app]', 'Show an iPhone, iPad or USB camera', 'app.ico', 0, 1, 'INSTALLDIR'))
# 512: also replace a package with the same version. 2: only notice a newer one.
Add-Rows 'Upgrade' @('UpgradeCode', 'VersionMin', 'VersionMax', 'Attributes', 'ActionProperty') @(
    @($upgrade, '0.0.0', $version, 768, 'OLDERFOUND'), @($upgrade, $version, $null, 2, 'NEWERFOUND'))
Add-Rows 'LaunchCondition' @('Condition', 'Description') @(
    @('Installed OR NOT NEWERFOUND', 'A newer version is already installed.'),
    @('Installed OR VersionNT64', 'AirPlay Receiver needs 64-bit Windows 10 or later.'))
# 3154: run the installed app with administrator rights; a failure does not stop the setup.
# 210: open the app as the user, without waiting for it.
Add-Rows 'CustomAction' @('Action', 'Type', 'Source', 'Target') @(
    @('AllowInFirewall', 3154, 'app', '--firewall add'), @('RemoveFromFirewall', 3154, 'app', '--firewall remove'), @('OpenApp', 210, 'app', $null))
$start = @(@('FindRelatedProducts', $null, 25), @('LaunchConditions', $null, 100), @('CostInitialize', $null, 800), @('FileCost', $null, 900), @('CostFinalize', $null, 1000))
Add-Rows 'InstallUISequence' @('Action', 'Condition', 'Sequence') ($start + , @('ExecuteAction', $null, 1300))
Add-Rows 'InstallExecuteSequence' @('Action', 'Condition', 'Sequence') ($start + @(
        @('InstallValidate', $null, 1400), @('RemoveExistingProducts', $null, 1401), @('InstallInitialize', $null, 1500),
        @('ProcessComponents', $null, 1600), @('UnpublishFeatures', $null, 1800), @('RemoveShortcuts', $null, 3200),
        @('RemoveFromFirewall', 'REMOVE="ALL" AND NOT UPGRADINGPRODUCTCODE', 3450), @('RemoveFiles', $null, 3500),
        @('InstallFiles', $null, 4000), @('AllowInFirewall', 'NOT Installed AND NOT OLDERFOUND', 4100), @('CreateShortcuts', $null, 4500),
        @('RegisterUser', $null, 6000), @('RegisterProduct', $null, 6100), @('PublishFeatures', $null, 6300), @('PublishProduct', $null, 6400),
        @('InstallFinalize', $null, 6600), @('OpenApp', 'NOT Installed AND UILevel > 2', 6700)))
Add-Rows 'AdminExecuteSequence' @('Action', 'Condition', 'Sequence') @(@('CostInitialize', $null, 800), @('FileCost', $null, 900),
    @('CostFinalize', $null, 1000), @('InstallValidate', $null, 1400), @('InstallInitialize', $null, 1500), @('InstallAdminPackage', $null, 3900),
    @('InstallFiles', $null, 4000), @('InstallFinalize', $null, 6600))
Sql 'INSERT INTO `_Streams` (`Name`, `Data`) VALUES (?, ?)' @('app.cab', (Get-Item "$work\app.cab"))

$info = Call $db 'SummaryInformation' @(20) 'GetProperty'
$summary = @{ 2 = 'Installation Database'; 3 = 'AirPlay Receiver'; 4 = 'Thanakorn Buathongtanakarn'; 7 = 'x64;1033'
    9 = [guid]::NewGuid().ToString('B').ToUpper(); 14 = 500; 15 = 2; 18 = 'packaging/build-msi.ps1' }
foreach ($id in $summary.Keys) { [void](Call $info 'Property' @($id, $summary[$id]) 'SetProperty') }
[void](Call $info 'Persist' $null)
[void](Call $db 'Commit' $null)
foreach ($o in $info, $db, $installer) { [void][Runtime.InteropServices.Marshal]::FinalReleaseComObject($o) }
[GC]::Collect()
"Installer: $msi ($([math]::Round((Get-Item $msi).Length / 1MB)) MB)"
