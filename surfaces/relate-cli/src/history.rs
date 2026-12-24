//! The interactive shell's statement history and the `.history` dot command
//! (ADR-0945).
//!
//! One [`SessionHistory`] list feeds everything: the arrow keys and Ctrl-R
//! (the editor is synced from it), `.history`, and the history file. It is
//! kept only by the interactive shell; piped and `-c` runs never build one.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use relate_feedback::atomic_file::{create_exclusive, write_atomic};

/// The most recent distinct entries kept in memory and in the file.
pub(crate) const MAX_ENTRIES: usize = 1000;
/// The history file is created owner-only.
const FILE_MODE: u32 = 0o600;
/// Exit compacts the file only past this many lines: twice the bound
/// (ADR-1034), since appending leaves duplicates until compacted.
const COMPACT_ABOVE: usize = 2 * MAX_ENTRIES;
/// The largest history file read (1000 entries, with room to spare).
const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
/// How many entries a bare `.history` prints.
const DEFAULT_COUNT: usize = 5;
/// The text `.history` prints for a malformed argument (exit 1).
pub(crate) const USAGE: &str = "Usage: .history [N] [TEXT] | .history clear";
/// The `--history` value that keeps the list in the session only.
const IN_MEMORY: &str = "in-memory";
/// The `--history` value that records nothing.
const DISABLE: &str = "disable";
/// The environment variable carrying the same values as `--history`.
const ENV_VAR: &str = "RELATE_HISTORY";

/// Where (and whether) the session history persists: `--history`,
/// `RELATE_HISTORY`, or the location rule.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) enum HistorySetting {
    /// The project's `.relate/history`, else `$HOME/.relate/history`.
    #[default]
    Default,
    /// An explicit history file.
    Path(PathBuf),
    /// A session list with no file.
    InMemory,
    /// Nothing is recorded.
    Disable,
}

impl HistorySetting {
    /// Parse a `--history` / `RELATE_HISTORY` value: `in-memory`, `disable`,
    /// or a file path.
    pub(crate) fn parse(value: &str) -> Result<Self, String> {
        match value {
            "" => Err("expected a file path, in-memory or disable".to_string()),
            IN_MEMORY => Ok(Self::InMemory),
            DISABLE => Ok(Self::Disable),
            path => Ok(Self::Path(PathBuf::from(path))),
        }
    }

    /// `RELATE_HISTORY` from its raw read: unset or blank is `None`; a value
    /// that is not valid Unicode is an error the caller warns about.
    fn from_raw(raw: Result<String, std::env::VarError>) -> Result<Option<Self>, String> {
        match raw {
            Ok(v) if v.trim().is_empty() => Ok(None),
            Ok(v) => Self::parse(&v).map(Some),
            Err(std::env::VarError::NotPresent) => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }

    /// `RELATE_HISTORY`, read once; a bad value warns and is ignored, like
    /// the other env-backed shell knobs.
    fn from_env() -> Option<Self> {
        Self::from_raw(crate::env::raw_env(ENV_VAR)).unwrap_or_else(|why| {
            crate::print_error(format!("warning: ignoring {ENV_VAR}: {why}"));
            None
        })
    }

    /// The run's setting: the flag, else `RELATE_HISTORY` (a blank value is
    /// unset), else the location rule.
    pub(crate) fn resolve(flag: Option<Self>) -> Self {
        flag.or_else(Self::from_env).unwrap_or_default()
    }
}

/// Where the list is written.
#[derive(Debug)]
enum Store {
    /// Record, write nothing.
    Memory,
    /// Record nothing.
    Off,
    /// Record and persist to this file.
    File(PathBuf),
}

/// The session's statement history: distinct entries, oldest first, ordered
/// by latest use.
#[derive(Debug)]
pub(crate) struct SessionHistory {
    entries: Vec<String>,
    store: Store,
    /// Bumped on every change, so the editor re-syncs only when needed.
    version: u64,
}

impl SessionHistory {
    /// Open the history for `setting`, reading an existing file. An
    /// unreadable file warns once and the session carries on in memory
    /// (ADR-0945 §7): a history problem never fails a statement.
    pub(crate) fn open(setting: &HistorySetting) -> Self {
        let cwd = match std::env::current_dir() {
            Ok(cwd) => Some(cwd),
            Err(e) => {
                crate::print_error(format!(
                    "warning: no working directory ({e}); the history location skips the project .relate folder"
                ));
                None
            }
        };
        let home = crate::home_dir::home_dir_with(&crate::env::real_env);
        Self::open_at(setting, cwd.as_deref(), home.as_deref())
    }

    fn open_at(setting: &HistorySetting, cwd: Option<&Path>, home: Option<&Path>) -> Self {
        let path = match setting {
            HistorySetting::Disable => return Self::with_store(Store::Off),
            HistorySetting::InMemory => return Self::with_store(Store::Memory),
            HistorySetting::Path(path) => path.clone(),
            HistorySetting::Default => match default_path(cwd, home) {
                Some(path) => path,
                None => return Self::with_store(Store::Memory),
            },
        };
        let mut history = Self::with_store(Store::Memory);
        if let Err(e) = check_target(&path) {
            warn(&path, "use", &e);
            return history;
        }
        match fs::read_to_string(&path) {
            Ok(text) => {
                for line in text.lines().filter(|l| !l.is_empty()) {
                    history.push(unescape(line));
                }
                history.store = Store::File(path);
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => history.store = Store::File(path),
            Err(e) => warn(&path, "read", &e),
        }
        history
    }

    /// The history of a run that keeps none (piped, `-c`): records nothing.
    pub(crate) fn off() -> Self {
        Self::with_store(Store::Off)
    }

    fn with_store(store: Store) -> Self {
        Self {
            entries: Vec::new(),
            store,
            version: 0,
        }
    }

    /// Add one entry at the end, dropping an earlier copy (ADR-0945 §3) and
    /// the oldest entry past the bound.
    fn push(&mut self, entry: String) {
        self.entries.retain(|e| e != &entry);
        self.entries.push(entry);
        if self.entries.len() > MAX_ENTRIES {
            self.entries.remove(0);
        }
        self.version += 1;
    }

    /// The one file write of the history: run `write` against the store's
    /// file, and on failure warn once and keep the history in memory
    /// (ADR-0945 §7). A memory-only store has nothing to write.
    fn write_store(&mut self, write: impl FnOnce(&Path, &[String]) -> io::Result<()>) {
        let Store::File(path) = &self.store else {
            return;
        };
        if let Err(e) = write(path, &self.entries) {
            warn(path, "write", &e);
            self.store = Store::Memory;
        }
    }

    /// Record one submitted input (ADR-0945 §2): the trimmed, non-empty
    /// input, except the `.history` command itself. Appended to the file as
    /// it is entered, so a killed session keeps what it ran.
    pub(crate) fn record(&mut self, input: &str) {
        if matches!(self.store, Store::Off) || parse(input).is_some() {
            return;
        }
        let Some(entry) = history_entry(input) else {
            return;
        };
        self.push(entry.to_string());
        self.write_store(|path, _| append_line(path, entry));
    }

    /// `.history clear`: empty the list and truncate the file.
    fn clear(&mut self) {
        self.entries.clear();
        self.version += 1;
        self.write_store(write_all);
    }

    /// The exit step (ADR-1034): entries are appended as they are entered, so
    /// exit writes nothing to a file within its bound and only compacts one
    /// that has grown past [`COMPACT_ABOVE`] lines. A write failure warns once
    /// and the session stays in memory.
    pub(crate) fn persist(&mut self) {
        self.write_store(|path, _| compact_if_grown(path));
    }

    /// The entries, oldest first.
    #[cfg_attr(not(feature = "repl"), allow(dead_code))]
    pub(crate) fn entries(&self) -> &[String] {
        &self.entries
    }

    /// Changes whenever the list does.
    #[cfg_attr(not(feature = "repl"), allow(dead_code))]
    pub(crate) fn version(&self) -> u64 {
        self.version
    }

    /// The `.history [N] [TEXT]` listing: the last `count` entries that
    /// contain `filter`, oldest first, each keeping its position in the
    /// whole history (ADR-0945 §4).
    fn listing(&self, count: usize, filter: Option<&str>) -> String {
        let shown: Vec<(usize, &String)> = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| filter.is_none_or(|text| e.contains(text)))
            .collect();
        let skip = shown.len().saturating_sub(count);
        let mut out = String::new();
        for (index, entry) in shown.into_iter().skip(skip) {
            // An entry is trimmed and non-empty, so it has a first line.
            // A file-loaded entry is untrusted text: controls and format
            // marks print escaped, never raw to the terminal.
            let (first, rest) = entry.split_once('\n').unwrap_or((entry, ""));
            let first = relate_core::escape_unsafe_output(first);
            out.push_str(&format!("{:>3}  {first}\n", index + 1));
            for line in rest.lines() {
                let line = relate_core::escape_unsafe_output(line);
                out.push_str(&format!("     {line}\n"));
            }
        }
        out
    }
}

/// A parsed `.history` line.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum HistoryCommand {
    /// Print the last `count` entries, filtered by `filter`.
    List {
        count: usize,
        filter: Option<String>,
    },
    /// Drop every entry.
    Clear,
    /// A malformed argument: print [`USAGE`], exit 1.
    Usage,
}

/// History records completed, non-empty input as a single entry
/// (ADR-0945 §2).
fn history_entry(submitted: &str) -> Option<&str> {
    let trimmed = submitted.trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

/// Parse a statement as `.history` (ADR-0945 §1); `None` when it is not.
pub(crate) fn parse(stmt: &str) -> Option<HistoryCommand> {
    let rest = stmt.trim().strip_prefix(".history")?;
    if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let rest = rest.trim();
    if rest == "clear" {
        return Some(HistoryCommand::Clear);
    }
    let (first, tail) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    let (count, text) = if !first.is_empty() && first.bytes().all(|b| b.is_ascii_digit()) {
        match first.parse::<usize>() {
            Ok(n) if n > 0 => (n, tail.trim()),
            _ => return Some(HistoryCommand::Usage),
        }
    } else {
        (DEFAULT_COUNT, rest)
    };
    Some(HistoryCommand::List {
        count,
        filter: (!text.is_empty()).then(|| text.to_string()),
    })
}

/// Run a parsed command against the session's history. A non-interactive
/// run holds an [`SessionHistory::off`] list: nothing to list or clear.
pub(crate) fn run(command: HistoryCommand, history: &mut SessionHistory) -> i32 {
    match command {
        HistoryCommand::Usage => {
            crate::print_error(USAGE);
            1
        }
        HistoryCommand::Clear => {
            history.clear();
            0
        }
        HistoryCommand::List { count, filter } => {
            print!("{}", history.listing(count, filter.as_deref()));
            0
        }
    }
}

/// The history file for the default setting: the project's `.relate/history`
/// when the working directory holds a `.relate/` folder, else
/// `$HOME/.relate/history`.
fn default_path(cwd: Option<&Path>, home: Option<&Path>) -> Option<PathBuf> {
    if let Some(project) = cwd.map(|c| c.join(".relate")).filter(|p| p.is_dir()) {
        return Some(project.join("history"));
    }
    home.map(|h| h.join(".relate").join("history"))
}

/// One entry per line: a newline is written `\n` and a backslash `\\`.
fn escape(entry: &str) -> String {
    entry.replace('\\', "\\\\").replace('\n', "\\n")
}

fn unescape(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('\\') => out.push('\\'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// The one renderer of the history-file policy (ADR-0945 §7): a problem
/// with the file warns once and the history stays in memory.
fn warn(path: &Path, verb: &str, error: &io::Error) {
    crate::print_error(format!(
        "warning: could not {verb} the history file {}: {error}; keeping the history in memory",
        path.display()
    ));
}

/// Vet an existing history file before it is read or appended to: a symlink
/// is never followed (a committed `.relate/history` link could aim a write
/// at another file), a non-regular entry or a file past [`MAX_FILE_BYTES`]
/// is refused, and a more permissive mode is tightened to owner-only. A
/// missing file is fine (it is created); any other stat failure refuses the
/// file rather than assuming it is safe.
fn check_target(path: &Path) -> io::Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let refuse = |why: &str| Err(io::Error::new(io::ErrorKind::InvalidInput, why.to_string()));
    if meta.file_type().is_symlink() {
        return refuse("it is a symbolic link");
    }
    if !meta.is_file() {
        return refuse("it is not a regular file");
    }
    if meta.len() > MAX_FILE_BYTES {
        return refuse(&format!("it is larger than {MAX_FILE_BYTES} bytes"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o077 != 0 {
            fs::set_permissions(path, fs::Permissions::from_mode(FILE_MODE))?;
        }
    }
    Ok(())
}

/// The owner-only parent directory, made when it is missing.
fn ensure_private_parent(path: &Path) -> io::Result<()> {
    match path.parent().filter(|p| !p.as_os_str().is_empty()) {
        Some(parent) => create_private_dir(parent),
        None => Ok(()),
    }
}

/// Create the history directory owner-only (`0700`) when it has to be made.
fn create_private_dir(dir: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

/// Append one entry: the file is created owner-only (`0600`) through the
/// CLI's one private-creation step, and an existing file is appended to.
fn append_line(path: &Path, entry: &str) -> io::Result<()> {
    ensure_private_parent(path)?;
    check_target(path)?;
    let mut file = match create_exclusive(path, FILE_MODE) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            fs::OpenOptions::new().append(true).open(path)?
        }
        Err(e) => return Err(e),
    };
    writeln!(file, "{}", escape(entry))
}

/// Compact the file at exit when it holds more than [`COMPACT_ABOVE`] lines
/// (ADR-1034). The file is re-read here, never taken from the session's
/// start-up copy, so entries other sessions appended survive; the result is
/// what a reader would show (duplicates collapsed to the latest use, the most
/// recent [`MAX_ENTRIES`]) and is written atomically. A missing file has
/// nothing to compact.
fn compact_if_grown(path: &Path) -> io::Result<()> {
    check_target(path)?;
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let lines = || text.lines().filter(|l| !l.is_empty());
    if lines().count() <= COMPACT_ABOVE {
        return Ok(());
    }
    let mut list = SessionHistory::with_store(Store::Memory);
    for line in lines() {
        list.push(unescape(line));
    }
    write_all(path, &list.entries)
}

/// Rewrite the file with the list, atomically: a kill mid-write leaves the
/// old file, and a symlink at the path is replaced, never written through.
fn write_all(path: &Path, entries: &[String]) -> io::Result<()> {
    ensure_private_parent(path)?;
    let bytes: String = entries.iter().map(|e| escape(e) + "\n").collect();
    write_atomic(path, bytes.as_bytes(), FILE_MODE)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn memory() -> SessionHistory {
        SessionHistory::with_store(Store::Memory)
    }

    fn list(count: usize, filter: Option<&str>) -> HistoryCommand {
        HistoryCommand::List {
            count,
            filter: filter.map(str::to_string),
        }
    }

    #[test]
    fn parse_reads_every_form() {
        assert_eq!(parse(".history"), Some(list(5, None)));
        assert_eq!(parse(".history 3"), Some(list(3, None)));
        assert_eq!(parse(".history MATCH"), Some(list(5, Some("MATCH"))));
        assert_eq!(
            parse(".history 2 MATCH (n)"),
            Some(list(2, Some("MATCH (n)")))
        );
        assert_eq!(parse(".history clear"), Some(HistoryCommand::Clear));
        // `clear` is the verb only alone; with text it filters.
        assert_eq!(parse(".history clear x"), Some(list(5, Some("clear x"))));
        // A number is the count only as the first word.
        assert_eq!(parse(".history RETURN 1"), Some(list(5, Some("RETURN 1"))));
        assert_eq!(parse(".history 0"), Some(HistoryCommand::Usage));
        assert_eq!(
            parse(".history 99999999999999999999999"),
            Some(HistoryCommand::Usage)
        );
        assert_eq!(parse(".historyx"), None);
        assert_eq!(parse(".help"), None);
    }

    #[test]
    fn an_entry_is_the_trimmed_non_empty_input() {
        assert_eq!(history_entry("\n"), None);
        assert_eq!(history_entry("   \n"), None);
        assert_eq!(history_entry("RETURN 1;\n"), Some("RETURN 1;"));
        assert_eq!(
            history_entry("MATCH (n)\nRETURN n;\n"),
            Some("MATCH (n)\nRETURN n;")
        );
    }

    #[test]
    fn setting_parses_the_three_forms() {
        assert_eq!(
            HistorySetting::parse("in-memory"),
            Ok(HistorySetting::InMemory)
        );
        assert_eq!(
            HistorySetting::parse("disable"),
            Ok(HistorySetting::Disable)
        );
        assert_eq!(
            HistorySetting::parse("h.txt"),
            Ok(HistorySetting::Path("h.txt".into()))
        );
        assert!(HistorySetting::parse("").is_err());
    }

    #[test]
    fn a_repeated_entry_moves_to_the_end() {
        let mut h = memory();
        for input in ["RETURN 1;\n", "RETURN 2;\n", "RETURN 1;\n", "  \n"] {
            h.record(input);
        }
        assert_eq!(h.entries(), ["RETURN 2;", "RETURN 1;"]);
    }

    #[test]
    fn the_history_command_is_never_recorded() {
        let mut h = memory();
        for input in [".history", ".history 3", ".history clear", ".history x y"] {
            h.record(input);
        }
        assert!(h.entries().is_empty());
        h.record(".historyx");
        assert_eq!(h.entries(), [".historyx"]);
    }

    #[test]
    fn the_list_is_bounded() {
        let mut h = memory();
        for n in 0..MAX_ENTRIES + 5 {
            h.record(&format!("RETURN {n};"));
        }
        assert_eq!(h.entries().len(), MAX_ENTRIES);
        assert_eq!(h.entries()[0], "RETURN 5;");
    }

    #[test]
    fn listing_numbers_by_position_and_filters_before_limiting() {
        let mut h = memory();
        for input in [
            "RETURN 1;",
            "MATCH (n)\nRETURN n;",
            "RETURN 3;",
            "CREATE ();",
        ] {
            h.record(input);
        }
        assert_eq!(h.listing(2, None), "  3  RETURN 3;\n  4  CREATE ();\n");
        assert_eq!(
            h.listing(5, Some("RETURN")),
            "  1  RETURN 1;\n  2  MATCH (n)\n     RETURN n;\n  3  RETURN 3;\n"
        );
        // The filter applies first, then the count.
        assert_eq!(h.listing(1, Some("RETURN")), "  3  RETURN 3;\n");
        // Case-sensitive.
        assert_eq!(h.listing(5, Some("return")), "");
        assert_eq!(memory().listing(5, None), "");
    }

    #[test]
    fn clear_empties_the_list() {
        let mut h = memory();
        h.record("RETURN 1;");
        h.clear();
        assert!(h.entries().is_empty());
    }

    #[test]
    fn disabled_records_nothing() {
        let mut h = SessionHistory::open_at(&HistorySetting::Disable, None, None);
        h.record("RETURN 1;");
        assert!(h.entries().is_empty());
    }

    #[test]
    fn escape_round_trips_newlines_and_backslashes() {
        for entry in ["a\nb", "back\\slash", "tail\\", "\\n literal", "x\\\ny"] {
            assert!(!escape(entry).contains('\n'));
            assert_eq!(unescape(&escape(entry)), entry);
        }
    }

    #[test]
    fn the_file_persists_entries_across_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join("history");
        let setting = HistorySetting::Path(path.clone());
        let mut first = SessionHistory::open_at(&setting, None, None);
        first.record("RETURN 1;");
        first.record("MATCH (n)\nRETURN n;");
        first.record("RETURN 1;");
        // Appended as entered: the file holds the duplicate, and exit leaves
        // a file within its bound as it is (ADR-1034).
        let raw = fs::read_to_string(&path).unwrap();
        assert_eq!(raw, "RETURN 1;\nMATCH (n)\\nRETURN n;\nRETURN 1;\n");
        first.persist();
        assert_eq!(fs::read_to_string(&path).unwrap(), raw);

        let second = SessionHistory::open_at(&setting, None, None);
        assert_eq!(second.entries(), ["MATCH (n)\nRETURN n;", "RETURN 1;"]);
    }

    #[test]
    fn a_killed_session_keeps_the_duplicate_collapsed_on_the_next_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history");
        fs::write(&path, "A;\nB;\nA;\n").unwrap();
        let h = SessionHistory::open_at(&HistorySetting::Path(path), None, None);
        assert_eq!(h.entries(), ["B;", "A;"]);
    }

    #[test]
    fn two_sessions_both_keep_their_entries_at_exit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history");
        let setting = HistorySetting::Path(path.clone());
        let mut a = SessionHistory::open_at(&setting, None, None);
        let mut b = SessionHistory::open_at(&setting, None, None);
        a.record("A;");
        b.record("B;");
        a.persist();
        b.persist();
        let c = SessionHistory::open_at(&setting, None, None);
        assert_eq!(c.entries(), ["A;", "B;"]);
    }

    #[test]
    fn exit_compacts_a_file_past_twice_the_bound_from_a_fresh_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history");
        let setting = HistorySetting::Path(path.clone());
        let mut a = SessionHistory::open_at(&setting, None, None);
        // A line count past 2x the bound, with repeats of one entry.
        for i in 0..COMPACT_ABOVE {
            a.record(&format!("RETURN {};", i % 1500));
        }
        assert_eq!(
            fs::read_to_string(&path).unwrap().lines().count(),
            COMPACT_ABOVE
        );
        // Another session appends after `a` started; `a` never saw it.
        let mut b = SessionHistory::open_at(&setting, None, None);
        b.record("FROM_B;");
        a.record("FROM_A;");
        a.persist();
        let after = fs::read_to_string(&path).unwrap();
        assert_eq!(after.lines().count(), MAX_ENTRIES, "bounded and distinct");
        let reread = SessionHistory::open_at(&setting, None, None);
        let kept = reread.entries();
        assert_eq!(&kept[MAX_ENTRIES - 2..], ["FROM_B;", "FROM_A;"]);
        let distinct: std::collections::HashSet<_> = kept.iter().collect();
        assert_eq!(distinct.len(), MAX_ENTRIES);
    }

    #[test]
    fn exit_leaves_a_file_at_exactly_twice_the_bound_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history");
        let body: String = (0..COMPACT_ABOVE).map(|_| "A;\n").collect();
        fs::write(&path, &body).unwrap();
        let mut h = SessionHistory::open_at(&HistorySetting::Path(path.clone()), None, None);
        h.persist();
        assert_eq!(fs::read_to_string(&path).unwrap(), body);
    }

    #[test]
    fn clear_truncates_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history");
        let mut h = SessionHistory::open_at(&HistorySetting::Path(path.clone()), None, None);
        h.record("RETURN 1;");
        h.clear();
        assert_eq!(fs::read_to_string(&path).unwrap(), "");
    }

    #[cfg(unix)]
    #[test]
    fn the_file_and_a_made_directory_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join(".relate");
        let path = sub.join("history");
        let mut h = SessionHistory::open_at(&HistorySetting::Path(path.clone()), None, None);
        h.record("RETURN 1;");
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(&sub), 0o700);
    }

    #[test]
    fn an_unwritable_file_warns_and_the_session_carries_on() {
        let dir = tempfile::tempdir().unwrap();
        // The "file" is a directory: reading it fails, so memory only.
        let h =
            SessionHistory::open_at(&HistorySetting::Path(dir.path().to_path_buf()), None, None);
        assert!(matches!(h.store, Store::Memory));
        let mut h = h;
        h.record("RETURN 1;");
        assert_eq!(h.entries(), ["RETURN 1;"]);
    }

    #[test]
    fn the_env_ladder_decides_unset_blank_value_and_unreadable() {
        use std::env::VarError;
        assert_eq!(
            HistorySetting::from_raw(Err(VarError::NotPresent)),
            Ok(None)
        );
        assert_eq!(HistorySetting::from_raw(Ok(String::new())), Ok(None));
        assert_eq!(
            HistorySetting::from_raw(Ok("disable".into())),
            Ok(Some(HistorySetting::Disable))
        );
        assert!(HistorySetting::from_raw(Err(VarError::NotUnicode("x".into()))).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_history_file_is_never_followed() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        fs::write(&target, "keep\n").unwrap();
        let link = dir.path().join("history");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let mut h = SessionHistory::open_at(&HistorySetting::Path(link), None, None);
        assert!(matches!(h.store, Store::Memory));
        h.record("RETURN 1;");
        h.persist();
        assert_eq!(fs::read_to_string(&target).unwrap(), "keep\n");
    }

    #[cfg(unix)]
    #[test]
    fn a_loose_existing_file_is_tightened_and_a_blank_env_is_unset() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history");
        fs::write(&path, "A;\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let h = SessionHistory::open_at(&HistorySetting::Path(path.clone()), None, None);
        assert_eq!(h.entries(), ["A;"]);
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(HistorySetting::from_raw(Ok("  ".into())), Ok(None));
    }

    #[test]
    fn the_listing_escapes_terminal_controls() {
        let mut h = memory();
        h.record("RETURN '\u{1b}]0;x\u{7}';");
        let shown = h.listing(5, None);
        assert!(
            !shown.contains('\u{1b}') && !shown.contains('\u{7}'),
            "{shown:?}"
        );
        assert!(shown.contains("\\u{1b}"), "{shown:?}");
    }

    #[test]
    fn the_default_location_prefers_the_project_sidecar() {
        let cwd = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        assert_eq!(
            default_path(Some(cwd.path()), Some(home.path())),
            Some(home.path().join(".relate").join("history"))
        );
        fs::create_dir(cwd.path().join(".relate")).unwrap();
        assert_eq!(
            default_path(Some(cwd.path()), Some(home.path())),
            Some(cwd.path().join(".relate").join("history"))
        );
        assert_eq!(
            default_path(Some(cwd.path().join("none").as_path()), None),
            None
        );
    }
}
