//! Steel script engine.
//!
//! Scripts export `(define (on-load) ...)` which constructs and returns
//! an extension handle. Uses a dedicated worker thread since Steel's
//! Engine is !Send.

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
// SteelPluginExtension — a real Extension, created by the script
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
        // Serialize params as JSON string to pass to the Steel handler
        let args_str = serde_json::to_string(&params)
            .map_err(|e| ToolError::Failed(format!("param serialization: {e}")))?;

        // Send handler call to the Steel worker thread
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
/// The Steel script must define `(on-load)` which returns the extension name
/// (as returned by `(Extension "name")`):
///
/// ```scheme
/// (define (on-load)
///   (let ((ext (Extension "test-ext")))
///     (add-tool ext "greet" "Greets" "{}" "greet-fn")
///     (add-command ext "hello" "Says hi" "cmd-hello")
///     ext))
///
/// (define (greet-fn args) ...)
/// (define (cmd-hello args) ...)
/// ```
pub fn load_plugin(path: &Path) -> Result<Box<dyn Extension>, String> {
    use steel::steel_vm::engine::Engine;
    use steel::steel_vm::register_fn::RegisterFn;

    let source = std::fs::read_to_string(path).map_err(|e| format!("read failed: {e}"))?;

    let mut engine = Engine::new();

    // Shared map: extension name → SteelPluginExtension data.
    // `Extension` inserts a new entry and returns the name as a handle;
    // `add-tool` / `add-command` look up the extension by handle.
    let ext_map: Arc<std::sync::Mutex<HashMap<String, SteelPluginExtension>>> =
        Arc::new(std::sync::Mutex::new(HashMap::new()));

    // Register (Extension "name") → returns name as a handle
    engine.register_fn("Extension", {
        let map = ext_map.clone();
        move |name: String| {
            map.lock()
                .unwrap()
                .insert(name.clone(), SteelPluginExtension::new(name.clone()));
            name
        }
    });

    // Register (add-tool ext-handle name desc schema-json handler-fn)
    engine.register_fn("add-tool", {
        let map = ext_map.clone();
        move |ext_name: String, name: String, desc: String, schema: String, handler: String| {
            if let Some(ext) = map.lock().unwrap().get_mut(&ext_name) {
                ext.add_tool(&name, &desc, &schema, &handler);
            }
        }
    });

    // Register (add-command ext-handle name desc fn-name)
    engine.register_fn("add-command", {
        let map = ext_map.clone();
        move |ext_name: String, name: String, desc: String, fn_name: String| {
            if let Some(ext) = map.lock().unwrap().get_mut(&ext_name) {
                ext.add_command(&name, &desc, &fn_name);
            }
        }
    });

    // Evaluate the plugin — defines on-load function
    let wrapped = format!("(begin {})", source);
    engine
        .run(wrapped)
        .map_err(|e| format!("eval error in {}: {}", path.display(), e))?;

    // Call (on-load) — should return the extension name (handle)
    engine
        .run("(define ___rab_ext_result (on-load))")
        .map_err(|e| format!("(on-load) error in {}: {}", path.display(), e))?;

    // Extract the extension name
    let ext_val: steel::rvals::SteelVal = engine
        .extract_value("___rab_ext_result")
        .map_err(|e| format!("(on-load) must return a value in {}: {}", path.display(), e))?;

    let ext_name = match &ext_val {
        steel::rvals::SteelVal::StringV(s) => s.to_string(),
        other => {
            return Err(format!(
                "(on-load) must return a string (extension name) in {}, got: {}",
                path.display(),
                other
            ));
        }
    };

    // Remove the extension from the map
    let mut ext = ext_map
        .lock()
        .unwrap()
        .remove(&ext_name)
        .ok_or_else(|| format!("Extension '{}' not found after (on-load)", ext_name))?;

    // Spawn the worker thread with the engine + script source.
    // Steel's Engine is !Send, so all handler dispatch goes through this thread.
    let source_clone = source.clone();
    let (cmd_tx, cmd_rx) = mpsc::channel::<Cmd>();

    thread::spawn(move || {
        let mut worker_engine = Engine::new();
        let wrapped = format!("(begin {})", source_clone);
        let _ = worker_engine.run(wrapped);

        while let Ok(cmd) = cmd_rx.recv() {
            match cmd {
                Cmd::CallHandler {
                    fn_name,
                    args,
                    reply,
                } => {
                    let result = call_handler(&mut worker_engine, &fn_name, &args);
                    let _ = reply.send(result);
                }
            }
        }
    });

    // Set the channel on the extension for handler dispatch
    ext.set_channel(cmd_tx);

    Ok(Box::new(ext))
}

/// Call a Steel handler function by name, passing args as a string.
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
                        (add-tool ext "greet" "Greets" "{}" "greet-fn")
                        (add-command ext "hello" "Says hi" "cmd-hello")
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
}
