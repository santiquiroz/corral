use crate::gpu::inventory::{normalize_pci, GpuEntry, GpuIdentity, GpuKind, NewGpuPolicy};
use crate::ollama_gpus::OllamaGpu;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum GpuProfile {
    #[default]
    Auto,
    Spread,
    Single { library: String, filter_id: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HierarchyMode {
    Allowed,
    FirstOnly,
    Spread,
}

impl Default for HierarchyMode {
    fn default() -> Self {
        Self::Allowed
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuHierarchy {
    #[serde(default)]
    pub mode: HierarchyMode,
    #[serde(default)]
    pub new_discrete: NewGpuPolicy,
    #[serde(default)]
    pub enforce_on_start: bool,
    #[serde(default)]
    pub devices: Vec<GpuEntry>,
}

impl Default for GpuHierarchy {
    fn default() -> Self {
        Self {
            mode: HierarchyMode::Allowed,
            new_discrete: NewGpuPolicy::Enabled,
            enforce_on_start: false,
            devices: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Hook {
    pub name: String,
    pub url: String,
    pub body: String,
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct YieldConfig {
    pub enabled: bool,
    pub action: YieldAction,
    pub confirm_polls: u32,
    pub clear_holdoff_secs: u64,
    pub drain_timeout_secs: u64,
    pub claude_mem: YieldClaudeMemConfig,
}

impl Default for YieldConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            action: YieldAction::Unload,
            confirm_polls: 2,
            clear_holdoff_secs: 30,
            drain_timeout_secs: 10,
            claude_mem: YieldClaudeMemConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum YieldAction {
    #[default]
    Unload,
    Pause,
    #[serde(rename = "unload_then_pause")]
    UnloadThenPause,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct YieldClaudeMemConfig {
    pub guard_fallback: bool,
}

impl Default for YieldClaudeMemConfig {
    fn default() -> Self {
        Self { guard_fallback: true }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EngineKind {
    #[default]
    Ollama,
    Llama,
    Strata,
}

impl EngineKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Ollama => "ollama",
            Self::Llama => "llama",
            Self::Strata => "strata",
        }
    }
}

fn default_split_mode() -> String {
    "layer".into()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LlamaConfig {
    pub binary_path: String,
    pub model_path: String,
    #[serde(default = "default_split_mode")]
    pub split_mode: String,
    pub tensor_split: String,
}

impl Default for LlamaConfig {
    fn default() -> Self {
        Self { binary_path: String::new(), model_path: String::new(), split_mode: default_split_mode(), tensor_split: String::new() }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct StrataConfig {
    pub bridge: String,
    pub profile: String,
}

/// `[engines]`. `active_model` vacío = sin filtro: la recarga usa la lista
/// exacta que el motor tenía cargada al ceder (spec §15.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EnginesConfig {
    #[serde(default, rename = "active", alias = "kind")]
    pub kind: EngineKind,
    pub active_model: String,
    pub llama: LlamaConfig,
    pub strata: StrataConfig,
}

impl Default for EnginesConfig {
    fn default() -> Self {
        Self { kind: EngineKind::Ollama, active_model: String::new(), llama: LlamaConfig::default(), strata: StrataConfig::default() }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub ollama_url: String,
    pub ollama_install_dir: PathBuf,
    pub poll_panel_secs: u64,
    pub poll_tray_secs: u64,
    pub spill_floor_mb: u64,
    pub resume_timeout_secs: u64,
    pub load_keep_alive: String,
    #[serde(default, skip_serializing)]
    pub gpu_profile: GpuProfile,
    #[serde(default, skip_serializing)]
    pub igpu_enabled: bool,
    #[serde(default)]
    pub gpu_hierarchy: Option<GpuHierarchy>,
    pub hooks: Vec<Hook>,
    pub r#yield: YieldConfig,
    pub engines: EnginesConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            ollama_url: normalize_ollama_host(std::env::var("OLLAMA_HOST").ok().as_deref()),
            ollama_install_dir: default_install_dir(),
            poll_panel_secs: 2,
            poll_tray_secs: 10,
            spill_floor_mb: 64,
            resume_timeout_secs: 30,
            load_keep_alive: "30m".into(),
            gpu_profile: GpuProfile::Auto,
            igpu_enabled: false,
            gpu_hierarchy: None,
            hooks: vec![claude_mem_hook()],
            r#yield: YieldConfig::default(),
            engines: EnginesConfig::default(),
        }
    }
}

pub fn claude_mem_hook() -> Hook {
    Hook {
        name: "claude-mem".into(),
        url: "http://127.0.0.1:37777/api/processing".into(),
        body: r#"{"isProcessing":false}"#.into(),
        enabled: true,
        event: None,
    }
}

pub fn normalize_ollama_host(raw: Option<&str>) -> String {
    let raw = raw.map(str::trim).filter(|s| !s.is_empty()).unwrap_or("127.0.0.1:11434");
    let (scheme, rest) = split_scheme(raw);
    let rest = rest.trim_end_matches('/');
    // 0.0.0.0 es una dirección de escucha, no un destino
    let rest = rest.strip_prefix("0.0.0.0").map(|tail| format!("127.0.0.1{tail}")).unwrap_or_else(|| rest.to_string());
    let rest = if rest.starts_with(':') { format!("127.0.0.1{rest}") } else { rest };
    let with_port = if has_port(&rest) { rest } else { format!("{rest}:{}", default_port(scheme)) };
    format!("{scheme}://{with_port}")
}

fn split_scheme(raw: &str) -> (&str, &str) {
    match raw.split_once("://") {
        Some((scheme, rest)) => (scheme, rest),
        None => ("http", raw),
    }
}

fn has_port(host: &str) -> bool {
    host.rsplit_once(':').is_some_and(|(_, port)| !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()))
}

fn default_port(scheme: &str) -> u16 {
    if scheme == "https" { 443 } else { 11434 }
}

pub fn default_install_dir() -> PathBuf {
    match std::env::var_os("LOCALAPPDATA") {
        Some(local) => PathBuf::from(local).join("Programs").join("Ollama"),
        None => PathBuf::from("/usr/local/lib/ollama"),
    }
}

pub fn config_path() -> PathBuf {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("corral").join("config.toml")
}

pub fn load_or_create(path: &Path) -> Result<Config, String> {
    if !path.exists() {
        let config = Config::default();
        save(path, &config)?;
        return Ok(config);
    }
    let text = std::fs::read_to_string(path).map_err(|e| format!("no se pudo leer {}: {e}", path.display()))?;
    let config = toml::from_str(&text).map_err(|e| format!("config inválida en {}: {e}", path.display()))?;
    validate(config)
}

pub fn migrate_if_needed(
    config: &mut Config,
    inventory: &[GpuIdentity],
    ollama: &[OllamaGpu],
) -> Option<String> {
    if config.gpu_hierarchy.is_some() || inventory.is_empty() {
        return None;
    }
    let (hierarchy, warning) = migrate_profile(&config.gpu_profile, config.igpu_enabled, inventory, ollama);
    config.gpu_hierarchy = Some(hierarchy);
    warning
}

pub fn save(path: &Path, config: &Config) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("no se pudo crear {}: {e}", dir.display()))?;
    }
    let text = toml::to_string_pretty(config).map_err(|e| e.to_string())?;
    std::fs::write(path, text).map_err(|e| format!("no se pudo escribir {}: {e}", path.display()))
}

fn devices_from_inventory(inventory: &[GpuIdentity], igpu_enabled: bool) -> Vec<GpuEntry> {
    let mut discrete: Vec<&GpuIdentity> = inventory.iter().filter(|gpu| gpu.kind == GpuKind::Discrete).collect();
    discrete.sort_by(|a, b| b.real_memory_mb.cmp(&a.real_memory_mb));
    let integrated = inventory.iter().filter(|gpu| gpu.kind == GpuKind::Integrated);
    discrete
        .into_iter()
        .chain(integrated)
        .map(|gpu| GpuEntry {
            hwid: gpu.key.hwid.clone(),
            pci: gpu.key.pci.clone(),
            name: gpu.name.clone(),
            kind: gpu.kind,
            enabled: match gpu.kind {
                GpuKind::Discrete => true,
                GpuKind::Integrated => igpu_enabled,
            },
        })
        .collect()
}

fn cross_single(
    inventory: &[GpuIdentity],
    ollama: &[OllamaGpu],
    library: &str,
    filter_id: &str,
) -> Option<usize> {
    let observed = ollama.iter().find(|gpu| gpu.library == library && gpu.filter_id == filter_id)?;
    match library {
        "ROCm" => {
            let pci = observed.pci_id.as_deref().and_then(normalize_pci)?;
            inventory.iter().position(|gpu| gpu.key.pci.as_ref() == Some(&pci))
        }
        "Vulkan" => inventory.iter().position(|gpu| gpu.name == observed.description),
        _ => None,
    }
}

pub fn migrate_profile(
    profile: &GpuProfile,
    igpu_enabled: bool,
    inventory: &[GpuIdentity],
    ollama: &[OllamaGpu],
) -> (GpuHierarchy, Option<String>) {
    let mut devices = devices_from_inventory(inventory, igpu_enabled);
    let (mode, warning) = match profile {
        GpuProfile::Auto => (HierarchyMode::Allowed, None),
        GpuProfile::Spread => (HierarchyMode::Spread, None),
        GpuProfile::Single { library, filter_id } => {
            match cross_single(inventory, ollama, library, filter_id) {
                Some(index) => {
                    let target = inventory[index].key.clone();
                    if let Some(pos) = devices.iter().position(|device| device.hwid == target.hwid && device.pci == target.pci) {
                        let chosen = devices.remove(pos);
                        for device in &mut devices {
                            device.enabled = false;
                        }
                        let mut chosen = chosen;
                        chosen.enabled = true;
                        devices.insert(0, chosen);
                    }
                    (HierarchyMode::FirstOnly, None)
                }
                None => (
                    HierarchyMode::Allowed,
                    Some("No se pudo cruzar la GPU del perfil Single con el inventario; se usa el modo permitidas.".into()),
                ),
            }
        }
    };
    (
        GpuHierarchy {
            mode,
            new_discrete: NewGpuPolicy::Enabled,
            enforce_on_start: false,
            devices,
        },
        warning,
    )
}

pub fn validate(config: Config) -> Result<Config, String> {
    if let GpuProfile::Single { library, filter_id } = &config.gpu_profile {
        crate::ollama_gpus::validate_single_profile(library, filter_id)?;
    }
    if let Some(hierarchy) = &config.gpu_hierarchy {
        let mut seen = std::collections::HashSet::new();
        for device in &hierarchy.devices {
            let key = (device.hwid.clone(), device.pci.clone());
            if !seen.insert(key) {
                return Err("Hay GPUs duplicadas en la jerarquía (mismo hwid y pci)".into());
            }
        }
    }
    if !matches!(config.load_keep_alive.as_str(), "30m" | "1h" | "-1") {
        return Err("load_keep_alive debe ser 30m, 1h o -1".into());
    }
    if config.poll_panel_secs == 0 || config.poll_tray_secs == 0 {
        return Err("las cadencias deben ser de al menos 1 segundo".into());
    }
    if config.resume_timeout_secs == 0 {
        return Err("el tope de reanudación debe ser de al menos 1 segundo".into());
    }
    Ok(Config { ollama_url: normalize_ollama_host(Some(&config.ollama_url)), ..config })
}

pub fn validate_gpu_config_change(current: &Config, next: &Config) -> Result<(), String> {
    if current.gpu_hierarchy != next.gpu_hierarchy {
        return Err("La jerarquía de GPUs requiere Aplicar y reiniciar Ollama".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn yield_defaults_and_nested_guard_roundtrip() {
        let config: Config = toml::from_str("").unwrap();
        assert!(!config.r#yield.enabled);
        assert_eq!(config.r#yield.action, YieldAction::Unload);
        assert_eq!(config.r#yield.confirm_polls, 2);
        assert_eq!(config.r#yield.clear_holdoff_secs, 30);
        assert_eq!(config.r#yield.drain_timeout_secs, 10);
        assert!(config.r#yield.claude_mem.guard_fallback);
        let encoded = toml::to_string(&config).unwrap();
        assert!(encoded.contains("[yield.claude_mem]"));
        assert_eq!(toml::from_str::<Config>(&encoded).unwrap().r#yield, config.r#yield);
        let partial: Config = toml::from_str("[yield]\naction = 'unload_then_pause'\n[yield.claude_mem]\nguard_fallback = false").unwrap();
        assert_eq!(partial.r#yield.action, YieldAction::UnloadThenPause);
        assert_eq!(partial.r#yield.confirm_polls, 2);
        assert!(!partial.r#yield.claude_mem.guard_fallback);
    }
    #[test]
    fn engines_active_model_defaults_empty_and_roundtrips() {
        let legacy: Config = toml::from_str("spill_floor_mb = 10\n[yield]\nenabled = true").unwrap();
        assert_eq!(legacy.engines.active_model, "");
        assert_eq!(legacy.engines.kind, EngineKind::Ollama);
        assert_eq!(legacy.engines.llama.split_mode, "layer");
        assert!(legacy.r#yield.enabled);
        let config = Config { engines: EnginesConfig { active_model: "qwen3.5-mem:latest".into(), ..EnginesConfig::default() }, ..Config::default() };
        let text = toml::to_string_pretty(&config).unwrap();
        assert!(text.contains("[engines]"));
        assert_eq!(toml::from_str::<Config>(&text).unwrap(), config);
        let partial: Config = toml::from_str("[engines]\nactive_model = 'x'").unwrap();
        assert_eq!(partial.engines.active_model, "x");
        assert_eq!(partial.r#yield, YieldConfig::default());
    }

    #[test]
    fn engines_full_roundtrip_and_legacy_without_section() {
        let legacy: Config = toml::from_str("spill_floor_mb = 10").unwrap();
        assert_eq!(legacy.engines, EnginesConfig::default());
        let text = "[engines]\nactive = 'strata'\nactive_model = 'qwen3.5-mem:latest'\n[engines.llama]\nbinary_path = 'C:\\\\llama-server.exe'\nmodel_path = 'C:\\\\modelo.gguf'\nsplit_mode = 'tensor'\ntensor_split = '3,1'\n[engines.strata]\nbridge = 'C:\\\\strata.cmd'\nprofile = 'four-gpu'\n";
        let config: Config = toml::from_str(text).unwrap();
        assert_eq!(config.engines.kind, EngineKind::Strata);
        assert_eq!(config.engines.kind.as_str(), "strata");
        assert_eq!(config.engines.llama.tensor_split, "3,1");
        assert_eq!(config.engines.strata.profile, "four-gpu");
        let encoded = toml::to_string_pretty(&config).unwrap();
        assert!(encoded.contains("active = \"strata\""), "{encoded}");
        assert!(encoded.contains("[engines.llama]") && encoded.contains("[engines.strata]"));
        assert_eq!(toml::from_str::<Config>(&encoded).unwrap().engines, config.engines);
        let aliased: Config = toml::from_str("[engines]\nkind = 'llama'").unwrap();
        assert_eq!(aliased.engines.kind, EngineKind::Llama);
        assert_eq!(aliased.engines.llama.split_mode, "layer");
    }

    use crate::gpu::inventory::GpuKey;

    const RX_HWID: &str = "1002:747e:2427148c";
    const IGPU_HWID: &str = "1002:164e:88771043";

    fn identity(hwid: &str, pci: &str, name: &str, kind: GpuKind, memory: u64, hip: Option<u32>) -> GpuIdentity {
        GpuIdentity {
            key: GpuKey { hwid: hwid.into(), pci: Some(pci.into()) },
            name: name.into(),
            kind,
            luid: memory,
            hip_index: hip,
            vulkan_index: Some(0),
            real_memory_mb: Some(memory),
            rocm_usable: hip.is_some(),
        }
    }

    fn inventory() -> Vec<GpuIdentity> {
        vec![
            identity(RX_HWID, "0000:03:00.0", "AMD Radeon RX 7800 XT", GpuKind::Discrete, 16368, Some(0)),
            identity(IGPU_HWID, "0000:0f:00.0", "AMD Radeon(TM) Graphics", GpuKind::Integrated, 16384, Some(1)),
        ]
    }

    #[test]
    fn host_forms_resolve_to_connectable_urls() {
        let cases = [
            (None, "http://127.0.0.1:11434"),
            (Some(""), "http://127.0.0.1:11434"),
            (Some("0.0.0.0"), "http://127.0.0.1:11434"),
            (Some("0.0.0.0:11500"), "http://127.0.0.1:11500"),
            (Some(":11434"), "http://127.0.0.1:11434"),
            (Some("192.168.1.5"), "http://192.168.1.5:11434"),
            (Some("http://localhost:8080/"), "http://localhost:8080"),
            (Some("https://ollama.example.com"), "https://ollama.example.com:443"),
            (Some("[::1]"), "http://[::1]:11434"),
        ];
        for (raw, expected) in cases {
            assert_eq!(normalize_ollama_host(raw), expected, "entrada {raw:?}");
        }
    }

    #[test]
    fn defaults_include_claude_mem_hook() {
        let config = Config::default();
        assert_eq!(config.poll_panel_secs, 2);
        assert_eq!(config.poll_tray_secs, 10);
        assert_eq!(config.spill_floor_mb, 64);
        assert_eq!(config.resume_timeout_secs, 30);
        assert_eq!(config.hooks, vec![claude_mem_hook()]);
        assert_eq!(claude_mem_hook().url, "http://127.0.0.1:37777/api/processing");
        assert_eq!(claude_mem_hook().body, r#"{"isProcessing":false}"#);
        assert!(config.gpu_hierarchy.is_none());
    }

    #[test]
    fn creates_file_on_first_load_and_round_trips() {
        let dir = std::env::temp_dir().join(format!("corral-cfg-{}", std::process::id()));
        let path = dir.join("config.toml");
        let _ = std::fs::remove_dir_all(&dir);
        let created = load_or_create(&path).unwrap();
        assert!(path.exists());
        let changed = Config { spill_floor_mb: 128, ..created };
        save(&path, &changed).unwrap();
        assert_eq!(load_or_create(&path).unwrap(), changed);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("gpu_profile"), "gpu_profile ya no se escribe");
        assert!(!text.contains("igpu_enabled"), "igpu_enabled ya no se escribe");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn serialization_preserves_hierarchy_and_omits_nondefault_legacy_gpu_fields() {
        let (mut hierarchy, _) = migrate_profile(&GpuProfile::Spread, true, &inventory(), &[]);
        hierarchy.new_discrete = NewGpuPolicy::Disabled;
        hierarchy.enforce_on_start = true;
        let config = Config {
            gpu_profile: GpuProfile::Single { library: "ROCm".into(), filter_id: "1".into() },
            igpu_enabled: true,
            gpu_hierarchy: Some(hierarchy.clone()),
            ..Config::default()
        };

        let text = toml::to_string_pretty(&config).unwrap();
        let serialized: toml::Value = toml::from_str(&text).unwrap();
        let restored: Config = toml::from_str(&text).unwrap();

        assert!(serialized.get("gpu_profile").is_none());
        assert!(serialized.get("igpu_enabled").is_none());
        assert_eq!(restored.gpu_hierarchy, Some(hierarchy));
        assert_eq!(restored.gpu_profile, GpuProfile::Auto);
        assert!(!restored.igpu_enabled);
    }

    #[test]
    fn missing_fields_take_defaults_and_garbage_is_an_error() {
        let partial: Config = toml::from_str("spill_floor_mb = 10").unwrap();
        assert_eq!(partial.spill_floor_mb, 10);
        assert_eq!(partial.poll_tray_secs, 10);
        assert!(toml::from_str::<Config>("spill_floor_mb = \"mucho\"").is_err());
    }

    #[test]
    fn validate_rejects_zero_cadences_and_normalizes_url() {
        assert!(validate(Config { poll_panel_secs: 0, ..Config::default() }).is_err());
        assert!(validate(Config { resume_timeout_secs: 0, ..Config::default() }).is_err());
        let fixed = validate(Config { ollama_url: "0.0.0.0".into(), ..Config::default() }).unwrap();
        assert_eq!(fixed.ollama_url, "http://127.0.0.1:11434");
    }

    #[test]
    fn load_rejects_a_config_file_with_zero_panel_cadence() {
        let dir = std::env::temp_dir().join(format!("corral-invalid-cfg-{}", std::process::id()));
        let path = dir.join("config.toml");
        save(&path, &Config { poll_panel_secs: 0, ..Config::default() }).unwrap();
        let result = load_or_create(&path);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(result.unwrap_err(), "las cadencias deben ser de al menos 1 segundo");
    }

    #[test]
    fn valor_predeterminado_de_load_keep_alive_es_30m() {
        assert_eq!(Config::default().load_keep_alive, "30m");
    }

    #[test]
    fn configuracion_legacy_sin_load_keep_alive_usa_30m() {
        let partial: Config = toml::from_str("spill_floor_mb = 10").unwrap();
        assert_eq!(partial.load_keep_alive, "30m");
    }

    #[test]
    fn validate_acepta_valores_validos_de_load_keep_alive() {
        for value in ["30m", "1h", "-1"] {
            assert!(
                validate(Config { load_keep_alive: value.into(), ..Config::default() }).is_ok(),
                "valor {value:?}"
            );
        }
    }

    #[test]
    fn validate_rechaza_valores_invalidos_de_load_keep_alive() {
        for value in ["", "0", "15m", "arbitrario"] {
            let error = validate(Config { load_keep_alive: value.into(), ..Config::default() }).unwrap_err();
            assert!(error.contains("load_keep_alive"), "valor {value:?}: {error}");
        }
    }

    #[test]
    fn migrate_auto_with_igpu_true() {
        let (hierarchy, warning) = migrate_profile(&GpuProfile::Auto, true, &inventory(), &[]);
        assert!(warning.is_none());
        assert_eq!(hierarchy.mode, HierarchyMode::Allowed);
        assert_eq!(hierarchy.devices.len(), 2);
        assert!(hierarchy.devices[0].enabled && hierarchy.devices[0].kind == GpuKind::Discrete);
        assert!(hierarchy.devices[1].enabled && hierarchy.devices[1].kind == GpuKind::Integrated);
    }

    #[test]
    fn migrate_auto_with_igpu_false() {
        let (hierarchy, _) = migrate_profile(&GpuProfile::Auto, false, &inventory(), &[]);
        assert!(!hierarchy.devices[1].enabled);
    }

    #[test]
    fn migrate_spread() {
        let (hierarchy, _) = migrate_profile(&GpuProfile::Spread, false, &inventory(), &[]);
        assert_eq!(hierarchy.mode, HierarchyMode::Spread);
        assert!(hierarchy.devices[0].enabled);
        assert!(!hierarchy.devices[1].enabled);
    }

    #[test]
    fn migrate_single_rocm_by_pci() {
        let ollama = vec![OllamaGpu {
            id: "0".into(),
            filter_id: "0".into(),
            library: "ROCm".into(),
            description: "AMD Radeon RX 7800 XT".into(),
            kind: "discrete".into(),
            total_mb: Some(16384),
            dropped: false,
            pci_id: Some("0000:03:00.0".into()),
        }];
        let (hierarchy, warning) = migrate_profile(
            &GpuProfile::Single { library: "ROCm".into(), filter_id: "0".into() },
            false,
            &inventory(),
            &ollama,
        );
        assert!(warning.is_none());
        assert_eq!(hierarchy.mode, HierarchyMode::FirstOnly);
        assert_eq!(hierarchy.devices[0].hwid, RX_HWID);
        assert!(hierarchy.devices[0].enabled);
        assert!(hierarchy.devices.iter().skip(1).all(|device| !device.enabled));
    }

    #[test]
    fn migrate_single_vulkan_by_description() {
        let ollama = vec![OllamaGpu {
            id: "0".into(),
            filter_id: "0".into(),
            library: "Vulkan".into(),
            description: "AMD Radeon(TM) Graphics".into(),
            kind: "integrated".into(),
            total_mb: None,
            dropped: false,
            pci_id: None,
        }];
        let (hierarchy, warning) = migrate_profile(
            &GpuProfile::Single { library: "Vulkan".into(), filter_id: "0".into() },
            true,
            &inventory(),
            &ollama,
        );
        assert!(warning.is_none());
        assert_eq!(hierarchy.mode, HierarchyMode::FirstOnly);
        assert_eq!(hierarchy.devices[0].hwid, IGPU_HWID);
        assert!(hierarchy.devices[0].enabled);
    }

    #[test]
    fn migrate_single_without_cross_falls_back_to_allowed() {
        let (hierarchy, warning) = migrate_profile(
            &GpuProfile::Single { library: "ROCm".into(), filter_id: "9".into() },
            false,
            &inventory(),
            &[],
        );
        assert_eq!(hierarchy.mode, HierarchyMode::Allowed);
        assert!(warning.unwrap().contains("cruzar"));
    }

    #[test]
    fn validate_rejects_duplicate_hwid_pci() {
        let hierarchy = GpuHierarchy {
            devices: vec![
                GpuEntry {
                    hwid: RX_HWID.into(),
                    pci: Some("0000:03:00.0".into()),
                    name: "a".into(),
                    kind: GpuKind::Discrete,
                    enabled: true,
                },
                GpuEntry {
                    hwid: RX_HWID.into(),
                    pci: Some("0000:03:00.0".into()),
                    name: "b".into(),
                    kind: GpuKind::Discrete,
                    enabled: false,
                },
            ],
            ..GpuHierarchy::default()
        };
        let err = validate(Config { gpu_hierarchy: Some(hierarchy), ..Config::default() }).unwrap_err();
        assert!(err.contains("duplicadas"));
    }

    #[test]
    fn validate_gpu_config_change_compares_hierarchy() {
        let current = Config::default();
        let next = Config {
            gpu_hierarchy: Some(GpuHierarchy::default()),
            ..current.clone()
        };
        assert!(validate_gpu_config_change(&current, &next).is_err());
        assert!(validate_gpu_config_change(&next, &next).is_ok());
        let other = Config { spill_floor_mb: 128, ..next.clone() };
        assert!(validate_gpu_config_change(&next, &other).is_ok());
    }

    #[test]
    fn migrate_if_needed_noop_without_inventory_or_existing_hierarchy() {
        let mut config = Config::default();
        assert!(migrate_if_needed(&mut config, &[], &[]).is_none());
        assert!(config.gpu_hierarchy.is_none());
        config.gpu_hierarchy = Some(GpuHierarchy::default());
        assert!(migrate_if_needed(&mut config, &inventory(), &[]).is_none());
    }
}
