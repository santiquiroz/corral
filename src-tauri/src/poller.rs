use crate::collector::{assemble, gather, CollectInputs};
use crate::snapshot::{PausedBy, Snapshot};
use crate::state::AppState;
use crate::tray;
use crate::activity::{engine_active, evaluate_activity, foreground_fullscreen_pid, GameCatalog, GpuActivity, ProcActivity, SeedGameCatalog};
use crate::arbiter::{observe, StepContext};
use crate::claude_mem_guard::SettingsClient;
use std::sync::atomic::Ordering;
use crate::gpu::{GpuProbe, GpuReading};
use crate::procs::{classify, OllamaRole, ProcInfo};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter, Manager};

pub fn reconcile_paused(paused_by: Option<PausedBy>, version_ok: bool) -> Option<PausedBy> {
    if version_ok { None } else { paused_by }
}

pub fn spawn(app: AppHandle) {
    spawn_activity(app.clone());
    tauri::async_runtime::spawn(async move {
        loop {
            let state = app.state::<AppState>();
            let (snapshot, notices) = tick(&state).await;
            for notice in notices {
                crate::commands::push_notice(&app, &state, notice);
            }
            *state.latest.lock().unwrap() = Some(snapshot.clone());
            let _ = app.emit("snapshot", &snapshot);
            tray::update(&app, &snapshot);
            let wait = Duration::from_secs(cadence_secs(&app, &state).await);
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                _ = state.wake.notified() => {}
            }
        }
    });
}

fn spawn_activity(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        let catalog = tauri::async_runtime::spawn_blocking(SeedGameCatalog::new).await;
        let Ok(catalog) = catalog else { return };
        let catalog = std::sync::Arc::new(catalog);
        let mut interval = tokio::time::interval(Duration::from_secs(2));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            let config = app.state::<AppState>().config.read().await.clone();
            let app = app.clone();
            let catalog = catalog.clone();
            let _ = tauri::async_runtime::spawn_blocking(move || {
                observe_activity(&app.state::<AppState>(), &config, catalog.as_ref());
            }).await;
        }
    });
}

fn observe_activity(state: &AppState, config: &crate::config::Config, catalog: &dyn GameCatalog) {
    let processes = state.procs.list();
    let gpu = state.gpu.read();
    let rows = gpu.as_ref().map(|gpu| activity_inputs(&processes, gpu)).unwrap_or_default();
    let engines = engine_pids(state, &processes, &config.ollama_install_dir);
    let mut previous = state.activity_state.lock().unwrap();
    let prev = previous.iter().map(|(&luid, (activity, _))| (luid, activity.clone())).collect();
    let streaks = previous.iter().map(|(&luid, (_, count))| (luid, *count)).collect();
    let (activity, counts) = evaluate_activity(
        &rows, foreground_fullscreen_pid(), &engines, std::process::id(), catalog,
        config.r#yield.confirm_polls, (&prev, &streaks),
    );
    *previous = activity.iter().map(|(&luid, value)| (luid, (value.clone(), counts[&luid]))).collect();
    state.engine_busy.store(engine_active(&rows, &engines), Ordering::Relaxed);
    let mut current = state.activity.lock().unwrap();
    // Un juego que aparece o se va despierta al poller: el árbitro no espera al sondeo lento de bandeja.
    if confirmed_games(&current) != confirmed_games(&activity) {
        state.wake.notify_one();
    }
    *current = activity;
    drop(current);
    *state.activity_gpu.lock().unwrap() = Some(gpu);
}

fn confirmed_games(activity: &HashMap<u64, GpuActivity>) -> Vec<(u64, u32)> {
    let mut games: Vec<(u64, u32)> = activity.values().filter_map(|a| a.game.as_ref().map(|g| (a.luid, g.pid))).collect();
    games.sort_unstable();
    games
}

fn engine_pids(state: &AppState, processes: &[ProcInfo], install_dir: &std::path::Path) -> HashSet<u32> {
    if let Some(snapshot) = state.latest.lock().unwrap().as_ref() {
        return snapshot.runners.as_ok().into_iter().flatten().map(|runner| runner.pid).collect();
    }
    processes.iter().filter(|p| classify(p, install_dir) == Some(OllamaRole::Runner)).map(|p| p.pid).collect()
}

fn activity_inputs(processes: &[ProcInfo], gpu: &GpuReading) -> Vec<ProcActivity> {
    let processes: HashMap<u32, &ProcInfo> = processes.iter().map(|p| (p.pid, p)).collect();
    let mut rows = HashMap::new();
    for memory in &gpu.processes {
        if let Some(process) = processes.get(&memory.pid) {
            let row = rows.entry((memory.pid, memory.luid)).or_insert_with(|| activity_process(process, memory.luid));
            row.dedicated_mb = memory.dedicated_mb;
        }
    }
    for engine in &gpu.engines {
        if let Some(process) = processes.get(&engine.pid) {
            let row = rows.entry((engine.pid, engine.luid)).or_insert_with(|| activity_process(process, engine.luid));
            row.engine3d_pct = engine.engine3d_pct;
            row.engine_compute_pct = engine.engine_compute_pct;
        }
    }
    rows.into_values().collect()
}

fn activity_process(process: &ProcInfo, luid: u64) -> ProcActivity {
    ProcActivity { pid: process.pid, exe_path: process.exe_path.clone(), exe_name: process.name.clone(),
        luid, dedicated_mb: None, engine3d_pct: 0.0, engine_compute_pct: 0.0 }
}

struct CachedGpu(Result<GpuReading, String>);

impl GpuProbe for CachedGpu {
    fn read(&self) -> Result<GpuReading, String> { self.0.clone() }
}

async fn tick(state: &AppState) -> (Snapshot, Vec<String>) {
    let _lifecycle = state.lifecycle.lock().await;
    let client = state.client.read().await.clone();
    let config = state.config.read().await.clone();
    let paused_by = *state.paused_by.lock().unwrap();
    let mut cache = state.blob_cache.lock().await;
    let cached = state.activity_gpu.lock().unwrap().clone().map(CachedGpu);
    let probe: &dyn GpuProbe = cached.as_ref().map(|gpu| gpu as &dyn GpuProbe).unwrap_or(state.gpu.as_ref());
    let mut inputs = gather(&client, probe, state.procs.as_ref(), &mut cache, &config.ollama_install_dir, paused_by, config.spill_floor_mb, now_ms()).await;
    inputs.activity = state.activity.lock().unwrap().values().cloned().collect();
    inputs.activity.sort_by_key(|activity| activity.luid);
    let reconciled = reconcile_paused(paused_by, inputs.version.is_ok());
    *state.paused_by.lock().unwrap() = reconciled;
    // Paso del árbitro tras `assemble`, aún bajo el candado `lifecycle`.
    let mut arbiter = state.arbiter.lock().await;
    let inputs = CollectInputs { paused_by: reconciled, arbiter: arbiter.view(), ..inputs };
    let snapshot = assemble(&inputs);
    let observation = observe(&snapshot, reconciled, state.engine_busy.load(Ordering::Relaxed));
    let engine = state.engine.read().await.clone();
    let guard = SettingsClient::new(state.http.clone(), crate::claude_mem::WORKER_BASE);
    let host = crate::commands::AppArbiterHost { state };
    let ctx = StepContext::new(engine.as_ref(), &host, &state.journal_path, Some(&guard));
    // Sin interruptor y sin nada en marcha, el árbitro no despierta trabajo.
    let notices = if config.r#yield.enabled || !arbiter.is_idle() || arbiter.suppressed.is_some() {
        arbiter.step(observation, &config.r#yield, &config.engines.active_model, now_ms(), &ctx).await
    } else {
        Vec::new()
    };
    let view = arbiter.view();
    if view == inputs.arbiter {
        return (snapshot, notices);
    }
    let paused_by = *state.paused_by.lock().unwrap();
    (assemble(&CollectInputs { arbiter: view, paused_by, ..inputs }), notices)
}

/// Con un juego a la vista o el árbitro en marcha, el sondeo baja a 2 s como
/// mucho para cumplir los plazos de drenaje y espera.
pub fn effective_cadence(base_secs: u64, arbiter_busy: bool, game_present: bool) -> u64 {
    if arbiter_busy || game_present { base_secs.min(2) } else { base_secs }
}

async fn cadence_secs(app: &AppHandle, state: &AppState) -> u64 {
    let base = {
        let config = state.config.read().await;
        if panel_visible(app) { config.poll_panel_secs } else { config.poll_tray_secs }
    };
    let arbiter_busy = !state.arbiter.lock().await.is_idle();
    let game_present = state.activity.lock().unwrap().values().any(|a| a.game.is_some());
    effective_cadence(base, arbiter_busy, game_present)
}

fn panel_visible(app: &AppHandle) -> bool {
    app.get_webview_window("main").and_then(|w| w.is_visible().ok()).unwrap_or(false)
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn tick_waits_for_the_lifecycle_action_to_finish() {
        let state = AppState::new(std::path::PathBuf::new(), crate::config::Config::default());
        let guard = state.lifecycle.lock().await;
        {
            let pending_tick = tick(&state);
            tokio::pin!(pending_tick);
            tokio::select! {
                _ = &mut pending_tick => panic!("tick no debe avanzar mientras una acción mantiene el bloqueo"),
                _ = tokio::time::sleep(Duration::from_millis(50)) => {}
            }
            assert!(state.blob_cache.try_lock().is_ok(), "tick no debe comenzar la recolección antes de adquirir lifecycle");
        }
        drop(guard);
        assert!(state.lifecycle.try_lock().is_ok());
    }

    #[test]
    fn cadence_speeds_up_only_while_a_game_or_the_arbiter_is_active() {
        assert_eq!(effective_cadence(10, false, false), 10);
        assert_eq!(effective_cadence(10, true, false), 2);
        assert_eq!(effective_cadence(10, false, true), 2);
        assert_eq!(effective_cadence(1, true, true), 1);
    }

    #[test]
    fn confirmed_games_ignore_pending_candidates() {
        use crate::activity::GameHit;
        let pending = HashMap::from([(1, GpuActivity { luid: 1, game: None, pending_pid: Some(5) })]);
        let confirmed = HashMap::from([(1, GpuActivity { luid: 1, game: Some(GameHit { pid: 5, exe_name: "j.exe".into(), signals: vec![] }), pending_pid: Some(5) })]);
        assert!(confirmed_games(&pending).is_empty());
        assert_eq!(confirmed_games(&confirmed), vec![(1, 5)]);
    }

    #[test]
    fn pause_mark_clears_once_ollama_answers_again() {
        assert_eq!(reconcile_paused(Some(PausedBy::User), true), None);
        assert_eq!(reconcile_paused(Some(PausedBy::User), false), Some(PausedBy::User));
        assert_eq!(reconcile_paused(None, false), None);
    }
}
