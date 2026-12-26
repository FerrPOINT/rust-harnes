//! DSH Zstandard envelopes. Structural EOF and decoder failures have
//! different meanings: only EOF inside the last frame admits recovery.

use std::io::{self, Read};

const MAGIC: [u8; 4] = [0x28, 0xb5, 0x2f, 0xfd];
const MAX_BLOCK_SIZE: usize = 128 * 1024;

pub(super) struct DecodedFrames {
    pub plaintext: Vec<u8>,
    pub torn_frame: Option<TornFrame>,
}

pub(super) struct TornFrame {
    pub offset: usize,
    pub recovered_rows: usize,
}

pub(super) fn decode(bytes: &[u8]) -> io::Result<DecodedFrames> {
    let mut remaining = bytes;
    let mut plaintext = Vec::new();
    while !remaining.is_empty() {
        let offset = bytes.len() - remaining.len();
        let Some(length) = frame_length(remaining)? else {
            check_committed_prefix(&plaintext)?;
            let recovered_rows = decode_torn_frame(remaining, &mut plaintext)?;
            return Ok(DecodedFrames {
                plaintext,
                torn_frame: Some(TornFrame {
                    offset,
                    recovered_rows,
                }),
            });
        };
        let (frame, rest) = remaining.split_at(length);
        zstd::stream::read::Decoder::new(frame)?.read_to_end(&mut plaintext)?;
        if offset == 0
            && plaintext
                .strip_suffix(b"\n")
                .is_none_or(|header| header.contains(&b'\n'))
        {
            return Err(invalid(
                "first Zstandard frame must contain exactly one header line",
            ));
        }
        remaining = rest;
    }
    check_committed_prefix(&plaintext)?;
    Ok(DecodedFrames {
        plaintext,
        torn_frame: None,
    })
}

fn check_committed_prefix(plaintext: &[u8]) -> io::Result<()> {
    if plaintext.is_empty() {
        return Err(invalid("empty or header-less Zstandard session log"));
    }
    if !plaintext.ends_with(b"\n") {
        return Err(invalid(
            "complete Zstandard frames contain an incomplete JSONL record",
        ));
    }
    Ok(())
}

fn decode_torn_frame(frame: &[u8], plaintext: &mut Vec<u8>) -> io::Result<usize> {
    let committed = plaintext.len();
    let mut decoder = zstd::stream::read::Decoder::new(frame)?;
    match decoder.read_to_end(plaintext) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => {}
        Err(error) => return Err(error),
    }
    let tail = &plaintext[committed..];
    let complete_bytes = tail
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |end| end + 1);
    let rows = tail[..complete_bytes]
        .iter()
        .filter(|byte| **byte == b'\n')
        .count();
    plaintext.truncate(committed + complete_bytes);
    Ok(rows)
}

/// Locate the physical boundary from the frame and block headers. EOF may
/// interrupt a field or payload. An invalid field is an error even at EOF.
fn frame_length(frame: &[u8]) -> io::Result<Option<usize>> {
    let magic_bytes = frame.len().min(MAGIC.len());
    if frame[..magic_bytes] != MAGIC[..magic_bytes] {
        return Err(invalid("invalid Zstandard frame magic"));
    }
    let Some(&descriptor) = frame.get(4) else {
        return Ok(None);
    };
    if descriptor & 0x18 != 0 {
        return Err(invalid("reserved Zstandard frame-header bit"));
    }
    let single_segment = descriptor & 0x20 != 0;
    let checksum_bytes = if descriptor & 0x04 != 0 { 4 } else { 0 };
    let dictionary_bytes = [0, 1, 2, 4][usize::from(descriptor & 3)];
    let content_size_flag = descriptor >> 6;
    let content_size_bytes = if content_size_flag == 0 {
        usize::from(single_segment)
    } else {
        1 << content_size_flag
    };
    let mut offset = 5 + usize::from(!single_segment) + dictionary_bytes + content_size_bytes;
    loop {
        let Some(&[low, middle, high]) = frame.get(offset..offset + 3) else {
            return Ok(None);
        };
        offset += 3;
        let header = u32::from_le_bytes([low, middle, high, 0]);
        let last = header & 1 != 0;
        let block_type = (header >> 1) & 3;
        let block_size = (header >> 3) as usize;
        if block_type == 3 || block_size > MAX_BLOCK_SIZE {
            return Err(invalid("invalid Zstandard block header"));
        }
        offset += if block_type == 1 { 1 } else { block_size };
        if offset > frame.len() {
            return Ok(None);
        }
        if last {
            let end = offset + checksum_bytes;
            return Ok((end <= frame.len()).then_some(end));
        }
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
