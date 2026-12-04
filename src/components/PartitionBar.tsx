import { useCallback, useRef, useState } from "react";
import type { Disk, Partition } from "../types";
import type { Operation } from "./OperationModal";
import ContextMenu, { type MenuItem, type MenuState } from "./ContextMenu";
import { formatBytes } from "../lib/format";

/** Smallest free area worth offering "Create partition here" for (partitions are 1 MiB-aligned). */
const MIN_FREE_FOR_PARTITION = 2 * 1024 * 1024;

interface Props {
  disk: Disk;
  onOperation: (op: Operation) => void;
  /** V2 destructive alpha gate state. When off, the move button is hidden. */
  v2Enabled: boolean;
  onMove: (disk: Disk, partition: Partition) => void;
  onProperties: (disk: Disk, partition: Partition) => void;
}

interface Segment {
  kind: "partition" | "unallocated";
  partition: Partition | null;
  offsetBytes: number;
  sizeBytes: number;
}

function buildSegments(disk: Disk): Segment[] {
  const sorted = [...disk.partitions].sort(
    (a, b) => a.offsetBytes - b.offsetBytes,
  );
  const segments: Segment[] = [];
  let cursor = 0;

  for (const p of sorted) {
    if (p.offsetBytes > cursor) {
      segments.push({
        kind: "unallocated",
        partition: null,
        offsetBytes: cursor,
        sizeBytes: p.offsetBytes - cursor,
      });
    }
    segments.push({
      kind: "partition",
      partition: p,
      offsetBytes: p.offsetBytes,
      sizeBytes: p.sizeBytes,
    });
    cursor = p.offsetBytes + p.sizeBytes;
  }

  if (cursor < disk.sizeBytes) {
    segments.push({
      kind: "unallocated",
      partition: null,
      offsetBytes: cursor,
      sizeBytes: disk.sizeBytes - cursor,
    });
  }

  return segments;
}

function fillFor(seg: Segment): string {
  if (seg.kind === "unallocated") return "bg-neutral-700";
  const p = seg.partition!;
  if (p.isSystem) return "bg-amber-700";
  switch (p.fileSystem) {
    case "NTFS":
      return "bg-sky-600";
    case "FAT32":
      return "bg-emerald-600";
    case "exFAT":
      return "bg-teal-600";
    case "ReFS":
      return "bg-indigo-600";
    case "EFI":
      return "bg-amber-700";
    default:
      return "bg-neutral-600";
  }
}

const RELABELABLE_FS = ["FAT32", "exFAT", "NTFS"];

// Each `*Blocked` function mirrors a backend safety guard and returns why the action is not
// available, or null when it is. The UI shows blocked actions greyed out with this reason as a
// tooltip, instead of hiding them. The backend re-checks everything; these are only for display.

/** Shared disk-level reason (system disk, internal disk, read-only). */
export function diskWriteBlocked(disk: Disk): string | null {
  if (disk.isSystem) return "System disk: protected (only C: can be resized)";
  if (disk.isReadOnly) return "This disk is read-only";
  if (!disk.isWritableV1)
    return "Internal disk: only external/USB disks can be modified for now";
  return null;
}

function bitlockerBlocked(p: Partition): string | null {
  if (p.bitlockerStatus === "Unknown")
    return "BitLocker status unknown: run Partix as administrator";
  if (p.bitlockerStatus === "Encrypted")
    return "BitLocker encrypted: turn off BitLocker first";
  return null;
}

/** Disk + partition reasons shared by every write action. */
function partitionWriteBlocked(disk: Disk, p: Partition): string | null {
  const diskReason = diskWriteBlocked(disk);
  if (diskReason) return diskReason;
  if (p.isBoot || p.isSystem) return "Boot/system partition: protected";
  return bitlockerBlocked(p);
}

function relabelBlocked(disk: Disk, p: Partition): string | null {
  const base = partitionWriteBlocked(disk, p);
  if (base) return base;
  if (p.driveLetter === null) return "Needs a drive letter to change the label";
  if (!RELABELABLE_FS.includes(p.fileSystem))
    return `Labels can't be changed on ${p.fileSystem} partitions`;
  return null;
}

function formatBlocked(disk: Disk, p: Partition): string | null {
  // A drive letter is fine: Windows dismounts the volume while formatting.
  return partitionWriteBlocked(disk, p);
}

function letterBlocked(disk: Disk, p: Partition): string | null {
  return partitionWriteBlocked(disk, p);
}

function deleteBlocked(disk: Disk, p: Partition): string | null {
  // A drive letter is fine: delete removes it first, in the same transaction.
  return partitionWriteBlocked(disk, p);
}

function dismountBlocked(disk: Disk, p: Partition): string | null {
  const base = partitionWriteBlocked(disk, p);
  if (base) return base;
  if (p.driveLetter === null) return "This partition has no drive letter";
  return null;
}

function resizeBlocked(disk: Disk, p: Partition): string | null {
  // Exception: the running Windows volume (C:) can be resized online on the system disk.
  const systemBootVolume =
    disk.isSystem && p.isBoot && !p.isSystem && p.driveLetter !== null;
  if (!systemBootVolume) {
    const base = partitionWriteBlocked(disk, p);
    if (base) return base;
  } else {
    const bl = bitlockerBlocked(p);
    if (bl) return bl;
  }
  if (p.fileSystem !== "NTFS") return "Only NTFS partitions can be resized";
  if (!systemBootVolume && p.isInUse)
    return "Remove the drive letter first (Remove letter)";
  return null;
}

function moveBlocked(disk: Disk, p: Partition): string | null {
  const base = partitionWriteBlocked(disk, p);
  if (base) return base;
  if (disk.partitionStyle !== "MBR" && disk.partitionStyle !== "GPT")
    return "Only MBR/GPT disks are supported";
  if (p.isInUse) return "Remove the drive letter first (Remove letter)";
  return null;
}

function canResize(disk: Disk, p: Partition): boolean {
  return resizeBlocked(disk, p) === null;
}

// Safety floor for drag-resize. The backend's exact min is validated by plan_resize_partition;
// this only stops the user from dragging to a negative/zero size.
const DRAG_MIN_BYTES = 10 * 1_000_000;

interface DragState {
  segIndex: number;
  startSizeBytes: number;
  neighborStartBytes: number;
  hasUnallocatedNeighbor: boolean;
  currentNewSizeBytes: number;
}

export default function PartitionBar({
  disk,
  onOperation,
  v2Enabled,
  onMove,
  onProperties,
}: Props) {
  const segments = buildSegments(disk);
  const totalForLayout = Math.max(disk.sizeBytes, 1);
  const barRef = useRef<HTMLDivElement>(null);
  const [drag, setDrag] = useState<DragState | null>(null);
  const [menu, setMenu] = useState<MenuState | null>(null);
  const closeMenu = useCallback(() => setMenu(null), []);

  const itemsFor = (seg: Segment): { title: string; items: MenuItem[] } =>
    seg.kind === "partition" && seg.partition
      ? {
          title: partitionTitle(seg.partition, seg.sizeBytes),
          items: partitionItems(disk, seg.partition, v2Enabled, onOperation, onMove, onProperties),
        }
      : {
          title: `Unallocated · ${formatBytes(seg.sizeBytes)}`,
          items: freeSpaceItems(disk, seg, onOperation),
        };

  const openMenu = (e: React.MouseEvent, seg: Segment) => {
    e.preventDefault();
    setMenu({ x: e.clientX, y: e.clientY, ...itemsFor(seg) });
  };

  const startDrag = (segIndex: number, e: React.MouseEvent) => {
    e.preventDefault();
    e.stopPropagation();
    const barEl = barRef.current;
    if (!barEl) return;
    const seg = segments[segIndex];
    if (seg.kind !== "partition" || !seg.partition) return;
    const partition = seg.partition;
    const next = segments[segIndex + 1];
    const hasUnalloc = !!next && next.kind === "unallocated";
    const startMouseX = e.clientX;
    const startSizeBytes = seg.sizeBytes;
    const neighborBytes = hasUnalloc && next ? next.sizeBytes : 0;
    const totalPx = barEl.getBoundingClientRect().width;
    if (totalPx <= 0) return;

    setDrag({
      segIndex,
      startSizeBytes,
      neighborStartBytes: neighborBytes,
      hasUnallocatedNeighbor: hasUnalloc,
      currentNewSizeBytes: startSizeBytes,
    });

    let latestNewSize = startSizeBytes;

    const onMove = (ev: MouseEvent) => {
      const deltaPx = ev.clientX - startMouseX;
      const bytesPerPx = disk.sizeBytes / totalPx;
      // If there is adjacent unallocated space it can grow into it, otherwise shrink only.
      const upperBound = hasUnalloc
        ? startSizeBytes + neighborBytes
        : startSizeBytes;
      const raw = startSizeBytes + Math.round(deltaPx * bytesPerPx);
      const clamped = Math.min(Math.max(raw, DRAG_MIN_BYTES), upperBound);
      latestNewSize = clamped;
      setDrag((d) =>
        d ? { ...d, currentNewSizeBytes: clamped } : null,
      );
    };

    const onUp = () => {
      window.removeEventListener("mousemove", onMove);
      window.removeEventListener("mouseup", onUp);
      // Don't open the modal if nothing meaningful changed (avoids accidental clicks).
      if (latestNewSize !== startSizeBytes) {
        onOperation({
          kind: "resizePartition",
          disk,
          partition,
          initialSizeBytes: latestNewSize,
        });
      }
      setDrag(null);
    };

    window.addEventListener("mousemove", onMove);
    window.addEventListener("mouseup", onUp);
  };

  // While dragging, override the size of the partition + adjacent unallocated space for a live preview.
  const displaySegments: Segment[] = drag
    ? segments.map((s, i) => {
        if (i === drag.segIndex) {
          return { ...s, sizeBytes: drag.currentNewSizeBytes };
        }
        if (
          drag.hasUnallocatedNeighbor &&
          i === drag.segIndex + 1
        ) {
          const delta = drag.currentNewSizeBytes - drag.startSizeBytes;
          return { ...s, sizeBytes: drag.neighborStartBytes - delta };
        }
        return s;
      })
    : segments;

  return (
    <div className="space-y-2">
      <div
        ref={barRef}
        className={`relative flex h-10 w-full overflow-hidden rounded border border-neutral-800 ${drag ? "select-none" : ""}`}
        role="img"
        aria-label={`${disk.model} partition layout`}
      >
        {displaySegments.map((seg, i) => {
          const widthPct = (seg.sizeBytes / totalForLayout) * 100;
          const label =
            seg.kind === "partition"
              ? (seg.partition?.driveLetter ?? seg.partition?.label ?? "?")
              : "";
          const isResizable =
            seg.kind === "partition" &&
            seg.partition &&
            canResize(disk, seg.partition);
          // Clicking free space creates a partition there, when that's allowed.
          const createHere =
            seg.kind === "unallocated" && !drag && createHereBlocked(disk, seg) === null;
          return (
            <div
              key={i}
              className={`relative flex items-center justify-center ${fillFor(seg)} text-xs text-neutral-50 ${
                createHere ? "cursor-pointer hover:bg-neutral-600" : ""
              }`}
              style={{ width: `${widthPct}%` }}
              onContextMenu={(e) => openMenu(e, segments[i])}
              onClick={
                createHere
                  ? () => onOperation(createHereOperation(disk, segments[i]))
                  : undefined
              }
              title={
                seg.kind === "partition"
                  ? `${seg.partition?.label ?? ""} (${seg.partition?.fileSystem}, ${formatBytes(seg.sizeBytes)}) · right-click for actions`
                  : createHere
                    ? `Unallocated (${formatBytes(seg.sizeBytes)}) · click to create a partition here`
                    : `Unallocated (${formatBytes(seg.sizeBytes)})`
              }
            >
              {widthPct > 6 && label}
              {isResizable && (
                <div
                  onMouseDown={(e) => startDrag(i, e)}
                  className="absolute right-0 top-0 z-10 h-full w-1.5 cursor-ew-resize bg-amber-400/0 hover:bg-amber-300/70"
                  title="Drag to resize"
                />
              )}
            </div>
          );
        })}
      </div>
      {drag && (
        <div className="text-xs text-amber-300">
          New size: {formatBytes(drag.currentNewSizeBytes)} (change{" "}
          {drag.currentNewSizeBytes >= drag.startSizeBytes ? "+" : "−"}
          {formatBytes(
            Math.abs(drag.currentNewSizeBytes - drag.startSizeBytes),
          )}
          ). Release to open the confirmation dialog
        </div>
      )}
      <ul className="space-y-1 text-xs text-neutral-400">
        {segments.map((seg, i) => (
          <li
            key={i}
            className="flex items-center justify-between gap-2 rounded px-1 hover:bg-neutral-800/40"
            onContextMenu={(e) => openMenu(e, seg)}
          >
            <span className="flex items-center gap-1.5">
              <span
                className={`inline-block h-2.5 w-2.5 rounded-sm ${fillFor(seg)}`}
              />
              <span>
                {seg.kind === "partition" && seg.partition
                  ? partitionTitle(seg.partition, seg.sizeBytes)
                  : `Unallocated · ${formatBytes(seg.sizeBytes)}`}
              </span>
            </span>
            <span className="flex flex-wrap justify-end gap-1">
              {itemsFor(seg).items.map((item) => (
                <ActionButton key={item.label} item={item} />
              ))}
            </span>
          </li>
        ))}
      </ul>
      {menu && <ContextMenu menu={menu} onClose={closeMenu} />}
    </div>
  );
}

function partitionTitle(p: Partition, sizeBytes: number): string {
  const letter = p.driveLetter ? `${p.driveLetter}: ` : "";
  const bitlocker =
    p.bitlockerStatus !== "NotEncrypted" ? ` · BitLocker ${p.bitlockerStatus}` : "";
  return `${letter}${p.label ?? "(no label)"} · ${p.fileSystem} · ${formatBytes(sizeBytes)}${bitlocker}`;
}

function createHereBlocked(disk: Disk, seg: Segment): string | null {
  const diskReason = diskWriteBlocked(disk);
  if (diskReason) return diskReason;
  if (disk.partitionStyle === "RAW") return "Initialize the disk first (Initialize as GPT)";
  if (seg.sizeBytes < MIN_FREE_FOR_PARTITION) return "Too small to hold a partition";
  return null;
}

function createHereOperation(disk: Disk, seg: Segment): Operation {
  return {
    kind: "createPartition",
    disk,
    offsetBytes: seg.offsetBytes,
    freeBytes: seg.sizeBytes,
  };
}

function freeSpaceItems(
  disk: Disk,
  seg: Segment,
  onOperation: (op: Operation) => void,
): MenuItem[] {
  return [
    {
      label: "Create partition here",
      blocked: createHereBlocked(disk, seg),
      onClick: () => onOperation(createHereOperation(disk, seg)),
    },
  ];
}

/** Every action for a partition, in menu order. Shared by the row buttons and the right-click menu. */
function partitionItems(
  disk: Disk,
  partition: Partition,
  v2Enabled: boolean,
  onOperation: (op: Operation) => void,
  onMove: (disk: Disk, partition: Partition) => void,
  onProperties: (disk: Disk, partition: Partition) => void,
): MenuItem[] {
  const items: MenuItem[] = [
    {
      label: "Properties",
      blocked: null,
      onClick: () => onProperties(disk, partition),
    },
    {
      label: "Rename",
      blocked: relabelBlocked(disk, partition),
      onClick: () => onOperation({ kind: "setLabel", disk, partition }),
    },
    {
      label: "Resize",
      blocked: resizeBlocked(disk, partition),
      onClick: () => onOperation({ kind: "resizePartition", disk, partition }),
    },
    {
      label: partition.driveLetter ? "Change letter" : "Assign letter",
      blocked: letterBlocked(disk, partition),
      onClick: () => onOperation({ kind: "setDriveLetter", disk, partition }),
    },
  ];
  if (partition.driveLetter !== null) {
    items.push({
      label: "Remove letter",
      blocked: dismountBlocked(disk, partition),
      onClick: () => onOperation({ kind: "dismount", disk, partition }),
    });
  }
  items.push(
    {
      label: "Format",
      danger: true,
      blocked: formatBlocked(disk, partition),
      onClick: () => onOperation({ kind: "formatPartition", disk, partition }),
    },
    {
      label: "Delete",
      danger: true,
      blocked: deleteBlocked(disk, partition),
      onClick: () => onOperation({ kind: "deletePartition", disk, partition }),
    },
  );
  if (v2Enabled) {
    items.push({
      label: "Move (V2)",
      blocked: moveBlocked(disk, partition),
      onClick: () => onMove(disk, partition),
    });
  }
  return items;
}

/** A row action button. When blocked it stays visible but disabled, with the reason as a tooltip. */
function ActionButton({ item }: { item: MenuItem }) {
  const enabledStyle = item.danger
    ? "border-neutral-700 text-neutral-300 hover:border-red-700 hover:text-red-200"
    : "border-neutral-700 text-neutral-300 hover:border-amber-700 hover:text-amber-200";
  return (
    <button
      type="button"
      onClick={item.onClick}
      disabled={item.blocked !== null}
      title={item.blocked ?? undefined}
      className={`rounded border px-2 py-0.5 text-[11px] ${
        item.blocked !== null
          ? "cursor-not-allowed border-neutral-800 text-neutral-600"
          : enabledStyle
      }`}
    >
      {item.label}
    </button>
  );
}
