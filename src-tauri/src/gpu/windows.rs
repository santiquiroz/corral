use super::inventory::{is_phantom_adapter, KernelMarks, RawDxgiAdapter};
use super::{is_real_adapter, pdh_names, AdapterInfo, GpuProbe, GpuReading, ProcEngineReading};
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock, PoisonError};
use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE,
};
use windows::Win32::System::Performance::{
    PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData, PdhGetFormattedCounterArrayW,
    PdhOpenQueryW, PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE, PDH_FMT_LARGE, PDH_HCOUNTER, PDH_HQUERY,
    PDH_MORE_DATA,
};

const ADAPTER_USED: &str = r"\GPU Adapter Memory(*)\Dedicated Usage";
const PROCESS_DEDICATED: &str = r"\GPU Process Memory(*)\Dedicated Usage";
const PROCESS_SHARED: &str = r"\GPU Process Memory(*)\Shared Usage";
const ENGINE_UTILIZATION: &str = r"\GPU Engine(*)\Utilization Percentage";

pub struct WindowsGpuProbe;

impl GpuProbe for WindowsGpuProbe {
    fn read(&self) -> Result<GpuReading, String> {
        let adapters = enumerate_adapters()?;
        let totals: HashMap<u64, u64> = adapters.iter().map(|a| (a.luid, a.total_mb)).collect();
        let used = read_counter_array(ADAPTER_USED)?;
        let dedicated = read_counter_array(PROCESS_DEDICATED)?;
        let shared = read_counter_array(PROCESS_SHARED)?;
        Ok(GpuReading {
            adapter_used_mb: pdh_names::adapter_usage(&used),
            processes: pdh_names::aggregate_processes(&dedicated, &shared, &totals),
            engines: read_engines(),
            adapters,
        })
    }
}

struct EngineCounter {
    query: usize,
    counter: usize,
}

impl EngineCounter {
    fn open() -> Result<Self, String> {
        let mut query = PDH_HQUERY::default();
        check(unsafe { PdhOpenQueryW(PCWSTR::null(), 0, &mut query) }, "PdhOpenQueryW")?;
        let mut result = Self { query: query.0 as usize, counter: 0 };
        let mut counter = PDH_HCOUNTER::default();
        check(unsafe { PdhAddEnglishCounterW(query, &HSTRING::from(ENGINE_UTILIZATION), 0, &mut counter) }, "PdhAddEnglishCounterW")?;
        result.counter = counter.0 as usize;
        check(unsafe { PdhCollectQueryData(query) }, "PdhCollectQueryData")?;
        Ok(result)
    }

    fn read(&self) -> Result<Vec<(String, f64)>, String> {
        let query = PDH_HQUERY(self.query as *mut _);
        check(unsafe { PdhCollectQueryData(query) }, "PdhCollectQueryData")?;
        unsafe { read_engine_array(PDH_HCOUNTER(self.counter as *mut _)) }
    }
}

impl Drop for EngineCounter {
    fn drop(&mut self) {
        unsafe { PdhCloseQuery(PDH_HQUERY(self.query as *mut _)) };
    }
}

fn read_engines() -> Vec<ProcEngineReading> {
    static COUNTER: OnceLock<Mutex<Option<EngineCounter>>> = OnceLock::new();
    let mut counter = COUNTER.get_or_init(Default::default).lock().unwrap_or_else(PoisonError::into_inner);
    let Some(open) = counter.as_ref() else {
        // Los contadores de porcentaje necesitan una muestra previa de otro tick.
        *counter = EngineCounter::open().ok();
        return Vec::new();
    };
    match open.read() {
        Ok(samples) => pdh_names::aggregate_engines(&samples),
        Err(_) => {
            *counter = None;
            Vec::new()
        }
    }
}

unsafe fn read_engine_array(counter: PDH_HCOUNTER) -> Result<Vec<(String, f64)>, String> {
    let (mut size, mut count) = (0u32, 0u32);
    let status = PdhGetFormattedCounterArrayW(counter, PDH_FMT_DOUBLE, &mut size, &mut count, None);
    if status == 0 {
        return Ok(Vec::new());
    }
    if status != PDH_MORE_DATA {
        return Err(format!("PdhGetFormattedCounterArrayW: 0x{status:08x}"));
    }
    let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
    let items = buffer.as_mut_ptr().cast::<PDH_FMT_COUNTERVALUE_ITEM_W>();
    check(PdhGetFormattedCounterArrayW(counter, PDH_FMT_DOUBLE, &mut size, &mut count, Some(items)), "PdhGetFormattedCounterArrayW")?;
    Ok(std::slice::from_raw_parts(items, count as usize).iter()
        .filter(|item| pdh_names::is_valid_sample(item.FmtValue.CStatus))
        .map(|item| (item.szName.to_string().unwrap_or_default(), item.FmtValue.Anonymous.doubleValue))
        .collect())
}

fn enumerate_adapters() -> Result<Vec<AdapterInfo>, String> {
    Ok(enumerate_raw_adapters()?.iter().filter_map(to_adapter_info).collect())
}

/// Adaptador visible en Estado: real según DXGI y sin marcas de fantasma del kernel,
/// así la pantalla virtual que DXGI llama "AMD Radeon RX 7800 XT" no se duplica.
pub fn to_adapter_info(raw: &RawDxgiAdapter) -> Option<AdapterInfo> {
    (is_real_adapter(&raw.name, raw.total_mb, raw.is_software) && !is_phantom_adapter(raw)).then(|| AdapterInfo {
        luid: raw.luid,
        name: raw.name.clone(),
        total_mb: raw.total_mb,
        uma: raw.uma,
    })
}

/// Marcas que no cambian mientras exista el LUID. Se leen una vez por adaptador y
/// sesión: D3D12 no se toca en cada tick del poller.
#[derive(Debug, Clone, Default)]
struct AdapterMarks {
    kernel: KernelMarks,
    uma: bool,
}

fn marks_cache() -> &'static Mutex<HashMap<u64, AdapterMarks>> {
    static CACHE: OnceLock<Mutex<HashMap<u64, AdapterMarks>>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// Enumeración DXGI con identidad de hardware, marcas del kernel y UMA.
pub fn enumerate_raw_adapters() -> Result<Vec<RawDxgiAdapter>, String> {
    let factory: IDXGIFactory1 =
        unsafe { CreateDXGIFactory1() }.map_err(|e| format!("DXGI: {e}"))?;
    let mut cache = marks_cache().lock().unwrap_or_else(PoisonError::into_inner);
    let mut adapters = Vec::new();
    let mut index = 0;
    while let Ok(adapter) = unsafe { factory.EnumAdapters1(index) } {
        index += 1;
        let desc = unsafe { adapter.GetDesc1() }.map_err(|e| format!("DXGI GetDesc1: {e}"))?;
        let name = String::from_utf16_lossy(&desc.Description)
            .trim_end_matches('\0')
            .to_string();
        let total_mb = desc.DedicatedVideoMemory as u64 / (1024 * 1024);
        let dxgi_software = desc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0;
        let (low, high) = (desc.AdapterLuid.LowPart, desc.AdapterLuid.HighPart);
        let luid = pdh_names::luid_key(high, low);
        let marks = cache
            .entry(luid)
            .or_insert_with(|| read_marks(&adapter, low, high, dxgi_software))
            .clone();
        adapters.push(RawDxgiAdapter {
            luid,
            name,
            vendor_id: desc.VendorId,
            device_id: desc.DeviceId,
            subsys_id: desc.SubSysId,
            total_mb,
            is_software: dxgi_software || marks.kernel.software,
            phantom: marks.kernel.phantom,
            pci: marks.kernel.pci,
            uma: marks.uma,
        });
    }
    let present: HashSet<u64> = adapters.iter().map(|a| a.luid).collect();
    cache.retain(|luid, _| present.contains(luid));
    Ok(adapters)
}

fn read_marks(adapter: &IDXGIAdapter1, low: u32, high: i32, dxgi_software: bool) -> AdapterMarks {
    let kernel = kmt::read_kernel_marks(low, high);
    // Ni la pantalla virtual ni Basic Render tienen arquitectura que consultar.
    let uma = if dxgi_software || kernel.software || kernel.phantom {
        false
    } else {
        d3d12::read_uma(adapter).unwrap_or(false)
    };
    AdapterMarks { kernel, uma }
}

/// D3DKMT desde gdi32.dll, con las estructuras de d3dkmthk.h declaradas aquí.
mod kmt {
    use crate::gpu::inventory::{kernel_marks, KernelMarks};
    use crate::gpu::win_ffi::Library;
    use std::ffi::c_void;

    // KMTQUERYADAPTERINFOTYPE
    const KMTQAITYPE_ADAPTERADDRESS: i32 = 6;
    const KMTQAITYPE_ADAPTERTYPE: i32 = 15;

    #[repr(C)]
    #[allow(dead_code)] // campos que solo lee el sistema
    struct OpenAdapterFromLuid {
        luid_low: u32,
        luid_high: i32,
        adapter: u32,
    }

    #[repr(C)]
    #[allow(dead_code)] // campos que solo lee el sistema
    struct QueryAdapterInfo {
        adapter: u32,
        kind: i32,
        data: *mut c_void,
        size: u32,
    }

    #[repr(C)]
    #[allow(dead_code)] // campos que solo lee el sistema
    struct CloseAdapter {
        adapter: u32,
    }

    type OpenFn = unsafe extern "system" fn(*mut OpenAdapterFromLuid) -> i32;
    type QueryFn = unsafe extern "system" fn(*const QueryAdapterInfo) -> i32;
    type CloseFn = unsafe extern "system" fn(*const CloseAdapter) -> i32;

    /// Si una consulta falla, su marca queda neutra (`kernel_marks` recibe `None`).
    pub fn read_kernel_marks(low: u32, high: i32) -> KernelMarks {
        let Some(gdi) = Library::system("gdi32.dll") else { return KernelMarks::default() };
        let functions = unsafe {
            (
                gdi.symbol::<OpenFn>("D3DKMTOpenAdapterFromLuid"),
                gdi.symbol::<QueryFn>("D3DKMTQueryAdapterInfo"),
                gdi.symbol::<CloseFn>("D3DKMTCloseAdapter"),
            )
        };
        let (Some(open), Some(query), Some(close)) = functions else { return KernelMarks::default() };
        let mut request = OpenAdapterFromLuid { luid_low: low, luid_high: high, adapter: 0 };
        if unsafe { open(&mut request) } < 0 {
            return KernelMarks::default();
        }
        let adapter_type = unsafe { query_u32s::<1>(query, request.adapter, KMTQAITYPE_ADAPTERTYPE) }.map(|[value]| value);
        // D3DKMT_ADAPTERADDRESS = { BusNumber, DeviceNumber, FunctionNumber }
        let address = unsafe { query_u32s::<3>(query, request.adapter, KMTQAITYPE_ADAPTERADDRESS) }
            .map(|[bus, device, function]| (bus, device, function));
        unsafe { close(&CloseAdapter { adapter: request.adapter }) };
        kernel_marks(adapter_type, address)
    }

    unsafe fn query_u32s<const N: usize>(query: QueryFn, adapter: u32, kind: i32) -> Option<[u32; N]> {
        let mut data = [0u32; N];
        let info = QueryAdapterInfo { adapter, kind, data: data.as_mut_ptr().cast(), size: (N * 4) as u32 };
        (query(&info) >= 0).then_some(data)
    }
}

/// `D3D12_FEATURE_DATA_ARCHITECTURE.UMA` con d3d12.dll cargada a demanda y la
/// interfaz `ID3D12Device` llamada por su tabla virtual: solo hacen falta dos métodos.
mod d3d12 {
    use crate::gpu::win_ffi::Library;
    use std::ffi::c_void;
    use windows::core::Interface;
    use windows::Win32::Graphics::Dxgi::IDXGIAdapter1;

    #[repr(C)]
    #[allow(dead_code)] // campos que solo lee el sistema
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    const IID_ID3D12_DEVICE: Guid = Guid {
        data1: 0x189819f1,
        data2: 0x1db6,
        data3: 0x4b57,
        data4: [0xbe, 0x54, 0x18, 0x21, 0x33, 0x9b, 0x85, 0xf7],
    };
    const D3D_FEATURE_LEVEL_11_0: i32 = 0xb000;
    const D3D12_FEATURE_ARCHITECTURE: i32 = 1;
    // Posiciones en la vtable: IUnknown (0-2), ID3D12Object (3-6), ID3D12Device (7…).
    const VTABLE_RELEASE: usize = 2;
    const VTABLE_CHECK_FEATURE_SUPPORT: usize = 13;

    #[repr(C)]
    #[allow(dead_code)] // campos que solo lee el sistema
    #[derive(Default)]
    struct FeatureDataArchitecture {
        node_index: u32,
        tile_based_renderer: i32,
        uma: i32,
        cache_coherent_uma: i32,
    }

    type CreateDeviceFn = unsafe extern "system" fn(*mut c_void, i32, *const Guid, *mut *mut c_void) -> i32;
    type CheckFeatureSupportFn = unsafe extern "system" fn(*mut c_void, i32, *mut c_void, u32) -> i32;
    type ReleaseFn = unsafe extern "system" fn(*mut c_void) -> u32;

    pub fn read_uma(adapter: &IDXGIAdapter1) -> Option<bool> {
        let library = Library::system("d3d12.dll")?;
        let create = unsafe { library.symbol::<CreateDeviceFn>("D3D12CreateDevice") }?;
        let mut device: *mut c_void = std::ptr::null_mut();
        let status = unsafe { create(adapter.as_raw(), D3D_FEATURE_LEVEL_11_0, &IID_ID3D12_DEVICE, &mut device) };
        if status < 0 || device.is_null() {
            return None;
        }
        unsafe {
            let vtable = *(device as *const *const usize);
            let check: CheckFeatureSupportFn = std::mem::transmute(*vtable.add(VTABLE_CHECK_FEATURE_SUPPORT));
            let release: ReleaseFn = std::mem::transmute(*vtable.add(VTABLE_RELEASE));
            let mut data = FeatureDataArchitecture::default();
            let status = check(
                device,
                D3D12_FEATURE_ARCHITECTURE,
                (&mut data as *mut FeatureDataArchitecture).cast(),
                std::mem::size_of::<FeatureDataArchitecture>() as u32,
            );
            release(device);
            (status >= 0).then_some(data.uma != 0)
        }
    }
}

fn read_counter_array(path: &str) -> Result<Vec<(String, i64)>, String> {
    let mut query = PDH_HQUERY::default();
    check(
        unsafe { PdhOpenQueryW(PCWSTR::null(), 0, &mut query) },
        "PdhOpenQueryW",
    )?;
    let result = unsafe { collect_counter(query, path) };
    unsafe { PdhCloseQuery(query) };
    result
}

unsafe fn collect_counter(query: PDH_HQUERY, path: &str) -> Result<Vec<(String, i64)>, String> {
    let mut counter = PDH_HCOUNTER::default();
    check(
        PdhAddEnglishCounterW(query, &HSTRING::from(path), 0, &mut counter),
        "PdhAddEnglishCounterW",
    )?;
    check(PdhCollectQueryData(query), "PdhCollectQueryData")?;
    let (mut size, mut count) = (0u32, 0u32);
    let status = PdhGetFormattedCounterArrayW(counter, PDH_FMT_LARGE, &mut size, &mut count, None);
    if status == 0 {
        return Ok(Vec::new());
    }
    if status != PDH_MORE_DATA {
        return Err(format!("PdhGetFormattedCounterArrayW: 0x{status:08x}"));
    }
    // u64 asegura la alineación de 8 bytes de PDH_FMT_COUNTERVALUE_ITEM_W
    let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
    let items = buffer.as_mut_ptr() as *mut PDH_FMT_COUNTERVALUE_ITEM_W;
    check(
        PdhGetFormattedCounterArrayW(counter, PDH_FMT_LARGE, &mut size, &mut count, Some(items)),
        "PdhGetFormattedCounterArrayW",
    )?;
    let slice = std::slice::from_raw_parts(items, count as usize);
    Ok(slice
        .iter()
        .filter(|item| pdh_names::is_valid_sample(item.FmtValue.CStatus))
        .map(|item| {
            (
                item.szName.to_string().unwrap_or_default(),
                item.FmtValue.Anonymous.largeValue,
            )
        })
        .collect())
}

fn check(status: u32, what: &str) -> Result<(), String> {
    if status == 0 {
        Ok(())
    } else {
        Err(format!("{what}: 0x{status:08x}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::inventory::{kernel_marks, KMT_NO_BUS};

    fn raw(luid: u64, name: &str, kmt_type: u32, bus: u32, uma: bool, total_mb: u64) -> RawDxgiAdapter {
        let marks = kernel_marks(Some(kmt_type), Some((bus, 0, 0)));
        RawDxgiAdapter {
            luid,
            name: name.into(),
            vendor_id: 0x1002,
            device_id: 0x747e,
            subsys_id: 0x2427148c,
            total_mb,
            is_software: marks.software,
            phantom: marks.phantom,
            pci: marks.pci,
            uma,
        }
    }

    #[test]
    fn status_shows_one_7800_xt_and_the_integrated_as_uma() {
        let adapters = [
            raw(0x1685a, "AMD Radeon RX 7800 XT", 0x230b, 3, false, 16368),
            raw(0x2764f, "AMD Radeon RX 7800 XT", 0x342, KMT_NO_BUS, false, 16177),
            raw(0x16a2c, "AMD Radeon(TM) Graphics", 0x2303, 15, true, 16384),
            raw(0x1_0000, "Microsoft Basic Render Driver", 0x105, KMT_NO_BUS, false, 0),
        ];
        let visible: Vec<AdapterInfo> = adapters.iter().filter_map(to_adapter_info).collect();
        assert_eq!(
            visible,
            vec![
                AdapterInfo { luid: 0x1685a, name: "AMD Radeon RX 7800 XT".into(), total_mb: 16368, uma: false },
                AdapterInfo { luid: 0x16a2c, name: "AMD Radeon(TM) Graphics".into(), total_mb: 16384, uma: true },
            ]
        );
    }

    #[test]
    fn unreadable_kernel_marks_fall_back_to_the_name_filter() {
        let mut idd = raw(9, "IddSampleDriver Device", 0x230b, 3, false, 0);
        idd.phantom = false;
        assert_eq!(to_adapter_info(&idd), None);
        let mut real = raw(1, "AMD Radeon RX 7800 XT", 0x230b, 3, false, 16368);
        real.pci = None;
        assert!(to_adapter_info(&real).is_some());
    }
}
