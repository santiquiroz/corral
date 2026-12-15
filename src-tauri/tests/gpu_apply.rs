use corral_lib::{
    commands::apply_gpu_hierarchy_with,
    config::{load_or_create, validate_gpu_config_change, Config, GpuHierarchy, HierarchyMode},
    gpu::inventory::{GpuEntry, GpuKind, MatchStatus, ResolvedGpu},
    state::AppState,
};
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Mutex,
    },
};

static NEXT_PATH: AtomicU64 = AtomicU64::new(0);

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        let id = NEXT_PATH.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("corral-gpu-apply-{}-{id}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn config_path(&self) -> PathBuf {
        self.0.join("config.toml")
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn hierarchy() -> GpuHierarchy {
    GpuHierarchy {
        mode: HierarchyMode::Allowed,
        devices: vec![GpuEntry {
            hwid: "1002:747e:2427148c".into(),
            pci: Some("0000:03:00.0".into()),
            name: "AMD Radeon RX 7800 XT".into(),
            kind: GpuKind::Discrete,
            enabled: true,
        }],
        ..GpuHierarchy::default()
    }
}

fn resolved() -> Vec<ResolvedGpu> {
    vec![ResolvedGpu {
        entry: hierarchy().devices[0].clone(),
        status: MatchStatus::Matched,
        hip_index: Some(0),
        vulkan_index: Some(1),
        rocm_usable: true,
        real_memory_mb: Some(16384),
    }]
}

#[tokio::test]
async fn reinicio_gpu_impide_otra_accion_del_ciclo_de_vida_entre_pausa_y_reanudacion() {
    let dir = TestDir::new();
    let state = AppState::new(dir.config_path(), Config::default());
    let gpus = resolved();
    let otra_accion_ejecutada = AtomicBool::new(false);
    let (pausa_completada, esperar_pausa) = tokio::sync::oneshot::channel();
    let (otra_accion_iniciada, esperar_otra_accion) = tokio::sync::oneshot::channel();

    let reinicio = apply_gpu_hierarchy_with(&state, hierarchy(), &gpus, |_| std::future::ready(Ok(())), || async {
        assert!(state.lifecycle.try_lock().is_err(), "la pausa debe conservar el candado del reinicio");
        pausa_completada.send(()).unwrap();
        esperar_otra_accion.await.unwrap();
        tokio::task::yield_now().await;
        assert!(!otra_accion_ejecutada.load(Ordering::SeqCst), "otra accion no puede ejecutarse entre pausa y reanudacion");
        assert!(state.lifecycle.try_lock().is_err(), "la reanudacion debe conservar el mismo candado");
        Ok(())
    });
    let otra_accion = async {
        esperar_pausa.await.unwrap();
        otra_accion_iniciada.send(()).unwrap();
        let _lifecycle = state.lifecycle.lock().await;
        otra_accion_ejecutada.store(true, Ordering::SeqCst);
    };

    let (resultado, ()) = tokio::join!(reinicio, otra_accion);

    resultado.unwrap();
    assert!(otra_accion_ejecutada.load(Ordering::SeqCst), "otra accion debe ejecutarse despues del reinicio");
    assert!(state.lifecycle.try_lock().is_ok(), "el reinicio debe liberar el candado al terminar");
}

#[tokio::test]
async fn aplicar_guarda_config_persiste_solo_vars_sin_indices_y_reinicia_en_orden() {
    let dir = TestDir::new();
    let path = dir.config_path();
    let state = AppState::new(path.clone(), Config::default());
    let steps = Mutex::new(Vec::new());

    apply_gpu_hierarchy_with(
        &state,
        hierarchy(),
        &resolved(),
        |vars| {
            let saved = load_or_create(&path).unwrap();
            assert_eq!(saved.gpu_hierarchy.as_ref().unwrap().devices.len(), 1);
            assert!(!vars.iter().any(|(key, _)| key.contains("VISIBLE_DEVICES")));
            assert!(vars.iter().any(|(key, value)| key == "OLLAMA_IGPU_ENABLE" && value.as_deref() == Some("0")));
            steps.lock().unwrap().push("persist");
            std::future::ready(Ok(()))
        },
        || async {
            assert!(state.config.read().await.gpu_hierarchy.is_some());
            assert_eq!(*steps.lock().unwrap(), vec!["persist"]);
            steps.lock().unwrap().push("restart");
            Ok(())
        },
    )
    .await
    .unwrap();

    assert_eq!(*steps.lock().unwrap(), vec!["persist", "restart"]);
}

#[tokio::test]
async fn jerarquia_sin_gpus_presentes_no_guarda_ni_persiste_ni_reinicia() {
    let dir = TestDir::new();
    let path = dir.config_path();
    let config = Config::default();
    let state = AppState::new(path.clone(), config.clone());
    let mut gpus = resolved();
    gpus[0].entry.enabled = false;

    let result = apply_gpu_hierarchy_with(&state, hierarchy(), &gpus, |_| -> std::future::Ready<Result<(), String>> { panic!("no debe persistir") }, || async {
        panic!("no debe reiniciar")
    })
    .await;

    assert!(result.is_err());
    assert!(!path.exists());
    assert_eq!(*state.config.read().await, config);
}

#[tokio::test]
async fn error_al_persistir_se_propaga_y_omite_reinicio_con_config_guardada() {
    let dir = TestDir::new();
    let path = dir.config_path();
    let state = AppState::new(path.clone(), Config::default());

    let result = apply_gpu_hierarchy_with(
        &state,
        hierarchy(),
        &resolved(),
        |_| std::future::ready(Err("registro denegado".into())),
        || async { panic!("no debe reiniciar") },
    )
    .await;

    assert_eq!(result, Err("registro denegado".into()));
    assert!(load_or_create(&path).unwrap().gpu_hierarchy.is_some());
    assert!(state.config.read().await.gpu_hierarchy.is_some());
}

#[tokio::test]
async fn error_al_reiniciar_se_propaga_despues_de_persistir() {
    let dir = TestDir::new();
    let path = dir.config_path();
    let state = AppState::new(path.clone(), Config::default());
    let persisted = Mutex::new(false);

    let result = apply_gpu_hierarchy_with(
        &state,
        hierarchy(),
        &resolved(),
        |_| {
            *persisted.lock().unwrap() = true;
            std::future::ready(Ok(()))
        },
        || async {
            assert!(*persisted.lock().unwrap());
            Err("Ollama no reinició".into())
        },
    )
    .await;

    assert_eq!(result, Err("Ollama no reinició".into()));
    assert!(load_or_create(&path).unwrap().gpu_hierarchy.is_some());
}

#[test]
fn guardado_generico_rechaza_cambios_de_jerarquia_y_permite_otros_ajustes() {
    let current = Config {
        gpu_hierarchy: Some(hierarchy()),
        ..Config::default()
    };
    let next = Config {
        gpu_hierarchy: Some(GpuHierarchy {
            mode: HierarchyMode::Spread,
            ..hierarchy()
        }),
        ..current.clone()
    };
    assert!(validate_gpu_config_change(&current, &next).is_err());
    let next = Config { load_keep_alive: "1h".into(), poll_panel_secs: 4, ..current.clone() };
    assert!(validate_gpu_config_change(&current, &next).is_ok());
    assert!(validate_gpu_config_change(&next, &next).is_ok());
}
