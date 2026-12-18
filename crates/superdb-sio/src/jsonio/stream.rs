//! Batching the values of a JSON stream (Go's `sio/jsonio/stream.go`).
//!
//! Go reads batches in a goroutine so that parsing overlaps reading.  The
//! stream reads each batch when it's asked for one: the runtime's reader
//! asks on a thread of its own, as Go does, and [`super::Reader`] as it
//! reads.

use std::io::{self, Read};

use super::valreader::ValReader;

/// The raw bytes of a batch of values (Go's `vector.BytesTable` as the
/// stream uses it): value `i` is `bytes[offsets[i]..offsets[i+1]]`.
#[derive(Default)]
pub struct BytesTable {
    pub bytes: Vec<u8>,
    pub offsets: Vec<usize>,
}

impl BytesTable {
    /// A table with room for about `bytes` bytes of values.
    fn with_capacity(bytes: usize) -> BytesTable {
        BytesTable {
            bytes: Vec::with_capacity(bytes),
            offsets: vec![0],
        }
    }

    pub fn len(&self) -> usize {
        self.offsets.len() - 1
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn get(&self, i: usize) -> &[u8] {
        &self.bytes[self.offsets[i]..self.offsets[i + 1]]
    }

    fn append(&mut self, b: &[u8]) {
        self.bytes.extend_from_slice(b);
        self.offsets.push(self.bytes.len());
    }
}

/// A batch of values read by [`Stream`].
pub struct Batch {
    pub table: BytesTable,
    /// The line number of the start of `table` (of the whitespace before
    /// its first value).  Go uses the line of the first value, which counts
    /// newlines before it only when they're in the read buffer.
    pub start: usize,
    /// The error that ended the batch, after the values in `table`.  (Go
    /// discards the batch's values with the error; see
    /// port/DIVERGENCES.md.)
    pub err: Option<io::Error>,
}

/// The values of a JSON stream in batches (Go's `stream`).
pub struct Stream<R> {
    r: ValReader<R>,
    input_cap: usize,
    byte_cap: usize,
    done: bool,
    /// The size of the last batch, which the next is likely near.
    last_size: usize,
    /// Tables of batches that were used and given back (see
    /// [`Stream::recycle`]), for the next batches.
    spares: Vec<BytesTable>,
}

impl<R: Read> Stream<R> {
    /// A stream of batches of at most `input_cap` values or at least
    /// `byte_cap` bytes, whichever comes first.
    pub fn new(r: R, input_cap: usize, byte_cap: usize) -> Stream<R> {
        Stream {
            r: ValReader::new(r),
            input_cap,
            byte_cap,
            done: false,
            last_size: 0,
            spares: Vec::new(),
        }
    }

    /// Gives back the table of a batch that was used, so a later batch
    /// reuses its memory.  A reader whose batches are used on other
    /// threads gives them back to the thread that reads, which saves
    /// allocating and freeing a buffer of up to the byte cap a batch:
    /// across threads, the allocator holds freed memory for a while, and
    /// that was much of the memory the reader used.
    pub fn recycle(&mut self, mut table: BytesTable) {
        if self.spares.len() < MAX_SPARES {
            table.bytes.clear();
            table.offsets.clear();
            table.offsets.push(0);
            self.spares.push(table);
        }
    }
}

/// The most tables [`Stream::recycle`] keeps.
const MAX_SPARES: usize = 8;

impl<R: Read> Stream<R> {
    /// Like [`next`](Iterator::next), but returns a batch only of the values
    /// whose bytes are read already, or `None` if the next value's aren't
    /// (or the input ended), so this never waits for the input.
    pub fn next_buffered(&mut self) -> Option<Batch> {
        self.next_batch(false)
    }

    fn next_batch(&mut self, may_fill: bool) -> Option<Batch> {
        if self.done {
            return None;
        }
        // Room for a little more than the last batch saves growing the
        // table (and copying it) as it fills.
        let cap = (self.last_size + self.last_size / 8).min(self.byte_cap + self.byte_cap / 8);
        let table = match self.spares.pop() {
            Some(mut t) => {
                t.bytes.reserve(cap);
                t
            }
            None => BytesTable::with_capacity(cap),
        };
        let batch = read_batch(&mut self.r, self.input_cap, self.byte_cap, table, may_fill);
        match &batch {
            Some(b) => {
                self.last_size = b.table.bytes.len();
                if b.err.is_some() {
                    self.done = true;
                }
            }
            // Without filling, no value doesn't mean the end.
            None if may_fill => self.done = true,
            None => {}
        }
        batch
    }
}

impl<R: Read> Iterator for Stream<R> {
    type Item = Batch;

    /// Returns the next batch, or `None` at the end of the input.  After a
    /// batch with an error, the stream ends.
    fn next(&mut self) -> Option<Batch> {
        self.next_batch(true)
    }
}

/// Reads values from `r` until the batch holds `input_cap` values or at
/// least `byte_cap` bytes, whichever comes first, or until an error.  A
/// batch always holds at least one value or an error so a value larger
/// than `byte_cap` is still read.  The values go in `table`, which is
/// empty.  Unless `may_fill`, only values in `r`'s buffer are read.
fn read_batch<R: Read>(
    r: &mut ValReader<R>,
    input_cap: usize,
    byte_cap: usize,
    mut table: BytesTable,
    may_fill: bool,
) -> Option<Batch> {
    let start = r.position_line();
    let mut err = None;
    for _ in 0..input_cap {
        let next = if may_fill {
            r.next()
        } else {
            r.next_buffered()
        };
        match next {
            Ok(Some(b)) => table.append(b),
            Ok(None) => break,
            Err(e) => {
                err = Some(e);
                break;
            }
        }
        if table.bytes.len() >= byte_cap {
            break;
        }
    }
    if table.is_empty() && err.is_none() {
        return None;
    }
    Some(Batch { table, start, err })
}
