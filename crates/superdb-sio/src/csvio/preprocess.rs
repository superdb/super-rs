//! Go's `sio/csvio/preprocess.go`: a reader in front of the CSV parser
//! that accepts fields only partly covered by quotes.  It removes the
//! quotes inside such a field and quotes the whole field instead, so
//! `field1,"field2" extra` reads as `field1,"field2 extra"`.

use std::io::{self, BufRead, Read};

use crate::util::{decode_rune, is_space};

/// The longest line the preprocessor reads, as the Zeek reader's
/// (`zeekio::MAX_LINE_SIZE`): a line of this many bytes or more, newline
/// not counted, fails with "line N: line too long", as Zeek's does.
/// Go's has no limit, so an endless input without a newline, such as
/// /dev/zero, is read forever (port/DIVERGENCES.md).
pub const MAX_LINE_SIZE: usize = crate::zeekio::MAX_LINE_SIZE;

pub struct Preprocess<R> {
    delimiter: u8,
    scanner: R,
    /// The last field, of which `leftover[pos..]` is still to be read.
    leftover: Vec<u8>,
    pos: usize,
    /// Set at the end of the input.
    eof: bool,
    /// The bytes read since the last newline, and the newlines read.
    line_len: usize,
    lines: usize,
}

impl<R: BufRead> Preprocess<R> {
    /// `delimiter` is the field delimiter.  Go compares it with each byte,
    /// so only a delimiter of one byte (an ASCII character) is found.
    pub fn new(scanner: R, delimiter: char) -> Preprocess<R> {
        Preprocess {
            // A delimiter that isn't ASCII never matches a byte, as in Go.
            delimiter: if delimiter.is_ascii() {
                delimiter as u8
            } else {
                0x80
            },
            scanner,
            leftover: Vec::new(),
            pos: 0,
            eof: false,
            line_len: 0,
            lines: 0,
        }
    }

    fn read_byte(&mut self) -> io::Result<Option<u8>> {
        let buf = self.scanner.fill_buf()?;
        let Some(&c) = buf.first() else {
            return Ok(None);
        };
        self.scanner.consume(1);
        if c == b'\n' {
            self.line_len = 0;
            self.lines += 1;
        } else {
            self.line_len += 1;
            if self.line_len >= MAX_LINE_SIZE {
                return Err(io::Error::other(format!(
                    "line {}: line too long",
                    self.lines + 1
                )));
            }
        }
        Ok(Some(c))
    }

    fn peek_byte(&mut self) -> io::Result<Option<u8>> {
        Ok(self.scanner.fill_buf()?.first().copied())
    }

    /// Go's `parseField`: the next field with the delimiter or newline that
    /// ends it, and whether the input ended.
    fn parse_field(&mut self) -> io::Result<(Vec<u8>, bool)> {
        let mut hasstr = false;
        let mut scratch = Vec::new();
        loop {
            let Some(c) = self.read_byte()? else {
                // Go returns the field as it is at the end of the input,
                // without quoting it, even if it had quotes, so that a
                // delimiter inside them splits the field
                // (port/DIVERGENCES.md).  Quote it as below, leaving a
                // final "\r" outside the quotes, where the CSV reader
                // drops it at the end of the input, as it does Go's.
                if hasstr {
                    let cr = scratch.last() == Some(&b'\r');
                    if cr {
                        scratch.pop();
                    }
                    scratch.insert(0, b'"');
                    scratch.push(b'"');
                    if cr {
                        scratch.push(b'\r');
                    }
                }
                return Ok((scratch, true));
            };
            let mut eof = false;
            if c == b'"' {
                if !hasstr {
                    // Space before the opening quote isn't part of the
                    // field.
                    let i = first_non_space(&scratch);
                    scratch.drain(..i);
                }
                hasstr = true;
                let s;
                (s, eof) = self.parse_string()?;
                scratch.extend_from_slice(&s);
                if !eof {
                    continue;
                }
            }
            if c == self.delimiter || c == b'\n' || eof {
                let mut ending: Vec<u8> = if eof { Vec::new() } else { vec![c] };
                if hasstr {
                    // Go moves a "\r" at the end of the field after it, as
                    // part of the line ending, even before a delimiter,
                    // which turns the delimiter into "\r\n" and so ends
                    // the record (port/DIVERGENCES.md).  Do it only at the
                    // end of a line.
                    if (c == b'\n' || eof) && scratch.last() == Some(&b'\r') {
                        ending = b"\r\n".to_vec();
                        scratch.pop();
                    }
                    scratch.insert(0, b'"');
                    scratch.push(b'"');
                }
                scratch.extend_from_slice(&ending);
                return Ok((scratch, eof));
            }
            scratch.push(c);
        }
    }

    /// Go's `parseString`: the text of a quoted string after its opening
    /// quote, keeping doubled quotes, and whether the input ended.
    fn parse_string(&mut self) -> io::Result<(Vec<u8>, bool)> {
        let mut s = Vec::new();
        loop {
            let Some(c) = self.read_byte()? else {
                return Ok((s, true));
            };
            if c == b'"' {
                match self.peek_byte()? {
                    None => {
                        return Ok((s, true));
                    }
                    Some(b'"') => {
                        self.read_byte()?;
                        s.extend_from_slice(b"\"\"");
                        continue;
                    }
                    Some(_) => return Ok((s, false)),
                }
            }
            s.push(c);
        }
    }
}

/// The index of the first rune of `b` that isn't a space (Go's
/// `bytes.TrimLeftFunc(b, unicode.IsSpace)`).
fn first_non_space(b: &[u8]) -> usize {
    let mut i = 0;
    while i < b.len() {
        let (r, n) = decode_rune(&b[i..]);
        if !is_space(r.unwrap_or(char::REPLACEMENT_CHARACTER)) {
            break;
        }
        i += n;
    }
    i
}

impl<R: BufRead> Read for Preprocess<R> {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        while self.pos == self.leftover.len() && !self.eof {
            let (field, eof) = self.parse_field()?;
            self.leftover = field;
            self.pos = 0;
            self.eof = eof;
        }
        let rest = &self.leftover[self.pos..];
        let n = rest.len().min(b.len());
        b[..n].copy_from_slice(&rest[..n]);
        self.pos += n;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An input that never ends and has no newline, as /dev/zero.
    struct Zeros;

    impl Read for Zeros {
        fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
            b.fill(0);
            Ok(b.len())
        }
    }

    /// A line of MAX_LINE_SIZE bytes fails, quickly, rather than being
    /// read forever; a line one byte shorter reads, and the line number
    /// counts the lines before it.
    #[test]
    fn line_too_long() {
        let read = |input: Box<dyn Read>| {
            let mut out = Vec::new();
            Preprocess::new(io::BufReader::new(input), ',')
                .read_to_end(&mut out)
                .map(|_| out.len())
                .map_err(|e| e.to_string())
        };
        assert_eq!(read(Box::new(Zeros)), Err("line 1: line too long".into()));
        let quoted = io::Cursor::new(b"a\nb\n\"".to_vec()).chain(Zeros);
        assert_eq!(read(Box::new(quoted)), Err("line 3: line too long".into()));
        let mut ok = vec![b'x'; MAX_LINE_SIZE - 1];
        ok.push(b'\n');
        assert_eq!(read(Box::new(io::Cursor::new(ok))), Ok(MAX_LINE_SIZE));
        let long = io::Cursor::new(vec![b'x'; MAX_LINE_SIZE]);
        assert_eq!(read(Box::new(long)), Err("line 1: line too long".into()));
    }

    fn preprocess(input: &str) -> String {
        let mut out = String::new();
        Preprocess::new(input.as_bytes(), ',')
            .read_to_string(&mut out)
            .unwrap();
        out
    }

    #[test]
    fn quotes_partly_quoted_fields() {
        assert_eq!(preprocess("a,\"b\" c\n"), "a,\"b c\"\n");
        assert_eq!(preprocess("a,\"b\"\r\n"), "a,\"b\"\r\n");
        // At the end of the input (port/DIVERGENCES.md).
        assert_eq!(preprocess("1,\"x,y\" z"), "1,\"x,y z\"");
        // A final "\r" stays outside the quotes.
        assert_eq!(preprocess("l\n\"x\"y\r"), "l\n\"xy\"\r");
        assert_eq!(preprocess("l\n\"\"\r"), "l\n\"\"\r");
    }
}
