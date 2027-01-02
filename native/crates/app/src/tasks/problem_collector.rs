//! problemCollectors.ts: feeds task output lines to the line matchers and reports markers per owner and file,
//! cleaning the files of an owner the run no longer reports (`StartStopProblemCollector`), and for background
//! tasks per cycle between the begins and ends patterns (`WatchingProblemCollector`).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;

use serde_json::Value;

use super::problem_matcher::{ApplyTo, LineMatcher, ProblemMatch, ProblemMatcher};

/// What the collector asks the marker service to do.
#[derive(Debug, PartialEq)]
pub enum MarkerChange {
    /// `changeOne(owner, resource, markers)`.
    Set { owner: String, resource: PathBuf, markers: Vec<Value> },
    /// `remove(owner, resources)`.
    Remove { owner: String, resources: Vec<PathBuf> },
}

/// `ProblemCollectorEventKind` of a background task.
#[derive(Debug, PartialEq)]
pub enum CollectorEvent {
    BackgroundProcessingBegins,
    BackgroundProcessingEnds,
}

/// What the marker service and the editors know, for cleaning and `applyTo`.
pub trait Markers {
    /// The files that have markers of `owner`.
    fn resources_of(&self, owner: &str) -> Vec<PathBuf>;
    fn is_open(&self, resource: &PathBuf) -> bool;
}

pub struct ProblemCollector {
    matchers: Vec<LineMatcher>,
    active: Option<usize>,
    buffer: Vec<String>,
    buffer_length: usize,
    apply_to_by_owner: HashMap<String, ApplyTo>,
    resources_to_clean: BTreeMap<String, BTreeSet<PathBuf>>,
    /// Markers by owner and file, keyed as `makeKeyOptionalMessage` without the message.
    markers: BTreeMap<String, BTreeMap<PathBuf, Vec<(String, Value)>>>,
    delivered: HashMap<String, HashMap<PathBuf, usize>>,
    current: Option<(String, PathBuf)>,
    pub number_of_matches: usize,
    pub max_severity: Option<u8>,
    /// Background matchers (by index) between their begins and ends patterns.
    active_background: BTreeSet<usize>,
    has_started: bool,
    /// Output not ended by a line break yet.
    partial_line: String,
    /// No line break of `partial_line` before this byte ends a line.
    scanned: usize,
    /// The byte after the last line break of `partial_line` that was read: an OSC title was open there.
    open_title: Option<usize>,
    /// A watch pattern already consumed the pending line unless the next read confirms a wrap.
    watch_reported: bool,
}

impl ProblemCollector {
    /// The `StartStopProblemCollector` constructor records the files of every owner to clean; a watching collector
    /// does that in `about_to_start` and at each begin.
    pub fn new(problem_matchers: Vec<ProblemMatcher>, markers: &dyn Markers) -> Self {
        let mut apply_to_by_owner: HashMap<String, ApplyTo> = HashMap::new();
        for matcher in &problem_matchers {
            apply_to_by_owner
                .entry(matcher.owner.clone())
                .and_modify(|current| {
                    if *current != matcher.apply_to {
                        *current = ApplyTo::AllDocuments;
                    }
                })
                .or_insert(matcher.apply_to);
        }
        let buffer_length = problem_matchers.iter().map(|matcher| matcher.patterns.len()).max().unwrap_or(1);
        let mut collector = ProblemCollector {
            matchers: problem_matchers.into_iter().map(LineMatcher::new).collect(),
            active: None,
            buffer: Vec::new(),
            buffer_length,
            apply_to_by_owner,
            resources_to_clean: BTreeMap::new(),
            markers: BTreeMap::new(),
            delivered: HashMap::new(),
            current: None,
            number_of_matches: 0,
            max_severity: None,
            active_background: BTreeSet::new(),
            has_started: false,
            partial_line: String::new(),
            scanned: 0,
            open_title: None,
            watch_reported: false,
        };
        if !collector.is_watching() {
            let owners: Vec<String> = collector.apply_to_by_owner.keys().cloned().collect();
            for owner in owners {
                collector.record_resources_to_clean(&owner, markers);
            }
        }
        collector
    }

    pub fn is_watching(&self) -> bool {
        self.matchers.iter().any(|matcher| matcher.matcher.watching.is_some())
    }

    /// `aboutToStart`: background matchers active on start begin at once.
    pub fn about_to_start(&mut self, markers: &dyn Markers) -> Vec<CollectorEvent> {
        let mut events = Vec::new();
        for index in 0..self.matchers.len() {
            let matcher = &self.matchers[index].matcher;
            if matcher.watching.as_ref().is_some_and(|watching| watching.active_on_start) {
                let owner = matcher.owner.clone();
                self.active_background.insert(index);
                events.push(CollectorEvent::BackgroundProcessingBegins);
                self.record_resources_to_clean(&owner, markers);
            }
        }
        events
    }

    /// `lineDataEventAddon.ts` feeds logical lines to the matcher, including rows wrapped by ConPTY.
    pub fn process_output(&mut self, data: &str, conpty: Option<(usize, usize)>, markers: &dyn Markers, changes: &mut Vec<MarkerChange>) -> Vec<CollectorEvent> {
        self.partial_line.push_str(data);
        let mut events = Vec::new();
        let mut line_start = 0;
        let repaint = conpty.filter(|&(_, rows)| rows > 1 && self.partial_line[self.scanned..].contains('\r')).map(|(cols, rows)| (cols, format!("\r\n\x1b[{};{cols}H", rows - 1)));
        loop {
            let Some(offset) = self.partial_line[self.scanned..].find(['\n', '\r']) else {
                self.scanned = self.partial_line.len();
                break;
            };
            let index = self.scanned + offset;
            // An OSC title can contain line breaks and span PTY reads.
            let unread = &self.partial_line[self.open_title.unwrap_or(line_start)..index];
            let title = unread.rsplit_once("\x1b]").map(|(_, title)| title).or(self.open_title.and(Some(unread)));
            if title.is_some_and(|title| !title.contains('\x07') && !title.contains("\x1b\\")) {
                self.scanned = index + 1;
                self.open_title = Some(index + 1);
                continue;
            }
            let end = &self.partial_line[index..];
            let mut pending = false;
            // On scroll ConPTY moves back to the previous row's last column and rewrites that cell.
            if let Some((cols, repaint)) = &repaint && index - line_start >= *cols {
                if let Some(next) = end.strip_prefix(repaint)
                    && let Some(cell) = next.chars().next()
                    && self.partial_line[line_start..index].ends_with(cell)
                {
                    self.partial_line.drain(index..index + repaint.len() + cell.len_utf8());
                    self.watch_reported = false;
                    self.scanned = index;
                    continue;
                }
                pending = repaint.starts_with(end);
            }
            let line = strip_ansi(&self.partial_line[line_start..index]);
            if pending {
                // A quiet watcher must signal now, but its prefix can still be part of a wrapped diagnostic.
                if !self.watch_reported && self.is_watching() {
                    self.watch_reported = self.try_begin(&line, markers, changes, &mut events) || self.try_finish(&line, markers, changes, &mut events);
                }
                self.reset_current_resource(changes);
                self.scanned = index;
                break;
            }
            line_start = index + if end.starts_with("\r\n") { 2 } else { 1 };
            self.scanned = line_start;
            self.open_title = None;
            events.extend(self.process_line(&line, markers, changes));
        }
        self.partial_line.drain(..line_start);
        self.scanned -= line_start;
        self.open_title = self.open_title.map(|from| from - line_start);
        events
    }

    pub fn process_line(&mut self, line: &str, markers: &dyn Markers, changes: &mut Vec<MarkerChange>) -> Vec<CollectorEvent> {
        let mut events = Vec::new();
        if std::mem::take(&mut self.watch_reported) {
            return events;
        }
        if self.is_watching() {
            if self.try_begin(line, markers, changes, &mut events) || self.try_finish(line, markers, changes, &mut events) {
                return events;
            }
        } else if !self.has_started {
            self.has_started = true;
            events.push(CollectorEvent::BackgroundProcessingBegins);
        }
        let Some(found) = self.try_find_marker(line) else { return events };
        self.remove_resource_to_clean(&found.owner, &found.resource);
        if !self.should_apply(&found, markers) {
            return events;
        }
        self.record_marker(&found);
        let key = (found.owner.clone(), found.resource.clone());
        if self.current.as_ref() != Some(&key) {
            if let Some((owner, resource)) = self.current.take() {
                self.deliver(&owner, &resource, changes);
            }
            self.current = Some(key);
        }
        events
    }

    /// `done`: the last partial line, then every marker, then the files of the previous run the run did not report.
    pub fn done(&mut self, markers: &dyn Markers, changes: &mut Vec<MarkerChange>) {
        if !self.partial_line.is_empty() {
            let line = strip_ansi(&std::mem::take(&mut self.partial_line));
            self.scanned = 0;
            self.open_title = None;
            self.process_line(line.trim_end_matches(['\r', '\n']), markers, changes);
        }
        if self.is_watching() {
            let owners: Vec<String> = self.apply_to_by_owner.keys().cloned().collect();
            for owner in owners {
                self.record_resources_to_clean(&owner, markers);
            }
        }
        let owners: Vec<(String, Vec<PathBuf>)> = self.markers.iter().map(|(owner, files)| (owner.clone(), files.keys().cloned().collect())).collect();
        for (owner, files) in owners {
            for file in files {
                self.deliver(&owner, &file, changes);
            }
        }
        let to_clean = std::mem::take(&mut self.resources_to_clean);
        for (owner, resources) in to_clean {
            self.clean(&owner, resources, markers, changes);
        }
    }

    fn try_find_marker(&mut self, line: &str) -> Option<ProblemMatch> {
        if let Some(active) = self.active {
            if let Some(found) = self.matchers[active].next(line) {
                self.capture(&found);
                return Some(found);
            }
            self.buffer.clear();
            self.active = None;
        }
        if self.buffer.len() >= self.buffer_length {
            self.buffer.remove(0);
        }
        self.buffer.push(line.to_owned());
        let found = self.try_matchers();
        if found.is_some() {
            self.buffer.clear();
        }
        found
    }

    /// `tryMatchers`: from the oldest buffered line, matchers whose pattern count fits the lines left.
    fn try_matchers(&mut self) -> Option<ProblemMatch> {
        self.active = None;
        let length = self.buffer.len();
        for start in 0..length {
            for index in 0..self.matchers.len() {
                if self.matchers[index].match_length() != length - start {
                    continue;
                }
                let result = self.matchers[index].handle(&self.buffer, start);
                if let Some(found) = result.found {
                    self.capture(&found);
                    if result.continues {
                        self.active = Some(index);
                    }
                    return Some(found);
                }
            }
        }
        None
    }

    fn capture(&mut self, found: &ProblemMatch) {
        self.number_of_matches += 1;
        let severity = found.marker["severity"].as_u64().unwrap_or(0) as u8;
        if self.max_severity.is_none_or(|max| severity > max) {
            self.max_severity = Some(severity);
        }
    }

    fn should_apply(&self, found: &ProblemMatch, markers: &dyn Markers) -> bool {
        match found.apply_to {
            ApplyTo::AllDocuments => true,
            ApplyTo::OpenDocuments => markers.is_open(&found.resource),
            ApplyTo::ClosedDocuments => !markers.is_open(&found.resource),
        }
    }

    fn record_marker(&mut self, found: &ProblemMatch) {
        let marker = &found.marker;
        let key = format!("{}¦{}¦{}¦{}¦{}¦{}¦{}", marker["source"], marker["code"], marker["severity"], marker["startLineNumber"], marker["startColumn"], marker["endLineNumber"], marker["endColumn"]);
        let list = self.markers.entry(found.owner.clone()).or_default().entry(found.resource.clone()).or_default();
        if !list.iter().any(|(known, _)| *known == key) {
            list.push((key, marker.clone()));
        }
    }

    fn deliver(&mut self, owner: &str, resource: &PathBuf, changes: &mut Vec<MarkerChange>) {
        let Some(list) = self.markers.get(owner).and_then(|files| files.get(resource)) else { return };
        let delivered = self.delivered.entry(owner.to_owned()).or_default();
        if delivered.get(resource) != Some(&list.len()) {
            delivered.insert(resource.clone(), list.len());
            changes.push(MarkerChange::Set { owner: owner.to_owned(), resource: resource.clone(), markers: list.iter().map(|(_, marker)| marker.clone()).collect() });
        }
    }

    fn record_resources_to_clean(&mut self, owner: &str, markers: &dyn Markers) {
        self.resources_to_clean.entry(owner.to_owned()).or_default().extend(markers.resources_of(owner));
    }

    fn remove_resource_to_clean(&mut self, owner: &str, resource: &PathBuf) {
        if let Some(set) = self.resources_to_clean.get_mut(owner) {
            set.remove(resource);
        }
    }

    fn clean(&self, owner: &str, resources: BTreeSet<PathBuf>, markers: &dyn Markers, changes: &mut Vec<MarkerChange>) {
        let apply_to = self.apply_to_by_owner.get(owner).copied().unwrap_or(ApplyTo::AllDocuments);
        let resources: Vec<PathBuf> = resources
            .into_iter()
            .filter(|resource| match apply_to {
                ApplyTo::AllDocuments => true,
                ApplyTo::OpenDocuments => markers.is_open(resource),
                ApplyTo::ClosedDocuments => !markers.is_open(resource),
            })
            .collect();
        if !resources.is_empty() {
            changes.push(MarkerChange::Remove { owner: owner.to_owned(), resources });
        }
    }

    fn clean_marker_caches(&mut self) {
        self.number_of_matches = 0;
        self.max_severity = None;
        self.markers.clear();
        self.delivered.clear();
    }

    fn reset_current_resource(&mut self, changes: &mut Vec<MarkerChange>) {
        if let Some((owner, resource)) = self.current.take() {
            self.deliver(&owner, &resource, changes);
        }
    }

    fn try_begin(&mut self, line: &str, markers: &dyn Markers, changes: &mut Vec<MarkerChange>, events: &mut Vec<CollectorEvent>) -> bool {
        let mut result = false;
        for index in 0..self.matchers.len() {
            let matcher = self.matchers[index].matcher.clone();
            let Some(watching) = &matcher.watching else { continue };
            let Some(captures) = watching.begins.regexp.captures(line) else { continue };
            if !self.active_background.insert(index) {
                continue;
            }
            result = true;
            events.push(CollectorEvent::BackgroundProcessingBegins);
            self.clean_marker_caches();
            self.reset_current_resource(changes);
            match captures.at(watching.begins.file) {
                Some(file) if watching.begins.file > 0 => {
                    let resource = super::problem_matcher::resource(file, &matcher);
                    self.resources_to_clean.entry(matcher.owner.clone()).or_default().insert(resource);
                }
                _ => self.record_resources_to_clean(&matcher.owner, markers),
            }
        }
        result
    }

    fn try_finish(&mut self, line: &str, markers: &dyn Markers, changes: &mut Vec<MarkerChange>, events: &mut Vec<CollectorEvent>) -> bool {
        let mut result = false;
        for index in 0..self.matchers.len() {
            let Some(watching) = &self.matchers[index].matcher.watching else { continue };
            if watching.ends.regexp.find(line).is_none() {
                continue;
            }
            let owner = self.matchers[index].matcher.owner.clone();
            if self.active_background.contains(&index)
                && let Some((owner, resource)) = self.current.clone()
            {
                self.deliver(&owner, &resource, changes);
            }
            if self.active_background.remove(&index) {
                self.reset_current_resource(changes);
                events.push(CollectorEvent::BackgroundProcessingEnds);
                result = true;
                if let Some(resources) = self.resources_to_clean.remove(&owner) {
                    self.clean(&owner, resources, markers, changes);
                }
                self.clean_marker_caches();
            }
        }
        result
    }
}

/// `removeAnsiEscapeCodes`: CSI and OSC sequences and other escapes out of the output.
pub fn strip_ansi(text: &str) -> String {
    if !text.contains('\x1b') {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(char) = chars.next() {
        if char != '\x1b' {
            out.push(char);
            continue;
        }
        match chars.next() {
            Some('[') => {
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
            Some(']') => {
                while let Some(next) = chars.next() {
                    if next == '\x07' || (next == '\x1b' && chars.peek() == Some(&'\\')) {
                        if next == '\x1b' {
                            chars.next();
                        }
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::super::problem_matcher::Registry;
    use super::*;

    struct Service {
        existing: Vec<PathBuf>,
    }

    impl Markers for Service {
        fn resources_of(&self, _: &str) -> Vec<PathBuf> {
            self.existing.clone()
        }
        fn is_open(&self, _: &PathBuf) -> bool {
            false
        }
    }

    fn matcher(registry: &Registry, background: bool) -> ProblemMatcher {
        let mut description = json!({ "owner": "go", "fileLocation": "absolute", "pattern": { "regexp": "^(.*):(\\d+): (.*)$", "message": 3 } });
        if background {
            description["background"] = json!({ "beginsPattern": "^start$", "endsPattern": "^end$" });
        }
        registry.parse(&description, &mut Vec::new()).unwrap()
    }

    #[test]
    fn a_run_reports_its_files_and_cleans_the_others() {
        let registry = Registry::new(&[]);
        let service = Service { existing: vec![PathBuf::from("/old.go"), PathBuf::from("/a.go")] };
        let mut collector = ProblemCollector::new(vec![matcher(&registry, false)], &service);
        let mut changes = Vec::new();
        collector.process_output("\x1b]0;title\n/hidden.go:1: hidden\x07\x1b[31m/a.go:1: x\x1b[0m\r\n/a.go:2: y\n/b.go:3: z", None, &service, &mut changes);
        assert!(changes.is_empty(), "the file is delivered once another file starts, and the last line has no break yet");
        collector.done(&service, &mut changes);
        let MarkerChange::Set { resource, markers, .. } = &changes[0] else { panic!() };
        assert_eq!((resource.as_path(), markers.len()), (std::path::Path::new("/a.go"), 2));
        assert_eq!(changes[1], MarkerChange::Set { owner: "go".into(), resource: "/b.go".into(), markers: vec![json!({ "severity": 8, "startLineNumber": 3, "startColumn": 1, "endLineNumber": 3, "endColumn": (1u64 << 31) - 1, "message": "z" })] });
        assert_eq!(changes[2], MarkerChange::Remove { owner: "go".into(), resources: vec!["/old.go".into()] });
        assert_eq!(collector.number_of_matches, 3);
    }

    /// `process_output` when it read the pending line from its start on every packet.
    fn process_output_from_the_start(collector: &mut ProblemCollector, data: &str, conpty: Option<(usize, usize)>, markers: &dyn Markers, changes: &mut Vec<MarkerChange>) -> Vec<CollectorEvent> {
        collector.partial_line.push_str(data);
        let mut events = Vec::new();
        let mut start = 0;
        let repaint = conpty.filter(|&(_, rows)| rows > 1 && collector.partial_line.contains('\r')).map(|(cols, rows)| (cols, format!("\r\n\x1b[{};{cols}H", rows - 1)));
        while let Some(offset) = collector.partial_line[start..].find(['\n', '\r']) {
            let index = start + offset;
            if let Some((_, title)) = collector.partial_line[..index].rsplit_once("\x1b]")
                && !title.contains('\x07') && !title.contains("\x1b\\")
            {
                start = index + 1;
                continue;
            }
            let end = &collector.partial_line[index..];
            let mut pending = false;
            if let Some((cols, repaint)) = &repaint && index >= *cols {
                if let Some(next) = end.strip_prefix(repaint)
                    && let Some(cell) = next.chars().next()
                    && collector.partial_line[..index].ends_with(cell)
                {
                    collector.partial_line.drain(index..index + repaint.len() + cell.len_utf8());
                    collector.watch_reported = false;
                    start = index;
                    continue;
                }
                pending = repaint.starts_with(end);
            }
            let line = strip_ansi(&collector.partial_line[..index]);
            if pending {
                if !collector.watch_reported && collector.is_watching() {
                    collector.watch_reported = collector.try_begin(&line, markers, changes, &mut events) || collector.try_finish(&line, markers, changes, &mut events);
                }
                collector.reset_current_resource(changes);
                break;
            }
            let after = index + if end.starts_with("\r\n") { 2 } else { 1 };
            collector.partial_line.drain(..after);
            start = 0;
            events.extend(collector.process_line(&line, markers, changes));
        }
        events
    }

    /// The lines read from `packets` that match no pattern, after both ways to read them agree on every packet.
    fn lines(matcher: &ProblemMatcher, packets: &[&str], conpty: Option<(usize, usize)>) -> Vec<String> {
        let service = Service { existing: vec![PathBuf::from("/old.go")] };
        let [mut collector, mut expected] = [(); 2].map(|()| {
            let mut collector = ProblemCollector::new(vec![matcher.clone()], &service);
            collector.buffer_length = usize::MAX;
            collector
        });
        let (mut changes, mut expected_changes) = (Vec::new(), Vec::new());
        for packet in packets {
            let events = collector.process_output(packet, conpty, &service, &mut changes);
            assert_eq!(events, process_output_from_the_start(&mut expected, packet, conpty, &service, &mut expected_changes), "{packets:?}");
            assert_eq!(changes, expected_changes, "{packets:?}");
            assert_eq!(collector.buffer, expected.buffer, "{packets:?}");
            assert_eq!((&collector.partial_line, collector.watch_reported), (&expected.partial_line, expected.watch_reported), "{packets:?}");
        }
        collector.done(&service, &mut changes);
        expected.done(&service, &mut expected_changes);
        assert_eq!((&collector.buffer, changes), (&expected.buffer, expected_changes), "{packets:?}");
        collector.buffer
    }

    #[test]
    fn a_packet_boundary_at_any_byte_keeps_the_lines() {
        let matcher = matcher(&Registry::new(&[]), true);
        let output = "start\r\na\rb\n\u{e9}\x1b]0;t\r\nu\n\x07c\x1b]0;v\nw\x1b\\\r\nabc\r\n\x1b[2;3Hcdef\nend\r\ng";
        assert_eq!(lines(&matcher, &[output], None), ["a", "b", "\u{e9}c", "abc", "cdef", "g"]);
        assert_eq!(lines(&matcher, &[output], Some((3, 3))), ["a", "b", "\u{e9}c", "abcdef", "g"]);
        assert_eq!(lines(&matcher, &["a\r", "\nb"], None), ["a", "", "b"], "a CRLF in two packets is two breaks");
        let boundaries: Vec<usize> = (0..=output.len()).filter(|&index| output.is_char_boundary(index)).collect();
        for (position, &first) in boundaries.iter().enumerate() {
            for &second in &boundaries[position..] {
                for conpty in [None, Some((3, 3))] {
                    lines(&matcher, &[&output[..first], &output[first..second], &output[second..]], conpty);
                }
            }
        }
    }

    #[test]
    fn random_packets_give_the_lines_of_a_read_from_the_start() {
        let matcher = matcher(&Registry::new(&[]), true);
        let pieces = ["a", "b", "\u{e9}", "\n", "\r", "\r\n", "\x1b]", "\x07", "\x1b\\", "\x1b", "]", "\\", "\x1b[31m", "\r\n\x1b[2;3H", "start\r\n", "end\r\n"];
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut below = |limit: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % limit as u64) as usize
        };
        for _ in 0..5000 {
            let mut packets = vec![String::new()];
            for _ in 0..below(40) {
                for char in pieces[below(pieces.len())].chars() {
                    if below(4) == 0 {
                        packets.push(String::new());
                    }
                    packets.last_mut().unwrap().push(char);
                }
            }
            let packets: Vec<&str> = packets.iter().map(String::as_str).collect();
            lines(&matcher, &packets, [None, Some((3, 3))][below(2)]);
        }
    }

    #[test]
    fn conpty_repaints_the_last_cell_when_a_task_line_wraps() {
        let service = Service { existing: Vec::new() };
        let mut collector = ProblemCollector::new(vec![matcher(&Registry::new(&[]), false)], &service);
        let mut changes = Vec::new();
        for chunk in ["/src/mai\r\n", "\x1b[2;", "8Hin.go:2: x\r\n\x1b[2;8H/b.go:3: y\r\n"] {
            collector.process_output(chunk, Some((8, 3)), &service, &mut changes);
        }
        assert!(matches!(changes.first(), Some(MarkerChange::Set { resource, .. }) if resource == std::path::Path::new("/src/main.go")));
        collector.done(&service, &mut changes);
        assert_eq!(collector.number_of_matches, 2);
    }

    #[test]
    fn a_background_cycle_begins_and_ends_with_its_patterns() {
        let registry = Registry::new(&[]);
        let service = Service { existing: vec![PathBuf::from("/old.go")] };
        let mut collector = ProblemCollector::new(vec![matcher(&registry, true)], &service);
        let mut changes = Vec::new();
        let first = collector.process_output("start\r\n\x1b[3;", Some((3, 4)), &service, &mut changes);
        assert_eq!(first, [CollectorEvent::BackgroundProcessingBegins]);
        let rest = collector.process_output("3Ht.go:1: x\nend\r\n\x1b[3;3H", Some((3, 4)), &service, &mut changes);
        assert_eq!(rest, [CollectorEvent::BackgroundProcessingEnds]);
        assert!(matches!(&changes[0], MarkerChange::Set { resource, .. } if resource == std::path::Path::new("/start.go")));
        assert_eq!(changes[1], MarkerChange::Remove { owner: "go".into(), resources: vec!["/old.go".into()] });
    }
}
