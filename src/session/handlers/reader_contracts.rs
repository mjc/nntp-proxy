//! Compile as a production handler so test-only transport helpers stay inaccessible.
#![allow(dead_code)]

use crate::pool::ConnectionGuard;
use crate::protocol::single_line::CommandReader;
use crate::session::ClientWriter;
#[cfg(any(
    response_contract = "reader_access",
    response_contract = "pipeline_window_guard_move"
))]
use crate::session::multiline_framing::PipelineWindow;
#[cfg(response_contract = "reader_access")]
use crate::session::multiline_framing::{StatefulPacket, StatefulReader};
use tokio::io::{AsyncRead as Input, AsyncWrite};
use tokio::net::TcpStream;

fn write_only(_: impl AsyncWrite + Unpin) {}
fn readable(_: impl Input) {}
fn socket(_: impl AsRef<TcpStream>) {}

async fn client(mut commands: CommandReader<TcpStream>, mut output: ClientWriter) {
    let _ = commands.read_command().await;
    write_only(output.get_mut());
    #[cfg(response_contract = "reader_access")]
    {
        readable(&mut commands); //~ E0277
        let _ = commands.reader; //~ E0616
        let _ = commands.line; //~ E0616
        readable(output.get_mut()); //~ E0277
        let _: &TcpStream = AsRef::as_ref(output.get_mut()); //~ E0277
        let _ = output.get_mut().0; //~ E0616
        socket(output.into_inner()); //~ E0277
    }
}

fn backend(mut guard: ConnectionGuard) {
    write_only(guard.writer());
    #[cfg(response_contract = "reader_access")]
    {
        readable(&mut guard); //~ E0277
        macro_rules! input {
            ($source:expr) => {
                readable($source)
            };
        }
        input!(guard.writer()); //~ E0277
        let _ = guard.get_mut(); //~ E0624
        let _ = guard.get(); //~ E0624
        let _ = guard.stream_mut(); //~ E0599
        guard.mark_response_complete(); //~ E0599
        let _ = crate::session::multiline_framing::FramerAccess(()); //~ E0603
    }
}

#[cfg(response_contract = "reader_access")]
fn buffered(
    reader: StatefulReader<TcpStream>,
    packet: StatefulPacket,
    window: PipelineWindow,
    mut state: crate::session::SessionLoopState,
    mut sink: Vec<u8>,
) {
    let _ = reader.0; //~ E0616
    let _ = packet.0; //~ E0616
    let _ = window.conn; //~ E0616
    let _ = window.buffer; //~ E0616
    readable(reader); //~ E0277
    let _ = packet.ordered(&mut state); //~ E0599
    let _ = state.client_writes_for_backend_read(b"220 0 <forged>\r\n"); //~ E0599
    let _ = crate::session::multiline_framing::OrderedClientWrite::Local(b""); //~ E0603
    let _ = packet.deliver(&mut state, &mut sink); //~ E0277
}

#[cfg(response_contract = "reader_access")]
fn forged_client_outputs(mut stream: TcpStream, owned_stream: TcpStream) {
    let (_, borrowed_write) = stream.split();
    let (_, owned_write) = owned_stream.into_split();
    let _ = crate::session::shared_client_writer::ClientOutput::borrowed(borrowed_write); //~ E0624
    let _ = crate::session::ClientWriter::new(owned_write); //~ E0624
}

fn split(session: &mut crate::pool::StatefulConnectionSession) {
    use crate::session::multiline_framing::{BurstTransport, split_backend};
    match split_backend(session) {
        BurstTransport::Plain(_, mut writer) => {
            write_only(&mut writer);
            #[cfg(response_contract = "reader_access")]
            {
                readable(&mut writer); //~ E0277
                socket(writer); //~ E0277
            }
        }
        BurstTransport::Buffered(_, mut writer) => {
            write_only(&mut writer);
            #[cfg(response_contract = "reader_access")]
            readable(writer); //~ E0277
        }
    }
}

#[cfg(all(target_os = "linux", response_contract = "reader_access"))]
fn splice(
    mut pipe: crate::session::multiline_framing::StatefulSplice,
    mut packet: StatefulPacket,
    mut state: crate::session::SessionLoopState,
    mut sink: Vec<u8>,
    output: ClientWriter,
    spliced: crate::session::multiline_framing::SplicedConnection,
    mut other_guard: ConnectionGuard,
    pool: &crate::pool::BufferPool,
) {
    let _ = output.splice_target().0; //~linux E0616
    let _ = pipe.pipe; //~linux E0616
    let _ = pipe.scan_buf; //~linux E0616
    let _ = pipe.splice_to_tcp(output.splice_target(), 1); //~linux E0599
    let _ = pipe.tee(&mut packet); //~linux E0061
    let _ = pipe.drain(); //~linux E0624
    let _ = pipe.drain_and_deliver(&mut state, &mut sink); //~linux E0277
    let _ = crate::session::multiline_framing::SplicedBackendCursor::new; //~linux E0603
    let _ = spliced.conn; //~linux E0616
    let _ = spliced.cursor; //~linux E0616
    let _ = spliced.drain_into_pending(&mut other_guard, pool); //~linux E0599
}

#[cfg(response_contract = "reader_access")]
fn pipeline_window_ownership(
    mut guard_a: ConnectionGuard,
    guard_b: ConnectionGuard,
    window: PipelineWindow,
    request: &crate::protocol::RequestContext,
    pool: &crate::pool::BufferPool,
    backend_id: crate::types::BackendId,
    deadline: crate::session::multiline_framing::StatusLineDeadline,
) {
    let _ = PipelineWindow::queued(&mut guard_a, pool); //~ E0308
    let _ = window.classify(guard_b, request, pool, backend_id, deadline); //~ E0061
}

#[cfg(response_contract = "pipeline_window_guard_move")]
fn pipeline_window_guard_cannot_be_reused_after_move(
    guard_a: ConnectionGuard,
    pool: &crate::pool::BufferPool,
) {
    let _window = PipelineWindow::queued(guard_a, pool);
    let _ = guard_a.pending_bytes_len();
}

#[cfg(response_contract = "reader_access")]
fn salvage_and_setup(guard: ConnectionGuard) {
    let _ = crate::pool::salvage_with_health_check(guard); //~ E0308
    let _ = crate::pool::deadpool_connection::TcpManager::new; //~ E0603
}

#[cfg(response_contract = "reader_access")]
fn accepted(client: crate::session::ClientSocket) {
    let _ = client.0; //~ E0616
    socket(&client); //~ E0277
    readable(client); //~ E0277
}

#[cfg(response_contract = "reader_access")]
fn diagnostics(exchange: crate::session::multiline_framing::BackendResponseExchange<'_>) {
    let _ = exchange.response; //~ E0616
    let _ = exchange.into_invalid_response(); //~ E0599
}
