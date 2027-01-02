//! snippetVariables.ts: the snippet variables that do not come from the text at the cursor, which are the same in an
//! editor and in an input: the cursor's number, the file's folder and relative path, the comment tokens, the time, the
//! workspace and the random values.

use std::path::{MAIN_SEPARATOR_STR, Path};

use chrono::{DateTime, Datelike, Local, Timelike};
use config::workspace::Workspace;

use crate::languages::Comments;
use crate::quick_input::{normalize_drive_letter, path_label_without_prefix};

pub(super) struct SnippetVariables<'a> {
    /// The model's `uri.fsPath`.
    pub path: Option<&'a Path>,
    /// The comment tokens of the language at the start of the selection.
    pub comments: Comments<'a>,
    /// The index of the selection among the ones the snippet is inserted at.
    pub cursor_index: usize,
    pub workspace: Option<&'a Workspace>,
    /// One time for the whole insert, so its variables agree (`TimeBasedVariableResolver._date`).
    pub now: DateTime<Local>,
}

impl SnippetVariables<'_> {
    /// `None` leaves the variable its default.
    pub fn resolve(&self, name: &str) -> Option<String> {
        let now = &self.now;
        Some(match name {
            // `SelectionBasedVariableResolver`
            "CURSOR_INDEX" => self.cursor_index.to_string(),
            "CURSOR_NUMBER" => (self.cursor_index + 1).to_string(),
            // `ModelBasedVariableResolver`
            "TM_DIRECTORY_BASE" => self.path?.parent().and_then(Path::file_name).unwrap_or_default().to_string_lossy().into_owned(),
            "RELATIVE_FILEPATH" => path_label_without_prefix(self.path?, self.workspace, true, MAIN_SEPARATOR_STR),
            // `CommentBasedVariableResolver`
            "LINE_COMMENT" => self.comments.line?.to_owned(),
            "BLOCK_COMMENT_START" => self.comments.block.map(|(start, _)| start).filter(|token| !token.is_empty())?.to_owned(),
            "BLOCK_COMMENT_END" => self.comments.block.map(|(_, end)| end).filter(|token| !token.is_empty())?.to_owned(),
            // `TimeBasedVariableResolver`
            "CURRENT_YEAR" => now.year().to_string(),
            "CURRENT_YEAR_SHORT" => format!("{:02}", now.year() % 100),
            "CURRENT_MONTH" => format!("{:02}", now.month()),
            "CURRENT_DATE" => format!("{:02}", now.day()),
            "CURRENT_HOUR" => format!("{:02}", now.hour()),
            "CURRENT_MINUTE" => format!("{:02}", now.minute()),
            "CURRENT_SECOND" => format!("{:02}", now.second()),
            "CURRENT_MILLISECOND" => format!("{:03}", now.timestamp_subsec_millis()),
            "CURRENT_DAY_NAME" => localized(DAY_NAMES[now.weekday().num_days_from_sunday() as usize], ""),
            "CURRENT_DAY_NAME_SHORT" => localized(DAY_NAMES[now.weekday().num_days_from_sunday() as usize], "Short"),
            "CURRENT_MONTH_NAME" => localized(MONTH_NAMES[now.month0() as usize], ""),
            "CURRENT_MONTH_NAME_SHORT" => localized(MONTH_NAMES[now.month0() as usize], "Short"),
            "CURRENT_SECONDS_UNIX" => now.timestamp().to_string(),
            "CURRENT_MILLISECONDS_UNIX" => now.timestamp_millis().to_string(),
            "CURRENT_TIMEZONE_OFFSET" => timezone_offset(now.offset().local_minus_utc()),
            "CURRENT_TIMEZONE_NAME" => timezone_name()?,
            // `WorkspaceBasedVariableResolver`
            "WORKSPACE_NAME" => workspace_name(self.workspace?)?,
            "WORKSPACE_FOLDER" => workspace_folder(self.workspace?)?,
            // `RandomBasedVariableResolver`
            "RANDOM" => format!("{:06}", random()? % 1_000_000),
            "RANDOM_HEX" => format!("{:06x}", random()? % 0x100_0000),
            "UUID" => crate::debug::generate_uuid(),
            _ => return None,
        })
    }
}

/// The names from Sunday on, as `Date.getDay` counts.
const DAY_NAMES: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
const MONTH_NAMES: [&str; 12] = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];

/// `nls.localize('Sunday', "Sunday")`, or with `suffix` "Short" `nls.localize('SundayShort', "Sun")`: every short name
/// is the first three letters.
fn localized(name: &str, suffix: &str) -> String {
    let english = if suffix.is_empty() { name } else { &name[..3] };
    crate::nls::localize_key(Some(&format!("vs/editor/contrib/snippet/browser/snippetVariables#{name}{suffix}")), english).into_owned()
}

/// `CURRENT_TIMEZONE_OFFSET`: `+HH:MM` east of UTC, UTC itself included, `-HH:MM` west of it.
fn timezone_offset(seconds_east: i32) -> String {
    let minutes = seconds_east.abs() / 60;
    format!("{}{:02}:{:02}", if seconds_east < 0 { '-' } else { '+' }, minutes / 60, minutes % 60)
}

/// `Intl.DateTimeFormat().resolvedOptions().timeZone`: the zone `TZ` names, else the system's. chrono takes the offset
/// from `TZ` too, but not on Windows.
fn timezone_name() -> Option<String> {
    match std::env::var("TZ") {
        Ok(tz) if cfg!(unix) => zone_of_tz(&tz, |zone| ZONE_INFO_FOLDERS.iter().any(|folder| Path::new(folder).join(zone).is_file())),
        _ => iana_time_zone::get_timezone().ok(),
    }
}

/// Where chrono looks up the zone in `TZ`.
const ZONE_INFO_FOLDERS: [&str; 4] = ["/usr/share/zoneinfo", "/share/zoneinfo", "/etc/zoneinfo", "/usr/share/lib/zoneinfo"];

/// The IANA name in a `TZ` value. A path or a rule (`KST-9`) has none, and `Intl` then answers `undefined`.
fn zone_of_tz(tz: &str, is_zone: impl Fn(&str) -> bool) -> Option<String> {
    let zone = tz.strip_prefix(':').unwrap_or(tz);
    (!zone.starts_with('/') && is_zone(zone)).then(|| zone.to_owned())
}

/// `_resolveWorkspaceName`: the folder's name on disk, or the workspace file's name without `.code-workspace`; `None`
/// in an empty window.
fn workspace_name(workspace: &Workspace) -> Option<String> {
    let Some(file) = &workspace.file else {
        let folder = single_folder(workspace)?;
        return Some(folder.file_name().unwrap_or_default().to_string_lossy().into_owned());
    };
    let name = file.file_name()?.to_string_lossy();
    Some(name.strip_suffix(".code-workspace").unwrap_or(&name).to_owned())
}

/// `_resoveWorkspacePath`: the folder, or the folder of the workspace file.
fn workspace_folder(workspace: &Workspace) -> Option<String> {
    let folder = match &workspace.file {
        Some(file) => file.parent()?,
        None => single_folder(workspace)?,
    };
    Some(normalize_drive_letter(&folder.to_string_lossy()))
}

/// `toWorkspaceIdentifier` without a workspace file: a window of one folder has an identifier, any other is empty.
fn single_folder(workspace: &Workspace) -> Option<&Path> {
    match workspace.folders.as_slice() {
        [folder] => Some(folder.fs_path()),
        _ => None,
    }
}

fn random() -> Option<u32> {
    getrandom::u32().ok()
}

#[cfg(test)]
mod tests;
