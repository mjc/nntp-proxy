use super::*;
use crate::protocol::RequestContext;
use crate::router::backend_queue::{EnqueueOutcome, PipelineInterruption, PipelineRequestOutcome};
use crate::session::{ClientWriter, TestResponseReader, build_test_multiline_response};
use crate::types::{BufferSize, ClientAddress, ServerName};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::time::{Instant, timeout};

async fn client() -> (ClientWriter, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let peer = TcpStream::connect(listener.local_addr().unwrap())
        .await
        .unwrap();
    let (socket, _) = listener.accept().await.unwrap();
    (ClientWriter::new(socket.into_split().1), peer)
}

async fn read_body(backend: &mut BufReader<TcpStream>, id: &str) {
    loop {
        let mut line = String::new();
        assert_ne!(backend.read_line(&mut line).await.unwrap(), 0);
        let req = RequestContext::parse(line.as_bytes()).unwrap();
        match req.kind() {
            RequestKind::Mode => backend.write_all(b"200 Reader\r\n").await.unwrap(),
            RequestKind::Compress => backend.write_all(b"500 Unsupported\r\n").await.unwrap(),
            RequestKind::Body => {
                assert_eq!(req.message_id(), Some(id));
                return;
            }
            other => panic!("unexpected command {other:?}"),
        }
    }
}

async fn accept_backend(listener: &TcpListener) -> BufReader<TcpStream> {
    let (mut stream, _) = listener.accept().await.unwrap();
    stream.write_all(b"200 Ready\r\n").await.unwrap();
    BufReader::new(stream)
}

#[tokio::test]
async fn silent_front_releases_full_window_sibling_before_lookup_deadline() {
    timeout(
        Duration::from_secs(8),
        check_silent_front(PassthroughTransferMode::Buffered, 2, Refill::Normal),
    )
    .await
    .unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn silent_front_releases_splice_refill_before_lookup_deadline() {
    timeout(
        Duration::from_secs(8),
        check_silent_front(
            PassthroughTransferMode::SpliceLargeBodies,
            4,
            Refill::Normal,
        ),
    )
    .await
    .unwrap();
}

enum Refill {
    Normal,
    Blocked,
}

#[tokio::test]
async fn blocked_refill_cannot_extend_silent_front_grace() {
    timeout(
        Duration::from_secs(8),
        check_silent_front(PassthroughTransferMode::Buffered, 4, Refill::Blocked),
    )
    .await
    .unwrap();
}

async fn check_silent_front(transfer_mode: PassthroughTransferMode, window: usize, refill: Refill) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let provider =
        DeadpoolConnectionProvider::builder("127.0.0.1", listener.local_addr().unwrap().port())
            .max_connections(2)
            .build()
            .unwrap();
    let mut router = BackendSelector::new();
    let backend_id = router.add_backend(
        ServerName::try_new("primary".to_string()).unwrap(),
        provider.clone(),
        0,
    );
    let queue = Arc::new(BackendQueue::new(1, window, 8));
    let ctx = PipelineWorkerContext {
        router: Arc::new(router),
        backend_id,
        tier: CacheTier::new(0),
        queue: queue.clone(),
        provider: provider.clone(),
        metrics: MetricsCollector::new(1),
        buffer_pool: BufferPool::new(BufferSize::try_new(8192).unwrap(), 4),
        cache: Arc::new(UnifiedCache::availability(Duration::from_secs(60))),
    };
    let (first_writer, _first_client) = client().await;
    let (second_writer, mut second_client) = client().await;
    let addr = ClientAddress::new(second_client.peer_addr().unwrap());
    let deadline = Instant::now() + crate::constants::timeout::ARTICLE_LOOKUP;
    let (first_tx, mut first_result) = oneshot::channel();
    let first = QueuedPipelineRequest::with_deadline(
        RequestContext::parse(b"BODY <silent@example.com>\r\n").unwrap(),
        first_writer,
        addr,
        first_tx,
        deadline,
    );
    let (second_tx, second_result) = oneshot::channel();
    let second = QueuedPipelineRequest::with_deadline(
        RequestContext::parse(b"BODY <healthy@example.com>\r\n").unwrap(),
        second_writer,
        addr,
        second_tx,
        deadline,
    );
    let lookup = Arc::clone(&second.lookup);
    let block_write = matches!(refill, Refill::Blocked);
    let run = |ctx: PipelineWorkerContext, req| async move {
        let mut scratch = WorkerScratch {
            in_flight: VecDeque::new(),
            write_buf: SmallVec::new(),
            transfer_mode,
        };
        let conn = ctx
            .provider
            .checkout_connection_guard()
            .await
            .unwrap()
            .activate();
        if block_write {
            socket2::SockRef::from(conn.get().underlying_tcp_stream())
                .set_send_buffer_size(4096)
                .unwrap();
        }
        let _busy = ctx.queue.enter_busy();
        run_active_burst(&ctx, conn, req, window, &mut scratch).await
    };
    let first_task = tokio::spawn(run(ctx.clone(), first));
    let mut stalled = accept_backend(&listener).await;
    read_body(&mut stalled, "<silent@example.com>").await;
    assert!(matches!(
        queue.try_enqueue(second),
        EnqueueOutcome::Enqueued {
            needs_worker_spawn: false
        }
    ));
    read_body(&mut stalled, "<healthy@example.com>").await;

    // Force a partial upstream write with one oversized test command instead
    // of filling the send buffer with thousands of small commands.
    let blocked = if block_write {
        socket2::SockRef::from(stalled.get_ref())
            .set_recv_buffer_size(4096)
            .unwrap();
        let (third_writer, third_client) = client().await;
        let (third_tx, third_result) = oneshot::channel();
        let third = QueuedPipelineRequest::with_deadline(
            RequestContext::from_verb_args(b"BODY", &vec![b'x'; 2 * 1024 * 1024]),
            third_writer,
            addr,
            third_tx,
            deadline,
        );
        assert!(matches!(
            queue.try_enqueue(third),
            EnqueueOutcome::Enqueued { .. }
        ));
        assert!(!stalled.fill_buf().await.unwrap().is_empty());
        Some((third_result, third_client))
    } else {
        None
    };

    // Advance only after the upstream writes have started.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(3)).await;
    let outcome = timeout(Duration::from_millis(100), second_result)
        .await
        .expect("sibling should not inherit the front lookup's 20 s wait")
        .unwrap();
    tokio::time::resume();
    if let Some((third_result, _client)) = blocked {
        assert!(matches!(
            third_result.await.unwrap(),
            PipelineRequestOutcome::BackendRetryable {
                reason: PipelineInterruption::OtherClient,
                sent_wire_len: 0,
                ..
            }
        ));
    }
    let PipelineRequestOutcome::BackendRetryable {
        client_writer,
        reason: PipelineInterruption::OtherClient,
        sent_wire_len,
    } = outcome
    else {
        panic!("the provider must remain eligible")
    };
    assert_eq!(sent_wire_len, lookup.request.request_wire_len().as_u64());
    assert!(matches!(
        first_result.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));

    let (retry_tx, retry_result) = oneshot::channel();
    let retry = QueuedPipelineRequest::with_deadline(
        lookup.into_request(),
        client_writer,
        addr,
        retry_tx,
        deadline,
    );
    let retry_task = tokio::spawn(run(ctx, retry));
    let mut healthy = accept_backend(&listener).await;
    read_body(&mut healthy, "<healthy@example.com>").await;
    let expected = build_test_multiline_response("222 0 <healthy@example.com>\r\n", 256);
    healthy.write_all(&expected).await.unwrap();
    let retry_conn = retry_task.await.unwrap().expect("clean retry socket");
    retry_conn.complete_success();
    assert!(matches!(
        retry_result.await.unwrap(),
        PipelineRequestOutcome::Completed { .. }
    ));

    // A late response is still valid for the front alone. The old socket
    // owes another reply even when no trailing bytes are buffered yet.
    stalled.write_all(b"430 Missing\r\n").await.unwrap();
    assert!(first_task.await.unwrap().is_none());
    assert!(matches!(
        first_result.await.unwrap(),
        PipelineRequestOutcome::ArticleNotFound { .. }
    ));
    let received = TestResponseReader::new()
        .read_response(&mut second_client, RequestKind::Body)
        .await
        .unwrap();
    assert_eq!(received.as_bytes(), expected);
    assert_eq!(provider.status_counts().available, 1);
    assert_eq!(provider.slot_accounting().cooling, 0);
}
