import type { Disk, Partition } from "../types";
import type { Operation } from "./OperationModal";
import { formatBytes } from "../lib/format";
import PartitionBar, { diskWriteBlocked } from "./PartitionBar";

interface Props {
  disks: Disk[];
  onOperation: (op: Operation) => void;
  v2Enabled: boolean;
  onMove: (disk: Disk, partition: Partition) => void;
}

function busTypeLabel(disk: Disk): string {
  return disk.isRemovable ? `${disk.busType} · removable` : disk.busType;
}

function freeBytesOf(disk: Disk): number {
  const used = disk.partitions.reduce((s, p) => s + p.sizeBytes, 0);
  return Math.max(0, disk.sizeBytes - used);
}

export default function DiskList({
  disks,
  onOperation,
  v2Enabled,
  onMove,
}: Props) {
  if (disks.length === 0) {
    return (
      <p className="text-sm text-neutral-500">No disks to show.</p>
    );
  }

  return (
    <div className="space-y-4">
      {disks.map((disk) => {
        const free = freeBytesOf(disk);
        const createBlocked =
          diskWriteBlocked(disk) ??
          (free > 0 ? null : "No unallocated space on this disk");
        return (
          <article
            key={disk.id}
            className="rounded-lg border border-neutral-800 bg-neutral-900 p-5"
          >
            <header className="mb-4 flex items-start justify-between gap-4">
              <div>
                <h2 className="text-lg font-medium">
                  Disk {disk.number} · {disk.model}
                </h2>
                <p className="mt-0.5 text-xs text-neutral-500">
                  {busTypeLabel(disk)} · {disk.partitionStyle} ·{" "}
                  {formatBytes(disk.sizeBytes)}
                  {disk.serial ? ` · S/N ${disk.serial}` : ""}
                  {free > 0 && ` · ${formatBytes(free)} unallocated`}
                </p>
              </div>
              <div className="flex flex-col items-end gap-1">
                {disk.isSystem && (
                  <span
                    className="rounded border border-amber-700 px-2 py-0.5 text-xs text-amber-400"
                    title="System disk: only online Windows resize of the running boot NTFS volume is allowed"
                  >
                    System disk (C: resize only)
                  </span>
                )}
                {!disk.isWritableV1 && !disk.isSystem && (
                  <span
                    className="rounded border border-neutral-700 px-2 py-0.5 text-xs text-neutral-500"
                    title="Internal disk: only external/USB disks can be modified for now"
                  >
                    Read-only (internal disk)
                  </span>
                )}
                <button
                  type="button"
                  onClick={() => onOperation({ kind: "createPartition", disk })}
                  disabled={createBlocked !== null}
                  title={createBlocked ?? undefined}
                  className={
                    createBlocked !== null
                      ? "cursor-not-allowed rounded border border-neutral-800 px-3 py-1 text-xs font-medium text-neutral-600"
                      : "rounded border border-amber-700 bg-amber-900/40 px-3 py-1 text-xs font-medium text-amber-200 hover:bg-amber-800/60"
                  }
                >
                  Create partition
                </button>
              </div>
            </header>
            <PartitionBar
              disk={disk}
              onOperation={onOperation}
              v2Enabled={v2Enabled}
              onMove={onMove}
            />
          </article>
        );
      })}
    </div>
  );
}
