//! Clients may leave `"`, `<`, `>` and `#` as they are in the query of a URL, as in the
//! documentation of CometBFT: `/tx_search?query="tx.height>5"`. Go takes that, but the
//! HTTP library here does not. So this escapes them before the library sees them.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll, ready};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::OwnedSemaphorePermit;

/// How much of a header line is of interest.
const LINE: usize = 100;

/// What comes next in the stream. When in doubt it is `Rest`, so that this never changes
/// what the library takes for the body of a request.
#[derive(Debug)]
enum Place {
    /// The first line of a request.
    Request { in_query: bool },
    /// A line of the header, and the length of the body, if one is given.
    Header { line: Vec<u8>, length: Option<u64> },
    /// So many bytes of a body.
    Body(u64),
    /// Nothing more to escape.
    Rest,
}

const START: Place = Place::Request { in_query: false };

impl Place {
    /// Goes on after this byte. Whether it must be escaped.
    fn next(&mut self, byte: u8) -> bool {
        match self {
            Self::Request { in_query } => match byte {
                b'?' => *in_query = true,
                b'"' | b'<' | b'>' | b'#' => return *in_query,
                b'\n' => {
                    *self = Self::Header {
                        line: vec![],
                        length: None,
                    };
                }
                _ => {}
            },
            Self::Header { line, length } => {
                if byte != b'\n' {
                    if line.len() < LINE {
                        line.push(byte);
                    }
                    return false;
                }
                let text = String::from_utf8_lossy(line).to_ascii_lowercase();
                let (name, value) = text.split_once(':').unwrap_or((&text, ""));
                match name.trim() {
                    "" => {
                        *self = match length {
                            Some(length @ 1..) => Self::Body(*length),
                            _ => START,
                        };
                        return false;
                    }
                    "content-length" => match value.trim().parse() {
                        Ok(n) if length.is_none() => *length = Some(n),
                        _ => *self = Self::Rest,
                    },
                    "transfer-encoding" | "upgrade" => *self = Self::Rest,
                    _ => {}
                }
                if let Self::Header { line, .. } = self {
                    line.clear();
                }
            }
            Self::Body(length) => {
                *length -= 1;
                if *length == 0 {
                    *self = START;
                }
            }
            Self::Rest => {}
        }
        false
    }

    fn escape(&mut self, bytes: &[u8]) -> Vec<u8> {
        if matches!(self, Self::Rest) {
            return bytes.to_vec();
        }
        let mut out = Vec::with_capacity(bytes.len());
        for byte in bytes {
            if self.next(*byte) {
                out.extend(format!("%{byte:02X}").bytes());
            } else {
                out.push(*byte);
            }
        }
        out
    }
}

/// A connection of which the requests are read like this.
#[derive(Debug)]
pub(crate) struct Lenient<S> {
    stream: S,
    place: Place,
    ready: Vec<u8>,
    taken: usize,
    /// Lets another client in when the connection is closed. A WebSocket outlives what
    /// serves HTTP.
    _permit: OwnedSemaphorePermit,
}

impl<S> Lenient<S> {
    pub(crate) fn new(stream: S, permit: OwnedSemaphorePermit) -> Self {
        Self {
            stream,
            place: START,
            ready: vec![],
            taken: 0,
            _permit: permit,
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Lenient<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.taken == self.ready.len() {
            let mut bytes = [0; 8192];
            let mut bytes = ReadBuf::new(&mut bytes);
            ready!(Pin::new(&mut self.stream).poll_read(cx, &mut bytes))?;
            self.ready = self.place.escape(bytes.filled());
            self.taken = 0;
        }
        let rest = &self.ready[self.taken..];
        let count = rest.len().min(buf.remaining());
        buf.put_slice(&rest[..count]);
        self.taken += count;
        Poll::Ready(Ok(()))
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Lenient<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::{Place, START};

    fn escape(text: &str) -> String {
        // The same if it comes in small pieces.
        let mut place = START;
        let all = String::from_utf8(place.escape(text.as_bytes())).unwrap_or_default();
        let mut place = START;
        let pieces: Vec<u8> = (text.as_bytes().chunks(3))
            .flat_map(|piece| Place::escape(&mut place, piece))
            .collect();
        assert_eq!(all.as_bytes(), pieces);
        all
    }

    #[test]
    fn only_escapes_queries() {
        let get = "GET /a?q=\"x>5\" HTTP/1.1\r\nHost: \"n\"\r\n\r\n";
        let good = "GET /a?q=%22x%3E5%22 HTTP/1.1\r\nHost: \"n\"\r\n\r\n";
        assert_eq!(escape(&get.repeat(2)), good.repeat(2));
        // A body that looks like a request.
        let post = format!(
            "POST /?a=<b HTTP/1.1\r\nCONTENT-length: {}\r\n\r\n{get}",
            get.len()
        );
        let good_post = post.replacen('<', "%3C", 1);
        assert_eq!(
            escape(&format!("{post}{get}")),
            format!("{good_post}{good}")
        );
        for header in [
            "Transfer-Encoding: chunked",
            "Upgrade: websocket",
            "Content-Length: x",
            "Content-Length: 5\r\nContent-Length: 5",
        ] {
            let text = format!("POST / HTTP/1.1\r\n{header}\r\n\r\n{get}");
            assert_eq!(escape(&text), text);
        }
    }
}
