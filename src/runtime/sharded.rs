//! In-process sharded thread-per-core `current_thread` worker runtime.
//!
//! Eliminates cross-core Tokio work-stealing, shared `epoll` contention, and
//! `BufferPool` mutex contention by giving each pinned OS thread its own
//! `current_thread` Tokio runtime, backend pools, and local `BufferPool`,
//! while sharing cache, availability, metrics, and auth state across workers.
//!
//! A single `TcpListener` on the control runtime accepts client sockets and
//! dispatches detached `std::net::TcpStream` handles using least-active-connections
//! with round-robin tie-breaking so connections stay evenly balanced across workers.

use crate::config::Config;
use crate::types::{MaxConnections, ThreadCount};
use anyhow::{Context, Result};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{error, info, warn};

/// Minimum per-worker regular buffer count when partitioning a non-zero pool.
pub const MIN_WORKER_BUFFER_POOL_COUNT: usize = 4;

/// Minimum per-worker capture buffer count when partitioning a non-zero pool.
pub const MIN_WORKER_CAPTURE_POOL_COUNT: usize = 2;

/// Minimum backend connections required per pinned sharded worker.
///
/// Below 4 connections per pinned `current_thread` worker, both backend pool
/// fragmentation and `epoll_wait` wake latency degrade low-depth workloads, so
/// falling back to `multi_thread` is faster and avoids per-shard starvation.
pub const MIN_CONNECTIONS_PER_SHARDED_WORKER: usize = 4;

/// Partition `total` evenly across `workers` using `base + 1` for the first `total % workers` workers.
///
/// # Panics
/// Panics if `workers == 0`.
#[must_use]
pub fn partition_budget(total: usize, workers: usize) -> Vec<usize> {
    assert!(workers > 0, "worker count must be greater than zero");
    (0..workers)
        .map(|worker_index| partition_budget_for_worker(total, workers, worker_index))
        .collect()
}

/// Compute the budget slice assigned to `worker_index` out of `workers`.
///
/// # Panics
/// Panics if `workers == 0` or `worker_index >= workers`.
#[must_use]
pub const fn partition_budget_for_worker(
    total: usize,
    workers: usize,
    worker_index: usize,
) -> usize {
    assert!(workers > 0, "worker count must be greater than zero");
    assert!(worker_index < workers, "worker index out of bounds");
    let base = total / workers;
    let rem = total % workers;
    base + if worker_index < rem { 1 } else { 0 }
}

/// Explain why sharded thread-per-core worker mode is ineligible, if so.
#[must_use]
pub fn sharded_worker_ineligibility_reason(
    config: &Config,
    worker_threads: usize,
) -> Option<String> {
    if worker_threads <= 1 {
        return Some(format!("worker_threads={worker_threads} <= 1"));
    }
    if config.servers.is_empty() {
        return Some("no backend servers configured".to_string());
    }
    // Below 4 connections per pinned `current_thread` worker, both backend pool
    // fragmentation and `epoll_wait` wake latency degrade low-depth workloads
    // (e.g. 16 depth-1 clients across 8 workers = 2 sockets/worker), so falling
    // back to `multi_thread` is faster and avoids per-shard starvation.
    let min_connections = worker_threads.saturating_mul(MIN_CONNECTIONS_PER_SHARDED_WORKER);
    for server in &config.servers {
        if server.max_connections.get() < min_connections {
            return Some(format!(
                "backend '{}' has max_connections={} < worker_threads*{}={min_connections}",
                server.name,
                server.max_connections.get(),
                MIN_CONNECTIONS_PER_SHARDED_WORKER,
            ));
        }
    }
    None
}

/// Check whether `config` and `worker_threads` qualify for sharded thread-per-core worker mode.
#[must_use]
pub fn is_sharded_worker_eligible(config: &Config, worker_threads: usize) -> bool {
    sharded_worker_ineligibility_reason(config, worker_threads).is_none()
}

fn partition_pool_count(total: usize, workers: usize, worker_index: usize, floor: usize) -> usize {
    if total == 0 {
        0
    } else {
        partition_budget_for_worker(total, workers, worker_index).max(floor)
    }
}

#[cfg(target_os = "linux")]
const DEFAULT_IDLE_SPLICE_PIPE_BUDGET: usize = crate::stream::DEFAULT_MAX_IDLE_PIPE_PAIRS;
#[cfg(not(target_os = "linux"))]
const DEFAULT_IDLE_SPLICE_PIPE_BUDGET: usize = 16;

/// Compute the per-worker idle splice pipe pair cache limit so the sum across
/// all workers stays equal to the default single-pool idle budget and leaves
/// headroom under the process-wide live splice pipe cap.
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
#[must_use]
pub(crate) const fn partition_idle_splice_pipes_for_worker(
    worker_count: usize,
    worker_index: usize,
) -> usize {
    partition_budget_for_worker(DEFAULT_IDLE_SPLICE_PIPE_BUDGET, worker_count, worker_index)
}

/// Build the per-worker configuration with partitioned backend and buffer budgets.
///
/// # Panics
/// Panics if `workers == 0`, `worker_index >= workers`, or a backend has `max_connections < workers`.
#[must_use]
pub fn partition_config_for_worker(config: &Config, workers: usize, worker_index: usize) -> Config {
    let mut worker_config = config.clone();
    worker_config.proxy.threads = ThreadCount::DEFAULT;

    for server in &mut worker_config.servers {
        let budget =
            partition_budget_for_worker(server.max_connections.get(), workers, worker_index);
        server.max_connections =
            MaxConnections::try_new(budget).expect("eligible backend max_connections >= workers");
    }

    worker_config.memory.buffer_pool_count = partition_pool_count(
        config.memory.buffer_pool_count,
        workers,
        worker_index,
        MIN_WORKER_BUFFER_POOL_COUNT,
    );
    worker_config.memory.capture_pool_count = partition_pool_count(
        config.memory.capture_pool_count,
        workers,
        worker_index,
        MIN_WORKER_CAPTURE_POOL_COUNT,
    );

    worker_config
}

/// RAII guard tracking an active client connection assigned to a sharded worker.
#[derive(Debug)]
pub(crate) struct WorkerConnectionGuard {
    active_connections: Arc<AtomicUsize>,
}

impl WorkerConnectionGuard {
    fn acquire(active_connections: &Arc<AtomicUsize>) -> Self {
        active_connections.fetch_add(1, Ordering::AcqRel);
        Self {
            active_connections: Arc::clone(active_connections),
        }
    }
}

impl Drop for WorkerConnectionGuard {
    fn drop(&mut self) {
        self.active_connections.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Detached client TCP stream handed off from the control acceptor to a worker runtime.
pub(crate) struct DispatchedConnection {
    pub(crate) stream: std::net::TcpStream,
    pub(crate) addr: SocketAddr,
    pub(crate) _guard: WorkerConnectionGuard,
}

#[derive(Debug, Clone)]
struct WorkerDispatchSlot {
    active_connections: Arc<AtomicUsize>,
    conn_tx: mpsc::UnboundedSender<DispatchedConnection>,
}

/// Least-active-connections (round-robin tie-break) connection dispatcher across workers.
#[derive(Debug)]
pub struct ShardedDispatcher {
    slots: Vec<WorkerDispatchSlot>,
    next_worker: usize,
}

impl ShardedDispatcher {
    fn new(slots: Vec<WorkerDispatchSlot>) -> Self {
        Self {
            slots,
            next_worker: 0,
        }
    }

    /// Pick the worker with the fewest active connections, breaking ties round-robin.
    fn select_worker(&mut self) -> usize {
        let worker_count = self.slots.len();
        let mut best_worker = self.next_worker % worker_count;
        let mut best_active = self.slots[best_worker]
            .active_connections
            .load(Ordering::Acquire);

        for offset in 1..worker_count {
            let candidate = (self.next_worker + offset) % worker_count;
            let active = self.slots[candidate]
                .active_connections
                .load(Ordering::Acquire);
            if active < best_active {
                best_active = active;
                best_worker = candidate;
            }
        }

        self.next_worker = (best_worker + 1) % worker_count;
        best_worker
    }

    /// Detach an accepted Tokio stream from the control reactor and dispatch it to a worker.
    ///
    /// # Errors
    /// Returns an error if converting the stream to `std::net::TcpStream` fails or if the
    /// target worker dispatch channel is closed.
    pub fn dispatch_tokio(
        &mut self,
        stream: tokio::net::TcpStream,
        addr: SocketAddr,
    ) -> Result<()> {
        let std_stream = stream
            .into_std()
            .context("Failed to detach accepted TcpStream from control reactor")?;
        self.dispatch_std_nonblocking(std_stream, addr)
    }

    /// Dispatch a `std::net::TcpStream` to the least-loaded worker after ensuring non-blocking mode.
    ///
    /// # Errors
    /// Returns an error if setting non-blocking mode fails or the target worker channel is closed.
    pub fn dispatch_std(
        &mut self,
        std_stream: std::net::TcpStream,
        addr: SocketAddr,
    ) -> Result<()> {
        std_stream
            .set_nonblocking(true)
            .context("Failed to mark dispatched TcpStream non-blocking")?;
        self.dispatch_std_nonblocking(std_stream, addr)
    }

    fn dispatch_std_nonblocking(
        &mut self,
        std_stream: std::net::TcpStream,
        addr: SocketAddr,
    ) -> Result<()> {
        let worker_index = self.select_worker();
        let slot = &self.slots[worker_index];
        // Increment before sending so simultaneous bursts see the new in-flight connection immediately.
        let guard = WorkerConnectionGuard::acquire(&slot.active_connections);
        slot.conn_tx
            .send(DispatchedConnection {
                stream: std_stream,
                addr,
                _guard: guard,
            })
            .map_err(|_| anyhow::anyhow!("Worker {worker_index} dispatch channel closed"))?;
        Ok(())
    }

    /// Snapshot active connection counts per worker in worker-index order.
    #[must_use]
    pub fn active_connections(&self) -> Vec<usize> {
        self.slots
            .iter()
            .map(|slot| slot.active_connections.load(Ordering::Acquire))
            .collect()
    }
}

/// Per-worker monitoring handles exposed to the control runtime's TUI and dashboard.
#[derive(Debug, Clone)]
pub struct WorkerHandles {
    pub router: Arc<crate::router::BackendSelector>,
    pub buffer_pool: crate::pool::BufferPool,
    pub active_connections: Arc<AtomicUsize>,
}

/// Input bundle for spawning a set of sharded `current_thread` workers.
pub struct ShardedWorkersConfig {
    pub worker_count: usize,
    pub config: Config,
    pub routing_mode: crate::RoutingMode,
    pub shared_state: crate::SharedProxyState,
    pub cpu_pinning: bool,
    pub shutdown_tx: watch::Sender<bool>,
    pub shutdown_rx: watch::Receiver<bool>,
}

/// Build the `current_thread` control runtime for `worker_threads` sharded workers.
///
/// The control runtime handles the single listener, dashboard/TUI, and lifecycle tasks without
/// pinning itself to a worker core.
///
/// # Errors
/// Returns an error if building the Tokio `current_thread` runtime fails.
pub fn build_sharded_control_runtime(worker_threads: usize) -> Result<tokio::runtime::Runtime> {
    info!("Starting NNTP proxy control runtime for {worker_threads} sharded workers");
    let mut builder = tokio::runtime::Builder::new_current_thread();
    builder
        .thread_stack_size(crate::runtime::TOKIO_WORKER_THREAD_STACK_SIZE)
        .enable_all();
    #[cfg(all(feature = "hotlap-tokio", tokio_unstable))]
    crate::runtime::install_hotlap_tokio(&mut builder);
    let rt = builder
        .build()
        .context("Failed to build sharded control Tokio runtime")?;
    #[cfg(feature = "hotlap-tokio")]
    crate::runtime::start_hotlap_runtime_metrics(rt.handle().clone());
    Ok(rt)
}

/// Join handles for spawned sharded worker OS threads.
pub struct WorkerThreadGroup(Vec<std::thread::JoinHandle<()>>);

impl WorkerThreadGroup {
    /// Wait for all worker OS threads to exit, propagating any thread panic.
    ///
    /// Joins every worker thread even after an earlier thread panics so no worker outlives
    /// shared cache shutdown.
    ///
    /// # Errors
    /// Returns an error if joining the blocking task or any worker thread fails.
    pub async fn join_all(self) -> Result<()> {
        tokio::task::spawn_blocking(move || {
            let mut first_panic = None;
            for (worker_index, handle) in self.0.into_iter().enumerate() {
                if handle.join().is_err() {
                    error!(worker_index, "Sharded worker thread panicked");
                    if first_panic.is_none() {
                        first_panic =
                            Some(anyhow::anyhow!("worker thread {worker_index} panicked"));
                    }
                }
            }
            first_panic.map_or(Ok(()), Err)
        })
        .await
        .context("Failed to join worker thread cleanup task")?
    }
}

/// Active sharded worker pool handles, connection dispatcher, and completion channels.
pub struct ShardedWorkerSet {
    pub handles: Vec<WorkerHandles>,
    pub dispatcher: ShardedDispatcher,
    pub prewarm_rxs: Vec<oneshot::Receiver<Result<()>>>,
    pub worker_done_rx: mpsc::Receiver<(usize, Result<()>)>,
    pub threads: WorkerThreadGroup,
}

/// Inputs for the control runtime's single-listener sharded accept and dispatch loop.
pub struct ShardedAcceptConfig {
    pub listener: tokio::net::TcpListener,
    pub dispatcher: ShardedDispatcher,
    pub shutdown_tx: watch::Sender<bool>,
    pub shutdown_rx: watch::Receiver<bool>,
    pub worker_done_rx: mpsc::Receiver<(usize, Result<()>)>,
    pub worker_count: usize,
}

struct WorkerDoneGuard {
    worker_index: usize,
    done_tx: mpsc::Sender<(usize, Result<()>)>,
    completed: bool,
}

impl WorkerDoneGuard {
    const fn new(worker_index: usize, done_tx: mpsc::Sender<(usize, Result<()>)>) -> Self {
        Self {
            worker_index,
            done_tx,
            completed: false,
        }
    }

    fn finish(mut self, result: Result<()>) {
        self.completed = true;
        let _ = self.done_tx.try_send((self.worker_index, result));
    }
}

impl Drop for WorkerDoneGuard {
    fn drop(&mut self) {
        if !self.completed {
            let _ = self.done_tx.try_send((
                self.worker_index,
                Err(anyhow::anyhow!(
                    "worker {} terminated unexpectedly",
                    self.worker_index
                )),
            ));
        }
    }
}

struct WorkerAsyncContext {
    worker_index: usize,
    worker_config: Config,
    routing_mode: crate::RoutingMode,
    shared_state: crate::SharedProxyState,
    #[cfg(target_os = "linux")]
    max_idle_splice_pipes: usize,
    active_connections: Arc<AtomicUsize>,
    conn_rx: mpsc::UnboundedReceiver<DispatchedConnection>,
    shutdown_rx: watch::Receiver<bool>,
    init_tx: oneshot::Sender<Result<WorkerHandles>>,
    prewarm_tx: oneshot::Sender<Result<()>>,
}

struct WorkerLaunchParams {
    #[cfg(target_os = "linux")]
    worker_core: Option<usize>,
    #[cfg(target_os = "linux")]
    blocking_affinity: Option<rustix::thread::CpuSet>,
    async_ctx: WorkerAsyncContext,
    worker_done_tx: mpsc::Sender<(usize, Result<()>)>,
}

fn run_worker_thread(params: WorkerLaunchParams) {
    let WorkerLaunchParams {
        #[cfg(target_os = "linux")]
        worker_core,
        #[cfg(target_os = "linux")]
        blocking_affinity,
        async_ctx,
        worker_done_tx,
    } = params;
    let worker_index = async_ctx.worker_index;

    let done_guard = WorkerDoneGuard::new(worker_index, worker_done_tx);

    #[cfg(target_os = "linux")]
    if let Some(core) = worker_core {
        crate::runtime::pin_current_thread_to_cpu(core);
    }

    let mut builder = tokio::runtime::Builder::new_current_thread();
    builder
        .thread_stack_size(crate::runtime::TOKIO_WORKER_THREAD_STACK_SIZE)
        .enable_all();
    #[cfg(all(feature = "hotlap-tokio", tokio_unstable))]
    crate::runtime::install_hotlap_tokio(&mut builder);
    #[cfg(target_os = "linux")]
    if let Some(affinity) = blocking_affinity {
        builder.on_thread_start(move || {
            crate::runtime::restore_current_thread_affinity(&affinity);
        });
    }

    let rt = match builder.build() {
        Ok(rt) => rt,
        Err(err) => {
            let msg = format!("Failed to build worker {worker_index} runtime: {err}");
            let _ = async_ctx.init_tx.send(Err(anyhow::anyhow!(msg.clone())));
            let _ = async_ctx.prewarm_tx.send(Ok(()));
            done_guard.finish(Err(anyhow::anyhow!(msg)));
            return;
        }
    };

    let result = rt.block_on(run_worker_async(async_ctx));
    done_guard.finish(result);
}

async fn run_worker_async(ctx: WorkerAsyncContext) -> Result<()> {
    let WorkerAsyncContext {
        #[cfg_attr(not(tokio_unstable), expect(unused_variables))]
        worker_index,
        worker_config,
        routing_mode,
        shared_state,
        #[cfg(target_os = "linux")]
        max_idle_splice_pipes,
        active_connections,
        conn_rx,
        mut shutdown_rx,
        init_tx,
        prewarm_tx,
    } = ctx;
    let builder = crate::NntpProxy::builder(worker_config)
        .with_routing_mode(routing_mode)
        .with_shared_state(shared_state);
    #[cfg(target_os = "linux")]
    let builder = builder.with_max_idle_splice_pipes(max_idle_splice_pipes);
    let proxy = match builder.build().await {
        Ok(proxy) => Arc::new(proxy),
        Err(err) => {
            let _ = init_tx.send(Err(anyhow::anyhow!("{err:#}")));
            let _ = prewarm_tx.send(Ok(()));
            return Err(err);
        }
    };

    let _ = init_tx.send(Ok(WorkerHandles {
        router: Arc::clone(proxy.router()),
        buffer_pool: proxy.buffer_pool().clone(),
        active_connections,
    }));

    let prewarm_outcome = tokio::select! {
        biased;
        _ = crate::runtime::wait_for_watch_true(&mut shutdown_rx) => None,
        res = proxy.prewarm_connections() => Some(res),
    };
    match prewarm_outcome {
        None => {
            let _ = prewarm_tx.send(Ok(()));
            proxy.graceful_shutdown_pools().await;
            return Ok(());
        }
        Some(Err(err)) => {
            let _ = prewarm_tx.send(Err(anyhow::anyhow!("{err:#}")));
            proxy.graceful_shutdown_pools().await;
            return Err(err);
        }
        Some(Ok(())) => {
            let _ = prewarm_tx.send(Ok(()));
        }
    }

    crate::runtime::spawn_idle_connection_clearer(&proxy);
    #[cfg(tokio_unstable)]
    crate::runtime::spawn_worker_tokio_runtime_metrics_logger(worker_index);

    crate::runtime::run_ingress_loop_with_shutdown(
        proxy,
        crate::runtime::ConnectionIngress::Dispatched(conn_rx),
        crate::runtime::AcceptShutdown::Watch(shutdown_rx),
        routing_mode,
        crate::runtime::AcceptPoolShutdown::PoolsOnly,
    )
    .await
}

/// Spawn `cfg.worker_count` pinned `current_thread` worker runtimes and wait
/// for each worker to finish building its proxy and pools.
///
/// # Errors
/// Returns an error if the configuration is ineligible for sharded workers,
/// any worker thread fails to spawn, or any worker fails to build its proxy.
pub async fn spawn_sharded_workers(cfg: ShardedWorkersConfig) -> Result<ShardedWorkerSet> {
    let worker_count = cfg.worker_count;
    if let Some(reason) = sharded_worker_ineligibility_reason(&cfg.config, worker_count) {
        anyhow::bail!("Sharded workers ineligible: {reason}");
    }

    #[cfg(target_os = "linux")]
    let (cores, blocking_affinity) = if cfg.cpu_pinning {
        let cores = crate::runtime::available_cpu_cores(worker_count);
        let blocking = rustix::thread::sched_getaffinity(None)
            .ok()
            .map(|inherited| crate::runtime::blocking_thread_affinity(&inherited, &cores));
        (cores, blocking)
    } else {
        (Vec::new(), None)
    };

    let (worker_done_tx, worker_done_rx) = mpsc::channel(worker_count);
    let mut init_rxs = Vec::with_capacity(worker_count);
    let mut prewarm_rxs = Vec::with_capacity(worker_count);
    let mut threads = Vec::with_capacity(worker_count);
    let mut dispatch_slots = Vec::with_capacity(worker_count);

    for worker_index in 0..worker_count {
        let (init_tx, init_rx) = oneshot::channel();
        let (prewarm_tx, prewarm_rx) = oneshot::channel();
        let (conn_tx, conn_rx) = mpsc::unbounded_channel();
        let active_connections = Arc::new(AtomicUsize::new(0));
        let worker_config = partition_config_for_worker(&cfg.config, worker_count, worker_index);

        #[cfg(target_os = "linux")]
        let worker_core = if cores.is_empty() {
            None
        } else {
            Some(cores[worker_index % cores.len()])
        };

        let params = WorkerLaunchParams {
            #[cfg(target_os = "linux")]
            worker_core,
            #[cfg(target_os = "linux")]
            blocking_affinity,
            async_ctx: WorkerAsyncContext {
                worker_index,
                worker_config,
                routing_mode: cfg.routing_mode,
                shared_state: cfg.shared_state.clone(),
                #[cfg(target_os = "linux")]
                max_idle_splice_pipes: partition_idle_splice_pipes_for_worker(
                    worker_count,
                    worker_index,
                ),
                active_connections: Arc::clone(&active_connections),
                conn_rx,
                shutdown_rx: cfg.shutdown_rx.clone(),
                init_tx,
                prewarm_tx,
            },
            worker_done_tx: worker_done_tx.clone(),
        };

        match std::thread::Builder::new()
            .name(format!("nntp-worker-{worker_index}"))
            .stack_size(crate::runtime::TOKIO_WORKER_THREAD_STACK_SIZE)
            .spawn(move || run_worker_thread(params))
        {
            Ok(handle) => {
                threads.push(handle);
                init_rxs.push(init_rx);
                prewarm_rxs.push(prewarm_rx);
                dispatch_slots.push(WorkerDispatchSlot {
                    active_connections,
                    conn_tx,
                });
            }
            Err(err) => {
                let _ = cfg.shutdown_tx.send(true);
                join_threads_blocking(threads).await;
                return Err(err).with_context(|| {
                    format!("Failed to spawn worker thread {worker_index}/{worker_count}")
                });
            }
        }
    }

    let mut handles = Vec::with_capacity(worker_count);
    for (worker_index, init_rx) in init_rxs.into_iter().enumerate() {
        match init_rx.await {
            Ok(Ok(handle)) => handles.push(handle),
            Ok(Err(err)) => {
                let _ = cfg.shutdown_tx.send(true);
                join_threads_blocking(threads).await;
                return Err(err);
            }
            Err(_) => {
                let _ = cfg.shutdown_tx.send(true);
                join_threads_blocking(threads).await;
                anyhow::bail!("Worker {worker_index} exited before initialization completed");
            }
        }
    }

    Ok(ShardedWorkerSet {
        handles,
        dispatcher: ShardedDispatcher::new(dispatch_slots),
        prewarm_rxs,
        worker_done_rx,
        threads: WorkerThreadGroup(threads),
    })
}

/// Accept client connections on a single listener and dispatch them across sharded workers.
///
/// Stops when shutdown is signaled or any worker exits unexpectedly, drops the listener and
/// worker dispatch channels immediately, and waits for all workers to finish reporting.
///
/// # Errors
/// Returns the first dispatch failure or worker failure encountered.
pub async fn run_sharded_accept_loop(cfg: ShardedAcceptConfig) -> Result<()> {
    let ShardedAcceptConfig {
        listener,
        dispatcher,
        shutdown_tx,
        shutdown_rx,
        worker_done_rx,
        worker_count,
    } = cfg;
    run_sharded_accept_loop_with(
        listener,
        dispatcher,
        shutdown_tx,
        shutdown_rx,
        worker_done_rx,
        worker_count,
    )
    .await
}

async fn run_sharded_accept_loop_with<L: crate::runtime::TcpAcceptSource>(
    listener: L,
    mut dispatcher: ShardedDispatcher,
    shutdown_tx: watch::Sender<bool>,
    mut shutdown_rx: watch::Receiver<bool>,
    mut worker_done_rx: mpsc::Receiver<(usize, Result<()>)>,
    worker_count: usize,
) -> Result<()> {
    let mut first_error: Option<anyhow::Error> = None;
    let mut completed_workers = 0usize;
    let mut accept_monitor = crate::network::AcceptErrorMonitor::default();
    let mut accept_backoff: Option<std::pin::Pin<Box<tokio::time::Sleep>>> = None;

    loop {
        tokio::select! {
            biased;

            _ = crate::runtime::wait_for_watch_true(&mut shutdown_rx) => {
                info!("Shutdown initiated, stopping sharded accept loop");
                let _ = shutdown_tx.send(true);
                break;
            }

            done = worker_done_rx.recv() => {
                match done {
                    Some((worker_index, Ok(()))) => {
                        completed_workers += 1;
                        warn!(worker_index, "Worker exited before shutdown; stopping remaining workers");
                        let _ = shutdown_tx.send(true);
                        break;
                    }
                    Some((worker_index, Err(err))) => {
                        completed_workers += 1;
                        error!(worker_index, error = %err, "Sharded worker failed");
                        if first_error.is_none() {
                            first_error = Some(err);
                        }
                        let _ = shutdown_tx.send(true);
                        break;
                    }
                    None => {
                        let _ = shutdown_tx.send(true);
                        break;
                    }
                }
            }

            () = crate::network::wait_optional_backoff(&mut accept_backoff), if accept_backoff.is_some() => {
                accept_backoff = None;
            }

            accept_res = crate::runtime::TcpAcceptSource::accept(&listener), if accept_backoff.is_none() => {
                match accept_res {
                    Ok((stream, addr)) => {
                        if let Err(err) = dispatcher.dispatch_tokio(stream, addr) {
                            warn!(error = %err, "Failed to dispatch accepted connection; stopping sharded accept loop");
                            if first_error.is_none() {
                                first_error = Some(err);
                            }
                            let _ = shutdown_tx.send(true);
                            break;
                        }
                    }
                    Err(err) => match accept_monitor.on_error("sharded client listener", &err) {
                        crate::network::AcceptErrorAction::RetryImmediately => {}
                        crate::network::AcceptErrorAction::Backoff(delay) => {
                            accept_backoff = Some(Box::pin(tokio::time::sleep(delay)));
                        }
                        crate::network::AcceptErrorAction::Fatal => {
                            if first_error.is_none() {
                                first_error = Some(
                                    anyhow::Error::new(err)
                                        .context("Fatal sharded client listener accept error"),
                                );
                            }
                            let _ = shutdown_tx.send(true);
                            break;
                        }
                    },
                }
            }
        }
    }

    drop(listener);
    drop(dispatcher);

    while completed_workers < worker_count {
        match worker_done_rx.recv().await {
            Some((_worker_index, Ok(()))) => {
                completed_workers += 1;
            }
            Some((worker_index, Err(err))) => {
                completed_workers += 1;
                error!(worker_index, error = %err, "Sharded worker failed");
                if first_error.is_none() {
                    first_error = Some(err);
                }
            }
            None => break,
        }
    }

    if let Some(err) = first_error {
        return Err(err);
    }

    Ok(())
}

async fn join_threads_blocking(threads: Vec<std::thread::JoinHandle<()>>) {
    let _ = tokio::task::spawn_blocking(move || {
        for handle in threads {
            let _ = handle.join();
        }
    })
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Server;
    use crate::types::Port;

    fn test_config_with_max_conns(conns: &[usize]) -> Config {
        Config {
            servers: conns
                .iter()
                .enumerate()
                .map(|(i, &max_conn)| {
                    Server::builder("127.0.0.1", Port::try_new(119 + i as u16).unwrap())
                        .name(format!("server-{i}"))
                        .max_connections(MaxConnections::try_new(max_conn).unwrap())
                        .build()
                        .unwrap()
                })
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn partition_budget_sums_exactly_and_distributes_remainder() {
        for total in [0, 1, 3, 4, 7, 16, 17, 100, 128] {
            for workers in [1, 2, 3, 4, 8] {
                let parts = partition_budget(total, workers);
                assert_eq!(parts.len(), workers);
                assert_eq!(parts.iter().sum::<usize>(), total);
                let min = *parts.iter().min().unwrap();
                let max = *parts.iter().max().unwrap();
                assert!(max - min <= 1);
            }
        }
        assert_eq!(partition_budget(10, 4), vec![3, 3, 2, 2]);
        assert_eq!(partition_budget(16, 4), vec![4, 4, 4, 4]);
    }

    #[test]
    fn eligibility_requires_multiple_workers_and_sufficient_backend_connections() {
        let cfg = test_config_with_max_conns(&[16, 12]);

        assert!(!is_sharded_worker_eligible(&cfg, 1));
        assert!(is_sharded_worker_eligible(&cfg, 2));
        assert!(is_sharded_worker_eligible(&cfg, 3));
        assert!(!is_sharded_worker_eligible(&cfg, 4));

        let reason = sharded_worker_ineligibility_reason(&cfg, 4).unwrap();
        assert!(reason.contains("server-1"));
        assert!(reason.contains("max_connections=12"));

        let empty = Config::default();
        assert!(!is_sharded_worker_eligible(&empty, 4));
    }

    #[test]
    fn eligibility_enforces_four_connections_per_worker_floor() {
        for workers in [2usize, 4, 8] {
            let below_floor = test_config_with_max_conns(&[3 * workers]);
            assert!(
                !is_sharded_worker_eligible(&below_floor, workers),
                "3 * {workers} connections must be ineligible for sharded mode"
            );
            let reason = sharded_worker_ineligibility_reason(&below_floor, workers).unwrap();
            assert!(reason.contains(&format!("max_connections={}", 3 * workers)));

            let at_floor = test_config_with_max_conns(&[4 * workers]);
            assert!(
                is_sharded_worker_eligible(&at_floor, workers),
                "4 * {workers} connections must be eligible for sharded mode"
            );
        }
    }

    #[test]
    fn partition_config_for_worker_preserves_totals_and_applies_buffer_floor() {
        let mut cfg = test_config_with_max_conns(&[10, 16]);
        cfg.memory.buffer_pool_count = 100;
        cfg.memory.capture_pool_count = 16;

        let workers = 4;
        let partitioned: Vec<Config> = (0..workers)
            .map(|i| partition_config_for_worker(&cfg, workers, i))
            .collect();

        let sum_srv0: usize = partitioned
            .iter()
            .map(|c| c.servers[0].max_connections.get())
            .sum();
        let sum_srv1: usize = partitioned
            .iter()
            .map(|c| c.servers[1].max_connections.get())
            .sum();
        let sum_buf: usize = partitioned.iter().map(|c| c.memory.buffer_pool_count).sum();
        let sum_cap: usize = partitioned
            .iter()
            .map(|c| c.memory.capture_pool_count)
            .sum();

        assert_eq!(sum_srv0, 10);
        assert_eq!(sum_srv1, 16);
        assert_eq!(sum_buf, 100);
        assert_eq!(sum_cap, 16);
        assert!(partitioned.iter().all(|c| c.proxy.threads.get() == 1));

        // Small pool counts use floor so every worker keeps a local LIFO cache.
        cfg.memory.buffer_pool_count = 6;
        cfg.memory.capture_pool_count = 3;
        let small = partition_config_for_worker(&cfg, 4, 3);
        assert_eq!(small.memory.buffer_pool_count, MIN_WORKER_BUFFER_POOL_COUNT);
        assert_eq!(
            small.memory.capture_pool_count,
            MIN_WORKER_CAPTURE_POOL_COUNT
        );
    }

    #[test]
    fn partition_idle_splice_pipes_for_worker_preserves_total_budget() {
        for workers in [2usize, 4, 8, 16, 32] {
            let per_worker: Vec<usize> = (0..workers)
                .map(|worker_index| partition_idle_splice_pipes_for_worker(workers, worker_index))
                .collect();
            assert_eq!(
                per_worker.iter().sum::<usize>(),
                DEFAULT_IDLE_SPLICE_PIPE_BUDGET
            );
            if workers <= DEFAULT_IDLE_SPLICE_PIPE_BUDGET {
                assert!(per_worker.iter().all(|&budget| budget >= 1));
            } else {
                assert_eq!(
                    per_worker.iter().filter(|&&budget| budget == 1).count(),
                    DEFAULT_IDLE_SPLICE_PIPE_BUDGET
                );
                assert_eq!(
                    per_worker.iter().filter(|&&budget| budget == 0).count(),
                    workers - DEFAULT_IDLE_SPLICE_PIPE_BUDGET
                );
            }
        }
    }

    #[test]
    fn dispatcher_balances_least_connections_with_round_robin_ties_and_rebalances() {
        let mut rxs = Vec::new();
        let mut slots = Vec::new();
        for _ in 0..4 {
            let (conn_tx, conn_rx) = mpsc::unbounded_channel();
            slots.push(WorkerDispatchSlot {
                active_connections: Arc::new(AtomicUsize::new(0)),
                conn_tx,
            });
            rxs.push(conn_rx);
        }
        let mut dispatcher = ShardedDispatcher::new(slots);

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        // Dispatch 8 connections: must distribute exactly 2 per worker in round-robin order.
        let mut client_conns = Vec::new();
        for _ in 0..8 {
            let client = std::net::TcpStream::connect(addr).unwrap();
            let (server, peer) = listener.accept().unwrap();
            dispatcher.dispatch_std(server, peer).unwrap();
            client_conns.push(client);
        }
        assert_eq!(dispatcher.active_connections(), vec![2, 2, 2, 2]);

        // Drain 2 connections from worker 1 (dropping their RAII guards).
        let c1a = rxs[1].try_recv().unwrap();
        let c1b = rxs[1].try_recv().unwrap();
        drop(c1a);
        drop(c1b);
        assert_eq!(dispatcher.active_connections(), vec![2, 0, 2, 2]);

        // Next 2 connections must both land on worker 1 regardless of round-robin cursor.
        for _ in 0..2 {
            let client = std::net::TcpStream::connect(addr).unwrap();
            let (server, peer) = listener.accept().unwrap();
            dispatcher.dispatch_std(server, peer).unwrap();
            client_conns.push(client);
        }
        assert_eq!(dispatcher.active_connections(), vec![2, 2, 2, 2]);

        drop(rxs);
        drop(client_conns);
        assert_eq!(dispatcher.active_connections(), vec![0, 0, 0, 0]);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn sharded_workers_pin_worker_threads_and_restore_blocking_affinity() {
        use rustix::thread::{gettid, sched_getaffinity};

        let initial_affinity = sched_getaffinity(None).unwrap();
        let allowed_cores = crate::runtime::available_cpu_cores(2);
        let expected_blocking =
            crate::runtime::blocking_thread_affinity(&initial_affinity, &allowed_cores);

        let cfg = test_config_with_max_conns(&[8]);
        let shared_state = crate::SharedProxyState::build(&cfg, None).await.unwrap();
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);

        let worker_set = spawn_sharded_workers(ShardedWorkersConfig {
            worker_count: 2,
            config: cfg,
            routing_mode: crate::RoutingMode::PerCommand,
            shared_state,
            cpu_pinning: true,
            shutdown_tx: shutdown_tx.clone(),
            shutdown_rx,
        })
        .await
        .unwrap();

        // Also check directly on a current_thread runtime with on_thread_start that blocking
        // threads restore `expected_blocking` while the main worker thread keeps its pin.
        let core0 = allowed_cores[0];
        let (worker_aff, blocking_aff) = std::thread::spawn(move || {
            crate::runtime::pin_current_thread_to_cpu(core0);
            let mut builder = tokio::runtime::Builder::new_current_thread();
            builder.enable_all();
            builder.on_thread_start(move || {
                crate::runtime::restore_current_thread_affinity(&expected_blocking);
            });
            let rt = builder.build().unwrap();
            rt.block_on(async {
                let w = sched_getaffinity(Some(gettid())).unwrap();
                let b = tokio::task::spawn_blocking(|| sched_getaffinity(Some(gettid())).unwrap())
                    .await
                    .unwrap();
                (w, b)
            })
        })
        .join()
        .unwrap();

        assert!(worker_aff.is_set(core0));
        assert_eq!(blocking_aff, expected_blocking);

        shutdown_tx.send(true).unwrap();
        worker_set.threads.join_all().await.unwrap();
    }

    #[tokio::test]
    async fn worker_thread_group_join_all_joins_all_threads_after_earlier_panic() {
        use std::sync::atomic::AtomicBool;
        use std::sync::{Condvar, Mutex};

        struct NotifyOnDrop(Arc<(Mutex<bool>, Condvar)>);
        impl Drop for NotifyOnDrop {
            fn drop(&mut self) {
                let (lock, cvar) = &*self.0;
                *lock.lock().unwrap() = true;
                cvar.notify_all();
            }
        }

        let panicked_signal = Arc::new((Mutex::new(false), Condvar::new()));
        let t1_finished = Arc::new(AtomicBool::new(false));
        let t2_finished = Arc::new(AtomicBool::new(false));

        let sig0 = Arc::clone(&panicked_signal);
        let t0 = std::thread::spawn(move || {
            let _guard = NotifyOnDrop(sig0);
            panic!("intentional worker 0 panic");
        });

        let sig1 = Arc::clone(&panicked_signal);
        let t1_done = Arc::clone(&t1_finished);
        let t1 = std::thread::spawn(move || {
            let (lock, cvar) = &*sig1;
            let mut panicked = lock.lock().unwrap();
            while !*panicked {
                panicked = cvar.wait(panicked).unwrap();
            }
            drop(panicked);
            std::thread::sleep(std::time::Duration::from_millis(20));
            t1_done.store(true, Ordering::Release);
        });

        let sig2 = Arc::clone(&panicked_signal);
        let t2_done = Arc::clone(&t2_finished);
        let t2 = std::thread::spawn(move || {
            let (lock, cvar) = &*sig2;
            let mut panicked = lock.lock().unwrap();
            while !*panicked {
                panicked = cvar.wait(panicked).unwrap();
            }
            drop(panicked);
            std::thread::sleep(std::time::Duration::from_millis(20));
            t2_done.store(true, Ordering::Release);
        });

        let err = WorkerThreadGroup(vec![t0, t1, t2])
            .join_all()
            .await
            .expect_err("panicking worker should return an error");
        assert!(err.to_string().contains("worker thread 0 panicked"));
        assert!(t1_finished.load(Ordering::Acquire));
        assert!(t2_finished.load(Ordering::Acquire));
    }

    #[cfg(target_os = "linux")]
    fn has_named_thread(name: &str) -> bool {
        let Ok(entries) = std::fs::read_dir("/proc/self/task") else {
            return false;
        };
        entries.flatten().any(|entry| {
            std::fs::read_to_string(entry.path().join("comm")).is_ok_and(|comm| comm.trim() == name)
        })
    }

    #[tokio::test]
    async fn spawn_sharded_workers_rejects_ineligible_configs_without_spawning_threads() {
        let valid_cfg = test_config_with_max_conns(&[4]);
        let shared_state = crate::SharedProxyState::build(&valid_cfg, None)
            .await
            .unwrap();
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);

        let empty_err = match spawn_sharded_workers(ShardedWorkersConfig {
            worker_count: 4,
            config: Config::default(),
            routing_mode: crate::RoutingMode::PerCommand,
            shared_state: shared_state.clone(),
            cpu_pinning: false,
            shutdown_tx: shutdown_tx.clone(),
            shutdown_rx: shutdown_rx.clone(),
        })
        .await
        {
            Ok(_) => panic!("empty servers must be rejected"),
            Err(err) => err,
        };
        assert!(empty_err.to_string().contains("no backend servers"));

        let small_pool_err = match spawn_sharded_workers(ShardedWorkersConfig {
            worker_count: 4,
            config: test_config_with_max_conns(&[2]),
            routing_mode: crate::RoutingMode::PerCommand,
            shared_state,
            cpu_pinning: false,
            shutdown_tx,
            shutdown_rx,
        })
        .await
        {
            Ok(_) => panic!("insufficient max_connections must be rejected"),
            Err(err) => err,
        };
        assert!(small_pool_err.to_string().contains("max_connections=2"));

        #[cfg(target_os = "linux")]
        {
            assert!(!has_named_thread("nntp-worker-2"));
            assert!(!has_named_thread("nntp-worker-3"));
        }
    }

    #[test]
    fn build_sharded_control_runtime_executes_tasks() {
        let rt = build_sharded_control_runtime(4).unwrap();
        let value = rt.block_on(async { 42usize });
        assert_eq!(value, 42);
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(16))]
        #[test]
        fn sharded_accept_loop_handles_transient_backoff_and_shutdown(
            tags in crate::runtime::tests::accept_event_strategy(),
            shutdown_during_backoff in proptest::bool::ANY,
        ) {
            use crate::runtime::tests::{
                ScriptedAcceptOutcome, ScriptedTcpListener, decode_accept_events,
            };

            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .start_paused(true)
                .build()
                .unwrap();
            rt.block_on(async move {
                let mut events = decode_accept_events(&tags);
                if shutdown_during_backoff {
                    events.push(ScriptedAcceptOutcome::ResourceEnfile);
                    events.push(ScriptedAcceptOutcome::Stream);
                }
                let expected_streams = tags.iter().filter(|&&t| t % 9 == 0).count();
                let (conn_tx, mut conn_rx) = mpsc::unbounded_channel();
                let dispatcher = ShardedDispatcher::new(vec![WorkerDispatchSlot {
                    active_connections: Arc::new(AtomicUsize::new(0)),
                    conn_tx,
                }]);
                let (shutdown_tx, shutdown_rx) = watch::channel(false);
                let (_worker_done_tx, worker_done_rx) = mpsc::channel(1);
                let listener = Arc::new(ScriptedTcpListener::new(events.clone(), None).await);
                let listener_obs = Arc::clone(&listener);
                let started = tokio::time::Instant::now();

                let loop_task = tokio::spawn(run_sharded_accept_loop_with(
                    Arc::clone(&listener),
                    dispatcher,
                    shutdown_tx.clone(),
                    shutdown_rx,
                    worker_done_rx,
                    1,
                ));

                if shutdown_during_backoff {
                    let backoff = crate::network::ACCEPT_RETRY_BACKOFF;
                    let expected_before = tags.iter().filter(|&&t| matches!(t % 9, 7 | 8)).count();
                    let min_ready = backoff.saturating_mul(expected_before as u32)
                        + std::time::Duration::from_millis(40);
                    tokio::time::sleep(min_ready).await;
                    let before_shutdown_elapsed = started.elapsed();
                    let _ = shutdown_tx.send(true);
                    drop(_worker_done_tx);
                    loop_task.await.unwrap().unwrap();
                    assert!(started.elapsed() < before_shutdown_elapsed + backoff);
                    assert_eq!(listener_obs.poll_timestamps().len(), tags.len() + 1);
                } else {
                    let expected_backoffs = events
                        .iter()
                        .filter(|e| matches!(e, ScriptedAcceptOutcome::ResourceEmfile | ScriptedAcceptOutcome::ResourceEnfile))
                        .count();
                    tokio::time::sleep(
                        crate::network::ACCEPT_RETRY_BACKOFF
                            .saturating_mul(expected_backoffs as u32)
                            + std::time::Duration::from_millis(20),
                    )
                    .await;
                    let polls = listener_obs.poll_timestamps();
                    assert_eq!(polls.len(), events.len());
                    for (i, event) in events.iter().enumerate().take(events.len().saturating_sub(1)) {
                        let gap = polls[i + 1].saturating_duration_since(polls[i]);
                        match event {
                            ScriptedAcceptOutcome::ResourceEmfile
                            | ScriptedAcceptOutcome::ResourceEnfile => {
                                assert_eq!(gap, crate::network::ACCEPT_RETRY_BACKOFF);
                            }
                            ScriptedAcceptOutcome::Transient(_) => {
                                assert_eq!(gap, std::time::Duration::ZERO);
                            }
                            _ => {}
                        }
                    }
                    let mut dispatched = 0usize;
                    while conn_rx.try_recv().is_ok() {
                        dispatched += 1;
                    }
                    assert_eq!(dispatched, expected_streams);
                    let _ = shutdown_tx.send(true);
                    drop(_worker_done_tx);
                    loop_task.await.unwrap().unwrap();
                }
            });
        }

        #[test]
        fn prop_sharded_worker_budget_partitioning_preserves_totals_and_eligibility(
            worker_threads in 1usize..=16usize,
            server_conns in proptest::collection::vec(1usize..=128usize, 0..=6),
            buffer_pool_count in 0usize..=128usize,
            capture_pool_count in 0usize..=64usize,
        ) {
            let servers: Vec<crate::config::Server> = server_conns
                .iter()
                .enumerate()
                .map(|(i, &conns)| {
                    crate::config::Server::builder(
                        "127.0.0.1",
                        crate::types::Port::try_new(119 + i as u16).unwrap(),
                    )
                    .name(format!("sharded-srv-{i}"))
                    .max_connections(MaxConnections::try_new(conns).unwrap())
                    .build()
                    .unwrap()
                })
                .collect();

            let mut config = Config {
                servers,
                ..Default::default()
            };
            config.memory.buffer_pool_count = buffer_pool_count;
            config.memory.capture_pool_count = capture_pool_count;

            let min_required = worker_threads.saturating_mul(MIN_CONNECTIONS_PER_SHARDED_WORKER);
            let expected_eligible = worker_threads > 1
                && !server_conns.is_empty()
                && server_conns.iter().all(|&c| c >= min_required);

            proptest::prop_assert_eq!(
                is_sharded_worker_eligible(&config, worker_threads),
                expected_eligible
            );

            // Idle splice pipe budget across workers always sums to the exact default cap.
            let splice_sum: usize = (0..worker_threads)
                .map(|w| partition_idle_splice_pipes_for_worker(worker_threads, w))
                .sum();
            proptest::prop_assert_eq!(splice_sum, DEFAULT_IDLE_SPLICE_PIPE_BUDGET);

            if expected_eligible {
                let worker_configs: Vec<Config> = (0..worker_threads)
                    .map(|w| partition_config_for_worker(&config, worker_threads, w))
                    .collect();

                for (srv_idx, &total_conns) in server_conns.iter().enumerate() {
                    let slices: Vec<usize> = worker_configs
                        .iter()
                        .map(|wc| wc.servers[srv_idx].max_connections.get())
                        .collect();
                    let sum: usize = slices.iter().sum();
                    let min_slice = *slices.iter().min().unwrap();
                    let max_slice = *slices.iter().max().unwrap();

                    proptest::prop_assert_eq!(sum, total_conns);
                    proptest::prop_assert!(
                        min_slice >= MIN_CONNECTIONS_PER_SHARDED_WORKER,
                        "worker starved below minimum connections"
                    );
                    proptest::prop_assert!(
                        max_slice - min_slice <= 1,
                        "connection partition unbalanced: {slices:?}"
                    );
                }

                for wc in &worker_configs {
                    if buffer_pool_count == 0 {
                        proptest::prop_assert_eq!(wc.memory.buffer_pool_count, 0);
                    } else {
                        proptest::prop_assert!(
                            wc.memory.buffer_pool_count >= MIN_WORKER_BUFFER_POOL_COUNT
                        );
                    }
                    if capture_pool_count == 0 {
                        proptest::prop_assert_eq!(wc.memory.capture_pool_count, 0);
                    } else {
                        proptest::prop_assert!(
                            wc.memory.capture_pool_count >= MIN_WORKER_CAPTURE_POOL_COUNT
                        );
                    }
                }
            }
        }
    }
}
