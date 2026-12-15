use crate::collector::BlobCache;
use crate::config::Config;
use crate::control::{Launcher, OllamaLauncher};
use crate::gpu::{default_probe, GpuProbe};
use crate::ollama::OllamaClient;
use crate::procs::{ProcessSource, SysinfoSource};
use crate::snapshot::{OllamaState, PausedBy, Snapshot};
use std::path::PathBuf;
use std::sync::Mutex;
use std::collections::HashMap;
use crate::activity::GpuActivity;
use crate::gpu::GpuReading;
use crate::arbiter::Arbiter;
use crate::engines::{EngineAdapter, OllamaEngine};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

pub struct AppState {
    pub config_path: PathBuf,
    pub config: tokio::sync::RwLock<Config>,
    pub client: tokio::sync::RwLock<OllamaClient>,
    pub http: reqwest::Client,
    pub gpu: Box<dyn GpuProbe>,
    pub procs: Box<dyn ProcessSource>,
    pub launcher: Box<dyn Launcher>,
    pub lifecycle: tokio::sync::Mutex<()>,
    pub gpu_profile_apply: tokio::sync::Mutex<()>,
    pub paused_by: Mutex<Option<PausedBy>>,
    pub notices: Mutex<Vec<String>>,
    pub latest: Mutex<Option<Snapshot>>,
    pub activity: Mutex<HashMap<u64, GpuActivity>>,
    pub activity_state: Mutex<HashMap<u64, (GpuActivity, u32)>>,
    pub activity_gpu: Mutex<Option<Result<GpuReading, String>>>,
    pub blob_cache: tokio::sync::Mutex<BlobCache>,
    pub wake: tokio::sync::Notify,
    pub last_launch_env: Mutex<Vec<(String, Option<String>)>>,
    pub arbiter: tokio::sync::Mutex<Arbiter>,
    pub engine: tokio::sync::RwLock<Arc<dyn EngineAdapter>>,
    /// Cómputo ≥ 5 % en los PIDs del motor en la última lectura de actividad.
    pub engine_busy: AtomicBool,
    pub journal_path: PathBuf,
}

impl AppState {
    pub fn new(config_path: PathBuf, config: Config) -> Self {
        let journal_path = config_path
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .map(|dir| dir.join("journal.jsonl"))
            .unwrap_or_else(|| std::env::temp_dir().join("corral-journal.jsonl"));
        let http = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().expect("cliente HTTP de hooks");
        let engine: Arc<dyn EngineAdapter> = crate::engines::build_engine(
            config.engines.kind,
            &config,
            OllamaClient::new(&config.ollama_url),
            http.clone(),
        )
        .unwrap_or_else(|_| Arc::new(OllamaEngine::new(OllamaClient::new(&config.ollama_url), config.load_keep_alive.clone())));
        Self {
            config_path,
            arbiter: tokio::sync::Mutex::new(Arbiter::default()),
            engine: tokio::sync::RwLock::new(engine),
            engine_busy: AtomicBool::new(false),
            journal_path,
            client: tokio::sync::RwLock::new(OllamaClient::new(&config.ollama_url)),
            config: tokio::sync::RwLock::new(config),
            http,
            gpu: default_probe(),
            procs: Box::new(SysinfoSource::new()),
            launcher: Box::new(OllamaLauncher),
            lifecycle: tokio::sync::Mutex::new(()),
            gpu_profile_apply: tokio::sync::Mutex::new(()),
            paused_by: Mutex::new(None),
            notices: Mutex::new(Vec::new()),
            latest: Mutex::new(None),
            activity: Mutex::new(HashMap::new()),
            activity_state: Mutex::new(HashMap::new()),
            activity_gpu: Mutex::new(None),
            blob_cache: tokio::sync::Mutex::new(BlobCache::default()),
            wake: tokio::sync::Notify::new(),
            last_launch_env: Mutex::new(Vec::new()),
        }
    }

    pub fn latest_state(&self) -> Option<OllamaState> {
        self.latest.lock().unwrap().as_ref().map(|s| s.state)
    }
}
