//! 独立 OS 算力线程池：将高耗时聚类计算与 `/health` 探活从 Tokio 公共 `spawn_blocking` 池彻底隔离。
//!
//! 解决痛点：
//! 1. `/api/search/cluster` 与 `/api/search/cluster/session/run` 的重型 CPU 聚类任务不再挤占
//!    Tokio 共享 blocking 池，避免拖慢 `DecisionRuntime` 与其它 HTTP 路由；
//! 2. `/health` 探活独占 1 条专用探活线程，即便聚类算力池满载，探活仍能毫秒级响应。

use std::sync::{mpsc, Arc, Mutex, OnceLock};

type Job = Box<dyn FnOnce() + Send + 'static>;

/// 固定线程数的轻量专用 OS 线程池（零额外 crate 依赖，支持有界队列背压与 panic 隔离不杀线程）
pub struct DedicatedThreadPool {
    tx: Mutex<mpsc::SyncSender<Job>>,
}

impl DedicatedThreadPool {
    pub fn new(name_prefix: &'static str, worker_count: usize, max_queue: usize) -> Self {
        let count = worker_count.max(1);
        let queue_cap = max_queue.max(count);
        let (tx, rx) = mpsc::sync_channel::<Job>(queue_cap);
        let shared_rx = Arc::new(Mutex::new(rx));

        for idx in 0..count {
            let rx_clone = Arc::clone(&shared_rx);
            let thread_name = format!("{}-{}", name_prefix, idx);
            if let Err(err) = std::thread::Builder::new().name(thread_name.clone()).spawn(move || {
                loop {
                    let job = {
                        let guard = match rx_clone.lock() {
                            Ok(g) => g,
                            Err(poisoned) => poisoned.into_inner(),
                        };
                        guard.recv()
                    };
                    match job {
                        Ok(task) => task(),
                        Err(_) => break,
                    }
                }
            }) {
                tracing::warn!(
                    "[ComputePools] 专用线程池创建工作线程失败 (thread={}): {}",
                    thread_name,
                    err
                );
            }
        }

        Self { tx: Mutex::new(tx) }
    }

    /// 异步派发同步闭包到当前专用线程池，并把返回值或 panic 原因通过 oneshot 送回 Tokio；
    /// 队列满载时快速失败（背压），避免超时重试在无界队列中无限堆积。
    pub async fn spawn<F, R>(&self, f: F) -> Result<R, String>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        let (res_tx, res_rx) = tokio::sync::oneshot::channel::<Result<R, String>>();
        let job: Job = Box::new(move || {
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).map_err(|p| {
                if let Some(s) = p.downcast_ref::<&str>() {
                    format!("worker panic: {}", s)
                } else if let Some(s) = p.downcast_ref::<String>() {
                    format!("worker panic: {}", s)
                } else {
                    "worker panic: unknown payload".to_string()
                }
            });
            let _ = res_tx.send(outcome);
        });

        {
            let guard = self
                .tx
                .lock()
                .map_err(|_| "dedicated pool sender lock poisoned".to_string())?;
            guard.try_send(job).map_err(|err| match err {
                mpsc::TrySendError::Full(_) => "dedicated pool queue full".to_string(),
                mpsc::TrySendError::Disconnected(_) => {
                    "dedicated pool worker channel closed".to_string()
                }
            })?;
        }

        match res_rx.await {
            Ok(inner) => inner,
            Err(_) => Err("dedicated pool task dropped before completion".to_string()),
        }
    }
}

/// 聚类专用算力池（2 条固定 OS 线程 + 32 有界队列，与 Tokio blocking 池和 DecisionRuntime 隔离）
pub fn cluster_compute_pool() -> &'static DedicatedThreadPool {
    static POOL: OnceLock<DedicatedThreadPool> = OnceLock::new();
    POOL.get_or_init(|| DedicatedThreadPool::new("omni-cluster-worker", 2, 32))
}

/// `/health` 专用探活线程池（2 条固定 OS 线程 + 16 有界队列，严禁被聚类任务抢占并防单点慢探活队头阻塞）
pub fn health_probe_pool() -> &'static DedicatedThreadPool {
    static POOL: OnceLock<DedicatedThreadPool> = OnceLock::new();
    POOL.get_or_init(|| DedicatedThreadPool::new("omni-health-probe", 2, 16))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    #[tokio::test]
    async fn dedicated_pool_survives_worker_panic_and_serves_subsequent_jobs() {
        let pool = DedicatedThreadPool::new("test-panic-pool", 1, 4);
        let err = pool
            .spawn(|| -> usize {
                panic!("boom-in-worker");
            })
            .await
            .expect_err("panic 应被捕获并返回 Err");
        assert!(err.contains("boom-in-worker"));

        let ok = pool.spawn(|| 42usize).await.expect("后续任务应正常执行");
        assert_eq!(ok, 42);
    }

    #[tokio::test]
    async fn health_probe_pool_stays_fast_while_cluster_pool_is_saturated() {
        let release = Arc::new(AtomicBool::new(false));
        let mut blockers = Vec::new();
        for _ in 0..2 {
            let flag = Arc::clone(&release);
            blockers.push(tokio::spawn(async move {
                let _ = cluster_compute_pool()
                    .spawn(move || {
                        while !flag.load(Ordering::Relaxed) {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                    })
                    .await;
            }));
        }

        // 等阻塞任务进入 cluster_compute_pool 的 2 个 worker
        tokio::time::sleep(Duration::from_millis(25)).await;

        let started = Instant::now();
        let probe = health_probe_pool()
            .spawn(|| true)
            .await
            .expect("health 探活不应受聚类池满载影响");
        let elapsed = started.elapsed();

        release.store(true, Ordering::Relaxed);
        for handle in blockers {
            let _ = handle.await;
        }

        assert!(probe);
        assert!(
            elapsed < Duration::from_millis(200),
            "health_probe_pool 耗时过长: {:?}",
            elapsed
        );
    }
}
