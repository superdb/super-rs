//! Rust types for SuperDB's compiled query DAG.
//!
//! This crate is the port of Go's `compiler/dag` package: the seam between
//! the compiler and the runtime.  Go's `super compile -dag -f bsup` (and
//! `-O` for the optimized DAG, `-P n` for the parallelized one) writes a
//! [`Main`] as one super-structured value, which [`Main::from_bsup`] reads
//! through `superdb`'s serde support and [`Main::to_bsup`] writes back as
//! the same value.
//!
//! Go's interfaces are enums ([`Op`], [`Expr`], [`RecordElem`],
//! [`VectorElem`]) whose variants are named for the Go types that
//! implement them.  Go writes the type's name in each value's `kind` field,
//! which serde reads as the enum's tag, as Go's `unpack.go` does.  Go
//! structs keep their names, and their fields keep Go's names in snake
//! case.  A Go interface or pointer field, which may be nil, is an
//! `Option`.
//!
//! | Module      | Go source                                    |
//! |-------------|----------------------------------------------|
//! | `op`        | `compiler/dag/op.go`                         |
//! | `expr`      | `compiler/dag/expr.go`                       |
//! | the enums   | `compiler/dag/unpack.go`                     |
//! | `field`     | `pkg/field` (`Chain`, `Path`, `AssertPath`)  |
//! | `order`     | `order` (`Which`, `Nulls`)                   |
//! | `typedefs`  | `TypeDefs` in the root package's `context.go` |
//! | `marshal`   | `Marshaler` in the root package's `marshal.go` |
//!
//! Writing doesn't use serde: Go's marshaler types values by their Go types
//! (e.g., an empty `[]Expr` is `[]::[null]`), which serde can't express, so
//! [`Marshal`] reproduces it (see [`marshal`]).

pub mod expr;
pub mod field;
pub mod marshal;
pub mod op;
pub mod order;
pub mod typedefs;
mod uuid;

pub use expr::*;
pub use field::{AssertPath, Chain, ChainElem, Path};
pub use marshal::Marshal;
pub use op::*;
pub use order::{Nulls, Which};
pub use typedefs::TypeDefs;
pub use uuid::Uuid;

use superdb::bsup::{Reader, Writer};
use superdb::{Error, Result, Value};

impl Main {
    /// Reads the DAG in `value`, as `super compile -dag` writes it.
    pub fn from_value(value: &Value) -> Result<Main> {
        superdb::from_value(value)
    }

    /// Reads the DAG in the first value of the BSUP in `bytes`, as
    /// `super compile -dag -f bsup` writes it.
    pub fn from_bsup(bytes: &[u8]) -> Result<Main> {
        match Reader::new(bytes).next_value()? {
            Some(v) => Main::from_value(&v),
            None => Err(Error::Message("no DAG value in BSUP input".into())),
        }
    }

    /// Returns the DAG as the value Go's marshaler gives it.
    pub fn to_value(&self) -> Value {
        self.marshal()
    }

    /// Returns the BSUP encoding of the DAG's value.
    pub fn to_bsup(&self) -> Result<Vec<u8>> {
        let mut w = Writer::new(Vec::new());
        w.write_value(&self.to_value())?;
        w.finish()
    }
}
