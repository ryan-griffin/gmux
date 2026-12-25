//! Ordered stream backpressure bounded by retained bytes as well as packet count.
use gmux_protocol::transport::Packet;
use std::sync::{Arc, OnceLock, mpsc};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};

pub const MAX_BYTES: usize = 64 * 1024 * 1024;
const SMALL_BYTES: usize = 64 * 1024;
const SMALL_PROCESS_BYTES: usize = 8 * 1024 * 1024;
const BULK_PROCESS_BYTES: usize = gmux_protocol::transport::MAX_DECODE_BYTES;
const IMAGE_PROCESS_BYTES: usize = gmux_protocol::transport::MAX_IMAGE_DECODE_BYTES;
#[cfg(test)]
pub const PROCESS_BYTES: usize = SMALL_PROCESS_BYTES + BULK_PROCESS_BYTES + IMAGE_PROCESS_BYTES;

fn process_budget() -> Arc<Semaphore> {
    static BUDGET: OnceLock<Arc<Semaphore>> = OnceLock::new();
    BUDGET
        .get_or_init(|| Arc::new(Semaphore::new(BULK_PROCESS_BYTES)))
        .clone()
}

fn small_process_budget() -> Arc<Semaphore> {
    static BUDGET: OnceLock<Arc<Semaphore>> = OnceLock::new();
    BUDGET
        .get_or_init(|| Arc::new(Semaphore::new(SMALL_PROCESS_BYTES)))
        .clone()
}

/// Reserve decode credit for a record read before its stream has a queue.
pub async fn reserve_process(bytes: usize) -> OwnedSemaphorePermit {
    let pool = if bytes <= SMALL_BYTES {
        small_process_budget()
    } else {
        process_budget()
    };
    let permit = pool.acquire_many_owned(bytes as u32).await;
    permit.expect("Process budgets stay open")
}

struct Budget {
    limit: usize,
    ready: Arc<tokio::sync::Semaphore>,
    images: watch::Sender<ImageProgress>,
}

#[derive(Clone, Copy, Default)]
pub(super) struct ImageProgress {
    pub ready: u64,
    pub received: u64,
}

struct Message {
    item: Result<Packet, String>,
    reservation: Reservation,
}
pub struct Reservation {
    _permit: OwnedSemaphorePermit,
    _shared: OwnedSemaphorePermit,
    _images: Option<OwnedSemaphorePermit>,
}
fn packet_size(packet: &Packet) -> usize {
    packet.memory_size() + std::mem::size_of::<Message>() - std::mem::size_of::<Packet>()
}
#[derive(Clone)]
pub struct Sender {
    sender: tokio::sync::mpsc::Sender<Message>,
    budget: Arc<Budget>,
    decode_limit: usize,
    shared: Arc<Semaphore>,
    small: Arc<Semaphore>,
    images: Arc<Semaphore>,
}
pub struct Receiver {
    receiver: std::cell::RefCell<Option<tokio::sync::mpsc::Receiver<Message>>>,
    budget: Arc<Budget>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum SendError {
    TooLarge,
    Closed,
}
impl std::fmt::Display for SendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::TooLarge => "Incoming packet exceeds memory budget",
            Self::Closed => "Incoming stream is closed",
        })
    }
}
impl std::error::Error for SendError {}

pub fn channel(bytes: usize, packets: usize) -> (Sender, Receiver) {
    static IMAGES: OnceLock<Arc<Semaphore>> = OnceLock::new();
    let (mut sender, receiver) = channel_with_pools(
        bytes,
        packets,
        process_budget(),
        small_process_budget(),
        IMAGES
            .get_or_init(|| Arc::new(Semaphore::new(IMAGE_PROCESS_BYTES)))
            .clone(),
    );
    sender.decode_limit = gmux_protocol::transport::MAX_DECODE_BYTES;
    (sender, receiver)
}

#[cfg(test)]
pub(super) fn channel_with_budget(
    bytes: usize,
    packets: usize,
    shared: Arc<Semaphore>,
) -> (Sender, Receiver) {
    channel_with_pools(bytes, packets, shared.clone(), shared.clone(), shared)
}

pub(super) fn channel_with_pools(
    bytes: usize,
    packets: usize,
    shared: Arc<Semaphore>,
    small: Arc<Semaphore>,
    images: Arc<Semaphore>,
) -> (Sender, Receiver) {
    let (sender, receiver) = tokio::sync::mpsc::channel(packets);
    let budget = Arc::new(Budget {
        limit: bytes,
        ready: Arc::new(tokio::sync::Semaphore::new(bytes)),
        images: watch::Sender::new(ImageProgress::default()),
    });
    (
        Sender {
            sender,
            budget: budget.clone(),
            decode_limit: bytes,
            small,
            shared,
            images,
        },
        Receiver {
            receiver: std::cell::RefCell::new(Some(receiver)),
            budget,
        },
    )
}
impl Sender {
    pub(super) fn finish_image_chunk(&self, through: u64) {
        self.budget
            .images
            .send_modify(|progress| progress.received = through);
    }

    pub(super) fn accept_image_offer(&self, id: u64) {
        self.budget
            .images
            .send_modify(|progress| progress.ready = progress.ready.max(id));
    }

    pub(super) fn image_progress(&self) -> watch::Receiver<ImageProgress> {
        self.budget.images.subscribe()
    }

    #[cfg(test)]
    pub fn send(&self, item: Result<Packet, String>) -> Result<(), SendError> {
        crate::runtime::block_on(self.send_async(item))
    }
    pub async fn reserve_decode(&self, bytes: usize) -> Result<OwnedSemaphorePermit, SendError> {
        if bytes > self.decode_limit {
            return Err(SendError::TooLarge);
        }
        self.acquire_shared(bytes).await
    }
    pub(super) async fn reserve_images(
        &self,
        bytes: usize,
    ) -> Result<OwnedSemaphorePermit, SendError> {
        self.acquire(&self.images, bytes).await
    }
    async fn acquire_shared(&self, bytes: usize) -> Result<OwnedSemaphorePermit, SendError> {
        self.acquire(
            if bytes <= SMALL_BYTES {
                &self.small
            } else {
                &self.shared
            },
            bytes,
        )
        .await
    }
    async fn acquire(
        &self,
        pool: &Arc<Semaphore>,
        bytes: usize,
    ) -> Result<OwnedSemaphorePermit, SendError> {
        tokio::select! {
            biased;
            _ = self.sender.closed() => Err(SendError::Closed),
            permit = pool.clone().acquire_many_owned(bytes as u32) => {
                permit.map_err(|_| SendError::Closed)
            }
        }
    }
    pub async fn send_async(&self, item: Result<Packet, String>) -> Result<(), SendError> {
        self.send_reserved(item, None).await
    }
    pub async fn send_reserved(
        &self,
        item: Result<Packet, String>,
        shared: Option<OwnedSemaphorePermit>,
    ) -> Result<(), SendError> {
        let bytes = match &item {
            Ok(packet) => packet_size(packet),
            Err(error) => std::mem::size_of::<Message>() + error.capacity(),
        };
        self.send_sized(item, shared, None, bytes).await
    }
    pub(super) async fn send_decoded(
        &self,
        packet: Packet,
        shared: OwnedSemaphorePermit,
        images: Option<OwnedSemaphorePermit>,
        retained: usize,
    ) -> Result<(), SendError> {
        let bytes = retained + size_of::<Message>() - size_of::<Packet>();
        self.send_sized(Ok(packet), Some(shared), images, bytes)
            .await
    }
    async fn send_sized(
        &self,
        item: Result<Packet, String>,
        shared: Option<OwnedSemaphorePermit>,
        images: Option<OwnedSemaphorePermit>,
        bytes: usize,
    ) -> Result<(), SendError> {
        if bytes > self.budget.limit {
            return Err(SendError::TooLarge);
        }
        let mut shared = match shared {
            Some(permit) => permit,
            None => self.acquire_shared(bytes).await?,
        };
        if shared.num_permits() < bytes {
            return Err(SendError::TooLarge);
        }
        let excess = shared.num_permits() - bytes;
        drop(shared.split(excess));
        let permit = self
            .budget
            .ready
            .clone()
            .acquire_many_owned(bytes as u32)
            .await
            .map_err(|_| SendError::Closed)?;
        self.sender
            .send(Message {
                item,
                reservation: Reservation {
                    _permit: permit,
                    _shared: shared,
                    _images: images,
                },
            })
            .await
            .map_err(|_| SendError::Closed)
    }
}
impl Receiver {
    pub fn close(&mut self) {
        self.receiver.get_mut().take();
        self.budget.ready.close();
    }

    pub fn pending(&self) -> bool {
        let receiver = self.receiver.borrow();
        receiver
            .as_ref()
            .is_none_or(|queue| !queue.is_empty() || queue.is_closed())
    }

    #[cfg(test)]
    pub fn retained_bytes(&self) -> usize {
        self.budget.limit - self.budget.ready.available_permits()
    }
    #[cfg(test)]
    pub fn try_recv(&self) -> Result<Result<Packet, String>, mpsc::TryRecvError> {
        self.try_recv_reserved().map(|(item, _reservation)| item)
    }
    pub fn try_recv_reserved(
        &self,
    ) -> Result<(Result<Packet, String>, Reservation), mpsc::TryRecvError> {
        // Keep the reservation until the UI finishes applying the packet.
        self.receiver
            .borrow_mut()
            .as_mut()
            .ok_or(mpsc::TryRecvError::Disconnected)?
            .try_recv()
            .map(|message| (message.item, message.reservation))
            .map_err(|error| match error {
                tokio::sync::mpsc::error::TryRecvError::Empty => mpsc::TryRecvError::Empty,
                tokio::sync::mpsc::error::TryRecvError::Disconnected => {
                    mpsc::TryRecvError::Disconnected
                }
            })
    }
}
impl Drop for Receiver {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn byte_backpressure_preserves_order_and_releases_reservations() {
        let size = std::mem::size_of::<Message>() + 1024;
        let (sender, receiver) = channel(size * 2, 8);
        sender.send(Err("a".repeat(1024))).unwrap();
        sender.send(Err("b".repeat(1024))).unwrap();
        let (started, ready) = mpsc::channel();
        let (finished, done) = mpsc::channel();
        let worker = crate::runtime::spawn(async move {
            started.send(()).unwrap();
            sender.send_async(Err("c".repeat(1024))).await.unwrap();
            finished.send(()).unwrap();
        });
        ready.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(done.recv_timeout(Duration::from_millis(30)).is_err());
        // A full byte budget must yield the shared executor to unrelated work.
        let (progress, progressed) = mpsc::channel();
        crate::runtime::spawn(async move {
            progress.send(()).unwrap();
        });
        progressed.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(receiver.budget.ready.available_permits(), 0);
        assert!(matches!(receiver.try_recv(), Ok(Err(text)) if text.starts_with('a')));
        done.recv_timeout(Duration::from_secs(2)).unwrap();
        crate::runtime::block_on(worker).unwrap();
        assert!(matches!(receiver.try_recv(), Ok(Err(text)) if text.starts_with('b')));
        assert!(matches!(receiver.try_recv(), Ok(Err(text)) if text.starts_with('c')));
        assert_eq!(receiver.budget.ready.available_permits(), size * 2);
    }

    #[test]
    fn dropping_the_receiver_unblocks_a_waiting_reader() {
        let size = std::mem::size_of::<Message>() + 1024;
        let (sender, receiver) = channel(size, 8);
        sender.send(Err("a".repeat(1024))).unwrap();
        let worker =
            crate::runtime::spawn(async move { sender.send_async(Err("b".repeat(1024))).await });
        drop(receiver);
        assert!(crate::runtime::block_on(worker).unwrap().is_err());
    }
}

#[cfg(test)]
mod memory_tests;
#[cfg(test)]
mod packet_tests;

#[cfg(test)]
mod shared_tests {
    use super::*;
    use std::{
        future::Future,
        pin::pin,
        task::{Context, Poll, Waker},
    };

    #[test]
    fn aggregate_admission_is_fifo_and_transfer_remains_charged() {
        let size = size_of::<Message>() + 100;
        let shared = Arc::new(Semaphore::new(size * 2));
        let (a, ar) = channel_with_budget(size * 2, 8, shared.clone());
        let (b, br) = channel_with_budget(size * 2, 8, shared.clone());
        let (c, cr) = channel_with_budget(size * 2, 8, shared.clone());
        a.send(Err("a".repeat(100))).unwrap();
        b.send(Err("b".repeat(100))).unwrap();
        let mut first = pin!(c.send_async(Err("c".repeat(100))));
        let mut second = pin!(b.send_async(Err("d".repeat(100))));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(first.as_mut().poll(&mut cx).is_pending());
        assert!(second.as_mut().poll(&mut cx).is_pending());
        let (_, transfer) = ar.try_recv_reserved().unwrap();
        assert_eq!(shared.available_permits(), 0);
        assert!(first.as_mut().poll(&mut cx).is_pending());
        drop(transfer);
        // Polling the later waiter first cannot steal admission.
        assert!(second.as_mut().poll(&mut cx).is_pending());
        assert_eq!(first.as_mut().poll(&mut cx), Poll::Ready(Ok(())));
        assert!(matches!(br.try_recv(), Ok(Err(s)) if s.starts_with('b')));
        assert_eq!(second.as_mut().poll(&mut cx), Poll::Ready(Ok(())));
        assert!(matches!(br.try_recv(), Ok(Err(s)) if s.starts_with('d')));
        assert!(matches!(cr.try_recv(), Ok(Err(s)) if s.starts_with('c')));
        assert_eq!(shared.available_permits(), size * 2);
    }

    #[test]
    fn decode_credit_shrinks_without_double_charging_and_packet_slot_cancellation_releases_it() {
        let size = size_of::<Message>() + 100;
        let shared = Arc::new(Semaphore::new(size * 8));
        let (sender, receiver) = channel_with_budget(size * 4, 1, shared.clone());
        let decode = crate::runtime::block_on(sender.reserve_decode(size * 4)).unwrap();
        assert_eq!(shared.available_permits(), size * 4);
        crate::runtime::block_on(sender.send_reserved(Err("x".repeat(100)), Some(decode))).unwrap();
        assert_eq!(shared.available_permits(), size * 7);
        {
            let mut pending = pin!(sender.send_async(Err("y".repeat(100))));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(pending.as_mut().poll(&mut cx).is_pending());
            assert_eq!(shared.available_permits(), size * 6);
            assert_eq!(receiver.retained_bytes(), size * 2);
        }
        assert_eq!(shared.available_permits(), size * 7);
        assert_eq!(receiver.retained_bytes(), size);
        drop(receiver);
        assert_eq!(shared.available_permits(), size * 8);
    }

    #[test]
    fn cancellation_and_closure_release_shared_and_local_waits() {
        let size = size_of::<Message>() + 100;
        let shared = Arc::new(Semaphore::new(size * 2));
        let (a, ar) = channel_with_budget(size, 1, shared.clone());
        let (b, br) = channel_with_budget(size, 1, shared.clone());
        a.send(Err("a".repeat(100))).unwrap();
        let mut cx = Context::from_waker(Waker::noop());
        {
            // Holds shared bytes while waiting for the stream-local limit.
            let mut pending = pin!(a.send_async(Err("b".repeat(100))));
            assert!(pending.as_mut().poll(&mut cx).is_pending());
            assert_eq!(shared.available_permits(), 0);
        }
        assert_eq!(shared.available_permits(), size);
        let decode = crate::runtime::block_on(b.reserve_decode(size)).unwrap();
        assert_eq!(shared.available_permits(), 0);
        let mut waiting = pin!(b.reserve_decode(size));
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        drop(br);
        assert!(matches!(
            waiting.as_mut().poll(&mut cx),
            Poll::Ready(Err(SendError::Closed))
        ));
        drop(decode);
        drop(ar);
        assert_eq!(shared.available_permits(), size * 2);
    }
}
