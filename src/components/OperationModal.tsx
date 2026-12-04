// Modal that drives the 4 stages of a destructive operation (form → plan/preview → confirm → execute).
//
// Following the dangerous-operation principles in CLAUDE.md:
// 1. The user enters parameters in the form
// 2. Call plan_* on the backend (read-only validation)
// 3. Show the plan summary + confirm by typing the disk model
// 4. Call execute_*_dangerous
//
// All operations (create, label, delete, dismount, resize, format, drive letter, wipe disk,
// MBR/GPT conversion) share the same flow.

import { useEffect, useState } from "react";
import type {
  ConvertDiskPlan,
  CreatePartitionPlan,
  DeletePartitionPlan,
  DismountPlan,
  Disk,
  FileSystemKind,
  FormatPartitionPlan,
  Partition,
  PartitionStyle,
  ResizeLimits,
  ResizePartitionPlan,
  SetDriveLetterPlan,
  SetLabelPlan,
  SizeRequest,
  WipeDiskPlan,
} from "../types";
import {
  executeConvertDisk,
  executeCreatePartition,
  executeDeletePartition,
  executeDismount,
  executeFormatPartition,
  executeResizePartition,
  executeSetDriveLetter,
  executeSetLabel,
  executeWipeDisk,
  getFreeDriveLetters,
  getResizeLimits,
  planConvertDisk,
  planCreatePartition,
  planDeletePartition,
  planDismount,
  planFormatPartition,
  planResizePartition,
  planSetDriveLetter,
  planSetLabel,
  planWipeDisk,
} from "../lib/operations";
import { formatBytes } from "../lib/format";
import ProgressView from "./ProgressView";

export type Operation =
  | {
      kind: "createPartition";
      disk: Disk;
      /** Create it in this free area (from a click or right-click on unallocated space). */
      offsetBytes?: number;
      /** Size of that free area, shown in the form. */
      freeBytes?: number;
    }
  | { kind: "setLabel"; disk: Disk; partition: Partition }
  | { kind: "deletePartition"; disk: Disk; partition: Partition }
  | { kind: "dismount"; disk: Disk; partition: Partition }
  | {
      kind: "resizePartition";
      disk: Disk;
      partition: Partition;
      /** Initial newSizeBytes prefilled by drag-resize. The modal clamps it to the limits' [min, max]. */
      initialSizeBytes?: number;
    }
  | { kind: "formatPartition"; disk: Disk; partition: Partition }
  | { kind: "setDriveLetter"; disk: Disk; partition: Partition }
  | { kind: "wipeDisk"; disk: Disk }
  | { kind: "convertDisk"; disk: Disk; targetStyle: PartitionStyle };

/** Operations that erase data: their submit button is red. */
function isDataErasing(op: Operation): boolean {
  return (
    op.kind === "deletePartition" ||
    op.kind === "formatPartition" ||
    op.kind === "wipeDisk"
  );
}

type PlanResult =
  | CreatePartitionPlan
  | SetLabelPlan
  | DeletePartitionPlan
  | DismountPlan
  | ResizePartitionPlan
  | FormatPartitionPlan
  | SetDriveLetterPlan
  | WipeDiskPlan
  | ConvertDiskPlan;

interface Props {
  operation: Operation | null;
  onClose: () => void;
  onSuccess: () => void;
}

type Phase =
  | { stage: "loadingLimits" }
  | { stage: "loadingLetters" }
  | { stage: "form" }
  | { stage: "loadingPlan" }
  | {
      stage: "preview";
      plan: PlanResult;
      typed: string;
    }
  | { stage: "loadingExecute"; plan: PlanResult }
  | { stage: "done" }
  | { stage: "error"; message: string };

const FAT32_MAX_LABEL = 11;
const EXFAT_MAX_LABEL = 15;
const NTFS_MAX_LABEL = 32;

function maxLabelLen(fs: FileSystemKind): number {
  if (fs === "FAT32") return FAT32_MAX_LABEL;
  if (fs === "exFAT") return EXFAT_MAX_LABEL;
  return NTFS_MAX_LABEL;
}

function isValidLabelChar(c: string): boolean {
  return /^[a-zA-Z0-9 _-]$/.test(c);
}

function validateLabel(label: string, fs: FileSystemKind): string | null {
  if (label.length > maxLabelLen(fs)) {
    return `Label is too long (${fs} max ${maxLabelLen(fs)} characters)`;
  }
  if (![...label].every(isValidLabelChar)) {
    return "Labels may only contain ASCII letters, digits, spaces, '-' and '_'";
  }
  return null;
}

function errorMessage(err: unknown): string {
  if (typeof err === "string") return err;
  if (err instanceof Error) return err.message;
  return String(err);
}

// SI base-10 (Get-Disk / lsblk convention), so it matches the GB / TB the user types.
type SizeUnit = "MB" | "GB" | "TB";

function unitFactor(u: SizeUnit): number {
  if (u === "MB") return 1_000_000;
  if (u === "GB") return 1_000_000_000;
  return 1_000_000_000_000;
}

function confirmationText(operation: Operation): string {
  if (
    operation.kind === "resizePartition" &&
    operation.disk.isSystem &&
    operation.partition.isBoot
  ) {
    const volume = operation.partition.driveLetter
      ? `${operation.partition.driveLetter}:`
      : "SYSTEM";
    return `RESIZE ${volume} ${operation.disk.serial ?? operation.disk.model}`;
  }
  return operation.disk.model;
}

export default function OperationModal({
  operation,
  onClose,
  onSuccess,
}: Props) {
  const [phase, setPhase] = useState<Phase>({ stage: "form" });

  // create_partition form state
  const [sizeMode, setSizeMode] = useState<"max" | "value">("max");
  const [sizeAmount, setSizeAmount] = useState<string>("");
  const [sizeUnit, setSizeUnit] = useState<SizeUnit>("GB");
  const [fileSystem, setFileSystem] = useState<FileSystemKind>("FAT32");
  const [label, setLabel] = useState<string>("");

  // set_label form state
  const [newLabel, setNewLabel] = useState<string>("");

  // resize form state
  const [resizeLimits, setResizeLimits] = useState<ResizeLimits | null>(null);
  const [resizeNewBytes, setResizeNewBytes] = useState<number>(0);

  // drive letter form state
  const [freeLetters, setFreeLetters] = useState<string[]>([]);
  const [newLetter, setNewLetter] = useState<string>("");

  // wipe disk form state
  const [wipeStyle, setWipeStyle] = useState<PartitionStyle>("GPT");
  const [wipeSecure, setWipeSecure] = useState<boolean>(false);

  useEffect(() => {
    if (!operation) return;
    setSizeMode("max");
    setSizeAmount("");
    setSizeUnit("GB");
    setFileSystem("FAT32");
    setLabel("");
    setNewLabel(
      operation.kind === "setLabel" ? (operation.partition.label ?? "") : "",
    );
    setResizeLimits(null);
    setResizeNewBytes(0);
    setFreeLetters([]);
    setNewLetter("");
    setWipeStyle("GPT");
    setWipeSecure(false);

    if (operation.kind === "formatPartition") {
      // Default to the partition's current file system and label when they can be kept.
      const fs = operation.partition.fileSystem;
      setFileSystem(fs === "FAT32" || fs === "exFAT" || fs === "NTFS" ? fs : "NTFS");
      setLabel(operation.partition.label ?? "");
    }

    if (operation.kind === "setDriveLetter") {
      // Fetch the free letters before showing the form.
      setPhase({ stage: "loadingLetters" });
      let cancelled = false;
      getFreeDriveLetters()
        .then((letters) => {
          if (cancelled) return;
          setFreeLetters(letters);
          setNewLetter(letters[0] ?? "");
          setPhase({ stage: "form" });
        })
        .catch((e: unknown) => {
          if (!cancelled) setPhase({ stage: "error", message: errorMessage(e) });
        });
      return () => {
        cancelled = true;
      };
    }

    if (operation.kind === "resizePartition") {
      // For resize, fetch the limits before showing the form.
      setPhase({ stage: "loadingLimits" });
      let cancelled = false;
      const initial = operation.initialSizeBytes;
      getResizeLimits(operation.disk.id, operation.partition.id)
        .then((limits) => {
          if (cancelled) return;
          setResizeLimits(limits);
          // If drag sent an initial value, clamp it to the limits. Otherwise use the current size.
          const seed =
            initial !== undefined
              ? Math.min(Math.max(initial, limits.minBytes), limits.maxBytes)
              : limits.currentBytes;
          setResizeNewBytes(seed);
          setPhase({ stage: "form" });
        })
        .catch((e: unknown) => {
          if (!cancelled) {
            setPhase({ stage: "error", message: errorMessage(e) });
          }
        });
      return () => {
        cancelled = true;
      };
    }
    setPhase({ stage: "form" });
  }, [operation]);

  if (!operation) return null;

  const handlePlan = async () => {
    setPhase({ stage: "loadingPlan" });
    try {
      if (operation.kind === "formatPartition") {
        const labelErr = label ? validateLabel(label, fileSystem) : null;
        if (labelErr) {
          setPhase({ stage: "error", message: labelErr });
          return;
        }
        const plan = await planFormatPartition(
          operation.disk.id,
          operation.partition.id,
          fileSystem,
          label.trim() || null,
        );
        setPhase({ stage: "preview", plan, typed: "" });
        return;
      }
      if (operation.kind === "setDriveLetter") {
        if (!newLetter) {
          setPhase({ stage: "error", message: "No free drive letter is available" });
          return;
        }
        const plan = await planSetDriveLetter(
          operation.disk.id,
          operation.partition.id,
          newLetter,
        );
        setPhase({ stage: "preview", plan, typed: "" });
        return;
      }
      if (operation.kind === "wipeDisk") {
        const plan = await planWipeDisk(operation.disk.id, wipeStyle, wipeSecure);
        setPhase({ stage: "preview", plan, typed: "" });
        return;
      }
      if (operation.kind === "convertDisk") {
        const plan = await planConvertDisk(operation.disk.id, operation.targetStyle);
        setPhase({ stage: "preview", plan, typed: "" });
        return;
      }
      if (operation.kind === "deletePartition") {
        const plan = await planDeletePartition(
          operation.disk.id,
          operation.partition.id,
        );
        setPhase({ stage: "preview", plan, typed: "" });
        return;
      }
      if (operation.kind === "dismount") {
        const plan = await planDismount(
          operation.disk.id,
          operation.partition.id,
        );
        setPhase({ stage: "preview", plan, typed: "" });
        return;
      }
      if (operation.kind === "resizePartition") {
        if (!resizeLimits) {
          setPhase({ stage: "error", message: "Resize limits were not loaded" });
          return;
        }
        if (
          !Number.isFinite(resizeNewBytes) ||
          resizeNewBytes <= 0
        ) {
          setPhase({ stage: "error", message: "Enter a valid size" });
          return;
        }
        const plan = await planResizePartition(
          operation.disk.id,
          operation.partition.id,
          resizeNewBytes,
        );
        setPhase({ stage: "preview", plan, typed: "" });
        return;
      }
      if (operation.kind === "createPartition") {
        const labelErr = label
          ? validateLabel(label, fileSystem)
          : null;
        if (labelErr) {
          setPhase({ stage: "error", message: labelErr });
          return;
        }
        let sizeRequest: SizeRequest;
        if (sizeMode === "max") {
          sizeRequest = { kind: "useMaximum" };
        } else {
          const amount = Number(sizeAmount);
          if (!Number.isFinite(amount) || amount <= 0) {
            setPhase({
              stage: "error",
              message: "Size must be a positive number",
            });
            return;
          }
          const bytes = Math.round(amount * unitFactor(sizeUnit));
          sizeRequest = { kind: "bytes", value: bytes };
        }
        const plan = await planCreatePartition(
          operation.disk.id,
          sizeRequest,
          fileSystem,
          label.trim() || null,
          operation.offsetBytes ?? null,
        );
        setPhase({ stage: "preview", plan, typed: "" });
      } else {
        const labelErr = validateLabel(
          newLabel.trim(),
          operation.partition.fileSystem,
        );
        if (labelErr) {
          setPhase({ stage: "error", message: labelErr });
          return;
        }
        const plan = await planSetLabel(
          operation.disk.id,
          operation.partition.id,
          newLabel.trim(),
        );
        setPhase({ stage: "preview", plan, typed: "" });
      }
    } catch (e) {
      setPhase({ stage: "error", message: errorMessage(e) });
    }
  };

  const handleExecute = async () => {
    if (phase.stage !== "preview") return;
    if (phase.typed !== confirmationText(operation)) return;
    const plan = phase.plan;
    setPhase({ stage: "loadingExecute", plan });
    try {
      if (operation.kind === "createPartition") {
        await executeCreatePartition(plan as CreatePartitionPlan);
      } else if (operation.kind === "setLabel") {
        await executeSetLabel(plan as SetLabelPlan);
      } else if (operation.kind === "deletePartition") {
        await executeDeletePartition(plan as DeletePartitionPlan);
      } else if (operation.kind === "dismount") {
        await executeDismount(plan as DismountPlan);
      } else if (operation.kind === "formatPartition") {
        await executeFormatPartition(plan as FormatPartitionPlan);
      } else if (operation.kind === "setDriveLetter") {
        await executeSetDriveLetter(plan as SetDriveLetterPlan);
      } else if (operation.kind === "wipeDisk") {
        await executeWipeDisk(plan as WipeDiskPlan);
      } else if (operation.kind === "convertDisk") {
        await executeConvertDisk(plan as ConvertDiskPlan);
      } else {
        await executeResizePartition(plan as ResizePartitionPlan);
      }
      setPhase({ stage: "done" });
      onSuccess();
    } catch (e) {
      setPhase({ stage: "error", message: errorMessage(e) });
    }
  };

  const letterSuffix = (p: Partition) => (p.driveLetter ? ` (${p.driveLetter}:)` : "");
  const title =
    operation.kind === "formatPartition"
      ? `Format: partition #${operation.partition.index}${letterSuffix(operation.partition)}`
      : operation.kind === "setDriveLetter"
        ? `${operation.partition.driveLetter ? "Change" : "Assign"} drive letter: partition #${operation.partition.index}${letterSuffix(operation.partition)}`
        : operation.kind === "wipeDisk"
          ? `Wipe disk #${operation.disk.number}`
          : operation.kind === "convertDisk"
            ? `${operation.disk.partitionStyle === "RAW" ? "Initialize" : "Convert"} disk #${operation.disk.number} as ${operation.targetStyle}`
            : operation.kind === "createPartition"
      ? `Create partition: disk #${operation.disk.number}`
      : operation.kind === "setLabel"
        ? `Change label: partition #${operation.partition.index}${operation.partition.driveLetter ? ` (${operation.partition.driveLetter}:)` : ""}`
        : operation.kind === "deletePartition"
          ? `Delete partition: partition #${operation.partition.index}`
          : operation.kind === "dismount"
            ? `Remove drive letter: partition #${operation.partition.index}${operation.partition.driveLetter ? ` (${operation.partition.driveLetter}:)` : ""}`
            : operation.kind === "resizePartition"
              ? `Resize: partition #${operation.partition.index}${letterSuffix(operation.partition)}`
              : "";

  return (
    <div
      className="fixed inset-0 z-50 flex items-center justify-center bg-black/60 backdrop-blur-sm"
      role="dialog"
      aria-modal="true"
    >
      <div className="w-full max-w-lg rounded-lg border border-neutral-700 bg-neutral-900 p-6 shadow-2xl">
        <header className="mb-4 flex items-start justify-between gap-4">
          <h2 className="text-lg font-semibold">{title}</h2>
          <button
            type="button"
            onClick={onClose}
            className="rounded px-2 py-0.5 text-sm text-neutral-400 hover:bg-neutral-800 hover:text-neutral-200"
            aria-label="Close"
          >
            ✕
          </button>
        </header>

        {phase.stage === "loadingLimits" && (
          <p className="text-sm text-neutral-400">Fetching resize limits...</p>
        )}

        {phase.stage === "loadingLetters" && (
          <p className="text-sm text-neutral-400">Looking for free drive letters...</p>
        )}

        {phase.stage === "form" && (
          <FormView
            operation={operation}
            sizeMode={sizeMode}
            setSizeMode={setSizeMode}
            sizeAmount={sizeAmount}
            setSizeAmount={setSizeAmount}
            sizeUnit={sizeUnit}
            setSizeUnit={setSizeUnit}
            fileSystem={fileSystem}
            setFileSystem={setFileSystem}
            label={label}
            setLabel={setLabel}
            newLabel={newLabel}
            setNewLabel={setNewLabel}
            resizeLimits={resizeLimits}
            resizeNewBytes={resizeNewBytes}
            setResizeNewBytes={setResizeNewBytes}
            freeLetters={freeLetters}
            newLetter={newLetter}
            setNewLetter={setNewLetter}
            wipeStyle={wipeStyle}
            setWipeStyle={setWipeStyle}
            wipeSecure={wipeSecure}
            setWipeSecure={setWipeSecure}
            onSubmit={handlePlan}
            onCancel={onClose}
          />
        )}

        {phase.stage === "loadingPlan" && (
          <p className="text-sm text-neutral-400">Computing plan...</p>
        )}

        {phase.stage === "preview" && (
          <PreviewView
            summary={phase.plan.summary}
            confirmation={confirmationText(operation)}
            systemResize={
              operation.kind === "resizePartition" &&
              operation.disk.isSystem &&
              operation.partition.isBoot
            }
            typed={phase.typed}
            onTypedChange={(typed) => setPhase({ ...phase, typed })}
            onExecute={handleExecute}
            onCancel={onClose}
          />
        )}

        {phase.stage === "loadingExecute" && (
          <ProgressView
            note={
              operation.kind === "wipeDisk" && (phase.plan as WipeDiskPlan).secure
                ? "Securely erasing the whole disk can take a long time (often 30 minutes to several hours). Don't unplug the disk or close Partix."
                : "Don't unplug the disk or close Partix until it's done."
            }
          />
        )}

        {phase.stage === "done" && (
          <div className="space-y-3">
            <p className="text-sm text-emerald-400">Done. Transaction committed.</p>
            <button
              type="button"
              onClick={onClose}
              className="rounded bg-neutral-700 px-4 py-1.5 text-sm text-neutral-100 hover:bg-neutral-600"
            >
              Close
            </button>
          </div>
        )}

        {phase.stage === "error" && (
          <div className="space-y-3">
            <p className="rounded border border-red-900 bg-red-950/40 p-3 text-sm text-red-300 whitespace-pre-wrap">
              {phase.message}
            </p>
            <div className="flex gap-2">
              <button
                type="button"
                onClick={() => setPhase({ stage: "form" })}
                className="rounded bg-neutral-700 px-4 py-1.5 text-sm text-neutral-100 hover:bg-neutral-600"
              >
                Try again
              </button>
              <button
                type="button"
                onClick={onClose}
                className="rounded px-4 py-1.5 text-sm text-neutral-400 hover:text-neutral-200"
              >
                Close
              </button>
            </div>
          </div>
        )}
      </div>
    </div>
  );
}

interface FormViewProps {
  operation: Operation;
  sizeMode: "max" | "value";
  setSizeMode: (m: "max" | "value") => void;
  sizeAmount: string;
  setSizeAmount: (s: string) => void;
  sizeUnit: SizeUnit;
  setSizeUnit: (u: SizeUnit) => void;
  fileSystem: FileSystemKind;
  setFileSystem: (f: FileSystemKind) => void;
  label: string;
  setLabel: (s: string) => void;
  newLabel: string;
  setNewLabel: (s: string) => void;
  resizeLimits: ResizeLimits | null;
  resizeNewBytes: number;
  setResizeNewBytes: (n: number) => void;
  freeLetters: string[];
  newLetter: string;
  setNewLetter: (s: string) => void;
  wipeStyle: PartitionStyle;
  setWipeStyle: (s: PartitionStyle) => void;
  wipeSecure: boolean;
  setWipeSecure: (b: boolean) => void;
  onSubmit: () => void;
  onCancel: () => void;
}

function FormView(props: FormViewProps) {
  const {
    operation,
    sizeMode,
    setSizeMode,
    sizeAmount,
    setSizeAmount,
    sizeUnit,
    setSizeUnit,
    fileSystem,
    setFileSystem,
    label,
    setLabel,
    newLabel,
    setNewLabel,
    resizeLimits,
    resizeNewBytes,
    setResizeNewBytes,
    freeLetters,
    newLetter,
    setNewLetter,
    wipeStyle,
    setWipeStyle,
    wipeSecure,
    setWipeSecure,
    onSubmit,
    onCancel,
  } = props;

  return (
    <form
      onSubmit={(e) => {
        e.preventDefault();
        onSubmit();
      }}
      className="space-y-4"
    >
      {operation.kind === "createPartition" && (
        <>
          {operation.offsetBytes !== undefined && (
            <p className="rounded border border-neutral-700 bg-neutral-800/60 p-2 text-xs text-neutral-300">
              In the free area at {formatBytes(operation.offsetBytes)}
              {operation.freeBytes !== undefined &&
                ` · ${formatBytes(operation.freeBytes)} available here`}
            </p>
          )}
          <Field label="Size">
            <div className="flex gap-2">
              <select
                value={sizeMode}
                onChange={(e) =>
                  setSizeMode(e.target.value as "max" | "value")
                }
                className="rounded border border-neutral-700 bg-neutral-800 px-2 py-1 text-sm"
              >
                <option value="max">Maximum available</option>
                <option value="value">Custom size</option>
              </select>
              {sizeMode === "value" && (
                <>
                  <input
                    type="number"
                    value={sizeAmount}
                    onChange={(e) => setSizeAmount(e.target.value)}
                    min={0}
                    step="any"
                    required
                    placeholder="e.g. 1.5"
                    className="flex-1 rounded border border-neutral-700 bg-neutral-800 px-2 py-1 text-sm"
                  />
                  <select
                    value={sizeUnit}
                    onChange={(e) => setSizeUnit(e.target.value as SizeUnit)}
                    className="rounded border border-neutral-700 bg-neutral-800 px-2 py-1 text-sm"
                  >
                    <option value="MB">MB</option>
                    <option value="GB">GB</option>
                    <option value="TB">TB</option>
                  </select>
                </>
              )}
            </div>
            {sizeMode === "value" && sizeAmount && (
              <p className="mt-1 text-[11px] text-neutral-500">
                ={" "}
                {Math.round(
                  Number(sizeAmount) * unitFactor(sizeUnit),
                ).toLocaleString()}{" "}
                B
              </p>
            )}
          </Field>

          <Field label="File system">
            <select
              value={fileSystem}
              onChange={(e) => setFileSystem(e.target.value as FileSystemKind)}
              className="rounded border border-neutral-700 bg-neutral-800 px-2 py-1 text-sm"
            >
              <option value="FAT32">FAT32</option>
              <option value="exFAT">exFAT</option>
              <option value="NTFS">NTFS</option>
            </select>
          </Field>

          <Field label={`Label (optional, max ${maxLabelLen(fileSystem)} chars, ASCII)`}>
            <input
              type="text"
              value={label}
              onChange={(e) => setLabel(e.target.value)}
              maxLength={maxLabelLen(fileSystem)}
              placeholder="(none)"
              className="w-full rounded border border-neutral-700 bg-neutral-800 px-2 py-1 text-sm"
            />
          </Field>
        </>
      )}

      {operation.kind === "setLabel" && (
        <Field
          label={`New label (max ${maxLabelLen(operation.partition.fileSystem)} chars, ASCII)`}
        >
          <input
            type="text"
            value={newLabel}
            onChange={(e) => setNewLabel(e.target.value)}
            maxLength={maxLabelLen(operation.partition.fileSystem)}
            required
            autoFocus
            className="w-full rounded border border-neutral-700 bg-neutral-800 px-2 py-1 text-sm"
          />
          <p className="mt-1 text-xs text-neutral-500">
            Current label: {operation.partition.label ?? "(none)"}
          </p>
        </Field>
      )}

      {operation.kind === "deletePartition" && (
        <div className="rounded border border-red-900 bg-red-950/30 p-3 text-sm text-red-200 space-y-1">
          <p className="font-medium">⚠ Permanent data loss</p>
          <p className="text-xs text-red-300">
            Partition #{operation.partition.index}{" "}
            {operation.partition.driveLetter
              ? `(${operation.partition.driveLetter}:)`
              : ""}{" "}
            · {operation.partition.fileSystem} ·{" "}
            {formatBytes(operation.partition.sizeBytes)}
            {operation.partition.label
              ? ` · label "${operation.partition.label}"`
              : ""}
          </p>
          <p className="mt-2 text-xs text-red-300">
            All data on this partition will be permanently erased. It cannot be recovered.
            {operation.partition.driveLetter &&
              ` Its drive letter ${operation.partition.driveLetter}: is removed first.`}
          </p>
        </div>
      )}

      {operation.kind === "dismount" && (
        <div className="rounded border border-amber-900 bg-amber-950/30 p-3 text-sm text-amber-100 space-y-1">
          <p className="font-medium">Remove drive letter</p>
          <p className="text-xs text-amber-200">
            Only removes the drive letter of partition #{operation.partition.index} (
            {operation.partition.driveLetter}:). The data is kept and it can be
            mounted again.
          </p>
          <p className="mt-2 text-xs text-amber-300">
            Usually done before reformatting a partition.
          </p>
        </div>
      )}

      {operation.kind === "formatPartition" && (
        <>
          <div className="rounded border border-red-900 bg-red-950/30 p-3 text-sm text-red-200 space-y-1">
            <p className="font-medium">⚠ Permanent data loss</p>
            <p className="text-xs text-red-300">
              Partition #{operation.partition.index}
              {operation.partition.driveLetter ? ` (${operation.partition.driveLetter}:)` : ""}
              {" · "}
              {operation.partition.fileSystem} · {formatBytes(operation.partition.sizeBytes)}.
              Formatting erases everything on it. It cannot be recovered.
            </p>
          </div>
          <Field label="File system">
            <select
              value={fileSystem}
              onChange={(e) => setFileSystem(e.target.value as FileSystemKind)}
              className="rounded border border-neutral-700 bg-neutral-800 px-2 py-1 text-sm"
            >
              <option value="NTFS">NTFS (Windows)</option>
              <option value="exFAT">exFAT (USB drives, Mac + Windows)</option>
              <option value="FAT32">FAT32 (old devices, max 32 GB)</option>
            </select>
          </Field>
          <Field label={`Label (optional, max ${maxLabelLen(fileSystem)} chars, ASCII)`}>
            <input
              type="text"
              value={label}
              onChange={(e) => setLabel(e.target.value)}
              maxLength={maxLabelLen(fileSystem)}
              placeholder="(none)"
              className="w-full rounded border border-neutral-700 bg-neutral-800 px-2 py-1 text-sm"
            />
          </Field>
        </>
      )}

      {operation.kind === "setDriveLetter" && (
        <>
          <Field label="New drive letter">
            {freeLetters.length === 0 ? (
              <p className="text-sm text-red-300">No free drive letter is available.</p>
            ) : (
              <select
                value={newLetter}
                onChange={(e) => setNewLetter(e.target.value)}
                className="rounded border border-neutral-700 bg-neutral-800 px-2 py-1 text-sm"
              >
                {freeLetters.map((l) => (
                  <option key={l} value={l}>
                    {l}:
                  </option>
                ))}
              </select>
            )}
          </Field>
          <p className="text-xs text-neutral-500">
            Current letter: {operation.partition.driveLetter ? `${operation.partition.driveLetter}:` : "(none)"}.
            The data is kept, but programs or shortcuts that use the old letter may stop working.
          </p>
        </>
      )}

      {operation.kind === "wipeDisk" && (
        <>
          <div className="rounded border border-red-900 bg-red-950/30 p-3 text-sm text-red-200 space-y-1">
            <p className="font-medium">⚠ Erases the whole disk</p>
            <p className="text-xs text-red-300">
              Disk #{operation.disk.number} · {operation.disk.model} ·{" "}
              {formatBytes(operation.disk.sizeBytes)}. All {operation.disk.partitions.length}{" "}
              partition(s) and all data on this disk will be permanently erased.
            </p>
          </div>
          <Field label="Partition style after wiping">
            <select
              value={wipeStyle}
              onChange={(e) => setWipeStyle(e.target.value as PartitionStyle)}
              className="rounded border border-neutral-700 bg-neutral-800 px-2 py-1 text-sm"
            >
              <option value="GPT">GPT (recommended, modern PCs)</option>
              <option value="MBR">MBR (old PCs and devices, max 2 TB)</option>
            </select>
          </Field>
          <Field label="Erase method">
            <div className="space-y-2 text-sm">
              <label className="flex items-start gap-2">
                <input
                  type="radio"
                  name="wipe-method"
                  checked={!wipeSecure}
                  onChange={() => setWipeSecure(false)}
                  className="mt-1"
                />
                <span>
                  <span className="text-neutral-200">Quick</span>
                  <span className="block text-xs text-neutral-500">
                    Removes all partitions in seconds. The old files are still on the disk and
                    recovery software could find them.
                  </span>
                </span>
              </label>
              <label className="flex items-start gap-2">
                <input
                  type="radio"
                  name="wipe-method"
                  checked={wipeSecure}
                  onChange={() => setWipeSecure(true)}
                  className="mt-1"
                />
                <span>
                  <span className="text-neutral-200">Secure (unrecoverable)</span>
                  <span className="block text-xs text-neutral-500">
                    Overwrites every sector of the disk with zeros, so no software can recover
                    the data. Slow: about as long as copying the whole disk (often 30 minutes to
                    several hours). Don't unplug the disk while it runs.
                  </span>
                </span>
              </label>
              {wipeSecure && (
                <p className="rounded border border-amber-900 bg-amber-950/30 p-2 text-xs text-amber-200">
                  On an SSD or USB flash drive, the drive keeps spare cells that no program can
                  reach, so a tiny amount of old data could survive in theory (only recoverable
                  in a specialized lab). For a hard drive, one pass of zeros is enough.
                </p>
              )}
            </div>
          </Field>
        </>
      )}

      {operation.kind === "convertDisk" && (
        <div className="rounded border border-amber-900 bg-amber-950/30 p-3 text-sm text-amber-100 space-y-1">
          <p className="text-xs text-amber-200">
            {operation.disk.partitionStyle === "RAW"
              ? `Initializes the empty disk #${operation.disk.number} as ${operation.targetStyle}, so partitions can be created on it.`
              : `Converts the empty disk #${operation.disk.number} from ${operation.disk.partitionStyle} to ${operation.targetStyle}. The disk has no partitions, so no data is lost.`}
          </p>
          {operation.targetStyle === "MBR" && (
            <p className="text-xs text-amber-300">
              MBR is for older PCs and devices; it can't use more than 2 TB.
            </p>
          )}
        </div>
      )}

      {operation.kind === "resizePartition" && resizeLimits && (
        <>
          {operation.disk.isSystem && operation.partition.isBoot && (
            <div className="rounded border border-red-800 bg-red-950/40 p-3 text-xs text-red-200">
              This resizes the system volume Windows is currently running from, online. It only
              runs with BitLocker off and within the range Windows reports as supported. It does
              not move the partition.
            </div>
          )}
          <ResizeForm
            limits={resizeLimits}
            newBytes={resizeNewBytes}
            setNewBytes={setResizeNewBytes}
          />
        </>
      )}

      <div className="flex justify-end gap-2 pt-2">
        <button
          type="button"
          onClick={onCancel}
          className="rounded px-4 py-1.5 text-sm text-neutral-400 hover:text-neutral-200"
        >
          Cancel
        </button>
        <button
          type="submit"
          className={`rounded px-4 py-1.5 text-sm font-medium ${
            isDataErasing(operation)
              ? "bg-red-700 text-red-50 hover:bg-red-600"
              : "bg-amber-700 text-amber-50 hover:bg-amber-600"
          }`}
        >
          Preview plan
        </button>
      </div>
    </form>
  );
}

interface PreviewProps {
  summary: string;
  confirmation: string;
  systemResize: boolean;
  typed: string;
  onTypedChange: (s: string) => void;
  onExecute: () => void;
  onCancel: () => void;
}

function PreviewView(props: PreviewProps) {
  const {
    summary,
    confirmation,
    systemResize,
    typed,
    onTypedChange,
    onExecute,
    onCancel,
  } = props;
  const typedMatches = typed === confirmation;

  return (
    <div className="space-y-4">
      <pre className="whitespace-pre-wrap rounded border border-amber-900 bg-amber-950/30 p-3 text-sm text-amber-100">
        {summary}
      </pre>
      <div className="rounded border border-red-900 bg-red-950/30 p-3 text-sm text-red-300">
        {systemResize
          ? "This is a system volume resize. Make sure you have a VM snapshot or a backup, then type exactly:"
          : "This operation may not be reversible. To confirm, type the disk model exactly:"}
        <span className="ml-1 font-mono text-red-200">{confirmation}</span>
      </div>
      <input
        type="text"
        value={typed}
        onChange={(e) => onTypedChange(e.target.value)}
        autoFocus
        spellCheck={false}
        className="w-full rounded border border-neutral-700 bg-neutral-800 px-2 py-1.5 font-mono text-sm"
      />
      <div className="flex justify-end gap-2">
        <button
          type="button"
          onClick={onCancel}
          className="rounded px-4 py-1.5 text-sm text-neutral-400 hover:text-neutral-200"
        >
          Cancel
        </button>
        <button
          type="button"
          onClick={onExecute}
          disabled={!typedMatches}
          className="rounded bg-red-700 px-4 py-1.5 text-sm font-medium text-red-50 hover:bg-red-600 disabled:cursor-not-allowed disabled:bg-neutral-700 disabled:text-neutral-500"
        >
          Execute
        </button>
      </div>
    </div>
  );
}

function Field({
  label,
  children,
}: {
  label: string;
  children: React.ReactNode;
}) {
  return (
    <label className="block">
      <span className="mb-1 block text-xs uppercase tracking-wide text-neutral-400">
        {label}
      </span>
      {children}
    </label>
  );
}

interface ResizeFormProps {
  limits: ResizeLimits;
  newBytes: number;
  setNewBytes: (n: number) => void;
}

function ResizeForm({ limits, newBytes, setNewBytes }: ResizeFormProps) {
  // Slider step is 1 MB for a better user experience.
  const STEP = 1_000_000;

  // The user can also type an exact number in MB / GB / TB.
  // Pick a sensible default unit based on the disk size.
  const [unit, setUnit] = useState<SizeUnit>(() =>
    limits.maxBytes >= 1_000_000_000_000
      ? "TB"
      : limits.maxBytes >= 1_000_000_000
        ? "GB"
        : "MB",
  );
  const factor = unitFactor(unit);
  const decimals = unit === "TB" ? 3 : unit === "GB" ? 2 : 0;
  const valueInUnit = (newBytes / factor).toFixed(decimals);

  const onSliderChange = (s: string) => {
    const n = Number(s);
    if (Number.isFinite(n)) setNewBytes(n);
  };

  const onUnitInputChange = (s: string) => {
    const n = Number(s);
    if (Number.isFinite(n) && n >= 0) {
      setNewBytes(Math.round(n * factor));
    }
  };

  const direction =
    newBytes > limits.currentBytes
      ? `Grow by ${formatBytes(newBytes - limits.currentBytes)}`
      : newBytes < limits.currentBytes
        ? `Shrink by ${formatBytes(limits.currentBytes - newBytes)}`
        : "No change";

  return (
    <div className="space-y-3">
      <div className="text-xs text-neutral-400 space-y-0.5">
        <p>
          <span className="text-neutral-500">Current:</span>{" "}
          {formatBytes(limits.currentBytes)} ({limits.currentBytes.toLocaleString()} B)
        </p>
        <p>
          <span className="text-neutral-500">Minimum (Windows limit):</span>{" "}
          {formatBytes(limits.minBytes)}
        </p>
        <p>
          <span className="text-neutral-500">Maximum (incl. adjacent unallocated):</span>{" "}
          {formatBytes(limits.maxBytes)}
        </p>
      </div>

      <Field label="New size">
        <input
          type="range"
          min={limits.minBytes}
          max={limits.maxBytes}
          step={STEP}
          value={newBytes}
          onChange={(e) => onSliderChange(e.target.value)}
          className="w-full"
        />
      </Field>

      <div className="flex items-end gap-2">
        <input
          type="number"
          min={0}
          step="any"
          value={valueInUnit}
          onChange={(e) => onUnitInputChange(e.target.value)}
          className="flex-1 rounded border border-neutral-700 bg-neutral-800 px-2 py-1 text-sm"
        />
        <select
          value={unit}
          onChange={(e) => setUnit(e.target.value as SizeUnit)}
          className="rounded border border-neutral-700 bg-neutral-800 px-2 py-1 text-sm"
        >
          <option value="MB">MB</option>
          <option value="GB">GB</option>
          <option value="TB">TB</option>
        </select>
      </div>

      <div className="rounded border border-amber-900 bg-amber-950/30 p-2 text-xs text-amber-200">
        {direction} · {formatBytes(newBytes)}
      </div>

      {newBytes < limits.currentBytes && (
        <p className="text-[11px] text-neutral-500">
          When shrinking, Windows is limited by where unmovable files (MFT, page file, etc.) are located.
        </p>
      )}
    </div>
  );
}
