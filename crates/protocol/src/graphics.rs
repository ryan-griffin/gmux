//! Decoded images and their placements in a single terminal viewport.
use anyhow::Context as _;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, mem::size_of, sync::Arc};

pub const MAX_PIXEL_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_PLACEMENTS: usize = 4096;
pub const SOURCE_SUBPIXELS: u32 = 1 << 16;

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PixelFormat {
    Rgb,
    Rgba,
    GrayAlpha,
    Gray,
}

impl PixelFormat {
    pub fn channels(self) -> usize {
        match self {
            Self::Rgb => 3,
            Self::Rgba => 4,
            Self::GrayAlpha => 2,
            Self::Gray => 1,
        }
    }
}

pub struct Image {
    pub key: u64,
    pub width: u32,
    pub height: u32,
    pub format: PixelFormat,
    pub pixels: Vec<u8>,
}

impl Serialize for Image {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        (self.key, self.width, self.height, self.format).serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Image {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let (key, width, height, format) = Deserialize::deserialize(deserializer)?;
        Ok(Self {
            key,
            width,
            height,
            format,
            pixels: Vec::new(),
        })
    }
}

impl Image {
    pub fn pixel_len(&self) -> anyhow::Result<usize> {
        anyhow::ensure!(
            self.key != 0
                && (1..=10_000).contains(&self.width)
                && (1..=10_000).contains(&self.height),
            "Invalid terminal image dimensions or key"
        );
        let len = self.width as usize * self.height as usize * self.format.channels();
        anyhow::ensure!(
            len <= MAX_PIXEL_BYTES,
            "Terminal image exceeds its pixel budget"
        );
        Ok(len)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Layer {
    BelowBackground,
    BelowText,
    AboveText,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageSizing {
    Columns,
    Rows,
    Native,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Placement {
    pub image: u64,
    pub layer: Layer,
    pub cell: [i32; 2],
    pub offset: [u32; 2],
    pub size: [u32; 2],
    pub source: [u32; 4],
    /// Optional Unicode crop in 16.16 source pixels.
    pub source_subpixels: Option<[u32; 4]>,
    /// Rows trimmed at the top and the maximum visible rows.
    pub fit_rows: Option<[u32; 2]>,
    pub sizing: Option<ImageSizing>,
}

pub struct PlacementBounds {
    pub rect: [f64; 4],
    pub clip_y: Option<[f64; 2]>,
}

impl PlacementBounds {
    /// The visible pixel interval after clipping to the viewport and placement rows.
    #[inline]
    pub fn visible_y(&self, viewport_height: f64) -> Option<[f64; 2]> {
        let [_, y, _, height] = self.rect;
        if y >= viewport_height || y + height <= 0.0 {
            return None;
        }
        let [top, bottom] = self.clip_y.unwrap_or([0.0, viewport_height]);
        let top = y.max(top).max(0.0);
        let bottom = (y + height).min(bottom).min(viewport_height);
        (top < bottom).then_some([top, bottom])
    }
}

impl Placement {
    pub fn viewport_bounds(
        &self,
        viewer: [f64; 2],
        owner_pixels: [u32; 2],
        owner_subpixels: Option<[u32; 2]>,
        frozen_pixels: Option<[f64; 2]>,
    ) -> PlacementBounds {
        let Some(frozen) = frozen_pixels else {
            return self.bounds(viewer, owner_pixels, owner_subpixels);
        };
        let sx = viewer[0] / frozen[0];
        let sy = viewer[1] / frozen[1];
        let bounds = self.bounds(frozen, owner_pixels, owner_subpixels);
        let [x, y, w, h] = bounds.rect;
        PlacementBounds {
            rect: [x * sx, y * sy, w * sx, h * sy],
            clip_y: bounds.clip_y.map(|clip| clip.map(|y| y * sy)),
        }
    }

    pub fn bounds(
        &self,
        [cw, ch]: [f64; 2],
        [pixel_w, pixel_h]: [u32; 2],
        owner_subpixels: Option<[u32; 2]>,
    ) -> PlacementBounds {
        let sx = cw / f64::from(pixel_w);
        let sy = ch / f64::from(pixel_h);
        let [offset_x, offset_y] = self.offset.map(f64::from);
        let mut offset = [offset_x * sx, offset_y * sy];
        let mut width = f64::from(self.size[0]) * sx;
        let mut height = f64::from(self.size[1]) * sy;
        if let Some([w, h]) = owner_subpixels.filter(|_| self.source_subpixels.is_none()) {
            let unit = f64::from(SOURCE_SUBPIXELS);
            offset = [
                offset_x * cw * unit / f64::from(w),
                offset_y * ch * unit / f64::from(h),
            ];
            let nominal_x = f64::from(self.offset[0].min(pixel_w.saturating_sub(1)));
            let nominal_y = f64::from(self.offset[1].min(pixel_h.saturating_sub(1)));
            width = (((f64::from(self.size[0]) + nominal_x) / f64::from(pixel_w)) * cw - offset[0])
                .max(0.0);
            height = (((f64::from(self.size[1]) + nominal_y) / f64::from(pixel_h)) * ch
                - offset[1])
                .max(0.0);
        }
        let row_y = f64::from(self.cell[1]) * ch;
        let mut x = f64::from(self.cell[0]) * cw + offset[0];
        let mut y = row_y + offset[1];
        let mut clip_y = None;
        let source_w = f64::from(self.source[2]);
        let source_h = f64::from(self.source[3]);
        match self.sizing {
            Some(ImageSizing::Columns) => height = width * source_h / source_w,
            Some(ImageSizing::Rows) => width = height * source_w / source_h,
            Some(ImageSizing::Native) => [width, height] = self.size.map(f64::from),
            None if self.fit_rows.is_some() => {
                let scale = (width / source_w).min(height / source_h);
                let fitted_width = source_w * scale;
                let fitted_height = source_h * scale;
                x += (width - fitted_width) / 2.0;
                y += (height - fitted_height) / 2.0;
                width = fitted_width;
                height = fitted_height;
            }
            None => {}
        }
        if let Some([trim_top, rows]) = self.fit_rows {
            y -= f64::from(trim_top) * ch;
            let bottom = row_y + f64::from(rows) * ch;
            if y < row_y || y + height > bottom {
                clip_y = Some([row_y, bottom]);
            }
        }
        PlacementBounds {
            rect: [x, y, width, height],
            clip_y,
        }
    }
}

impl Serialize for Placement {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        (
            self.image,
            self.layer,
            self.cell,
            self.offset,
            self.size,
            self.source,
            self.source_subpixels,
            self.fit_rows,
            self.sizing,
        )
            .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Placement {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let (image, layer, cell, offset, size, source, source_subpixels, fit_rows, sizing) =
            Deserialize::deserialize(deserializer)?;
        Ok(Self {
            image,
            layer,
            cell,
            offset,
            size,
            source,
            source_subpixels,
            fit_rows,
            sizing,
        })
    }
}

#[derive(Default)]
pub struct Graphics {
    pub cell_pixels: [u32; 2],
    pub cell_subpixels: Option<[u32; 2]>,
    pub unicode_cell_pixels: Option<[u32; 2]>,
    pub frozen_cell_pixels: Option<[f64; 2]>,
    pub placements: Arc<Vec<Placement>>,
    /// Sorted by generation.
    pub images: Vec<Arc<Image>>,
}

impl Graphics {
    pub fn image(&self, key: u64) -> Option<&Arc<Image>> {
        find_image(&self.images, key)
    }
}

fn find_image(images: &[Arc<Image>], key: u64) -> Option<&Arc<Image>> {
    let index = images.binary_search_by_key(&key, |image| image.key).ok()?;
    Some(&images[index])
}

/// Replace the placement list and supply only the pixels absent from the previous viewport.
#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GraphicsUpdate {
    pub replace: bool,
    pub cell_pixels: [u32; 2],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cell_subpixels: Option<[u32; 2]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unicode_cell_pixels: Option<[u32; 2]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frozen_cell_pixels: Option<[f64; 2]>,
    pub placements: Vec<Placement>,
    pub images: Vec<Arc<Image>>,
}

impl GraphicsUpdate {
    pub fn payload_len(&self) -> anyhow::Result<usize> {
        anyhow::ensure!(
            self.placements.len() <= MAX_PLACEMENTS
                && self.images.len() <= self.placements.len()
                && (self.placements.is_empty() || !self.cell_pixels.contains(&0))
                && self.cell_subpixels.is_none_or(|cell| !cell.contains(&0))
                && self
                    .unicode_cell_pixels
                    .is_none_or(|cell| !cell.contains(&0))
                && self.frozen_cell_pixels.is_none_or(|cell| {
                    let min = 1.0 / f64::from(SOURCE_SUBPIXELS);
                    cell.into_iter()
                        .all(|axis| (min..=f64::from(u32::MAX)).contains(&axis))
                })
                && self
                    .placements
                    .windows(2)
                    .all(|pair| pair[0].layer <= pair[1].layer),
            "Invalid terminal graphics update"
        );
        pixel_bytes(&self.images, false)
    }

    pub(crate) fn memory_size(&self) -> usize {
        self.placements.capacity() * size_of::<Placement>()
            + image_memory_size(&self.images, self.images.capacity())
    }

    pub fn apply(self, previous: &mut Graphics) -> anyhow::Result<()> {
        let mut images = BTreeMap::new();
        let mut added = 0;
        let mut bytes = 0;
        for placement in &self.placements {
            let image = match images.entry(placement.image) {
                std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::btree_map::Entry::Vacant(entry) => {
                    let image = if let Some(image) = find_image(&self.images, placement.image) {
                        anyhow::ensure!(
                            image.pixels.len() == image.pixel_len()?,
                            "Incomplete terminal image pixels"
                        );
                        added += 1;
                        image
                    } else {
                        anyhow::ensure!(!self.replace, "Replacement omitted terminal image pixels");
                        previous
                            .image(placement.image)
                            .context("Missing terminal image pixels")?
                    };
                    bytes += image.pixels.len();
                    anyhow::ensure!(
                        bytes <= MAX_PIXEL_BYTES,
                        "Terminal images exceed their retained pixel budget"
                    );
                    entry.insert(image.clone())
                }
            };
            let [x, y, width, height] = placement.source;
            anyhow::ensure!(
                !placement.size.contains(&0)
                    && width != 0
                    && height != 0
                    && x.checked_add(width).is_some_and(|end| end <= image.width)
                    && y.checked_add(height).is_some_and(|end| end <= image.height),
                "Invalid terminal image placement"
            );
            if let Some([x, y, width, height]) = placement.source_subpixels {
                anyhow::ensure!(
                    width != 0
                        && height != 0
                        && x.checked_add(width)
                            .is_some_and(|end| end <= image.width * SOURCE_SUBPIXELS)
                        && y.checked_add(height)
                            .is_some_and(|end| end <= image.height * SOURCE_SUBPIXELS),
                    "Invalid fractional terminal image placement"
                );
            }
            if let Some([_, rows]) = placement.fit_rows {
                anyhow::ensure!(
                    rows != 0 && placement.source_subpixels.is_none(),
                    "Invalid terminal image sizing box"
                );
            }
            anyhow::ensure!(
                placement.sizing.is_none() || placement.source_subpixels.is_none(),
                "Conflicting terminal image sizing"
            );
        }
        anyhow::ensure!(
            added == self.images.len(),
            "Unreferenced terminal image pixels"
        );
        *previous = Graphics {
            cell_pixels: self.cell_pixels,
            cell_subpixels: self.cell_subpixels,
            unicode_cell_pixels: self.unicode_cell_pixels,
            frozen_cell_pixels: self.frozen_cell_pixels,
            placements: Arc::new(self.placements),
            images: images.into_values().collect(),
        };
        Ok(())
    }
}

pub(crate) fn image_memory_size(images: &[Arc<Image>], capacity: usize) -> usize {
    capacity * size_of::<Arc<Image>>()
        + images
            .iter()
            .map(|image| size_of::<Image>() + 2 * size_of::<usize>() + image.pixels.capacity())
            .sum::<usize>()
}

pub(crate) fn pixel_bytes(images: &[Arc<Image>], require_pixels: bool) -> anyhow::Result<usize> {
    anyhow::ensure!(
        images.len() <= MAX_PLACEMENTS && images.windows(2).all(|pair| pair[0].key < pair[1].key),
        "Invalid terminal image descriptors"
    );
    let mut len = 0;
    for image in images {
        let expected = image.pixel_len()?;
        if require_pixels {
            anyhow::ensure!(
                image.pixels.len() == expected,
                "Invalid terminal image pixels"
            );
        }
        len += expected;
        anyhow::ensure!(
            len <= MAX_PIXEL_BYTES,
            "Terminal images exceed their pixel budget"
        );
    }
    Ok(len)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Cell, Frame,
        transport::{Packet, PaneHeader, PaneUpdate},
    };

    #[test]
    fn physical_offset_leaves_only_the_remaining_fractional_cell_width() {
        let placement = Placement {
            image: 1,
            layer: Layer::AboveText,
            cell: [1, 0],
            offset: [12, 0],
            size: [1, 25],
            source: [0, 0, 1, 25],
            source_subpixels: None,
            fit_rows: None,
            sizing: Some(ImageSizing::Columns),
        };
        let owner_subpixels = Some([819_200, 1_310_720]);
        let bounds = placement.bounds([12.5, 20.0], [13, 20], owner_subpixels);
        assert_eq!(bounds.rect, [24.5, 0.0, 0.5, 12.5]);
        let bounds = placement.bounds([25.0, 40.0], [13, 20], owner_subpixels);
        assert_eq!(bounds.rect, [49.0, 0.0, 1.0, 25.0]);
    }

    #[test]
    fn full_text_search_and_staged_graphics_fit_decode_budget() {
        let (cols, rows) = crate::viewport::constrain(1000, 1000);
        let mut cell = Cell::default();
        cell.set_text(&format!("🎵{}", "\u{1d185}".repeat(64)))
            .unwrap();
        let image = Arc::new(Image {
            key: 1,
            width: 4096,
            height: 2048,
            format: PixelFormat::Rgba,
            pixels: vec![255; MAX_PIXEL_BYTES],
        });
        let placement = Placement {
            image: image.key,
            layer: Layer::AboveText,
            cell: [0, 0],
            offset: [0, 0],
            size: [1, 1],
            source: [0, 0, 1, 1],
            source_subpixels: None,
            fit_rows: None,
            sizing: None,
        };
        let packet = Packet::Pane(PaneUpdate {
            header: PaneHeader {
                frame: Some(Frame {
                    cols,
                    rows,
                    ..Frame::default()
                }),
                rows: (0..rows).collect(),
                find: Some(crate::search::FindState {
                    total: 65_500,
                    highlights: (0..65_500)
                        .map(|index| (index * 2, index * 2 + 1, 1))
                        .collect(),
                    ..Default::default()
                }),
                graphics: Some(GraphicsUpdate {
                    replace: true,
                    cell_pixels: [8, 16],
                    cell_subpixels: None,
                    unicode_cell_pixels: None,
                    frozen_cell_pixels: None,
                    placements: vec![placement; MAX_PLACEMENTS],
                    images: vec![image],
                }),
                ..PaneHeader::default()
            },
            // Alternating renditions prevent cells from sharing a run.
            cells: (0..usize::from(cols) * usize::from(rows))
                .map(|index| Cell {
                    fg: [(index % 2) as u8; 3],
                    flags: (index % 2) as u8,
                    ..cell.clone()
                })
                .collect(),
        });
        let mut wire = Vec::new();
        packet.encode_into(&mut wire).unwrap();
        let framing = crate::transport::Record::decode(
            wire[..crate::transport::RECORD_PREFIX_BYTES]
                .try_into()
                .unwrap(),
        )
        .unwrap();
        assert!(framing.decode_bytes() > 64 * 1024 * 1024);
        let decoded = Packet::read(&mut wire.as_slice()).unwrap();
        assert!(framing.validate_packet(&decoded).unwrap() < 64 * 1024 * 1024);
    }

    #[test]
    fn staged_image_descriptors_can_reuse_pixels_in_a_later_frame() {
        let mut placement = Placement {
            image: 1,
            layer: Layer::BelowText,
            cell: [0, -1],
            offset: [1, 2],
            size: [8, 32],
            source: [0, 0, 1, 2],
            source_subpixels: None,
            fit_rows: None,
            sizing: None,
        };
        let packet = Packet::Pane(PaneUpdate {
            header: PaneHeader {
                frame: Some(Frame {
                    cols: 1,
                    rows: 1,
                    ..Frame::default()
                }),
                rows: vec![0],
                graphics: Some(GraphicsUpdate {
                    replace: true,
                    cell_pixels: [8, 16],
                    cell_subpixels: None,
                    unicode_cell_pixels: None,
                    frozen_cell_pixels: None,
                    placements: vec![placement],
                    images: vec![Arc::new(Image {
                        key: 1,
                        width: 1,
                        height: 2,
                        format: PixelFormat::Rgb,
                        pixels: vec![255, 0, 0, 0, 0, 255],
                    })],
                }),
                ..PaneHeader::default()
            },
            cells: vec![Cell::default()],
        });
        let mut wire = Vec::new();
        let pixels = &packet
            .as_pane()
            .unwrap()
            .header
            .graphics
            .as_ref()
            .unwrap()
            .images;
        packet.encode_into(&mut wire).unwrap();
        assert!(Packet::read(&mut &wire[..wire.len() - 1]).is_err());
        let Packet::Pane(mut pane) = Packet::read(&mut wire.as_slice()).unwrap() else {
            panic!("Expected a pane packet")
        };
        assert_eq!(pane.cells.len(), 1);
        let descriptor = &mut pane.header.graphics.as_mut().unwrap().images[0];
        assert_eq!(descriptor.key, pixels[0].key);
        assert!(descriptor.pixels.is_empty());
        *descriptor = pixels[0].clone();
        let mut graphics = Graphics::default();
        pane.header
            .graphics
            .take()
            .unwrap()
            .apply(&mut graphics)
            .unwrap();
        let pixels = graphics.image(1).unwrap().clone();
        assert_eq!(pixels.pixels, [255, 0, 0, 0, 0, 255]);
        placement.cell[1] = 0;
        GraphicsUpdate {
            replace: false,
            cell_pixels: [8, 16],
            cell_subpixels: None,
            unicode_cell_pixels: None,
            frozen_cell_pixels: None,
            placements: vec![placement],
            images: vec![],
        }
        .apply(&mut graphics)
        .unwrap();
        assert!(Arc::ptr_eq(&pixels, graphics.image(1).unwrap()));
        assert_eq!(graphics.placements[0].cell, [0, 0]);

        placement.source[2] = 2;
        assert!(
            GraphicsUpdate {
                replace: false,
                cell_pixels: [8, 16],
                cell_subpixels: None,
                unicode_cell_pixels: None,
                frozen_cell_pixels: None,
                placements: vec![placement],
                images: vec![],
            }
            .apply(&mut graphics)
            .is_err()
        );
        assert_eq!(graphics.placements[0].source, [0, 0, 1, 2]);
    }
}
