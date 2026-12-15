#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use corral_lib::gpu::inventory::probe;

fn main() {
    // Antes de run(): el plugin single-instance reenviaría los argumentos a la instancia viva.
    if probe::is_probe_invocation(std::env::args_os()) {
        std::process::exit(probe::run_child_probe());
    }
    corral_lib::run()
}
