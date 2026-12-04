# Parq WinPE offline system partition move

Only use this flow when you need to **move the start LBA** of the NTFS partition Windows is currently running from.
A regular C: resize that only changes the end boundary is done in Windows with Parq's `Resize` feature.

At this stage it is for developer/VM testing. It only runs when GPT, BitLocker fully off, a separate checkpoint disk,
and the exact fingerprints of both disks all check out. In WinPE you also have to type the confirmation phrase again.

## Preparation

Install the Windows ADK and the WinPE add-on of the same version. An ARM64 VM needs both ARM64 WinPE and
an ARM64 `offline_system_move.exe`. The ISO builder checks the PE machine value of the executable
and stops if the architecture differs.

To build the executable automatically as well, you need the Rust MSVC toolchain for the target architecture and
Visual Studio Build Tools. The ISO builder finds the install with `vswhere.exe` and loads `vcvarsall.bat`. If you pass an
already built executable with `-OfflineBinaryPath`, these two build tools are not needed.

The checkpoint volume must be on a **different physical disk** from the move target. In a VM, creating one NTFS volume
on a small second GPT virtual disk is recommended. The request, state and checkpoint files are all stored on this
external volume. A partition inside the target disk or WinPE's `X:` RAM drive cannot be used.

## 1. Create the request

Run it from an administrator PowerShell before any shrink or move. The numbers below are examples and must be
calculated for your actual partition layout.

```powershell
.\scripts\new-offline-system-move-request.ps1 `
  -SourceDriveLetter C `
  -NewStartBytes 272629760 `
  -ExpectedSourceSizeAfterBytes 53687091200 `
  -CheckpointDriveLetter R
```

The script makes no partition changes to the disk; it only creates `R:\Parq\request.json`. If the new area overlaps
another partition or the reserved area at the end of the GPT, it refuses to create the request. It also refuses if the
target and checkpoint are on the same physical disk, or if the checkpoint disk is a system/boot disk.

If C: needs to be shrunk, after creating the request use Parq's online resize to shrink it to exactly
`ExpectedSourceSizeAfterBytes`. The start LBA doesn't change at this step.
If the disk layout or target size changed after creating the request, don't use the old request: create a new one.

## 2. Build the ISO

Run it from an administrator PowerShell.

```powershell
.\scripts\build-winpe.ps1 -Architecture amd64
```

If you built the ARM64 binary separately, pass it like this.

```powershell
.\scripts\build-winpe.ps1 -Architecture arm64 `
  -OfflineBinaryPath C:\build\offline_system_move.exe
```

WinPE doesn't include the Visual C++ redistributable DLLs by default, so the executable must link the MSVC CRT
statically. When the ISO builder builds the executable itself, it applies `-C target-feature=+crt-static` automatically.
When passing `-OfflineBinaryPath`, use a binary built with the same option too. If the builder finds a dynamic
VC/UCRT runtime in the PE imports, it stops building the ISO.

The resulting ISO is created under `artifacts\winpe-<arch>-<timestamp>` by default. The builder only creates the ISO
and does not change USB, BCD or VM boot order.

## 3. Check and run in WinPE

When you boot from the ISO, the launcher looks for `\Parq\request.json` on each volume. It first checks the target and
checkpoint disk numbers, total size, model, serial, partition start LBA and size recorded in the request, then assigns
temporary drive letters to the source and checkpoint volumes. It only proceeds if the request file was actually read
from that checkpoint partition.

- If the source is `expectedSourceSizeBefore`, only `Preflight` is possible. Go back to Windows, shrink it to the planned
  size, then boot again.
- If the source is `expectedSourceSizeAfter`, you can choose `Preflight` or `Execute`.
- If it matches neither size, or the fingerprint differs, it stops.

To run it again manually, use the following command.

```powershell
powershell.exe -NoProfile -ExecutionPolicy Bypass `
  -File X:\Parq\Invoke-ParqOfflineMove.ps1 -Action Preflight

powershell.exe -NoProfile -ExecutionPolicy Bypass `
  -File X:\Parq\Invoke-ParqOfflineMove.ps1 -Action Execute
```

`Execute` locks and dismounts the source volume, then first completes the checkpoint-based copy, SHA-256 verification
and the GPT backup/primary update. Next it records the state as `patching_ntfs_boot`, re-checks the volume extent
pointing at the new start LBA, then locks and dismounts the volume and updates the hidden-sectors value of the
primary/backup NTFS boot sectors. This write uses relative offsets on the locked volume rather than a physical disk handle,
and both sectors are read back to verify their whole content matches the expected value.

If it is interrupted after the GPT update but before the NTFS stage, the data copy is not repeated. Running it again with the
same ISO and request verifies `offline-state.json`, the completed move checkpoint and the current GPT position together,
and resumes from `patching_ntfs_boot`. If the checkpoint's plan, chunk count, completion cursor and source SHA-256 don't
match exactly, or the current volume extent doesn't match the new start LBA and length, it stops without writing any boot
sector. On success the checkpoint becomes `done_boot_metadata` and the offline state becomes `done`.

## Backup rule before rebooting

During development, right before moving on to an actual WinPE boot or VM reboot, commit the working tree changes and
confirm the push to the remote succeeded. Then record the ISO SHA-256 and the VM snapshot state, and start the boot test.
