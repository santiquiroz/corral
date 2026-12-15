//! Carga dinámica de DLLs del sistema para las sondas de GPU.
//!
//! D3DKMT (gdi32), D3D12, HIP y Vulkan se resuelven en tiempo de ejecución: así no
//! se enlaza nada nuevo, Corral arranca aunque falte un runtime y d3d12.dll solo se
//! carga cuando aparece un adaptador nuevo.

use std::ffi::c_void;
use std::path::Path;

const LOAD_WITH_ALTERED_SEARCH_PATH: u32 = 0x0000_0008;
const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x0000_0800;

#[link(name = "kernel32")]
extern "system" {
    fn LoadLibraryExW(name: *const u16, file: *mut c_void, flags: u32) -> *mut c_void;
    fn GetProcAddress(module: *mut c_void, name: *const u8) -> *mut c_void;
}

/// Módulo cargado. No se descarga nunca: las DLLs del sistema se quedan en el
/// proceso igual que si estuvieran enlazadas, y el hijo de sondeo sale enseguida.
#[derive(Clone, Copy)]
pub struct Library(*mut c_void);

// El HMODULE es un valor del proceso, válido en cualquier hilo.
unsafe impl Send for Library {}
unsafe impl Sync for Library {}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

impl Library {
    /// DLL de System32 por nombre, sin buscar en el directorio actual ni en PATH.
    pub fn system(name: &str) -> Option<Library> {
        let name = wide(name);
        let handle = unsafe { LoadLibraryExW(name.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) };
        (!handle.is_null()).then_some(Library(handle))
    }

    /// DLL por ruta absoluta; sus dependencias se buscan junto a ella.
    pub fn at(path: &Path) -> Option<Library> {
        let name = wide(&path.to_string_lossy());
        let handle = unsafe { LoadLibraryExW(name.as_ptr(), std::ptr::null_mut(), LOAD_WITH_ALTERED_SEARCH_PATH) };
        (!handle.is_null()).then_some(Library(handle))
    }

    /// Dirección de una exportación. `T` debe ser el tipo de puntero a función correcto.
    ///
    /// # Safety
    /// `T` debe ser un puntero a función con la firma real de la exportación.
    pub unsafe fn symbol<T: Copy>(&self, name: &str) -> Option<T> {
        debug_assert_eq!(std::mem::size_of::<T>(), std::mem::size_of::<*mut c_void>());
        let mut bytes = name.as_bytes().to_vec();
        bytes.push(0);
        let address = GetProcAddress(self.0, bytes.as_ptr());
        if address.is_null() {
            None
        } else {
            Some(std::mem::transmute_copy::<*mut c_void, T>(&address))
        }
    }
}
