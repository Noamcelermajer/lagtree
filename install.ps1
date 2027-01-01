# Installs a released lagtree binary for the current user on Windows (x64).
# Needs no administrator rights. Works in Windows PowerShell 5.1 and PowerShell 7.
#
#   irm https://raw.githubusercontent.com/Noamcelermajer/lagtree/main/install.ps1 | iex
#
# Environment variables:
#   LAGTREE_VERSION         version to install, e.g. 0.1.0 (default: the latest release)
#   LAGTREE_INSTALL_DIR     where to put lagtree.exe
#                           (default: %LOCALAPPDATA%\Programs\lagtree)
#   LAGTREE_NO_MODIFY_PATH  set to 1 to leave the user PATH alone
#   LAGTREE_BASE_URL        where to download from, for mirrors and tests
#                           (default: https://github.com/Noamcelermajer/lagtree/releases)

# One script block around everything: an incomplete download of this script is a syntax
# error and runs nothing, and no functions are left behind in the user's session.
& {
    $ErrorActionPreference = 'Stop'
    # The progress bar makes downloads in Windows PowerShell many times slower.
    $ProgressPreference = 'SilentlyContinue'

    $repoUrl = 'https://github.com/Noamcelermajer/lagtree'
    $target = 'x86_64-pc-windows-msvc'

    function Assert-SupportedSystem {
        if ([Environment]::OSVersion.Platform -ne 'Win32NT') {
            throw 'install.ps1 is for Windows. On Linux and macOS use install.sh.'
        }
        # A 32-bit PowerShell sees the real architecture in PROCESSOR_ARCHITEW6432.
        $architecture = $env:PROCESSOR_ARCHITEW6432
        if (-not $architecture) { $architecture = $env:PROCESSOR_ARCHITECTURE }
        if ($architecture -eq 'ARM64') {
            Write-Host 'There is no ARM64 build yet. This installs the x64 build, which Windows 11 runs in emulation.'
        } elseif ($architecture -ne 'AMD64') {
            throw "There is no prebuilt binary for Windows on $architecture. With Rust installed you can build it yourself: cargo install --locked --git $repoUrl"
        }
    }

    function Save-Url([string]$Url, [string]$Path) {
        try {
            Invoke-WebRequest -UseBasicParsing -Uri $Url -OutFile $Path
        } catch {
            throw "Could not download ${Url}: $($_.Exception.Message)"
        }
    }

    # The checksum and file name of our archive. The name also tells the version.
    function Find-Archive([string]$ChecksumFile) {
        foreach ($line in Get-Content -LiteralPath $ChecksumFile) {
            if ($line -match "^([0-9a-f]{64}) [ *](lagtree-(v[0-9A-Za-z.+-]+)-$target\.zip)$") {
                return @{ Hash = $Matches[1]; Name = $Matches[2]; Tag = $Matches[3] }
            }
        }
        throw "The release has no archive for $target."
    }

    # Downloads and verifies the release, returns the path of the unpacked lagtree.exe.
    function Get-Release([string]$Directory) {
        $baseUrl = if ($env:LAGTREE_BASE_URL) { $env:LAGTREE_BASE_URL.TrimEnd('/') } else { "$repoUrl/releases" }
        $checksumUrl = if ($env:LAGTREE_VERSION) {
            "$baseUrl/download/v$($env:LAGTREE_VERSION -replace '^v', '')/SHA256SUMS.txt"
        } else {
            "$baseUrl/latest/download/SHA256SUMS.txt"
        }
        $checksums = Join-Path $Directory 'SHA256SUMS.txt'
        Save-Url $checksumUrl $checksums
        $archive = Find-Archive $checksums

        Write-Host "Downloading lagtree $($archive.Tag) for $target"
        $zip = Join-Path $Directory $archive.Name
        Save-Url "$baseUrl/download/$($archive.Tag)/$($archive.Name)" $zip
        $hash = (Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash
        if ($hash -ne $archive.Hash) {
            throw "The checksum of $($archive.Name) is wrong, nothing was installed. Expected $($archive.Hash), got $($hash.ToLowerInvariant())."
        }
        Expand-Archive -LiteralPath $zip -DestinationPath $Directory
        Join-Path (Join-Path $Directory ($archive.Name -replace '\.zip$', '')) 'lagtree.exe'
    }

    function Test-PathEntry([string]$PathValue, [string]$Directory) {
        foreach ($entry in $PathValue -split ';') {
            $entry = [Environment]::ExpandEnvironmentVariables($entry).Trim(' "').TrimEnd('\')
            if ($entry -eq $Directory.TrimEnd('\')) { return $true }
        }
        return $false
    }

    # Works on the registry value itself. [Environment]::SetEnvironmentVariable would store
    # entries such as %USERPROFILE%\bin expanded, and setx cuts PATH after 1024 characters.
    function Add-UserPathEntry([Microsoft.Win32.RegistryKey]$Environment, [string]$Directory) {
        $current = $Environment.GetValue('Path', '', 'DoNotExpandEnvironmentNames')
        if (Test-PathEntry $current $Directory) { return $false }

        $kind = [Microsoft.Win32.RegistryValueKind]::ExpandString
        if ($current) { $kind = $Environment.GetValueKind('Path') }
        Write-Host "Adding $Directory to your user PATH. Set LAGTREE_NO_MODIFY_PATH=1 to prevent this."
        $updated = if ($current) { $current.TrimEnd(';') + ';' + $Directory } else { $Directory }
        $Environment.SetValue('Path', $updated, $kind)
        return $true
    }

    function Update-UserPath([string]$Directory) {
        $environment = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Environment')
        try {
            $changed = Add-UserPathEntry $environment $Directory
        } finally {
            $environment.Dispose()
        }
        if ($changed) {
            # Removing a variable that does not exist changes nothing, but it makes Windows
            # announce the new environment, so that new terminals see the new PATH.
            [Environment]::SetEnvironmentVariable("lagtree-$([guid]::NewGuid())", [NullString]::Value, 'User')
        }
        if (-not (Test-PathEntry $env:Path $Directory)) {
            $env:Path = $env:Path.TrimEnd(';') + ';' + $Directory
            Write-Host 'Terminals that are already open need a restart to find lagtree.'
        }
    }

    function Install-Lagtree {
        Assert-SupportedSystem
        $installDir = if ($env:LAGTREE_INSTALL_DIR) { $env:LAGTREE_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA 'Programs\lagtree' }
        $installDir = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($installDir)
        $temp = Join-Path ([IO.Path]::GetTempPath()) "lagtree-install-$([guid]::NewGuid())"
        [void][IO.Directory]::CreateDirectory($temp)
        $protocols = [Net.ServicePointManager]::SecurityProtocol
        try {
            # Windows PowerShell on older systems does not offer TLS 1.2 by itself.
            [Net.ServicePointManager]::SecurityProtocol = $protocols -bor [Net.SecurityProtocolType]::Tls12
            $binary = Get-Release $temp
            [void](& $binary --version)
            if ($LASTEXITCODE -ne 0) {
                throw "The downloaded lagtree.exe does not run on this system (exit code $LASTEXITCODE), nothing was installed."
            }
            [void][IO.Directory]::CreateDirectory($installDir)
            $destination = Join-Path $installDir 'lagtree.exe'
            try {
                Copy-Item -LiteralPath $binary -Destination $destination -Force
            } catch {
                throw "Could not write $destination. If lagtree is running, stop it and try again. $($_.Exception.Message)"
            }
            Write-Host "Installed $destination"
        } finally {
            [Net.ServicePointManager]::SecurityProtocol = $protocols
            Remove-Item -LiteralPath $temp -Recurse -Force -ErrorAction SilentlyContinue
        }

        if ($env:LAGTREE_NO_MODIFY_PATH -and $env:LAGTREE_NO_MODIFY_PATH -ne '0') {
            if (-not (Test-PathEntry $env:Path $installDir)) {
                Write-Host "$installDir is not on your PATH, which was left unchanged as requested."
            }
        } else {
            Update-UserPath $installDir
        }
    }

    Install-Lagtree
}
