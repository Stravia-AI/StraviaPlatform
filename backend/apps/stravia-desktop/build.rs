#[path = "src/ipc.rs"]
mod ipc;

fn main() {
    tauri_build::try_build(
        tauri_build::Attributes::new()
            .app_manifest(tauri_build::AppManifest::new().commands(ipc::DESKTOP_COMMANDS)),
    )
    .expect("failed to build the Tauri application");
}
