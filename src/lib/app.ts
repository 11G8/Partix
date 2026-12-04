import { invoke } from "@tauri-apps/api/core";

/** Whether Partix is running as administrator (needed to read BitLocker status and modify disks). */
export async function isElevated(): Promise<boolean> {
  return invoke<boolean>("is_elevated");
}
