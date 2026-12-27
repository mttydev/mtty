//! Multi-Agent unified command model, Needs-You priority queue, and
//! bidirectional deep-links between mtty and miao Desktop (mtty P1 track).

use std::collections::BTreeMap;

/// Supported coding agents managed in mtty's unified fleet view.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AgentKind {
    Miao,
    ClaudeCode,
    Codex,
    Antigravity,
    CustomAcp,
}

impl AgentKind {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "miao" => Self::Miao,
            "claude" | "claude-code" | "claude_code" => Self::ClaudeCode,
            "codex" => Self::Codex,
            "agy" | "antigravity" | "gemini" => Self::Antigravity,
            _ => Self::CustomAcp,
        }
    }

    pub fn id(&self) -> &'static str {
        match self {
            Self::Miao => "miao",
            Self::ClaudeCode => "claude-code",
            Self::Codex => "codex",
            Self::Antigravity => "agy",
            Self::CustomAcp => "acp",
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Miao => "miao",
            Self::ClaudeCode => "Claude Code",
            Self::Codex => "Codex",
            Self::Antigravity => "Antigravity",
            Self::CustomAcp => "ACP Agent",
        }
    }
}

/// Normalized runtime state across heterogeneous agents.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentState {
    NeedsYou,
    Error,
    Working,
    Idle,
    Completed,
}

impl AgentState {
    fn priority(&self) -> u8 {
        match self {
            Self::NeedsYou => 0,
            Self::Error => 1,
            Self::Working => 2,
            Self::Idle => 3,
            Self::Completed => 4,
        }
    }
}

/// One active or recent agent session in the unified fleet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FleetSession {
    pub session_id: String,
    pub agent: AgentKind,
    pub state: AgentState,
    pub workspace: String,
    pub worktree: Option<String>,
    pub pr_number: Option<u64>,
    pub summary: String,
    pub updated_at_ms: u64,
}

/// Unified multi-agent coordinator holding sessions across miao/Claude/Codex/agy.
#[derive(Clone, Debug, Default)]
pub struct AgentFleet {
    sessions: BTreeMap<String, FleetSession>,
}

impl AgentFleet {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn upsert(&mut self, session: FleetSession) {
        self.sessions.insert(session.session_id.clone(), session);
    }

    pub fn remove(&mut self, session_id: &str) -> Option<FleetSession> {
        self.sessions.remove(session_id)
    }

    /// Return the prioritized Needs-You queue (NeedsYou & Error first, newest
    /// updates first within each priority tier).
    pub fn needs_you_queue(&self) -> Vec<&FleetSession> {
        let mut items: Vec<&FleetSession> = self
            .sessions
            .values()
            .filter(|s| matches!(s.state, AgentState::NeedsYou | AgentState::Error))
            .collect();
        items.sort_by(|a, b| {
            a.state
                .priority()
                .cmp(&b.state.priority())
                .then_with(|| b.updated_at_ms.cmp(&a.updated_at_ms))
        });
        items
    }

    /// Return all sessions ordered by urgency then recency.
    pub fn ordered_sessions(&self) -> Vec<&FleetSession> {
        let mut items: Vec<&FleetSession> = self.sessions.values().collect();
        items.sort_by(|a, b| {
            a.state
                .priority()
                .cmp(&b.state.priority())
                .then_with(|| b.updated_at_ms.cmp(&a.updated_at_ms))
        });
        items
    }
}

/// Bidirectional deep-link contract shared between mtty and miao Desktop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeepLink {
    /// Focus a session or PR inside miao Desktop (`miao://session/<id>?...`).
    FocusMiaoSession {
        session_id: String,
        workspace: Option<String>,
        pr_number: Option<u64>,
    },
    /// Open a workspace/worktree or agent session inside mtty (`mtty://open?...`).
    OpenInMtty {
        cwd: String,
        session_id: Option<String>,
        agent: Option<AgentKind>,
    },
}

impl DeepLink {
    pub fn to_uri(&self) -> String {
        match self {
            Self::FocusMiaoSession {
                session_id,
                workspace,
                pr_number,
            } => {
                let mut params = Vec::new();
                if let Some(ws) = workspace.as_deref().filter(|s| !s.is_empty()) {
                    params.push(format!("workspace={}", encode_query(ws)));
                }
                if let Some(pr) = pr_number {
                    params.push(format!("pr={pr}"));
                }
                if params.is_empty() {
                    format!("miao://session/{}", encode_query(session_id))
                } else {
                    format!(
                        "miao://session/{}?{}",
                        encode_query(session_id),
                        params.join("&")
                    )
                }
            }
            Self::OpenInMtty {
                cwd,
                session_id,
                agent,
            } => {
                let mut params = vec![format!("cwd={}", encode_query(cwd))];
                if let Some(sid) = session_id.as_deref().filter(|s| !s.is_empty()) {
                    params.push(format!("session={}", encode_query(sid)));
                }
                if let Some(kind) = agent {
                    params.push(format!("agent={}", kind.id()));
                }
                format!("mtty://open?{}", params.join("&"))
            }
        }
    }

    pub fn parse_uri(uri: &str) -> Result<Self, String> {
        let trimmed = uri.trim();
        if let Some(rest) = trimmed.strip_prefix("miao://session/") {
            let (id_raw, query) = split_query(rest);
            let session_id = decode_query(id_raw)?;
            if session_id.is_empty() || session_id.contains('/') || session_id.contains("..") {
                return Err("invalid miao session id in deep link".into());
            }
            let params = parse_query(query)?;
            let workspace = params.get("workspace").cloned().filter(|s| !s.is_empty());
            let pr_number = params
                .get("pr")
                .map(|v| v.parse::<u64>().map_err(|_| "invalid pr number".to_owned()))
                .transpose()?;
            return Ok(Self::FocusMiaoSession {
                session_id,
                workspace,
                pr_number,
            });
        }
        if let Some(rest) = trimmed.strip_prefix("mtty://open") {
            let (_, query) = split_query(rest);
            let params = parse_query(query)?;
            let cwd = params
                .get("cwd")
                .cloned()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "mtty://open requires cwd parameter".to_owned())?;
            let session_id = params.get("session").cloned().filter(|s| !s.is_empty());
            let agent = params.get("agent").map(|raw| AgentKind::parse(raw));
            return Ok(Self::OpenInMtty {
                cwd,
                session_id,
                agent,
            });
        }
        Err(format!("unsupported deep-link scheme: {trimmed}"))
    }
}

fn split_query(rest: &str) -> (&str, &str) {
    match rest.split_once('?') {
        Some((path, query)) => (path, query),
        None => (rest, ""),
    }
}

fn parse_query(query: &str) -> Result<BTreeMap<String, String>, String> {
    let mut out = BTreeMap::new();
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        out.insert(decode_query(k)?, decode_query(v)?);
    }
    Ok(out)
}

fn encode_query(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn decode_query(input: &str) -> Result<String, String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3])
                .map_err(|_| "invalid percent encoding".to_owned())?;
            let val =
                u8::from_str_radix(hex, 16).map_err(|_| "invalid percent hex escape".to_owned())?;
            out.push(val);
            i += 3;
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| "deep-link value is not valid UTF-8".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fleet_prioritizes_needs_you_and_errors_across_all_agents() {
        let mut fleet = AgentFleet::new();
        fleet.upsert(FleetSession {
            session_id: "s-work".into(),
            agent: AgentKind::Codex,
            state: AgentState::Working,
            workspace: "/repo".into(),
            worktree: Some("wt-1".into()),
            pr_number: None,
            summary: "Running tests".into(),
            updated_at_ms: 100,
        });
        fleet.upsert(FleetSession {
            session_id: "s-need".into(),
            agent: AgentKind::ClaudeCode,
            state: AgentState::NeedsYou,
            workspace: "/repo".into(),
            worktree: Some("wt-2".into()),
            pr_number: Some(42),
            summary: "Approval needed".into(),
            updated_at_ms: 90,
        });
        fleet.upsert(FleetSession {
            session_id: "s-err".into(),
            agent: AgentKind::Miao,
            state: AgentState::Error,
            workspace: "/repo".into(),
            worktree: None,
            pr_number: None,
            summary: "CI failed".into(),
            updated_at_ms: 120,
        });

        let queue = fleet.needs_you_queue();
        assert_eq!(queue.len(), 2);
        assert_eq!(queue[0].session_id, "s-need");
        assert_eq!(queue[1].session_id, "s-err");
    }

    #[test]
    fn bidirectional_deep_links_round_trip_and_reject_unsafe_schemes() {
        let to_miao = DeepLink::FocusMiaoSession {
            session_id: "ses_abc123".into(),
            workspace: Some("/workspace/my repo".into()),
            pr_number: Some(3848),
        };
        let uri = to_miao.to_uri();
        assert_eq!(DeepLink::parse_uri(&uri).unwrap(), to_miao);

        let to_mtty = DeepLink::OpenInMtty {
            cwd: "/workspace/repo/.miao-worktrees/feat-1".into(),
            session_id: Some("ses_abc123".into()),
            agent: Some(AgentKind::Antigravity),
        };
        let uri2 = to_mtty.to_uri();
        assert_eq!(DeepLink::parse_uri(&uri2).unwrap(), to_mtty);

        assert!(DeepLink::parse_uri("javascript:alert(1)").is_err());
        assert!(DeepLink::parse_uri("miao://session/../escape").is_err());
    }
}
