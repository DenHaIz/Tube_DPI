fn main() {
    // Манифест asInvoker: права администратора приложение запрашивает само при запуске (system::relaunch_elevated),
    // иначе Windows не дала бы запускать и тестовые exe.
    let windows = tauri_build::WindowsAttributes::new().app_manifest(include_str!("app.manifest"));
    tauri_build::try_build(tauri_build::Attributes::new().windows_attributes(windows)).expect("tauri build");
}
