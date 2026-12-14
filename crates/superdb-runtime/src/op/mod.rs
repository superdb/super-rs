//! Runtime operators (Go's `runtime/op`).
//!
//! | Module       | Go source                       |
//! |--------------|---------------------------------|
//! | [`aggregate`]| `aggregate/`                    |
//! | [`count`]    | `count.go`                      |
//! | [`filescan`] | `filescan.go`                   |
//! | [`filter`]   | `filter.go`                     |
//! | [`hashjoin`] | `hashjoin.go`                   |
//! | [`head`]     | `head.go`                       |
//! | [`jointable`]| `jointable.go`                  |
//! | [`mux`]      | `mux.go`                        |
//! | [`nestedloopjoin`] | `nestedloopjoin.go`       |
//! | [`nones`]    | `nones.go`                      |
//! | [`output`]   | `output.go`                     |
//! | [`tail`]     | `tail.go`                       |
//! | [`values`]   | `values.go`                     |

pub mod aggregate;
pub mod count;
pub mod filescan;
pub mod filter;
pub mod hashjoin;
pub mod head;
#[cfg(test)]
mod join_tests;
pub(crate) mod jointable;
pub mod mux;
pub mod nestedloopjoin;
pub mod nones;
pub mod output;
pub mod tail;
pub mod values;

pub use count::Count;
pub use filescan::FileScan;
pub use filter::Filter;
pub use hashjoin::HashJoin;
pub use head::Head;
pub use mux::{Mux, Outputs};
pub use nestedloopjoin::NestedLoopJoin;
pub use output::Output;
pub use tail::Tail;
pub use values::Values;
