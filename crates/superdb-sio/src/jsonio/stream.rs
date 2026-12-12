//! Batching the values of a JSON stream (Go's `sio/jsonio/stream.go`).
//!
//! Go reads batches in a goroutine so that parsing overlaps reading.  The
//! Rust reader is synchronous, so the stream reads each batch when the
//! reader asks for it.

use std::io::{self, Read};

use super::valreader::ValReader;

/// The raw bytes of a batch of values (Go's `vector.BytesTable` as the
/// stream uses it): value `i` is `bytes[offsets[i]..offsets[i+1]]`.
#[derive(Default)]
pub(crate) struct BytesTable {
    pub bytes: Vec<u8>,
    pub offsets: Vec<usize>,
}

impl BytesTable {
    fn new() -> BytesTable {
        BytesTable {
            bytes: Vec::new(),
            offsets: vec![0],
        }
    }

    pub fn len(&self) -> usize {
        self.offsets.len() - 1
    }

    pub fn get(&self, i: usize) -> &[u8] {
        &self.bytes[self.offsets[i]..self.offsets[i + 1]]
    }

    fn append(&mut self, b: &[u8]) {
        self.bytes.extend_from_slice(b);
        self.offsets.push(self.bytes.len());
    }
}

pub(crate) struct Stream<R> {
    r: ValReader<R>,
    input_cap: usize,
    byte_cap: usize,
    done: bool,
}

impl<R: Read> Stream<R> {
    pub fn new(r: R, input_cap: usize, byte_cap: usize) -> Stream<R> {
        Stream {
            r: ValReader::new(r),
            input_cap,
            byte_cap,
            done: false,
        }
    }

    /// Returns the next batch and the line number of its first value, or
    /// `None` at the end of the input.  After an error, the stream ends.
    pub fn next(&mut self) -> io::Result<Option<(BytesTable, usize)>> {
        if self.done {
            return Ok(None);
        }
        let result = read_batch(&mut self.r, self.input_cap, self.byte_cap);
        if !matches!(result, Ok(Some(_))) {
            self.done = true;
        }
        result
    }
}

/// Reads values from `r` until the batch holds `input_cap` values or at
/// least `byte_cap` bytes, whichever comes first.  A batch always holds at
/// least one value so a value larger than `byte_cap` is still read.  As in
/// Go, an error discards the values read before it in the batch.
fn read_batch<R: Read>(
    r: &mut ValReader<R>,
    input_cap: usize,
    byte_cap: usize,
) -> io::Result<Option<(BytesTable, usize)>> {
    let mut t = BytesTable::new();
    let start = r.line_number();
    for _ in 0..input_cap {
        let Some(b) = r.next()? else { break };
        t.append(b);
        if t.bytes.len() >= byte_cap {
            break;
        }
    }
    if t.len() == 0 {
        return Ok(None);
    }
    Ok(Some((t, start)))
}
