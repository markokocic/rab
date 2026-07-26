//! Script plugin system — Rhai (always) and Steel (opt-in via `steel` feature).
//!
//! Each plugin exports `fn on_load()` (Rhai) or `(define (on-load) ...)` (Steel)
//! which constructs and returns a real Rust `Extension`. Rust downcasts it.

pub(crate) mod rhai;

#[cfg(feature = "steel")]
pub(crate) mod steel;

use std::borrow::Cow;
use std::path::{Path, PathBuf};

use crate::extension::{Extension, ExtensionDefault};

// ═══════════════════════════════════════════════════════════════
// Plugin discovery — pi-compatible
// ═══════════════════════════════════════════════════════════════

enum EngineKind {
    Rhai,
    #[cfg(feature = "steel")]
    Steel,
}

struct PluginSource {
    _name: String,
    files: Vec<PathBuf>,
    kind: EngineKind,
}

fn discover_in_dir(dir: &Path) -> Vec<PluginSource> {
    if !dir.exists() {
        return Vec::new();
    }
    let mut sources = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() {
            if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
                let kind = match ext {
                    "rhai" => Some(EngineKind::Rhai),
                    "scm" | "scheme" => {
                        #[cfg(feature = "steel")]
                        {
                            Some(EngineKind::Steel)
                        }
                        #[cfg(not(feature = "steel"))]
                        {
                            None
                        }
                    }
                    _ => None,
                };
                if let (Some(kind), Some(stem)) = (kind, path.file_stem().and_then(|s| s.to_str()))
                {
                    sources.push(PluginSource {
                        _name: stem.to_string(),
                        files: vec![path],
                        kind,
                    });
                }
            }
            continue;
        }
        if path.is_dir() {
            for (ext, kind) in [
                ("rhai", EngineKind::Rhai),
                #[cfg(feature = "steel")]
                ("scm", EngineKind::Steel),
            ] {
                let index = path.join(format!("index.{}", ext));
                if !index.exists() {
                    continue;
                }
                let mut files: Vec<PathBuf> = Vec::new();
                if let Ok(sub) = std::fs::read_dir(&path) {
                    for s in sub.flatten() {
                        let sp = s.path();
                        if sp.is_file() && sp.extension().is_some_and(|e| e == ext) {
                            files.push(sp);
                        }
                    }
                }
                files.sort();
                if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
                    sources.push(PluginSource {
                        _name: name.to_string(),
                        files,
                        kind,
                    });
                }
            }
        }
    }
    sources.sort_by(|a, b| a._name.cmp(&b._name));
    sources
}

fn discover_all(agent_dir: &Path, cwd: &Path) -> Vec<PluginSource> {
    let mut sources = Vec::new();
    for dir in &[
        agent_dir.join("extensions"),
        cwd.join(".rab").join("extensions"),
    ] {
        sources.extend(discover_in_dir(dir));
    }
    sources
}

// ═══════════════════════════════════════════════════════════════
// ScriptExtension
// ═══════════════════════════════════════════════════════════════

/// Collects Extensions from all script plugins (Rhai and/or Steel).
///
/// Each plugin's `on_load()` returns a `Box<dyn Extension>`.
/// `ScriptExtension` delegates to all of them.
pub struct ScriptExtension {
    extensions: Vec<Box<dyn Extension>>,
}

impl ScriptExtension {
    pub fn new(agent_dir: &Path, cwd: &Path) -> Self {
        let sources = discover_all(agent_dir, cwd);
        let mut extensions: Vec<Box<dyn Extension>> = Vec::new();

        for src in sources {
            match src.kind {
                EngineKind::Rhai => {
                    // Multi-file namespaces: load all files, call on_load on the first/index file
                    let first = match src.files.first() {
                        Some(f) => f.clone(),
                        None => continue,
                    };
                    match rhai::load_plugin(&first) {
                        Ok(ext) => extensions.push(ext),
                        Err(e) => eprintln!("Plugin error: {e}"),
                    }
                }
                #[cfg(feature = "steel")]
                EngineKind::Steel => {
                    let first = match src.files.first() {
                        Some(f) => f.clone(),
                        None => continue,
                    };
                    match steel::load_plugin(&first) {
                        Ok(ext) => extensions.push(ext),
                        Err(e) => eprintln!("Steel plugin error: {e}"),
                    }
                }
            }
        }

        Self { extensions }
    }
}

impl Extension for ScriptExtension {
    fn name(&self) -> Cow<'static, str> {
        "extensions".into()
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn default_state(&self) -> ExtensionDefault {
        ExtensionDefault::Enabled
    }

    fn tools(&self) -> Vec<crate::extension::ToolDefinition> {
        self.extensions.iter().flat_map(|e| e.tools()).collect()
    }

    fn commands(&self) -> Vec<crate::extension::SlashCommand> {
        self.extensions.iter().flat_map(|e| e.commands()).collect()
    }

    fn on_reload(&self) {
        for ext in &self.extensions {
            ext.on_reload();
        }
    }
}

// ═══════════════════════════════════════════════════════════════
// JSON conversion (used by rhai.rs)
// ═══════════════════════════════════════════════════════════════

pub fn rhai_dynamic_to_json(value: &::rhai::Dynamic) -> serde_json::Value {
    if value.is_unit() {
        return serde_json::Value::Null;
    }
    if let Ok(s) = value.clone().into_string() {
        return serde_json::Value::String(s);
    }
    if let Ok(n) = value.as_int() {
        return serde_json::Value::Number(n.into());
    }
    if let Ok(f) = value.as_float() {
        if let Some(n) = serde_json::Number::from_f64(f) {
            return serde_json::Value::Number(n);
        }
        return serde_json::Value::String(f.to_string());
    }
    if let Ok(b) = value.as_bool() {
        return serde_json::Value::Bool(b);
    }
    if let Ok(arr) = value.as_array_ref() {
        let items: Vec<serde_json::Value> = arr.iter().map(rhai_dynamic_to_json).collect();
        return serde_json::Value::Array(items);
    }
    if let Ok(map) = value.as_map_ref() {
        let mut obj = serde_json::Map::new();
        for (k, v) in map.iter() {
            obj.insert(k.to_string(), rhai_dynamic_to_json(v));
        }
        return serde_json::Value::Object(obj);
    }
    serde_json::Value::Null
}

// ═══════════════════════════════════════════════════════════════
// Tests
// ═══════════════════════════════════════════════════════════════

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn td(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rab_script_{}", name));
        fs::create_dir_all(&d).ok();
        d
    }

    #[test]
    fn test_discover_empty_dir() {
        assert!(discover_in_dir(Path::new("/nonexistent")).is_empty());
    }

    #[test]
    fn test_discover_rhai_file() {
        let d = td("disc_file");
        fs::write(d.join("a.rhai"), "//").unwrap();
        assert_eq!(discover_in_dir(&d).len(), 1);
        fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn test_discover_rhai_subdir() {
        let d = td("disc_sub");
        let sub = d.join("myns");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("index.rhai"), "//").unwrap();
        fs::write(sub.join("b.rhai"), "//").unwrap();
        let s = discover_in_dir(&d);
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].files.len(), 2);
        fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn test_rhai_via_load_plugin() {
        let d = td("load");
        let p = d.join("t.rhai");
        fs::write(
            &p,
            r#"
                fn on_load() {
                    let ext = Extension("test-ext");
                    ext.add_tool("greet", "Greets", #{}, "greet_fn");
                    ext.add_command("hello", "Says hi", "cmd_hello");
                    ext
                }
                fn greet_fn(a) { return `Hi ${a.name}!`; }
                fn cmd_hello(a) { return `Hello ${a}`; }
            "#,
        )
        .unwrap();

        let ext = rhai::load_plugin(&p).unwrap();
        assert_eq!(ext.name(), "test-ext");
        assert_eq!(ext.tools().len(), 1);
        assert_eq!(ext.commands().len(), 1);

        fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn test_script_extension_empty() {
        let d = td("empty");
        fs::create_dir_all(d.join(".rab").join("extensions")).unwrap();
        let ext = ScriptExtension::new(&d, &d);
        assert!(ext.tools().is_empty());
        assert!(ext.commands().is_empty());
        fs::remove_dir_all(&d).ok();
    }
}
