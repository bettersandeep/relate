//! Every hand-written help page for the `relate` CLI: the top-level
//! `--help`, the per-command help pages, each command's synopsis line(s), and
//! the usage-error hint.
//!
//! [`COMMANDS`] is the single source of truth for the command set compiled
//! into this build: one [`CommandSpec`] per command carries its word,
//! synopsis, top-level blurb, query-conflict policy, and help page, and every
//! consumer — the top-level `Commands:` section, the per-command pages, the
//! usage-error texts, and `flags.rs`'s command metadata — reads it. The
//! feature gates mirror the command gates: a command compiled out of this
//! build has no spec and no topic, and its word still reaches the
//! not-included error in `flags.rs`.
//!
//! Layout: this module holds the command table, the top-level page, and the
//! shared building blocks; each command's page fn, usage consts, and page
//! test live in one file per command (`query.rs`, `clone.rs`, …).

use std::borrow::Cow;
use std::sync::OnceLock;

use crate::parse_error::Rider;

pub(crate) use options::query_flags;
pub(crate) use options::query_scoped;
pub(crate) use options::session_flags;
pub(crate) use options::QueryScoped;

#[cfg(feature = "agent-context")]
mod agent_context;
mod agent_feedback;
mod clone;
#[cfg(feature = "extensions")]
mod extension;
mod feedback;
#[cfg(feature = "import")]
mod import;
#[cfg(feature = "info")]
mod info;
mod options;
#[cfg(feature = "pull")]
mod pull;
#[cfg(feature = "push")]
mod push;
mod query;

use options::session_options_text;
#[cfg(feature = "extensions")]
mod run;
#[cfg(feature = "serve")]
mod serve;
#[cfg(feature = "skill")]
mod skill;
#[cfg(feature = "telemetry")]
mod telemetry;
#[cfg(feature = "tool")]
mod tool;
#[cfg(feature = "upgrade")]
mod upgrade;

/// A command a help page or a usage error is about. `update` has no variant:
/// it is the `upgrade` alias and reports as `upgrade`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HelpTopic {
    Query,
    Clone,
    #[cfg(feature = "import")]
    Import,
    #[cfg(feature = "info")]
    Info,
    #[cfg(feature = "tool")]
    Tool,
    #[cfg(feature = "pull")]
    Pull,
    #[cfg(feature = "push")]
    Push,
    #[cfg(feature = "skill")]
    Skill,
    #[cfg(feature = "upgrade")]
    Upgrade,
    #[cfg(feature = "telemetry")]
    Telemetry,
    /// `relate feedback`: the person's surface — a prefilled GitHub issue
    /// and the agent grant's action words (ADR-0588 §3).
    Feedback,
    /// `relate agent-feedback`: the agent's surface — one consented report
    /// under the person's standing grant (ADR-0588 §3).
    AgentFeedback,
    /// `relate run <name> [flags]` (ADR-0429 §1, LABS-552): dispatch
    /// an installed extension action. The one command whose page is
    /// machine-state-dependent (the installed-actions listing).
    #[cfg(feature = "extensions")]
    Run,
    #[cfg(feature = "serve")]
    Serve,
    #[cfg(feature = "agent-context")]
    AgentContext,
    #[cfg(feature = "extensions")]
    Extension,
}

/// The query-run synopsis: the top-level usage line and the usage line every
/// top-level parse error prints.
const TOP_LEVEL_USAGE: &str = "Usage: relate [OPTIONS] [--database PATH] [QUERY]";

/// How a command answers the riders a lifecycle command line can carry
/// beside its verb — a query, a pre-verb access flag (ADR-0306 §6), and a
/// pre-verb store flag (`-d`/`--database`). `rider_conflict`'s
/// (flags/lifecycle.rs) one evaluation derives every answer from the
/// stance alone: an accepted row never conflicts, and a refusing row
/// redirects a sighted rider it homes to that flag's own post-verb
/// example, refusing the rest. A rider a row answers is never silently
/// dropped (REL8-2959).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RiderPolicy {
    /// The riders are accepted on this row and never conflicted: either
    /// consumed as the run's own input (`query` — the statement runs,
    /// the access slot governs the open, the store flag names the
    /// target) or inert, on a command that opens no store and runs no
    /// statement for a rider to govern (`skill`, `upgrade`,
    /// `telemetry`, `feedback`, `agent-feedback` — the accepted-and-
    /// inert class the `--namespace` flag's spec row states for the
    /// same commands). A row's own doc records which of the two classes
    /// it is; the answer is the same either way, which is why one
    /// variant states both.
    Accepted,
    /// The row refuses every rider it does not home — a query or any
    /// access flag is a usage error. A rider whose flag the command's
    /// own grammar takes **after** the verb is homed here as that
    /// flag's post-verb example (the flag's canonical spelling comes
    /// from the slot that holds it, parse_error's one vocabulary fact —
    /// never stated per row), and a sighted homed rider redirects there
    /// instead of refusing. A storeless row (`clone`, `extension`,
    /// `agent-context`) homes no store flag, so a store sighting is
    /// refused as a flag the verb does not take (REL8-2969).
    Refused {
        /// The post-verb example each rider a verb's own grammar takes
        /// after the verb is redirected to, keyed by the rider (the
        /// flag's canonical spelling comes from the slot, parse_error's
        /// one vocabulary fact — never stated per row): `serve` homes the
        /// access, store and snapshot-format flags, `clone` the snapshot
        /// format under its own spelling (`--to-snapshot-format`), the
        /// store-taking verbs the store flag. A rider with no home is
        /// refused outright (the store flag on a storeless row states
        /// that the verb takes none, REL8-2969). The row-table test checks
        /// each home against the flag the verb's grammar really takes.
        homes: &'static [(Rider, &'static str)],
    },
}

impl RiderPolicy {
    /// The post-verb example the row homes `rider` at, when it does.
    pub(crate) fn home(self, rider: Rider) -> Option<&'static str> {
        match self {
            RiderPolicy::Accepted => None,
            RiderPolicy::Refused { homes } => homes
                .iter()
                .find(|(homed, _)| *homed == rider)
                .map(|(_, example)| *example),
        }
    }
}

/// One compiled-in lifecycle command (ADR-0069): everything the help pages,
/// the top-level `Commands:` section, and the `flags.rs` usage errors know
/// about it, in one place. [`COMMANDS`] is the only enumeration of the
/// command set; every consumer iterates it or looks a topic up in it.
#[derive(Debug)]
pub(crate) struct CommandSpec {
    /// The topic help pages and usage errors name this command by.
    pub topic: HelpTopic,
    /// The canonical command word (`update` reports as `upgrade`).
    pub word: &'static str,
    /// Other spellings that run this command (`&["update"]` for `upgrade`);
    /// empty for every other command. Read by the ADR-0230 did-you-mean
    /// fallback so an alias is suggested under its canonical word.
    pub aliases: &'static [&'static str],
    /// The synopsis line shared by the help page and the usage errors.
    /// `Cow` because `serve` assembles its surface segments per build,
    /// and `extension` assembles its lifecycle-actions' synopsis from
    /// the compiled-in actions.
    pub usage: Cow<'static, str>,
    /// The one-liner the top-level `Commands:` section prints.
    pub blurb: &'static str,
    /// What the command does with a query, a pre-verb access flag
    /// (`--read-only[=FRESHNESS]`, ADR-0480's one spelling), or a
    /// pre-verb store flag on the same command line (ADR-0306 §6,
    /// REL8-2959) — the whole rider answer `rider_conflict`
    /// (flags/lifecycle.rs) evaluates: the stance, and for a refusing
    /// row the post-verb examples that turn a homed rider's sighting
    /// into a redirect.
    pub riders: RiderPolicy,
    /// Every flag the command's parser accepts — long and short
    /// spellings alike (`-d` beside `--database`) — for "did you mean"
    /// suggestions on an unknown flag. A test pins each against its
    /// help page. `Cow` because `serve` assembles its flag list per
    /// build and `extension` derives its from the compiled-in actions
    /// (as `usage` already is).
    pub flags: Cow<'static, [&'static str]>,
    /// One or two invocations shown under `Examples:` on the command's help
    /// page, each a `(comment, command line)` pair. Kept short on purpose; a
    /// test runs the ones that are safe to run.
    pub examples: &'static [crate::examples::Example],
    /// The command's help page (the shared synopsis first).
    pub help: fn() -> String,
}

/// The command set compiled into this build, in `Commands:`-section order.
/// The feature gates mirror the `HelpTopic` gates exactly, so a compiled-out
/// command has neither a topic nor a spec.
pub(crate) fn commands() -> &'static [CommandSpec] {
    static COMMANDS: OnceLock<Vec<CommandSpec>> = OnceLock::new();
    COMMANDS.get_or_init(|| {
        vec![
    CommandSpec {
        topic: HelpTopic::Query,
        word: "query",
        aliases: &[],
        usage: query::QUERY_USAGE.into(),
        blurb: "Run a statement session (oneshot, stdin, or shell)",
        riders: RiderPolicy::Accepted,
        flags: Cow::Borrowed(query_flags()),
        examples: &[(
            "Run one statement against a store",
            "relate query \"RETURN 1 AS n\" --database ./my-db",
        )],
        help: query::query_help,
    },
    CommandSpec {
        topic: HelpTopic::Clone,
        word: "clone",
        aliases: &[],
        usage: clone::CLONE_USAGE.into(),
        blurb: "Copy a database into a new store and exit",
        riders: RiderPolicy::Refused {
            homes: &[(Rider::Format, "relate clone --to-snapshot-format F SOURCE DEST")],
        },
        flags: Cow::Borrowed(&["--wal-dir", crate::parse_error::DEST_FORMAT_FLAG, "--markdown-body-properties"]),
        examples: &[(
            "Copy a database into a new store",
            "relate clone ./mydata ./backup",
        )],
        help: clone::clone_help,
    },
    #[cfg(feature = "info")]
    CommandSpec {
        topic: HelpTopic::Info,
        word: "info",
        aliases: &[],
        usage: info::INFO_USAGE.into(),
        blurb: "Print store metadata for a database without opening it",
        // REL8-2959: the verb's own grammar takes `--database` after the
        // verb, so a pre-verb sighting redirects there — it used to be
        // silently dropped and the verb then demanded the flag again.
        riders: RiderPolicy::Refused {
            homes: &[(Rider::Store, "relate info --database PATH")],
        },
        flags: Cow::Borrowed(&["--database", "--json"]),
        examples: &[(
            "Describe a database without opening it, as JSON",
            "relate info --database ./mydata --json",
        )],
        help: info::info_help,
    },
    #[cfg(feature = "tool")]
    CommandSpec {
        topic: HelpTopic::Tool,
        word: "tool",
        aliases: &[],
        usage: tool::TOOL_USAGE.into(),
        blurb: "List, search, or run Ontology Graph Spec 2.0.0 tools",
        riders: RiderPolicy::Refused {
            homes: &[
                (
                    Rider::Access,
                    "relate tool list --database PATH --read-only",
                ),
                (Rider::Store, "relate tool list --database PATH"),
                (
                    Rider::Format,
                    "relate tool list --database PATH --snapshot-format F",
                ),
            ],
        },
        flags: Cow::Borrowed(tool::TOOL_FLAGS),
        examples: tool::EXAMPLES,
        help: tool::tool_help,
    },
    #[cfg(feature = "pull")]
    CommandSpec {
        topic: HelpTopic::Pull,
        word: "pull",
        aliases: &[],
        usage: pull::PULL_USAGE.into(),
        blurb: "Copy a Neo4j/Aura subgraph into a database",
        // REL8-2959: pull opens its target writable and runs no passed
        // statement, so the access flag and a query refuse (a dropped
        // `--read-only` used to leave the pull writing); the store flag
        // is the verb's own post-verb `--database`, so a pre-verb
        // sighting redirects there instead of being dropped.
        riders: RiderPolicy::Refused {
            homes: &[(Rider::Store, "relate pull --from FILE --query Q --database PATH")],
        },
        flags: Cow::Borrowed(&[
            "--from",
            "--query",
            "--param",
            "--allow-plaintext",
            "--database",
        ]),
        examples: &[(
            "Copy a Neo4j/Aura subgraph into a local database",
            "relate pull --from .env --query 'MATCH (n)-[r]->(m) RETURN n, r, m LIMIT 100' --database ./graph",
        )],
        help: pull::pull_help,
    },
    #[cfg(feature = "import")]
    CommandSpec {
        topic: HelpTopic::Import,
        word: "import",
        aliases: &[],
        usage: import::IMPORT_USAGE.into(),
        blurb: "Build a new database from CSV or Parquet files",
        // REL8-2959: same as info — the verb's own `--database` is the
        // post-verb home a pre-verb sighting redirects to.
        riders: RiderPolicy::Refused {
            homes: &[(Rider::Store, "relate import --database PATH --nodes TAG=FILE")],
        },
        flags: Cow::Borrowed(&[
            "-d",
            "--database",
            "--nodes",
            "--relationships",
            "--on-error",
            "--id-type",
            "--null",
            "--graph-type",
            "--check",
            "--json",
            "--pretty",
            "--max-rows",
        ]),
        examples: &[(
            "Import two node files and a relationship file into a new store",
            "relate import --database ./graph --nodes City=City.csv --nodes Country=Country.csv --relationships isPartOf=City_isPartOf_Country.csv",
        )],
        help: import::import_help,
    },
    #[cfg(feature = "push")]
    CommandSpec {
        topic: HelpTopic::Push,
        word: "push",
        aliases: &[],
        usage: push::PUSH_USAGE.into(),
        blurb: "Copy a database subgraph into Neo4j/Aura",
        // REL8-2959: pull's mirror — the access flag and a query refuse,
        // the store flag redirects to the verb's own post-verb home.
        riders: RiderPolicy::Refused {
            homes: &[(Rider::Store, "relate push --to CREDS --database PATH")],
        },
        flags: Cow::Borrowed(&[
            "-d",
            "--database",
            "--to",
            "--query",
            "--labels",
            "--types",
            "--batch-size",
            "--nodes-update",
            "--rels-update",
            "--updated-at",
            "--rel-mode",
            "--merge-key",
            "--rel-key",
            "--unkeyed-labels",
            "--dry-run",
            "--json",
            "--allow-plaintext",
        ]),
        examples: &[(
            "Push the whole store into an Aura instance, planning first",
            "relate push --to .env --database ./graph --dry-run",
        )],
        help: push::push_help,
    },
    #[cfg(feature = "skill")]
    CommandSpec {
        topic: HelpTopic::Skill,
        word: "skill",
        aliases: &[],
        usage: skill::SKILL_USAGE.into(),
        blurb: "Install, inspect, or remove the embedded agent skill bundle",
        riders: RiderPolicy::Accepted,
        flags: Cow::Borrowed(&["--agent", "--force"]),
        examples: &[(
            "Install the agent skill into every detected agent",
            "relate skill install",
        )],
        help: skill::skill_help,
    },
    #[cfg(feature = "upgrade")]
    CommandSpec {
        topic: HelpTopic::Upgrade,
        word: "upgrade",
        aliases: &["update"],
        usage: upgrade::UPGRADE_USAGE.into(),
        blurb: "Update the relate binary (alias: update)",
        riders: RiderPolicy::Accepted,
        flags: Cow::Borrowed(&["--yes", "--check"]),
        examples: &[(
            "See whether a newer release exists, without installing it",
            "relate upgrade --check",
        )],
        help: upgrade::upgrade_help,
    },
    #[cfg(feature = "telemetry")]
    CommandSpec {
        topic: HelpTopic::Telemetry,
        word: "telemetry",
        aliases: &[],
        usage: telemetry::TELEMETRY_USAGE.into(),
        blurb: "Manage anonymous usage metrics (on, off, status)",
        riders: RiderPolicy::Accepted,
        flags: Cow::Borrowed(&[]),
        examples: &[(
            "See whether anonymous usage metrics are on",
            "relate telemetry status",
        )],
        help: telemetry::telemetry_help,
    },
    CommandSpec {
        topic: HelpTopic::Feedback,
        word: "feedback",
        aliases: &[],
        usage: feedback::FEEDBACK_USAGE.into(),
        blurb: "File a GitHub issue about CLI friction, or manage the agent grant (enable, disable)",
        riders: RiderPolicy::Accepted,
        flags: Cow::Borrowed(&["--category", "--expected", "--observed"]),
        examples: &[(
            "File a GitHub issue about CLI friction",
            "relate feedback \"the info command printed help instead of the version\"",
        )],
        help: feedback::feedback_help,
    },
    CommandSpec {
        topic: HelpTopic::AgentFeedback,
        word: "agent-feedback",
        aliases: &[],
        usage: agent_feedback::AGENT_FEEDBACK_USAGE.into(),
        blurb: "Send one consented feedback report (agent surface)",
        riders: RiderPolicy::Accepted,
        flags: Cow::Borrowed(&[
            "--category",
            "--expected",
            "--observed",
            "--command",
            "--error-code",
            "--model",
            "--request-id",
        ]),
        examples: &[(
            "Report one failure under the person's grant",
            "relate agent-feedback --expected \"the version\" --observed \"it printed help\" --command info",
        )],
        help: agent_feedback::agent_feedback_help,
    },
    #[cfg(feature = "extensions")]
    CommandSpec {
        topic: HelpTopic::Run,
        word: "run",
        aliases: &[],
        usage: run::RUN_USAGE.into(),
        blurb: "Run an installed extension action into a store the host owns",
        // REL8-2959: the verb's store flag lives in the host's own
        // grammar after the action name, and no access flag is part of
        // the mount anywhere (the host always opens the store writable),
        // so a pre-verb store sighting redirects and an access flag or a
        // query refuses — neither drops.
        riders: RiderPolicy::Refused {
            homes: &[(Rider::Store, "relate run <name> --database PATH")],
        },
        // The verb's own flag vocabulary: the store flag every action's
        // grammar shares. The actions' own flags are manifest data —
        // each action's page and did-you-mean derive them per name.
        flags: Cow::Borrowed(&["-d", "--database"]),
        examples: &[(
            "Run an installed action into a store the host owns",
            "relate run greet ./src -d ./graph",
        )],
        help: run::run_help,
    },
    #[cfg(feature = "serve")]
    CommandSpec {
        topic: HelpTopic::Serve,
        word: "serve",
        aliases: &[],
        usage: serve::serve_usage().into(),
        blurb: "Host the HTTP Query API and MCP surfaces on a database",
        // REL8-2959: serve's own grammar takes both flags after the verb
        // — the access flag's freshness forms and the store target — so
        // a pre-verb sighting of either redirects there; a query refuses
        // (ADR-0306 §6's original refusal).
        riders: RiderPolicy::Refused {
            homes: &[
                (Rider::Access, "relate serve --read-only …"),
                (Rider::Store, "relate serve --database PATH"),
                (Rider::Format, "relate serve --database PATH --snapshot-format F"),
            ],
        },
        flags: serve::serve_flags().into(),
        examples: serve::EXAMPLES,
        help: serve::serve_help,
    },
    #[cfg(feature = "agent-context")]
    CommandSpec {
        topic: HelpTopic::AgentContext,
        word: "agent-context",
        aliases: &[],
        usage: agent_context::AGENT_CONTEXT_USAGE.into(),
        blurb: "Print the compact agent briefing (commands, flags, exit codes)",
        riders: RiderPolicy::Refused { homes: &[] },
        flags: Cow::Borrowed(&[]),
        examples: &[(
            "Show one command's flags and examples",
            "relate agent-context query",
        )],
        help: agent_context::agent_context_help,
    },
    #[cfg(feature = "extensions")]
    CommandSpec {
        topic: HelpTopic::Extension,
        word: "extension",
        aliases: &[],
        usage: extension::extension_usage().into(),
        blurb: "Scaffold, install, check, list, or remove command extensions",
        riders: RiderPolicy::Refused { homes: &[] },
        flags: extension::extension_flags().into(),
        examples: extension::examples(),
        help: extension::extension_help,
    },
        ]
    })
}

impl HelpTopic {
    /// The feedback surface a mode-gated command belongs to (ADR-0588 §3):
    /// `Some` for the two feedback commands, `None` for every command that
    /// exists in every mode. The top-level listing and the dispatch gate
    /// read this one association.
    pub(crate) fn surface(self) -> Option<crate::agent_mode::FeedbackSurface> {
        use crate::agent_mode::FeedbackSurface;
        match self {
            Self::Feedback => Some(FeedbackSurface::Human),
            Self::AgentFeedback => Some(FeedbackSurface::Agent),
            _ => None,
        }
    }

    /// This topic's descriptor in [`COMMANDS`]: every compiled-in topic has
    /// exactly one.
    pub(crate) fn spec(self) -> &'static CommandSpec {
        commands()
            .iter()
            .find(|spec| spec.topic == self)
            .expect("every HelpTopic has a CommandSpec")
    }

    /// The canonical command word: the usage-error hint reports it, and so
    /// does `LifecycleCommand::name` for a help exit (`update` reports
    /// `upgrade`).
    pub(crate) fn word(self) -> &'static str {
        self.spec().word
    }
}

/// The `-d` / `--database` help block every import grammar documents —
/// the extension actions' help pages (ADR-0383, ADR-0286): one store-path
/// fact, one text, so the block cannot drift between the surfaces that
/// share the flag. The headline first, its continuation lines after it.
/// Compiled when the import surface is (a build without `extensions`
/// documents no store flag).
#[cfg(feature = "extensions")]
pub(crate) const DATABASE_FLAG_HEADLINE: &str =
    "  -d, --database PATH   Database to import into (default :memory:).";
#[cfg(feature = "extensions")]
pub(crate) const DATABASE_FLAG_CONTINUATION: [&str; 2] = [
    "                         An explicit --database exits after the import; without",
    "                         it, a TTY opens the shell on the in-memory graph.",
];
/// All three lines in page order — the renderers' one traversal.
#[cfg(feature = "extensions")]
pub(crate) const DATABASE_FLAG_HELP: [&str; 3] = [
    DATABASE_FLAG_HEADLINE,
    DATABASE_FLAG_CONTINUATION[0],
    DATABASE_FLAG_CONTINUATION[1],
];

/// The `--allow-plaintext` row `pull` and `push` share — one row per policy,
/// beside [`DATABASE_FLAG_HELP`]. Newline-free: the page's own line break
/// follows it.
#[cfg(any(feature = "pull", feature = "push"))]
pub(crate) const ALLOW_PLAINTEXT_FLAG_HELP: &str = "\
  --allow-plaintext  Permit Basic auth to a non-loopback http:// Query API
                     (insecure; prints a warning); default off";

/// The scope of a usage error or a help hint: the top-level query run or one
/// command. The top-level-vs-command split lives here exactly once, so the
/// synopsis and the hint a usage error prints can never point at different
/// pages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HelpScope {
    TopLevel,
    Command(HelpTopic),
}

impl HelpScope {
    /// The synopsis line a usage error at this scope prints.
    pub(crate) fn usage(self) -> &'static str {
        match self {
            Self::TopLevel => TOP_LEVEL_USAGE,
            Self::Command(topic) => command_usage(topic),
        }
    }

    /// The flag vocabulary "did you mean" suggests from at this scope: the
    /// top-level run's flags, or the command's own spec — the `query` spec
    /// borrows the same session list. Long spellings only at every scope
    /// (the one [`options::long_only`] projection): a suggestion names the
    /// documented form; the short forms stay the parser's aliases. Owned
    /// because the command rows project per call.
    pub(crate) fn known_flags(self) -> Vec<&'static str> {
        match self {
            Self::TopLevel => session_flags().to_vec(),
            Self::Command(topic) => options::long_only(topic.spec().flags.as_ref()),
        }
    }

    /// The help hint a usage error at this scope prints.
    pub(crate) fn hint(self) -> String {
        match self {
            Self::TopLevel => "Run 'relate --help' for more information.".to_string(),
            Self::Command(topic) => {
                format!("Run 'relate {} --help' for more information.", topic.word())
            }
        }
    }
}

/// The canonical synopsis line for `topic`, shared by its help page and its
/// usage errors.
pub(crate) fn command_usage(topic: HelpTopic) -> &'static str {
    topic.spec().usage.as_ref()
}

/// Exact-match did-you-mean aliases (ADR-0239): spellings from other CLIs
/// that the edit-distance matcher cannot bridge to a real flag. Lives with
/// the flag data; `suggest::suggest_flag` stays a pure string helper.
pub(crate) const FLAG_ALIASES: &[(&str, &str)] = &[("--output", "--format"), ("-o", "--format")];

/// Command-word aliases, as `(alias, canonical word)` pairs: the CLI's one
/// alias is `update` → `upgrade` (ADR-0069). The single source for the alias
/// fact — [`find_command`] resolves through [`canonical_word`] in every
/// bundle (the lifecycle parse's rider check calls it, REL8-2959), and the
/// upgrade dispatch and the agent-context lookup read the word directly —
/// so a second alias is one row here.
pub(crate) const COMMAND_WORD_ALIASES: &[(&str, &str)] = &[("update", "upgrade")];

/// The canonical word for a command word a user typed (an alias resolves to
/// its target; anything else is itself).
pub(crate) fn canonical_word(word: &str) -> &str {
    COMMAND_WORD_ALIASES
        .iter()
        .find(|(alias, _)| *alias == word)
        .map(|(_, canonical)| *canonical)
        .unwrap_or(word)
}

/// The descriptor for a command word a user typed, resolving aliases
/// ([`canonical_word`]) to the canonical spec. `None` for an unknown word or
/// one compiled out of this build — the one word→row resolution, read by
/// the `agent-context` readout and the lifecycle parse's rider check
/// (REL8-2959) alike.
pub(crate) fn find_command(word: &str) -> Option<&'static CommandSpec> {
    let word = canonical_word(word);
    commands().iter().find(|spec| spec.word == word)
}

/// The top-level `--help`: usage, the commands this run's mode has, and the
/// query-run options. Command-specific flags live on the command's own page
/// (`relate <COMMAND> --help`); the last line points there.
pub(crate) fn top_level(surface: crate::agent_mode::FeedbackSurface) -> String {
    top_level_with(surface, crate::examples::enabled())
}

impl CommandSpec {
    /// Whether this command is visible to the run's feedback surface — the
    /// one visibility rule (ADR-0588 §3: each mode sees only its own
    /// feedback surface), consulted by the listings and the readout's
    /// detail gate.
    pub(crate) fn visible_to(&self, surface: crate::agent_mode::FeedbackSurface) -> bool {
        self.topic.surface().is_none_or(|own| own == surface)
    }
}

/// The commands one run's mode lists — the one visibility rule both the
/// top-level `--help` and the `agent-context` index read (ADR-0588 §3):
/// each mode sees only its own feedback surface.
pub(crate) fn commands_for(
    surface: crate::agent_mode::FeedbackSurface,
) -> Vec<&'static CommandSpec> {
    commands()
        .iter()
        .filter(|spec| spec.visible_to(surface))
        .collect()
}

/// The `Commands:`-section column width over the listed specs: the widest
/// word plus the two-space gap, derived so a wider word can never render
/// misaligned while a test still passes. The width is taken over the listed
/// rows only, so a mode-gated word the run does not list never pads them.
pub(crate) fn command_column_width(specs: &[&'static CommandSpec]) -> usize {
    specs
        .iter()
        .map(|spec| spec.word.len())
        .max()
        .expect("one of query and clone is listed in every run")
        + 2
}

/// One `Commands:`-section row for `spec` (no trailing newline): the word
/// padded to the list's `width`, then the blurb. The one builder shared by
/// the top-level `--help` and the `agent-context` index, so the two listings
/// cannot drift.
pub(crate) fn command_row(spec: &CommandSpec, width: usize) -> String {
    format!("  {:<width$}{}", spec.word, spec.blurb)
}

/// [`top_level`] with the surface and the examples decision made by the
/// caller.
fn top_level_with(surface: crate::agent_mode::FeedbackSurface, examples: bool) -> String {
    let mut s = String::new();
    // The agent run's footer (ADR-0588 §3, revised): one line after the
    // examples pointing at the agent feedback channel — agent runs only,
    // the same gate the Commands section's surface filter uses.
    // The agent run's footer reads the one reporting-rule home (ADR-0588
    // §3, revised) — never a third spelling of it.
    let agent_footer = matches!(surface, crate::agent_mode::FeedbackSurface::Agent)
        .then(|| {
            format!(
                "\nAgent runs: {rule} with 'relate {word}'.\n",
                rule = crate::agent_feedback_cmd::REPORT_RULE,
                word = crate::agent_feedback_cmd::WORD,
            )
        })
        .unwrap_or_default();
    s.push_str(TOP_LEVEL_USAGE);
    s.push('\n');
    s.push_str("       relate <COMMAND> [ARGS]\n");
    s.push('\n');
    s.push_str("Commands:\n");
    // One line per compiled-in command this run's mode has — the one
    // visibility rule, shared with the agent-context index.
    let listed = commands_for(surface);
    let width = command_column_width(&listed);
    for spec in listed {
        s.push_str(&command_row(spec, width));
        s.push('\n');
    }
    s.push('\n');
    s.push_str(&session_options_text("QUERY", &[]));
    s.push('\n');
    s.push_str(
        "--database is a directory (WAL + snapshot), a .rl bundle, or :memory: (the default).\n",
    );
    s.push_str("With no QUERY, the interactive shell opens on a terminal; on piped\n");
    s.push_str(
        "or redirected stdin this help is printed. `query` with no STATEMENT reads a script\n",
    );
    s.push_str("from stdin, or opens the same shell on a terminal.\n");
    let mut page = crate::examples::page(
        s,
        crate::examples::TOP_LEVEL,
        examples,
        "Run 'relate <COMMAND> --help' for details on a command.\n",
    );
    page.push_str(&agent_footer);
    page
}

/// The help page for `topic`: the shared synopsis, then the command's
/// description and flags.
pub(crate) fn command_help(topic: HelpTopic) -> String {
    command_help_with(topic, crate::examples::enabled())
}

/// [`command_help`] with the examples decision made by the caller, so tests
/// need not touch the process environment.
fn command_help_with(topic: HelpTopic, examples: bool) -> String {
    let spec = topic.spec();
    crate::examples::page((spec.help)(), spec.examples, examples, "")
}

/// Every help page starts with its shared synopsis and mentions no other
/// command's `Usage:` line (exactly one occurrence overall). Shared by this
/// module's tests and the per-command page tests.
#[cfg(test)]
fn assert_single_usage(help: &str, usage: &str) {
    assert!(help.starts_with(usage), "{help}");
    assert_eq!(help.matches("Usage: relate").count(), 1, "{help}");
}

#[cfg(test)]
mod tests;
