# Portable installer/updater for yak on Windows: downloads the prebuilt
# release binary from GitHub into ~\.local\bin (user-level, no admin needed),
# verifies its sha256 and updates the user PATH. Re-running it updates in
# place: it checks the latest GitHub release, prints the version move when
# the installed binary is behind, and leaves an equal version alone.
#
#   irm https://jiaoyuan.org/yak/install.ps1 | iex
#
# Environment overrides:
#   $env:YAK_VERSION = "v0.1.0"          pin a release tag (default: latest)
#   $env:YAK_REPO = "owner/repo"         install from a fork
#   $env:YAK_INSTALL_DIR = "C:\bin"      install directory (default: ~\.local\bin)
#   $env:YAK_FORCE = "1"                 reinstall even when the version is unchanged
#   $env:YAK_GH_PROXY = "1"              download via https://gh-proxy.com/ when
#                                        GitHub is slow or unreachable, or set any
#                                        prefix-style proxy URL ("0"/"false" = direct)
$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"

$Repo = if ($env:YAK_REPO) { $env:YAK_REPO } else { "imjiaoyuan/yak" }
$InstallDir = if ($env:YAK_INSTALL_DIR) { $env:YAK_INSTALL_DIR } else { "$env:USERPROFILE\.local\bin" }
$Force = $env:YAK_FORCE -eq "1"
$OldVer = $null

# Optional GitHub reverse proxy for hosts with unstable GitHub connectivity
# (e.g. mainland China). Prefix-style proxies take the full GitHub URL after
# them: "1" picks the default https://gh-proxy.com/, any other non-empty value
# is used as the prefix itself (scheme added, trailing / normalized).
$GhProxy = "$env:YAK_GH_PROXY"
if ($GhProxy -in @("1", "true", "yes")) { $GhProxy = "https://gh-proxy.com/" }
elseif ($GhProxy -notin @("", "0", "false")) {
    if ($GhProxy -notmatch '^[a-z][a-z0-9+.\-]*://') { $GhProxy = "https://$GhProxy" }
    $GhProxy = $GhProxy.TrimEnd("/") + "/"
} else { $GhProxy = "" }
function GhUrl([string]$Url) { "$GhProxy$Url" }

if ($env:PROCESSOR_ARCHITECTURE -ne "AMD64") {
    Write-Error "unsupported architecture $($env:PROCESSOR_ARCHITECTURE) (only x86_64 builds exist today)"
}
$Target = "x86_64-pc-windows-msvc"

if ($env:YAK_VERSION) {
    $Version = $env:YAK_VERSION
} else {
    $latest = Invoke-RestMethod (GhUrl "https://api.github.com/repos/$Repo/releases/latest")
    $Version = $latest.tag_name
    if (-not $Version) { Write-Error "could not resolve the latest release (set `$env:YAK_VERSION to pin)" }
}

$Archive = "yak-$Target.zip"
$Checksum = "yak-$Target.sha256"
$Base = GhUrl "https://github.com/$Repo/releases/download/$Version"

Write-Host "==> $Repo $Version ($Target)"
$tmp = New-Item -ItemType Directory -Force -Path (Join-Path $env:TEMP ([System.IO.Path]::GetRandomFileName()))
try {
    Write-Host "==> downloading $Base/$Archive"
    Invoke-WebRequest "$Base/$Archive" -OutFile "$tmp\$Archive"
    Invoke-WebRequest "$Base/$Checksum" -OutFile "$tmp\$Checksum"

    Write-Host "==> verifying sha256"
    $expected = (Get-Content "$tmp\$Checksum" -Raw).Trim() -split '\s+' | Select-Object -First 1
    $actual = (Get-FileHash "$tmp\$Archive" -Algorithm SHA256).Hash.ToLower()
    if ($expected -ne $actual) { Write-Error "checksum mismatch — try again" }

    Expand-Archive "$tmp\$Archive" -DestinationPath $tmp -Force
    # `--version` prints `yak, version X.Y.Z`; keep just the version so the
    # `updating old -> new` line is clean (a no-match returns the raw output).
    $NewVer = (& "$tmp\yak.exe" --version) -replace '^yak, version (.*)$', '$1'

    # update semantics: same version stays put unless YAK_FORCE=1
    if (Test-Path "$InstallDir\yak.exe") {
        try { $OldVer = (& "$InstallDir\yak.exe" --version) -replace '^yak, version (.*)$', '$1' } catch {}
        if ($OldVer -and $OldVer -eq $NewVer -and -not $Force) {
            Write-Host "==> already $NewVer at $InstallDir\yak.exe (up to date; YAK_FORCE=1 reinstalls)"
            return
        }
        if ($OldVer -and $OldVer -ne $NewVer) {
            Write-Host "==> updating $OldVer -> $NewVer"
        }
    }

    Write-Host "==> installing to $InstallDir"
    New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
    Move-Item -Force "$tmp\yak.exe" "$InstallDir\yak.exe"

    $userPath = [Environment]::GetEnvironmentVariable("Path", "User")
    if ($userPath -notlike "*$InstallDir*") {
        [Environment]::SetEnvironmentVariable("Path", "$userPath;$InstallDir", "User")
        Write-Host "==> added $InstallDir to the user PATH (restart your terminal to pick it up)"
    }
} finally {
    Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
}

& "$InstallDir\yak.exe" --version

# Warn only for these known breaking upgrade paths, not every version jump.
# Later release series need their own explicitly reviewed migration notice.
$BreakingPath = switch -Regex ("${OldVer}:${NewVer}") {
    '^0\.5\.[^:]+:0\.6\.' { '0.5.x -> 0.6.x'; break }
    '^0\.6\.[^:]+:0\.7\.' { '0.6.x -> 0.7.x'; break }
    '^0\.5\.[^:]+:0\.7\.' { '0.5.x -> 0.6.x -> 0.7.x'; break }
    default { $null }
}
if ($BreakingPath) {
    Write-Host ""
    Write-Host "WARNING: $BreakingPath is a major breaking upgrade."
    Write-Host "The binary update does not update plugins or migrate data. Back up your state."
    Write-Host "Restart yak, then paste:"
    Write-Host "Check my installed plugins and data for compatibility with this yak version. Preserve user data; propose updates and migrations, then wait for approval for each plugin or file change. Do not add optional plugins."
}
