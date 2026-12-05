//! Analyzing the syntax of a source file.
//!
//! This module must hide all **AST details** from the rest of the codebase.

pub mod import;
pub use import::*;
pub mod comment;
pub use comment::*;
pub mod matcher;
pub use matcher::*;

pub mod def;
pub use def::*;
pub mod scope;
pub use scope::*;
pub(crate) mod repr;
use repr::*;
