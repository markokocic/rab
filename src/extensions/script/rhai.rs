//! Rhai script engine.
//!
//! Scripts export `fn on_load()` which constructs and returns a
//! `RhaiPluginExtension` — a real Rust `Extension` impl. Rust
//! downcasts it and uses it directly.
//!
//! Tools can be created with a `Tool` constructor and an inline execute
//! function, analogous to how `Extension` works:
//!
//! ```rhai
//! fn on_load() {
//!     let ext = Extension("test-ext");
//!     let tool = Tool("greet", "Greets", #{name: "str"});
//!     tool.execute = |a| `Hi ${a.name}!`;
//!     ext.add_tool(tool);
//!     ext
//! }
//! ```

use std::borrow::Cow;
use std::path::Path;
use std::sync::Arc;

use rhai::{AST, Dynamic, Engine, FnPtr, Scope};

use crate::extension::{
    CommandHandler, CommandResult, Extension, ExtensionDefault, ToolDefinition,
};
use yoagent::types::{AgentTool, Content, ToolContext, ToolError, ToolResult};

// ═══════════════════════════════════════════════════════════════
// RhaiToolDef — Tool builder object creatable from Rhai scripts
// ═══════════════════════════════════════════════════════════════

/// A tool definition built by the Rhai script via `Tool(name, desc, schema)`.
/// The script sets `.execute = fn(args) { ... }` to attach the handler.
#[derive(Clone)]
pub struct RhaiToolDef {
    pub name: String,
    pub description: String,
    pub schema_json: serde_json::Value,
    pub handler_fn: Option<FnPtr>,
}

// ═══════════════════════════════════════════════════════════════
// RhaiPluginExtension — a real Extension, created by the script
// ═══════════════════════════════════════════════════════════════

#[derive(Clone)]
pub struct RhaiPluginExtension {
    name: String,
    tools_data: Vec<ToolEntry>,
    commands_data: Vec<CommandEntry>,
    inner: Option<Arc<EngineAst>>,
}

#[derive(Clone)]
struct ToolEntry {
    name: String,
    description: String,
    schema_json: serde_json::Value,
    /// Handler function name (string-based, for backward compat).
    handler_fn: String,
    /// Handler function pointer — set when script uses `tool.execute = fn(..)`.
    handler_fn_ptr: Option<FnPtr>,
}

#[derive(Clone)]
struct CommandEntry {
    name: String,
    description: String,
    fn_name: String,
}

/// Shared engine+AST for handler dispatch from spawned blocking threads.
pub(crate) struct EngineAst {
    pub engine: Engine,
    pub ast: AST,
}

impl RhaiPluginExtension {
    /// Constructor — called by Rhai script during on_load().
    /// inner is set later by Rust after on_load() returns.
    pub fn new(name: String) -> Self {
        Self {
            name,
            tools_data: Vec::new(),
            commands_data: Vec::new(),
            inner: None,
        }
    }

    /// Add a tool by component parts (string-based handler name).
    pub fn add_tool(&mut self, name: &str, desc: &str, schema: Dynamic, handler: &str) {
        let schema_json = crate::extensions::script::rhai_dynamic_to_json(&schema);
        self.tools_data.push(ToolEntry {
            name: name.to_string(),
            description: desc.to_string(),
            schema_json,
            handler_fn: handler.to_string(),
            handler_fn_ptr: None,
        });
    }

    /// Add a tool from a `RhaiToolDef` object (inline execute function).
    pub fn add_tool_def(&mut self, tool: RhaiToolDef) {
        self.tools_data.push(ToolEntry {
            name: tool.name,
            description: tool.description,
            schema_json: tool.schema_json,
            handler_fn: String::new(),
            handler_fn_ptr: tool.handler_fn,
        });
    }

    pub fn add_command(&mut self, name: &str, desc: &str, fn_name: &str) {
        self.commands_data.push(CommandEntry {
            name: name.to_string(),
            description: desc.to_string(),
            fn_name: fn_name.to_string(),
        });
    }

    /// Set the engine+ast after loading (called by Rust, not script).
    pub fn set_inner(&mut self, inner: Arc<EngineAst>) {
        self.inner = Some(inner);
    }
}

impl Extension for RhaiPluginExtension {
    fn name(&self) -> Cow<'static, str> {
        Cow::Owned(self.name.clone())
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    fn default_state(&self) -> ExtensionDefault {
        ExtensionDefault::Enabled
    }

    fn tools(&self) -> Vec<ToolDefinition> {
        let inner = self.inner.clone().expect("inner not set");
        self.tools_data
            .iter()
            .map(|t| ToolDefinition {
                tool: Box::new(ScriptTool {
                    name: t.name.clone(),
                    description: t.description.clone(),
                    schema: t.schema_json.clone(),
                    handler_fn: t.handler_fn.clone(),
                    handler_fn_ptr: t.handler_fn_ptr.clone(),
                    inner: inner.clone(),
                }),
                snippet: "",
                guidelines: &[],
                prepare_arguments: None,
                before_tool_call: None,
                after_tool_call: None,
                renderer: None,
            })
            .collect()
    }

    fn commands(&self) -> Vec<crate::extension::SlashCommand> {
        let inner = self.inner.clone().expect("inner not set");
        self.commands_data
            .iter()
            .map(|c| crate::extension::SlashCommand {
                name: c.name.clone(),
                description: c.description.clone(),
                handler: Box::new(ScriptCmdHandler {
                    fn_name: c.fn_name.clone(),
                    inner: inner.clone(),
                }),
            })
            .collect()
    }
}

// ═══════════════════════════════════════════════════════════════
// ScriptTool
// ═══════════════════════════════════════════════════════════════

struct ScriptTool {
    name: String,
    description: String,
    schema: serde_json::Value,
    /// Fallback handler function name (string-based).
    handler_fn: String,
    /// Direct function pointer set during on_load via tool.execute = fn(..).
    handler_fn_ptr: Option<FnPtr>,
    inner: Arc<EngineAst>,
}

#[async_trait::async_trait]
impl AgentTool for ScriptTool {
    fn name(&self) -> &str {
        &self.name
    }
    fn label(&self) -> &str {
        &self.name
    }
    fn description(&self) -> &str {
        &self.description
    }
    fn parameters_schema(&self) -> serde_json::Value {
        self.schema.clone()
    }

    async fn execute(
        &self,
        params: serde_json::Value,
        _ctx: ToolContext,
    ) -> Result<ToolResult, ToolError> {
        let inner = self.inner.clone();
        let fn_name = self.handler_fn.clone();
        let fn_ptr = self.handler_fn_ptr.clone();

        let result = tokio::task::spawn_blocking(move || {
            let args_dynamic =
                rhai::serde::to_dynamic(&params).map_err(|e| format!("arg conversion: {e}"))?;

            let result = if let Some(fn_ptr) = fn_ptr {
                // Call the function pointer captured during on_load
                fn_ptr
                    .call::<Dynamic>(&inner.engine, &inner.ast, (args_dynamic,))
                    .map_err(|e| format!("plugin error: {e}"))?
            } else {
                // Fallback: call by name string
                inner
                    .engine
                    .call_fn::<Dynamic>(&mut Scope::new(), &inner.ast, &fn_name, (args_dynamic,))
                    .map_err(|e| format!("plugin error: {e}"))?
            };

            result.into_string().map_err(|_| "not a string".into())
        })
        .await
        .map_err(|e| ToolError::Failed(format!("plugin panicked: {e}")))?
        .map_err(ToolError::Failed)?;

        Ok(ToolResult {
            content: vec![Content::Text { text: result }],
            details: serde_json::Value::Null,
        })
    }
}

// ═══════════════════════════════════════════════════════════════
// ScriptCmdHandler
// ═══════════════════════════════════════════════════════════════

struct ScriptCmdHandler {
    fn_name: String,
    inner: Arc<EngineAst>,
}

impl CommandHandler for ScriptCmdHandler {
    fn execute(&self, args: &str) -> anyhow::Result<CommandResult> {
        let result = self
            .inner
            .engine
            .call_fn::<Dynamic>(
                &mut Scope::new(),
                &self.inner.ast,
                &self.fn_name,
                (args.to_string(),),
            )
            .map_err(|e| anyhow::anyhow!("plugin error: {e}"))?;
        Ok(CommandResult::Info(
            result.into_string().unwrap_or_default(),
        ))
    }
}

// ═══════════════════════════════════════════════════════════════
// Plugin loading
// ═══════════════════════════════════════════════════════════════

/// Compile and run a Rhai plugin file, call on_load(), return the Extension.
pub fn load_plugin(path: &Path) -> Result<Box<dyn Extension>, String> {
    let source = std::fs::read_to_string(path).map_err(|e| format!("read failed: {e}"))?;

    let mut engine = Engine::new();
    // Register the Extension builder API before compiling
    register_api(&mut engine);

    let plugin_ast = engine
        .compile(&source)
        .map_err(|e| format!("compile error in {}: {}", path.display(), e))?;
    engine
        .run_ast(&plugin_ast)
        .map_err(|e| format!("runtime error in {}: {}", path.display(), e))?;

    // Call on_load() to get the partially-constructed Extension
    let result: Dynamic = engine
        .call_fn(&mut Scope::new(), &plugin_ast, "on_load", ())
        .map_err(|e| format!("on_load() error in {}: {}", path.display(), e))?;

    // Downcast to RhaiPluginExtension
    let mut ext: RhaiPluginExtension = result.try_cast().ok_or_else(|| {
        format!(
            "on_load() must return an Extension object in {}",
            path.display()
        )
    })?;

    // Set the engine+ast so handler dispatch works
    ext.set_inner(Arc::new(EngineAst {
        engine,
        ast: plugin_ast,
    }));

    Ok(Box::new(ext))
}

// ═══════════════════════════════════════════════════════════════
// Rhai API registration — Extension, Tool, and their methods
// ═══════════════════════════════════════════════════════════════

fn register_api(engine: &mut Engine) {
    engine.register_type::<RhaiPluginExtension>();
    engine.register_type::<RhaiToolDef>();

    // --- Extension ---
    engine.register_fn("Extension", RhaiPluginExtension::new);
    // add_tool overload: string-based handler name (backward compat)
    engine.register_fn("add_tool", RhaiPluginExtension::add_tool);
    // add_tool overload: Tool object with inline execute function
    engine.register_fn("add_tool", RhaiPluginExtension::add_tool_def);
    engine.register_fn("add_command", RhaiPluginExtension::add_command);

    // --- Tool ---
    engine.register_fn(
        "Tool",
        |name: &str, desc: &str, schema: Dynamic| -> RhaiToolDef {
            let schema_json = crate::extensions::script::rhai_dynamic_to_json(&schema);
            RhaiToolDef {
                name: name.to_string(),
                description: desc.to_string(),
                schema_json,
                handler_fn: None,
            }
        },
    );

    // tool.execute = fn(args) { ... }
    engine.register_set("execute", |tool: &mut RhaiToolDef, handler: Dynamic| {
        if let Some(fn_ptr) = handler.try_cast::<FnPtr>() {
            tool.handler_fn = Some(fn_ptr);
        }
    });
}

// ═══════════════════════════════════════════════════════════════
// Tests
// ═══════════════════════════════════════════════════════════════

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn test_load_plugin_minimal() {
        let d = std::env::temp_dir().join("rab_rhai_ext");
        fs::create_dir_all(&d).ok();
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
                fn greet_fn(a) {
                    return `Hi ${a.name}!`;
                }
                fn cmd_hello(a) {
                    return `Hello ${a}`;
                }
            "#,
        )
        .unwrap();

        let ext = load_plugin(&p).unwrap();
        assert_eq!(ext.name(), "test-ext");

        let tools = ext.tools();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name(), "greet");

        let cmds = ext.commands();
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0].name, "hello");

        fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn test_tool_constructor_with_inline_fn() {
        let d = std::env::temp_dir().join("rab_rhai_tool");
        fs::create_dir_all(&d).ok();
        let p = d.join("tool.rhai");
        fs::write(
            &p,
            r#"
                fn on_load() {
                    let ext = Extension("test-ext");
                    let tool = Tool("greet", "Greets", #{name: "str"});
                    tool.execute = |a| `Hi ${a.name}!`;
                    ext.add_tool(tool);
                    ext
                }
            "#,
        )
        .unwrap();

        let ext = load_plugin(&p).unwrap();
        assert_eq!(ext.name(), "test-ext");

        let tools = ext.tools();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name(), "greet");

        fs::remove_dir_all(&d).ok();
    }
}
