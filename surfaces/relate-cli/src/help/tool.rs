use crate::examples::Example;
use relate_formatter::Mode;

pub(super) const TOOL_USAGE: &str = "Usage: relate tool list|search|run [ARGS] [--database PATH]";

pub(super) const TOOL_FLAGS: &[&str] = &[
    "-d",
    "--database",
    "--load",
    "--snapshot-format",
    "--read-only",
    "--preview",
    "--scope",
    "--type",
    "--limit",
    "--param",
    "--args",
    "--timeout",
    "--mode",
    "--format",
    "--json",
    "--csv",
    "--markdown",
    "--jsonl",
    "--toon",
    "--pretty",
    "--noheader",
    "--width",
    "--max-rows",
];

pub(super) const EXAMPLES: &[Example] = &[
    (
        "List ontology tools exposed by a store",
        "relate tool list --database ./mydata --read-only --preview ontology-tools",
    ),
    (
        "Run a typed ontology tool with parameters",
        "relate tool run Person__find --database ./mydata --preview ontology-tools --param email=alice@example.com",
    ),
];

pub(super) fn tool_help() -> String {
    let modes = Mode::names();
    let codecs = crate::snapshot_codecs::codec_names("|");
    format!(
        "{TOOL_USAGE}

tool discovers and runs Ontology Graph Spec 2.0.0 tools defined in a store's
ontology (requires the 'ontology-tools' preview feature).

Actions:
  list                List resolved ontology tools (model, node, relationship)
  search <query>      Lexical search over tool names, titles, descriptions,
                      scope ids, entity aliases, and parameter names
  run <name>          Validate arguments against the tool's closed JSON Schema,
                      enforce its read/write gate, and execute it

Store and access options:
  -d, --database PATH         Database path (directory, .rl bundle, or :memory:)
  --load SOURCE               Load a store from a .rl bundle, directory, or URL
  --snapshot-format {codecs}
                              Snapshot codec for an empty dir or unbootstrapped vault
  --read-only[=snapshot|live] Open read-only; hides and refuses CANONICAL_WRITE_QUERY
  --preview NAME[,NAME]       Enable preview features (e.g. ontology-tools; repeatable)

Discovery options (list, search):
  --scope KIND                Filter by scope: model, node, or relationship
  --type KIND                 Filter by type: CANONICAL_READ_QUERY or CANONICAL_WRITE_QUERY
  --limit N                   Maximum number of matching tools to return (N >= 1)

Execution options (run):
  --param N=V                 Bind a parameter (repeatable; JSON value or bare string;
                              overrides keys from --args)
  --args JSON                 JSON object of tool arguments (or - to read from stdin)
  --timeout DURATION          Per-statement timeout (e.g. 500ms, 10s, 2m; 0 = unbounded)

Output options:
  --mode, --format MODE       Output format ({modes})
  --json, --csv, --markdown, --jsonl, --toon
                              Output-mode shortcuts (default: table on TTY, toon in
                              agent mode, jsonl when piped)
  --pretty                    Indent JSON output even when stdout is piped
  --noheader                  Omit header row in table/csv/markdown output
  --width N                   Wrap table output to N display columns
  --max-rows N                Cap output rows (0 = unlimited)
"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::help::{command_help, HelpScope, HelpTopic};

    #[test]
    fn tool_help_lists_synopsis_and_all_flags() {
        let help = command_help(HelpTopic::Tool);
        crate::help::assert_single_usage(&help, TOOL_USAGE);
        let tokens: Vec<&str> = help
            .split_whitespace()
            .map(|tok| {
                tok.trim_end_matches([',', ':'])
                    .split('[')
                    .next()
                    .unwrap_or(tok)
            })
            .collect();
        for flag in TOOL_FLAGS {
            assert!(
                tokens.contains(flag),
                "{flag} missing as whole token from tool help:\n{help}"
            );
        }
        assert_eq!(HelpScope::Command(HelpTopic::Tool).usage(), TOOL_USAGE);
    }
}
