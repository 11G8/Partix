import { useCallback, useEffect, useState } from "react";
import DiskList from "./components/DiskList";
import MovePartitionModal from "./components/MovePartitionModal";
import OperationModal, { type Operation } from "./components/OperationModal";
import PropertiesModal from "./components/PropertiesModal";
import TransactionLogPanel from "./components/TransactionLogPanel";
import { isElevated } from "./lib/app";
import { listDisks } from "./lib/disks";
import { v2DestructiveEnabled } from "./lib/operations";
import type { Disk, Partition } from "./types";

interface MoveTarget {
  disk: Disk;
  partition: Partition;
}

type LoadState =
  | { kind: "loading" }
  | { kind: "ready"; disks: Disk[] }
  | { kind: "error"; message: string };

export default function App() {
  const [state, setState] = useState<LoadState>({ kind: "loading" });
  const [activeOp, setActiveOp] = useState<Operation | null>(null);
  const [activeMove, setActiveMove] = useState<MoveTarget | null>(null);
  const [activeProperties, setActiveProperties] = useState<MoveTarget | null>(null);
  const [v2Enabled, setV2Enabled] = useState(false);
  // null = not known yet. Without admin rights every write is blocked, so we explain it.
  const [elevated, setElevated] = useState<boolean | null>(null);
  // Refresh trigger for the transaction log panel: incremented when an operation succeeds.
  const [txnRefreshKey, setTxnRefreshKey] = useState(0);

  const refresh = useCallback(() => {
    setState({ kind: "loading" });
    listDisks()
      .then((disks) => setState({ kind: "ready", disks }))
      .catch((err: unknown) => {
        const message =
          typeof err === "string"
            ? err
            : err instanceof Error
              ? err.message
              : String(err);
        setState({ kind: "error", message });
      });
  }, []);

  useEffect(() => {
    refresh();
    // Query the V2 alpha gate state: decides whether the move UI is shown.
    v2DestructiveEnabled()
      .then(setV2Enabled)
      .catch(() => setV2Enabled(false));
    isElevated()
      .then(setElevated)
      .catch(() => setElevated(false));
  }, [refresh]);

  return (
    <main className="min-h-screen px-6 py-8">
      <header className="mb-8 flex items-end justify-between">
        <div className="flex items-center gap-3.5">
          <img src="/favicon.svg" alt="Partix logo" className="h-11 w-11 rounded-xl shadow-sm" />
          <div>
            <h1 className="text-3xl font-semibold tracking-tight">Partix</h1>
            <p className="mt-0.5 text-sm text-neutral-400">
              Open source partition manager for Windows.
            </p>
          </div>
        </div>
        <div className="flex items-center gap-2">
          {v2Enabled && (
            <span
              className="rounded border border-amber-700 bg-amber-950/40 px-2 py-0.5 text-xs text-amber-300"
              title="PARQ_ENABLE_V2_DESTRUCTIVE is on: partition move (V2) is available"
            >
              V2 destructive ON
            </span>
          )}
          <span className="rounded border border-neutral-700 px-2 py-0.5 text-xs text-neutral-400">
            V0
          </span>
        </div>
      </header>

      {elevated === false && (
        <div className="mb-6 rounded border border-amber-700 bg-amber-950/40 p-4 text-sm text-amber-200">
          <p className="font-medium">Partix is not running as administrator</p>
          <p className="mt-1 text-xs text-amber-300">
            Windows only lets administrators read the BitLocker status and change disks, so
            every change is blocked for now. Close Partix and start it again as administrator
            (from an administrator terminal: <code>npm run tauri dev</code>). The installed
            version asks for administrator rights automatically.
          </p>
        </div>
      )}

      <section className="mb-3 flex items-center justify-between">
        <h2 className="text-sm font-medium uppercase tracking-wide text-neutral-400">
          Disks
        </h2>
        <button
          type="button"
          onClick={refresh}
          className="text-xs text-neutral-500 hover:text-neutral-300"
        >
          Refresh
        </button>
      </section>

      {state.kind === "loading" && (
        <p className="text-sm text-neutral-500">Enumerating disks...</p>
      )}
      {state.kind === "error" && (
        <div className="rounded border border-red-900 bg-red-950/40 p-4 text-sm text-red-300">
          <p className="font-medium">Could not load disks.</p>
          <p className="mt-1 text-xs text-red-400">{state.message}</p>
        </div>
      )}
      {state.kind === "ready" && (
        <DiskList
          disks={state.disks}
          onOperation={setActiveOp}
          v2Enabled={v2Enabled}
          onMove={(disk, partition) => setActiveMove({ disk, partition })}
          onProperties={(disk, partition) => setActiveProperties({ disk, partition })}
        />
      )}

      <div className="mt-10">
        <TransactionLogPanel refreshKey={txnRefreshKey} />
      </div>

      <OperationModal
        operation={activeOp}
        onClose={() => setActiveOp(null)}
        onSuccess={() => {
          refresh();
          setTxnRefreshKey((k) => k + 1);
        }}
      />

      {activeProperties && (
        <PropertiesModal
          disk={activeProperties.disk}
          partition={activeProperties.partition}
          onClose={() => setActiveProperties(null)}
        />
      )}

      {activeMove && (
        <MovePartitionModal
          disk={activeMove.disk}
          partition={activeMove.partition}
          onClose={() => setActiveMove(null)}
          onSuccess={() => {
            refresh();
            setTxnRefreshKey((k) => k + 1);
          }}
        />
      )}
    </main>
  );
}
