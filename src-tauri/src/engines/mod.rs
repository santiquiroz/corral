//! Adaptadores de motor. La fase 2 solo trae Ollama; llama-server y Strata
//! llegan en la fase 3 tras el mismo trait.

use crate::ollama::OllamaClient;
use futures_util::future::BoxFuture;
use std::time::Duration;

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
}
