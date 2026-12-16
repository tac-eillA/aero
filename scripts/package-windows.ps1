#Requires -Version 5.1
<#
.SYNOPSIS
Package aero as a portable Windows app directory and zip.

.DESCRIPTION
Builds a portable folder from a release aero.exe:

  dist\aero-<version>-windows-<arch>\
    aero.exe
    THIRD_PARTY_NOTICES.txt
    whisper\whisper-cli.exe   (when whisper-cli.exe is bundled)
    whisper\*.dll             (allowlisted ggml/whisper CPU runtime DLLs that
                               whisper-cli.exe needs, from -WhisperLibDir or
                               beside whisper-cli.exe)
    models\ggml-large-v3-turbo-q5_0.bin (when -WhisperModel is supplied)

and writes dist\aero-<version>-windows-<arch>.zip next to it. The layout
matches aero's runtime lookup: whisper\ beside aero.exe and models\ beside
aero.exe.

The target PC needs the Microsoft Visual C++ 2015-2022 Redistributable (x64)
for aero.exe (and any MSVC-built whisper-cli.exe). Runtime DLLs are not copied
into the package and no installer is run:
https://aka.ms/vs/17/release/vc_redist.x64.exe

DLL collection parses PE imports (including delay imports) and recursively
follows allowlisted whisper/ggml CPU runtime DLLs. Allowlisted runtime CPU
backend DLLs present in the search directories are also included for backends
loaded dynamically by ggml. Windows system DLLs and Visual C++ runtime DLLs are
never copied. Debug MSVC runtime libraries (including ucrtbased.dll) are
rejected in aero.exe and in every import closure before system classification.
Failure to inspect aero.exe PE imports is fatal. Any other non-system import is
rejected, and unrelated DLLs sitting in a search directory are ignored. Windows
system directories and reparse points are excluded from DLL collection.

The package is staged in a unique temporary sibling directory inside OutDir,
validated, zipped to a unique temporary sibling file, and only then replaces
the previous package folder and zip. On any error the previous package is left
intact and only directories/files created by this run are removed.

.PARAMETER Binary
Release aero.exe to package (default: AERO_BIN, then target\release\aero.exe;
RELEASE_DIR and CARGO_TARGET_DIR are honoured).

.PARAMETER OutDir
Output directory (default: DIST_DIR, then <repo>\dist).

.PARAMETER WhisperCli
Installed whisper-cli.exe to bundle into whisper\ (default: AERO_WHISPER_CLI,
then whisper-cli.exe on PATH). Use -BundleWhisper 0 or set
AERO_BUNDLE_WHISPER=0 to skip all Whisper resolution/validation, including a
nonexistent -WhisperCli or AERO_WHISPER_CLI.

.PARAMETER WhisperLibDir
Additional directory searched for allowlisted whisper/ggml CPU runtime DLLs
required by whisper-cli.exe. The directory containing whisper-cli.exe is
searched too unless it is a Windows system directory or a reparse point.

.PARAMETER WhisperModel
Optional pinned ggml-large-v3-turbo-q5_0.bin to copy into models\. Its size
and SHA-256 are checked against aero's pinned model before it is bundled.

.PARAMETER BundleWhisper
auto (default), 1 (require whisper-cli.exe), or 0 (do not bundle).

.PARAMETER Version
Package version (default: AERO_VERSION, then version in Cargo.toml).

.PARAMETER Arch
Architecture label for file names (default: x64).

.EXAMPLE
cargo build --release --locked
powershell -ExecutionPolicy Bypass -File scripts\package-windows.ps1

.EXAMPLE
powershell -ExecutionPolicy Bypass -File scripts\package-windows.ps1 -BundleWhisper 0

.EXAMPLE
powershell -ExecutionPolicy Bypass -File scripts\package-windows.ps1 `
  -WhisperCli C:\tools\whisper.cpp\whisper-cli.exe `
  -WhisperModel C:\models\ggml-large-v3-turbo-q5_0.bin `
  -OutDir C:\tmp\aero-dist
#>
[CmdletBinding()]
param(
    [Parameter(Position = 0)]
    [string]$Binary = "",

    [string]$OutDir = "",

    [string]$WhisperCli = "",

    [string]$WhisperLibDir = "",

    [string]$WhisperModel = "",

    [string]$BundleWhisper = "",

    [string]$Version = "",

    [string]$Arch = "x64"
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

if ([System.IO.Path]::DirectorySeparatorChar -eq '\') {
    $script:PathComparison = [System.StringComparison]::OrdinalIgnoreCase
} else {
    $script:PathComparison = [System.StringComparison]::Ordinal
}
$script:SepChars = [char[]]@([System.IO.Path]::DirectorySeparatorChar, [System.IO.Path]::AltDirectorySeparatorChar)

function Fail([string]$Message) {
    [Console]::Error.WriteLine("package-windows.ps1: error: " + $Message)
    exit 1
}

function Get-EnvValue([string]$Name) {
    return [Environment]::GetEnvironmentVariable($Name)
}

function Say([string]$Message) {
    Write-Host ("package-windows.ps1: " + $Message)
}

function Get-TrimmedPath([string]$Path) {
    $full = [System.IO.Path]::GetFullPath($Path)
    if ($full.Length -le 1) { return $full }
    $root = [System.IO.Path]::GetPathRoot($full)
    if ($null -ne $root -and [string]::Equals($full, $root, $script:PathComparison)) {
        return $full
    }
    $trimmed = $full.TrimEnd($script:SepChars)
    if ($trimmed.Length -eq 0) { return $full }
    if ($trimmed.EndsWith(":", $script:PathComparison)) {
        $trimmed = $trimmed + [string][System.IO.Path]::DirectorySeparatorChar
    }
    return $trimmed
}

function Test-PathWithin([string]$Path, [string]$Root, [bool]$AllowEqual) {
    $p = Get-TrimmedPath $Path
    $r = Get-TrimmedPath $Root
    if ([string]::Equals($p, $r, $script:PathComparison)) {
        return $AllowEqual
    }
    $prefix = $r
    if (-not $prefix.EndsWith([string][System.IO.Path]::DirectorySeparatorChar, $script:PathComparison)) {
        $prefix = $prefix + [string][System.IO.Path]::DirectorySeparatorChar
    }
    return $p.StartsWith($prefix, $script:PathComparison)
}

function Assert-PathWithin([string]$Root, [string]$Path, [string]$Label) {
    $full = [System.IO.Path]::GetFullPath($Path)
    if (-not (Test-PathWithin -Path $full -Root $Root -AllowEqual $false)) {
        throw ("{0} escapes its destination directory: {1}" -f $Label, $full)
    }
    return $full
}

function Assert-DirectChild([string]$Root, [string]$Path, [string]$Label) {
    $full = [System.IO.Path]::GetFullPath($Path)
    $parent = Split-Path -Parent $full
    if ([string]::IsNullOrWhiteSpace($parent) -or
        -not [string]::Equals((Get-TrimmedPath $parent), (Get-TrimmedPath $Root), $script:PathComparison)) {
        throw ("{0} is not a direct child of {1}: {2}" -f $Label, $Root, $full)
    }
    return $full
}

function Test-IsReparsePoint([string]$Path) {
    try {
        $attributes = [System.IO.File]::GetAttributes($Path)
        return (($attributes -band [System.IO.FileAttributes]::ReparsePoint) -ne 0)
    } catch {
        return $false
    }
}

function Test-IsSystemLocation([string]$Path) {
    $candidates = New-Object System.Collections.ArrayList
    foreach ($name in @("SystemRoot", "WINDIR")) {
        $value = Get-EnvValue $name
        if (-not [string]::IsNullOrWhiteSpace($value)) {
            [void]$candidates.Add($value)
        }
    }
    foreach ($folder in @([Environment+SpecialFolder]::Windows, [Environment+SpecialFolder]::System)) {
        try {
            $value = [Environment]::GetFolderPath($folder)
            if (-not [string]::IsNullOrWhiteSpace($value)) {
                [void]$candidates.Add($value)
            }
        } catch {
        }
    }
    foreach ($candidate in $candidates) {
        try {
            if (Test-PathWithin -Path $Path -Root $candidate -AllowEqual $true) {
                return $true
            }
        } catch {
        }
    }
    return $false
}

function Assert-NoReparseInTree([string]$Root) {
    if (Test-IsReparsePoint $Root) {
        throw ("refusing to traverse reparse point: " + $Root)
    }
    $stack = New-Object System.Collections.Stack
    $stack.Push($Root)
    while ($stack.Count -gt 0) {
        $dir = [string]$stack.Pop()
        $items = @(Get-ChildItem -LiteralPath $dir -Force -ErrorAction Stop)
        foreach ($item in $items) {
            if ($null -eq $item) { continue }
            if (Test-IsReparsePoint $item.FullName) {
                throw ("refusing to traverse reparse point: " + $item.FullName)
            }
            if ($item.PSIsContainer) {
                $stack.Push($item.FullName)
            }
        }
    }
}

function Get-FilesInTree([string]$Root) {
    if (Test-IsReparsePoint $Root) {
        throw ("refusing to traverse reparse point: " + $Root)
    }
    $files = New-Object System.Collections.ArrayList
    $stack = New-Object System.Collections.Stack
    $stack.Push($Root)
    while ($stack.Count -gt 0) {
        $dir = [string]$stack.Pop()
        $items = @(Get-ChildItem -LiteralPath $dir -Force -ErrorAction Stop)
        foreach ($item in $items) {
            if ($null -eq $item) { continue }
            if (Test-IsReparsePoint $item.FullName) {
                throw ("refusing to traverse reparse point: " + $item.FullName)
            }
            if ($item.PSIsContainer) {
                $stack.Push($item.FullName)
            } else {
                [void]$files.Add($item)
            }
        }
    }
    return $files.ToArray()
}

function Remove-OwnedPath {
    param(
        [string]$Path,
        [string]$OutDir,
        [string]$ExactLeaf = "",
        [string]$LeafPrefix = "",
        [switch]$IsDirectory
    )
    if ([string]::IsNullOrWhiteSpace($Path)) { return }
    if (-not (Test-Path -LiteralPath $Path)) { return }
    $full = Assert-DirectChild -Root $OutDir -Path $Path -Label "cleanup path"
    $leaf = Split-Path -Leaf $full
    $leafOk = $false
    if (-not [string]::IsNullOrEmpty($ExactLeaf) -and
        [string]::Equals($leaf, $ExactLeaf, $script:PathComparison)) {
        $leafOk = $true
    }
    if (-not [string]::IsNullOrEmpty($LeafPrefix) -and
        $leaf.StartsWith($LeafPrefix, $script:PathComparison)) {
        $leafOk = $true
    }
    if (-not $leafOk) {
        throw ("refusing to remove unexpected path: " + $full)
    }
    if (Test-IsReparsePoint $full) {
        throw ("refusing to remove reparse point: " + $full)
    }
    if ($IsDirectory) {
        if (-not (Test-Path -LiteralPath $full -PathType Container)) {
            throw ("refusing to recursively remove non-directory: " + $full)
        }
        Assert-NoReparseInTree $full
        Remove-Item -LiteralPath $full -Recurse -Force -ErrorAction Stop
    } else {
        if (Test-Path -LiteralPath $full -PathType Container) {
            throw ("refusing to remove directory as file: " + $full)
        }
        Remove-Item -LiteralPath $full -Force -ErrorAction Stop
    }
}

function Test-ImportNameSafe([string]$Name) {
    if ([string]::IsNullOrWhiteSpace($Name)) { return $false }
    if ($Name.Length -gt 255) { return $false }
    if ($Name.Contains("..")) { return $false }
    if ($Name -cnotmatch '^[A-Za-z0-9][A-Za-z0-9._+-]*\.[A-Za-z0-9]+$') { return $false }
    return $true
}

function Test-IsAllowedWhisperDll([string]$Name) {
    $lower = $Name.ToLowerInvariant()
    if (@("whisper.dll", "ggml.dll", "ggml-base.dll", "ggml-cpu.dll", "ggml-blas.dll") -contains $lower) {
        return $true
    }
    if ($lower -match '^ggml-cpu-[a-z0-9][a-z0-9_-]*\.dll$') {
        return $true
    }
    return $false
}

function Test-IsVcRuntimeDll([string]$Name) {
    $lower = $Name.ToLowerInvariant()
    return ($lower -match '^(vcruntime140(_[a-z0-9]+)?|msvcp140(_[a-z0-9]+)?|concrt140|vcomp140|vccorlib140|mfc140u?)\.dll$')
}

function Test-IsDebugRuntimeDll([string]$Name) {
    $lower = $Name.ToLowerInvariant()
    return ($lower -match '^(ucrtbased|vcruntime\d+(_\d+)?d|msvcp\d+(_\d+)?d|concrt\d+d|vcomp\d+d|vccorlib\d+d|mfc\d+u?d)\.dll$')
}

$script:SystemDllNames = @(
    "advapi32.dll", "avrt.dll", "bcrypt.dll", "bcryptprimitives.dll", "cabinet.dll",
    "cfgmgr32.dll", "combase.dll", "comctl32.dll", "comdlg32.dll", "crypt32.dll",
    "d2d1.dll", "d3d11.dll", "d3d12.dll", "dcomp.dll", "dbghelp.dll", "dnsapi.dll",
    "dwrite.dll", "dwmapi.dll", "dxgi.dll", "gdi32.dll", "gdiplus.dll", "glu32.dll",
    "httpapi.dll", "imm32.dll", "iphlpapi.dll", "kernel32.dll", "kernelbase.dll",
    "mfplat.dll", "mfreadwrite.dll", "mfuuid.dll", "msquic.dll", "mswsock.dll",
    "msvcrt.dll", "ncrypt.dll", "netapi32.dll", "normaliz.dll", "ntdll.dll",
    "ole32.dll", "oleacc.dll", "oleaut32.dll", "opengl32.dll", "powrprof.dll",
    "propsys.dll", "psapi.dll", "rpcrt4.dll", "secur32.dll", "sechost.dll",
    "setupapi.dll", "shcore.dll", "shell32.dll", "shlwapi.dll", "sspicli.dll",
    "ucrtbase.dll", "user32.dll", "userenv.dll", "uxtheme.dll",
    "version.dll", "vulkan-1.dll", "windowscodecs.dll", "winhttp.dll", "wininet.dll",
    "winmm.dll", "winsock.dll", "winspool.drv", "wldap32.dll", "ws2_32.dll",
    "wsock32.dll", "wtsapi32.dll"
)
$script:SystemDllSet = @{}
foreach ($systemDll in $script:SystemDllNames) {
    $script:SystemDllSet[$systemDll] = $true
}

function Test-IsWindowsSystemDll([string]$Name) {
    $lower = $Name.ToLowerInvariant()
    if ($script:SystemDllSet.ContainsKey($lower)) { return $true }
    if ($lower -match '^(api|ext)-ms-win-[a-z0-9-]+\.dll$') { return $true }
    if ($lower -match '^d3dcompiler_[0-9]+\.dll$') { return $true }
    return $false
}

function Get-PeImportNames([string]$Path) {
    $bytes = [System.IO.File]::ReadAllBytes($Path)
    $length = $bytes.Length
    if ($length -lt 64) { throw "file is too small to be a PE executable" }
    if ($bytes[0] -ne 0x4D -or $bytes[1] -ne 0x5A) { throw "missing MZ header" }

    $u16 = {
        param([int]$Off)
        if ($Off -lt 0 -or ($Off + 2) -gt $length) { throw "PE read out of bounds" }
        return [System.BitConverter]::ToUInt16($bytes, $Off)
    }
    $u32 = {
        param([int]$Off)
        if ($Off -lt 0 -or ($Off + 4) -gt $length) { throw "PE read out of bounds" }
        return [System.BitConverter]::ToUInt32($bytes, $Off)
    }

    $lfanewValue = & $u32 0x3C
    if ($lfanewValue -gt ([uint64]$length - 24)) { throw "invalid PE header offset" }
    $lfanew = [int]$lfanewValue
    if ($bytes[$lfanew] -ne 0x50 -or $bytes[$lfanew + 1] -ne 0x45 -or
        $bytes[$lfanew + 2] -ne 0 -or $bytes[$lfanew + 3] -ne 0) {
        throw "missing PE signature"
    }

    $sectionCount = [int](& $u16 ($lfanew + 6))
    $optionalSize = [int](& $u16 ($lfanew + 20))
    $optional = $lfanew + 24
    if ($optionalSize -lt 112 -or ($optional + $optionalSize) -gt $length) {
        throw "invalid PE optional header"
    }
    $magic = [int](& $u16 $optional)
    if ($magic -eq 0x20B) {
        $dataDirectoryOffset = $optional + 112
        $numberOfRvaOffset = $optional + 108
    } elseif ($magic -eq 0x10B) {
        $dataDirectoryOffset = $optional + 96
        $numberOfRvaOffset = $optional + 92
    } else {
        throw "unsupported PE optional header magic"
    }
    $numberOfRva = & $u32 $numberOfRvaOffset
    $sectionTable = $optional + $optionalSize
    $sections = New-Object System.Collections.ArrayList
    for ($i = 0; $i -lt $sectionCount; $i++) {
        $section = $sectionTable + ($i * 40)
        if (($section + 40) -gt $length) { throw "truncated PE section table" }
        [void]$sections.Add([PSCustomObject]@{
            VirtualSize = [uint64](& $u32 ($section + 8))
            VirtualAddress = [uint64](& $u32 ($section + 12))
            RawSize = [uint64](& $u32 ($section + 16))
            RawPointer = [uint64](& $u32 ($section + 20))
        })
    }

    $rvaToOffset = {
        param([uint64]$Rva)
        foreach ($sec in $sections) {
            $span = $sec.VirtualSize
            if ($sec.RawSize -gt $span) { $span = $sec.RawSize }
            if ($span -eq 0) { continue }
            if ($Rva -ge $sec.VirtualAddress -and $Rva -lt ($sec.VirtualAddress + $span)) {
                $delta = $Rva - $sec.VirtualAddress
                if ($delta -ge $sec.RawSize) { return -1 }
                $offset = $sec.RawPointer + $delta
                if ($offset -ge [uint64]$length) { return -1 }
                return [int]$offset
            }
        }
        return -1
    }

    $readName = {
        param([uint64]$Rva)
        $offset = & $rvaToOffset $Rva
        if ($offset -lt 0) { throw "PE import name RVA is not mapped" }
        $builder = New-Object System.Text.StringBuilder
        $count = 0
        while ($true) {
            if (($offset + $count) -ge $length) { throw "truncated PE import name" }
            $b = [int]$bytes[$offset + $count]
            if ($b -eq 0) { break }
            if ($b -lt 0x20 -or $b -gt 0x7E) { throw "invalid character in PE import name" }
            [void]$builder.Append([char]$b)
            $count++
            if ($count -gt 512) { throw "PE import name is too long" }
        }
        if ($builder.Length -eq 0) { throw "empty PE import name" }
        return $builder.ToString()
    }

    $seen = @{}
    $names = New-Object System.Collections.ArrayList
    $addName = {
        param([string]$Name)
        $key = $Name.ToLowerInvariant()
        if (-not $seen.ContainsKey($key)) {
            $seen[$key] = $true
            [void]$names.Add($Name)
        }
    }

    if ($numberOfRva -gt 1) {
        $importRva = [uint64](& $u32 ($dataDirectoryOffset + 8))
        if ($importRva -ne 0) {
            $offset = & $rvaToOffset $importRva
            if ($offset -lt 0) { throw "PE import directory RVA is not mapped" }
            $terminated = $false
            for ($i = 0; $i -lt 4096; $i++) {
                if (($offset + 20) -gt $length) { throw "truncated PE import descriptor" }
                $ilt = & $u32 $offset
                $timestamp = & $u32 ($offset + 4)
                $forwarder = & $u32 ($offset + 8)
                $nameRva = [uint64](& $u32 ($offset + 12))
                $ft = & $u32 ($offset + 16)
                if ($ilt -eq 0 -and $timestamp -eq 0 -and $forwarder -eq 0 -and $nameRva -eq 0 -and $ft -eq 0) {
                    $terminated = $true
                    break
                }
                if ($nameRva -eq 0) { throw "PE import descriptor has no DLL name" }
                $dllName = & $readName $nameRva
                & $addName $dllName
                $offset += 20
            }
            if (-not $terminated) { throw "PE import table is too long" }
        }
    }

    # Delay-load imports are stored in a separate directory (index 13).
    if ($numberOfRva -gt 13) {
        $delayRva = [uint64](& $u32 ($dataDirectoryOffset + (13 * 8)))
        if ($delayRva -ne 0) {
            $offset = & $rvaToOffset $delayRva
            if ($offset -lt 0) { throw "PE delay import directory RVA is not mapped" }
            $terminated = $false
            for ($i = 0; $i -lt 4096; $i++) {
                if (($offset + 32) -gt $length) { throw "truncated PE delay import descriptor" }
                $allZero = $true
                for ($j = 0; $j -lt 8; $j++) {
                    if ((& $u32 ($offset + ($j * 4))) -ne 0) {
                        $allZero = $false
                        break
                    }
                }
                if ($allZero) {
                    $terminated = $true
                    break
                }
                $attributes = & $u32 $offset
                $nameRva = [uint64](& $u32 ($offset + 4))
                if (($attributes -band 1) -ne 0 -and $nameRva -ne 0) {
                    $dllName = & $readName $nameRva
                    & $addName $dllName
                }
                $offset += 32
            }
            if (-not $terminated) { throw "PE delay import table is too long" }
        }
    }

    return $names.ToArray()
}

function Resolve-WhisperDependencies([string]$WhisperExePath, [hashtable]$SourceDllMap) {
    $required = @{}
    $requiredOrder = New-Object System.Collections.ArrayList
    $parseQueue = New-Object System.Collections.Queue
    $vcRuntime = @{}

    function Add-WhisperImport {
        param([string]$Owner, [string]$ImportName)
        if (-not (Test-ImportNameSafe $ImportName)) {
            throw ("{0} imports an unsafe DLL name: {1}" -f $Owner, $ImportName)
        }
        if (Test-IsDebugRuntimeDll $ImportName) {
            throw ("{0} imports debug MSVC runtime DLL '{1}'; release packages must not depend on debug runtime libraries" -f $Owner, $ImportName)
        }
        if (Test-IsAllowedWhisperDll $ImportName) {
            $key = $ImportName.ToLowerInvariant()
            if ($required.ContainsKey($key)) { return }
            if (-not $SourceDllMap.ContainsKey($key)) {
                throw ("{0} requires allowlisted DLL {1}, but it was not found in the allowed DLL search directories; pass -WhisperLibDir with the whisper/ggml DLLs" -f $Owner, $ImportName)
            }
            $sourcePath = [string]$SourceDllMap[$key]
            if (Test-IsReparsePoint $sourcePath) {
                throw ("refusing to collect reparse point DLL: " + $sourcePath)
            }
            $required[$key] = $sourcePath
            [void]$requiredOrder.Add($sourcePath)
            $parseQueue.Enqueue(@($ImportName, $sourcePath))
            return
        }
        if (Test-IsWindowsSystemDll $ImportName) { return }
        if (Test-IsVcRuntimeDll $ImportName) {
            $vcRuntime[$ImportName.ToLowerInvariant()] = $true
            return
        }
        throw ("{0} imports unsupported non-system DLL '{1}'; only allowlisted whisper/ggml CPU runtime DLLs are bundled (Windows and Visual C++ runtime DLLs are not copied)" -f $Owner, $ImportName)
    }

    $parseQueue.Enqueue(@("whisper-cli.exe", $WhisperExePath))

    # ggml loads CPU backend DLLs dynamically (not through the import table).
    # Include allowlisted whisper/ggml CPU backends found in the search
    # directories as a fallback, then validate their imports too.
    foreach ($key in @($SourceDllMap.Keys | Sort-Object)) {
        if (Test-IsAllowedWhisperDll $key) {
            if (-not $required.ContainsKey($key)) {
                $sourcePath = [string]$SourceDllMap[$key]
                if (Test-IsReparsePoint $sourcePath) {
                    throw ("refusing to collect reparse point DLL: " + $sourcePath)
                }
                $required[$key] = $sourcePath
                [void]$requiredOrder.Add($sourcePath)
                $parseQueue.Enqueue(@($key, $sourcePath))
            }
        }
    }

    while ($parseQueue.Count -gt 0) {
        $item = $parseQueue.Dequeue()
        $ownerName = [string]$item[0]
        $ownerPath = [string]$item[1]
        $imports = @(Get-PeImportNames $ownerPath)
        foreach ($importName in $imports) {
            Add-WhisperImport -Owner $ownerName -ImportName ([string]$importName)
        }
    }

    return @{
        Files = $requiredOrder.ToArray()
        VcRuntime = @($vcRuntime.Keys | Sort-Object)
    }
}

function New-PackageZip([string]$StageRoot, [string]$EntryPrefix, [string]$ZipFile) {
    Add-Type -AssemblyName System.IO.Compression
    $files = @(Get-FilesInTree $StageRoot | Sort-Object FullName)
    if ($files.Count -eq 0) {
        throw ("nothing to zip in " + $StageRoot)
    }
    $rootPrefix = (Get-TrimmedPath $StageRoot) + [string][System.IO.Path]::DirectorySeparatorChar
    $stream = [System.IO.File]::Open($ZipFile, [System.IO.FileMode]::CreateNew, [System.IO.FileAccess]::ReadWrite, [System.IO.FileShare]::None)
    $archive = $null
    try {
        $archive = New-Object System.IO.Compression.ZipArchive -ArgumentList $stream, ([System.IO.Compression.ZipArchiveMode]::Create)
        foreach ($file in $files) {
            $full = Get-TrimmedPath $file.FullName
            if (-not $full.StartsWith($rootPrefix, $script:PathComparison)) {
                throw ("staged file is outside staging directory: " + $full)
            }
            $relative = $full.Substring($rootPrefix.Length).Replace('\', '/')
            $segments = $relative.Split('/')
            foreach ($segment in $segments) {
                if ([string]::IsNullOrEmpty($segment) -or $segment -eq "." -or $segment -eq "..") {
                    throw ("unsafe staged entry name: " + $relative)
                }
            }
            $entryName = $EntryPrefix + "/" + $relative
            $entry = $archive.CreateEntry($entryName, [System.IO.Compression.CompressionLevel]::Optimal)
            $entryStream = $entry.Open()
            $input = $null
            try {
                $input = [System.IO.File]::OpenRead($full)
                $input.CopyTo($entryStream)
            } finally {
                if ($null -ne $input) { $input.Dispose() }
                $entryStream.Dispose()
            }
        }
    } finally {
        if ($null -ne $archive) { $archive.Dispose() }
        $stream.Dispose()
    }
}

function Assert-ZipPayload([string]$ZipFile, [string]$EntryPrefix, [string]$StageRoot, [string[]]$ExpectedRelativeFiles) {
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $expected = @{}
    foreach ($relative in $ExpectedRelativeFiles) {
        $normalized = $relative.Replace('\', '/')
        $expected[$normalized] = $true
    }
    $archive = [System.IO.Compression.ZipFile]::OpenRead($ZipFile)
    $seen = @{}
    try {
        $entries = @($archive.Entries)
        if ($entries.Count -ne $expected.Count) {
            throw ("zip contains {0} entries; expected {1}" -f $entries.Count, $expected.Count)
        }
        foreach ($entry in $entries) {
            $name = $entry.FullName
            if ([string]::IsNullOrEmpty($name) -or $name.Contains('\') -or $name.StartsWith("/")) {
                throw ("unsafe path in zip: " + $name)
            }
            if ($name -match '^[A-Za-z]:') {
                throw ("unsafe drive path in zip: " + $name)
            }
            $segments = $name.Split('/')
            foreach ($segment in $segments) {
                if ([string]::IsNullOrEmpty($segment) -or $segment -eq "." -or $segment -eq "..") {
                    throw ("unsafe segment in zip entry: " + $name)
                }
            }
            if (-not $name.StartsWith($EntryPrefix + "/", [System.StringComparison]::Ordinal)) {
                throw ("zip entry is outside top-level package directory: " + $name)
            }
            $relative = $name.Substring($EntryPrefix.Length + 1)
            if (-not $expected.ContainsKey($relative)) {
                throw ("unexpected file in zip: " + $name)
            }
            if ($seen.ContainsKey($relative)) {
                throw ("duplicate entry in zip: " + $name)
            }
            $seen[$relative] = $true
            $stagedFile = Join-Path $StageRoot ($relative.Replace('/', [System.IO.Path]::DirectorySeparatorChar))
            $stagedFile = Assert-PathWithin -Root $StageRoot -Path $stagedFile -Label "staged file"
            if (-not (Test-Path -LiteralPath $stagedFile -PathType Leaf)) {
                throw ("staged file missing for zip entry: " + $stagedFile)
            }
            $stagedLength = (Get-Item -LiteralPath $stagedFile).Length
            if ($entry.Length -ne $stagedLength) {
                throw ("zip entry length mismatch for {0}: {1} vs {2}" -f $name, $entry.Length, $stagedLength)
            }
        }
        if ($seen.Count -ne $expected.Count) {
            throw "zip payload is missing expected files"
        }
    } finally {
        $archive.Dispose()
    }
}

$ScriptDir = $PSScriptRoot
$RepoRoot = (Resolve-Path -LiteralPath (Join-Path $ScriptDir "..")).Path

# Environment fallbacks mirror the Unix packagers.
if ([string]::IsNullOrWhiteSpace($Binary)) {
    $value = Get-EnvValue "AERO_BIN"
    if (-not [string]::IsNullOrWhiteSpace($value)) { $Binary = $value }
}
if ([string]::IsNullOrWhiteSpace($OutDir)) {
    $value = Get-EnvValue "DIST_DIR"
    if (-not [string]::IsNullOrWhiteSpace($value)) { $OutDir = $value }
}
if ([string]::IsNullOrWhiteSpace($WhisperCli)) {
    $value = Get-EnvValue "AERO_WHISPER_CLI"
    if (-not [string]::IsNullOrWhiteSpace($value)) { $WhisperCli = $value }
}
if ([string]::IsNullOrWhiteSpace($WhisperModel)) {
    $value = Get-EnvValue "AERO_BUNDLE_MODEL"
    if (-not [string]::IsNullOrWhiteSpace($value)) { $WhisperModel = $value }
}
if ([string]::IsNullOrWhiteSpace($BundleWhisper)) {
    $value = Get-EnvValue "AERO_BUNDLE_WHISPER"
    if (-not [string]::IsNullOrWhiteSpace($value)) { $BundleWhisper = $value }
}
if ([string]::IsNullOrWhiteSpace($BundleWhisper)) { $BundleWhisper = "auto" }
if ([string]::IsNullOrWhiteSpace($Version)) {
    $value = Get-EnvValue "AERO_VERSION"
    if (-not [string]::IsNullOrWhiteSpace($value)) { $Version = $value }
}

# Resolve the release executable.
if ([string]::IsNullOrWhiteSpace($Binary)) {
    $releaseDir = Get-EnvValue "RELEASE_DIR"
    if ([string]::IsNullOrWhiteSpace($releaseDir)) {
        $targetDir = Get-EnvValue "CARGO_TARGET_DIR"
        if (-not [string]::IsNullOrWhiteSpace($targetDir)) {
            $releaseDir = Join-Path $targetDir "release"
        } else {
            $releaseDir = Join-Path (Join-Path $RepoRoot "target") "release"
        }
    }
    $Binary = Join-Path $releaseDir "aero.exe"
}
if (-not (Test-Path -LiteralPath $Binary -PathType Leaf)) {
    Fail ("binary not found: {0}`nBuild it with 'cargo build --release --locked', or pass -Binary <path>." -f $Binary)
}
$BinaryPath = (Resolve-Path -LiteralPath $Binary).Path

# A minimal PE check catches an accidentally passed non-Windows file.
$stream = [System.IO.File]::OpenRead($BinaryPath)
try {
    $mz0 = $stream.ReadByte()
    $mz1 = $stream.ReadByte()
} finally {
    $stream.Close()
}
if ($mz0 -ne 0x4D -or $mz1 -ne 0x5A) {
    Fail ("not a Windows PE executable: " + $BinaryPath)
}
if (Test-IsReparsePoint $BinaryPath) {
    Fail ("Binary must not be a reparse point: " + $BinaryPath)
}

$binaryVcRuntime = @()
try {
    $binaryImports = @(Get-PeImportNames $BinaryPath)
} catch {
    Fail ("could not inspect aero.exe PE imports: " + $_.Exception.Message)
}
$seenBinaryVc = @{}
foreach ($importName in $binaryImports) {
    $importText = [string]$importName
    if (Test-IsDebugRuntimeDll $importText) {
        Fail ("aero.exe imports debug MSVC runtime DLL '" + $importText + "'; release packages must not depend on debug runtime libraries")
    }
    if (Test-ImportNameSafe $importText) {
        if (Test-IsVcRuntimeDll $importText) {
            $seenBinaryVc[$importText.ToLowerInvariant()] = $true
        }
    }
}
$binaryVcRuntime = @($seenBinaryVc.Keys | Sort-Object)
if ($binaryVcRuntime.Count -gt 0) {
    Say ("aero.exe requires MSVC runtime DLL(s): " + ($binaryVcRuntime -join ", "))
    Say "target PCs need the Microsoft Visual C++ 2015-2022 Redistributable (x64): https://aka.ms/vs/17/release/vc_redist.x64.exe"
}

if ([string]::IsNullOrWhiteSpace($Version)) {
    $cargoToml = Join-Path $RepoRoot "Cargo.toml"
    $match = Select-String -LiteralPath $cargoToml -Pattern '^version\s*=\s*"([^"]+)"' | Select-Object -First 1
    if ($null -ne $match) {
        $Version = $match.Matches[0].Groups[1].Value
    }
}
if ([string]::IsNullOrWhiteSpace($Version)) {
    Fail "could not determine the version from Cargo.toml; pass -Version or set AERO_VERSION"
}
if ($Version -notmatch '^[0-9A-Za-z._+-]+$') {
    Fail ("invalid version string: " + $Version)
}
if ($Arch -notmatch '^[0-9A-Za-z_-]+$') {
    Fail ("invalid architecture label: " + $Arch)
}

$bundleWhisperValue = $BundleWhisper.ToLowerInvariant()
if (@("auto", "1", "true", "0", "false") -notcontains $bundleWhisperValue) {
    Fail ("BundleWhisper/AERO_BUNDLE_WHISPER must be auto, 1 or 0 (got: " + $BundleWhisper + ")")
}

# Resolve the output directory and stage names.
if ([string]::IsNullOrWhiteSpace($OutDir)) {
    $OutDir = Join-Path $RepoRoot "dist"
}
if (-not [System.IO.Path]::IsPathRooted($OutDir)) {
    $OutDir = Join-Path (Get-Location).Path $OutDir
}
$OutDir = [System.IO.Path]::GetFullPath($OutDir)
$outRootCheck = Get-TrimmedPath $OutDir
if ([string]::Equals($outRootCheck, (Get-TrimmedPath ([System.IO.Path]::GetPathRoot($OutDir))), $script:PathComparison)) {
    Fail ("OutDir must not be a filesystem root: " + $OutDir)
}

$baseName = "aero-$Version-windows-$Arch"
$StageDir = Join-Path $OutDir $baseName
$ZipPath = Join-Path $OutDir ($baseName + ".zip")

# Resolve whisper-cli.exe before touching the output directory. BundleWhisper 0
# skips all Whisper CLI/lib resolution and validation, including a nonexistent
# -WhisperCli or AERO_WHISPER_CLI value.
$whisperSrc = ""
$whisperLibDirPath = ""
if ($bundleWhisperValue -eq "0" -or $bundleWhisperValue -eq "false") {
    $whisperSrc = ""
} else {
    if (-not [string]::IsNullOrWhiteSpace($WhisperCli)) {
        if (-not (Test-Path -LiteralPath $WhisperCli -PathType Leaf)) {
            Fail ("WhisperCli not found: " + $WhisperCli)
        }
        $whisperSrc = (Resolve-Path -LiteralPath $WhisperCli).Path
    }
    if ([string]::IsNullOrWhiteSpace($whisperSrc)) {
        $cmd = Get-Command "whisper-cli.exe" -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
        if ($null -eq $cmd) {
            $cmd = Get-Command "whisper-cli" -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
        }
        if ($null -ne $cmd) {
            $whisperSrc = $cmd.Path
        }
        if ([string]::IsNullOrWhiteSpace($whisperSrc) -and ($bundleWhisperValue -eq "1" -or $bundleWhisperValue -eq "true")) {
            Fail ("BundleWhisper={0} but whisper-cli.exe was not found; pass -WhisperCli or add whisper-cli.exe to PATH." -f $BundleWhisper)
        }
    }
    if (-not [string]::IsNullOrWhiteSpace($whisperSrc)) {
        if (Test-IsReparsePoint $whisperSrc) {
            Fail ("WhisperCli must not be a reparse point: " + $whisperSrc)
        }
    }

    if (-not [string]::IsNullOrWhiteSpace($WhisperLibDir)) {
        if (-not (Test-Path -LiteralPath $WhisperLibDir -PathType Container)) {
            Fail ("WhisperLibDir not found: " + $WhisperLibDir)
        }
        $whisperLibDirPath = (Resolve-Path -LiteralPath $WhisperLibDir).Path
        if (Test-IsReparsePoint $whisperLibDirPath) {
            Fail ("refusing to collect DLLs from reparse point WhisperLibDir: " + $whisperLibDirPath)
        }
        if (Test-IsSystemLocation $whisperLibDirPath) {
            Fail ("refusing to collect DLLs from Windows system directory: " + $whisperLibDirPath)
        }
    }
}

# Validate the optional pinned model before staging anything.
$modelName = "ggml-large-v3-turbo-q5_0.bin"
$expectedModelBytes = 574041195
$expectedModelSha256 = "394221709cd5ad1f40c46e6031ca61bce88931e6e088c188294c6d5a55ffa7e2"
$modelPath = ""
if (-not [string]::IsNullOrWhiteSpace($WhisperModel)) {
    if (-not (Test-Path -LiteralPath $WhisperModel -PathType Leaf)) {
        Fail ("WhisperModel not found: " + $WhisperModel)
    }
    $modelPath = (Resolve-Path -LiteralPath $WhisperModel).Path
    if (Test-IsReparsePoint $modelPath) {
        Fail ("WhisperModel must not be a reparse point: " + $modelPath)
    }
    $modelInfo = Get-Item -LiteralPath $modelPath
    if ($modelInfo.Length -ne $expectedModelBytes) {
        Fail ("WhisperModel is {0} bytes; expected {1} bytes for {2}" -f $modelInfo.Length, $expectedModelBytes, $modelName)
    }
    $modelHash = (Get-FileHash -LiteralPath $modelPath -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($modelHash -ne $expectedModelSha256) {
        Fail ("WhisperModel failed SHA-256 verification (expected {0}, got {1})" -f $expectedModelSha256, $modelHash)
    }
}

$notices = Join-Path (Join-Path $RepoRoot "packaging") "THIRD_PARTY_NOTICES.txt"
if (-not (Test-Path -LiteralPath $notices -PathType Leaf)) {
    Fail ("missing notices file: " + $notices)
}
if (Test-IsReparsePoint $notices) {
    Fail ("notices file must not be a reparse point: " + $notices)
}

# Resolve allowlisted Whisper/ggml DLL dependencies before creating any output.
$whisperDependencyFiles = @()
$whisperVcRuntime = @()
if (-not [string]::IsNullOrWhiteSpace($whisperSrc)) {
    $libDirs = New-Object System.Collections.ArrayList
    if (-not [string]::IsNullOrWhiteSpace($whisperLibDirPath)) {
        [void]$libDirs.Add($whisperLibDirPath)
    }
    $srcDir = Split-Path -Parent $whisperSrc
    if (Test-IsSystemLocation $srcDir) {
        Say "not collecting DLLs from Windows system directory $srcDir"
    } elseif (Test-IsReparsePoint $srcDir) {
        Say "not collecting DLLs from reparse point $srcDir"
    } else {
        [void]$libDirs.Add($srcDir)
    }

    $sourceDllMap = @{}
    foreach ($dir in $libDirs) {
        $entries = @(Get-ChildItem -LiteralPath $dir -File -Force -ErrorAction SilentlyContinue | Sort-Object Name)
        foreach ($entry in $entries) {
            if ($null -eq $entry) { continue }
            if (-not $entry.Name.ToLowerInvariant().EndsWith(".dll")) { continue }
            if (Test-IsReparsePoint $entry.FullName) {
                Say ("skipping reparse point DLL " + $entry.FullName)
                continue
            }
            $key = $entry.Name.ToLowerInvariant()
            if ($sourceDllMap.ContainsKey($key)) { continue }
            $sourceDllMap[$key] = $entry.FullName
        }
    }

    try {
        $resolved = Resolve-WhisperDependencies -WhisperExePath $whisperSrc -SourceDllMap $sourceDllMap
        $whisperDependencyFiles = @($resolved.Files)
        $whisperVcRuntime = @($resolved.VcRuntime)
    } catch {
        Fail $_.Exception.Message
    }
    if ($whisperVcRuntime.Count -gt 0) {
        Say ("whisper-cli.exe requires MSVC runtime DLL(s): " + ($whisperVcRuntime -join ", "))
        Say "target PCs need the Microsoft Visual C++ 2015-2022 Redistributable (x64): https://aka.ms/vs/17/release/vc_redist.x64.exe"
    }
}

# Preflight the output directory and any previous package before staging.
$createdOutDir = $false
if (Test-Path -LiteralPath $OutDir) {
    if (Test-IsReparsePoint $OutDir) {
        Fail ("OutDir must not be a reparse point: " + $OutDir)
    }
    if (-not (Test-Path -LiteralPath $OutDir -PathType Container)) {
        Fail ("OutDir is not a directory: " + $OutDir)
    }
}
$stageDirExisted = Test-Path -LiteralPath $StageDir
if ($stageDirExisted) {
    if (Test-IsReparsePoint $StageDir) {
        Fail ("refusing to replace reparse point package directory: " + $StageDir)
    }
    if (-not (Test-Path -LiteralPath $StageDir -PathType Container)) {
        Fail ("existing package path is not a directory: " + $StageDir)
    }
    try {
        Assert-NoReparseInTree $StageDir
    } catch {
        Fail ("refusing to replace existing package: " + $_.Exception.Message)
    }
}
$zipExisted = Test-Path -LiteralPath $ZipPath
if ($zipExisted) {
    if (Test-IsReparsePoint $ZipPath) {
        Fail ("refusing to replace reparse point zip: " + $ZipPath)
    }
    if (-not (Test-Path -LiteralPath $ZipPath -PathType Leaf)) {
        Fail ("existing zip path is not a file: " + $ZipPath)
    }
}

$tempStagePath = ""
$tempZipPath = ""
$backupStagePath = ""
$backupZipPath = ""
$newStagePlaced = $false
$newZipPlaced = $false
$backupStageMoved = $false
$backupZipMoved = $false
$expectedRelativeFiles = @()

try {
    if (-not (Test-Path -LiteralPath $OutDir)) {
        New-Item -ItemType Directory -Path $OutDir | Out-Null
        $createdOutDir = $true
    }
    $OutDir = Get-TrimmedPath (Resolve-Path -LiteralPath $OutDir).Path
    $StageDir = Join-Path $OutDir $baseName
    $ZipPath = Join-Path $OutDir ($baseName + ".zip")

    $tempId = [Guid]::NewGuid().ToString("N")
    $tempStagePath = Join-Path $OutDir ($baseName + ".tmp-" + $tempId)
    $tempZipPath = Join-Path $OutDir ($baseName + ".tmp-" + $tempId + ".zip")
    $backupStagePath = Join-Path $OutDir ($baseName + ".old-" + $tempId)
    $backupZipPath = Join-Path $OutDir ($baseName + ".old-" + $tempId + ".zip")
    if ((Test-Path -LiteralPath $tempStagePath) -or (Test-Path -LiteralPath $tempZipPath) -or
        (Test-Path -LiteralPath $backupStagePath) -or (Test-Path -LiteralPath $backupZipPath)) {
        throw "could not allocate a unique staging path in OutDir"
    }

    New-Item -ItemType Directory -Path $tempStagePath | Out-Null
    if (Test-IsReparsePoint $tempStagePath) {
        throw "created staging directory is a reparse point"
    }

    $dest = Assert-PathWithin -Root $tempStagePath -Path (Join-Path $tempStagePath "aero.exe") -Label "aero.exe"
    Copy-Item -LiteralPath $BinaryPath -Destination $dest -Force
    $dest = Assert-PathWithin -Root $tempStagePath -Path (Join-Path $tempStagePath "THIRD_PARTY_NOTICES.txt") -Label "notices"
    Copy-Item -LiteralPath $notices -Destination $dest -Force
    $expectedRelativeFiles += "aero.exe"
    $expectedRelativeFiles += "THIRD_PARTY_NOTICES.txt"

    $whisperBundled = $false
    $dllCount = 0
    if (-not [string]::IsNullOrWhiteSpace($whisperSrc)) {
        $whisperDir = Join-Path $tempStagePath "whisper"
        New-Item -ItemType Directory -Path $whisperDir | Out-Null
        if (Test-IsReparsePoint $whisperDir) {
            throw "created whisper directory is a reparse point"
        }
        $dest = Assert-PathWithin -Root $tempStagePath -Path (Join-Path $whisperDir "whisper-cli.exe") -Label "whisper-cli.exe"
        Copy-Item -LiteralPath $whisperSrc -Destination $dest -Force
        $expectedRelativeFiles += "whisper/whisper-cli.exe"
        $whisperBundled = $true

        $copiedNames = @{}
        foreach ($depFile in $whisperDependencyFiles) {
            $depName = [System.IO.Path]::GetFileName([string]$depFile)
            if (-not (Test-ImportNameSafe $depName) -or -not (Test-IsAllowedWhisperDll $depName)) {
                throw ("refusing to copy unexpected DLL: " + $depName)
            }
            if (Test-IsReparsePoint ([string]$depFile)) {
                throw ("refusing to copy reparse point DLL: " + [string]$depFile)
            }
            $key = $depName.ToLowerInvariant()
            if ($copiedNames.ContainsKey($key)) { continue }
            $copiedNames[$key] = $true
            $dest = Assert-PathWithin -Root $whisperDir -Path (Join-Path $whisperDir $depName) -Label $depName
            Copy-Item -LiteralPath ([string]$depFile) -Destination $dest -Force
            $expectedRelativeFiles += ("whisper/" + $depName)
            $dllCount++
        }
        if ($dllCount -eq 0) {
            Say "no allowlisted whisper/ggml DLLs were copied for whisper-cli.exe (it may be statically linked, or pass -WhisperLibDir)"
        }
    }

    $modelBundled = $false
    if (-not [string]::IsNullOrWhiteSpace($modelPath)) {
        $modelsDir = Join-Path $tempStagePath "models"
        New-Item -ItemType Directory -Path $modelsDir | Out-Null
        if (Test-IsReparsePoint $modelsDir) {
            throw "created models directory is a reparse point"
        }
        $dest = Assert-PathWithin -Root $tempStagePath -Path (Join-Path $modelsDir $modelName) -Label $modelName
        Copy-Item -LiteralPath $modelPath -Destination $dest -Force
        $expectedRelativeFiles += ("models/" + $modelName)
        $modelBundled = $true
    }

    # Validate the staged tree before creating the zip or touching the previous package.
    $stagedFiles = @(Get-FilesInTree $tempStagePath)
    $stagePrefix = (Get-TrimmedPath $tempStagePath) + [string][System.IO.Path]::DirectorySeparatorChar
    $actualRelative = @{}
    foreach ($staged in $stagedFiles) {
        $full = Get-TrimmedPath $staged.FullName
        if (-not $full.StartsWith($stagePrefix, $script:PathComparison)) {
            throw ("staged file escaped staging directory: " + $full)
        }
        if ($staged.Length -le 0) {
            throw ("staged file is empty: " + $full)
        }
        $relative = $full.Substring($stagePrefix.Length).Replace('\', '/')
        $actualRelative[$relative.ToLowerInvariant()] = $relative
    }
    if ($actualRelative.Count -ne $expectedRelativeFiles.Count) {
        throw ("staged file count mismatch: {0} vs expected {1}" -f $actualRelative.Count, $expectedRelativeFiles.Count)
    }
    foreach ($expected in $expectedRelativeFiles) {
        if (-not $actualRelative.ContainsKey($expected.ToLowerInvariant())) {
            throw ("missing staged file: " + $expected)
        }
    }

    New-PackageZip -StageRoot $tempStagePath -EntryPrefix $baseName -ZipFile $tempZipPath
    if (-not (Test-Path -LiteralPath $tempZipPath -PathType Leaf)) {
        throw ("zip was not created: " + $tempZipPath)
    }
    if ((Get-Item -LiteralPath $tempZipPath -Force).Length -le 0) {
        throw ("zip is empty: " + $tempZipPath)
    }
    Assert-ZipPayload -ZipFile $tempZipPath -EntryPrefix $baseName -StageRoot $tempStagePath -ExpectedRelativeFiles $expectedRelativeFiles
    $zipHash = (Get-FileHash -LiteralPath $tempZipPath -Algorithm SHA256).Hash.ToLowerInvariant()

    # Replace the previous package folder + zip only after staging and validation succeeded.
    try {
        if ($zipExisted) {
            if (Test-IsReparsePoint $ZipPath) { throw ("refusing to replace reparse point zip: " + $ZipPath) }
            Move-Item -LiteralPath $ZipPath -Destination $backupZipPath -ErrorAction Stop
            $backupZipMoved = $true
        }
        if ($stageDirExisted) {
            if (Test-IsReparsePoint $StageDir) { throw ("refusing to replace reparse point package directory: " + $StageDir) }
            Move-Item -LiteralPath $StageDir -Destination $backupStagePath -ErrorAction Stop
            $backupStageMoved = $true
        }
        Move-Item -LiteralPath $tempStagePath -Destination $StageDir -ErrorAction Stop
        $newStagePlaced = $true
        Move-Item -LiteralPath $tempZipPath -Destination $ZipPath -ErrorAction Stop
        $newZipPlaced = $true
    } catch {
        $replaceError = $_
        if ($newZipPlaced) {
            try {
                Remove-OwnedPath -Path $ZipPath -OutDir $OutDir -ExactLeaf ($baseName + ".zip")
                $newZipPlaced = $false
            } catch {}
        }
        if ($newStagePlaced) {
            try {
                Remove-OwnedPath -Path $StageDir -OutDir $OutDir -ExactLeaf $baseName -IsDirectory
                $newStagePlaced = $false
            } catch {}
        }
        if ($backupStageMoved) {
            try {
                Move-Item -LiteralPath $backupStagePath -Destination $StageDir -ErrorAction Stop
                $backupStageMoved = $false
            } catch {}
        }
        if ($backupZipMoved) {
            try {
                Move-Item -LiteralPath $backupZipPath -Destination $ZipPath -ErrorAction Stop
                $backupZipMoved = $false
            } catch {}
        }
        throw $replaceError
    }

    # Remove old backups after the new package is in place; failures here do not invalidate it.
    if ($backupStageMoved) {
        try {
            Remove-OwnedPath -Path $backupStagePath -OutDir $OutDir -LeafPrefix ($baseName + ".old-") -IsDirectory
            $backupStageMoved = $false
        } catch {
            Say ("warning: could not remove previous package backup " + $backupStagePath + ": " + $_.Exception.Message)
        }
    }
    if ($backupZipMoved) {
        try {
            Remove-OwnedPath -Path $backupZipPath -OutDir $OutDir -LeafPrefix ($baseName + ".old-")
            $backupZipMoved = $false
        } catch {
            Say ("warning: could not remove previous zip backup " + $backupZipPath + ": " + $_.Exception.Message)
        }
    }
} catch {
    $failure = $_.Exception.Message
    if (-not [string]::IsNullOrEmpty($tempStagePath)) {
        try { Remove-OwnedPath -Path $tempStagePath -OutDir $OutDir -LeafPrefix ($baseName + ".tmp-") -IsDirectory } catch {}
    }
    if (-not [string]::IsNullOrEmpty($tempZipPath)) {
        try { Remove-OwnedPath -Path $tempZipPath -OutDir $OutDir -LeafPrefix ($baseName + ".tmp-") } catch {}
    }
    if ($newZipPlaced) {
        try { Remove-OwnedPath -Path $ZipPath -OutDir $OutDir -ExactLeaf ($baseName + ".zip") } catch {}
    }
    if ($newStagePlaced) {
        try { Remove-OwnedPath -Path $StageDir -OutDir $OutDir -ExactLeaf $baseName -IsDirectory } catch {}
    }
    if ($backupStageMoved) {
        try {
            if (-not (Test-Path -LiteralPath $StageDir)) {
                Move-Item -LiteralPath $backupStagePath -Destination $StageDir -ErrorAction Stop
                $backupStageMoved = $false
            }
        } catch {}
    }
    if ($backupZipMoved) {
        try {
            if (-not (Test-Path -LiteralPath $ZipPath)) {
                Move-Item -LiteralPath $backupZipPath -Destination $ZipPath -ErrorAction Stop
                $backupZipMoved = $false
            }
        } catch {}
    }
    if ($createdOutDir) {
        try {
            if ((Test-Path -LiteralPath $OutDir -PathType Container) -and
                -not (Test-IsReparsePoint $OutDir) -and
                (@(Get-ChildItem -LiteralPath $OutDir -Force -ErrorAction SilentlyContinue).Count -eq 0)) {
                Remove-Item -LiteralPath $OutDir -Force -ErrorAction Stop
            }
        } catch {}
    }
    Fail ("packaging failed: " + $failure)
}

Write-Host "Packaged aero for Windows:"
Write-Host ("  app dir  " + $StageDir)
Write-Host ("  zip      " + $ZipPath)
Write-Host ("  sha256   " + $zipHash)
Write-Host ("  version  " + $Version)
Write-Host ("  binary   " + $BinaryPath)
if ($whisperBundled) {
    Write-Host ("  speech   whisper-cli.exe bundled in whisper\ ({0} allowlisted DLL(s))" -f $dllCount)
} else {
    Write-Host "  speech   whisper-cli.exe not bundled; aero will use PATH, AERO_WHISPER_CLI, or app data"
}
if ($modelBundled) {
    Write-Host ("  model    {0} bundled in models\" -f $modelName)
} else {
    Write-Host ("  model    not bundled; provision in aero or place {0} in %LOCALAPPDATA%\aero\models" -f $modelName)
}
Write-Host "  runtime  target needs Microsoft Visual C++ 2015-2022 Redistributable (x64); no runtime DLLs bundled"
Write-Host "  signing  unsigned portable build (no code-signing certificate used)"
