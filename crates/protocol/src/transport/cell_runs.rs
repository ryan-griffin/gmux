//! Cell runs: neighbors share one rendition, and plain text needs one byte each.
//!
//! A tag byte holds the run kind in bits 0-1, changed colors and decoration in
//! bit 2, changed flags in bit 3, and a length of 1-15 in bits 4-7. Length zero
//! means a following little-endian u16 carries it. Changed colors take ten
//! bytes, then changed flags take one. Both persist until replaced and start
//! as zeros in every record.
//!
//! ASCII runs follow with one byte per cell. Repeated runs follow with a length
//! byte and up to 15 bytes of text for all their cells. Text runs follow with a
//! u16 length and UTF-8 text for each cell.
use crate::{
    Cell,
    cells::{Grapheme, INLINE_TEXT_BYTES, MAX_GRAPHEME_BYTES},
};

const ASCII: u8 = 0;
const REPEATED: u8 = 1;
const TEXT: u8 = 2;
const COLORS: u8 = 4;
const FLAGS: u8 = 8;
const COLOR_BYTES: usize = 10;
/// Repeats share inline text only, so decoded storage follows the cell count.
const MAX_REPEATED_TEXT: usize = INLINE_TEXT_BYTES;
/// Shorter repeats stay in their surrounding ASCII run.
const MIN_REPEAT: usize = 6;
/// Tag, long run length, colors, flags, and text length.
const MAX_CELL_OVERHEAD: usize = 1 + 2 + COLOR_BYTES + 1 + 2;
/// Largest encoding of one cell, and the largest indivisible token.
pub const MAX_CELL_BYTES: usize = MAX_CELL_OVERHEAD + MAX_GRAPHEME_BYTES;

/// A cell's rendition: foreground, background, decoration, and underline color
/// in ten bytes, then flags. One integer compares it at once.
type Style = u128;
const FLAGS_SHIFT: u32 = 8 * COLOR_BYTES as u32;
const COLOR_MASK: Style = (1 << FLAGS_SHIFT) - 1;

#[inline(always)]
fn style(cell: &Cell) -> Style {
    let ([a, b, c], [d, e, f], [g, h, i]) = (cell.fg, cell.bg, cell.underline_color);
    let colors = u64::from_le_bytes([a, b, c, d, e, f, cell.decoration, g]);
    let rest = u32::from_le_bytes([h, i, cell.flags, 0]);
    Style::from(colors) | Style::from(rest) << 64
}

#[inline(always)]
fn styled(text: Grapheme, style: Style) -> Cell {
    let [a, b, c, d, e, f, decoration, g, h, i, flags, ..] = style.to_le_bytes();
    Cell {
        text,
        fg: [a, b, c],
        bg: [d, e, f],
        flags,
        decoration,
        underline_color: [g, h, i],
    }
}

#[inline(always)]
fn ascii(cell: &Cell) -> Option<u8> {
    match cell.text().as_bytes() {
        &[byte @ 1..=0x7f] => Some(byte),
        _ => None,
    }
}

// Keep the hot binary loop independent of JSON serialization and event dispatch.
#[inline(never)]
pub(super) fn encode(mut cells: &[Cell], bytes: &mut Vec<u8>) {
    let mut current = Style::default();
    let mut next = cells.first().map_or(current, style);
    while !cells.is_empty() {
        let mut count = 1;
        let mut following = next;
        while let Some(cell) = cells.get(count) {
            following = style(cell);
            if following != next || count == u16::MAX as usize {
                break;
            }
            count += 1;
        }
        let (mut run, rest) = cells.split_at(count);
        cells = rest;
        let mut changed = current ^ next;
        while !run.is_empty() {
            let (kind, count) = next_run(run);
            begin(kind, count, changed, next, bytes);
            changed = 0;
            let (part, rest) = run.split_at(count);
            run = rest;
            match kind {
                ASCII if count == 1 => bytes.push(part[0].text().as_bytes()[0]),
                ASCII => bytes.extend(part.iter().map(|cell| cell.text().as_bytes()[0])),
                REPEATED => text(&part[0], 1, bytes),
                _ => part.iter().for_each(|cell| text(cell, 2, bytes)),
            }
        }
        current = next;
        next = following;
    }
}

/// Append a little-endian length of `prefix` bytes, then the cell's text.
#[inline(always)]
fn text(cell: &Cell, prefix: usize, bytes: &mut Vec<u8>) {
    let len = cell.text().len();
    bytes.extend_from_slice(&(len as u16).to_le_bytes()[..prefix]);
    match cell.text.inline() {
        Some(padded) => append(padded, len, bytes),
        None => bytes.extend_from_slice(cell.text().as_bytes()),
    }
}

/// Append the first `len` bytes of `token` with one fixed-size copy, which is
/// much cheaper than copying a few bytes exactly.
#[inline(always)]
fn append<const N: usize>(token: &[u8; N], len: usize, bytes: &mut Vec<u8>) {
    let end = bytes.len() + len;
    bytes.extend_from_slice(token);
    bytes.truncate(end);
}

/// Choose the longest useful run at the start of equally styled cells.
fn next_run(cells: &[Cell]) -> (u8, usize) {
    let text = cells[0].text();
    if cells.len() == 1 {
        let kind = match ascii(&cells[0]) {
            Some(_) => ASCII,
            None if text.is_empty() => REPEATED,
            None => TEXT,
        };
        return (kind, 1);
    }
    if text.is_empty() {
        let empty = |cell: &&Cell| cell.text().is_empty();
        return (REPEATED, cells.iter().take_while(empty).count());
    }
    let repeated = cells.iter().take_while(|cell| cell.text() == text).count();
    if repeated >= MIN_REPEAT && text.len() <= MAX_REPEATED_TEXT {
        return (REPEATED, repeated);
    }
    let plain = ascii(&cells[0]).is_some();
    let mut previous = None;
    let mut repeats = 0;
    for (index, cell) in cells.iter().enumerate() {
        let byte = ascii(cell);
        if cell.text().is_empty() || byte.is_some() != plain {
            return (if plain { ASCII } else { TEXT }, index);
        }
        repeats = if plain && byte == previous {
            repeats + 1
        } else {
            1
        };
        if repeats == MIN_REPEAT {
            return (ASCII, index + 1 - MIN_REPEAT);
        }
        previous = byte;
    }
    (if plain { ASCII } else { TEXT }, cells.len())
}

#[inline(always)]
fn begin(kind: u8, count: usize, changed: Style, style: Style, bytes: &mut Vec<u8>) {
    // Assembling at most 14 bytes in one integer avoids partial stores.
    let mut token = u128::from(kind);
    let mut bits = 8;
    if count < 16 {
        token |= (count as u128) << 4;
    } else {
        token |= (count as u128) << 8;
        bits = 24;
    }
    if changed & COLOR_MASK != 0 {
        token |= u128::from(COLORS) | (style & COLOR_MASK) << bits;
        bits += FLAGS_SHIFT;
    }
    if changed & !COLOR_MASK != 0 {
        token |= u128::from(FLAGS) | (style >> FLAGS_SHIFT) << bits;
        bits += 8;
    }
    append(&token.to_le_bytes(), bits as usize / 8, bytes);
}

/// Decodes complete tokens from arbitrary fragments of one record's cells.
pub(super) struct Decoder {
    cells: Vec<Cell>,
    expected: usize,
    style: Style,
    kind: u8,
    remaining: usize,
}
impl Decoder {
    /// Callers validate `expected` and reserve its storage before decoding.
    pub(super) fn new(expected: usize) -> Self {
        Self {
            cells: Vec::with_capacity(expected),
            expected,
            style: Style::default(),
            kind: ASCII,
            remaining: 0,
        }
    }

    pub(super) fn complete(&self) -> bool {
        self.cells.len() == self.expected
    }

    pub(super) fn finish(self) -> Vec<Cell> {
        self.cells
    }

    /// Consume every complete token in `bytes`. Returns zero when it holds only
    /// part of one, which spans at most `MAX_CELL_BYTES`.
    pub(super) fn decode(&mut self, bytes: &[u8]) -> anyhow::Result<usize> {
        let mut consumed = 0;
        while !self.complete() {
            let rest = &bytes[consumed..];
            let used = if self.remaining == 0 {
                self.begin(rest)?
            } else {
                self.text(rest)?
            };
            if used == 0 {
                break;
            }
            consumed += used;
        }
        Ok(consumed)
    }

    fn begin(&mut self, bytes: &[u8]) -> anyhow::Result<usize> {
        let Some(&tag) = bytes.first() else {
            return Ok(0);
        };
        anyhow::ensure!(tag & 3 <= TEXT, "Invalid cell run");
        let long = tag >> 4 == 0;
        let size = 1
            + 2 * usize::from(long)
            + COLOR_BYTES * usize::from(tag & COLORS != 0)
            + usize::from(tag & FLAGS != 0);
        if bytes.len() < size {
            return Ok(0);
        }
        let mut offset = 1;
        let count = if long {
            offset += 2;
            u16::from_le_bytes([bytes[1], bytes[2]]) as usize
        } else {
            (tag >> 4) as usize
        };
        anyhow::ensure!(
            (1..=self.expected - self.cells.len()).contains(&count),
            "Invalid cell run length"
        );
        if tag & (COLORS | FLAGS) != 0 {
            let mut style = self.style.to_le_bytes();
            if tag & COLORS != 0 {
                style[..COLOR_BYTES].copy_from_slice(&bytes[offset..offset + COLOR_BYTES]);
                offset += COLOR_BYTES;
            }
            if tag & FLAGS != 0 {
                style[COLOR_BYTES] = bytes[offset];
            }
            self.style = Style::from_le_bytes(style);
        }
        self.kind = tag & 3;
        self.remaining = count;
        Ok(size)
    }

    fn text(&mut self, bytes: &[u8]) -> anyhow::Result<usize> {
        let style = self.style;
        match self.kind {
            ASCII => {
                let bytes = &bytes[..bytes.len().min(self.remaining)];
                anyhow::ensure!(
                    bytes.iter().all(|byte| (1..=0x7f).contains(byte)),
                    "Invalid ASCII cell"
                );
                self.cells.extend(
                    bytes
                        .iter()
                        .map(|&byte| styled(Grapheme::ascii(byte), style)),
                );
                self.remaining -= bytes.len();
                Ok(bytes.len())
            }
            REPEATED => {
                let Some(&len) = bytes.first() else {
                    return Ok(0);
                };
                let len = len as usize;
                anyhow::ensure!(len <= MAX_REPEATED_TEXT, "Invalid repeated cell");
                let Some(text) = bytes.get(1..1 + len) else {
                    return Ok(0);
                };
                let count = std::mem::take(&mut self.remaining);
                let text = Grapheme::from_utf8(text)?;
                self.cells
                    .extend(text.repeat(count).map(|text| styled(text, style)));
                Ok(1 + len)
            }
            _ => {
                let Some(len) = bytes.first_chunk::<2>() else {
                    return Ok(0);
                };
                let len = u16::from_le_bytes(*len) as usize;
                anyhow::ensure!(len <= MAX_GRAPHEME_BYTES, "Invalid grapheme length");
                let Some(text) = bytes.get(2..2 + len) else {
                    return Ok(0);
                };
                self.cells.push(styled(Grapheme::from_utf8(text)?, style));
                self.remaining -= 1;
                Ok(2 + len)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cell(text: &str, color: u8, flags: u8) -> Cell {
        let mut cell = Cell {
            fg: [color; 3],
            decoration: color & 7,
            flags,
            ..Cell::default()
        };
        cell.set_text(text).unwrap();
        cell
    }

    fn round_trip(cells: &[Cell]) -> usize {
        let mut bytes = Vec::new();
        encode(cells, &mut bytes);
        for step in [1, 3, bytes.len().max(1)] {
            let mut decoder = Decoder::new(cells.len());
            let (mut start, mut end) = (0, 0);
            while start < bytes.len() {
                end = (end + step).min(bytes.len());
                start += decoder.decode(&bytes[start..end]).unwrap();
                assert!(end - start <= MAX_CELL_BYTES);
            }
            assert!(decoder.complete() && decoder.finish() == cells);
        }
        bytes.len()
    }

    #[test]
    fn runs_preserve_every_cell_across_fragments() {
        let long = format!("a{}", "\u{1d185}".repeat(64));
        let mut mixed = Vec::new();
        for index in 0..400usize {
            let text = ["a", "b", "", " ", "界", "e\u{301}", &long][index * index % 7];
            for _ in 0..[1, 2, 5, 6, 7, 40][index % 6] {
                mixed.push(cell(text, (index / 9) as u8, (index % 3 * 64) as u8));
            }
        }
        round_trip(&mixed);
        round_trip(&[]);
        let blank = vec![Cell::default(); u16::MAX as usize + 20];
        assert!(round_trip(&blank) < 16);
        for cell in &mixed {
            assert!(round_trip(std::slice::from_ref(cell)) <= MAX_CELL_BYTES);
        }
    }

    #[test]
    fn ordinary_rows_cost_about_one_byte_per_visible_character() {
        let mut row: Vec<_> = "$ cargo test --locked"
            .chars()
            .map(|c| cell(c.encode_utf8(&mut [0; 4]), 7, 0))
            .collect();
        row.resize(120, cell("", 7, 0));
        assert!(round_trip(&row) < 21 + 20);
    }

    #[test]
    fn invalid_runs_are_rejected() {
        for bytes in [
            &[0x13][..],         // Unknown kind.
            &[0, 0, 0],          // Empty run.
            &[0, 5, 0],          // Longer than the record.
            &[0x10, 0x80],       // Not ASCII.
            &[0x10, 0],          // NUL.
            &[0x11, 16],         // Repeated text that would need shared storage.
            &[0x12, 0x05, 0x01], // Oversized grapheme.
            &[0x12, 1, 0, 0xff], // Invalid UTF-8.
        ] {
            assert!(Decoder::new(4).decode(bytes).is_err(), "{bytes:?}");
        }
    }
}
