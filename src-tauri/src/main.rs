// Prevents additional console window on Windows in release, DO NOT REMOVE!!
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod crash;

fn main() {
    if !crash::start() {
        labric_sync_lib::run();
    }
}
