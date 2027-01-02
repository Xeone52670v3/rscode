use std::path::Path;

use serde_json::{Value, json};

use super::*;
use crate::editor::utf16_column;

/// xorshift: the same cases in every run.
struct Random(u64);

impl Random {
    fn below(&mut self, end: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % end as u64) as usize
    }

    fn text(&mut self, parts: &[&str], count: usize) -> String {
        (0..count).map(|_| parts[self.below(parts.len())]).collect()
    }
}

fn one_line(line: usize, start: usize, end: usize) -> SearchRange {
    SearchRange { start_line: line, start_column: start, end_line: line, end_column: end }
}

/// `new TextSearchMatch(preview, range)`: the preview line holds the match at the range's columns.
fn text_search_match(preview: &str, range: SearchRange) -> Value {
    let preview_range = one_line(0, range.start_column, range.end_column);
    let json_range = |range: SearchRange| json!({ "startLineNumber": range.start_line, "startColumn": range.start_column, "endLineNumber": range.end_line, "endColumn": range.end_column });
    json!({ "previewText": preview, "rangeLocations": [{ "preview": json_range(preview_range), "source": json_range(range) }] })
}

fn pattern(replace: &str, search: &str, is_reg_exp: bool) -> ReplacePattern {
    ReplacePattern::new(replace, &PatternInfo { pattern: search, is_reg_exp, is_case_sensitive: false, is_word_match: false })
}

fn case_sensitive(replace: &str, search: &str) -> ReplacePattern {
    ReplacePattern::new(replace, &PatternInfo { pattern: search, is_reg_exp: true, is_case_sensitive: true, is_word_match: false })
}

#[test]
fn line_match() {
    let line_match = Match::new(vec!["0 foo bar".to_string()], one_line(0, 2, 5), one_line(1, 0, 5));
    assert_eq!(line_match.text(), "0 foo bar");
    assert_eq!(line_match.range, one_line(1, 0, 5));
    assert_eq!(line_match.full_match_text(false), "foo");
    assert_eq!(line_match.full_match_text(true), "0 foo bar");
}

#[test]
fn line_match_remove() {
    let mut result = SearchResult::default();
    result.add(0, Path::new("/folder/file.txt"), &[text_search_match("foo bar", one_line(1, 0, 3))]);
    result.remove_match(0, 0);
    assert!(result.is_empty());
}

#[test]
fn adding_a_raw_match_adds_a_file_match_with_line_matches() {
    let mut result = SearchResult::default();
    let mut grouped = text_search_match("preview 1", one_line(1, 1, 4));
    grouped["rangeLocations"].as_array_mut().unwrap().push(text_search_match("preview 1", one_line(1, 4, 9))["rangeLocations"][0].clone());
    result.add(0, Path::new("/root/1"), &[grouped, text_search_match("preview 2", one_line(1, 0, 1))]);
    assert_eq!(result.count(), 3);
    assert_eq!(result.files.len(), 1);
    let matches = &result.files[0].matches;
    assert!(std::ptr::eq(matches[1].text(), matches[2].text()));
    let summary: Vec<(&str, SearchRange)> = matches.iter().map(|found| (found.text(), found.range)).collect();
    assert_eq!(summary, vec![("preview 2", one_line(1, 0, 1)), ("preview 1", one_line(1, 1, 4)), ("preview 1", one_line(1, 4, 9))]);
}

#[test]
fn adding_multiple_raw_matches() {
    let mut result = SearchResult::default();
    result.add(0, Path::new("/root/1"), &[text_search_match("preview 1", one_line(1, 1, 4)), text_search_match("preview 1", one_line(1, 4, 11))]);
    result.add(0, Path::new("/root/2"), &[text_search_match("preview 2", one_line(1, 0, 1))]);
    assert_eq!(result.count(), 3);
    assert_eq!(result.file_count(), 2);
    assert_eq!(result.files[0].path, Path::new("/root/1"));
    assert_eq!(result.files[0].matches.len(), 2);
    assert_eq!(result.files[1].matches[0].text(), "preview 2");
}

#[test]
fn the_same_match_is_added_once() {
    let mut result = SearchResult::default();
    result.add(0, Path::new("/root/1"), &[text_search_match("preview 1", one_line(1, 1, 4))]);
    result.add(0, Path::new("/root/1"), &[text_search_match("preview 1", one_line(1, 1, 4))]);
    assert_eq!(result.count(), 1);
    // The file changed between two reports: another text at the same place is another match.
    result.add(0, Path::new("/root/1"), &[text_search_match("pREVIEW 1", one_line(1, 1, 4)), text_search_match("preview 1", one_line(1, 1, 4))]);
    assert_eq!(result.count(), 2);
}

#[test]
fn context_lines_add_no_match() {
    let mut result = SearchResult::default();
    result.add(0, Path::new("/root/1"), &[json!({ "text": "context", "lineNumber": 3 })]);
    assert!(result.is_empty());
}

#[test]
fn comparer() {
    let file = |path: &str| FileMatch { path: path.into(), folder: 0, ..FileMatch::default() };
    assert_eq!(compare_file_matches(&file("/foo"), &file("/with/path")), Ordering::Less);
    assert_eq!(compare_file_matches(&file("/with/path"), &file("/foo")), Ordering::Greater);
    assert_eq!(compare_file_matches(&file("/foo"), &file("/foo")), Ordering::Equal);
    assert_eq!(compare_file_matches(&file("/with/path"), &file("/with/path/foo")), Ordering::Less);
    // By default, path < path2.
    assert_eq!(compare_file_matches(&file("/with/path/foo10"), &file("/with/path2/foo1")), Ordering::Less);
}

#[test]
fn cross_folder_comparer() {
    let file = |path: &str, folder| FileMatch { path: path.into(), folder, ..FileMatch::default() };
    assert_eq!(compare_file_matches(&file("/voo/foo.a", 0), &file("/with/path.c", 1)), Ordering::Less);
    assert_eq!(compare_file_matches(&file("/with/path.c", 1), &file("/with/path/bar.b", 1)), Ordering::Less);
}

#[test]
fn preview_cuts_the_text_before_the_match() {
    let text = "export function compareFileNames(one: string, other: string): number {";
    let start = text.find("one").unwrap();
    let found = Match::new(vec![text.to_string()], one_line(0, start, start + 3), one_line(4, start, start + 3));
    let preview = found.preview();
    assert_eq!(preview.before, "\u{2026}function compareFileNames(");
    assert_eq!(preview.full_before, &text[..start]);
    assert_eq!(preview.inside, "one");
    assert_eq!(preview.after, ": string, other: string): number {");
}

#[test]
fn preview_of_a_match_over_lines_ends_with_its_first_line() {
    let found = Match::new(vec!["foo bar".to_string(), "baz".to_string()], SearchRange { start_line: 0, start_column: 4, end_line: 1, end_column: 1 }, one_line(0, 4, 7));
    assert_eq!(found.match_string(), "bar");
    assert_eq!(found.full_match_text(false), "bar\nb");
    assert_eq!(found.preview().after, "");
}

#[test]
fn lcut() {
    use super::lcut;
    assert_eq!(lcut("foo bar", 0, ""), "");
    assert_eq!(lcut("foo bar", 1, ""), "bar");
    assert_eq!(lcut("foo bar", 3, ""), "bar");
    assert_eq!(lcut("foo bar", 4, ""), "bar");
    assert_eq!(lcut("foo bar", 5, ""), "foo bar");
    assert_eq!(lcut("test string 0.1.2.3", 3, ""), "2.3");
    assert_eq!(lcut("foo bar", 0, "\u{2026}"), "\u{2026}");
    assert_eq!(lcut("foo bar", 1, "\u{2026}"), "\u{2026}bar");
    assert_eq!(lcut("foo bar", 3, "\u{2026}"), "\u{2026}bar");
    assert_eq!(lcut("foo bar", 4, "\u{2026}"), "\u{2026}bar");
    assert_eq!(lcut("foo bar", 5, "\u{2026}"), "foo bar");
    assert_eq!(lcut("test string 0.1.2.3", 3, "\u{2026}"), "\u{2026}2.3");
    assert_eq!(lcut("", 10, ""), "");
    assert_eq!(lcut("a", 10, ""), "a");
    assert_eq!(lcut(" a", 10, ""), "a");
    assert_eq!(lcut("            a", 10, ""), "a");
    assert_eq!(lcut(" bbbb       a", 10, ""), "bbbb       a");
    assert_eq!(lcut("............a", 10, ""), "............a");
    assert_eq!(lcut("", 10, "\u{2026}"), "");
    assert_eq!(lcut("a", 10, "\u{2026}"), "a");
    assert_eq!(lcut(" a", 10, "\u{2026}"), "a");
    assert_eq!(lcut("            a", 10, "\u{2026}"), "a");
    assert_eq!(lcut(" bbbb       a", 10, "\u{2026}"), "bbbb       a");
    assert_eq!(lcut("............a", 10, "\u{2026}"), "............a");
}

#[test]
fn parse_replace_string() {
    let test_parse = |input: &str, expected: &str, expected_has_parameters: bool| {
        let actual = pattern(input, "somepattern", true);
        assert_eq!(actual.pattern, expected, "{input}");
        assert_eq!(actual.has_parameters, expected_has_parameters, "{input}");
        let actual = pattern(&format!("hello{input}hi"), "sonepattern", true);
        assert_eq!(actual.pattern, format!("hello{expected}hi"), "{input}");
        assert_eq!(actual.has_parameters, expected_has_parameters, "{input}");
    };
    test_parse("hello", "hello", false);
    test_parse("\\thello", "\thello", false);
    test_parse("\\nhello", "\nhello", false);
    test_parse("\\\\thello", "\\thello", false);
    test_parse("\\\\\\thello", "\\\thello", false);
    test_parse("\\\\\\\\thello", "\\\\thello", false);
    test_parse("hello\\", "hello\\", false);
    test_parse("hello\\x", "hello\\x", false);
    test_parse("hello\\0", "hello\\0", false);
    test_parse("hello$1", "hello$1", true);
    test_parse("hello$2", "hello$2", true);
    test_parse("hello$12", "hello$12", true);
    test_parse("hello$99", "hello$99", true);
    test_parse("hello$99a", "hello$99a", true);
    test_parse("hello$100", "hello$100", false);
    test_parse("hello$100a", "hello$100a", false);
    test_parse("hello$10a0", "hello$10a0", true);
    test_parse("hello$$", "hello$$", false);
    test_parse("hello$$0", "hello$$0", false);
    test_parse("hello$0", "hello$&", true);
    test_parse("hello$02", "hello$&2", true);
    test_parse("hello$`", "hello$`", true);
    test_parse("hello$'", "hello$'", true);
}

#[test]
fn parameters_are_parsed_only_for_a_regex() {
    assert!(!pattern("hello$0", "abc", false).has_parameters);
    assert!(pattern("hello$0", "abc", true).has_parameters);
}

#[test]
fn get_replace_string_if_given_text_is_a_complete_match() {
    let require = "let\\s+(\\w+)\\s*=\\s*require\\s*\\(\\s*['\"]([\\w.\\-/]+)\\s*['\"]\\s*\\)\\s*";
    assert_eq!(pattern("hello", "bla", true).replace_string("bla", false).as_deref(), Some("hello"));
    assert_eq!(pattern("hello", "bla", false).replace_string("bla", false).as_deref(), Some("hello"));
    assert_eq!(pattern("hello", "(bla)", true).replace_string("bla", false).as_deref(), Some("hello"));
    assert_eq!(pattern("hello$0", "(bla)", true).replace_string("bla", false).as_deref(), Some("hellobla"));
    let test_object = pattern("import * as $1 from '$2';", require, true);
    assert_eq!(test_object.replace_string("let fs = require('fs')", false).as_deref(), Some("import * as fs from 'fs';"));
    assert_eq!(test_object.replace_string("let something = require('fs')", false).as_deref(), Some("import * as something from 'fs';"));
    assert_eq!(test_object.replace_string("let require('fs')", false), None);
    let test_object = pattern("import * as $1 from '$1';", require, true);
    assert_eq!(test_object.replace_string("let something = require('fs')", false).as_deref(), Some("import * as something from 'something';"));
    let test_object = pattern("import * as $2 from '$1';", require, true);
    assert_eq!(test_object.replace_string("let something = require('fs')", false).as_deref(), Some("import * as fs from 'something';"));
    let test_object = pattern("import * as $0 from '$0';", require, true);
    assert_eq!(test_object.replace_string("let something = require('fs');", false).as_deref(), Some("import * as let something = require('fs') from 'let something = require('fs')';"));
    let test_object = pattern("import * as $1 from '$2';", require, false);
    assert_eq!(test_object.replace_string("let fs = require('fs');", false), None);
    assert_eq!(pattern("cat$1", "for(.*)", true).replace_string("for ()", false).as_deref(), Some("cat ()"));
}

#[test]
fn case_operations() {
    let test_object = pattern("a\\u$1l\\u\\l\\U$2M$3n", "a(l)l(good)m(e)n", true);
    assert_eq!(test_object.replace_string("allgoodmen", false).as_deref(), Some("aLlGoODMen"));
}

#[test]
fn case_operations_consume_the_remaining_capture_once() {
    assert_eq!(pattern(r"\L$1", "(ΟΣ)", true).replace_string("ΟΣ", false).as_deref(), Some("ος"));
    assert_eq!(pattern(r"\u\L$1", "(aΟΣ)", true).replace_string("aΟΣ", false).as_deref(), Some("Aος"));
    assert_eq!(pattern(r"\U\U\U$1-\l$2", "(a)(B)", true).replace_string("aB", false).as_deref(), Some("A-b"));
}

#[test]
fn case_operations_count_utf16_units_without_splitting_a_surrogate_pair() {
    for (replace, expected) in [(r"\u\u$1", "𐐨abc"), (r"\u\U$1", "𐐨ABC"), (r"\u\u\u$1", "𐐨Abc"), (r"\U$1", "𐐀ABC")] {
        assert_eq!(pattern(replace, "(𐐨abc)", true).replace_string("𐐨abc", false).as_deref(), Some(expected));
    }
}

#[test]
fn case_operations_no_false_positive() {
    assert_eq!(pattern("\\left $1", "(pattern)", true).replace_string("pattern", false).as_deref(), Some("\\left pattern"));
    assert_eq!(pattern("\\hi \\left $1", "(pattern)", true).replace_string("pattern", false).as_deref(), Some("\\hi \\left pattern"));
    assert_eq!(pattern("\\left \\L$1", "PATT(ERN)", true).replace_string("PATTERN", false).as_deref(), Some("\\left ern"));
}

#[test]
fn case_operations_and_newline() {
    // #140734
    assert_eq!(pattern("$1\n\\U$2", "(multi)(line)", true).replace_string("multiline", false).as_deref(), Some("multi\nLINE"));
}

#[test]
fn get_replace_string_for_no_matches() {
    assert_eq!(pattern("hello", "bla", true).replace_string("foo", false), None);
    assert_eq!(pattern("hello", "bla", false).replace_string("foo", false), None);
}

#[test]
fn get_replace_string_if_match_is_sub_string_of_the_text() {
    let text = "this is a bla text";
    let cases = [
        ("hello", "bla", true, "hello"),
        ("hello", "bla", false, "hello"),
        ("that", "this(?=.*bla)", true, "that"),
        ("$1at", "(th)is(?=.*bla)", true, "that"),
        ("$1e", "(th)is(?=.*bla)", true, "the"),
        ("$1ere", "(th)is(?=.*bla)", true, "there"),
        ("$1", "(th)is(?=.*bla)", true, "th"),
        ("ma$1", "(th)is(?=.*bla)", true, "math"),
        ("ma$1s", "(th)is(?=.*bla)", true, "maths"),
        ("$0", "(th)is(?=.*bla)", true, "this"),
        ("$0$1", "(th)is(?=.*bla)", true, "thisth"),
        ("foo", "bla(?=\\stext$)", true, "foo"),
        ("f$1", "b(la)(?=\\stext$)", true, "fla"),
        ("f$0", "b(la)(?=\\stext$)", true, "fbla"),
        ("$0ah", "b(la)(?=\\stext$)", true, "blaah"),
    ];
    for (replace, search, is_reg_exp, expected) in cases {
        assert_eq!(pattern(replace, search, is_reg_exp).replace_string(text, false).as_deref(), Some(expected), "{replace} {search}");
    }
    assert_eq!(case_sensitive("newrege$1", "Testrege(\\w*)").replace_string("Testregex", true).as_deref(), Some("Newregex"));
    assert_eq!(case_sensitive("newrege$1", "TESTREGE(\\w*)").replace_string("TESTREGEX", true).as_deref(), Some("NEWREGEX"));
    assert_eq!(case_sensitive("new_rege$1", "Test_Rege(\\w*)").replace_string("Test_Regex", true).as_deref(), Some("New_Regex"));
    assert_eq!(case_sensitive("new-rege$1", "Test-Rege(\\w*)").replace_string("Test-Regex", true).as_deref(), Some("New-Regex"));
}

#[test]
fn replace_string_of_a_match_for_regular_expressions() {
    let mut result = SearchResult::default();
    result.add(0, Path::new("/root/1"), &[text_search_match("preview 1", one_line(1, 1, 4)), text_search_match("preview 1", one_line(1, 4, 11))]);
    let found = &result.files[0].matches[0];
    assert_eq!(found.replace_string(&pattern("hello", "re", false), false), "hello");
    assert_eq!(found.replace_string(&pattern("hello", "re", true), false), "hello");
    assert_eq!(found.replace_string(&pattern("hello", "re(?:vi)", true), false), "hello");
    assert_eq!(found.replace_string(&pattern("hello", "r(e)(?:vi)", true), false), "hello");
    assert_eq!(found.replace_string(&pattern("hello$1", "r(e)(?:vi)", true), false), "helloe");
}

#[test]
fn matches_follow_model_and_dismissed_stay_out() {
    let mut file = FileMatch { path: "/folder/file.txt".into(), folder: 0, ..FileMatch::default() };
    let lines = vec!["the ąthe".to_string(), "other the".to_string()];
    let params = SearchParams { search_string: "the", is_regex: false, match_case: false, word_separators: None };
    file.update_from_lines(&lines, &params);
    let ranges: Vec<_> = file.matches.iter().map(|m| (m.range.start_line, m.range.start_column)).collect();
    assert_eq!(ranges, vec![(0, 0), (0, 5), (1, 1), (1, 6)]);
    assert_eq!(file.matches[1].preview().inside, "the");
    let mut result = SearchResult { files: vec![file] };
    result.remove_match(0, 1);
    result.files[0].update_from_lines(&lines, &params);
    assert_eq!(result.files[0].matches.len(), 3);
    assert_eq!(result.count(), 3);
}

/// `text.substring(start, end)` in UTF-16 units.
fn substring(text: &str, start: usize, end: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    let end = end.min(units.len());
    String::from_utf16_lossy(&units[start.min(end)..end])
}

/// `lcut` as it was: every word boundary from the start.
fn lcut_from_the_start(text: &str, n: usize, prefix: &str) -> String {
    let trimmed: Vec<u16> = text.trim_start().encode_utf16().collect();
    let is_word = |index: usize| trimmed.get(index).is_some_and(|&unit| unit < 128 && is_word_char(unit as u8 as char));
    let boundary = |index: usize| (index > 0 && is_word(index - 1)) != is_word(index);
    let cut = (0..=trimmed.len()).filter(|&index| boundary(index)).take_while(|&index| trimmed.len() - index >= n).last().unwrap_or(0);
    match trimmed.len() < n || cut == 0 {
        true => String::from_utf16_lossy(&trimmed),
        false => format!("{prefix}{}", String::from_utf16_lossy(&trimmed[cut..]).trim_start()),
    }
}

#[test]
fn lcut_from_the_end_cuts_where_it_did_from_the_start() {
    let mut random = Random(7);
    for _ in 0..5_000 {
        let count = random.below(30);
        let text = random.text(&["a", "bc", " ", "  ", ".", "_", "é", "\u{1F4BB}"], count);
        let n = random.below(12);
        assert_eq!(super::lcut(&text, n, "\u{2026}"), lcut_from_the_start(&text, n, "\u{2026}"), "{text:?} {n}");
    }
}

/// `update_from_lines` as it was: each match with a copy of the lines it spans, its columns counted from their start.
fn matches_with_own_lines(lines: &[String], params: &SearchParams) -> Vec<Match> {
    let end = Position::new(lines.len() - 1, lines[lines.len() - 1].chars().count());
    let own_lines = |found: FindMatch| {
        let (start, end) = (found.range.start, found.range.end);
        let (start_column, end_column) = (utf16_column(&lines[start.line], start.column), utf16_column(&lines[end.line], end.column));
        let preview = SearchRange { start_line: 0, start_column, end_line: end.line - start.line, end_column };
        Match::new(lines[start.line..=end.line].to_vec(), preview, SearchRange { start_line: start.line, end_line: end.line, ..preview })
    };
    find_matches(lines, params, Position::default()..end, false, DEFAULT_MAX_SEARCH_RESULTS).into_iter().map(own_lines).collect()
}

#[test]
fn matches_that_share_their_lines_are_those_with_their_own_copy() {
    let searches = [("needle", false), ("needle(?=.?.?-)", true), ("(?<=c )(needle|x)", true), ("-\\W", true), ("(n?eedle)\\n", true), ("needle\nneedle", false)];
    let mut random = Random(11);
    let mut multiline = 0;
    for _ in 0..25 {
        let lines: Vec<String> = (0..1 + random.below(4))
            .map(|_| {
                let [start, end] = [0; 2].map(|_| ["", "needle"][random.below(2)]);
                let filler = [0; 6].map(|_| {
                    let count = random.below(400);
                    random.text(&["ab", "c ", "é", "\u{1F4BB}", "-", "x", "\t"], count)
                });
                format!("{start}{}{end}", filler.join("needle"))
            })
            .collect();
        for (search_string, is_regex) in searches {
            let params = SearchParams { search_string, is_regex, match_case: false, word_separators: None };
            let mut file = FileMatch::default();
            file.update_from_lines(&lines, &params);
            assert!(file.matches == matches_with_own_lines(&lines, &params), "{search_string:?}");
            for found in &file.matches {
                let (range, line) = (found.range, &lines[found.range.start_line]);
                let end = if range.start_line == range.end_line { range.end_column } else { usize::MAX };
                let match_string = substring(line, range.start_column, end);
                assert_eq!(found.match_string(), match_string);
                let before = lcut_from_the_start(&substring(line, 0, range.start_column), 26, "\u{2026}");
                let inside = substring(&match_string, 0, MAX_PREVIEW_CHARS.saturating_sub(utf16_len(&before)));
                let after = substring(&substring(line, end, usize::MAX), 0, MAX_PREVIEW_CHARS.saturating_sub(utf16_len(&before) + utf16_len(&inside)));
                let preview = found.preview();
                assert_eq!((preview.before, preview.inside, preview.after), (before, inside, after), "{range:?} of {line:?}");
                multiline += usize::from(range.start_line != range.end_line);
            }
        }
    }
    assert!(multiline > 0);
}

#[test]
fn the_matches_of_a_long_line_share_one_copy_of_it() {
    let lines = [format!("needle{} needle needle", "x".repeat(5_000))];
    let mut file = FileMatch::default();
    file.update_from_lines(&lines, &SearchParams { search_string: "needle", is_regex: false, match_case: false, word_separators: None });
    let columns: Vec<_> = file.matches.iter().map(|found| (found.range.start_column, found.range.end_column)).collect();
    assert_eq!(columns, [(0, 6), (5_007, 5_013), (5_014, 5_020)]);
    assert_same_line(file.matches[0].text(), &lines[0]);
    assert!(file.matches.iter().all(|found| std::ptr::eq(found.text(), file.matches[0].text())));
    assert!(file.matches.iter().all(|found| found.match_string() == "needle"));
}

/// The line of an open file after Replace All, which writes each replacement over the whole range of its match.
fn replaced_in_open_file(line: &str, search: &str, is_regex: bool, replace: &str, preserve_case: bool) -> String {
    let mut file = FileMatch::default();
    file.update_from_lines(&[line.to_string()], &SearchParams { search_string: search, is_regex, match_case: false, word_separators: None });
    let (mut replaced, mut end) = (String::new(), 0);
    for found in &file.matches {
        replaced += &substring(line, end, found.range.start_column);
        replaced += &found.replace_string(&pattern(replace, search, is_regex), preserve_case);
        end = found.range.end_column;
    }
    replaced + &substring(line, end, usize::MAX)
}

/// Without a dump of both lines.
#[track_caller]
fn assert_same_line(replaced: &str, expected: &str) {
    let same = replaced.chars().zip(expected.chars()).take_while(|(one, other)| one == other).count();
    assert!(replaced == expected, "{} UTF-16 units, expected {}, the first {same} chars are the same", utf16_len(replaced), utf16_len(expected));
}

#[test]
fn a_replacement_in_an_open_file_keeps_the_end_of_a_long_regex_match() {
    let line: String = (0..5_000).map(|index| format!("{index:04} ")).collect();
    assert_same_line(&replaced_in_open_file(&line, "^(.*)$", true, "$1;", false), &format!("{line};"));
    // The second match is the longer one.
    let (one, other) = ("a".repeat(12_000), "b".repeat(15_000));
    assert_same_line(&replaced_in_open_file(&format!("{one} {other} c"), "(\\w+)", true, "$1;", false), &format!("{one}; {other}; c;"));
}

#[test]
fn a_replacement_in_an_open_file_keeps_a_surrogate_pair_at_the_preview_limit() {
    for before in 9_998..=10_000 {
        let line = format!("{}\u{1F4BB}{}", "x".repeat(before), "y".repeat(5_000));
        assert_same_line(&replaced_in_open_file(&line, "^(.*)$", true, "$1;", false), &format!("{line};"));
        let line = format!("{}\u{1F4BB}", "x".repeat(before));
        assert_same_line(&replaced_in_open_file(&line, "^(.*)$", true, "$1;", false), &format!("{line};"));
    }
}

#[test]
fn a_replacement_in_an_open_file_keeps_the_case_of_a_long_plain_match() {
    let search = "needle ".repeat(200);
    let line = format!("< {}>", search.to_uppercase());
    assert_same_line(&replaced_in_open_file(&line, &search, false, "other", true), "< OTHER>");
}

#[test]
fn a_replacement_in_an_open_file_reads_what_a_long_line_has_around_the_match() {
    let filler = "-".repeat(20_000);
    let at_limit = "x".repeat(9_998);
    let cases = [
        (format!("foo{filler}bar"), "(foo)(?=.*bar)", "$1;", format!("foo;{filler}bar")),
        (format!("{at_limit}right{filler}"), "(x+)(?=right)", "$1;", format!("{at_limit};right{filler}")),
        (format!("{filler}left foo\u{1F4BB}right{filler}"), "(?<=left )(foo)(.)(?=right)", "$2$1", format!("{filler}left \u{1F4BB}fooright{filler}")),
    ];
    let failed: Vec<_> = cases
        .iter()
        .map(|(line, search, replace, expected)| (search, replaced_in_open_file(line, search, true, replace, false), expected))
        .filter(|(_, replaced, expected)| replaced != *expected)
        .map(|(search, replaced, expected)| format!("{search}: {} UTF-16 units, expected {}, starts {:?}", utf16_len(&replaced), utf16_len(expected), substring(&replaced, 0, 8)))
        .collect();
    assert!(failed.is_empty(), "{failed:#?}");
}

/// The second match starts on the line the first one ends on: a lookahead must not find the first one again.
#[test]
fn a_replacement_in_an_open_file_reads_the_lines_of_its_own_match() {
    let lines = ["a1", "b a2", "b!"].map(str::to_string);
    let search = "(a\\d)\\nb(?=[ !])";
    let mut file = FileMatch::default();
    file.update_from_lines(&lines, &SearchParams { search_string: search, is_regex: true, match_case: false, word_separators: None });
    let replaced: Vec<_> = file.matches.iter().map(|found| found.replace_string(&pattern("$1", search, true), false)).collect();
    assert_eq!(replaced, ["a1", "a2"]);
}

/// `SearchResult::add` as it was: every file and every match of the file compared.
fn add_by_scan(files: &mut Vec<FileMatch>, folder: usize, path: &Path, new: Match) {
    let index = files.iter().position(|file| file.path == path).unwrap_or_else(|| {
        let file = FileMatch { path: path.to_path_buf(), folder, ..FileMatch::default() };
        let index = files.partition_point(|known| compare_file_matches(known, &file) != Ordering::Greater);
        files.insert(index, file);
        index
    });
    let matches = &mut files[index].matches;
    if !matches.iter().any(|known| known.range == new.range && known.match_string() == new.match_string()) {
        let index = matches.partition_point(|known| compare_starts(&known.range, &new.range) != Ordering::Greater);
        matches.insert(index, new);
    }
}

#[test]
fn results_in_any_order_are_added_as_by_a_scan() {
    let mut random = Random(23);
    for _ in 0..200 {
        let (mut result, mut scanned) = (SearchResult::default(), SearchResult::default());
        for _ in 0..120 {
            if random.below(8) == 0 && !scanned.is_empty() {
                let file = random.below(scanned.file_count());
                match random.below(3) {
                    0 => [&mut result, &mut scanned].map(|results| results.remove_file(file)),
                    _ => [&mut result, &mut scanned].map(|results| results.remove_match(file, 0)),
                };
            }
            let folder = random.below(2);
            let path = format!("/{}/{}/{}", ["w", "other"][folder], ["src", "Src", "lib9", "lib10"][random.below(4)], ["a.ts", "A.ts", "a01.ts", "b/a.ts"][random.below(4)]);
            let preview = ["foo bar", "fao bar"][random.below(2)];
            let start = random.below(3);
            let range = one_line(random.below(2), start, start + 1 + random.below(2));
            result.add(folder, Path::new(&path), &[text_search_match(preview, range)]);
            add_by_scan(&mut scanned.files, folder, Path::new(&path), Match::new(vec![preview.to_string()], one_line(0, range.start_column, range.end_column), range));
            assert_eq!(result.files, scanned.files);
        }
    }
}

/// searchHelpers.test.ts `getTextSearchMatchWithModelContext`: a model of 100 lines, each its 1-based number.
fn model_context(match_lines: &[usize], context: usize) -> Vec<usize> {
    let lines: Vec<String> = (1..=100).map(|line| line.to_string()).collect();
    let pattern = match_lines.iter().map(|line| format!("^{}$", line + 1)).collect::<Vec<_>>().join("|");
    let mut file = FileMatch { path: "/folder/file.txt".into(), ..FileMatch::default() };
    file.update_from_lines(&lines, &SearchParams { search_string: &pattern, is_regex: true, match_case: false, word_separators: None });
    file.add_model_context(&lines, context);
    assert!(file.context.iter().all(|(line, text)| *text == line.to_string()));
    file.context.into_keys().collect()
}

#[test]
fn model_context_lines() {
    assert_eq!(model_context(&[1], 0), Vec::<usize>::new());
    assert_eq!(model_context(&[1], 1), vec![1, 3]);
    assert_eq!(model_context(&[1, 2], 1), vec![1, 4]);
    assert_eq!(model_context(&[0, 99], 1), vec![2, 99]);
}

/// The query of the Search view for `text` in `folder` with the default settings, and the same with one setting changed.
fn folder_query(folder: &Path, text: &str, changed: (&str, Value)) -> Query {
    let settings = json!({
        "files.exclude": { "**/.git": true, "**/.svn": true, "**/.hg": true, "**/.jj": true },
        "search.exclude": { "**/node_modules": true },
        "search.useIgnoreFiles": true,
        "search.useParentIgnoreFiles": false,
        "search.useGlobalIgnoreFiles": false,
        "search.followSymlinks": true,
    });
    let setting = |_: &Path, key: &str| if key == changed.0 { changed.1.clone() } else { settings[key].clone() };
    search::query::text_query(&json!({ "pattern": text }), &[folder.to_path_buf()], &json!({}), &setting)
}

#[test]
fn a_search_is_watched_when_every_change_in_its_folders_is_heard() {
    let root = std::env::temp_dir().join(format!("code-gpui-search-watches-{}", std::process::id()));
    let default_excludes = [".git/objects/**", "*/.git/subtree-cache/**", "**/.hg/store/**"].map(str::to_string);
    let mut watcher = Watcher::new(|_| {}).unwrap();
    for (id, folder) in ["default", "user", "sub"].into_iter().enumerate() {
        std::fs::create_dir_all(root.join(folder).join("src")).unwrap();
        let user = (folder == "user").then(|| "**/build/**".to_string());
        watcher.watch(id as u64, &root.join(folder), folder != "sub", &[&default_excludes[..], user.as_slice()].concat()).unwrap();
    }
    let watched = |folder: &str, setting: &str, value: Value| search_watches(&folder_query(&root.join(folder), "alpha", (setting, value)), &watcher).is_some();
    assert!(watched("default", "", Value::Null));
    assert!(!watched("user", "", Value::Null), "a user value in files.watcherExclude");
    assert!(!watched("sub", "", Value::Null), "not watched below the folder");
    assert!(!watched("default/src", "", Value::Null) && !watched("other", "", Value::Null), "no watch of its own");
    assert!(!watched("default", "files.exclude", json!({ "**/.git": false, "**/.hg": true })), ".git/objects is searched");
    assert!(!watched("default", "search.useParentIgnoreFiles", json!(true)), "an ignore file above the folder");
    assert!(!watched("default", "search.useGlobalIgnoreFiles", json!(true)), "the user's ignore file");

    let mut both = folder_query(&root.join("default"), "alpha", ("", Value::Null));
    both.folder_queries.extend(folder_query(&root.join("user"), "alpha", ("", Value::Null)).folder_queries);
    assert_eq!(search_watches(&both, &watcher), None, "every folder has to be watched");
    drop(watcher);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_typed_search_takes_the_files_of_the_last_one_only_while_nothing_changed() {
    let folder = std::env::temp_dir().join(format!("code-gpui-last-search-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let mut watcher = Watcher::new(|_| {}).unwrap();
    watcher.watch(1, &folder, true, &[]).unwrap();
    let query = |text: &str| folder_query(&folder, text, ("", Value::Null));
    let watches = search_watches(&query("alph"), &watcher);
    let files = || Some(vec![vec!["a.txt".to_string()]]);
    let last = |watches: &Option<Vec<FolderWatch>>, files| LastSearch { query: query("alph"), watches: watches.clone(), files };
    assert_eq!(last(&watches, files()).files_for(&query("alpha"), &watches), files());
    assert_eq!(last(&watches, files()).files_for(&query("beta"), &watches), None, "another text");
    assert_eq!(last(&watches, None).files_for(&query("alpha"), &watches), None, "it did not end");
    assert_eq!(last(&None, files()).files_for(&query("alpha"), &None), None, "never watched");
    assert_eq!(last(&None, files()).files_for(&query("alpha"), &watches), None, "watched since");
    assert_eq!(last(&watches, files()).files_for(&query("alpha"), &None), None, "no longer watched");
    watcher.unwatch(1);
    watcher.watch(2, &folder, true, &[]).unwrap();
    assert_eq!(last(&watches, files()).files_for(&query("alpha"), &search_watches(&query("alpha"), &watcher)), None, "another watch");
    drop(watcher);
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn localized_search_messages_preserve_patterns_and_replacements() {
    {
        let _pack = crate::nls::test_pack::set(json!({
            "vs/workbench/contrib/search/browser/searchView": {
                "noResultsIncludesExcludes": "Pomiń {1}, szukaj w {0}",
                "search.file.result": "{0} wynik w {1} pliku",
                "search.file.results": "{0} wyniki w {1} pliku",
                "search.files.results": "Pliki: {1}, wyniki: {0}",
                "removeAll.occurrences.files.confirmation.message": "Zamienić na {2} w {1} plikach ({0})?",
                "replaceAll.occurrences.files.message": "Zamieniono {0} na {2}."
            }
        }));
        let (message, link) = no_results_message(true, false, "src/{1}", "*.rs");
        assert_eq!(message, "Pomiń *.rs, szukaj w src/{1}");
        assert_eq!(link.label(), "Search again in all files");
        assert_eq!(result_count_message(1, 1), "1 wynik w 1 pliku");
        assert_eq!(result_count_message(3, 1), "3 wyniki w 1 pliku");
        assert_eq!(result_count_message(3, 2), "Pliki: 2, wyniki: 3");
        assert_eq!(replace_all_confirmation_message(3, 2, "$1 {0}"), "Zamienić na $1 {0} w 2 plikach (3)?");
        assert_eq!(after_replace_all_message(3, 2, "$1 {0}"), "Zamieniono 3 na $1 {0}.");
    }
    assert_eq!(result_count_message(3, 2), "3 results in 2 files");
}
