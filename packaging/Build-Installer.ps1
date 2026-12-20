[CmdletBinding()]
param (
    [Parameter(Mandatory)] [string] $ObsRuntime,
    [Parameter(Mandatory)] [string] $NoticesDirectory,
    [string] $FfmpegDirectory,
    [string] $Iscc
)

$ErrorActionPreference = 'Stop'
$project = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).Path
$target = Join-Path $project 'target'
$manifest = Get-Content -Raw -LiteralPath (Join-Path $project 'Cargo.toml')
$version = [regex]::Match($manifest, '(?m)^version\s*=\s*"([0-9A-Za-z.+-]+)"').Groups[1].Value
if (-not $version) { throw 'Could not read the ClipNest version from Cargo.toml.' }

$runtime = (Resolve-Path -LiteralPath $ObsRuntime).Path
$runtimeSource = Get-Content -Raw -LiteralPath (Join-Path $project 'src\runtime.rs')
$obsVersion = [regex]::Match($runtimeSource, 'OBS_VERSION: &str = "([0-9.]+)"').Groups[1].Value
if (-not $obsVersion) { throw 'Could not read the pinned OBS version from src/runtime.rs.' }
$notices = (Resolve-Path -LiteralPath $NoticesDirectory).Path
foreach ($file in @(
    'bin\64bit\obs.dll', 'bin\64bit\libobs-d3d11.dll', 'bin\64bit\obs-ffmpeg-mux.exe', 'bin\64bit\obs-nvenc-test.exe',
    'obs-plugins\64bit\win-capture.dll', 'obs-plugins\64bit\win-wasapi.dll',
    'obs-plugins\64bit\obs-ffmpeg.dll', 'obs-plugins\64bit\obs-nvenc.dll', 'obs-plugins\64bit\obs-x264.dll',
    'data\libobs\default.effect'
)) {
    if (-not (Test-Path -LiteralPath (Join-Path $runtime $file) -PathType Leaf)) {
        throw "The prepared OBS runtime is missing $file."
    }
}
if ((Get-Item -LiteralPath (Join-Path $runtime 'bin\64bit\obs.dll')).VersionInfo.ProductVersion -ne $obsVersion) {
    throw "Supply OBS $obsVersion for this build."
}
foreach ($hostName in @('clipnest-host.exe', 'clipnest3-host.exe')) {
    if (Test-Path -LiteralPath (Join-Path $runtime "bin\64bit\$hostName")) {
        throw 'Use a clean OBS distribution, without a ClipNest recorder already present.'
    }
}
if (-not (Test-Path -LiteralPath (Join-Path $notices 'LICENSE.txt') -PathType Leaf)) {
    throw 'Supply a notices folder containing LICENSE.txt and the applicable redistribution notices.'
}
if ($FfmpegDirectory) {
    $FfmpegDirectory = (Resolve-Path -LiteralPath $FfmpegDirectory).Path
    foreach ($file in @('ffmpeg.exe', 'ffprobe.exe', 'REDISTRIBUTION.md')) {
        if (-not (Test-Path -LiteralPath (Join-Path $FfmpegDirectory $file) -PathType Leaf)) {
            throw "The prepared FFmpeg distribution is missing $file."
        }
    }
}

if (-not $Iscc) {
    $Iscc = (Get-Command ISCC.exe -ErrorAction SilentlyContinue).Source
}
if (-not $Iscc) {
    $Iscc = @(
        (Join-Path $env:ProgramFiles 'Inno Setup 7\ISCC.exe')
        (Join-Path $env:ProgramFiles 'Inno Setup 6\ISCC.exe')
        (Join-Path ([Environment]::GetFolderPath('ProgramFilesX86')) 'Inno Setup 6\ISCC.exe')
    ) | Where-Object { Test-Path -LiteralPath $_ -PathType Leaf } | Select-Object -First 1
}
if (-not $Iscc) { throw 'Install Inno Setup 6.3+ or supply the path to ISCC.exe with -Iscc.' }
$Iscc = (Resolve-Path -LiteralPath $Iscc).Path

$cargo = (Get-Command cargo.exe -ErrorAction SilentlyContinue).Source
if (-not $cargo) { $cargo = Join-Path $env:USERPROFILE '.cargo\bin\cargo.exe' }
$package = Join-Path $target ('installer\' + [Guid]::NewGuid().ToString('N'))
$payload = Join-Path $package 'payload'
$null = New-Item -ItemType Directory -Path $payload -Force

function Invoke-IdleBuild($Program, $Arguments, $Name) {
    $launch = @{
        FilePath = $Program
        ArgumentList = $Arguments
        WorkingDirectory = $project
        RedirectStandardOutput = Join-Path $package "$Name-out.log"
        RedirectStandardError = Join-Path $package "$Name-err.log"
        PassThru = $true
        NoNewWindow = $true
    }
    $job = Start-Process @launch
    $null = $job.Handle
    if (-not $job.HasExited) { $job.PriorityClass = 'Idle' }
    $job.WaitForExit()
    if ($job.ExitCode -ne 0) { throw "$Name failed with exit code $($job.ExitCode). Logs: $package" }
}

$triple = 'x86_64-pc-windows-msvc'
Invoke-IdleBuild $cargo @('build', '--release', '--locked', '--bins', '-j', '2', '--target', $triple, '--target-dir', ('"{0}"' -f $target)) 'cargo'
$release = Join-Path $target "$triple\release"
Copy-Item -LiteralPath (Join-Path $release 'clipnest.exe') -Destination (Join-Path $payload 'ClipNest3.exe')
Copy-Item -LiteralPath (Join-Path $release 'clipnest-host.exe') -Destination $payload
Copy-Item -LiteralPath (Join-Path $project 'assets\clipnest.ico') -Destination $payload
Copy-Item -LiteralPath $notices -Destination (Join-Path $payload 'notices') -Recurse
$bundledEngine = Join-Path $payload 'engine'
Copy-Item -LiteralPath $runtime -Destination $bundledEngine -Recurse
Set-Content -LiteralPath (Join-Path $bundledEngine 'clipnest-engine-version.txt') -Value $obsVersion -Encoding Ascii
Set-Content -LiteralPath (Join-Path $bundledEngine 'portable_mode.txt') -Value '' -NoNewline
if ($FfmpegDirectory) {
    $tools = New-Item -ItemType Directory -Path (Join-Path $payload 'tools')
    Copy-Item -LiteralPath $FfmpegDirectory -Destination (Join-Path $tools.FullName 'ffmpeg') -Recurse
}

$spec = Join-Path $PSScriptRoot 'ClipNest.iss'
Invoke-IdleBuild $Iscc @('/Qp', ('/DPayloadDir="{0}"' -f $payload), "/DAppVersion=$version", ('/O"{0}"' -f $package), ('"{0}"' -f $spec)) 'iscc'
Get-Item -LiteralPath (Join-Path $package "ClipNest-Rust-Preview-$version-x64.exe")
