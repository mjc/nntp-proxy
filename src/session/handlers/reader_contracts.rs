//! Compile as a production handler so test-only transport helpers stay inaccessible.
#![allow(dead_code)]

use crate::pool::ConnectionGuard;
use crate::protocol::single_line::CommandReader;
use crate::session::ClientWriter;
#[cfg(response_contract = "reader_access")]
use crate::session::multiline_framing::{PipelineWindow, StatefulPacket, StatefulReader};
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
fn buffered(reader: StatefulReader<TcpStream>, packet: StatefulPacket, window: PipelineWindow) {
    let _ = reader.0; //~ E0616
    let _ = packet.0; //~ E0616
    let _ = window.0; //~ E0616
    readable(reader); //~ E0277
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
fn splice(mut pipe: crate::session::multiline_framing::StatefulSplice, output: ClientWriter) {
    let _ = output.splice_target().0; //~linux E0616
    let _ = pipe.pipe; //~linux E0616
    let _ = pipe.splice_to_tcp(output.splice_target(), 1); //~linux E0599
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
