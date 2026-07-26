//! Session tree selector — visual tree navigation overlay for `/tree`.
//!
//! Displays the session as an interactive tree with box-drawing characters,
//! search, filter modes, and entry selection for navigation.

use std::collections::{HashMap, HashSet};

use crate::agent::session::{
    KIND_ACTIVE_TOOLS_CHANGE, KIND_BRANCH_SUMMARY, KIND_COMPACTION, KIND_LABEL, KIND_MODEL_CHANGE,
    KIND_SESSION_COST, KIND_THINKING_LEVEL_CHANGE,
};
use crate::agent::ui::theme::{RabTheme, current_theme};
use crate::tui::Component;
use crate::tui::keybindings::{
    ACTION_EDITOR_DELETE_CHAR_BACKWARD, ACTION_EDITOR_PAGE_DOWN, ACTION_EDITOR_PAGE_UP,
    ACTION_SELECT_CANCEL, ACTION_SELECT_CONFIRM, ACTION_SELECT_DOWN, ACTION_SELECT_UP,
    get_keybindings,
};
use crate::tui::util::truncate_to_width;
use crossterm::event::KeyEvent;
use yoagent::session::SessionEntry;
use yoagent::types::{AgentMessage, Content, Message, StopReason};

// ── Filter modes ──────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq)]
enum FilterMode {
    /// Hide settings/bookkeeping entries (model changes, thinking changes, costs, etc.)
    Default,
    /// Show only user messages
    UserOnly,
    /// Show only labeled entries
    LabeledOnly,
    /// Show everything
    All,
}

impl FilterMode {
    fn cycle(self) -> Self {
        match self {
            Self::Default => Self::UserOnly,
            Self::UserOnly => Self::LabeledOnly,
            Self::LabeledOnly => Self::All,
            Self::All => Self::Default,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Default => "",
            Self::UserOnly => "[user]",
            Self::LabeledOnly => "[labeled]",
            Self::All => "[all]",
        }
    }
}

// ── Flat display node ─────────────────────────────────────────────────────

/// A single rendered row in the tree view.
struct FlatNode {
    entry_id: String,
    /// Visual indent level (0 = root, 1 = child, etc.)
    indent: usize,
    /// Whether this node is the last child of its parent.
    /// Only used for rendering (└ vs ├) when `show_connector` is true.
    is_last: bool,
    /// Whether to show a connector (├/└) before content
    show_connector: bool,
    /// Gutters: for each ancestor level where a connector was shown,
    /// whether to continue the vertical line (│) for non-last ancestors.
    gutters: Vec<(usize, bool)>,
    /// This node is on the root→current_leaf path
    is_on_active_path: bool,
    /// This node IS the current leaf
    is_current_leaf: bool,
    /// Human-readable role label used for rendering
    role_label: &'static str,
    /// Whether this is a settings/bookkeeping entry (hidden in Default mode)
    is_settings_entry: bool,
    /// One-line display text
    display_text: String,
    /// User-assigned label, if any
    label: Option<String>,
    /// Whether this entry has a user-assigned label
    has_label: bool,
}

// ── TreeSelector component ────────────────────────────────────────────────

pub struct TreeSelector {
    flat_nodes: Vec<FlatNode>,
    /// Indices into flat_nodes after applying filter + search
    filtered_indices: Vec<usize>,
    selected_index: usize,
    current_leaf_id: Option<String>,
    search_query: String,
    filter_mode: FilterMode,
    max_visible: usize,
    scroll_offset: usize,

    // Callbacks
    pub on_select: Option<Box<dyn FnOnce(String)>>,
    pub on_cancel: Option<Box<dyn FnOnce()>>,
}

impl TreeSelector {
    /// Build a tree selector from raw session entries.
    pub fn new(
        entries: &[SessionEntry],
        current_leaf_id: Option<String>,
        max_visible: usize,
    ) -> Self {
        let label_map = build_label_map(entries);
        let flat_nodes = flatten_tree(entries, current_leaf_id.as_deref(), &label_map);
        let total = flat_nodes.len();
        let mut selector = Self {
            flat_nodes,
            filtered_indices: (0..total).collect(),
            selected_index: 0,
            current_leaf_id,
            search_query: String::new(),
            filter_mode: FilterMode::Default,
            max_visible: max_visible.max(5),
            scroll_offset: 0,
            on_select: None,
            on_cancel: None,
        };
        selector.apply_filter();
        // Start selection on the current leaf, or last entry if not in view
        if let Some(ref leaf) = selector.current_leaf_id
            && let Some(idx) = selector.index_of_entry(leaf)
        {
            selector.selected_index = idx;
            selector.adjust_scroll();
        }
        selector
    }

    /// Find the index in `filtered_indices` for a given entry id.
    fn index_of_entry(&self, entry_id: &str) -> Option<usize> {
        self.filtered_indices
            .iter()
            .position(|&i| self.flat_nodes[i].entry_id == entry_id)
    }

    fn move_up(&mut self) {
        if self.filtered_indices.is_empty() {
            return;
        }
        if self.selected_index == 0 {
            self.selected_index = self.filtered_indices.len() - 1;
        } else {
            self.selected_index -= 1;
        }
        self.adjust_scroll();
    }

    fn move_down(&mut self) {
        if self.filtered_indices.is_empty() {
            return;
        }
        let last = self.filtered_indices.len() - 1;
        self.selected_index = if self.selected_index >= last {
            0
        } else {
            self.selected_index + 1
        };
        self.adjust_scroll();
    }

    fn page_up(&mut self) {
        if self.filtered_indices.is_empty() {
            return;
        }
        self.selected_index = self.selected_index.saturating_sub(self.max_visible);
        self.adjust_scroll();
    }

    fn page_down(&mut self) {
        if self.filtered_indices.is_empty() {
            return;
        }
        let last = self.filtered_indices.len() - 1;
        self.selected_index = (self.selected_index + self.max_visible).min(last);
        self.adjust_scroll();
    }

    fn adjust_scroll(&mut self) {
        if self.filtered_indices.len() <= self.max_visible {
            self.scroll_offset = 0;
            return;
        }
        let half = self.max_visible / 2;
        if self.selected_index < half {
            self.scroll_offset = 0;
        } else {
            self.scroll_offset =
                (self.selected_index - half).min(self.filtered_indices.len() - self.max_visible);
        }
    }

    fn apply_filter(&mut self) {
        let search_lower = self.search_query.to_lowercase();
        let search_tokens: Vec<&str> = if search_lower.is_empty() {
            vec![]
        } else {
            search_lower.split_whitespace().collect()
        };

        self.filtered_indices = (0..self.flat_nodes.len())
            .filter(|&i| {
                let node = &self.flat_nodes[i];

                // Filter mode
                match self.filter_mode {
                    FilterMode::Default => {
                        if node.is_settings_entry {
                            return false;
                        }
                    }
                    FilterMode::UserOnly => {
                        if node.role_label != "user" {
                            return false;
                        }
                    }
                    FilterMode::LabeledOnly => {
                        if !node.has_label {
                            return false;
                        }
                    }
                    FilterMode::All => {}
                }

                // Search
                if !search_tokens.is_empty() {
                    let text = node.display_text.to_lowercase();
                    let label_match = node
                        .label
                        .as_ref()
                        .map(|l| l.to_lowercase())
                        .unwrap_or_default();
                    let role = node.role_label;
                    for token in &search_tokens {
                        if !text.contains(token)
                            && !label_match.contains(token)
                            && !role.contains(token)
                        {
                            return false;
                        }
                    }
                }

                true
            })
            .collect();

        // Clamp selection
        self.selected_index = self
            .selected_index
            .min(self.filtered_indices.len().saturating_sub(1));
        self.adjust_scroll();
    }

    /// Get the entry ID currently selected, if any.
    pub fn selected_entry_id(&self) -> Option<String> {
        self.filtered_indices
            .get(self.selected_index)
            .map(|&i| self.flat_nodes[i].entry_id.clone())
    }
}

impl Component for TreeSelector {
    fn render(&mut self, width: usize) -> Vec<String> {
        let theme = current_theme();
        let mut lines: Vec<String> = Vec::new();

        if self.flat_nodes.is_empty() {
            lines.push(theme.dim("  No session entries"));
            return lines;
        }

        // ── Title bar ──
        lines.push(format!("  {}", theme.bold(&theme.accent("Session Tree"))));
        lines.push(theme.dim("  Browse session history · Enter to navigate · Type to search"));
        lines.push(String::new());

        // ── Entries ──
        if self.filtered_indices.is_empty() {
            lines.push(theme.dim("  No matching entries"));
            lines.push(String::new());
            lines.push(theme.dim(&format!(
                "  ({}/{}){}",
                0,
                self.flat_nodes.len(),
                self.filter_mode.label()
            )));
            return lines;
        }

        let end = (self.scroll_offset + self.max_visible).min(self.filtered_indices.len());
        let visible_slice = &self.filtered_indices[self.scroll_offset..end];

        for &node_idx in visible_slice {
            let node = &self.flat_nodes[node_idx];
            let is_selected = node_idx
                == self
                    .filtered_indices
                    .get(self.selected_index)
                    .copied()
                    .unwrap_or(usize::MAX);

            let line = self.render_node(&theme, node, is_selected, width);
            lines.push(line);
        }

        // ── Scroll/status indicator ──
        lines.push(theme.dim(&format!(
            "  ({}/{}){}",
            self.selected_index + 1,
            self.filtered_indices.len(),
            self.filter_mode.label()
        )));

        // ── Filter hint ──
        let mut hints = Vec::new();
        hints.push("↑↓");
        hints.push("PgUp/PgDn");
        if !self.search_query.is_empty() {
            hints.push("Esc:clear");
        } else {
            hints.push("Esc:close");
        }
        hints.push("f:filter");
        lines.push(theme.muted(&format!("  {}", hints.join(" · "))));

        lines
    }

    fn handle_input(&mut self, key: &KeyEvent) -> bool {
        let kb = get_keybindings();

        if kb.matches(key, ACTION_SELECT_UP) {
            self.move_up();
            return true;
        }

        if kb.matches(key, ACTION_SELECT_DOWN) {
            self.move_down();
            return true;
        }

        if kb.matches(key, ACTION_EDITOR_PAGE_UP) {
            self.page_up();
            return true;
        }

        if kb.matches(key, ACTION_EDITOR_PAGE_DOWN) {
            self.page_down();
            return true;
        }

        if kb.matches(key, ACTION_SELECT_CONFIRM) {
            if let Some(entry_id) = self.selected_entry_id()
                && let Some(cb) = self.on_select.take()
            {
                cb(entry_id);
            }
            return true;
        }

        if kb.matches(key, ACTION_SELECT_CANCEL) {
            if self.search_query.is_empty() {
                if let Some(cb) = self.on_cancel.take() {
                    cb();
                }
            } else {
                self.search_query.clear();
                self.apply_filter();
            }
            return true;
        }

        if kb.matches(key, ACTION_EDITOR_DELETE_CHAR_BACKWARD) {
            if !self.search_query.is_empty() {
                self.search_query.pop();
                self.apply_filter();
            }
            return true;
        }

        // Cycle filter on 'f' key
        if let crossterm::event::KeyCode::Char('f') = key.code
            && key.modifiers.is_empty()
        {
            self.filter_mode = self.filter_mode.cycle();
            self.apply_filter();
            return true;
        }

        // Search: printable characters
        if let crossterm::event::KeyCode::Char(c) = key.code
            && !key
                .modifiers
                .contains(crossterm::event::KeyModifiers::CONTROL)
            && !key.modifiers.contains(crossterm::event::KeyModifiers::ALT)
            && !key.modifiers.contains(crossterm::event::KeyModifiers::META)
        {
            // Ignore function keys and escape-like chars
            if c != '\x1b' && !c.is_ascii_control() {
                self.search_query.push(c);
                self.apply_filter();
                return true;
            }
        }

        false
    }
}

// ── Rendering helpers ─────────────────────────────────────────────────────

impl TreeSelector {
    fn render_node(
        &self,
        theme: &RabTheme,
        node: &FlatNode,
        is_selected: bool,
        width: usize,
    ) -> String {
        // ── Build tree prefix (indent + gutters + connector) ──
        let prefix = theme.dim(&self.build_tree_prefix(node));

        // ── Selection cursor ──
        let sel = if is_selected {
            theme.accent("▸ ")
        } else {
            "  ".to_string()
        };

        // ── Active path marker ──
        let marker = if node.is_current_leaf {
            theme.accent("* ")
        } else if node.is_on_active_path {
            theme.dim("• ")
        } else {
            String::new()
        };

        // ── Role label ──
        let role_color = match node.role_label {
            "user" => "accent",
            "assistant" => "success",
            "tool" => "dim",
            "label" => "warning",
            "compaction" => "borderAccent",
            "settings" => "dim",
            "cost" => "muted",
            _ => "text",
        };

        let role_tag = if node.is_settings_entry || node.role_label == "cost" {
            String::new()
        } else {
            let r = match node.role_label {
                "user" => "user",
                "assistant" => "asst",
                "tool" => "tool",
                "label" => "label",
                "compaction" => "cmpct",
                _ => node.role_label,
            };
            format!("{}: ", theme.fg(role_color, r))
        };

        // ── User label ──
        let label_tag = node
            .label
            .as_ref()
            .filter(|l| !l.is_empty())
            .map(|l| format!("{} ", theme.fg("warning", &format!("[{}]", l))))
            .unwrap_or_default();

        // ── Content text ──
        let content = &node.display_text;
        let content_color = if is_selected {
            "text" // bold applied below
        } else if node.is_settings_entry || node.role_label == "cost" {
            "dim"
        } else {
            "text"
        };
        let content_text = theme.fg(content_color, content);

        // ── Assemble ──
        let raw = format!(
            "{}{}{}{}{}{}",
            prefix, sel, marker, label_tag, role_tag, content_text
        );
        let final_line = if is_selected { theme.bold(&raw) } else { raw };

        truncate_to_width(&final_line, width, "", false)
    }

    fn build_tree_prefix(&self, node: &FlatNode) -> String {
        let total_chars = node.indent;
        if total_chars == 0 {
            return String::new();
        }

        let connector_position = if node.show_connector {
            Some(node.indent.saturating_sub(1))
        } else {
            None
        };

        let mut chars: Vec<&str> = Vec::with_capacity(total_chars);
        for i in 0..total_chars {
            // Connector takes priority over gutter (it encodes both horizontal + vertical)
            if let Some(cpos) = connector_position
                && i == cpos
            {
                chars.push(if node.is_last { "└" } else { "├" });
            } else if let Some((_, show)) = node.gutters.iter().find(|(l, _)| *l == i) {
                // Gutter at this level
                chars.push(if *show { "│" } else { " " });
            } else {
                chars.push(" ");
            }
        }

        chars.concat()
    }
}

// ── Tree flattening ───────────────────────────────────────────────────────

/// Flatten the session entry tree into a display list.
fn flatten_tree(
    entries: &[SessionEntry],
    current_leaf: Option<&str>,
    label_map: &HashMap<String, String>,
) -> Vec<FlatNode> {
    // Build entry lookup
    let entry_map: HashMap<&str, &SessionEntry> =
        HashMap::from_iter(entries.iter().map(|e| (e.id.as_str(), e)));

    // Build children adjacency
    let mut children: HashMap<Option<&str>, Vec<&SessionEntry>> = HashMap::new();
    for entry in entries {
        children
            .entry(entry.parent_id.as_deref())
            .or_default()
            .push(entry);
    }
    for list in children.values_mut() {
        list.sort_by_key(|e| e.timestamp);
    }

    // Active path: ids from leaf to root
    let mut active_path: HashSet<&str> = HashSet::new();
    if let Some(leaf) = current_leaf {
        let mut cursor = Some(leaf);
        let mut visited = HashSet::new();
        while let Some(id) = cursor
            && visited.insert(id)
        {
            active_path.insert(id);
            cursor = entry_map.get(id).and_then(|e| e.parent_id.as_deref());
        }
    }

    // Roots (entries with no parent, or whose parent is missing)
    let roots = children.remove(&None).unwrap_or_default();

    // Stack for DFS flattening
    //
    // Algorithm:
    // - indent = number of branching ancestors (only increments when parent has >1 child)
    // - show_connector when parent has >1 child
    // - gutters track ancestor connector positions for vertical lines
    struct StackItem<'a> {
        entry: &'a SessionEntry,
        indent: usize,
        parent_has_multiple: bool,
        is_last: bool,
        gutters: Vec<(usize, bool)>,
    }

    let mut result: Vec<FlatNode> = Vec::with_capacity(entries.len());
    let mut stack: Vec<StackItem> = Vec::new();

    // Push orphans first so they end up at the bottom of the stack
    // and appear after legitimate chronological roots.
    for entry in entries {
        if let Some(ref pid) = entry.parent_id
            && !entry_map.contains_key(pid.as_str())
            && !roots.iter().any(|r| r.id == entry.id)
        {
            // Orphan: parent doesn't exist — promote to root
            stack.push(StackItem {
                entry,
                indent: 0,
                parent_has_multiple: false,
                is_last: true,
                gutters: vec![],
            });
        }
    }

    // Push roots in reverse so first root is processed first (LIFO).
    // Roots go on top of orphans, so they appear before orphans.
    for (i, entry) in roots.iter().enumerate().rev() {
        let is_last = i == 0;
        stack.push(StackItem {
            entry,
            indent: 0,
            parent_has_multiple: roots.len() > 1,
            is_last,
            gutters: vec![],
        });
    }

    while let Some(item) = stack.pop() {
        let show_connector = item.parent_has_multiple && item.indent > 0;

        // Pre-compute display info
        let (role_label, is_settings, display_text) = entry_display_info(item.entry);
        let has_label = label_map.contains_key(item.entry.id.as_str());
        let label = label_map.get(item.entry.id.as_str()).cloned();

        result.push(FlatNode {
            entry_id: item.entry.id.clone(),
            indent: item.indent,
            is_last: item.is_last,
            show_connector,
            gutters: item.gutters.clone(),
            is_on_active_path: active_path.contains(item.entry.id.as_str()),
            is_current_leaf: current_leaf == Some(item.entry.id.as_str()),
            role_label,
            is_settings_entry: is_settings,
            display_text,
            label,
            has_label,
        });

        // Process children
        let kids = children
            .remove(&Some(item.entry.id.as_str()))
            .unwrap_or_default();
        let has_multiple_kids = kids.len() > 1;

        // Compute gutters for children
        // If this node shows a connector, add a gutter entry for descendants
        let connector_position = if show_connector {
            Some(item.indent.saturating_sub(1))
        } else {
            None
        };
        let mut child_gutters = item.gutters;
        if let Some(pos) = connector_position {
            child_gutters.push((pos, !item.is_last));
        }

        // Only increment indent when branching (parent has multiple children)
        let child_indent = item.indent + if has_multiple_kids { 1 } else { 0 };

        // Push children in reverse order so they're processed left-to-right
        for (i, kid) in kids.iter().enumerate().rev() {
            let kid_is_last = i == 0;
            stack.push(StackItem {
                entry: kid,
                indent: child_indent,
                parent_has_multiple: has_multiple_kids,
                is_last: kid_is_last,
                gutters: child_gutters.clone(),
            });
        }
    }

    result
}

// ── Display helpers ───────────────────────────────────────────────────────

/// Determine display info for an entry: role label, whether it's a settings entry, and display text.
fn entry_display_info(entry: &SessionEntry) -> (&'static str, bool, String) {
    match &entry.message {
        AgentMessage::Llm(msg) => match msg {
            Message::User { content, .. } => {
                let text = extract_text_content(content, 120);
                if text.is_empty() {
                    ("user", false, "(no text)".to_string())
                } else {
                    ("user", false, text)
                }
            }
            Message::Assistant {
                content,
                stop_reason,
                error_message,
                ..
            } => {
                let text = extract_text_content(content, 120);
                if !text.is_empty() {
                    ("assistant", false, text)
                } else if *stop_reason == StopReason::Aborted {
                    ("assistant", false, "(aborted)".to_string())
                } else if let Some(err) = error_message {
                    ("assistant", false, truncate_str(err, 100))
                } else if let Some(tool_name) = content.iter().find_map(|c| match c {
                    Content::ToolCall { name, .. } => Some(name.as_str()),
                    _ => None,
                }) {
                    ("assistant", false, format!("[tool: {}]", tool_name))
                } else if content
                    .iter()
                    .any(|c| matches!(c, Content::Thinking { .. }))
                {
                    ("assistant", false, "[thinking]".to_string())
                } else {
                    ("assistant", false, "(no content)".to_string())
                }
            }
            Message::ToolResult { tool_name, .. } => ("tool", false, format!("[{}]", tool_name)),
        },
        AgentMessage::Extension(ext) => match ext.kind.as_str() {
            KIND_LABEL => {
                let label_text = ext.data["label"]
                    .as_str()
                    .unwrap_or("(cleared)")
                    .to_string();
                ("label", true, format!("label: {}", label_text))
            }
            KIND_COMPACTION => {
                let tokens = ext.data["tokensBefore"].as_u64().unwrap_or(0) / 1000;
                (
                    "compaction",
                    false,
                    format!("[compaction: {}k tokens]", tokens),
                )
            }
            KIND_BRANCH_SUMMARY => {
                let summary = ext.data["summary"].as_str().unwrap_or("");
                ("branch_summary", false, truncate_str(summary, 120))
            }
            KIND_MODEL_CHANGE => {
                let model = ext.data["modelId"].as_str().unwrap_or("");
                ("settings", true, format!("[model: {}]", model))
            }
            KIND_THINKING_LEVEL_CHANGE => {
                let level = ext.data["level"].as_str().unwrap_or("");
                ("settings", true, format!("[thinking: {}]", level))
            }
            KIND_ACTIVE_TOOLS_CHANGE => ("settings", true, "[tools changed]".to_string()),
            KIND_SESSION_COST => {
                let total = ext.data["total"].as_f64().unwrap_or(0.0);
                ("cost", true, format!("[cost: ${:.6}]", total))
            }
            _ => {
                // Other extension types
                let text = ext.data["text"]
                    .as_str()
                    .or_else(|| ext.data.as_str())
                    .unwrap_or("")
                    .to_string();
                let text = if text.is_empty() {
                    format!("[{}]", ext.kind)
                } else {
                    truncate_str(&text, 120)
                };
                ("settings", true, text)
            }
        },
    }
}

/// Extract text content from content blocks, truncated to max_len.
/// Replaces newlines with spaces so each entry renders as a single line.
fn extract_text_content(content: &[Content], max_len: usize) -> String {
    let mut result = String::with_capacity(max_len.min(256));
    for block in content {
        if let Content::Text { text: t } = block {
            for ch in t.chars() {
                if ch == '\n' || ch == '\r' {
                    if result.len() >= max_len {
                        result.push('…');
                        return result;
                    }
                    if !result.ends_with(' ') {
                        result.push(' ');
                    }
                    continue;
                }
                if result.len() >= max_len {
                    result.push('…');
                    return result;
                }
                result.push(ch);
            }
            if result.len() < max_len && !result.ends_with(' ') {
                result.push(' ');
            }
        }
    }
    let trimmed = result.trim_end().to_string();
    if trimmed.len() > max_len {
        let mut truncated: String = trimmed.chars().take(max_len).collect();
        truncated.push('…');
        truncated
    } else {
        trimmed
    }
}

/// Truncate a string to max_len chars, appending ellipsis if needed.
/// Replaces newlines with spaces.
fn truncate_str(s: &str, max_len: usize) -> String {
    let sanitized: String = s
        .chars()
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .collect();
    if sanitized.len() <= max_len {
        sanitized
    } else {
        let mut result: String = sanitized.chars().take(max_len).collect();
        result.push('…');
        result
    }
}

/// Build a map of entry_id → label from extension entries.
fn build_label_map(entries: &[SessionEntry]) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for entry in entries {
        if let AgentMessage::Extension(ext) = &entry.message
            && ext.kind == KIND_LABEL
            && let Some(target_id) = ext.data["targetId"].as_str()
        {
            // Only set if there's a non-empty label
            if let Some(label) = ext.data["label"].as_str() {
                if !label.is_empty() {
                    map.insert(target_id.to_string(), label.to_string());
                } else {
                    // Empty label = clear the label
                    map.remove(target_id);
                }
            }
        }
    }
    map
}
