use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_BYTES: u64 = 5 * 1024 * 1024;
static COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GroupState {
    Pending,
    Committed,
    Undone,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JournalGroup {
    pub id: String,
    pub state: GroupState,
    pub action: String,
    pub reason: String,
    pub exe: Option<String>,
    pub gpu: Option<String>,
    pub prev_fallback: Option<String>,
    pub models: Vec<String>,
    pub ts_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "lowercase")]
pub enum JournalEvent {
    Started { group: JournalGroup },
    Committed { id: String },
    Undone { id: String },
    Fallback { id: String, prev_fallback: Option<String> },
}

pub fn default_path() -> PathBuf {
    crate::config::config_path()
        .parent()
        .map(|dir| dir.join("journal.jsonl"))
        .unwrap_or_else(|| PathBuf::from("journal.jsonl"))
}

pub fn append_event(path: &Path, event: &JournalEvent) -> Result<(), String> {
    append_event_with_limit(path, event, MAX_BYTES)
}

fn append_event_with_limit(path: &Path, event: &JournalEvent, max_bytes: u64) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        if !dir.as_os_str().is_empty() {
            std::fs::create_dir_all(dir).map_err(|e| format!("no se pudo crear {}: {e}", dir.display()))?;
        }
    }
    if std::fs::metadata(path).map(|m| m.len()).unwrap_or(0) > max_bytes {
        rotate(path)?;
    }
    let line = serde_json::to_string(event).map_err(|e| e.to_string())?;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| format!("no se pudo abrir {}: {e}", path.display()))?;
    file.write_all(line.as_bytes()).and_then(|()| file.write_all(b"\n")).map_err(|e| format!("no se pudo escribir {}: {e}", path.display()))?;
    file.flush().map_err(|e| format!("no se pudo vaciar {}: {e}", path.display()))?;
    file.sync_all().map_err(|e| format!("no se pudo sincronizar {}: {e}", path.display()))
}

fn rotate(path: &Path) -> Result<(), String> {
    let backup = backup_path(path);
    if backup.exists() {
        std::fs::remove_file(&backup).map_err(|e| format!("no se pudo reemplazar {}: {e}", backup.display()))?;
    }
    std::fs::rename(path, &backup).map_err(|e| format!("no se pudo rotar {}: {e}", path.display()))
}

fn backup_path(path: &Path) -> PathBuf {
    match path.file_name() {
        Some(name) => {
            let mut bak = name.to_os_string();
            bak.push(".bak");
            path.with_file_name(bak)
        }
        None => path.to_path_buf(),
    }
}

pub fn load_groups(path: &Path) -> Vec<JournalGroup> {
    let Ok(text) = std::fs::read_to_string(path) else { return Vec::new() };
    let mut groups: Vec<JournalGroup> = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(event) = serde_json::from_str::<JournalEvent>(line) else { continue };
        match event {
            JournalEvent::Started { group } => {
                if let Some(existing) = groups.iter_mut().find(|g| g.id == group.id) {
                    *existing = group;
                } else {
                    groups.push(group);
                }
            }
            JournalEvent::Committed { id } => set_state(&mut groups, &id, GroupState::Committed),
            JournalEvent::Undone { id } => set_state(&mut groups, &id, GroupState::Undone),
            JournalEvent::Fallback { id, prev_fallback } => {
                if let Some(group) = groups.iter_mut().find(|g| g.id == id) {
                    group.prev_fallback = prev_fallback;
                }
            }
        }
    }
    groups
}

fn set_state(groups: &mut [JournalGroup], id: &str, state: GroupState) {
    if let Some(group) = groups.iter_mut().find(|g| g.id == id) {
        group.state = state;
    }
}

pub fn open_group(path: &Path, action: &str, reason: &str, exe: Option<String>, gpu: Option<String>, models: Vec<String>) -> Result<JournalGroup, String> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let ts_ms = now.as_millis() as u64;
    let id = format!("{}-{}-{}-{}", ts_ms, now.subsec_nanos(), std::process::id(), COUNTER.fetch_add(1, Ordering::Relaxed));
    let group = JournalGroup {
        id,
        state: GroupState::Pending,
        action: action.into(),
        reason: reason.into(),
        exe,
        gpu,
        prev_fallback: None,
        models,
        ts_ms,
    };
    append_event(path, &JournalEvent::Started { group: group.clone() })?;
    Ok(group)
}

pub fn set_prev_fallback(path: &Path, id: &str, prev: Option<String>) -> Result<(), String> {
    append_event(path, &JournalEvent::Fallback { id: id.into(), prev_fallback: prev })
}

pub fn close_group(path: &Path, id: &str, state: GroupState) -> Result<(), String> {
    match state {
        GroupState::Pending => Err("no se puede cerrar un grupo como pending".into()),
        GroupState::Committed => append_event(path, &JournalEvent::Committed { id: id.into() }),
        GroupState::Undone => append_event(path, &JournalEvent::Undone { id: id.into() }),
    }
}

pub fn pending_open(path: &Path) -> Vec<JournalGroup> {
    load_groups(path).into_iter().filter(|g| g.state == GroupState::Pending).rev().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

    fn temp_path(label: &str) -> PathBuf {
        let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("corral-journal-{}-{id}-{label}", std::process::id())).join("journal.jsonl")
    }

    fn cleanup(path: &Path) {
        if let Some(dir) = path.parent() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn roundtrip_open_fallback_commit() {
        let path = temp_path("roundtrip");
        let group = open_group(&path, "unload", "juego detectado", Some("game.exe".into()), Some("1002:747e".into()), vec!["qwen3.5-mem:latest".into()]).unwrap();
        assert_eq!(group.state, GroupState::Pending);
        assert_eq!(group.prev_fallback, None);
        assert_eq!(pending_open(&path).len(), 1);

        set_prev_fallback(&path, &group.id, Some("claude".into())).unwrap();
        let loaded = load_groups(&path);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].prev_fallback.as_deref(), Some("claude"));
        assert_eq!(loaded[0].state, GroupState::Pending);
        assert_eq!(loaded[0].models, vec!["qwen3.5-mem:latest"]);

        close_group(&path, &group.id, GroupState::Committed).unwrap();
        let loaded = load_groups(&path);
        assert_eq!(loaded[0].state, GroupState::Committed);
        assert_eq!(loaded[0].prev_fallback.as_deref(), Some("claude"));
        assert!(pending_open(&path).is_empty());
        cleanup(&path);
    }

    #[test]
    fn pending_open_excluye_cerrados_y_ordena_reciente_primero() {
        let path = temp_path("pending");
        let first = open_group(&path, "unload", "uno", None, None, vec![]).unwrap();
        let second = open_group(&path, "unload", "dos", None, None, vec![]).unwrap();
        assert_eq!(pending_open(&path).iter().map(|g| g.id.clone()).collect::<Vec<_>>(), vec![second.id.clone(), first.id.clone()]);

        close_group(&path, &second.id, GroupState::Undone).unwrap();
        assert_eq!(pending_open(&path).iter().map(|g| g.id.clone()).collect::<Vec<_>>(), vec![first.id.clone()]);

        assert!(close_group(&path, &first.id, GroupState::Pending).is_err());
        cleanup(&path);
    }

    #[test]
    fn lineas_corruptas_se_saltan() {
        let path = temp_path("corrupt");
        let group = open_group(&path, "unload", "motivo", None, None, vec![]).unwrap();
        std::fs::write(&path, format!("línea rota\n{}\n{{\"event\":\"???\"}}\n", std::fs::read_to_string(&path).unwrap())).unwrap();
        set_prev_fallback(&path, &group.id, Some("openrouter".into())).unwrap();
        let loaded = load_groups(&path);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].id, group.id);
        assert_eq!(loaded[0].prev_fallback.as_deref(), Some("openrouter"));
        cleanup(&path);
    }

    #[test]
    fn archivo_inexistente_es_vacio_y_rotacion_con_limite_pequeno() {
        let path = temp_path("rotate");
        assert!(load_groups(&path).is_empty());
        assert!(pending_open(&path).is_empty());

        let first = JournalGroup {
            id: "uno".into(),
            state: GroupState::Pending,
            action: "unload".into(),
            reason: "motivo suficientemente largo para superar el límite".into(),
            exe: None,
            gpu: None,
            prev_fallback: None,
            models: vec![],
            ts_ms: 1,
        };
        append_event_with_limit(&path, &JournalEvent::Started { group: first }, 10).unwrap();
        let second = JournalGroup { id: "dos".into(), ts_ms: 2, ..load_groups(&path)[0].clone() };
        append_event_with_limit(&path, &JournalEvent::Started { group: second }, 10).unwrap();

        let backup = backup_path(&path);
        assert!(backup.exists(), "debe existir respaldo tras rotar");
        assert!(std::fs::read_to_string(&backup).unwrap().contains("\"uno\""));
        let current = std::fs::read_to_string(&path).unwrap();
        assert!(current.contains("\"dos\""));
        assert!(!current.contains("\"uno\""));
        assert_eq!(load_groups(&path).len(), 1);
        cleanup(&path);
    }
}
