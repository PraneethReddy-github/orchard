fn main() {
    // Declaring the commands lets the capability file grant them one by one.
    tauri_build::try_build(tauri_build::Attributes::new().app_manifest(
        tauri_build::AppManifest::new().commands(&[
            "call",
            "current",
            "choose_folder",
            "choose_files",
            "open_saved",
            "wanted_page",
        ]),
    ))
    .expect("the desktop app configuration is not valid");
}
