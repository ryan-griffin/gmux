//! Continuous DEFLATE streams for remote terminal connections.
//!
//! Each direction keeps one compression window for the connection's lifetime.
//! Repeated metadata, styles, and rows then cost a few bytes per update. Every
//! flush lets the receiver decode all prior input.
use flate2::{Compress, Compression, Decompress, FlushCompress, FlushDecompress, Status};
use std::io::{Error, ErrorKind, Result};

/// Room for small updates without repeated growth.
const OUTPUT_STEP: usize = 512;

/// Level 3 finds repeated rows that faster levels miss. Beyond it, terminal
/// updates shrink little.
const LEVEL: u32 = 3;
/// Pixel writes of at least this size are stored while they do not compress
/// well. Photographs shrink a little, but more slowly than a fast link sends them.
const BULK: usize = 16 * 1024;
/// Pixel writes to store before trying to compress again.
const BULK_RETRY: u8 = 15;

pub struct Encoder {
    stream: Compress,
    storing: bool,
    /// Remaining pixel writes to store.
    incompressible: u8,
}
impl Default for Encoder {
    fn default() -> Self {
        Self {
            stream: Compress::new(Compression::new(LEVEL), false),
            storing: false,
            incompressible: 0,
        }
    }
}
impl Encoder {
    /// Append compressed bytes for `input`, some of which may remain buffered.
    pub fn write(&mut self, input: &[u8], output: &mut Vec<u8>) -> Result<()> {
        self.set_storing(false, output)?;
        self.run(input, output, FlushCompress::None)
    }

    /// Append image pixels, storing large writes while they do not compress.
    pub fn write_pixels(&mut self, input: &[u8], output: &mut Vec<u8>) -> Result<()> {
        if input.len() < BULK {
            return self.write(input, output);
        }
        if self.incompressible != 0 {
            self.incompressible -= 1;
            self.set_storing(true, output)?;
            return self.run(input, output, FlushCompress::None);
        }
        let before = output.len();
        self.write(input, output)?;
        self.flush(output)?;
        if output.len() - before > input.len() / 2 {
            self.incompressible = BULK_RETRY;
        }
        Ok(())
    }

    fn set_storing(&mut self, storing: bool, output: &mut Vec<u8>) -> Result<()> {
        if storing != self.storing {
            // The level can change only between flushed blocks.
            self.flush(output)?;
            let level = Compression::new(if storing { 0 } else { LEVEL });
            self.stream.set_level(level).map_err(Error::other)?;
            self.storing = storing;
        }
        Ok(())
    }

    /// Make all written input available to the receiver.
    pub fn flush(&mut self, output: &mut Vec<u8>) -> Result<()> {
        // A partial flush costs about one byte instead of a sync marker's five.
        self.run(&[], output, FlushCompress::Partial)
    }

    fn run(&mut self, mut input: &[u8], output: &mut Vec<u8>, flush: FlushCompress) -> Result<()> {
        loop {
            output.reserve(OUTPUT_STEP);
            let before = self.stream.total_in();
            self.stream
                .compress_vec(input, output, flush)
                .map_err(Error::other)?;
            input = &input[(self.stream.total_in() - before) as usize..];
            // Spare room proves that the encoder has no more output to deliver.
            if input.is_empty() && output.len() < output.capacity() {
                return Ok(());
            }
        }
    }
}

pub struct Decoder(Decompress);
impl Default for Decoder {
    fn default() -> Self {
        Self(Decompress::new(false))
    }
}
impl Decoder {
    /// Decode into `output`, returning consumed and produced byte counts. When
    /// `output` fills, call again even without input. The caller's buffer
    /// bounds expansion, regardless of the compression ratio.
    pub fn read(&mut self, input: &[u8], output: &mut [u8]) -> Result<(usize, usize)> {
        let before = (self.0.total_in(), self.0.total_out());
        let status = self
            .0
            .decompress(input, output, FlushDecompress::None)
            .map_err(|error| Error::new(ErrorKind::InvalidData, error))?;
        if status == Status::StreamEnd {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "Compressed terminal stream ended early",
            ));
        }
        Ok((
            (self.0.total_in() - before.0) as usize,
            (self.0.total_out() - before.1) as usize,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(decoder: &mut Decoder, mut input: &[u8], room: usize) -> Vec<u8> {
        let mut result = Vec::new();
        let mut output = vec![0; room];
        loop {
            let (consumed, produced) = decoder.read(input, &mut output).unwrap();
            input = &input[consumed..];
            result.extend_from_slice(&output[..produced]);
            if input.is_empty() && produced < room {
                return result;
            }
        }
    }

    #[test]
    fn flushed_updates_decode_immediately_in_any_fragmentation() {
        let mut encoder = Encoder::default();
        let mut decoder = Decoder::default();
        let mut noise = 1u32;
        for size in [1, 40, 511, 512, 513, 5000, 200_000] {
            let input: Vec<u8> = (0..size)
                .map(|index| {
                    noise = noise.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    if index % 3 == 0 {
                        b'x'
                    } else {
                        (noise >> 24) as u8
                    }
                })
                .collect();
            let mut wire = Vec::new();
            let (first, second) = input.split_at(size / 2);
            encoder.write(first, &mut wire).unwrap();
            encoder.write(second, &mut wire).unwrap();
            encoder.flush(&mut wire).unwrap();
            let mut decoded = Vec::new();
            for part in wire.chunks(7) {
                decoded.extend(decode(&mut decoder, part, 13));
            }
            assert!(decoded == input, "{size} bytes");
        }
    }

    #[test]
    fn repeated_updates_reuse_the_connection_window() {
        let mut encoder = Encoder::default();
        let update = |cursor: u32| {
            format!(
                r#"{{"meta":{{"id":1,"directory":"/srv/project","title":"shell"}},"cursor":{cursor}}}"#
            )
        };
        let mut wire = Vec::new();
        encoder.write(update(10).as_bytes(), &mut wire).unwrap();
        encoder.flush(&mut wire).unwrap();
        let first = wire.len();
        encoder.write(update(11).as_bytes(), &mut wire).unwrap();
        encoder.flush(&mut wire).unwrap();
        assert!(wire.len() - first < 20, "{} bytes", wire.len() - first);
    }

    #[test]
    fn incompressible_pixels_are_stored_without_affecting_other_updates() {
        let mut encoder = Encoder::default();
        let mut decoder = Decoder::default();
        let mut noise = 1u32;
        let mut stored = 0;
        for index in 0..40 {
            let pixels: Vec<u8> = (0..32 * 1024)
                .map(|_| {
                    noise ^= noise << 13;
                    noise ^= noise >> 17;
                    noise ^= noise << 5;
                    // Later images compress well.
                    if index < 20 { noise as u8 } else { 7 }
                })
                .collect();
            // A large redraw between chunks is not mistaken for pixels.
            let text = format!("prompt {index} ").repeat(2000);
            let mut wire = Vec::new();
            encoder.write(b"prefix", &mut wire).unwrap();
            encoder.write_pixels(&pixels, &mut wire).unwrap();
            encoder.flush(&mut wire).unwrap();
            stored += usize::from(encoder.storing);
            let pixel_wire = wire.len();
            assert!(pixel_wire < pixels.len() + 64);
            encoder.write(text.as_bytes(), &mut wire).unwrap();
            encoder.flush(&mut wire).unwrap();
            assert!(wire.len() - pixel_wire < 512, "Text still compresses");
            let expected = [b"prefix", pixels.as_slice(), text.as_bytes()].concat();
            assert!(decode(&mut decoder, &wire, 4096) == expected);
            if index == 39 {
                assert!(pixel_wire < 1024, "Compression resumes");
            }
        }
        assert_eq!(stored, 30, "One write in 16 is retried");
    }

    #[test]
    fn invalid_and_finished_streams_are_errors() {
        let mut output = [0; 64];
        assert!(Decoder::default().read(&[0xff; 16], &mut output).is_err());
        // A final empty stored block.
        assert!(
            Decoder::default()
                .read(&[1, 0, 0, 0xff, 0xff], &mut output)
                .is_err()
        );
    }
}
