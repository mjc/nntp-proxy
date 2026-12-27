use anyhow::Result;
use clap::Parser;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::{error, info, warn};

use nntp_proxy::{
    CommonArgs, NntpProxy, RuntimeConfig, UiMode, metrics::MetricsStore, runtime, tui,
};

#[derive(Parser, Debug)]
#[command(author, version, about = "NNTP Proxy server", long_about = None)]
struct Args {
    #[command(flatten)]
    common: CommonArgs,
}

struct HotlapFlushGuard;

impl Drop for HotlapFlushGuard {
    fn drop(&mut self) {
        runtime::flush_hotlap_tokio();
    }
}

fn main() -> Result<()> {
    let _hotlap_flush_guard = HotlapFlushGuard;
    let args = Args::parse();
    args.common.validate_runtime_mode()?;
    let ui_mode = args.common.effective_ui_mode();
    let capture_headless_tui_buffer =
        ui_mode == UiMode::Headless && args.common.tui_listen.is_some();

    if ui_mode == UiMode::Tui
        && let Some(connect_addr) = args.common.tui_attach
    {
        let file_level = nntp_proxy::Config::default().proxy.log_file_level;
        let _ = nntp_proxy::logging::init_logging(UiMode::Tui, &file_level, false, false);
        let threads = args.common.threads;
        return RuntimeConfig::from_args(threads).block_on(tui::run_attached_tui(connect_addr))?;
    }

    let startup_tui = if ui_mode == UiMode::Tui {
        Some(tui::start_startup_tui_session()?)
    } else {
        None
    };

    let (mut config, _) = runtime::load_and_log_config(args.common.config.as_str())?;

    // Apply CLI argument overrides to config
    args.common.apply_overrides(&mut config);

    let write_debug_log = nntp_proxy::logging::should_write_debug_log(
        ui_mode,
        args.common.tui_attach.is_some(),
        &config.proxy.log_file_level,
    );
    let capture_in_memory_logs = nntp_proxy::logging::should_capture_in_memory_logs(
        ui_mode,
        args.common.tui_attach.is_some(),
        capture_headless_tui_buffer,
    );
    let log_buffer = nntp_proxy::logging::init_logging(
        ui_mode,
        &config.proxy.log_file_level,
        capture_in_memory_logs,
        write_debug_log,
    );

    let threads = args.common.threads.or(Some(config.proxy.threads));
    let runtime_config = RuntimeConfig::from_args(threads);
    let mut launch = prepare_proxy_launch(&args, &config);
    args.common
        .validate_dashboard_listen(&launch.host, launch.port)?;

    if runtime_config.worker_threads() > 1 {
        let workers = runtime_config.worker_threads();
        match runtime::sharded_worker_ineligibility_reason(&config, workers) {
            None => {
                let cpu_pinning = runtime_config.cpu_pinning_enabled();
                return runtime::build_sharded_control_runtime(workers)?.block_on(
                    run_proxy_sharded(ShardedProxyRunContext {
                        args,
                        config,
                        launch,
                        workers,
                        cpu_pinning,
                        ui_mode,
                        log_buffer,
                        startup_tui,
                    }),
                );
            }
            Some(reason) => {
                info!(
                    workers,
                    reason = %reason,
                    "Thread-per-core sharded workers ineligible; using multi-thread Tokio runtime"
                );
            }
        }
    }

    runtime_config.block_on(run_proxy(
        args,
        config,
        &mut launch,
        ui_mode,
        log_buffer,
        startup_tui,
    ))?
}

async fn run_proxy(
    args: Args,
    config: nntp_proxy::config::Config,
    launch: &mut ProxyLaunch,
    ui_mode: UiMode,
    log_buffer: Option<tui::LogBuffer>,
    startup_tui: Option<tui::StartupTuiSession>,
) -> Result<()> {
    let response_write_metrics_period = config
        .proxy
        .response_write_metrics_secs
        .filter(|secs| *secs > 0)
        .map(Duration::from_secs);

    let proxy = build_proxy(config, launch.routing_mode, launch.metrics_store.take()).await?;

    let (shutdown_tx, mut shutdown_rx) = mpsc::channel::<()>(1);

    if let Some(path) = launch.availability_path.as_ref() {
        let _ = runtime::load_availability_from_disk(proxy.cache(), path);
    }

    let listener = runtime::bind_listener(&launch.host, launch.port, launch.routing_mode).await?;

    runtime::spawn_stats_flusher(proxy.connection_stats());
    runtime::spawn_cache_stats_logger(&proxy);
    runtime::spawn_metrics_saver(
        &proxy,
        launch.stats_path.clone(),
        launch.server_names.clone(),
    );
    runtime::spawn_availability_saver(&proxy, launch.availability_path.clone());
    runtime::spawn_idle_connection_clearer(&proxy);
    runtime::spawn_response_write_metrics_logger(response_write_metrics_period);
    runtime::spawn_tokio_runtime_metrics_logger();

    let dashboard_app = args
        .common
        .tui_listen
        .map(|_| build_dashboard_app(&proxy, log_buffer.clone()));
    let (dashboard_handle, dashboard_shutdown_tx) =
        launch_dashboard_publisher(args.common.tui_listen, dashboard_app).await?;
    let tui_app = ui_mode
        .uses_tui()
        .then(|| build_dashboard_app(&proxy, log_buffer));
    let (tui_handle, tui_shutdown_tx) = launch_tui(
        ui_mode,
        proxy.cache(),
        tui_app,
        shutdown_tx.clone(),
        startup_tui,
    );
    let error_tui_shutdown_tx = tui_shutdown_tx.clone();
    let error_dashboard_shutdown_tx = dashboard_shutdown_tx.clone();
    spawn_signal_forwarder(shutdown_tx, tui_shutdown_tx, dashboard_shutdown_tx);

    // Prewarm connections BEFORE accepting clients (must complete first to avoid exceeding limits).
    // The TUI is already running so interactive launches draw immediately while prewarm proceeds.
    info!("Prewarming connection pools...");
    let prewarm_result = tokio::select! {
        result = proxy.prewarm_connections() => result,
        _ = shutdown_rx.recv() => {
            info!("Shutdown requested before connection pools finished prewarming");
            shutdown_background_tasks(
                error_tui_shutdown_tx,
                error_dashboard_shutdown_tx,
                tui_handle,
                dashboard_handle,
            ).await?;
            return Ok(());
        }
    };

    if let Err(e) = prewarm_result {
        if let Err(ui_err) = shutdown_background_tasks(
            error_tui_shutdown_tx,
            error_dashboard_shutdown_tx,
            tui_handle,
            dashboard_handle,
        )
        .await
        {
            warn!(error = %ui_err, "Background UI task failed during prewarm cleanup");
        }
        return Err(e);
    }
    info!("Connection pools ready, accepting clients");

    let accept_result =
        runtime::run_accept_loop(proxy.clone(), listener, shutdown_rx, launch.routing_mode).await;

    let ui_shutdown_result = shutdown_background_tasks(
        error_tui_shutdown_tx,
        error_dashboard_shutdown_tx,
        tui_handle,
        dashboard_handle,
    )
    .await;

    if let Err(e) = runtime::persist_runtime_state(
        &proxy,
        launch.stats_path.clone(),
        launch.availability_path.clone(),
        launch.server_names.clone(),
    )
    .await
    {
        warn!("Failed to persist runtime state after shutdown: {}", e);
    }

    accept_result.and(ui_shutdown_result)
}

struct ShardedProxyRunContext {
    args: Args,
    config: nntp_proxy::config::Config,
    launch: ProxyLaunch,
    workers: usize,
    cpu_pinning: bool,
    ui_mode: UiMode,
    log_buffer: Option<tui::LogBuffer>,
    startup_tui: Option<tui::StartupTuiSession>,
}

async fn wait_for_shutdown_watch(rx: &mut tokio::sync::watch::Receiver<bool>) {
    loop {
        if *rx.borrow_and_update() {
            return;
        }
        if rx.changed().await.is_err() {
            return;
        }
    }
}

async fn await_all_prewarms(
    prewarm_rxs: Vec<tokio::sync::oneshot::Receiver<Result<()>>>,
) -> Result<()> {
    use futures::stream::{FuturesUnordered, StreamExt};

    let mut pending: FuturesUnordered<_> = prewarm_rxs
        .into_iter()
        .enumerate()
        .map(|(worker_index, rx)| async move { (worker_index, rx.await) })
        .collect();

    while let Some((worker_index, result)) = pending.next().await {
        match result {
            Ok(Ok(())) => {}
            Ok(Err(err)) => return Err(err),
            Err(_) => anyhow::bail!("Worker {worker_index} exited during connection prewarming"),
        }
    }
    Ok(())
}

struct ShardedStartupCleanup<'a> {
    listener: tokio::net::TcpListener,
    dispatcher: runtime::ShardedDispatcher,
    worker_shutdown_tx: &'a tokio::sync::watch::Sender<bool>,
    threads: runtime::WorkerThreadGroup,
    cache: &'a Arc<nntp_proxy::cache::UnifiedCache>,
    tui_shutdown_tx: Option<mpsc::Sender<()>>,
    dashboard_shutdown_tx: Option<mpsc::Sender<()>>,
    tui_handle: Option<TuiHandle>,
    dashboard_handle: Option<TuiHandle>,
}

async fn cleanup_sharded_startup(ctx: ShardedStartupCleanup<'_>) -> Result<()> {
    drop(ctx.listener);
    drop(ctx.dispatcher);
    let _ = ctx.worker_shutdown_tx.send(true);
    if let Err(err) = ctx.threads.join_all().await {
        warn!(error = %err, "Sharded worker panicked during cleanup");
    }
    let ui_result = shutdown_background_tasks(
        ctx.tui_shutdown_tx,
        ctx.dashboard_shutdown_tx,
        ctx.tui_handle,
        ctx.dashboard_handle,
    )
    .await;
    NntpProxy::close_cache_with_timeout(ctx.cache).await;
    ui_result
}

async fn run_proxy_sharded(ctx: ShardedProxyRunContext) -> Result<()> {
    let ShardedProxyRunContext {
        args,
        config,
        mut launch,
        workers: worker_count,
        cpu_pinning,
        ui_mode,
        log_buffer,
        startup_tui,
    } = ctx;

    let response_write_metrics_period = config
        .proxy
        .response_write_metrics_secs
        .filter(|secs| *secs > 0)
        .map(Duration::from_secs);

    let listener = runtime::bind_listener(&launch.host, launch.port, launch.routing_mode).await?;

    let shared_state =
        nntp_proxy::SharedProxyState::build(&config, launch.metrics_store.take()).await?;
    if let Some(path) = launch.availability_path.as_ref() {
        let _ = runtime::load_availability_from_disk(shared_state.cache(), path);
    }

    let (worker_shutdown_tx, worker_shutdown_rx) = tokio::sync::watch::channel(false);
    let (ui_shutdown_tx, mut ui_shutdown_rx) = mpsc::channel::<()>(1);

    let servers: Arc<[nntp_proxy::config::Server]> = Arc::from(config.servers.clone());
    let worker_set = match runtime::spawn_sharded_workers(runtime::ShardedWorkersConfig {
        worker_count,
        config,
        routing_mode: launch.routing_mode,
        shared_state: shared_state.clone(),
        cpu_pinning,
        shutdown_tx: worker_shutdown_tx.clone(),
        shutdown_rx: worker_shutdown_rx.clone(),
    })
    .await
    {
        Ok(set) => set,
        Err(err) => {
            drop(listener);
            NntpProxy::close_cache_with_timeout(shared_state.cache()).await;
            return Err(err);
        }
    };

    let runtime::ShardedWorkerSet {
        handles,
        dispatcher,
        prewarm_rxs,
        worker_done_rx,
        threads,
    } = worker_set;

    let routers: Vec<Arc<nntp_proxy::router::BackendSelector>> =
        handles.iter().map(|h| Arc::clone(&h.router)).collect();
    let buffer_pools: Vec<nntp_proxy::pool::BufferPool> =
        handles.iter().map(|h| h.buffer_pool.clone()).collect();

    runtime::spawn_stats_flusher(shared_state.connection_stats());
    runtime::spawn_cache_stats_logger_for_cache(shared_state.cache());
    runtime::spawn_metrics_saver_parts(
        shared_state.metrics(),
        launch.stats_path.clone(),
        launch.server_names.clone(),
    );
    runtime::spawn_availability_saver_for_cache(
        shared_state.cache(),
        launch.availability_path.clone(),
    );
    runtime::spawn_response_write_metrics_logger(response_write_metrics_period);
    runtime::spawn_tokio_runtime_metrics_logger();

    let dashboard_app = args.common.tui_listen.map(|_| {
        build_sharded_dashboard_app(
            &shared_state,
            &routers,
            &buffer_pools,
            &servers,
            log_buffer.clone(),
        )
    });
    let (dashboard_handle, dashboard_shutdown_tx) =
        match launch_dashboard_publisher(args.common.tui_listen, dashboard_app).await {
            Ok(handles) => handles,
            Err(err) => {
                let _ = cleanup_sharded_startup(ShardedStartupCleanup {
                    listener,
                    dispatcher,
                    worker_shutdown_tx: &worker_shutdown_tx,
                    threads,
                    cache: shared_state.cache(),
                    tui_shutdown_tx: None,
                    dashboard_shutdown_tx: None,
                    tui_handle: None,
                    dashboard_handle: None,
                })
                .await;
                return Err(err);
            }
        };

    let tui_app = ui_mode.uses_tui().then(|| {
        build_sharded_dashboard_app(&shared_state, &routers, &buffer_pools, &servers, log_buffer)
    });
    let (tui_handle, tui_shutdown_tx) = launch_tui(
        ui_mode,
        shared_state.cache(),
        tui_app,
        ui_shutdown_tx.clone(),
        startup_tui,
    );
    let error_tui_shutdown_tx = tui_shutdown_tx.clone();
    let error_dashboard_shutdown_tx = dashboard_shutdown_tx.clone();
    spawn_signal_forwarder(ui_shutdown_tx, tui_shutdown_tx, dashboard_shutdown_tx);

    let shutdown_bridge_tx = worker_shutdown_tx.clone();
    tokio::spawn(async move {
        if ui_shutdown_rx.recv().await.is_some() {
            let _ = shutdown_bridge_tx.send(true);
        }
    });

    info!(
        "Prewarming connection pools across {} sharded workers...",
        worker_count
    );
    let mut prewarm_shutdown_rx = worker_shutdown_rx.clone();
    let prewarm_result = tokio::select! {
        biased;
        () = wait_for_shutdown_watch(&mut prewarm_shutdown_rx) => {
            info!("Shutdown requested before connection pools finished prewarming");
            return cleanup_sharded_startup(ShardedStartupCleanup {
                listener,
                dispatcher,
                worker_shutdown_tx: &worker_shutdown_tx,
                threads,
                cache: shared_state.cache(),
                tui_shutdown_tx: error_tui_shutdown_tx,
                dashboard_shutdown_tx: error_dashboard_shutdown_tx,
                tui_handle,
                dashboard_handle,
            })
            .await;
        }
        res = await_all_prewarms(prewarm_rxs) => res,
    };

    if let Err(err) = prewarm_result {
        if let Err(cleanup_err) = cleanup_sharded_startup(ShardedStartupCleanup {
            listener,
            dispatcher,
            worker_shutdown_tx: &worker_shutdown_tx,
            threads,
            cache: shared_state.cache(),
            tui_shutdown_tx: error_tui_shutdown_tx,
            dashboard_shutdown_tx: error_dashboard_shutdown_tx,
            tui_handle,
            dashboard_handle,
        })
        .await
        {
            warn!(error = %cleanup_err, "Background UI task failed during prewarm cleanup");
        }
        return Err(err);
    }

    info!(
        "Connection pools ready, accepting clients ({} sharded workers)",
        worker_count
    );

    let mut accept_result = runtime::run_sharded_accept_loop(runtime::ShardedAcceptConfig {
        listener,
        dispatcher,
        shutdown_tx: worker_shutdown_tx,
        shutdown_rx: worker_shutdown_rx,
        worker_done_rx,
        worker_count,
    })
    .await;

    if let Err(err) = threads.join_all().await
        && accept_result.is_ok()
    {
        accept_result = Err(err);
    }

    let ui_shutdown_result = shutdown_background_tasks(
        error_tui_shutdown_tx,
        error_dashboard_shutdown_tx,
        tui_handle,
        dashboard_handle,
    )
    .await;

    NntpProxy::close_cache_with_timeout(shared_state.cache()).await;

    if let Err(e) = runtime::persist_runtime_state_parts(
        shared_state.metrics(),
        shared_state.cache(),
        launch.stats_path,
        launch.availability_path,
        launch.server_names,
    )
    .await
    {
        warn!("Failed to persist runtime state after shutdown: {}", e);
    }

    accept_result.and(ui_shutdown_result)
}

async fn shutdown_background_tasks(
    tui_shutdown_tx: Option<mpsc::Sender<()>>,
    dashboard_shutdown_tx: Option<mpsc::Sender<()>>,
    tui_handle: Option<TuiHandle>,
    dashboard_handle: Option<TuiHandle>,
) -> Result<()> {
    if let Some(tx) = tui_shutdown_tx {
        send_shutdown_signal(&tx);
    }
    if let Some(tx) = dashboard_shutdown_tx {
        send_shutdown_signal(&tx);
    }

    let tui_result = match tui_handle {
        Some(handle) => await_ui_task_with_timeout(handle, "TUI").await,
        None => Ok(()),
    };
    let dashboard_result = match dashboard_handle {
        Some(handle) => await_ui_task_with_timeout(handle, "dashboard").await,
        None => Ok(()),
    };

    tui_result.and(dashboard_result)
}

async fn build_proxy(
    config: nntp_proxy::config::Config,
    routing_mode: nntp_proxy::RoutingMode,
    metrics_store: Option<MetricsStore>,
) -> Result<Arc<NntpProxy>> {
    let mut builder = NntpProxy::builder(config).with_routing_mode(routing_mode);
    if let Some(store) = metrics_store {
        builder = builder.with_metrics_store(store);
    }
    Ok(Arc::new(builder.build().await?))
}

type TuiHandle = tokio::task::JoinHandle<()>;

struct ProxyLaunch {
    routing_mode: nntp_proxy::RoutingMode,
    host: String,
    port: nntp_proxy::types::Port,
    stats_path: PathBuf,
    availability_path: Option<PathBuf>,
    server_names: Vec<String>,
    metrics_store: Option<MetricsStore>,
}

/// Resolve the runtime launch parameters from CLI arguments and config.
fn prepare_proxy_launch(args: &Args, config: &nntp_proxy::config::Config) -> ProxyLaunch {
    let routing_mode = args
        .common
        .routing_mode
        .unwrap_or(config.routing.routing_mode);
    let (host, port) =
        runtime::resolve_listen_address(args.common.host.as_deref(), args.common.port, config);
    let stats_path = runtime::resolve_stats_file_path(
        args.common.config.as_str(),
        config.proxy.stats_file.as_ref(),
    );
    let availability_path =
        runtime::resolve_availability_file_path(args.common.config.as_str(), config.cache.as_ref());
    let server_names: Vec<String> = config
        .servers
        .iter()
        .map(|s| s.name.as_ref().to_string())
        .collect();
    let metrics_store = runtime::load_metrics_from_disk(&stats_path, &server_names);

    ProxyLaunch {
        routing_mode,
        host,
        port,
        stats_path,
        availability_path,
        server_names,
        metrics_store,
    }
}

/// Launch the local in-process TUI when `--ui tui` is selected.
fn launch_tui(
    ui_mode: UiMode,
    cache: &Arc<nntp_proxy::cache::UnifiedCache>,
    tui_app: Option<tui::TuiApp>,
    shutdown_tx: mpsc::Sender<()>,
    startup_tui: Option<tui::StartupTuiSession>,
) -> (Option<TuiHandle>, Option<mpsc::Sender<()>>) {
    if !ui_mode.uses_tui() {
        return (None, None);
    }
    let Some(tui_app) = tui_app else {
        return (None, None);
    };

    let (tui_shutdown_tx, tui_shutdown_rx) = mpsc::channel::<()>(1);

    info!("Building TUI dashboard...");
    info!(
        "Adding cache to TUI: entries={}, size={}",
        cache.entry_count(),
        cache.weighted_size()
    );
    let handle = tokio::spawn(async move {
        info!("Initializing TUI dashboard...");
        let result = if let Some(session) = startup_tui {
            tui::run_tui_from_startup_session(session, tui_app, shutdown_tx, tui_shutdown_rx).await
        } else {
            tui::run_tui(tui_app, shutdown_tx, tui_shutdown_rx).await
        };
        if let Err(e) = result {
            error!("TUI error: {}", e);
        }
        info!("TUI closed");
    });

    (Some(handle), Some(tui_shutdown_tx))
}

/// Launch the websocket dashboard publisher when `--tui-listen` is configured.
///
/// # Errors
/// Returns an error if the dashboard listener cannot be bound or the task cannot
/// be prepared.
async fn launch_dashboard_publisher(
    listen_addr: Option<SocketAddr>,
    tui_app: Option<tui::TuiApp>,
) -> Result<(Option<TuiHandle>, Option<mpsc::Sender<()>>)> {
    let (Some(listen_addr), Some(tui_app)) = (listen_addr, tui_app) else {
        return Ok((None, None));
    };

    let (dashboard_shutdown_tx, dashboard_shutdown_rx) = mpsc::channel::<()>(1);

    info!("Building websocket dashboard publisher...");
    let listener = tui::bind_dashboard_listener(listen_addr).await?;
    let handle = tokio::spawn(async move {
        info!("Initializing websocket dashboard on {}", listen_addr);
        if let Err(e) =
            tui::run_dashboard_publisher_on_listener(tui_app, listener, dashboard_shutdown_rx).await
        {
            error!("Websocket dashboard error: {}", e);
        }
        info!("Websocket dashboard closed");
    });

    Ok((Some(handle), Some(dashboard_shutdown_tx)))
}

fn build_dashboard_app(proxy: &Arc<NntpProxy>, log_buffer: Option<tui::LogBuffer>) -> tui::TuiApp {
    let mut builder = tui::TuiAppBuilder::new(
        proxy.metrics().clone(),
        proxy.router().clone(),
        Arc::from(proxy.servers()),
    );

    if let Some(buffer) = log_buffer {
        builder = builder.with_log_buffer(buffer);
    }

    builder
        .with_cache(proxy.cache().clone())
        .with_buffer_pool(proxy.buffer_pool().clone())
        .build()
}

fn build_sharded_dashboard_app(
    shared: &nntp_proxy::SharedProxyState,
    routers: &[Arc<nntp_proxy::router::BackendSelector>],
    buffer_pools: &[nntp_proxy::pool::BufferPool],
    servers: &Arc<[nntp_proxy::config::Server]>,
    log_buffer: Option<tui::LogBuffer>,
) -> tui::TuiApp {
    let mut builder = tui::TuiAppBuilder::new(
        shared.metrics().clone(),
        Arc::clone(&routers[0]),
        Arc::clone(servers),
    )
    .with_routers(routers.to_vec())
    .with_buffer_pools(buffer_pools.to_vec())
    .with_cache(Arc::clone(shared.cache()));

    if let Some(buffer) = log_buffer {
        builder = builder.with_log_buffer(buffer);
    }

    builder.build()
}

fn spawn_signal_forwarder(
    shutdown_tx: mpsc::Sender<()>,
    tui_shutdown_tx: Option<mpsc::Sender<()>>,
    dashboard_shutdown_tx: Option<mpsc::Sender<()>>,
) {
    tokio::spawn(async move {
        runtime::shutdown_signal().await;
        info!("Shutdown signal received");

        if let Some(tx) = tui_shutdown_tx {
            send_shutdown_signal(&tx);
        }
        if let Some(tx) = dashboard_shutdown_tx {
            send_shutdown_signal(&tx);
        }
        send_shutdown_signal(&shutdown_tx);
    });
}

fn send_shutdown_signal(tx: &mpsc::Sender<()>) {
    match tx.try_send(()) {
        Ok(()) => {}
        Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {}
        Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {}
    }
}

async fn await_ui_task_with_timeout(handle: TuiHandle, label: &str) -> Result<()> {
    if let Ok(join_result) = tokio::time::timeout(
        nntp_proxy::constants::timeout::SHUTDOWN_UI_TASK_JOIN,
        handle,
    )
    .await
    {
        join_result?;
    } else {
        warn!(
            task = label,
            timeout_secs = nntp_proxy::constants::timeout::SHUTDOWN_UI_TASK_JOIN.as_secs(),
            "Timed out waiting for UI task during shutdown"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nntp_proxy::config::Config;
    use nntp_proxy::types::Port;
    use std::path::PathBuf;
    use tokio::sync::mpsc;

    fn test_common_args() -> CommonArgs {
        CommonArgs {
            config: "config.toml".parse().unwrap(),
            ui: UiMode::Headless,
            tui: false,
            headless: false,
            tui_listen: None,
            tui_attach: None,
            port: None,
            host: None,
            routing_mode: Some(nntp_proxy::RoutingMode::Stateful),
            backend_selection: None,
            article_cache_capacity: None,
            article_cache_ttl_secs: None,
            store_article_bodies: None,
            threads: None,
        }
    }

    #[test]
    fn prepare_proxy_launch_prefers_cli_routing_mode_and_host_port() {
        let args = Args {
            common: CommonArgs {
                routing_mode: Some(nntp_proxy::RoutingMode::Stateful),
                host: Some("127.0.0.1".to_string()),
                port: Some(Port::try_new(9120).unwrap()),
                ..test_common_args()
            },
        };
        let mut config = Config::default();
        config.proxy.stats_file = Some(PathBuf::from("proxy-stats.json"));
        config.servers = vec![
            nntp_proxy::config::Server::builder("server.example.com", Port::try_new(119).unwrap())
                .name("Primary")
                .build()
                .unwrap(),
        ];

        let launch = prepare_proxy_launch(&args, &config);

        assert_eq!(launch.routing_mode, nntp_proxy::RoutingMode::Stateful);
        assert_eq!(launch.host, "127.0.0.1");
        assert_eq!(launch.port.get(), 9120);
        assert_eq!(launch.server_names, vec!["Primary".to_string()]);
        assert!(launch.metrics_store.is_none());
    }

    #[tokio::test]
    async fn send_shutdown_signal_is_non_blocking_when_channel_is_full() {
        let (tx, mut rx) = mpsc::channel::<()>(1);
        tx.try_send(()).expect("fill channel");

        send_shutdown_signal(&tx);

        assert!(rx.recv().await.is_some());
    }

    #[tokio::test]
    async fn await_all_prewarms_fails_fast_when_later_worker_errors() {
        let (_tx0, rx0) = tokio::sync::oneshot::channel::<Result<()>>();
        let (tx1, rx1) = tokio::sync::oneshot::channel::<Result<()>>();
        tx1.send(Err(anyhow::anyhow!("worker 1 prewarm boom")))
            .unwrap();

        let result = tokio::time::timeout(
            Duration::from_millis(250),
            await_all_prewarms(vec![rx0, rx1]),
        )
        .await
        .expect("prewarm failure on worker 1 should not wait for worker 0");
        let err = result.unwrap_err();
        assert!(err.to_string().contains("worker 1 prewarm boom"));
    }

    #[tokio::test]
    async fn cleanup_sharded_startup_joins_workers_and_closes_cache() {
        use nntp_proxy::config::Server;
        use nntp_proxy::types::MaxConnections;

        let cfg = Config {
            servers: vec![
                Server::builder("127.0.0.1", Port::try_new(119).unwrap())
                    .name("backend-0")
                    .max_connections(MaxConnections::try_new(8).unwrap())
                    .build()
                    .unwrap(),
            ],
            ..Default::default()
        };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let shared_state = nntp_proxy::SharedProxyState::build(&cfg, None)
            .await
            .unwrap();
        let (worker_shutdown_tx, worker_shutdown_rx) = tokio::sync::watch::channel(false);

        let worker_set = runtime::spawn_sharded_workers(runtime::ShardedWorkersConfig {
            worker_count: 2,
            config: cfg,
            routing_mode: nntp_proxy::RoutingMode::PerCommand,
            shared_state: shared_state.clone(),
            cpu_pinning: false,
            shutdown_tx: worker_shutdown_tx.clone(),
            shutdown_rx: worker_shutdown_rx,
        })
        .await
        .unwrap();

        let res = tokio::time::timeout(
            Duration::from_secs(5),
            cleanup_sharded_startup(ShardedStartupCleanup {
                listener,
                dispatcher: worker_set.dispatcher,
                worker_shutdown_tx: &worker_shutdown_tx,
                threads: worker_set.threads,
                cache: shared_state.cache(),
                tui_shutdown_tx: None,
                dashboard_shutdown_tx: None,
                tui_handle: None,
                dashboard_handle: None,
            }),
        )
        .await
        .expect("sharded startup cleanup should finish promptly");

        assert!(res.is_ok());
    }

    #[tokio::test]
    async fn shutdown_background_tasks_awaits_second_handle_when_first_panics() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let (tui_tx, mut tui_rx) = mpsc::channel::<()>(1);
        let (dashboard_tx, mut dashboard_rx) = mpsc::channel::<()>(1);
        let dashboard_completed = Arc::new(AtomicBool::new(false));
        let dashboard_completed_flag = Arc::clone(&dashboard_completed);

        let tui_handle = tokio::spawn(async move {
            let _ = tui_rx.recv().await;
            panic!("tui task boom");
        });
        let dashboard_handle = tokio::spawn(async move {
            let _ = dashboard_rx.recv().await;
            tokio::time::sleep(Duration::from_millis(20)).await;
            dashboard_completed_flag.store(true, Ordering::Release);
        });

        let result = shutdown_background_tasks(
            Some(tui_tx),
            Some(dashboard_tx),
            Some(tui_handle),
            Some(dashboard_handle),
        )
        .await;

        let err = result.expect_err("panicking TUI task should return an error");
        let join_err = err
            .downcast_ref::<tokio::task::JoinError>()
            .expect("error should be JoinError from panicked TUI task");
        assert!(join_err.is_panic());
        assert!(
            dashboard_completed.load(Ordering::Acquire),
            "dashboard task should still be awaited after TUI task panics"
        );
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(64))]

        #[test]
        fn prop_prepare_proxy_launch_cli_overrides_config_otherwise_falls_back(
            cli_mode in proptest::option::of(0u8..3u8),
            cfg_mode in 0u8..3u8,
            cli_host in proptest::option::of("[a-z0-9.-]{3,16}"),
            cfg_host in "[a-z0-9.-]{3,16}",
            cli_port in proptest::option::of(1024u16..=65000u16),
            cfg_port in 1024u16..=65000u16,
            server_count in 1usize..=4usize,
        ) {
            let to_mode = |m: u8| match m {
                0 => nntp_proxy::RoutingMode::PerCommand,
                1 => nntp_proxy::RoutingMode::Stateful,
                _ => nntp_proxy::RoutingMode::Hybrid,
            };

            let mut config = Config::default();
            config.routing.routing_mode = to_mode(cfg_mode);
            config.proxy.host = cfg_host.clone();
            config.proxy.port = Port::try_new(cfg_port).unwrap();
            config.servers = (0..server_count)
                .map(|i| {
                    nntp_proxy::config::Server::builder(
                        format!("s{i}.example.com"),
                        Port::try_new(119 + i as u16).unwrap(),
                    )
                    .name(format!("srv-{i}"))
                    .build()
                    .unwrap()
                })
                .collect();

            let args = Args {
                common: CommonArgs {
                    routing_mode: cli_mode.map(to_mode),
                    host: cli_host.clone(),
                    port: cli_port.map(|p| Port::try_new(p).unwrap()),
                    ..test_common_args()
                },
            };

            let launch = prepare_proxy_launch(&args, &config);

            proptest::prop_assert_eq!(
                launch.routing_mode,
                cli_mode.map_or_else(|| to_mode(cfg_mode), to_mode)
            );
            proptest::prop_assert_eq!(launch.host, cli_host.unwrap_or(cfg_host));
            proptest::prop_assert_eq!(launch.port.get(), cli_port.unwrap_or(cfg_port));
            proptest::prop_assert_eq!(launch.server_names.len(), server_count);
        }
    }
}
