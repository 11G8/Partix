// V2 partition move modal (destructive, only reachable behind the alpha gate).
//
// Same flow as the other destructive operations: form → plan (preview) → type the disk model to confirm → execute.
// A move is destructive because it relocates data, but it is verified with a checkpoint + SHA256 round-trip
// and can be resumed, so it uses an amber warning rather than red (branding guide).

import { useState } from "react";
import type { Disk, MovePartitionPlan, Partition } from "../types";
import {
  executeMovePartition,
  planMovePartition,
} from "../lib/operations";
import { formatBytes } from "../lib/format";
import ProgressView from "./ProgressView";

const MIB = 1024 * 1024;

interface Props {
  disk: Disk;
  partition: Partition;
  onClose: () => void;
  onSuccess: () => void;
}

type Phase =
  | { stage: "form" }
  | { stage: "loadingPlan" }
  | { stage: "preview"; plan: MovePartitionPlan; typed: string }
  | { stage: "loadingExecute"; plan: MovePartitionPlan }
  | { stage: "done"; newStartLba: number }
  | { stage: "error"; message: string };

function errMessage(e: unknown): string {
  return typeof e === "string" ? e : e instanceof Error ? e.message : String(e);
}

export default function MovePartitionModal({
  disk,
  partition,
  onClose,
  onSuccess,
}: Props) {
  // New start offset (MiB). Default: the current offset (the user changes it to an offset in free space).
  const [newStartMib, setNewStartMib] = useState<number>(
    Math.round(partition.offsetBytes / MIB),
  );
  const [phase, setPhase] = useState<Phase>({ stage: "form" });

  const newStartBytes = Math.round(newStartMib) * MIB;

  const loadPlan = () => {
    setPhase({ stage: "loadingPlan" });
    planMovePartition(disk.id, partition.id, newStartBytes)
      .then((plan) => setPhase({ stage: "preview", plan, typed: "" }))
      .catch((e) => setPhase({ stage: "error", message: errMessage(e) }));
  };

  const execute = (plan: MovePartitionPlan) => {
    setPhase({ stage: "loadingExecute", plan });
    executeMovePartition(disk.id, partition.id, newStartBytes)
      .then((res) => {
        setPhase({ stage: "done", newStartLba: res.newStartLba });
      })
      .catch((e) => setPhase({ stage: "error", message: errMessage(e) }));
  };

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-black/60 p-4">
      <div className="w-full max-w-lg rounded-lg border border-amber-800 bg-neutral-900 p-6">
        <header className="mb-4">
          <h2 className="text-lg font-semibold text-amber-200">
            Move partition (V2 · alpha)
          </h2>
          <p className="mt-1 text-xs text-neutral-400">
            Disk {disk.number} · {disk.model} ·{" "}
            {partition.driveLetter ? partition.driveLetter + ": " : ""}
            {partition.label ?? "(no label)"} · {partition.fileSystem} ·{" "}
            {formatBytes(partition.sizeBytes)}
          </p>
        </header>

        <div className="mb-4 rounded border border-amber-800 bg-amber-950/40 p-3 text-xs text-amber-200">
          Moving copies the partition data to the new location and updates the partition table. If power
          is lost midway it resumes from a checkpoint, and integrity is verified with a SHA256 round-trip afterwards.
          <span className="text-amber-400"> Offline MBR/GPT data partitions are currently supported.</span>
        </div>

        {phase.stage === "form" && (
          <div className="space-y-4">
            <label className="block text-sm">
              <span className="text-neutral-300">New start offset (MiB)</span>
              <input
                type="number"
                min={1}
                value={newStartMib}
                onChange={(e) => setNewStartMib(Number(e.target.value))}
                className="mt-1 w-full rounded border border-neutral-700 bg-neutral-800 px-3 py-2 text-sm"
              />
              <span className="mt-1 block text-xs text-neutral-500">
                Current: {formatBytes(partition.offsetBytes)} (
                {Math.round(partition.offsetBytes / MIB)} MiB) · New position:{" "}
                {formatBytes(newStartBytes)} · can only move into unallocated space
              </span>
            </label>
            <div className="flex justify-end gap-2">
              <button
                type="button"
                onClick={onClose}
                className="rounded border border-neutral-700 px-3 py-1.5 text-sm text-neutral-300 hover:bg-neutral-800"
              >
                Cancel
              </button>
              <button
                type="button"
                onClick={loadPlan}
                disabled={newStartBytes === partition.offsetBytes}
                className="rounded border border-amber-700 bg-amber-900/40 px-3 py-1.5 text-sm font-medium text-amber-200 hover:bg-amber-800/60 disabled:opacity-40"
              >
                Preview
              </button>
            </div>
          </div>
        )}

        {phase.stage === "loadingPlan" && (
          <p className="text-sm text-neutral-400">Computing move plan...</p>
        )}

        {phase.stage === "preview" && (
          <div className="space-y-4">
            <div className="rounded border border-neutral-700 bg-neutral-800/60 p-3 text-sm">
              <p className="text-neutral-200">{phase.plan.summary}</p>
              <p className="mt-2 text-xs text-neutral-400">
                Direction: {phase.plan.direction} · Length:{" "}
                {phase.plan.lengthSectors.toLocaleString()} sectors · LBA{" "}
                {phase.plan.srcStartLba.toLocaleString()} →{" "}
                {phase.plan.newStartLba.toLocaleString()}
              </p>
            </div>
            <label className="block text-sm">
              <span className="text-neutral-300">
                To confirm, type the disk model{" "}
                <code className="text-amber-300">{disk.model}</code>
              </span>
              <input
                type="text"
                value={phase.typed}
                onChange={(e) =>
                  setPhase({ ...phase, typed: e.target.value })
                }
                className="mt-1 w-full rounded border border-neutral-700 bg-neutral-800 px-3 py-2 text-sm"
                autoFocus
              />
            </label>
            <div className="flex justify-end gap-2">
              <button
                type="button"
                onClick={() => setPhase({ stage: "form" })}
                className="rounded border border-neutral-700 px-3 py-1.5 text-sm text-neutral-300 hover:bg-neutral-800"
              >
                Back
              </button>
              <button
                type="button"
                disabled={phase.typed !== disk.model}
                onClick={() => execute(phase.plan)}
                className="rounded border border-amber-600 bg-amber-800/60 px-3 py-1.5 text-sm font-semibold text-amber-100 hover:bg-amber-700/70 disabled:opacity-40"
              >
                Run move
              </button>
            </div>
          </div>
        )}

        {phase.stage === "loadingExecute" && (
          <ProgressView note="Moving the partition. Don't turn off the power; if it's interrupted, it resumes from the checkpoint." />
        )}

        {phase.stage === "done" && (
          <div className="space-y-4">
            <p className="text-sm text-emerald-300">
              Move complete. The partition was moved to LBA{" "}
              {phase.newStartLba.toLocaleString()} and the SHA256 round-trip was verified.
            </p>
            <div className="flex justify-end">
              <button
                type="button"
                onClick={() => {
                  onSuccess();
                  onClose();
                }}
                className="rounded border border-emerald-700 bg-emerald-900/40 px-3 py-1.5 text-sm text-emerald-200 hover:bg-emerald-800/60"
              >
                Close
              </button>
            </div>
          </div>
        )}

        {phase.stage === "error" && (
          <div className="space-y-4">
            <div className="rounded border border-red-900 bg-red-950/40 p-3 text-sm text-red-300">
              <p className="font-medium">Move failed</p>
              <p className="mt-1 text-xs text-red-400">{phase.message}</p>
            </div>
            <div className="flex justify-end gap-2">
              <button
                type="button"
                onClick={() => setPhase({ stage: "form" })}
                className="rounded border border-neutral-700 px-3 py-1.5 text-sm text-neutral-300 hover:bg-neutral-800"
              >
                Retry
              </button>
              <button
                type="button"
                onClick={onClose}
                className="rounded border border-neutral-700 px-3 py-1.5 text-sm text-neutral-300 hover:bg-neutral-800"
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
