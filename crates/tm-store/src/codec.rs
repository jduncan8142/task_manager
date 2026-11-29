// SPDX-License-Identifier: GPL-3.0-or-later
//! Record payloads: one JSON document per line, compressed with zstd.
//!
//! JSON because the schema types need a self-describing encoding, and
//! because consecutive snapshots are nearly identical text, which zstd
//! compresses well when a whole minute shares one frame.

use std::io::{self, Read, Write};

use serde::Serialize;
use serde::de::DeserializeOwned;

/// Largest payload accepted after decompression. A minute of snapshots from
/// a very large host is a few megabytes; this only stops a corrupt or
/// hostile record from exhausting memory.
pub const MAX_DECODED_BYTES: u64 = 256 << 20;

const LEVEL: i32 = 3;

pub fn encode<T: Serialize>(items: &[T]) -> io::Result<Vec<u8>> {
    let mut encoder = zstd::stream::Encoder::new(Vec::new(), LEVEL)?;
    // The checksum lets a reader tell a damaged record from a valid one.
    encoder.include_checksum(true)?;
    for item in items {
        serde_json::to_writer(&mut encoder, item).map_err(io::Error::other)?;
        encoder.write_all(b"\n")?;
    }
    encoder.finish()
}

pub fn decode<T: DeserializeOwned>(payload: &[u8]) -> io::Result<Vec<T>> {
    // Whatever goes wrong here, the cause is the record's content.
    let mut text = Vec::new();
    zstd::stream::Decoder::new(payload)
        .map_err(invalid)?
        .take(MAX_DECODED_BYTES + 1)
        .read_to_end(&mut text)
        .map_err(invalid)?;
    if text.len() as u64 > MAX_DECODED_BYTES {
        return Err(invalid("record is larger than the decoding limit"));
    }
    text.split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_slice(line).map_err(invalid))
        .collect()
}

fn invalid(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn items_round_trip() {
        let items = vec![vec![1u32, 2, 3], vec![], vec![4]];

        let payload = encode(&items).unwrap();

        assert_eq!(decode::<Vec<u32>>(&payload).unwrap(), items);
        assert!(
            decode::<Vec<u32>>(&encode::<Vec<u32>>(&[]).unwrap())
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn repetitive_items_compress() {
        let items = vec!["the same line of text, again and again".to_owned(); 500];

        let payload = encode(&items).unwrap();

        assert!(payload.len() < 500, "{} bytes", payload.len());
    }

    #[test]
    fn damage_is_detected() {
        let mut payload = encode(&vec!["some text that is long enough to matter"; 50]).unwrap();
        let middle = payload.len() / 2;
        payload[middle] ^= 0x55;

        let kind = |payload: &[u8]| decode::<String>(payload).unwrap_err().kind();
        assert_eq!(kind(&payload), io::ErrorKind::InvalidData);
        assert_eq!(kind(b"not zstd at all"), io::ErrorKind::InvalidData);
        assert_eq!(
            kind(&payload[..payload.len() / 3]),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn items_of_the_wrong_shape_are_invalid_data() {
        let payload = encode(&["text"]).unwrap();

        let error = decode::<u32>(&payload).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }
}
