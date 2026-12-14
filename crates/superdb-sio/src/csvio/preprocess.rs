//! Go's `sio/csvio/preprocess.go`: a reader in front of the CSV parser
//! that accepts fields only partly covered by quotes.  It removes the
//! quotes inside such a field and quotes the whole field instead, so
//! `field1,"field2" extra` reads as `field1,"field2 extra"`.

use std::io::{self, BufRead, Read};

use crate::util::{decode_rune, is_space};

pub struct Preprocess<R> {
    delimiter: u8,
    scanner: R,
    /// What's left of the last field after a read that couldn't take all
    /// of it.
    leftover: Vec<u8>,
    /// Set at the end of the input.
    eof: bool,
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
            eof: false,
        }
    }

    fn read_byte(&mut self) -> io::Result<Option<u8>> {
        let buf = self.scanner.fill_buf()?;
        let Some(&c) = buf.first() else {
            return Ok(None);
        };
        self.scanner.consume(1);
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
                // (port/DIVERGENCES.md).  Quote it as below.
                if hasstr {
                    scratch.insert(0, b'"');
                    scratch.push(b'"');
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
        while self.leftover.is_empty() && !self.eof {
            let (field, eof) = self.parse_field()?;
            self.leftover = field;
            self.eof = eof;
        }
        let n = self.leftover.len().min(b.len());
        b[..n].copy_from_slice(&self.leftover[..n]);
        self.leftover.drain(..n);
        Ok(n)
    }
}
