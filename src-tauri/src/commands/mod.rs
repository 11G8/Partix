// Tauri command handler modules.
//
// Conventions:
// - Read-only commands and write commands live in separate files (read.rs / write.rs).
// - Write commands get a _dangerous suffix in their function name.
// - Every command validates its input and must pass safety::guard before running.

pub mod read;
// V2 destructive commands (partition move). Only behind the alpha gate.
pub mod v2;
pub mod write;

// Maintenance commands: format, drive letter, wipe disk, MBR/GPT conversion, partition details.
pub mod maintenance;
