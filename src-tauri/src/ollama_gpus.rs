use crate::config::GpuProfile;
use crate::gpu::inventory::{normalize_pci, ResolvedGpu};
use serde::Serialize;
use std::collections::{HashMap, HashSet};

const MANAGED_VARS: [&str; 6] = [
    "OLLAMA_SCHED_SPREAD", "HIP_VISIBLE_DEVICES", "ROCR_VISIBLE_DEVICES",
    "CUDA_VISIBLE_DEVICES", "GGML_VK_VISIBLE_DEVICES", "OLLAMA_IGPU_ENABLE",
];

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct OllamaGpu {
    pub id: String,
    pub filter_id: String,
    pub library: String,
    pub description: String,
    pub kind: String,
    pub total_mb: Option<u64>,
    pub dropped: bool,
    pub pci_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Mismatch {
    pub gpu: String,
    pub expected: String,
    pub observed: String,
}

fn log_fields(line: &str) -> HashMap<&str, &str> {
    let mut fields = HashMap::new();
    let mut remaining = line.trim();
    while let Some((key, value)) = remaining.split_once('=') {
        let (value, rest) = field_value(value);
        fields.insert(key.trim(), value);
        remaining = rest.trim_start();
    }
    fields
}

fn field_value(value: &str) -> (&str, &str) {
    if let Some(quoted) = value.strip_prefix('"') {
        return quoted.split_once('"').unwrap_or((quoted, ""));
    }
    value.split_once(char::is_whitespace).unwrap_or((value, ""))
}

fn normalize_kind(raw: &str, dropped_integrated: bool) -> String {
    if dropped_integrated {
        return "integrated".into();
    }
    match raw.to_ascii_lowercase().as_str() {
        "igpu" | "integrated" => "integrated".into(),
        other => other.to_string(),
    }
}

fn discovery_line(line: &str) -> Option<(i64, HashMap<&str, &str>)> {
    let fields = log_fields(line);
    let message = *fields.get("msg")?;
    let interesting = message == "inference compute"
        || message.starts_with("dropping integrated GPU")
        || message.starts_with("dropping ROCm device");
    if !interesting {
        return None;
    }
    let time = chrono::DateTime::parse_from_rfc3339(fields.get("time")?).ok()?.timestamp_millis();
    Some((time, fields))
}

fn gpu_from_fields(fields: HashMap<&str, &str>) -> Option<OllamaGpu> {
    let message = *fields.get("msg")?;
    let dropped_integrated = message.starts_with("dropping integrated GPU");
    let dropped_rocm = message.starts_with("dropping ROCm device");
    let id = fields.get("id").or_else(|| fields.get("compute"))?.to_string();
    let library = match fields.get("library") {
        Some(library) => library.to_string(),
        None if dropped_rocm => "ROCm".into(),
        None => return None,
    };
    let gpu = OllamaGpu {
        filter_id: fields.get("filter_id").map(|value| value.to_string()).unwrap_or_else(|| id.clone()),
        id,
        library,
        description: fields.get("description").or_else(|| fields.get("name")).or_else(|| fields.get("compute")).copied().unwrap_or("GPU").into(),
        kind: normalize_kind(fields.get("type").copied().unwrap_or("discrete"), dropped_integrated),
        total_mb: fields.get("total").and_then(|total| parse_total_mb(total)),
        dropped: dropped_integrated || dropped_rocm,
        pci_id: fields.get("pci_id").map(|value| value.to_string()),
    };
    Some(gpu)
}

fn parse_total_mb(total: &str) -> Option<u64> {
    let (amount, unit) = total.split_once(' ')?;
    let amount = amount.parse::<f64>().ok()?;
    let multiplier = match unit { "GiB" => 1024.0, "MiB" => 1.0, _ => return None };
    let mb = amount * multiplier;
    (mb.is_finite() && mb >= 0.0 && mb < u64::MAX as f64).then_some(mb as u64)
}

pub fn parse_rocm_supported(log: &str) -> HashSet<String> {
    let mut supported = HashSet::new();
    for line in log.lines() {
        let fields = log_fields(line);
        let Some(message) = fields.get("msg") else { continue };
        if !message.starts_with("dropping ROCm device") {
            continue;
        }
        if let Some(map) = fields.get("supported") {
            for token in map.split(|c: char| !c.is_ascii_alphanumeric()) {
                if token.starts_with("gfx") {
                    supported.insert(token.to_string());
                }
            }
        }
    }
    supported
}

pub fn parse_ollama_gpus(log: &str) -> Vec<OllamaGpu> {
    parse_discovery(log, i64::MIN)
}

pub fn parse_ollama_gpus_after(log: &str, launch_ms: i64) -> Vec<OllamaGpu> {
    parse_discovery(log, launch_ms)
}

fn parse_discovery(log: &str, after_ms: i64) -> Vec<OllamaGpu> {
    let log_lines: Vec<_> = log.lines().collect();
    let block_start = log_lines.iter().rposition(|line| {
        log_fields(line).get("msg") == Some(&"server config")
    }).map_or(0, |index| index + 1);
    let lines: Vec<_> = log_lines.into_iter().skip(block_start)
        .filter_map(discovery_line)
        .filter(|(time, _)| *time > after_ms)
        .collect();
    let Some(latest) = lines.iter().map(|(time, _)| *time).max() else { return Vec::new() };
    lines.into_iter().filter(|(time, _)| latest - time <= 10_000).filter_map(|(_, fields)| gpu_from_fields(fields)).collect()
}

pub fn list_ollama_gpus() -> Vec<OllamaGpu> {
    let Some(local) = std::env::var_os("LOCALAPPDATA") else { return Vec::new() };
    let path = std::path::PathBuf::from(local).join("Ollama").join("server.log");
    std::fs::read_to_string(path).map(|log| parse_ollama_gpus(&log)).unwrap_or_default()
}

pub fn list_ollama_gpus_after(launch_ms: i64) -> Vec<OllamaGpu> {
    let Some(local) = std::env::var_os("LOCALAPPDATA") else { return Vec::new() };
    let path = std::path::PathBuf::from(local).join("Ollama").join("server.log");
    std::fs::read_to_string(path).map(|log| parse_ollama_gpus_after(&log, launch_ms)).unwrap_or_default()
}

pub fn list_rocm_supported() -> HashSet<String> {
    let Some(local) = std::env::var_os("LOCALAPPDATA") else { return HashSet::new() };
    let path = std::path::PathBuf::from(local).join("Ollama").join("server.log");
    std::fs::read_to_string(path).map(|log| parse_rocm_supported(&log)).unwrap_or_default()
}

fn visibility_variable(library: &str, os: &str) -> Option<&'static str> {
    match library {
        "ROCm" if os == "windows" => Some("HIP_VISIBLE_DEVICES"),
        "ROCm" => Some("ROCR_VISIBLE_DEVICES"),
        "CUDA" => Some("CUDA_VISIBLE_DEVICES"),
        "Vulkan" => Some("GGML_VK_VISIBLE_DEVICES"),
        _ => None,
    }
}

pub fn gpu_profile_env(profile: &GpuProfile, igpu_enabled: bool, os: &str) -> Vec<(String, Option<String>)> {
    let selected = match profile {
        GpuProfile::Auto => None,
        GpuProfile::Spread => Some(("OLLAMA_SCHED_SPREAD", "1")),
        GpuProfile::Single { library, filter_id } => visibility_variable(library, os).map(|name| (name, filter_id.as_str())),
    };
    MANAGED_VARS.into_iter().map(|name| {
        let value = if name == "OLLAMA_IGPU_ENABLE" && igpu_enabled { Some("1") }
            else { selected.filter(|(variable, _)| *variable == name).map(|(_, value)| value) };
        (name.into(), value.map(str::to_string))
    }).collect()
}

pub fn validate_gpu_profile(profile: &GpuProfile, gpus: &[OllamaGpu]) -> Result<(), String> {
    let GpuProfile::Single { library, filter_id } = profile else { return Ok(()) };
    validate_single_profile(library, filter_id)?;
    if !gpus.iter().any(|gpu| gpu.library == *library && gpu.filter_id == *filter_id) {
        return Err("La GPU seleccionada no está presente en Ollama".into());
    }
    Ok(())
}

pub fn validate_single_profile(library: &str, filter_id: &str) -> Result<(), String> {
    if visibility_variable(library, std::env::consts::OS).is_none() {
        return Err("Librería de GPU no compatible".into());
    }
    if filter_id.trim().is_empty() {
        return Err("La GPU requiere filter_id".into());
    }
    Ok(())
}

fn expected_label(gpu: &ResolvedGpu) -> String {
    format!("{} ({})", gpu.entry.name, if gpu.rocm_usable { "ROCm" } else { "Vulkan" })
}

fn observed_matches(expected: &ResolvedGpu, observed: &OllamaGpu) -> bool {
    if expected.rocm_usable {
        if observed.library != "ROCm" || observed.dropped {
            return false;
        }
        match (&expected.entry.pci, &observed.pci_id) {
            (Some(want), Some(got)) => normalize_pci(want) == normalize_pci(got),
            _ => false,
        }
    } else {
        !observed.dropped && observed.library == "Vulkan" && observed.description == expected.entry.name
    }
}

pub fn verify_discovery(expected: &[ResolvedGpu], observed: &[OllamaGpu]) -> Vec<Mismatch> {
    let mut mismatches = Vec::new();
    let visible: Vec<&ResolvedGpu> = expected
        .iter()
        .filter(|gpu| gpu.entry.enabled && matches!(gpu.status, crate::gpu::inventory::MatchStatus::Matched | crate::gpu::inventory::MatchStatus::Moved | crate::gpu::inventory::MatchStatus::New))
        .collect();

    for gpu in &visible {
        if !observed.iter().any(|seen| observed_matches(gpu, seen)) {
            mismatches.push(Mismatch {
                gpu: gpu.entry.name.clone(),
                expected: expected_label(gpu),
                observed: "ausente".into(),
            });
        }
    }

    for seen in observed.iter().filter(|gpu| !gpu.dropped) {
        let matched = visible.iter().any(|gpu| observed_matches(gpu, seen));
        if !matched {
            mismatches.push(Mismatch {
                gpu: seen.description.clone(),
                expected: "excluida".into(),
                observed: format!("{} ({})", seen.description, seen.library),
            });
        }
    }
    mismatches
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::inventory::{GpuEntry, GpuKind, MatchStatus};

    fn resolved(name: &str, pci: &str, rocm: bool, enabled: bool) -> ResolvedGpu {
        ResolvedGpu {
            entry: GpuEntry {
                hwid: "1002:747e:2427148c".into(),
                pci: Some(pci.into()),
                name: name.into(),
                kind: if rocm { GpuKind::Discrete } else { GpuKind::Integrated },
                enabled,
            },
            status: MatchStatus::Matched,
            hip_index: rocm.then_some(0),
            vulkan_index: Some(0),
            rocm_usable: rocm,
            real_memory_mb: Some(16384),
        }
    }

    fn observed(library: &str, description: &str, pci: Option<&str>, dropped: bool) -> OllamaGpu {
        OllamaGpu {
            id: "0".into(),
            filter_id: "0".into(),
            library: library.into(),
            description: description.into(),
            kind: if library == "Vulkan" { "integrated".into() } else { "discrete".into() },
            total_mb: Some(16384),
            dropped,
            pci_id: pci.map(str::to_string),
        }
    }

    #[test]
    fn verify_discovery_matches() {
        let expected = vec![resolved("AMD Radeon RX 7800 XT", "0000:03:00.0", true, true)];
        let seen = vec![observed("ROCm", "AMD Radeon RX 7800 XT", Some("0000:03:00.0"), false)];
        assert!(verify_discovery(&expected, &seen).is_empty());
    }

    #[test]
    fn verify_discovery_missing() {
        let expected = vec![resolved("AMD Radeon RX 7800 XT", "0000:03:00.0", true, true)];
        let mismatches = verify_discovery(&expected, &[]);
        assert_eq!(mismatches.len(), 1);
        assert_eq!(mismatches[0].observed, "ausente");
    }

    #[test]
    fn verify_discovery_extra_integrated() {
        let expected = vec![resolved("AMD Radeon RX 7800 XT", "0000:03:00.0", true, true)];
        let seen = vec![
            observed("ROCm", "AMD Radeon RX 7800 XT", Some("0000:03:00.0"), false),
            observed("Vulkan", "AMD Radeon(TM) Graphics", None, false),
        ];
        let mismatches = verify_discovery(&expected, &seen);
        assert_eq!(mismatches.len(), 1);
        assert_eq!(mismatches[0].gpu, "AMD Radeon(TM) Graphics");
        assert_eq!(mismatches[0].expected, "excluida");
    }

    #[test]
    fn parse_normalizes_igpu_and_reads_pci_id() {
        let log = concat!(
            "time=2026-10-14T14:34:00-05:00 msg=\"inference compute\" id=0 filter_id=0 library=ROCm ",
            "description=\"AMD Radeon RX 7800 XT\" type=discrete pci_id=0000:03:00.0 total=\"16.0 GiB\"\n",
            "time=2026-10-14T14:34:00-05:00 msg=\"inference compute\" id=1 filter_id=0 library=Vulkan ",
            "description=\"AMD Radeon(TM) Graphics\" type=iGPU total=\"105.3 GiB\"\n",
        );
        let gpus = parse_ollama_gpus(log);
        assert_eq!(gpus[0].pci_id.as_deref(), Some("0000:03:00.0"));
        assert_eq!(gpus[1].kind, "integrated");
    }

    #[test]
    fn parse_dropping_rocm_exposes_supported_gfx() {
        let log = concat!(
            "time=2026-10-14T14:34:00-05:00 msg=\"dropping ROCm device\" id=1 library=ROCm ",
            "compute=gfx1036 supported=\"map[gfx1101:{} gfx1201:{}]\"\n",
            "time=2026-10-14T14:34:01-05:00 msg=\"inference compute\" id=0 filter_id=0 library=ROCm ",
            "description=\"AMD Radeon RX 7800 XT\" type=discrete pci_id=0000:03:00.0 total=\"16.0 GiB\"\n",
        );
        let supported = parse_rocm_supported(log);
        assert!(supported.contains("gfx1101"));
        assert!(supported.contains("gfx1201"));
        assert!(!supported.contains("gfx1036"));
        let gpus = parse_ollama_gpus(log);
        assert!(gpus.iter().any(|gpu| gpu.dropped && gpu.library == "ROCm"));
    }
}
