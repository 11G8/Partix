// Read-only properties dialog for a partition: what Partix already knows plus details Windows
// reports on demand (partition type, used/free space, health).

import { useEffect, useState } from "react";
import type { Disk, Partition, PartitionDetails } from "../types";
import { getPartitionDetails } from "../lib/operations";
import { formatBytes } from "../lib/format";

interface Props {
  disk: Disk;
  partition: Partition;
  onClose: () => void;
}

type Load =
  | { kind: "loading" }
  | { kind: "ready"; details: PartitionDetails }
  | { kind: "error"; message: string };

function errMessage(e: unknown): string {
  return typeof e === "string" ? e : e instanceof Error ? e.message : String(e);
}

export default function PropertiesModal({ disk, partition, onClose }: Props) {
  const [load, setLoad] = useState<Load>({ kind: "loading" });

  useEffect(() => {
    let cancelled = false;
    getPartitionDetails(disk.id, partition.id)
      .then((details) => !cancelled && setLoad({ kind: "ready", details }))
      .catch((e: unknown) => !cancelled && setLoad({ kind: "error", message: errMessage(e) }));
    return () => {
      cancelled = true;
    };
  }, [disk.id, partition.id]);

  const d = load.kind === "ready" ? load.details : null;
  const used =
    d?.volumeSizeBytes != null && d.freeBytes != null ? d.volumeSizeBytes - d.freeBytes : null;
  const usedPct =
    used != null && d?.volumeSizeBytes ? Math.round((used / d.volumeSizeBytes) * 100) : null;

  const rows: [string, string][] = [
    ["Disk", `#${disk.number} · ${disk.model} (${disk.busType}, ${disk.partitionStyle})`],
    ["Partition number", `#${partition.index}`],
    ["Drive letter", partition.driveLetter ? `${partition.driveLetter}:` : "(none)"],
    ["Label", partition.label ?? "(none)"],
    ["File system", partition.fileSystem],
    ["Size", `${formatBytes(partition.sizeBytes)} (${partition.sizeBytes.toLocaleString()} bytes)`],
    ["Start offset", `${formatBytes(partition.offsetBytes)} (${partition.offsetBytes.toLocaleString()} bytes)`],
    ["BitLocker", partition.bitlockerStatus],
    [
      "Flags",
      [
        partition.isBoot && "boot",
        partition.isSystem && "system",
        partition.isHidden && "hidden",
        partition.isInUse && "mounted",
      ]
        .filter(Boolean)
        .join(", ") || "(none)",
    ],
  ];
  if (d) {
    rows.push(["Windows type", d.partitionType ?? "(unknown)"]);
    if (d.gptType) rows.push(["GPT type", d.gptType]);
    if (d.mbrType != null) rows.push(["MBR type", `0x${d.mbrType.toString(16).toUpperCase()}`]);
    if (d.healthStatus) rows.push(["Health", d.healthStatus]);
  }

  return (
    <div
      className="fixed inset-0 z-50 flex items-center justify-center bg-black/60 backdrop-blur-sm"
      role="dialog"
      aria-modal="true"
    >
      <div className="w-full max-w-lg rounded-lg border border-neutral-700 bg-neutral-900 p-6 shadow-2xl">
        <header className="mb-4 flex items-start justify-between gap-4">
          <h2 className="text-lg font-semibold">
            Properties: partition #{partition.index}
            {partition.driveLetter ? ` (${partition.driveLetter}:)` : ""}
          </h2>
          <button
            type="button"
            onClick={onClose}
            className="rounded px-2 py-0.5 text-sm text-neutral-400 hover:bg-neutral-800 hover:text-neutral-200"
            aria-label="Close"
          >
            ✕
          </button>
        </header>

        {usedPct != null && used != null && d?.freeBytes != null && (
          <div className="mb-4">
            <div className="h-3 w-full overflow-hidden rounded bg-neutral-700">
              <div className="h-full bg-sky-600" style={{ width: `${usedPct}%` }} />
            </div>
            <p className="mt-1 text-xs text-neutral-400">
              {formatBytes(used)} used ({usedPct}%) · {formatBytes(d.freeBytes)} free
            </p>
          </div>
        )}

        <dl className="grid grid-cols-[max-content_1fr] gap-x-4 gap-y-1 text-sm">
          {rows.map(([k, v]) => (
            <div key={k} className="contents">
              <dt className="text-neutral-500">{k}</dt>
              <dd className="break-all text-neutral-200">{v}</dd>
            </div>
          ))}
        </dl>

        {load.kind === "loading" && (
          <p className="mt-3 text-xs text-neutral-500">Asking Windows for more details...</p>
        )}
        {load.kind === "error" && (
          <p className="mt-3 text-xs text-red-400">Could not load more details: {load.message}</p>
        )}

        <div className="mt-5 flex justify-end">
          <button
            type="button"
            onClick={onClose}
            className="rounded bg-neutral-700 px-4 py-1.5 text-sm text-neutral-100 hover:bg-neutral-600"
          >
            Close
          </button>
        </div>
      </div>
    </div>
  );
}
