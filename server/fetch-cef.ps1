# Downloads a patched CEF release from cef-distro, verifies it, and prepares a
# CEF_PATH directory for this crate's pinned cef-rs.
#
# A cef-distro release publishes, per target, CEF's standard minimal binary
# distribution, its manifest and SBOMs, and a SHA256SUMS. This script checks
# the archive against both the manifest and SHA256SUMS, then extracts it
# directly into the CEF_PATH layout (and writes archive.json) that cef-rs
# expects, so cef-rs accepts the directory instead of silently falling back to
# stock CEF. v156.0.31 instead publishes a ready CEF_PATH
# (cef-156.0.31-<target>.tar.gz, the manifest's package), which is extracted
# as is.
#
# With -RunId, it imports instead the candidate a cef-distro build run uploaded
# for the target (candidate-<target>), such as a build of a branch whose
# patches are not released yet, which needs the GitHub CLI. A candidate carries
# CEF's distribution under CEF's name with its own manifest.json and
# SHA256SUMS, and has not been through the release's native checks.
#
# A stock CEF distribution has the same name as a patched one, so the result is
# cached by release (or run), target and checksum, never by file name.
#
# Prints the CEF_PATH directory; on GitHub Actions it also sets CEF_PATH for
# later steps.
param(
    # The cef-distro release tag (default: server/cef-distro.json).
    [string]$Release,
    # linux-x64, linux-arm64, windows-x64, windows-arm64, macos-x64 or
    # macos-arm64 (default: this host).
    [string]$Target,
    # Where releases are cached (default: user cache directory under
    # devolutions-browser/cef, shared across checkouts and worktrees).
    [string]$Directory,
    # A directory holding the release's files instead of downloading them,
    # such as a release dry run's assets.
    [string]$Source,
    # A cef-distro build run whose candidate to import instead of a release.
    [string]$RunId
)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$crate = $PSScriptRoot
$config = Get-Content -Raw -LiteralPath (Join-Path $crate 'cef-distro.json') | ConvertFrom-Json
if ($RunId) {
    if ($Release -or $Source) { throw '-RunId cannot be combined with -Release or -Source' }
    if ($RunId -cnotmatch '^[0-9]{1,20}$') { throw "Not a build run ID: $RunId" }
}
if (-not $Release) { $Release = $config.release }
if (-not $Directory) {
    $cacheRoot = if ($IsWindows) {
        if (-not [string]::IsNullOrWhiteSpace($env:LOCALAPPDATA)) { $env:LOCALAPPDATA } else { Join-Path $HOME 'AppData' 'Local' }
    } elseif ($IsMacOS) {
        Join-Path $HOME 'Library' 'Caches'
    } else {
        if (-not [string]::IsNullOrWhiteSpace($env:XDG_CACHE_HOME)) { $env:XDG_CACHE_HOME } else { Join-Path $HOME '.cache' }
    }
    $Directory = Join-Path $cacheRoot 'devolutions-browser' 'cef'
}
if (-not $Target) {
    $os = if ($IsWindows) { 'windows' } elseif ($IsMacOS) { 'macos' } else { 'linux' }
    $arch = switch ([Runtime.InteropServices.RuntimeInformation]::OSArchitecture) {
        'X64' { 'x64' } 'Arm64' { 'arm64' } default { throw "Unsupported host architecture: $_" }
    }
    $Target = "$os-$arch"
}
$supportedTargets = @(
    'linux-x64', 'linux-arm64',
    'windows-x64', 'windows-arm64',
    'macos-x64', 'macos-arm64'
)
if ($Target -notin $supportedTargets) { throw "Unsupported target: $Target" }
if ($RunId) {
    # The cache directory names the run in place of a release.
    $Release = "run-$RunId"
} elseif ($Release -cnotmatch '^v[0-9][0-9A-Za-z.+-]*$') {
    throw "Not a cef-distro release tag: $Release"
}

New-Item -ItemType Directory -Force -Path $Directory | Out-Null
$Directory = (Resolve-Path -LiteralPath $Directory).ProviderPath

function Update-CefCMakeLists([string]$CefDir) {
    $cmakePath = Join-Path $CefDir 'CMakeLists.txt'
    if (-not (Test-Path -LiteralPath $cmakePath)) { return }
    $marker = '# devolutions-browser-cef-build-opt:v1'
    $content = Get-Content -Raw -LiteralPath $cmakePath
    if ($content.Contains($marker)) { return }

    $findPattern = '(?m)^find_package\(CEF REQUIRED\)\r?$'
    $subDirPattern = '(?m)^add_subdirectory\(\$\{CEF_LIBCEF_DLL_WRAPPER_PATH\} libcef_dll_wrapper\)\r?$'
    if ($content -cnotmatch $findPattern -or $content -cnotmatch $subDirPattern) {
        Write-Warning "Skipping CEF CMakeLists.txt build optimizations: expected directives not found in $cmakePath"
        return
    }

    $findReplacement = @"
$marker
if(MSVC)
  # Embed debug info in .obj files so parallel Ninja builds avoid mspdbsrv.exe serialization.
  set(CEF_DEBUG_INFO_FLAG "/Z7" CACHE STRING "Optional flag specifying specific /Z flag to use" FORCE)
endif()
find_package(CEF REQUIRED)
"@.Replace("`r`n", "`n")
    $subDirReplacement = @'
if(MSVC)
  foreach(_cef_flag_var
      CMAKE_C_FLAGS_RELWITHDEBINFO CMAKE_CXX_FLAGS_RELWITHDEBINFO
      CMAKE_C_FLAGS_DEBUG CMAKE_CXX_FLAGS_DEBUG)
    if(DEFINED ${_cef_flag_var})
      string(REGEX REPLACE "/Z[iI]" "/Z7" ${_cef_flag_var} "${${_cef_flag_var}}")
    endif()
  endforeach()
endif()
set(_cef_wrapper_bin_dir "${CMAKE_BINARY_DIR}/libcef_dll_wrapper")
if(WIN32)
  # MSVC cl.exe is not longPathAware even when Windows LongPathsEnabled=1, so
  # keep wrapper object paths short when the Cargo OUT_DIR binary path is deep.
  string(LENGTH "${CMAKE_BINARY_DIR}" _cef_bin_dir_len)
  if(_cef_bin_dir_len GREATER 120)
    set(_cef_short_root "$ENV{TEMP}")
    if("${_cef_short_root}" STREQUAL "")
      set(_cef_short_root "$ENV{TMP}")
    endif()
    if(NOT "${_cef_short_root}" STREQUAL "")
      file(TO_CMAKE_PATH "${_cef_short_root}" _cef_short_root)
      string(SHA256 _cef_bin_hash "${CMAKE_BINARY_DIR}")
      string(SUBSTRING "${_cef_bin_hash}" 0 16 _cef_bin_hash)
      set(_cef_candidate_bin_dir "${_cef_short_root}/cef-w/${_cef_bin_hash}")
      string(LENGTH "${_cef_candidate_bin_dir}" _cef_candidate_len)
      if(_cef_candidate_len LESS _cef_bin_dir_len)
        set(_cef_wrapper_bin_dir "${_cef_candidate_bin_dir}")
      endif()
    endif()
  endif()
endif()
add_subdirectory(${CEF_LIBCEF_DLL_WRAPPER_PATH} "${_cef_wrapper_bin_dir}")
set_target_properties(libcef_dll_wrapper PROPERTIES
  UNITY_BUILD ON
  UNITY_BUILD_BATCH_SIZE 16
)
if(APPLE)
  foreach(_cef_skip_src
      wrapper/cef_scoped_library_loader_mac.mm
      wrapper/cef_scoped_sandbox_context_mac.mm
      wrapper/libcef_dll_dylib.cc)
    if(EXISTS "${CEF_LIBCEF_DLL_WRAPPER_PATH}/${_cef_skip_src}")
      set_source_files_properties("${CEF_LIBCEF_DLL_WRAPPER_PATH}/${_cef_skip_src}"
        TARGET_DIRECTORY libcef_dll_wrapper
        PROPERTIES SKIP_UNITY_BUILD_INCLUSION ON)
    endif()
  endforeach()
endif()
if(NOT "${_cef_wrapper_bin_dir}" STREQUAL "${CMAKE_BINARY_DIR}/libcef_dll_wrapper")
  set_target_properties(libcef_dll_wrapper PROPERTIES
    ARCHIVE_OUTPUT_DIRECTORY "${CMAKE_BINARY_DIR}/libcef_dll_wrapper"
    ARCHIVE_OUTPUT_DIRECTORY_DEBUG "${CMAKE_BINARY_DIR}/libcef_dll_wrapper"
    ARCHIVE_OUTPUT_DIRECTORY_RELEASE "${CMAKE_BINARY_DIR}/libcef_dll_wrapper"
    ARCHIVE_OUTPUT_DIRECTORY_RELWITHDEBINFO "${CMAKE_BINARY_DIR}/libcef_dll_wrapper"
    ARCHIVE_OUTPUT_DIRECTORY_MINSIZEREL "${CMAKE_BINARY_DIR}/libcef_dll_wrapper"
  )
endif()
'@.Replace("`r`n", "`n")

    $patched = [regex]::Replace($content, $findPattern, [System.Text.RegularExpressions.MatchEvaluator]{ param($m) $findReplacement }, 1)
    $patched = [regex]::Replace($patched, $subDirPattern, [System.Text.RegularExpressions.MatchEvaluator]{ param($m) $subDirReplacement }, 1)

    $tmpPath = "$cmakePath.tmp.$([guid]::NewGuid())"
    try {
        [System.IO.File]::WriteAllText($tmpPath, $patched, [System.Text.UTF8Encoding]::new($false))
        Move-Item -LiteralPath $tmpPath -Destination $cmakePath -Force
    } catch {
        Remove-Item -LiteralPath $tmpPath -Force -ErrorAction SilentlyContinue
        throw
    }
}

# A run's candidate never changes, so one imported before is used without
# downloading it again.
if ($RunId) {
    $imported = @(Get-ChildItem -LiteralPath (Join-Path $Directory $Release) -Directory -Filter "$Target-*" -ErrorAction SilentlyContinue |
        Where-Object { Test-Path -LiteralPath (Join-Path $_.FullName 'complete') })
    if ($imported.Count -eq 1) {
        Write-Host "Using the candidate imported from run $RunId"
        $cefPath = Join-Path $imported[0].FullName 'cef'
        Update-CefCMakeLists $cefPath
        if ($env:GITHUB_ENV) { Add-Content -LiteralPath $env:GITHUB_ENV -Value "CEF_PATH=$cefPath" }
        return $cefPath
    }
}
$work = Join-Path $Directory "download-$([guid]::NewGuid())"
New-Item -ItemType Directory -Path $work | Out-Null

function Get-ReleaseFile([string]$Name) {
    $path = Join-Path $work $Name
    if ($RunId) {
        $candidate = Join-Path $work 'candidate'
        if (-not (Test-Path -LiteralPath $candidate)) {
            Write-Host "Downloading candidate-$Target from run $RunId"
            & gh run download $RunId -R $config.repository -n "candidate-$Target" -D $candidate | Out-Host
            if ($LASTEXITCODE -ne 0) { throw "Cannot download candidate-$Target from run $RunId" }
        }
        # A candidate's manifest is the one for its own target.
        $file = if ($Name -ceq "manifest-$Target.json") { 'manifest.json' } else { $Name }
        Move-Item -LiteralPath (Join-Path $candidate $file) -Destination $path
    } elseif ($Source) {
        Copy-Item -LiteralPath (Join-Path $Source $Name) -Destination $path
    } else {
        $url = "https://github.com/$($config.repository)/releases/download/$Release/$([uri]::EscapeDataString($Name))"
        Invoke-WebRequest -Uri $url -OutFile $path -TimeoutSec 1800 -MaximumRetryCount 3 -RetryIntervalSec 10
    }
    return $path
}

function Get-Sha256([string]$Path) { (Get-FileHash -Algorithm SHA256 -LiteralPath $Path).Hash.ToLowerInvariant() }

function Assert-TarEntries([string]$Archive, [string]$Name, [string]$ExpectedRoot) {
    $entries = @(& tar -tf $Archive)
    if ($LASTEXITCODE -ne 0) { throw "Cannot list $Name" }
    if ($entries.Count -eq 0) { throw "Empty archive: $Name" }
    foreach ($entry in $entries) {
        $parts = $entry.Split('/')
        if ($parts[0] -cne $ExpectedRoot -or $parts -contains '..' -or $entry.Contains('\')) {
            throw "Unexpected path in ${Name}: $entry"
        }
    }
}

try {
    $sums = @{}
    foreach ($line in Get-Content -LiteralPath (Get-ReleaseFile 'SHA256SUMS')) {
        if ($line -cmatch '^([0-9a-f]{64})  (.+)$') { $sums[$Matches[2]] = $Matches[1] }
    }
    $manifestPath = Get-ReleaseFile "manifest-$Target.json"
    $manifest = Get-Content -Raw -LiteralPath $manifestPath | ConvertFrom-Json
    if ($RunId -and "$($manifest.platform)-$($manifest.architecture)" -cne $Target) {
        throw "The candidate of run $RunId is for $($manifest.platform)-$($manifest.architecture), not $Target"
    }
    if ($sums.ContainsKey("manifest-$Target.json") -and $sums["manifest-$Target.json"] -cne (Get-Sha256 $manifestPath)) {
        throw "manifest-$Target.json does not match SHA256SUMS"
    }
    # v156.0.31 publishes a cef-rs CEF_PATH package; later releases publish CEF's distribution.
    $exported = $manifest.package -and $manifest.package.name -clike '*.tar.gz'
    $file, $sha256 = if ($exported) { $manifest.package.name, $manifest.package.sha256 } else { $manifest.archive, $manifest.sha256 }
    if ($file -cnotmatch '^[A-Za-z0-9._+-]+$' -or $sha256 -cnotmatch '^[0-9a-f]{64}$') { throw "Invalid manifest-$Target.json" }
    if ($sums[$file] -cne $sha256) { throw "$file in manifest-$Target.json does not match SHA256SUMS" }

    $destination = Join-Path $Directory $Release "$Target-$($sha256.Substring(0, 16))"
    $cefPath = Join-Path $destination 'cef'
    $completeMarker = Join-Path $destination 'complete'
    if (Test-Path -LiteralPath $completeMarker) {
        Write-Host "Using cached $file from $Release"
        Update-CefCMakeLists $cefPath
    } else {
        Write-Host ($RunId ? "Importing $file from run $RunId" : "Downloading $file from $Release")
        $archive = Get-ReleaseFile $file
        if ((Get-Sha256 $archive) -cne $sha256) { throw "$file does not match its manifest" }
        $staging = Join-Path $work 'staging'
        New-Item -ItemType Directory -Path $staging | Out-Null
        if ($exported) {
            $root = $file.Substring(0, $file.Length - '.tar.gz'.Length)
            Assert-TarEntries $archive $file $root
            & tar -xzf $archive -C $staging | Out-Host
            if ($LASTEXITCODE -ne 0) { throw "Cannot extract $file" }
            Move-Item -LiteralPath (Join-Path $staging $root) -Destination (Join-Path $staging 'cef')
        } else {
            $distrib = if ($manifest.distrib_archive) { $manifest.distrib_archive } else { $file }
            if ($distrib -cnotmatch '^(cef_binary_[A-Za-z0-9._+-]+_minimal)\.tar\.(gz|bz2|xz)$') {
                throw "Invalid CEF distribution archive name in manifest-$Target.json: $distrib"
            }
            $root = $Matches[1]
            $archiveSha1 = (Get-FileHash -Algorithm SHA1 -LiteralPath $archive).Hash.ToLowerInvariant()
            Assert-TarEntries $archive $file $root
            $unpacked = Join-Path $work 'unpacked'
            New-Item -ItemType Directory -Path $unpacked | Out-Null
            Write-Host "Extracting $file"
            & tar -xf $archive -C $unpacked | Out-Host
            if ($LASTEXITCODE -ne 0) { throw "Cannot extract $file" }
            Remove-Item -LiteralPath $archive

            # Match download-cef::extract_target_archive and CefFile::write_archive_json
            # directly instead of recompressing to .tar.bz2 and running export-cef-dir.
            $extracted = Join-Path $unpacked $root
            $stagingCef = Join-Path $staging 'cef'
            Move-Item -LiteralPath (Join-Path $extracted 'Release') -Destination $stagingCef
            if ($Target -notlike 'macos-*') {
                $resources = Join-Path $extracted 'Resources'
                foreach ($item in Get-ChildItem -LiteralPath $resources -Force) {
                    Move-Item -LiteralPath $item.FullName -Destination (Join-Path $stagingCef $item.Name)
                }
            }
            foreach ($item in 'CMakeLists.txt', 'cmake', 'include', 'libcef_dll', 'CREDITS.html') {
                Move-Item -LiteralPath (Join-Path $extracted $item) -Destination (Join-Path $stagingCef $item)
            }
            $archiveJson = [ordered]@{
                type = 'minimal'
                name = "$root.tar.bz2"
                sha1 = $archiveSha1
            } | ConvertTo-Json
            Set-Content -LiteralPath (Join-Path $stagingCef 'archive.json') -Value $archiveJson -Encoding utf8NoBOM
            Remove-Item -LiteralPath $unpacked -Recurse -Force
        }
        Update-CefCMakeLists (Join-Path $staging 'cef')
        New-Item -ItemType Directory -Force -Path (Split-Path $destination) | Out-Null
        if (-not (Test-Path -LiteralPath $completeMarker)) {
            if (Test-Path -LiteralPath $destination) { Remove-Item -LiteralPath $destination -Recurse -Force }
            try {
                Move-Item -LiteralPath $staging -Destination $destination
                Copy-Item -LiteralPath $manifestPath -Destination (Join-Path $destination 'manifest.json')
                Set-Content -LiteralPath $completeMarker -Value "$sha256  $file"
            } catch {
                if (-not (Test-Path -LiteralPath $completeMarker)) { throw }
                Write-Host "Using concurrently cached $file from $Release"
                Update-CefCMakeLists $cefPath
            }
        }
    }
} finally {
    Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
}

if ($env:GITHUB_ENV) { Add-Content -LiteralPath $env:GITHUB_ENV -Value "CEF_PATH=$cefPath" }
$cefPath
