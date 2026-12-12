//! Reading and writing ASTs as super-structured values.
//!
//! Go: `compiler/ast/unpack.go`.  Go's `unpack` package reads a JSON AST
//! into the Go type named by each node's `kind` field.  Here serde's
//! internally tagged enums do that (see [`crate::ast`]).

use super::{Marshal, Seq};

/// Reads an AST from a super-structured value: an array of operators, as
/// `super compile -f bsup` writes it.
pub fn unmarshal(v: &superdb::Value) -> superdb::Result<Seq> {
    superdb::from_value(v)
}

/// Writes an AST as the super-structured value that Go's `super.Marshal`
/// writes for the same Go AST.
pub fn marshal(seq: &Seq) -> superdb::Value {
    seq.marshal()
}
