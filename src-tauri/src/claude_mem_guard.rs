use crate::claude_mem::WORKER_BASE;
use crate::journal::{self, GroupState};
use serde_json::{json, Value};
use std::path::Path;

pub const FALLBACK_KEY: &str = "CLAUDE_MEM_QUOTA_FALLBACK_PROVIDER";
pub const DEFAULT_BASE_URL: &str = WORKER_BASE;

#[derive(Debug, Clone)]
pub struct SettingsClient {
    pub http: reqwest::Client,
    pub base_url: String,
}

impl SettingsClient {
    pub fn new(http: reqwest::Client, base_url: impl Into<String>) -> Self {
        Self { http, base_url: base_url.into() }
    }

    fn settings_url(&self) -> String {
        format!("{}/api/settings", self.base_url.trim_end_matches('/'))
    }

    pub async fn get_fallback(&self) -> Result<Option<String>, String> {
        let response = self
            .http
            .get(self.settings_url())
            .send()
            .await
            .map_err(|e| format!("no se pudo leer los ajustes de claude-mem: {e}"))?;
        let status = response.status();
        if !status.is_success() {
            return Err(format!("claude-mem respondió HTTP {} al leer los ajustes", status.as_u16()));
        }
        let body: Value = response.json().await.map_err(|e| format!("respuesta de ajustes inválida de claude-mem: {e}"))?;
        Ok(body.get(FALLBACK_KEY).and_then(Value::as_str).map(str::to_string))
    }

    pub async fn set_fallback(&self, value: &str) -> Result<(), String> {
        let response = self
            .http
            .post(self.settings_url())
            .json(&json!({ FALLBACK_KEY: value }))
            .send()
            .await
            .map_err(|e| format!("no se pudo escribir los ajustes de claude-mem: {e}"))?;
        let status = response.status();
        if !status.is_success() {
            return Err(format!("claude-mem respondió HTTP {} al cambiar el respaldo", status.as_u16()));
        }
        Ok(())
    }
}

pub async fn disable_fallback(client: &SettingsClient, journal_path: &Path, group_id: &str) -> Result<Option<String>, String> {
    let prev = client.get_fallback().await?;
    let Some(prev) = prev else { return Ok(None) };
    journal::set_prev_fallback(journal_path, group_id, Some(prev.clone()))?;
    if prev != "off" {
        client.set_fallback("off").await?;
    }
    Ok(Some(prev))
}

pub async fn restore_fallback(client: &SettingsClient, prev: &str) -> Result<(), String> {
    client.set_fallback(prev).await
}

pub async fn reconcile_open_groups(client: &SettingsClient, journal_path: &Path) -> Result<Option<String>, String> {
    let Some(group) = journal::pending_open(journal_path)
        .into_iter()
        .find(|g| g.prev_fallback.as_deref().is_some_and(|v| v != "off"))
    else {
        return Ok(None);
    };
    let prev = group.prev_fallback.clone().unwrap();
    restore_fallback(client, &prev).await?;
    journal::close_group(journal_path, &group.id, GroupState::Undone)?;
    Ok(Some(prev))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{extract::State, http::StatusCode, routing::get, Json, Router};
    use serde_json::json;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct Fake {
        fallback: Mutex<Option<String>>,
        posts: Mutex<Vec<Value>>,
        gets: Mutex<u32>,
        post_status: Mutex<u16>,
    }

    async fn get_settings(State(fake): State<Arc<Fake>>) -> Json<Value> {
        *fake.gets.lock().unwrap() += 1;
        match fake.fallback.lock().unwrap().clone() {
            Some(value) => Json(json!({ FALLBACK_KEY: value, "OTRA_CLAVE": "x" })),
            None => Json(json!({ "OTRA_CLAVE": "x" })),
        }
    }

    async fn post_settings(State(fake): State<Arc<Fake>>, Json(body): Json<Value>) -> StatusCode {
        let status = fake.post_status.lock().unwrap().clone();
        if status != 200 {
            return StatusCode::from_u16(status).unwrap();
        }
        if let Some(value) = body.get(FALLBACK_KEY).and_then(Value::as_str) {
            *fake.fallback.lock().unwrap() = Some(value.to_string());
        }
        fake.posts.lock().unwrap().push(body);
        StatusCode::OK
    }

    async fn spawn_fake(fallback: Option<&str>, post_status: u16) -> (String, Arc<Fake>) {
        let fake = Arc::new(Fake {
            fallback: Mutex::new(fallback.map(str::to_string)),
            post_status: Mutex::new(post_status),
            ..Fake::default()
        });
        let router = Router::new()
            .route("/api/settings", get(get_settings).post(post_settings))
            .with_state(fake.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        (format!("http://{addr}"), fake)
    }

    fn client(base: &str) -> SettingsClient {
        SettingsClient::new(reqwest::Client::new(), base)
    }

    fn temp_journal(label: &str) -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir()
            .join(format!("corral-guard-{}-{id}-{label}", std::process::id()))
            .join("journal.jsonl")
    }

    fn cleanup(path: &Path) {
        if let Some(dir) = path.parent() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    fn open_group_with_prev(path: &Path, prev: Option<&str>) -> crate::journal::JournalGroup {
        let group = journal::open_group(path, "unload", "juego", None, None, vec![]).unwrap();
        if let Some(prev) = prev {
            journal::set_prev_fallback(path, &group.id, Some(prev.into())).unwrap();
        }
        journal::load_groups(path).into_iter().find(|g| g.id == group.id).unwrap()
    }

    #[tokio::test]
    async fn get_con_clave_y_sin_clave() {
        let (base, _) = spawn_fake(Some("openrouter"), 200).await;
        assert_eq!(client(&base).get_fallback().await.unwrap().as_deref(), Some("openrouter"));
        let (base, _) = spawn_fake(None, 200).await;
        assert_eq!(client(&base).get_fallback().await.unwrap(), None);
    }

    #[tokio::test]
    async fn disable_sin_clave_no_hace_post_ni_crea_clave() {
        let (base, fake) = spawn_fake(None, 200).await;
        let path = temp_journal("sin-clave");
        let group = journal::open_group(&path, "unload", "juego", None, None, vec![]).unwrap();

        assert_eq!(disable_fallback(&client(&base), &path, &group.id).await.unwrap(), None);
        assert!(fake.posts.lock().unwrap().is_empty());
        assert_eq!(*fake.fallback.lock().unwrap(), None);
        assert_eq!(journal::load_groups(&path)[0].prev_fallback, None);
        cleanup(&path);
    }

    #[tokio::test]
    async fn disable_hace_post_off_exacto_y_guarda_prev() {
        let (base, fake) = spawn_fake(Some("openrouter"), 200).await;
        let path = temp_journal("disable");
        let group = journal::open_group(&path, "unload", "juego", None, None, vec![]).unwrap();

        assert_eq!(disable_fallback(&client(&base), &path, &group.id).await.unwrap().as_deref(), Some("openrouter"));
        assert_eq!(fake.posts.lock().unwrap().clone(), vec![json!({"CLAUDE_MEM_QUOTA_FALLBACK_PROVIDER": "off"})]);
        assert_eq!(fake.fallback.lock().unwrap().as_deref(), Some("off"));
        assert_eq!(journal::load_groups(&path)[0].prev_fallback.as_deref(), Some("openrouter"));
        cleanup(&path);
    }

    #[tokio::test]
    async fn disable_ya_en_off_devuelve_off_sin_post() {
        let (base, fake) = spawn_fake(Some("off"), 200).await;
        let path = temp_journal("ya-off");
        let group = journal::open_group(&path, "unload", "juego", None, None, vec![]).unwrap();

        assert_eq!(disable_fallback(&client(&base), &path, &group.id).await.unwrap().as_deref(), Some("off"));
        assert!(fake.posts.lock().unwrap().is_empty());
        assert_eq!(journal::load_groups(&path)[0].prev_fallback.as_deref(), Some("off"));
        cleanup(&path);
    }

    #[tokio::test]
    async fn post_403_es_error_legible() {
        let (base, _) = spawn_fake(Some("openrouter"), 403).await;
        let path = temp_journal("403");
        let group = journal::open_group(&path, "unload", "juego", None, None, vec![]).unwrap();

        let error = disable_fallback(&client(&base), &path, &group.id).await.unwrap_err();
        assert!(error.contains("403"), "error {error}");
        cleanup(&path);
    }

    #[tokio::test]
    async fn reconcile_restaura_solo_el_pending_mas_reciente_y_lo_cierra() {
        let (base, fake) = spawn_fake(Some("off"), 200).await;
        let path = temp_journal("reconcile");
        let older = open_group_with_prev(&path, Some("viejo"));
        let newer = open_group_with_prev(&path, Some("openrouter"));

        assert_eq!(reconcile_open_groups(&client(&base), &path).await.unwrap().as_deref(), Some("openrouter"));
        assert_eq!(fake.fallback.lock().unwrap().as_deref(), Some("openrouter"));
        assert_eq!(fake.posts.lock().unwrap().clone(), vec![json!({"CLAUDE_MEM_QUOTA_FALLBACK_PROVIDER": "openrouter"})]);

        let groups = journal::load_groups(&path);
        assert_eq!(groups.iter().find(|g| g.id == older.id).unwrap().state, GroupState::Pending);
        assert_eq!(groups.iter().find(|g| g.id == newer.id).unwrap().state, GroupState::Undone);

        // Sin pendientes aprovechables ya no toca la API.
        let posts = fake.posts.lock().unwrap().len();
        let gets = *fake.gets.lock().unwrap();
        let second_path = temp_journal("reconcile-none");
        assert_eq!(reconcile_open_groups(&client(&base), &second_path).await.unwrap(), None);
        assert_eq!(fake.posts.lock().unwrap().len(), posts);
        assert_eq!(*fake.gets.lock().unwrap(), gets);
        cleanup(&path);
        cleanup(&second_path);
    }
}
