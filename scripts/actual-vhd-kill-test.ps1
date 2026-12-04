<#
.SYNOPSIS
  Tests the kill/resume paths of the Parq MBR/GPT move engine on a real file-backed VHD.

.DESCRIPTION
  Creates a new 64 MiB VHD with the built-in Windows diskpart, without the Hyper-V PowerShell module.
  Raw writes are only allowed on the disk whose file path, size and system/boot status were verified right after creation.
  Kills and resumes the process for non-overlapping moves, the last chunk boundary, left/right overlaps, after flush but
  before checkpoint, and before/after the partition table write. Checks an independent SHA256 and the Windows partition
  re-enumeration result. The VHD is always detached on exit.

.PARAMETER OutDir
  Directory for the VHD and checkpoints. Defaults to the repository's test-vhds directory.
#>

[CmdletBinding()]
param(
    [string]$OutDir,
    [ValidateSet("MBR", "GPT")]
    [string]$PartitionStyle = "MBR"
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

if ([string]::IsNullOrWhiteSpace($OutDir)) {
    $OutDir = Join-Path $PSScriptRoot "..\test-vhds"
}

$VhdSizeBytes = 64MB
$MaxGuardBytes = 128MB
$TestSectorSize = 512
$PartitionSizeBytes = 8MB
$PartitionLengthSectors = [long]($PartitionSizeBytes / $TestSectorSize)

function Assert-Admin {
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = [Security.Principal.WindowsPrincipal]::new($identity)
    if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
        throw "Must be run from an administrator PowerShell."
    }
}

function Invoke-DiskPart {
    param([Parameter(Mandatory)][string[]]$Commands)

    @($Commands) + "exit" | diskpart.exe
    if ($LASTEXITCODE -ne 0) {
        throw "diskpart failed: exit=$LASTEXITCODE"
    }
}

function Get-ValidatedTestDisk {
    param([Parameter(Mandatory)][string]$VhdPath)

    $image = Get-DiskImage -ImagePath $VhdPath
    if (-not $image.Attached) {
        throw "The test VHD is not attached: $VhdPath"
    }
    $disks = @($image | Get-Disk)
    if ($disks.Count -ne 1) {
        throw "Not exactly one disk is attached to the test VHD."
    }
    $disk = $disks[0]
    if ($disk.IsSystem -or $disk.IsBoot -or $disk.IsReadOnly) {
        throw "Guard violation: cannot test on a system/boot/read-only disk."
    }
    if ([long]$disk.Size -ne $VhdSizeBytes -or [long]$disk.Size -gt $MaxGuardBytes) {
        throw "Guard violation: unexpected test disk size: $($disk.Size)"
    }
    if (-not [string]::Equals([string]$disk.Location, $VhdPath, [StringComparison]::OrdinalIgnoreCase)) {
        throw "Guard violation: disk Location differs from the created VHD path."
    }
    if ([string]$disk.BusType -ne "File Backed Virtual") {
        throw "Guard violation: not a file-backed virtual disk: $($disk.BusType)"
    }
    return $disk
}

function Remove-TestDriveLetter {
    param([Parameter(Mandatory)][int]$DiskNumber)

    $partition = Get-Partition -DiskNumber $DiskNumber | Select-Object -First 1
    $letter = [string]$partition.DriveLetter
    if ($letter -and $letter[0] -ne [char]0) {
        Remove-PartitionAccessPath -DiskNumber $DiskNumber `
            -PartitionNumber $partition.PartitionNumber -AccessPath "$letter`:\" -Confirm:$false
        Start-Sleep -Milliseconds 500
    }
}

function Assert-MovedPartition {
    param(
        [Parameter(Mandatory)][int]$DiskNumber,
        [Parameter(Mandatory)][long]$ExpectedStartLba,
        [Parameter(Mandatory)][string]$ExpectedSha256
    )

    Update-HostStorageCache
    $partitions = @(Get-Partition -DiskNumber $DiskNumber)
    if ($partitions.Count -ne 1) {
        throw "Unexpected partition count: $($partitions.Count)"
    }
    $expectedOffset = $ExpectedStartLba * $TestSectorSize
    if ([long]$partitions[0].Offset -ne $expectedOffset) {
        throw "Partition start offset mismatch: actual=$($partitions[0].Offset), expected=$expectedOffset"
    }
    if ([long]$partitions[0].Size -ne $PartitionSizeBytes) {
        throw "Partition size mismatch: $($partitions[0].Size)"
    }
    $hash = Get-RawRegionHash -DiskNumber $DiskNumber -StartLba $ExpectedStartLba `
        -LengthSectors $PartitionLengthSectors -SectorSize $TestSectorSize
    if ($hash.Sha256 -ne $ExpectedSha256) {
        throw "Independent SHA256 mismatch: actual=$($hash.Sha256), expected=$ExpectedSha256"
    }
}

function Invoke-KillResumeMove {
    param(
        [Parameter(Mandatory)][string]$Name,
        [Parameter(Mandatory)][int]$DiskNumber,
        [Parameter(Mandatory)][long]$SourceLba,
        [Parameter(Mandatory)][long]$DestinationLba,
        [Parameter(Mandatory)][long]$KillAt,
        [ValidateSet("before_cursor", "after_cursor")]
        [string]$KillPhase = "after_cursor",
        [Parameter(Mandatory)][string]$CheckpointPath,
        [Parameter(Mandatory)][string]$ExpectedSha256,
        [Parameter(Mandatory)][string]$MoveRegionExe,
        [Parameter(Mandatory)][string]$MovePartExe
    )

    Remove-TestDriveLetter -DiskNumber $DiskNumber
    & $MoveRegionExe $DiskNumber $MaxGuardBytes $SourceLba $DestinationLba `
        $PartitionLengthSectors $CheckpointPath $KillAt $KillPhase
    $killExit = $LASTEXITCODE
    if ($killExit -eq 0) {
        throw "$Name`: the process did not exit at the kill point."
    }
    & $MovePartExe $DiskNumber $MaxGuardBytes $SourceLba $DestinationLba $CheckpointPath
    if ($LASTEXITCODE -ne 0) {
        throw "$Name`: move_partition resume failed: exit=$LASTEXITCODE"
    }
    Assert-MovedPartition -DiskNumber $DiskNumber -ExpectedStartLba $DestinationLba `
        -ExpectedSha256 $ExpectedSha256
    Write-Host "[PASS] $Name" -ForegroundColor Green
}

function Invoke-TableKillResumeMove {
    param(
        [Parameter(Mandatory)][string]$Name,
        [Parameter(Mandatory)][int]$DiskNumber,
        [Parameter(Mandatory)][long]$SourceLba,
        [Parameter(Mandatory)][long]$DestinationLba,
        [ValidateSet("before_table_write", "after_gpt_backup", "after_gpt_primary_entries", "after_table_write")]
        [Parameter(Mandatory)][string]$KillPhase,
        [Parameter(Mandatory)][string]$CheckpointPath,
        [Parameter(Mandatory)][string]$ExpectedSha256,
        [Parameter(Mandatory)][string]$MovePartExe
    )

    Remove-TestDriveLetter -DiskNumber $DiskNumber
    & $MovePartExe $DiskNumber $MaxGuardBytes $SourceLba $DestinationLba $CheckpointPath $KillPhase
    $killExit = $LASTEXITCODE
    if ($killExit -eq 0) {
        throw "$Name`: the process did not exit at the table kill point."
    }
    & $MovePartExe $DiskNumber $MaxGuardBytes $SourceLba $DestinationLba $CheckpointPath
    if ($LASTEXITCODE -ne 0) {
        throw "$Name`: table recovery failed: exit=$LASTEXITCODE"
    }
    Assert-MovedPartition -DiskNumber $DiskNumber -ExpectedStartLba $DestinationLba `
        -ExpectedSha256 $ExpectedSha256
    Write-Host "[PASS] $Name" -ForegroundColor Green
}

function Assert-ChangedCheckpointRejectedWithoutWrites {
    param(
        [Parameter(Mandatory)][int]$DiskNumber,
        [Parameter(Mandatory)][long]$SourceLba,
        [Parameter(Mandatory)][long]$DestinationLba,
        [Parameter(Mandatory)][string]$CheckpointPath,
        [Parameter(Mandatory)][string]$ExpectedSourceSha256,
        [Parameter(Mandatory)][string]$RawWriteExe,
        [Parameter(Mandatory)][string]$MoveRegionExe
    )

    Remove-TestDriveLetter -DiskNumber $DiskNumber
    & $MoveRegionExe $DiskNumber $MaxGuardBytes $SourceLba $DestinationLba `
        $PartitionLengthSectors $CheckpointPath 4 after_cursor
    if ($LASTEXITCODE -eq 0) {
        throw "changed-checkpoint guard: the process did not exit at the kill point."
    }

    & $RawWriteExe $DiskNumber $MaxGuardBytes $DestinationLba 1
    if ($LASTEXITCODE -ne 0) {
        throw "changed-checkpoint guard: failed to tamper with the destination"
    }

    $unionStart = [Math]::Min($SourceLba, $DestinationLba)
    $unionEnd = [Math]::Max(
        $SourceLba + $PartitionLengthSectors,
        $DestinationLba + $PartitionLengthSectors
    )
    $before = Get-RawRegionHash -DiskNumber $DiskNumber -StartLba $unionStart `
        -LengthSectors ($unionEnd - $unionStart) -SectorSize $TestSectorSize

    & $MoveRegionExe $DiskNumber $MaxGuardBytes $SourceLba $DestinationLba `
        $PartitionLengthSectors $CheckpointPath
    if ($LASTEXITCODE -eq 0) {
        throw "changed-checkpoint guard: resuming with a changed snapshot was not refused."
    }

    $after = Get-RawRegionHash -DiskNumber $DiskNumber -StartLba $unionStart `
        -LengthSectors ($unionEnd - $unionStart) -SectorSize $TestSectorSize
    if ($after.Sha256 -ne $before.Sha256) {
        throw "changed-checkpoint guard: the refused resume changed disk data."
    }
    Assert-MovedPartition -DiskNumber $DiskNumber -ExpectedStartLba $SourceLba `
        -ExpectedSha256 $ExpectedSourceSha256
    Write-Host "[PASS] changed checkpoint rejected before additional writes" -ForegroundColor Green
}

function Assert-ReservedRegionRejected {
    param(
        [Parameter(Mandatory)][int]$DiskNumber,
        [Parameter(Mandatory)][long]$SourceLba,
        [Parameter(Mandatory)][string]$CheckpointPath,
        [Parameter(Mandatory)][string]$ExpectedSha256,
        [Parameter(Mandatory)][string]$MovePartExe
    )

    $reservedBefore = Get-RawRegionHash -DiskNumber $DiskNumber -StartLba 0 `
        -LengthSectors 2048 -SectorSize $TestSectorSize
    & $MovePartExe $DiskNumber $MaxGuardBytes $SourceLba 0 $CheckpointPath
    if ($LASTEXITCODE -eq 0) {
        throw "reserved-region guard: a move request to LBA 0 was not refused."
    }
    $reservedAfter = Get-RawRegionHash -DiskNumber $DiskNumber -StartLba 0 `
        -LengthSectors 2048 -SectorSize $TestSectorSize
    if ($reservedAfter.Sha256 -ne $reservedBefore.Sha256) {
        throw "reserved-region guard: the refused request changed the reserved area."
    }
    Assert-MovedPartition -DiskNumber $DiskNumber -ExpectedStartLba $SourceLba `
        -ExpectedSha256 $ExpectedSha256
    Write-Host "[PASS] reserved-region LBA 0 rejected without writes" -ForegroundColor Green
}

Assert-Admin

$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
$outPath = (New-Item -ItemType Directory -Path $OutDir -Force).FullName
$runId = "{0}-{1}" -f (Get-Date -Format "yyyyMMdd-HHmmss"), $PID
$vhdPath = Join-Path $outPath "actual-kill-$runId.vhd"
$checkpointDir = Join-Path $outPath "actual-kill-$runId"
New-Item -ItemType Directory -Path $checkpointDir | Out-Null

$cargo = Get-Command cargo -ErrorAction SilentlyContinue
if ($null -eq $cargo) {
    $fallback = Join-Path $env:USERPROFILE ".cargo\bin\cargo.exe"
    if (-not (Test-Path -LiteralPath $fallback)) {
        throw "cargo not found."
    }
    $cargoPath = $fallback
}
else {
    $cargoPath = $cargo.Source
}

$manifestPath = Join-Path $repoRoot "src-tauri\Cargo.toml"
& $cargoPath build --manifest-path $manifestPath --example raw_write --example move_region --example move_part
if ($LASTEXITCODE -ne 0) {
    throw "Failed to build the kill-test example: exit=$LASTEXITCODE"
}

$exampleDir = Join-Path $repoRoot "src-tauri\target\debug\examples"
$rawWriteExe = Join-Path $exampleDir "raw_write.exe"
$moveRegionExe = Join-Path $exampleDir "move_region.exe"
$movePartExe = Join-Path $exampleDir "move_part.exe"

. (Join-Path $PSScriptRoot "hash-region.ps1")

$attached = $false
try {
    if (Test-Path -LiteralPath $vhdPath) {
        throw "Safety stop: the new VHD path already exists: $vhdPath"
    }
    Invoke-DiskPart -Commands @(
        "create vdisk file=`"$vhdPath`" maximum=64 type=expandable",
        "select vdisk file=`"$vhdPath`"",
        "attach vdisk"
    )
    $attached = $true
    Start-Sleep -Seconds 1

    $disk = Get-ValidatedTestDisk -VhdPath $vhdPath
    $diskNumber = [int]$disk.Number
    Invoke-DiskPart -Commands @(
        "select disk $diskNumber",
        "clean",
        "convert $($PartitionStyle.ToLowerInvariant())",
        "create partition primary offset=1024 size=8"
    )
    Start-Sleep -Seconds 1

    $disk = Get-ValidatedTestDisk -VhdPath $vhdPath
    $partitions = @(Get-Partition -DiskNumber $diskNumber)
    if ($partitions.Count -ne 1 -or [long]$partitions[0].Offset -ne 1MB -or `
        [long]$partitions[0].Size -ne $PartitionSizeBytes) {
        throw "Initial $PartitionStyle test layout verification failed"
    }

    $env:PARQ_ENABLE_V2_DESTRUCTIVE = "1"
    $env:PARQ_DEV_ALLOW_INTERNAL_DISKS = "1"

    $initialLba = 2048L
    & $rawWriteExe $diskNumber $MaxGuardBytes $initialLba $PartitionLengthSectors
    if ($LASTEXITCODE -ne 0) {
        throw "Initial pattern write failed: exit=$LASTEXITCODE"
    }
    $seedHash = Get-RawRegionHash -DiskNumber $diskNumber -StartLba $initialLba `
        -LengthSectors $PartitionLengthSectors -SectorSize $TestSectorSize

    Invoke-KillResumeMove -Name "non-overlap kill@3" -DiskNumber $diskNumber `
        -SourceLba 2048 -DestinationLba 32768 -KillAt 3 `
        -CheckpointPath (Join-Path $checkpointDir "non-overlap.json") `
        -ExpectedSha256 $seedHash.Sha256 -MoveRegionExe $moveRegionExe -MovePartExe $movePartExe
    Invoke-KillResumeMove -Name "last-chunk boundary kill@8" -DiskNumber $diskNumber `
        -SourceLba 32768 -DestinationLba 65536 -KillAt 8 `
        -CheckpointPath (Join-Path $checkpointDir "last-chunk.json") `
        -ExpectedSha256 $seedHash.Sha256 -MoveRegionExe $moveRegionExe -MovePartExe $movePartExe
    Invoke-KillResumeMove -Name "overlap-left forward kill@4" -DiskNumber $diskNumber `
        -SourceLba 65536 -DestinationLba 57344 -KillAt 4 `
        -CheckpointPath (Join-Path $checkpointDir "overlap-left.json") `
        -ExpectedSha256 $seedHash.Sha256 -MoveRegionExe $moveRegionExe -MovePartExe $movePartExe
    Invoke-KillResumeMove -Name "overlap-right backward kill@4" -DiskNumber $diskNumber `
        -SourceLba 57344 -DestinationLba 65536 -KillAt 4 `
        -CheckpointPath (Join-Path $checkpointDir "overlap-right.json") `
        -ExpectedSha256 $seedHash.Sha256 -MoveRegionExe $moveRegionExe -MovePartExe $movePartExe
    Invoke-KillResumeMove -Name "small-overlap-right before-cursor kill@4" -DiskNumber $diskNumber `
        -SourceLba 65536 -DestinationLba 66560 -KillAt 4 -KillPhase "before_cursor" `
        -CheckpointPath (Join-Path $checkpointDir "before-cursor-right.json") `
        -ExpectedSha256 $seedHash.Sha256 -MoveRegionExe $moveRegionExe -MovePartExe $movePartExe
    Invoke-KillResumeMove -Name "small-overlap-left before-cursor kill@4" -DiskNumber $diskNumber `
        -SourceLba 66560 -DestinationLba 65536 -KillAt 4 -KillPhase "before_cursor" `
        -CheckpointPath (Join-Path $checkpointDir "before-cursor-left.json") `
        -ExpectedSha256 $seedHash.Sha256 -MoveRegionExe $moveRegionExe -MovePartExe $movePartExe
    $scenarioCount = 8
    if ($PartitionStyle -eq "GPT") {
        Invoke-TableKillResumeMove -Name "after backup GPT write" -DiskNumber $diskNumber `
            -SourceLba 65536 -DestinationLba 32768 -KillPhase "after_gpt_backup" `
            -CheckpointPath (Join-Path $checkpointDir "after-gpt-backup.json") `
            -ExpectedSha256 $seedHash.Sha256 -MovePartExe $movePartExe
        Invoke-TableKillResumeMove -Name "after primary GPT entries write" -DiskNumber $diskNumber `
            -SourceLba 32768 -DestinationLba 65536 -KillPhase "after_gpt_primary_entries" `
            -CheckpointPath (Join-Path $checkpointDir "after-gpt-primary-entries.json") `
            -ExpectedSha256 $seedHash.Sha256 -MovePartExe $movePartExe
        $scenarioCount = 10
    }
    Invoke-TableKillResumeMove -Name "before $PartitionStyle table write" -DiskNumber $diskNumber `
        -SourceLba 65536 -DestinationLba 32768 -KillPhase "before_table_write" `
        -CheckpointPath (Join-Path $checkpointDir "before-table-write.json") `
        -ExpectedSha256 $seedHash.Sha256 -MovePartExe $movePartExe
    Invoke-TableKillResumeMove -Name "after $PartitionStyle table write" -DiskNumber $diskNumber `
        -SourceLba 32768 -DestinationLba 65536 -KillPhase "after_table_write" `
        -CheckpointPath (Join-Path $checkpointDir "after-table-write.json") `
        -ExpectedSha256 $seedHash.Sha256 -MovePartExe $movePartExe

    Assert-ReservedRegionRejected -DiskNumber $diskNumber -SourceLba 65536 `
        -CheckpointPath (Join-Path $checkpointDir "reserved-region-rejected.json") `
        -ExpectedSha256 $seedHash.Sha256 -MovePartExe $movePartExe

    Assert-ChangedCheckpointRejectedWithoutWrites -DiskNumber $diskNumber `
        -SourceLba 65536 -DestinationLba 57344 `
        -CheckpointPath (Join-Path $checkpointDir "changed-checkpoint.json") `
        -ExpectedSourceSha256 $seedHash.Sha256 -RawWriteExe $rawWriteExe `
        -MoveRegionExe $moveRegionExe

    Write-Host "`nactual $PartitionStyle VHD test: $scenarioCount kill/resume + 2 guards passed, 0 failed" -ForegroundColor Green
    Write-Host "VHD: $vhdPath"
    Write-Host "SHA256: $($seedHash.Sha256)"
}
finally {
    if ($attached) {
        try {
            Invoke-DiskPart -Commands @(
                "select vdisk file=`"$vhdPath`"",
                "detach vdisk"
            )
        }
        catch {
            Write-Warning "Failed to detach the test VHD: $($_.Exception.Message)"
        }
    }
}
