//! NNTP line boundaries. Complete lines borrow the input. Only a split
//! line needs scratch space. An oversized line needs only a byte count.

use super::{MAX_COMMAND_LINE_OCTETS as LIMIT, RequestLine, StatusCode};
use tokio::io::{AsyncBufRead, AsyncBufReadExt};

const _: () = assert!(LIMIT == crate::constants::buffer::COMMAND);

#[derive(Debug)]
pub(crate) struct SingleLineFramer {
    prefix: [u8; LIMIT],
    len: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Command<T> {
    Ready(T),
    Invalid { wire_len: usize },
    Oversized { wire_len: usize },
    Eof,
}

#[derive(Clone, Copy)]
pub(crate) enum Line<'a> {
    Complete(&'a [u8]),
    Oversized(usize),
}

impl Line<'_> {
    pub(crate) fn command<T>(self, accept: impl FnOnce(RequestLine<'_>) -> T) -> Command<T> {
        match self {
            Self::Oversized(wire_len) => Command::Oversized { wire_len },
            Self::Complete(bytes) => {
                let parsed = RequestLine::parse_wire(bytes);
                if parsed.verb().is_empty() {
                    Command::Invalid {
                        wire_len: bytes.len(),
                    }
                } else {
                    Command::Ready(accept(parsed))
                }
            }
        }
    }
}

#[inline]
fn end(bytes: &[u8]) -> Option<usize> {
    memchr::memchr(b'\n', bytes).map(|i| i + 1)
}

impl Default for SingleLineFramer {
    fn default() -> Self {
        Self {
            prefix: [0; LIMIT],
            len: 0,
        }
    }
}

impl SingleLineFramer {
    pub(crate) fn has_pending_input(&self) -> bool {
        self.len != 0
    }

    pub(crate) fn has_line(bytes: &[u8]) -> bool {
        end(bytes).is_some()
    }

    /// Leave an incomplete command untouched when a batch would block.
    fn buffered(bytes: &[u8]) -> Option<(usize, Line<'_>)> {
        let n = end(bytes)?;
        Some((
            n,
            if n > LIMIT {
                Line::Oversized(n)
            } else {
                Line::Complete(&bytes[..n])
            },
        ))
    }

    /// Return exactly the input consumed on this call, including when a
    /// previous read started the line. A length above LIMIT is drain-only.
    pub(crate) fn feed<'a>(&'a mut self, bytes: &'a [u8]) -> (usize, Option<Line<'a>>) {
        let complete = Self::buffered(bytes);
        if self.len == 0
            && let Some((n, line)) = complete
        {
            return (n, Some(line));
        }
        let n = complete.as_ref().map_or(bytes.len(), |(n, _)| *n);
        let start = self.len;
        self.len = start.saturating_add(n);
        if self.len <= LIMIT {
            self.prefix[start..self.len].copy_from_slice(&bytes[..n]);
        }
        let line = complete.map(|_| {
            let len = std::mem::take(&mut self.len);
            if len > LIMIT {
                Line::Oversized(len)
            } else {
                Line::Complete(&self.prefix[..len])
            }
        });
        (n, line)
    }

    pub(crate) async fn read_command<T>(
        &mut self,
        reader: &mut (impl AsyncBufRead + Unpin),
        mut accept: impl FnMut(RequestLine<'_>) -> T,
    ) -> std::io::Result<Command<T>> {
        let command = read_client(reader, |bytes| {
            let (n, line) = self.feed(bytes);
            (n, line.map(|line| line.command(&mut accept)))
        })
        .await?;
        Ok(command.unwrap_or_else(|| {
            let wire_len = std::mem::take(&mut self.len);
            if wire_len > LIMIT {
                Command::Oversized { wire_len }
            } else {
                Command::Eof
            }
        }))
    }

    /// Batching can only consume complete lines. A partial one belongs to
    /// the next blocking read, even if this batch changes routing mode.
    pub(crate) fn try_command<T, R: tokio::io::AsyncRead + Unpin>(
        reader: &mut tokio::io::BufReader<R>,
        accept: impl FnOnce(RequestLine<'_>) -> T,
    ) -> std::io::Result<Option<Command<T>>> {
        Self::refill(reader)?;
        let Some((n, line)) = Self::buffered(reader.buffer()) else {
            return Ok(None);
        };
        let command = line.command(accept);
        reader.consume(n);
        Ok(Some(command))
    }

    pub(crate) fn refill<R: tokio::io::AsyncRead + Unpin>(
        reader: &mut tokio::io::BufReader<R>,
    ) -> std::io::Result<bool> {
        use futures::FutureExt;
        if !reader.buffer().is_empty() {
            return Ok(false);
        }
        Ok(reader
            .fill_buf()
            .now_or_never()
            .transpose()?
            .is_some_and(|bytes| !bytes.is_empty()))
    }
}

/// The callback commits the consumed prefix before any further await. This
/// also allows a parked stateful client to queue input without parsing it.
async fn read_client<T>(
    reader: &mut (impl AsyncBufRead + Unpin),
    mut consume: impl FnMut(&[u8]) -> (usize, Option<T>),
) -> std::io::Result<Option<T>> {
    loop {
        let bytes = reader.fill_buf().await?;
        if bytes.is_empty() {
            return Ok(None);
        }
        let (n, result) = consume(bytes);
        reader.consume(n);
        if result.is_some() {
            return Ok(result);
        }
    }
}

pub(crate) async fn wait_for_disconnect(
    reader: &mut (impl AsyncBufRead + Unpin),
    queued: &mut std::io::Cursor<Vec<u8>>,
) -> std::io::Result<()> {
    use crate::constants::buffer::READER_CAPACITY;
    let consumed = queued.position() as usize;
    queued.get_mut().drain(..consumed);
    queued.set_position(0);
    let queued = queued.get_mut();
    if queued.len() < READER_CAPACITY
        && read_client(reader, |bytes| {
            let n = bytes.len().min(READER_CAPACITY - queued.len());
            queued.extend_from_slice(&bytes[..n]);
            (n, (queued.len() == READER_CAPACITY).then_some(()))
        })
        .await?
        .is_none()
    {
        return Ok(());
    }
    std::future::pending().await
}

pub(crate) fn line_content(line: &[u8]) -> Option<&[u8]> {
    match line {
        [content @ .., b'\r', b'\n'] if line.len() <= LIMIT => Some(content),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StatusLineScan {
    Complete(usize),
    Invalid,
    Incomplete,
}

pub(crate) fn valid_status_line(line: &[u8]) -> bool {
    line_content(line).is_some_and(|content| memchr::memchr2(b'\r', 0, content).is_none())
}

pub(crate) fn scan_status_line(bytes: &[u8]) -> StatusLineScan {
    scan_status_line_from(bytes, 0)
}

/// The caller has already scanned the retained prefix for a line ending.
pub(crate) fn scan_status_line_from(bytes: &[u8], scanned: usize) -> StatusLineScan {
    match end(&bytes[scanned..bytes.len().min(LIMIT)]).map(|n| scanned + n) {
        Some(n) if valid_status_line(&bytes[..n]) => StatusLineScan::Complete(n),
        Some(_) => StatusLineScan::Invalid,
        None if bytes.len() >= LIMIT => StatusLineScan::Invalid,
        None => StatusLineScan::Incomplete,
    }
}

pub(crate) fn status_line_len(bytes: &[u8]) -> Option<usize> {
    match scan_status_line(bytes) {
        StatusLineScan::Complete(end) => Some(end),
        StatusLineScan::Invalid | StatusLineScan::Incomplete => None,
    }
}

pub(crate) fn parse_tracked_status(line: Line<'_>) -> Option<(StatusCode, &[u8])> {
    let Line::Complete(bytes) = line else {
        return None;
    };
    if !valid_status_line(bytes) {
        return None;
    }
    Some((StatusCode::parse(bytes)?, bytes))
}

/// Failure while reading a complete single-line backend reply into caller-owned
/// scratch storage.
#[derive(Debug)]
pub(crate) enum SingleLineReplyReadError {
    /// The scratch buffer filled before the framer accepted a complete reply.
    Full { bytes_read: usize },
    /// The underlying connection returned an I/O error.
    Io(std::io::Error),
    /// The backend closed before a complete reply was accepted.
    Closed,
    /// The bytes read so far cannot be a valid reply for the request.
    Invalid { bytes_read: usize },
}

/// Setup and health probes expect one isolated reply. Only search newly
/// arrived bytes and never swallow the beginning of a second reply.
pub(crate) async fn read_single_line_reply(
    conn: &mut (impl tokio::io::AsyncRead + Unpin),
    request: &super::RequestContext,
    scratch: &mut [u8],
) -> Result<String, SingleLineReplyReadError> {
    use SingleLineReplyReadError::{Closed, Full, Invalid, Io};
    use tokio::io::AsyncReadExt;
    let mut total = 0;
    while total < scratch.len() {
        let n = conn.read(&mut scratch[total..]).await.map_err(Io)?;
        if n == 0 {
            return Err(Closed);
        }
        let scanned = total;
        total += n;
        let line = &scratch[..total];
        match scan_status_line_from(line, scanned) {
            StatusLineScan::Incomplete => continue,
            StatusLineScan::Complete(end)
                if end == total
                    && StatusCode::parse(line)
                        .is_some_and(|status| !request.has_response_body(status)) =>
            {
                return Ok(String::from_utf8_lossy(line).into_owned());
            }
            _ => {}
        }
        return Err(Invalid { bytes_read: total });
    }
    Err(Full { bytes_read: total })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_line_at_every_split_preserves_the_following_command() {
        for size in [2, 3, LIMIT - 1, LIMIT, LIMIT + 1, 2 * LIMIT] {
            let mut wire = vec![b'x'; size - 2];
            wire.extend_from_slice(b"\r\nDATE\r\n");
            for split in 0..size {
                let mut framer = SingleLineFramer::default();
                let (n, partial) = framer.feed(&wire[..split]);
                assert_eq!(n, split);
                assert!(partial.is_none());
                let (n, ready) = framer.feed(&wire[split..]);
                assert_eq!(split + n, size);
                match ready.unwrap() {
                    Line::Complete(line) => {
                        assert!(size <= LIMIT);
                        assert_eq!(line, &wire[..size]);
                    }
                    Line::Oversized(len) => {
                        assert!(size > LIMIT);
                        assert_eq!(len, size);
                    }
                }
                assert!(!framer.has_pending_input());
                let (_, next) = framer.feed(&wire[split + n..]);
                assert!(matches!(next, Some(Line::Complete(b"DATE\r\n"))));
            }
        }
    }

    #[test]
    fn retained_status_prefixes_at_every_length_and_split() {
        for size in 5..=LIMIT + 1 {
            let mut wire = b"223 ".to_vec();
            wire.resize(size - 2, b'x');
            wire.extend_from_slice(b"\r\n430 next\r\n");
            let expected = if size <= LIMIT {
                StatusLineScan::Complete(size)
            } else {
                StatusLineScan::Invalid
            };
            for split in 0..size {
                let first = scan_status_line(&wire[..split]);
                if split == LIMIT {
                    assert_eq!(first, StatusLineScan::Invalid);
                } else {
                    assert_eq!(first, StatusLineScan::Incomplete);
                    assert_eq!(scan_status_line_from(&wire, split), expected);
                }
            }
        }
    }
}
