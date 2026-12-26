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
    for refill in [Refill::Normal, Refill::LateBody] {
        timeout(
            Duration::from_secs(8),
            check_silent_front(PassthroughTransferMode::Buffered, 2, refill),
        )
        .await
        .unwrap();
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn silent_front_releases_splice_refill_before_lookup_deadline() {
    for refill in [Refill::Normal, Refill::LateBody] {
        timeout(
            Duration::from_secs(8),
            check_silent_front(PassthroughTransferMode::SpliceLargeBodies, 4, refill),
        )
        .await
        .unwrap();
    }
}

enum Refill {
    Normal,
    Blocked,
    LateBody,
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
        pipeline_write_idle: crate::constants::timeout::PIPELINE_WRITE_IDLE,
    };
    let (first_writer, mut first_client) = client().await;
    let (second_writer, mut second_client) = client().await;
    let addr = ClientAddress::new(second_client.peer_addr().unwrap());
    let late_body = matches!(refill, Refill::LateBody);
    let deadline = Instant::now()
        + if late_body {
            crate::constants::timeout::BACKEND_READ + Duration::from_secs(5)
        } else {
            crate::constants::timeout::ARTICLE_LOOKUP
        };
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
            socket2::SockRef::from(conn.underlying_tcp_stream())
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
    if late_body {
        let body = build_test_multiline_response("222 0 <silent@example.com>\r\n", 256);
        stalled.write_all(&body).await.unwrap();
        assert!(matches!(
            first_result.await.unwrap(),
            PipelineRequestOutcome::Completed { .. }
        ));
        let received = TestResponseReader::new()
            .read_response(&mut first_client, RequestKind::Body)
            .await
            .unwrap();
        assert_eq!(received.as_bytes(), body);
    } else {
        stalled.write_all(b"430 Missing\r\n").await.unwrap();
        assert!(matches!(
            first_result.await.unwrap(),
            PipelineRequestOutcome::ArticleNotFound { .. }
        ));
    }
    assert!(first_task.await.unwrap().is_none());
    let received = TestResponseReader::new()
        .read_response(&mut second_client, RequestKind::Body)
        .await
        .unwrap();
    assert_eq!(received.as_bytes(), expected);
    assert_eq!(provider.status_counts().available, 1);
    assert_eq!(provider.slot_accounting().cooling, 0);
}

fn pipeline_test_ctx(
    provider: DeadpoolConnectionProvider,
) -> (PipelineWorkerContext, crate::cache::AvailabilitySlot) {
    let mut router = BackendSelector::new();
    let backend_id = router.add_backend(
        ServerName::try_new("primary".to_string()).unwrap(),
        provider.clone(),
        0,
    );
    let slot = router.availability_slot(backend_id).unwrap();
    let ctx = PipelineWorkerContext {
        router: Arc::new(router),
        backend_id,
        tier: CacheTier::new(0),
        queue: Arc::new(BackendQueue::new(1, 2, 8)),
        provider,
        metrics: MetricsCollector::new(1),
        buffer_pool: BufferPool::new(BufferSize::try_new(8192).unwrap(), 4),
        cache: Arc::new(UnifiedCache::availability(Duration::from_secs(60))),
        pipeline_write_idle: crate::constants::timeout::PIPELINE_WRITE_IDLE,
    };
    (ctx, slot)
}

#[derive(Debug, Clone, Copy)]
enum BurstPath {
    Cached,
    Direct,
    #[cfg(target_os = "linux")]
    Splice,
    #[cfg(target_os = "linux")]
    CachedSplice,
    #[cfg(target_os = "linux")]
    NoPipe,
}

#[tokio::test]
async fn exhaustive_burst_paths_keep_clients_aligned_on_errors_and_cancellation() {
    for path in [
        BurstPath::Cached,
        BurstPath::Direct,
        #[cfg(target_os = "linux")]
        BurstPath::Splice,
        #[cfg(target_os = "linux")]
        BurstPath::NoPipe,
        #[cfg(target_os = "linux")]
        BurstPath::CachedSplice,
    ] {
        for case in [
            FrontReply::Delivered,
            FrontReply::ClosedWriter,
            FrontReply::Missing,
            FrontReply::Refused,
            FrontReply::Malformed,
            FrontReply::Continuation,
            FrontReply::Shutdown,
            FrontReply::EofBeforeStatus,
            FrontReply::EofMidStatus,
            FrontReply::EofMidBody,
        ] {
            for waiter in [Waiter::Listening, Waiter::Cancelled] {
                timeout(Duration::from_secs(5), check_burst(path, case, waiter))
                    .await
                    .unwrap_or_else(|_| panic!("stalled burst for {path:?} {case:?} {waiter:?}"));
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum FrontReply {
    Delivered,
    ClosedWriter,
    Missing,
    Refused,
    Malformed,
    Continuation,
    Shutdown,
    EofBeforeStatus,
    EofMidStatus,
    EofMidBody,
}

#[derive(Debug, Clone, Copy)]
enum Waiter {
    Listening,
    Cancelled,
}

async fn check_burst(path: BurstPath, case: FrontReply, waiter: Waiter) {
    use tokio::io::AsyncReadExt;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let provider =
        DeadpoolConnectionProvider::builder("127.0.0.1", listener.local_addr().unwrap().port())
            .max_connections(1)
            .build()
            .unwrap();
    let (mut ctx, slot) = pipeline_test_ctx(provider);
    #[cfg(target_os = "linux")]
    let mut will_splice = false;
    #[cfg(not(target_os = "linux"))]
    let will_splice = false;
    let transfer_mode = match path {
        BurstPath::Cached => {
            ctx.cache = Arc::new(UnifiedCache::memory(1024 * 1024, Duration::from_secs(60)));
            PassthroughTransferMode::Buffered
        }
        BurstPath::Direct => PassthroughTransferMode::Buffered,
        #[cfg(target_os = "linux")]
        BurstPath::CachedSplice => {
            ctx.cache = Arc::new(UnifiedCache::memory(1024 * 1024, Duration::from_secs(60)));
            PassthroughTransferMode::SpliceLargeBodies
        }
        #[cfg(target_os = "linux")]
        BurstPath::Splice | BurstPath::NoPipe => {
            if matches!(path, BurstPath::Splice)
                && let Some(pipe) = ctx.buffer_pool.acquire_splice_pipe()
            {
                ctx.buffer_pool.release_splice_pipe(pipe);
                will_splice = true;
            }
            ctx.buffer_pool
                .set_splice_acquire_denied_for_test(matches!(path, BurstPath::NoPipe));
            PassthroughTransferMode::SpliceLargeBodies
        }
    };
    let queue = Arc::clone(&ctx.queue);
    let (first_writer, mut first_peer) = client().await;
    if matches!(case, FrontReply::ClosedWriter) {
        socket2::SockRef::from(first_writer.as_tcp_stream())
            .shutdown(std::net::Shutdown::Write)
            .unwrap();
    }
    let (second_writer, mut second_peer) = client().await;
    let request = |command: &[u8], writer, peer: &TcpStream| {
        let (tx, rx) = oneshot::channel();
        let queued = QueuedPipelineRequest::with_deadline(
            RequestContext::parse(command).unwrap(),
            writer,
            ClientAddress::new(peer.peer_addr().unwrap()),
            tx,
            Instant::now() + Duration::from_secs(5),
        );
        (queued, rx)
    };
    let (first, first_result) = request(b"BODY <first@example.com>\r\n", first_writer, &first_peer);
    let (second, second_result) = request(
        b"BODY <second@example.com>\r\n",
        second_writer,
        &second_peer,
    );
    let worker = async {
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
        let _busy = queue.enter_busy();
        run_active_burst(&ctx, conn, first, 2, &mut scratch).await
    };
    let expected = build_test_multiline_response("222 0 <second@example.com>\r\n", 257);
    let reply = match case {
        FrontReply::Delivered => {
            build_test_multiline_response("222 0 <first@example.com>\r\n", 16385)
        }
        FrontReply::ClosedWriter => {
            build_test_multiline_response("222 0 <first@example.com>\r\n", 5)
        }
        FrontReply::EofBeforeStatus => Vec::new(),
        FrontReply::EofMidStatus => b"22".to_vec(),
        FrontReply::EofMidBody => crate::session::multiline_framing::interrupted_body_fixture(),
        FrontReply::Missing => b"430 Missing\r\n".to_vec(),
        FrontReply::Refused => b"403 Temporary failure\r\n".to_vec(),
        FrontReply::Malformed => b"invalid status\r\n".to_vec(),
        FrontReply::Continuation => b"340 Send article\r\n".to_vec(),
        FrontReply::Shutdown => b"400 Closing\r\n".to_vec(),
    };
    let send_sibling = matches!(
        case,
        FrontReply::Delivered
            | FrontReply::ClosedWriter
            | FrontReply::Missing
            | FrontReply::Refused
    );
    // A completed buffered reply can be retired independently of its
    // client write. A failed splice still owns bytes in the pipe.
    let reusable = send_sibling
        && !(will_splice
            && matches!(case, FrontReply::ClosedWriter)
            && matches!(waiter, Waiter::Listening));
    let server = async {
        let mut server = accept_backend(&listener).await;
        read_body(&mut server, "<first@example.com>").await;
        assert!(matches!(
            queue.try_enqueue(second),
            EnqueueOutcome::Enqueued { .. }
        ));
        read_body(&mut server, "<second@example.com>").await;
        // Cancel only after both commands are on the wire.
        let waiting = matches!(waiter, Waiter::Listening).then_some(first_result);
        if send_sibling || matches!(case, FrontReply::Continuation) {
            server
                .write_all(&[reply.as_slice(), &expected].concat())
                .await
                .unwrap();
        } else {
            server.write_all(&reply).await.unwrap();
            server.shutdown().await.unwrap();
        }
        (waiting, server)
    };
    let (conn, (first_result, _server)) = tokio::join!(worker, server);
    assert_eq!(conn.is_some(), reusable, "{path:?} {case:?} {waiter:?}");
    if let Some(conn) = conn {
        conn.complete_success();
    }
    let mut partial = None;
    if let Some(result) = first_result {
        match (case, result.await.unwrap()) {
            (FrontReply::Delivered, PipelineRequestOutcome::Completed { wire_len, .. }) => {
                assert_eq!(wire_len, reply.len())
            }
            (
                FrontReply::EofMidBody,
                PipelineRequestOutcome::TransferError {
                    client_bytes_written,
                    error,
                    ..
                },
            ) => {
                let n = client_bytes_written.as_u64() as usize;
                assert!(n == 0 || n == reply.len(), "{path:?}: {n}");
                assert!(!error.is_client_write_error());
                partial = Some(n);
            }
            (
                FrontReply::ClosedWriter,
                PipelineRequestOutcome::TransferError {
                    error,
                    client_bytes_written,
                    ..
                },
            ) => {
                assert!(error.is_client_write_error());
                assert_eq!(client_bytes_written.as_u64(), 0);
            }
            (FrontReply::Missing, PipelineRequestOutcome::ArticleNotFound { .. })
            | (
                FrontReply::Malformed
                | FrontReply::Continuation
                | FrontReply::EofBeforeStatus
                | FrontReply::EofMidStatus,
                PipelineRequestOutcome::BackendRetryable { .. },
            ) => {}
            (
                FrontReply::Refused | FrontReply::Shutdown,
                PipelineRequestOutcome::LookupRefused { status_code, .. },
            ) => {
                assert_eq!(status_code.as_u16(), if reusable { 403 } else { 400 });
            }
            _ => panic!("unexpected front outcome for {path:?} {case:?}"),
        }
    }
    match second_result.await.unwrap() {
        PipelineRequestOutcome::Completed { wire_len, .. } if reusable => {
            assert_eq!(wire_len, expected.len())
        }
        PipelineRequestOutcome::BackendRetryable { .. } if !reusable => {}
        _ => panic!("unexpected sibling outcome for {path:?} {case:?}"),
    }
    if let Some(n) = partial {
        crate::session::multiline_framing::assert_interrupted_delivery(&mut first_peer, n).await;
    }
    for (peer, delivered) in [
        (
            &mut first_peer,
            (matches!(case, FrontReply::Delivered) && matches!(waiter, Waiter::Listening))
                .then_some(&reply),
        ),
        (&mut second_peer, reusable.then_some(&expected)),
    ] {
        if let Some(wire) = delivered {
            let received = TestResponseReader::new()
                .read_response(peer, RequestKind::Body)
                .await
                .unwrap();
            assert_eq!(received.as_bytes(), wire);
        }
        assert_eq!(
            peer.read(&mut [0]).await.unwrap(),
            0,
            "extra client data for {path:?} {case:?}"
        );
    }
    let missing = ctx
        .cache
        .availability_for_request_message_id("<first@example.com>")
        .is_some_and(|a| a.is_missing_slot(slot));
    assert_eq!(missing, matches!(case, FrontReply::Missing));
}

#[tokio::test]
async fn buffered_430_records_cache_availability_when_client_stopped_waiting() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let provider =
        DeadpoolConnectionProvider::builder("127.0.0.1", listener.local_addr().unwrap().port())
            .max_connections(1)
            .build()
            .unwrap();
    let (ctx, slot) = pipeline_test_ctx(provider);
    let msg_id = crate::types::MessageId::new("<dropped-waiter@example.com>".to_string()).unwrap();

    let (writer, _peer) = client().await;
    let addr = ClientAddress::new(_peer.peer_addr().unwrap());
    let (tx, rx) = oneshot::channel();
    let queued = QueuedPipelineRequest::with_deadline(
        RequestContext::parse(b"BODY <dropped-waiter@example.com>\r\n").unwrap(),
        writer,
        addr,
        tx,
        Instant::now() + Duration::from_secs(5),
    );
    // Drop receiver so queued.is_client_waiting() is false when 430 arrives.
    drop(rx);

    let accept_task = tokio::spawn(async move {
        let mut server = accept_backend(&listener).await;
        read_body(&mut server, "<dropped-waiter@example.com>").await;
        let _ = server.get_mut().write_all(b"430 No such article\r\n").await;
        server
    });
    let run = tokio::spawn({
        let ctx = ctx.clone();
        async move {
            let mut scratch = WorkerScratch {
                in_flight: VecDeque::new(),
                write_buf: SmallVec::new(),
                transfer_mode: PassthroughTransferMode::Buffered,
            };
            let mut conn = ctx
                .provider
                .checkout_connection_guard()
                .await
                .unwrap()
                .activate();
            let mut state = ActiveBurstState {
                ctx: &ctx,
                effective_max_window: 1,
                disposition: BurstDisposition::Continue,
                refill_until: Instant::now() + Duration::from_secs(5),
                in_flight: &mut scratch.in_flight,
                write_buf: &mut scratch.write_buf,
                transfer_mode: &mut scratch.transfer_mode,
                in_flight_counter: crate::router::backend_queue::InFlightCounterGuard::new(
                    &ctx.queue,
                ),
                burst_pipelined_responses: 0,
                saw_multi_in_flight: false,
                last_activity_at: std::time::Instant::now(),
            };
            let _ = queued.lookup.request.send_to(conn.stream_mut()).await;
            let response = crate::session::backend::ClassifiedResponse::read_for_test(
                conn.stream_mut(),
                &queued.lookup.request,
                ctx.buffer_pool.acquire(),
            )
            .await
            .unwrap();
            let exchange = BackendResponseExchange::new_for_test(
                conn,
                response,
                &ctx.buffer_pool,
                ctx.backend_id,
            );
            let sent_wire_len = queued.lookup.request.request_wire_len().as_u64();
            let front = InFlightPipelineRequest {
                queued,
                sent_wire_len,
            };
            let _ = complete_in_flight_response(&mut state, front, exchange).await;
        }
    });

    run.await.unwrap();
    let _server = accept_task.await.unwrap();
    let avail = ctx
        .cache
        .availability_for_request_message_id(msg_id.as_str())
        .expect("430 for stopped waiter must be recorded in cache availability");
    assert!(avail.is_missing_slot(slot));
}

#[tokio::test]
async fn buffered_430_records_cache_availability_directly_when_receiver_dropped_after_check() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let provider =
        DeadpoolConnectionProvider::builder("127.0.0.1", listener.local_addr().unwrap().port())
            .max_connections(1)
            .build()
            .unwrap();
    let (ctx, slot) = pipeline_test_ctx(provider);
    let msg_id = crate::types::MessageId::new("<active-buf-430@example.com>".to_string()).unwrap();

    let (writer, peer) = client().await;
    let addr = ClientAddress::new(peer.peer_addr().unwrap());
    let (tx, rx) = oneshot::channel();
    let queued = QueuedPipelineRequest::with_deadline(
        RequestContext::parse(b"BODY <active-buf-430@example.com>\r\n").unwrap(),
        writer,
        addr,
        tx,
        Instant::now() + Duration::from_secs(5),
    );

    let accept_task = tokio::spawn(async move {
        let mut server = accept_backend(&listener).await;
        read_body(&mut server, "<active-buf-430@example.com>").await;
        let _ = server.get_mut().write_all(b"430 No such article\r\n").await;
        server
    });
    let run = tokio::spawn({
        let ctx = ctx.clone();
        async move {
            let mut scratch = WorkerScratch {
                in_flight: VecDeque::new(),
                write_buf: SmallVec::new(),
                transfer_mode: PassthroughTransferMode::Buffered,
            };
            let mut conn = ctx
                .provider
                .checkout_connection_guard()
                .await
                .unwrap()
                .activate();
            let mut state = ActiveBurstState {
                ctx: &ctx,
                effective_max_window: 1,
                disposition: BurstDisposition::Continue,
                refill_until: Instant::now() + Duration::from_secs(5),
                in_flight: &mut scratch.in_flight,
                write_buf: &mut scratch.write_buf,
                transfer_mode: &mut scratch.transfer_mode,
                in_flight_counter: crate::router::backend_queue::InFlightCounterGuard::new(
                    &ctx.queue,
                ),
                burst_pipelined_responses: 0,
                saw_multi_in_flight: false,
                last_activity_at: std::time::Instant::now(),
            };
            let _ = queued.lookup.request.send_to(conn.stream_mut()).await;
            let response = crate::session::backend::ClassifiedResponse::read_for_test(
                conn.stream_mut(),
                &queued.lookup.request,
                ctx.buffer_pool.acquire(),
            )
            .await
            .unwrap();
            let exchange = BackendResponseExchange::new_for_test(
                conn,
                response,
                &ctx.buffer_pool,
                ctx.backend_id,
            );
            let sent_wire_len = queued.lookup.request.request_wire_len().as_u64();
            let front = InFlightPipelineRequest {
                queued,
                sent_wire_len,
            };
            // Keep receiver alive across `is_client_waiting()`, then drop before reading outcome.
            let _ = complete_in_flight_response(&mut state, front, exchange).await;
        }
    });

    run.await.unwrap();
    let _server = accept_task.await.unwrap();
    drop(rx);
    let avail = ctx
        .cache
        .availability_for_request_message_id(msg_id.as_str())
        .expect("active buffered 430 must be recorded in cache directly");
    assert!(avail.is_missing_slot(slot));
}

#[tokio::test]
async fn a_worker_with_one_request_never_lends_an_unsolicited_reply_to_the_next_client() {
    use tokio::io::AsyncReadExt;
    for transfer_mode in [
        PassthroughTransferMode::Buffered,
        #[cfg(target_os = "linux")]
        PassthroughTransferMode::SpliceLargeBodies,
    ] {
        for surplus in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let provider = DeadpoolConnectionProvider::builder(
                "127.0.0.1",
                listener.local_addr().unwrap().port(),
            )
            .max_connections(1)
            .build()
            .unwrap();
            let (ctx, _) = pipeline_test_ctx(provider);
            let (writer, mut peer) = client().await;
            let (tx, rx) = oneshot::channel();
            let req = QueuedPipelineRequest::with_deadline(
                RequestContext::parse(b"BODY <one@example.com>\r\n").unwrap(),
                writer,
                ClientAddress::new(peer.peer_addr().unwrap()),
                tx,
                Instant::now() + Duration::from_secs(5),
            );
            let expected = build_test_multiline_response("222 0 <one@example.com>\r\n", 17);
            let server = async {
                let mut server = accept_backend(&listener).await;
                read_body(&mut server, "<one@example.com>").await;
                let mut record = expected.clone();
                if surplus {
                    record.extend_from_slice(b"430 Unexpected\r\n");
                }
                server.write_all(&record).await.unwrap();
                server
            };
            let worker = async {
                let conn = ctx
                    .provider
                    .checkout_connection_guard()
                    .await
                    .unwrap()
                    .activate();
                let _busy = ctx.queue.enter_busy();
                let mut scratch = WorkerScratch {
                    in_flight: VecDeque::new(),
                    write_buf: SmallVec::new(),
                    transfer_mode,
                };
                run_active_burst(&ctx, conn, req, 1, &mut scratch).await
            };
            let (result, _server) = tokio::join!(worker, server);
            assert_eq!(result.is_some(), !surplus);
            if let Some(conn) = result {
                conn.complete_success();
            }
            assert!(
                matches!(rx.await.unwrap(), PipelineRequestOutcome::Completed {wire_len, ..} if wire_len == expected.len())
            );
            let received = TestResponseReader::new()
                .read_response(&mut peer, RequestKind::Body)
                .await
                .unwrap();
            assert_eq!(received.as_bytes(), expected);
            assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
            assert_eq!(ctx.provider.slot_accounting().cooling, 0);
        }
    }
}

#[tokio::test]
async fn tls_refusals_preserve_only_clean_bursts_and_only_430_records_a_miss() {
    use tokio::io::AsyncReadExt;
    // A record shorter than the buffer exposes the second reply in the
    // connection queue. An exact fill leaves it inside the TLS transport.
    for (code, expect_missing) in [(403, false), (430, true)] {
        for buffer_size in [512, 1024] {
            for surplus in [false, true] {
                let (conn, mut tls) =
                    crate::session::multiline_framing::tls_connection_pair().await;
                let (mut ctx, slot) = pipeline_test_ctx(conn.provider().clone());
                ctx.buffer_pool = BufferPool::new(BufferSize::try_new(buffer_size).unwrap(), 4);
                let (writer, mut peer) = client().await;
                let (tx, rx) = oneshot::channel();
                let req = QueuedPipelineRequest::with_deadline(
                    RequestContext::parse(b"BODY <tls-response@example.com>\r\n").unwrap(),
                    writer,
                    ClientAddress::new(peer.peer_addr().unwrap()),
                    tx,
                    Instant::now() + Duration::from_secs(5),
                );
                let mut scratch = WorkerScratch {
                    in_flight: VecDeque::new(),
                    write_buf: SmallVec::new(),
                    #[cfg(target_os = "linux")]
                    transfer_mode: PassthroughTransferMode::SpliceLargeBodies,
                    #[cfg(not(target_os = "linux"))]
                    transfer_mode: PassthroughTransferMode::Buffered,
                };
                let _busy = ctx.queue.enter_busy();
                let server = async {
                    let mut command = String::new();
                    BufReader::new(&mut tls)
                        .read_line(&mut command)
                        .await
                        .unwrap();
                    assert_eq!(command, "BODY <tls-response@example.com>\r\n");
                    let mut record = format!("{code} ").into_bytes();
                    record.resize(510, b'x');
                    record.extend_from_slice(b"\r\n");
                    if surplus {
                        record.extend_from_slice(b"403 Unexpected\r\n");
                    }
                    tls.write_all(&record).await.unwrap();
                    tls.flush().await.unwrap();
                };
                let (result, ()) =
                    tokio::join!(run_active_burst(&ctx, conn, req, 1, &mut scratch), server);
                assert_eq!(result.is_some(), !surplus, "buffer_size={buffer_size}");
                if let Some(conn) = result {
                    conn.complete_success();
                }
                match (code, rx.await.unwrap()) {
                    (430, PipelineRequestOutcome::ArticleNotFound { .. }) => {}
                    (403, PipelineRequestOutcome::LookupRefused { status_code, .. }) => {
                        assert_eq!(status_code.as_u16(), 403)
                    }
                    _ => panic!("unexpected reply for {code}"),
                }
                assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
                let missing = ctx
                    .cache
                    .availability_for_request_message_id("<tls-response@example.com>")
                    .is_some_and(|a| a.is_missing_slot(slot));
                assert_eq!(missing, expect_missing);
            }
        }
    }
}

#[tokio::test]
async fn pipeline_worker_honors_configured_pipeline_write_idle_timeout() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let provider =
        DeadpoolConnectionProvider::builder("127.0.0.1", listener.local_addr().unwrap().port())
            .max_connections(1)
            .build()
            .unwrap();
    let (mut ctx, _slot) = pipeline_test_ctx(provider);
    let custom_idle = Duration::from_millis(120);
    ctx.pipeline_write_idle = custom_idle;

    let setup = async {
        let mut backend = accept_backend(&listener).await;
        read_body(&mut backend, "<slow-client-write@example.com>").await;
        let payload = build_test_multiline_response(
            "222 0 <slow-client-write@example.com> body\r\n",
            2 * 1024 * 1024,
        );
        let _ = backend.write_all(&payload).await;
        let _ = backend.flush().await;
    };

    let client_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let stalled_peer = TcpStream::connect(client_listener.local_addr().unwrap())
        .await
        .unwrap();
    let (proxy_client_socket, _) = client_listener.accept().await.unwrap();
    socket2::SockRef::from(&proxy_client_socket)
        .set_send_buffer_size(4096)
        .unwrap();
    socket2::SockRef::from(&stalled_peer)
        .set_recv_buffer_size(4096)
        .unwrap();
    let addr = ClientAddress::new(stalled_peer.peer_addr().unwrap());
    let writer = ClientWriter::new(proxy_client_socket.into_split().1);

    let (tx, rx) = oneshot::channel();
    let req = QueuedPipelineRequest::with_deadline(
        RequestContext::parse(b"BODY <slow-client-write@example.com>\r\n").unwrap(),
        writer,
        addr,
        tx,
        Instant::now() + Duration::from_secs(5),
    );
    let mut scratch = WorkerScratch {
        in_flight: VecDeque::new(),
        write_buf: SmallVec::new(),
        transfer_mode: PassthroughTransferMode::Buffered,
    };
    let _busy = ctx.queue.enter_busy();

    let started = Instant::now();
    let (burst_result, ()) = tokio::join!(
        async {
            let conn = ctx
                .provider
                .checkout_connection_guard()
                .await
                .unwrap()
                .activate();
            run_active_burst(&ctx, conn, req, 1, &mut scratch).await
        },
        setup
    );
    let elapsed = started.elapsed();

    assert!(burst_result.is_none());
    let outcome = rx.await.unwrap();
    assert!(
        matches!(
            outcome,
            PipelineRequestOutcome::TransferError {
                error: ResponseTransferError::ClientWrite(ref err)
                    | ResponseTransferError::ClientWriteUnpreserved(ref err),
                ..
            } if crate::stream::write_idle::is_pipeline_stall(err)
        ),
        "expected pipeline write stall transfer error"
    );
    assert!(
        elapsed >= custom_idle && elapsed < Duration::from_secs(2),
        "configured pipeline_write_idle ({custom_idle:?}) should fire well before default 5s, elapsed={elapsed:?}"
    );
    drop(stalled_peer);
}

mod lifecycle;
