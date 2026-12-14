//! Looking up a format's reader or writer by name, and detecting the
//! format of an input (Go's `sio/anyio`).
//!
//! | Rust module | Go source |
//! |-------------|-----------|
//! | `path`      | `sio/sio.go` (`FormatFromPath`), `sio/anyio/file.go` |
//! | `reader`    | `sio/anyio/{reader,lookup,bom,gzip}.go` |
//! | `writer`    | `sio/anyio/writer.go` |
//!
//! Go streams its inputs and detects a format by reading the start of an
//! input again for each format it tries (`Track`).  Here an input is in
//! memory ([`Input`]), so each try reads it from the start.

mod path;
mod reader;
mod writer;

pub use path::{format_from_extension, read_format_from_path};
pub use reader::{BoxReader, Input, ReaderOpts, gunzip, new_reader};
pub use writer::{BoxWriter, WriterOpts, new_writer};
