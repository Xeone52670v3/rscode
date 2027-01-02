//! terminalInstance.ts `TerminalLabelComputer` for `terminal.integrated.tabs.title` and
//! `terminal.integrated.tabs.description`, with labels.ts `template`.

use std::path::Path;

/// What `computeLabel` knows of one terminal.
pub struct LabelInput<'a> {
    pub process: &'a str,
    pub sequence: Option<&'a str>,
    /// `instance.cwd`; `None` until the cwd is detected.
    pub cwd: Option<&'a str>,
    pub user_home: &'a str,
    /// `instance.workspaceFolder`: the folder holding the launch cwd, else the last active one.
    pub workspace_folder: Option<&'a Path>,
    /// `instance.workspaceFolder.name`: the configured name, which `${workspaceFolderName}` shows.
    pub workspace_folder_name: Option<&'a str>,
    pub multi_root: bool,
    /// `type === 'Task'`.
    pub task: bool,
    pub shell_type: Option<&'a str>,
}

/// `computeLabel(instance, tabs.description, TerminalLabelType.Description)`. Cwd detection is always on: the port
/// reads the pty's cwd as `NaiveCwdDetection` does.
pub fn description(template: &str, separator: &str, input: &LabelInput) -> String {
    compute_label(template, separator, input, false, None)
}

/// `computeLabel(instance, tabs.title, TerminalLabelType.Title)`: a static title (the name the user or the launch
/// config gave) wins over the template, and an empty template or label falls back to the process name.
pub fn title(template: &str, separator: &str, input: &LabelInput, static_title: Option<&str>) -> String {
    compute_label(template, separator, input, true, static_title)
}

/// A drive or UNC path, whose separators include the backslash a Unix name may hold.
fn is_windows_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    path.starts_with("\\\\") || (bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && matches!(bytes[2], b'/' | b'\\'))
}

fn compute_label(template: &str, separator: &str, input: &LabelInput, is_title: bool, static_title: Option<&str>) -> String {
    // An explicit name wins even over a blank template, exactly as accepted: stripping its tabs or line
    // breaks would silently substitute the process name for a name made only of them. An empty name is no
    // name: terminalInstance.ts `computeLabel` applies the template when `staticTitle` is empty.
    if is_title && let Some(static_title) = static_title.filter(|title| !title.is_empty()) {
        return static_title.to_owned();
    }
    if template.trim().is_empty() {
        return if is_title { input.process.to_owned() } else { String::new() };
    }
    let mut cwd = input.cwd.unwrap_or_default().to_owned();
    // labels.ts `tildify` leaves Windows paths unchanged, exact home included.
    if !is_windows_path(&cwd) && !input.user_home.is_empty() && cwd == input.user_home {
        cwd = "~".into();
    } else if !is_windows_path(&cwd) && let Some(rest) = cwd.strip_prefix(input.user_home).filter(|rest| {
        // A backslash is a filename character on Unix, so only a Windows home ends at one: /tmp/alice\project
        // sits beside HOME /tmp/alice, not inside it.
        !input.user_home.is_empty() && (rest.starts_with('/') || (is_windows_path(input.user_home) && rest.starts_with('\\')))
    }) {
        cwd = format!("~{rest}");
    }
    let mut cwd_folder = String::new();
    // Only a template naming `${cwdFolder}` pays for the folder comparison, and a multi-root workspace or an
    // equal path needs no filesystem access at all: rendering a `${process}` title does no I/O.
    if template.contains("${cwdFolder}") && let Some(detected) = input.cwd.filter(|_| !cwd.is_empty() && (!input.task || is_title)) {
        // Case-insensitive only where the disk is: macOS has no PathCaseSensitive and Windows paths fold case,
        // but on Linux /home/u/Proj and /home/u/proj are different folders. Both sides resolve symlinks: the
        // pty's cwd is the real path (/private/tmp) where the shell's `$PWD` and the folder keep the link (/tmp).
        let same = |a: &str, b: &str| if cfg!(target_os = "linux") { a == b } else { a.eq_ignore_ascii_case(b) };
        let real = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_owned()).to_string_lossy().into_owned();
        let differs = !input.multi_root
            && input.workspace_folder.is_some_and(|folder| !same(&folder.to_string_lossy(), detected) && !same(&real(folder), &real(Path::new(detected))));
        if input.multi_root || differs {
            // A Windows cwd separates with backslashes, which a `/` split would keep whole; a Unix cwd keeps
            // backslashes inside a folder name.
            cwd_folder = if is_windows_path(&cwd) {
                cwd.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next().unwrap_or_default().to_owned()
            } else {
                cwd.trim_end_matches('/').rsplit('/').next().unwrap_or_default().to_owned()
            };
        }
    }
    let workspace_folder = input.workspace_folder.and_then(Path::file_name).map(|name| name.to_string_lossy().into_owned());
    let task = input.task.then(|| crate::nls::localize_key(Some("vs/workbench/contrib/terminal/common/terminalStrings#task"), "Task"));
    let values = [
        ("cwd", Some(cwd.as_str())),
        ("cwdFolder", Some(cwd_folder.as_str())),
        ("workspaceFolder", workspace_folder.as_deref()),
        ("workspaceFolderName", input.workspace_folder_name.filter(|name| !name.is_empty()).or(workspace_folder.as_deref())),
        ("process", Some(input.process)),
        ("sequence", input.sequence),
        ("task", task.as_deref()),
        ("shellType", input.shell_type),
    ];
    let label = template_label(template.trim(), separator, &values).replace(['\n', '\r', '\t'], "").trim().to_owned();
    if label.is_empty() && is_title { input.process.to_owned() } else { label }
}

#[derive(PartialEq)]
enum Segment {
    Text,
    Variable,
    Separator,
}

/// labels.ts `template`: `${name}` takes its value, `${separator}` stays only between two non-empty parts.
pub fn template_label(template: &str, separator: &str, values: &[(&str, Option<&str>)]) -> String {
    let mut segments: Vec<(String, Segment)> = Vec::new();
    let mut in_variable = false;
    let mut current = String::new();
    for char in template.chars() {
        if char == '$' || (in_variable && char == '{') {
            if !current.is_empty() {
                segments.push((std::mem::take(&mut current), Segment::Text));
            }
            current.clear();
            in_variable = true;
        } else if char == '}' && in_variable {
            if current == "separator" {
                if segments.last().is_none_or(|(_, kind)| *kind != Segment::Separator) {
                    segments.push((separator.to_owned(), Segment::Separator));
                }
            } else if let Some(value) = values.iter().find(|(name, _)| *name == current).and_then(|(_, value)| *value).filter(|value| !value.is_empty()) {
                segments.push((value.to_owned(), Segment::Variable));
            }
            current.clear();
            in_variable = false;
        } else {
            current.push(char);
        }
    }
    if !current.is_empty() && !in_variable {
        segments.push((current, Segment::Text));
    }
    let mut label = String::new();
    for (index, (value, kind)) in segments.iter().enumerate() {
        let filled = |segment: Option<&(String, Segment)>| segment.is_some_and(|(value, kind)| *kind != Segment::Separator && !value.is_empty());
        if *kind == Segment::Separator && !(index > 0 && filled(segments.get(index - 1)) && filled(segments.get(index + 1))) {
            continue;
        }
        label.push_str(value);
    }
    label
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{LabelInput, description, template_label, title};

    const DEFAULT: &str = "${task}${separator}${local}${separator}${host}${separator}${cwdFolder}";

    fn input<'a>(cwd: Option<&'a str>, folder: Option<&'a Path>) -> LabelInput<'a> {
        LabelInput { process: "fish", sequence: None, cwd, user_home: "/Users/a", workspace_folder: folder, workspace_folder_name: None, multi_root: false, task: false, shell_type: None }
    }

    #[test]
    fn the_cwd_folder_shows_only_away_from_the_workspace_folder() {
        let folder = Path::new("/Users/a/project");
        assert_eq!(description(DEFAULT, " - ", &input(Some("/Users/a/project/docs"), Some(folder))), "docs");
        // A case-only difference is the same folder on macOS and Windows, a different one on Linux.
        assert_eq!(description(DEFAULT, " - ", &input(Some("/Users/a/Project"), Some(folder))), if cfg!(target_os = "linux") { "Project" } else { "" });
        assert_eq!(description(DEFAULT, " - ", &input(Some("/Users/a"), Some(folder))), "~");
        assert_eq!(description(DEFAULT, " - ", &input(Some("/tmp/x"), None)), "", "no workspace folder, single root");
        assert_eq!(description(DEFAULT, " - ", &LabelInput { multi_root: true, ..input(Some("/Users/a/project"), Some(folder)) }), "project");
        assert_eq!(description(DEFAULT, " - ", &LabelInput { task: true, ..input(Some("/tmp/x"), Some(folder)) }), "Task");
        #[cfg(target_os = "macos")]
        assert_eq!(description(DEFAULT, " - ", &input(Some("/private/tmp"), Some(Path::new("/tmp")))), "", "macOS /tmp links to the pty's /private/tmp");
    }

    #[test]
    fn the_title_template_resolves_the_cwd_and_a_static_title_wins() {
        let folder = Path::new("/Users/a/project");
        let away = input(Some("/Users/a/project/docs"), Some(folder));
        assert_eq!(title("${cwdFolder}", " - ", &away, None), "docs");
        assert_eq!(title("${process}${separator}${cwdFolder}", " - ", &away, None), "fish - docs");
        assert_eq!(title("${cwd}", " - ", &away, None), "~/project/docs");
        assert_eq!(title("${cwdFolder}", " - ", &away, Some("renamed")), "renamed", "a static title wins over the template");
        assert_eq!(title("", " - ", &away, None), "fish", "an empty template falls back to the process");
        assert_eq!(title("", " - ", &away, Some("renamed")), "renamed", "a static title wins over an empty template");
        assert_eq!(title("  ", " - ", &away, Some("renamed")), "renamed", "a static title wins over a blank template");
        assert_eq!(title("${process}", " - ", &away, Some("\t\n")), "\t\n", "an explicit name of tabs and line breaks is kept as accepted");
        assert_eq!(title("${cwdFolder}", " - ", &away, Some("")), "docs", "an empty launch name lets the template apply");
        assert_eq!(title("", " - ", &away, Some("")), "fish", "an empty name and an empty template fall back to the process");
        let beside_home = LabelInput { user_home: "/tmp/alice", multi_root: true, ..input(Some(r"/tmp/alice\project"), Some(folder)) };
        assert_eq!(title("${cwd}", " - ", &beside_home, None), r"/tmp/alice\project", "a backslash is a Unix filename character, not a home boundary");
        assert_eq!(title("${cwdFolder}", " - ", &beside_home, None), r"alice\project", "a Unix folder name keeps its backslash");
        assert_eq!(title("${cwdFolder}", " - ", &input(Some("/Users/a/project"), Some(folder)), None), "fish", "an empty label falls back to the process");
        assert_eq!(title("${cwdFolder}", " - ", &LabelInput { task: true, ..input(Some("/Users/a/project/docs"), Some(folder)) }, None), "docs", "a feature terminal still titles by its cwd");
        let windows = LabelInput { user_home: r"C:\Users\a", multi_root: true, ..input(Some(r"C:\work\project\docs"), Some(Path::new(r"C:\work\project"))) };
        assert_eq!(title("${cwdFolder}", " - ", &windows, None), "docs", "a Windows cwd splits on backslashes");
        assert_eq!(title("${cwdFolder}", " - ", &LabelInput { cwd: Some(r"C:\work\project\docs\"), ..windows }, None), "docs", "a trailing separator names no empty folder");
        let windows_home = LabelInput { cwd: Some(r"C:\Users\a\project\docs"), ..windows };
        assert_eq!(title("${cwd}", " - ", &windows_home, None), r"C:\Users\a\project\docs", "a Windows cwd is not tildified");
        assert_eq!(title("${cwdFolder}", " - ", &windows_home, None), "docs", "cwdFolder still splits a Windows cwd under HOME");
        assert_eq!(title("${cwd}", " - ", &LabelInput { cwd: Some(r"C:\Users\a"), ..windows }, None), r"C:\Users\a", "the exact Windows home is not tildified");
        let named = LabelInput { workspace_folder_name: Some("API"), ..input(Some("/src/test"), Some(Path::new("/src/test"))) };
        assert_eq!(title("${workspaceFolderName}", " - ", &named, None), "API", "the configured folder name wins over the basename");
        assert_eq!(title("${workspaceFolder}", " - ", &named, None), "test");
    }

    #[test]
    fn separators_need_a_value_on_both_sides() {
        let values = [("a", Some("1")), ("b", Some("")), ("c", Some("3"))];
        assert_eq!(template_label("${a}${separator}${b}${separator}${c}", " - ", &values), "1 - 3");
        assert_eq!(template_label("${separator}${a}${separator}", " - ", &values), "1");
        assert_eq!(template_label("x ${c} y", " - ", &values), "x 3 y");
    }
}
