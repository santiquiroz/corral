use serde::Serialize;
use std::collections::{HashMap, HashSet};

pub fn normalize_path(p: &str) -> String {
    let mut out = String::with_capacity(p.len());
    let mut prev_sep = false;
    for ch in p.chars() {
        if ch == '/' || ch == '\\' {
            if !prev_sep {
                out.push('\\');
            }
            prev_sep = true;
        } else {
            prev_sep = false;
            out.extend(ch.to_lowercase());
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProcActivity {
    pub pid: u32,
    pub luid: u64,
    pub exe_path: String,
    pub exe_name: String,
    pub dedicated_mb: Option<u64>,
    pub engine3d_pct: f32,
    pub engine_compute_pct: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum GameSignal {
    Catalog,
    Engine3d,
    Foreground,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct GameHit {
    pub pid: u32,
    pub exe_name: String,
    pub signals: Vec<GameSignal>,
}

#[derive(Debug, Default, Clone, PartialEq, Serialize)]
pub struct GpuActivity {
    pub luid: u64,
    pub game: Option<GameHit>,
    // Candidata aún sin confirmar: sin ella, `prev`/`streaks` no permiten
    // distinguir "misma candidata" de "candidata nueva" antes de confirmar.
    #[serde(skip)]
    pub pending_pid: Option<u32>,
}

pub trait GameCatalog: Send + Sync {
    fn is_game(&self, exe_path: &str) -> bool;
    fn game_dirs(&self) -> Vec<String>;
}

fn under_game_dir(path: &str, dirs: &[String]) -> bool {
    let p = normalize_path(path);
    dirs.iter().any(|d| {
        let dir = normalize_path(d);
        let dir = dir.trim_end_matches('\\');
        !dir.is_empty() && (p == dir || p.strip_prefix(dir).is_some_and(|rest| rest.starts_with('\\')))
    })
}

pub fn evaluate_activity(
    rows: &[ProcActivity],
    foreground: Option<u32>,
    engines: &HashSet<u32>,
    self_pid: u32,
    catalog: &dyn GameCatalog,
    confirm_polls: u32,
    previous: (&HashMap<u64, GpuActivity>, &HashMap<u64, u32>),
) -> (HashMap<u64, GpuActivity>, HashMap<u64, u32>) {
    let (prev, streaks) = previous;
    let dirs = catalog.game_dirs();
    let mut luids: Vec<u64> = rows.iter().map(|r| r.luid).collect();
    luids.sort_unstable();
    luids.dedup();

    let mut out: HashMap<u64, GpuActivity> = HashMap::new();
    let mut streaks_out: HashMap<u64, u32> = HashMap::new();

    for luid in luids {
        // Mejor candidata de esta LUID (rank: exacto > bajo directorio > umbral; desempate por %3D).
        let mut best: Option<(u32, f32, GameHit)> = None;
        for row in rows.iter().filter(|r| r.luid == luid) {
            if engines.contains(&row.pid)
                || row.exe_name.eq_ignore_ascii_case("dwm.exe")
                || row.pid == self_pid
            {
                continue;
            }
            let exact = catalog.is_game(&row.exe_path);
            let under = under_game_dir(&row.exe_path, &dirs);
            let threshold = row.engine3d_pct >= 20.0;
            if !(exact || (under && row.engine3d_pct > 0.0) || threshold) {
                continue;
            }
            let mut signals = Vec::new();
            if exact || under {
                signals.push(GameSignal::Catalog);
            }
            if threshold {
                signals.push(GameSignal::Engine3d);
            }
            if foreground == Some(row.pid) {
                signals.push(GameSignal::Foreground);
            }
            let rank = (exact as u32) * 4 + (under as u32) * 2 + (threshold as u32);
            let hit = GameHit { pid: row.pid, exe_name: row.exe_name.clone(), signals };
            let better = match &best {
                None => true,
                Some((rank_best, pct_best, _)) => {
                    (rank, row.engine3d_pct) > (*rank_best, *pct_best)
                }
            };
            if better {
                best = Some((rank, row.engine3d_pct, hit));
            }
        }

        match best {
            None => {
                streaks_out.insert(luid, 0);
                out.insert(luid, GpuActivity { luid, game: None, pending_pid: None });
            }
            Some((_, _, hit)) => {
                let prev_entry = prev.get(&luid);
                let prev_pid = prev_entry
                    .and_then(|a| a.game.as_ref().map(|g| g.pid))
                    .or_else(|| prev_entry.and_then(|a| a.pending_pid));
                let prev_streak = streaks.get(&luid).copied().unwrap_or(0);
                let count = if prev_pid == Some(hit.pid) {
                    prev_streak.saturating_add(1).max(1)
                } else {
                    1
                };
                let confirmed = count >= confirm_polls.max(1);
                streaks_out.insert(luid, count);
                out.insert(
                    luid,
                    GpuActivity {
                        luid,
                        game: confirmed.then(|| hit.clone()),
                        pending_pid: Some(hit.pid),
                    },
                );
            }
        }
    }
    (out, streaks_out)
}

pub fn engine_active(rows: &[ProcActivity], engines: &HashSet<u32>) -> bool {
    rows.iter().any(|r| engines.contains(&r.pid) && r.engine_compute_pct >= 5.0)
}

pub struct SeedGameCatalog {
    exact: HashSet<String>,
    dirs: Vec<String>,
}

impl SeedGameCatalog {
    pub fn new() -> Self {
        let mut exact = HashSet::new();
        let mut dirs: Vec<String> = Vec::new();
        #[cfg(windows)]
        windows_impl::collect(&mut exact, &mut dirs);
        let mut seen = HashSet::new();
        dirs.retain(|d| seen.insert(normalize_path(d)));
        Self { exact, dirs }
    }
}

impl Default for SeedGameCatalog {
    fn default() -> Self {
        Self::new()
    }
}

impl GameCatalog for SeedGameCatalog {
    fn is_game(&self, path: &str) -> bool {
        self.exact.contains(&normalize_path(path))
    }
    fn game_dirs(&self) -> Vec<String> {
        self.dirs.clone()
    }
}

pub fn foreground_fullscreen_pid() -> Option<u32> {
    #[cfg(windows)]
    {
        windows_impl::foreground_fullscreen_pid()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

#[cfg(windows)]
mod windows_impl {
    use crate::gpu::win_ffi::Library;
    use std::collections::HashSet;
    use std::ffi::c_void;
    use std::path::Path;

    const HKLM: isize = 0x8000_0002;
    const HKCU: isize = 0x8000_0001;
    const KEY_READ: u32 = 0x0002_0019;

    type RegOpenKeyExWFn =
        unsafe extern "system" fn(*mut c_void, *const u16, u32, u32, *mut *mut c_void) -> i32;
    type RegCloseKeyFn = unsafe extern "system" fn(*mut c_void) -> i32;
    type RegQueryValueExWFn = unsafe extern "system" fn(
        *mut c_void,
        *const u16,
        *mut u32,
        *mut u32,
        *mut u8,
        *mut u32,
    ) -> i32;
    type RegEnumKeyExWFn = unsafe extern "system" fn(
        *mut c_void,
        u32,
        *mut u16,
        *mut u32,
        *mut u32,
        *mut u16,
        *mut u32,
        *mut c_void,
    ) -> i32;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn advapi() -> Option<Library> {
        Library::system("advapi32.dll")
    }

    fn open_key(root: isize, sub: &str) -> Option<*mut c_void> {
        let lib = advapi()?;
        let open: RegOpenKeyExWFn = unsafe { lib.symbol("RegOpenKeyExW")? };
        let sub = wide(sub);
        let mut hk: *mut c_void = std::ptr::null_mut();
        (unsafe { open(root as *mut c_void, sub.as_ptr(), 0, KEY_READ, &mut hk) } == 0)
            .then_some(hk)
    }

    fn close_key(hk: *mut c_void) {
        if let Some(lib) = advapi() {
            if let Some(close) = unsafe { lib.symbol::<RegCloseKeyFn>("RegCloseKey") } {
                unsafe { close(hk) };
            }
        }
    }

    fn registry_string(root: isize, sub: &str, value: &str) -> Option<String> {
        let lib = advapi()?;
        let query: RegQueryValueExWFn = unsafe { lib.symbol("RegQueryValueExW")? };
        let hk = open_key(root, sub)?;
        let name = wide(value);
        let mut size = 0u32;
        let rc = unsafe {
            query(hk, name.as_ptr(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), &mut size)
        };
        if rc != 0 || size == 0 {
            close_key(hk);
            return None;
        }
        let mut buf = vec![0u8; size as usize];
        let rc = unsafe {
            query(hk, name.as_ptr(), std::ptr::null_mut(), std::ptr::null_mut(), buf.as_mut_ptr(), &mut size)
        };
        close_key(hk);
        if rc != 0 {
            return None;
        }
        let units: Vec<u16> = buf
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        Some(String::from_utf16_lossy(&units).trim_end_matches('\0').to_string())
    }

    fn registry_subkeys(root: isize, sub: &str) -> Vec<String> {
        let Some(lib) = advapi() else { return Vec::new() };
        let Some(enum_key) = (unsafe { lib.symbol::<RegEnumKeyExWFn>("RegEnumKeyExW") }) else {
            return Vec::new();
        };
        let Some(hk) = open_key(root, sub) else { return Vec::new() };
        let mut keys = Vec::new();
        let mut index = 0u32;
        loop {
            let mut buf = [0u16; 512];
            let mut len = buf.len() as u32;
            let rc = unsafe {
                enum_key(
                    hk,
                    index,
                    buf.as_mut_ptr(),
                    &mut len,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            if rc != 0 {
                break;
            }
            keys.push(String::from_utf16_lossy(&buf[..len as usize]));
            index += 1;
        }
        close_key(hk);
        keys
    }

    fn vdf_library_paths(text: &str) -> Vec<String> {
        let mut tokens = Vec::new();
        let mut chars = text.chars();
        while let Some(c) = chars.next() {
            if c != '"' {
                continue;
            }
            let mut tok = String::new();
            while let Some(c2) = chars.next() {
                if c2 == '\\' {
                    if let Some(n) = chars.next() {
                        tok.push(n);
                    }
                } else if c2 == '"' {
                    break;
                } else {
                    tok.push(c2);
                }
            }
            tokens.push(tok);
        }
        tokens
            .windows(2)
            .filter(|w| w[0].eq_ignore_ascii_case("path"))
            .map(|w| w[1].clone())
            .collect()
    }

    pub fn collect(exact: &mut HashSet<String>, dirs: &mut Vec<String>) {
        // Steam: raíz por registro + cada librería de libraryfolders.vdf.
        if let Some(root) = registry_string(HKLM, r"SOFTWARE\WOW6432Node\Valve\Steam", "InstallPath") {
            let mut libraries = vec![root.clone()];
            if let Ok(vdf) = std::fs::read_to_string(Path::new(&root).join("libraryfolders.vdf")) {
                libraries.extend(vdf_library_paths(&vdf));
            }
            for lib in libraries {
                dirs.push(
                    Path::new(&lib)
                        .join("steamapps")
                        .join("common")
                        .to_string_lossy()
                        .into_owned(),
                );
            }
        }
        // Xbox: unidades con .GamingRoot; los juegos viven en XboxGames.
        for letter in b'A'..=b'Z' {
            let root = format!("{}:\\", letter as char);
            if Path::new(&root).join(".GamingRoot").exists() {
                dirs.push(format!("{}XboxGames", root));
            }
        }
        // GameConfigStore: exes exactos sugeridos por Windows.
        for sub in registry_subkeys(HKCU, r"System\GameConfigStore\Children") {
            let full = format!(r"System\GameConfigStore\Children\{}", sub);
            if let Some(p) = registry_string(HKCU, &full, "MatchedExeFullPath") {
                if !p.trim().is_empty() {
                    exact.insert(super::normalize_path(&p));
                }
            }
        }
    }

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct Rect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct MonitorInfo {
        cb_size: u32,
        rc_monitor: Rect,
        rc_work: Rect,
        dw_flags: u32,
    }

    type GetForegroundWindowFn = unsafe extern "system" fn() -> *mut c_void;
    type GetWindowThreadProcessIdFn = unsafe extern "system" fn(*mut c_void, *mut u32) -> u32;
    type GetWindowRectFn = unsafe extern "system" fn(*mut c_void, *mut Rect) -> i32;
    type MonitorFromWindowFn = unsafe extern "system" fn(*mut c_void, u32) -> *mut c_void;
    type GetMonitorInfoWFn = unsafe extern "system" fn(*mut c_void, *mut MonitorInfo) -> i32;

    pub fn foreground_fullscreen_pid() -> Option<u32> {
        let user32 = Library::system("user32.dll")?;
        let get_fg: GetForegroundWindowFn = unsafe { user32.symbol("GetForegroundWindow")? };
        let get_pid: GetWindowThreadProcessIdFn =
            unsafe { user32.symbol("GetWindowThreadProcessId")? };
        let get_rect: GetWindowRectFn = unsafe { user32.symbol("GetWindowRect")? };
        let monitor_from: MonitorFromWindowFn = unsafe { user32.symbol("MonitorFromWindow")? };
        let get_info: GetMonitorInfoWFn = unsafe { user32.symbol("GetMonitorInfoW")? };

        let hwnd = unsafe { get_fg() };
        if hwnd.is_null() {
            return None;
        }
        let mut pid = 0u32;
        unsafe { get_pid(hwnd, &mut pid) };
        if pid == 0 {
            return None;
        }
        let mut rect = Rect::default();
        if unsafe { get_rect(hwnd, &mut rect) } == 0 {
            return None;
        }
        // MONITOR_DEFAULTTONEAREST = 2
        let monitor = unsafe { monitor_from(hwnd, 2) };
        if monitor.is_null() {
            return None;
        }
        let mut info = MonitorInfo { cb_size: std::mem::size_of::<MonitorInfo>() as u32, ..Default::default() };
        if unsafe { get_info(monitor, &mut info) } == 0 {
            return None;
        }
        let mon = info.rc_monitor;
        let mon_area = (mon.right - mon.left) as i64 * (mon.bottom - mon.top) as i64;
        if mon_area <= 0 {
            return None;
        }
        let overlap_w = (rect.right.min(mon.right) - rect.left.max(mon.left)).max(0) as i64;
        let overlap_h = (rect.bottom.min(mon.bottom) - rect.top.max(mon.top)).max(0) as i64;
        (overlap_w * overlap_h * 100 >= mon_area * 95).then_some(pid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Catalog { exact: Vec<String>, dirs: Vec<String> }
    impl GameCatalog for Catalog {
        fn is_game(&self, path: &str) -> bool { self.exact.iter().any(|p| normalize_path(p) == normalize_path(path)) }
        fn game_dirs(&self) -> Vec<String> { self.dirs.clone() }
    }
    fn catalog() -> Catalog { Catalog { exact: vec![r"C:\Games\known.exe".into()], dirs: vec![r"D:\Steam\common".into()] } }
    fn process(pid: u32, luid: u64, path: &str, usage: f32) -> ProcActivity {
        ProcActivity { pid, luid, exe_path: path.into(), exe_name: path.rsplit(['\\', '/']).next().unwrap().into(), dedicated_mb: Some(256), engine3d_pct: usage, engine_compute_pct: 0.0 }
    }
    fn evaluate(rows: &[ProcActivity], foreground: Option<u32>, engines: &HashSet<u32>, prev: &HashMap<u64, GpuActivity>, streaks: &HashMap<u64,u32>) -> (HashMap<u64,GpuActivity>,HashMap<u64,u32>) {
        evaluate_activity(rows, foreground, engines, 999, &catalog(), 2, (prev, streaks))
    }
    fn confirmed(rows: &[ProcActivity], foreground: Option<u32>, engines: &HashSet<u32>) -> HashMap<u64,GpuActivity> {
        let (prev, streaks) = evaluate(rows, foreground, engines, &HashMap::new(), &HashMap::new());
        assert!(prev.values().all(|a| a.game.is_none()));
        evaluate(rows, foreground, engines, &prev, &streaks).0
    }
    #[test]
    fn confirms_after_two_reads_and_clears_immediately() {
        let rows = [process(1, 10, r"C:\Games\known.exe", 0.0)];
        let confirmed = confirmed(&rows, None, &HashSet::new());
        assert_eq!(confirmed[&10].game.as_ref().unwrap().pid, 1);
        let cleared = evaluate(&[process(1, 10, "ordinary.exe", 0.0)], None, &HashSet::new(), &confirmed, &HashMap::from([(10,2)])).0;
        assert!(cleared[&10].game.is_none());
    }
    #[test]
    fn catalog_exact_match_does_not_require_3d() {
        let out = confirmed(&[process(1,10,r"c:/GAMES/KNOWN.exe",0.0)],None,&HashSet::new());
        assert_eq!(out[&10].game.as_ref().unwrap().signals, vec![GameSignal::Catalog]);
    }
    #[test]
    fn directory_match_requires_3d_and_path_boundary() {
        let rows = [process(1,10,r"d:/steam/common/title/game.exe",0.1), process(2,20,r"D:\Steam\common\other.exe",0.0),process(3,30,r"D:\Steam\common-extra\game.exe",1.0)];
        let out = confirmed(&rows,None,&HashSet::new());
        assert!(out[&10].game.is_some());
        assert!(out[&20].game.is_none());
        assert!(out[&30].game.is_none());
    }
    #[test]
    fn threshold_is_inclusive_and_per_luid() {
        let rows = [process(1,10,"unknown.exe",20.0),process(1,20,"unknown.exe",19.9)];
        let out = confirmed(&rows,None,&HashSet::new());
        assert_eq!(out[&10].game.as_ref().unwrap().signals,vec![GameSignal::Engine3d]);
        assert!(out[&20].game.is_none());
    }
    #[test]
    fn vetoes_desktop_engine_and_self() {
        let rows = [process(1,10,"DWM.EXE",100.0),process(2,20,r"C:\Games\known.exe",100.0),process(999,30,r"C:\Games\known.exe",100.0)];
        let out = confirmed(&rows,None,&HashSet::from([2]));
        assert!(out.values().all(|a| a.game.is_none()));
    }
    #[test]
    fn fullscreen_only_corrobates_a_candidate() {
        let out = confirmed(&[process(1,10,"video.exe",0.0)],Some(1),&HashSet::new());
        assert!(out[&10].game.is_none());
        let out = confirmed(&[process(1,10,"game.exe",20.0)],Some(1),&HashSet::new());
        assert_eq!(out[&10].game.as_ref().unwrap().signals,vec![GameSignal::Engine3d,GameSignal::Foreground]);
    }
    #[test]
    fn changing_candidate_restarts_confirmation() {
        let first = [process(1,10,"first.exe",30.0)];
        let second = [process(2,10,"second.exe",30.0)];
        let (prev, streaks) = evaluate(&first,None,&HashSet::new(),&HashMap::new(),&HashMap::new());
        let (out, streaks) = evaluate(&second,None,&HashSet::new(),&prev,&streaks);
        assert!(out[&10].game.is_none());
        assert_eq!(streaks[&10],1);
    }
    #[test]
    fn engine_active_requires_known_pid_and_five_percent_compute() {
        let mut row = process(1,10,"engine.exe",100.0);
        row.engine_compute_pct = 4.9;
        assert!(!engine_active(&[row.clone()],&HashSet::from([1])));
        row.engine_compute_pct = 5.0;
        assert!(engine_active(&[row.clone()],&HashSet::from([1])));
        assert!(!engine_active(&[row],&HashSet::from([2])));
    }
}
