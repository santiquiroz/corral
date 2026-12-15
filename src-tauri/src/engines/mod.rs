//! Adaptadores de motor tras un mismo trait: Ollama, llama-server y Strata.

pub mod llama;
pub mod strata;

use crate::config::{Config, EngineKind};
use crate::ollama::OllamaClient;
use futures_util::future::BoxFuture;
use std::sync::Arc;
use std::time::Duration;

pub use llama::LlamaServerEngine;
pub use strata::StrataEngine;

/// Puerto de una URL ya normalizada (`http://127.0.0.1:11434`); 11434 si no parsea.
pub fn port_from_url(url: &str) -> u16 {
    url.rsplit(':')
        .next()
        .map(|tail| tail.trim_end_matches('/'))
        .and_then(|tail| tail.parse::<u16>().ok())
        .unwrap_or(11434)
}

pub fn build_strata_engine(cfg: &Config, http: reqwest::Client) -> StrataEngine {
    StrataEngine::new(
        std::path::PathBuf::from(&cfg.engines.strata.bridge),
        cfg.engines.strata.profile.clone(),
        port_from_url(&cfg.ollama_url),
        cfg.engines.active_model.clone(),
        http,
    )
}

pub fn build_engine(kind: EngineKind, cfg: &Config, ollama_client: OllamaClient, http: reqwest::Client) -> Result<Arc<dyn EngineAdapter>, String> {
    let port = port_from_url(&cfg.ollama_url);
    Ok(match kind {
        EngineKind::Ollama => Arc::new(OllamaEngine::new(ollama_client, cfg.load_keep_alive.clone())),
        EngineKind::Llama => {
            let binary = LlamaServerEngine::resolve_binary(&cfg.engines.llama.binary_path, &cfg.ollama_install_dir)
                .unwrap_or_default();
            Arc::new(
                LlamaServerEngine::new(
                    binary,
                    std::path::PathBuf::from(&cfg.engines.llama.model_path),
                    cfg.engines.llama.split_mode.clone(),
                    cfg.engines.llama.tensor_split.clone(),
                    port,
                    cfg.engines.active_model.clone(),
                    http,
                )
                .with_hierarchy(cfg.gpu_hierarchy.clone()),
            )
        }
        EngineKind::Strata => Arc::new(build_strata_engine(cfg, http)),
    })
}

/// Pausa/reanudación de Ollama para el cambio de motor (en la app: las rutas
/// con el candado `lifecycle` ya tomado; en tests: un falso).
pub trait EngineLifecycle: Send + Sync {
    fn pause_ollama(&self) -> BoxFuture<'_, Result<(), String>>;
    fn resume_ollama(&self) -> BoxFuture<'_, Result<(), String>>;
}

async fn start_engine(
    kind: EngineKind,
    engine: &dyn EngineAdapter,
    lifecycle: &dyn EngineLifecycle,
    active_model: &str,
) -> Result<(), String> {
    if kind == EngineKind::Ollama {
        lifecycle.resume_ollama().await
    } else {
        let names = if active_model.is_empty() { Vec::new() } else { vec![active_model.to_string()] };
        engine.load_models(&names).await.map(|_| ())
    }
}

async fn wait_healthy(engine: &dyn EngineAdapter, timeout: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if engine.health_ok().await {
            return true;
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(500).min(deadline - now)).await;
    }
}

/// Núcleo del cambio de motor: valida soporte, detiene el actual, arranca el
/// nuevo y sondea su salud. Si la salud (o el arranque) falla, detiene el
/// nuevo, reconstruye/arranca el anterior y devuelve `Err((motivo, motor a
/// instalar))`; si la validación falla, el motor a instalar es el actual intacto.
#[allow(clippy::too_many_arguments)]
pub async fn switch_core(
    old_kind: EngineKind,
    old_engine: Arc<dyn EngineAdapter>,
    new_kind: EngineKind,
    new_engine: Arc<dyn EngineAdapter>,
    rebuilt_old: Arc<dyn EngineAdapter>,
    lifecycle: &dyn EngineLifecycle,
    active_model: &str,
    health_timeout: Duration,
) -> Result<Arc<dyn EngineAdapter>, (String, Arc<dyn EngineAdapter>)> {
    if let Err(error) = new_engine.supports().await {
        return Err((format!("El motor {} no está disponible: {error}", new_kind.as_str()), old_engine));
    }
    let stop_old = if old_kind == EngineKind::Ollama {
        lifecycle.pause_ollama().await
    } else {
        old_engine.stop_engine().await
    };
    if let Err(error) = stop_old {
        return Err((format!("No se pudo detener el motor {}: {error}", old_kind.as_str()), old_engine));
    }

    let started = start_engine(new_kind, new_engine.as_ref(), lifecycle, active_model).await;
    let healthy = started.is_ok() && wait_healthy(new_engine.as_ref(), health_timeout).await;
    if healthy {
        return Ok(new_engine);
    }

    let reason = match started {
        Err(error) => format!("El motor {} no arrancó: {error}", new_kind.as_str()),
        Ok(()) => format!("El motor {} no respondió en {} s", new_kind.as_str(), health_timeout.as_secs()),
    };
    if new_kind == EngineKind::Ollama {
        let _ = lifecycle.pause_ollama().await;
    } else {
        let _ = new_engine.stop_engine().await;
    }
    match start_engine(old_kind, rebuilt_old.as_ref(), lifecycle, active_model).await {
        Ok(()) => Err((format!("{reason}; se restauró el motor anterior ({})", old_kind.as_str()), rebuilt_old)),
        Err(error) => Err((
            format!("{reason}; tampoco se pudo rearrancar el motor anterior ({}): {error}", old_kind.as_str()),
            rebuilt_old,
        )),
    }
}

const HEALTH_TIMEOUT: Duration = Duration::from_secs(2);

/// Operaciones que el árbitro necesita de un motor. Futuros en caja para que
/// el trait sea usable como `dyn` sin dependencias nuevas.
pub trait EngineAdapter: Send + Sync {
    fn kind(&self) -> &'static str;
    /// Nombres de los modelos cargados según el propio motor.
    fn loaded_models(&self) -> BoxFuture<'_, Result<Vec<String>, String>>;
    /// Descarga los modelos indicados y devuelve los que el motor aceptó descargar.
    fn unload_models<'a>(&'a self, names: &'a [String]) -> BoxFuture<'a, Result<Vec<String>, String>>;
    /// Carga los modelos indicados y devuelve los que quedaron cargados.
    fn load_models<'a>(&'a self, names: &'a [String]) -> BoxFuture<'a, Result<Vec<String>, String>>;
    fn health_ok(&self) -> BoxFuture<'_, bool>;
    /// ¿Puede este motor arrancar con la configuración actual? Motivo legible si no.
    fn supports(&self) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
    /// Para el proceso del motor. En Ollama es no-op documentado: su parada
    /// real es la pausa completa (`do_pause`), no un stop de adaptador.
    fn stop_engine(&self) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
}

/// Ollama por su API HTTP: descarga con `keep_alive: 0` sin matar el servidor.
pub struct OllamaEngine {
    client: OllamaClient,
    keep_alive: String,
}

impl OllamaEngine {
    pub fn new(client: OllamaClient, keep_alive: impl Into<String>) -> Self {
        Self { client, keep_alive: keep_alive.into() }
    }
}

fn collect_errors(ok: Vec<String>, errors: Vec<String>) -> Result<Vec<String>, String> {
    if errors.is_empty() {
        Ok(ok)
    } else {
        Err(errors.join("; "))
    }
}

impl EngineAdapter for OllamaEngine {
    fn kind(&self) -> &'static str {
        "ollama"
    }

    fn loaded_models(&self) -> BoxFuture<'_, Result<Vec<String>, String>> {
        Box::pin(async move {
            self.client
                .loaded()
                .await
                .map(|models| models.into_iter().map(|m| m.name).collect())
                .map_err(|e| e.to_string())
        })
    }

    fn unload_models<'a>(&'a self, names: &'a [String]) -> BoxFuture<'a, Result<Vec<String>, String>> {
        Box::pin(async move {
            let mut ok = Vec::new();
            let mut errors = Vec::new();
            for name in names {
                match self.client.unload(name).await {
                    Ok(()) => ok.push(name.clone()),
                    Err(error) => errors.push(format!("{name}: {error}")),
                }
            }
            collect_errors(ok, errors)
        })
    }

    fn load_models<'a>(&'a self, names: &'a [String]) -> BoxFuture<'a, Result<Vec<String>, String>> {
        Box::pin(async move {
            let mut ok = Vec::new();
            let mut errors = Vec::new();
            for name in names {
                match self.client.load(name, &self.keep_alive).await {
                    Ok(()) => ok.push(name.clone()),
                    Err(error) => errors.push(format!("{name}: {error}")),
                }
            }
            collect_errors(ok, errors)
        })
    }

    fn health_ok(&self) -> BoxFuture<'_, bool> {
        Box::pin(async move {
            matches!(tokio::time::timeout(HEALTH_TIMEOUT, self.client.version()).await, Ok(Ok(_)))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{extract::State, routing::{get, post}, Json, Router};
    use serde_json::{json, Value};
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct Fake {
        loaded: Mutex<Vec<String>>,
        generate: Mutex<Vec<Value>>,
    }

    async fn ps(State(fake): State<Arc<Fake>>) -> Json<Value> {
        let models: Vec<Value> = fake.loaded.lock().unwrap().iter().map(|name| json!({ "name": name, "size": 1, "size_vram": 1 })).collect();
        Json(json!({ "models": models }))
    }

    async fn generate(State(fake): State<Arc<Fake>>, Json(body): Json<Value>) -> Json<Value> {
        let name = body["model"].as_str().unwrap_or_default().to_string();
        let mut loaded = fake.loaded.lock().unwrap();
        if body["keep_alive"] == json!(0) {
            loaded.retain(|model| *model != name);
        } else if !loaded.contains(&name) {
            loaded.push(name);
        }
        fake.generate.lock().unwrap().push(body);
        Json(json!({ "done": true }))
    }

    async fn spawn_fake(loaded: &[&str]) -> (String, Arc<Fake>) {
        let fake = Arc::new(Fake { loaded: Mutex::new(loaded.iter().map(|s| s.to_string()).collect()), ..Fake::default() });
        let router = Router::new()
            .route("/api/ps", get(ps))
            .route("/api/version", get(|| async { Json(json!({ "version": "0.40.0" })) }))
            .route("/api/generate", post(generate))
            .with_state(fake.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        (format!("http://{addr}"), fake)
    }

    #[tokio::test]
    async fn ollama_engine_descarga_con_keep_alive_cero_y_recarga() {
        let (base, fake) = spawn_fake(&["qwen3.5-mem:latest"]).await;
        let engine = OllamaEngine::new(OllamaClient::new(&base), "30m");
        assert!(engine.health_ok().await);
        assert_eq!(engine.loaded_models().await.unwrap(), vec!["qwen3.5-mem:latest"]);

        let names = vec!["qwen3.5-mem:latest".to_string()];
        assert_eq!(engine.unload_models(&names).await.unwrap(), names);
        assert!(engine.loaded_models().await.unwrap().is_empty());
        assert_eq!(fake.generate.lock().unwrap()[0], json!({ "model": "qwen3.5-mem:latest", "keep_alive": 0 }));

        assert_eq!(engine.load_models(&names).await.unwrap(), names);
        assert_eq!(engine.loaded_models().await.unwrap(), names);
        assert_eq!(fake.generate.lock().unwrap()[1], json!({ "model": "qwen3.5-mem:latest", "keep_alive": "30m" }));
    }

    #[tokio::test]
    async fn ollama_engine_sin_servidor_no_esta_sano() {
        let engine = OllamaEngine::new(OllamaClient::new("http://127.0.0.1:1"), "30m");
        assert!(!engine.health_ok().await);
        assert!(engine.loaded_models().await.is_err());
        assert!(engine.unload_models(&["x".to_string()]).await.is_err());
    }

    struct FakeSwitchEngine {
        name: &'static str,
        label: &'static str,
        healthy: bool,
        supported: bool,
        calls: Arc<Mutex<Vec<String>>>,
    }

    impl FakeSwitchEngine {
        fn new(name: &'static str, label: &'static str, healthy: bool, supported: bool, calls: Arc<Mutex<Vec<String>>>) -> Arc<Self> {
            Arc::new(Self { name, label, healthy, supported, calls })
        }
    }

    impl EngineAdapter for FakeSwitchEngine {
        fn kind(&self) -> &'static str {
            self.name
        }
        fn loaded_models(&self) -> BoxFuture<'_, Result<Vec<String>, String>> {
            Box::pin(async { Ok(Vec::new()) })
        }
        fn unload_models<'a>(&'a self, _names: &'a [String]) -> BoxFuture<'a, Result<Vec<String>, String>> {
            Box::pin(async { Ok(Vec::new()) })
        }
        fn load_models<'a>(&'a self, names: &'a [String]) -> BoxFuture<'a, Result<Vec<String>, String>> {
            Box::pin(async move {
                self.calls.lock().unwrap().push(format!("{}:load:{names:?}", self.label));
                Ok(names.to_vec())
            })
        }
        fn health_ok(&self) -> BoxFuture<'_, bool> {
            Box::pin(async move { self.healthy })
        }
        fn supports(&self) -> BoxFuture<'_, Result<(), String>> {
            Box::pin(async move {
                if self.supported { Ok(()) } else { Err(format!("sin {} instalado", self.label)) }
            })
        }
        fn stop_engine(&self) -> BoxFuture<'_, Result<(), String>> {
            Box::pin(async move {
                self.calls.lock().unwrap().push(format!("{}:stop", self.label));
                Ok(())
            })
        }
    }

    struct FakeLifecycle {
        calls: Arc<Mutex<Vec<String>>>,
    }

    impl EngineLifecycle for FakeLifecycle {
        fn pause_ollama(&self) -> BoxFuture<'_, Result<(), String>> {
            Box::pin(async move {
                self.calls.lock().unwrap().push("pause-ollama".into());
                Ok(())
            })
        }
        fn resume_ollama(&self) -> BoxFuture<'_, Result<(), String>> {
            Box::pin(async move {
                self.calls.lock().unwrap().push("resume-ollama".into());
                Ok(())
            })
        }
    }

    fn dyn_engine(engine: Arc<FakeSwitchEngine>) -> Arc<dyn EngineAdapter> {
        engine
    }

    #[tokio::test]
    async fn switch_exito_intercambia_y_persiste_el_nuevo() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let old = dyn_engine(FakeSwitchEngine::new("ollama", "viejo", true, true, calls.clone()));
        let new = dyn_engine(FakeSwitchEngine::new("llama", "nuevo", true, true, calls.clone()));
        let rebuilt = dyn_engine(FakeSwitchEngine::new("ollama", "reconstruido", true, true, calls.clone()));
        let lifecycle = FakeLifecycle { calls: calls.clone() };
        let outcome = switch_core(
            EngineKind::Ollama, old, EngineKind::Llama, new, rebuilt, &lifecycle, "qwen3.5-mem:latest",
            Duration::from_secs(5),
        )
        .await;
        let installed = outcome.ok().unwrap();
        assert_eq!(installed.kind(), "llama");
        assert_eq!(
            *calls.lock().unwrap(),
            vec!["pause-ollama".to_string(), "nuevo:load:[\"qwen3.5-mem:latest\"]".to_string()]
        );
    }

    #[tokio::test]
    async fn switch_salud_fallida_hace_rollback_al_anterior() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let old = dyn_engine(FakeSwitchEngine::new("llama", "viejo", true, true, calls.clone()));
        let new = dyn_engine(FakeSwitchEngine::new("strata", "nuevo", false, true, calls.clone()));
        let rebuilt = dyn_engine(FakeSwitchEngine::new("llama", "reconstruido", true, true, calls.clone()));
        let lifecycle = FakeLifecycle { calls: calls.clone() };
        let outcome = switch_core(
            EngineKind::Llama, old, EngineKind::Strata, new, rebuilt, &lifecycle, "modelo", Duration::from_millis(30),
        )
        .await;
        let (message, installed) = outcome.err().unwrap();
        assert!(message.contains("se restauró el motor anterior (llama)"), "{message}");
        assert_eq!(installed.kind(), "llama");
        assert_eq!(
            *calls.lock().unwrap(),
            vec![
                "viejo:stop".to_string(),
                "nuevo:load:[\"modelo\"]".to_string(),
                "nuevo:stop".to_string(),
                "reconstruido:load:[\"modelo\"]".to_string()
            ]
        );
        assert!(!calls.lock().unwrap().contains(&"pause-ollama".to_string()) && !calls.lock().unwrap().contains(&"resume-ollama".to_string()));
    }

    #[tokio::test]
    async fn switch_sin_soporte_no_toca_nada() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let old = dyn_engine(FakeSwitchEngine::new("ollama", "viejo", true, true, calls.clone()));
        let new = dyn_engine(FakeSwitchEngine::new("strata", "nuevo", true, false, calls.clone()));
        let rebuilt = dyn_engine(FakeSwitchEngine::new("ollama", "reconstruido", true, true, calls.clone()));
        let lifecycle = FakeLifecycle { calls: calls.clone() };
        let outcome = switch_core(
            EngineKind::Ollama, old.clone(), EngineKind::Strata, new, rebuilt, &lifecycle, "m", Duration::from_secs(1),
        )
        .await;
        let (message, installed) = outcome.err().unwrap();
        assert!(message.contains("no está disponible"), "{message}");
        assert!(Arc::ptr_eq(&installed, &old));
        assert!(calls.lock().unwrap().is_empty());
    }

    #[test]
    fn port_from_url_parsea_y_cae_a_11434() {
        assert_eq!(port_from_url("http://127.0.0.1:11434"), 11434);
        assert_eq!(port_from_url("http://127.0.0.1:8080/"), 8080);
        assert_eq!(port_from_url("http://127.0.0.1"), 11434);
    }
}
