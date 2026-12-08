// Окно без консоли в сборке release.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    tube_dpi_lib::run()
}
