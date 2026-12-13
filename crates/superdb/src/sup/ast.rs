//! The syntax tree of SUP values and types, which the parser produces and
//! the analyzer types.
//!
//! Go source: the value and type nodes of `compiler/ast` that `sup` uses.

/// A SUP type expression.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum AstType {
    /// A primitive type by name (Go's `TypePrimitive`).
    Primitive(String),
    Record(Vec<TypeField>),
    Array(Box<AstType>),
    Set(Box<AstType>),
    Map(Box<AstType>, Box<AstType>),
    Union(Vec<AstType>),
    Enum(Vec<String>),
    Error(Box<AstType>),
    /// A reference to a named type (Go's `TypeRef`).
    Name(String),
    Super(Box<AstType>),
    Decimal(u64, u64),
    /// A ref type: a table ID and a key type (Go's `TypeTableRef`).
    TableRef(String, Box<AstType>),
    Option(Box<AstType>),
    /// Where Go's parser leaves a nil type (e.g., `map{:int64}`), which
    /// its analyzer rejects.
    Nil,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TypeField {
    pub(crate) name: String,
    pub(crate) typ: AstType,
    pub(crate) opt: bool,
}

/// A SUP value expression.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum AstValue {
    /// A primitive literal with the name of its type, which its syntax
    /// implies.
    Primitive(&'static str, String),
    Record(Vec<Field>),
    Array(Vec<AstValue>),
    Set(Vec<AstValue>),
    Map(Vec<(AstValue, AstValue)>),
    TypeValue(AstType),
    Error(Box<AstValue>),
    /// `super(value, <type>)`.
    Super(Box<AstValue>, AstType),
    Some(Box<AstValue>),
    /// A value with a decorator, which may be empty (e.g., `1::` followed
    /// by no type).
    Decorated(Box<AstValue>, Option<AstType>),
    /// A value preceded by type declarations.
    Decls(Vec<TypeDecl>, Box<AstValue>),
    /// Where Go's parser leaves a nil value (e.g., `{a:}` at the end of the
    /// input), which panics its analyzer.
    Nil,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Field {
    pub(crate) name: String,
    pub(crate) value: AstValue,
    pub(crate) opt: bool,
}

/// `type name=type`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TypeDecl {
    pub(crate) name: String,
    pub(crate) typ: AstType,
}
