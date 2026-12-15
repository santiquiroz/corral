//! Sondas reales del inventario (spec de jerarquía §5).
//!
//! DXGI + D3DKMT + D3D12 corren en proceso (`gpu/windows.rs`). HIP y Vulkan corren
//! en un hijo, `corral.exe --probe-gpus`, que imprime JSON y sale: si un runtime
//! se cuelga o aborta, cae el hijo y no Corral. El hijo no recibe variables que
//! filtren o reordenen dispositivos, así los índices salen sin filtrar.

use super::{parse_child_output, ChildProbeOutput, GpuIdentity};
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

pub const PROBE_FLAG: &str = "--probe-gpus";
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(15);

/// Variables que filtran dispositivos HIP en Windows (spec de jerarquía §6.6).
const FILTER_VARS: [&str; 4] = ["HIP_VISIBLE_DEVICES", "GPU_DEVICE_ORDINAL", "CUDA_VISIBLE_DEVICES", "ROCR_VISIBLE_DEVICES"];
const VK_LOADER_PREFIX: &str = "VK_LOADER_";
const HIP_DLL: &str = "amdhip64_7.dll";

pub fn is_probe_invocation(args: impl IntoIterator<Item = OsString>) -> bool {
    args.into_iter().skip(1).any(|arg| arg.to_str() == Some(PROBE_FLAG))
}

/// Nombres a quitar del entorno del hijo: los filtros de HIP y cualquier `VK_LOADER_*`.
pub fn env_vars_to_clear<'a>(present: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut names: Vec<String> = FILTER_VARS.iter().map(|name| name.to_string()).collect();
    names.extend(
        present
            .into_iter()
            .filter(|name| name.to_ascii_uppercase().starts_with(VK_LOADER_PREFIX))
            .map(str::to_string),
    );
    names
}

fn present_env_names() -> Vec<String> {
    std::env::vars_os().filter_map(|(name, _)| name.into_string().ok()).collect()
}

/// Rutas de `amdhip64_7.dll` en orden de preferencia: primero la copia de Ollama.
/// Si ninguna existe, se carga la de System32 por nombre.
pub fn hip_dll_candidates(local_app_data: Option<&Path>) -> Vec<PathBuf> {
    local_app_data
        .map(|base| base.join(r"Programs\Ollama\lib\ollama\rocm_v7_1").join(HIP_DLL))
        .into_iter()
        .collect()
}

/// Busca `gcnArchName` en una `hipDeviceProp_t` sin depender de su diseño, que
/// cambia entre versiones de HIP: es la primera cadena que empieza por `gfx`.
pub fn find_gcn_arch(props: &[u8]) -> Option<String> {
    (0..props.len()).find_map(|start| {
        let at_string_start = start == 0 || props[start - 1] == 0;
        if !at_string_start || !props[start..].starts_with(b"gfx") {
            return None;
        }
        let end = props[start..].iter().position(|byte| *byte == 0).map_or(props.len(), |len| start + len);
        let text = &props[start..end];
        text.iter().all(|byte| byte.is_ascii_graphic()).then(|| String::from_utf8_lossy(text).into_owned())
    })
}

/// `VkPhysicalDeviceIDProperties.deviceLUID` es un `LUID` de Windows en bytes.
pub fn vulkan_luid(bytes: [u8; 8]) -> u64 {
    let low = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let high = i32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    crate::gpu::pdh_names::luid_key(high, low)
}

/// Punto de entrada del hijo: sondea, imprime JSON y devuelve el código de salida.
pub fn run_child_probe() -> i32 {
    // Antes de cargar cualquier runtime: el cargador de Vulkan lee VK_LOADER_* al iniciar.
    for name in env_vars_to_clear(present_env_names().iter().map(String::as_str)) {
        std::env::remove_var(name);
    }
    let output = child_probe();
    let Ok(json) = serde_json::to_string(&output) else { return 1 };
    let mut stdout = std::io::stdout().lock();
    match writeln!(stdout, "{json}").and_then(|_| stdout.flush()) {
        Ok(()) => 0,
        Err(_) => 1,
    }
}

#[cfg(windows)]
fn child_probe() -> ChildProbeOutput {
    let mut errors = Vec::new();
    let hip = native::probe_hip(&mut errors);
    let vulkan = native::probe_vulkan(&mut errors);
    ChildProbeOutput { hip, vulkan, errors }
}

#[cfg(not(windows))]
fn child_probe() -> ChildProbeOutput {
    ChildProbeOutput { errors: vec!["sondas de GPU no disponibles en esta plataforma".into()], ..Default::default() }
}

/// Inventario completo: DXGI en proceso más HIP y Vulkan del hijo, con tope de 15 s.
pub fn probe_inventory() -> Result<Vec<GpuIdentity>, String> {
    #[cfg(windows)]
    {
        let dxgi = crate::gpu::windows::enumerate_raw_adapters()?;
        let child = run_probe_child(PROBE_TIMEOUT)?;
        if !child.errors.is_empty() {
            return Err(format!("Fallaron las sondas de GPUs: {}", child.errors.join("; ")));
        }
        let rocm_supported = crate::ollama_gpus::list_rocm_supported();
        Ok(super::merge_inventory(&dxgi, &child.hip, &child.vulkan, &rocm_supported))
    }
    #[cfg(not(windows))]
    {
        Err("inventario de GPUs no disponible en esta plataforma todavía".into())
    }
}

pub fn run_probe_child(timeout: Duration) -> Result<ChildProbeOutput, String> {
    let exe = std::env::current_exe().map_err(|e| format!("no se encontró corral.exe: {e}"))?;
    let mut command = Command::new(exe);
    command.arg(PROBE_FLAG).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    for name in env_vars_to_clear(present_env_names().iter().map(String::as_str)) {
        command.env_remove(name);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = command.spawn().map_err(|e| format!("no se pudo lanzar la sonda de GPUs: {e}"))?;
    let mut stdout = child.stdout.take().ok_or("la sonda de GPUs no tiene salida")?;
    // Se lee en otro hilo para que el hijo nunca se bloquee con la tubería llena.
    let reader = std::thread::spawn(move || {
        let mut text = String::new();
        stdout.read_to_string(&mut text).map(|_| text)
    });
    let status = wait_with_timeout(&mut child, timeout)?;
    let text = reader
        .join()
        .map_err(|_| "falló la lectura de la sonda de GPUs".to_string())?
        .map_err(|e| format!("falló la lectura de la sonda de GPUs: {e}"))?;
    if !status.success() {
        return Err(format!("la sonda de GPUs terminó con {status}"));
    }
    parse_child_output(&text)
}

fn wait_with_timeout(child: &mut Child, timeout: Duration) -> Result<ExitStatus, String> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("la sonda de GPUs no respondió en {} s", timeout.as_secs()));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => return Err(format!("no se pudo esperar a la sonda de GPUs: {e}")),
        }
    }
}

#[cfg(windows)]
mod native {
    use super::{find_gcn_arch, hip_dll_candidates, vulkan_luid, HIP_DLL};
    use crate::gpu::inventory::{RawHipDevice, RawVulkanDevice};
    use crate::gpu::win_ffi::Library;
    use std::ffi::{c_char, c_void, CStr};
    use std::path::PathBuf;

    type HipGetDeviceCount = unsafe extern "C" fn(*mut i32) -> i32;
    type HipDeviceGetPciBusId = unsafe extern "C" fn(*mut c_char, i32, i32) -> i32;
    type HipGetDeviceProperties = unsafe extern "C" fn(*mut c_void, i32) -> i32;

    /// Holgura sobre `sizeof(hipDeviceProp_tR0600)` (~1,5 KB) para que el runtime nunca escriba fuera.
    const HIP_PROPS_WORDS: usize = 2048;

    fn load_hip() -> Option<Library> {
        let local = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
        hip_dll_candidates(local.as_deref())
            .iter()
            .filter(|path| path.is_file())
            .find_map(|path| Library::at(path))
            .or_else(|| Library::system(HIP_DLL))
    }

    pub fn probe_hip(errors: &mut Vec<String>) -> Vec<RawHipDevice> {
        let Some(hip) = load_hip() else {
            errors.push(format!("HIP: no se encontró {HIP_DLL}"));
            return Vec::new();
        };
        let count_fn = unsafe { hip.symbol::<HipGetDeviceCount>("hipGetDeviceCount") };
        let bus_fn = unsafe { hip.symbol::<HipDeviceGetPciBusId>("hipDeviceGetPCIBusId") };
        // Desde HIP 6, `hipGetDeviceProperties` del encabezado es `hipGetDevicePropertiesR0600`.
        let props_fn = unsafe {
            hip.symbol::<HipGetDeviceProperties>("hipGetDevicePropertiesR0600")
                .or_else(|| hip.symbol::<HipGetDeviceProperties>("hipGetDeviceProperties"))
        };
        let (Some(count_fn), Some(bus_fn)) = (count_fn, bus_fn) else {
            errors.push("HIP: faltan exportaciones en la DLL".into());
            return Vec::new();
        };
        let mut count = 0i32;
        let status = unsafe { count_fn(&mut count) };
        if status != 0 {
            errors.push(format!("HIP: hipGetDeviceCount devolvió {status}"));
            return Vec::new();
        }
        let mut devices = Vec::new();
        for index in 0..count.max(0) {
            let mut bus = [0 as c_char; 64];
            let status = unsafe { bus_fn(bus.as_mut_ptr(), bus.len() as i32, index) };
            if status != 0 {
                errors.push(format!("HIP: hipDeviceGetPCIBusId({index}) devolvió {status}"));
                continue;
            }
            let pci_id = unsafe { CStr::from_ptr(bus.as_ptr()) }.to_string_lossy().into_owned();
            let gcn_arch = props_fn.and_then(|props_fn| gcn_arch(props_fn, index)).unwrap_or_default();
            devices.push(RawHipDevice { index: index as u32, pci_id, gcn_arch });
        }
        devices
    }

    fn gcn_arch(props_fn: HipGetDeviceProperties, index: i32) -> Option<String> {
        let mut props = vec![0u64; HIP_PROPS_WORDS];
        let status = unsafe { props_fn(props.as_mut_ptr().cast(), index) };
        if status != 0 {
            return None;
        }
        let bytes = unsafe { std::slice::from_raw_parts(props.as_ptr().cast::<u8>(), props.len() * 8) };
        find_gcn_arch(bytes)
    }

    const VK_STRUCTURE_TYPE_APPLICATION_INFO: i32 = 0;
    const VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO: i32 = 1;
    const VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2: i32 = 1_000_059_001;
    const VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_ID_PROPERTIES: i32 = 1_000_071_004;
    const VK_API_VERSION_1_1: u32 = (1 << 22) | (1 << 12);
    const VK_INCOMPLETE: i32 = 5;

    #[repr(C)]
    #[allow(dead_code)] // campos que solo lee el sistema
    struct VkApplicationInfo {
        s_type: i32,
        p_next: *const c_void,
        p_application_name: *const c_char,
        application_version: u32,
        p_engine_name: *const c_char,
        engine_version: u32,
        api_version: u32,
    }

    #[repr(C)]
    #[allow(dead_code)] // campos que solo lee el sistema
    struct VkInstanceCreateInfo {
        s_type: i32,
        p_next: *const c_void,
        flags: u32,
        p_application_info: *const VkApplicationInfo,
        enabled_layer_count: u32,
        pp_enabled_layer_names: *const *const c_char,
        enabled_extension_count: u32,
        pp_enabled_extension_names: *const *const c_char,
    }

    #[repr(C)]
    #[allow(dead_code)] // campos que solo lee el sistema
    struct VkPhysicalDeviceIdProperties {
        s_type: i32,
        p_next: *mut c_void,
        device_uuid: [u8; 16],
        driver_uuid: [u8; 16],
        device_luid: [u8; 8],
        device_node_mask: u32,
        device_luid_valid: u32,
    }

    #[repr(C)]
    #[allow(dead_code)] // campos que solo lee el sistema
    struct VkPhysicalDeviceProperties2 {
        s_type: i32,
        p_next: *mut c_void,
        // VkPhysicalDeviceProperties ocupa 824 bytes alineados a 8; 1 KB lo cubre.
        properties: [u64; 128],
    }

    type VkCreateInstance = unsafe extern "system" fn(*const VkInstanceCreateInfo, *const c_void, *mut *mut c_void) -> i32;
    type VkDestroyInstance = unsafe extern "system" fn(*mut c_void, *const c_void);
    type VkEnumeratePhysicalDevices = unsafe extern "system" fn(*mut c_void, *mut u32, *mut *mut c_void) -> i32;
    type VkGetPhysicalDeviceProperties2 = unsafe extern "system" fn(*mut c_void, *mut VkPhysicalDeviceProperties2);

    /// Vulkan con FFI propia sobre `vulkan-1.dll` (el cargador del sistema): las cuatro
    /// llamadas que hacen falta no justifican la dependencia `ash`. Requiere Vulkan 1.1
    /// (`vkGetPhysicalDeviceProperties2` en el núcleo), presente en todo driver actual.
    pub fn probe_vulkan(errors: &mut Vec<String>) -> Vec<RawVulkanDevice> {
        let Some(vulkan) = Library::system("vulkan-1.dll") else {
            errors.push("Vulkan: no se encontró vulkan-1.dll".into());
            return Vec::new();
        };
        let functions = unsafe {
            (
                vulkan.symbol::<VkCreateInstance>("vkCreateInstance"),
                vulkan.symbol::<VkDestroyInstance>("vkDestroyInstance"),
                vulkan.symbol::<VkEnumeratePhysicalDevices>("vkEnumeratePhysicalDevices"),
                vulkan.symbol::<VkGetPhysicalDeviceProperties2>("vkGetPhysicalDeviceProperties2"),
            )
        };
        let (Some(create), Some(destroy), Some(enumerate), Some(properties)) = functions else {
            errors.push("Vulkan: faltan exportaciones en vulkan-1.dll".into());
            return Vec::new();
        };
        let app = VkApplicationInfo {
            s_type: VK_STRUCTURE_TYPE_APPLICATION_INFO,
            p_next: std::ptr::null(),
            p_application_name: c"corral".as_ptr(),
            application_version: 0,
            p_engine_name: std::ptr::null(),
            engine_version: 0,
            api_version: VK_API_VERSION_1_1,
        };
        let info = VkInstanceCreateInfo {
            s_type: VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: 0,
            p_application_info: &app,
            enabled_layer_count: 0,
            pp_enabled_layer_names: std::ptr::null(),
            enabled_extension_count: 0,
            pp_enabled_extension_names: std::ptr::null(),
        };
        let mut instance: *mut c_void = std::ptr::null_mut();
        let status = unsafe { create(&info, std::ptr::null(), &mut instance) };
        if status != 0 || instance.is_null() {
            errors.push(format!("Vulkan: vkCreateInstance devolvió {status}"));
            return Vec::new();
        }
        let devices = unsafe { enumerate_devices(instance, enumerate, properties, errors) };
        unsafe { destroy(instance, std::ptr::null()) };
        devices
    }

    unsafe fn enumerate_devices(
        instance: *mut c_void,
        enumerate: VkEnumeratePhysicalDevices,
        properties: VkGetPhysicalDeviceProperties2,
        errors: &mut Vec<String>,
    ) -> Vec<RawVulkanDevice> {
        let mut count = 0u32;
        let status = enumerate(instance, &mut count, std::ptr::null_mut());
        if status != 0 {
            errors.push(format!("Vulkan: vkEnumeratePhysicalDevices devolvió {status}"));
            return Vec::new();
        }
        let mut handles = vec![std::ptr::null_mut::<c_void>(); count as usize];
        let status = enumerate(instance, &mut count, handles.as_mut_ptr());
        if status != 0 && status != VK_INCOMPLETE {
            errors.push(format!("Vulkan: vkEnumeratePhysicalDevices devolvió {status}"));
            return Vec::new();
        }
        handles.truncate(count as usize);
        let mut devices = Vec::new();
        for (index, handle) in handles.into_iter().enumerate() {
            let mut id = VkPhysicalDeviceIdProperties {
                s_type: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_ID_PROPERTIES,
                p_next: std::ptr::null_mut(),
                device_uuid: [0; 16],
                driver_uuid: [0; 16],
                device_luid: [0; 8],
                device_node_mask: 0,
                device_luid_valid: 0,
            };
            let mut props = VkPhysicalDeviceProperties2 {
                s_type: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2,
                p_next: (&mut id as *mut VkPhysicalDeviceIdProperties).cast(),
                properties: [0; 128],
            };
            properties(handle, &mut props);
            // Sin LUID válido no hay forma de cruzarlo con DXGI: se omite, pero el índice se conserva.
            if id.device_luid_valid != 0 {
                devices.push(RawVulkanDevice { index: index as u32, luid: vulkan_luid(id.device_luid) });
            }
        }
        devices
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::pdh_names::luid_key;

    #[test]
    fn probe_flag_is_detected_only_as_an_argument() {
        let args = |list: &[&str]| list.iter().map(OsString::from).collect::<Vec<_>>();
        assert!(is_probe_invocation(args(&["corral.exe", "--probe-gpus"])));
        assert!(is_probe_invocation(args(&["corral.exe", "--hidden", "--probe-gpus"])));
        assert!(!is_probe_invocation(args(&["corral.exe", "--hidden"])));
        assert!(!is_probe_invocation(args(&["--probe-gpus"])), "el primer argumento es el ejecutable");
    }

    #[test]
    fn child_env_drops_hip_filters_and_vulkan_loader_vars() {
        let names = env_vars_to_clear(["PATH", "VK_LOADER_DEVICE_ID_FILTER", "vk_loader_debug", "VK_ICD_FILENAMES"]);
        for expected in ["HIP_VISIBLE_DEVICES", "GPU_DEVICE_ORDINAL", "CUDA_VISIBLE_DEVICES", "ROCR_VISIBLE_DEVICES", "VK_LOADER_DEVICE_ID_FILTER", "vk_loader_debug"] {
            assert!(names.iter().any(|name| name == expected), "falta {expected}");
        }
        assert!(!names.iter().any(|name| name == "PATH" || name == "VK_ICD_FILENAMES"));
    }

    #[test]
    fn hip_dll_prefers_the_ollama_copy() {
        let candidates = hip_dll_candidates(Some(Path::new(r"C:\Users\u\AppData\Local")));
        assert_eq!(candidates, vec![PathBuf::from(r"C:\Users\u\AppData\Local\Programs\Ollama\lib\ollama\rocm_v7_1\amdhip64_7.dll")]);
        assert!(hip_dll_candidates(None).is_empty());
    }

    #[test]
    fn gcn_arch_is_found_anywhere_in_the_properties() {
        let mut props = vec![0u8; 512];
        props[..21].copy_from_slice(b"AMD Radeon RX 7800 XT");
        props[300..323].copy_from_slice(b"gfx1101:sramecc-:xnack-");
        assert_eq!(find_gcn_arch(&props).as_deref(), Some("gfx1101:sramecc-:xnack-"));
    }

    #[test]
    fn gcn_arch_ignores_text_that_does_not_start_a_string() {
        let mut props = vec![0u8; 64];
        props[..8].copy_from_slice(b"xgfx1101");
        assert_eq!(find_gcn_arch(&props), None);
        assert_eq!(find_gcn_arch(b"gfx1201"), Some("gfx1201".into()));
        assert_eq!(find_gcn_arch(&[]), None);
    }

    #[test]
    fn vulkan_luid_matches_the_dxgi_key() {
        let bytes = [0x5a, 0x68, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00];
        assert_eq!(vulkan_luid(bytes), 0x1685a);
        let high = [0x01, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff];
        assert_eq!(vulkan_luid(high), luid_key(-1, 1));
    }
}
