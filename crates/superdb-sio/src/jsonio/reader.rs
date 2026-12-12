//! Reading JSON as super-structured values (Go's `sio/jsonio/reader.go`).

use std::collections::VecDeque;
use std::io::Read;

use superdb::Value;

use super::Error;
use super::builder::Builder;
use super::mappaths::MapPaths;
use super::stream::{BytesTable, Stream};
use super::valreader::{count_newlines, first_non_whitespace_character};
use crate::sonic::visitor::preorder;

/// The default maximum number of values in a batch.
pub const DEFAULT_INPUT_CAP: usize = 10 * 1024;

/// Bounds the raw input bytes in a batch so that inputs with large values
/// don't produce huge batches.  Inputs with small values hit
/// `DEFAULT_INPUT_CAP` first.
pub const DEFAULT_BYTE_CAP: usize = 16 * 1024 * 1024;

#[derive(Clone, Debug, Default)]
pub struct ReaderOpts {
    /// Limits the raw input bytes in a batch (`-json.inputcapbytes`).  Zero
    /// means `DEFAULT_BYTE_CAP`.
    pub input_cap_bytes: usize,
    /// Causes objects that look like maps (see [`MapPaths`]) to be read as
    /// maps with string keys rather than as records (`-json.maps`).  Once
    /// the objects at a path are maps, they're maps in later batches too.
    pub maps: bool,
}

/// Reads a stream of JSON values (see [`super::ValReader`]) as
/// super-structured values.
///
/// The reader works in batches, as Go's does, which shows in two ways: an
/// error discards the values of its batch that precede it, and map
/// detection looks at a whole batch.  Go's reader also takes a projection
/// pushdown and parallel readers, which wait for the runtime.
pub struct Reader<R> {
    stream: Stream<R>,
    /// The paths whose objects are maps if `opts.maps` is set.
    maps: Option<MapPaths>,
    pending: VecDeque<Value>,
}

impl<R: Read> Reader<R> {
    /// Returns a reader that parses input in batches of at most `input_cap`
    /// values or about `opts.input_cap_bytes` bytes, whichever is reached
    /// first.  Zero means the default for either limit.
    pub fn new(r: R, input_cap: usize, opts: ReaderOpts) -> Reader<R> {
        let input_cap = if input_cap == 0 {
            DEFAULT_INPUT_CAP
        } else {
            input_cap
        };
        let byte_cap = if opts.input_cap_bytes == 0 {
            DEFAULT_BYTE_CAP
        } else {
            opts.input_cap_bytes
        };
        Reader {
            stream: Stream::new(r, input_cap, byte_cap),
            maps: opts.maps.then(MapPaths::default),
            pending: VecDeque::new(),
        }
    }

    /// Returns the next batch of values, or `None` at the end of the input
    /// (Go's `Pull`).
    pub fn pull(&mut self) -> Result<Option<Vec<Value>>, Error> {
        if !self.pending.is_empty() {
            return Ok(Some(self.pending.drain(..).collect()));
        }
        let Some((table, start)) = self.stream.next()? else {
            return Ok(None);
        };
        self.build(&table, start).map(Some)
    }

    /// Returns the next value, or `None` at the end of the input.
    pub fn read(&mut self) -> Result<Option<Value>, Error> {
        while self.pending.is_empty() {
            match self.pull()? {
                Some(batch) => self.pending.extend(batch),
                None => return Ok(None),
            }
        }
        Ok(self.pending.pop_front())
    }

    fn build(&mut self, table: &BytesTable, start: usize) -> Result<Vec<Value>, Error> {
        loop {
            let mut builder = Builder::new(self.maps.as_ref());
            for i in 0..table.len() {
                preorder(table.get(i), &mut builder)
                    .map_err(|err| preorder_err(i, start, table, err))?;
            }
            let Some(maps) = &self.maps else {
                return Ok(builder.into_values());
            };
            // If more objects look like maps, build the batch again with
            // them as maps.
            let mut maps = maps.clone();
            if !maps.detect(builder.stats().unwrap()) {
                return Ok(builder.into_values());
            }
            self.maps = Some(maps);
        }
    }
}

fn preorder_err(idx: usize, start: usize, table: &BytesTable, err: Error) -> Error {
    let b = &table.bytes;
    let off = table.offsets[idx];
    let mut line_num = start + count_newlines(&b[..off]);
    if let Some(i) = first_non_whitespace_character(&b[off..]) {
        line_num += count_newlines(&b[off..off + i]);
    }
    Error::new(format!("line {line_num}: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_all(input: &[u8], maps: bool) -> Result<Vec<Value>, String> {
        let opts = ReaderOpts {
            maps,
            ..Default::default()
        };
        let mut r = Reader::new(input, 0, opts);
        let mut vals = Vec::new();
        while let Some(v) = r.read().map_err(|e| e.to_string())? {
            vals.push(v);
        }
        Ok(vals)
    }

    /// An object with keys `prefix0` to `prefix63` and then `extra`.
    fn object(prefix: &str, extra: &[&[u8]]) -> Vec<u8> {
        let mut b = b"{".to_vec();
        for i in 0..64 {
            b.extend_from_slice(format!("\"{prefix}{i}\":{i},").as_bytes());
        }
        for k in extra {
            b.push(b'"');
            b.extend_from_slice(k);
            b.extend_from_slice(b"\":0,");
        }
        b.pop();
        b.extend_from_slice(b"}\n");
        b
    }

    // Keys that differ only in invalid UTF-8 are distinct in Go, but both
    // become U+FFFD here, so they're duplicates.
    #[test]
    fn invalid_utf8_keys_collide() {
        assert_eq!(
            read_all(b"{\"\xff\":1,\"\xfe\":2}", false),
            Err("line 1: duplicate field \"\\xfe\"".to_string())
        );
        assert_eq!(
            read_all(b"{\"a\xff\":1,\"a\xef\xbf\xbd\":2}", false),
            Err("line 1: duplicate field \"a\u{fffd}\"".to_string())
        );
        let mut input = object("a", &[]);
        input.extend(object("b", &[b"\xfe", b"\xfd"]));
        assert_eq!(
            read_all(&input, true),
            Err("line 2: duplicate field \"\\xfd\"".to_string())
        );
    }

    // Map entries are sorted by their keys as converted: U+FFFD (three
    // bytes) after the two-byte "ab", where the raw "\xff" (one byte) would
    // sort first.
    #[test]
    fn map_sorted_by_converted_keys() {
        let mut input = object("a", &[b"\xff", b"ab"]);
        input.extend(object("b", &[]));
        let vals = read_all(&input, true).unwrap();
        let Value::Map(_, _, entries) = &vals[0] else {
            panic!("not a map: {:?}", vals[0]);
        };
        let keys: Vec<&str> = entries
            .iter()
            .map(|(k, _)| match k {
                Value::String(s) => s.as_str(),
                k => panic!("key {k:?}"),
            })
            .collect();
        assert_eq!(keys.len(), 66);
        assert_eq!(&keys[..2], ["a0", "a1"]);
        assert_eq!(keys[10], "ab");
        assert_eq!(keys[65], "\u{fffd}");
    }

    // Go (sonic) misreads these top-level strings; see port/DIVERGENCES.md.
    #[test]
    fn strings_on_64_byte_boundaries() {
        // The second string's quote and 64 y's end the 512 KiB buffer.
        let first = "x".repeat(524_220);
        let second = "y".repeat(64) + "tail";
        let input = format!("\"{first}\"\n\"{second}\"\n1\n");
        assert_eq!(
            read_all(input.as_bytes(), false),
            Ok(vec![
                Value::String(first),
                Value::String(second),
                Value::Int64(1)
            ])
        );
        let input = format!("\"{}", "z".repeat(64));
        assert_eq!(
            read_all(input.as_bytes(), false),
            Err("line 1: invalid JSON value".to_string())
        );
    }
}
