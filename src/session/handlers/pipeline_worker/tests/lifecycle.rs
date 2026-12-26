use super::*;
use tokio::io::AsyncReadExt;

const FIRST: &[u8] = b"BODY <a@example>\r\n";
const SECOND: &[u8] = b"BODY <b@example>\r\n";

type Receiver = oneshot::Receiver<PipelineRequestOutcome>;

async fn request(command: &[u8], budget: Duration) -> (QueuedPipelineRequest, Receiver, TcpStream) {
    let (writer, peer) = client().await;
    let (tx, rx) = oneshot::channel();
    let req = QueuedPipelineRequest::with_deadline(
        RequestContext::parse(command).unwrap(),
        writer,
        ClientAddress::new(peer.peer_addr().unwrap()),
        tx,
        Instant::now() + budget,
    );
    (req, rx, peer)
}

fn enqueue(queue: &BackendQueue, req: QueuedPipelineRequest) -> bool {
    let EnqueueOutcome::Enqueued { needs_worker_spawn } = queue.try_enqueue(req) else {
        panic!("test queue rejected a request")
    };
    needs_worker_spawn
}

async fn context() -> (PipelineWorkerContext, TcpListener) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let provider =
        DeadpoolConnectionProvider::builder("127.0.0.1", listener.local_addr().unwrap().port())
            .max_connections(1)
            .build()
            .unwrap();
    (pipeline_test_ctx(provider).0, listener)
}

async fn connected() -> (PipelineWorkerContext, ConnectionGuard, BufReader<TcpStream>) {
    let (ctx, listener) = context().await;
    let setup = async {
        let mut server = accept_backend(&listener).await;
        for (kind, reply) in [
            (RequestKind::Mode, b"200 Reader\r\n".as_slice()),
            (RequestKind::Compress, b"500 Unsupported\r\n"),
        ] {
            let mut line = String::new();
            server.read_line(&mut line).await.unwrap();
            assert_eq!(RequestContext::parse(line.as_bytes()).unwrap().kind(), kind);
            server.write_all(reply).await.unwrap();
        }
        server
    };
    let (conn, server) = tokio::join!(ctx.provider.checkout_connection_guard(), setup);
    (ctx, conn.unwrap().activate(), server)
}

fn scratch(transfer_mode: PassthroughTransferMode) -> WorkerScratch {
    WorkerScratch {
        in_flight: VecDeque::new(),
        write_buf: SmallVec::new(),
        transfer_mode,
    }
}

async fn retry(rx: Receiver, sent: usize) -> PipelineInterruption {
    let PipelineRequestOutcome::BackendRetryable {
        client_writer,
        sent_wire_len,
        reason,
    } = rx.await.unwrap()
    else {
        panic!("expected retry before client delivery")
    };
    assert!(client_writer.is_attached());
    assert_eq!(sent_wire_len, sent as u64);
    reason
}

#[test]
fn absent_runtime_releases_the_reserved_worker_slot() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (ctx, _listener) = runtime.block_on(context());
    let (first, _first_rx, _peer) = runtime.block_on(request(FIRST, Duration::from_secs(5)));
    let (second, _second_rx, _other) = runtime.block_on(request(SECOND, Duration::from_secs(5)));
    assert!(enqueue(&ctx.queue, first));
    spawn_backend_pipeline_worker(ctx.clone());
    assert!(enqueue(&ctx.queue, second));
    ctx.queue.release_worker_slot();
    ctx.queue.drain_on_shutdown();
    assert_eq!(ctx.queue.depth(), 0);
}

#[tokio::test]
async fn idle_worker_skips_cancelled_requests_and_reports_setup_failures() {
    for greeting in [
        b"400 Unavailable\r\n".as_slice(),
        b"502 Denied\r\n",
        b"invalid\r\n",
    ] {
        let (ctx, listener) = context().await;
        let (first, cancelled, mut peer) = request(FIRST, Duration::from_secs(5)).await;
        let (second, rx, mut other) = request(SECOND, Duration::from_secs(5)).await;
        assert!(enqueue(&ctx.queue, first));
        assert!(!enqueue(&ctx.queue, second));
        drop(cancelled);
        ctx.queue.shutdown();
        let reject = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            socket.write_all(greeting).await.unwrap();
            socket.shutdown().await.unwrap();
        };
        timeout(Duration::from_secs(3), async {
            tokio::join!(backend_pipeline_worker(ctx.clone()), reject);
        })
        .await
        .unwrap();
        assert!(matches!(
            retry(rx, 0).await,
            PipelineInterruption::Backend(_)
        ));
        assert_eq!(ctx.queue.depth(), 0);
        let metrics = ctx.metrics.snapshot(None);
        assert_eq!(metrics.backend_stats[0].total_commands.get(), 0);
        assert_eq!(metrics.backend_stats[0].connection_failures.get(), 1);
        assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
        assert_eq!(other.read(&mut [0]).await.unwrap(), 0);
    }
}

#[tokio::test]
async fn shutdown_during_a_burst_only_releases_a_clean_socket() {
    for surplus in [false, true] {
        let (ctx, listener) = context().await;
        let (first, rx, mut peer) = request(FIRST, Duration::from_secs(5)).await;
        assert!(enqueue(&ctx.queue, first));
        let server = async {
            let mut server = accept_backend(&listener).await;
            read_body(&mut server, "<a@example>").await;
            ctx.queue.shutdown();
            let response = if surplus {
                b"430 Missing\r\n403 Unexpected\r\n".as_slice()
            } else {
                b"430 Missing\r\n"
            };
            server.write_all(response).await.unwrap();
            server
        };
        let ((), _server) = tokio::join!(backend_pipeline_worker(ctx.clone()), server);
        assert!(matches!(
            rx.await.unwrap(),
            PipelineRequestOutcome::ArticleNotFound { .. }
        ));
        assert_eq!(
            ctx.provider.status_counts().available,
            usize::from(!surplus)
        );
        assert_eq!(ctx.provider.slot_accounting().cooling, 0);
        assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
    }
}

#[tokio::test]
async fn every_unsent_pair_filters_expired_and_cancelled_writers_in_order() {
    #[derive(Clone, Copy, PartialEq, Debug)]
    enum Life {
        Live,
        Expired,
        Cancelled,
    }
    let variants = [Life::Live, Life::Expired, Life::Cancelled];
    for a in variants {
        for b in variants {
            let (ctx, conn, mut server) = connected().await;
            let _busy = ctx.queue.enter_busy();
            let mut calls = Vec::new();
            let mut expected = Vec::new();
            for (life, command) in [(a, FIRST), (b, SECOND)] {
                let budget = if life == Life::Expired {
                    Duration::ZERO
                } else {
                    Duration::from_secs(5)
                };
                let (queued, rx, peer) = request(command, budget).await;
                if life == Life::Live {
                    expected.extend_from_slice(command);
                }
                calls.push((queued, (life != Life::Cancelled).then_some(rx), peer));
            }
            let (second, rx2, peer2) = calls.pop().unwrap();
            let (first, rx1, peer1) = calls.pop().unwrap();
            enqueue(&ctx.queue, second);
            let mut scratch = scratch(PassthroughTransferMode::Buffered);
            let worker = run_active_burst(&ctx, conn, first, 2, &mut scratch);
            let backend = async {
                let mut actual = vec![0; expected.len()];
                server.read_exact(&mut actual).await.unwrap();
                assert_eq!(actual, expected);
                let count = [a, b]
                    .into_iter()
                    .filter(|&life| life == Life::Live)
                    .count();
                server
                    .write_all(&b"430 Missing\r\n".repeat(count))
                    .await
                    .unwrap();
            };
            let (result, ()) = timeout(Duration::from_secs(3), async {
                tokio::join!(worker, backend)
            })
            .await
            .expect("filtered pair stalled");
            assert_eq!(result.is_some(), !expected.is_empty(), "{a:?} {b:?}");
            if let Some(conn) = result {
                conn.complete_success();
            }
            for (life, rx, mut peer) in [(a, rx1, peer1), (b, rx2, peer2)] {
                match life {
                    Life::Live => assert!(matches!(
                        rx.unwrap().await.unwrap(),
                        PipelineRequestOutcome::ArticleNotFound { .. }
                    )),
                    Life::Expired => assert!(matches!(
                        retry(rx.unwrap(), 0).await,
                        PipelineInterruption::Backend(_)
                    )),
                    Life::Cancelled => assert!(rx.is_none()),
                }
                assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
            }
            assert_eq!(ctx.queue.depth(), 0);
            assert_eq!(ctx.provider.status_counts().available, 1);
            assert_eq!(
                ctx.metrics.snapshot(None).backend_stats[0]
                    .bytes_sent
                    .as_u64(),
                expected.len() as u64
            );
        }
    }
}

#[tokio::test]
async fn expiry_or_writer_reclamation_after_send_retires_outstanding_replies() {
    for reclaimed in [false, true] {
        let (ctx, conn, mut server) = connected().await;
        let _busy = ctx.queue.enter_busy();
        let (front, first, mut peer) = request(FIRST, Duration::from_secs(10)).await;
        let (sibling, second, mut other) = request(SECOND, Duration::from_secs(1)).await;
        let lookup = Arc::clone(&sibling.lookup);
        enqueue(&ctx.queue, sibling);
        let mut scratch = scratch(PassthroughTransferMode::Buffered);
        let backend = async {
            read_body(&mut server, "<a@example>").await;
            read_body(&mut server, "<b@example>").await;
            let writer = if reclaimed {
                Some(
                    lookup
                        .take_writer()
                        .expect("second writer should still be reclaimable"),
                )
            } else {
                tokio::time::pause();
                tokio::time::advance(Duration::from_millis(1200)).await;
                tokio::time::resume();
                None
            };
            server
                .write_all(b"430 Missing\r\n430 Unexpected\r\n")
                .await
                .unwrap();
            writer
        };
        let (result, writer) = tokio::join!(
            run_active_burst(&ctx, conn, front, 2, &mut scratch),
            backend
        );
        assert!(result.is_none());
        assert!(matches!(
            first.await.unwrap(),
            PipelineRequestOutcome::ArticleNotFound { .. }
        ));
        if let Some(writer) = writer {
            assert!(writer.is_attached());
            assert!(second.await.is_err());
        } else {
            assert!(matches!(
                retry(second, SECOND.len()).await,
                PipelineInterruption::Backend(_)
            ));
        }
        assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
        assert_eq!(other.read(&mut [0]).await.unwrap(), 0);
        assert_eq!(ctx.provider.status_counts().available, 0);
        assert!(
            ctx.cache
                .availability_for_request_message_id("<b@example>")
                .is_none()
        );
        assert_eq!(
            ctx.metrics.snapshot(None).backend_stats[0]
                .bytes_sent
                .as_u64(),
            (FIRST.len() + SECOND.len()) as u64
        );
    }
}

#[tokio::test]
async fn silent_and_fragmented_status_respect_the_earlier_deadline() {
    let backend_limit = crate::constants::timeout::BACKEND_READ;
    for budget in [
        Duration::from_secs(1),
        backend_limit,
        backend_limit + Duration::from_secs(1),
    ] {
        for fragmented in [false, true] {
            for mode in [
                PassthroughTransferMode::Buffered,
                #[cfg(target_os = "linux")]
                PassthroughTransferMode::SpliceLargeBodies,
            ] {
                let (ctx, mut conn, _server) = connected().await;
                let _busy = ctx.queue.enter_busy();
                if fragmented {
                    conn.stream_mut().queue_pending_bytes(b"22").unwrap();
                }
                let (writer, mut peer) = client().await;
                let (tx, rx) = oneshot::channel();
                let mut scratch = scratch(mode);
                tokio::time::pause();
                let started = Instant::now();
                let req = QueuedPipelineRequest::with_deadline(
                    RequestContext::parse(FIRST).unwrap(),
                    writer,
                    ClientAddress::new(peer.peer_addr().unwrap()),
                    tx,
                    started + budget,
                );
                let result = run_active_burst(&ctx, conn, req, 2, &mut scratch).await;
                let elapsed = started.elapsed();
                tokio::time::resume();
                assert!(result.is_none());
                let limit = budget.min(backend_limit);
                assert!(
                    elapsed >= limit && elapsed <= limit + Duration::from_millis(2),
                    "elapsed={elapsed:?} limit={limit:?}"
                );
                assert!(matches!(
                    retry(rx, FIRST.len()).await,
                    PipelineInterruption::Backend(_)
                ));
                assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
                assert_eq!(ctx.provider.status_counts().available, 0);
                let metrics = ctx.metrics.snapshot(None);
                assert_eq!(
                    metrics.backend_stats[0].bytes_sent.as_u64(),
                    FIRST.len() as u64
                );
                assert_eq!(
                    metrics.backend_stats[0].bytes_received.as_u64(),
                    if fragmented { 2 } else { 0 }
                );
            }
        }
    }
}

fn burst<'a>(
    ctx: &'a PipelineWorkerContext,
    scratch: &'a mut WorkerScratch,
) -> ActiveBurstState<'a> {
    ActiveBurstState {
        ctx,
        effective_max_window: 2,
        disposition: BurstDisposition::Continue,
        refill_until: Instant::now() + PIPELINE_SILENCE_GRACE,
        in_flight: &mut scratch.in_flight,
        write_buf: &mut scratch.write_buf,
        transfer_mode: &mut scratch.transfer_mode,
        in_flight_counter: InFlightCounterGuard::new(&ctx.queue),
        burst_pipelined_responses: 0,
        saw_multi_in_flight: false,
        last_activity_at: std::time::Instant::now(),
    }
}

#[derive(Debug, Clone, Copy)]
enum Interruption {
    BrokenPipe,
    LookupDeadline,
    BackendDeadline,
}

#[tokio::test]
async fn every_interrupted_command_write_charges_only_accepted_bytes_and_preserves_both_writers() {
    use crate::stream::ConnectionStream;
    let wire = [FIRST, SECOND].concat();
    let (ctx, mut conn, _backend) = connected().await;
    let mut scratch = scratch(PassthroughTransferMode::Buffered);
    let mut total = 0;
    for fault in [
        Interruption::BrokenPipe,
        Interruption::BackendDeadline,
        Interruption::LookupDeadline,
    ] {
        for cut in 0..=wire.len() {
            let (first, rx1, _peer1) = request(FIRST, Duration::from_secs(10)).await;
            let (second, rx2, _peer2) = request(SECOND, Duration::from_secs(10)).await;
            let mut pending = smallvec::smallvec![first, second];
            let mut state = burst(&ctx, &mut scratch);
            let socket_bytes = cut.min(wire.len() - 1);
            let (mut writer, mut reader) = tokio::io::duplex(socket_bytes.max(1));
            // Tokio requires positive capacity. Occupy the only slot to
            // model a socket that blocks before the first command byte.
            if cut == 0 {
                writer.write_all(&[0]).await.unwrap();
            }
            // At the final cut the transport accepts both commands but
            // blocks flushing the last byte to the underlying socket.
            let transport = if cut == wire.len() {
                ConnectionStream::for_test(tokio::io::BufStream::with_capacity(
                    1,
                    wire.len() + 1,
                    writer,
                ))
            } else {
                ConnectionStream::for_test(writer)
            };
            let original = std::mem::replace(conn.stream_mut(), transport);
            tokio::time::pause();
            let limit = Instant::now() + Duration::from_secs(1);
            let deadline = match fault {
                Interruption::LookupDeadline => PipelineWriteDeadline::Lookup(limit),
                _ => PipelineWriteDeadline::BackendRead(limit),
            };
            let send =
                write_coalesced_requests(&mut state, &mut conn, &mut pending, Some(deadline));
            let receive = async move {
                if !matches!(fault, Interruption::BrokenPipe) {
                    tokio::time::sleep_until(limit + Duration::from_millis(10)).await;
                }
                let mut bytes = vec![0; socket_bytes];
                reader.read_exact(&mut bytes).await.unwrap();
                drop(reader);
                bytes
            };
            let (outcome, received) = tokio::join!(send, receive);
            tokio::time::resume();
            *conn.stream_mut() = original;
            assert_eq!(received, wire[..socket_bytes]);
            assert!(pending.is_empty());
            assert!(state.in_flight.is_empty());
            assert_eq!(state.in_flight_counter.current(), 0);
            let expired = matches!(fault, Interruption::LookupDeadline);
            assert_eq!(matches!(outcome, WriteRequestsOutcome::Deadline), expired);
            assert_eq!(matches!(outcome, WriteRequestsOutcome::Failed), !expired);
            for rx in [rx1, rx2] {
                assert_eq!(
                    matches!(retry(rx, 0).await, PipelineInterruption::OtherClient),
                    expired
                );
            }
            total += cut as u64;
            let metrics = ctx.metrics.snapshot(None);
            assert_eq!(metrics.backend_stats[0].total_commands.get(), 0);
            assert_eq!(
                metrics.backend_stats[0].bytes_sent.as_u64(),
                total,
                "{fault:?} cut={cut}"
            );
        }
    }
    conn.fail_client();
}

#[tokio::test]
async fn cancelled_queue_entries_are_skipped_at_each_refill_point() {
    let (ctx, mut conn, mut server) = connected().await;
    let _busy = ctx.queue.enter_busy();
    let mut scratch = scratch(PassthroughTransferMode::Buffered);
    let mut state = burst(&ctx, &mut scratch);
    let deadline = PipelineWriteDeadline::Lookup(Instant::now() + Duration::from_secs(1));
    for directly in [true, false] {
        let (cancelled, rx, _peer) = request(FIRST, Duration::from_secs(5)).await;
        drop(rx);
        if directly {
            assert!(matches!(
                write_queued_request(&mut state, &mut conn, cancelled, deadline).await,
                WriteRequestsOutcome::Sent
            ));
        } else {
            enqueue(&ctx.queue, cancelled);
        }
    }
    let (live, rx, _peer) = request(SECOND, Duration::from_secs(5)).await;
    enqueue(&ctx.queue, live);
    let next = pop_next_live_request(&ctx.queue).unwrap();
    assert!(matches!(
        write_queued_request(&mut state, &mut conn, next, deadline).await,
        WriteRequestsOutcome::Sent
    ));
    read_body(&mut server, "<b@example>").await;
    assert_eq!(ctx.queue.depth(), 0);
    assert_eq!(state.in_flight_counter.current(), 1);
    state.fail_all_in_flight("test backend closed");
    assert!(matches!(
        retry(rx, SECOND.len()).await,
        PipelineInterruption::Backend(_)
    ));
    conn.fail_backend();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn splice_to_buffered_handoff_delivers_only_the_reply_owned_by_each_writer() {
    use crate::session::multiline_framing::framing_pipeline_fixture;
    use crate::stream::PipeOp;
    use rustix::io::Errno;

    #[derive(Debug, Clone, Copy)]
    enum Handoff {
        Empty,
        Packed,
        DrainError,
        Cancelled,
        Shutdown,
    }
    for case in [
        Handoff::Empty,
        Handoff::Packed,
        Handoff::DrainError,
        Handoff::Cancelled,
        Handoff::Shutdown,
    ] {
        let (ctx, conn, mut server) = connected().await;
        let _busy = ctx.queue.enter_busy();
        let (article, first_wire) = framing_pipeline_fixture(0, 16);
        let (head, second_wire) = framing_pipeline_fixture(2, 0);
        let Some(mut pipe) = ctx.buffer_pool.acquire_splice_pipe() else {
            return;
        };
        match case {
            Handoff::Empty => pipe.script(PipeOp::Receive, Ok(first_wire.len())),
            Handoff::DrainError => pipe.script(PipeOp::Drain, Err(Errno::IO)),
            _ => {}
        }
        ctx.buffer_pool.release_splice_pipe(pipe);
        let (first, rx1, mut peer1) = request(&article, Duration::from_secs(5)).await;
        let (second, rx2, mut peer2) = request(&head, Duration::from_secs(5)).await;
        let shutdown = matches!(case, Handoff::Shutdown);
        let cancelled = matches!(case, Handoff::Cancelled);
        if shutdown {
            ctx.queue.shutdown();
            drop(second);
        } else {
            enqueue(&ctx.queue, second);
        }
        let backend = async {
            let commands = if shutdown {
                article.clone()
            } else {
                [article.as_slice(), &head].concat()
            };
            let mut accepted = vec![0; commands.len()];
            server.read_exact(&mut accepted).await.unwrap();
            assert_eq!(accepted, commands);
            let waiting = (!cancelled && !shutdown).then_some(rx2);
            server
                .write_all(&[first_wire.as_slice(), &second_wire].concat())
                .await
                .unwrap();
            waiting
        };
        let mut scratch = scratch(PassthroughTransferMode::SpliceLargeBodies);
        let (result, rx2) = timeout(Duration::from_secs(3), async {
            tokio::join!(
                run_active_burst(&ctx, conn, first, 2, &mut scratch),
                backend
            )
        })
        .await
        .unwrap();
        let failed = matches!(case, Handoff::DrainError);
        assert_eq!(result.is_some(), !failed && !shutdown, "{case:?}");
        if let Some(conn) = result {
            conn.complete_success();
        }
        assert!(
            matches!(rx1.await.unwrap(),PipelineRequestOutcome::Completed {wire_len,..} if wire_len == first_wire.len())
        );
        let first = TestResponseReader::new()
            .read_response(&mut peer1, RequestKind::Article)
            .await
            .unwrap();
        assert_eq!(first.as_bytes(), first_wire);
        if let Some(rx2) = rx2 {
            if failed {
                assert!(matches!(
                    retry(rx2, head.len()).await,
                    PipelineInterruption::Backend("backend splice cursor drain failed")
                ));
            } else {
                assert!(
                    matches!(rx2.await.unwrap(),PipelineRequestOutcome::Completed {wire_len,..} if wire_len == second_wire.len())
                );
                let second = TestResponseReader::new()
                    .read_response(&mut peer2, RequestKind::Head)
                    .await
                    .unwrap();
                assert_eq!(second.as_bytes(), second_wire);
            }
        }
        assert_eq!(peer1.read(&mut [0]).await.unwrap(), 0);
        assert_eq!(peer2.read(&mut [0]).await.unwrap(), 0);
        assert_eq!(ctx.provider.slot_accounting().cooling, 0);
    }
}

#[tokio::test]
async fn refill_timeout_leaves_the_two_earlier_commands_ineligible_for_reuse() {
    let (mut ctx, conn, mut server) = connected().await;
    ctx.queue = Arc::new(BackendQueue::new(1, 3, 8));
    let _busy = ctx.queue.enter_busy();
    socket2::SockRef::from(conn.underlying_tcp_stream())
        .set_send_buffer_size(4096)
        .unwrap();
    socket2::SockRef::from(server.get_ref())
        .set_recv_buffer_size(4096)
        .unwrap();
    let (first, rx1, _peer1) = request(FIRST, Duration::from_secs(1)).await;
    let (second, rx2, _peer2) = request(SECOND, Duration::from_secs(10)).await;
    enqueue(&ctx.queue, second);
    // Deliberately exceed the kernel buffers to hold a refill in progress.
    let (writer, peer) = client().await;
    let (tx, rx3) = oneshot::channel();
    let third = QueuedPipelineRequest::with_deadline(
        RequestContext::from_verb_args(b"BODY", &vec![b'x'; 2 * 1024 * 1024]),
        writer,
        ClientAddress::new(peer.peer_addr().unwrap()),
        tx,
        Instant::now() + Duration::from_secs(10),
    );
    enqueue(&ctx.queue, third);
    let mut scratch = scratch(PassthroughTransferMode::Buffered);
    let backend = async {
        read_body(&mut server, "<a@example>").await;
        read_body(&mut server, "<b@example>").await;
        assert!(!server.fill_buf().await.unwrap().is_empty());
        tokio::time::pause();
        tokio::time::advance(Duration::from_millis(1100)).await;
        tokio::time::resume();
    };
    let (result, ()) = tokio::join!(
        run_active_burst(&ctx, conn, first, 3, &mut scratch),
        backend
    );
    assert!(result.is_none());
    assert_eq!(ctx.provider.status_counts().available, 0);
    assert!(matches!(
        retry(rx1, FIRST.len()).await,
        PipelineInterruption::Backend(_)
    ));
    assert!(matches!(
        retry(rx2, SECOND.len()).await,
        PipelineInterruption::OtherClient
    ));
    assert!(matches!(
        retry(rx3, 0).await,
        PipelineInterruption::OtherClient
    ));
    let metrics = ctx.metrics.snapshot(None);
    assert_eq!(metrics.backend_stats[0].total_commands.get(), 2);
    assert!(metrics.backend_stats[0].bytes_sent.as_u64() > (FIRST.len() + SECOND.len()) as u64);
}

#[tokio::test]
async fn shutdown_checks_for_an_unclaimed_record_inside_tls_before_pooling() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
        .max_connections(1)
        .tls_config(
            crate::tls::TlsConfig::builder()
                .enabled(true)
                .verify_cert(false)
                .build(),
        )
        .build()
        .unwrap();
    let mut ctx = pipeline_test_ctx(provider).0;
    ctx.buffer_pool = BufferPool::new(BufferSize::try_new(512).unwrap(), 4);
    let (req, rx, mut peer) = request(FIRST, Duration::from_secs(5)).await;
    assert!(enqueue(&ctx.queue, req));
    let acceptor = crate::session::multiline_framing::test_tls_acceptor();
    let backend = async {
        let (socket, _) = listener.accept().await.unwrap();
        let mut server = BufReader::new(acceptor.accept(socket).await.unwrap());
        server.write_all(b"200 Ready\r\n").await.unwrap();
        for (kind, reply) in [
            (RequestKind::Mode, b"200 Reader\r\n".as_slice()),
            (RequestKind::Compress, b"500 Unsupported\r\n"),
            (RequestKind::Body, b""),
        ] {
            server.flush().await.unwrap();
            let mut line = String::new();
            server.read_line(&mut line).await.unwrap();
            assert_eq!(RequestContext::parse(line.as_bytes()).unwrap().kind(), kind);
            server.write_all(reply).await.unwrap();
        }
        ctx.queue.shutdown();
        let mut record = b"430 ".to_vec();
        record.resize(510, b'x');
        record.extend_from_slice(b"\r\n403 Unexpected\r\n");
        server.write_all(&record).await.unwrap();
        server.flush().await.unwrap();
        server
    };
    let ((), _server) = tokio::join!(backend_pipeline_worker(ctx.clone()), backend);
    assert!(matches!(
        rx.await.unwrap(),
        PipelineRequestOutcome::ArticleNotFound { .. }
    ));
    assert_eq!(ctx.provider.status_counts().available, 0);
    assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn failure_after_rewriting_a_borrowed_status_never_retries_a_started_reply() {
    let (ctx, owner, mut server) = connected().await;
    let Some(mut pipe) = ctx.buffer_pool.acquire_splice_pipe() else {
        return;
    };
    pipe.script(crate::stream::PipeOp::Discard, Err(rustix::io::Errno::IO));
    ctx.buffer_pool.release_splice_pipe(pipe);
    let mut session = crate::pool::StatefulConnectionSession::new(owner);
    session.park();
    let (first, rx, mut peer) = request(FIRST, Duration::from_secs(5)).await;
    let conn = ctx
        .provider
        .checkout_connection_guard_for_request(&first.lookup.request)
        .await
        .unwrap()
        .activate();
    assert!(conn.is_borrowed_stateful());
    let mut scratch = scratch(PassthroughTransferMode::SpliceLargeBodies);
    let backend = async {
        read_body(&mut server, "<a@example>").await;
        let body = build_test_multiline_response("222 123 <a@example>\r\n", 128);
        server.write_all(&body).await.unwrap();
    };
    let (result, ()) = tokio::join!(
        run_active_burst(&ctx, conn, first, 1, &mut scratch),
        backend
    );
    assert!(result.is_none());
    let PipelineRequestOutcome::TransferError {
        error,
        client_bytes_written,
        ..
    } = rx.await.unwrap()
    else {
        panic!("a started response must not be retried")
    };
    assert!(error.is_local_pipe_error());
    let rewritten = b"222 0 <a@example>\r\n";
    let mut delivered = vec![0; rewritten.len()];
    peer.read_exact(&mut delivered).await.unwrap();
    assert_eq!(&delivered, rewritten);
    assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
    assert_eq!(client_bytes_written.as_u64(), delivered.len() as u64);
    assert_eq!(ctx.provider.slot_accounting().cooling, 0);
    assert_eq!(ctx.provider.status_counts().available, 0);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_miss_leaves_the_following_head_for_its_own_client_or_drains_it() {
    use crate::session::multiline_framing::framing_pipeline_fixture;
    for cancelled in [false, true] {
        let (ctx, conn, mut server) = connected().await;
        let _busy = ctx.queue.enter_busy();
        let (head, response) = framing_pipeline_fixture(2, 32);
        let (front, rx1, mut peer1) = request(FIRST, Duration::from_secs(5)).await;
        let (next, rx2, mut peer2) = request(&head, Duration::from_secs(5)).await;
        enqueue(&ctx.queue, next);
        let mut scratch = scratch(PassthroughTransferMode::SpliceLargeBodies);
        let backend = async {
            let commands = [FIRST, &head].concat();
            let mut accepted = vec![0; commands.len()];
            server.read_exact(&mut accepted).await.unwrap();
            assert_eq!(accepted, commands);
            let waiting = (!cancelled).then_some(rx2);
            server
                .write_all(&[b"430 Missing\r\n".as_slice(), &response].concat())
                .await
                .unwrap();
            waiting
        };
        let (result, waiting) = tokio::join!(
            run_active_burst(&ctx, conn, front, 2, &mut scratch),
            backend
        );
        result.expect("both replies consumed").complete_success();
        assert!(matches!(
            rx1.await.unwrap(),
            PipelineRequestOutcome::ArticleNotFound { .. }
        ));
        assert_eq!(peer1.read(&mut [0]).await.unwrap(), 0);
        if let Some(rx) = waiting {
            assert!(matches!(
                rx.await.unwrap(),
                PipelineRequestOutcome::Completed { .. }
            ));
            let received = TestResponseReader::new()
                .read_response(&mut peer2, RequestKind::Head)
                .await
                .unwrap();
            assert_eq!(received.as_bytes(), response);
        }
        assert_eq!(peer2.read(&mut [0]).await.unwrap(), 0);
        assert_eq!(ctx.provider.status_counts().available, 1);
    }
}

#[tokio::test]
async fn elapsed_refill_grace_leaves_new_work_queued_while_delivering_the_front() {
    let (ctx, mut conn, mut server) = connected().await;
    let _busy = ctx.queue.enter_busy();
    let mut scratch = scratch(PassthroughTransferMode::Buffered);
    let mut state = burst(&ctx, &mut scratch);
    let (first, rx1, mut peer) = request(FIRST, Duration::from_secs(5)).await;
    let (second, mut rx2, _other) = request(SECOND, Duration::from_secs(5)).await;
    assert!(matches!(
        write_initial_requests(&mut state, &mut conn, first).await,
        WriteRequestsOutcome::Sent
    ));
    read_body(&mut server, "<a@example>").await;
    let mut front = state.in_flight.pop_front().unwrap();
    assert!(front.queued.claim_writer());
    enqueue(&ctx.queue, second);
    assert!(ctx.queue.can_busy_worker_pipeline(1));
    state.refill_until = Instant::now();
    let response = build_test_multiline_response("222 0 <a@example>\r\n", 16);
    server.write_all(&response).await.unwrap();
    let conn = complete_buffered_in_flight_response(&mut state, conn, front)
        .await
        .unwrap();
    assert_eq!(state.in_flight_counter.current(), 0);
    assert_eq!(ctx.queue.depth(), 1);
    assert!(matches!(
        rx2.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    assert!(matches!(
        rx1.await.unwrap(),
        PipelineRequestOutcome::Completed { .. }
    ));
    let received = TestResponseReader::new()
        .read_response(&mut peer, RequestKind::Body)
        .await
        .unwrap();
    assert_eq!(received.as_bytes(), response);
    assert_eq!(
        ctx.metrics.snapshot(None).backend_stats[0]
            .bytes_sent
            .as_u64(),
        FIRST.len() as u64
    );
    conn.complete_success();
    ctx.queue.drain_on_shutdown();
}

#[tokio::test]
async fn readiness_preserves_a_second_status_already_decrypted_by_tls() {
    let (mut conn, mut server) = crate::session::multiline_framing::tls_connection_pair().await;
    let (ctx, _) = pipeline_test_ctx(conn.provider().clone());
    let mut scratch = scratch(PassthroughTransferMode::Buffered);
    let mut state = burst(&ctx, &mut scratch);
    let first = b"430 Missing\r\n";
    let second = b"403 Refused\r\n";
    server
        .write_all(&[first.as_slice(), second].concat())
        .await
        .unwrap();
    server.flush().await.unwrap();
    let mut read = vec![0; first.len()];
    conn.stream_mut().read_exact(&mut read).await.unwrap();
    assert_eq!(&read, first);
    assert!(conn.has_tls_buffered_plaintext());
    let mut deadline = StatusLineDeadline::default_backend_read();
    let mut window = PipelineWindow::queued(conn, &ctx.buffer_pool);
    let req = RequestContext::parse(b"STAT <b@example>\r\n").unwrap();
    let exchange = timeout(Duration::from_secs(1), async {
        assert!(
            wait_for_pipeline_input(
                &mut state,
                &mut deadline,
                PipelineWaitTarget::Buffered(&mut window),
            )
            .await
            .is_ok()
        );
        window
            .classify(&req, &ctx.buffer_pool, ctx.backend_id, deadline)
            .await
            .ok()
            .expect("classification of buffered TLS status should succeed")
    })
    .await
    .expect("waiting for another TCP packet stranded a decrypted status");
    assert_eq!(exchange.single_line_bytes(), Some(second.as_slice()));
    let (mut conn, observed) = exchange
        .receive(async |receiving| receiving.observe().await)
        .await;
    observed.unwrap();
    assert!(!conn.has_tls_buffered_plaintext());
    // The earlier transport read bypassed the response exchange. Retire cleanly.
    conn.fail_client();
}
