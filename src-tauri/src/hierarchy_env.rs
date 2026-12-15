use crate::config::{GpuHierarchy, GpuProfile, HierarchyMode};
use crate::gpu::inventory::{GpuKind, MatchStatus, ResolvedGpu};
use crate::ollama_gpus::gpu_profile_env;
use std::collections::HashMap;

pub const MANAGED_VARS: [&str; 10] = [
    "OLLAMA_IGPU_ENABLE",
    "OLLAMA_VULKAN",
    "OLLAMA_LLM_LIBRARY",
    "OLLAMA_SCHED_SPREAD",
    "HIP_VISIBLE_DEVICES",
    "GGML_VK_VISIBLE_DEVICES",
    "GPU_DEVICE_ORDINAL",
    "CUDA_VISIBLE_DEVICES",
    "ROCR_VISIBLE_DEVICES",
    "VK_LOADER_DEVICE_ID_FILTER",
];

const PERSISTED: [&str; 4] = [
    "OLLAMA_IGPU_ENABLE",
    "OLLAMA_VULKAN",
    "OLLAMA_LLM_LIBRARY",
    "OLLAMA_SCHED_SPREAD",
];

const LEGACY_INDEX_VARS: [&str; 4] = [
    "HIP_VISIBLE_DEVICES",
    "ROCR_VISIBLE_DEVICES",
    "CUDA_VISIBLE_DEVICES",
    "GGML_VK_VISIBLE_DEVICES",
];

fn is_present(gpu: &ResolvedGpu) -> bool {
    matches!(gpu.status, MatchStatus::Matched | MatchStatus::Moved | MatchStatus::New)
}

fn join_indices(indices: &[u32]) -> String {
    let mut sorted = indices.to_vec();
    sorted.sort_unstable();
    sorted.into_iter().map(|i| i.to_string()).collect::<Vec<_>>().join(",")
}

pub fn hierarchy_env(resolved: &[ResolvedGpu], mode: HierarchyMode) -> Result<Vec<(String, Option<String>)>, String> {
    let marked: Vec<&ResolvedGpu> = resolved
        .iter()
        .filter(|gpu| gpu.entry.enabled && is_present(gpu) && gpu.status != MatchStatus::Ambiguous)
        .collect();
    let e: Vec<&ResolvedGpu> = match mode {
        HierarchyMode::FirstOnly => marked.into_iter().next().into_iter().collect(),
        HierarchyMode::Allowed | HierarchyMode::Spread => marked,
    };
    if e.is_empty() {
        return Err("Ninguna GPU marcada está presente".into());
    }
    if resolved.iter().any(|gpu| gpu.status == MatchStatus::Ambiguous) {
        return Err("Hay GPUs que necesitan confirmación por ubicación PCI".into());
    }

    let r: Vec<&ResolvedGpu> = e.iter().copied().filter(|gpu| gpu.rocm_usable).collect();
    let present: Vec<&ResolvedGpu> = resolved.iter().filter(|gpu| is_present(gpu)).collect();
    let all_rocm: Vec<&ResolvedGpu> = present.iter().copied().filter(|gpu| gpu.rocm_usable).collect();
    let e_keys: Vec<_> = e.iter().map(|gpu| gpu.entry.key()).collect();
    let xd: Vec<&ResolvedGpu> = present
        .iter()
        .copied()
        .filter(|gpu| gpu.entry.kind == GpuKind::Discrete && !e_keys.contains(&gpu.entry.key()))
        .collect();
    if xd.iter().any(|gpu| gpu.entry.hwid.split(':').next().is_some_and(|vendor| vendor.eq_ignore_ascii_case("10de"))) {
        return Err("Excluir GPUs NVIDIA todavía no está soportado".into());
    }
    let vk: Vec<&ResolvedGpu> = e.iter().copied().filter(|gpu| !gpu.rocm_usable).collect();

    let mut values: HashMap<&str, Option<String>> = HashMap::new();
    for name in MANAGED_VARS {
        values.insert(name, None);
    }

    let igpu = e.iter().any(|gpu| gpu.entry.kind == GpuKind::Integrated);
    values.insert("OLLAMA_IGPU_ENABLE", Some(if igpu { "1" } else { "0" }.into()));

    if r.is_empty() {
        values.insert("OLLAMA_LLM_LIBRARY", Some("vulkan".into()));
    } else if r.len() != all_rocm.len() {
        let mut hips = Vec::with_capacity(r.len());
        for gpu in &r {
            let index = gpu.hip_index.ok_or_else(|| format!("índice HIP desconocido para {}", gpu.entry.name))?;
            hips.push(index);
        }
        values.insert("HIP_VISIBLE_DEVICES", Some(join_indices(&hips)));
    }

    if !xd.is_empty() {
        if vk.is_empty() {
            values.insert("OLLAMA_VULKAN", Some("0".into()));
        } else {
            let mut indices = Vec::with_capacity(vk.len());
            for gpu in &vk {
                let index = gpu.vulkan_index.ok_or_else(|| format!("índice Vulkan desconocido para {}", gpu.entry.name))?;
                indices.push(index);
            }
            values.insert("GGML_VK_VISIBLE_DEVICES", Some(join_indices(&indices)));
        }
    }

    if mode == HierarchyMode::Spread {
        values.insert("OLLAMA_SCHED_SPREAD", Some("1".into()));
    }

    Ok(MANAGED_VARS.into_iter().map(|name| (name.into(), values.remove(name).flatten())).collect())
}

pub fn persisted_vars(env: &[(String, Option<String>)]) -> Vec<(String, Option<String>)> {
    PERSISTED
        .into_iter()
        .filter_map(|name| env.iter().find(|(key, _)| key == name).map(|(key, value)| (key.clone(), value.clone())))
        .collect()
}

pub fn fallback_env(hierarchy: &GpuHierarchy) -> Vec<(String, Option<String>)> {
    let igpu = hierarchy.devices.iter().any(|device| device.enabled && device.kind == GpuKind::Integrated);
    MANAGED_VARS
        .into_iter()
        .map(|name| {
            let value = if name == "OLLAMA_IGPU_ENABLE" {
                Some(if igpu { "1" } else { "0" }.into())
            } else {
                None
            };
            (name.into(), value)
        })
        .collect()
}

pub fn legacy_index_vars_to_remove(
    profile: &GpuProfile,
    igpu_enabled: bool,
    hkcu: &HashMap<String, String>,
) -> Vec<(String, Option<String>)> {
    let expected = gpu_profile_env(profile, igpu_enabled, std::env::consts::OS);
    LEGACY_INDEX_VARS
        .into_iter()
        .filter_map(|name| {
            let want = expected.iter().find(|(key, _)| key == name)?.1.as_ref()?;
            (hkcu.get(name) == Some(want)).then(|| (name.into(), None))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::inventory::{GpuEntry, GpuKey, MatchStatus};

    const RX_HWID: &str = "1002:747e:2427148c";
    const IGPU_HWID: &str = "1002:164e:88771043";
    const R9700_HWID: &str = "1002:7551:04ee1002";

    fn entry(hwid: &str, pci: &str, name: &str, kind: GpuKind, enabled: bool) -> GpuEntry {
        GpuEntry { hwid: hwid.into(), pci: Some(pci.into()), name: name.into(), kind, enabled }
    }

    fn resolved(
        hwid: &str,
        pci: &str,
        name: &str,
        kind: GpuKind,
        enabled: bool,
        hip: Option<u32>,
        vulkan: Option<u32>,
        rocm: bool,
    ) -> ResolvedGpu {
        ResolvedGpu {
            entry: entry(hwid, pci, name, kind, enabled),
            status: MatchStatus::Matched,
            hip_index: hip,
            vulkan_index: vulkan,
            rocm_usable: rocm,
            real_memory_mb: Some(16384),
        }
    }

    fn today(rx_on: bool, igpu_on: bool) -> Vec<ResolvedGpu> {
        vec![
            resolved(RX_HWID, "0000:03:00.0", "AMD Radeon RX 7800 XT", GpuKind::Discrete, rx_on, Some(0), Some(1), true),
            resolved(IGPU_HWID, "0000:0f:00.0", "AMD Radeon(TM) Graphics", GpuKind::Integrated, igpu_on, Some(1), Some(0), false),
        ]
    }

    fn with_r9700(enabled: &[&str]) -> Vec<ResolvedGpu> {
        let on = |hwid: &str| enabled.contains(&hwid);
        vec![
            resolved(R9700_HWID, "0000:03:00.0", "AMD Radeon AI PRO R9700", GpuKind::Discrete, on(R9700_HWID), Some(0), Some(1), true),
            resolved(RX_HWID, "0000:04:00.0", "AMD Radeon RX 7800 XT", GpuKind::Discrete, on(RX_HWID), Some(1), Some(2), true),
            resolved(IGPU_HWID, "0000:0f:00.0", "AMD Radeon(TM) Graphics", GpuKind::Integrated, on(IGPU_HWID), Some(2), Some(0), false),
        ]
    }

    fn get<'a>(env: &'a [(String, Option<String>)], name: &str) -> Option<&'a str> {
        env.iter().find(|(key, _)| key == name).and_then(|(_, value)| value.as_deref())
    }

    fn assert_only(env: &[(String, Option<String>)], expected: &[(&str, &str)]) {
        assert_eq!(env.len(), MANAGED_VARS.len(), "las diez variables gestionadas");
        for name in MANAGED_VARS {
            let want = expected.iter().find(|(key, _)| *key == name).map(|(_, value)| *value);
            assert_eq!(get(env, name), want, "{name}");
        }
        assert!(!env.iter().any(|(key, value)| key == "HIP_VISIBLE_DEVICES" && value.as_deref() == Some("-1")));
    }

    #[test]
    fn today_allowed_discrete_only() {
        let env = hierarchy_env(&today(true, false), HierarchyMode::Allowed).unwrap();
        assert_only(&env, &[("OLLAMA_IGPU_ENABLE", "0")]);
    }

    #[test]
    fn today_allowed_both() {
        let env = hierarchy_env(&today(true, true), HierarchyMode::Allowed).unwrap();
        assert_only(&env, &[("OLLAMA_IGPU_ENABLE", "1")]);
    }

    #[test]
    fn today_first_only_integrated_first() {
        let mut gpus = today(true, true);
        gpus.reverse();
        let env = hierarchy_env(&gpus, HierarchyMode::FirstOnly).unwrap();
        assert_only(
            &env,
            &[
                ("OLLAMA_IGPU_ENABLE", "1"),
                ("OLLAMA_LLM_LIBRARY", "vulkan"),
                ("GGML_VK_VISIBLE_DEVICES", "0"),
            ],
        );
    }

    #[test]
    fn today_first_only_discrete_first() {
        let env = hierarchy_env(&today(true, true), HierarchyMode::FirstOnly).unwrap();
        assert_only(&env, &[("OLLAMA_IGPU_ENABLE", "0")]);
    }

    #[test]
    fn r9700_allowed_both_discrete() {
        let env = hierarchy_env(&with_r9700(&[R9700_HWID, RX_HWID]), HierarchyMode::Allowed).unwrap();
        assert_only(&env, &[("OLLAMA_IGPU_ENABLE", "0")]);
    }

    #[test]
    fn r9700_allowed_only_r9700() {
        let env = hierarchy_env(&with_r9700(&[R9700_HWID]), HierarchyMode::Allowed).unwrap();
        assert_only(
            &env,
            &[
                ("OLLAMA_IGPU_ENABLE", "0"),
                ("HIP_VISIBLE_DEVICES", "0"),
                ("OLLAMA_VULKAN", "0"),
            ],
        );
    }

    #[test]
    fn r9700_first_only_7800() {
        let mut gpus = with_r9700(&[RX_HWID, R9700_HWID]);
        // Orden de lista: 7800 primero.
        gpus.swap(0, 1);
        let env = hierarchy_env(&gpus, HierarchyMode::FirstOnly).unwrap();
        assert_only(
            &env,
            &[
                ("OLLAMA_IGPU_ENABLE", "0"),
                ("HIP_VISIBLE_DEVICES", "1"),
                ("OLLAMA_VULKAN", "0"),
            ],
        );
    }

    #[test]
    fn r9700_allowed_with_integrated() {
        let env = hierarchy_env(&with_r9700(&[R9700_HWID, IGPU_HWID]), HierarchyMode::Allowed).unwrap();
        assert_only(
            &env,
            &[
                ("OLLAMA_IGPU_ENABLE", "1"),
                ("HIP_VISIBLE_DEVICES", "0"),
                ("GGML_VK_VISIBLE_DEVICES", "0"),
            ],
        );
    }

    #[test]
    fn r9700_spread_both_discrete() {
        let env = hierarchy_env(&with_r9700(&[R9700_HWID, RX_HWID]), HierarchyMode::Spread).unwrap();
        assert_only(&env, &[("OLLAMA_IGPU_ENABLE", "0"), ("OLLAMA_SCHED_SPREAD", "1")]);
    }

    #[test]
    fn none_marked_present_is_error() {
        let err = hierarchy_env(&today(false, false), HierarchyMode::Allowed).unwrap_err();
        assert_eq!(err, "Ninguna GPU marcada está presente");
        let mut absent = today(true, false);
        absent[0].status = MatchStatus::Absent;
        assert!(hierarchy_env(&absent, HierarchyMode::Allowed).is_err());
    }

    #[test]
    fn ambiguous_discrete_cannot_bypass_visibility_filters() {
        let mut gpus = with_r9700(&[R9700_HWID]);
        gpus[1].status = MatchStatus::Ambiguous;
        gpus[1].hip_index = None;
        gpus[1].vulkan_index = None;
        gpus[1].rocm_usable = false;
        let error = hierarchy_env(&gpus, HierarchyMode::Allowed).unwrap_err();
        assert!(error.contains("confirmación"));
    }

    #[test]
    fn excluded_nvidia_is_rejected_in_allowed_and_first_only() {
        let mut gpus = today(true, false);
        let mut nvidia = gpus[0].clone();
        nvidia.entry.hwid = "10de:2684:000010de".into();
        nvidia.entry.pci = Some("0000:04:00.0".into());
        nvidia.entry.enabled = false;
        nvidia.rocm_usable = false;
        nvidia.hip_index = None;
        gpus.push(nvidia);
        assert_eq!(hierarchy_env(&gpus, HierarchyMode::Allowed).unwrap_err(), "Excluir GPUs NVIDIA todavía no está soportado");
        gpus[2].entry.enabled = true;
        assert_eq!(hierarchy_env(&gpus, HierarchyMode::FirstOnly).unwrap_err(), "Excluir GPUs NVIDIA todavía no está soportado");
    }

    #[test]
    fn absent_nvidia_does_not_block_present_gpus() {
        let mut gpus = today(true, false);
        let mut nvidia = gpus[0].clone();
        nvidia.entry.hwid = "10de:2684:000010de".into();
        nvidia.entry.enabled = false;
        nvidia.status = MatchStatus::Absent;
        gpus.push(nvidia);
        assert!(hierarchy_env(&gpus, HierarchyMode::Allowed).is_ok());
    }

    #[test]
    fn unknown_vulkan_index_is_error() {
        let mut gpus = with_r9700(&[R9700_HWID, IGPU_HWID]);
        gpus[2].vulkan_index = None;
        let err = hierarchy_env(&gpus, HierarchyMode::Allowed).unwrap_err();
        assert!(err.contains("Vulkan"), "{err}");
    }

    #[test]
    fn persisted_vars_keep_only_non_index() {
        let env = hierarchy_env(&with_r9700(&[R9700_HWID]), HierarchyMode::Allowed).unwrap();
        let persisted = persisted_vars(&env);
        assert_eq!(persisted.len(), 4);
        assert!(persisted.iter().all(|(key, _)| PERSISTED.contains(&key.as_str())));
        assert_eq!(get(&persisted, "OLLAMA_IGPU_ENABLE"), Some("0"));
        assert_eq!(get(&persisted, "OLLAMA_VULKAN"), Some("0"));
        assert!(!persisted.iter().any(|(key, _)| key == "HIP_VISIBLE_DEVICES"));
    }

    #[test]
    fn fallback_env_only_sets_igpu() {
        let with_igpu = GpuHierarchy {
            mode: HierarchyMode::Allowed,
            new_discrete: crate::gpu::inventory::NewGpuPolicy::Enabled,
            enforce_on_start: false,
            devices: vec![
                entry(RX_HWID, "0000:03:00.0", "RX", GpuKind::Discrete, true),
                entry(IGPU_HWID, "0000:0f:00.0", "iGPU", GpuKind::Integrated, true),
            ],
        };
        assert_only(&fallback_env(&with_igpu), &[("OLLAMA_IGPU_ENABLE", "1")]);
        let discrete_only = GpuHierarchy {
            devices: vec![entry(RX_HWID, "0000:03:00.0", "RX", GpuKind::Discrete, true)],
            ..with_igpu
        };
        assert_only(&fallback_env(&discrete_only), &[("OLLAMA_IGPU_ENABLE", "0")]);
    }

    #[test]
    fn legacy_index_vars_remove_only_exact_v02a_values() {
        let profile = GpuProfile::Single { library: "ROCm".into(), filter_id: "0".into() };
        let mut hkcu = HashMap::new();
        let hip = if cfg!(windows) { "HIP_VISIBLE_DEVICES" } else { "ROCR_VISIBLE_DEVICES" };
        hkcu.insert(hip.into(), "0".into());
        hkcu.insert("GGML_VK_VISIBLE_DEVICES".into(), "9".into());
        let remove = legacy_index_vars_to_remove(&profile, false, &hkcu);
        assert_eq!(remove, vec![(hip.into(), None)]);
        let _ = GpuKey { hwid: RX_HWID.into(), pci: None };
    }
}
