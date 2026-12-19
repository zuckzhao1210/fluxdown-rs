#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    if let Some(code) = fluxdown_lib::run_cli() {
        std::process::exit(code);
    }
    fluxdown_lib::run();
}
