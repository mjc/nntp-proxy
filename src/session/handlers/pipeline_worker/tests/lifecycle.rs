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
        #[cfg(target_os = "linux")]
        splice_cursor: None,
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
async fn every_partial_command_write_charges_only_accepted_bytes_and_preserves_both_writers() {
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
        for cut in 1..wire.len() {
            let (first, rx1, _peer1) = request(FIRST, Duration::from_secs(10)).await;
            let (second, rx2, _peer2) = request(SECOND, Duration::from_secs(10)).await;
            let mut pending = smallvec::smallvec![first, second];
            let mut state = burst(&ctx, &mut scratch);
            // A bounded socket accepts exactly this prefix before blocking.
            let (writer, mut reader) = tokio::io::duplex(cut);
            let original = std::mem::replace(conn.stream_mut(), ConnectionStream::for_test(writer));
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
                let mut bytes = vec![0; cut];
                reader.read_exact(&mut bytes).await.unwrap();
                drop(reader);
                bytes
            };
            let (outcome, accepted) = tokio::join!(send, receive);
            tokio::time::resume();
            *conn.stream_mut() = original;
            assert_eq!(accepted, wire[..cut]);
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
