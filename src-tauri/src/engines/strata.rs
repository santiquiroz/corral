//! Adaptador Strata: puente JSON de un disparo por stdin/stdout
//! (`strata_control.management`, schema_version 1; ver MANAGEMENT_PROTOCOL.md).

use super::EngineAdapter;
use futures_util::future::BoxFuture;
use serde_json::{json, Value};
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

const HEALTH_TIMEOUT: Duration = Duration::from_millis(500);
const HEALTH_WAIT: Duration = Duration::from_secs(30);
const HEALTH_POLL: Duration = Duration::from_millis(500);

pub struct StrataEngine {
    bridge: PathBuf,
    profile: String,
    port: u16,
    active_model: String,
    http: reqwest::Client,
}

impl StrataEngine {
    pub fn new(bridge: PathBuf, profile: impl Into<String>, port: u16, active_model: impl Into<String>, http: reqwest::Client) -> Self {
        Self { bridge, profile: profile.into(), port, active_model: active_model.into(), http }
    }

    fn command(&self) -> Command {
        // Los .cmd/.bat no se lanzan directos desde Rust en Windows: van por cmd /C.
        let is_batch = self
            .bridge
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat"));
        if is_batch {
            let mut command = Command::new("cmd");
            command.arg("/C").arg(&self.bridge);
            command
        } else {
            Command::new(&self.bridge)
        }
    }

    fn run_action_sync(&self, action: &str, params: Value) -> Result<Value, String> {
        let request = json!({ "schema_version": 1, "action": action, "profile": self.profile, "params": params });
        let mut child = self
            .command()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("no se pudo lanzar el puente de Strata ({}): {e}", self.bridge.display()))?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(request.to_string().as_bytes());
        }
        let output = child.wait_with_output().map_err(|e| format!("el puente de Strata falló: {e}"))?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let truncate = |s: &str| s.chars().take(300).collect::<String>();
        let envelope: Value = match serde_json::from_str(stdout.trim()) {
            Ok(value) => value,
            Err(_) => {
                let detail = if stderr.trim().is_empty() { truncate(stdout.trim()) } else { truncate(stderr.trim()) };
                return Err(format!("el puente de Strata no respondió JSON válido: {detail}"));
            }
        };
        let exit_code = envelope.get("exit_code").and_then(Value::as_i64);
        let failed = envelope.get("ok") == Some(&Value::Bool(false)) || exit_code.is_some_and(|code| code != 0);
        if failed {
            if let Some(message) = envelope.get("error").and_then(Value::as_str) {
                return Err(message.to_string());
            }
            return Err(format!("Strata rechazó '{action}' (exit_code {:?}): {}", exit_code, truncate(stderr.trim())));
        }
        Ok(envelope)
    }

    pub async fn run_action(&self, action: &str, params: Value) -> Result<Value, String> {
        let bridge = self.bridge.clone();
        let profile = self.profile.clone();
        let action = action.to_string();
        tauri::async_runtime::spawn_blocking(move || {
            let engine = StrataEngine { bridge, profile, port: 0, active_model: String::new(), http: reqwest::Client::new() };
            engine.run_action_sync(&action, params)
        })
        .await
        .map_err(|e| e.to_string())?
    }

    /// Primera clave `port` numérica del JSON, en profundidad.
    pub fn find_port(value: &Value) -> Option<u16> {
        match value {
            Value::Object(map) => {
                if let Some(port) = map.get("port").and_then(Value::as_u64).and_then(|n| u16::try_from(n).ok()) {
                    return Some(port);
                }
                map.values().find_map(Self::find_port)
            }
            Value::Array(items) => items.iter().find_map(Self::find_port),
            _ => None,
        }
    }

    /// Primera cadena con esa clave, en profundidad (`result` incluido).
    pub fn find_string(value: &Value, key: &str) -> Option<String> {
        match value {
            Value::Object(map) => {
                if let Some(found) = map.get(key).and_then(Value::as_str) {
                    return Some(found.to_string());
                }
                map.values().find_map(|v| Self::find_string(v, key))
            }
            Value::Array(items) => items.iter().find_map(|v| Self::find_string(v, key)),
            _ => None,
        }
    }

    pub fn indicates_running(value: &Value) -> bool {
        match value {
            Value::Object(map) => {
                for key in ["state", "status"] {
                    if let Some(state) = map.get(key).and_then(Value::as_str) {
                        if matches!(state.to_ascii_lowercase().as_str(), "running" | "ready" | "serving") {
                            return true;
                        }
                    }
                }
                if map.get("owner_id").is_some_and(|v| !v.is_null()) {
                    return true;
                }
                map.values().any(Self::indicates_running)
            }
            Value::Array(items) => items.iter().any(Self::indicates_running),
            _ => false,
        }
    }

    pub async fn profile_port(&self) -> Result<Option<u16>, String> {
        let inspected = self.run_action("profile.inspect", json!({})).await?;
        Ok(Self::find_port(&inspected))
    }

    pub async fn status_running(&self) -> bool {
        match self.run_action("runtime.status", json!({})).await {
            Ok(status) if Self::indicates_running(&status) => self.health_ok().await,
            _ => false,
        }
    }

    pub async fn start(&self) -> Result<(), String> {
        let plan = self.run_action("runtime.start.plan", json!({ "shutdown_timeout_s": 30 })).await?;
        // MANAGEMENT_PROTOCOL.md: plan.launch.profile_revision y plan.source_sha256.
        let revision = Self::find_string(&plan, "profile_revision").ok_or("runtime.start.plan no devolvió profile_revision")?;
        let sha = Self::find_string(&plan, "source_sha256").ok_or("runtime.start.plan no devolvió source_sha256")?;
        self.run_action(
            "runtime.start",
            json!({ "wait_s": 60, "shutdown_timeout_s": 30, "if_profile_revision": revision, "if_source_sha256": sha }),
        )
        .await?;
        let deadline = tokio::time::Instant::now() + HEALTH_WAIT;
        loop {
            if self.health_ok().await {
                return Ok(());
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(format!("Strata arrancó pero no responde en el puerto {} en {} s", self.port, HEALTH_WAIT.as_secs()));
            }
            tokio::time::sleep(HEALTH_POLL).await;
        }
    }

    pub async fn stop(&self) -> Result<(), String> {
        let plan = self.run_action("runtime.stop.plan", json!({})).await?;
        // MANAGEMENT_PROTOCOL.md: plan.owner_id y plan.instance_id (puede ser null).
        let owner = Self::find_string(&plan, "owner_id").ok_or("runtime.stop.plan no devolvió owner_id")?;
        let instance = Self::find_string(&plan, "instance_id");
        self.run_action("runtime.stop", json!({ "wait_s": 30, "if_owner_id": owner, "if_instance_id": instance })).await?;
        Ok(())
    }
}

impl EngineAdapter for StrataEngine {
    fn kind(&self) -> &'static str {
        "strata"
    }

    fn loaded_models(&self) -> BoxFuture<'_, Result<Vec<String>, String>> {
        Box::pin(async move {
            if self.status_running().await && !self.active_model.is_empty() {
                Ok(vec![self.active_model.clone()])
            } else {
                Ok(Vec::new())
            }
        })
    }

    fn unload_models<'a>(&'a self, names: &'a [String]) -> BoxFuture<'a, Result<Vec<String>, String>> {
        Box::pin(async move {
            self.stop().await?;
            Ok(names.to_vec())
        })
    }

    fn load_models<'a>(&'a self, _names: &'a [String]) -> BoxFuture<'a, Result<Vec<String>, String>> {
        Box::pin(async move {
            if !self.status_running().await {
                self.start().await?;
            }
            Ok(if self.active_model.is_empty() { Vec::new() } else { vec![self.active_model.clone()] })
        })
    }

    fn health_ok(&self) -> BoxFuture<'_, bool> {
        Box::pin(async move {
            matches!(
                tokio::time::timeout(
                    HEALTH_TIMEOUT,
                    self.http.get(format!("http://127.0.0.1:{}/v1/models", self.port)).send()
                )
                .await,
                Ok(Ok(response)) if response.status().is_success()
            )
        })
    }

    fn supports(&self) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            if !self.bridge.is_file() {
                return Err(format!("el puente de Strata no existe: {}", self.bridge.display()));
            }
            if self.profile.trim().is_empty() {
                return Err("falta el perfil de Strata en engines.strata.profile".into());
            }
            Ok(())
        })
    }

    fn stop_engine(&self) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move { self.stop().await })
    }
}

/// El perfil debe declarar el puerto de `ollama_url`; si difiere no se toca nada.
pub async fn validate_profile_port(engine: &StrataEngine, expected_port: u16) -> Result<(), String> {
    match engine.profile_port().await {
        Ok(Some(port)) if port == expected_port => Ok(()),
        Ok(Some(port)) => Err(format!(
            "El perfil de Strata escucha en el puerto {port}, pero Corral espera el {expected_port} de ollama_url; no se cambió de motor"
        )),
        Ok(None) => Err(format!(
            "El perfil de Strata no declara puerto; Corral espera el {expected_port} de ollama_url; no se cambió de motor"
        )),
        Err(error) => Err(format!("No se pudo leer el puerto del perfil de Strata: {error}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLAN: &str = r#"{"schema_version":1,"ok":true,"result":{"launch":{"profile_revision":"0123456789abcdef"},"source_sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}"#;
    const STARTED: &str = r#"{"schema_version":1,"ok":true,"result":{"owner_id":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","instance_id":"cccccccccccccccccccccccccccccccc"}}"#;
    const STATUS_RUNNING: &str = r#"{"schema_version":1,"ok":true,"result":{"owner_id":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","state":"running"}}"#;
    const STOP_PLAN: &str = r#"{"schema_version":1,"ok":true,"result":{"owner_id":"owner-1","instance_id":"inst-1"}}"#;
    const STOPPED: &str = r#"{"schema_version":1,"ok":true,"result":{"stopped":true}}"#;

    fn write_bridge(dir: &std::path::Path, log: &std::path::Path, profile_port: u16) -> PathBuf {
        let script = format!(
            r#"
import sys, json
raw = sys.stdin.read()
with open(r"{log}", "a", encoding="utf-8") as fh:
    fh.write(raw + "\n")
req = json.loads(raw)
action = req.get("action", "")
plan = {plan:?}
started = {started:?}
running = {running:?}
stop_plan = {stop_plan:?}
stopped = {stopped:?}
if action == "profile.inspect":
    print(json.dumps({{"schema_version": 1, "ok": True, "result": {{"serving": {{"port": {profile_port}}}}}}}))
elif action == "runtime.start.plan":
    print(plan)
elif action == "runtime.start":
    print(started)
elif action == "runtime.status":
    print(running)
elif action == "runtime.stop.plan":
    print(stop_plan)
elif action == "runtime.stop":
    print(stopped)
elif action == "test.fail":
    print(json.dumps({{"schema_version": 1, "ok": False, "error": "error del puente de prueba", "exit_code": 7}}))
elif action == "test.plain":
    print("esto no es json")
else:
    print(json.dumps({{"schema_version": 1, "ok": False, "error": "accion desconocida", "exit_code": 2}}))
"#,
            log = log.display(),
            plan = PLAN,
            started = STARTED,
            running = STATUS_RUNNING,
            stop_plan = STOP_PLAN,
            stopped = STOPPED,
        );
        let path = dir.join("bridge-falso.py");
        std::fs::write(&path, script).unwrap();
        path
    }

    fn bridge_command(py_script: &std::path::Path) -> PathBuf {
        // El puente de los tests es `py -3 <script>` imposible con un solo ejecutable:
        // se envuelve en un .cmd temporal que lo invoca sin argumentos extra.
        let cmd = py_script.with_extension("cmd");
        let content = format!("@echo off\r\npy -3 \"{}\" %*\r\n", py_script.display());
        std::fs::write(&cmd, content).unwrap();
        cmd
    }

    fn read_log(log: &std::path::Path) -> Vec<Value> {
        std::fs::read_to_string(log).unwrap_or_default().lines().filter(|l| !l.trim().is_empty()).map(|l| serde_json::from_str(l).unwrap()).collect()
    }

    async fn fake_models_server() -> (u16, tokio::task::JoinHandle<()>) {
        use axum::{routing::get, Json, Router};
        let router = Router::new().route("/v1/models", get(|| async { Json(json!({ "data": [] })) }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        (port, tokio::spawn(async move { axum::serve(listener, router).await.unwrap() }))
    }

    #[test]
    fn find_port_e_indica_running_recursivos() {
        let value = json!({ "a": [{ "b": { "port": 11434 } }] });
        assert_eq!(StrataEngine::find_port(&value), Some(11434));
        assert_eq!(StrataEngine::find_port(&json!({ "port": "11434" })), None);
        assert!(StrataEngine::indicates_running(&json!({ "result": { "status": "ready" } })));
        assert!(StrataEngine::indicates_running(&json!({ "result": { "owner_id": "x" } })));
        assert!(!StrataEngine::indicates_running(&json!({ "result": { "state": "stopped" } })));
        assert_eq!(StrataEngine::find_string(&json!({ "result": { "owner_id": null, "instance_id": "i1" } }), "owner_id"), None);
        assert_eq!(StrataEngine::find_string(&json!({ "result": { "owner_id": null, "instance_id": "i1" } }), "instance_id").as_deref(), Some("i1"));
    }

    #[tokio::test]
    async fn start_usa_las_precondiciones_del_plan_y_stop_owner_e_instancia() {
        let dir = std::env::temp_dir().join(format!("corral-strata-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis()));
        std::fs::create_dir_all(&dir).unwrap();
        let (port, server) = fake_models_server().await;
        let log = dir.join("requests.log");
        let bridge = bridge_command(&write_bridge(&dir, &log, port));
        let engine = StrataEngine::new(bridge.clone(), "four-gpu", port, "qwen3.5-mem:latest", reqwest::Client::new());
        engine.supports().await.unwrap();
        engine.start().await.unwrap();
        assert!(engine.health_ok().await);
        assert!(engine.status_running().await);
        assert_eq!(engine.loaded_models().await.unwrap(), vec!["qwen3.5-mem:latest"]);
        engine.stop().await.unwrap();
        let requests = read_log(&log);
        let actions: Vec<&str> = requests.iter().map(|r| r["action"].as_str().unwrap()).collect();
        assert_eq!(actions, vec!["runtime.start.plan", "runtime.start", "runtime.status", "runtime.status", "runtime.stop.plan", "runtime.stop"]);
        let start_params = &requests[1]["params"];
        assert_eq!(start_params["if_profile_revision"], "0123456789abcdef");
        assert_eq!(start_params["if_source_sha256"], "a".repeat(64));
        assert_eq!(start_params["wait_s"], 60);
        let stop_params = requests.last().unwrap()["params"].clone();
        assert_eq!(stop_params["if_owner_id"], "owner-1");
        assert_eq!(stop_params["if_instance_id"], "inst-1");
        assert!(requests.iter().all(|r| r["schema_version"] == 1 && r["profile"] == "four-gpu"));
        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn sobre_con_error_y_salida_no_json_son_err_con_motivo() {
        let dir = std::env::temp_dir().join(format!("corral-strata-err-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("requests.log");
        let bridge = bridge_command(&write_bridge(&dir, &log, 11434));
        let engine = StrataEngine::new(bridge, "four-gpu", 1, "m", reqwest::Client::new());
        assert_eq!(engine.run_action("test.fail", json!({})).await.unwrap_err(), "error del puente de prueba");
        let err = engine.run_action("test.plain", json!({})).await.unwrap_err();
        assert!(err.contains("no respondió JSON válido"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn puerto_de_perfil_distinto_se_rechaza() {
        let dir = std::env::temp_dir().join(format!("corral-strata-port-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("requests.log");
        let bridge = bridge_command(&write_bridge(&dir, &log, 9999));
        let engine = StrataEngine::new(bridge, "four-gpu", 11434, "m", reqwest::Client::new());
        assert_eq!(engine.profile_port().await.unwrap(), Some(9999));
        let err = validate_profile_port(&engine, 11434).await.unwrap_err();
        assert!(err.contains("9999") && err.contains("11434"), "{err}");
        validate_profile_port(&engine, 9999).await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn supports_sin_puente_ni_perfil_da_motivo() {
        let engine = StrataEngine::new(PathBuf::from("no-existe.cmd"), "", 11434, "m", reqwest::Client::new());
        assert!(engine.supports().await.unwrap_err().contains("puente"));
        let engine = StrataEngine::new(PathBuf::from("no-existe.cmd"), "four-gpu", 11434, "m", reqwest::Client::new());
        assert!(engine.supports().await.unwrap_err().contains("puente"));
    }
}
