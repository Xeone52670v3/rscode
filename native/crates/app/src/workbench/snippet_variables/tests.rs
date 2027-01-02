use std::path::PathBuf;

use chrono::TimeZone;
use config::workspace::WorkspaceFolder;

use super::*;

fn variables<'a>(path: Option<&'a Path>, workspace: Option<&'a Workspace>) -> SnippetVariables<'a> {
    let now = Local.timestamp_millis_opt(1_713_184_496_007).unwrap();
    SnippetVariables { path, comments: Comments::default(), cursor_index: 0, workspace, now }
}

/// snippetVariables.test.ts 'Time-based snippet variables have deterministic millisecond and unix values'.
#[test]
fn time_variables_have_the_parts_of_the_local_time() {
    let now = Local.with_ymd_and_hms(2009, 2, 1, 3, 4, 5).unwrap() + chrono::Duration::milliseconds(7);
    let variables = SnippetVariables { now, ..variables(None, None) };
    let expected = [
        ("CURRENT_YEAR", "2009"),
        ("CURRENT_YEAR_SHORT", "09"),
        ("CURRENT_MONTH", "02"),
        ("CURRENT_DATE", "01"),
        ("CURRENT_HOUR", "03"),
        ("CURRENT_MINUTE", "04"),
        ("CURRENT_SECOND", "05"),
        ("CURRENT_MILLISECOND", "007"),
        ("CURRENT_DAY_NAME", "Sunday"),
        ("CURRENT_DAY_NAME_SHORT", "Sun"),
        ("CURRENT_MONTH_NAME", "February"),
        ("CURRENT_MONTH_NAME_SHORT", "Feb"),
    ];
    for (name, value) in expected {
        assert_eq!(variables.resolve(name).as_deref(), Some(value), "{name}");
    }
    assert_eq!(variables.resolve("CURRENT_SECONDS_UNIX"), Some(now.timestamp().to_string()));
    assert_eq!(variables.resolve("CURRENT_MILLISECONDS_UNIX"), Some(now.timestamp_millis().to_string()));
}

#[test]
fn day_and_month_names_come_from_the_language_pack() {
    let _pack = crate::nls::test_pack::set(serde_json::json!({
        "vs/editor/contrib/snippet/browser/snippetVariables": { "Sunday": "일요일", "SundayShort": "일", "February": "2월", "FebruaryShort": "2월" }
    }));
    let variables = SnippetVariables { now: Local.with_ymd_and_hms(2009, 2, 1, 3, 4, 5).unwrap(), ..variables(None, None) };
    let names = ["CURRENT_DAY_NAME", "CURRENT_DAY_NAME_SHORT", "CURRENT_MONTH_NAME", "CURRENT_MONTH_NAME_SHORT"].map(|name| variables.resolve(name).unwrap());
    assert_eq!(names, ["일요일", "일", "2월", "2월"]);
}

#[test]
fn the_timezone_offset_is_signed_hours_and_minutes() {
    let offsets = [0, 9 * 3600, 5 * 3600 + 1800, -(3 * 3600 + 1800), -8 * 3600].map(timezone_offset);
    assert_eq!(offsets, ["+00:00", "+09:00", "+05:30", "-03:30", "-08:00"]);
}

#[test]
fn the_timezone_name_is_the_zone_tz_names() {
    let zones = ["Asia/Kolkata", ":Asia/Kolkata", "KST-9", "/usr/share/zoneinfo/Asia/Kolkata", ":/etc/localtime", ""];
    let names = zones.map(|tz| zone_of_tz(tz, |zone| zone.ends_with("Asia/Kolkata")));
    assert_eq!(names, [Some("Asia/Kolkata".to_owned()), Some("Asia/Kolkata".to_owned()), None, None, None, None]);
}

/// `CommentBasedVariableResolver`: an empty token counts as none, each on its own.
#[test]
fn an_empty_block_comment_token_keeps_the_default() {
    let tokens = |block| ["BLOCK_COMMENT_START", "BLOCK_COMMENT_END"].map(|name| SnippetVariables { comments: Comments { block, ..Comments::default() }, ..variables(None, None) }.resolve(name));
    assert_eq!(tokens(Some(("", ""))), [None, None]);
    assert_eq!(tokens(Some(("#", ""))), [Some("#".to_owned()), None]);
}

/// snippetVariables.test.ts 'Add workspace name and folder variables for snippets #68261'.
#[cfg(not(windows))]
#[test]
fn workspace_variables_name_the_folder_or_the_workspace_file() {
    let names = |workspace: Option<&Workspace>| ["WORKSPACE_NAME", "WORKSPACE_FOLDER"].map(|name| variables(None, workspace).resolve(name));
    let found = |name: &str, folder: &str| [Some(name.to_owned()), Some(folder.to_owned())];
    assert_eq!(names(None), [None, None]);
    // The name in the workspace is not the one on disk.
    let folder = WorkspaceFolder::file(PathBuf::from("/code/folderName"), "Shown Name".into());
    let mut workspace = Workspace { file: None, folders: vec![folder], transient: false };
    assert_eq!(names(Some(&workspace)), found("folderName", "/code/folderName"));
    workspace.file = Some(PathBuf::from("/code/testWorkspace.code-workspace"));
    assert_eq!(names(Some(&workspace)), found("testWorkspace", "/code"));
    workspace.file = Some(PathBuf::from("/testWorkspace.code-workspace"));
    assert_eq!(names(Some(&workspace)), found("testWorkspace", "/"));
}

/// snippetVariables.test.ts 'editor variables, file/dir' and 'Add RELATIVE_FILEPATH snippet variable #114208'.
#[cfg(not(windows))]
#[test]
fn file_variables_are_relative_to_the_workspace_folder() {
    let names = |path: &str, workspace: Option<&Workspace>| ["TM_DIRECTORY_BASE", "RELATIVE_FILEPATH"].map(|name| variables(Some(Path::new(path)), workspace).resolve(name).unwrap());
    let workspace = Workspace::folder(PathBuf::from("/foo"));
    assert_eq!(names("/foo/files/text.txt", None), ["files", "/foo/files/text.txt"]);
    assert_eq!(names("/foo/files/text.txt", Some(&workspace)), ["files", "files/text.txt"]);
    assert_eq!(names("/bar/text.txt", Some(&workspace)), ["bar", "/bar/text.txt"]);
    assert_eq!(names("Untitled-1", Some(&workspace)), ["", "Untitled-1"]);
}

#[test]
fn random_values_have_their_length_and_change() {
    let variables = variables(None, None);
    let digits = |name: &str, radix: u32| {
        let value = variables.resolve(name).unwrap();
        assert!(value.len() == 6 && value.chars().all(|digit| digit.is_digit(radix)), "{name}: {value}");
    };
    digits("RANDOM", 10);
    digits("RANDOM_HEX", 16);
    let uuids = [(); 2].map(|()| variables.resolve("UUID").unwrap());
    assert_eq!(uuids[0].len(), 36);
    assert_ne!(uuids[0], uuids[1]);
}
