// Progress shown while an operation runs. Windows' tools don't report a percentage, but every
// step is written to the transaction log as it starts and ends, so we poll the log and show the
// steps of the running operation, plus the elapsed time and an animated bar.

import { useEffect, useState } from "react";
import type { TransactionLog } from "../types";
import { listTransactions } from "../lib/transactions";

/** Friendly names for the backend step names. Unknown steps are shown as-is. */
const STEP_LABELS: Record<string, string> = {
  initialize_disk_gpt: "Initializing the disk (GPT)",
  new_partition: "Creating the partition",
  format_volume: "Formatting",
  set_volume_label: "Changing the label",
  remove_partition_access_path: "Removing the drive letter",
  remove_partition: "Deleting the partition",
  resize_partition: "Resizing",
  verify_resize: "Checking the new size",
  set_drive_letter: "Setting the drive letter",
  clear_disk: "Removing all partitions",
  secure_erase: "Overwriting every sector with zeros",
  initialize_disk: "Initializing the disk",
  set_partition_style: "Changing the partition style",
};

function stepLabel(name: string): string {
  return STEP_LABELS[name] ?? name.replace(/_/g, " ");
}

function formatElapsed(ms: number): string {
  const total = Math.floor(ms / 1000);
  const h = Math.floor(total / 3600);
  const m = Math.floor((total % 3600) / 60);
  const s = total % 60;
  const mm = String(m).padStart(h > 0 ? 2 : 1, "0");
  const ss = String(s).padStart(2, "0");
  return h > 0 ? `${h}:${mm}:${ss}` : `${mm}:${ss}`;
}

interface Props {
  /** Message under the steps, e.g. "Don't unplug the disk". */
  note: string;
}

export default function ProgressView({ note }: Props) {
  const [startedAt] = useState(() => Date.now());
  const [now, setNow] = useState(() => Date.now());
  const [log, setLog] = useState<TransactionLog | null>(null);

  useEffect(() => {
    let cancelled = false;
    const poll = () => {
      setNow(Date.now());
      listTransactions()
        .then((logs) => {
          if (cancelled) return;
          // The running operation: unfinished, started after this view opened (2 s of slack).
          const running = logs.find(
            (l) =>
              l.result === null && l.started_at_unix_nanos / 1_000_000 >= startedAt - 2000,
          );
          setLog(running ?? null);
        })
        .catch(() => {
          // Progress is best-effort: the operation itself reports success or failure.
        });
    };
    poll();
    const id = window.setInterval(poll, 1000);
    return () => {
      cancelled = true;
      window.clearInterval(id);
    };
  }, [startedAt]);

  const steps = log?.steps ?? [];
  const current = steps.find((s) => s.status === "running");

  return (
    <div className="space-y-3">
      <div className="flex items-baseline justify-between gap-3">
        <p className="text-sm font-medium text-amber-300">
          {current ? stepLabel(current.name) : "Working"}...
        </p>
        <span className="font-mono text-xs text-neutral-400">
          {formatElapsed(now - startedAt)}
        </span>
      </div>
      <div className="h-2 w-full overflow-hidden rounded bg-neutral-800">
        <div className="partix-indeterminate h-full w-1/4 rounded bg-amber-500" />
      </div>
      {steps.length > 0 && (
        <ol className="space-y-0.5 text-xs">
          {steps.map((s, i) => (
            <li key={i} className="flex items-center gap-2">
              <span
                className={
                  s.status === "done"
                    ? "text-emerald-400"
                    : s.status === "failed"
                      ? "text-red-400"
                      : s.status === "running"
                        ? "text-amber-400"
                        : "text-neutral-600"
                }
              >
                {s.status === "done"
                  ? "✓"
                  : s.status === "failed"
                    ? "✕"
                    : s.status === "running"
                      ? "●"
                      : "○"}
              </span>
              <span className={s.status === "running" ? "text-neutral-200" : "text-neutral-400"}>
                {stepLabel(s.name)}
              </span>
            </li>
          ))}
        </ol>
      )}
      <p className="text-xs text-neutral-500">{note}</p>
    </div>
  );
}
