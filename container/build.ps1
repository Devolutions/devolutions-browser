# Packages a prebuilt Linux devolutions-browser-server bundle (directory or
# release .tar.gz archive) into the `devolutions-browser` Linux container image.
param(
    # Path to a prebuilt Linux server bundle directory (for example
    # `server/artifacts/bundle`) or a `devolutions-browser-*-linux-*.tar.gz`
    # release archive.
    [Parameter(Mandatory, Position = 0)][string]$Source,
    # Image tag to build.
    [string]$Tag = 'devolutions-browser',
    # Optional target platform (e.g. `linux/amd64` or `linux/arm64`).
    # Inferred from the archive name when packaging a release tarball.
    [string]$Platform = '',
    # OCI image version label.
    [string]$Version = '0.0.0',
    # Container CLI executable (`docker` or `podman`).
    [string]$Runtime = 'docker'
)

$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true

$repo = Split-Path $PSScriptRoot
$resolved = (Resolve-Path -LiteralPath $Source).ProviderPath
$tempRoot = if ($IsWindows -and -not [string]::IsNullOrWhiteSpace($env:LOCALAPPDATA)) {
    $userTemp = Join-Path $env:LOCALAPPDATA 'Temp'
    New-Item -ItemType Directory -Force -Path $userTemp | Out-Null
    $userTemp
} else {
    [IO.Path]::GetTempPath()
}
$stage = Join-Path $tempRoot ("devolutions-browser-img-" + [guid]::NewGuid().ToString('N'))
$context = Join-Path $stage 'context'
New-Item -ItemType Directory -Path $context | Out-Null

try {
    if (Test-Path -LiteralPath $resolved -PathType Container) {
        Copy-Item -Path (Join-Path $resolved '*') -Destination $context -Recurse -Force
    } elseif ($resolved -like '*.tar.gz' -or $resolved -like '*.tgz') {
        $extract = Join-Path $stage 'extract'
        New-Item -ItemType Directory -Path $extract | Out-Null
        & tar -xzf $resolved -C $extract
        $serverBin = Get-ChildItem -LiteralPath $extract -Recurse -Depth 2 -File -Filter 'devolutions-browser-server' |
            Select-Object -First 1
        if (-not $serverBin) {
            throw "Archive does not contain devolutions-browser-server: $resolved"
        }
        Copy-Item -Path (Join-Path $serverBin.DirectoryName '*') -Destination $context -Recurse -Force
        if (-not $Platform) {
            $leaf = Split-Path -Leaf $resolved
            if ($leaf -like '*-linux-arm64.*') {
                $Platform = 'linux/arm64'
            } elseif ($leaf -like '*-linux-x64.*') {
                $Platform = 'linux/amd64'
            }
        }
    } else {
        throw "Unsupported source (expected a bundle directory or .tar.gz archive): $resolved"
    }

    foreach ($skip in 'devolutions-browser', 'librustolonia_host.so', 'libSkiaSharp.so', 'libHarfBuzzSharp.so',
        'rustolonia-notices', 'CMakeLists.txt', 'archive.json', 'libcef.lib') {
        $path = Join-Path $context $skip
        if (Test-Path -LiteralPath $path) {
            Remove-Item -LiteralPath $path -Recurse -Force
        }
    }

    foreach ($required in 'devolutions-browser-server', 'devolutions-browser-server-helper', 'libcef.so') {
        if (-not (Test-Path -LiteralPath (Join-Path $context $required) -PathType Leaf)) {
            throw "Missing required server file in ${resolved}: $required"
        }
    }

    $notices = @{
        'LICENSE-MIT'         = Join-Path $repo 'LICENSE-MIT'
        'LICENSE-APACHE'      = Join-Path $repo 'LICENSE-APACHE'
        'THIRD_PARTY_NOTICES' = Join-Path $repo 'server/THIRD_PARTY_NOTICES'
        'cursors-LICENSE'     = Join-Path $repo 'server/assets/cursors/LICENSE'
    }
    foreach ($entry in $notices.GetEnumerator()) {
        $dest = Join-Path $context $entry.Key
        if (-not (Test-Path -LiteralPath $dest -PathType Leaf)) {
            Copy-Item -LiteralPath $entry.Value -Destination $dest
        }
    }

    $buildArgs = @(
        'build',
        '-f', (Join-Path $repo 'container/Dockerfile'),
        '-t', $Tag,
        '--build-arg', "DEVOLUTIONS_BROWSER_VERSION=$Version"
    )
    if ($Platform) {
        $buildArgs += @('--platform', $Platform)
    }
    $buildArgs += $context

    & $Runtime @buildArgs
} finally {
    Remove-Item -LiteralPath $stage -Recurse -Force -ErrorAction SilentlyContinue
}
