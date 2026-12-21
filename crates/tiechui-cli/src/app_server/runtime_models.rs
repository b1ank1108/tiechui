//! Pre-session model catalogue queries (`runtimes/models`) with per-runtime caching and
//! single-flight deduplication.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use tiechui_protocol::app::RuntimeModelsResult;
use tiechui_protocol::{DEFAULT_RUNTIME, ModelInfo, ThinkingLevel};
use tiechui_runtime::{Driver, Launch};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::{lock, providers};

type InFlight = watch::Receiver<Option<Result<RuntimeModelsResult, String>>>;

#[derive(Default)]
struct CacheState {
    entries: HashMap<String, RuntimeModelsResult>,
    inflight: HashMap<String, InFlight>,
}

/// Process-local cache for external runtime model catalogues. Failures are never cached.
#[derive(Default)]
pub(super) struct RuntimeModelCache {
    state: Arc<Mutex<CacheState>>,
}

struct InflightCleanup {
    state: Arc<Mutex<CacheState>>,
    runtime: String,
    armed: bool,
}

impl Drop for InflightCleanup {
    fn drop(&mut self) {
        if self.armed {
            lock(&self.state).inflight.remove(&self.runtime);
        }
    }
}

impl RuntimeModelCache {
    pub(super) async fn get(
        &self,
        driver: Arc<dyn Driver>,
        launch: Launch,
        refresh: bool,
        shutdown: CancellationToken,
    ) -> Result<RuntimeModelsResult, String> {
        let runtime = driver.id().to_owned();
        let rx = {
            let mut state = lock(&self.state);
            if refresh {
                state.entries.remove(&runtime);
            } else if let Some(cached) = state.entries.get(&runtime) {
                return Ok(cached.clone());
            }
            if let Some(existing) = state.inflight.get(&runtime) {
                existing.clone()
            } else {
                let (tx, rx) = watch::channel(None);
                state.inflight.insert(runtime.clone(), rx.clone());
                spawn_fetch(self.state.clone(), runtime, driver, launch, shutdown, tx);
                rx
            }
        };
        wait_inflight(rx).await
    }
}

fn spawn_fetch(
    state_ref: Arc<Mutex<CacheState>>,
    runtime: String,
    driver: Arc<dyn Driver>,
    launch: Launch,
    shutdown: CancellationToken,
    tx: watch::Sender<Option<Result<RuntimeModelsResult, String>>>,
) {
    tokio::spawn(async move {
        let mut cleanup = InflightCleanup {
            state: state_ref.clone(),
            runtime: runtime.clone(),
            armed: true,
        };
        let result = tokio::select! {
            () = shutdown.cancelled() => Err("server shutting down".to_owned()),
            res = driver.list_models(&launch) => res.map(|catalogue| RuntimeModelsResult {
                runtime: runtime.clone(),
                models: catalogue.models,
                default_model: catalogue.default_model,
                fetched_at: tiechui_session::now_ms(),
            }),
        };
        {
            let mut state = lock(&state_ref);
            if let Ok(ref ok) = result {
                state.entries.insert(runtime.clone(), ok.clone());
            }
            state.inflight.remove(&runtime);
        }
        cleanup.armed = false;
        let _ = tx.send(Some(result));
    });
}

async fn wait_inflight(mut rx: InFlight) -> Result<RuntimeModelsResult, String> {
    let value = rx
        .wait_for(Option::is_some)
        .await
        .map_err(|_| "runtime models fetch cancelled".to_owned())?;
    value
        .clone()
        .unwrap_or_else(|| Err("runtime models fetch returned no result".to_owned()))
}

pub(super) fn native_models(home: &Path) -> Result<RuntimeModelsResult, String> {
    let configured =
        tiechui_config::load_providers(&home.join("providers.toml")).map_err(|e| e.to_string())?;
    let default_model = crate::setup::user_config(&home.join("config.toml"))
        .ok()
        .and_then(|config| config.model);
    let models = configured
        .into_iter()
        .flat_map(|(provider, config)| {
            config.models.into_iter().map(move |model| {
                let thinking_levels: Vec<ThinkingLevel> = tiechui_providers::offered(&model)
                    .into_iter()
                    .map(|level| level.map_or(ThinkingLevel::Off, providers::convert))
                    .collect();
                ModelInfo {
                    provider: provider.clone(),
                    id: model.id,
                    context_window: model.context_window,
                    reasoning: model.reasoning,
                    thinking_levels,
                    runtime_options: None,
                }
            })
        })
        .collect();
    Ok(RuntimeModelsResult {
        runtime: DEFAULT_RUNTIME.to_owned(),
        models,
        default_model,
        fetched_at: tiechui_session::now_ms(),
    })
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tiechui_protocol::RuntimeCapabilities;
    use tiechui_runtime::{Backend, ModelCatalogue, Probe};
    use tokio::sync::Notify;

    use super::*;

    struct ControlledDriver {
        calls: AtomicUsize,
        started: Notify,
        release: Notify,
        fail_until: AtomicUsize,
    }

    impl ControlledDriver {
        fn new(fail_until: usize) -> Arc<Self> {
            Arc::new(Self {
                calls: AtomicUsize::new(0),
                started: Notify::new(),
                release: Notify::new(),
                fail_until: AtomicUsize::new(fail_until),
            })
        }
    }

    impl Driver for ControlledDriver {
        fn id(&self) -> &'static str {
            "mock-ext"
        }

        fn label(&self) -> &'static str {
            "Mock"
        }

        fn capabilities(&self) -> RuntimeCapabilities {
            RuntimeCapabilities::minimal()
        }

        fn gated_ops(&self) -> &'static [&'static str] {
            &[]
        }

        fn probe<'life0, 'life1, 'async_trait>(
            &'life0 self,
            _: &'life1 Launch,
        ) -> Pin<Box<dyn Future<Output = Probe> + Send + 'async_trait>>
        where
            'life0: 'async_trait,
            'life1: 'async_trait,
            Self: 'async_trait,
        {
            Box::pin(async {
                Probe {
                    available: true,
                    version: Some("1.0.0".into()),
                    path: None,
                    reason: None,
                }
            })
        }

        fn list_models<'life0, 'life1, 'async_trait>(
            &'life0 self,
            _: &'life1 Launch,
        ) -> Pin<Box<dyn Future<Output = Result<ModelCatalogue, String>> + Send + 'async_trait>>
        where
            'life0: 'async_trait,
            'life1: 'async_trait,
            Self: 'async_trait,
        {
            Box::pin(async move {
                let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
                self.started.notify_waiters();
                self.release.notified().await;
                if n <= self.fail_until.load(Ordering::SeqCst) {
                    return Err(format!("transient failure #{n}"));
                }
                Ok(ModelCatalogue {
                    models: vec![ModelInfo {
                        provider: "mock-ext".into(),
                        id: format!("model-v{n}"),
                        context_window: 0,
                        reasoning: false,
                        thinking_levels: Vec::new(),
                        runtime_options: None,
                    }],
                    default_model: Some(format!("model-v{n}")),
                })
            })
        }

        fn backend(&self, _: &Launch) -> Result<Box<dyn Backend>, String> {
            Err("unused".into())
        }
    }

    #[tokio::test]
    async fn runtimes_models_cache_single_flight_refresh_and_failure_isolation() {
        let cache = Arc::new(RuntimeModelCache::default());
        let driver = ControlledDriver::new(1);
        let shutdown = CancellationToken::new();

        // First call fails — failure must not be cached.
        let started = driver.started.notified();
        let c1 = cache.clone();
        let d1: Arc<dyn Driver> = driver.clone();
        let s1 = shutdown.clone();
        let failing = tokio::spawn(async move { c1.get(d1, Launch::default(), false, s1).await });
        started.await;
        driver.release.notify_one();
        let err = failing.await.unwrap().unwrap_err();
        assert_eq!(err, "transient failure #1");
        assert_eq!(driver.calls.load(Ordering::SeqCst), 1);

        // Two concurrent cold requests coalesce into a single driver call.
        let started = driver.started.notified();
        let c_a = cache.clone();
        let d_a: Arc<dyn Driver> = driver.clone();
        let s_a = shutdown.clone();
        let req_a = tokio::spawn(async move { c_a.get(d_a, Launch::default(), false, s_a).await });
        started.await;

        let c_b = cache.clone();
        let d_b: Arc<dyn Driver> = driver.clone();
        let s_b = shutdown.clone();
        let req_b = tokio::spawn(async move { c_b.get(d_b, Launch::default(), false, s_b).await });
        tokio::task::yield_now().await;
        assert_eq!(driver.calls.load(Ordering::SeqCst), 2);
        driver.release.notify_waiters();

        let res_a = req_a.await.unwrap().unwrap();
        let res_b = req_b.await.unwrap().unwrap();
        assert_eq!(res_a, res_b);
        assert_eq!(res_a.models[0].id, "model-v2");
        assert_eq!(driver.calls.load(Ordering::SeqCst), 2);

        // Cache hit does not invoke driver again.
        let cached = cache
            .get(driver.clone(), Launch::default(), false, shutdown.clone())
            .await
            .unwrap();
        assert_eq!(cached, res_a);
        assert_eq!(driver.calls.load(Ordering::SeqCst), 2);

        // Explicit refresh bypasses cache and updates the cached value.
        let started = driver.started.notified();
        let c_r = cache.clone();
        let d_r: Arc<dyn Driver> = driver.clone();
        let s_r = shutdown.clone();
        let req_r = tokio::spawn(async move { c_r.get(d_r, Launch::default(), true, s_r).await });
        started.await;
        driver.release.notify_one();
        let refreshed = req_r.await.unwrap().unwrap();
        assert_eq!(refreshed.models[0].id, "model-v3");
        assert_eq!(driver.calls.load(Ordering::SeqCst), 3);

        // Subsequent refresh failure clears stale cache and does not cache the failure.
        driver.fail_until.store(4, Ordering::SeqCst);
        let started = driver.started.notified();
        let c_f = cache.clone();
        let d_f: Arc<dyn Driver> = driver.clone();
        let s_f = shutdown.clone();
        let req_f = tokio::spawn(async move { c_f.get(d_f, Launch::default(), true, s_f).await });
        started.await;
        driver.release.notify_one();
        assert!(req_f.await.unwrap().is_err());

        let started = driver.started.notified();
        let c_after = cache.clone();
        let d_after: Arc<dyn Driver> = driver.clone();
        let s_after = shutdown.clone();
        let req_after = tokio::spawn(async move {
            c_after
                .get(d_after, Launch::default(), false, s_after)
                .await
        });
        started.await;
        driver.release.notify_one();
        let recovered = req_after.await.unwrap().unwrap();
        assert_eq!(recovered.models[0].id, "model-v5");
        assert_eq!(driver.calls.load(Ordering::SeqCst), 5);
    }
}
