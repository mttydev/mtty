//! Agent integration: detect agents, install state hooks, launch them
//! (ADR 0016).
//!
//! Hooks are shell scripts under `~/.config/mtty/hooks/<agent>.sh` that call
//! `mtty-cli state <agent> --state <s>`; installing writes the script and
//! returns the snippet the user wires into the agent's own hook config. We
//! never edit an agent's config for it.

use std::path::{Path, PathBuf};
#[cfg(all(test, unix))]
use std::process::Command;

/// A supported agent.
pub struct Agent {
    pub name: &'static str,
    pub bin: &'static str,
    pub launch: &'static str,
    /// Resume command template with a `{session}` placeholder (ADR 0042).
    /// Empty means the agent cannot be resumed from mtty.
    pub resume: &'static str,
    /// Where the hook is registered, for the snippet text.
    pub hook_via: &'static str,
    /// The agent reports its own state from inside mtty; no hook wiring is
    /// required of the user.
    pub auto: bool,
}

pub const AGENTS: &[Agent] = &[
    Agent {
        name: "claude",
        bin: "claude",
        launch: "claude",
        resume: "claude --resume {session}",
        hook_via: "Claude Code hooks (Stop / Notification / PreToolUse)",
        auto: false,
    },
    Agent {
        name: "codex",
        bin: "codex",
        launch: "codex",
        resume: "codex resume {session}",
        hook_via: "codex hook config",
        auto: false,
    },
    Agent {
        name: "opencode",
        bin: "opencode",
        launch: "opencode",
        resume: "opencode --session {session}",
        hook_via: "the opencode plugin `event` hook",
        auto: false,
    },
    Agent {
        name: "miao",
        bin: "miao",
        launch: "miao",
        resume: "miao --session {session}",
        hook_via: "the built-in miao integration",
        auto: true,
    },
    Agent {
        name: "agy",
        bin: "agy",
        launch: "agy",
        resume: "agy --conversation {session}",
        hook_via: "the Antigravity CLI `title` command in ~/.gemini/antigravity-cli/settings.json",
        auto: false,
    },
];

/// Whether `bin` is available. Finder-launched apps may not inherit the
/// shell's PATH addition for miao's official installation directory.
pub fn detected(bin: &str) -> bool {
    executable(bin).is_some()
}

/// Path to `bin`, honoring default user-local install directories when a
/// Finder-launched app does not inherit the shell's PATH additions.
pub fn executable(bin: &str) -> Option<PathBuf> {
    if let Some(path) = mtty_platform::find_executable(bin) {
        return Some(path);
    }
    let rel = match bin {
        "miao" => ".miao/bin/miao",
        "agy" => ".local/bin/agy",
        _ => return None,
    };
    mtty_config::home_dir().and_then(|home| mtty_platform::find_executable(home.join(rel)))
}

/// `~/.config/mtty/hooks`.
pub fn hooks_dir() -> Option<PathBuf> {
    Some(mtty_config::config_dir()?.join("hooks"))
}

pub fn script_path(agent: &str) -> Option<PathBuf> {
    Some(hooks_dir()?.join(format!("{agent}.sh")))
}

/// The hook script body for an agent.
pub fn hook_script(agent: &str) -> String {
    if agent == "agy" {
        return agy_hook_script();
    }
    format!(
        "#!/bin/sh\n\
         # mtty agent hook for {agent} (generated).\n\
         # Usage: hook.sh <processing|idle|awaiting|error> [session-id | --stdin]\n\
         # --stdin reads the session id from the JSON event on stdin.\n\
         set -eu\n\
         state=\"${{1:-}}\"\n\
         [ -n \"$state\" ] || {{ echo \"usage: $0 <state> [session-id]\" >&2; exit 2; }}\n\
         session=\"${{2:-}}\"\n\
         pane=\"${{MTTY_PANE_ID:-${{MIAOTTY_PANE_ID:-}}}}\"\n\
         # Hooks are global; only report for agents running inside an mtty pane.\n\
         [ -n \"$pane\" ] || exit 0\n\
         cwd=\"${{PWD:-}}\"\n\
         # Claude Code and codex pass the event as JSON on stdin.\n\
         if [ \"$session\" = --stdin ]; then\n\
         \x20 session=$(sed -n 's/.*\"session_id\"[[:space:]]*:[[:space:]]*\"\\([^\"]*\\)\".*/\\1/p' | head -n 1)\n\
         fi\n\
         exe=\"${{MTTY_CLI:-${{MIAOTTY_CLI:-mtty-cli}}}}\"\n\
         command -v \"$exe\" >/dev/null 2>&1 || exit 0\n\
         set -- state {agent} --state \"$state\"\n\
         [ -n \"$session\" ] && set -- \"$@\" --session \"$session\"\n\
         [ -n \"$pane\" ] && set -- \"$@\" --pane \"$pane\"\n\
         [ -n \"$cwd\" ] && set -- \"$@\" --cwd \"$cwd\"\n\
         \"$exe\" \"$@\" >/dev/null 2>&1 || true\n"
    )
}

/// The title/state bridge script for Antigravity CLI (`agy`).
///
/// `agy` runs its configured `title` command whenever agent state changes,
/// piping the live session state as JSON on stdin and setting the terminal
/// title from stdout. This script echoes the conversation title and forwards
/// the mapped state to `mtty-cli state agy` when running inside an mtty pane.
fn agy_hook_script() -> String {
    "#!/bin/sh\n\
     # mtty agent hook for agy (generated).\n\
     # Reads Antigravity CLI title/status JSON from stdin, prints the tab title\n\
     # to stdout, and reports live agent state to mtty when inside an mtty pane.\n\
     set -eu\n\
     payload=$(cat)\n\
     state=idle\n\
     session=\n\
     cwd=\n\
     title=\n\
     if command -v jq >/dev/null 2>&1; then\n\
     \x20 parsed=$(printf '%s' \"$payload\" | jq -r '\n\
     \x20   def clean: (if . == null then \"\" else tostring end) | gsub(\"[\\r\\n]+\"; \" \");\n\
     \x20   (\n\
     \x20     if .tool_confirmation_pending == true\n\
     \x20        or .agent_state == \"reviewing\"\n\
     \x20        or .agent_state == \"authenticating\" then\n\
     \x20       \"awaiting\"\n\
     \x20     elif .agent_state == \"working\"\n\
     \x20          or .agent_state == \"tool_use\"\n\
     \x20          or .agent_state == \"initializing\" then\n\
     \x20       \"processing\"\n\
     \x20     elif .agent_state == \"error\" then\n\
     \x20       \"error\"\n\
     \x20     elif .agent_state == \"idle\"\n\
     \x20          and ((.task_count // 0) > 0\n\
     \x20               or ([.subagents[]? | select(.status == \"running\")] | length) > 0) then\n\
     \x20       \"waiting\"\n\
     \x20     else\n\
     \x20       \"idle\"\n\
     \x20     end\n\
     \x20   ) as $state\n\
     \x20   | $state,\n\
     \x20     (.conversation_id // .session_id // \"\" | clean),\n\
     \x20     (.cwd // .workspace.current_dir // \"\" | clean),\n\
     \x20     (.conversation_title // \"\" | clean)\n\
     \x20 ' 2>/dev/null || printf 'idle\\n\\n\\n\\n')\n\
     \x20 {\n\
     \x20   IFS= read -r state || true\n\
     \x20   IFS= read -r session || true\n\
     \x20   IFS= read -r cwd || true\n\
     \x20   IFS= read -r title || true\n\
     \x20 } <<EOF\n\
     $parsed\n\
     EOF\n\
     else\n\
     \x20 raw_state=$(printf '%s' \"$payload\" | sed -n 's/.*\"agent_state\"[[:space:]]*:[[:space:]]*\"\\([^\"]*\\)\".*/\\1/p' | head -n 1)\n\
     \x20 confirm=$(printf '%s' \"$payload\" | sed -n 's/.*\"tool_confirmation_pending\"[[:space:]]*:[[:space:]]*true.*/true/p' | head -n 1)\n\
     \x20 session=$(printf '%s' \"$payload\" | sed -n 's/.*\"conversation_id\"[[:space:]]*:[[:space:]]*\"\\([^\"]*\\)\".*/\\1/p' | head -n 1)\n\
     \x20 [ -n \"$session\" ] || session=$(printf '%s' \"$payload\" | sed -n 's/.*\"session_id\"[[:space:]]*:[[:space:]]*\"\\([^\"]*\\)\".*/\\1/p' | head -n 1)\n\
     \x20 cwd=$(printf '%s' \"$payload\" | sed -n 's/.*\"cwd\"[[:space:]]*:[[:space:]]*\"\\([^\"]*\\)\".*/\\1/p' | head -n 1)\n\
     \x20 title=$(printf '%s' \"$payload\" | sed -n 's/.*\"conversation_title\"[[:space:]]*:[[:space:]]*\"\\([^\"]*\\)\".*/\\1/p' | head -n 1)\n\
     \x20 if [ \"$confirm\" = true ] || [ \"$raw_state\" = reviewing ] || [ \"$raw_state\" = authenticating ]; then\n\
     \x20   state=awaiting\n\
     \x20 elif [ \"$raw_state\" = working ] || [ \"$raw_state\" = tool_use ] || [ \"$raw_state\" = initializing ]; then\n\
     \x20   state=processing\n\
     \x20 elif [ \"$raw_state\" = error ]; then\n\
     \x20   state=error\n\
     \x20 else\n\
     \x20   state=idle\n\
     \x20 fi\n\
     fi\n\
     if [ -n \"$title\" ]; then\n\
     \x20 printf '%s\\n' \"$title\"\n\
     elif [ -n \"$cwd\" ]; then\n\
     \x20 printf 'agy · %s\\n' \"$(basename \"$cwd\")\"\n\
     else\n\
     \x20 printf 'agy\\n'\n\
     fi\n\
     pane=\"${MTTY_PANE_ID:-${MIAOTTY_PANE_ID:-}}\"\n\
     # Hooks are global; only report for agents running inside an mtty pane.\n\
     [ -n \"$pane\" ] || exit 0\n\
     exe=\"${MTTY_CLI:-${MIAOTTY_CLI:-mtty-cli}}\"\n\
     command -v \"$exe\" >/dev/null 2>&1 || exit 0\n\
     set -- state agy --state \"$state\" --pane \"$pane\"\n\
     [ -n \"$session\" ] && set -- \"$@\" --session \"$session\"\n\
     [ -n \"$cwd\" ] && set -- \"$@\" --cwd \"$cwd\"\n\
     # Detach stdio so agy's stdout reader sees EOF immediately.\n\
     \"$exe\" \"$@\" </dev/null >/dev/null 2>&1 &\n"
        .to_string()
}

/// Write the hook script (mode 0755) and return its path.
pub fn install(agent: &str) -> std::io::Result<PathBuf> {
    let path = script_path(agent)
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "no config dir"))?;
    let script = hook_script(agent);
    if !syntax_ok(&script) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "hook script failed its syntax check",
        ));
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&path, script)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(path)
}

/// The text to paste into the agent's hook configuration: where it goes and
/// a ready-to-merge configuration that calls the installed script.
pub fn snippet(agent: &Agent, path: &Path) -> String {
    if agent.auto {
        return format!(
            "{}: reports its state automatically when launched inside mtty; no hook wiring needed.",
            agent.name
        );
    }
    let script = crate::ssh::shell_quote(&path.display().to_string());
    match agent.name {
        "claude" => format!(
            "Merge into \"hooks\" in ~/.claude/settings.json:\n\n{}",
            hooks_json(
                &script,
                &[
                    ("SessionStart", "idle"),
                    ("UserPromptSubmit", "processing"),
                    ("Notification", "awaiting"),
                    ("Stop", "idle"),
                ]
            )
        ),
        "codex" => format!(
            "Merge into \"hooks\" in ~/.codex/hooks.json, and enable them in \
             ~/.codex/config.toml with `[features]` `hooks = true`. codex asks you \
             to trust the new hooks once.\n\n{}",
            hooks_json(
                &script,
                &[
                    ("SessionStart", "idle"),
                    ("UserPromptSubmit", "processing"),
                    ("PermissionRequest", "awaiting"),
                    ("Stop", "idle"),
                ]
            )
        ),
        "opencode" => format!(
            "Save as ~/.config/opencode/plugin/mtty.js:\n\n\
             export const MttyPlugin = async ({{ $ }}) => {{\n\
             \x20 const report = (state) => $`{} ${{state}}`.quiet().nothrow()\n\
             \x20 return {{\n\
             \x20   event: async ({{ event }}) => {{\n\
             \x20     const t = event.type\n\
             \x20     if (t === \"session.idle\") await report(\"idle\")\n\
             \x20     else if (t === \"session.error\") await report(\"error\")\n\
             \x20     else if (t.startsWith(\"permission.\")) await report(\"awaiting\")\n\
             \x20     else if (t === \"session.status\") await report(\"processing\")\n\
             \x20   }},\n\
             \x20 }}\n\
             }}\n",
            path.display()
        ),
        "agy" => format!(
            "Merge into ~/.gemini/antigravity-cli/settings.json (or enable in a running session with `/title enable`):\n\n{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "title": {
                    "type": "command",
                    "command": script,
                    "enabled": true,
                }
            }))
            .unwrap_or_default()
        ),
        _ => format!(
            "{}: register `{script} <processing|idle|awaiting|error> [session]` via {}.",
            agent.name, agent.hook_via
        ),
    }
}

/// A Claude Code / codex style `{"hooks": {Event: [...]}}` block that runs
/// `script <state> --stdin` for each event.
fn hooks_json(script: &str, events: &[(&str, &str)]) -> String {
    let mut hooks = serde_json::Map::new();
    for (event, state) in events {
        hooks.insert(
            (*event).to_string(),
            serde_json::json!([{ "hooks": [{
                "type": "command",
                "command": format!("{script} {state} --stdin"),
            }]}]),
        );
    }
    serde_json::to_string_pretty(&serde_json::json!({ "hooks": hooks })).unwrap_or_default()
}

/// Tools that can bind a system-wide hotkey to `mtty --quick`, for
/// platforms (Linux) where the app has no built-in global grab.
pub const HOTKEY_TOOLS: &[&str] = &[
    "skhd",
    "hammerspoon",
    "autohotkey",
    "gnome",
    "sway",
    "hyprland",
];

/// A ready-to-paste binding for the given tool.
pub fn hotkey_snippet(tool: &str) -> String {
    match tool {
        "skhd" => "# ~/.skhdrc\ncmd + shift - t : mtty --quick".to_string(),
        "hammerspoon" => {
            "hs.hotkey.bind({\"cmd\",\"shift\"}, \"T\", function()\n  hs.execute(\"mtty --quick\")\nend)"
                .to_string()
        }
        "autohotkey" => "; AutoHotkey v2\n#+t::Run \"mtty --quick\"".to_string(),
        "gnome" => "# GNOME: Settings → Keyboard → Custom Shortcuts\n\
                    # Name: Quick Terminal    Command: mtty --quick"
            .to_string(),
        // Wayland compositors: bind the app's own intent, no global grab needed.
        "sway" => "# ~/.config/sway/config\nbindsym $mod+Shift+t exec mtty --quick".to_string(),
        "hyprland" => {
            "# ~/.config/hypr/hyprland.conf\nbind = SUPER SHIFT, T, exec, mtty --quick"
                .to_string()
        }
        _ => String::new(),
    }
}

/// Launch an agent in the current directory (used by the Launch button).
pub fn launch_command(agent: &Agent) -> String {
    agent.launch.to_string()
}

/// The command that resumes `session` in `agent`, or `None` when the agent has
/// no resume template or the session id is not a safe token (ADR 0042).
pub fn resume_command(agent: &Agent, session: &str) -> Option<String> {
    if agent.resume.is_empty() || session.is_empty() {
        return None;
    }
    // The id is typed into a pane's shell line, so accept only a token.
    let safe = session
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    safe.then(|| agent.resume.replace("{session}", session))
}

/// Run `hook_script` through `sh -n` to check syntax (used in tests and by the
/// installer as a sanity check).
pub fn syntax_ok(script: &str) -> bool {
    let mut child = match mtty_platform::background_command("sh")
        .arg("-n")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return true,
    };
    if let Some(stdin) = child.stdin.as_mut() {
        use std::io::Write;
        let _ = stdin.write_all(script.as_bytes());
    }
    child.wait().map(|s| s.success()).unwrap_or(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_calls_cli_with_agent_and_state() {
        let s = hook_script("claude");
        assert!(s.starts_with("#!/bin/sh"));
        assert!(s.contains("state claude --state"));
        assert!(s.contains("MTTY_PANE_ID") && s.contains("MIAOTTY_PANE_ID"));
        assert!(
            s.contains("--cwd"),
            "the hook reports the session directory"
        );
        assert!(syntax_ok(&s), "hook script must pass `sh -n`");
    }

    #[test]
    fn resume_uses_the_agent_template_and_a_token_session() {
        let claude = AGENTS.iter().find(|a| a.name == "claude").unwrap();
        assert_eq!(
            resume_command(claude, "abc-123").as_deref(),
            Some("claude --resume abc-123")
        );
        // The id is typed into a shell line: anything but a token is refused.
        assert_eq!(resume_command(claude, "a; rm -rf /"), None);
        assert_eq!(resume_command(claude, ""), None);
    }

    #[test]
    fn claude_and_codex_snippets_are_mergeable_hook_configs() {
        for (name, file, awaiting) in [
            ("claude", "~/.claude/settings.json", "Notification"),
            ("codex", "~/.codex/hooks.json", "PermissionRequest"),
        ] {
            let agent = AGENTS.iter().find(|a| a.name == name).unwrap();
            let text = snippet(agent, Path::new("/tmp/hook dir/x.sh"));
            assert!(text.contains(file), "{text}");
            let json: serde_json::Value =
                serde_json::from_str(&text[text.find('{').unwrap()..]).unwrap();
            let command = |event: &str| {
                json["hooks"][event][0]["hooks"][0]["command"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string()
            };
            assert_eq!(
                command("UserPromptSubmit"),
                "'/tmp/hook dir/x.sh' processing --stdin"
            );
            assert_eq!(command(awaiting), "'/tmp/hook dir/x.sh' awaiting --stdin");
            assert_eq!(command("Stop"), "'/tmp/hook dir/x.sh' idle --stdin");
        }
    }

    #[cfg(unix)]
    #[test]
    fn hook_script_reports_session_and_pane_and_never_waits() {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("mtty-hook-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let hook = dir.join("codex.sh");
        std::fs::write(&hook, hook_script("codex")).unwrap();
        let cli = dir.join("fake-cli");
        let log = dir.join("calls");
        std::fs::write(
            &cli,
            format!("#!/bin/sh\necho \"$@\" >> '{}'\n", log.display()),
        )
        .unwrap();
        for p in [&hook, &cli] {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let run = |args: &[&str], pane: Option<&str>, stdin: &str| {
            let mut cmd = Command::new(&hook);
            cmd.args(args)
                .env("MTTY_CLI", &cli)
                .env_remove("MTTY_PANE_ID")
                .env_remove("MIAOTTY_PANE_ID")
                .stdin(std::process::Stdio::piped());
            if let Some(pane) = pane {
                cmd.env("MTTY_PANE_ID", pane);
            }
            // A script written a moment ago can be briefly "text file busy":
            // a test thread that forked meanwhile still holds its write fd.
            let mut tries = 0;
            let mut child = loop {
                match cmd.spawn() {
                    // ETXTBSY is 26 on Linux and macOS (ErrorKind::ExecutableFileBusy needs Rust 1.83).
                    Err(e) if e.raw_os_error() == Some(26) && tries < 50 => {
                        tries += 1;
                        std::thread::sleep(std::time::Duration::from_millis(20));
                    }
                    other => break other.unwrap(),
                }
            };
            // The hook never waits, so it may exit before reading its input.
            let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
            assert!(child.wait().unwrap().success());
        };
        run(
            &["awaiting", "--stdin"],
            Some("pane3"),
            r#"{"session_id": "abc-123", "x": 1}"#,
        );
        // Outside an mtty pane nothing is reported.
        run(&["idle", "--stdin"], None, r#"{"session_id": "zzz"}"#);
        // An explicit session never reads stdin (which stays open here).
        let mut child = Command::new(&hook)
            .args(["processing", "s9"])
            .env("MTTY_CLI", &cli)
            .env("MTTY_PANE_ID", "pane3")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let _keep_stdin_open = child.stdin.take();
        assert!(child.wait().unwrap().success());
        let calls = std::fs::read_to_string(&log).unwrap();
        let lines: Vec<&str> = calls.lines().collect();
        assert_eq!(lines.len(), 2, "{calls}");
        assert!(
            lines[0]
                .starts_with("state codex --state awaiting --session abc-123 --pane pane3 --cwd "),
            "{}",
            lines[0]
        );
        assert!(
            lines[1].starts_with("state codex --state processing --session s9 --pane pane3 --cwd "),
            "{}",
            lines[1]
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn hotkey_snippets_mention_quick() {
        for tool in HOTKEY_TOOLS {
            let snippet = hotkey_snippet(tool);
            assert!(snippet.contains("mtty --quick"), "{tool} snippet");
        }
        assert!(hotkey_snippet("nope").is_empty());
    }

    #[test]
    fn agents_are_unique() {
        let mut names: Vec<&str> = AGENTS.iter().map(|a| a.name).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), AGENTS.len());
        assert_eq!(launch_command(&AGENTS[1]), "codex");
    }

    #[test]
    fn miao_integrates_itself() {
        let miao = AGENTS.iter().find(|a| a.name == "miao").unwrap();
        assert!(miao.auto);
        let text = snippet(miao, Path::new("/tmp/miao.sh"));
        assert!(text.contains("no hook wiring needed"));
    }

    #[test]
    fn miao_resumes_with_its_supported_session_option() {
        let miao = AGENTS.iter().find(|a| a.name == "miao").unwrap();
        assert_eq!(
            resume_command(miao, "ses_abc123").as_deref(),
            Some("miao --session ses_abc123")
        );
        assert_eq!(resume_command(miao, "ses_abc123; exit"), None);
    }

    #[test]
    fn other_agents_need_wiring() {
        assert!(AGENTS.iter().filter(|a| !a.auto).count() >= 4);
    }

    #[test]
    fn agy_snippet_and_resume_are_valid() {
        let agy = AGENTS.iter().find(|a| a.name == "agy").unwrap();
        assert!(!agy.auto);
        assert_eq!(
            resume_command(agy, "11ebe854-a1e9-407a-9447-d796d675c496").as_deref(),
            Some("agy --conversation 11ebe854-a1e9-407a-9447-d796d675c496")
        );
        assert_eq!(resume_command(agy, "bad; id"), None);

        let text = snippet(agy, Path::new("/tmp/hook dir/agy.sh"));
        assert!(
            text.contains("~/.gemini/antigravity-cli/settings.json"),
            "{text}"
        );
        let json: serde_json::Value =
            serde_json::from_str(&text[text.find('{').unwrap()..]).unwrap();
        assert_eq!(json["title"]["type"], "command");
        assert_eq!(json["title"]["command"], "'/tmp/hook dir/agy.sh'");
        assert_eq!(json["title"]["enabled"], true);
        assert!(
            syntax_ok(&hook_script("agy")),
            "agy hook script must pass `sh -n`"
        );
    }

    #[cfg(unix)]
    #[test]
    fn agy_hook_script_maps_states_and_emits_title() {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("mtty-agy-hook-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let hook = dir.join("agy.sh");
        std::fs::write(&hook, hook_script("agy")).unwrap();
        let cli = dir.join("fake-cli");
        let log = dir.join("calls");
        std::fs::write(
            &cli,
            format!("#!/bin/sh\necho \"$@\" >> '{}'\n", log.display()),
        )
        .unwrap();
        for p in [&hook, &cli] {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let run = |pane: Option<&str>, stdin: &str| -> String {
            let mut cmd = Command::new(&hook);
            cmd.env("MTTY_CLI", &cli)
                .env_remove("MTTY_PANE_ID")
                .env_remove("MIAOTTY_PANE_ID")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped());
            if let Some(pane) = pane {
                cmd.env("MTTY_PANE_ID", pane);
            }
            let mut tries = 0;
            let mut child = loop {
                match cmd.spawn() {
                    Err(e) if e.raw_os_error() == Some(26) && tries < 50 => {
                        tries += 1;
                        std::thread::sleep(std::time::Duration::from_millis(20));
                    }
                    other => break other.unwrap(),
                }
            };
            child
                .stdin
                .take()
                .unwrap()
                .write_all(stdin.as_bytes())
                .unwrap();
            let output = child.wait_with_output().unwrap();
            assert!(output.status.success());
            String::from_utf8(output.stdout).unwrap().trim().to_string()
        };

        assert_eq!(
            run(
                Some("pane9"),
                r#"{"agent_state":"working","conversation_id":"conv-1","cwd":"/tmp/demo","conversation_title":"Fix status sync"}"#,
            ),
            "Fix status sync"
        );
        assert_eq!(
            run(
                Some("pane9"),
                r#"{"agent_state":"working","tool_confirmation_pending":true,"cwd":"/tmp/demo"}"#,
            ),
            "agy · demo"
        );
        // Outside an mtty pane, the title is still printed but nothing is reported.
        assert_eq!(run(None, r#"{"agent_state":"idle"}"#), "agy");

        let mut lines = Vec::new();
        for _ in 0..50 {
            if let Ok(calls) = std::fs::read_to_string(&log) {
                lines = calls.lines().map(str::to_string).collect();
                if lines.len() >= 2 {
                    break;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert_eq!(
            lines[0],
            "state agy --state processing --pane pane9 --session conv-1 --cwd /tmp/demo"
        );
        assert_eq!(
            lines[1],
            "state agy --state awaiting --pane pane9 --cwd /tmp/demo"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
