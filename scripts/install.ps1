param(
    [String]$Version = "",
    [Boolean]$Proxy = $False,
    [String]$InstallDir = "",
    [String]$ProxyUrl = ""
)

$ErrorActionPreference = "Stop"

function Assert-TdlnRelease([string]$Tag) {
    if ($Tag -match '^v?0\.1\.0(-rc\.[12])?$') {
        Write-Host "$Tag ships the legacy tdl binary. tdln starts at v0.1.1." -ForegroundColor Red
        Write-Host "Download tdl separately and set TDL_DATA_DIR to an isolated directory before running it." -ForegroundColor Red
        exit 1
    }
}
Assert-TdlnRelease $Version

# Enable TLS 1.2 for Windows PowerShell 5.1 (desktop CLR)
if ($PSVersionTable.PSVersion.Major -lt 6) {
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
}

$Owner = "beautifulrem"
$Repo = "tdl-next"
$BinName = "tdln"
$ChecksumFile = "tdln_checksums.txt"
$DefaultProxy = "https://mirror.ghproxy.com/"
$DownloadBaseUrl = if ($env:TDLN_DOWNLOAD_BASE_URL) { $env:TDLN_DOWNLOAD_BASE_URL.TrimEnd('/') } else { "https://github.com" }
$ApiBaseUrl = if ($env:TDLN_API_BASE_URL) { $env:TDLN_API_BASE_URL.TrimEnd('/') } else { "https://api.github.com" }

$Principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
$IsAdmin = $Principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)

# Resolve proxy prefix
$ProxyPrefix = ""
if ($ProxyUrl) {
    $ProxyPrefix = $ProxyUrl
} elseif ($Proxy) {
    if ($env:TDLN_GITHUB_PROXY) {
        $ProxyPrefix = $env:TDLN_GITHUB_PROXY
    } else {
        $ProxyPrefix = $DefaultProxy
    }
} elseif ($env:TDLN_GITHUB_PROXY) {
    $ProxyPrefix = $env:TDLN_GITHUB_PROXY
}
if ($ProxyPrefix -and -not $ProxyPrefix.EndsWith("/")) {
    $ProxyPrefix = "$ProxyPrefix/"
}
if ($ProxyPrefix) {
    Write-Host "Using $ProxyPrefix for archive and checksum downloads" -ForegroundColor Blue
}

# Resolve target install directory without forcing Administrator
$Location = if ($InstallDir) {
    $InstallDir
} elseif ($env:TDLN_INSTALL_DIR) {
    $env:TDLN_INSTALL_DIR
} elseif ($IsAdmin) {
    Join-Path $Env:ProgramFiles $BinName
} else {
    Join-Path $Env:LOCALAPPDATA "Programs\$BinName"
}

if (-not (Test-Path -LiteralPath $Location)) {
    New-Item -ItemType Directory -Path $Location -Force | Out-Null
}
$Location = (Resolve-Path -LiteralPath $Location).ProviderPath
$TargetBin = Join-Path $Location "$BinName.exe"
if (Test-Path -LiteralPath $TargetBin -PathType Container) {
    Write-Host "Installation target '$TargetBin' is a directory." -ForegroundColor Red
    exit 1
}

# Verify writability
$ProbeFile = Join-Path $Location (".tdln-write-probe-" + [Guid]::NewGuid().ToString("N"))
try {
    [IO.File]::WriteAllText($ProbeFile, "probe")
    Remove-Item -LiteralPath $ProbeFile -Force
} catch {
    Write-Host "Target directory '$Location' is not writable: $($_.Exception.Message)" -ForegroundColor Red
    Write-Host "Pass -InstallDir <PATH> to install into a user-writable directory." -ForegroundColor Red
    exit 1
}

# Map architecture matching crates/tdl-engine/src/services/update (prefer native OS arch under WoW64)
$RawArch = if ($env:PROCESSOR_ARCHITEW6432) { $env:PROCESSOR_ARCHITEW6432 } else { $env:PROCESSOR_ARCHITECTURE }
$Arch = ""
switch ($RawArch) {
    "AMD64" { $Arch = "64bit" }
    default {
        Write-Host "Unsupported system architecture: $RawArch" -ForegroundColor Red
        exit 1
    }
}

$ApiHeaders = @{
    "User-Agent" = "tdl-next-installer"
    "Accept"     = "application/vnd.github+json"
}

if (-not $Version) {
    $ReleaseUri = "$ApiBaseUrl/repos/$Owner/$Repo/releases/latest"
    try {
        $ReleaseInfo = Invoke-RestMethod -Uri $ReleaseUri -Headers $ApiHeaders
        $Version = $ReleaseInfo.tag_name
    } catch {
        $StatusCode = $null
        if ($_.Exception.Response) {
            $StatusCode = [int]$_.Exception.Response.StatusCode
        }
        if ($StatusCode -ne 404) {
            throw
        }
        # /releases/latest skips pre-releases and 404s until a stable release exists.
        # Fall back to the newest published release; anonymous API calls never list drafts.
        Write-Host "No stable release found; falling back to the newest pre-release." -ForegroundColor Yellow
        $ListUri = "$ApiBaseUrl/repos/$Owner/$Repo/releases?per_page=1"
        $ReleaseList = @(Invoke-RestMethod -Uri $ListUri -Headers $ApiHeaders)
        if ($ReleaseList.Count -gt 0) {
            $Version = $ReleaseList[0].tag_name
        }
    }
}
if (-not $Version) {
    Write-Host "Failed to resolve target release version from $Owner/$Repo." -ForegroundColor Red
    exit 1
}
if ($Version -match '[/\\\s]' -or $Version.Contains('..')) {
    Write-Host "Invalid release version tag: '$Version'." -ForegroundColor Red
    exit 1
}
Assert-TdlnRelease $Version
Write-Host "Target version: $Version" -ForegroundColor Blue

$ArchiveName = "${BinName}_Windows_${Arch}.zip"
$ArchiveUrl = "${ProxyPrefix}${DownloadBaseUrl}/${Owner}/${Repo}/releases/download/${Version}/${ArchiveName}"
$ChecksumUrl = "${ProxyPrefix}${DownloadBaseUrl}/${Owner}/${Repo}/releases/download/${Version}/${ChecksumFile}"

$TempDir = Join-Path ([System.IO.Path]::GetTempPath()) ("tdln-install-" + [Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $TempDir -Force | Out-Null
$StageBin = $null

try {
    $ChecksumPath = Join-Path $TempDir $ChecksumFile
    $ArchivePath = Join-Path $TempDir $ArchiveName
    $ExtractDir = Join-Path $TempDir "extract"

    Write-Host "Downloading $ChecksumFile from $ChecksumUrl" -ForegroundColor Blue
    Invoke-WebRequest -UseBasicParsing -Uri $ChecksumUrl -OutFile $ChecksumPath
    if (-not (Test-Path -LiteralPath $ChecksumPath)) {
        Write-Host "Download of $ChecksumFile failed." -ForegroundColor Red
        exit 1
    }

    $ExpectedSha256 = $null
    $ChecksumLines = @(Get-Content -LiteralPath $ChecksumPath | Where-Object { $null -ne $_ })
    foreach ($Line in $ChecksumLines) {
        $Trimmed = $Line.Trim()
        if (-not $Trimmed -or $Trimmed.StartsWith("#")) {
            continue
        }
        if ($Trimmed -match '^([0-9a-fA-F]{64})\s+\*?(.+)$') {
            $CandidateDigest = $Matches[1].ToLowerInvariant()
            $CandidateName = $Matches[2].Trim()
            if ($CandidateName.StartsWith("./")) {
                $CandidateName = $CandidateName.Substring(2)
            }
            if ($CandidateName -eq $ArchiveName) {
                $ExpectedSha256 = $CandidateDigest
                break
            }
        }
    }

    if (-not $ExpectedSha256) {
        Write-Host "Checksum entry for '$ArchiveName' missing or invalid in $ChecksumFile." -ForegroundColor Red
        exit 1
    }

    Write-Host "Downloading $ArchiveName from $ArchiveUrl" -ForegroundColor Blue
    Invoke-WebRequest -UseBasicParsing -Uri $ArchiveUrl -OutFile $ArchivePath
    if (-not (Test-Path -LiteralPath $ArchivePath)) {
        Write-Host "Download of $ArchiveName failed." -ForegroundColor Red
        exit 1
    }

    $ActualSha256 = (Get-FileHash -LiteralPath $ArchivePath -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($ActualSha256 -ne $ExpectedSha256) {
        Write-Host "SHA-256 verification failed for $ArchiveName!" -ForegroundColor Red
        Write-Host "  expected: $ExpectedSha256" -ForegroundColor Red
        Write-Host "  actual:   $ActualSha256" -ForegroundColor Red
        exit 1
    }
    Write-Host "SHA-256 verified ($ActualSha256)" -ForegroundColor Green

    New-Item -ItemType Directory -Path $ExtractDir -Force | Out-Null
    Expand-Archive -LiteralPath $ArchivePath -DestinationPath $ExtractDir -Force

    $ExtractedBin = Join-Path $ExtractDir "$BinName.exe"
    if (-not (Test-Path -LiteralPath $ExtractedBin -PathType Leaf)) {
        Write-Host "Expected binary '$BinName.exe' not found at archive root." -ForegroundColor Red
        exit 1
    }

    $StageBin = Join-Path $Location (".$BinName.install." + [Guid]::NewGuid().ToString("N") + ".tmp")
    Copy-Item -LiteralPath $ExtractedBin -Destination $StageBin -Force
    Move-Item -LiteralPath $StageBin -Destination $TargetBin -Force
    $StageBin = $null

    # Update User PATH unless installing to machine-wide ProgramFiles as Admin
    $NormalizedLocation = $Location.TrimEnd('\')
    $NormalizedProgramFiles = if ($Env:ProgramFiles) { $Env:ProgramFiles.TrimEnd('\') } else { "" }
    $UnderProgramFiles = $NormalizedProgramFiles -and (
        $NormalizedLocation.Equals($NormalizedProgramFiles, [StringComparison]::OrdinalIgnoreCase) -or
        $NormalizedLocation.StartsWith("$NormalizedProgramFiles\", [StringComparison]::OrdinalIgnoreCase)
    )
    $PathTarget = if ($IsAdmin -and $UnderProgramFiles) {
        [EnvironmentVariableTarget]::Machine
    } else {
        [EnvironmentVariableTarget]::User
    }

    $RegRoot = if ($PathTarget -eq [EnvironmentVariableTarget]::Machine) {
        [Microsoft.Win32.Registry]::LocalMachine
    } else {
        [Microsoft.Win32.Registry]::CurrentUser
    }
    $RegSubKeyPath = if ($PathTarget -eq [EnvironmentVariableTarget]::Machine) {
        "SYSTEM\CurrentControlSet\Control\Session Manager\Environment"
    } else {
        "Environment"
    }

    $RegKey = $RegRoot.OpenSubKey($RegSubKeyPath, $true)
    try {
        $CurrentPath = if ($RegKey) {
            [string]$RegKey.GetValue("Path", "", [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
        } else {
            [Environment]::GetEnvironmentVariable("Path", $PathTarget)
        }
        $Entries = @()
        if ($CurrentPath) {
            $Entries = @($CurrentPath -split ';' | Where-Object { $_ -ne '' })
        }
        $AlreadyPresent = $false
        foreach ($Entry in $Entries) {
            if ($Entry.TrimEnd('\').Equals($NormalizedLocation, [StringComparison]::OrdinalIgnoreCase)) {
                $AlreadyPresent = $true
                break
            }
        }
        if (-not $AlreadyPresent) {
            Write-Host "Adding $Location to $PathTarget PATH..." -ForegroundColor Blue
            $NewPath = ($Entries + $Location) -join ';'
            if ($RegKey) {
                $ValueKind = try { $RegKey.GetValueKind("Path") } catch { [Microsoft.Win32.RegistryValueKind]::ExpandString }
                if ($ValueKind -ne [Microsoft.Win32.RegistryValueKind]::String -and $ValueKind -ne [Microsoft.Win32.RegistryValueKind]::ExpandString) {
                    $ValueKind = [Microsoft.Win32.RegistryValueKind]::ExpandString
                }
                $RegKey.SetValue("Path", $NewPath, $ValueKind)
                try {
                    if (-not ('TdlnInstall.NativeMethods' -as [type])) {
                        Add-Type -Namespace 'TdlnInstall' -Name 'NativeMethods' -MemberDefinition @'
[DllImport("user32.dll", SetLastError = true, CharSet = CharSet.Auto)]
public static extern IntPtr SendMessageTimeout(
    IntPtr hWnd, uint Msg, UIntPtr wParam, string lParam,
    uint fuFlags, uint uTimeout, out UIntPtr lpdwResult);
'@
                    }
                    $BroadcastResult = [UIntPtr]::Zero
                    [void][TdlnInstall.NativeMethods]::SendMessageTimeout(
                        [IntPtr]0xffff, 0x001A, [UIntPtr]::Zero, 'Environment', 0x0002, 5000, [ref]$BroadcastResult
                    )
                } catch {
                    # Best-effort broadcast; ignore under ConstrainedLanguage or restricted hosts.
                }
            } else {
                [Environment]::SetEnvironmentVariable("Path", $NewPath, $PathTarget)
            }
            $env:Path = "$env:Path;$Location"
            Write-Host "Note: Restart your terminal for PATH changes to take effect in new sessions." -ForegroundColor Yellow
        }
    } finally {
        if ($RegKey) {
            $RegKey.Dispose()
        }
    }

    Write-Host "$BinName installed successfully! Location: $TargetBin" -ForegroundColor Green
    Write-Host "Run '$BinName --help' to get started" -ForegroundColor Green
    Write-Host "Documentation: https://github.com/beautifulrem/tdl-next" -ForegroundColor Green
} finally {
    if ($StageBin -and (Test-Path -LiteralPath $StageBin)) {
        Remove-Item -LiteralPath $StageBin -Force -ErrorAction SilentlyContinue
    }
    if (Test-Path -LiteralPath $TempDir) {
        Remove-Item -LiteralPath $TempDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}
