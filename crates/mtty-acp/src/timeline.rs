//! Structured ACP timeline reducer, approval/question cards, capability
//! parsing, and rich prompt context attachments (terminal selection, editor
//! selection, and file:line references).

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// Maximum UTF-8 bytes kept for a single attached selection or diff preview so
/// timeline state stays bounded and GPU rendering stays fast.
const MAX_ATTACHMENT_BYTES: usize = 64 * 1024;

/// Capabilities declared by the external ACP agent in its `initialize` reply.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentCapabilities {
    pub load_session: bool,
    pub list_sessions: bool,
    pub embedded_context: bool,
    pub image_prompt: bool,
    pub audio_prompt: bool,
    pub mcp_http: bool,
    pub mcp_sse: bool,
}

impl AgentCapabilities {
    /// Parse `agentCapabilities` from an ACP `initialize` response `result`.
    pub fn from_initialize(result: &Value) -> Self {
        let caps = result.get("agentCapabilities").unwrap_or(&Value::Null);
        let prompt = caps.get("promptCapabilities").unwrap_or(&Value::Null);
        let mcp = caps.get("mcpCapabilities").unwrap_or(&Value::Null);
        let session = caps.get("sessionCapabilities").unwrap_or(&Value::Null);
        Self {
            load_session: caps
                .get("loadSession")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            list_sessions: session.get("list").is_some()
                || caps
                    .get("listSessions")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            embedded_context: prompt
                .get("embeddedContext")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            image_prompt: prompt
                .get("image")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            audio_prompt: prompt
                .get("audio")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            mcp_http: mcp.get("http").and_then(Value::as_bool).unwrap_or(false),
            mcp_sse: mcp.get("sse").and_then(Value::as_bool).unwrap_or(false),
        }
    }
}

/// One resumable session summary returned by `session/list`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSummary {
    pub session_id: String,
    pub cwd: Option<String>,
    pub title: Option<String>,
    pub updated_at: Option<String>,
}

/// Parse a `session/list` response `result` into structured session entries.
pub fn parse_session_list(result: &Value) -> Vec<SessionSummary> {
    let Some(items) = result.get("sessions").and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let session_id = item
                .get("sessionId")
                .or_else(|| item.get("id"))
                .and_then(Value::as_str)?
                .to_owned();
            Some(SessionSummary {
                session_id,
                cwd: item.get("cwd").and_then(Value::as_str).map(str::to_owned),
                title: item
                    .get("title")
                    .or_else(|| item.get("summary"))
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                updated_at: item
                    .get("updatedAt")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            })
        })
        .collect()
}

/// Structured context attached to an ACP `session/prompt` from mtty's terminal,
/// editor, or file tree.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PromptContext {
    /// Selected text from a GPU terminal pane.
    TerminalSelection {
        text: String,
        cwd: Option<String>,
        lines: Option<(u32, u32)>,
    },
    /// Selected lines from the built-in editor.
    EditorSelection {
        path: String,
        start_line: u32,
        end_line: u32,
        text: String,
    },
    /// Lightweight file + line-range reference without full file body.
    FileLineReference {
        path: String,
        line: u32,
        end_line: Option<u32>,
    },
}

impl PromptContext {
    /// Encode this context attachment into an ACP `prompt` content block.
    /// When `embedded_context` is true, editor/terminal selections emit ACP
    /// `resource` blocks; otherwise they degrade cleanly to annotated `text`
    /// blocks so every ACP adapter understands them.
    pub fn to_content_block(&self, embedded_context: bool) -> Value {
        match self {
            Self::TerminalSelection { text, cwd, lines } => {
                let body = truncate_utf8(text, MAX_ATTACHMENT_BYTES);
                let mut header = String::from("[Terminal selection");
                if let Some(dir) = cwd.as_deref().filter(|s| !s.is_empty()) {
                    header.push_str(&format!(" cwd={dir}"));
                }
                if let Some((start, end)) = lines {
                    header.push_str(&format!(" lines={start}-{end}"));
                }
                header.push(']');
                if embedded_context {
                    json!({
                        "type": "resource",
                        "resource": {
                            "uri": "mtty://terminal/selection",
                            "mimeType": "text/plain",
                            "text": format!("{header}\n{body}"),
                        }
                    })
                } else {
                    json!({
                        "type": "text",
                        "text": format!("{header}\n```\n{body}\n```"),
                    })
                }
            }
            Self::EditorSelection {
                path,
                start_line,
                end_line,
                text,
            } => {
                let body = truncate_utf8(text, MAX_ATTACHMENT_BYTES);
                let uri = format!("file://{path}#L{start_line}-L{end_line}");
                if embedded_context {
                    json!({
                        "type": "resource",
                        "resource": {
                            "uri": uri,
                            "mimeType": "text/plain",
                            "text": body,
                        }
                    })
                } else {
                    json!({
                        "type": "text",
                        "text": format!("[Editor selection {path}:{start_line}-{end_line}]\n```\n{body}\n```"),
                    })
                }
            }
            Self::FileLineReference {
                path,
                line,
                end_line,
            } => {
                let range = match end_line {
                    Some(end) if *end >= *line => format!("{path}:{line}-{end}"),
                    _ => format!("{path}:{line}"),
                };
                if embedded_context {
                    json!({
                        "type": "resource_link",
                        "uri": format!("file://{path}#L{line}"),
                        "name": range,
                    })
                } else {
                    json!({
                        "type": "text",
                        "text": format!("[File reference {range}]"),
                    })
                }
            }
        }
    }
}

/// Build the ACP `prompt` array combining attached context blocks with the user
/// message text.
pub fn build_prompt_blocks(
    text: &str,
    contexts: &[PromptContext],
    embedded_context: bool,
) -> Vec<Value> {
    let mut blocks = Vec::with_capacity(contexts.len() + 1);
    for ctx in contexts {
        blocks.push(ctx.to_content_block(embedded_context));
    }
    blocks.push(json!({ "type": "text", "text": text }));
    blocks
}

/// Speaker role for a timeline message item.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MessageRole {
    User,
    Agent,
}

/// Status of a tool call or plan step.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ItemStatus {
    Pending,
    InProgress,
    Completed,
    Failed,
}

impl ItemStatus {
    fn from_str(raw: Option<&str>) -> Self {
        match raw.unwrap_or("pending") {
            "in_progress" | "running" => Self::InProgress,
            "completed" | "done" | "ok" => Self::Completed,
            "failed" | "error" | "cancelled" => Self::Failed,
            _ => Self::Pending,
        }
    }
}

/// One option offered by an ACP `session/request_permission` card.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalOption {
    pub option_id: String,
    pub name: String,
    pub kind: String,
}

/// Resolution state of an approval card.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ApprovalState {
    Pending,
    Approved { option_id: String },
    Rejected { option_id: Option<String> },
    Cancelled,
}

/// One structured plan entry reported via `sessionUpdate: "plan"`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanEntry {
    pub content: String,
    pub status: ItemStatus,
    pub priority: Option<String>,
}

/// Diagnostic severity reported on a file/line.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DiagnosticSeverity {
    Error,
    Warning,
    Info,
}

/// One structured card in an ACP session timeline.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TimelineItem {
    Message {
        role: MessageRole,
        text: String,
    },
    Thought {
        text: String,
    },
    ToolCall {
        id: String,
        title: String,
        kind: Option<String>,
        status: ItemStatus,
        locations: Vec<String>,
        terminal_id: Option<String>,
    },
    FileChange {
        tool_call_id: Option<String>,
        path: String,
        old_text: Option<String>,
        new_text: String,
    },
    Diagnostic {
        path: Option<String>,
        line: Option<u32>,
        severity: DiagnosticSeverity,
        message: String,
    },
    Plan {
        entries: Vec<PlanEntry>,
    },
    Approval {
        request_id: String,
        tool_call_id: Option<String>,
        title: String,
        kind: Option<String>,
        options: Vec<ApprovalOption>,
        state: ApprovalState,
    },
}

/// Ordered structured timeline for one ACP session.
#[derive(Clone, Debug, Default)]
pub struct Timeline {
    items: Vec<TimelineItem>,
}

impl Timeline {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn items(&self) -> &[TimelineItem] {
        &self.items
    }

    /// Append a user message sent by mtty.
    pub fn push_user_message(&mut self, text: impl Into<String>) {
        self.items.push(TimelineItem::Message {
            role: MessageRole::User,
            text: text.into(),
        });
    }

    /// Record a diagnostic item (from tool output or LSP bridge).
    pub fn push_diagnostic(
        &mut self,
        path: Option<String>,
        line: Option<u32>,
        severity: DiagnosticSeverity,
        message: impl Into<String>,
    ) {
        self.items.push(TimelineItem::Diagnostic {
            path,
            line,
            severity,
            message: message.into(),
        });
    }

    /// Reduce an incoming ACP `session/update` payload (`update` object).
    pub fn apply_update(&mut self, update: &Value) {
        let kind = update.get("sessionUpdate").and_then(Value::as_str);
        match kind {
            Some("agent_message_chunk") => {
                if let Some(chunk) = extract_text(update.get("content")) {
                    self.append_message_chunk(MessageRole::Agent, &chunk);
                }
            }
            Some("user_message_chunk") => {
                if let Some(chunk) = extract_text(update.get("content")) {
                    self.append_message_chunk(MessageRole::User, &chunk);
                }
            }
            Some("agent_thought_chunk") => {
                if let Some(chunk) = extract_text(update.get("content")) {
                    if let Some(TimelineItem::Thought { text }) = self.items.last_mut() {
                        text.push_str(&chunk);
                    } else {
                        self.items.push(TimelineItem::Thought { text: chunk });
                    }
                }
            }
            Some("tool_call") => {
                let id = update
                    .get("toolCallId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let title = update
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("tool")
                    .to_owned();
                let tool_kind = update
                    .get("kind")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let status = ItemStatus::from_str(update.get("status").and_then(Value::as_str));
                let locations = extract_locations(update.get("locations"));
                let terminal_id = extract_terminal_id(update.get("content"));

                if let Some(existing) = self.find_tool_call_mut(&id) {
                    if let TimelineItem::ToolCall {
                        title: t,
                        kind: k,
                        status: s,
                        locations: locs,
                        terminal_id: term,
                        ..
                    } = existing
                    {
                        *t = title;
                        if tool_kind.is_some() {
                            *k = tool_kind;
                        }
                        *s = status;
                        if !locations.is_empty() {
                            *locs = locations;
                        }
                        if terminal_id.is_some() {
                            *term = terminal_id;
                        }
                    }
                } else {
                    self.items.push(TimelineItem::ToolCall {
                        id: id.clone(),
                        title,
                        kind: tool_kind,
                        status,
                        locations,
                        terminal_id,
                    });
                }
                self.extract_file_changes(Some(&id), update.get("content"));
            }
            Some("tool_call_update") => {
                let id = update
                    .get("toolCallId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let title = update
                    .get("title")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let status = update
                    .get("status")
                    .and_then(Value::as_str)
                    .map(|s| ItemStatus::from_str(Some(s)));
                let locations = extract_locations(update.get("locations"));
                let terminal_id = extract_terminal_id(update.get("content"));

                if let Some(TimelineItem::ToolCall {
                    title: t,
                    status: s,
                    locations: locs,
                    terminal_id: term,
                    ..
                }) = self.find_tool_call_mut(&id)
                {
                    if let Some(new_title) = title {
                        *t = new_title;
                    }
                    if let Some(new_status) = status {
                        *s = new_status;
                    }
                    if !locations.is_empty() {
                        *locs = locations;
                    }
                    if terminal_id.is_some() {
                        *term = terminal_id;
                    }
                }
                self.extract_file_changes(Some(&id), update.get("content"));
            }
            Some("plan") => {
                let entries = update
                    .get("entries")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|e| {
                                Some(PlanEntry {
                                    content: e.get("content").and_then(Value::as_str)?.to_owned(),
                                    status: ItemStatus::from_str(
                                        e.get("status").and_then(Value::as_str),
                                    ),
                                    priority: e
                                        .get("priority")
                                        .and_then(Value::as_str)
                                        .map(str::to_owned),
                                })
                            })
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                if let Some(TimelineItem::Plan { entries: existing }) = self
                    .items
                    .iter_mut()
                    .rev()
                    .find(|item| matches!(item, TimelineItem::Plan { .. }))
                {
                    *existing = entries;
                } else {
                    self.items.push(TimelineItem::Plan { entries });
                }
            }
            _ => {}
        }
    }

    /// Record an incoming `session/request_permission` as a pending Approval card.
    pub fn push_approval_request(&mut self, request_id: impl Into<String>, params: &Value) {
        let tool = params.get("toolCall").unwrap_or(&Value::Null);
        let tool_call_id = tool
            .get("toolCallId")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let title = tool
            .get("title")
            .and_then(Value::as_str)
            .or_else(|| params.get("title").and_then(Value::as_str))
            .unwrap_or("Permission requested")
            .to_owned();
        let kind = tool.get("kind").and_then(Value::as_str).map(str::to_owned);
        let options = params
            .get("options")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|o| {
                        Some(ApprovalOption {
                            option_id: o.get("optionId").and_then(Value::as_str)?.to_owned(),
                            name: o
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("Option")
                                .to_owned(),
                            kind: o
                                .get("kind")
                                .and_then(Value::as_str)
                                .unwrap_or("allow_once")
                                .to_owned(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        self.items.push(TimelineItem::Approval {
            request_id: request_id.into(),
            tool_call_id,
            title,
            kind,
            options,
            state: ApprovalState::Pending,
        });
    }

    /// Mark an approval card resolved after the operator answers it.
    pub fn resolve_approval(&mut self, request_id: &str, state: ApprovalState) -> bool {
        for item in self.items.iter_mut().rev() {
            if let TimelineItem::Approval {
                request_id: id,
                state: current,
                ..
            } = item
            {
                if id == request_id {
                    *current = state;
                    return true;
                }
            }
        }
        false
    }

    /// Number of approval cards still awaiting an operator decision.
    pub fn pending_approvals(&self) -> usize {
        self.items
            .iter()
            .filter(|item| {
                matches!(
                    item,
                    TimelineItem::Approval {
                        state: ApprovalState::Pending,
                        ..
                    }
                )
            })
            .count()
    }

    fn append_message_chunk(&mut self, role: MessageRole, chunk: &str) {
        if let Some(TimelineItem::Message {
            role: last_role,
            text,
        }) = self.items.last_mut()
        {
            if *last_role == role {
                text.push_str(chunk);
                return;
            }
        }
        self.items.push(TimelineItem::Message {
            role,
            text: chunk.to_owned(),
        });
    }

    fn find_tool_call_mut(&mut self, id: &str) -> Option<&mut TimelineItem> {
        if id.is_empty() {
            return None;
        }
        self.items.iter_mut().rev().find(
            |item| matches!(item, TimelineItem::ToolCall { id: existing, .. } if existing == id),
        )
    }

    fn extract_file_changes(&mut self, tool_call_id: Option<&str>, content: Option<&Value>) {
        let Some(items) = content.and_then(Value::as_array) else {
            return;
        };
        for entry in items {
            if entry.get("type").and_then(Value::as_str) != Some("diff") {
                continue;
            }
            let Some(path) = entry.get("path").and_then(Value::as_str) else {
                continue;
            };
            let new_text = entry
                .get("newText")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let old_text = entry
                .get("oldText")
                .and_then(Value::as_str)
                .map(|s| truncate_utf8(s, MAX_ATTACHMENT_BYTES));
            self.items.push(TimelineItem::FileChange {
                tool_call_id: tool_call_id.filter(|s| !s.is_empty()).map(str::to_owned),
                path: path.to_owned(),
                old_text,
                new_text: truncate_utf8(new_text, MAX_ATTACHMENT_BYTES),
            });
        }
    }
}

fn extract_text(content: Option<&Value>) -> Option<String> {
    let value = content?;
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Object(map) => map.get("text").and_then(Value::as_str).map(str::to_owned),
        Value::Array(items) => {
            let mut out = String::new();
            for item in items {
                if let Some(t) = extract_text(Some(item)) {
                    out.push_str(&t);
                }
            }
            (!out.is_empty()).then_some(out)
        }
        _ => None,
    }
}

fn extract_locations(locations: Option<&Value>) -> Vec<String> {
    let Some(arr) = locations.and_then(Value::as_array) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|loc| {
            let path = loc.get("path").and_then(Value::as_str)?;
            match loc.get("line").and_then(Value::as_u64) {
                Some(line) => Some(format!("{path}:{line}")),
                None => Some(path.to_owned()),
            }
        })
        .collect()
}

fn extract_terminal_id(content: Option<&Value>) -> Option<String> {
    content.and_then(Value::as_array)?.iter().find_map(|entry| {
        (entry.get("type").and_then(Value::as_str) == Some("terminal"))
            .then(|| entry.get("terminalId").and_then(Value::as_str))
            .flatten()
            .map(str::to_owned)
    })
}

fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut end = max_bytes;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…(truncated)", &text[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_agent_capabilities_and_session_list() {
        let init = json!({
            "protocolVersion": 1,
            "agentCapabilities": {
                "loadSession": true,
                "sessionCapabilities": { "list": {} },
                "promptCapabilities": { "embeddedContext": true, "image": true },
                "mcpCapabilities": { "http": true }
            }
        });
        let caps = AgentCapabilities::from_initialize(&init);
        assert!(caps.load_session);
        assert!(caps.list_sessions);
        assert!(caps.embedded_context);
        assert!(caps.image_prompt);
        assert!(!caps.audio_prompt);
        assert!(caps.mcp_http);

        let list = json!({
            "sessions": [
                { "sessionId": "s1", "cwd": "/repo", "title": "Fix bug", "updatedAt": "2026-12-27T10:00:00Z" }
            ]
        });
        let sessions = parse_session_list(&list);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].session_id, "s1");
        assert_eq!(sessions[0].title.as_deref(), Some("Fix bug"));
    }

    #[test]
    fn timeline_reduces_chunks_tools_diffs_plans_and_approvals() {
        let mut tl = Timeline::new();
        tl.push_user_message("Refactor parser");
        tl.apply_update(&json!({
            "sessionUpdate": "agent_thought_chunk",
            "content": { "type": "text", "text": "Checking files..." }
        }));
        tl.apply_update(&json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": "I will " }
        }));
        tl.apply_update(&json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": "edit main.rs." }
        }));
        tl.apply_update(&json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "tc1",
            "title": "Edit src/main.rs",
            "kind": "edit",
            "status": "in_progress",
            "locations": [{ "path": "src/main.rs", "line": 42 }],
            "content": [
                { "type": "diff", "path": "src/main.rs", "oldText": "old()", "newText": "new()" }
            ]
        }));
        tl.push_approval_request(
            "req-1",
            &json!({
                "toolCall": { "toolCallId": "tc1", "title": "Edit src/main.rs", "kind": "edit" },
                "options": [
                    { "optionId": "allow_once", "name": "Allow once", "kind": "allow_once" },
                    { "optionId": "reject_once", "name": "Reject", "kind": "reject_once" }
                ]
            }),
        );
        assert_eq!(tl.pending_approvals(), 1);
        assert!(tl.resolve_approval(
            "req-1",
            ApprovalState::Approved {
                option_id: "allow_once".into()
            }
        ));
        assert_eq!(tl.pending_approvals(), 0);

        tl.apply_update(&json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "tc1",
            "status": "completed"
        }));
        tl.apply_update(&json!({
            "sessionUpdate": "plan",
            "entries": [{ "content": "Run cargo test", "status": "completed", "priority": "high" }]
        }));
        tl.push_diagnostic(
            Some("src/main.rs".into()),
            Some(42),
            DiagnosticSeverity::Warning,
            "unused variable",
        );

        assert!(tl.items().iter().any(|item| matches!(
            item,
            TimelineItem::Message { role: MessageRole::Agent, text } if text == "I will edit main.rs."
        )));
        assert!(tl.items().iter().any(|item| matches!(
            item,
            TimelineItem::ToolCall { id, status: ItemStatus::Completed, locations, .. }
                if id == "tc1" && locations == &vec!["src/main.rs:42".to_string()]
        )));
        assert!(tl.items().iter().any(|item| matches!(
            item,
            TimelineItem::FileChange { path, new_text, .. } if path == "src/main.rs" && new_text == "new()"
        )));
        assert!(tl.items().iter().any(|item| matches!(
            item,
            TimelineItem::Plan { entries } if entries.len() == 1
        )));
        assert!(tl.items().iter().any(|item| matches!(
            item,
            TimelineItem::Diagnostic {
                line: Some(42),
                severity: DiagnosticSeverity::Warning,
                ..
            }
        )));
    }

    #[test]
    fn prompt_context_blocks_support_embedded_and_fallback_modes() {
        let contexts = vec![
            PromptContext::TerminalSelection {
                text: "error[E0308]: mismatched types".into(),
                cwd: Some("/repo".into()),
                lines: Some((10, 14)),
            },
            PromptContext::EditorSelection {
                path: "src/lib.rs".into(),
                start_line: 20,
                end_line: 30,
                text: "fn foo() {}".into(),
            },
            PromptContext::FileLineReference {
                path: "Cargo.toml".into(),
                line: 5,
                end_line: Some(8),
            },
        ];

        let embedded = build_prompt_blocks("Fix this", &contexts, true);
        assert_eq!(embedded.len(), 4);
        assert_eq!(embedded[0]["type"], "resource");
        assert_eq!(embedded[1]["resource"]["uri"], "file://src/lib.rs#L20-L30");
        assert_eq!(embedded[2]["type"], "resource_link");
        assert_eq!(embedded[3]["text"], "Fix this");

        let fallback = build_prompt_blocks("Fix this", &contexts, false);
        assert_eq!(fallback.len(), 4);
        assert_eq!(fallback[0]["type"], "text");
        assert!(fallback[1]["text"]
            .as_str()
            .unwrap()
            .contains("src/lib.rs:20-30"));
        assert!(fallback[2]["text"]
            .as_str()
            .unwrap()
            .contains("Cargo.toml:5-8"));
    }
}
