// IPC wrappers for destructive (write) operations.
// Maps 1:1 to backend commands::write::*. The plan/execute split is the core of the safety model:
// the frontend gets a plan, asks the user to confirm it, and only then calls execute_*_dangerous.

import { invoke } from "@tauri-apps/api/core";
import type {
  ConvertDiskPlan,
  CreatePartitionPlan,
  DeletePartitionPlan,
  DismountPlan,
  FileSystemKind,
  FormatPartitionPlan,
  MovePartitionPlan,
  MovePartitionResult,
  ResizeLimits,
  PartitionDetails,
  PartitionStyle,
  ResizePartitionPlan,
  SetDriveLetterPlan,
  SetLabelPlan,
  SizeRequest,
  WipeDiskPlan,
} from "../types";

export async function planCreatePartition(
  diskId: string,
  sizeRequest: SizeRequest,
  fileSystem: FileSystemKind,
  label: string | null,
  /** Where to create it (bytes from the disk start); null lets Windows pick. */
  offsetBytes: number | null = null,
): Promise<CreatePartitionPlan> {
  return invoke<CreatePartitionPlan>("plan_create_partition", {
    diskId,
    sizeRequest,
    fileSystem,
    label,
    offsetBytes,
  });
}

export async function executeCreatePartition(
  plan: CreatePartitionPlan,
): Promise<void> {
  await invoke("execute_create_partition_dangerous", { plan });
}

export async function planSetLabel(
  diskId: string,
  partitionId: string,
  newLabel: string,
): Promise<SetLabelPlan> {
  return invoke<SetLabelPlan>("plan_set_label", {
    diskId,
    partitionId,
    newLabel,
  });
}

export async function executeSetLabel(plan: SetLabelPlan): Promise<void> {
  await invoke("execute_set_label_dangerous", { plan });
}

export async function planDeletePartition(
  diskId: string,
  partitionId: string,
): Promise<DeletePartitionPlan> {
  return invoke<DeletePartitionPlan>("plan_delete_partition", {
    diskId,
    partitionId,
  });
}

export async function executeDeletePartition(
  plan: DeletePartitionPlan,
): Promise<void> {
  await invoke("execute_delete_partition_dangerous", { plan });
}

export async function planDismount(
  diskId: string,
  partitionId: string,
): Promise<DismountPlan> {
  return invoke<DismountPlan>("plan_dismount", { diskId, partitionId });
}

export async function executeDismount(plan: DismountPlan): Promise<void> {
  await invoke("execute_dismount_dangerous", { plan });
}

export async function getResizeLimits(
  diskId: string,
  partitionId: string,
): Promise<ResizeLimits> {
  return invoke<ResizeLimits>("get_resize_limits", { diskId, partitionId });
}

export async function planResizePartition(
  diskId: string,
  partitionId: string,
  newSizeBytes: number,
): Promise<ResizePartitionPlan> {
  return invoke<ResizePartitionPlan>("plan_resize_partition", {
    diskId,
    partitionId,
    newSizeBytes,
  });
}

export async function executeResizePartition(
  plan: ResizePartitionPlan,
): Promise<void> {
  await invoke("execute_resize_partition_dangerous", { plan });
}

// ===== Maintenance: format, drive letter, wipe disk, MBR/GPT conversion, details =====

export async function planFormatPartition(
  diskId: string,
  partitionId: string,
  fileSystem: FileSystemKind,
  label: string | null,
): Promise<FormatPartitionPlan> {
  return invoke<FormatPartitionPlan>("plan_format_partition", {
    diskId,
    partitionId,
    fileSystem,
    label,
  });
}

export async function executeFormatPartition(plan: FormatPartitionPlan): Promise<void> {
  await invoke("execute_format_partition_dangerous", { plan });
}

/** Drive letters C–Z that no volume, optical drive or network drive uses. */
export async function getFreeDriveLetters(): Promise<string[]> {
  return invoke<string[]>("get_free_drive_letters");
}

export async function planSetDriveLetter(
  diskId: string,
  partitionId: string,
  newLetter: string,
): Promise<SetDriveLetterPlan> {
  return invoke<SetDriveLetterPlan>("plan_set_drive_letter", {
    diskId,
    partitionId,
    newLetter,
  });
}

export async function executeSetDriveLetter(plan: SetDriveLetterPlan): Promise<void> {
  await invoke("execute_set_drive_letter_dangerous", { plan });
}

export async function planWipeDisk(
  diskId: string,
  partitionStyle: PartitionStyle,
  secure: boolean,
): Promise<WipeDiskPlan> {
  return invoke<WipeDiskPlan>("plan_wipe_disk", { diskId, partitionStyle, secure });
}

export async function executeWipeDisk(plan: WipeDiskPlan): Promise<void> {
  await invoke("execute_wipe_disk_dangerous", { plan });
}

export async function planConvertDisk(
  diskId: string,
  targetStyle: PartitionStyle,
): Promise<ConvertDiskPlan> {
  return invoke<ConvertDiskPlan>("plan_convert_disk", { diskId, targetStyle });
}

export async function executeConvertDisk(plan: ConvertDiskPlan): Promise<void> {
  await invoke("execute_convert_disk_dangerous", { plan });
}

export async function getPartitionDetails(
  diskId: string,
  partitionId: string,
): Promise<PartitionDetails> {
  return invoke<PartitionDetails>("get_partition_details", { diskId, partitionId });
}

// ===== V2 partition move (behind the alpha gate) =====

/** Whether the V2 destructive alpha gate is on. The UI uses it to decide whether to show move controls. */
export async function v2DestructiveEnabled(): Promise<boolean> {
  return invoke<boolean>("v2_destructive_enabled");
}

export async function planMovePartition(
  diskId: string,
  partitionId: string,
  newStartBytes: number,
): Promise<MovePartitionPlan> {
  return invoke<MovePartitionPlan>("plan_move_partition", {
    diskId,
    partitionId,
    newStartBytes,
  });
}

export async function executeMovePartition(
  diskId: string,
  partitionId: string,
  newStartBytes: number,
): Promise<MovePartitionResult> {
  return invoke<MovePartitionResult>("execute_move_partition_dangerous", {
    diskId,
    partitionId,
    newStartBytes,
  });
}
