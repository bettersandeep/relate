//! Ontology Graph Spec 2.0.0 MCP exposure policy (`--tools off|list|search`
//! and independent `ontology` / `ontology-tools` preview gating, ADR-0912).

use std::fmt;
use std::str::FromStr;

use relate::{PreviewFeature, PreviewFeatures};
use relate_wire::mcp::ProductTool;

/// How Ontology Graph Spec 2.0.0 tools are exposed on the MCP server (ADR-0912).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OntologyToolsMode {
    /// Hide ontology tools; keep built-ins (including `get_ontology` when `ontology` preview is on).
    Off,
    /// Project all ontology tools directly into `tools/list` and `tools/call`.
    List,
    /// Expose progressive discovery meta-tools (`search_tools`, `run_read_tool`, `run_write_tool`).
    Search,
}

impl OntologyToolsMode {
    pub const ALL: [Self; 3] = [Self::Off, Self::List, Self::Search];

    /// Canonical wire name for this mode (`"off"`, `"list"`, `"search"`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::List => "list",
            Self::Search => "search",
        }
    }

    /// Join every canonical mode name with `separator` — one vocabulary
    /// projection shared by parser errors and CLI flag hints.
    pub fn names(separator: &str) -> String {
        Self::ALL.map(Self::as_str).join(separator)
    }
}

impl fmt::Display for OntologyToolsMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Typed parse refusal returned by [`OntologyToolsMode::from_str`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParseOntologyToolsModeError;

impl fmt::Display for ParseOntologyToolsModeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "expected one of {}", OntologyToolsMode::names(", "))
    }
}

impl std::error::Error for ParseOntologyToolsModeError {}

/// Typed preview-gating refusal returned by [`resolve_ontology_tools_mode`]
/// when a caller requests an exposure mode requiring `ontology-tools` on a
/// store without that preview feature enabled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OntologyToolsPreviewError {
    /// The requested mode that failed preview gating.
    pub mode: OntologyToolsMode,
}

impl fmt::Display for OntologyToolsPreviewError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "ontology tools mode '{}' requires the '{}' preview feature",
            self.mode,
            PreviewFeature::OntologyTools.kebab_name(),
        )
    }
}

impl std::error::Error for OntologyToolsPreviewError {}

impl FromStr for OntologyToolsMode {
    type Err = ParseOntologyToolsModeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|mode| mode.as_str() == s)
            .ok_or(ParseOntologyToolsModeError)
    }
}

/// Resolved ontology-surface exposure on an [`McpServer`](crate::McpServer):
/// - `ontology` gates `get_ontology` alone (so it graduates with `db.ontology.*`).
/// - `ontology-tools` gates MCP `--tools list|search` ontology tool exposure
///   (catalog tools, `notifications/tools/list_changed`, and discovery meta-tools).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct OntologyExposure {
    get_ontology: bool,
    tools: OntologyToolsMode,
}

impl OntologyExposure {
    /// Resolve the preview × mode matrix in one place: `get_ontology` follows
    /// `ontology`, while `--tools` resolves through [`resolve_ontology_tools_mode`].
    pub(crate) fn resolve(
        preview: PreviewFeatures,
        requested: Option<OntologyToolsMode>,
    ) -> Result<Self, OntologyToolsPreviewError> {
        Ok(Self {
            get_ontology: preview.enabled(PreviewFeature::Ontology),
            tools: resolve_ontology_tools_mode(preview, requested)?,
        })
    }

    /// Whether a product built-in tool is exposed under this resolved exposure:
    /// `WriteCypher`, `ReadCypher`, and `GetSchema` are always exposed,
    /// `GetInfo` tracks `mcp.store_info` (ADR-1078), `SubmitFeedback` tracks a
    /// live feedback consent grant (ADR-1080), `GetOntology` tracks the
    /// `ontology` preview opt-in, and the discovery meta-tools (`SearchTools`,
    /// `RunReadTool`, `RunWriteTool`) track `--tools search` under
    /// `ontology-tools`.
    pub(crate) fn admits_product_tool(
        self,
        tool: ProductTool,
        store_info: bool,
        feedback: bool,
    ) -> bool {
        match tool {
            ProductTool::WriteCypher | ProductTool::ReadCypher | ProductTool::GetSchema => true,
            ProductTool::GetInfo => store_info,
            ProductTool::SubmitFeedback => feedback,
            ProductTool::GetOntology => self.get_ontology,
            ProductTool::SearchTools | ProductTool::RunReadTool | ProductTool::RunWriteTool => {
                matches!(self.tools, OntologyToolsMode::Search)
            }
        }
    }

    /// Whether this exposure projects the store's ontology catalog tools
    /// directly into `tools/list` / `tools/call` (and therefore advertises
    /// `tools.listChanged` on stdio).
    pub(crate) fn exposes_catalog_tools(self) -> bool {
        match self.tools {
            OntologyToolsMode::List => true,
            OntologyToolsMode::Off | OntologyToolsMode::Search => false,
        }
    }
}

/// Resolve and validate a requested exposure mode against the database's
/// resolved preview features: returns the concrete [`OntologyToolsMode`] once
/// at startup so callers do not re-validate on spawn.
pub fn resolve_ontology_tools_mode(
    preview: PreviewFeatures,
    requested: Option<OntologyToolsMode>,
) -> Result<OntologyToolsMode, OntologyToolsPreviewError> {
    match (requested, preview.enabled(PreviewFeature::OntologyTools)) {
        (None, false) | (Some(OntologyToolsMode::Off), false) => Ok(OntologyToolsMode::Off),
        (None, true) => Ok(OntologyToolsMode::List),
        (Some(mode), true) => Ok(mode),
        (Some(mode @ (OntologyToolsMode::List | OntologyToolsMode::Search)), false) => {
            Err(OntologyToolsPreviewError { mode })
        }
    }
}
