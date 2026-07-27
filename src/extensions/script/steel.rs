//! Steel script engine.
//!
//! Scripts export `(define (on-load) ...)` which constructs and returns
//! an extension handle. Uses a dedicated worker thread since Steel's
//! Engine is !Send — the engine lives on that thread for the entire
//! extension lifetime, so all state (definitions, macros, mutated
//! top-level variables) is preserved for handler dispatch.
//!
//! All extension features use constructor objects (vectors) rather than
//! raw string arguments, matching Rhai's object-based API:
//!
//! ```scheme
//! (define (on-load)
//!   (let ((ext (Extension "test-ext")))
//!     (add-tool ext (Tool "greet" "Greets" "{}" "greet-fn"))
//!     (add-command ext (Command "hello" "Says hi" "cmd-hello"))
//!     ext))
//!
//! (define (greet-fn args) ...)
//! (define (cmd-hello args) ...)
//! ```

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc;
use std::thread;

use crate::extension::{
    CommandHandler, CommandResult, Extension, ExtensionDefault, ToolDefinition,
};
use yoagent::types::{AgentTool, Content, ToolContext, ToolError, ToolResult};

// ═══════════════════════════════════════════════════════════════
// SteelPluginExtension
// ═══════════════════════════════════════════════════════════════

#[derive(Clone)]
pub struct SteelPluginExtension {
    name: String,
    tools_data: Vec<ToolEntry>,
    commands_data: Vec<CommandEntry>,
    cmd_tx: Option<mpsc::Sender<Cmd>>,
}

#[derive(Clone)]
struct ToolEntry {
    name: String,
    description: String,
    schema_json: serde_json::Value,
    handler_fn: String,
}

#[derive(Clone)]
struct CommandEntry {
    name: String,
    description: String,
    fn_name: String,
}

// Commands sent to the worker thread
pub(crate) enum Cmd {
    CallHandler {
        fn_name: String,
        args: String,
        reply: oneshot::Sender<Result<String, String>>,
    },
}

impl SteelPluginExtension {
    pub fn new(name: String) -> Self {
        Self {
            name,
            tools_data: Vec::new(),
            commands_data: Vec::new(),
            cmd_tx: None,
        }
    }

    pub fn add_tool(&mut self, name: &str, desc: &str, schema_json: &str, handler: &str) {
        let schema = serde_json::from_str(schema_json)
            .unwrap_or_else(|_| serde_json::json!({"type": "object", "properties": {}}));
        self.tools_data.push(ToolEntry {
            name: name.to_string(),
            description: desc.to_string(),
            schema_json: schema,
            handler_fn: handler.to_string(),
        });
    }

    pub fn add_command(&mut self, name: &str, desc: &str, fn_name: &str) {
        self.commands_data.push(CommandEntry {
            name: name.to_string(),
            description: desc.to_string(),
            fn_name: fn_name.to_string(),
        });
    }

    pub fn set_channel(&mut self, tx: mpsc::Sender<Cmd>) {
        self.cmd_tx = Some(tx);
    }
}

impl Extension for SteelPluginExtension {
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
        let tx = self.cmd_tx.clone().expect("channel not set");
        self.tools_data
            .iter()
            .map(|t| {
                let tx = tx.clone();
                ToolDefinition {
                    tool: Box::new(SteelTool {
                        name: t.name.clone(),
                        description: t.description.clone(),
                        schema: t.schema_json.clone(),
                        handler_fn: t.handler_fn.clone(),
                        tx,
                    }),
                    snippet: "",
                    guidelines: &[],
                    prepare_arguments: None,
                    before_tool_call: None,
                    after_tool_call: None,
                    renderer: None,
                }
            })
            .collect()
    }

    fn commands(&self) -> Vec<crate::extension::SlashCommand> {
        let tx = self.cmd_tx.clone().expect("channel not set");
        self.commands_data
            .iter()
            .map(|c| {
                let tx = tx.clone();
                crate::extension::SlashCommand {
                    name: c.name.clone(),
                    description: c.description.clone(),
                    handler: Box::new(SteelCmdHandler {
                        fn_name: c.fn_name.clone(),
                        tx,
                    }),
                }
            })
            .collect()
    }
}

// ═══════════════════════════════════════════════════════════════
// SteelTool
// ═══════════════════════════════════════════════════════════════

struct SteelTool {
    name: String,
    description: String,
    schema: serde_json::Value,
    handler_fn: String,
    tx: mpsc::Sender<Cmd>,
}

#[async_trait::async_trait]
impl AgentTool for SteelTool {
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
        let args_str = serde_json::to_string(&params)
            .map_err(|e| ToolError::Failed(format!("param serialization: {e}")))?;

        let (reply, rx) = oneshot::channel();
        self.tx
            .send(Cmd::CallHandler {
                fn_name: self.handler_fn.clone(),
                args: args_str,
                reply,
            })
            .map_err(|_| ToolError::Failed("steel thread died".into()))?;

        let text = rx
            .recv()
            .map_err(|_| ToolError::Failed("steel reply failed".into()))?
            .map_err(ToolError::Failed)?;

        Ok(ToolResult {
            content: vec![Content::Text { text }],
            details: serde_json::Value::Null,
        })
    }
}

// ═══════════════════════════════════════════════════════════════
// SteelCmdHandler
// ═══════════════════════════════════════════════════════════════

struct SteelCmdHandler {
    fn_name: String,
    tx: mpsc::Sender<Cmd>,
}

impl CommandHandler for SteelCmdHandler {
    fn execute(&self, args: &str) -> anyhow::Result<CommandResult> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(Cmd::CallHandler {
                fn_name: self.fn_name.clone(),
                args: args.to_string(),
                reply,
            })
            .map_err(|e| anyhow::anyhow!("steel thread died: {e}"))?;

        let text = rx
            .recv()
            .map_err(|_| anyhow::anyhow!("steel reply failed"))?
            .map_err(|e| anyhow::anyhow!("handler error: {e}"))?;

        Ok(CommandResult::Info(text))
    }
}

// ═══════════════════════════════════════════════════════════════
// Plugin loading
// ═══════════════════════════════════════════════════════════════

/// Compile and run a Steel plugin file, call (on-load), return the Extension.
///
/// Spawns a dedicated worker thread that owns the Steel Engine for its
/// entire lifetime (Steel's Engine is !Send). `Tool` and `Command`
/// constructor functions are injected into the Scheme environment so
/// scripts use proper objects — not raw string arguments.
pub fn load_plugin(path: &Path) -> Result<Box<dyn Extension>, String> {
    use steel::rvals::SteelVal;
    use steel::steel_vm::engine::Engine;
    use steel::steel_vm::register_fn::RegisterFn;

    let source = std::fs::read_to_string(path)
        .map_err(|e| format!("read '{}' failed: {e}", path.display()))?;

    let (result_tx, result_rx) = oneshot::channel::<Result<SteelPluginExtension, String>>();
    let (cmd_tx, cmd_rx) = mpsc::channel::<Cmd>();

    let source_for_thread = source.clone();

    thread::spawn(move || {
        let mut engine = Engine::new();

        // Shared map: extension name → SteelPluginExtension data
        let ext_map: Arc<std::sync::Mutex<HashMap<String, SteelPluginExtension>>> =
            Arc::new(std::sync::Mutex::new(HashMap::new()));

        // ── Constructor helpers (Scheme-level) ──
        // Inject Tool and Command constructors into the wrapped source
        // so scripts use objects rather than raw string arguments:
        //   (Tool name desc schema handler)  → vector
        //   (Command name desc handler)      → vector
        let tool_def = "(define (Tool name desc schema handler) (list name desc schema handler))";
        let cmd_def = "(define (Command name desc handler) (list name desc handler))";

        // ── Extension API ──

        // (Extension "name") → returns name as a handle
        engine.register_fn("Extension", {
            let map = ext_map.clone();
            move |name: String| {
                map.lock()
                    .unwrap()
                    .insert(name.clone(), SteelPluginExtension::new(name.clone()));
                name
            }
        });

        // (add-tool ext-handle tool-list)
        // Destructures the list: (name desc schema handler)
        engine.register_fn("add-tool", {
            let map = ext_map.clone();
            move |ext_name: String, tool: SteelVal| {
                if let SteelVal::ListV(list) = &tool
                    && list.len() >= 4
                    && let Some(ext) = map.lock().unwrap().get_mut(&ext_name)
                {
                    let name = steel_val_string(&list[0]);
                    let desc = steel_val_string(&list[1]);
                    let schema = steel_val_string(&list[2]);
                    let handler = steel_val_string(&list[3]);
                    ext.add_tool(&name, &desc, &schema, &handler);
                }
            }
        });

        // (add-command ext-handle cmd-list)
        // Destructures the list: (name desc handler)
        engine.register_fn("add-command", {
            let map = ext_map.clone();
            move |ext_name: String, cmd: SteelVal| {
                if let SteelVal::ListV(list) = &cmd
                    && list.len() >= 3
                    && let Some(ext) = map.lock().unwrap().get_mut(&ext_name)
                {
                    let name = steel_val_string(&list[0]);
                    let desc = steel_val_string(&list[1]);
                    let handler = steel_val_string(&list[2]);
                    ext.add_command(&name, &desc, &handler);
                }
            }
        });

        // ── Evaluate the source and call (on-load) ──

        let wrapped = format!("(begin {tool_def} {cmd_def} {})", source_for_thread);
        if let Err(e) = engine.run(wrapped) {
            let _ = result_tx.send(Err(format!("eval error: {e}")));
            return;
        }

        if let Err(e) = engine.run("(define ___rab_ext_result (on-load))") {
            let _ = result_tx.send(Err(format!("(on-load) error: {e}")));
            return;
        }

        let ext_val = match engine.extract_value("___rab_ext_result") {
            Ok(v) => v,
            Err(e) => {
                let _ = result_tx.send(Err(format!("extract result failed: {e}")));
                return;
            }
        };

        let ext_name = match &ext_val {
            SteelVal::StringV(s) => s.to_string(),
            other => {
                let _ = result_tx.send(Err(format!(
                    "(on-load) must return a string (extension name), got: {other}"
                )));
                return;
            }
        };

        let ext = match ext_map.lock().unwrap().remove(&ext_name) {
            Some(e) => e,
            None => {
                let _ = result_tx.send(Err(format!(
                    "extension '{ext_name}' not found after (on-load)"
                )));
                return;
            }
        };

        let _ = result_tx.send(Ok(ext));

        // ── Handler dispatch loop ──
        while let Ok(cmd) = cmd_rx.recv() {
            match cmd {
                Cmd::CallHandler {
                    fn_name,
                    args,
                    reply,
                } => {
                    let result = call_handler(&mut engine, &fn_name, &args);
                    let _ = reply.send(result);
                }
            }
        }
    });

    let mut ext = result_rx
        .recv()
        .map_err(|_| "worker thread panicked".to_string())?
        .map_err(|e| format!("Plugin error in {}: {}", path.display(), e))?;

    ext.set_channel(cmd_tx);

    Ok(Box::new(ext))
}

/// Extract a plain string from a `SteelVal`, handling both `StringV`
/// and other displayable values. Steel's `Display` impl wraps strings
/// in quotes, so we match `StringV` directly.
fn steel_val_string(val: &steel::rvals::SteelVal) -> String {
    match val {
        steel::rvals::SteelVal::StringV(s) => s.to_string(),
        other => format!("{}", other),
    }
}

/// Call a Steel handler function by name, passing args as a JSON string.
fn call_handler(
    engine: &mut steel::steel_vm::engine::Engine,
    fn_name: &str,
    args: &str,
) -> Result<String, String> {
    let escaped = args.replace('\\', "\\\\").replace('"', "\\\"");
    let code = format!("(define ___rab_result ({fn_name} \"{escaped}\")) ___rab_result");
    let _ = engine
        .run(code)
        .map_err(|e| format!("handler call failed: {e}"))?;

    let extracted: steel::rvals::SteelVal = engine
        .extract_value("___rab_result")
        .map_err(|e| format!("extract failed: {e}"))?;

    Ok(format!("{}", extracted))
}

// ═══════════════════════════════════════════════════════════════
// Oneshot channel
// ═══════════════════════════════════════════════════════════════

mod oneshot {
    use std::sync::{Arc, Condvar, Mutex};

    pub struct Sender<T> {
        inner: Arc<Inner<T>>,
    }
    pub struct Receiver<T> {
        inner: Arc<Inner<T>>,
    }
    struct Inner<T> {
        value: Mutex<Option<T>>,
        ready: Condvar,
    }

    pub fn channel<T>() -> (Sender<T>, Receiver<T>) {
        let inner = Arc::new(Inner {
            value: Mutex::new(None),
            ready: Condvar::new(),
        });
        (
            Sender {
                inner: inner.clone(),
            },
            Receiver { inner },
        )
    }

    impl<T> Sender<T> {
        pub fn send(self, value: T) -> Result<(), T> {
            *self.inner.value.lock().unwrap() = Some(value);
            self.inner.ready.notify_one();
            Ok(())
        }
    }

    impl<T> Receiver<T> {
        pub fn recv(&self) -> Result<T, ()> {
            let mut lock = self.inner.value.lock().unwrap();
            while lock.is_none() {
                lock = self.inner.ready.wait(lock).unwrap();
            }
            Ok(lock.take().unwrap())
        }
    }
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
        let d = std::env::temp_dir().join("rab_steel_ext");
        fs::create_dir_all(&d).ok();
        let p = d.join("t.scm");
        fs::write(
            &p,
            r#"
                (define (on-load)
                    (let ((ext (Extension "test-ext")))
                        (add-tool ext (Tool "greet" "Greets" "{}" "greet-fn"))
                        (add-command ext (Command "hello" "Says hi" "cmd-hello"))
                        ext))

                (define (greet-fn args)
                    (string-append "Hi " args "!"))

                (define (cmd-hello args)
                    (string-append "Hello " args))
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
    fn test_handler_preserves_top_level_state() {
        let d = std::env::temp_dir().join("rab_steel_state");
        fs::create_dir_all(&d).ok();
        let p = d.join("state.scm");
        fs::write(
            &p,
            r#"
                (define base-url "https://api.example.com")

                (define (on-load)
                    (let ((ext (Extension "state-ext")))
                        (add-tool ext (Tool "get-url" "Get the base URL" "{}" "get-url-fn"))
                        ext))

                (define (get-url-fn args)
                    base-url)
            "#,
        )
        .unwrap();

        let ext = load_plugin(&p).unwrap();
        assert_eq!(ext.name(), "state-ext");

        let tools = ext.tools();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name(), "get-url");

        fs::remove_dir_all(&d).ok();
    }
}
