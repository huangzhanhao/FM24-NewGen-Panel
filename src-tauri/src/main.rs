//! 桌面应用的可执行入口（binary crate）。
//!
//! 【职责分工】Tauri 约定把启动逻辑放进 lib.rs 的 run()，本文件只调用它——桌面端与移动端
//! 复用同一份 lib 代码，这里只是桌面这一侧的薄壳。
//!
//! 【windows_subsystem】Windows下，仅 release 构建以图形窗口运行、不弹控制台；debug 构建保留控制台便于查看输出。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

// 库名 fm24_newgen_panel_lib 来自 Cargo.toml 的 [lib] 段；run() 负责装配并启动整个 Tauri 应用。
fn main() { fm24_newgen_panel_lib::run() }
