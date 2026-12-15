//! Árbitro (fase 2): libera la GPU del juego descargando el modelo por API.
//!
//! `decide` es pura: dado el estado y la configuración emite acciones
//! ordenadas. `Arbiter::step` las aplica con un motor (`EngineAdapter`), el
//! journal (escritura previa) y la guarda de claude-mem.

use crate::claude_mem_guard::{self, SettingsClient};
use crate::config::{YieldAction, YieldConfig};
use crate::engines::EngineAdapter;
use crate::journal::{self, GroupState};
use crate::snapshot::{ArbiterPhase, ArbiterView, PausedBy, Snapshot};
use futures_util::future::BoxFuture;
use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

/// Por debajo de esto en la LUID del juego la descarga se da por buena (spec §5.5);
/// por encima, el modelo «vive» en esa GPU.
pub const UNLOAD_OK_MB: u64 = 50;

#[derive(Debug, Clone, PartialEq)]
pub struct GameOnGpu {
    pub luid: u64,
    pub pid: u32,
    pub exe: String,
    /// Nombre legible de la GPU (nunca un LUID en el journal).
    pub gpu: Option<String>,
}

impl GameOnGpu {
    /// El «mismo juego»: misma GPU y mismo proceso.
    pub fn same(&self, other: &GameOnGpu) -> bool {
        self.luid == other.luid && self.pid == other.pid
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ActiveGroup {
    pub id: String,
    pub models: Vec<String>,
    pub game: GameOnGpu,
    pub prev_fallback: Option<String>,
    /// La escalera llegó a la pausa completa.
    pub paused: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub enum Phase {
    #[default]
    Idle,
    /// Generación activa: se espera antes de descargar.
    Draining { game: GameOnGpu, since_ms: u64 },
    /// Descarga pedida, esperando confirmación (VRAM < 50 MB o cero modelos).
    Unloading { group: ActiveGroup, since_ms: u64 },
    Yielded { group: ActiveGroup },
    /// El juego se fue: esperar `clear_holdoff_secs` antes de recargar.
    Holdoff { group: ActiveGroup, reload_at_ms: u64 },
}

impl Phase {
    pub fn group(&self) -> Option<&ActiveGroup> {
        match self {
            Phase::Unloading { group, .. } | Phase::Yielded { group } | Phase::Holdoff { group, .. } => Some(group),
            Phase::Idle | Phase::Draining { .. } => None,
        }
    }

    pub fn game(&self) -> Option<&GameOnGpu> {
        match self {
            Phase::Draining { game, .. } => Some(game),
            other => other.group().map(|g| &g.game),
        }
    }
}

/// Lecturas del tick actual.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Observation {
    /// Juegos confirmados por GPU.
    pub games: Vec<GameOnGpu>,
    /// VRAM dedicada del motor por LUID (PDH).
    pub model_mb: HashMap<u64, u64>,
    /// Modelos cargados según el motor; `None` si no respondió.
    pub loaded_models: Option<Vec<String>>,
    /// Cómputo ≥ 5 % en los PIDs del motor.
    pub engine_busy: bool,
    pub paused_by_user: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ArbiterState {
    pub phase: Phase,
    pub suppressed: Option<GameOnGpu>,
    pub active_model: String,
    pub obs: Observation,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ArbiterAction {
    /// Entrar en drenaje: hay generación activa.
    Drain { game: GameOnGpu },
    /// Abrir grupo `pending` (si `group` es `None`), apagar la guarda y descargar.
    Unload { group: Option<String>, game: GameOnGpu, models: Vec<String>, cancelled: bool },
    /// Pausa completa por la ruta existente (escalera o acción `pause`).
    PauseAll { group: Option<String>, game: GameOnGpu, cancelled: bool },
    /// Descarga terminada (o expirada sin escalera): estado `Yielded`.
    MarkYielded { group: String, unloaded: bool },
    ScheduleReload { group: String, at_ms: u64 },
    /// El juego volvió durante la espera.
    CancelReload { group: String, game: GameOnGpu },
    /// Recargar (reanudando si hubo pausa) y correr los hooks de reanudación.
    Reload { group: String, models: Vec<String>, resume: bool },
    /// Restaurar el respaldo de claude-mem, cerrar el grupo y volver a reposo.
    /// `undone`: el usuario cerró la cesión (pausa/carga manual), sin recargar.
    RestoreGuard { group: String, undone: bool },
    /// Abandonar el drenaje sin tocar nada.
    Reset,
    SuppressUntilGameChange { game: GameOnGpu },
    ClearSuppression,
}

fn target_game(obs: &Observation) -> Option<&GameOnGpu> {
    obs.games
        .iter()
        .find(|game| obs.model_mb.get(&game.luid).is_some_and(|mb| *mb >= UNLOAD_OK_MB))
}

fn game_on_luid(obs: &Observation, luid: u64) -> Option<&GameOnGpu> {
    obs.games.iter().find(|game| game.luid == luid)
}

fn unload_confirmed(obs: &Observation, luid: u64) -> bool {
    obs.model_mb.get(&luid).copied().unwrap_or(0) < UNLOAD_OK_MB
        || obs.loaded_models.as_ref().is_some_and(Vec::is_empty)
}

pub fn reload_models(models: &[String], active_model: &str) -> Vec<String> {
    if active_model.trim().is_empty() {
        models.to_vec()
    } else {
        models.iter().filter(|m| m.as_str() == active_model.trim()).cloned().collect()
    }
}

fn start_action(cfg: &YieldConfig, game: &GameOnGpu, obs: &Observation, cancelled: bool) -> ArbiterAction {
    match cfg.action {
        YieldAction::Pause => ArbiterAction::PauseAll { group: None, game: game.clone(), cancelled },
        YieldAction::Unload | YieldAction::UnloadThenPause => ArbiterAction::Unload {
            group: None,
            game: game.clone(),
            models: obs.loaded_models.clone().unwrap_or_default(),
            cancelled,
        },
    }
}

fn recover(group: &ActiveGroup, active_model: &str) -> Vec<ArbiterAction> {
    vec![
        ArbiterAction::Reload { group: group.id.clone(), models: reload_models(&group.models, active_model), resume: group.paused },
        ArbiterAction::RestoreGuard { group: group.id.clone(), undone: false },
    ]
}

pub fn decide(state: &ArbiterState, cfg: &YieldConfig, now_ms: u64) -> Vec<ArbiterAction> {
    use ArbiterAction as A;
    let obs = &state.obs;
    let drain_ms = cfg.drain_timeout_secs.saturating_mul(1000);

    // Una pausa manual apaga al árbitro: nunca reanuda ni recarga.
    if obs.paused_by_user {
        return match &state.phase {
            Phase::Idle => vec![],
            Phase::Draining { game, .. } => vec![A::Reset, A::SuppressUntilGameChange { game: game.clone() }],
            other => {
                let group = other.group().expect("fase con grupo");
                vec![A::RestoreGuard { group: group.id.clone(), undone: true }, A::SuppressUntilGameChange { game: group.game.clone() }]
            }
        };
    }

    // Carga manual con el juego abierto: cerrar sin recargar.
    if let Some(suppressed) = &state.suppressed {
        if state.phase.game().is_some_and(|game| game.same(suppressed)) {
            return match state.phase.group() {
                Some(group) => vec![A::RestoreGuard { group: group.id.clone(), undone: true }],
                None => vec![A::Reset],
            };
        }
    }

    if !cfg.enabled {
        return match &state.phase {
            Phase::Idle => vec![],
            Phase::Draining { .. } => vec![A::Reset],
            other => recover(other.group().expect("fase con grupo"), &state.active_model),
        };
    }

    match &state.phase {
        Phase::Idle => {
            let mut actions = Vec::new();
            if let Some(suppressed) = &state.suppressed {
                if obs.games.iter().any(|game| game.same(suppressed)) {
                    return actions;
                }
                actions.push(A::ClearSuppression);
            }
            let Some(game) = target_game(obs) else { return actions };
            if obs.engine_busy {
                actions.push(A::Drain { game: game.clone() });
            } else {
                actions.push(start_action(cfg, game, obs, false));
            }
            actions
        }
        Phase::Draining { game, since_ms } => {
            if !obs.games.iter().any(|g| g.same(game)) {
                vec![A::Reset]
            } else if !obs.engine_busy {
                vec![start_action(cfg, game, obs, false)]
            } else if now_ms.saturating_sub(*since_ms) >= drain_ms {
                vec![start_action(cfg, game, obs, true)]
            } else {
                vec![]
            }
        }
        Phase::Unloading { group, since_ms } => {
            if unload_confirmed(obs, group.game.luid) {
                vec![A::MarkYielded { group: group.id.clone(), unloaded: true }]
            } else if now_ms.saturating_sub(*since_ms) >= drain_ms {
                match cfg.action {
                    YieldAction::UnloadThenPause => vec![A::PauseAll { group: Some(group.id.clone()), game: group.game.clone(), cancelled: false }],
                    // Con `unload` jamás hay pausa automática.
                    _ => vec![A::MarkYielded { group: group.id.clone(), unloaded: false }],
                }
            } else {
                vec![]
            }
        }
        Phase::Yielded { group } => match game_on_luid(obs, group.game.luid) {
            Some(_) => vec![],
            None => vec![A::ScheduleReload { group: group.id.clone(), at_ms: now_ms + cfg.clear_holdoff_secs.saturating_mul(1000) }],
        },
        Phase::Holdoff { group, reload_at_ms } => match game_on_luid(obs, group.game.luid) {
            Some(game) => vec![A::CancelReload { group: group.id.clone(), game: game.clone() }],
            None if now_ms >= *reload_at_ms => recover(group, &state.active_model),
            None => vec![],
        },
    }
}

/// Efectos del ciclo de vida que el árbitro reutiliza (pausa/reanudación existentes y hooks).
pub trait ArbiterHost: Send + Sync {
    fn pause_all(&self) -> BoxFuture<'_, Result<(), String>>;
    /// Reanuda (lanza si hace falta) y corre los hooks de reanudación.
    fn resume(&self) -> BoxFuture<'_, Result<(), String>>;
    /// Corre los hooks del evento y devuelve los fallos legibles.
    fn run_hooks(&self, event: &'static str) -> BoxFuture<'_, Vec<String>>;
}

pub struct StepContext<'a> {
    pub engine: &'a dyn EngineAdapter,
    pub host: &'a dyn ArbiterHost,
    pub journal: &'a Path,
    pub guard: Option<&'a SettingsClient>,
    pub verify_tries: u32,
    pub verify_interval: Duration,
}

impl<'a> StepContext<'a> {
    pub fn new(engine: &'a dyn EngineAdapter, host: &'a dyn ArbiterHost, journal: &'a Path, guard: Option<&'a SettingsClient>) -> Self {
        Self { engine, host, journal, guard, verify_tries: 6, verify_interval: Duration::from_millis(250) }
    }
}

#[derive(Debug, Default)]
pub struct Arbiter {
    pub phase: Phase,
    pub suppressed: Option<GameOnGpu>,
}

impl Arbiter {
    pub fn view(&self) -> ArbiterView {
        let phase = match self.phase {
            Phase::Idle => ArbiterPhase::Idle,
            Phase::Draining { .. } => ArbiterPhase::Draining,
            Phase::Unloading { .. } => ArbiterPhase::Unloading,
            Phase::Yielded { .. } => ArbiterPhase::Yielded,
            Phase::Holdoff { .. } => ArbiterPhase::Holdoff,
        };
        ArbiterView {
            phase,
            game: self.phase.game().map(|g| g.exe.clone()),
            group: self.phase.group().map(|g| g.id.clone()),
            reload_at_ms: match self.phase {
                Phase::Holdoff { reload_at_ms, .. } => Some(reload_at_ms),
                _ => None,
            },
            suppressed: self.suppressed.as_ref().map(|g| g.exe.clone()),
        }
    }

    pub fn is_idle(&self) -> bool {
        self.phase == Phase::Idle
    }

    /// El usuario cargó un modelo a mano: con un juego abierto, el árbitro
    /// queda suprimido hasta que ese juego cambie de estado.
    pub fn on_manual_load(&mut self, games: &[GameOnGpu]) {
        if let Some(game) = self.phase.game().cloned().or_else(|| games.first().cloned()) {
            self.suppressed = Some(game);
        }
    }

    pub async fn step(&mut self, obs: Observation, cfg: &YieldConfig, active_model: &str, now_ms: u64, ctx: &StepContext<'_>) -> Vec<String> {
        let state = ArbiterState { phase: self.phase.clone(), suppressed: self.suppressed.clone(), active_model: active_model.to_string(), obs };
        let mut notices = Vec::new();
        for action in decide(&state, cfg, now_ms) {
            self.apply(action, cfg, now_ms, ctx, &mut notices).await;
        }
        notices
    }

    async fn apply(&mut self, action: ArbiterAction, cfg: &YieldConfig, now_ms: u64, ctx: &StepContext<'_>, notices: &mut Vec<String>) {
        match action {
            ArbiterAction::Drain { game } => {
                if self.phase == Phase::Idle {
                    self.phase = Phase::Draining { game, since_ms: now_ms };
                }
            }
            ArbiterAction::Reset => self.phase = Phase::Idle,
            ArbiterAction::SuppressUntilGameChange { game } => self.suppressed = Some(game),
            ArbiterAction::ClearSuppression => self.suppressed = None,
            ArbiterAction::Unload { group: _, game, models, cancelled } => {
                let Some(group) = self.open_active("unload", game, models, cancelled, cfg, ctx, notices).await else { return };
                if let Err(error) = ctx.engine.unload_models(&group.models).await {
                    notices.push(format!("La descarga del modelo falló: {error}"));
                }
                self.phase = Phase::Unloading { group, since_ms: now_ms };
                if self.verify_unloaded(ctx).await {
                    self.mark_yielded(true, cfg, ctx, notices).await;
                }
            }
            ArbiterAction::PauseAll { group, game, cancelled } => {
                let current = std::mem::take(&mut self.phase);
                let active = match (group, current) {
                    (Some(id), Phase::Unloading { group, .. }) if group.id == id => Some(group),
                    (_, other) => {
                        self.phase = other;
                        self.open_active("pause", game, Vec::new(), cancelled, cfg, ctx, notices).await
                    }
                };
                let Some(mut active) = active else { return };
                if let Err(error) = ctx.host.pause_all().await {
                    notices.push(format!("La pausa automática falló: {error}"));
                }
                active.paused = true;
                self.phase = Phase::Yielded { group: active };
                notices.extend(ctx.host.run_hooks("on_yield").await);
            }
            ArbiterAction::MarkYielded { group, unloaded } => {
                if self.phase.group().is_some_and(|g| g.id == group) {
                    self.mark_yielded(unloaded, cfg, ctx, notices).await;
                }
            }
            ArbiterAction::ScheduleReload { group: id, at_ms } => {
                if let Phase::Yielded { group } = std::mem::take(&mut self.phase) {
                    self.phase = if group.id == id { Phase::Holdoff { group, reload_at_ms: at_ms } } else { Phase::Yielded { group } };
                }
            }
            ArbiterAction::CancelReload { group: id, game } => match std::mem::take(&mut self.phase) {
                Phase::Holdoff { mut group, .. } if group.id == id => {
                    group.game = game;
                    self.phase = Phase::Yielded { group };
                }
                other => self.phase = other,
            },
            ArbiterAction::Reload { group, models, resume } => {
                if self.phase.group().is_some_and(|g| g.id == group) {
                    reload(&models, resume, ctx, notices).await;
                }
            }
            ArbiterAction::RestoreGuard { group: id, undone } => {
                let Some(group) = self.phase.group().filter(|g| g.id == id).cloned() else { return };
                match restore_guard(&group, ctx).await {
                    Ok(()) => {
                        let target = if undone { GroupState::Undone } else { GroupState::Committed };
                        if let Err(error) = journal::close_group(ctx.journal, &group.id, target) {
                            notices.push(format!("No se pudo cerrar la acción en el journal: {error}"));
                        }
                    }
                    // El grupo queda pending: se reintenta con Deshacer o al arrancar.
                    Err(error) => notices.push(format!("No se pudo restaurar el respaldo de claude-mem: {error}")),
                }
                self.phase = Phase::Idle;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn open_active(&mut self, action: &str, game: GameOnGpu, models: Vec<String>, cancelled: bool, cfg: &YieldConfig, ctx: &StepContext<'_>, notices: &mut Vec<String>) -> Option<ActiveGroup> {
        let models = if models.is_empty() { ctx.engine.loaded_models().await.unwrap_or_default() } else { models };
        let mut reason = format!("{} usa la GPU del modelo", game.exe);
        if cancelled {
            reason.push_str("; generación cancelada al expirar el drenaje");
        }
        let group = match journal::open_group(ctx.journal, action, &reason, Some(game.exe.clone()), game.gpu.clone(), models.clone()) {
            Ok(group) => group,
            Err(error) => {
                // Sin escritura previa no se actúa (spec §8).
                notices.push(format!("No se liberó la GPU: el journal no se pudo escribir ({error})"));
                self.suppressed = Some(game);
                self.phase = Phase::Idle;
                return None;
            }
        };
        if cancelled {
            notices.push(format!("Se canceló una generación en curso para liberar la GPU de {}", game.exe));
        }
        let prev_fallback = if cfg.claude_mem.guard_fallback {
            match ctx.guard {
                Some(client) => match claude_mem_guard::disable_fallback(client, ctx.journal, &group.id).await {
                    Ok(prev) => prev,
                    Err(error) => {
                        notices.push(format!("No se pudo apagar el respaldo de claude-mem: {error}"));
                        None
                    }
                },
                None => None,
            }
        } else {
            None
        };
        Some(ActiveGroup { id: group.id, models, game, prev_fallback, paused: false })
    }

    async fn verify_unloaded(&self, ctx: &StepContext<'_>) -> bool {
        for attempt in 0..ctx.verify_tries {
            if ctx.engine.loaded_models().await.is_ok_and(|models| models.is_empty()) {
                return true;
            }
            if attempt + 1 < ctx.verify_tries {
                tokio::time::sleep(ctx.verify_interval).await;
            }
        }
        false
    }

    async fn mark_yielded(&mut self, unloaded: bool, cfg: &YieldConfig, ctx: &StepContext<'_>, notices: &mut Vec<String>) {
        if let Phase::Unloading { group, .. } = std::mem::take(&mut self.phase) {
            if !unloaded {
                notices.push(format!(
                    "La descarga del modelo no se confirmó en {} s; con la acción «unload» Corral no pausa Ollama",
                    cfg.drain_timeout_secs
                ));
            }
            self.phase = Phase::Yielded { group };
            notices.extend(ctx.host.run_hooks("on_yield").await);
        }
    }

    /// Deshacer: sobre el grupo activo recarga y restaura la guarda; sobre un
    /// grupo `pending` de otra ejecución solo restaura la guarda.
    pub async fn undo(&mut self, id: &str, games: &[GameOnGpu], ctx: &StepContext<'_>) -> Result<Vec<String>, String> {
        let mut notices = Vec::new();
        if let Some(group) = self.phase.group().filter(|g| g.id == id).cloned() {
            reload(&group.models, group.paused, ctx, &mut notices).await;
            self.phase = Phase::Idle;
            if let Some(game) = game_on_luid(&Observation { games: games.to_vec(), ..Default::default() }, group.game.luid) {
                self.suppressed = Some(game.clone());
            }
            restore_guard(&group, ctx).await?;
            journal::close_group(ctx.journal, id, GroupState::Undone)?;
            return Ok(notices);
        }
        let stored = journal::load_groups(ctx.journal)
            .into_iter()
            .find(|g| g.id == id)
            .ok_or_else(|| "No existe esa acción en el journal".to_string())?;
        if stored.state != GroupState::Pending {
            return Err("La acción ya está cerrada; no hay nada que deshacer".into());
        }
        let group = ActiveGroup {
            id: stored.id.clone(),
            models: stored.models.clone(),
            game: GameOnGpu { luid: 0, pid: 0, exe: stored.exe.clone().unwrap_or_default(), gpu: stored.gpu.clone() },
            prev_fallback: stored.prev_fallback.clone(),
            paused: false,
        };
        restore_guard(&group, ctx).await?;
        journal::close_group(ctx.journal, id, GroupState::Undone)?;
        notices.push("Respaldo de claude-mem restaurado; el modelo no se recarga tras un reinicio".into());
        Ok(notices)
    }
}

async fn reload(models: &[String], resume: bool, ctx: &StepContext<'_>, notices: &mut Vec<String>) {
    if resume {
        if let Err(error) = ctx.host.resume().await {
            notices.push(format!("No se pudo reanudar el motor tras el juego: {error}"));
        }
    }
    if !models.is_empty() {
        if let Err(error) = ctx.engine.load_models(models).await {
            notices.push(format!("No se pudo recargar el modelo: {error}"));
        }
    }
    if !resume {
        notices.extend(ctx.host.run_hooks("recover").await);
        notices.extend(ctx.host.run_hooks("resume").await);
    }
}

async fn restore_guard(group: &ActiveGroup, ctx: &StepContext<'_>) -> Result<(), String> {
    let Some(prev) = group.prev_fallback.as_deref().filter(|prev| *prev != "off") else { return Ok(()) };
    let Some(client) = ctx.guard else { return Err("sin cliente de ajustes de claude-mem".into()) };
    claude_mem_guard::restore_fallback(client, prev).await?;
    match client.get_fallback().await? {
        Some(value) if value == prev => Ok(()),
        other => Err(format!("claude-mem reporta {:?} tras restaurar '{prev}'", other)),
    }
}

/// Observación pura a partir del snapshot recién armado.
pub fn observe(snapshot: &Snapshot, paused_by: Option<PausedBy>, engine_busy: bool) -> Observation {
    let mut model_mb: HashMap<u64, u64> = HashMap::new();
    for gpu in snapshot.runners.as_ok().into_iter().flatten().flat_map(|runner| &runner.gpus) {
        *model_mb.entry(gpu.luid).or_insert(0) += gpu.dedicated_mb.unwrap_or(0);
    }
    Observation {
        games: games_from_snapshot(snapshot),
        model_mb,
        loaded_models: snapshot.loaded.as_ok().map(|models| models.iter().map(|m| m.name.clone()).collect()),
        engine_busy,
        paused_by_user: paused_by == Some(PausedBy::User),
    }
}

pub fn games_from_snapshot(snapshot: &Snapshot) -> Vec<GameOnGpu> {
    let adapters = snapshot.adapters.as_ok().map(Vec::as_slice).unwrap_or(&[]);
    snapshot
        .activity
        .iter()
        .filter_map(|activity| {
            let game = activity.game.as_ref()?;
            Some(GameOnGpu {
                luid: activity.luid,
                pid: game.pid,
                exe: game.exe_name.clone(),
                gpu: adapters.iter().find(|a| a.luid == activity.luid).map(|a| a.name.clone()),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    const MODEL_GPU: u64 = 1;
    const OTHER_GPU: u64 = 2;
    const MODEL: &str = "qwen3.5-mem:latest";

    fn game(luid: u64, pid: u32) -> GameOnGpu {
        GameOnGpu { luid, pid, exe: format!("juego{pid}.exe"), gpu: Some("AMD Radeon RX 7800 XT".into()) }
    }

    fn cfg() -> YieldConfig {
        YieldConfig { enabled: true, ..YieldConfig::default() }
    }

    fn obs(games: Vec<GameOnGpu>, model_mb: u64) -> Observation {
        Observation {
            games,
            model_mb: if model_mb > 0 { HashMap::from([(MODEL_GPU, model_mb)]) } else { HashMap::new() },
            loaded_models: Some(if model_mb > 0 { vec![MODEL.into()] } else { vec![] }),
            engine_busy: false,
            paused_by_user: false,
        }
    }

    fn state(phase: Phase, obs: Observation) -> ArbiterState {
        ArbiterState { phase, suppressed: None, active_model: String::new(), obs }
    }

    fn group(paused: bool) -> ActiveGroup {
        ActiveGroup { id: "g1".into(), models: vec![MODEL.into(), "otro:latest".into()], game: game(MODEL_GPU, 42), prev_fallback: None, paused }
    }

    fn unload(game: GameOnGpu, cancelled: bool) -> ArbiterAction {
        ArbiterAction::Unload { group: None, game, models: vec![MODEL.into()], cancelled }
    }

    // ---- decide: tabla pura ----

    #[test]
    fn juego_en_otra_gpu_no_toca_nada() {
        assert!(decide(&state(Phase::Idle, obs(vec![game(OTHER_GPU, 42)], 7000)), &cfg(), 0).is_empty());
    }

    #[test]
    fn interruptor_apagado_solo_observa() {
        assert!(decide(&state(Phase::Idle, obs(vec![game(MODEL_GPU, 42)], 7000)), &YieldConfig::default(), 0).is_empty());
    }

    #[test]
    fn juego_en_la_gpu_del_modelo_descarga() {
        assert_eq!(decide(&state(Phase::Idle, obs(vec![game(MODEL_GPU, 42)], 7000)), &cfg(), 0), vec![unload(game(MODEL_GPU, 42), false)]);
    }

    #[test]
    fn modelo_por_debajo_del_umbral_no_cuenta_como_presente() {
        assert!(decide(&state(Phase::Idle, obs(vec![game(MODEL_GPU, 42)], 49)), &cfg(), 0).is_empty());
    }

    #[test]
    fn accion_pause_pausa_directamente() {
        let config = YieldConfig { action: YieldAction::Pause, ..cfg() };
        assert_eq!(
            decide(&state(Phase::Idle, obs(vec![game(MODEL_GPU, 42)], 7000)), &config, 0),
            vec![ArbiterAction::PauseAll { group: None, game: game(MODEL_GPU, 42), cancelled: false }]
        );
    }

    #[test]
    fn generacion_activa_espera_y_al_expirar_cancela_registrando() {
        let mut busy = obs(vec![game(MODEL_GPU, 42)], 7000);
        busy.engine_busy = true;
        assert_eq!(decide(&state(Phase::Idle, busy.clone()), &cfg(), 0), vec![ArbiterAction::Drain { game: game(MODEL_GPU, 42) }]);
        let draining = Phase::Draining { game: game(MODEL_GPU, 42), since_ms: 1_000 };
        assert!(decide(&state(draining.clone(), busy.clone()), &cfg(), 10_999).is_empty());
        assert_eq!(decide(&state(draining.clone(), busy), &cfg(), 11_000), vec![unload(game(MODEL_GPU, 42), true)]);
        let idle_engine = obs(vec![game(MODEL_GPU, 42)], 7000);
        assert_eq!(decide(&state(draining.clone(), idle_engine), &cfg(), 2_000), vec![unload(game(MODEL_GPU, 42), false)]);
        assert_eq!(decide(&state(draining, obs(vec![], 7000)), &cfg(), 2_000), vec![ArbiterAction::Reset]);
    }

    #[test]
    fn descarga_buena_por_vram_o_por_cero_modelos() {
        let unloading = Phase::Unloading { group: group(false), since_ms: 0 };
        let mut low = obs(vec![game(MODEL_GPU, 42)], 0);
        low.model_mb.insert(MODEL_GPU, 49);
        low.loaded_models = None;
        assert_eq!(decide(&state(unloading.clone(), low), &cfg(), 1), vec![ArbiterAction::MarkYielded { group: "g1".into(), unloaded: true }]);
        let mut zero = obs(vec![game(MODEL_GPU, 42)], 7000);
        zero.loaded_models = Some(vec![]);
        assert_eq!(decide(&state(unloading.clone(), zero), &cfg(), 1), vec![ArbiterAction::MarkYielded { group: "g1".into(), unloaded: true }]);
        assert!(decide(&state(unloading, obs(vec![game(MODEL_GPU, 42)], 7000)), &cfg(), 9_999).is_empty());
    }

    #[test]
    fn unload_nunca_pausa_y_unload_then_pause_escala_solo_si_falla() {
        let unloading = Phase::Unloading { group: group(false), since_ms: 0 };
        let stuck = obs(vec![game(MODEL_GPU, 42)], 7000);
        assert_eq!(decide(&state(unloading.clone(), stuck.clone()), &cfg(), 10_000), vec![ArbiterAction::MarkYielded { group: "g1".into(), unloaded: false }]);
        let ladder = YieldConfig { action: YieldAction::UnloadThenPause, ..cfg() };
        assert_eq!(
            decide(&state(unloading.clone(), stuck), &ladder, 10_000),
            vec![ArbiterAction::PauseAll { group: Some("g1".into()), game: game(MODEL_GPU, 42), cancelled: false }]
        );
        assert_eq!(
            decide(&state(unloading, obs(vec![game(MODEL_GPU, 42)], 0)), &ladder, 10_000),
            vec![ArbiterAction::MarkYielded { group: "g1".into(), unloaded: true }]
        );
    }

    #[test]
    fn juego_abierto_tras_ceder_no_es_contencion() {
        let yielded = Phase::Yielded { group: group(false) };
        for config in [cfg(), YieldConfig { action: YieldAction::UnloadThenPause, ..cfg() }] {
            assert!(decide(&state(yielded.clone(), obs(vec![game(MODEL_GPU, 42)], 0)), &config, 999_999).is_empty());
        }
    }

    #[test]
    fn recarga_solo_tras_la_espera_sin_juego_y_filtra_por_modelo_activo() {
        let yielded = Phase::Yielded { group: group(false) };
        assert_eq!(decide(&state(yielded, obs(vec![], 0)), &cfg(), 5_000), vec![ArbiterAction::ScheduleReload { group: "g1".into(), at_ms: 35_000 }]);
        let holdoff = Phase::Holdoff { group: group(false), reload_at_ms: 35_000 };
        assert!(decide(&state(holdoff.clone(), obs(vec![], 0)), &cfg(), 34_999).is_empty());
        assert_eq!(
            decide(&state(holdoff.clone(), obs(vec![game(MODEL_GPU, 77)], 0)), &cfg(), 34_999),
            vec![ArbiterAction::CancelReload { group: "g1".into(), game: game(MODEL_GPU, 77) }]
        );
        assert_eq!(
            decide(&state(holdoff.clone(), obs(vec![], 0)), &cfg(), 35_000),
            vec![
                ArbiterAction::Reload { group: "g1".into(), models: vec![MODEL.into(), "otro:latest".into()], resume: false },
                ArbiterAction::RestoreGuard { group: "g1".into(), undone: false },
            ]
        );
        let mut filtered = state(holdoff, obs(vec![], 0));
        filtered.active_model = MODEL.into();
        assert_eq!(decide(&filtered, &cfg(), 35_000)[0], ArbiterAction::Reload { group: "g1".into(), models: vec![MODEL.into()], resume: false });
    }

    #[test]
    fn tras_pausa_de_la_escalera_la_recarga_reanuda() {
        let holdoff = Phase::Holdoff { group: group(true), reload_at_ms: 0 };
        assert!(matches!(decide(&state(holdoff, obs(vec![], 0)), &cfg(), 1)[0], ArbiterAction::Reload { resume: true, .. }));
    }

    #[test]
    fn pausa_manual_suprime_al_arbitro_y_nunca_reanuda() {
        let mut paused = obs(vec![game(MODEL_GPU, 42)], 7000);
        paused.paused_by_user = true;
        assert!(decide(&state(Phase::Idle, paused.clone()), &cfg(), 0).is_empty());
        for phase in [Phase::Yielded { group: group(true) }, Phase::Holdoff { group: group(true), reload_at_ms: 0 }] {
            let actions = decide(&state(phase, paused.clone()), &cfg(), 100_000);
            assert_eq!(actions, vec![ArbiterAction::RestoreGuard { group: "g1".into(), undone: true }, ArbiterAction::SuppressUntilGameChange { game: game(MODEL_GPU, 42) }]);
            assert!(!actions.iter().any(|a| matches!(a, ArbiterAction::Reload { .. })));
        }
    }

    #[test]
    fn supresion_dura_hasta_que_el_juego_cambia() {
        let mut suppressed = state(Phase::Idle, obs(vec![game(MODEL_GPU, 42)], 7000));
        suppressed.suppressed = Some(game(MODEL_GPU, 42));
        assert!(decide(&suppressed, &cfg(), 0).is_empty());
        suppressed.obs = obs(vec![game(MODEL_GPU, 43)], 7000);
        assert_eq!(decide(&suppressed, &cfg(), 0), vec![ArbiterAction::ClearSuppression, unload(game(MODEL_GPU, 43), false)]);
        suppressed.obs = obs(vec![], 7000);
        assert_eq!(decide(&suppressed, &cfg(), 0), vec![ArbiterAction::ClearSuppression]);
    }

    #[test]
    fn carga_manual_durante_la_cesion_cierra_sin_recargar() {
        let mut manual = state(Phase::Yielded { group: group(false) }, obs(vec![game(MODEL_GPU, 42)], 7000));
        manual.suppressed = Some(game(MODEL_GPU, 42));
        assert_eq!(decide(&manual, &cfg(), 0), vec![ArbiterAction::RestoreGuard { group: "g1".into(), undone: true }]);
    }

    #[test]
    fn apagar_el_interruptor_en_plena_cesion_devuelve_el_modelo() {
        let actions = decide(&state(Phase::Yielded { group: group(false) }, obs(vec![game(MODEL_GPU, 42)], 0)), &YieldConfig::default(), 0);
        assert!(matches!(actions[0], ArbiterAction::Reload { .. }));
        assert_eq!(actions[1], ArbiterAction::RestoreGuard { group: "g1".into(), undone: false });
        let draining = Phase::Draining { game: game(MODEL_GPU, 42), since_ms: 0 };
        assert_eq!(decide(&state(draining, obs(vec![], 0)), &YieldConfig::default(), 0), vec![ArbiterAction::Reset]);
    }

    // ---- runtime con motor falso ----

    #[derive(Default)]
    struct FakeEngine {
        loaded: Mutex<Vec<String>>,
        stuck: bool,
        unloads: Mutex<Vec<Vec<String>>>,
        loads: Mutex<Vec<Vec<String>>>,
    }

    impl FakeEngine {
        fn with(models: &[&str], stuck: bool) -> Self {
            Self { loaded: Mutex::new(models.iter().map(|s| s.to_string()).collect()), stuck, ..Default::default() }
        }
    }

    impl EngineAdapter for FakeEngine {
        fn kind(&self) -> &'static str { "falso" }
        fn loaded_models(&self) -> BoxFuture<'_, Result<Vec<String>, String>> {
            Box::pin(async move { Ok(self.loaded.lock().unwrap().clone()) })
        }
        fn unload_models<'a>(&'a self, names: &'a [String]) -> BoxFuture<'a, Result<Vec<String>, String>> {
            Box::pin(async move {
                self.unloads.lock().unwrap().push(names.to_vec());
                if !self.stuck {
                    self.loaded.lock().unwrap().retain(|m| !names.contains(m));
                }
                Ok(names.to_vec())
            })
        }
        fn load_models<'a>(&'a self, names: &'a [String]) -> BoxFuture<'a, Result<Vec<String>, String>> {
            Box::pin(async move {
                self.loads.lock().unwrap().push(names.to_vec());
                self.loaded.lock().unwrap().extend(names.iter().cloned());
                Ok(names.to_vec())
            })
        }
        fn health_ok(&self) -> BoxFuture<'_, bool> { Box::pin(async { true }) }
    }

    #[derive(Default)]
    struct FakeHost {
        calls: Mutex<Vec<String>>,
    }

    impl ArbiterHost for FakeHost {
        fn pause_all(&self) -> BoxFuture<'_, Result<(), String>> {
            Box::pin(async move { self.calls.lock().unwrap().push("pause".into()); Ok(()) })
        }
        fn resume(&self) -> BoxFuture<'_, Result<(), String>> {
            Box::pin(async move { self.calls.lock().unwrap().push("resume".into()); Ok(()) })
        }
        fn run_hooks(&self, event: &'static str) -> BoxFuture<'_, Vec<String>> {
            Box::pin(async move { self.calls.lock().unwrap().push(format!("hooks:{event}")); Vec::new() })
        }
    }

    fn temp_journal(label: &str) -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("corral-arbiter-{}-{id}-{label}", std::process::id())).join("journal.jsonl")
    }

    fn cleanup(path: &Path) {
        if let Some(dir) = path.parent() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    fn ctx<'a>(engine: &'a FakeEngine, host: &'a FakeHost, journal: &'a Path, guard: Option<&'a SettingsClient>) -> StepContext<'a> {
        StepContext { verify_tries: 1, verify_interval: Duration::from_millis(1), ..StepContext::new(engine, host, journal, guard) }
    }

    /// Observación coherente con el motor falso: VRAM solo si tiene modelos.
    fn live(engine: &FakeEngine, games: Vec<GameOnGpu>) -> Observation {
        let loaded = engine.loaded.lock().unwrap().clone();
        let mut o = obs(games, if loaded.is_empty() { 0 } else { 7000 });
        o.loaded_models = Some(loaded);
        o
    }

    #[tokio::test]
    async fn secuencia_completa_descarga_cede_y_recarga_tras_la_espera() {
        let journal = temp_journal("full");
        let engine = FakeEngine::with(&[MODEL], false);
        let host = FakeHost::default();
        let c = ctx(&engine, &host, &journal, None);
        let mut arbiter = Arbiter::default();

        let notices = arbiter.step(live(&engine, vec![game(MODEL_GPU, 42)]), &cfg(), "", 0, &c).await;
        assert!(notices.is_empty(), "{notices:?}");
        assert!(matches!(arbiter.phase, Phase::Yielded { .. }));
        assert_eq!(*engine.unloads.lock().unwrap(), vec![vec![MODEL.to_string()]]);
        let groups = journal::load_groups(&journal);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].state, GroupState::Pending);
        assert_eq!(groups[0].exe.as_deref(), Some("juego42.exe"));
        assert_eq!(groups[0].models, vec![MODEL]);
        assert_eq!(arbiter.view().phase, ArbiterPhase::Yielded);

        // El juego sigue: nada (ni pausa).
        arbiter.step(live(&engine, vec![game(MODEL_GPU, 42)]), &cfg(), "", 60_000, &c).await;
        assert!(matches!(arbiter.phase, Phase::Yielded { .. }));
        // Se cierra: espera.
        arbiter.step(live(&engine, vec![]), &cfg(), "", 61_000, &c).await;
        assert_eq!(arbiter.view().reload_at_ms, Some(91_000));
        arbiter.step(live(&engine, vec![]), &cfg(), "", 90_999, &c).await;
        assert!(engine.loads.lock().unwrap().is_empty());
        arbiter.step(live(&engine, vec![]), &cfg(), "", 91_000, &c).await;
        assert_eq!(*engine.loads.lock().unwrap(), vec![vec![MODEL.to_string()]]);
        assert!(arbiter.is_idle());
        assert_eq!(journal::load_groups(&journal)[0].state, GroupState::Committed);
        assert_eq!(*host.calls.lock().unwrap(), vec!["hooks:on_yield", "hooks:recover", "hooks:resume"]);
        cleanup(&journal);
    }

    #[tokio::test]
    async fn juego_en_otra_gpu_no_descarga_en_runtime() {
        let journal = temp_journal("other");
        let engine = FakeEngine::with(&[MODEL], false);
        let host = FakeHost::default();
        let mut arbiter = Arbiter::default();
        arbiter.step(live(&engine, vec![game(OTHER_GPU, 42)]), &cfg(), "", 0, &ctx(&engine, &host, &journal, None)).await;
        assert!(arbiter.is_idle());
        assert!(engine.unloads.lock().unwrap().is_empty());
        assert!(!journal.exists());
        cleanup(&journal);
    }

    #[tokio::test]
    async fn descarga_atascada_con_unload_nunca_pausa() {
        let journal = temp_journal("stuck-unload");
        let engine = FakeEngine::with(&[MODEL], true);
        let host = FakeHost::default();
        let c = ctx(&engine, &host, &journal, None);
        let mut arbiter = Arbiter::default();
        arbiter.step(live(&engine, vec![game(MODEL_GPU, 42)]), &cfg(), "", 0, &c).await;
        assert!(matches!(arbiter.phase, Phase::Unloading { .. }));
        let notices = arbiter.step(live(&engine, vec![game(MODEL_GPU, 42)]), &cfg(), "", 10_000, &c).await;
        assert!(matches!(arbiter.phase, Phase::Yielded { ref group } if !group.paused));
        assert!(notices.iter().any(|n| n.contains("no se confirmó")));
        assert!(!host.calls.lock().unwrap().contains(&"pause".to_string()));
        cleanup(&journal);
    }

    #[tokio::test]
    async fn unload_then_pause_escala_tras_el_drenaje_y_reanuda_al_salir() {
        let journal = temp_journal("ladder");
        let engine = FakeEngine::with(&[MODEL], true);
        let host = FakeHost::default();
        let c = ctx(&engine, &host, &journal, None);
        let config = YieldConfig { action: YieldAction::UnloadThenPause, ..cfg() };
        let mut arbiter = Arbiter::default();
        arbiter.step(live(&engine, vec![game(MODEL_GPU, 42)]), &config, "", 0, &c).await;
        arbiter.step(live(&engine, vec![game(MODEL_GPU, 42)]), &config, "", 9_999, &c).await;
        assert!(host.calls.lock().unwrap().is_empty());
        arbiter.step(live(&engine, vec![game(MODEL_GPU, 42)]), &config, "", 10_000, &c).await;
        assert!(matches!(arbiter.phase, Phase::Yielded { ref group } if group.paused));
        assert_eq!(*host.calls.lock().unwrap(), vec!["pause", "hooks:on_yield"]);
        assert_eq!(journal::load_groups(&journal).len(), 1, "la escalera reutiliza el grupo");
        arbiter.step(live(&engine, vec![]), &config, "", 20_000, &c).await;
        arbiter.step(live(&engine, vec![]), &config, "", 50_000, &c).await;
        assert!(arbiter.is_idle());
        assert_eq!(host.calls.lock().unwrap().last().unwrap(), "resume");
        cleanup(&journal);
    }

    #[tokio::test]
    async fn generacion_activa_se_drena_y_la_cancelacion_queda_en_el_journal() {
        let journal = temp_journal("drain");
        let engine = FakeEngine::with(&[MODEL], false);
        let host = FakeHost::default();
        let c = ctx(&engine, &host, &journal, None);
        let mut arbiter = Arbiter::default();
        let busy = |e: &FakeEngine| Observation { engine_busy: true, ..live(e, vec![game(MODEL_GPU, 42)]) };
        arbiter.step(busy(&engine), &cfg(), "", 0, &c).await;
        assert_eq!(arbiter.view().phase, ArbiterPhase::Draining);
        assert!(engine.unloads.lock().unwrap().is_empty());
        let notices = arbiter.step(busy(&engine), &cfg(), "", 10_000, &c).await;
        assert!(notices.iter().any(|n| n.contains("canceló")));
        assert!(journal::load_groups(&journal)[0].reason.contains("cancelada"));
        assert!(matches!(arbiter.phase, Phase::Yielded { .. }));
        cleanup(&journal);
    }

    #[tokio::test]
    async fn sin_journal_no_se_actua() {
        let dir = temp_journal("nojournal");
        std::fs::create_dir_all(dir.parent().unwrap()).unwrap();
        let blocker = dir.parent().unwrap().join("archivo");
        std::fs::write(&blocker, "x").unwrap();
        let journal = blocker.join("journal.jsonl");
        let engine = FakeEngine::with(&[MODEL], false);
        let host = FakeHost::default();
        let mut arbiter = Arbiter::default();
        let notices = arbiter.step(live(&engine, vec![game(MODEL_GPU, 42)]), &cfg(), "", 0, &ctx(&engine, &host, &journal, None)).await;
        assert!(notices[0].contains("journal"));
        assert!(engine.unloads.lock().unwrap().is_empty());
        assert!(arbiter.is_idle());
        // No reintenta en bucle con el mismo juego.
        assert!(arbiter.step(live(&engine, vec![game(MODEL_GPU, 42)]), &cfg(), "", 2_000, &ctx(&engine, &host, &journal, None)).await.is_empty());
        cleanup(&dir);
    }

    #[tokio::test]
    async fn pausa_manual_durante_la_cesion_cierra_sin_reanudar() {
        let journal = temp_journal("manual-pause");
        let engine = FakeEngine::with(&[MODEL], false);
        let host = FakeHost::default();
        let c = ctx(&engine, &host, &journal, None);
        let mut arbiter = Arbiter::default();
        arbiter.step(live(&engine, vec![game(MODEL_GPU, 42)]), &cfg(), "", 0, &c).await;
        let paused = Observation { paused_by_user: true, loaded_models: None, ..live(&engine, vec![game(MODEL_GPU, 42)]) };
        arbiter.step(paused, &cfg(), "", 100_000, &c).await;
        assert!(arbiter.is_idle());
        assert!(engine.loads.lock().unwrap().is_empty());
        assert!(!host.calls.lock().unwrap().contains(&"resume".to_string()));
        assert_eq!(journal::load_groups(&journal)[0].state, GroupState::Undone);
        cleanup(&journal);
    }

    #[tokio::test]
    async fn deshacer_con_el_juego_abierto_recarga_y_suprime() {
        let journal = temp_journal("undo");
        let engine = FakeEngine::with(&[MODEL], false);
        let host = FakeHost::default();
        let c = ctx(&engine, &host, &journal, None);
        let mut arbiter = Arbiter::default();
        arbiter.step(live(&engine, vec![game(MODEL_GPU, 42)]), &cfg(), "", 0, &c).await;
        let id = arbiter.view().group.unwrap();
        arbiter.undo(&id, &[game(MODEL_GPU, 42)], &c).await.unwrap();
        assert!(arbiter.is_idle());
        assert_eq!(*engine.loads.lock().unwrap(), vec![vec![MODEL.to_string()]]);
        assert_eq!(journal::load_groups(&journal)[0].state, GroupState::Undone);
        arbiter.step(live(&engine, vec![game(MODEL_GPU, 42)]), &cfg(), "", 5_000, &c).await;
        assert_eq!(engine.unloads.lock().unwrap().len(), 1, "suprimido mientras siga el mismo juego");
        assert!(arbiter.undo(&id, &[], &c).await.is_err(), "un grupo cerrado no se deshace dos veces");
        cleanup(&journal);
    }

    #[tokio::test]
    async fn carga_manual_con_el_juego_abierto_suprime_hasta_el_cambio() {
        let journal = temp_journal("manual-load");
        let engine = FakeEngine::with(&[MODEL], false);
        let host = FakeHost::default();
        let c = ctx(&engine, &host, &journal, None);
        let mut arbiter = Arbiter::default();
        arbiter.step(live(&engine, vec![game(MODEL_GPU, 42)]), &cfg(), "", 0, &c).await;
        engine.loaded.lock().unwrap().push(MODEL.into());
        arbiter.on_manual_load(&[game(MODEL_GPU, 42)]);
        arbiter.step(live(&engine, vec![game(MODEL_GPU, 42)]), &cfg(), "", 1_000, &c).await;
        assert!(arbiter.is_idle());
        assert!(engine.loads.lock().unwrap().is_empty(), "no recarga lo que el usuario ya cargó");
        arbiter.step(live(&engine, vec![game(MODEL_GPU, 42)]), &cfg(), "", 2_000, &c).await;
        assert_eq!(engine.unloads.lock().unwrap().len(), 1);
        // Otro juego (otro PID) vuelve a activar al árbitro.
        arbiter.step(live(&engine, vec![game(MODEL_GPU, 43)]), &cfg(), "", 3_000, &c).await;
        assert_eq!(engine.unloads.lock().unwrap().len(), 2);
        cleanup(&journal);
    }

    #[tokio::test]
    async fn deshacer_grupo_de_otra_ejecucion_solo_restaura_la_guarda() {
        let journal = temp_journal("undo-old");
        let old = journal::open_group(&journal, "unload", "juego", Some("juego.exe".into()), None, vec![MODEL.into()]).unwrap();
        let engine = FakeEngine::default();
        let host = FakeHost::default();
        let mut arbiter = Arbiter::default();
        let notices = arbiter.undo(&old.id, &[], &ctx(&engine, &host, &journal, None)).await.unwrap();
        assert!(notices[0].contains("no se recarga"));
        assert!(engine.loads.lock().unwrap().is_empty());
        assert_eq!(journal::load_groups(&journal)[0].state, GroupState::Undone);
        cleanup(&journal);
    }

    mod guard {
        use super::*;
        use axum::{extract::State, routing::get, Json, Router};
        use serde_json::{json, Value};

        async fn get_settings(State(value): State<Arc<Mutex<String>>>) -> Json<Value> {
            Json(json!({ claude_mem_guard::FALLBACK_KEY: value.lock().unwrap().clone() }))
        }

        async fn post_settings(State(value): State<Arc<Mutex<String>>>, Json(body): Json<Value>) -> Json<Value> {
            if let Some(v) = body.get(claude_mem_guard::FALLBACK_KEY).and_then(Value::as_str) {
                *value.lock().unwrap() = v.to_string();
            }
            Json(json!({}))
        }

        #[tokio::test]
        async fn la_guarda_queda_en_off_durante_la_cesion_y_vuelve_al_recargar() {
            let value = Arc::new(Mutex::new("openrouter".to_string()));
            let router = Router::new().route("/api/settings", get(get_settings).post(post_settings)).with_state(value.clone());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            let client = SettingsClient::new(reqwest::Client::new(), base);

            let journal = temp_journal("guard");
            let engine = FakeEngine::with(&[MODEL], false);
            let host = FakeHost::default();
            let c = ctx(&engine, &host, &journal, Some(&client));
            let mut arbiter = Arbiter::default();
            arbiter.step(live(&engine, vec![game(MODEL_GPU, 42)]), &cfg(), "", 0, &c).await;
            assert_eq!(*value.lock().unwrap(), "off");
            assert_eq!(journal::load_groups(&journal)[0].prev_fallback.as_deref(), Some("openrouter"));
            arbiter.step(live(&engine, vec![]), &cfg(), "", 1_000, &c).await;
            arbiter.step(live(&engine, vec![]), &cfg(), "", 31_000, &c).await;
            assert_eq!(*value.lock().unwrap(), "openrouter");
            assert_eq!(journal::load_groups(&journal)[0].state, GroupState::Committed);
            cleanup(&journal);
        }
    }

    #[test]
    fn observe_suma_vram_por_luid_y_nombra_la_gpu() {
        use crate::activity::{GameHit, GpuActivity};
        use crate::snapshot::{Adapter, Field, LoadedModel, OllamaState, Runner, RunnerGpu, TrayStatus};
        let snapshot = Snapshot {
            activity: vec![GpuActivity { luid: MODEL_GPU, game: Some(GameHit { pid: 42, exe_name: "juego.exe".into(), signals: vec![] }), pending_pid: None }],
            arbiter: ArbiterView::default(),
            taken_at_ms: 0,
            state: OllamaState::Running,
            status: TrayStatus::Running,
            version: None,
            adapters: Field::Ok(vec![Adapter { luid: MODEL_GPU, name: "RX".into(), total_mb: 1, used_mb: None, ollama_mb: 0, game_mb: None, game_exe: None, uma: false }]),
            runners: Field::Ok(vec![Runner { pid: 7, model: None, gpus: vec![RunnerGpu { luid: MODEL_GPU, dedicated_mb: Some(6000), shared_mb: None }, RunnerGpu { luid: MODEL_GPU, dedicated_mb: Some(1000), shared_mb: None }], dedicated_mb: None, shared_mb: None, cpu_pct: 0.0, ram_mb: 0, spilling: false }]),
            loaded: Field::Ok(vec![LoadedModel { name: MODEL.into(), digest: String::new(), size_mb: 0, vram_mb: 0, context_length: 0, expires_at: String::new() }]),
        };
        let o = observe(&snapshot, Some(PausedBy::User), true);
        assert_eq!(o.model_mb[&MODEL_GPU], 7000);
        assert_eq!(o.games, vec![GameOnGpu { luid: MODEL_GPU, pid: 42, exe: "juego.exe".into(), gpu: Some("RX".into()) }]);
        assert_eq!(o.loaded_models, Some(vec![MODEL.to_string()]));
        assert!(o.engine_busy && o.paused_by_user);
        assert!(!observe(&snapshot, Some(PausedBy::Rule), false).paused_by_user);
    }
}
