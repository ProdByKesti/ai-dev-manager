//! Bounded framing for a transport that independently enforces deadlines.
//! No authentication, authorization, or cancellation is provided here.
use super::{frame_length, MAX_FRAME};
use std::io::{self, Read, Write};

pub(super) fn read_frame(reader: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut header = [0; 4];
    reader.read_exact(&mut header)?;
    let len = frame_length(header)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid frame length"))?;
    let mut body = vec![0; len];
    reader.read_exact(&mut body)?;
    Ok(body)
}

pub(super) fn write_frame(writer: &mut impl Write, body: &[u8]) -> io::Result<()> {
    if body.is_empty() || body.len() > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid frame length",
        ));
    }
    writer.write_all(&(body.len() as u32).to_be_bytes())?;
    writer.write_all(body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn frame_round_trip_and_consecutive_frames() {
        let mut wire = Vec::new();
        write_frame(&mut wire, b"first").unwrap();
        write_frame(&mut wire, b"second").unwrap();
        let mut reader = Cursor::new(wire);
        assert_eq!(read_frame(&mut reader).unwrap(), b"first");
        assert_eq!(read_frame(&mut reader).unwrap(), b"second");
    }

    #[test]
    fn rejects_empty_oversize_and_truncated_input() {
        assert!(write_frame(&mut Vec::new(), b"").is_err());
        assert!(write_frame(&mut Vec::new(), &vec![0; MAX_FRAME + 1]).is_err());
        for bytes in [
            vec![],
            vec![0, 0, 0],
            vec![0, 0, 0, 0],
            u32::MAX.to_be_bytes().to_vec(),
            vec![0, 0, 0, 2, 1],
        ] {
            assert!(read_frame(&mut Cursor::new(bytes)).is_err());
        }
    }

    #[test]
    fn framing_handles_partial_header_and_payload_transfers() {
        struct ShortWriter(Vec<u8>);
        impl Write for ShortWriter {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                let n = data.len().min(2);
                self.0.extend_from_slice(&data[..n]);
                Ok(n)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        struct ShortReader(Cursor<Vec<u8>>);
        impl Read for ShortReader {
            fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
                let n = output.len().min(1);
                self.0.read(&mut output[..n])
            }
        }
        let mut writer = ShortWriter(Vec::new());
        write_frame(&mut writer, b"payload").unwrap();
        assert_eq!(
            read_frame(&mut ShortReader(Cursor::new(writer.0))).unwrap(),
            b"payload"
        );
    }
}
