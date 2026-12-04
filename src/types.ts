// Domain types shared with the backend (Tauri commands).
//
// They must match the shape of the backend Rust structs (serde).
// When changing them, update both sides and verify the round-trip with integration tests.

export type BusType =
  | "USB"
  | "SD"
  | "MMC"
  | "IEEE1394"
  | "SATA"
  | "NVMe"
  | "SCSI"
  | "Virtual"
  | "Unknown";

export type PartitionStyle = "MBR" | "GPT" | "RAW";

export type FileSystemKind =
  | "NTFS"
  | "FAT32"
  | "exFAT"
  | "ReFS"
  | "EFI"
  | "Unknown";

export type BitLockerStatus =
  | "NotEncrypted"
  | "Encrypted"
  | "Unknown";

export interface Disk {
  /** Stable identifier (serial or disk ID). Do not use the disk number: it changes between boots. */
  id: string;
  number: number;
  model: string;
  serial: string | null;
  sizeBytes: number;
  busType: BusType;
  partitionStyle: PartitionStyle;
  isRemovable: boolean;
  isSystem: boolean;
  isReadOnly: boolean;
  partitions: Partition[];
  /** Whether the disk passes the backend safety V1 guard (honours the PARQ_DEV_ALLOW_INTERNAL_DISKS env var). */
  isWritableV1: boolean;
}

export interface Partition {
  id: string;
  index: number;
  /** Offset from the start of the disk */
  offsetBytes: number;
  sizeBytes: number;
  driveLetter: string | null;
  label: string | null;
  fileSystem: FileSystemKind;
  isBoot: boolean;
  isSystem: boolean;
  isHidden: boolean;
  bitlockerStatus: BitLockerStatus;
  /** True when mounted and in use: the primary signal for blocking writes in V1. */
  isInUse: boolean;
}

// ===== Destructive operation plan / parameter types: must match the backend partition module =====

// Matches backend partition::SizeRequest (serde rename_all = "camelCase").
export type SizeRequest =
  | { kind: "bytes"; value: number }
  | { kind: "useMaximum" };

export interface CreatePartitionPlan {
  disk: Disk;
  sizeRequest: SizeRequest;
  /** Start position (bytes, 1 MiB-aligned), or null when Windows picks the free space. */
  offsetBytes: number | null;
  fileSystem: FileSystemKind;
  label: string | null;
  initializeAsGpt: boolean;
  summary: string;
}

export interface SetLabelPlan {
  disk: Disk;
  partition: Partition;
  newLabel: string;
  summary: string;
}

export interface DeletePartitionPlan {
  disk: Disk;
  partition: Partition;
  /** Drive letter removed as the first step, if the partition has one. */
  driveLetter: string | null;
  summary: string;
}

export interface DismountPlan {
  disk: Disk;
  partition: Partition;
  driveLetter: string;
  summary: string;
}

export interface ResizeLimits {
  currentBytes: number;
  minBytes: number;
  maxBytes: number;
}

export interface ResizePartitionPlan {
  disk: Disk;
  partition: Partition;
  newSizeBytes: number;
  currentSizeBytes: number;
  minSupportedBytes: number;
  maxSupportedBytes: number;
  summary: string;
}

// ===== Maintenance plans: match backend partition::maintenance =====

export interface FormatPartitionPlan {
  disk: Disk;
  partition: Partition;
  fileSystem: FileSystemKind;
  label: string | null;
  summary: string;
}

export interface SetDriveLetterPlan {
  disk: Disk;
  partition: Partition;
  newLetter: string;
  summary: string;
}

export interface WipeDiskPlan {
  disk: Disk;
  partitionStyle: PartitionStyle;
  /** true = overwrite every sector with zeros (unrecoverable, slow); false = remove partitions only. */
  secure: boolean;
  summary: string;
}

export interface ConvertDiskPlan {
  disk: Disk;
  targetStyle: PartitionStyle;
  summary: string;
}

/** Extra details for the properties dialog. Fields are null when Windows doesn't report them. */
export interface PartitionDetails {
  partitionType: string | null;
  gptType: string | null;
  mbrType: number | null;
  volumeSizeBytes: number | null;
  freeBytes: number | null;
  healthStatus: string | null;
}

// ===== V2 partition move (destructive, behind the alpha gate): matches backend commands::v2 DTOs =====

export interface MovePartitionPlan {
  diskNumber: number;
  srcStartLba: number;
  newStartLba: number;
  lengthSectors: number;
  /** "Forward" | "Backward" */
  direction: string;
  summary: string;
}

export interface MovePartitionResult {
  partitionId: string;
  oldStartLba: number;
  newStartLba: number;
  lengthSectors: number;
  sha256: string;
  resumed: boolean;
}

// ===== Transaction log (read-only) =====
//
// Unlike the other IPC types this uses snake_case fields: backend transaction::TransactionLog
// is the JSON file format fsynced straight to disk, and that format is the primary interface
// for debugging / manual analysis, so it keeps one consistent spelling (snake_case).
// It also cannot change, for compatibility with log files already on disk.

export type StepStatus = "pending" | "running" | "done" | "failed";

export interface TransactionStep {
  name: string;
  started_at_unix_nanos: number;
  ended_at_unix_nanos: number | null;
  status: StepStatus;
  detail: string | null;
}

export interface TransactionLog {
  id: string;
  started_at_unix_nanos: number;
  operation: string;
  disk_id: string;
  disk_summary: string;
  plan_summary: string;
  steps: TransactionStep[];
  ended_at_unix_nanos: number | null;
  /** "committed" | "failed: ..." | legacy "rolled_back: ..." | "dropped_without_finalize" | null */
  result: string | null;
}
