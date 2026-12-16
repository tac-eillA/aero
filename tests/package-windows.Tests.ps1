#Requires -Version 5.1
# Focused tests for scripts/package-windows.ps1. They build synthetic PE files
# in a temporary sandbox and never touch the repository dist directory.

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$script:Failures = New-Object System.Collections.ArrayList
$script:PassCount = 0

function Assert-True {
    param([bool]$Condition, [string]$Message)
    if ($Condition) {
        $script:PassCount++
        Write-Host ("PASS: " + $Message)
    } else {
        [void]$script:Failures.Add($Message)
        Write-Host ("FAIL: " + $Message)
    }
}

function Assert-Equal {
    param([string]$Actual, [string]$Expected, [string]$Message)
    $ok = [string]::Equals($Actual, $Expected, [System.StringComparison]::OrdinalIgnoreCase)
    if (-not $ok) {
        Write-Host ("  expected: " + $Expected)
        Write-Host ("  actual:   " + $Actual)
    }
    Assert-True $ok $Message
}

function Set-PeU16 {
    param([byte[]]$Bytes, [int]$Offset, [uint16]$Value)
    $encoded = [System.BitConverter]::GetBytes($Value)
    [Array]::Copy($encoded, 0, $Bytes, $Offset, 2)
}

function Set-PeU32 {
    param([byte[]]$Bytes, [int]$Offset, [uint32]$Value)
    $encoded = [System.BitConverter]::GetBytes($Value)
    [Array]::Copy($encoded, 0, $Bytes, $Offset, 4)
}

function Set-PeAscii {
    param([byte[]]$Bytes, [int]$Offset, [string]$Text)
    $encoded = [System.Text.Encoding]::ASCII.GetBytes($Text)
    [Array]::Copy($encoded, 0, $Bytes, $Offset, $encoded.Length)
}

function New-TestPe {
    param(
        [string]$Path,
        [string[]]$Imports = @(),
        [string[]]$DelayImports = @()
    )
    $parent = Split-Path -Parent $Path
    if (-not (Test-Path -LiteralPath $parent -PathType Container)) {
        New-Item -ItemType Directory -Path $parent -Force | Out-Null
    }
    $fileLength = 0x1200
    $bytes = New-Object byte[] $fileLength
    $bytes[0] = 0x4D
    $bytes[1] = 0x5A
    Set-PeU32 $bytes 0x3C 0x80
    $bytes[0x80] = 0x50
    $bytes[0x81] = 0x45
    $bytes[0x82] = 0
    $bytes[0x83] = 0
    Set-PeU16 $bytes 0x84 0x8664
    Set-PeU16 $bytes 0x86 1
    Set-PeU16 $bytes 0x94 0xF0
    Set-PeU16 $bytes 0x96 0x0022
    $optional = 0x98
    Set-PeU16 $bytes $optional 0x20B
    Set-PeU32 $bytes ($optional + 108) 16
    $dataDir = $optional + 112

    $importDescSize = ($Imports.Count + 1) * 20
    $delayRel = $importDescSize
    if ($DelayImports.Count -gt 0) {
        $delayDescSize = ($DelayImports.Count + 1) * 32
    } else {
        $delayDescSize = 0
    }
    $stringsRel = $delayRel + $delayDescSize
    $stringOffsets = @{}
    $cursor = $stringsRel
    foreach ($name in @($Imports + $DelayImports)) {
        if (-not $stringOffsets.ContainsKey($name)) {
            $stringOffsets[$name] = $cursor
            $cursor += [System.Text.Encoding]::ASCII.GetByteCount($name) + 1
        }
    }
    if ($cursor -gt 0x1000) {
        throw "test PE import names are too large"
    }

    Set-PeU32 $bytes ($dataDir + 8) 0x1000
    Set-PeU32 $bytes ($dataDir + 12) ([uint32]$importDescSize)
    if ($DelayImports.Count -gt 0) {
        Set-PeU32 $bytes ($dataDir + (13 * 8)) ([uint32](0x1000 + $delayRel))
        Set-PeU32 $bytes ($dataDir + (13 * 8) + 4) ([uint32]$delayDescSize)
    }
    $sec = $optional + 0xF0
    Set-PeAscii $bytes $sec ".rdata"
    Set-PeU32 $bytes ($sec + 8) 0x1000
    Set-PeU32 $bytes ($sec + 12) 0x1000
    Set-PeU32 $bytes ($sec + 16) 0x1000
    Set-PeU32 $bytes ($sec + 20) 0x200
    Set-PeU32 $bytes ($sec + 36) 0x40000040

    $raw = 0x200
    for ($i = 0; $i -lt $Imports.Count; $i++) {
        $desc = $raw + ($i * 20)
        Set-PeU32 $bytes ($desc + 12) ([uint32](0x1000 + $stringOffsets[$Imports[$i]]))
    }
    for ($i = 0; $i -lt $DelayImports.Count; $i++) {
        $desc = $raw + $delayRel + ($i * 32)
        Set-PeU32 $bytes $desc 1
        Set-PeU32 $bytes ($desc + 4) ([uint32](0x1000 + $stringOffsets[$DelayImports[$i]]))
    }
    foreach ($name in $stringOffsets.Keys) {
        $bytes[$raw + $stringOffsets[$name] + [System.Text.Encoding]::ASCII.GetByteCount($name)] = 0
        Set-PeAscii $bytes ($raw + $stringOffsets[$name]) $name
    }
    [System.IO.File]::WriteAllBytes($Path, $bytes)
}

function Invoke-Packager {
    param(
        [string[]]$Arguments,
        [hashtable]$EnvironmentOverrides = @{},
        [string]$ScriptPath = ""
    )
    $packagerToRun = $ScriptPath
    if ([string]::IsNullOrWhiteSpace($packagerToRun)) {
        $packagerToRun = $script:PackagerPath
    }
    $hostExe = $null
    try {
        $hostExe = (Get-Process -Id $PID).Path
    } catch {
        $hostExe = $null
    }
    if ([string]::IsNullOrWhiteSpace($hostExe)) {
        if ($PSVersionTable.PSEdition -eq "Desktop") {
            $hostExe = Join-Path $PSHOME "powershell.exe"
        } else {
            $hostExe = Join-Path $PSHOME "pwsh"
        }
    }
    $hostArgs = @("-NoProfile", "-NonInteractive")
    if ($env:OS -eq "Windows_NT") {
        $hostArgs += @("-ExecutionPolicy", "Bypass")
    }
    $hostArgs += @("-File", $packagerToRun)
    $hostArgs += $Arguments

    $savedEnv = @{}
    foreach ($key in $EnvironmentOverrides.Keys) {
        $savedEnv[$key] = [Environment]::GetEnvironmentVariable($key)
        [Environment]::SetEnvironmentVariable($key, [string]$EnvironmentOverrides[$key])
    }
    $previousErrorAction = $ErrorActionPreference
    $ErrorActionPreference = "Continue"
    try {
        $output = & $hostExe @hostArgs 2>&1
        $exitCode = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $previousErrorAction
        foreach ($key in $savedEnv.Keys) {
            [Environment]::SetEnvironmentVariable($key, $savedEnv[$key])
        }
    }
    $lines = @()
    foreach ($line in @($output)) {
        if ($null -ne $line) { $lines += $line.ToString() }
    }
    return [PSCustomObject]@{
        ExitCode = $exitCode
        Output = ($lines -join "`n")
    }
}

function Get-RelativeHashes {
    param([string]$Root)
    $rootFull = (Get-Item -LiteralPath $Root).FullName
    $trimmed = $rootFull.TrimEnd([char[]]@('\', '/'))
    $prefix = $trimmed + [string][System.IO.Path]::DirectorySeparatorChar
    $map = @{}
    $files = @(Get-ChildItem -LiteralPath $Root -Recurse -File | Sort-Object FullName)
    foreach ($file in $files) {
        $relative = $file.FullName.Substring($prefix.Length).Replace('\', '/')
        $map[$relative] = (Get-FileHash -LiteralPath $file.FullName -Algorithm SHA256).Hash.ToLowerInvariant()
    }
    return $map
}

function Test-SameHashMap {
    param([hashtable]$Actual, [hashtable]$Expected)
    if ($Actual.Count -ne $Expected.Count) { return $false }
    foreach ($key in $Expected.Keys) {
        if (-not $Actual.ContainsKey($key)) { return $false }
        if ($Actual[$key] -ne $Expected[$key]) { return $false }
    }
    return $true
}

function Get-ZipEntryNames {
    param([string]$ZipPath)
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $archive = [System.IO.Compression.ZipFile]::OpenRead($ZipPath)
    try {
        $names = @()
        foreach ($entry in $archive.Entries) {
            $names += $entry.FullName
        }
        return @($names | Sort-Object)
    } finally {
        $archive.Dispose()
    }
}

function Test-NoTemporarySibling {
    param([string]$OutDir)
    $leftovers = @()
    if (Test-Path -LiteralPath $OutDir -PathType Container) {
        $leftovers = @(Get-ChildItem -LiteralPath $OutDir -Force | Where-Object {
            $_.Name.StartsWith(".") -or $_.Name.Contains(".tmp-") -or $_.Name.Contains(".old-")
        })
    }
    return ($leftovers.Count -eq 0)
}

function New-IsolatedModelFixturePackager {
    param(
        [string]$Destination,
        [long]$ModelBytes,
        [string]$ModelSha256
    )
    $production = [System.IO.File]::ReadAllText($script:PackagerPath)
    $oldBytesLine = '$expectedModelBytes = 574041195'
    $oldShaLine = '$expectedModelSha256 = "394221709cd5ad1f40c46e6031ca61bce88931e6e088c188294c6d5a55ffa7e2"'
    if (([regex]::Matches($production, [regex]::Escape($oldBytesLine))).Count -ne 1) {
        throw "production packager is missing the pinned model byte constant"
    }
    if (([regex]::Matches($production, [regex]::Escape($oldShaLine))).Count -ne 1) {
        throw "production packager is missing the pinned model SHA-256 constant"
    }
    $newBytesLine = '$expectedModelBytes = ' + [string]$ModelBytes
    $newShaLine = '$expectedModelSha256 = "' + $ModelSha256 + '"'
    $fixture = $production.Replace($oldBytesLine, $newBytesLine).Replace($oldShaLine, $newShaLine)
    $restored = $fixture.Replace($newBytesLine, $oldBytesLine).Replace($newShaLine, $oldShaLine)
    if (-not [string]::Equals($restored, $production, [System.StringComparison]::Ordinal)) {
        throw "isolated model fixture packager changed more than the pinned constants"
    }

    $scriptsDir = Join-Path $Destination "scripts"
    $packagingDir = Join-Path $Destination "packaging"
    New-Item -ItemType Directory -Path $scriptsDir -Force | Out-Null
    New-Item -ItemType Directory -Path $packagingDir -Force | Out-Null
    $fixturePath = Join-Path $scriptsDir "package-windows.ps1"
    [System.IO.File]::WriteAllText($fixturePath, $fixture, (New-Object System.Text.UTF8Encoding -ArgumentList $false))
    Copy-Item -LiteralPath (Join-Path (Join-Path $script:RepoRoot "packaging") "THIRD_PARTY_NOTICES.txt") -Destination (Join-Path $packagingDir "THIRD_PARTY_NOTICES.txt") -Force
    return $fixturePath
}

function New-MoveFailureWrapper {
    param(
        [string]$Path,
        [string]$PackagerPath
    )
    $escapedPackager = $PackagerPath.Replace("'", "''")
    $content = @'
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

function Move-Item {
    param(
        [string]$LiteralPath = "",
        [string]$Destination = "",
        [string]$ErrorAction = "Stop",
        [string]$Path = ""
    )
    if ([string]::IsNullOrWhiteSpace($LiteralPath)) { $LiteralPath = $Path }
    $failDest = [Environment]::GetEnvironmentVariable("AERO_TEST_FAIL_MOVE_DEST")
    $failTmpOnly = [Environment]::GetEnvironmentVariable("AERO_TEST_FAIL_MOVE_TMP_ONLY")
    $marker = [Environment]::GetEnvironmentVariable("AERO_TEST_FAIL_MOVE_MARKER")
    $shouldFail = $false
    if (-not [string]::IsNullOrWhiteSpace($failDest) -and
        [string]::Equals($Destination, $failDest, [System.StringComparison]::OrdinalIgnoreCase)) {
        if ($failTmpOnly -eq "1") {
            if ($LiteralPath.Contains(".tmp-")) { $shouldFail = $true }
        } else {
            $shouldFail = $true
        }
    }
    if ($shouldFail) {
        if (-not [string]::IsNullOrWhiteSpace($marker)) {
            [System.IO.File]::WriteAllText($marker, "injected failure")
        }
        throw ("injected Move-Item failure moving {0} to {1}" -f $LiteralPath, $Destination)
    }
    Microsoft.PowerShell.Management\Move-Item -LiteralPath $LiteralPath -Destination $Destination -ErrorAction Stop
}

& '__PACKAGER_PATH__' -Binary $Binary -OutDir $OutDir -WhisperCli $WhisperCli -WhisperLibDir $WhisperLibDir -WhisperModel $WhisperModel -BundleWhisper $BundleWhisper -Version $Version -Arch $Arch
if ((Test-Path variable:LASTEXITCODE) -and $LASTEXITCODE -ne 0) {
    exit $LASTEXITCODE
}
exit 0
'@
    $content = $content.Replace("__PACKAGER_PATH__", $escapedPackager)
    [System.IO.File]::WriteAllText($Path, $content, (New-Object System.Text.UTF8Encoding -ArgumentList $false))
}

$script:PackagerPath = Join-Path (Join-Path (Split-Path -Parent $PSScriptRoot) "scripts") "package-windows.ps1"
$script:RepoRoot = Split-Path -Parent $PSScriptRoot
$sandbox = Join-Path ([System.IO.Path]::GetTempPath()) ("aero-package-windows-tests-" + [Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $sandbox | Out-Null

try {
    $src = Join-Path $sandbox "src"
    $whisperDir = Join-Path $src "whisper"
    $aeroExe = Join-Path $src "aero.exe"
    New-TestPe -Path $aeroExe -Imports @("KERNEL32.dll", "VCRUNTIME140.dll")
    New-TestPe -Path (Join-Path $whisperDir "whisper-cli.exe") -Imports @("KERNEL32.dll", "VCRUNTIME140.dll") -DelayImports @("whisper.dll")
    New-TestPe -Path (Join-Path $whisperDir "whisper.dll") -Imports @("ggml.dll", "ggml-base.dll", "KERNEL32.dll", "VCRUNTIME140.dll")
    New-TestPe -Path (Join-Path $whisperDir "ggml.dll") -Imports @("ggml-base.dll", "ggml-cpu.dll", "KERNEL32.dll")
    New-TestPe -Path (Join-Path $whisperDir "ggml-base.dll") -Imports @("KERNEL32.dll")
    New-TestPe -Path (Join-Path $whisperDir "ggml-cpu.dll") -Imports @("ggml-base.dll", "KERNEL32.dll")
    New-TestPe -Path (Join-Path $whisperDir "ggml-cpu-avx2.dll") -Imports @("ggml-base.dll", "KERNEL32.dll")
    New-TestPe -Path (Join-Path $whisperDir "unrelated.dll") -Imports @("KERNEL32.dll")
    New-TestPe -Path (Join-Path $whisperDir "ggml-vulkan.dll") -Imports @("KERNEL32.dll")
    Set-Content -LiteralPath (Join-Path $whisperDir "notes.txt") -Value "not a dll"

    $outDir = Join-Path $sandbox "out"
    $result = Invoke-Packager -Arguments @(
        "-Binary", $aeroExe,
        "-WhisperCli", (Join-Path $whisperDir "whisper-cli.exe"),
        "-BundleWhisper", "1",
        "-OutDir", $outDir,
        "-Version", "1.2.3"
    )
    Assert-True ($result.ExitCode -eq 0) ("staging package exits 0 (exit={0})" -f $result.ExitCode)
    if ($result.ExitCode -ne 0) {
        Write-Host $result.Output
    }
    Assert-True ($result.Output.ToLowerInvariant().Contains("visual c++")) "package notes the Visual C++ Redistributable prerequisite"
    Assert-True ($result.Output.Contains("https://aka.ms/vs/17/release/vc_redist.x64.exe")) "package prints the official VC++ Redistributable link"

    $stage = Join-Path $outDir "aero-1.2.3-windows-x64"
    $zip = Join-Path $outDir "aero-1.2.3-windows-x64.zip"
    Assert-True (Test-Path -LiteralPath (Join-Path $stage "aero.exe") -PathType Leaf) "aero.exe staged"
    Assert-True (Test-Path -LiteralPath (Join-Path $stage "THIRD_PARTY_NOTICES.txt") -PathType Leaf) "notices staged"
    $stagedWhisper = Join-Path $stage "whisper"
    Assert-True (Test-Path -LiteralPath (Join-Path $stagedWhisper "whisper-cli.exe") -PathType Leaf) "whisper-cli.exe staged"
    foreach ($dll in @("whisper.dll", "ggml.dll", "ggml-base.dll", "ggml-cpu.dll", "ggml-cpu-avx2.dll")) {
        Assert-True (Test-Path -LiteralPath (Join-Path $stagedWhisper $dll) -PathType Leaf) ("allowlisted DLL staged: " + $dll)
    }
    Assert-True (-not (Test-Path -LiteralPath (Join-Path $stagedWhisper "unrelated.dll"))) "unrelated sibling DLL not copied"
    Assert-True (-not (Test-Path -LiteralPath (Join-Path $stagedWhisper "ggml-vulkan.dll"))) "non-allowlisted backend DLL not copied"
    Assert-True (-not (Test-Path -LiteralPath (Join-Path $stagedWhisper "notes.txt"))) "non-DLL file not copied"
    Assert-True (Test-NoTemporarySibling $outDir) "no temporary staging siblings left after success"

    $prefix = "aero-1.2.3-windows-x64/"
    $expectedZip = @(
        ($prefix + "aero.exe"),
        ($prefix + "THIRD_PARTY_NOTICES.txt"),
        ($prefix + "whisper/whisper-cli.exe"),
        ($prefix + "whisper/whisper.dll"),
        ($prefix + "whisper/ggml.dll"),
        ($prefix + "whisper/ggml-base.dll"),
        ($prefix + "whisper/ggml-cpu.dll"),
        ($prefix + "whisper/ggml-cpu-avx2.dll")
    ) | Sort-Object
    $actualZip = @(Get-ZipEntryNames $zip)
    Assert-Equal ($actualZip -join "|") ($expectedZip -join "|") "zip contains exactly the staged package payload"

    $extractDir = Join-Path $sandbox "extracted"
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    [System.IO.Compression.ZipFile]::ExtractToDirectory($zip, $extractDir)
    $stageHashes = Get-RelativeHashes $stage
    $extractedHashes = Get-RelativeHashes (Join-Path $extractDir "aero-1.2.3-windows-x64")
    Assert-True (Test-SameHashMap $extractedHashes $stageHashes) "zipped payload matches staged folder byte-for-byte"

    # Preserve exact previous package state for the failure test.
    $originalStageHashes = Get-RelativeHashes $stage
    $originalZipHash = (Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash.ToLowerInvariant()

    # -BundleWhisper 0 must work without speech payload even when -WhisperCli is passed.
    $outNoWhisper = Join-Path $sandbox "out-nowhisper"
    $noWhisperResult = Invoke-Packager -Arguments @(
        "-Binary", $aeroExe,
        "-WhisperCli", (Join-Path $whisperDir "whisper-cli.exe"),
        "-BundleWhisper", "0",
        "-OutDir", $outNoWhisper,
        "-Version", "2.0.0"
    )
    Assert-True ($noWhisperResult.ExitCode -eq 0) ("-BundleWhisper 0 exits 0 (exit={0})" -f $noWhisperResult.ExitCode)
    if ($noWhisperResult.ExitCode -ne 0) {
        Write-Host $noWhisperResult.Output
    }
    $stageNoWhisper = Join-Path $outNoWhisper "aero-2.0.0-windows-x64"
    $zipNoWhisper = Join-Path $outNoWhisper "aero-2.0.0-windows-x64.zip"
    Assert-True (-not (Test-Path -LiteralPath (Join-Path $stageNoWhisper "whisper"))) "-BundleWhisper 0 omits whisper folder"
    $expectedNoWhisperZip = @(
        "aero-2.0.0-windows-x64/aero.exe",
        "aero-2.0.0-windows-x64/THIRD_PARTY_NOTICES.txt"
    ) | Sort-Object
    $actualNoWhisperZip = @(Get-ZipEntryNames $zipNoWhisper)
    Assert-Equal ($actualNoWhisperZip -join "|") ($expectedNoWhisperZip -join "|") "-BundleWhisper 0 zip contains only app and notices"

    # -BundleWhisper 0 skips Whisper resolution/validation entirely, even when
    # -WhisperCli/-WhisperLibDir point at nonexistent paths.
    $outSkipMissing = Join-Path $sandbox "out-skip-missing"
    $skipMissingResult = Invoke-Packager -Arguments @(
        "-Binary", $aeroExe,
        "-WhisperCli", (Join-Path $sandbox "does-not-exist\whisper-cli.exe"),
        "-WhisperLibDir", (Join-Path $sandbox "does-not-exist-libs"),
        "-BundleWhisper", "0",
        "-OutDir", $outSkipMissing,
        "-Version", "2.0.1"
    )
    Assert-True ($skipMissingResult.ExitCode -eq 0) ("-BundleWhisper 0 ignores nonexistent -WhisperCli/-WhisperLibDir (exit={0})" -f $skipMissingResult.ExitCode)
    if ($skipMissingResult.ExitCode -ne 0) {
        Write-Host $skipMissingResult.Output
    }

    # -BundleWhisper 0 also ignores a nonexistent AERO_WHISPER_CLI environment
    # fallback.
    $outSkipEnv = Join-Path $sandbox "out-skip-env"
    $skipEnvResult = Invoke-Packager -Arguments @(
        "-Binary", $aeroExe,
        "-BundleWhisper", "0",
        "-OutDir", $outSkipEnv,
        "-Version", "2.0.2"
    ) -EnvironmentOverrides @{
        AERO_WHISPER_CLI = (Join-Path $sandbox "env-missing\whisper-cli.exe")
        AERO_BUNDLE_WHISPER = "0"
    }
    Assert-True ($skipEnvResult.ExitCode -eq 0) ("-BundleWhisper 0 ignores nonexistent AERO_WHISPER_CLI (exit={0})" -f $skipEnvResult.ExitCode)
    if ($skipEnvResult.ExitCode -ne 0) {
        Write-Host $skipEnvResult.Output
    }

    # A debug MSVC runtime import in aero.exe itself must fail packaging.
    $debugAero = Join-Path $src "debug-aero.exe"
    New-TestPe -Path $debugAero -Imports @("KERNEL32.dll", "ucrtbased.dll")
    $debugAeroResult = Invoke-Packager -Arguments @(
        "-Binary", $debugAero,
        "-BundleWhisper", "0",
        "-OutDir", (Join-Path $sandbox "out-debug-aero"),
        "-Version", "5.0.0"
    )
    Assert-True ($debugAeroResult.ExitCode -ne 0) "debug runtime import in aero.exe is rejected"
    Assert-True ($debugAeroResult.Output.Contains("debug MSVC runtime")) "aero.exe debug runtime rejection is explained"
    Assert-True ($debugAeroResult.Output.Contains("ucrtbased.dll")) "aero.exe debug rejection names ucrtbased.dll"

    # A debug runtime import anywhere in the whisper-cli.exe import closure must
    # be rejected before it can be mistaken for a Windows system DLL.
    $debugWhisperDir = Join-Path $src "debug-whisper"
    New-TestPe -Path (Join-Path $debugWhisperDir "whisper-cli.exe") -Imports @("ggml.dll", "KERNEL32.dll")
    New-TestPe -Path (Join-Path $debugWhisperDir "ggml.dll") -Imports @("ucrtbased.dll", "KERNEL32.dll")
    $debugClosureResult = Invoke-Packager -Arguments @(
        "-Binary", $aeroExe,
        "-WhisperCli", (Join-Path $debugWhisperDir "whisper-cli.exe"),
        "-BundleWhisper", "1",
        "-OutDir", (Join-Path $sandbox "out-debug-closure"),
        "-Version", "5.0.1"
    )
    Assert-True ($debugClosureResult.ExitCode -ne 0) "debug runtime import in whisper import closure is rejected"
    Assert-True ($debugClosureResult.Output.Contains("debug MSVC runtime")) "whisper closure debug rejection is explained"
    Assert-True ($debugClosureResult.Output.Contains("ucrtbased.dll")) "whisper closure debug rejection names ucrtbased.dll"

    # Additional debug MSVC runtime DLLs matched by the packager and CI smoke
    # regex (concrt and vccorlib) must also be rejected in aero.exe.
    foreach ($debugDll in @("concrt140d.dll", "vccorlib140d.dll")) {
        $debugExtraAero = Join-Path $src ("debug-extra-" + $debugDll + ".exe")
        New-TestPe -Path $debugExtraAero -Imports @("KERNEL32.dll", $debugDll)
        $debugExtraResult = Invoke-Packager -Arguments @(
            "-Binary", $debugExtraAero,
            "-BundleWhisper", "0",
            "-OutDir", (Join-Path $sandbox ("out-debug-extra-" + $debugDll)),
            "-Version", "5.0.3"
        )
        Assert-True ($debugExtraResult.ExitCode -ne 0) ("debug runtime import " + $debugDll + " in aero.exe is rejected")
        Assert-True ($debugExtraResult.Output.Contains($debugDll)) ("debug runtime rejection names " + $debugDll)
    }

    # Failure to inspect aero.exe PE imports is fatal rather than a warning.
    $badPeAero = Join-Path $src "bad-pe-aero.exe"
    $badPeBytes = New-Object byte[] 128
    $badPeBytes[0] = 0x4D
    $badPeBytes[1] = 0x5A
    [System.IO.File]::WriteAllBytes($badPeAero, $badPeBytes)
    $badPeResult = Invoke-Packager -Arguments @(
        "-Binary", $badPeAero,
        "-BundleWhisper", "0",
        "-OutDir", (Join-Path $sandbox "out-bad-pe"),
        "-Version", "5.0.2"
    )
    Assert-True ($badPeResult.ExitCode -ne 0) "uninspectable aero.exe PE imports fail packaging"
    Assert-True ($badPeResult.Output.Contains("could not inspect aero.exe PE imports")) "PE import inspection failure explains the problem"

    # An imported non-system DLL outside the allowlist must be rejected.
    $badWhisperDir = Join-Path $src "bad-whisper"
    New-TestPe -Path (Join-Path $badWhisperDir "whisper-cli.exe") -Imports @("unrelated.dll", "KERNEL32.dll")
    New-TestPe -Path (Join-Path $badWhisperDir "unrelated.dll") -Imports @("KERNEL32.dll")
    $badResult = Invoke-Packager -Arguments @(
        "-Binary", $aeroExe,
        "-WhisperCli", (Join-Path $badWhisperDir "whisper-cli.exe"),
        "-BundleWhisper", "1",
        "-OutDir", $outDir,
        "-Version", "1.2.3"
    )
    Assert-True ($badResult.ExitCode -ne 0) "unrelated DLL import is rejected with non-zero exit"
    Assert-True ($badResult.Output.Contains("unrelated.dll")) "unrelated DLL rejection names the offending DLL"
    Assert-True (Test-NoTemporarySibling $outDir) "failed package leaves no temporary siblings"
    Assert-True (Test-SameHashMap (Get-RelativeHashes $stage) $originalStageHashes) "failed package preserves previous good folder"
    Assert-Equal ((Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash.ToLowerInvariant()) $originalZipHash "failed package preserves previous good zip"

    # Injected final swap failures must roll back both the previous package
    # directory and zip and leave no temporary staging siblings.
    $faultWrapper = Join-Path $sandbox "fault-wrapper.ps1"
    New-MoveFailureWrapper -Path $faultWrapper -PackagerPath $script:PackagerPath
    $stageMoveMarker = Join-Path $sandbox "stage-move-failed"
    $stageMoveFailure = Invoke-Packager -ScriptPath $faultWrapper -Arguments @(
        "-Binary", $aeroExe,
        "-BundleWhisper", "0",
        "-OutDir", $outDir,
        "-Version", "1.2.3"
    ) -EnvironmentOverrides @{
        AERO_TEST_FAIL_MOVE_DEST = $stage
        AERO_TEST_FAIL_MOVE_TMP_ONLY = "1"
        AERO_TEST_FAIL_MOVE_MARKER = $stageMoveMarker
    }
    Assert-True ($stageMoveFailure.ExitCode -ne 0) "injected package directory placement failure rejects packaging"
    Assert-True (Test-Path -LiteralPath $stageMoveMarker -PathType Leaf) "injected package directory placement failure was triggered"
    Assert-True ($stageMoveFailure.Output.Contains("injected Move-Item failure")) "package directory placement failure reports the injected move error"
    Assert-True (Test-NoTemporarySibling $outDir) "failed directory placement leaves no stray staging output"
    Assert-True (Test-SameHashMap (Get-RelativeHashes $stage) $originalStageHashes) "failed directory placement preserves previous package directory"
    Assert-Equal ((Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash.ToLowerInvariant()) $originalZipHash "failed directory placement preserves previous package zip"

    $zipMoveMarker = Join-Path $sandbox "zip-move-failed"
    $zipMoveFailure = Invoke-Packager -ScriptPath $faultWrapper -Arguments @(
        "-Binary", $aeroExe,
        "-BundleWhisper", "0",
        "-OutDir", $outDir,
        "-Version", "1.2.3"
    ) -EnvironmentOverrides @{
        AERO_TEST_FAIL_MOVE_DEST = $zip
        AERO_TEST_FAIL_MOVE_TMP_ONLY = "1"
        AERO_TEST_FAIL_MOVE_MARKER = $zipMoveMarker
    }
    Assert-True ($zipMoveFailure.ExitCode -ne 0) "injected zip placement failure rejects packaging"
    Assert-True (Test-Path -LiteralPath $zipMoveMarker -PathType Leaf) "injected zip placement failure was triggered"
    Assert-True ($zipMoveFailure.Output.Contains("injected Move-Item failure")) "zip placement failure reports the injected move error"
    Assert-True (Test-NoTemporarySibling $outDir) "failed zip placement leaves no stray staging output"
    Assert-True (Test-SameHashMap (Get-RelativeHashes $stage) $originalStageHashes) "failed zip placement preserves previous package directory"
    Assert-Equal ((Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash.ToLowerInvariant()) $originalZipHash "failed zip placement preserves previous package zip"

    # A later successful run replaces the previous package and removes backups.
    $replaceResult = Invoke-Packager -Arguments @(
        "-Binary", $aeroExe,
        "-BundleWhisper", "0",
        "-OutDir", $outDir,
        "-Version", "1.2.3"
    )
    Assert-True ($replaceResult.ExitCode -eq 0) ("successful replacement exits 0 (exit={0})" -f $replaceResult.ExitCode)
    if ($replaceResult.ExitCode -ne 0) {
        Write-Host $replaceResult.Output
    }
    Assert-True (-not (Test-Path -LiteralPath (Join-Path $stage "whisper"))) "successful replacement swaps in the new package folder"
    $replacedZip = @(Get-ZipEntryNames $zip)
    Assert-Equal ($replacedZip -join "|") ((@(($prefix + "aero.exe"), ($prefix + "THIRD_PARTY_NOTICES.txt")) | Sort-Object) -join "|") "successful replacement swaps in the new zip"
    Assert-True (Test-NoTemporarySibling $outDir) "successful replacement removes old backups and temporary siblings"

    # Unsafe import names (path traversal) are rejected.
    $traversalDir = Join-Path $src "traversal-whisper"
    New-TestPe -Path (Join-Path $traversalDir "whisper-cli.exe") -Imports @("..\evil.dll", "KERNEL32.dll")
    $traversalOut = Join-Path $sandbox "out-traversal"
    $traversalResult = Invoke-Packager -Arguments @(
        "-Binary", $aeroExe,
        "-WhisperCli", (Join-Path $traversalDir "whisper-cli.exe"),
        "-BundleWhisper", "1",
        "-OutDir", $traversalOut,
        "-Version", "1.2.3"
    )
    Assert-True ($traversalResult.ExitCode -ne 0) "path-traversal import name is rejected"
    Assert-True ($traversalResult.Output.Contains("unsafe DLL name")) "path-traversal rejection explains the unsafe import"

    # DLLs beside whisper-cli.exe under a Windows system directory are excluded.
    $fakeWindows = Join-Path $sandbox "fake-windows"
    $fakeSystem32 = Join-Path $fakeWindows "System32"
    New-TestPe -Path (Join-Path $fakeSystem32 "whisper-cli.exe") -Imports @("whisper.dll", "KERNEL32.dll")
    New-TestPe -Path (Join-Path $fakeSystem32 "whisper.dll") -Imports @("KERNEL32.dll")
    $systemOut = Join-Path $sandbox "out-system"
    $systemResult = Invoke-Packager -Arguments @(
        "-Binary", $aeroExe,
        "-WhisperCli", (Join-Path $fakeSystem32 "whisper-cli.exe"),
        "-BundleWhisper", "1",
        "-OutDir", $systemOut,
        "-Version", "3.0.0"
    ) -EnvironmentOverrides @{ SystemRoot = $fakeWindows; WINDIR = $fakeWindows }
    Assert-True ($systemResult.ExitCode -ne 0) "missing allowlisted DLL from skipped system directory is rejected"
    Assert-True ($systemResult.Output.Contains("whisper.dll")) "system-directory exclusion reports the missing DLL"
    Assert-True (-not (Test-Path -LiteralPath $systemOut)) "failed first package removes the output directory it created"

    # Reparse-point DLLs are skipped when the platform lets us create a symlink.
    $linkSupported = $true
    $realDir = Join-Path $src "link-whisper"
    $outsideDir = Join-Path $src "outside"
    New-Item -ItemType Directory -Path $realDir -Force | Out-Null
    New-Item -ItemType Directory -Path $outsideDir -Force | Out-Null
    New-TestPe -Path (Join-Path $realDir "whisper-cli.exe") -Imports @("ggml.dll", "KERNEL32.dll")
    New-TestPe -Path (Join-Path $outsideDir "ggml.dll") -Imports @("KERNEL32.dll")
    try {
        $linkPath = Join-Path $realDir "ggml.dll"
        if ($env:OS -eq "Windows_NT") {
            New-Item -ItemType SymbolicLink -Path $linkPath -Target (Join-Path $outsideDir "ggml.dll") -ErrorAction Stop | Out-Null
        } else {
            New-Item -ItemType SymbolicLink -Path $linkPath -Target (Join-Path $outsideDir "ggml.dll") -ErrorAction Stop | Out-Null
        }
    } catch {
        $linkSupported = $false
    }
    if ($linkSupported) {
        $linkOut = Join-Path $sandbox "out-link"
        $linkResult = Invoke-Packager -Arguments @(
            "-Binary", $aeroExe,
            "-WhisperCli", (Join-Path $realDir "whisper-cli.exe"),
            "-BundleWhisper", "1",
            "-OutDir", $linkOut,
            "-Version", "4.0.0"
        )
        Assert-True ($linkResult.ExitCode -ne 0) "reparse-point DLL is skipped rather than copied"
        Assert-True ($linkResult.Output.Contains("ggml.dll")) "reparse-point exclusion reports the skipped dependency"
        Assert-True (-not (Test-Path -LiteralPath $linkOut)) "failed reparse package removes the created output directory"
    } else {
        Write-Host "SKIP: symlink creation not permitted; reparse-point fixture skipped"
    }

    # Pinned-model validation is exercised through isolated tiny fixture copies
    # that replace only the pinned length and SHA-256 constants. No real model
    # is fetched or distributed, and the production script must stay untouched.
    $productionHashBefore = (Get-FileHash -LiteralPath $script:PackagerPath -Algorithm SHA256).Hash.ToLowerInvariant()
    $modelFixtureDir = Join-Path $sandbox "model-fixtures"
    New-Item -ItemType Directory -Path $modelFixtureDir -Force | Out-Null
    $modelGood = Join-Path $modelFixtureDir "good.bin"
    $modelBad = Join-Path $modelFixtureDir "bad.bin"
    $utf8NoBom = New-Object System.Text.UTF8Encoding -ArgumentList $false
    [System.IO.File]::WriteAllText($modelGood, "tiny aero model fixture 0001`n", $utf8NoBom)
    [System.IO.File]::WriteAllText($modelBad, "tiny aero model fixture 0002`n", $utf8NoBom)
    $modelGoodLength = (Get-Item -LiteralPath $modelGood).Length
    $modelBadLength = (Get-Item -LiteralPath $modelBad).Length
    Assert-True ($modelGoodLength -eq $modelBadLength) "tiny model fixture files have the same length"
    $modelGoodHash = (Get-FileHash -LiteralPath $modelGood -Algorithm SHA256).Hash.ToLowerInvariant()
    $modelBadHash = (Get-FileHash -LiteralPath $modelBad -Algorithm SHA256).Hash.ToLowerInvariant()
    $modelFixtureRepo = Join-Path $sandbox "model-fixture-repo"
    $modelFixturePackager = New-IsolatedModelFixturePackager -Destination $modelFixtureRepo -ModelBytes $modelGoodLength -ModelSha256 $modelGoodHash
    Assert-True (Test-Path -LiteralPath $modelFixturePackager -PathType Leaf) "isolated model fixture packager was created"
    Assert-True ((Get-FileHash -LiteralPath $modelFixturePackager -Algorithm SHA256).Hash.ToLowerInvariant() -ne $productionHashBefore) "isolated model fixture packager uses fixture constants instead of production constants"
    Assert-Equal ((Get-FileHash -LiteralPath $script:PackagerPath -Algorithm SHA256).Hash.ToLowerInvariant()) $productionHashBefore "creating isolated model fixture copy leaves production packager untouched"
    $productionModelText = [System.IO.File]::ReadAllText($script:PackagerPath)
    Assert-True ($productionModelText.Contains('$expectedModelBytes = 574041195')) "production pinned model byte constant remains unchanged"
    Assert-True ($productionModelText.Contains('$expectedModelSha256 = "394221709cd5ad1f40c46e6031ca61bce88931e6e088c188294c6d5a55ffa7e2"')) "production pinned model SHA-256 constant remains unchanged"

    $modelSuccessOut = Join-Path $sandbox "out-model-success"
    $modelSuccessResult = Invoke-Packager -ScriptPath $modelFixturePackager -Arguments @(
        "-Binary", $aeroExe,
        "-BundleWhisper", "0",
        "-WhisperModel", $modelGood,
        "-OutDir", $modelSuccessOut,
        "-Version", "6.0.0"
    )
    Assert-True ($modelSuccessResult.ExitCode -eq 0) ("pinned-model fixture success exits 0 (exit={0})" -f $modelSuccessResult.ExitCode)
    if ($modelSuccessResult.ExitCode -ne 0) {
        Write-Host $modelSuccessResult.Output
    }
    $modelStage = Join-Path $modelSuccessOut "aero-6.0.0-windows-x64"
    $modelZip = Join-Path $modelSuccessOut "aero-6.0.0-windows-x64.zip"
    $modelStagedPath = Join-Path (Join-Path $modelStage "models") "ggml-large-v3-turbo-q5_0.bin"
    Assert-True (Test-Path -LiteralPath $modelStagedPath -PathType Leaf) "pinned-model fixture is staged under models"
    Assert-Equal ((Get-FileHash -LiteralPath $modelStagedPath -Algorithm SHA256).Hash.ToLowerInvariant()) $modelGoodHash "staged fixture model matches the tiny fixture hash"
    Assert-True ($modelSuccessResult.Output.Contains("ggml-large-v3-turbo-q5_0.bin bundled in models")) "pinned-model fixture success reports the bundled model"
    $modelZipEntries = @(Get-ZipEntryNames $modelZip)
    Assert-True (($modelZipEntries -join "|").Contains("aero-6.0.0-windows-x64/models/ggml-large-v3-turbo-q5_0.bin")) "pinned-model fixture zip contains the bundled model"
    $modelExtracted = Join-Path $sandbox "model-extracted"
    [System.IO.Compression.ZipFile]::ExtractToDirectory($modelZip, $modelExtracted)
    $extractedModelPath = Join-Path (Join-Path (Join-Path $modelExtracted "aero-6.0.0-windows-x64") "models") "ggml-large-v3-turbo-q5_0.bin"
    Assert-Equal ((Get-FileHash -LiteralPath $extractedModelPath -Algorithm SHA256).Hash.ToLowerInvariant()) $modelGoodHash "zipped fixture model matches the tiny fixture hash"
    Assert-True (Test-NoTemporarySibling $modelSuccessOut) "pinned-model fixture success leaves no temporary staging output"

    $modelMismatchOut = Join-Path $sandbox "out-model-mismatch"
    $modelMismatchResult = Invoke-Packager -ScriptPath $modelFixturePackager -Arguments @(
        "-Binary", $aeroExe,
        "-BundleWhisper", "0",
        "-WhisperModel", $modelBad,
        "-OutDir", $modelMismatchOut,
        "-Version", "6.0.1"
    )
    Assert-True ($modelMismatchResult.ExitCode -ne 0) "pinned-model fixture SHA-256 mismatch is rejected"
    Assert-True ($modelMismatchResult.Output.Contains("failed SHA-256 verification")) "pinned-model fixture SHA-256 mismatch is explained"
    Assert-True ($modelMismatchResult.Output.Contains($modelGoodHash)) "pinned-model fixture mismatch reports expected fixture hash"
    Assert-True ($modelMismatchResult.Output.Contains($modelBadHash)) "pinned-model fixture mismatch reports actual fixture hash"
    Assert-True (-not (Test-Path -LiteralPath $modelMismatchOut)) "pinned-model fixture mismatch leaves no output directory"

    $productionModelOut = Join-Path $sandbox "out-model-production-size"
    $productionModelResult = Invoke-Packager -Arguments @(
        "-Binary", $aeroExe,
        "-BundleWhisper", "0",
        "-WhisperModel", $modelGood,
        "-OutDir", $productionModelOut,
        "-Version", "6.0.2"
    )
    Assert-True ($productionModelResult.ExitCode -ne 0) "production packager rejects the tiny fixture model by pinned size"
    Assert-True ($productionModelResult.Output.Contains("expected 574041195 bytes")) "production model size validation keeps the pinned length"
    Assert-True (-not (Test-Path -LiteralPath $productionModelOut)) "production model size rejection leaves no output directory"
    Assert-Equal ((Get-FileHash -LiteralPath $script:PackagerPath -Algorithm SHA256).Hash.ToLowerInvariant()) $productionHashBefore "pinned-model fixture tests leave production packager untouched"
} finally {
    if (Test-Path -LiteralPath $sandbox) {
        Remove-Item -LiteralPath $sandbox -Recurse -Force -ErrorAction SilentlyContinue
    }
}

Write-Host ("Windows packaging tests: {0} passed, {1} failed" -f $script:PassCount, $script:Failures.Count)
if ($script:Failures.Count -gt 0) {
    exit 1
}
exit 0
