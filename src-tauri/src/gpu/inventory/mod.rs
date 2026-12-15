//! Inventario de GPUs con identidad estable (spec de jerarquía §5).
//!
//! La identidad de una GPU es su `GpuKey`: `hwid` (vendor:device:subsys) más la
//! ubicación PCI. Los LUID y los índices HIP/Vulkan solo viven en memoria durante
//! un lanzamiento; nada de este módulo los persiste.

pub mod probe;

use serde::{Deserialize, Serialize};
use std::collections::HashSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GpuKind {
    Discrete,
    Integrated,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct GpuKey {
    pub hwid: String,
    pub pci: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuEntry {
    pub hwid: String,
    pub pci: Option<String>,
    pub name: String,
    pub kind: GpuKind,
    pub enabled: bool,
}

impl GpuEntry {
    pub fn key(&self) -> GpuKey {
        GpuKey { hwid: self.hwid.clone(), pci: self.pci.clone() }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NewGpuPolicy {
    #[default]
    Enabled,
    Disabled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", content = "key", rename_all = "snake_case")]
pub enum HierarchyEvent {
    Added(GpuKey),
    Removed(GpuKey),
    Moved(GpuKey),
    Ambiguous(GpuKey),
}

/// Lo que la sonda DXGI + D3DKMT + D3D12 sabe de un adaptador.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawDxgiAdapter {
    pub luid: u64,
    pub name: String,
    pub vendor_id: u32,
    pub device_id: u32,
    pub subsys_id: u32,
    pub total_mb: u64,
    pub is_software: bool,
    /// Marcas del kernel (ver `kernel_marks`); `false` si no se pudieron leer.
    pub phantom: bool,
    pub pci: Option<String>,
    /// `D3D12_FEATURE_DATA_ARCHITECTURE.UMA`; `false` si no se pudo leer.
    pub uma: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawHipDevice {
    pub index: u32,
    pub pci_id: String,
    pub gcn_arch: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawVulkanDevice {
    pub index: u32,
    pub luid: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GpuIdentity {
    pub key: GpuKey,
    pub name: String,
    pub kind: GpuKind,
    pub luid: u64,
    pub hip_index: Option<u32>,
    pub vulkan_index: Option<u32>,
    pub real_memory_mb: Option<u64>,
    pub rocm_usable: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchStatus {
    Matched,
    Moved,
    Absent,
    New,
    Ambiguous,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedGpu {
    pub entry: GpuEntry,
    pub status: MatchStatus,
    pub hip_index: Option<u32>,
    pub vulkan_index: Option<u32>,
    pub rocm_usable: bool,
    pub real_memory_mb: Option<u64>,
}

/// Salida JSON del hijo `corral.exe --probe-gpus`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChildProbeOutput {
    #[serde(default)]
    pub hip: Vec<RawHipDevice>,
    #[serde(default)]
    pub vulkan: Vec<RawVulkanDevice>,
    #[serde(default)]
    pub errors: Vec<String>,
}

// Bits de D3DKMT_ADAPTERTYPE (d3dkmthk.h).
pub const KMT_RENDER_SUPPORTED: u32 = 1 << 0;
pub const KMT_SOFTWARE_DEVICE: u32 = 1 << 2;
pub const KMT_INDIRECT_DISPLAY_DEVICE: u32 = 1 << 6;
/// `D3DKMT_ADAPTERADDRESS.BusNumber` de un adaptador sin bus PCI (pantalla virtual).
pub const KMT_NO_BUS: u32 = 0xFFFF_FFFF;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct KernelMarks {
    pub phantom: bool,
    pub software: bool,
    pub pci: Option<String>,
}

/// Interpreta `KMTQAITYPE_ADAPTERTYPE` y `KMTQAITYPE_ADAPTERADDRESS`.
/// `None` = no se pudo leer: la marca queda en su valor neutro.
pub fn kernel_marks(adapter_type: Option<u32>, address: Option<(u32, u32, u32)>) -> KernelMarks {
    let type_phantom = adapter_type.is_some_and(|value| {
        value & KMT_INDIRECT_DISPLAY_DEVICE != 0 || value & KMT_RENDER_SUPPORTED == 0
    });
    let no_bus = address.is_some_and(|(bus, _, _)| bus == KMT_NO_BUS);
    KernelMarks {
        phantom: type_phantom || no_bus,
        software: adapter_type.is_some_and(|value| value & KMT_SOFTWARE_DEVICE != 0),
        // D3DKMT no da el segmento PCI: en Windows cliente siempre es 0.
        pci: address
            .filter(|(bus, _, _)| *bus != KMT_NO_BUS)
            .map(|(bus, device, function)| pci_string(0, bus, device, function)),
    }
}

fn pci_string(domain: u32, bus: u32, device: u32, function: u32) -> String {
    format!("{domain:04x}:{bus:02x}:{device:02x}.{function:x}")
}

pub fn hwid(vendor_id: u32, device_id: u32, subsys_id: u32) -> String {
    format!("{vendor_id:04x}:{device_id:04x}:{subsys_id:08x}")
}

/// Normaliza `0000:03:00.0`, `03:00.0` o mayúsculas a `dddd:bb:dd.f` en minúsculas.
pub fn normalize_pci(text: &str) -> Option<String> {
    let parts: Vec<&str> = text.trim().split(':').collect();
    let (domain, bus, slot) = match parts.as_slice() {
        [domain, bus, slot] => (*domain, *bus, *slot),
        [bus, slot] => ("0", *bus, *slot),
        _ => return None,
    };
    let (device, function) = slot.split_once('.')?;
    let hex = |value: &str| u32::from_str_radix(value, 16).ok();
    Some(pci_string(hex(domain)?, hex(bus)?, hex(device)?, hex(function)?))
}

/// `gfx1101:sramecc-:xnack-` → `gfx1101`.
pub fn gfx_target(gcn_arch: &str) -> &str {
    gcn_arch.trim().split(':').next().unwrap_or_default()
}

/// Decide con los campos disponibles: marcas del kernel calculadas por la sonda,
/// la marca de software de DXGI y, si el kernel no respondió, el nombre del
/// controlador de pantalla virtual de ejemplo de Microsoft.
pub fn is_phantom_adapter(raw: &RawDxgiAdapter) -> bool {
    raw.phantom || raw.is_software || raw.name.contains("IddSampleDriver")
}

pub fn classify_adapter(raw: &RawDxgiAdapter) -> GpuKind {
    if raw.uma {
        GpuKind::Integrated
    } else {
        GpuKind::Discrete
    }
}

pub fn merge_inventory(
    dxgi: &[RawDxgiAdapter],
    hip: &[RawHipDevice],
    vulkan: &[RawVulkanDevice],
    rocm_supported: &HashSet<String>,
) -> Vec<GpuIdentity> {
    let mut seen = HashSet::new();
    dxgi.iter()
        .filter(|raw| !is_phantom_adapter(raw))
        .filter(|raw| seen.insert(raw.luid))
        .map(|raw| {
            let pci = raw.pci.as_deref().and_then(normalize_pci);
            let hip_device = pci
                .as_ref()
                .and_then(|pci| hip.iter().find(|device| normalize_pci(&device.pci_id).as_ref() == Some(pci)));
            let rocm_usable = hip_device.is_some_and(|device| {
                if rocm_supported.is_empty() {
                    return !raw.uma;
                }
                rocm_supported.contains(gfx_target(&device.gcn_arch))
            });
            GpuIdentity {
                key: GpuKey { hwid: hwid(raw.vendor_id, raw.device_id, raw.subsys_id), pci },
                name: raw.name.clone(),
                kind: classify_adapter(raw),
                luid: raw.luid,
                hip_index: hip_device.map(|device| device.index),
                vulkan_index: vulkan.iter().find(|device| device.luid == raw.luid).map(|device| device.index),
                real_memory_mb: (raw.total_mb > 0).then_some(raw.total_mb),
                rocm_usable,
            }
        })
        .collect()
}

fn resolved(entry: GpuEntry, status: MatchStatus, found: Option<&GpuIdentity>) -> ResolvedGpu {
    ResolvedGpu {
        entry,
        status,
        hip_index: found.and_then(|gpu| gpu.hip_index),
        vulkan_index: found.and_then(|gpu| gpu.vulkan_index),
        rocm_usable: found.is_some_and(|gpu| gpu.rocm_usable),
        real_memory_mb: found.and_then(|gpu| gpu.real_memory_mb),
    }
}

/// Spec de jerarquía §5: exacto → `Matched`; un único candidato con el mismo
/// `hwid` → `Moved`; varios → `Ambiguous`; ninguno → `Absent`; lo que sobra del
/// inventario → `New` al final, sin marcar (la política la aplica `reconcile_hierarchy`).
pub fn match_hierarchy(stored: &[GpuEntry], inventory: &[GpuIdentity]) -> Vec<ResolvedGpu> {
    let exact_matches: Vec<Option<usize>> = stored
        .iter()
        .map(|entry| inventory.iter().position(|gpu| gpu.key == entry.key()))
        .collect();
    let mut claimed: HashSet<usize> = exact_matches.iter().flatten().copied().collect();
    let mut ambiguous_hwids: HashSet<&str> = HashSet::new();
    let mut result = Vec::with_capacity(stored.len() + inventory.len());

    for (entry, exact) in stored.iter().zip(&exact_matches) {
        if let Some(index) = exact {
            result.push(resolved(entry.clone(), MatchStatus::Matched, Some(&inventory[*index])));
            continue;
        }
        let candidates: Vec<usize> = (0..inventory.len())
            .filter(|index| !claimed.contains(index) && inventory[*index].key.hwid == entry.hwid)
            .collect();
        let contenders = stored
            .iter()
            .zip(&exact_matches)
            .filter(|(other, other_exact)| other_exact.is_none() && other.hwid == entry.hwid)
            .count();
        match candidates.as_slice() {
            [] => result.push(resolved(entry.clone(), MatchStatus::Absent, None)),
            [index] if contenders == 1 => {
                claimed.insert(*index);
                let moved = GpuEntry { pci: inventory[*index].key.pci.clone(), ..entry.clone() };
                result.push(resolved(moved, MatchStatus::Moved, Some(&inventory[*index])));
            }
            _ => {
                // Gemelas: sin índices hasta que el usuario confirme cuál es cuál.
                ambiguous_hwids.insert(entry.hwid.as_str());
                result.push(resolved(entry.clone(), MatchStatus::Ambiguous, None));
            }
        }
    }

    for (index, gpu) in inventory.iter().enumerate() {
        // Las candidatas de una gemela ambigua no se agregan como nuevas: duplicarían la tarjeta.
        if claimed.contains(&index) || ambiguous_hwids.contains(gpu.key.hwid.as_str()) {
            continue;
        }
        let entry = GpuEntry {
            hwid: gpu.key.hwid.clone(),
            pci: gpu.key.pci.clone(),
            name: gpu.name.clone(),
            kind: gpu.kind,
            enabled: false,
        };
        result.push(resolved(entry, MatchStatus::New, Some(gpu)));
    }
    result
}

pub fn reconcile_hierarchy(
    stored: &[GpuEntry],
    inventory: &[GpuIdentity],
    policy: NewGpuPolicy,
) -> (Vec<GpuEntry>, Vec<HierarchyEvent>) {
    let mut list = Vec::new();
    let mut events = Vec::new();
    for gpu in match_hierarchy(stored, inventory) {
        let mut entry = gpu.entry;
        match gpu.status {
            MatchStatus::Matched => {}
            MatchStatus::Moved => events.push(HierarchyEvent::Moved(entry.key())),
            MatchStatus::Absent => events.push(HierarchyEvent::Removed(entry.key())),
            MatchStatus::Ambiguous => events.push(HierarchyEvent::Ambiguous(entry.key())),
            MatchStatus::New => {
                entry.enabled = entry.kind == GpuKind::Discrete && policy == NewGpuPolicy::Enabled;
                events.push(HierarchyEvent::Added(entry.key()));
            }
        }
        list.push(entry);
    }
    (list, events)
}

pub fn parse_child_output(json: &str) -> Result<ChildProbeOutput, String> {
    serde_json::from_str(json.trim()).map_err(|e| format!("salida de la sonda de GPUs no válida: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Valores medidos en el PC de referencia (spec de jerarquía §1 y §5).
    const RX_LUID: u64 = 0x1685a;
    const IGPU_LUID: u64 = 0x16a2c;
    const PHANTOM_LUID: u64 = 0x2764f;
    const BASIC_LUID: u64 = 0x1_0000;
    const R9700_LUID: u64 = 0x18f00;
    const RX_HWID: &str = "1002:747e:2427148c";
    const IGPU_HWID: &str = "1002:164e:88771043";
    const R9700_HWID: &str = "1002:7551:04ee1002";

    fn raw(luid: u64, name: &str, ids: (u32, u32, u32), kmt_type: u32, bus: u32, uma: bool, total_mb: u64) -> RawDxgiAdapter {
        let marks = kernel_marks(Some(kmt_type), Some((bus, 0, 0)));
        RawDxgiAdapter {
            luid,
            name: name.into(),
            vendor_id: ids.0,
            device_id: ids.1,
            subsys_id: ids.2,
            total_mb,
            is_software: marks.software,
            phantom: marks.phantom,
            pci: marks.pci,
            uma,
        }
    }

    fn rx(bus: u32) -> RawDxgiAdapter {
        raw(RX_LUID, "AMD Radeon RX 7800 XT", (0x1002, 0x747e, 0x2427148c), 0x230b, bus, false, 16368)
    }

    fn igpu() -> RawDxgiAdapter {
        raw(IGPU_LUID, "AMD Radeon(TM) Graphics", (0x1002, 0x164e, 0x88771043), 0x2303, 15, true, 16384)
    }

    fn phantom() -> RawDxgiAdapter {
        raw(PHANTOM_LUID, "AMD Radeon RX 7800 XT", (0x1002, 0x747e, 0x2427148c), 0x342, KMT_NO_BUS, false, 16177)
    }

    fn basic_render() -> RawDxgiAdapter {
        raw(BASIC_LUID, "Microsoft Basic Render Driver", (0x1414, 0x008c, 0), 0x105, KMT_NO_BUS, false, 0)
    }

    fn r9700(bus: u32) -> RawDxgiAdapter {
        raw(R9700_LUID, "AMD Radeon AI PRO R9700", (0x1002, 0x7551, 0x04ee1002), 0x230b, bus, false, 32624)
    }

    fn dxgi_today() -> Vec<RawDxgiAdapter> {
        vec![igpu(), rx(3), phantom(), basic_render()]
    }

    fn hip_today() -> Vec<RawHipDevice> {
        vec![
            RawHipDevice { index: 0, pci_id: "0000:03:00.0".into(), gcn_arch: "gfx1101".into() },
            RawHipDevice { index: 1, pci_id: "0000:0F:00.0".into(), gcn_arch: "gfx1036:xnack-".into() },
        ]
    }

    fn vulkan_today() -> Vec<RawVulkanDevice> {
        vec![RawVulkanDevice { index: 0, luid: IGPU_LUID }, RawVulkanDevice { index: 1, luid: RX_LUID }]
    }

    fn dxgi_with_r9700() -> Vec<RawDxgiAdapter> {
        vec![igpu(), r9700(3), rx(4), phantom(), basic_render()]
    }

    fn hip_with_r9700() -> Vec<RawHipDevice> {
        vec![
            RawHipDevice { index: 0, pci_id: "0000:03:00.0".into(), gcn_arch: "gfx1201".into() },
            RawHipDevice { index: 1, pci_id: "04:00.0".into(), gcn_arch: "gfx1101:sramecc-:xnack-".into() },
            RawHipDevice { index: 2, pci_id: "0000:0f:00.0".into(), gcn_arch: "gfx1036".into() },
        ]
    }

    fn vulkan_with_r9700() -> Vec<RawVulkanDevice> {
        vec![
            RawVulkanDevice { index: 0, luid: IGPU_LUID },
            RawVulkanDevice { index: 1, luid: R9700_LUID },
            RawVulkanDevice { index: 2, luid: RX_LUID },
        ]
    }

    fn supported() -> HashSet<String> {
        HashSet::from(["gfx1101".to_string(), "gfx1201".to_string()])
    }

    fn find<'a>(merged: &'a [GpuIdentity], hwid: &str) -> &'a GpuIdentity {
        merged.iter().find(|g| g.key.hwid == hwid).expect("identidad presente")
    }

    fn entry(hwid: &str, pci: &str, name: &str, kind: GpuKind, enabled: bool) -> GpuEntry {
        GpuEntry { hwid: hwid.into(), pci: Some(pci.into()), name: name.into(), kind, enabled }
    }

    fn stored_today() -> Vec<GpuEntry> {
        vec![
            entry(RX_HWID, "0000:03:00.0", "AMD Radeon RX 7800 XT", GpuKind::Discrete, true),
            entry(IGPU_HWID, "0000:0f:00.0", "AMD Radeon(TM) Graphics", GpuKind::Integrated, false),
        ]
    }

    fn identity(hwid: &str, pci: &str, kind: GpuKind, luid: u64, hip: Option<u32>) -> GpuIdentity {
        GpuIdentity {
            key: GpuKey { hwid: hwid.into(), pci: Some(pci.into()) },
            name: format!("GPU {hwid}"),
            kind,
            luid,
            hip_index: hip,
            vulkan_index: Some(luid as u32),
            real_memory_mb: Some(16368),
            rocm_usable: hip.is_some(),
        }
    }

    // --- classify ---

    #[test]
    fn kernel_marks_from_measured_adapter_types() {
        // 0x230b = 7800 XT discreta, 0x2303 = integrada, 0x342 = pantalla virtual, 0x105 = Basic Render
        assert_eq!(kernel_marks(Some(0x230b), Some((3, 0, 0))), KernelMarks { phantom: false, software: false, pci: Some("0000:03:00.0".into()) });
        assert_eq!(kernel_marks(Some(0x2303), Some((15, 0, 0))), KernelMarks { phantom: false, software: false, pci: Some("0000:0f:00.0".into()) });
        assert!(kernel_marks(Some(0x342), Some((3, 0, 0))).phantom, "IndirectDisplayDevice sin RenderSupported");
        assert!(kernel_marks(Some(0x105), None).software);
        assert!(!kernel_marks(Some(0x105), None).phantom, "Basic Render renderiza: se descarta por software");
    }

    #[test]
    fn kernel_marks_without_a_pci_bus_is_phantom() {
        let marks = kernel_marks(Some(0x230b), Some((KMT_NO_BUS, 0, 0)));
        assert!(marks.phantom);
        assert_eq!(marks.pci, None);
    }

    #[test]
    fn kernel_marks_stay_neutral_when_unreadable() {
        assert_eq!(kernel_marks(None, None), KernelMarks::default());
        assert_eq!(kernel_marks(None, Some((4, 0, 1))).pci.as_deref(), Some("0000:04:00.1"));
    }

    #[test]
    fn classify_real_adapters() {
        assert_eq!(classify_adapter(&rx(3)), GpuKind::Discrete);
        assert_eq!(classify_adapter(&igpu()), GpuKind::Integrated);
        assert!(!is_phantom_adapter(&rx(3)));
        assert!(!is_phantom_adapter(&igpu()));
        assert!(is_phantom_adapter(&phantom()));
        assert!(is_phantom_adapter(&basic_render()));
        assert!(is_phantom_adapter(&rx(KMT_NO_BUS)));
    }

    #[test]
    fn idd_sample_driver_is_phantom_even_without_kernel_marks() {
        let mut idd = rx(3);
        idd.name = "IddSampleDriver Device".into();
        assert!(is_phantom_adapter(&idd));
    }

    #[test]
    fn hwid_is_lowercase_hex_with_fixed_width() {
        assert_eq!(hwid(0x1002, 0x747E, 0x2427148C), RX_HWID);
        assert_eq!(hwid(0x1414, 0x8c, 0), "1414:008c:00000000");
    }

    #[test]
    fn pci_ids_are_normalized() {
        assert_eq!(normalize_pci("0000:03:00.0").as_deref(), Some("0000:03:00.0"));
        assert_eq!(normalize_pci(" 0000:0F:00.0 ").as_deref(), Some("0000:0f:00.0"));
        assert_eq!(normalize_pci("04:00.0").as_deref(), Some("0000:04:00.0"));
        assert_eq!(normalize_pci("0:3:0.1").as_deref(), Some("0000:03:00.1"));
        assert_eq!(normalize_pci(""), None);
        assert_eq!(normalize_pci("0000:zz:00.0"), None);
        assert_eq!(normalize_pci("0000:03:00"), None);
        assert_eq!(normalize_pci("1:2:3:4.0"), None);
    }

    #[test]
    fn gfx_target_drops_feature_suffixes() {
        assert_eq!(gfx_target("gfx1101:sramecc-:xnack-"), "gfx1101");
        assert_eq!(gfx_target("gfx1201"), "gfx1201");
        assert_eq!(gfx_target(" gfx1036 "), "gfx1036");
    }

    // --- merge ---

    #[test]
    fn merge_today_keeps_one_identity_per_card() {
        let merged = merge_inventory(&dxgi_today(), &hip_today(), &vulkan_today(), &supported());
        assert_eq!(merged.len(), 2, "sin pantalla virtual ni Basic Render");
        let rx = find(&merged, RX_HWID);
        assert_eq!(rx.key.pci.as_deref(), Some("0000:03:00.0"));
        assert_eq!((rx.luid, rx.kind), (RX_LUID, GpuKind::Discrete));
        assert_eq!((rx.hip_index, rx.vulkan_index), (Some(0), Some(1)));
        assert_eq!((rx.rocm_usable, rx.real_memory_mb), (true, Some(16368)));
        let igpu = find(&merged, IGPU_HWID);
        assert_eq!(igpu.kind, GpuKind::Integrated);
        assert_eq!((igpu.hip_index, igpu.vulkan_index), (Some(1), Some(0)));
        assert!(!igpu.rocm_usable, "gfx1036 no está en el mapa de ROCm de Ollama");
    }

    #[test]
    fn merge_with_r9700_shifted_buses() {
        let merged = merge_inventory(&dxgi_with_r9700(), &hip_with_r9700(), &vulkan_with_r9700(), &supported());
        assert_eq!(merged.len(), 3);
        let r9700 = find(&merged, R9700_HWID);
        assert_eq!(r9700.key.pci.as_deref(), Some("0000:03:00.0"));
        assert_eq!((r9700.hip_index, r9700.vulkan_index, r9700.rocm_usable), (Some(0), Some(1), true));
        let rx = find(&merged, RX_HWID);
        assert_eq!(rx.key.pci.as_deref(), Some("0000:04:00.0"));
        assert_eq!((rx.hip_index, rx.vulkan_index, rx.rocm_usable), (Some(1), Some(2), true));
        assert_eq!(find(&merged, IGPU_HWID).hip_index, Some(2));
    }

    #[test]
    fn merge_without_rocm_map_trusts_only_discrete_hip_devices() {
        let merged = merge_inventory(&dxgi_today(), &hip_today(), &vulkan_today(), &HashSet::new());
        assert!(find(&merged, RX_HWID).rocm_usable);
        assert!(!find(&merged, IGPU_HWID).rocm_usable);
    }

    #[test]
    fn merge_without_child_probes_leaves_indices_unknown() {
        let merged = merge_inventory(&dxgi_today(), &[], &[], &HashSet::new());
        assert_eq!(merged.len(), 2);
        assert!(merged.iter().all(|g| g.hip_index.is_none() && g.vulkan_index.is_none() && !g.rocm_usable));
    }

    #[test]
    fn merge_ignores_duplicate_luids_and_unknown_memory() {
        let mut no_memory = igpu();
        no_memory.total_mb = 0;
        let merged = merge_inventory(&[no_memory.clone(), no_memory], &[], &[], &HashSet::new());
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].real_memory_mb, None);
    }

    #[test]
    fn merge_without_pci_does_not_cross_hip() {
        let mut no_pci = rx(3);
        no_pci.pci = None;
        let merged = merge_inventory(&[no_pci], &hip_today(), &vulkan_today(), &HashSet::new());
        assert_eq!((merged[0].hip_index, merged[0].vulkan_index), (None, Some(1)));
    }

    // --- match_hierarchy ---

    #[test]
    fn match_exact_keeps_entries_and_attaches_indices() {
        let inventory = merge_inventory(&dxgi_today(), &hip_today(), &vulkan_today(), &supported());
        let resolved = match_hierarchy(&stored_today(), &inventory);
        assert_eq!(resolved.len(), 2);
        assert_eq!(resolved[0].status, MatchStatus::Matched);
        assert_eq!(resolved[0].entry, stored_today()[0]);
        assert_eq!((resolved[0].hip_index, resolved[0].vulkan_index, resolved[0].rocm_usable), (Some(0), Some(1), true));
        assert_eq!(resolved[0].real_memory_mb, Some(16368));
        assert_eq!(resolved[1].status, MatchStatus::Matched);
        assert!(!resolved[1].entry.enabled);
    }

    #[test]
    fn match_moved_bus_updates_pci_when_hwid_is_unique() {
        let inventory = merge_inventory(&dxgi_with_r9700(), &hip_with_r9700(), &vulkan_with_r9700(), &supported());
        let resolved = match_hierarchy(&stored_today(), &inventory);
        assert_eq!(resolved[0].status, MatchStatus::Moved);
        assert_eq!(resolved[0].entry.pci.as_deref(), Some("0000:04:00.0"));
        assert_eq!(resolved[0].hip_index, Some(1));
        assert!(resolved[0].entry.enabled);
        assert_eq!(resolved[1].status, MatchStatus::Matched);
        assert_eq!(resolved[2].status, MatchStatus::New);
        assert_eq!(resolved[2].entry.hwid, R9700_HWID);
    }

    #[test]
    fn match_twins_that_moved_are_ambiguous() {
        let stored = vec![entry(RX_HWID, "0000:03:00.0", "RX", GpuKind::Discrete, true)];
        let inventory = vec![
            identity(RX_HWID, "0000:04:00.0", GpuKind::Discrete, 1, Some(0)),
            identity(RX_HWID, "0000:05:00.0", GpuKind::Discrete, 2, Some(1)),
        ];
        let resolved = match_hierarchy(&stored, &inventory);
        assert_eq!(resolved.len(), 1, "las gemelas sin confirmar no se agregan como nuevas");
        assert_eq!(resolved[0].status, MatchStatus::Ambiguous);
        assert_eq!(resolved[0].entry, stored[0]);
        assert_eq!((resolved[0].hip_index, resolved[0].vulkan_index, resolved[0].rocm_usable), (None, None, false));
    }

    #[test]
    fn match_twin_at_its_own_bus_matches_and_the_other_is_new() {
        let stored = vec![entry(RX_HWID, "0000:03:00.0", "RX", GpuKind::Discrete, true)];
        let inventory = vec![
            identity(RX_HWID, "0000:03:00.0", GpuKind::Discrete, 1, Some(0)),
            identity(RX_HWID, "0000:04:00.0", GpuKind::Discrete, 2, Some(1)),
        ];
        let resolved = match_hierarchy(&stored, &inventory);
        assert_eq!(resolved.iter().map(|r| r.status).collect::<Vec<_>>(), vec![MatchStatus::Matched, MatchStatus::New]);
        assert_eq!(resolved[1].entry.pci.as_deref(), Some("0000:04:00.0"));
    }

    #[test]
    fn match_two_stored_twins_competing_for_one_card_are_ambiguous() {
        let stored = vec![
            entry(RX_HWID, "0000:03:00.0", "RX a", GpuKind::Discrete, true),
            entry(RX_HWID, "0000:04:00.0", "RX b", GpuKind::Discrete, true),
        ];
        let inventory = vec![identity(RX_HWID, "0000:05:00.0", GpuKind::Discrete, 1, Some(0))];
        let resolved = match_hierarchy(&stored, &inventory);
        assert_eq!(resolved.len(), 2);
        assert!(resolved.iter().all(|r| r.status == MatchStatus::Ambiguous));
    }

    #[test]
    fn match_absent_keeps_its_rank() {
        let inventory = merge_inventory(&[igpu()], &[], &[], &HashSet::new());
        let resolved = match_hierarchy(&stored_today(), &inventory);
        assert_eq!(resolved[0].status, MatchStatus::Absent);
        assert_eq!(resolved[0].entry, stored_today()[0]);
        assert_eq!((resolved[0].hip_index, resolved[0].real_memory_mb), (None, None));
        assert_eq!(resolved[1].status, MatchStatus::Matched);
    }

    #[test]
    fn match_new_goes_last_and_unmarked() {
        let inventory = merge_inventory(&dxgi_today(), &hip_today(), &vulkan_today(), &supported());
        let resolved = match_hierarchy(&[], &inventory);
        assert_eq!(resolved.len(), 2);
        assert!(resolved.iter().all(|r| r.status == MatchStatus::New && !r.entry.enabled));
        assert_eq!(resolved[0].entry.hwid, IGPU_HWID, "en el orden del inventario");
        assert_eq!(resolved[0].entry.kind, GpuKind::Integrated);
        assert_eq!(resolved[0].vulkan_index, Some(0));
    }

    // --- reconcile_hierarchy ---

    #[test]
    fn reconcile_adds_r9700_enabled_with_enabled_policy() {
        let inventory = merge_inventory(&dxgi_with_r9700(), &hip_with_r9700(), &vulkan_with_r9700(), &supported());
        let (list, events) = reconcile_hierarchy(&stored_today(), &inventory, NewGpuPolicy::Enabled);
        assert_eq!(list.len(), 3);
        assert_eq!(list[0].pci.as_deref(), Some("0000:04:00.0"));
        assert_eq!(list[1], stored_today()[1]);
        assert_eq!((list[2].hwid.as_str(), list[2].kind, list[2].enabled), (R9700_HWID, GpuKind::Discrete, true));
        assert_eq!(list[2].name, "AMD Radeon AI PRO R9700");
        assert_eq!(
            events,
            vec![
                HierarchyEvent::Moved(GpuKey { hwid: RX_HWID.into(), pci: Some("0000:04:00.0".into()) }),
                HierarchyEvent::Added(GpuKey { hwid: R9700_HWID.into(), pci: Some("0000:03:00.0".into()) }),
            ]
        );
    }

    #[test]
    fn reconcile_adds_r9700_disabled_with_disabled_policy() {
        let inventory = merge_inventory(&dxgi_with_r9700(), &hip_with_r9700(), &vulkan_with_r9700(), &supported());
        let (list, _) = reconcile_hierarchy(&stored_today(), &inventory, NewGpuPolicy::Disabled);
        assert!(!list[2].enabled);
    }

    #[test]
    fn reconcile_never_marks_a_new_integrated() {
        let inventory = merge_inventory(&dxgi_today(), &[], &[], &HashSet::new());
        let stored = vec![stored_today()[0].clone()];
        let (list, events) = reconcile_hierarchy(&stored, &inventory, NewGpuPolicy::Enabled);
        assert_eq!(list.len(), 2);
        assert_eq!((list[1].kind, list[1].enabled), (GpuKind::Integrated, false));
        assert_eq!(events, vec![HierarchyEvent::Added(GpuKey { hwid: IGPU_HWID.into(), pci: Some("0000:0f:00.0".into()) })]);
    }

    #[test]
    fn reconcile_keeps_absent_and_ambiguous_entries_unchanged() {
        let stored = vec![
            entry(R9700_HWID, "0000:03:00.0", "R9700", GpuKind::Discrete, true),
            entry(RX_HWID, "0000:03:00.0", "RX", GpuKind::Discrete, true),
        ];
        let inventory = vec![
            identity(RX_HWID, "0000:04:00.0", GpuKind::Discrete, 1, Some(0)),
            identity(RX_HWID, "0000:05:00.0", GpuKind::Discrete, 2, Some(1)),
        ];
        let (list, events) = reconcile_hierarchy(&stored, &inventory, NewGpuPolicy::Enabled);
        assert_eq!(list, stored);
        assert_eq!(
            events,
            vec![
                HierarchyEvent::Removed(GpuKey { hwid: R9700_HWID.into(), pci: Some("0000:03:00.0".into()) }),
                HierarchyEvent::Ambiguous(GpuKey { hwid: RX_HWID.into(), pci: Some("0000:03:00.0".into()) }),
            ]
        );
    }

    #[test]
    fn reconcile_without_changes_has_no_events() {
        let inventory = merge_inventory(&dxgi_today(), &hip_today(), &vulkan_today(), &supported());
        let (list, events) = reconcile_hierarchy(&stored_today(), &inventory, NewGpuPolicy::Enabled);
        assert_eq!(list, stored_today());
        assert!(events.is_empty());
    }

    // --- salida del hijo ---

    #[test]
    fn child_output_round_trips_and_tolerates_missing_fields() {
        let output = ChildProbeOutput { hip: hip_today(), vulkan: vulkan_today(), errors: vec!["x".into()] };
        let json = serde_json::to_string(&output).unwrap();
        assert_eq!(parse_child_output(&json).unwrap(), output);
        assert_eq!(parse_child_output("{}").unwrap(), ChildProbeOutput::default());
        assert!(parse_child_output("no es json").is_err());
    }

    #[test]
    fn events_serialize_with_kind_and_key() {
        let event = HierarchyEvent::Added(GpuKey { hwid: RX_HWID.into(), pci: None });
        assert_eq!(
            serde_json::to_value(event).unwrap(),
            serde_json::json!({"kind": "added", "key": {"hwid": RX_HWID, "pci": null}})
        );
    }
}
