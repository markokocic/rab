pub mod file_search;
pub mod mcp;
pub mod script;

/// Tree-sitter extension with native crate grammar support.
#[cfg(feature = "tree-sitter")]
pub mod tree_sitter;
