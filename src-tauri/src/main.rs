// Modified for Mouban (2026): independent branding, desktop companion, reminder interaction and startup reliability.
// Prevents additional console window on Windows in release, DO NOT REMOVE!!
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    mouban_lib::run()
}
