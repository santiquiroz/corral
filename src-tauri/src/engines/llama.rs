//! Adaptador llama-server: un proceso hijo con `--alias <active_model>` en el
//! puerto de `ollama_url`, para que claude-mem no se reconfiguere nunca.

use super::EngineAdapter;
use crate::config::{GpuHierarchy, HierarchyMode};
use crate::gpu::inventory::{match_hierarchy, reconcile_hierarchy, MatchStatus, ResolvedGpu};
use futures_util::future::BoxFuture;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::Duration;

/// Espera de salud tras arrancar (constante del motor; el cambio de motor usa
/// `resume_timeout_secs` para su propio sondeo).
pub const HEALTH_WAIT: Duration = Duration::from_secs(30);
const HEALTH_POLL: Duration = Duration::from_millis(500);
const HEALTH_TIMEOUT: Duration = Duration::from_millis(500);
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub struct LlamaServerEngine {
    binary: PathBuf,
    model_path: PathBuf,
    split_mode: String,
    tensor_split: String,
    port: u16,
    alias: String,
    hierarchy: Option<GpuHierarchy>,
    child: Mutex<Option<Child>>,
    http: reqwest::Client,
}

impl LlamaServerEngine {
    pub fn new(
        binary: PathBuf,
        model_path: PathBuf,
        split_mode: impl Into<String>,
        tensor_split: impl Into<String>,
        port: u16,
        alias: impl Into<String>,
        http: reqwest::Client,
    ) -> Self {
        Self {
            binary,
            model_path,
            split_mode: split_mode.into(),
            tensor_split: tensor_split.into(),
            port,
            alias: alias.into(),
            hierarchy: None,
            child: Mutex::new(None),
            http,
        }
    }

    pub fn with_hierarchy(mut self, hierarchy: Option<GpuHierarchy>) -> Self {
        self.hierarchy = hierarchy;
        self
    }

    pub fn resolve_binary(configured: &str, ollama_install_dir: &Path) -> Option<PathBuf> {
        if !configured.trim().is_empty() {
            let path = PathBuf::from(configured);
            if path.exists() {
                return Some(path);
            }
        }
        let sibling = ollama_install_dir.join("lib").join("ollama").join("llama-server.exe");
        if sibling.exists() {
            return Some(sibling);
        }
        let path_var = std::env::var_os("PATH")?;
        std::env::split_paths(&path_var).map(|dir| dir.join("llama-server.exe")).find(|candidate| candidate.exists())
    }

    pub fn build_args(&self) -> Vec<String> {
        let mut args = vec![
            "--model".into(),
            self.model_path.display().to_string(),
            "--port".into(),
            self.port.to_string(),
            "--host".into(),
            "127.0.0.1".into(),
            "--alias".into(),
            self.alias.clone(),
            "--split-mode".into(),
            self.split_mode.clone(),
        ];
        if self.split_mode == "tensor" && !self.tensor_split.trim().is_empty() {
            args.push("--tensor-split".into());
            args.push(self.tensor_split.clone());
        }
        args
    }

    /// Índices HIP a dejar visibles, o `None` si no hay que definir la
    /// variable (ninguna marcada presente, o todas las ROCm presentes cubiertas).
    pub fn hip_visible_devices(resolved: &[ResolvedGpu], mode: HierarchyMode) -> Option<String> {
        let usable: Vec<&ResolvedGpu> = resolved.iter().filter(|gpu| gpu.rocm_usable).collect();
        let mut marked: Vec<u32> = resolved
            .iter()
            .filter(|gpu| {
                gpu.entry.enabled
                    && gpu.rocm_usable
                    && !matches!(gpu.status, MatchStatus::Absent | MatchStatus::Ambiguous | MatchStatus::New)
            })
            .filter_map(|gpu| gpu.hip_index)
            .collect();
        marked.sort_unstable();
        marked.dedup();
        if mode == HierarchyMode::FirstOnly {
            marked.truncate(1);
        }
        if marked.is_empty() {
            return None;
        }
        // Sin subconjunto que recortar, HIP_VISIBLE_DEVICES sobra.
        if marked.len() >= usable.len() {
            return None;
        }
        Some(marked.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(","))
    }

    fn alive(&self) -> bool {
        let mut guard = self.child.lock().unwrap();
        match guard.as_mut() {
            Some(child) => match child.try_wait() {
                Ok(Some(_)) => {
                    *guard = None;
                    false
                }
                Ok(None) => true,
                Err(_) => false,
            },
            None => false,
        }
    }

    fn hip_devices_for_launch(&self) -> Option<String> {
        let hierarchy = self.hierarchy.as_ref()?;
        let inventory = crate::gpu::inventory::probe::probe_inventory().ok()?;
        let (devices, _) = reconcile_hierarchy(&hierarchy.devices, &inventory, hierarchy.new_discrete);
        let resolved = match_hierarchy(&devices, &inventory);
        Self::hip_visible_devices(&resolved, hierarchy.mode)
    }

    pub fn start(&self) -> Result<(), String> {
        if self.alive() {
            return Ok(());
        }
        if self.binary.as_os_str().is_empty() || !self.binary.exists() {
            return Err(format!(
                "no se encontró llama-server ({}): configura engines.llama.binary_path o instálalo junto a Ollama",
                self.binary.display()
            ));
        }
        if self.model_path.as_os_str().is_empty() || !self.model_path.is_file() {
            return Err(format!("el modelo GGUF no existe: {}", self.model_path.display()));
        }
        let mut command = Command::new(&self.binary);
        command
            .args(self.build_args())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Some(devices) = self.hip_devices_for_launch() {
            command.env("HIP_VISIBLE_DEVICES", devices);
            command.env_remove("OLLAMA_SCHED_SPREAD");
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let child = command.spawn().map_err(|e| format!("no se pudo arrancar llama-server: {e}"))?;
        *self.child.lock().unwrap() = Some(child);
        Ok(())
    }

    pub fn stop(&self) {
        if let Some(mut child) = self.child.lock().unwrap().take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    async fn wait_healthy(&self) -> bool {
        let deadline = tokio::time::Instant::now() + HEALTH_WAIT;
        loop {
            if self.health_ok().await {
                return true;
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(HEALTH_POLL).await;
        }
    }
}

impl EngineAdapter for LlamaServerEngine {
    fn kind(&self) -> &'static str {
        "llama"
    }

    fn loaded_models(&self) -> BoxFuture<'_, Result<Vec<String>, String>> {
        Box::pin(async move {
            if self.alive() && !self.alias.is_empty() {
                Ok(vec![self.alias.clone()])
            } else {
                Ok(Vec::new())
            }
        })
    }

    fn unload_models<'a>(&'a self, names: &'a [String]) -> BoxFuture<'a, Result<Vec<String>, String>> {
        Box::pin(async move {
            self.stop();
            Ok(names.to_vec())
        })
    }

    fn load_models<'a>(&'a self, names: &'a [String]) -> BoxFuture<'a, Result<Vec<String>, String>> {
        Box::pin(async move {
            let _ = names; // el proceso sirve siempre el modelo configurado, bajo el alias
            self.start()?;
            if self.wait_healthy().await {
                Ok(if self.alias.is_empty() { Vec::new() } else { vec![self.alias.clone()] })
            } else {
                Err(format!("llama-server no respondió en el puerto {} en {} s", self.port, HEALTH_WAIT.as_secs()))
            }
        })
    }

    fn health_ok(&self) -> BoxFuture<'_, bool> {
        Box::pin(async move {
            self.alive()
                && matches!(
                    tokio::time::timeout(HEALTH_TIMEOUT, self.http.get(format!("http://127.0.0.1:{}/health", self.port)).send()).await,
                    Ok(Ok(response)) if response.status().is_success()
                )
        })
    }

    fn supports(&self) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            if !matches!(self.split_mode.as_str(), "layer" | "row" | "tensor") {
                return Err(format!("split_mode inválido '{}': usa layer, row o tensor", self.split_mode));
            }
            if self.binary.as_os_str().is_empty() || !self.binary.exists() {
                return Err("llama-server no encontrado: configura engines.llama.binary_path o instálalo junto a Ollama".into());
            }
            if self.model_path.as_os_str().is_empty() {
                return Err("falta el modelo GGUF en engines.llama.model_path".into());
            }
            if !self.model_path.is_file() {
                return Err(format!("el modelo GGUF no existe: {}", self.model_path.display()));
            }
            Ok(())
        })
    }

    fn stop_engine(&self) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            self.stop();
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::inventory::{GpuEntry, GpuKind, MatchStatus};

    fn engine(split: &str, tensor: &str) -> LlamaServerEngine {
        LlamaServerEngine::new(
            PathBuf::from("llama-server.exe"),
            PathBuf::from("modelo.gguf"),
            split,
            tensor,
            11434,
            "qwen3.5-mem:latest",
            reqwest::Client::new(),
        )
    }

    fn resolved(hip: Option<u32>, enabled: bool, usable: bool, status: MatchStatus) -> ResolvedGpu {
        ResolvedGpu {
            entry: GpuEntry { hwid: "1002:747e:2427148c".into(), pci: Some("0000:03:00.0".into()), name: "GPU".into(), kind: GpuKind::Discrete, enabled },
            status,
            hip_index: hip,
            vulkan_index: None,
            rocm_usable: usable,
            real_memory_mb: None,
        }
    }

    #[test]
    fn build_args_layer_sin_tensor_split() {
        let args = engine("layer", "3,1").build_args();
        assert!(!args.contains(&"--tensor-split".to_string()));
        assert_eq!(
            args,
            vec!["--model", "modelo.gguf", "--port", "11434", "--host", "127.0.0.1", "--alias", "qwen3.5-mem:latest", "--split-mode", "layer"]
        );
    }

    #[test]
    fn build_args_tensor_con_ratios_y_alias() {
        let mut e = engine("tensor", "3,1");
        e.port = 8080;
        let args = e.build_args();
        let pos = args.iter().position(|a| a == "--tensor-split").unwrap();
        assert_eq!(args[pos + 1], "3,1");
        assert!(args.windows(2).any(|w| w == ["--alias", "qwen3.5-mem:latest"]));
        assert!(args.windows(2).any(|w| w == ["--port", "8080"]));
    }

    #[test]
    fn hip_visible_devices_casos() {
        let one = vec![resolved(Some(0), true, true, MatchStatus::Matched)];
        assert_eq!(LlamaServerEngine::hip_visible_devices(&one, HierarchyMode::Allowed), None, "todas cubiertas");
        let two = vec![
            resolved(Some(0), true, true, MatchStatus::Matched),
            resolved(Some(1), true, true, MatchStatus::Matched),
            resolved(Some(2), false, true, MatchStatus::Matched),
        ];
        assert_eq!(LlamaServerEngine::hip_visible_devices(&two, HierarchyMode::Allowed).as_deref(), Some("0,1"));
        assert_eq!(LlamaServerEngine::hip_visible_devices(&two, HierarchyMode::FirstOnly).as_deref(), Some("0"));
        let none_marked = vec![resolved(Some(0), false, true, MatchStatus::Matched)];
        assert_eq!(LlamaServerEngine::hip_visible_devices(&none_marked, HierarchyMode::Allowed), None);
        let ambiguous = vec![
            resolved(Some(0), true, true, MatchStatus::Matched),
            resolved(None, true, true, MatchStatus::Ambiguous),
            resolved(Some(2), true, true, MatchStatus::Matched),
        ];
        assert_eq!(LlamaServerEngine::hip_visible_devices(&ambiguous, HierarchyMode::Allowed).as_deref(), Some("0,2"));
    }

    #[test]
    fn resolve_binary_precedencia() {
        let dir = std::env::temp_dir().join(format!("corral-llama-resolve-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sibling_dir = dir.join("lib").join("ollama");
        std::fs::create_dir_all(&sibling_dir).unwrap();
        let sibling = sibling_dir.join("llama-server.exe");
        std::fs::write(&sibling, b"").unwrap();
        let configured = dir.join("custom.exe");
        std::fs::write(&configured, b"").unwrap();
        assert_eq!(LlamaServerEngine::resolve_binary(configured.to_str().unwrap(), &dir), Some(configured.clone()));
        assert_eq!(LlamaServerEngine::resolve_binary("", &dir), Some(sibling));
        assert_eq!(
            LlamaServerEngine::resolve_binary(dir.join("no-existe.exe").to_str().unwrap(), &dir),
            Some(dir.join("lib").join("ollama").join("llama-server.exe"))
        );
        let empty = dir.join("vacio");
        std::fs::create_dir_all(&empty).unwrap();
        // Sin configurada válida ni hermana: solo PATH (vacío en este proceso de test salvo rutas reales).
        let found = LlamaServerEngine::resolve_binary("", &empty);
        assert!(found.is_none() || found.unwrap().ends_with("llama-server.exe"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn supports_da_motivos_concretos() {
        let dir = std::env::temp_dir().join(format!("corral-llama-supports-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("llama-server.exe");
        std::fs::write(&bin, b"").unwrap();
        let model = dir.join("m.gguf");
        std::fs::write(&model, b"").unwrap();
        let ok = LlamaServerEngine::new(bin.clone(), model.clone(), "layer", "", 11434, "a", reqwest::Client::new());
        ok.supports().await.unwrap();
        let bad_split = LlamaServerEngine::new(bin.clone(), model.clone(), "diagonal", "", 11434, "a", reqwest::Client::new());
        assert!(bad_split.supports().await.unwrap_err().contains("split_mode inválido"));
        let no_model = LlamaServerEngine::new(bin, dir.join("no.gguf"), "layer", "", 11434, "a", reqwest::Client::new());
        assert!(no_model.supports().await.unwrap_err().contains("GGUF"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
