//! Lines of text (Go's `sio/lineio`).

use std::io::{BufRead, Read, Write};

use superdb::Value;

use crate::Error;

/// The longest line the reader accepts (Go's scanner buffer limit).
pub const MAX_LINE_SIZE: usize = 25 * 1024 * 1024;

/// Reads each line of its input as a string (Go's `lineio.Reader`).  A
/// line ends at "\n", and a "\r" before it is dropped.  Invalid UTF-8 is
/// replaced with U+FFFD, since a string value must be valid UTF-8 here
/// (Go keeps the bytes).
pub struct Reader<R> {
    reader: R,
    line: Vec<u8>,
}

impl<R: BufRead> Reader<R> {
    pub fn new(reader: R) -> Reader<R> {
        Reader {
            reader,
            line: Vec::new(),
        }
    }
}

impl<R: BufRead> crate::Reader for Reader<R> {
    fn read(&mut self) -> Result<Option<Value>, Error> {
        self.line.clear();
        let n = Read::by_ref(&mut self.reader)
            .take(MAX_LINE_SIZE as u64 + 1)
            .read_until(b'\n', &mut self.line)?;
        if n == 0 {
            return Ok(None);
        }
        if self.line.last() == Some(&b'\n') {
            self.line.pop();
        } else if self.line.len() > MAX_LINE_SIZE {
            // Go's bufio.ErrTooLong.
            return Err(Error::new("bufio.Scanner: token too long"));
        }
        if self.line.last() == Some(&b'\r') {
            self.line.pop();
        }
        Ok(Some(Value::String(
            String::from_utf8_lossy(&self.line).into_owned(),
        )))
    }
}

/// Writes each value on a line of its own: a string as its text and any
/// other value as SUP (Go's `lineio.Writer`).
pub struct Writer<W: Write> {
    writer: W,
}

impl<W: Write> Writer<W> {
    pub fn new(writer: W) -> Writer<W> {
        Writer { writer }
    }

    /// Returns the underlying writer.
    pub fn into_inner(self) -> W {
        self.writer
    }
}

impl<W: Write> crate::Writer for Writer<W> {
    fn write(&mut self, val: &Value) -> Result<(), Error> {
        // Go checks TypeUnder, which looks through named types only.
        match crate::flatten::under_named(val) {
            Value::String(s) => writeln!(self.writer, "{s}")?,
            _ => writeln!(self.writer, "{}", superdb::sup::format_value(val))?,
        }
        Ok(())
    }

    fn close(&mut self) -> Result<(), Error> {
        self.writer.flush()?;
        Ok(())
    }
}
