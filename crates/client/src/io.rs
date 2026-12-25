//! Runtime sockets and bounded framing, shared by Unix and TCP clients.
use crate::ipc::Stream;
use gmux_protocol::compression::{Decoder, Encoder};
use std::{
    pin::Pin,
    task::{Context, Poll, ready},
};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf,
};
use tokio_util::either::Either;

pub(crate) enum Socket {
    Unix(tokio::net::UnixStream),
    Tcp(tokio::net::TcpStream),
}
type Reader<'a> = Either<tokio::net::unix::ReadHalf<'a>, tokio::net::tcp::ReadHalf<'a>>;
type Writer<'a> = Either<tokio::net::unix::WriteHalf<'a>, tokio::net::tcp::WriteHalf<'a>>;
type SessionReader<'a> =
    tokio::io::Chain<std::io::Cursor<Vec<u8>>, Either<Reader<'a>, Decompressed<Reader<'a>>>>;
type SessionWriter<'a> = Either<Writer<'a>, Compressed<Writer<'a>>>;

/// Input read past the execution state while attaching.
#[derive(Default)]
pub(crate) struct Buffered {
    decoded: Vec<u8>,
    inflater: Inflater,
    /// Decode credit for the state, held until the session starts.
    _credit: Option<tokio::sync::OwnedSemaphorePermit>,
}

/// Decoding state for a remote daemon's output, kept for its whole connection.
#[derive(Default)]
struct Inflater {
    decoder: Decoder,
    input: Box<[u8]>,
    start: usize,
    end: usize,
    /// The decoder filled its last buffer and may hold more output.
    more: bool,
}

pub(crate) struct Decompressed<R> {
    reader: R,
    inflater: Inflater,
}
impl<R: AsyncRead + Unpin> AsyncRead for Decompressed<R> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        output: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let Self { reader, inflater } = self.get_mut();
        let this = inflater;
        if output.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        loop {
            if this.more || this.start < this.end {
                let room = output.initialize_unfilled();
                let (consumed, produced) =
                    this.decoder.read(&this.input[this.start..this.end], room)?;
                this.more = produced == room.len();
                this.start += consumed;
                if produced != 0 {
                    output.advance(produced);
                    return Poll::Ready(Ok(()));
                }
                if consumed != 0 {
                    continue;
                }
            }
            if this.input.is_empty() {
                this.input = vec![0; 8 * 1024].into();
            }
            let mut input = ReadBuf::new(&mut this.input);
            ready!(Pin::new(&mut *reader).poll_read(cx, &mut input))?;
            this.start = 0;
            this.end = input.filled().len();
            if this.end == 0 {
                return Poll::Ready(Ok(()));
            }
        }
    }
}

/// Compresses commands to a remote daemon. Each flush delivers prior writes.
pub(crate) struct Compressed<W> {
    writer: W,
    encoder: Encoder,
    output: Vec<u8>,
    sent: usize,
    dirty: bool,
}
impl<W> Compressed<W> {
    /// Bound compressed bytes retained while a paste waits for the socket.
    const HIGH_WATER: usize = 16 * 1024;

    pub fn new(writer: W) -> Self {
        Self {
            writer,
            encoder: Encoder::default(),
            output: Vec::new(),
            sent: 0,
            dirty: false,
        }
    }
}
impl<W: AsyncWrite + Unpin> Compressed<W> {
    fn poll_send(&mut self, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        while self.sent < self.output.len() {
            let count =
                ready!(Pin::new(&mut self.writer).poll_write(cx, &self.output[self.sent..]))?;
            if count == 0 {
                return Poll::Ready(Err(std::io::ErrorKind::WriteZero.into()));
            }
            self.sent += count;
        }
        self.sent = 0;
        self.output.clear();
        self.output.shrink_to(Self::HIGH_WATER);
        Poll::Ready(Ok(()))
    }
}
impl<W: AsyncWrite + Unpin> AsyncWrite for Compressed<W> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        if this.output.len() >= Self::HIGH_WATER {
            ready!(this.poll_send(cx))?;
        }
        let bytes = &bytes[..bytes.len().min(4 * Self::HIGH_WATER)];
        this.encoder.write(bytes, &mut this.output)?;
        this.dirty |= !bytes.is_empty();
        Poll::Ready(Ok(bytes.len()))
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        if std::mem::take(&mut this.dirty) {
            this.encoder.flush(&mut this.output)?;
        }
        ready!(this.poll_send(cx))?;
        Pin::new(&mut this.writer).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        ready!(self.as_mut().poll_flush(cx))?;
        Pin::new(&mut self.get_mut().writer).poll_shutdown(cx)
    }
}

impl Socket {
    /// Split an attached session. TCP carries compressed data after the attach request.
    pub fn split_session(&mut self, buffered: Buffered) -> (SessionReader<'_>, SessionWriter<'_>) {
        let compressed = matches!(self, Self::Tcp(_));
        let (reader, writer) = self.split();
        let (reader, writer) = if compressed {
            let inflater = buffered.inflater;
            (
                Either::Right(Decompressed { reader, inflater }),
                Either::Right(Compressed::new(writer)),
            )
        } else {
            (Either::Left(reader), Either::Left(writer))
        };
        (std::io::Cursor::new(buffered.decoded).chain(reader), writer)
    }

    /// Take the execution state that leads a compressed session's output.
    pub async fn read_state(
        &mut self,
    ) -> anyhow::Result<(gmux_protocol::control::CommandReply, Buffered)> {
        use gmux_protocol::transport::{Packet, RECORD_PREFIX_BYTES, Record, RecordKind};
        let mut reader = tokio::io::BufReader::new(Decompressed {
            reader: self.split().0,
            inflater: Inflater::default(),
        });
        let mut prefix = [0; RECORD_PREFIX_BYTES];
        reader.read_exact(&mut prefix).await?;
        let record = Record::decode(prefix)?;
        anyhow::ensure!(
            record.kind() == RecordKind::Execution,
            "The daemon did not report its state"
        );
        let credit = crate::incoming::reserve_process(record.decode_bytes()).await;
        let (packet, credit) = crate::remote::read_header(&mut reader, record, credit).await?;
        record.validate_packet(&packet)?;
        let Packet::Execution(state) = packet else {
            unreachable!("The record kind selects the packet")
        };
        Ok((
            state,
            Buffered {
                decoded: reader.buffer().to_vec(),
                inflater: reader.into_inner().inflater,
                _credit: Some(credit),
            },
        ))
    }
    pub fn split(&mut self) -> (Reader<'_>, Writer<'_>) {
        match self {
            Self::Unix(socket) => {
                let (read, write) = socket.split();
                (Either::Left(read), Either::Left(write))
            }
            Self::Tcp(socket) => {
                let (read, write) = socket.split();
                (Either::Right(read), Either::Right(write))
            }
        }
    }
    pub fn shutdown(&self) {
        use std::os::fd::AsRawFd;
        // Both variants own a live socket for the duration of this call.
        unsafe {
            libc::shutdown(self.as_raw_fd(), libc::SHUT_RDWR);
        }
    }
    pub fn from_std(stream: Stream) -> std::io::Result<Self> {
        Ok(match stream {
            Stream::Unix(s) => {
                s.set_nonblocking(true)?;
                Self::Unix(tokio::net::UnixStream::from_std(s)?)
            }
            Stream::Tcp(s) => {
                s.set_nonblocking(true)?;
                Self::Tcp(tokio::net::TcpStream::from_std(s)?)
            }
        })
    }
    pub fn into_std(self) -> std::io::Result<Stream> {
        let stream = match self {
            Self::Unix(s) => Stream::Unix(s.into_std()?),
            Self::Tcp(s) => Stream::Tcp(s.into_std()?),
        };
        match &stream {
            Stream::Unix(s) => s.set_nonblocking(false)?,
            Stream::Tcp(s) => s.set_nonblocking(false)?,
        };
        Ok(stream)
    }
}
impl std::os::fd::AsRawFd for Socket {
    fn as_raw_fd(&self) -> std::os::fd::RawFd {
        match self {
            Self::Unix(s) => s.as_raw_fd(),
            Self::Tcp(s) => s.as_raw_fd(),
        }
    }
}
pub(crate) async fn read_json_bytes(
    reader: &mut (impl AsyncBufRead + Unpin),
    limit: usize,
) -> anyhow::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader
        .take(limit as u64 + 1)
        .read_until(b'\n', &mut bytes)
        .await?;
    anyhow::ensure!(bytes.len() <= limit, "Invalid or oversized network message");
    if bytes.last() != Some(&b'\n') {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "Connection closed before completing the message",
        )
        .into());
    }
    Ok(bytes)
}
#[cfg(test)]
pub(crate) async fn read_json(
    reader: &mut (impl AsyncBufRead + Unpin),
    limit: usize,
) -> anyhow::Result<serde_json::Value> {
    Ok(gmux_protocol::json::parse(
        &read_json_bytes(reader, limit).await?,
    )?)
}
pub(crate) async fn write_json(
    writer: &mut (impl AsyncWrite + Unpin),
    value: &impl serde::Serialize,
) -> anyhow::Result<()> {
    let mut bytes = serde_json::to_vec(value)?;
    bytes.push(b'\n');
    writer.write_all(&bytes).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gmux_protocol::transport::{Packet, PaneUpdate, RECORD_PREFIX_BYTES};

    #[test]
    fn an_unexpected_first_record_is_rejected_before_its_contents_arrive() {
        let mut record = Vec::new();
        Packet::Pane(PaneUpdate {
            header: Default::default(),
            cells: vec![],
        })
        .encode_into(&mut record)
        .unwrap();
        let error = crate::runtime::block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let client = tokio::net::TcpStream::connect(listener.local_addr()?).await?;
            let (mut daemon, _) = listener.accept().await?;
            let mut wire = Vec::new();
            let mut encoder = Encoder::default();
            encoder.write(&record[..RECORD_PREFIX_BYTES], &mut wire)?;
            encoder.flush(&mut wire)?;
            daemon.write_all(&wire).await?;
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            crate::runtime::deadline(deadline, Socket::Tcp(client).read_state()).await
        })
        .err()
        .unwrap();
        assert_eq!(error.to_string(), "The daemon did not report its state");
    }
}
