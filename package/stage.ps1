param(
    [Parameter(Mandatory)][string]$Payload,
    [Parameter(Mandatory)][string]$HostCache,
    [string]$Version = $env:PACKAGE_VERSION
)

$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
$repo = Split-Path $PSScriptRoot
$Payload = [IO.Path]::GetFullPath($Payload)
if (Test-Path -LiteralPath $Payload) { throw "Staging directory already exists: $Payload" }
$env:RUSTOLONIA_CACHE_DIR = $HostCache
if (-not [string]::IsNullOrWhiteSpace($Version)) {
    $env:DEVOLUTIONS_BROWSER_VERSION = $Version
}

if ($IsWindows) {
    $arch = if ($env:RUNNER_ARCH) {
        if ($env:RUNNER_ARCH -eq 'ARM64') { 'arm64' } else { 'x64' }
    } elseif ([Runtime.InteropServices.RuntimeInformation]::OSArchitecture -eq 'Arm64') {
        'arm64'
    } else {
        'x64'
    }
    $vcTools = if ($arch -eq 'arm64') {
        'Microsoft.VisualStudio.Component.VC.Tools.ARM64'
    } else {
        'Microsoft.VisualStudio.Component.VC.Tools.x86.x64'
    }
    $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
    $vs = & $vswhere -latest -products '*' -requires $vcTools -property installationPath
    if (-not $vs) {
        $vs = & $vswhere -latest -products '*' -property installationPath
    }
    Import-Module (Join-Path $vs 'Common7\Tools\Microsoft.VisualStudio.DevShell.dll')
    Enter-VsDevShell -VsInstallPath $vs -SkipAutomaticLocation -DevCmdArguments "-arch=$arch -host_arch=$arch" | Out-Null
} else {
    # Strip symbols from Unix release binaries (Windows keeps its MSVC PDB until cef::build_util finishes bundling).
    $env:CARGO_PROFILE_RELEASE_STRIP = 'symbols'
}

$env:CARGO_TARGET_DIR = Join-Path $repo 'target/client'
cargo build --locked --release --no-default-features --manifest-path "$repo/client/Cargo.toml"
$client = Join-Path $env:CARGO_TARGET_DIR ('release/devolutions-browser' + ($IsWindows ? '.exe' : ''))
$env:CARGO_TARGET_DIR = Join-Path $repo 'target/server'
$fetchArgs = @{}
if (-not [string]::IsNullOrWhiteSpace($env:RUNNER_TEMP)) {
    $fetchArgs.Directory = Join-Path $env:RUNNER_TEMP 'browser-cef'
}
& "$repo/server/fetch-cef.ps1" @fetchArgs | ForEach-Object { $env:CEF_PATH = $_ }
cargo run --locked --release --manifest-path "$repo/server/Cargo.toml" --features bundle --bin package-cef -- --release $Payload

$extension = if ($IsWindows) { 'dll' } elseif ($IsMacOS) { 'dylib' } else { 'so' }
$hostName = if ($IsWindows) { 'rustolonia_host.dll' } else { "librustolonia_host.$extension" }
$hostSearchRoot = $HostCache
$clientLock = Get-Content -Raw -LiteralPath "$repo/client/Cargo.lock"
if ($clientLock -match '(?ms)^name = "rustolonia"\r?\nversion = "([^"]+)"') {
    $versionedCache = Join-Path $HostCache $Matches[1]
    if (Test-Path -LiteralPath $versionedCache -PathType Container) {
        $hostSearchRoot = $versionedCache
    }
}
$hosts = @(Get-ChildItem -LiteralPath $hostSearchRoot -Recurse -File -Filter $hostName)
if ($hosts.Count -ne 1) { throw "Expected one $hostName in $hostSearchRoot; found $($hosts.Count)" }

$executables = $libraries = $resources = $Payload
if ($IsMacOS) {
    $contents = Join-Path $Payload 'Devolutions Browser.app/Contents'
    $executables = Join-Path $contents 'MacOS'
    $libraries = Join-Path $contents 'Frameworks'
    $resources = Join-Path $contents 'Resources'
    $helpers = Join-Path $contents 'Helpers'
    New-Item -ItemType Directory -Path $executables, $libraries, $resources, $helpers | Out-Null
    Move-Item -LiteralPath (Join-Path $Payload 'devolutions-browser-server.app') -Destination $helpers
    Copy-Item -LiteralPath "$repo/client/assets/icon.icns" -Destination (Join-Path $resources 'AppIcon.icns')
    $cefCredits = Join-Path $env:CEF_PATH 'CREDITS.html'
    if (Test-Path -LiteralPath $cefCredits -PathType Leaf) {
        Copy-Item -LiteralPath $cefCredits -Destination $resources
    }
}
Copy-Item -LiteralPath $client -Destination $executables
$hostDirectory = $hosts[0].DirectoryName
foreach ($name in $hostName, "libSkiaSharp.$extension", "libHarfBuzzSharp.$extension") {
    if (-not (Test-Path -LiteralPath (Join-Path $hostDirectory $name) -PathType Leaf)) {
        throw "Rustolonia payload is missing $name"
    }
}
Get-ChildItem -LiteralPath $hostDirectory -File -Filter "*.$extension" |
    Copy-Item -Destination $libraries
Copy-Item -LiteralPath "$repo/LICENSE-MIT", "$repo/LICENSE-APACHE", "$repo/server/THIRD_PARTY_NOTICES" -Destination $resources
Copy-Item -LiteralPath "$repo/server/assets/cursors/LICENSE" -Destination (Join-Path $resources 'cursors-LICENSE')
$hostNotices = Join-Path $resources 'rustolonia-notices'
New-Item -ItemType Directory -Path $hostNotices | Out-Null
foreach ($name in 'LICENSE', 'licence.md', 'THIRD-PARTY-NOTICES.txt') {
    $notice = Join-Path $hostDirectory $name
    if (Test-Path -LiteralPath $notice -PathType Leaf) { Copy-Item -LiteralPath $notice -Destination $hostNotices }
}
foreach ($buildOnly in 'CMakeLists.txt', 'archive.json', 'libcef.lib') {
    $leaked = Join-Path $Payload $buildOnly
    if (Test-Path -LiteralPath $leaked -PathType Leaf) { Remove-Item -LiteralPath $leaked }
}
if ($IsWindows) {
    $crt = @(Get-ChildItem -Path (Join-Path $env:VCToolsRedistDir "$arch/Microsoft.VC*.CRT/vcruntime140.dll") -File)
    if ($crt.Count -ne 1) { throw 'Could not locate the matching Visual C++ redistributable files' }
    Copy-Item -Path (Join-Path $crt[0].DirectoryName '*.dll') -Destination $Payload
    Get-ChildItem -LiteralPath $Payload -Recurse -File -Filter '*.pdb' | Remove-Item
    foreach ($name in 'CMakeLists.txt', 'archive.json', 'libcef.lib') {
        $path = Join-Path $Payload $name
        if (Test-Path -LiteralPath $path -PathType Leaf) { Remove-Item -LiteralPath $path }
    }
} elseif ($IsLinux) {
    test -x "$Payload/devolutions-browser-server-helper"
    test -f "$Payload/libcef.so"
}

$stagedClient = Join-Path $executables (Split-Path -Leaf $client)
& $stagedClient --help | Out-Null
$clientVersionOutput = (& $stagedClient --version | Out-String).Trim()
if (-not [string]::IsNullOrWhiteSpace($Version) -and -not $clientVersionOutput.Contains($Version)) {
    throw "Expected client --version to contain '$Version'; got '$clientVersionOutput'"
}
$stagedServer = if ($IsMacOS) {
    Join-Path $Payload 'Devolutions Browser.app/Contents/Helpers/devolutions-browser-server.app/Contents/MacOS/devolutions-browser-server'
} elseif ($IsWindows) {
    Join-Path $Payload 'devolutions-browser-server.exe'
} else {
    Join-Path $Payload 'devolutions-browser-server'
}
& $stagedServer --help | Out-Null
$serverVersionOutput = (& $stagedServer --version | Out-String).Trim()
if (-not [string]::IsNullOrWhiteSpace($Version) -and -not $serverVersionOutput.Contains($Version)) {
    throw "Expected server --version to contain '$Version'; got '$serverVersionOutput'"
}
