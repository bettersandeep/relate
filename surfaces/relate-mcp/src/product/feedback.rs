//! `submit_feedback` product MCP tool backed by `relate-feedback`.

use std::path::PathBuf;
use std::sync::Mutex;

use chrono::Utc;
use relate_feedback::authorization::FeedbackConsent;
use relate_feedback::report::{arch_word, os_word, Context, Input, Invoker, Surface};
use relate_feedback::sender::FeedbackSender;
use relate_feedback::submit::{self, Request};
use relate_model::mcp_tools::DEFAULT_FEEDBACK_CATEGORY;
use relate_wire::mcp::{self, ProductTool};
use serde_json::{Map, Value as Json};

use super::ToolReply;
use crate::errors::McpErrorCode;
use crate::server::McpServer;
use crate::tools::{optional_string_arg, required_string_arg, ToolError};

pub(super) const ONTOLOGY_TOOL_COMMAND_ID: &str = "ontology_tool";

const NO_CONFIG_DIR_ERROR: &str = "submit_feedback: cannot resolve a config directory \
     (set $XDG_CONFIG_HOME, $HOME, $APPDATA, or $USERPROFILE)";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LastFailure {
    pub(crate) tool: &'static str,
    pub(crate) error_code: McpErrorCode,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SessionContext {
    pub(crate) client_harness: Option<&'static str>,
    pub(crate) last_failure: Option<LastFailure>,
}

#[derive(Default)]
pub(crate) struct FeedbackSession {
    inner: Mutex<SessionContext>,
}

impl FeedbackSession {
    fn lock(&self) -> std::sync::MutexGuard<'_, SessionContext> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn snapshot(&self) -> SessionContext {
        *self.lock()
    }

    pub(crate) fn record_client_info(&self, name: Option<&str>) {
        self.lock().client_harness = name.and_then(classify_client_info);
    }

    pub(crate) fn record_failure(&self, tool: &'static str, error_code: McpErrorCode) {
        self.lock().last_failure = Some(LastFailure { tool, error_code });
    }
}

#[derive(Debug, PartialEq, Eq)]
struct FailureMetadata {
    tool: Option<String>,
    error_code: Option<String>,
}

const KNOWN_HARNESSES: &[(&str, &str)] = &[
    ("claude-code", "claude-code"),
    ("claudecode", "claude-code"),
    ("claude-desktop", "claude-desktop"),
    ("claudedesktop", "claude-desktop"),
    ("claude-ai", "claude-ai"),
    ("claude.ai", "claude-ai"),
    ("cursor", "cursor"),
    ("cursor-vscode", "cursor"),
    ("cursor-agent", "cursor"),
    ("opencode", "opencode"),
    ("codex", "codex"),
    ("codex-cli", "codex"),
    ("codex-mcp-client", "codex"),
    ("openai-codex", "codex"),
    ("windsurf", "windsurf"),
    ("codeium-windsurf", "windsurf"),
    ("cline", "cline"),
    ("roo-code", "roo-code"),
    ("roocode", "roo-code"),
    ("roo-cline", "roo-code"),
    ("zed", "zed"),
    ("vscode", "vscode"),
    ("vs-code", "vscode"),
    ("visual-studio-code", "vscode"),
    ("github-copilot", "github-copilot"),
    ("copilot-cli", "github-copilot"),
    ("continue", "continue"),
    ("continue-dev", "continue"),
    ("goose", "goose"),
    ("amp", "amp"),
    ("ampcode", "amp"),
    ("kiro", "kiro"),
    ("aider", "aider"),
    ("gemini-cli", "gemini-cli"),
    ("mcp-inspector", "mcp-inspector"),
    ("inspector", "mcp-inspector"),
    ("raycast", "raycast"),
    ("jetbrains", "jetbrains"),
    ("intellij", "jetbrains"),
    ("junie", "jetbrains"),
    ("curl", "curl"),
    ("httpie", "httpie"),
];

fn normalize_harness_token(raw: &str) -> Option<String> {
    let token = raw.trim().split('/').next()?.trim();
    if token.is_empty() || token.len() > 64 {
        return None;
    }
    let mut out = String::with_capacity(token.len());
    let mut prev_dash = false;
    for ch in token.chars() {
        if ch.is_ascii_alphanumeric() || ch == '.' {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if matches!(ch, '-' | '_' | ' ') {
            if !out.is_empty() && !prev_dash {
                out.push('-');
                prev_dash = true;
            }
        } else {
            return None;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    (!out.is_empty()).then_some(out)
}

fn lookup_harness(normalized: &str) -> Option<&'static str> {
    KNOWN_HARNESSES
        .iter()
        .find(|(alias, _)| *alias == normalized)
        .map(|(_, canonical)| *canonical)
}

fn classify_client_info(name: &str) -> Option<&'static str> {
    let normalized = normalize_harness_token(name)?;
    lookup_harness(&normalized)
}

fn classify_user_agent(header: &str) -> Option<&'static str> {
    let product = header.split_whitespace().next()?;
    let normalized = normalize_harness_token(product)?;
    lookup_harness(&normalized)
}

fn allowed_commands() -> Vec<String> {
    let mut commands: Vec<String> = mcp::product_tools()
        .filter(|(_, tool)| *tool != ProductTool::SubmitFeedback)
        .map(|(spec, _)| spec.name().to_string())
        .collect();
    commands.push(ONTOLOGY_TOOL_COMMAND_ID.to_string());
    commands
}

fn allowed_error_codes() -> Vec<String> {
    McpErrorCode::ALL
        .iter()
        .map(|code| code.as_str().to_string())
        .collect()
}

fn resolve_failure_metadata(
    explicit_tool: Option<&str>,
    explicit_error_code: Option<&str>,
    namespace_prefix: &str,
    last_failure: Option<LastFailure>,
) -> FailureMetadata {
    let tool = explicit_tool.map(|raw| {
        raw.strip_prefix(namespace_prefix)
            .unwrap_or(raw)
            .to_string()
    });
    let error_code = explicit_error_code.map(str::to_string);
    let Some(last) = last_failure else {
        return FailureMetadata { tool, error_code };
    };
    let last_code = last.error_code.as_str();
    let resolved_tool = tool.or_else(|| {
        error_code
            .as_deref()
            .is_none_or(|code| code == last_code)
            .then(|| last.tool.to_string())
    });
    let resolved_error_code = error_code.or_else(|| {
        resolved_tool
            .as_deref()
            .is_some_and(|t| t == last.tool)
            .then(|| last_code.to_string())
    });
    FailureMetadata {
        tool: resolved_tool,
        error_code: resolved_error_code,
    }
}

fn resolve_config_dir(server: &McpServer) -> Option<PathBuf> {
    server
        .feedback_config_dir()
        .map(PathBuf::from)
        .or_else(relate_codec_host::config_dir::config_dir)
}

/// Whether `server` currently has an active, unexpired feedback consent grant
/// (checked live per request so `relate feedback enable` / `disable` takes
/// effect immediately without restarting `relate serve`).
pub(super) fn feedback_enabled(server: &McpServer) -> bool {
    let Some(dir) = resolve_config_dir(server) else {
        return false;
    };
    FeedbackConsent::load(&dir)
        .authorization(Utc::now())
        .is_authorized()
}

pub(super) fn call_submit_feedback(
    server: &McpServer,
    arguments: &Map<String, Json>,
    user_agent: Option<&str>,
) -> Result<ToolReply, ToolError> {
    let expected = required_string_arg(arguments, mcp::ARG_EXPECTED)?;
    let observed = required_string_arg(arguments, mcp::ARG_OBSERVED)?;
    let category = optional_string_arg(arguments, mcp::ARG_CATEGORY)?;
    let explicit_tool = optional_string_arg(arguments, mcp::ARG_TOOL)?;
    let explicit_error_code = optional_string_arg(arguments, mcp::ARG_ERROR_CODE)?;
    let model = optional_string_arg(arguments, mcp::ARG_MODEL)?;
    let request_id = optional_string_arg(arguments, mcp::ARG_REQUEST_ID)?;

    let session = server.session_context();
    let metadata = resolve_failure_metadata(
        explicit_tool,
        explicit_error_code,
        server.namespace_prefix(),
        session.last_failure,
    );
    let agent_harness = session
        .client_harness
        .or_else(|| user_agent.and_then(classify_user_agent));

    let dir = resolve_config_dir(server).ok_or_else(|| ToolError::engine(NO_CONFIG_DIR_ERROR))?;

    let input = Input {
        category: category.unwrap_or(DEFAULT_FEEDBACK_CATEGORY).to_string(),
        expected: expected.to_string(),
        observed: observed.to_string(),
        command: metadata.tool,
        error_code: metadata.error_code,
        agent_model: model.map(str::to_string),
        request_id: request_id.map(str::to_string),
    };
    let context = Context {
        surface: Surface::Mcp,
        cli_version: env!("CARGO_PKG_VERSION").to_string(),
        os: os_word(std::env::consts::OS).map(str::to_string),
        os_arch: arch_word(std::env::consts::ARCH).map(str::to_string),
        invoker: Invoker::Agent,
        agent_harness: agent_harness.map(str::to_string),
        commands: allowed_commands(),
        error_codes: allowed_error_codes(),
    };
    let env_lookup = |key: &str| std::env::var(key).ok().filter(|v| !v.is_empty());
    let sender = FeedbackSender::from_env(&env_lookup);
    let doc = submit::submit(
        &Request {
            dir: &dir,
            input: &input,
            context: &context,
            now: Utc::now(),
        },
        &sender,
    );
    let text = serde_json::to_string(&doc.without_receipt_path()).map_err(ToolError::engine)?;
    Ok(if doc.outcome().is_success() {
        ToolReply::ok(text)
    } else {
        ToolReply::error(text)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use relate_feedback::report::Category;

    #[test]
    fn wire_categories_match_relate_feedback_categories() {
        let feedback_cats: Vec<&str> = Category::ALL.iter().map(|c| c.as_str()).collect();
        assert_eq!(relate_model::mcp_tools::FEEDBACK_CATEGORIES, feedback_cats);
        assert_eq!(
            relate_model::mcp_tools::DEFAULT_FEEDBACK_CATEGORY,
            Category::Friction.as_str()
        );
    }

    #[test]
    fn harness_classification_is_closed_set_and_normalized() {
        for (raw, expected) in [
            ("Claude Code", Some("claude-code")),
            ("claude-code", Some("claude-code")),
            ("Claude Desktop", Some("claude-desktop")),
            ("claude-ai", Some("claude-ai")),
            ("Cursor", Some("cursor")),
            ("OpenCode", Some("opencode")),
            ("codex-cli", Some("codex")),
            ("Visual Studio Code", Some("vscode")),
            ("MCP Inspector", Some("mcp-inspector")),
            ("acme-internal-agent", None),
            ("", None),
        ] {
            assert_eq!(classify_client_info(raw), expected, "clientInfo={raw:?}");
        }
        for (ua, expected) in [
            (
                "Claude-Desktop/0.9.1 (Macintosh; arm64)",
                Some("claude-desktop"),
            ),
            ("Cursor/0.49.0", Some("cursor")),
            ("curl/8.7.1", Some("curl")),
            ("OpenCode/1.0", Some("opencode")),
            ("Mozilla/5.0 (Macintosh; Intel Mac OS X)", None),
            ("acme-bot/2.0 (internal)", None),
        ] {
            assert_eq!(classify_user_agent(ua), expected, "User-Agent={ua:?}");
        }
    }

    #[test]
    fn allowed_commands_exclude_submit_feedback_and_include_ontology_tool() {
        let commands = allowed_commands();
        assert!(commands.contains(&mcp::READ_CYPHER.to_string()));
        assert!(commands.contains(&mcp::GET_INFO.to_string()));
        assert!(commands.contains(&ONTOLOGY_TOOL_COMMAND_ID.to_string()));
        assert!(!commands.contains(&mcp::SUBMIT_FEEDBACK.to_string()));
    }

    #[test]
    fn failure_metadata_pairing_prefers_explicit_and_avoids_mismatched_pairs() {
        let last = Some(LastFailure {
            tool: mcp::READ_CYPHER,
            error_code: McpErrorCode::ValidationError,
        });
        assert_eq!(
            resolve_failure_metadata(None, None, "", last),
            FailureMetadata {
                tool: Some("read_cypher".to_string()),
                error_code: Some("validation_error".to_string()),
            }
        );
        assert_eq!(
            resolve_failure_metadata(Some("db1-read_cypher"), None, "db1-", last),
            FailureMetadata {
                tool: Some("read_cypher".to_string()),
                error_code: Some("validation_error".to_string()),
            }
        );
        assert_eq!(
            resolve_failure_metadata(Some("get_schema"), None, "", last),
            FailureMetadata {
                tool: Some("get_schema".to_string()),
                error_code: None,
            }
        );
        assert_eq!(
            resolve_failure_metadata(None, Some("timeout"), "", last),
            FailureMetadata {
                tool: None,
                error_code: Some("timeout".to_string()),
            }
        );
        assert_eq!(
            resolve_failure_metadata(None, Some("validation_error"), "", last),
            FailureMetadata {
                tool: Some("read_cypher".to_string()),
                error_code: Some("validation_error".to_string()),
            }
        );
    }
}
