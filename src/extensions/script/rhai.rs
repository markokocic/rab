//! Rhai script engine.
//!
//! Scripts export `fn on_load()` which constructs and returns an
//! `Extension` object. All extension features use real objects with
//! inline functions — no string-based handler references.
//!
//! ```rhai
//! fn on_load() {
//!     let ext = Extension("test-ext");
//!
//!     // Tool with inline execute
//!     let tool = Tool("greet", "Greets", #{name: "str"});
//!     tool.execute = |a| `Hi ${a.name}!`;
//!     ext.add_tool(tool);
//!
//!     // Command with inline execute
//!     let cmd = Command("hello", "Says hi");
//!     cmd.execute = |args| `Hello ${args}`;
//!     ext.add_command(cmd);
//!
//!     // Before-hook on a tool
//!     let hook = Hook("write");
//!     hook.before = |args| {
//!         if args.path == "/etc/passwd" {
//!             #{ block: true, reason: "nope" }
//!         } else {
//!             #{}
//!         }
//!     };
//!     ext.add_hook(hook);
//!
//!     // Skill (contributes to system prompt)
//!     let skill = Skill("my-skill", "Does something useful");
//!     ext.add_skill(skill);
//!
//!     ext
//! }
//! ```

use std::borrow::Cow;
use std::path::Path;
use std::sync::Arc;

use rhai::{AST, Dynamic, Engine, FnPtr, Scope};

use crate::extension::{
    AfterHook, AfterToolCallResult, BeforeHook, BeforeToolCallResult, CommandHandler,
    CommandResult, Extension, ExtensionDefault, HookRegistration, ToolDefinition,
};
use yoagent::types::{AgentTool, Content, ToolContext, ToolError, ToolResult};

// ═══════════════════════════════════════════════════════════════
// Builder objects creatable from Rhai scripts
// ═══════════════════════════════════════════════════════════════

/// A tool built by the Rhai script via `Tool(name, desc, schema)`.
#[derive(Clone)]
pub struct RhaiToolDef {
    pub name: String,
    pub description: String,
    pub schema_json: serde_json::Value,
    pub execute: Option<FnPtr>,
}

/// A command built by the Rhai script via `Command(name, desc)`.
#[derive(Clone)]
pub struct RhaiCommandDef {
    pub name: String,
    pub description: String,
    pub execute: Option<FnPtr>,
}

/// A hook built by the Rhai script via `Hook(tool_name)`.
#[derive(Clone)]
pub struct RhaiHookDef {
    pub tool_name: String,
    pub before: Option<FnPtr>,
    pub after: Option<FnPtr>,
}

/// A skill built by the Rhai script via `Skill(name, desc)`.
#[derive(Clone)]
pub struct RhaiSkillDef {
    pub name: String,
    pub description: String,
}

// ═══════════════════════════════════════════════════════════════
// RhaiPluginExtension
// ═══════════════════════════════════════════════════════════════

#[derive(Clone)]
pub struct RhaiPluginExtension {
    name: String,
    tools_data: Vec<ToolEntry>,
    commands_data: Vec<CommandEntry>,
    hooks_data: Vec<HookEntry>,
    skills_data: Vec<SkillEntry>,
    inner: Option<Arc<EngineAst>>,
    /// Cached SkillSet built from skills_data during loading.
    cached_skills: Option<yoagent::skills::SkillSet>,
}

#[derive(Clone)]
struct ToolEntry {
    name: String,
    description: String,
    schema_json: serde_json::Value,
    execute: Option<FnPtr>,
}

#[derive(Clone)]
struct CommandEntry {
    name: String,
    description: String,
    execute: Option<FnPtr>,
}

#[derive(Clone)]
struct HookEntry {
    tool_name: String,
    before: Option<FnPtr>,
    after: Option<FnPtr>,
}

#[derive(Clone)]
struct SkillEntry {
    name: String,
    description: String,
}

/// Shared engine+AST for handler dispatch from spawned blocking threads.
pub(crate) struct EngineAst {
    pub engine: Engine,
    pub ast: AST,
}

impl RhaiPluginExtension {
    pub fn new(name: String) -> Self {
        Self {
            name,
            tools_data: Vec::new(),
            commands_data: Vec::new(),
            hooks_data: Vec::new(),
            skills_data: Vec::new(),
            inner: None,
            cached_skills: None,
        }
    }

    pub fn add_tool(&mut self, tool: RhaiToolDef) {
        self.tools_data.push(ToolEntry {
            name: tool.name,
            description: tool.description,
            schema_json: tool.schema_json,
            execute: tool.execute,
        });
    }

    pub fn add_command(&mut self, cmd: RhaiCommandDef) {
        self.commands_data.push(CommandEntry {
            name: cmd.name,
            description: cmd.description,
            execute: cmd.execute,
        });
    }

    pub fn add_hook(&mut self, hook: RhaiHookDef) {
        self.hooks_data.push(HookEntry {
            tool_name: hook.tool_name,
            before: hook.before,
            after: hook.after,
        });
    }

    pub fn add_skill(&mut self, skill: RhaiSkillDef) {
        self.skills_data.push(SkillEntry {
            name: skill.name,
            description: skill.description,
        });
    }

    /// Build cached SkillSet from skills_data (called by Rust after loading).
    pub fn build_skills(&mut self) {
        if self.skills_data.is_empty() {
            return;
        }
        // Create a temp directory with SKILL.md files so we can load via
        // yoagent's SkillSet::load_dir() (the only public constructor).
        let tmp = std::env::temp_dir().join(format!("rab_skills_{}", self.name));
        std::fs::create_dir_all(&tmp).ok();
        for s in &self.skills_data {
            let skill_dir = tmp.join(&s.name);
            if std::fs::create_dir_all(&skill_dir).is_err() {
                continue;
            }
            let content = format!(
                "---\nname: {}\ndescription: {}\n---\n\n{}",
                s.name, s.description, s.description
            );
            let _ = std::fs::write(skill_dir.join("SKILL.md"), &content);
        }
        if let Ok(set) = yoagent::skills::SkillSet::load_dir(&tmp, &self.name) {
            self.cached_skills = Some(set);
        }
        // Clean up temp dir immediately — SkillSet holds data in memory.
        let _ = std::fs::remove_dir_all(&tmp);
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

    fn skills(&self) -> yoagent::skills::SkillSet {
        self.cached_skills.clone().unwrap_or_default()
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
                    execute: t.execute.clone(),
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
            .map(|c| {
                let execute = c.execute.clone();
                crate::extension::SlashCommand {
                    name: c.name.clone(),
                    description: c.description.clone(),
                    handler: Box::new(ScriptCmdHandler {
                        execute,
                        inner: inner.clone(),
                    }),
                }
            })
            .collect()
    }

    fn tool_hooks(&self) -> Vec<HookRegistration> {
        let inner = self.inner.clone().expect("inner not set");
        self.hooks_data
            .iter()
            .map(|h| {
                let before: Option<BeforeHook> = h.before.clone().map(|fn_ptr| {
                    let fn_ptr = Arc::new(fn_ptr);
                    make_before_hook(fn_ptr, inner.clone())
                });

                let after: Option<AfterHook> = h.after.clone().map(|fn_ptr| {
                    let fn_ptr = Arc::new(fn_ptr);
                    make_after_hook(fn_ptr, inner.clone())
                });

                HookRegistration {
                    tool_name: Cow::Owned(h.tool_name.clone()),
                    before,
                    after,
                }
            })
            .collect()
    }
}

// ═══════════════════════════════════════════════════════════════
// RhaiHookFn — Send+Sync wrapper for hook closures
// ═══════════════════════════════════════════════════════════════
// RhaiHookFn — Send+Sync bridge for hook closures
// ═══════════════════════════════════════════════════════════════

/// Wraps a Rhai `FnPtr` and its `EngineAst` so hook closures can be
/// `Send + Sync`. With Rhai's `sync` feature, `FnPtr` is thread-safe,
/// but the compiler may not infer this for complex nested types.
struct RhaiHookFn(Arc<FnPtr>, Arc<EngineAst>);

// SAFETY: FnPtr is Send+Sync when Rhai's `sync` feature is enabled
// (all internal types: ImmutableString, Dynamic via Arc, etc. are Send+Sync).
// EngineAst (Engine + AST) is also Send+Sync with the `sync` feature.
unsafe impl Send for RhaiHookFn {}
unsafe impl Sync for RhaiHookFn {}

impl RhaiHookFn {
    fn call_before(&self, args: &serde_json::Value) -> Option<BeforeToolCallResult> {
        let args_dynamic = rhai::serde::to_dynamic(args).ok()?;
        let result: Dynamic = self
            .0
            .call::<Dynamic>(&self.1.engine, &self.1.ast, (args_dynamic,))
            .ok()?;
        let map = result.as_map_ref().ok()?;
        let blocked = map
            .get("block")
            .and_then(|v| v.as_bool().ok())
            .unwrap_or(false);
        if blocked {
            let reason = map
                .get("reason")
                .and_then(|v| v.clone().into_string().ok())
                .unwrap_or_default();
            Some(BeforeToolCallResult {
                block: true,
                reason,
            })
        } else {
            None
        }
    }

    fn call_after(
        &self,
        result: &yoagent::types::ToolResult,
        is_error: bool,
    ) -> Option<AfterToolCallResult> {
        let result_text: String = result
            .content
            .iter()
            .filter_map(|c| {
                if let yoagent::types::Content::Text { text } = c {
                    Some(text.as_str())
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        let result_dynamic = rhai::Dynamic::from_map(
            std::iter::IntoIterator::into_iter([("text".into(), rhai::Dynamic::from(result_text))])
                .collect(),
        );
        let args = (result_dynamic, rhai::Dynamic::from_bool(is_error));
        let response: Dynamic = self
            .0
            .call::<Dynamic>(&self.1.engine, &self.1.ast, args)
            .ok()?;
        let map = response.as_map_ref().ok()?;
        let mut out = AfterToolCallResult {
            content: None,
            details: None,
            is_error: None,
        };
        if let Some(content_val) = map.get("content")
            && let Ok(text) = content_val.clone().into_string()
        {
            out.content = Some(vec![yoagent::types::Content::Text { text }]);
        }
        if let Some(err) = map.get("is_error").and_then(|v| v.as_bool().ok()) {
            out.is_error = Some(err);
        }
        Some(out)
    }
}

/// Create a `BeforeHook` from a Rhai `FnPtr` and engine.
fn make_before_hook(fn_ptr: Arc<FnPtr>, inner: Arc<EngineAst>) -> BeforeHook {
    Arc::new(
        move |args: &serde_json::Value| -> Option<BeforeToolCallResult> {
            let handler = RhaiHookFn(fn_ptr.clone(), inner.clone());
            handler.call_before(args)
        },
    )
}

/// Create an `AfterHook` from a Rhai `FnPtr` and engine.
fn make_after_hook(fn_ptr: Arc<FnPtr>, inner: Arc<EngineAst>) -> AfterHook {
    Arc::new(
        move |result: &yoagent::types::ToolResult, is_error: bool| -> Option<AfterToolCallResult> {
            let handler = RhaiHookFn(fn_ptr.clone(), inner.clone());
            handler.call_after(result, is_error)
        },
    )
}

// ═══════════════════════════════════════════════════════════════
// ScriptTool
// ═══════════════════════════════════════════════════════════════

struct ScriptTool {
    name: String,
    description: String,
    schema: serde_json::Value,
    execute: Option<FnPtr>,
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
        let execute = self.execute.clone();

        let result = tokio::task::spawn_blocking(move || {
            let args_dynamic =
                rhai::serde::to_dynamic(&params).map_err(|e| format!("arg conversion: {e}"))?;

            let fn_ptr = execute.as_ref().ok_or("tool has no execute function")?;
            let result = fn_ptr
                .call::<Dynamic>(&inner.engine, &inner.ast, (args_dynamic,))
                .map_err(|e| format!("plugin error: {e}"))?;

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
    execute: Option<FnPtr>,
    inner: Arc<EngineAst>,
}

impl CommandHandler for ScriptCmdHandler {
    fn execute(&self, args: &str) -> anyhow::Result<CommandResult> {
        let fn_ptr = self
            .execute
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("no execute function"))?;
        let result = fn_ptr
            .call::<Dynamic>(&self.inner.engine, &self.inner.ast, (args.to_string(),))
            .map_err(|e| anyhow::anyhow!("plugin error: {e}"))?;
        Ok(CommandResult::Info(
            result.into_string().unwrap_or_default(),
        ))
    }
}

// ═══════════════════════════════════════════════════════════════
// Plugin loading
// ═══════════════════════════════════════════════════════════════

/// Compile and run multiple Rhai plugin files in the same engine, call
/// on_load() from the first (index) file, return the Extension.
///
/// Compile and run a Rhai plugin file, call on_load(), return the Extension.
pub fn load_plugin(path: &Path) -> Result<Box<dyn Extension>, String> {
    let source = std::fs::read_to_string(path).map_err(|e| format!("read failed: {e}"))?;

    let mut engine = Engine::new();
    register_api(&mut engine);

    let plugin_ast = engine
        .compile(&source)
        .map_err(|e| format!("compile error in {}: {}", path.display(), e))?;
    engine
        .run_ast(&plugin_ast)
        .map_err(|e| format!("runtime error in {}: {}", path.display(), e))?;

    let result: Dynamic = engine
        .call_fn(&mut Scope::new(), &plugin_ast, "on_load", ())
        .map_err(|e| format!("on_load() error in {}: {}", path.display(), e))?;

    let mut ext: RhaiPluginExtension = result.try_cast().ok_or_else(|| {
        format!(
            "on_load() must return an Extension object in {}",
            path.display()
        )
    })?;

    // Build cached SkillSet from script-defined skills.
    ext.build_skills();

    ext.set_inner(Arc::new(EngineAst {
        engine,
        ast: plugin_ast,
    }));

    Ok(Box::new(ext))
}

// ═══════════════════════════════════════════════════════════════
// Rhai API registration
// ═══════════════════════════════════════════════════════════════

fn register_api(engine: &mut Engine) {
    engine.register_type::<RhaiPluginExtension>();
    engine.register_type::<RhaiToolDef>();
    engine.register_type::<RhaiCommandDef>();
    engine.register_type::<RhaiHookDef>();
    engine.register_type::<RhaiSkillDef>();

    // --- Extension ---
    engine.register_fn("Extension", RhaiPluginExtension::new);
    engine.register_fn("add_tool", RhaiPluginExtension::add_tool);
    engine.register_fn("add_command", RhaiPluginExtension::add_command);
    engine.register_fn("add_hook", RhaiPluginExtension::add_hook);
    engine.register_fn("add_skill", RhaiPluginExtension::add_skill);

    // --- Tool ---
    engine.register_fn(
        "Tool",
        |name: &str, desc: &str, schema: Dynamic| -> RhaiToolDef {
            let schema_json = crate::extensions::script::rhai_dynamic_to_json(&schema);
            RhaiToolDef {
                name: name.to_string(),
                description: desc.to_string(),
                schema_json,
                execute: None,
            }
        },
    );
    engine.register_set("execute", |tool: &mut RhaiToolDef, handler: Dynamic| {
        if let Some(fn_ptr) = handler.try_cast::<FnPtr>() {
            tool.execute = Some(fn_ptr);
        }
    });

    // --- Command ---
    engine.register_fn("Command", |name: &str, desc: &str| -> RhaiCommandDef {
        RhaiCommandDef {
            name: name.to_string(),
            description: desc.to_string(),
            execute: None,
        }
    });
    // Reuse "execute" setter — Rhai resolves by type (&mut RhaiCommandDef vs &mut RhaiToolDef)
    engine.register_set("execute", |cmd: &mut RhaiCommandDef, handler: Dynamic| {
        if let Some(fn_ptr) = handler.try_cast::<FnPtr>() {
            cmd.execute = Some(fn_ptr);
        }
    });

    // --- Hook ---
    engine.register_fn("Hook", |tool_name: &str| -> RhaiHookDef {
        RhaiHookDef {
            tool_name: tool_name.to_string(),
            before: None,
            after: None,
        }
    });
    engine.register_set("before", |hook: &mut RhaiHookDef, handler: Dynamic| {
        if let Some(fn_ptr) = handler.try_cast::<FnPtr>() {
            hook.before = Some(fn_ptr);
        }
    });
    engine.register_set("after", |hook: &mut RhaiHookDef, handler: Dynamic| {
        if let Some(fn_ptr) = handler.try_cast::<FnPtr>() {
            hook.after = Some(fn_ptr);
        }
    });

    // --- Skill ---
    engine.register_fn("Skill", |name: &str, desc: &str| -> RhaiSkillDef {
        RhaiSkillDef {
            name: name.to_string(),
            description: desc.to_string(),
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
        assert_eq!(ext.tools().len(), 1);
        assert_eq!(ext.tools()[0].name(), "greet");
        assert_eq!(ext.tools()[0].description(), "Greets");

        fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn test_command_constructor_with_inline_fn() {
        let d = std::env::temp_dir().join("rab_rhai_cmd");
        fs::create_dir_all(&d).ok();
        let p = d.join("cmd.rhai");
        fs::write(
            &p,
            r#"
                fn on_load() {
                    let ext = Extension("test-ext");
                    let cmd = Command("hello", "Says hi");
                    cmd.execute = |args| `Hello ${args}`;
                    ext.add_command(cmd);
                    ext
                }
            "#,
        )
        .unwrap();

        let ext = load_plugin(&p).unwrap();
        assert_eq!(ext.name(), "test-ext");
        assert_eq!(ext.commands().len(), 1);
        assert_eq!(ext.commands()[0].name, "hello");

        fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn test_hook_constructor_with_inline_fn() {
        let d = std::env::temp_dir().join("rab_rhai_hook");
        fs::create_dir_all(&d).ok();
        let p = d.join("hook.rhai");
        fs::write(
            &p,
            r#"
                fn on_load() {
                    let ext = Extension("test-ext");
                    let hook = Hook("write");
                    hook.before = |args| {
                        if args.path == "/etc/passwd" {
                            #{ block: true, reason: "nope" }
                        } else {
                            #{}
                        }
                    };
                    ext.add_hook(hook);
                    ext
                }
            "#,
        )
        .unwrap();

        let ext = load_plugin(&p).unwrap();
        assert_eq!(ext.name(), "test-ext");
        let hooks = ext.tool_hooks();
        assert_eq!(hooks.len(), 1);
        assert_eq!(hooks[0].tool_name, "write");
        assert!(hooks[0].before.is_some());

        fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn test_skill_constructor() {
        let d = std::env::temp_dir().join("rab_rhai_skill");
        fs::create_dir_all(&d).ok();
        let p = d.join("skill.rhai");
        fs::write(
            &p,
            r#"
                fn on_load() {
                    let ext = Extension("skill-ext");
                    let skill = Skill("my-skill", "Does something useful");
                    ext.add_skill(skill);
                    ext
                }
            "#,
        )
        .unwrap();

        let ext = load_plugin(&p).unwrap();
        assert_eq!(ext.name(), "skill-ext");
        let skills = ext.skills();
        assert_eq!(skills.len(), 1);

        fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn test_all_objects_together() {
        let d = std::env::temp_dir().join("rab_rhai_all");
        fs::create_dir_all(&d).ok();
        let p = d.join("all.rhai");
        fs::write(
            &p,
            r#"
                fn on_load() {
                    let ext = Extension("full-ext");

                    let tool = Tool("greet", "Greets", #{name: "str"});
                    tool.execute = |a| `Hi ${a.name}!`;
                    ext.add_tool(tool);

                    let cmd = Command("hello", "Says hi");
                    cmd.execute = |args| `Hello ${args}`;
                    ext.add_command(cmd);

                    let hook = Hook("write");
                    hook.before = |args| #{
                        block: args.path == "/etc/passwd",
                        reason: "nope"
                    };
                    ext.add_hook(hook);

                    let skill = Skill("my-skill", "Does something useful");
                    ext.add_skill(skill);

                    ext
                }
            "#,
        )
        .unwrap();

        let ext = load_plugin(&p).unwrap();
        assert_eq!(ext.name(), "full-ext");
        assert_eq!(ext.tools().len(), 1);
        assert_eq!(ext.tools()[0].name(), "greet");
        assert_eq!(ext.commands().len(), 1);
        assert_eq!(ext.commands()[0].name, "hello");
        assert_eq!(ext.tool_hooks().len(), 1);
        assert_eq!(ext.tool_hooks()[0].tool_name, "write");
        assert_eq!(ext.skills().len(), 1);

        fs::remove_dir_all(&d).ok();
    }
}
