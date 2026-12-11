use gmux_protocol::{
    graphics::GraphicsUpdate,
    transport::{ImageOffer, ImageStart, PaneUpdate, image_transfer_allowance},
};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    sync::{OwnedSemaphorePermit, oneshot},
    task::JoinHandle,
};

pub(super) struct Admission {
    bytes: usize,
    task: JoinHandle<()>,
    reservation: oneshot::Receiver<OwnedSemaphorePermit>,
}

impl Admission {
    pub fn new(offer: ImageOffer, sender: &crate::incoming::Sender) -> Self {
        let sender = sender.clone();
        let (accept, reservation) = oneshot::channel();
        Self {
            bytes: offer.bytes,
            task: crate::runtime::spawn(async move {
                if let Ok(permit) = sender.reserve_images(offer.bytes).await
                    && accept.send(permit).is_ok()
                {
                    sender.accept_image_offer(offer.id);
                }
            }),
            reservation,
        }
    }

    pub fn take(mut self, bytes: usize) -> anyhow::Result<OwnedSemaphorePermit> {
        anyhow::ensure!(
            bytes == self.bytes,
            "Terminal image decode allowance changed"
        );
        self.reservation
            .try_recv()
            .map_err(|_| anyhow::anyhow!("Terminal image sent before admission"))
    }
}

impl Drop for Admission {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub(super) struct Transfer {
    start: ImageStart,
    reservation: OwnedSemaphorePermit,
    pub deadline: Instant,
    image: usize,
    remaining: usize,
}

impl Transfer {
    pub fn new(
        start: ImageStart,
        mut reservation: OwnedSemaphorePermit,
        retained: usize,
        bytes: usize,
        timeout: Duration,
    ) -> Self {
        let excess = reservation.num_permits() - retained;
        drop(reservation.split(excess));
        Self {
            start,
            reservation,
            deadline: Instant::now() + timeout + image_transfer_allowance(bytes),
            image: 0,
            remaining: bytes,
        }
    }

    pub fn complete(&self) -> bool {
        self.remaining == 0
    }

    pub async fn read_chunk(
        &mut self,
        reader: &mut (impl AsyncRead + Unpin),
        mut bytes: usize,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            bytes <= self.remaining,
            "Image chunk exceeds staged viewport"
        );
        self.remaining -= bytes;
        let images = &mut self.start.images;
        while bytes != 0 {
            let image = Arc::get_mut(&mut images[self.image]).expect("private staged image");
            let end = image.pixel_len()?;
            let len = bytes.min(end - image.pixels.len());
            let mut segment = (&mut *reader).take(len as u64);
            while segment.limit() != 0 {
                if segment.read_buf(&mut image.pixels).await? == 0 {
                    anyhow::bail!("Truncated image chunk");
                }
            }
            bytes -= len;
            if image.pixels.len() == end {
                self.image += 1;
            }
        }
        Ok(())
    }

    pub fn finish(mut self, update: &mut PaneUpdate) -> anyhow::Result<OwnedSemaphorePermit> {
        let Some(GraphicsUpdate { images, .. }) = &mut update.header.graphics else {
            anyhow::bail!("Missing streamed viewport images");
        };
        anyhow::ensure!(
            self.complete() && self.start.pane == update.header.meta.id,
            "Invalid streamed viewport"
        );
        let mut pixels = 0;
        for descriptor in images {
            let index = self
                .start
                .images
                .binary_search_by_key(&descriptor.key, |image| image.key)
                .map_err(|_| anyhow::anyhow!("Missing staged image"))?;
            let image = &self.start.images[index];
            anyhow::ensure!(
                descriptor.width == image.width
                    && descriptor.height == image.height
                    && descriptor.format == image.format,
                "Mismatched terminal image descriptor"
            );
            pixels += image.pixels.capacity();
            *descriptor = image.clone();
        }
        let excess = self.reservation.num_permits() - pixels;
        drop(self.reservation.split(excess));
        Ok(self.reservation)
    }
}
