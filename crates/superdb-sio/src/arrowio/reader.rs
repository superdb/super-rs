//! A reader of the Arrow IPC stream format (Go's `arrowio.Reader`).

use std::io::{BufReader, Cursor, Read};

use arrow_ipc::reader::StreamReader;
use superdb::{Context, Type};
use superdb_vector::Any;

use super::tovec::VecBuilder;
use super::types::{Mapping, Types};
use crate::{Error, VecReader};

/// A reader of an Arrow IPC stream, a vector per record batch.
pub struct Reader {
    sctx: Context,
    reader: StreamReader<BufReader<Box<dyn Read + Send>>>,
    /// The type of the stream's records (Go's `topLevelType`).
    typ: Type,
}

/// An error of arrow-rs.
pub(crate) fn arrow_error(e: arrow_schema::ArrowError) -> Error {
    Error::new(e.to_string())
}

/// arrow-go's framing of the stream's first message (`messageReader.
/// Message`), so that a stream cut short or not Arrow at all fails with
/// Go's error: the bytes of the framing and metadata, read from `r`.
fn schema_frame(r: &mut impl Read) -> Result<Vec<u8>, String> {
    let err = |msg: String| format!("arrow/ipc: could not read message schema: {msg}");
    // io.ReadFull's error: EOF if nothing was read, else unexpected EOF.
    let read_full = |r: &mut dyn Read, n: usize, out: &mut Vec<u8>| -> Result<(), &'static str> {
        let got = r
            .take(n as u64)
            .read_to_end(out)
            .map_err(|_| "unexpected EOF")?;
        match got {
            _ if got == n => Ok(()),
            0 => Err("EOF"),
            _ => Err("unexpected EOF"),
        }
    };
    let mut buf = Vec::new();
    if let Err(e) = read_full(r, 4, &mut buf) {
        return Err(err(format!(
            "arrow/ipc: could not read continuation indicator: {e}"
        )));
    }
    let cid = u32::from_le_bytes(buf[0..4].try_into().unwrap());
    let len = match cid {
        0 => return Err(err("EOF".into())),
        0xffff_ffff => {
            if read_full(r, 4, &mut buf).is_err() {
                return Err(err(
                    "arrow/ipc: could not read message length: unexpected EOF".into(),
                ));
            }
            let len = i32::from_le_bytes(buf[4..8].try_into().unwrap());
            if len == 0 {
                return Err(err("EOF".into()));
            }
            len
        }
        cid => cid as i32,
    };
    if len < 4 {
        return Err(err(format!(
            "arrow/ipc: invalid message metadata length {len}"
        )));
    }
    if read_full(r, len as usize, &mut buf).is_err() {
        return Err(err(
            "arrow/ipc: could not read message metadata: unexpected EOF".into(),
        ));
    }
    Ok(buf)
}

/// The stream of `r`, from its start, once its first message's framing is
/// checked as Go checks it.
fn framed<R: Read>(mut r: R) -> Result<std::io::Chain<Cursor<Vec<u8>>, R>, String> {
    let head = schema_frame(&mut r)?;
    Ok(Cursor::new(head).chain(r))
}

/// The error of reading the schema: Go's for metadata that isn't a
/// flatbuffer message (whose detail, a Go panic's, differs).
fn schema_error(e: arrow_schema::ArrowError) -> String {
    let msg = e.to_string();
    match msg.strip_prefix("Parser error: Unable to get root as message: ") {
        Some(detail) => format!(
            "arrow/ipc: could not read message schema: arrow/ipc: invalid message metadata: {detail}"
        ),
        None => msg,
    }
}

impl Reader {
    /// Go's `arrowio.NewReader`: reads the stream's schema.
    pub fn new(sctx: &Context, r: Box<dyn Read + Send>) -> Result<Reader, Error> {
        let r: Box<dyn Read + Send> = Box::new(framed(r).map_err(Error::new)?);
        let reader =
            StreamReader::try_new_buffered(r, None).map_err(|e| Error::new(schema_error(e)))?;
        let types = Types {
            sctx,
            mapping: Mapping::Arrows,
        };
        let typ = types.record(reader.schema().fields())?;
        Ok(Reader {
            sctx: sctx.clone(),
            reader,
            typ,
        })
    }
}

impl VecReader for Reader {
    fn read_vec(&mut self) -> Result<Option<Any>, Error> {
        loop {
            let Some(batch) = self.reader.next() else {
                return Ok(None);
            };
            let batch = batch.map_err(arrow_error)?;
            // Go skips empty batches.
            if batch.num_rows() == 0 {
                continue;
            }
            let b = VecBuilder {
                sctx: &self.sctx,
                mapping: Mapping::Arrows,
            };
            return b.batch(&batch, &self.typ).map(Some);
        }
    }

    fn schema_type(&self) -> Option<Type> {
        Some(self.typ.clone())
    }
}

/// Go's `isArrowStream` after its check of the schema length: whether the
/// stream's schema and first record batch read.
pub(crate) fn probe(r: impl Read) -> Result<(), String> {
    let mut reader = StreamReader::try_new_buffered(framed(r)?, None).map_err(schema_error)?;
    Types {
        sctx: &Context::new(),
        mapping: Mapping::Arrows,
    }
    .record(reader.schema().fields())
    .map_err(|e| e.to_string())?;
    match reader.next() {
        Some(Err(e)) => Err(e.to_string()),
        _ => Ok(()),
    }
}
