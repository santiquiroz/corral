use crate::config::{self, Config, EngineKind, GpuHierarchy, HierarchyMode};
use crate::control::{self, PauseReport, ResumeReport};
use crate::gpu::inventory::{match_hierarchy, reconcile_hierarchy, ResolvedGpu};
use crate::hierarchy_env::{fallback_env, hierarchy_env, persisted_vars};
use crate::ollama::{InstalledModel, OllamaClient};
use crate::ollama_gpus::{verify_discovery, Mismatch};
use crate::snapshot::{PausedBy, Snapshot};
use crate::state::AppState;
use serde::Serialize;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter, Manager, State};

#[derive(Clone, Serialize)]
struct PullProgressEvent {
    name: String,
    status: String,
    completed: Option<u64>,
    total: Option<u64>,
}

#[derive(Clone, Serialize)]
struct PullDoneEvent {
    name: String,
    error: Option<String>,
}

pub fn push_notice(app: &AppHandle, state: &AppState, message: String) {
    state.notices.lock().unwrap().push(message.clone());
    let _ = app.emit("notice", message);
}

#[tauri::command]
pub fn take_notices(state: State<'_, AppState>) -> Vec<String> {
    std::mem::take(&mut *state.notices.lock().unwrap())
}

pub async fn do_pause(app: &AppHandle, state: &AppState) -> Result<PauseReport, String> {
    let _lifecycle = state.lifecycle.lock().await;
    pause_locked(app, state).await
}

async fn pause_locked(app: &AppHandle, state: &AppState) -> Result<PauseReport, String> {
    *state.paused_by.lock().unwrap() = Some(PausedBy::User);
    let client = state.client.read().await.clone();
    let install_dir = state.config.read().await.ollama_install_dir.clone();
    let result = control::pause(&client, state.procs.as_ref(), &install_dir).await.map_err(|e| e.to_string());
    if let Err(message) = &result {
        push_notice(app, state, message.clone());
    }
    state.wake.notify_one();
    result
}

pub async fn do_resume(app: &AppHandle, state: &AppState) -> Result<ResumeReport, String> {
    let _lifecycle = state.lifecycle.lock().await;
    resume_locked(app, state).await
}

async fn resume_locked(app: &AppHandle, state: &AppState) -> Result<ResumeReport, String> {
    let result = resume_action(Some(app), state).await;
    match &result {
        Err(message) => push_notice(app, state, message.clone()),
        Ok(report) => {
            for hook in report.hooks.iter().filter(|h| !h.ok) {
                push_notice(app, state, format!("El aviso {} falló: {}", hook.name, hook.detail));
            }
        }
    }
    result
}

fn launch_env_for_hierarchy(
    hierarchy: &GpuHierarchy,
    inventory: Result<Vec<crate::gpu::inventory::GpuIdentity>, String>,
) -> (Vec<(String, Option<String>)>, Option<String>) {
    match inventory {
        Ok(inventory) => {
            let (devices, _) = reconcile_hierarchy(&hierarchy.devices, &inventory, hierarchy.new_discrete);
            let resolved = match_hierarchy(&devices, &inventory);
            match hierarchy_env(&resolved, hierarchy.mode) {
                Ok(env) => (env, None),
                Err(message) => (fallback_env(hierarchy), Some(format!("Se usa el entorno sin índices: {message}"))),
            }
        }
        Err(message) => (fallback_env(hierarchy), Some(format!("Sonda de GPUs fallida; entorno sin índices: {message}"))),
    }
}

async fn resume_action(app: Option<&AppHandle>, state: &AppState) -> Result<ResumeReport, String> {
    *state.paused_by.lock().unwrap() = None;
    let client = state.client.read().await.clone();
    let config = state.config.read().await.clone();
    let timeout = Duration::from_secs(config.resume_timeout_secs);
    let (env, notice) = if let Some(hierarchy) = &config.gpu_hierarchy {
        let inventory = fresh_inventory().await;
        launch_env_for_hierarchy(hierarchy, inventory)
    } else {
        (
            crate::ollama_gpus::gpu_profile_env(&config.gpu_profile, config.igpu_enabled, std::env::consts::OS),
            None,
        )
    };
    if let (Some(app), Some(message)) = (app, notice) {
        push_notice(app, state, message);
    }
    let result = control::resume(&client, state.launcher.as_ref(), &config.ollama_install_dir, &config.hooks, &state.http, &env, timeout)
        .await
        .map_err(|e| e.to_string());
    if result.as_ref().is_ok_and(|report| report.launched) {
        *state.last_launch_env.lock().unwrap() = env;
    }
    state.wake.notify_one();
    result
}

async fn client(state: &AppState) -> OllamaClient {
    state.client.read().await.clone()
}

#[tauri::command]
pub async fn get_snapshot(state: State<'_, AppState>) -> Result<Option<Snapshot>, String> {
    Ok(state.latest.lock().unwrap().clone())
}

#[tauri::command]
pub async fn list_models(state: State<'_, AppState>) -> Result<Vec<InstalledModel>, String> {
    client(&state).await.installed().await.map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn pause_ollama(app: AppHandle, state: State<'_, AppState>) -> Result<PauseReport, String> {
    do_pause(&app, &state).await
}

#[tauri::command]
pub async fn resume_ollama(app: AppHandle, state: State<'_, AppState>) -> Result<ResumeReport, String> {
    do_resume(&app, &state).await
}

#[derive(Clone, Serialize)]
pub struct EngineStatusView {
    pub kind: String,
    pub running: bool,
    pub models: Vec<String>,
}

pub async fn engine_status_action(state: &AppState) -> EngineStatusView {
    let config = state.config.read().await.clone();
    let engine = state.engine.read().await.clone();
    let running = engine.health_ok().await;
    let models = engine.loaded_models().await.unwrap_or_default();
    EngineStatusView { kind: config.engines.kind.as_str().to_string(), running, models }
}

#[tauri::command]
pub async fn engine_status(state: State<'_, AppState>) -> Result<EngineStatusView, String> {
    Ok(engine_status_action(&state).await)
}

/// Pausa/reanudación de Ollama con el candado `lifecycle` ya tomado (cambio de motor).
struct OllamaLifecycle<'a> {
    app: &'a AppHandle,
    state: &'a AppState,
}

impl crate::engines::EngineLifecycle for OllamaLifecycle<'_> {
    fn pause_ollama(&self) -> futures_util::future::BoxFuture<'_, Result<(), String>> {
        Box::pin(async move { pause_locked(self.app, self.state).await.map(|_| ()) })
    }

    fn resume_ollama(&self) -> futures_util::future::BoxFuture<'_, Result<(), String>> {
        Box::pin(async move { resume_locked(self.app, self.state).await.map(|_| ()) })
    }
}

pub async fn switch_engine_action(app: &AppHandle, state: &AppState, kind: EngineKind) -> Result<(), String> {
    let _lifecycle = state.lifecycle.lock().await;
    let config = state.config.read().await.clone();
    let old_kind = config.engines.kind;
    if kind == old_kind {
        return Ok(());
    }
    let old_engine = state.engine.read().await.clone();
    let ollama_client = OllamaClient::new(&config.ollama_url);
    // Strata: el perfil debe declarar el puerto de ollama_url antes de tocar nada.
    let target: std::sync::Arc<dyn crate::engines::EngineAdapter> = match kind {
        EngineKind::Strata => {
            let strata = crate::engines::build_strata_engine(&config, state.http.clone());
            crate::engines::strata::validate_profile_port(&strata, crate::engines::port_from_url(&config.ollama_url)).await?;
            std::sync::Arc::new(strata)
        }
        _ => crate::engines::build_engine(kind, &config, ollama_client.clone(), state.http.clone())?,
    };
    let rebuilt_old = crate::engines::build_engine(old_kind, &config, ollama_client, state.http.clone())?;
    let lifecycle = OllamaLifecycle { app, state };
    let timeout = Duration::from_secs(config.resume_timeout_secs.max(1));
    let outcome = crate::engines::switch_core(
        old_kind,
        old_engine,
        kind,
        target,
        rebuilt_old,
        &lifecycle,
        &config.engines.active_model,
        timeout,
    )
    .await;
    match outcome {
        Ok(engine) => {
            *state.engine.write().await = engine;
            let mut next = state.config.write().await;
            next.engines.kind = kind;
            config::save(&state.config_path, &next)?;
            state.wake.notify_one();
            Ok(())
        }
        Err((message, engine)) => {
            *state.engine.write().await = engine;
            state.wake.notify_one();
            push_notice(app, state, message.clone());
            Err(message)
        }
    }
}

#[tauri::command]
pub async fn switch_engine(app: AppHandle, state: State<'_, AppState>, kind: EngineKind) -> Result<(), String> {
    switch_engine_action(&app, &state, kind).await
}

async fn pause_engine_locked(app: &AppHandle, state: &AppState) -> Result<(), String> {
    let config = state.config.read().await.clone();
    if config.engines.kind == EngineKind::Ollama {
        return pause_locked(app, state).await.map(|_| ());
    }
    *state.paused_by.lock().unwrap() = Some(PausedBy::User);
    let engine = state.engine.read().await.clone();
    let result = engine.stop_engine().await;
    if let Err(message) = &result {
        push_notice(app, state, message.clone());
    }
    state.wake.notify_one();
    result
}

async fn resume_engine_locked(app: &AppHandle, state: &AppState) -> Result<(), String> {
    let config = state.config.read().await.clone();
    if config.engines.kind == EngineKind::Ollama {
        return resume_locked(app, state).await.map(|_| ());
    }
    let engine = state.engine.read().await.clone();
    let names = if config.engines.active_model.is_empty() {
        Vec::new()
    } else {
        vec![config.engines.active_model.clone()]
    };
    match engine.load_models(&names).await {
        Ok(_) => {
            *state.paused_by.lock().unwrap() = None;
            for hook in crate::hooks::run_hooks_for_event(&state.http, &config.hooks, "recover").await.iter().filter(|h| !h.ok) {
                push_notice(app, state, format!("El aviso {} falló: {}", hook.name, hook.detail));
            }
            state.wake.notify_one();
            Ok(())
        }
        Err(message) => {
            push_notice(app, state, message.clone());
            Err(message)
        }
    }
}

#[tauri::command]
pub async fn pause_engine(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    let _lifecycle = state.lifecycle.lock().await;
    pause_engine_locked(&app, &state).await
}

#[tauri::command]
pub async fn resume_engine(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    let _lifecycle = state.lifecycle.lock().await;
    resume_engine_locked(&app, &state).await
}

#[tauri::command]
pub async fn unload_model(state: State<'_, AppState>, name: String) -> Result<(), String> {
    let result = client(&state).await.unload(&name).await.map_err(|e| e.to_string());
    state.wake.notify_one();
    result
}

pub async fn load_action(state: &AppState, name: &str) -> Result<(), String> {
    let keep_alive = state.config.read().await.load_keep_alive.clone();
    let result = client(state).await.load(name, &keep_alive).await.map_err(|e| e.to_string());
    state.wake.notify_one();
    result
}

#[tauri::command]
pub async fn load_model(app: AppHandle, state: State<'_, AppState>, name: String) -> Result<(), String> {
    let result = load_action(&state, &name).await;
    match &result {
        Err(message) => push_notice(&app, &state, message.clone()),
        Ok(()) => suppress_after_manual_load(&state).await,
    }
    result
}

/// Una carga manual con un juego abierto suprime al árbitro hasta que el juego cambie.
pub async fn suppress_after_manual_load(state: &AppState) {
    let games = current_games(state);
    state.arbiter.lock().await.on_manual_load(&games);
}

fn current_games(state: &AppState) -> Vec<crate::arbiter::GameOnGpu> {
    state.latest.lock().unwrap().as_ref().map(crate::arbiter::games_from_snapshot).unwrap_or_default()
}

/// Efectos de ciclo de vida para el árbitro. Se usa con el candado `lifecycle`
/// ya tomado (poller o Deshacer), por eso llama a las rutas sin candado.
pub struct AppArbiterHost<'a> {
    pub state: &'a AppState,
}

impl crate::arbiter::ArbiterHost for AppArbiterHost<'_> {
    fn pause_all(&self) -> futures_util::future::BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            *self.state.paused_by.lock().unwrap() = Some(PausedBy::Rule);
            if self.state.config.read().await.engines.kind != EngineKind::Ollama {
                // llama/Strata: pausar es detener el motor, sin matar procesos de Ollama.
                let engine = self.state.engine.read().await.clone();
                let result = engine.stop_engine().await;
                self.state.wake.notify_one();
                return result;
            }
            let client = self.state.client.read().await.clone();
            let install_dir = self.state.config.read().await.ollama_install_dir.clone();
            let result = control::pause(&client, self.state.procs.as_ref(), &install_dir).await.map(|_| ()).map_err(|e| e.to_string());
            self.state.wake.notify_one();
            result
        })
    }

    fn resume(&self) -> futures_util::future::BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            if self.state.config.read().await.engines.kind != EngineKind::Ollama {
                let config = self.state.config.read().await.clone();
                let engine = self.state.engine.read().await.clone();
                let names = if config.engines.active_model.is_empty() {
                    Vec::new()
                } else {
                    vec![config.engines.active_model.clone()]
                };
                engine.load_models(&names).await.map(|_| ())?;
                // Sin hooks de resume de Ollama: solo los de recuperación.
                let failed: Vec<String> = crate::hooks::run_hooks_for_event(&self.state.http, &config.hooks, "recover")
                    .await
                    .iter()
                    .filter(|h| !h.ok)
                    .map(|h| format!("El aviso {} falló: {}", h.name, h.detail))
                    .collect();
                return if failed.is_empty() { Ok(()) } else { Err(failed.join("; ")) };
            }
            let report = resume_action(None, self.state).await?;
            let failed: Vec<String> = report.hooks.iter().filter(|h| !h.ok).map(|h| format!("El aviso {} falló: {}", h.name, h.detail)).collect();
            if failed.is_empty() { Ok(()) } else { Err(failed.join("; ")) }
        })
    }

    fn run_hooks(&self, event: &'static str) -> futures_util::future::BoxFuture<'_, Vec<String>> {
        Box::pin(async move {
            let hooks = self.state.config.read().await.hooks.clone();
            crate::hooks::run_hooks_for_event(&self.state.http, &hooks, event)
                .await
                .into_iter()
                .filter(|h| !h.ok)
                .map(|h| format!("El aviso {} falló: {}", h.name, h.detail))
                .collect()
        })
    }
}

pub async fn undo_journal_group_action(state: &AppState, id: &str) -> Result<Vec<String>, String> {
    let _lifecycle = state.lifecycle.lock().await;
    let games = current_games(state);
    let engine = state.engine.read().await.clone();
    let guard = crate::claude_mem_guard::SettingsClient::new(state.http.clone(), crate::claude_mem::WORKER_BASE);
    let host = AppArbiterHost { state };
    let ctx = crate::arbiter::StepContext::new(engine.as_ref(), &host, &state.journal_path, Some(&guard));
    let result = state.arbiter.lock().await.undo(id, &games, &ctx).await;
    state.wake.notify_one();
    result
}

#[tauri::command]
pub async fn undo_journal_group(app: AppHandle, state: State<'_, AppState>, id: String) -> Result<(), String> {
    match undo_journal_group_action(&state, &id).await {
        Ok(notices) => {
            for notice in notices {
                push_notice(&app, &state, notice);
            }
            Ok(())
        }
        Err(message) => {
            push_notice(&app, &state, message.clone());
            Err(message)
        }
    }
}

const JOURNAL_LIST_LIMIT: usize = 30;

/// Grupos del journal, el más reciente primero.
pub fn recent_groups(path: &std::path::Path, limit: usize) -> Vec<crate::journal::JournalGroup> {
    crate::journal::load_groups(path).into_iter().rev().take(limit).collect()
}

#[tauri::command]
pub async fn list_journal_groups(state: State<'_, AppState>) -> Result<Vec<crate::journal::JournalGroup>, String> {
    let path = state.journal_path.clone();
    tauri::async_runtime::spawn_blocking(move || recent_groups(&path, JOURNAL_LIST_LIMIT)).await.map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn delete_model(state: State<'_, AppState>, name: String) -> Result<(), String> {
    client(&state).await.delete(&name).await.map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn copy_model(state: State<'_, AppState>, source: String, destination: String) -> Result<(), String> {
    client(&state).await.copy(&source, &destination).await.map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn pull_model(app: AppHandle, state: State<'_, AppState>, name: String) -> Result<(), String> {
    let ollama = client(&state).await;
    tauri::async_runtime::spawn(async move {
        let progress_app = app.clone();
        let progress_name = name.clone();
        let result = ollama
            .pull(&name, move |p| {
                let event = PullProgressEvent { name: progress_name.clone(), status: p.status, completed: p.completed, total: p.total };
                let _ = progress_app.emit("pull-progress", event);
            })
            .await;
        let _ = app.emit("pull-done", PullDoneEvent { name, error: result.err().map(|e| e.to_string()) });
    });
    Ok(())
}

#[tauri::command]
pub async fn get_config(state: State<'_, AppState>) -> Result<Config, String> {
    Ok(state.config.read().await.clone())
}

#[tauri::command]
pub async fn save_config(app: AppHandle, state: State<'_, AppState>, config: Config) -> Result<(), String> {
    let _profile_action = state.gpu_profile_apply.lock().await;
    let config = config::validate(config)?;
    let mut current = state.config.write().await;
    config::validate_gpu_config_change(&current, &config)?;
    let previous_kind = current.engines.kind;
    config::save(&state.config_path, &config)?;
    *state.client.write().await = OllamaClient::new(&config.ollama_url);
    // Reconstruir el adaptador desde la config nueva. Con el mismo motor
    // llama/Strata se conserva la instancia viva (tiene el proceso hijo); el
    // cambio de motor real pasa por `switch_engine`.
    match crate::engines::build_engine(config.engines.kind, &config, OllamaClient::new(&config.ollama_url), state.http.clone()) {
        Ok(engine) => {
            if config.engines.kind != previous_kind || config.engines.kind == EngineKind::Ollama {
                *state.engine.write().await = engine;
            }
        }
        Err(error) => push_notice(
            &app,
            &state,
            format!("La configuración se guardó, pero el motor {} no se pudo construir: {error}. Se conserva el anterior.", config.engines.kind.as_str()),
        ),
    }
    *current = config;
    state.wake.notify_one();
    Ok(())
}

#[tauri::command]
pub async fn list_ollama_gpus() -> Result<Vec<crate::ollama_gpus::OllamaGpu>, String> {
    tauri::async_runtime::spawn_blocking(crate::ollama_gpus::list_ollama_gpus).await.map_err(|e| e.to_string())
}

async fn save_hierarchy(state: &AppState, hierarchy: GpuHierarchy) -> Result<(), String> {
    let mut current = state.config.write().await;
    let next = config::validate(Config { gpu_hierarchy: Some(hierarchy), ..current.clone() })?;
    config::save(&state.config_path, &next)?;
    *current = next;
    Ok(())
}

pub async fn apply_gpu_hierarchy_with<P, PF, R, F>(
    state: &AppState,
    hierarchy: GpuHierarchy,
    resolved: &[ResolvedGpu],
    persist: P,
    restart: R,
) -> Result<(), String>
where
    P: FnOnce(&[(String, Option<String>)]) -> PF,
    PF: std::future::Future<Output = Result<(), String>>,
    R: FnOnce() -> F,
    F: std::future::Future<Output = Result<(), String>>,
{
    let _profile_action = state.gpu_profile_apply.lock().await;
    let env = hierarchy_env(resolved, hierarchy.mode)?;
    let to_persist = persisted_vars(&env);
    save_hierarchy(state, hierarchy).await?;
    persist(&to_persist).await?;
    let _lifecycle = state.lifecycle.lock().await;
    restart().await
}

async fn persist_gpu_env(env: Vec<(String, Option<String>)>) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || crate::user_env::persist(&env)).await.map_err(|e| e.to_string())?
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

async fn wait_discovery_after(launch_ms: i64, timeout: Duration) -> Vec<crate::ollama_gpus::OllamaGpu> {
    let deadline = Instant::now() + timeout;
    let mut previous = Vec::new();
    loop {
        let gpus = tauri::async_runtime::spawn_blocking(move || crate::ollama_gpus::list_ollama_gpus_after(launch_ms)).await.unwrap_or_default();
        if gpus.iter().any(|gpu| !gpu.dropped) && gpus == previous {
            return gpus;
        }
        if Instant::now() >= deadline {
            return gpus;
        }
        previous = gpus;
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

async fn apply_gpu_hierarchy_action(app: &AppHandle, state: &AppState, hierarchy: GpuHierarchy) -> Result<Vec<Mismatch>, String> {
    let inventory = tauri::async_runtime::spawn_blocking(crate::gpu::inventory::probe::probe_inventory)
        .await
        .map_err(|e| e.to_string())??;
    let resolved = match_hierarchy(&hierarchy.devices, &inventory);
    let launch_ms = std::sync::Mutex::new(0);
    apply_gpu_hierarchy_with(state, hierarchy.clone(), &resolved, |env| persist_gpu_env(env.to_vec()), || async {
        pause_locked(app, state).await?;
        *launch_ms.lock().unwrap() = now_ms();
        resume_locked(app, state).await.map(|_| ())
    })
    .await?;
    let launched_at = *launch_ms.lock().unwrap();
    let observed = wait_discovery_after(launched_at, Duration::from_secs(30)).await;
    let mismatches = verify_discovery(&discovery_expected(&hierarchy, &resolved), &observed);
    for mismatch in &mismatches {
        push_notice(app, state, format!("Ollama ve {}, la jerarquía pide {}", mismatch.observed, mismatch.expected));
    }
    Ok(mismatches)
}

fn discovery_expected(hierarchy: &GpuHierarchy, resolved: &[ResolvedGpu]) -> Vec<ResolvedGpu> {
    let enabled = resolved.iter().filter(|gpu| gpu.entry.enabled && !matches!(gpu.status, crate::gpu::inventory::MatchStatus::Absent | crate::gpu::inventory::MatchStatus::Ambiguous));
    let limit = if hierarchy.mode == HierarchyMode::FirstOnly { 1 } else { usize::MAX };
    enabled.take(limit).cloned().collect()
}

async fn fresh_inventory() -> Result<Vec<crate::gpu::inventory::GpuIdentity>, String> {
    tauri::async_runtime::spawn_blocking(crate::gpu::inventory::probe::probe_inventory).await.map_err(|error| error.to_string())?
}

#[tauri::command]
pub async fn apply_gpu_hierarchy(
    app: AppHandle,
    state: State<'_, AppState>,
    hierarchy: GpuHierarchy,
) -> Result<Vec<Mismatch>, String> {
    let result = apply_gpu_hierarchy_action(&app, &state, hierarchy).await;
    if let Err(message) = &result {
        push_notice(&app, &state, message.clone());
    }
    result
}

#[tauri::command]
pub async fn preview_gpu_hierarchy(hierarchy: GpuHierarchy) -> Result<Vec<(String, Option<String>)>, String> {
    let inventory = tauri::async_runtime::spawn_blocking(crate::gpu::inventory::probe::probe_inventory)
        .await
        .map_err(|e| e.to_string())??;
    let resolved = match_hierarchy(&hierarchy.devices, &inventory);
    hierarchy_env(&resolved, hierarchy.mode)
}

#[tauri::command]
pub async fn list_gpu_locations(hwid: String) -> Result<Vec<String>, String> {
    Ok(fresh_inventory().await?.into_iter()
        .filter(|gpu| gpu.key.hwid == hwid)
        .filter_map(|gpu| gpu.key.pci)
        .collect())
}

#[tauri::command]
pub async fn list_gpu_inventory(app: AppHandle, state: State<'_, AppState>) -> Result<Vec<ResolvedGpu>, String> {
    let inventory = tauri::async_runtime::spawn_blocking(crate::gpu::inventory::probe::probe_inventory)
        .await
        .map_err(|e| e.to_string())??;
    let ollama = tauri::async_runtime::spawn_blocking(crate::ollama_gpus::list_ollama_gpus)
        .await
        .map_err(|e| e.to_string())?;
    let mut config = state.config.write().await;
    let before = config.clone();
    if config.gpu_hierarchy.is_none() && !inventory.is_empty() {
        let profile = config.gpu_profile.clone();
        let igpu = config.igpu_enabled;
        let cleanup = tauri::async_runtime::spawn_blocking(move || crate::user_env::cleanup_legacy_gpu_vars(&profile, igpu))
            .await.map_err(|error| error.to_string())??;
        for warning in cleanup {
            push_notice(&app, &state, warning);
        }
    }
    if let Some(warning) = config::migrate_if_needed(&mut config, &inventory, &ollama) {
        push_notice(&app, &state, warning);
    }
    let hierarchy = config.gpu_hierarchy.clone().unwrap_or_default();
    let mut resolved = match_hierarchy(&hierarchy.devices, &inventory);
    let (devices, _) = reconcile_hierarchy(&hierarchy.devices, &inventory, hierarchy.new_discrete);
    for (gpu, entry) in resolved.iter_mut().zip(&devices) {
        gpu.entry = entry.clone();
    }
    if devices != hierarchy.devices {
        let next = GpuHierarchy { devices: devices.clone(), ..hierarchy };
        let next = config::validate(Config { gpu_hierarchy: Some(next.clone()), ..config.clone() })?;
        *config = next;
    }
    if *config != before {
        config::save(&state.config_path, &config)?;
    }
    Ok(resolved)
}

pub fn initialize_gpu_hierarchy(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        let state = app.state::<AppState>();
        if let Err(message) = check_startup_hierarchy(&app, &state).await {
            push_notice(&app, &state, format!("No se pudo comprobar la jerarquía al iniciar: {message}"));
        }
    });
}

async fn check_startup_hierarchy(app: &AppHandle, state: &State<'_, AppState>) -> Result<(), String> {
    let resolved = list_gpu_inventory(app.clone(), app.state::<AppState>()).await?;
    let config = state.config.read().await.clone();
    let Some(hierarchy) = config.gpu_hierarchy else { return Ok(()) };
    if state.client.read().await.version().await.is_err() {
        return Ok(());
    }
    let observed = tauri::async_runtime::spawn_blocking(crate::ollama_gpus::list_ollama_gpus).await.map_err(|error| error.to_string())?;
    if verify_discovery(&discovery_expected(&hierarchy, &resolved), &observed).is_empty() {
        return Ok(());
    }
    push_notice(app, state, "Ollama arrancó sin la jerarquía de Corral. Reiniciar Ollama con la jerarquía desde Ajustes → GPUs para Ollama.".into());
    if hierarchy.enforce_on_start {
        apply_gpu_hierarchy_action(app, state, hierarchy).await?;
    }
    Ok(())
}

async fn claude_mem_status_action(state: &AppState) -> Result<Option<crate::claude_mem::ClaudeMemStatus>, String> {
    let path = crate::claude_mem::settings_path()?;
    let ollama_url = state.config.read().await.ollama_url.clone();
    let now_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
    crate::claude_mem::read_status(&path, &ollama_url, crate::claude_mem::WORKER_BASE, now_ms).await
}

#[tauri::command]
pub async fn claude_mem_status(app: AppHandle, state: State<'_, AppState>) -> Result<Option<crate::claude_mem::ClaudeMemStatus>, String> {
    let result = claude_mem_status_action(&state).await;
    if let Err(message) = &result {
        push_notice(&app, &state, message.clone());
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::Launcher;
    use crate::gpu::inventory::{GpuEntry, GpuKind, MatchStatus};
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};

    struct FailedLauncher;
    impl Launcher for FailedLauncher {
        fn launch(&self, _: &Path, _: &[(String, Option<String>)]) -> Result<(), String> { Err("falló el lanzamiento".into()) }
    }

    type CapturedEnv = Arc<Mutex<Vec<(String, Option<String>)>>>;

    struct CaptureLauncher {
        env: CapturedEnv,
    }
    impl Launcher for CaptureLauncher {
        fn launch(&self, _: &Path, env: &[(String, Option<String>)]) -> Result<(), String> {
            *self.env.lock().unwrap() = env.to_vec();
            Ok(())
        }
    }

    fn sample_resolved(hip: u32) -> Vec<ResolvedGpu> {
        vec![ResolvedGpu {
            entry: GpuEntry {
                hwid: "1002:747e:2427148c".into(),
                pci: Some("0000:03:00.0".into()),
                name: "AMD Radeon RX 7800 XT".into(),
                kind: GpuKind::Discrete,
                enabled: true,
            },
            status: MatchStatus::Matched,
            hip_index: Some(hip),
            vulkan_index: Some(1),
            rocm_usable: true,
            real_memory_mb: Some(16368),
        }]
    }

    fn temp_state(label: &str) -> (PathBuf, AppState) {
        let dir = std::env::temp_dir().join(format!("corral-cmd-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let state = AppState::new(dir.join("config.toml"), Config { ollama_url: "http://127.0.0.1:1".into(), ..Config::default() });
        (dir, state)
    }

    #[test]
    fn recent_groups_newest_first_with_limit() {
        let (dir, state) = temp_state("recent");
        assert_eq!(state.journal_path, dir.join("journal.jsonl"));
        let ids: Vec<String> = (0..3).map(|i| crate::journal::open_group(&state.journal_path, "unload", &format!("r{i}"), None, None, vec![]).unwrap().id).collect();
        let listed = recent_groups(&state.journal_path, 2);
        assert_eq!(listed.iter().map(|g| g.id.clone()).collect::<Vec<_>>(), vec![ids[2].clone(), ids[1].clone()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn manual_load_with_a_game_open_suppresses_the_arbiter() {
        use crate::activity::{GameHit, GpuActivity};
        use crate::snapshot::{Field, OllamaState, TrayStatus};
        let (dir, state) = temp_state("suppress");
        suppress_after_manual_load(&state).await;
        assert!(state.arbiter.lock().await.suppressed.is_none(), "sin juego no hay nada que suprimir");
        *state.latest.lock().unwrap() = Some(Snapshot {
            activity: vec![GpuActivity { luid: 1, game: Some(GameHit { pid: 42, exe_name: "juego.exe".into(), signals: vec![] }), pending_pid: None }],
            arbiter: Default::default(), taken_at_ms: 0, state: OllamaState::Running, status: TrayStatus::Running, version: None,
            adapters: Field::Ok(vec![]), runners: Field::Ok(vec![]), loaded: Field::Ok(vec![]),
        });
        suppress_after_manual_load(&state).await;
        assert_eq!(state.arbiter.lock().await.suppressed.as_ref().map(|g| g.pid), Some(42));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn undo_of_a_previous_run_group_closes_it_without_reloading() {
        let (dir, state) = temp_state("undo");
        let group = crate::journal::open_group(&state.journal_path, "unload", "juego", Some("juego.exe".into()), None, vec!["m".into()]).unwrap();
        undo_journal_group_action(&state, &group.id).await.unwrap();
        assert_eq!(crate::journal::load_groups(&state.journal_path)[0].state, crate::journal::GroupState::Undone);
        assert!(undo_journal_group_action(&state, &group.id).await.is_err());
        assert!(undo_journal_group_action(&state, "no-existe").await.is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn first_only_discovery_skips_absent_and_disabled_entries() {
        let mut resolved = sample_resolved(0);
        let mut absent = resolved[0].clone();
        absent.status = MatchStatus::Absent;
        let mut disabled = resolved[0].clone();
        disabled.entry.enabled = false;
        let mut later = resolved[0].clone();
        later.entry.name = "Segunda GPU".into();
        resolved.insert(0, absent);
        resolved.insert(1, disabled);
        resolved.push(later);
        let hierarchy = GpuHierarchy { mode: HierarchyMode::FirstOnly, ..GpuHierarchy::default() };
        let expected = discovery_expected(&hierarchy, &resolved);
        assert_eq!(expected.len(), 1);
        assert_eq!(expected[0].entry.name, "AMD Radeon RX 7800 XT");
        assert_eq!(discovery_expected(&GpuHierarchy::default(), &resolved).len(), 2);
    }

    #[tokio::test]
    async fn failed_resume_clears_the_user_pause_marker() {
        let config = Config { ollama_url: "http://127.0.0.1:1".into(), ..Config::default() };
        let mut state = AppState::new(PathBuf::new(), config);
        state.launcher = Box::new(FailedLauncher);
        *state.paused_by.lock().unwrap() = Some(PausedBy::User);
        let _lifecycle = state.lifecycle.lock().await;
        assert_eq!(resume_action(None, &state).await.unwrap_err(), "falló el lanzamiento");
        assert_eq!(*state.paused_by.lock().unwrap(), None);
    }

    #[tokio::test]
    async fn apply_hierarchy_persists_only_non_index_vars_in_order() {
        let dir = std::env::temp_dir().join(format!("corral-hier-apply-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        let state = AppState::new(path.clone(), Config::default());
        let steps = Mutex::new(Vec::new());
        let hierarchy = GpuHierarchy {
            devices: sample_resolved(0).into_iter().map(|gpu| gpu.entry).collect(),
            ..GpuHierarchy::default()
        };
        let resolved = sample_resolved(0);
        apply_gpu_hierarchy_with(&state, hierarchy, &resolved, |vars| {
            assert!(!vars.iter().any(|(key, _)| key == "HIP_VISIBLE_DEVICES" || key == "GGML_VK_VISIBLE_DEVICES"));
            assert!(vars.iter().any(|(key, value)| key == "OLLAMA_IGPU_ENABLE" && value.as_deref() == Some("0")));
            steps.lock().unwrap().push("persist");
            std::future::ready(Ok(()))
        }, || async {
            assert_eq!(*steps.lock().unwrap(), vec!["persist"]);
            steps.lock().unwrap().push("restart");
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(*steps.lock().unwrap(), vec!["persist", "restart"]);
        assert!(state.config.read().await.gpu_hierarchy.is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn resume_uses_fallback_when_hierarchy_env_fails() {
        let dir = std::env::temp_dir().join(format!("corral-hier-resume-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let captured = Arc::new(Mutex::new(Vec::new()));
        let hierarchy = GpuHierarchy {
            devices: vec![GpuEntry {
                hwid: "1002:747e:2427148c".into(),
                pci: Some("0000:03:00.0".into()),
                name: "RX".into(),
                kind: GpuKind::Discrete,
                enabled: false,
            }],
            ..GpuHierarchy::default()
        };
        let mut state = AppState::new(
            dir.join("config.toml"),
            Config { gpu_hierarchy: Some(hierarchy), ollama_url: "http://127.0.0.1:1".into(), ..Config::default() },
        );
        state.launcher = Box::new(CaptureLauncher { env: captured.clone() });
        // Sin inventario real: launch_env_for_hierarchy con Err de sonda.
        let (env, notice) = launch_env_for_hierarchy(
            state.config.read().await.gpu_hierarchy.as_ref().unwrap(),
            Err("sonda rota".into()),
        );
        assert!(notice.unwrap().contains("Sonda"));
        assert_eq!(env.iter().find(|(k, _)| k == "OLLAMA_IGPU_ENABLE").unwrap().1.as_deref(), Some("0"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn launch_env_recalculates_hip_index_from_fresh_inventory() {
        let hierarchy = GpuHierarchy {
            new_discrete: crate::gpu::inventory::NewGpuPolicy::Disabled,
            devices: sample_resolved(0).into_iter().map(|gpu| gpu.entry).collect(),
            ..GpuHierarchy::default()
        };
        let inventory = vec![crate::gpu::inventory::GpuIdentity {
            key: crate::gpu::inventory::GpuKey {
                hwid: "1002:747e:2427148c".into(),
                pci: Some("0000:04:00.0".into()),
            },
            name: "AMD Radeon RX 7800 XT".into(),
            kind: GpuKind::Discrete,
            luid: 1,
            hip_index: Some(3),
            vulkan_index: Some(1),
            real_memory_mb: Some(16368),
            rocm_usable: true,
        }];
        // Solo una GPU ROCm presente y marcada → sin HIP_VISIBLE_DEVICES.
        let (env, notice) = launch_env_for_hierarchy(&hierarchy, Ok(inventory.clone()));
        assert!(notice.is_none());
        assert_eq!(env.iter().find(|(k, _)| k == "HIP_VISIBLE_DEVICES").unwrap().1, None);

        let mut hierarchy = hierarchy;
        hierarchy.devices[0].enabled = true;
        // Con una segunda ROCm sintética, el índice se toma del inventario fresco.
        let mut second = inventory[0].clone();
        second.key.hwid = "1002:7551:04ee1002".into();
        second.key.pci = Some("0000:03:00.0".into());
        second.hip_index = Some(0);
        second.name = "R9700".into();
        let inventory = vec![second, inventory[0].clone()];
        hierarchy.devices = vec![
            GpuEntry {
                hwid: "1002:747e:2427148c".into(),
                pci: Some("0000:03:00.0".into()),
                name: "RX".into(),
                kind: GpuKind::Discrete,
                enabled: true,
            },
        ];
        let (env, _) = launch_env_for_hierarchy(&hierarchy, Ok(inventory));
        assert_eq!(env.iter().find(|(k, _)| k == "HIP_VISIBLE_DEVICES").unwrap().1.as_deref(), Some("3"));
    }

    struct RecordingEngine {
        calls: Arc<Mutex<Vec<String>>>,
    }

    impl crate::engines::EngineAdapter for RecordingEngine {
        fn kind(&self) -> &'static str {
            "llama"
        }
        fn loaded_models(&self) -> futures_util::future::BoxFuture<'_, Result<Vec<String>, String>> {
            Box::pin(async { Ok(Vec::new()) })
        }
        fn unload_models<'a>(&'a self, _names: &'a [String]) -> futures_util::future::BoxFuture<'a, Result<Vec<String>, String>> {
            Box::pin(async { Ok(Vec::new()) })
        }
        fn load_models<'a>(&'a self, names: &'a [String]) -> futures_util::future::BoxFuture<'a, Result<Vec<String>, String>> {
            Box::pin(async move {
                self.calls.lock().unwrap().push(format!("load:{names:?}"));
                Ok(names.to_vec())
            })
        }
        fn health_ok(&self) -> futures_util::future::BoxFuture<'_, bool> {
            Box::pin(async { true })
        }
        fn stop_engine(&self) -> futures_util::future::BoxFuture<'_, Result<(), String>> {
            Box::pin(async move {
                self.calls.lock().unwrap().push("stop".into());
                Ok(())
            })
        }
    }

    #[tokio::test]
    async fn arbiter_host_con_llama_para_y_reanuda_el_adaptador_sin_tocar_ollama() {
        use crate::arbiter::ArbiterHost;
        let calls = Arc::new(Mutex::new(Vec::new()));
        let config = Config {
            engines: crate::config::EnginesConfig {
                kind: EngineKind::Llama,
                active_model: "m:latest".into(),
                ..crate::config::EnginesConfig::default()
            },
            ..Config::default()
        };
        let state = AppState::new(PathBuf::new(), config);
        *state.engine.write().await = Arc::new(RecordingEngine { calls: calls.clone() });
        let host = AppArbiterHost { state: &state };
        host.pause_all().await.unwrap();
        assert_eq!(*state.paused_by.lock().unwrap(), Some(PausedBy::Rule));
        host.resume().await.unwrap();
        assert_eq!(*calls.lock().unwrap(), vec!["stop".to_string(), "load:[\"m:latest\"]".to_string()]);
    }
}
