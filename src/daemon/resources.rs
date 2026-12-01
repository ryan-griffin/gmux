//! Daemon-owned retained storage. No waits or PTY backpressure on exhaustion.
use super::*;
use gmux_protocol::graphics::Image;
use std::{
    cell::RefCell,
    collections::VecDeque,
    io::{self, IoSlice},
    rc::{Rc, Weak},
    sync::Arc,
};

pub(super) const MAX_OUTPUT: usize = 128 * 1024 * 1024;
pub(super) const MAX_SCREEN_CACHES: usize = 32 * 1024 * 1024;
pub(super) const MAX_FRONTENDS: usize = 64;
const MAX_STREAM_OUTPUT: usize = 64 * 1024 * 1024;
const IDLE_OUTPUT: usize = 256 * 1024;

#[derive(Clone)]
pub(super) struct OutputBudget(Rc<RefCell<OutputPool>>);
struct OutputPool {
    limit: usize,
    streams: Vec<Weak<RefCell<OutputStorage>>>,
    images: Rc<RefCell<ImagePool>>,
}

#[derive(Default)]
struct ImagePool {
    bytes: usize,
    retained: HashMap<*const Image, Weak<RetainedImage>>,
}

struct RetainedImage {
    image: Arc<Image>,
    pool: Rc<RefCell<ImagePool>>,
}

impl RetainedImage {
    fn capacity(&self) -> usize {
        self.image.pixels.capacity()
            + size_of::<Image>()
            + size_of::<Self>()
            + 4 * size_of::<usize>()
    }
}

impl Drop for RetainedImage {
    fn drop(&mut self) {
        let mut pool = self.pool.borrow_mut();
        pool.retained.remove(&Arc::as_ptr(&self.image));
        pool.bytes -= self.capacity();
        if pool.retained.is_empty() && pool.retained.capacity() > 1024 {
            pool.retained = HashMap::new();
        }
    }
}
impl Default for OutputBudget {
    fn default() -> Self {
        Self::new(MAX_OUTPUT)
    }
}
impl OutputBudget {
    fn new(limit: usize) -> Self {
        Self(Rc::new(RefCell::new(OutputPool {
            limit,
            streams: Vec::new(),
            images: Default::default(),
        })))
    }
    fn register(&self) -> Output {
        let storage = Rc::new(RefCell::new(OutputStorage::default()));
        let mut pool = self.0.borrow_mut();
        pool.streams.retain(|stream| stream.strong_count() != 0);
        pool.streams.push(Rc::downgrade(&storage));
        Output {
            storage,
            budget: self.clone(),
        }
    }
    fn enforce(&self) {
        let pool = self.0.borrow();
        loop {
            let mut total = pool.images.borrow().bytes;
            let mut victim = None;
            let mut largest = (0, 0);
            for stream in pool.streams.iter().filter_map(Weak::upgrade) {
                let storage = stream.borrow();
                total += storage.capacity();
                // Prefer the largest unsent backlog. Capacity breaks ties,
                // including idle reusable buffers. Local/remote and focus do
                // not affect eligibility for slow-consumer disconnection.
                let rank = (storage.pending(), storage.capacity());
                if rank > largest {
                    largest = rank;
                    victim = Some(stream.clone());
                }
            }
            if total <= pool.limit {
                return;
            }
            // Reclaim idle capacity before disconnecting a consumer.
            for stream in pool.streams.iter().filter_map(Weak::upgrade) {
                let mut storage = stream.borrow_mut();
                if storage.pending() == 0 {
                    total -= storage.bytes.capacity()
                        + storage.record_ends.capacity() * size_of::<u64>();
                    storage.bytes = Vec::new();
                    storage.record_ends = VecDeque::new();
                }
            }
            if total <= pool.limit {
                return;
            }
            let victim = victim.expect("Over-budget output has an allocation");
            victim.borrow_mut().close();
        }
    }
    pub(super) fn capacity(&self) -> usize {
        let pool = self.0.borrow();
        let images = pool.images.borrow().bytes;
        images
            + pool
                .streams
                .iter()
                .filter_map(Weak::upgrade)
                .map(|stream| stream.borrow().capacity())
                .sum::<usize>()
    }
    fn retain_images(&self, images: Vec<Arc<Image>>) -> VecDeque<Rc<RetainedImage>> {
        let pool = self.0.borrow().images.clone();
        let mut budget = pool.borrow_mut();
        images
            .into_iter()
            .map(|image| {
                let key = Arc::as_ptr(&image);
                if let Some(retained) = budget.retained.get(&key).and_then(Weak::upgrade) {
                    return retained;
                }
                let retained = Rc::new(RetainedImage {
                    image,
                    pool: pool.clone(),
                });
                budget.bytes += retained.capacity();
                budget.retained.insert(key, Rc::downgrade(&retained));
                retained
            })
            .collect()
    }
}

struct ImageOutput {
    pane: u64,
    id: u64,
    deadline: Instant,
    regular_before: u64,
    offer: Vec<u8>,
    offer_offset: usize,
    ready: bool,
    start: Vec<u8>,
    start_offset: usize,
    discard: Vec<u8>,
    discard_offset: usize,
    cancelled: bool,
    descriptors: Vec<Arc<Image>>,
    images: VecDeque<Rc<RetainedImage>>,
    offset: usize,
    pending: usize,
    chunk: Option<ChunkOutput>,
}

struct ChunkOutput {
    prefix: [u8; transport::RECORD_PREFIX_BYTES],
    prefix_offset: usize,
    remaining: usize,
}

impl ImageOutput {
    fn partial_record(&self) -> bool {
        self.discard_offset != 0 || self.partial_asset_record()
    }

    fn partial_asset_record(&self) -> bool {
        self.offer_offset != 0
            || self.start_offset != 0
            || self
                .chunk
                .as_ref()
                .is_some_and(|chunk| chunk.prefix_offset != 0)
    }

    fn write(&mut self, socket: &mut impl Write, limit: usize) -> io::Result<usize> {
        let record = if !self.offer.is_empty() {
            Some((&mut self.offer, &mut self.offer_offset))
        } else if !self.start.is_empty() {
            Some((&mut self.start, &mut self.start_offset))
        } else {
            None
        };
        if let Some((bytes, offset)) = record {
            let end = bytes.len().min(*offset + limit);
            let written = socket.write(&bytes[*offset..end])?;
            *offset += written;
            if *offset == bytes.len() {
                *bytes = Vec::new();
                *offset = 0;
            }
            return Ok(written);
        }

        let chunk = self.chunk.get_or_insert_with(|| {
            let remaining = self.pending.min(transport::IMAGE_CHUNK_BYTES);
            ChunkOutput {
                prefix: transport::image_chunk_prefix(remaining).expect("bounded image chunk"),
                prefix_offset: 0,
                remaining,
            }
        });
        let prefix = &chunk.prefix[chunk.prefix_offset..];
        let prefix_bytes = prefix.len().min(limit);
        let mut slices = [IoSlice::new(&[]); 64];
        slices[0] = IoSlice::new(&prefix[..prefix_bytes]);
        let mut used = 1;
        let mut available = chunk.remaining.min(limit - prefix_bytes);
        let mut offset = self.offset;
        for image in &self.images {
            if available == 0 || used == slices.len() {
                break;
            }
            let pixels = &image.image.pixels[offset..];
            let len = available.min(pixels.len());
            slices[used] = IoSlice::new(&pixels[..len]);
            used += 1;
            available -= len;
            offset = 0;
        }
        let written = socket.write_vectored(&slices[..used])?;
        let header = written.min(prefix_bytes);
        chunk.prefix_offset += header;
        let pixels = written - header;
        chunk.remaining -= pixels;
        self.offset += pixels;
        self.pending -= pixels;
        while let Some(image) = self.images.front()
            && self.offset >= image.image.pixels.len()
        {
            self.offset -= image.image.pixels.len();
            self.images.pop_front();
        }
        if chunk.remaining == 0 {
            self.chunk = None;
        }
        Ok(written)
    }
}

enum Writable {
    Regular,
    Image,
}

#[derive(Default)]
pub(super) struct OutputStorage {
    pub(super) bytes: Vec<u8>,
    pub(super) offset: usize,
    // Absolute end offsets on the regular record queue, including sent bytes.
    record_ends: VecDeque<u64>,
    regular_written: u64,
    regular_partial: bool,
    regular_is_heartbeat: bool,
    graphics: Option<ImageOutput>,
    next_image_id: u64,
    last_cancelled_image: u64,
    image_bytes_due: usize,
    chunks_written: u64,
    chunks_received: u64,
    input_closed: bool,
    closed: bool,
    blocked: bool,
}
impl OutputStorage {
    fn pending(&self) -> usize {
        self.pending_records() + self.graphics.iter().map(|g| g.pending).sum::<usize>()
    }
    fn pending_records(&self) -> usize {
        self.bytes.len() - self.offset
            + self
                .graphics
                .iter()
                .map(|g| {
                    g.offer.len() - g.offer_offset + g.start.len() - g.start_offset
                        + g.discard.len()
                        - g.discard_offset
                })
                .sum::<usize>()
    }
    fn capacity(&self) -> usize {
        self.bytes.capacity()
            + self.record_ends.capacity() * size_of::<u64>()
            + self
                .graphics
                .iter()
                .map(|graphics| {
                    graphics.offer.capacity()
                        + graphics.start.capacity()
                        + graphics.discard.capacity()
                        + graphics.descriptors.capacity()
                            * (size_of::<Arc<Image>>()
                                + size_of::<Image>()
                                + 2 * size_of::<usize>())
                        + graphics.images.capacity() * size_of::<Rc<RetainedImage>>()
                })
                .sum::<usize>()
    }
    fn close(&mut self) {
        self.closed = true;
        self.bytes = Vec::new();
        self.offset = 0;
        self.record_ends = VecDeque::new();
        self.graphics = None;
        self.blocked = false;
    }
    fn compact(&mut self, additional: usize) {
        // Amortize partial-write compaction, but reclaim consumed space before
        // a known append would grow the buffer past the stream ceiling.
        if self.offset > 0
            && (self.offset >= self.bytes.len() / 2
                || self.bytes.len().saturating_add(additional) >= MAX_STREAM_OUTPUT)
        {
            self.bytes.drain(..self.offset);
            self.offset = 0;
        }
    }
    fn mark_record(&mut self) {
        self.record_ends
            .push_back(self.regular_written + (self.bytes.len() - self.offset) as u64);
    }

    fn image_credit(&self) -> bool {
        self.input_closed || self.chunks_written - self.chunks_received < transport::IMAGE_WINDOW
    }

    fn discard_unaccepted_images(&mut self) {
        if self.input_closed
            && self
                .graphics
                .as_ref()
                .is_some_and(|image| !image.ready && image.offer_offset == 0 && !image.cancelled)
        {
            self.graphics = None;
        }
    }

    fn writable(&self) -> Option<Writable> {
        let regular = !self.record_ends.is_empty();
        let Some(image) = self
            .graphics
            .as_ref()
            .filter(|image| image.pending != 0 || image.cancelled)
        else {
            return regular.then_some(Writable::Regular);
        };
        if image.partial_record() {
            return Some(Writable::Image);
        }
        // Send earlier regular records before announcing the viewport.
        if self.regular_partial {
            return regular.then_some(Writable::Regular);
        }
        if image.cancelled {
            return Some(Writable::Image);
        }
        if self.regular_written < image.regular_before {
            return regular.then_some(Writable::Regular);
        }
        if !image.offer.is_empty() {
            return Some(Writable::Image);
        }
        if !image.ready && !self.input_closed {
            return regular.then_some(Writable::Regular);
        }
        if !image.start.is_empty() {
            return Some(Writable::Image);
        }
        let image_writable = self.image_credit();
        // Give complete regular records a turn between chunks. Larger records
        // yield to a corresponding number of image bytes while credit permits.
        if regular && (!image_writable || self.image_bytes_due == 0) {
            return Some(Writable::Regular);
        }
        image_writable.then_some(Writable::Image)
    }

    fn write_regular(&mut self, socket: &mut impl Write, mut limit: usize) -> io::Result<usize> {
        if !self.regular_partial {
            self.regular_is_heartbeat =
                self.record_ends.front().unwrap() - self.regular_written == 4;
        }
        let mut interleaving = false;
        if let Some(image) = self
            .graphics
            .as_ref()
            .filter(|image| image.pending != 0 || image.cancelled)
        {
            let end = if !image.cancelled && self.regular_written < image.regular_before {
                image.regular_before
            } else {
                interleaving = image.start.is_empty();
                *self.record_ends.front().unwrap()
            };
            let remaining = end - self.regular_written;
            limit = limit.min(remaining as usize);
        }
        let end = self.bytes.len().min(self.offset + limit);
        let written = socket.write(&self.bytes[self.offset..end])?;
        self.offset += written;
        self.regular_written += written as u64;
        self.regular_partial = true;
        while self
            .record_ends
            .front()
            .is_some_and(|&end| end <= self.regular_written)
        {
            self.regular_partial = self.record_ends.pop_front().unwrap() != self.regular_written;
        }
        if interleaving
            && !self.regular_is_heartbeat
            && let Some(image) = self.graphics.as_mut()
            && image.ready
            && !image.cancelled
        {
            image.deadline += transport::image_transfer_allowance(written);
        }
        if interleaving && self.image_credit() {
            let window = transport::IMAGE_WINDOW as usize * transport::IMAGE_CHUNK_BYTES;
            self.image_bytes_due = self.image_bytes_due.saturating_add(written).min(window);
        }
        Ok(written)
    }

    fn write_image(&mut self, socket: &mut impl Write, limit: usize) -> io::Result<usize> {
        let graphics = self.graphics.as_mut().expect("writable bulk output");
        if graphics.cancelled && !graphics.partial_asset_record() {
            graphics.images.clear();
            graphics.descriptors.clear();
            graphics.pending = 0;
            let end = graphics.discard.len().min(graphics.discard_offset + limit);
            let len = socket.write(&graphics.discard[graphics.discard_offset..end])?;
            graphics.discard_offset += len;
            if graphics.discard_offset == graphics.discard.len() {
                self.graphics = None;
                self.image_bytes_due = 0;
            }
            return Ok(len);
        }
        let before = graphics.pending;
        let len = graphics.write(socket, limit)?;
        if graphics.pending < before && graphics.chunk.is_none() {
            self.chunks_written += 1;
        }
        self.image_bytes_due = self
            .image_bytes_due
            .saturating_sub(before - graphics.pending);
        if !self.input_closed
            && self.chunks_written - self.chunks_received == transport::IMAGE_WINDOW
        {
            self.image_bytes_due = 0;
        }
        if graphics.pending == 0 {
            self.image_bytes_due = 0;
        }
        Ok(len)
    }
}

pub(super) struct Output {
    storage: Rc<RefCell<OutputStorage>>,
    budget: OutputBudget,
}
impl Output {
    pub(super) fn new(budget: &OutputBudget) -> Self {
        budget.register()
    }
    #[cfg(test)]
    pub(super) fn capacity(&self) -> usize {
        self.storage.borrow().capacity()
    }
    pub(super) fn is_empty(&self) -> bool {
        let storage = self.storage.borrow();
        storage.pending() == 0 && storage.graphics.is_none()
    }
    pub(super) fn closed(&self) -> bool {
        self.storage.borrow().closed
    }
    pub(super) fn images_pending(&self) -> bool {
        self.storage.borrow().graphics.is_some()
    }
    pub(super) fn image_delivery_pending(&self) -> bool {
        let storage = self.storage.borrow();
        storage.graphics.is_some() || storage.chunks_written != storage.chunks_received
    }
    pub(super) fn image_pane(&self) -> Option<u64> {
        self.storage
            .borrow()
            .graphics
            .as_ref()
            .map(|image| image.pane)
    }
    pub(super) fn cancel_images(&self, pane: u64) {
        self.cancel_images_unless(pane, |_| false);
    }
    pub(super) fn cancel_images_unless(
        &self,
        pane: u64,
        keep: impl FnOnce(&[Arc<Image>]) -> bool,
    ) -> bool {
        let mut storage = self.storage.borrow_mut();
        let Some(image) = storage
            .graphics
            .as_mut()
            .filter(|image| image.pane == pane && !image.cancelled)
        else {
            return false;
        };
        if keep(&image.descriptors) {
            return false;
        }
        if !image.offer.is_empty() && image.offer_offset == 0 {
            storage.graphics = None;
            storage.next_image_id -= 1;
            storage.image_bytes_due = 0;
            return true;
        }
        let id = image.id;
        image.cancelled = true;
        image.deadline = Instant::now() + transport::RESPONSE_TIMEOUT;
        storage.last_cancelled_image = id;
        true
    }
    pub(super) fn ready_pane(&self) -> Option<u64> {
        self.storage
            .borrow()
            .graphics
            .as_ref()
            .filter(|image| image.pending == 0 && !image.cancelled)
            .map(|image| image.pane)
    }
    pub(super) fn ready_images(&self, pane: u64) -> Option<Vec<Arc<Image>>> {
        self.storage
            .borrow()
            .graphics
            .as_ref()
            .filter(|image| image.pending == 0 && image.pane == pane && !image.cancelled)
            .map(|image| image.descriptors.clone())
    }
    pub(super) fn finish_images(&mut self, pane: u64, used: bool) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.ready_pane() == Some(pane),
            "Image transfer is incomplete"
        );
        let image = self.storage.borrow_mut().graphics.take().unwrap();
        if !used {
            self.queue_encoded(&image.discard)?;
        }
        Ok(())
    }
    pub(super) fn image_deadline(&self) -> Option<Instant> {
        self.storage
            .borrow()
            .graphics
            .as_ref()
            .filter(|image| image.pending != 0 || image.cancelled)
            .map(|image| image.deadline)
    }
    pub(super) fn keep_image_offer_alive(&self, now: Instant) {
        if let Some(image) = self.storage.borrow_mut().graphics.as_mut()
            && !image.ready
            && !image.cancelled
        {
            image.deadline = now + transport::RESPONSE_TIMEOUT;
        }
    }
    pub(super) fn writable(&self) -> bool {
        self.storage.borrow().writable().is_some()
    }
    pub(super) fn acknowledge_images(&self, through: u64) -> anyhow::Result<()> {
        let mut storage = self.storage.borrow_mut();
        anyhow::ensure!(
            (1..=storage.chunks_written).contains(&through),
            "Invalid image receipt"
        );
        storage.chunks_received = storage.chunks_received.max(through);
        Ok(())
    }
    pub(super) fn accept_images(&self, id: u64) -> anyhow::Result<()> {
        let mut storage = self.storage.borrow_mut();
        if (1..=storage.last_cancelled_image).contains(&id) {
            return Ok(());
        }
        let image = storage
            .graphics
            .as_mut()
            .filter(|image| image.id == id && image.offer.is_empty() && !image.ready)
            .ok_or_else(|| anyhow::anyhow!("Invalid terminal image acceptance"))?;
        image.ready = true;
        image.deadline = Instant::now()
            + transport::RESPONSE_TIMEOUT
            + transport::image_transfer_allowance(image.pending);
        Ok(())
    }
    pub(super) fn finish_input(&self) {
        // Drain accepted images within the frontend deadline after receipts stop.
        self.storage.borrow_mut().input_closed = true;
    }
    pub(super) fn backlogged(&self) -> bool {
        let storage = self.storage.borrow();
        storage.blocked && storage.pending() != 0
    }
    fn enqueue(
        &self,
        additional: usize,
        encode: impl FnOnce(&mut OutputStorage, usize) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let result = {
            let mut storage = self.storage.borrow_mut();
            anyhow::ensure!(!storage.closed, "Frontend output budget exhausted");
            storage.compact(additional);
            let limit = MAX_STREAM_OUTPUT.saturating_sub(storage.pending_records());
            let result = encode(&mut storage, limit);
            if result.is_err() {
                // Encoding may grow capacity even when it rolls back length.
                // A failed enqueue closes the stream, never skips a record.
                storage.close();
            } else {
                // Packet sizes become known during encoding. Keep the full
                // pending-byte allowance even when a consumed prefix remained.
                storage.compact(0);
                if storage.bytes.capacity() > MAX_STREAM_OUTPUT {
                    storage.bytes.shrink_to_fit();
                }
            }
            result
        };
        self.budget.enforce();
        result?;
        anyhow::ensure!(!self.closed(), "Frontend output budget exhausted");
        Ok(())
    }
    pub(super) fn queue(&mut self, packet: Packet) -> anyhow::Result<()> {
        self.enqueue(0, |storage, limit| {
            let _cost = super::profile::scope(super::profile::Stage::Encode, 1);
            packet.encode_into_limit(&mut storage.bytes, limit)?;
            storage.mark_record();
            Ok(())
        })
    }
    pub(super) fn start_images(
        &mut self,
        pane: u64,
        images: Vec<Arc<Image>>,
    ) -> anyhow::Result<()> {
        self.enqueue(0, |storage, limit| {
            let _cost = super::profile::scope(super::profile::Stage::Encode, 1);
            anyhow::ensure!(
                storage.graphics.is_none(),
                "Frontend image transfer is already queued"
            );
            let transfer = transport::ImageStart {
                pane,
                images: images.clone(),
            };
            let pending = transfer.payload_len()?;
            let mut start = Vec::new();
            Packet::ImageStart(transfer).encode_into_limit(&mut start, limit)?;
            let id = storage.next_image_id + 1;
            let record = transport::Record::decode(
                *start
                    .first_chunk::<{ transport::RECORD_PREFIX_BYTES }>()
                    .unwrap(),
            )?;
            let mut offer = Vec::new();
            Packet::ImageOffer(transport::ImageOffer {
                id,
                bytes: record.decode_bytes(),
            })
            .encode_into_limit(&mut offer, limit - start.len())?;
            let mut discard = Vec::new();
            Packet::ImageDiscard(transport::ImageDiscard { id })
                .encode_into_limit(&mut discard, limit - start.len() - offer.len())?;
            let descriptors = images
                .iter()
                .map(|image| {
                    Arc::new(Image {
                        key: image.key,
                        width: image.width,
                        height: image.height,
                        format: image.format,
                        pixels: Vec::new(),
                    })
                })
                .collect();
            storage.next_image_id = id;
            storage.graphics = Some(ImageOutput {
                pane,
                id,
                deadline: Instant::now() + transport::RESPONSE_TIMEOUT,
                regular_before: storage.regular_written
                    + (storage.bytes.len() - storage.offset) as u64,
                offer,
                offer_offset: 0,
                ready: false,
                start,
                start_offset: 0,
                discard,
                discard_offset: 0,
                cancelled: false,
                descriptors,
                images: self.budget.retain_images(images),
                offset: 0,
                pending,
                chunk: None,
            });
            Ok(())
        })
    }
    pub(super) fn queue_encoded(&mut self, encoded: &[u8]) -> anyhow::Result<()> {
        self.enqueue(encoded.len(), |storage, limit| {
            anyhow::ensure!(encoded.len() <= limit, "Frontend is too slow");
            if !encoded.is_empty() {
                storage.bytes.extend_from_slice(encoded);
                storage.mark_record();
            }
            Ok(())
        })
    }
    pub(super) fn flush(
        &mut self,
        socket: &mut impl Write,
        mut limit: usize,
    ) -> anyhow::Result<()> {
        let _cost = super::profile::scope(super::profile::Stage::Flush, 1);
        let mut storage = self.storage.borrow_mut();
        anyhow::ensure!(!storage.closed, "Frontend output budget exhausted");
        for _ in 0..16 {
            storage.discard_unaccepted_images();
            if limit == 0 {
                break;
            }
            let result = match storage.writable() {
                Some(Writable::Regular) => storage.write_regular(socket, limit),
                Some(Writable::Image) => storage.write_image(socket, limit),
                None => break,
            };
            match result {
                Ok(0) => anyhow::bail!("Frontend disconnected"),
                Ok(n) => {
                    limit -= n;
                    storage.blocked = false;
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    storage.blocked = true;
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            }
        }
        if storage.offset == storage.bytes.len() {
            let large_buffer = storage.bytes.capacity() > IDLE_OUTPUT;
            if large_buffer {
                storage.bytes = Vec::new();
            } else {
                storage.bytes.clear();
            }
            if large_buffer || storage.record_ends.capacity() * size_of::<u64>() > IDLE_OUTPUT {
                storage.record_ends = VecDeque::new();
            }
            storage.offset = 0;
            if storage.graphics.is_none() {
                storage.blocked = false;
            }
        }
        Ok(())
    }
    #[cfg(test)]
    pub(super) fn inspect(&self) -> std::cell::Ref<'_, OutputStorage> {
        self.storage.borrow()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn used(budget: &OutputBudget) -> usize {
        budget.capacity()
    }

    #[test]
    fn streams_share_queued_pixels_and_flush_them_in_wire_order() {
        use gmux_protocol::graphics::{GraphicsUpdate, Layer, PixelFormat, Placement};

        let images: Vec<_> = (1..=2)
            .map(|key| {
                Arc::new(Image {
                    key,
                    width: 32,
                    height: 32,
                    format: PixelFormat::Rgba,
                    pixels: vec![key as u8; 4096],
                })
            })
            .collect();
        let packet = || {
            Packet::Pane(transport::PaneUpdate {
                header: PaneHeader {
                    frame: Some(Frame {
                        cols: 80,
                        rows: 24,
                        ..Frame::default()
                    }),
                    graphics: Some(GraphicsUpdate {
                        replace: true,
                        cell_pixels: [8, 16],
                        cell_subpixels: None,
                        unicode_cell_pixels: None,
                        frozen_cell_pixels: None,
                        placements: images
                            .iter()
                            .map(|image| Placement {
                                image: image.key,
                                layer: Layer::AboveText,
                                cell: [0, 0],
                                offset: [0, 0],
                                size: [8, 16],
                                source: [0, 0, image.width, image.height],
                                source_subpixels: None,
                                fit_rows: None,
                                sizing: None,
                            })
                            .collect(),
                        images: images.clone(),
                    }),
                    ..PaneHeader::default()
                },
                cells: Vec::new(),
            })
        };
        let begin = || {
            Packet::ImageStart(transport::ImageStart {
                pane: 0,
                images: images.clone(),
            })
        };
        let mut start = Vec::new();
        begin().encode_into(&mut start).unwrap();
        let framing = transport::Record::decode(
            *start
                .first_chunk::<{ transport::RECORD_PREFIX_BYTES }>()
                .unwrap(),
        )
        .unwrap();
        let mut offer = Vec::new();
        Packet::ImageOffer(transport::ImageOffer {
            id: 1,
            bytes: framing.decode_bytes(),
        })
        .encode_into(&mut offer)
        .unwrap();
        let mut wire = transport::HEARTBEAT_REPLY.to_vec();
        wire.extend_from_slice(&offer);
        wire.extend_from_slice(&start);
        wire.extend_from_slice(transport::HEARTBEAT_REPLY);
        wire.extend_from_slice(&transport::image_chunk_prefix(8192).unwrap());
        for image in &images {
            wire.extend_from_slice(&image.pixels);
        }
        wire.extend_from_slice(transport::HEARTBEAT_REPLY);
        packet().encode_into(&mut wire).unwrap();

        let budget = OutputBudget::new(16 * 1024);
        let mut outputs = [(); 3].map(|()| Output::new(&budget));
        for output in &mut outputs {
            output.queue_encoded(transport::HEARTBEAT_REPLY).unwrap();
            output.start_images(0, images.clone()).unwrap();
            output.queue_encoded(transport::HEARTBEAT_REPLY).unwrap();
            output.queue_encoded(transport::HEARTBEAT_REPLY).unwrap();
            assert!(output.image_delivery_pending());
            assert!(output.acknowledge_images(1).is_err());
        }
        for (index, output) in outputs.iter_mut().enumerate() {
            let mut bytes = Vec::new();
            let now = Instant::now();
            output.keep_image_offer_alive(now);
            assert_eq!(
                output.image_deadline(),
                Some(now + transport::RESPONSE_TIMEOUT)
            );
            output
                .flush(&mut bytes, offer.len() + transport::HEARTBEAT_REPLY.len())
                .unwrap();
            let admission = Instant::now() + transport::RESPONSE_TIMEOUT;
            output.keep_image_offer_alive(admission - transport::RESPONSE_TIMEOUT);
            assert_eq!(output.image_deadline(), Some(admission));
            output.accept_images(1).unwrap();
            assert!(
                output.image_deadline().unwrap()
                    >= admission + transport::image_transfer_allowance(8192)
            );
            while output.writable() {
                output.flush(&mut bytes, 769).unwrap();
            }
            assert_eq!(output.ready_pane(), Some(0));
            output.queue(packet()).unwrap();
            output.finish_images(0, true).unwrap();
            while output.writable() {
                output.flush(&mut bytes, 769).unwrap();
            }
            assert_eq!(bytes, wire);
            assert!(!output.images_pending());
            assert!(output.image_delivery_pending());
            assert!(output.acknowledge_images(2).is_err());
            output.acknowledge_images(1).unwrap();
            assert!(!output.image_delivery_pending());
            if index < 2 {
                assert!(used(&budget) >= 8192);
            }
        }
        assert_eq!(
            used(&budget),
            outputs.iter().map(Output::capacity).sum::<usize>()
        );
        let output = &mut outputs[0];
        output.start_images(0, images.clone()).unwrap();
        output.flush(&mut Vec::new(), 16 * 1024).unwrap();
        output.accept_images(2).unwrap();
        output.flush(&mut Vec::new(), 16 * 1024).unwrap();
        output.acknowledge_images(2).unwrap();
        output.finish_images(0, false).unwrap();

        let budget = OutputBudget::default();
        let mut output = Output::new(&budget);
        let mut expected = offer.clone();
        expected.extend_from_slice(&start);
        output.start_images(0, images.clone()).unwrap();
        let mut actual = Vec::new();
        output.flush(&mut actual, 16 * 1024).unwrap();
        assert_eq!(actual, offer);
        output.accept_images(1).unwrap();
        output.flush(&mut actual, start.len()).unwrap();
        output.storage.borrow_mut().chunks_written = transport::IMAGE_WINDOW;
        let deadline = output.image_deadline().unwrap();
        let bulk = Packet::Pane(transport::PaneUpdate {
            header: PaneHeader {
                meta: transport::Metadata {
                    id: 2,
                    ..Default::default()
                },
                notifications: vec!["full record".repeat(8192)],
                ..Default::default()
            },
            cells: vec![],
        });
        let before = expected.len();
        bulk.encode_into(&mut expected).unwrap();
        let bulk_bytes = expected.len() - before;
        output.queue(bulk).unwrap();
        output.flush(&mut actual, 128 * 1024).unwrap();
        assert_eq!(actual, expected);
        assert_eq!(
            output.image_deadline(),
            Some(deadline + transport::image_transfer_allowance(bulk_bytes)),
        );
        assert!(!output.writable());

        output.acknowledge_images(transport::IMAGE_WINDOW).unwrap();
        output.queue_encoded(transport::HEARTBEAT_REPLY).unwrap();
        expected.extend_from_slice(transport::HEARTBEAT_REPLY);
        expected.extend_from_slice(&transport::image_chunk_prefix(8192).unwrap());
        for image in &images {
            expected.extend_from_slice(&image.pixels);
        }
        while output.writable() {
            output.flush(&mut actual, 769).unwrap();
        }
        output.finish_images(0, false).unwrap();
        output.flush(&mut actual, 769).unwrap();
        Packet::ImageDiscard(transport::ImageDiscard { id: 1 })
            .encode_into(&mut expected)
            .unwrap();
        assert_eq!(actual, expected);

        let mut output = Output::new(&budget);
        output
            .queue(Packet::PaneNotifications(transport::PaneNotifications {
                pane: 1,
                messages: vec!["image and notification".into()],
            }))
            .unwrap();
        output.start_images(1, images.clone()).unwrap();
        let mut wire = Vec::new();
        output.flush(&mut wire, 16 * 1024).unwrap();
        let mut reader = wire.as_slice();
        let Packet::PaneNotifications(notice) = Packet::read(&mut reader).unwrap() else {
            panic!("Expected pane notification before the image offer");
        };
        assert_eq!(notice.pane, 1);
        assert_eq!(notice.messages, ["image and notification"]);
        assert!(matches!(
            Packet::read(&mut reader).unwrap(),
            Packet::ImageOffer(_)
        ));
        assert!(reader.is_empty());

        for sent in [0, offer.len() - 1, offer.len()] {
            let mut output = Output::new(&budget);
            let mut actual = Vec::new();
            output.start_images(0, images.clone()).unwrap();
            output.flush(&mut actual, sent).unwrap();
            output.finish_input();
            output.queue_encoded(transport::HEARTBEAT_REPLY).unwrap();
            output.flush(&mut actual, 16 * 1024).unwrap();
            let mut expected = if sent == 0 { Vec::new() } else { offer.clone() };
            expected.extend_from_slice(transport::HEARTBEAT_REPLY);
            assert_eq!(actual, expected);
            assert!(output.is_empty());
        }
    }

    #[test]
    fn cancellation_drains_only_the_partial_chunk_and_allows_the_next_image() {
        use gmux_protocol::graphics::PixelFormat;

        let asset = Arc::new(Image {
            key: 1,
            width: 512,
            height: 512,
            format: PixelFormat::Rgba,
            pixels: vec![255; 512 * 512 * 4],
        });
        let budget = OutputBudget::default();
        let mut output = Output::new(&budget);
        output.start_images(1, vec![asset.clone()]).unwrap();
        output.cancel_images(1);
        assert!(output.is_empty());

        let mut wire = Vec::new();
        output.start_images(2, vec![asset.clone()]).unwrap();
        let start = output.inspect().graphics.as_ref().unwrap().start.len();
        output.flush(&mut wire, 1024).unwrap();
        output.accept_images(1).unwrap();
        output
            .flush(&mut wire, start + transport::RECORD_PREFIX_BYTES + 7)
            .unwrap();
        output.cancel_images(2);
        output
            .flush(&mut wire, 2 * transport::IMAGE_CHUNK_BYTES)
            .unwrap();
        assert!(output.is_empty());
        output.accept_images(1).unwrap();

        let mut records = wire.as_slice();
        assert!(
            matches!(Packet::read(&mut records).unwrap(), Packet::ImageOffer(offer) if offer.id == 1)
        );
        assert!(
            matches!(Packet::read(&mut records).unwrap(), Packet::ImageStart(start) if start.pane == 2)
        );
        assert!(
            matches!(Packet::read(&mut records).unwrap(), Packet::ImageChunk(bytes) if bytes.len() == transport::IMAGE_CHUNK_BYTES)
        );
        assert!(
            matches!(Packet::read(&mut records).unwrap(), Packet::ImageDiscard(discard) if discard.id == 1)
        );
        assert!(records.is_empty());
        output.start_images(3, vec![asset]).unwrap();
        output.flush(&mut wire, 1024).unwrap();
        output.accept_images(2).unwrap();
    }

    #[test]
    fn aggregate_capacity_evicts_the_largest_backlog_and_tracks_detached_handles() {
        let budget = OutputBudget::new(32 * 1024);
        let mut slow = Output::new(&budget);
        let mut other = Output::new(&budget);
        let mut interactive = Output::new(&budget);
        slow.queue_encoded(&vec![0; 16 * 1024]).unwrap();
        other.queue_encoded(&vec![1; 8 * 1024]).unwrap();
        assert_eq!(used(&budget), slow.capacity() + other.capacity());
        interactive.queue_encoded(&vec![2; 12 * 1024]).unwrap();
        assert!(slow.closed());
        assert!(!other.closed());
        assert_eq!(used(&budget), other.capacity() + interactive.capacity());
        assert!(used(&budget) <= 32 * 1024);
        drop(other);
        assert_eq!(used(&budget), interactive.capacity());
        drop(interactive);
        assert_eq!(used(&budget), 0);
        assert!(slow.queue_encoded(b"no reopening").is_err());
    }

    #[test]
    fn idle_capacity_is_charged_and_reclaimed_before_disconnect() {
        let budget = OutputBudget::new(24 * 1024);
        let mut idle = Output::new(&budget);
        let mut active = Output::new(&budget);
        let (mut socket, mut peer) = UnixStream::pair().unwrap();
        idle.queue_encoded(&vec![1; 16 * 1024]).unwrap();
        idle.flush(&mut socket, 256 * 1024).unwrap();
        peer.read_exact(&mut vec![0; 16 * 1024]).unwrap();
        assert_eq!(used(&budget), idle.capacity());
        assert!(used(&budget) >= 16 * 1024);
        active.queue_encoded(&vec![2; 20 * 1024]).unwrap();
        assert!(!idle.closed());
        assert!(!active.closed());
        assert_eq!(idle.capacity(), 0);
        assert_eq!(used(&budget), active.capacity());
    }

    #[test]
    fn failed_encoding_releases_growth_and_prior_storage_without_skipping_a_record() {
        let budget = OutputBudget::default();
        let mut output = Output::new(&budget);
        output.queue_encoded(transport::HEARTBEAT_REPLY).unwrap();
        let packet = Packet::Pane(gmux_protocol::transport::PaneUpdate {
            header: PaneHeader {
                error: Some("x".repeat(8192)),
                ..PaneHeader::default()
            },
            cells: Vec::new(),
        });
        assert!(
            output
                .enqueue(0, |storage, _| packet
                    .encode_into_limit(&mut storage.bytes, 1024))
                .is_err()
        );
        assert!(output.closed());
        assert_eq!(used(&budget), 0);
        assert!(output.queue_encoded(b"later reply").is_err());
    }

    #[test]
    fn consumed_prefix_does_not_reject_output_that_fits_the_stream_ceiling() {
        const MIB: usize = 1024 * 1024;
        for preencoded in [true, false] {
            let budget = OutputBudget::default();
            let mut output = Output::new(&budget);
            let packet = Packet::Pane(gmux_protocol::transport::PaneUpdate {
                header: PaneHeader {
                    error: Some("x".repeat(8 * MIB)),
                    ..PaneHeader::default()
                },
                cells: Vec::new(),
            });
            let mut encoded = Vec::new();
            packet.encode_into(&mut encoded).unwrap();
            output.queue_encoded(&vec![1; 60 * MIB]).unwrap();
            // Model a partial write smaller than the normal compaction threshold.
            output.storage.borrow_mut().offset = 5 * MIB;
            if preencoded {
                output.queue_encoded(&encoded).unwrap();
            } else {
                output.queue(packet).unwrap();
            }
            let storage = output.inspect();
            assert_eq!(storage.pending(), 55 * MIB + encoded.len());
            assert_eq!(storage.offset, 0);
            assert!(storage.bytes[..55 * MIB].iter().all(|byte| *byte == 1));
            assert_eq!(storage.bytes[55 * MIB..], encoded);
            assert!(storage.bytes.capacity() <= MAX_STREAM_OUTPUT);
            assert!(!storage.closed);
        }
    }

    #[test]
    fn a_drained_large_buffer_releases_its_allocation() {
        let budget = OutputBudget::default();
        let mut output = Output::new(&budget);
        let (mut socket, mut peer) = UnixStream::pair().unwrap();
        let send_buffer: libc::c_int = 8192;
        assert_eq!(
            unsafe {
                libc::setsockopt(
                    socket.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_SNDBUF,
                    (&send_buffer as *const libc::c_int).cast(),
                    size_of_val(&send_buffer) as libc::socklen_t,
                )
            },
            0
        );
        socket.set_nonblocking(true).unwrap();
        peer.set_nonblocking(true).unwrap();
        output.queue_encoded(&vec![3; IDLE_OUTPUT * 2]).unwrap();
        assert!(!output.backlogged());
        output.flush(&mut socket, 256 * 1024).unwrap();
        assert!(output.backlogged());
        assert!(!output.is_empty());
        assert!(used(&budget) >= IDLE_OUTPUT * 2);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !output.is_empty() {
            assert!(Instant::now() < deadline);
            let mut bytes = [0; 65536];
            let _ = peer.read(&mut bytes);
            output.flush(&mut socket, 256 * 1024).unwrap();
        }
        assert_eq!(used(&budget), 0);
        assert!(!output.backlogged());
    }
}
