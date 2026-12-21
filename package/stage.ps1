param(
    [Parameter(Mandatory)][string]$Payload,
    [Parameter(Mandatory)][string]$HostCache
)

$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
$repo = Split-Path $PSScriptRoot
$Payload = [IO.Path]::GetFullPath($Payload)
if (Test-Path -LiteralPath $Payload) { throw "Staging directory already exists: $Payload" }
$env:RUSTOLONIA_CACHE_DIR = $HostCache

if ($IsWindows) {
    $arch = if ($env:RUNNER_ARCH -eq 'ARM64') { 'arm64' } else { 'x64' }
    $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
    $vs = & $vswhere -latest -products '*' -property installationPath
    Import-Module (Join-Path $vs 'Common7\Tools\Microsoft.VisualStudio.DevShell.dll')
    Enter-VsDevShell -VsInstallPath $vs -SkipAutomaticLocation -DevCmdArguments "-arch=$arch -host_arch=$arch" | Out-Null
}

$env:CARGO_TARGET_DIR = Join-Path $repo 'target/client'
cargo build --locked --release --manifest-path "$repo/client/Cargo.toml"
$client = Join-Path $env:CARGO_TARGET_DIR ('release/devolutions-browser' + ($IsWindows ? '.exe' : ''))
$env:CARGO_TARGET_DIR = Join-Path $repo 'target/server'
& "$repo/server/fetch-cef.ps1" -Directory (Join-Path $env:RUNNER_TEMP 'browser-cef') | ForEach-Object { $env:CEF_PATH = $_ }
cargo run --locked --release --manifest-path "$repo/server/Cargo.toml" --features bundle --bin package-cef -- --release $Payload

$extension = if ($IsWindows) { 'dll' } elseif ($IsMacOS) { 'dylib' } else { 'so' }
$hostName = if ($IsWindows) { 'rustolonia_host.dll' } else { "librustolonia_host.$extension" }
$hosts = @(Get-ChildItem -LiteralPath $HostCache -Recurse -File -Filter $hostName)
if ($hosts.Count -ne 1) { throw "Expected one $hostName in the Rustolonia cache; found $($hosts.Count)" }

$executables = $libraries = $resources = $Payload
if ($IsMacOS) {
    $contents = Join-Path $Payload 'Devolutions Browser.app/Contents'
    $executables = Join-Path $contents 'MacOS'
    $libraries = Join-Path $contents 'Frameworks'
    $resources = Join-Path $contents 'Resources'
    $helpers = Join-Path $contents 'Helpers'
    New-Item -ItemType Directory -Path $executables, $libraries, $resources, $helpers | Out-Null
    Move-Item -LiteralPath (Join-Path $Payload 'devolutions-browser-server.app') -Destination $helpers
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
Copy-Item -LiteralPath "$repo/LICENSE-MIT", "$repo/LICENSE-APACHE" -Destination $resources
$hostNotices = Join-Path $resources 'rustolonia-notices'
New-Item -ItemType Directory -Path $hostNotices | Out-Null
foreach ($name in 'LICENSE', 'licence.md', 'THIRD-PARTY-NOTICES.txt') {
    $notice = Join-Path $hostDirectory $name
    if (Test-Path -LiteralPath $notice -PathType Leaf) { Copy-Item -LiteralPath $notice -Destination $hostNotices }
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
& (Join-Path $executables (Split-Path -Leaf $client)) --help | Out-Null
