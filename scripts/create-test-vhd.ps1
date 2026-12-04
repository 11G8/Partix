<#
.SYNOPSIS
  Creates a VHDX for Parq integration tests.

.DESCRIPTION
  Creates a dynamically expanding VHDX at the given path, initializes it as GPT, then
  sets up several partition scenarios (FAT32 / exFAT / NTFS / unallocated).
  Never touches a real physical disk.

  Must be run from an administrator PowerShell.

.PARAMETER Path
  VHDX file path. Default: $env:USERPROFILE\parq-test.vhdx

.PARAMETER SizeGB
  VHDX size (GB). Default: 10

.EXAMPLE
  .\scripts\create-test-vhd.ps1 -Path "$env:USERPROFILE\parq-test.vhdx" -SizeGB 10
#>

[CmdletBinding()]
param(
    [string]$Path = "$env:USERPROFILE\parq-test.vhdx",
    [int]$SizeGB = 10
)

$ErrorActionPreference = "Stop"

# Admin rights check
$current = [Security.Principal.WindowsIdentity]::GetCurrent()
$principal = New-Object Security.Principal.WindowsPrincipal($current)
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    Write-Error "This script must be run from an administrator PowerShell."
    exit 1
}

# Safety guard: refuse physical drive paths
if ($Path -match '^\\\\\.\\PhysicalDrive\d+$' -or $Path -match '^[a-zA-Z]:\\?$') {
    Write-Error "Physical drive paths are not allowed. Specify a file path."
    exit 1
}

if (Test-Path $Path) {
    Write-Warning "File already exists: $Path"
    $confirm = Read-Host "Overwrite? (type yes)"
    if ($confirm -ne "yes") {
        Write-Host "Cancelled."
        exit 0
    }
    Remove-Item -Path $Path -Force
}

Write-Host "Creating VHDX: $Path ($SizeGB GB)" -ForegroundColor Cyan

$sizeBytes = $SizeGB * 1GB
$vhd = New-VHD -Path $Path -SizeBytes $sizeBytes -Dynamic

Write-Host "Mounting VHDX..." -ForegroundColor Cyan
$mounted = Mount-VHD -Path $Path -PassThru
$disk = $mounted | Get-Disk

Write-Host "Disk number: $($disk.Number) / friendly name: $($disk.FriendlyName)" -ForegroundColor Green
Write-Host "  Note: this disk number changes every time, don't hardcode it."

# Initialize as GPT
Initialize-Disk -Number $disk.Number -PartitionStyle GPT -Confirm:$false

# Scenario: FAT32 1GB, exFAT 2GB, NTFS 3GB, rest unallocated
Write-Host "Creating partitions..." -ForegroundColor Cyan

$p1 = New-Partition -DiskNumber $disk.Number -Size 1GB -AssignDriveLetter
Format-Volume -DriveLetter $p1.DriveLetter -FileSystem FAT32 -NewFileSystemLabel "PARQ-FAT32" -Confirm:$false | Out-Null
Write-Host "  [1] FAT32 1GB → $($p1.DriveLetter):" -ForegroundColor Green

$p2 = New-Partition -DiskNumber $disk.Number -Size 2GB -AssignDriveLetter
Format-Volume -DriveLetter $p2.DriveLetter -FileSystem exFAT -NewFileSystemLabel "PARQ-EXFAT" -Confirm:$false | Out-Null
Write-Host "  [2] exFAT 2GB → $($p2.DriveLetter):" -ForegroundColor Green

$p3 = New-Partition -DiskNumber $disk.Number -Size 3GB -AssignDriveLetter
Format-Volume -DriveLetter $p3.DriveLetter -FileSystem NTFS -NewFileSystemLabel "PARQ-NTFS" -Confirm:$false | Out-Null
Write-Host "  [3] NTFS 3GB → $($p3.DriveLetter):" -ForegroundColor Green

Write-Host ""
Write-Host "Done." -ForegroundColor Green
Write-Host "Disk number: $($disk.Number)"
Write-Host "VHDX path: $Path"
Write-Host ""
Write-Host "To unmount after testing: Dismount-VHD -Path '$Path'"
