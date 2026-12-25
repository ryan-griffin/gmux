//! Nonblocking frontend transports. Engines and output accounting stay with the owner.
use super::network::Connection;
use gmux_protocol::compression::{Decoder, Encoder};
use std::{
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, RawFd},
        unix::net::UnixStream,
    },
    sync::Arc,
};

const READ_CHUNK: usize = 16 * 1024;
/// Reuse ordinary update buffers without retaining a large viewport's capacity.
const IDLE_WIRE: usize = 16 * 1024;

pub(super) enum Socket {
    Local(UnixStream),
    Remote(Box<Remote>),
}

/// A TCP stream compressed in both directions for its whole lifetime.
pub(super) struct Remote {
    connection: Arc<Connection>,
    encoder: Encoder,
    /// Compressed output of at most one accepted write.
    wire: Vec<u8>,
    sent: usize,
    decoder: Decoder,
    /// Compressed input that has not been decoded.
    received: Vec<u8>,
    decoded: usize,
    /// The decoder filled its last buffer and may hold more output.
    more: bool,
    /// The socket was read since the last yield. Compressed input can decode to
    /// nothing, so callers cannot bound this work by counting decoded bytes.
    yield_next: bool,
}
impl Remote {
    /// `prefix` holds compressed bytes that arrived with the attach request.
    pub(super) fn new(connection: Arc<Connection>, prefix: Vec<u8>) -> Self {
        Self {
            connection,
            encoder: Encoder::default(),
            wire: Vec::new(),
            sent: 0,
            decoder: Decoder::default(),
            received: prefix,
            decoded: 0,
            more: false,
            yield_next: false,
        }
    }

    fn send(&mut self) -> io::Result<()> {
        while self.sent < self.wire.len() {
            match (&self.connection.socket).write(&self.wire[self.sent..]) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(count) => self.sent += count,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        self.sent = 0;
        self.wire.clear();
        self.wire.shrink_to(IDLE_WIRE);
        Ok(())
    }

    fn write(&mut self, bytes: &[u8], pixels: &[io::IoSlice<'_>]) -> io::Result<usize> {
        // Backpressure applies before compression, which cannot be undone.
        self.send()?;
        let mut count = bytes.len();
        self.encoder.write(bytes, &mut self.wire)?;
        for part in pixels {
            self.encoder.write_pixels(part, &mut self.wire)?;
            count += part.len();
        }
        self.encoder.flush(&mut self.wire)?;
        match self.send() {
            Err(error) if error.kind() != io::ErrorKind::WouldBlock => Err(error),
            _ => Ok(count),
        }
    }

    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        loop {
            if self.buffered() {
                let (consumed, produced) =
                    self.decoder.read(&self.received[self.decoded..], bytes)?;
                self.decoded += consumed;
                self.more = produced == bytes.len();
                if produced != 0 {
                    return Ok(produced);
                }
                if consumed != 0 {
                    continue;
                }
            }
            // Readiness reports any remaining input again on the next visit.
            self.decoded = 0;
            if std::mem::take(&mut self.yield_next) {
                // Idle connections need no input buffer.
                self.received = Vec::new();
                return Err(io::ErrorKind::WouldBlock.into());
            }
            self.received.resize(READ_CHUNK, 0);
            let result = (&self.connection.socket).read(&mut self.received);
            self.received.truncate(*result.as_ref().unwrap_or(&0));
            if self.received.is_empty() {
                self.received = Vec::new();
                return result;
            }
            self.yield_next = true;
        }
    }

    fn buffered(&self) -> bool {
        self.more || self.decoded < self.received.len()
    }
}
impl From<UnixStream> for Socket {
    fn from(socket: UnixStream) -> Self {
        Self::Local(socket)
    }
}
impl Socket {
    pub(super) fn cancelled(&self) -> bool {
        matches!(self, Self::Remote(remote) if remote.connection.cancelled())
    }
    /// Accepted output that the kernel has not taken yet.
    pub(super) fn output_pending(&self) -> bool {
        matches!(self, Self::Remote(remote) if !remote.wire.is_empty())
    }
    /// Received input that socket readiness cannot report.
    pub(super) fn input_pending(&self) -> bool {
        matches!(self, Self::Remote(remote) if remote.buffered())
    }
}
impl AsRawFd for Socket {
    fn as_raw_fd(&self) -> RawFd {
        match self {
            Self::Local(socket) => socket.as_raw_fd(),
            Self::Remote(remote) => remote.connection.socket.as_raw_fd(),
        }
    }
}
impl Read for Socket {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Local(socket) => socket.read(bytes),
            Self::Remote(remote) => remote.read(bytes),
        }
    }
}
impl Write for Socket {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        match self {
            Self::Local(socket) => socket.write(bytes),
            Self::Remote(remote) => remote.write(bytes, &[]),
        }
    }
    /// Only image chunks are vectored: a record prefix, then pixels.
    fn write_vectored(&mut self, bytes: &[io::IoSlice<'_>]) -> io::Result<usize> {
        match self {
            Self::Local(socket) => socket.write_vectored(bytes),
            Self::Remote(remote) => match bytes {
                [prefix, pixels @ ..] => remote.write(prefix, pixels),
                [] => Ok(0),
            },
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Local(_) => Ok(()),
            Self::Remote(remote) => remote.send(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_that_decodes_to_nothing_yields_to_other_work() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut peer = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (socket, _) = listener.accept().unwrap();
        let mut remote = Remote::new(Connection::for_test(socket), Vec::new());
        // Empty stored blocks, then a command.
        let mut wire = [0, 0, 0, 0xff, 0xff].repeat(4 * READ_CHUNK / 5);
        let mut encoder = Encoder::default();
        encoder.write(b"ping", &mut wire).unwrap();
        encoder.flush(&mut wire).unwrap();
        peer.write_all(&wire).unwrap();
        // Every visit would block on the open socket if it read more than once.
        let mut bytes = [0; 64];
        let mut visits = 0;
        let count = loop {
            match remote.read(&mut bytes) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => visits += 1,
                result => break result.unwrap(),
            }
        };
        assert!(visits >= 4, "{visits}");
        assert_eq!(&bytes[..count], b"ping");
    }
}
