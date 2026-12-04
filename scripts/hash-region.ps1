<#
.SYNOPSIS
  SHA256 hash of a raw sector range of a disk (integrity oracle). **read-only.**

.DESCRIPTION
  The independent reference (oracle) for Parq V2 kill-tests / move integrity checks.
  Opens \\.\PhysicalDriveN read-only and computes the SHA256 of the raw bytes in
  [StartLba, StartLba+LengthSectors). This script **never writes to the disk**: it only opens it
  with FileAccess::Read.

  The product code (Rust) must produce the same hash for the same range (docs/v2-raw-io.md §7, PR3 gate).
  In other words this PowerShell value is the "answer" and the Rust value is "under test".

  Reference docs:
    docs/v2-test-infrastructure.md §2  (redundant hash oracle)
    docs/v2-checkpoint-format.md   §5  (integrity verification)
    docs/v2-raw-io.md              §3  (sector alignment)

  Requires an administrator PowerShell (raw disk handle).

.PARAMETER DiskNumber
  Target disk number (Number from Get-Disk). Note: it changes on every reboot, check it right before calling.

.PARAMETER StartLba
  Starting logical sector (0-based).

.PARAMETER LengthSectors
  Number of sectors to hash.

.PARAMETER SectorSize
  Logical sector size (bytes). If omitted, queried from Get-Disk's LogicalSectorSize. Usually 512 or 4096.

.PARAMETER AsObject
  Returns a PSCustomObject (DiskNumber/StartLba/LengthSectors/SectorSize/Sha256/Bytes) instead of the hash string.
  vhd-matrix.ps1 dot-sources this function when generating the manifest.

.EXAMPLE
  .\scripts\hash-region.ps1 -DiskNumber 2 -StartLba 2048 -LengthSectors 409600

.EXAMPLE
  # Reuse only the function from another script
  . .\scripts\hash-region.ps1
  $h = Get-RawRegionHash -DiskNumber 2 -StartLba 2048 -LengthSectors 2048 -SectorSize 512
#>

[CmdletBinding()]
param(
    [int]$DiskNumber = -1,

    [long]$StartLba = -1,

    [long]$LengthSectors = 0,

    [ValidateSet(512, 4096)]
    [int]$SectorSize = 0,

    [switch]$AsObject
)

$ErrorActionPreference = "Stop"

function Assert-Admin {
    $current = [Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = New-Object Security.Principal.WindowsPrincipal($current)
    if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
        throw "This script must be run from an administrator PowerShell (raw disk handle)."
    }
}

<#
  Computes the SHA256 of a raw disk range. read-only.
  Sector alignment (docs/v2-raw-io.md §3): start position and read size are both sector multiples. StartLba/LengthSectors
  are in sectors, so they are aligned automatically. The chunk is 1 MiB rounded down to a sector multiple.
#>
function Get-RawRegionHash {
    [CmdletBinding()]
    param(
        [Parameter(Mandatory = $true)][int]$DiskNumber,
        [Parameter(Mandatory = $true)][long]$StartLba,
        [Parameter(Mandatory = $true)][long]$LengthSectors,
        [int]$SectorSize = 0
    )

    Assert-Admin

    # Determine the sector size
    if ($SectorSize -le 0) {
        $disk = Get-Disk -Number $DiskNumber
        if ($null -eq $disk) { throw "Disk number $DiskNumber not found." }
        $SectorSize = [int]$disk.LogicalSectorSize
        if ($SectorSize -le 0) { $SectorSize = 512 }
    }

    $totalBytes = $LengthSectors * $SectorSize
    $startByte = $StartLba * $SectorSize

    # Chunk: 1 MiB rounded down to a sector multiple (at least 1 sector)
    $chunkBytes = [math]::Floor(1MB / $SectorSize) * $SectorSize
    if ($chunkBytes -lt $SectorSize) { $chunkBytes = $SectorSize }

    $path = "\\.\PhysicalDrive$DiskNumber"

    # read-only + FileShare ReadWrite (coexists with enumeration tools). Never requests Write access.
    $fs = $null
    $sha = [System.Security.Cryptography.SHA256]::Create()
    try {
        $fs = New-Object System.IO.FileStream(
            $path,
            [System.IO.FileMode]::Open,
            [System.IO.FileAccess]::Read,
            [System.IO.FileShare]::ReadWrite,
            [int]$chunkBytes,
            [System.IO.FileOptions]::None
        )
        $fs.Position = $startByte

        $buffer = New-Object byte[] ([int]$chunkBytes)
        [long]$remaining = $totalBytes

        while ($remaining -gt 0) {
            $want = [int][math]::Min($chunkBytes, $remaining)
            # Raw device: read size must be a sector multiple. want stays a sector multiple (computed above).
            [int]$got = 0
            [int]$offset = 0
            # Loop to handle partial transfers within one chunk (raw-io §2.3)
            while ($offset -lt $want) {
                $n = $fs.Read($buffer, $offset, $want - $offset)
                if ($n -le 0) {
                    throw "Unexpected early EOF/0-byte read (position=$($fs.Position), want=$want). The range may go past the end of the disk."
                }
                $offset += $n
            }
            $got = $offset
            [void]$sha.TransformBlock($buffer, 0, $got, $null, 0)
            $remaining -= $got
        }

        [void]$sha.TransformFinalBlock((New-Object byte[] 0), 0, 0)
        $hashHex = ([System.BitConverter]::ToString($sha.Hash)).Replace("-", "").ToLowerInvariant()

        return [PSCustomObject]@{
            DiskNumber    = $DiskNumber
            StartLba      = $StartLba
            LengthSectors = $LengthSectors
            SectorSize    = $SectorSize
            Bytes         = $totalBytes
            Sha256        = $hashHex
        }
    }
    finally {
        if ($null -ne $fs) { $fs.Dispose() }
        $sha.Dispose()
    }
}

# Only acts as a CLI when run directly as a script (when dot-sourced, only the function is loaded)
if ($MyInvocation.InvocationName -ne '.') {
    if ($DiskNumber -lt 0 -or $StartLba -lt 0 -or $LengthSectors -lt 1) {
        throw "DiskNumber, StartLba and LengthSectors must be specified."
    }
    $result = Get-RawRegionHash -DiskNumber $DiskNumber -StartLba $StartLba `
        -LengthSectors $LengthSectors -SectorSize $SectorSize
    if ($AsObject) {
        $result
    }
    else {
        Write-Host "disk=$($result.DiskNumber) lba=$($result.StartLba) sectors=$($result.LengthSectors) sectorSize=$($result.SectorSize) bytes=$($result.Bytes)" -ForegroundColor Cyan
        Write-Host "SHA256 = $($result.Sha256)" -ForegroundColor Green
    }
}
