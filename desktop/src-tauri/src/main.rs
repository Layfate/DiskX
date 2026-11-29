//! Diskora desktop: the same dashboard as `/ui/`, in a native window. It
//! talks to the admin API at the server URL entered on the sign-in screen;
//! the server must list this app's origin in `admin.allowed_origins`.
//!
//! The app has no capabilities beyond showing its window: no shell, file
//! system, or other plugin access.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    tauri::Builder::default()
        .run(tauri::generate_context!())
        .expect("error while running Diskora desktop");
}
