<#
.SYNOPSIS
  Generates the VHD covering set + manifest for Parq V2 kill-tests / move tests.

.DESCRIPTION
  Implements the VHD matrix from docs/v2-test-infrastructure.md §1. Creates fixture disks covering the
  move algorithm branches (sector size x partition style x direction x overlap).

  For each case:
    1. Create a dynamic VHDX (New-VHD): **a file-backed virtual disk. Never touches a physical disk.**
    2. After mounting, re-check "is this really the VHD we just attached" (mandatory guard before raw writes).
    3. MBR/GPT initialization + partition layout (unallocated gaps between/after data partitions -> room to move).
    4. Raw write of a **deterministic LBA-stamp pattern** into each partition extent (for byte-exact checks).
    5. Compute each partition's raw SHA256 with Get-RawRegionHash from hash-region.ps1 -> manifest.
    6. Dismount.

  Safety design:
    - Physical drive paths are never allowed, as input or target.
    - Raw writes only go to the disk we created with New-VHD -> Mount in this run. Proceeds only if Get-Disk.Location
      matches our VHD file path and it is not IsSystem/IsBoot (Assert-IsOurFreshVhd).
    - Covering set (each axis value at least once), not the full Cartesian product. The risky combination (4Kn x GPT) is always included.

  Basis: docs/v2-test-infrastructure.md §1, docs/v2-move-algorithm.md §2·§4, v2-checkpoint-format.md §2·§5.

  Requires an administrator PowerShell.

.PARAMETER OutDir
  Directory to write the VHDX files and manifest to. Default .\test-vhds\

.PARAMETER Cases
  Names of the cases to create (all of the covering set if omitted). E.g. -Cases 512-gpt,4096-gpt

.PARAMETER SizeMB
  Size of each VHD (MB). Default 256 (fast iteration). 1024+ recommended for realistic tests.

.EXAMPLE
  .\scripts\vhd-matrix.ps1 -OutDir .\test-vhds\
#>

[CmdletBinding()]
param(
    [string]$OutDir = ".\test-vhds",
    [string[]]$Cases,
    [ValidateRange(64, 65536)]
    [int]$SizeMB = 256
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

# dot-source the hash oracle function (Get-RawRegionHash)
. (Join-Path $PSScriptRoot "hash-region.ps1")

function Assert-Admin {
    $current = [Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = New-Object Security.Principal.WindowsPrincipal($current)
    if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
        throw "This script must be run from an administrator PowerShell."
    }
}

# Covering set definition. sector = logical sector size, style = partition table.
# Includes the risky combination 4Kn x GPT (docs/v2-test-infrastructure.md §1).
$AllCases = @(
    @{ Name = "512-gpt";  Sector = 512;  Style = "GPT" }
    @{ Name = "4096-gpt"; Sector = 4096; Style = "GPT" }
    @{ Name = "512-mbr";  Sector = 512;  Style = "MBR" }
    @{ Name = "4096-mbr"; Sector = 4096; Style = "MBR" }
)

<#
  Safety guard right before raw writes. Checks this disk really is the VHD we just created.
  Throws if anything is off: completely prevents accidentally writing the pattern to a real disk.
#>
function Assert-IsOurFreshVhd {
    param(
        [Parameter(Mandatory)][int]$DiskNumber,
        [Parameter(Mandatory)][string]$VhdPath
    )
    $disk = Get-Disk -Number $DiskNumber
    if ($null -eq $disk) { throw "Disk $DiskNumber not found." }
    if ($disk.IsSystem -or $disk.IsBoot) {
        throw "Guard violation: disk $DiskNumber is a system/boot disk. Raw write refused."
    }
    if ($disk.BusType -ne "File Backed Virtual" -and $disk.FriendlyName -notmatch "Virtual") {
        throw "Guard violation: disk $DiskNumber is not a virtual (VHD) disk (BusType=$($disk.BusType)). Raw write refused."
    }
    $expected = (Resolve-Path $VhdPath).Path
    $actual = $null
    try { $actual = (Get-Disk -Number $DiskNumber).Location } catch {}
    if ([string]::IsNullOrWhiteSpace($actual) -or ($actual -ne $expected)) {
        throw "Guard violation: Location ('$actual') of disk $DiskNumber does not match our VHD ('$expected'). Raw write refused."
    }
}

<#
  Raw-writes a deterministic pattern into a partition extent. Each sector gets the absolute LBA (LE) in its first 8 bytes,
  and the rest is filled with (LBA XOR seed) bytes -> any offset/alignment error changes the hash and is detected.
  Only called after Assert-IsOurFreshVhd passes.
#>
function Write-DeterministicPattern {
    param(
        [Parameter(Mandatory)][int]$DiskNumber,
        [Parameter(Mandatory)][long]$StartLba,
        [Parameter(Mandatory)][long]$LengthSectors,
        [Parameter(Mandatory)][int]$SectorSize,
        [Parameter(Mandatory)][string]$VhdPath,
        [byte]$Seed = 0xA5
    )
    Assert-IsOurFreshVhd -DiskNumber $DiskNumber -VhdPath $VhdPath

    $path = "\\.\PhysicalDrive$DiskNumber"
    $chunkSectors = [long]([math]::Max(1, [math]::Floor(1MB / $SectorSize)))
    $fs = $null
    try {
        # Write access: a freshly created, unformatted VHD partition, so there is no volume lock.
        $fs = New-Object System.IO.FileStream(
            $path,
            [System.IO.FileMode]::Open,
            [System.IO.FileAccess]::Write,
            [System.IO.FileShare]::ReadWrite,
            [int]($chunkSectors * $SectorSize),
            [System.IO.FileOptions]::WriteThrough
        )
        $fs.Position = $StartLba * $SectorSize

        [long]$written = 0
        while ($written -lt $LengthSectors) {
            $n = [long][math]::Min($chunkSectors, ($LengthSectors - $written))
            $buf = New-Object byte[] ([int]($n * $SectorSize))
            for ($s = 0; $s -lt $n; $s++) {
                $absLba = $StartLba + $written + $s
                $base = [int]($s * $SectorSize)
                $lbaBytes = [System.BitConverter]::GetBytes([long]$absLba)  # 8B LE
                [System.Array]::Copy($lbaBytes, 0, $buf, $base, 8)
                $fill = [byte](($absLba -band 0xFF) -bxor $Seed)
                for ($b = 8; $b -lt $SectorSize; $b++) { $buf[$base + $b] = $fill }
            }
            $fs.Write($buf, 0, $buf.Length)
            $written += $n
        }
        $fs.Flush($true)
    }
    finally {
        if ($null -ne $fs) { $fs.Dispose() }
    }
}

Assert-Admin

$selected = if ($Cases) { $AllCases | Where-Object { $Cases -contains $_.Name } } else { $AllCases }
if (-not $selected) { throw "No case selected. Available: $($AllCases.Name -join ', ')" }

$OutDir = (New-Item -ItemType Directory -Force -Path $OutDir).FullName
Write-Host "Output directory: $OutDir" -ForegroundColor Cyan

foreach ($case in $selected) {
    $name = $case.Name
    $sector = [int]$case.Sector
    $style = [string]$case.Style
    $vhdPath = Join-Path $OutDir "case-$name.vhdx"
    $manifestPath = Join-Path $OutDir "case-$name.manifest.json"

    Write-Host "`n=== Case $name (sector=$sector, style=$style, ${SizeMB}MB) ===" -ForegroundColor Yellow

    if ($vhdPath -match '^\\\\\.\\PhysicalDrive\d+$') { throw "Physical path refused: $vhdPath" }
    if (Test-Path $vhdPath) { Remove-Item $vhdPath -Force }

    $mounted = $null
    try {
        # 4Kn VHDs may be unsupported depending on the environment (docs §7) -> skip on failure.
        try {
            New-VHD -Path $vhdPath -SizeBytes ($SizeMB * 1MB) -Dynamic `
                -LogicalSectorSizeBytes $sector -PhysicalSectorSizeBytes $sector | Out-Null
        }
        catch {
            Write-Warning "Skipping case $name`: New-VHD refused sector=$sector ($($_.Exception.Message))"
            if (Test-Path $vhdPath) { Remove-Item $vhdPath -Force }
            continue
        }

        $mounted = Mount-VHD -Path $vhdPath -PassThru
        $disk = $mounted | Get-Disk
        $diskNumber = [int]$disk.Number
        Write-Host "  Mounted: disk $diskNumber (don't hardcode it: it changes every run)"

        # Guard before raw write
        Assert-IsOurFreshVhd -DiskNumber $diskNumber -VhdPath $vhdPath

        Initialize-Disk -Number $diskNumber -PartitionStyle $style -Confirm:$false | Out-Null

        # Layout: [P1 64MiB][gap 32MiB][P2 48MiB][trailing free]
        # P2 (48MiB) < trailing free -> right-overlap move scenario possible (move §2 case B).
        $p1Size = 64MB
        $gap = 32MB
        $p2Size = 48MB

        $part1 = New-Partition -DiskNumber $diskNumber -Size $p1Size
        # Create P2 at a given offset to leave a gap
        $p2Offset = $part1.Offset + $p1Size + $gap
        $part2 = New-Partition -DiskNumber $diskNumber -Offset $p2Offset -Size $p2Size

        $partitions = @($part1, $part2) | Sort-Object Offset

        $manifestParts = @()
        foreach ($p in $partitions) {
            $startLba = [long]($p.Offset / $sector)
            $lenSectors = [long]($p.Size / $sector)

            Write-Host "  Pattern write: part@offset=$($p.Offset) startLba=$startLba sectors=$lenSectors"
            Write-DeterministicPattern -DiskNumber $diskNumber -StartLba $startLba `
                -LengthSectors $lenSectors -SectorSize $sector -VhdPath $vhdPath

            $h = Get-RawRegionHash -DiskNumber $diskNumber -StartLba $startLba `
                -LengthSectors $lenSectors -SectorSize $sector
            Write-Host "    sha256=$($h.Sha256)" -ForegroundColor Green

            $manifestParts += [PSCustomObject]@{
                partitionNumber   = [int]$p.PartitionNumber
                startingOffsetBytes = [long]$p.Offset
                sizeBytes         = [long]$p.Size
                startLba          = $startLba
                lengthSectors     = $lenSectors
                sha256            = $h.Sha256
            }
        }

        $manifest = [PSCustomObject]@{
            case             = $name
            vhdPath          = (Resolve-Path $vhdPath).Path
            logicalSectorSize = $sector
            partitionStyle   = $style
            diskSizeBytes    = [long]$disk.Size
            note             = "raw pattern: per sector first 8B=absolute LBA (LE), rest=(LBA&0xFF)^0xA5. For byte-exact checks after a move."
            partitions       = $manifestParts
        }
        $manifest | ConvertTo-Json -Depth 6 | Out-File -FilePath $manifestPath -Encoding utf8
        Write-Host "  manifest → $manifestPath" -ForegroundColor Cyan
    }
    finally {
        if ($null -ne $mounted) {
            try { Dismount-VHD -Path $vhdPath } catch { Write-Warning "Dismount failed: $($_.Exception.Message)" }
        }
    }
}

Write-Host "`nDone. Created cases: $(($selected.Name) -join ', ')" -ForegroundColor Green
Write-Host "Reattach each case-*.vhdx with mount-test-vhd.ps1 to use it in tests." -ForegroundColor Gray
