//! Formatting an AST or DAG as query text (Go's `compiler/sfmt`), for
//! `-C`.  Not ported yet.

/// Go's `sfmt.AST`.
pub fn ast(_seq: &superdb_compiler::ast::Seq) -> Result<String, String> {
    Err(crate::unsupported("query text output of the AST (-C)"))
}

/// Go's `sfmt.DAG`.
pub fn dag(_main: &superdb_dag::Main) -> Result<String, String> {
    Err(crate::unsupported("query text output of the DAG (-C)"))
}
