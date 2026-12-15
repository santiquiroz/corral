pub fn registry_args(name: &str, value: Option<&str>) -> Vec<String> {
    match value {
        Some(value) => ["add", "HKCU\\Environment", "/v", name, "/t", "REG_SZ", "/d", value, "/f"].into_iter().map(str::to_string).collect(),
        None => ["delete", "HKCU\\Environment", "/v", name, "/f"].into_iter().map(str::to_string).collect(),
    }
}

pub fn is_missing_delete(value: Option<&str>, output: &str) -> bool {
    if value.is_some() {
        return false;
    }
    let output = output.to_lowercase();
    ["unable to find", "no se ha encontrado", "no puede encontrar", "no se pudo encontrar", "no se encuentra", "no ha podido encontrar"].into_iter().any(|message| output.contains(message))
}

#[cfg(windows)]
fn persist_variable(name: &str, value: Option<&str>) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    let output = std::process::Command::new("reg")
        .args(registry_args(name, value))
        .creation_flags(0x0800_0000)
        .output().map_err(|e| format!("No se pudo guardar {name}: {e}"))?;
    let detail = format!("{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
    if output.status.success() || is_missing_delete(value, &detail) {
        return Ok(());
    }
    Err(format!("No se pudo guardar {name}: {}", detail.trim()))
}

/// Avisa a los procesos en ejecución de que cambió el entorno de usuario.
#[cfg(windows)]
pub fn broadcast_setting_change() {
    use std::ffi::c_void;

    type SendMessageTimeoutW = unsafe extern "system" fn(
        hwnd: *mut c_void,
        msg: u32,
        wparam: usize,
        lparam: *const u16,
        flags: u32,
        timeout_ms: u32,
        result: *mut usize,
    ) -> isize;

    const HWND_BROADCAST: *mut c_void = 0xffffusize as *mut c_void;
    const WM_SETTINGCHANGE: u32 = 0x001A;
    const SMTO_ABORTIFHUNG: u32 = 0x0002;

    let Some(user32) = crate::gpu::win_ffi::Library::system("user32.dll") else { return };
    // SAFETY: SendMessageTimeoutW tiene esta firma en user32.
    let Some(send) = (unsafe { user32.symbol::<SendMessageTimeoutW>("SendMessageTimeoutW") }) else { return };
    let mut environment: Vec<u16> = "Environment".encode_utf16().chain(std::iter::once(0)).collect();
    let mut result = 0usize;
    unsafe {
        send(
            HWND_BROADCAST,
            WM_SETTINGCHANGE,
            0,
            environment.as_mut_ptr(),
            SMTO_ABORTIFHUNG,
            5000,
            &mut result,
        );
    }
}

const LEGACY_INDEX_VARS: [&str; 4] = ["HIP_VISIBLE_DEVICES", "ROCR_VISIBLE_DEVICES", "CUDA_VISIBLE_DEVICES", "GGML_VK_VISIBLE_DEVICES"];

#[cfg(windows)]
fn read_user_variable(name: &str) -> Result<Option<String>, String> {
    use std::ffi::c_void;
    type RegGetValueW = unsafe extern "system" fn(*mut c_void, *const u16, *const u16, u32, *mut u32, *mut c_void, *mut u32) -> i32;
    let library = crate::gpu::win_ffi::Library::system("advapi32.dll").ok_or("No se pudo cargar advapi32.dll")?;
    let read = unsafe { library.symbol::<RegGetValueW>("RegGetValueW") }.ok_or("No se pudo leer HKCU\\Environment")?;
    let key = 0x80000001u32 as i32 as isize as *mut c_void;
    let path: Vec<u16> = "Environment".encode_utf16().chain(Some(0)).collect();
    let name_wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
    let mut bytes = 0u32;
    let flags = 0x1000_0006; // Leer texto sin expandir variables para comparar el valor exacto.
    let status = unsafe { read(key, path.as_ptr(), name_wide.as_ptr(), flags, std::ptr::null_mut(), std::ptr::null_mut(), &mut bytes) };
    if status == 2 { return Ok(None); }
    if status != 0 { return Err(format!("No se pudo leer {name}: error {status}")); }
    let mut value = vec![0u16; (bytes as usize).div_ceil(2)];
    let status = unsafe { read(key, path.as_ptr(), name_wide.as_ptr(), flags, std::ptr::null_mut(), value.as_mut_ptr().cast(), &mut bytes) };
    if status != 0 { return Err(format!("No se pudo leer {name}: error {status}")); }
    value.truncate(bytes as usize / 2);
    if value.last() == Some(&0) { value.pop(); }
    String::from_utf16(&value).map(Some).map_err(|error| format!("Valor inválido para {name}: {error}"))
}

#[cfg(windows)]
fn read_legacy_user_vars() -> Result<std::collections::HashMap<String, String>, String> {
    let mut values = std::collections::HashMap::new();
    for name in LEGACY_INDEX_VARS {
        if let Some(value) = read_user_variable(name)? {
            values.insert(name.into(), value);
        }
    }
    Ok(values)
}

fn foreign_variable_notices(values: &std::collections::HashMap<String, String>, removals: &[(String, Option<String>)]) -> Vec<String> {
    LEGACY_INDEX_VARS.into_iter().filter_map(|name| {
        if removals.iter().any(|(key, _)| key == name) { return None; }
        values.get(name).map(|value| format!("{name}={value} en tu entorno no lo escribió Corral; afecta a Ollama si arranca fuera de Corral"))
    }).collect()
}

pub fn cleanup_legacy_gpu_vars(profile: &crate::config::GpuProfile, igpu_enabled: bool) -> Result<Vec<String>, String> {
    #[cfg(windows)]
    {
        let values = read_legacy_user_vars()?;
        let removals = crate::hierarchy_env::legacy_index_vars_to_remove(profile, igpu_enabled, &values);
        if !removals.is_empty() { persist(&removals)?; }
        Ok(foreign_variable_notices(&values, &removals))
    }
    #[cfg(not(windows))]
    {
        let _ = (profile, igpu_enabled);
        Ok(Vec::new())
    }
}

#[cfg(not(windows))]
pub fn broadcast_setting_change() {}

pub fn persist(vars: &[(String, Option<String>)]) -> Result<(), String> {
    #[cfg(windows)]
    {
        for (name, value) in vars {
            persist_variable(name, value.as_deref())?;
        }
        broadcast_setting_change();
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = vars;
        Err("La persistencia del perfil GPU solo está disponible en Windows".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_cleanup_notices_preserve_foreign_values() {
        let values = std::collections::HashMap::from([
            ("HIP_VISIBLE_DEVICES".into(), "0".into()),
            ("GGML_VK_VISIBLE_DEVICES".into(), "9".into()),
        ]);
        let notices = foreign_variable_notices(&values, &[("HIP_VISIBLE_DEVICES".into(), None)]);
        assert_eq!(notices, ["GGML_VK_VISIBLE_DEVICES=9 en tu entorno no lo escribió Corral; afecta a Ollama si arranca fuera de Corral"]);
        assert!(foreign_variable_notices(&std::collections::HashMap::new(), &[]).is_empty());
    }
}
