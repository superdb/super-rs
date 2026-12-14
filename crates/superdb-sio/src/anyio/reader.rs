//! Readers by format name and format detection (Go's
//! `sio/anyio/{reader,lookup,bom,gzip}.go`).

use std::io::{Cursor, Read};
use std::sync::Arc;

use superdb::{Context, Value};

use crate::util::go_quote;
use crate::{Error, Reader, csvio, jsonio, lineio, supio, zeekio};

const UTF8_BOM: &[u8] = b"\xef\xbb\xbf";

/// An input held in memory, from an offset on.  It's cheap to clone.
#[derive(Clone)]
pub struct Input {
    data: Arc<Vec<u8>>,
    start: usize,
}

impl Input {
    pub fn new(data: Arc<Vec<u8>>) -> Input {
        Input { data, start: 0 }
    }

    /// The input's bytes.
    pub fn bytes(&self) -> &[u8] {
        &self.data[self.start..]
    }

    /// The input without its first `n` bytes.
    fn skip(&self, n: usize) -> Input {
        Input {
            data: self.data.clone(),
            start: self.start + n,
        }
    }

    /// The input without a leading UTF-8 byte order mark (Go's `SkipBOM`).
    fn skip_bom(&self) -> Input {
        if self.bytes().starts_with(UTF8_BOM) {
            self.skip(UTF8_BOM.len())
        } else {
            self.clone()
        }
    }

    /// A reader of the input's bytes.
    fn reader(&self) -> Cursor<Input> {
        Cursor::new(self.clone())
    }
}

impl AsRef<[u8]> for Input {
    fn as_ref(&self) -> &[u8] {
        self.bytes()
    }
}

/// The options of a reader (Go's `anyio.ReaderOpts`, without the
/// projection pushdown, progress, and parallelism, which the runtime
/// handles).
#[derive(Clone, Debug)]
pub struct ReaderOpts {
    /// The format name (`-i`): "auto" to detect it, or one of "arrows",
    /// "bsup", "csv", "json", "line", "parquet", "sup", "tsv" and "zeek".
    pub format: String,
    pub csv: csvio::ReaderOpts,
    /// Limits the values in a batch of JSON input (`-inputcap`).  Zero is
    /// the default.
    pub input_cap: usize,
    pub json: jsonio::ReaderOpts,
}

impl Default for ReaderOpts {
    fn default() -> ReaderOpts {
        ReaderOpts {
            format: "auto".into(),
            csv: csvio::ReaderOpts::default(),
            input_cap: 0,
            json: jsonio::ReaderOpts::default(),
        }
    }
}

/// A reader of an input in memory, which owns it.
pub type BoxReader = Box<dyn Reader>;

/// Go's `GzipReader`: the decompressed input if `input` is gzipped (if it
/// starts with a valid gzip header), else `input`.  Go decompresses as it
/// reads, so a decompression error ends the input after the values
/// before it; here it's reported at once, with the message of Rust's
/// `flate2` rather than Go's.
pub fn gunzip(input: Input) -> Result<Input, Error> {
    let b = input.bytes();
    if !b.starts_with(&[0x1f, 0x8b]) || !valid_gzip_header(b) {
        return Ok(input);
    }
    let mut out = Vec::new();
    flate2::read::MultiGzDecoder::new(b)
        .read_to_end(&mut out)
        .map_err(|e| Error::new(format!("gzip: {e}")))?;
    Ok(Input::new(Arc::new(out)))
}

/// Whether `b` starts with a gzip header Go's `gzip.NewReader` accepts:
/// the magic, the deflate method, and no reserved flags, with the
/// optional fields complete.
fn valid_gzip_header(b: &[u8]) -> bool {
    if b.len() < 10 || b[0] != 0x1f || b[1] != 0x8b || b[2] != 8 || b[3] & 0xe0 != 0 {
        return false;
    }
    let flags = b[3];
    let mut i = 10;
    if flags & 0x04 != 0 {
        // FEXTRA
        if b.len() < i + 2 {
            return false;
        }
        i += 2 + usize::from(u16::from_le_bytes([b[i], b[i + 1]]));
    }
    for flag in [0x08, 0x10] {
        // FNAME and FCOMMENT, each ending with a zero byte.
        if flags & flag != 0 {
            match b.get(i..).and_then(|r| r.iter().position(|&c| c == 0)) {
                Some(n) => i += n + 1,
                None => return false,
            }
        }
    }
    if flags & 0x02 != 0 {
        // FHCRC
        i += 2;
    }
    b.len() >= i
}

/// Go's `anyio.NewReader`: a reader of `input` in `opts.format`, or, if
/// that's "auto", in the format detected.  Types are created in `sctx`
/// (except by the JSON reader, which has a context of its own).
pub fn new_reader(sctx: &Context, input: Input, opts: &ReaderOpts) -> Result<BoxReader, Error> {
    if opts.format.is_empty() {
        return Err(Error::new("file format required"));
    }
    if opts.format != "auto" {
        return lookup_reader(sctx, input, opts);
    }
    detect(sctx, input, opts)
}

/// Go's `lookupReader`.
fn lookup_reader(sctx: &Context, input: Input, opts: &ReaderOpts) -> Result<BoxReader, Error> {
    let text = || input.skip_bom();
    Ok(match opts.format.as_str() {
        "bsup" => Box::new(BsupReader::new(sctx, input)),
        "csv" => Box::new(csvio::Reader::new(sctx, text().reader(), opts.csv)),
        "json" => Box::new(json_reader(text(), opts)),
        "line" => Box::new(lineio::Reader::new(text().reader())),
        "sup" => Box::new(SupReader::new(sctx, text())),
        "tsv" => Box::new(csvio::Reader::new(
            sctx,
            text().reader(),
            csvio::ReaderOpts { delim: '\t' },
        )),
        "zeek" => Box::new(zeekio::Reader::new(sctx, text().reader())),
        "arrows" | "parquet" => {
            return Err(Error::unsupported(format!("{} input", opts.format)));
        }
        f => return Err(Error::new(format!("no such format: \"{f}\""))),
    })
}

fn json_reader(input: Input, opts: &ReaderOpts) -> jsonio::Reader<Cursor<Input>> {
    jsonio::Reader::new(input.reader(), opts.input_cap, opts.json.clone())
}

/// Go's format detection, which tries bsup, parquet, arrows, zeek, JSON,
/// SUP, CSV and TSV, in that order, and fails with each format's error
/// if none matches.  Parquet and Arrow aren't ported: an input Go might
/// read as one of them is an error.
fn detect(sctx: &Context, input: Input, opts: &ReaderOpts) -> Result<BoxReader, Error> {
    let b = input.bytes();
    let bsup_err = match probe_bsup(b) {
        Ok(()) => return Ok(Box::new(BsupReader::new(sctx, input))),
        Err(e) => format!("bsup: {e}"),
    };
    let parquet_err = match read_full(b, 4) {
        Err(e) => format!("parquet: {e}"),
        Ok(magic) if magic == b"PAR1" || magic == b"PARE" => {
            return Err(Error::unsupported("parquet input"));
        }
        Ok(_) => "parquet: invalid header".to_string(),
    };
    let arrows_err = match arrows_schema_length(b) {
        Err(e) => format!("arrows: {e}"),
        Ok(n) if n > 1_048_576 => "arrows: schema message length exceeds 1 MiB".into(),
        // Go tries to read an Arrow stream here; an input whose first
        // bytes give a schema length this small is very likely one.
        Ok(_) => {
            return Err(Error::unsupported("arrows input"));
        }
    };
    // The remaining formats are text, which may begin with a byte order
    // mark.
    let input = input.skip_bom();
    let zeek_err = match matches(zeekio::Reader::new(&Context::new(), input.reader())) {
        Ok(()) => return Ok(Box::new(zeekio::Reader::new(sctx, input.reader()))),
        Err(e) => format!("zeek: {e}"),
    };
    // JSON comes before SUP because the JSON reader is faster than the SUP
    // reader.  The number of values wanted is greater than one for the
    // sake of tests.
    let json_err = match is_json_stream(input.bytes(), 10) {
        Ok(()) => return Ok(Box::new(json_reader(input, opts))),
        Err(e) => format!("json: {e}"),
    };
    let sup_err = match matches(SupReader::new(&Context::new(), input.clone())) {
        Ok(()) => return Ok(Box::new(SupReader::new(sctx, input))),
        Err(e) => format!("sup: {e}"),
    };
    let csv_err = match is_csv_stream(input.clone(), ',', "csv") {
        Ok(()) => {
            return Ok(Box::new(csvio::Reader::new(
                sctx,
                input.reader(),
                csvio::ReaderOpts { delim: ',' },
            )));
        }
        Err(e) => e,
    };
    let tsv_err = match is_csv_stream(input.clone(), '\t', "tsv") {
        Ok(()) => {
            return Ok(Box::new(csvio::Reader::new(
                sctx,
                input.reader(),
                csvio::ReaderOpts { delim: '\t' },
            )));
        }
        Err(e) => e,
    };
    let line_err = "line: auto-detection not supported".to_string();
    let mut msg = String::from("format detection error");
    for e in [
        arrows_err,
        bsup_err,
        csv_err,
        json_err,
        line_err,
        parquet_err,
        sup_err,
        tsv_err,
        zeek_err,
    ] {
        msg.push_str("\n\t");
        msg.push_str(&e);
    }
    Err(Error::new(msg))
}

/// Go's `io.ReadFull` of `n` bytes, with its errors.
fn read_full(b: &[u8], n: usize) -> Result<&[u8], &'static str> {
    if b.is_empty() {
        Err("EOF")
    } else if b.len() < n {
        Err("unexpected EOF")
    } else {
        Ok(&b[..n])
    }
}

/// Go's `bsup.Probe`: an input is BSUP if it's empty or begins with the
/// header of a row, control, or column frame with the current version and
/// sizes within Go's limits.
fn probe_bsup(b: &[u8]) -> Result<(), String> {
    if b.is_empty() {
        return Ok(());
    }
    if b.len() < 4 {
        return Err("short file".into());
    }
    // Each header's size and the (name, offset, limit) of each of its
    // size fields, which Go's header check methods test in this order.
    let (size, fields): (usize, &[(&str, usize, u64)]) = match &b[..4] {
        b"SUPS" => (
            38,
            &[
                ("super footer", 6, MAX_META_SIZE),
                ("footer fused types", 14, MAX_META_SIZE),
                ("footer zone maps", 22, MAX_META_SIZE),
                ("super frame", 30, MAX_SUPER_FRAME_SIZE),
            ],
        ),
        b"SUPC" => (
            42,
            &[
                ("column frame", 6, MAX_FRAME_SIZE),
                ("vector typedefs section", 18, MAX_META_SIZE),
                ("locators section", 26, MAX_META_SIZE),
                ("typedefs section", 34, MAX_META_SIZE),
            ],
        ),
        b"SUPR" | b"SUPX" => (
            26,
            &[
                ("row frame", 6, MAX_FRAME_SIZE),
                ("typedefs section", 18, MAX_META_SIZE),
            ],
        ),
        magic => {
            return Err(format!(
                "unknown header magic: {}",
                superdb::sup::quoted_string(&String::from_utf8_lossy(magic))
            ));
        }
    };
    if b.len() < size {
        return Err("short file".into());
    }
    // Go's checkVersion: a version is two little-endian bytes holding the
    // major version in the upper 6 bits and the minor in the lower 10.
    let v = u16::from_le_bytes([b[4], b[5]]);
    let (major, minor) = (v >> 10, v & 0x3ff);
    let (want_major, want_minor) = (
        u16::from(superdb::bsup::VERSION_MAJOR),
        superdb::bsup::VERSION_MINOR,
    );
    if major != want_major || (want_major == 0 && minor != want_minor) {
        return Err(format!(
            "version mismatch: expected {want_major}.{want_minor}, found {major}.{minor}"
        ));
    }
    // Go's checkSize, which converts the size to an int first, so a size
    // of 2^63 or more is negative.
    for &(what, off, max) in fields {
        let size = u64::from_le_bytes(b[off..off + 8].try_into().unwrap()) as i64;
        if size < 0 || size as u64 > max {
            return Err(format!(
                "out-of-range value: {what}: found {size}, max {max}"
            ));
        }
    }
    if &b[..4] == b"SUPS" {
        return Err("file cannot begin with a super footer".into());
    }
    Ok(())
}

/// Go's `bsup.MaxMetaSize`, `MaxFrameSize` and `MaxSuperFrameSize`.
const MAX_META_SIZE: u64 = 100 * 1024 * 1024;
const MAX_FRAME_SIZE: u64 = 2 * 1024 * 1024 * 1024;
const MAX_SUPER_FRAME_SIZE: u64 = 256 * MAX_FRAME_SIZE;
/// The schema message length at the start of an Arrow IPC stream, after
/// the continuation indicator (0xffffffff) that streams from Arrow 0.15.0
/// on begin with (Go's `isArrowStream`).
fn arrows_schema_length(b: &[u8]) -> Result<u32, &'static str> {
    let mut buf = read_full(b, 4)?;
    if buf == b"\xff\xff\xff\xff" {
        buf = read_full(&b[4..], 4)?;
    }
    Ok(u32::from_le_bytes(buf.try_into().unwrap()))
}

/// Go's `match(r, name, 1)`: whether the first value reads (or the input
/// has none).
fn matches(mut r: impl Reader) -> Result<(), Error> {
    r.read().map(|_| ())
}

/// Go's `isJSONStream`: whether the first `want` values of `b` (or all of
/// them, if fewer) are JSON.
fn is_json_stream(b: &[u8], want: usize) -> Result<(), Error> {
    let mut r = jsonio::ValReader::new(b);
    for _ in 0..want {
        match r.next() {
            Ok(Some(_)) => {}
            Ok(None) => return Ok(()),
            Err(e) => return Err(Error::from(e)),
        }
    }
    Ok(())
}

/// Go's `isCSVStream`: whether the first line has the delimiter and the
/// first record reads.  Go reads the first line with `ReadSlice('\n')`,
/// so an input of one line without a newline isn't detected.
fn is_csv_stream(input: Input, delim: char, name: &str) -> Result<(), String> {
    let b = input.bytes();
    let Some(nl) = b.iter().position(|&c| c == b'\n') else {
        return Err(format!("{name}: line 1: EOF"));
    };
    let mut d = [0u8; 4];
    if !contains(&b[..=nl], delim.encode_utf8(&mut d).as_bytes()) {
        return Err(format!(
            "{name}: line 1: delimiter {} not found",
            go_quote_rune(delim)
        ));
    }
    matches(csvio::Reader::new(
        &Context::new(),
        input.reader(),
        csvio::ReaderOpts { delim },
    ))
    .map_err(|e| format!("{name}: {e}"))
}

fn contains(b: &[u8], pat: &[u8]) -> bool {
    b.windows(pat.len()).any(|w| w == pat)
}

/// Go's `%q` of a rune.
fn go_quote_rune(c: char) -> String {
    let mut s = String::new();
    s.push(c);
    let q = go_quote(s.as_bytes());
    let inner = &q[1..q.len() - 1];
    let inner = match inner {
        "'" => "\\'",
        "\\\"" => "\"",
        s => s,
    };
    format!("'{inner}'")
}

/// A reader of SUP that owns its input.
struct SupReader {
    reader: supio::Reader<'static>,
}

impl SupReader {
    fn new(sctx: &Context, input: Input) -> SupReader {
        SupReader {
            reader: supio::Reader::new(sctx, input.reader()),
        }
    }
}

impl Reader for SupReader {
    fn read(&mut self) -> Result<Option<Value>, Error> {
        self.reader.read()
    }
}

/// A reader of BSUP (Go's `bsupio.NewReader`, without its parallelism).
struct BsupReader {
    reader: superdb::bsup::Reader<Cursor<Input>>,
}

impl BsupReader {
    fn new(sctx: &Context, input: Input) -> BsupReader {
        BsupReader {
            reader: superdb::bsup::Reader::with_context(input.reader(), sctx.clone()),
        }
    }
}

impl Reader for BsupReader {
    fn read(&mut self) -> Result<Option<Value>, Error> {
        Ok(self.reader.next_value()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quote_rune() {
        assert_eq!(go_quote_rune(','), "','");
        assert_eq!(go_quote_rune('\t'), "'\\t'");
        assert_eq!(go_quote_rune('\''), "'\\''");
        assert_eq!(go_quote_rune('"'), "'\"'");
    }

    /// A row header with the given version and sizes.
    fn row_header(version: u16, frame: u64, typedefs: u64) -> Vec<u8> {
        let mut b = b"SUPR".to_vec();
        b.extend(version.to_le_bytes());
        b.extend(frame.to_le_bytes());
        b.extend(0u32.to_le_bytes());
        b.extend(typedefs.to_le_bytes());
        b
    }

    #[test]
    fn probe_bsup_checks_headers() {
        let v = 32;
        assert_eq!(probe_bsup(b""), Ok(()));
        assert_eq!(probe_bsup(b"SUP"), Err("short file".into()));
        assert_eq!(probe_bsup(&row_header(v, 26, 0)), Ok(()));
        assert_eq!(
            probe_bsup(&row_header(v, 26, 0)[..25]),
            Err("short file".into())
        );
        assert_eq!(
            probe_bsup(b"SUPR is not a frame header, really\n"),
            Err("version mismatch: expected 0.32, found 26.288".into())
        );
        assert_eq!(
            probe_bsup(&row_header(v, 1 << 40, 0)),
            Err("out-of-range value: row frame: found 1099511627776, max 2147483648".into())
        );
        assert_eq!(
            probe_bsup(&row_header(v, 26, u64::MAX)),
            Err("out-of-range value: typedefs section: found -1, max 104857600".into())
        );
        let mut footer = b"SUPS".to_vec();
        footer.extend(32u16.to_le_bytes());
        footer.extend([0; 32]);
        assert_eq!(
            probe_bsup(&footer),
            Err("file cannot begin with a super footer".into())
        );
    }
}
