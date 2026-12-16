#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

//! GPUI 桌面入口（需启用 `gpui` feature）。

fn main() {
    qq_ui::app::run();
}
