import { invoke } from "@tauri-apps/api/core";
import type { Disk } from "../types";

// Client wrapper for the backend commands::read::list_disks.
// The backend queries WMI (MSFT_Disk/Partition/Volume) read-only.
// Errors are the Rust ParqError converted into a human-readable string.
export async function listDisks(): Promise<Disk[]> {
  return invoke<Disk[]>("list_disks");
}
