fn main() {
    // Release builds embed a manifest that requests administrator rights (UAC prompt at launch).
    // Dev builds (`tauri dev`) keep the default manifest: an exe that requires elevation can't be
    // started by a non-elevated `cargo run`, which would break the dev loop. In dev, the app shows
    // a banner instead when it isn't running as administrator.
    let mut windows = tauri_build::WindowsAttributes::new();
    if std::env::var("DEP_TAURI_DEV").as_deref() != Ok("true") {
        windows = windows.app_manifest(include_str!("windows-app-manifest.xml"));
    }
    println!("cargo:rerun-if-changed=windows-app-manifest.xml");
    tauri_build::try_build(tauri_build::Attributes::new().windows_attributes(windows))
        .expect("failed to run tauri-build");
}
