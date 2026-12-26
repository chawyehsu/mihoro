#!/usr/bin/env pwsh
#Requires -Version 7.0

<#
.SYNOPSIS
    Build mihoro and package release artifacts.

.DESCRIPTION
    Builds mihoro with pixi for the requested platform and packages the
    resulting binaries into the release archives expected by the release
    workflow. This script is used by .github/workflows/build.yml but can be
    run locally on any supported platform.

    Extraction of the conda package produced by `pixi build` is delegated to
    `rattler-build package extract`; the binaries are then repacked from the
    staging tree.

    The build temporarily mutates `pixi.toml` (cargo profile override, macOS
    SDK path); the original manifest is always restored afterwards.

.PARAMETER Platform
    The build target to produce. One of: linux, linux-aarch64, macos, macos-cross,
    windows. Defaults to the platform matching the current host.

    `macos` builds the macOS target natively on a macOS host (for local use);
    `macos-cross` cross-builds it from a Linux host (used by CI, which is faster
    than spinning up macOS runners).

.PARAMETER BuildType
    The artifact type: "release" or "nightly". Nightly builds use the "ci"
    cargo profile. Defaults to "release".

.PARAMETER OutputDir
    Directory the final packaged artifacts are written to. Defaults to "out".
    Intermediate files (conda packages, staging trees) are written to
    ".pixi/output" instead.
#>
[CmdletBinding()]
param(
    [ValidateSet('linux', 'linux-aarch64', 'macos', 'macos-cross', 'windows')]
    [string] $Platform,

    [ValidateSet('release', 'nightly')]
    [string] $BuildType = 'release',

    [string] $OutputDir = 'out'
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

# The script reads/mutates pixi.toml relative to the repo root, and
# [System.IO.Path]::GetFullPath does not track PowerShell's location, so
# anchor to the script directory and resolve the output dir once.
Set-Location -LiteralPath $PSScriptRoot
$OutputDir = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutputDir)
# Intermediate build outputs (conda packages, staging trees) live under .pixi
# so that $OutputDir contains only uploadable release artifacts.
$PackageDir = Join-Path $PSScriptRoot '.pixi/output'

# Point kache's store and runtime directory at its per-user cache directory
# and keep CARGO_HOME on the host. The pixi-build sandbox receives these
# through `[package.build] secrets`.
. (Join-Path $PSScriptRoot 'scripts/env.ps1')

function Invoke-Checked {
    param(
        [Parameter(Mandatory)][string] $Command,
        [string[]] $Arguments = @()
    )

    & $Command @Arguments
    if ($LASTEXITCODE -ne 0) {
        throw "Command failed with exit code ${LASTEXITCODE}: $Command $($Arguments -join ' ')"
    }
}

function Invoke-Pixi {
    param([string[]] $Arguments = @())

    Invoke-Checked -Command 'pixi' -Arguments $Arguments
}

function Invoke-RattlerBuild {
    param([string[]] $Arguments = @())

    Invoke-Pixi -Arguments (@('run', '-e', 'build', 'rattler-build') + $Arguments)
}

function Get-DefaultPlatform {
    if ($IsWindows) { return 'windows' }
    if ($IsMacOS) { return 'macos' }
    if ($IsLinux -and [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture -eq 'Arm64') {
        return 'linux-aarch64'
    }
    if ($IsLinux) { return 'linux' }
    throw 'Unsupported host platform.'
}

function Get-TargetPlatform {
    # The conda target platform of the build.
    param([Parameter(Mandatory)][string] $PlatformValue)

    switch ($PlatformValue) {
        'linux' { return 'linux-64' }
        'linux-aarch64' { return 'linux-aarch64' }
        'macos' { return 'osx-arm64' }
        'windows' { return 'win-64' }
    }
}

function Get-TargetTriple {
    # The Rust target triple, used to name the release archives.
    param([Parameter(Mandatory)][string] $PlatformValue)

    switch ($PlatformValue) {
        'linux' { return 'x86_64-unknown-linux-gnu' }
        'linux-aarch64' { return 'aarch64-unknown-linux-gnu' }
        'macos' { return 'aarch64-apple-darwin' }
        'windows' { return 'x86_64-pc-windows-msvc' }
    }
}

function Update-PixiManifest {
    param(
        [Parameter(Mandatory)][scriptblock] $Transform
    )

    $content = Get-Content -Path 'pixi.toml' -Raw
    Set-Content -Path 'pixi.toml' -Value (& $Transform $content) -NoNewline
}

function Set-CargoProfile {
    # The default profile is "release", which is what pixi.toml already
    # specifies. Non-release builds swap it for the "ci" profile.
    if ($BuildType -eq 'release') {
        return
    }

    Update-PixiManifest { param($content) $content -replace '"--profile", "release"', '"--profile", "ci"' }
}

function Set-MacOSSDKPath {
    param([Parameter(Mandatory)][string] $SdkRoot)

    Update-PixiManifest { param($content) $content.Replace('__MACOS_SDK_ROOT__', $SdkRoot) }
}

function Set-WindowsDaemonBin {
    # The mihorod daemon binary is only meaningful on Windows: enable the
    # `daemon_bin` cargo feature for Windows package builds. Mutates pixi.toml
    # the same way Set-CargoProfile does; the manifest is restored by the
    # caller. Must run *before* Set-CargoProfile: the pattern this anchors on
    # is rewritten by the nightly profile override.
    if ($Platform -ne 'windows') {
        return
    }

    Update-PixiManifest {
        param($content)
        $content -replace '"--profile", "release"', '"--profile", "release", "--features", "daemon_bin"'
    }
}

function Install-NativeMacOSSDK {
    # Native builds use the SDK bundled with the host Xcode toolchain.
    if (-not $IsMacOS) {
        throw "The 'macos' platform requires a macOS host; use 'macos-cross' to cross-build from Linux."
    }

    $sdkRoot = @(& xcrun --show-sdk-path 2>$null) | Select-Object -First 1
    if ($LASTEXITCODE -ne 0 -or -not $sdkRoot) {
        throw 'Unable to determine the macOS SDK path via xcrun.'
    }

    Set-MacOSSDKPath -SdkRoot $sdkRoot.Trim()
}

function Install-MacOSSDK {
    # Cross-compiling from Linux: conda-forge cannot ship the macOS SDK, so fetch
    # it explicitly. Keep in sync with c_stdlib_version in pixi.toml.
    $sdkVersion = '11.0'
    $sdkDir = Join-Path $PSScriptRoot '.pixi/macos-sdk'
    $archive = Join-Path $sdkDir "MacOSX${sdkVersion}.sdk.tar.xz"

    New-Item -ItemType Directory -Path $sdkDir -Force | Out-Null
    Invoke-Checked -Command 'curl' -Arguments @(
        '-fsSL', '--retry', '3', '--retry-delay', '5', '-o', $archive,
        "https://github.com/phracker/MacOSX-SDKs/releases/download/11.3/MacOSX${sdkVersion}.sdk.tar.xz"
    )

    $expected = 'd3feee3ef9c6016b526e1901013f264467bb927865a03422a9cb925991cc9783'
    $actual = (Get-FileHash -Path $archive -Algorithm SHA256).Hash.ToLower()
    if ($actual -ne $expected) {
        throw "SHA256 mismatch for macOS SDK: expected $expected, got $actual"
    }

    Invoke-Checked -Command 'tar' -Arguments @('-xf', $archive, '-C', $sdkDir)
    Remove-Item -Path $archive -Force

    $sdkRoot = Join-Path $sdkDir "MacOSX${sdkVersion}.sdk"
    Set-MacOSSDKPath -SdkRoot $sdkRoot
}

function Build-CondaPackage {
    param([Parameter(Mandatory)][string] $TargetPlatform)

    if ($Platform -eq 'macos-cross') {
        Invoke-Pixi -Arguments @('run', '-e', 'build', 'package', '--build-platform', 'linux-64', '--target-platform', $TargetPlatform)
    }
    else {
        Invoke-Pixi -Arguments @('run', '-e', 'build', 'package', '--target-platform', $TargetPlatform)
    }

    $package = Get-ChildItem -Path . -Filter 'mihoro*.conda' -File | Select-Object -First 1
    if (-not $package) {
        throw "No conda package produced for $TargetPlatform."
    }

    # Normalize the package name so callers get a predictable path.
    $dest = Join-Path $PackageDir "mihoro-$TargetPlatform.conda"
    Move-Item -Path $package.FullName -Destination $dest -Force
    return $dest
}

function Expand-CondaPackage {
    param(
        [Parameter(Mandatory)][string] $PackageFile,
        [Parameter(Mandatory)][string] $Destination
    )

    if (Test-Path -Path $Destination) {
        Remove-Item -Path $Destination -Recurse -Force
    }
    Invoke-RattlerBuild -Arguments @('package', 'extract', $PackageFile, '--dest', $Destination)
}

function Invoke-LinuxStrip {
    # Only the Linux targets need an explicit strip; the other platforms are
    # handled by the cargo profile itself.
    param([Parameter(Mandatory)][string] $BinDir)

    if ($Platform -ne 'linux' -and $Platform -ne 'linux-aarch64') {
        return
    }

    Invoke-Checked -Command 'strip' -Arguments @(
        (Join-Path $BinDir 'mihoro')
    )
}

function Write-LinuxAbiReport {
    param([Parameter(Mandatory)][string] $Path)

    # Only the Linux targets produce ELF binaries.
    if ($Platform -ne 'linux' -and $Platform -ne 'linux-aarch64') {
        return
    }

    & ldd -v $Path

    $glibc = & objdump -T $Path | Select-String 'GLIBC' |
    ForEach-Object { if ($_.Line -match 'GLIBC_([.0-9]+)') { $Matches[1] } } |
    Sort-Object -Unique
    Write-Host ($glibc -join "`n")
}

function New-UnixArchive {
    param(
        [Parameter(Mandatory)][string] $PackageFile,
        [Parameter(Mandatory)][string] $Target
    )

    $artifactName = "mihoro-$Target.tar.gz"
    $staging = Join-Path $PackageDir "staging-$Target"
    Expand-CondaPackage -PackageFile $PackageFile -Destination $staging

    $binDir = Join-Path $staging 'bin'
    Invoke-LinuxStrip -BinDir $binDir

    $archive = Join-Path $OutputDir $artifactName
    Invoke-Checked -Command 'tar' -Arguments @(
        '-czf', $archive,
        '-C', $binDir, 'mihoro',
        '-C', $PSScriptRoot, 'LICENSE', 'README.md'
    )

    Write-LinuxAbiReport -Path (Join-Path $binDir 'mihoro')
    Remove-Item -Path $staging -Recurse -Force
    return $artifactName
}

function New-WindowsArchive {
    param(
        [Parameter(Mandatory)][string] $PackageFile,
        [Parameter(Mandatory)][string] $Target
    )

    $artifactName = "mihoro-$Target.zip"
    $staging = Join-Path $PackageDir "staging-$Target"
    Expand-CondaPackage -PackageFile $PackageFile -Destination $staging

    $binDir = Join-Path $staging 'bin'
    $mihorodBin = Join-Path $binDir 'mihorod.exe'
    $archivePaths = @(
        (Join-Path $binDir 'mihoro.exe'),
        (Join-Path $PSScriptRoot 'LICENSE'),
        (Join-Path $PSScriptRoot 'README.md')
    )
    # Windows archives always ship the daemon; a missing mihorod.exe means the
    # daemon_bin feature did not make it into the package. Fail loudly instead
    # of silently packaging an archive whose `init` cannot register the daemon.
    if (-not (Test-Path -LiteralPath $mihorodBin)) {
        throw "mihorod.exe not found in the staged package; the daemon_bin feature did not build"
    }
    $archivePaths += $mihorodBin
    $archive = Join-Path $OutputDir $artifactName
    Compress-Archive -Force -DestinationPath $archive -Path $archivePaths

    Remove-Item -Path $staging -Recurse -Force
    return $artifactName
}

function Get-WindowsBuildDirectory {
    param([Parameter(Mandatory)][string] $RepoRoot)

    # The short-path junction works around MAX_PATH limits on GitHub Actions
    # Windows runners. Only use it in CI: local checkouts build in place, so a
    # stale C:\w from another checkout can never be picked up.
    if ($env:GITHUB_ACTIONS -ne 'true') {
        return $RepoRoot
    }

    $junction = 'C:\w'
    $repoRoot = (Get-Item -LiteralPath $RepoRoot).FullName.TrimEnd('\', '/')

    if (Test-Path -LiteralPath $junction) {
        $item = Get-Item -LiteralPath $junction -Force
        $targetProp = $item.PSObject.Properties['Target']
        $target = if ($targetProp) { @($targetProp.Value) | Select-Object -First 1 } else { $item.LinkTarget }
        if (-not $target) {
            throw "The path '$junction' already exists but is not a junction to '$repoRoot'. Remove it and retry."
        }
        $target = [System.IO.Path]::GetFullPath($target).TrimEnd('\', '/')
        if ($target -ine $repoRoot) {
            throw "The existing junction '$junction' points to '$target', not '$repoRoot'. Remove it and retry."
        }
    } else {
        New-Item -ItemType Junction -Path $junction -Target $repoRoot | Out-Null
    }

    return $junction
}

# --------------------------------------------------------------------------
# Main
# --------------------------------------------------------------------------

$Platform = if ($Platform) { $Platform } else { Get-DefaultPlatform }

New-Item -ItemType Directory -Path $OutputDir -Force | Out-Null
New-Item -ItemType Directory -Path $PackageDir -Force | Out-Null

# The build mutates pixi.toml (cargo profile override, macOS SDK path); always
# restore the original manifest, even on failure, so local runs leave no diff.
$manifest = Get-Content -Path 'pixi.toml' -Raw
try {
    # Order matters: Set-WindowsDaemonBin anchors on `"--profile", "release"`,
    # which Set-CargoProfile rewrites to `"--profile", "ci"` for nightly builds.
    Set-WindowsDaemonBin
    Set-CargoProfile

    switch ($Platform) {
        'linux' {
            $package = Build-CondaPackage -TargetPlatform 'linux-64'
            New-UnixArchive -PackageFile $package -Target 'x86_64-unknown-linux-gnu' | Out-Null
        }
        'linux-aarch64' {
            $package = Build-CondaPackage -TargetPlatform 'linux-aarch64'
            New-UnixArchive -PackageFile $package -Target 'aarch64-unknown-linux-gnu' | Out-Null
        }
        'macos' {
            Install-NativeMacOSSDK

            $package = Build-CondaPackage -TargetPlatform 'osx-arm64'
            New-UnixArchive -PackageFile $package -Target 'aarch64-apple-darwin' | Out-Null
        }
        'macos-cross' {
            Install-MacOSSDK

            $package = Build-CondaPackage -TargetPlatform 'osx-arm64'
            New-UnixArchive -PackageFile $package -Target 'aarch64-apple-darwin' | Out-Null
        }
        'windows' {
            $workingDir = Get-WindowsBuildDirectory -RepoRoot $PWD.Path
            Push-Location -LiteralPath $workingDir
            try {
                $package = Build-CondaPackage -TargetPlatform 'win-64'
                New-WindowsArchive -PackageFile $package -Target 'x86_64-pc-windows-msvc' | Out-Null
            } finally {
                Pop-Location
            }
        }
    }
} finally {
    Set-Content -Path 'pixi.toml' -Value $manifest -NoNewline
}

Write-Host "Build and packaging completed for $Platform ($BuildType)."
