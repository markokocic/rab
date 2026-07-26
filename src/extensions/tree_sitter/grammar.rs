//! Grammar loading — maps file extensions to tree-sitter crate grammars.
//!
//! All grammars are statically linked at compile time via language-specific crates.
//! No WASM, no wasmtime, no CDN downloads, no disk cache.
//! Grammars are always available — no async initialization needed.

use std::collections::HashMap;
use std::sync::Mutex;

use tree_sitter::{Language, Parser};

// ── Types ────────────────────────────────────────────────────────────────

pub struct GrammarEntry {
    /// The language crate's LANGUAGE constant as a function that returns a Language.
    pub language: fn() -> Language,
}

/// File extension → grammar definition.
pub const LANGUAGE_MAP: &[(&str, GrammarEntry)] = &[
    (
        ".rs",
        GrammarEntry {
            language: || tree_sitter_rust::LANGUAGE.into(),
        },
    ),
    (
        ".py",
        GrammarEntry {
            language: || tree_sitter_python::LANGUAGE.into(),
        },
    ),
    (
        ".pyi",
        GrammarEntry {
            language: || tree_sitter_python::LANGUAGE.into(),
        },
    ),
    (
        ".ts",
        GrammarEntry {
            language: || tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        },
    ),
    (
        ".tsx",
        GrammarEntry {
            language: || tree_sitter_typescript::LANGUAGE_TSX.into(),
        },
    ),
    (
        ".mts",
        GrammarEntry {
            language: || tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        },
    ),
    (
        ".cts",
        GrammarEntry {
            language: || tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        },
    ),
    (
        ".js",
        GrammarEntry {
            language: || tree_sitter_javascript::LANGUAGE.into(),
        },
    ),
    (
        ".jsx",
        GrammarEntry {
            language: || tree_sitter_javascript::LANGUAGE.into(),
        },
    ),
    (
        ".mjs",
        GrammarEntry {
            language: || tree_sitter_javascript::LANGUAGE.into(),
        },
    ),
    (
        ".cjs",
        GrammarEntry {
            language: || tree_sitter_javascript::LANGUAGE.into(),
        },
    ),
    (
        ".go",
        GrammarEntry {
            language: || tree_sitter_go::LANGUAGE.into(),
        },
    ),
    (
        ".java",
        GrammarEntry {
            language: || tree_sitter_java::LANGUAGE.into(),
        },
    ),
    (
        ".kt",
        GrammarEntry {
            language: || tree_sitter_kotlin_ng::LANGUAGE.into(),
        },
    ),
    (
        ".kts",
        GrammarEntry {
            language: || tree_sitter_kotlin_ng::LANGUAGE.into(),
        },
    ),
    (
        ".clj",
        GrammarEntry {
            language: || tree_sitter_clojure_orchard::LANGUAGE.into(),
        },
    ),
    (
        ".cljs",
        GrammarEntry {
            language: || tree_sitter_clojure_orchard::LANGUAGE.into(),
        },
    ),
    (
        ".cljc",
        GrammarEntry {
            language: || tree_sitter_clojure_orchard::LANGUAGE.into(),
        },
    ),
    (
        ".c",
        GrammarEntry {
            language: || tree_sitter_c::LANGUAGE.into(),
        },
    ),
    (
        ".h",
        GrammarEntry {
            language: || tree_sitter_c::LANGUAGE.into(),
        },
    ),
    (
        ".cpp",
        GrammarEntry {
            language: || tree_sitter_cpp::LANGUAGE.into(),
        },
    ),
    (
        ".cc",
        GrammarEntry {
            language: || tree_sitter_cpp::LANGUAGE.into(),
        },
    ),
    (
        ".cxx",
        GrammarEntry {
            language: || tree_sitter_cpp::LANGUAGE.into(),
        },
    ),
    (
        ".hpp",
        GrammarEntry {
            language: || tree_sitter_cpp::LANGUAGE.into(),
        },
    ),
    (
        ".rb",
        GrammarEntry {
            language: || tree_sitter_ruby::LANGUAGE.into(),
        },
    ),
    (
        ".sh",
        GrammarEntry {
            language: || tree_sitter_bash::LANGUAGE.into(),
        },
    ),
    (
        ".bash",
        GrammarEntry {
            language: || tree_sitter_bash::LANGUAGE.into(),
        },
    ),
    (
        ".lua",
        GrammarEntry {
            language: || tree_sitter_lua::LANGUAGE.into(),
        },
    ),
    (
        ".php",
        GrammarEntry {
            language: || tree_sitter_php::LANGUAGE_PHP.into(),
        },
    ),
    (
        ".scala",
        GrammarEntry {
            language: || tree_sitter_scala::LANGUAGE.into(),
        },
    ),
    (
        ".swift",
        GrammarEntry {
            language: || tree_sitter_swift::LANGUAGE.into(),
        },
    ),
    (
        ".zig",
        GrammarEntry {
            language: || tree_sitter_zig::LANGUAGE.into(),
        },
    ),
    (
        ".ex",
        GrammarEntry {
            language: || tree_sitter_elixir::LANGUAGE.into(),
        },
    ),
    (
        ".exs",
        GrammarEntry {
            language: || tree_sitter_elixir::LANGUAGE.into(),
        },
    ),
    (
        ".cs",
        GrammarEntry {
            language: || tree_sitter_c_sharp::LANGUAGE.into(),
        },
    ),
    (
        ".dart",
        GrammarEntry {
            language: || tree_sitter_dart::LANGUAGE.into(),
        },
    ),
];

/// Look up grammar entry for a file extension.
pub fn entry_for_ext(ext: &str) -> Option<&'static GrammarEntry> {
    LANGUAGE_MAP.iter().find(|(e, _)| *e == ext).map(|(_, g)| g)
}

// ── GrammarManager ──────────────────────────────────────────────────────

/// Manages tree-sitter grammars loaded from native Rust crate dependencies.
///
/// All grammars are statically linked — no async download, no WASM compilation,
/// no disk cache. Parsers are reused per language for efficiency.
///
/// Thread-safe: parser cache uses an internal `Mutex`.
pub struct GrammarManager {
    /// Per-language Parser cache — reuses Parser + its allocated tables.
    /// Key is the extension (e.g. ".rs"), owned String for lifetime flexibility.
    parser_cache: Mutex<HashMap<String, Parser>>,
}

impl GrammarManager {
    pub fn new() -> Self {
        Self {
            parser_cache: Mutex::new(HashMap::new()),
        }
    }

    /// Ensure a grammar is available. Always returns `Some(())` for known extensions
    /// since grammars are statically linked. No async download needed.
    pub async fn ensure(&self, ext: &str) -> Result<Option<()>, String> {
        if entry_for_ext(ext).is_some() {
            Ok(Some(()))
        } else {
            Ok(None)
        }
    }

    /// Run an adapter function with a Parser that has the Language configured.
    ///
    /// Reuses the cached Parser for the language so that parser initialization
    /// happens at most once per language.
    pub fn with_parser<T>(
        &self,
        ext: &str,
        f: impl FnOnce(&mut tree_sitter::Parser) -> Result<T, String>,
    ) -> Result<Option<T>, String> {
        let entry = match entry_for_ext(ext) {
            Some(e) => e,
            None => return Ok(None),
        };

        let mut cache = self.parser_cache.lock().unwrap();
        let parser = cache.entry(ext.to_string()).or_insert_with(|| {
            let language = (entry.language)();
            let mut p = Parser::new();
            p.set_language(&language).expect("set_language");
            p
        });
        let result = f(parser)?;
        Ok(Some(result))
    }

    /// Parse source code with the grammar for the given extension.
    ///
    /// Reuses the cached Parser so parser initialization is a one-time cost per language.
    pub fn parse(&self, ext: &str, source: &str) -> Result<Option<tree_sitter::Tree>, String> {
        self.with_parser(ext, |parser| {
            parser
                .parse(source, None)
                .ok_or_else(|| "parse returned None".to_string())
        })
    }
}
