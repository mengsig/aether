use std::fs::File;
use std::io::{self, Write};

/// Verify the zstd frame as its compressed bytes are written, using the
/// content checksum that the encoder calculated from the SQLite source.
pub(super) struct VerifiedOutput<'a> {
    file: &'a File,
    decoder: zstd::stream::write::Decoder<'static, DecodedLength>,
}

impl<'a> VerifiedOutput<'a> {
    pub(super) fn new(file: &'a File) -> io::Result<Self> {
        debug_assert_eq!(file.metadata()?.len(), 0);
        let decoder = zstd::stream::write::Decoder::new(DecodedLength(0))?;
        Ok(Self { file, decoder })
    }

    pub(super) fn verify(self, expected: u64) -> io::Result<()> {
        debug_assert!(expected > 0);
        let DecodedLength(length) = self.decoder.finish()?;
        if length != expected {
            return Err(io::Error::other(format!(
                "backup frame decoded to {length} bytes, expected {expected}"
            )));
        }
        Ok(())
    }
}

impl Write for VerifiedOutput<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.decoder.write_all(bytes)?;
        self.file.write_all(bytes)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.decoder.flush()?;
        self.file.flush()
    }
}

struct DecodedLength(u64);

impl Write for DecodedLength {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 = self
            .0
            .checked_add(bytes.len() as u64)
            .ok_or_else(|| io::Error::other("decoded backup length exceeds u64"))?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verification_refuses_corrupt_truncated_and_wrong_length_frames() {
        let mut encoder = zstd::stream::Encoder::new(Vec::new(), 1).expect("encoder");
        encoder.include_checksum(true).expect("content checksum");
        encoder.write_all(b"SQLite backup data").expect("encode");
        let mut frame = encoder.finish().expect("frame");
        let intact_file = tempfile::tempfile().expect("output file");
        let mut intact = VerifiedOutput::new(&intact_file).expect("verifier");
        intact.write_all(&frame).expect("decode full frame");
        intact.verify(18).expect("exact length");

        let truncated_file = tempfile::tempfile().expect("output file");
        let mut truncated = VerifiedOutput::new(&truncated_file).expect("verifier");
        truncated
            .write_all(&frame[..frame.len() - 1])
            .expect("decode partial frame");
        assert!(truncated.verify(18).is_err());

        let wrong_length_file = tempfile::tempfile().expect("output file");
        let mut wrong_length = VerifiedOutput::new(&wrong_length_file).expect("verifier");
        wrong_length.write_all(&frame).expect("decode full frame");
        assert!(wrong_length.verify(19).is_err());

        *frame.last_mut().expect("checksum byte") ^= 1;
        let damaged_file = tempfile::tempfile().expect("output file");
        let mut damaged = VerifiedOutput::new(&damaged_file).expect("verifier");
        assert!(damaged.write_all(&frame).is_err());
    }
}
