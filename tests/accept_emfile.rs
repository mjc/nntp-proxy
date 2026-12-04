//! Isolated integration tests verifying that client accept loops survive
//! real `EMFILE` (`RLIMIT_NOFILE`) exhaustion and recover once descriptors
//! become available again. Kept in its own integration test binary so
//! descriptor limits never disturb other tests.

use nntp_proxy::config::Server;
use nntp_proxy::runtime::{
    ShardedAcceptConfig, ShardedWorkersConfig, run_accept_loop, run_sharded_accept_loop,
    spawn_sharded_workers,
};
use nntp_proxy::types::{MaxConnections, Port};
use nntp_proxy::{Config, NntpProxy, RoutingMode, SharedProxyState};
use std::fs::File;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

const CHILD_ENV: &str = "NNTP_PROXY_EMFILE_CHILD";

fn test_config() -> Config {
    Config {
        servers: vec![
            Server::builder("127.0.0.1", Port::try_new(119).unwrap())
                .name("stub")
                .max_connections(MaxConnections::try_new(8).unwrap())
                .build()
                .unwrap(),
        ],
        ..Default::default()
    }
}

fn fill_file_descriptors() -> Vec<File> {
    let mut held = Vec::new();
    loop {
        match File::open("/dev/null") {
            Ok(file) => held.push(file),
            Err(err)
                if err.raw_os_error() == Some(rustix::io::Errno::MFILE.raw_os_error())
                    || held.len() > 4096 =>
            {
                break;
            }
            Err(_) => break,
        }
    }
    assert!(
        !held.is_empty(),
        "expected to consume remaining file descriptors up to RLIMIT_NOFILE"
    );
    held
}

async fn assert_accept_greeting(addr: std::net::SocketAddr) {
    let mut client = TcpStream::connect(addr).await.unwrap();
    let mut line = String::new();
    let read = tokio::time::timeout(
        Duration::from_secs(3),
        BufReader::new(&mut client).read_line(&mut line),
    )
    .await
    .expect("accepted client should receive greeting after EMFILE recovery")
    .unwrap();
    assert!(read > 0);
    assert!(
        line.starts_with("200 ") || line.starts_with("201 "),
        "unexpected greeting after recovery: {line:?}"
    );
}

#[cfg(unix)]
#[test]
fn accept_loops_recover_from_real_emfile() {
    if std::env::var_os(CHILD_ENV).is_none() {
        let exe = std::env::current_exe().unwrap();
        let status = std::process::Command::new("sh")
            .arg("-c")
            .arg(
                r#"ulimit -S -n 64 && exec "$1" --exact accept_loops_recover_from_real_emfile --nocapture"#,
            )
            .arg("sh")
            .arg(exe)
            .env(CHILD_ENV, "1")
            .status()
            .unwrap();
        assert!(
            status.success(),
            "isolated RLIMIT_NOFILE subprocess failed with status {status}"
        );
        return;
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    rt.block_on(async {
        // 1. Standard runtime::run_accept_loop recovery under real EMFILE
        let proxy = Arc::new(NntpProxy::new_sync(test_config(), RoutingMode::PerCommand).unwrap());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (shutdown_tx, shutdown_rx) = tokio::sync::mpsc::channel(1);
        let loop_handle = tokio::spawn(run_accept_loop(
            proxy,
            listener,
            shutdown_rx,
            RoutingMode::PerCommand,
        ));

        let mut held = fill_file_descriptors();
        // Give one FD back so the client connect() socket itself can open, leaving
        // the listener accept() at the exact EMFILE boundary.
        held.pop();
        let stalled_client = TcpStream::connect(addr).await;
        // Let the accept loop hit EMFILE and enter its 100 ms backoff.
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(
            !loop_handle.is_finished(),
            "run_accept_loop must not terminate on EMFILE"
        );
        drop(stalled_client);
        drop(held);

        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_accept_greeting(addr).await;

        let _ = shutdown_tx.send(()).await;
        tokio::time::timeout(Duration::from_secs(3), loop_handle)
            .await
            .unwrap()
            .unwrap()
            .unwrap();

        // 2. Sharded accept loop recovery under real EMFILE
        let cfg = test_config();
        let shared = SharedProxyState::build(&cfg, None).await.unwrap();
        let (sharded_shutdown_tx, sharded_shutdown_rx) = tokio::sync::watch::channel(false);
        let worker_count = 2;
        let workers = spawn_sharded_workers(ShardedWorkersConfig {
            worker_count,
            config: cfg,
            routing_mode: RoutingMode::PerCommand,
            shared_state: shared,
            cpu_pinning: false,
            shutdown_tx: sharded_shutdown_tx.clone(),
            shutdown_rx: sharded_shutdown_rx.clone(),
        })
        .await
        .unwrap();

        let sharded_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let sharded_addr = sharded_listener.local_addr().unwrap();
        let sharded_handle = tokio::spawn(run_sharded_accept_loop(ShardedAcceptConfig {
            listener: sharded_listener,
            dispatcher: workers.dispatcher,
            shutdown_tx: sharded_shutdown_tx.clone(),
            shutdown_rx: sharded_shutdown_rx,
            worker_done_rx: workers.worker_done_rx,
            worker_count,
        }));

        let mut held = fill_file_descriptors();
        held.pop();
        let stalled_client = TcpStream::connect(sharded_addr).await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(
            !sharded_handle.is_finished(),
            "run_sharded_accept_loop must not terminate on EMFILE"
        );
        drop(stalled_client);
        drop(held);

        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_accept_greeting(sharded_addr).await;

        let _ = sharded_shutdown_tx.send(true);
        tokio::time::timeout(Duration::from_secs(3), sharded_handle)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        workers.threads.join_all().await.unwrap();
    });
}
