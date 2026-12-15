pub mod activity;
pub mod arbiter;
pub mod collector;
pub mod claude_mem;
pub mod claude_mem_guard;
pub mod commands;
pub mod config;
pub mod control;
pub mod engines;
pub mod gpu;
pub mod hierarchy_env;
pub mod hooks;
pub mod journal;
pub mod ollama;
pub mod ollama_gpus;
pub mod user_env;
pub mod poller;
pub mod procs;
pub mod snapshot;
pub mod state;
pub mod tray;

fn should_keep_running(exit_code: Option<i32>) -> bool {
    exit_code.is_none()
}

fn reconcile_claude_mem_guard(app: tauri::AppHandle) {
    tauri::async_runtime::spawn(async move {
        use tauri::Manager;
        let state = app.state::<state::AppState>();
        let client = claude_mem_guard::SettingsClient::new(state.http.clone(), claude_mem::WORKER_BASE);
        match claude_mem_guard::reconcile_open_groups(&client, &journal::default_path()).await {
            Ok(Some(prev)) => commands::push_notice(&app, &state, format!("Respaldo de claude-mem restaurado a '{prev}' tras un cierre anterior sin cerrar")),
            Ok(None) => {}
            Err(error) => commands::push_notice(&app, &state, format!("No se pudo reconciliar el respaldo de claude-mem al iniciar: {error}")),
        }
    });
}

pub fn run() {
    let config_path = config::config_path();
    let (loaded, notices) = match config::load_or_create(&config_path) {
        Ok(config) => (config, Vec::new()),
        Err(reason) => (
            config::Config::default(),
            vec![format!("Config inválida en {}: {reason}. Se usan valores por defecto.", config_path.display())],
        ),
    };
    let state = state::AppState::new(config_path, loaded);
    *state.notices.lock().unwrap() = notices;
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| tray::show_panel(app)))
        .plugin(tauri_plugin_autostart::init(tauri_plugin_autostart::MacosLauncher::LaunchAgent, Some(vec!["--hidden"])))
        .manage(state)
        .invoke_handler(tauri::generate_handler![
            commands::get_snapshot,
            commands::take_notices,
            commands::list_models,
            commands::pause_ollama,
            commands::resume_ollama,
            commands::pause_engine,
            commands::resume_engine,
            commands::switch_engine,
            commands::engine_status,
            commands::unload_model,
            commands::load_model,
            commands::delete_model,
            commands::copy_model,
            commands::pull_model,
            commands::get_config,
            commands::save_config,
            commands::list_ollama_gpus,
            commands::list_gpu_inventory,
            commands::list_gpu_locations,
            commands::preview_gpu_hierarchy,
            commands::apply_gpu_hierarchy,
            commands::claude_mem_status,
            commands::undo_journal_group,
            commands::list_journal_groups,
        ])
        .setup(|app| {
            tray::build(app.handle())?;
            if !std::env::args().any(|arg| arg == "--hidden") {
                tray::show_panel(app.handle());
            }
            poller::spawn(app.handle().clone());
            commands::initialize_gpu_hierarchy(app.handle().clone());
            reconcile_claude_mem_guard(app.handle().clone());
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error al iniciar Corral")
        .run(|_app, event| {
            if let tauri::RunEvent::ExitRequested { api, code, .. } = event {
                if should_keep_running(code) {
                    api.prevent_exit();
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closing_the_last_window_keeps_the_tray_alive_but_quit_exits() {
        assert!(should_keep_running(None));
        assert!(!should_keep_running(Some(0)));
    }
}

