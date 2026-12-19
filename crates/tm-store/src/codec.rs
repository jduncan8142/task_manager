// SPDX-License-Identifier: GPL-3.0-or-later
//! Record payloads: one JSON document per line, compressed with zstd.
//!
//! JSON because the schema types need a self-describing encoding, and
//! because consecutive snapshots are nearly identical text, which zstd
//! compresses well when a whole minute shares one frame.

use std::io::{self, BufRead, Read, Write};

use serde::Serialize;
use serde::de::DeserializeOwned;

/// Largest payload accepted after decompression. The writer ends a record
/// of snapshots a little below this (see `MAX_CHUNK_BYTES`); it only stops
/// a corrupt or hostile record from exhausting memory.
pub const MAX_DECODED_BYTES: u64 = 64 << 20;

const LEVEL: i32 = 3;
/// Largest decompression window accepted: 2^24 bytes, 16 MiB.
const MAX_WINDOW_LOG: u32 = 24;

/// Builds a record payload an item at a time, compressing as it goes, so
/// that a minute of snapshots is never held in memory uncompressed.
pub struct Writer {
    encoder: zstd::stream::Encoder<'static, Vec<u8>>,
    items: usize,
    raw_bytes: u64,
}

impl Writer {
    pub fn new() -> io::Result<Self> {
        let mut encoder = zstd::stream::Encoder::new(Vec::new(), LEVEL)?;
        // The checksum lets a reader tell a damaged record from a valid one.
        encoder.include_checksum(true)?;
        Ok(Self {
            encoder,
            items: 0,
            raw_bytes: 0,
        })
    }

    /// Adds one item, already serialized as a line of JSON without the
    /// line end.
    pub fn push_json(&mut self, json: &[u8]) -> io::Result<()> {
        self.encoder.write_all(json)?;
        self.encoder.write_all(b"\n")?;
        self.items += 1;
        self.raw_bytes += json.len() as u64 + 1;
        Ok(())
    }

    pub fn items(&self) -> usize {
        self.items
    }

    /// What a reader will have to hold to decode the payload so far.
    pub fn raw_bytes(&self) -> u64 {
        self.raw_bytes
    }

    pub fn finish(self) -> io::Result<Vec<u8>> {
        self.encoder.finish()
    }
}

pub fn encode<T: Serialize>(items: &[T]) -> io::Result<Vec<u8>> {
    let mut writer = Writer::new()?;
    for item in items {
        writer.push_json(&serde_json::to_vec(item).map_err(io::Error::other)?)?;
    }
    writer.finish()
}

#[cfg(test)]
pub fn decode<T: DeserializeOwned>(payload: &[u8]) -> io::Result<Vec<T>> {
    decode_within(payload, MAX_DECODED_BYTES).map(|(items, _)| items)
}

/// [`decode`] with the limit on the decompressed size given. Also returns
/// that size.
pub fn decode_within<T: DeserializeOwned>(payload: &[u8], limit: u64) -> io::Result<(Vec<T>, u64)> {
    let text = decompress(payload, limit)?;
    let items = lines(&text).map(parse).collect::<io::Result<_>>()?;
    Ok((items, text.len() as u64))
}

/// Hands `each` the items of a record one at a time, each still as text,
/// so that beside the record as stored no more than one of them is held
/// at once. Fails as [`decompress`] does, when it comes to what is wrong;
/// the items before that have been handed over by then, and a record's
/// checksum is at its end: [`check`] the record first where items of a
/// damaged one must not be used.
pub fn each_line(
    payload: &[u8],
    limit: u64,
    each: &mut dyn FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<()> {
    each_line_owned(payload, limit, &mut |line| each(line))
}

/// [`each_line`], handing each item over in a buffer that `each` may take
/// for its own (with [`std::mem::take`]), so that an item it keeps is not
/// copied: of a large one, that would be twice its size held at once.
pub fn each_line_owned(
    payload: &[u8],
    limit: u64,
    each: &mut dyn FnMut(&mut Vec<u8>) -> io::Result<()>,
) -> io::Result<()> {
    let mut text = io::BufReader::new(decoder(payload)?.take(limit.saturating_add(1)));
    let (mut line, mut total) = (Vec::new(), 0u64);
    loop {
        line.clear();
        let read = text.read_until(b'\n', &mut line).map_err(invalid)?;
        if read == 0 {
            return Ok(());
        }
        total += read as u64;
        if total > limit {
            return Err(invalid("record is larger than the decoding limit"));
        }
        if line.last() == Some(&b'\n') {
            line.pop();
        }
        if !line.is_empty() {
            each(&mut line)?;
        }
    }
}

/// Reads a record to its end and keeps none of it: fails as
/// [`decompress`] does, which is how a damaged record is told from a
/// whole one. Adds what it read of the text to `read_bytes`, also when
/// it fails.
pub fn check(payload: &[u8], limit: u64, read_bytes: &mut u64) -> io::Result<()> {
    let mut text = decoder(payload)?.take(limit.saturating_add(1));
    let mut part = vec![0u8; 64 << 10];
    let mut total = 0u64;
    loop {
        let read = match text.read(&mut part) {
            Ok(0) => return Ok(()),
            Ok(read) => read as u64,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(invalid(error)),
        };
        total += read;
        *read_bytes += read;
        if total > limit {
            return Err(invalid("record is larger than the decoding limit"));
        }
    }
}

/// A decoder of `payload` that refuses a window larger than is written
/// here.
fn decoder(payload: &[u8]) -> io::Result<zstd::stream::Decoder<'static, io::BufReader<&[u8]>>> {
    // Whatever goes wrong with it, the cause is the record's content.
    let mut decoder = zstd::stream::Decoder::new(payload).map_err(invalid)?;
    // The writer's level uses a window of a few megabytes. A frame that
    // asks for a far larger one was not written here.
    decoder.window_log_max(MAX_WINDOW_LOG).map_err(invalid)?;
    Ok(decoder)
}

/// The items of a decompressed record, each still as text.
pub fn lines(text: &[u8]) -> impl Iterator<Item = &[u8]> {
    text.split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
}

/// Reads one item.
pub fn parse<T: DeserializeOwned>(line: &[u8]) -> io::Result<T> {
    serde_json::from_slice(line).map_err(invalid)
}

/// The text of a record, if it is no more than `limit` bytes.
pub fn decompress(payload: &[u8], limit: u64) -> io::Result<Vec<u8>> {
    let mut text = Vec::new();
    decoder(payload)?
        .take(limit.saturating_add(1))
        .read_to_end(&mut text)
        .map_err(invalid)?;
    if text.len() as u64 > limit {
        return Err(invalid("record is larger than the decoding limit"));
    }
    Ok(text)
}

pub fn invalid(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn items_are_handed_over_one_at_a_time_and_within_the_limit() {
        let items = vec![vec![1u32, 2, 3], vec![], vec![4]];
        let payload = encode(&items).unwrap();
        let text_len = decompress(&payload, MAX_DECODED_BYTES).unwrap().len() as u64;

        let mut seen = Vec::new();
        each_line(&payload, text_len, &mut |line| {
            seen.push(parse::<Vec<u32>>(line)?);
            Ok(())
        })
        .unwrap();
        assert_eq!(seen, items);

        // One byte less than the record's text: an error, after the items
        // that fit were handed over.
        let mut seen = 0;
        let over = each_line(&payload, text_len - 1, &mut |_| {
            seen += 1;
            Ok(())
        });
        assert_eq!(over.unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert_eq!(seen, 2);
        // What `each` fails with stops it and is passed on.
        let stopped = each_line(&payload, text_len, &mut |_| Err(io::Error::other("no")));
        assert_eq!(stopped.unwrap_err().to_string(), "no");
        // Not a record at all.
        assert!(each_line(b"nonsense", text_len, &mut |_| Ok(())).is_err());
    }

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
    fn a_record_that_expands_past_the_limit_is_refused() {
        // Small on disk, large once decompressed.
        let items = vec!["a".repeat(1000); 100];
        let payload = encode(&items).unwrap();
        assert!(payload.len() < 1000);
        let expanded = 100 * (1000 + 3) as u64;

        let (decoded, size) = decode_within::<String>(&payload, expanded).unwrap();
        assert_eq!((decoded, size), (items, expanded));
        let error = decode_within::<String>(&payload, expanded - 1).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("decoding limit"), "{error}");
    }

    #[test]
    fn a_record_compressed_with_a_larger_window_than_ours_is_refused() {
        // What another tool, or someone with a purpose, might write: a
        // window of 128 MiB, which a reader would have to allocate.
        let mut encoder = zstd::stream::Encoder::new(Vec::new(), LEVEL).unwrap();
        encoder
            .set_parameter(zstd::zstd_safe::CParameter::WindowLog(27))
            .unwrap();
        encoder.write_all(b"\"text\"\n").unwrap();
        let payload = encoder.finish().unwrap();

        let error = decode::<String>(&payload).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        // Nor is it read an item at a time, or checked through.
        let by_line = each_line(&payload, MAX_DECODED_BYTES, &mut |_| Ok(()));
        assert_eq!(by_line.unwrap_err().kind(), io::ErrorKind::InvalidData);
        let checked = check(&payload, MAX_DECODED_BYTES, &mut 0);
        assert_eq!(checked.unwrap_err().kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn a_record_is_checked_through_without_being_kept() {
        let payload = encode(&["one", "two"]).unwrap();
        let text_len = decompress(&payload, MAX_DECODED_BYTES).unwrap().len() as u64;

        let mut read_bytes = 5;
        check(&payload, text_len, &mut read_bytes).unwrap();
        assert_eq!(read_bytes, 5 + text_len);

        // Over the limit, and what was read is still counted.
        let mut read_bytes = 0;
        let over = check(&payload, text_len - 1, &mut read_bytes);
        assert_eq!(over.unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert_eq!(read_bytes, text_len);
        // Each byte of the record changed in turn: the check fails, by
        // the frame's own structure or by the checksum at its end, or
        // the text is what it was (a bit of the frame's header that
        // the text does not depend on).
        let text = decompress(&payload, MAX_DECODED_BYTES).unwrap();
        let mut found = 0;
        for at in 0..payload.len() {
            let mut damaged = payload.clone();
            damaged[at] ^= 0x04;
            match check(&damaged, MAX_DECODED_BYTES, &mut 0) {
                Ok(()) => assert_eq!(decompress(&damaged, MAX_DECODED_BYTES).unwrap(), text),
                Err(_) => found += 1,
            }
        }
        assert!(found >= payload.len() - 4, "{found} of {}", payload.len());
    }

    #[test]
    fn items_of_the_wrong_shape_are_invalid_data() {
        let payload = encode(&["text"]).unwrap();

        let error = decode::<u32>(&payload).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }
}
