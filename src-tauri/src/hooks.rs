use crate::config::Hook;
use serde::Serialize;
use std::time::Duration;

const HOOK_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HookResult {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

pub async fn run_hooks(http: &reqwest::Client, hooks: &[Hook]) -> Vec<HookResult> {
    run_hooks_for_event(http, hooks, "resume").await
}

pub async fn run_hooks_for_event(http: &reqwest::Client, hooks: &[Hook], event: &str) -> Vec<HookResult> {
    let mut results = Vec::new();
    for hook in hooks.iter().filter(|h| h.enabled && hook_matches_event(h, event)) {
        results.push(run_hook(http, hook).await);
    }
    results
}

fn hook_matches_event(hook: &Hook, event: &str) -> bool {
    match hook.event.as_deref() {
        Some(hook_event) => hook_event == event,
        None => event == "resume",
    }
}

async fn run_hook(http: &reqwest::Client, hook: &Hook) -> HookResult {
    let sent = http
        .post(&hook.url)
        .header("content-type", "application/json")
        .body(hook.body.clone())
        .timeout(HOOK_TIMEOUT)
        .send()
        .await;
    let (ok, detail) = match sent {
        Ok(response) => (response.status().is_success(), format!("HTTP {}", response.status().as_u16())),
        Err(error) => (false, error.to_string()),
    };
    HookResult { name: hook.name.clone(), ok, detail }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{extract::{Path, State}, http::StatusCode, routing::post, Router};
    use std::sync::{Arc, Mutex};

    fn hook(base: &str, name: &str, event: Option<&str>) -> Hook {
        Hook { name: name.into(), url: format!("{base}/{name}"), body: "{}".into(), enabled: true, event: event.map(str::to_string) }
    }

    #[tokio::test]
    async fn filtra_por_evento_y_none_es_resume() {
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let router = Router::new()
            .route("/{name}", post(|State(seen): State<Arc<Mutex<Vec<String>>>>, Path(name): Path<String>| async move {
                seen.lock().unwrap().push(name);
                StatusCode::OK
            }))
            .with_state(seen.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let mut hooks = vec![hook(&base, "legacy", None), hook(&base, "resume", Some("resume")), hook(&base, "yield", Some("on_yield")), hook(&base, "off", Some("resume"))];
        hooks[3].enabled = false;
        let http = reqwest::Client::new();

        let resumed = run_hooks_for_event(&http, &hooks, "resume").await;
        assert_eq!(resumed.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), ["legacy", "resume"]);
        assert!(resumed.iter().all(|r| r.ok));
        assert_eq!(seen.lock().unwrap().clone(), ["legacy", "resume"]);

        let yielded = run_hooks_for_event(&http, &hooks, "on_yield").await;
        assert_eq!(yielded.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), ["yield"]);
        assert_eq!(seen.lock().unwrap().clone(), ["legacy", "resume", "yield"]);

        let legacy = run_hooks(&http, &hooks).await;
        assert_eq!(legacy.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), ["legacy", "resume"]);
        assert_eq!(seen.lock().unwrap().clone(), ["legacy", "resume", "yield", "legacy", "resume"]);
    }
}
