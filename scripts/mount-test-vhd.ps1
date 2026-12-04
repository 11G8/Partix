<#
.SYNOPSIS
  Mounts / unmounts the Parq test VHDX.

.DESCRIPTION
  -Action Mount : attaches the given VHDX.
  -Action Dismount : detach.

  Must be run from an administrator PowerShell.

.EXAMPLE
  .\scripts\mount-test-vhd.ps1 -Path "$env:USERPROFILE\parq-test.vhdx" -Action Mount
  .\scripts\mount-test-vhd.ps1 -Path "$env:USERPROFILE\parq-test.vhdx" -Action Dismount
#>

[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$Path,

    [ValidateSet("Mount", "Dismount")]
    [string]$Action = "Mount"
)

$ErrorActionPreference = "Stop"

$current = [Security.Principal.WindowsIdentity]::GetCurrent()
$principal = New-Object Security.Principal.WindowsPrincipal($current)
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    Write-Error "This script must be run from an administrator PowerShell."
    exit 1
}

if (-not (Test-Path $Path)) {
    Write-Error "File not found: $Path"
    exit 1
}

switch ($Action) {
    "Mount" {
        $mounted = Mount-VHD -Path $Path -PassThru
        $disk = $mounted | Get-Disk
        Write-Host "Mounted. Disk number: $($disk.Number)" -ForegroundColor Green
    }
    "Dismount" {
        Dismount-VHD -Path $Path
        Write-Host "Unmounted: $Path" -ForegroundColor Green
    }
}
