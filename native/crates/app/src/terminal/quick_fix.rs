//! quickFix.ts, the builtin actions of terminalQuickFixBuiltinActions.ts and the matching of quickFixAddon.ts
//! `getQuickFixesForCommand` and terminalCommand.ts `getOutputMatch`: what a finished command's line and output
//! offer as fixes. Extension providers get their lines from `begin_lines_for_command` and match in the workbench.
use ghostty_vt::{Line, TermMode};
use regex::Regex;

use super::{FinishedCommand, TerminalInstance};

/// `ITerminalOutputMatcher`.
#[derive(Clone, Debug)]
pub struct OutputMatcher {
    pub line_matcher: Regex,
    pub anchor_bottom: bool,
    pub offset: i64,
    pub length: usize,
}

pub(crate) enum ExtensionLines {
    Ready(Vec<String>),
    All(CommandLines),
}

/// A zero-length top matcher keeps every logical line. Keep the range in the
/// command's coordinates so scrollback changes between reads move it with D.
pub(crate) struct CommandLines {
    cursor: LineCursor,
    end: i64,
    resize_generation: u64,
    display: Option<DisplayRead>,
}

#[derive(Clone)]
struct LineCursor {
    next: i64,
    line_start: i64,
    line: String,
    emitted: usize,
}

struct DisplayRead {
    generation: u64,
    /// Start of the mutable rows, including any wrapped prefix from history.
    retry: Option<LineCursor>,
}

pub(crate) struct LineBatch {
    start: usize,
    lines: Vec<String>,
    last: bool,
}

impl LineBatch {
    pub(crate) fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    /// A replay can overlap batches already received. Reject changed or missing
    /// lines before the matcher can see a mixture of two versions.
    pub(crate) fn append_to(self, output: &mut Vec<String>) -> Option<()> {
        let prior = output.get(self.start..)?;
        let overlap = prior.len().min(self.lines.len());
        if (self.last && prior.len() > overlap) || prior[..overlap] != self.lines[..overlap] {
            return None;
        }
        output.extend(self.lines.into_iter().skip(overlap));
        Some(())
    }
}

const WRAPPED_LINE_CELLS: usize = 4096;
const MAX_ROWS_PER_READ: usize = 40;

impl CommandLines {
    pub(crate) fn done(&self) -> bool {
        self.cursor.next >= self.end
    }

    /// Limit physical rows as well as cells. Even a single wrapped line can
    /// span the entire buffer, with only its prefix included in the result.
    pub(crate) fn read_batch(&mut self, instance: &TerminalInstance) -> Option<LineBatch> {
        if self.resize_generation != instance.term.resize_generation() {
            return None;
        }
        instance.quick_fix_row(Some(self.end))?;
        let generation = instance.term.write_generation();
        if let Some(display) = &mut self.display && display.generation != generation {
            // A write might just append a prompt. Recheck the live prefix once,
            // leaving all the immutable scrollback already sent to the matcher.
            self.cursor = display.retry.take()?;
            display.generation = generation;
        }
        let prefix = WRAPPED_LINE_CELLS / instance.term.columns().max(1);
        let cursor = &mut self.cursor;
        let mut stop = self.end.min(cursor.next.saturating_add(prefix.clamp(1, MAX_ROWS_PER_READ) as i64));
        if stop < self.end && self.display.is_none() {
            let first_active = instance.command_origin + instance.term.history_size() as i64;
            if cursor.next < first_active {
                // Read the whole mutable suffix in one turn whenever it fits.
                stop = stop.min(first_active);
            } else {
                self.display = Some(DisplayRead { generation, retry: Some(cursor.clone()) });
            }
        }
        let mut lines = Vec::new();
        while cursor.next < stop {
            let row = instance.command_row(Some(cursor.next))?;
            if cursor.next - cursor.line_start <= prefix as i64 {
                cursor.line.push_str(&instance.row_text(row));
            }
            cursor.next += 1;
            if cursor.next >= self.end || !instance.row_is_continuation(row + 1) {
                lines.push(std::mem::take(&mut cursor.line));
                cursor.line_start = cursor.next;
            }
        }
        let start = cursor.emitted;
        cursor.emitted += lines.len();
        Some(LineBatch { start, lines, last: self.done() })
    }
}

/// `ITerminalOutputMatch`: the match's groups (0 is the whole match), its named groups and the lines read.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OutputMatch {
    pub groups: Vec<Option<String>>,
    pub named: Vec<(String, String)>,
    pub lines: Vec<String>,
}

impl OutputMatch {
    pub fn from_captures(regex: &Regex, text: &str, lines: Vec<String>) -> Option<OutputMatch> {
        let captures = regex.captures(text)?;
        let groups = captures.iter().map(|group| group.map(|group| group.as_str().to_owned())).collect();
        let named = regex.capture_names().flatten().filter_map(|name| Some((name.to_owned(), captures.name(name)?.as_str().to_owned()))).collect();
        Some(OutputMatch { groups, named, lines })
    }

    fn group(&self, index: usize) -> Option<&str> {
        self.groups.get(index)?.as_deref()
    }

    fn named(&self, name: &str) -> Option<&str> {
        self.named.iter().find(|(key, _)| key == name).map(|(_, value)| value.as_str())
    }
}

/// `TerminalQuickFixType` with what each runs.
#[derive(Clone, Debug, PartialEq)]
pub enum Fix {
    /// Run: the command line, sent to the terminal (executed unless `shouldExecute` is false).
    Command { command: String, execute: bool },
    /// Open: a URI.
    Open(String),
    /// Free port: kill the process listening on the port.
    FreePort(String),
    /// A workbench command with its title.
    VscodeCommand { id: String, title: String },
}

#[derive(Clone, Debug, PartialEq)]
pub struct QuickFix {
    pub id: String,
    pub source: String,
    /// `kind: 'explain'`.
    pub explain: bool,
    pub fix: Fix,
}

impl QuickFix {
    /// The action's label: `Run: {0}`, `Open: {0}`, `Free port {0}` or the command's title.
    pub fn label(&self) -> String {
        match &self.fix {
            Fix::Command { command, .. } => crate::nls::localize_args("vs/workbench/contrib/terminalContrib/quickFix/browser/quickFixAddon#quickFix.command", "Run: {0}", &[command]),
            // `labelService.getUriLabel` for a file, the URI itself for a web link.
            Fix::Open(uri) => match crate::editor_history::file_path(uri) {
                Some(path) => crate::nls::localize_args("vs/workbench/contrib/terminalContrib/quickFix/browser/quickFixAddon#quickFix.opener", "Open: {0}", &[&path.to_string_lossy()]),
                None => crate::nls::localize_args("vs/workbench/contrib/terminalContrib/quickFix/browser/quickFixAddon#quickFix.opener", "Open: {0}", &[uri]),
            },
            Fix::FreePort(port) => crate::nls::localize_args("vs/workbench/contrib/terminalContrib/quickFix/browser/terminalQuickFixBuiltinActions#terminal.freePort", "Free port {0}", &[port]),
            Fix::VscodeCommand { title, .. } => title.clone(),
        }
    }

    /// `getQuickFixIcon`.
    pub fn icon(&self) -> &'static str {
        match &self.fix {
            _ if self.explain => "sparkle",
            Fix::Open(uri) if uri.starts_with("http://") || uri.starts_with("https://") => "link-external",
            Fix::Open(_) => "go-to-file",
            Fix::Command { .. } => "run",
            Fix::FreePort(_) => "debug-disconnect",
            Fix::VscodeCommand { .. } => "lightbulb",
        }
    }
}

/// The fixes in order, a command line or URI once (`commandQuickFixSet`, `openQuickFixSet`).
pub fn dedup(fixes: Vec<QuickFix>) -> Vec<QuickFix> {
    let mut kept: Vec<QuickFix> = Vec::new();
    for fix in fixes {
        let seen = kept.iter().any(|other| match (&other.fix, &fix.fix) {
            (Fix::Command { command: a, .. }, Fix::Command { command: b, .. }) => a == b,
            (Fix::Open(a), Fix::Open(b)) => a == b,
            _ => false,
        });
        if !seen {
            kept.push(fix);
        }
    }
    kept
}

/// `commandExitResult`: 'success' wants exit code 0, 'error' any other.
pub fn exit_result_matches(error: bool, exit_code: Option<i32>) -> bool {
    error != (exit_code == Some(0))
}

struct Builtin {
    id: &'static str,
    command_line: &'static str,
    line_matcher: &'static str,
    offset: i64,
    length: usize,
    error: bool,
    fixes: fn(&str, &OutputMatch) -> Vec<Fix>,
}

/// terminal.quickFix.contribution.ts registers these; the two pwsh feedback provider fixes are left out: they read
/// the line after the one matched from a match of one line, which never has it.
const BUILTINS: [Builtin; 6] = [
    Builtin { id: "Git Two Dashes", command_line: "git", line_matcher: r"error: did you mean `--(.+)` \(with two dashes\)\?", offset: 0, length: 2, error: true, fixes: git_two_dashes },
    Builtin { id: "Git Fast Forward Pull", command_line: "git", line_matcher: "and can be fast-forwarded", offset: 0, length: 8, error: false, fixes: |_, _| vec![Fix::Command { command: "git pull".into(), execute: true }] },
    Builtin { id: "Free Port", command_line: ".+", line_matcher: r"(?:address already in use (?:0\.0\.0\.0|127\.0\.0\.1|localhost|::):|Unable to bind [^ ]*:|can't listen on port |listen EADDRINUSE [^ ]*:)(?P<portNumber>\d{4,5})", offset: 0, length: 30, error: true, fixes: free_port },
    Builtin { id: "Git Similar", command_line: "git", line_matcher: "(?:(most similar commands? (is|are)))", offset: 0, length: 10, error: true, fixes: git_similar },
    Builtin { id: "Git Push Set Upstream", command_line: r"git\s+push", line_matcher: r"git push --set-upstream origin (?P<branchName>[^\s]+)", offset: 0, length: 8, error: true, fixes: git_push_set_upstream },
    Builtin { id: "Git Create Pr", command_line: r"git\s+push", line_matcher: r"remote:\s*(?P<link>https://github\.com/.+/.+/pull/new/.+)", offset: 4, length: 12, error: false, fixes: git_create_pr },
];

fn git_two_dashes(command_line: &str, output: &OutputMatch) -> Vec<Fix> {
    let Some(argument) = output.group(1) else { return Vec::new() };
    vec![Fix::Command { command: command_line.replacen(&format!(" -{argument}"), &format!(" --{argument}"), 1), execute: true }]
}

fn free_port(_: &str, output: &OutputMatch) -> Vec<Fix> {
    output.named("portNumber").map(|port| Fix::FreePort(port.to_owned())).into_iter().collect()
}

fn git_similar(command_line: &str, output: &OutputMatch) -> Vec<Fix> {
    let Some(matched) = output.group(0) else { return Vec::new() };
    let start = output.lines.iter().position(|line| line.contains(matched)).map_or(0, |index| index + 1);
    let subcommand = Regex::new(r"git\s+[^\s]+").expect("the pattern compiles");
    output.lines[start..]
        .iter()
        .map(|line| line.trim())
        .filter(|line| !line.is_empty())
        .map(|fixed| Fix::Command { command: subcommand.replacen(command_line, 1, regex::NoExpand(&format!("git {fixed}"))).into_owned(), execute: true })
        .collect()
}

fn git_push_set_upstream(_: &str, output: &OutputMatch) -> Vec<Fix> {
    let Some(branch) = output.named("branchName") else { return Vec::new() };
    vec![Fix::Command { command: format!("git push --set-upstream origin {branch}"), execute: true }]
}

fn git_create_pr(_: &str, output: &OutputMatch) -> Vec<Fix> {
    output.named("link").map(|link| Fix::Open(link.trim_end().to_owned())).into_iter().collect()
}

impl TerminalInstance {
    /// A height change can leave a marker beyond the buffer even when its
    /// logical row is still above the disposal floor.
    fn quick_fix_row(&self, marker: Option<i64>) -> Option<i64> {
        // Normal-buffer markers cannot identify a row of a full-screen application.
        if self.term.mode().contains(TermMode::ALT_SCREEN) {
            return None;
        }
        let row = self.command_row(marker)?;
        let count = self.term.history_size() + self.term.screen_lines();
        (0..count as i64).contains(&row).then_some(row)
    }

    pub(crate) fn quick_fix_command_is_live(&self, index: usize) -> bool {
        self.last_nonempty_command == Some(index) && self.commands.get(index).and_then(|command| self.quick_fix_row(command.end_line)).is_some()
    }

    /// quickFixAddon.ts registers the decoration at the cursor when fixes resolve.
    /// D still determines whether the command may receive or run those fixes.
    pub(crate) fn register_quick_fix_marker(&mut self, index: usize) -> bool {
        if !self.quick_fix_command_is_live(index) {
            return false;
        }
        self.quick_fix_marker = Some(self.command_origin + self.buffer_cursor().line);
        true
    }

    pub(crate) fn quick_fix_marker_row(&self) -> Option<i64> {
        self.quick_fix_row(self.quick_fix_marker)
    }

    /// The builtin fixes for a finished command, in registration order.
    pub fn builtin_quick_fixes(&self, command: &FinishedCommand) -> Vec<QuickFix> {
        let mut fixes = Vec::new();
        for builtin in &BUILTINS {
            if !exit_result_matches(builtin.error, command.exit_code) {
                continue;
            }
            let command_line = Regex::new(builtin.command_line).expect("builtin patterns compile");
            if !command_line.is_match(&command.command) {
                continue;
            }
            let matcher = OutputMatcher { line_matcher: Regex::new(builtin.line_matcher).expect("builtin patterns compile"), anchor_bottom: true, offset: builtin.offset, length: builtin.length };
            let Some(output) = self.output_match(command, &matcher) else { continue };
            for fix in (builtin.fixes)(&command.command, &output) {
                fixes.push(QuickFix { id: builtin.id.into(), source: "builtin".into(), explain: false, fix });
            }
        }
        fixes
    }

    /// terminalCommand.ts `getOutputMatch`: the output's lines from the anchor, each tested alone, until `length`
    /// lines are read; the first that matches gives the match.
    pub fn output_match(&self, command: &FinishedCommand, matcher: &OutputMatcher) -> Option<OutputMatch> {
        let lines = self.output_lines(command, matcher, matcher.anchor_bottom, matcher.length.max(1))?;
        let matches = |line: &&String| matcher.line_matcher.is_match(line);
        let text = if matcher.anchor_bottom { lines.iter().rfind(matches) } else { lines.iter().find(matches) }?.clone();
        OutputMatch::from_captures(&matcher.line_matcher, &text, lines)
    }

    /// commandDetectionCapability.ts `getLinesForCommand` pops the bottom line
    /// above the limit, but shifts the top one on equality after a push. Zero
    /// can never be equal there, so read the whole retained range in batches.
    pub(crate) fn begin_lines_for_command(&self, command: &FinishedCommand, matcher: &OutputMatcher) -> Option<ExtensionLines> {
        let limit = match (matcher.anchor_bottom, matcher.length) {
            (true, length) => length,
            (false, 0) => {
                let next = command.executed_line?.max(self.command_floor).saturating_add(matcher.offset.max(0));
                let end = command.end_line?;
                self.quick_fix_row(Some(end))?;
                let cursor = LineCursor { next, line_start: next, line: String::new(), emitted: 0 };
                return Some(ExtensionLines::All(CommandLines { cursor, end, resize_generation: self.term.resize_generation(), display: None }));
            }
            (false, length) => length - 1,
        };
        self.output_lines(command, matcher, !matcher.anchor_bottom, limit).map(ExtensionLines::Ready)
    }

    #[cfg(test)]
    pub(crate) fn lines_for_command(&self, command: &FinishedCommand, matcher: &OutputMatcher) -> Option<Vec<String>> {
        match self.begin_lines_for_command(command, matcher)? {
            ExtensionLines::Ready(lines) => Some(lines),
            ExtensionLines::All(mut reader) => {
                let mut lines = Vec::new();
                while !reader.done() {
                    reader.read_batch(self)?.append_to(&mut lines)?;
                }
                Some(lines)
            }
        }
    }

    /// Both matchers require C and a live D. If C fell off the top, begin at the
    /// first retained row, excluding rows later exposed by a larger history limit.
    fn output_lines(&self, command: &FinishedCommand, matcher: &OutputMatcher, from_bottom: bool, limit: usize) -> Option<Vec<String>> {
        let mut first = command.executed_line?.max(self.command_floor) - self.command_origin;
        let mut last = self.quick_fix_row(command.end_line)?;
        if matcher.anchor_bottom {
            last = last.saturating_sub(matcher.offset.max(0));
            if first <= last && first > self.command_floor - self.command_origin && self.row_is_continuation(first) {
                first -= 1;
            }
        } else {
            first = first.saturating_add(matcher.offset.max(0));
            last -= 1;
        }
        let mut lines = Vec::new();
        while first <= last && lines.len() < limit {
            if from_bottom {
                let mut start = last;
                while start > first && self.row_is_continuation(start) {
                    start -= 1;
                }
                lines.push(self.joined_rows(start, last));
                last = start - 1;
            } else {
                let mut end = first;
                while end < last && self.row_is_continuation(end + 1) {
                    end += 1;
                }
                lines.push(self.joined_rows(first, end));
                first = end + 1;
            }
        }
        if from_bottom {
            lines.reverse();
        }
        Some(lines)
    }

    /// xterm's `isWrapped`: the buffer line continues the one before it.
    fn row_is_continuation(&self, line: i64) -> bool {
        let history = self.term.history_size() as i64;
        let previous = line - 1 - history;
        if previous < -history || previous >= self.term.screen_lines() as i64 {
            return false;
        }
        self.term.wraps(Line(previous as i32))
    }

    /// `getXtermLineContent`: the rows' text, each trimmed at its end.
    fn joined_rows(&self, start: i64, end: i64) -> String {
        // terminalCommand.ts and commandDetectionCapability.ts cap the joined text, even when
        // a single wrapped line spans all of scrollback. Both endpoints are included.
        let end = end.min(start + (WRAPPED_LINE_CELLS / self.term.columns().max(1)) as i64);
        (start..=end).map(|line| self.row_text(line)).collect()
    }
}

#[cfg(test)]
mod tests {
    use ghostty_vt::Config;

    use super::*;
    use crate::terminal::{ShellLaunchConfig, colors};

    fn terminal() -> (TerminalInstance, colors::TerminalColors) {
        let app_root = std::path::Path::new(env!("VSCODE_SRC")).to_path_buf();
        let themes = exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
        let colors = colors::TerminalColors::new(&crate::theme::load_theme(&[themes], "Dark Modern").unwrap());
        let launch = ShellLaunchConfig { extension_pty: true, cwd: std::env::temp_dir(), ..Default::default() };
        let (instance, _) = TerminalInstance::new(1, launch, 80, 10, Config { scrolling_history: 100, ..Config::default() });
        (instance, colors)
    }

    fn run(output: &str, exit_code: i32, command: &str) -> TerminalInstance {
        let (mut instance, colors) = terminal();
        let output = output.replace('\n', "\r\n");
        instance.process(format!("\x1b]633;A\x07$ \x1b]633;B\x07{command}\r\n\x1b]633;E;{command}\x07\x1b]633;C\x07{output}\x1b]633;D;{exit_code}\x07").as_bytes(), &colors);
        instance
    }

    fn fixes(instance: &TerminalInstance) -> Vec<(String, String)> {
        instance.builtin_quick_fixes(instance.commands.last().unwrap()).into_iter().map(|fix| (fix.id.clone(), fix.label())).collect()
    }

    #[test]
    fn a_wrapped_quick_fix_line_reads_only_the_xterm_prefix() {
        let instance = run(&format!("{}\n", "x".repeat(80 * 60)), 1, "npm run x");
        let matcher = OutputMatcher { line_matcher: Regex::new("x").unwrap(), anchor_bottom: false, offset: 0, length: 2 };
        let command = &instance.commands[0];
        let lines = instance.lines_for_command(command, &matcher).unwrap();
        assert_eq!(lines, ["x".repeat(80 * (1 + 4096 / 80))]);
        let outside = OutputMatcher { offset: i64::MAX, ..matcher };
        assert!(instance.lines_for_command(command, &outside).unwrap().is_empty());
    }

    #[test]
    fn git_push_without_upstream_offers_set_upstream() {
        let output = "fatal: The current branch feat has no upstream branch.\nTo push the current branch and set the remote as upstream, use\n\n    git push --set-upstream origin feat\n\n";
        let instance = run(output, 128, "git push");
        assert_eq!(fixes(&instance), [("Git Push Set Upstream".to_owned(), "Run: git push --set-upstream origin feat".to_owned())]);
    }

    #[test]
    fn git_similar_offers_each_suggestion() {
        let output = "git: 'sttaus' is not a git command. See 'git --help'.\n\nThe most similar commands are\n\tstatus\n\tstash\n";
        let instance = run(output, 1, "git sttaus -s");
        assert_eq!(fixes(&instance), [("Git Similar".to_owned(), "Run: git status -s".to_owned()), ("Git Similar".to_owned(), "Run: git stash -s".to_owned())]);
    }

    #[test]
    fn a_port_in_use_offers_to_free_it_and_success_skips_error_fixes() {
        let instance = run("Error: listen EADDRINUSE: address already in use :::3000\n", 1, "node server.js");
        assert_eq!(fixes(&instance), [("Free Port".to_owned(), "Free port 3000".to_owned())]);
        let instance = run("Error: listen EADDRINUSE: address already in use :::3000\n", 0, "node server.js");
        assert!(fixes(&instance).is_empty());
    }

    const NODE_START: &str = "\x1b]633;A\x07$ \x1b]633;B\x07node server.js\r\n\x1b]633;E;node server.js\x07";
    const PORT_ERROR: &str = "Error: listen EADDRINUSE: address already in use :::3000";

    #[test]
    fn erasing_the_cursor_marker_hides_the_bulb_even_when_the_finish_survives() {
        let (mut instance, colors) = terminal();
        instance.process(format!("{NODE_START}\x1b]633;C\x07{PORT_ERROR}\r\n\x1b]633;D;1\x07").as_bytes(), &colors);
        instance.process(&b"\r\n".repeat(10), &colors);
        assert!(instance.register_quick_fix_marker(0));
        assert_eq!(instance.quick_fix_marker_row(), Some(12));
        instance.process(b"\x1b[2J", &colors);
        assert!(instance.quick_fix_command_is_live(0));
        assert_eq!(instance.quick_fix_marker_row(), None);
    }

    #[test]
    fn quick_fixes_use_the_retained_output_tail_after_c_scrolled_out_before_d() {
        let (mut instance, colors) = terminal();
        instance.process(format!("{NODE_START}\x1b]633;C\x07").as_bytes(), &colors);
        instance.process(&b"earlier\r\n".repeat(120), &colors);
        assert_eq!(instance.command_row(instance.current.executed_line), None);
        instance.process(format!("{PORT_ERROR}\r\n\x1b]633;D;1\x07").as_bytes(), &colors);
        assert_eq!(fixes(&instance), [("Free Port".to_owned(), "Free port 3000".to_owned())]);
        let matcher = OutputMatcher { line_matcher: Regex::new("EADDRINUSE").unwrap(), anchor_bottom: false, offset: 0, length: 3 };
        assert_eq!(instance.lines_for_command(&instance.commands[0], &matcher).unwrap(), ["earlier", PORT_ERROR]);

        instance.process(b"\x1b[2J", &colors);
        assert!(fixes(&instance).is_empty(), "D was erased");
        assert!(instance.lines_for_command(&instance.commands[0], &matcher).is_none());
    }

    #[test]
    fn an_absent_or_display_erased_c_cannot_match_unrelated_output() {
        let matcher = OutputMatcher { line_matcher: Regex::new("EADDRINUSE").unwrap(), anchor_bottom: true, offset: 0, length: 3 };
        for start in ["", "\x1b]633;C\x07\x1b[2J\x1b[H"] {
            let (mut instance, colors) = terminal();
            instance.process(format!("{NODE_START}{start}{PORT_ERROR}\r\n\x1b]633;D;1\x07").as_bytes(), &colors);
            let command = &instance.commands[0];
            assert!(instance.command_row(command.end_line).is_some());
            assert!(instance.output_match(command, &matcher).is_none());
            assert!(instance.lines_for_command(command, &matcher).is_none());
        }
    }

    #[test]
    fn lines_for_an_extension_matcher_keep_the_first_ones_read_upward() {
        // `getLinesForCommand` pops the bottom line once over `length`, so the top lines of the range stay.
        let instance = run("one\ntwo\nthree\n", 1, "npm run x");
        let matcher = OutputMatcher { line_matcher: Regex::new("x").unwrap(), anchor_bottom: true, offset: 1, length: 2 };
        assert_eq!(instance.lines_for_command(instance.commands.last().unwrap(), &matcher).unwrap(), ["one", "two"]);
    }

    #[test]
    fn a_top_anchored_zero_length_matcher_reads_every_output_line() {
        let instance = run("one\ntwo\nthree\n", 1, "npm run x");
        let matcher = OutputMatcher { line_matcher: Regex::new("two").unwrap(), anchor_bottom: false, offset: 0, length: 0 };
        let lines = instance.lines_for_command(&instance.commands[0], &matcher).unwrap();
        assert_eq!(lines, ["one", "two", "three"]);
        assert!(lines.iter().any(|line| matcher.line_matcher.is_match(line)));
        let bottom = OutputMatcher { anchor_bottom: true, ..matcher };
        assert!(instance.lines_for_command(&instance.commands[0], &bottom).unwrap().is_empty());
    }

    #[test]
    fn zero_length_top_matchers_keep_all_retained_lines_after_the_offset() {
        let output = (0..135).map(|i| format!("{i}\n")).collect::<String>();
        let instance = run(&output, 1, "npm run x");
        let command = &instance.commands[0];
        assert_eq!(instance.command_row(command.executed_line), None);
        let top = OutputMatcher { line_matcher: Regex::new(r"^27\n28\n").unwrap(), anchor_bottom: false, offset: 1, length: 0 };
        let lines = instance.lines_for_command(command, &top).unwrap();
        assert_eq!(lines, (27..135).map(|i| i.to_string()).collect::<Vec<_>>());
        assert!(top.line_matcher.is_match(&lines.join("\n")));
        let bottom = OutputMatcher { anchor_bottom: true, ..top.clone() };
        assert!(instance.lines_for_command(command, &bottom).unwrap().is_empty());
        assert!(instance.lines_for_command(command, &OutputMatcher { length: 1, ..top }).unwrap().is_empty());
        assert_eq!(instance.lines_for_command(command, &OutputMatcher { length: 1, ..bottom }).unwrap(), ["26"]);
    }

    #[test]
    fn zero_length_top_matchers_yield_inside_a_long_wrap_and_keep_its_prefix_once() {
        let instance = run(&format!("skip\n{}\nafter\n", "w".repeat(80 * 60)), 1, "npm run x");
        let matcher = OutputMatcher { line_matcher: Regex::new("after").unwrap(), anchor_bottom: false, offset: 1, length: 0 };
        let Some(ExtensionLines::All(mut reader)) = instance.begin_lines_for_command(&instance.commands[0], &matcher) else { panic!("expected incremental output") };
        let start = reader.cursor.next;
        assert!(reader.read_batch(&instance).unwrap().is_empty());
        assert_eq!(reader.cursor.next - start, 40);
        assert!(!reader.done());
        assert_eq!(reader.read_batch(&instance).unwrap().lines, ["w".repeat(80 * (1 + 4096 / 80)), "after".to_owned()]);
        assert!(reader.done());
    }

    #[test]
    fn zero_length_reads_follow_moved_rows_and_stop_if_unread_output_disappears() {
        let output = (0..100).map(|i| format!("{i}\n")).collect::<String>();
        let mut instance = run(&output, 1, "npm run x");
        let matcher = OutputMatcher { line_matcher: Regex::new("x").unwrap(), anchor_bottom: false, offset: 0, length: 0 };
        let Some(ExtensionLines::All(mut reader)) = instance.begin_lines_for_command(&instance.commands[0], &matcher) else { panic!("expected incremental output") };
        assert_eq!(reader.read_batch(&instance).unwrap().lines, (0..40).map(|i| i.to_string()).collect::<Vec<_>>());
        instance.configure(Config { scrolling_history: 80, ..Config::default() });
        assert_eq!(reader.read_batch(&instance).unwrap().lines, (40..80).map(|i| i.to_string()).collect::<Vec<_>>());
        instance.configure(Config { scrolling_history: 0, ..Config::default() });
        assert!(reader.read_batch(&instance).is_none());
    }

    fn read_on_a_tall_screen() -> (TerminalInstance, colors::TerminalColors, CommandLines, Vec<String>) {
        let (mut instance, colors) = terminal();
        assert!(instance.resize(80, 100));
        let output = (0..92).map(|i| format!("{i}\r\n")).collect::<String>();
        instance.process(format!("{NODE_START}\x1b]633;C\x07{output}\x1b]633;D;1\x07").as_bytes(), &colors);
        let matcher = OutputMatcher { line_matcher: Regex::new(r"\d+").unwrap(), anchor_bottom: false, offset: 0, length: 0 };
        let Some(ExtensionLines::All(mut reader)) = instance.begin_lines_for_command(&instance.commands[0], &matcher) else { panic!("expected incremental output") };
        let mut lines = Vec::new();
        reader.read_batch(&instance).unwrap().append_to(&mut lines).unwrap();
        assert_eq!(lines, (0..40).map(|i| i.to_string()).collect::<Vec<_>>());
        (instance, colors, reader, lines)
    }

    #[test]
    fn zero_length_reads_reject_mixed_output_after_an_in_place_rewrite() {
        let (mut instance, colors, mut reader, mut lines) = read_on_a_tall_screen();
        // Change a delivered row and an unread one, then return to the same D.
        instance.process(b"\x1b[2;1Hfirst\x1b[62;1Hlast\x1b[94;1H", &colors);
        assert_eq!(instance.row_text(1), "first");
        assert_eq!(instance.row_text(61), "last");
        assert_eq!(instance.command_row(instance.commands[0].end_line), Some(93));
        assert_eq!(instance.term.cursor().point.line, Line(93));
        assert!(reader.read_batch(&instance).unwrap().append_to(&mut lines).is_none());
    }

    #[test]
    fn zero_length_reads_recheck_a_live_prefix_once_after_an_unrelated_append() {
        let (mut instance, colors, mut reader, mut lines) = read_on_a_tall_screen();
        instance.process(b"$ prompt\r\n", &colors);
        reader.read_batch(&instance).unwrap().append_to(&mut lines).unwrap();
        assert_eq!(lines.len(), 40, "the recheck does not duplicate the prefix");
        while !reader.done() {
            reader.read_batch(&instance).unwrap().append_to(&mut lines).unwrap();
        }
        assert_eq!(lines, (0..92).map(|i| i.to_string()).collect::<Vec<_>>());

        let (mut instance, colors, mut reader, mut lines) = read_on_a_tall_screen();
        instance.process(b"$ ", &colors);
        reader.read_batch(&instance).unwrap().append_to(&mut lines).unwrap();
        instance.process(b"more", &colors);
        assert!(reader.read_batch(&instance).is_none(), "continued writes cannot cause unbounded retries");
    }

    #[test]
    fn zero_length_reads_keep_progress_through_history_while_the_prompt_appends() {
        let (mut instance, colors) = terminal();
        let output = (0..135).map(|i| format!("{i}\r\n")).collect::<String>();
        instance.process(format!("{NODE_START}\x1b]633;C\x07{output}\x1b]633;D;1\x07").as_bytes(), &colors);
        let matcher = OutputMatcher { line_matcher: Regex::new(r"\d+").unwrap(), anchor_bottom: false, offset: 1, length: 0 };
        let Some(ExtensionLines::All(mut reader)) = instance.begin_lines_for_command(&instance.commands[0], &matcher) else { panic!("expected incremental output") };
        let mut lines = Vec::new();
        for expected in [40, 80, 108] {
            reader.read_batch(&instance).unwrap().append_to(&mut lines).unwrap();
            assert_eq!(lines.len(), expected);
            if !reader.done() {
                instance.process(b"more\r\n", &colors);
            }
        }
        assert!(reader.done());
        assert_eq!(lines, (27..135).map(|i| i.to_string()).collect::<Vec<_>>());
    }

    #[test]
    fn a_height_change_cancels_the_read_and_rejects_a_finish_past_the_buffer() {
        let output = (0..135).map(|i| format!("{i}\n")).collect::<String>();
        let mut instance = run(&output, 1, "npm run x");
        let matcher = OutputMatcher { line_matcher: Regex::new(r"\d+").unwrap(), anchor_bottom: false, offset: 1, length: 0 };
        let Some(ExtensionLines::All(mut reader)) = instance.begin_lines_for_command(&instance.commands[0], &matcher) else { panic!("expected incremental output") };
        assert_eq!(reader.read_batch(&instance).unwrap().lines.len(), 40);
        assert!(instance.resize(80, 5));
        let command = &instance.commands[0];
        assert_eq!(instance.command_row(command.end_line), Some(109));
        assert_eq!(instance.term.history_size() + instance.term.screen_lines(), 105);
        assert!(reader.read_batch(&instance).is_none());
        assert!(instance.begin_lines_for_command(command, &matcher).is_none());
        let bounded = OutputMatcher { anchor_bottom: true, length: 10, ..matcher };
        assert!(instance.lines_for_command(command, &bounded).is_none());
        assert!(instance.output_match(command, &bounded).is_none());

        assert!(instance.resize(80, 10));
        assert!(instance.begin_lines_for_command(&instance.commands[0], &bounded).is_some());
        assert!(reader.read_batch(&instance).is_none(), "a second resize cannot restore the first batch's layout");
    }

    #[test]
    fn extension_line_limits_count_wrapped_rows_as_one_line_from_either_anchor() {
        let wrapped = "x".repeat(85);
        let instance = run(&format!("one\n{wrapped}\nthree\nfour\n"), 1, "npm run x");
        let bottom = OutputMatcher { line_matcher: Regex::new("x").unwrap(), anchor_bottom: true, offset: 1, length: 2 };
        let top = OutputMatcher { anchor_bottom: false, length: 3, ..bottom.clone() };
        assert_eq!(instance.lines_for_command(&instance.commands[0], &bottom).unwrap(), ["one", wrapped.as_str()]);
        assert_eq!(instance.lines_for_command(&instance.commands[0], &top).unwrap(), ["three", "four"]);
    }
}
