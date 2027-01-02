use super::*;

/// outlineModel.test.ts `fakeSymbolInformation`.
fn symbol(range: Range, name: &str) -> DocumentSymbol {
    DocumentSymbol { name: name.into(), detail: "fake".into(), kind: 16, tags: Vec::new(), container_name: None, range, selection_range: range, children: Vec::new() }
}

fn element(id: &str, range: Range) -> OutlineElement {
    OutlineElement { id: id.into(), symbol: symbol(range, "foo"), children: Vec::new(), marker: None }
}

fn marker(range: Range) -> OutlineMarker {
    OutlineMarker { range, severity: 8 }
}

fn group(children: Vec<OutlineElement>) -> OutlineModel {
    OutlineModel { groups: vec![OutlineGroup { id: "group".into(), label: String::new(), children }], children: OutlineChildren::Elements }
}

fn counts(elements: &[OutlineElement]) -> Vec<Option<usize>> {
    elements.iter().map(|element| element.marker.map(|(count, _)| count)).collect()
}

#[test]
fn outline_element_update_marker() {
    let mut model = group(vec![element("foo1", Range::new(1, 1, 1, 10)), element("foo2", Range::new(2, 1, 5, 1)), element("foo3", Range::new(6, 1, 10, 10))]);
    let mut data = vec![marker(Range::new(6, 1, 6, 7)), marker(Range::new(1, 1, 1, 4)), marker(Range::new(10, 2, 14, 1))];
    data.sort_by_key(|marker| marker.range);
    update_markers(&mut model.groups[0].children, &mut data);
    assert!(data.is_empty(), "all 'stolen'");
    assert_eq!(counts(&model.groups[0].children), [Some(1), None, Some(2)]);
    model.update_markers(&[]);
    assert_eq!(counts(&model.groups[0].children), [None, None, None]);
}

/// outlineModel.test.ts "OutlineElement - updateMarker, elements without markers don't scan all markers" (1.150.0,
/// #350792), without its count of array reads.
#[test]
fn outline_element_update_marker_markers_after_many_elements() {
    let elements = (1..=1000).map(|line| element(&format!("e{line}"), Range::new(line, 1, line, 10))).collect();
    let mut model = group(elements);
    let mut data: Vec<_> = (901..=1000).map(|line| marker(Range::new(line, 2, line, 4))).collect();
    update_markers(&mut model.groups[0].children, &mut data);
    let with_marker: Vec<_> = model.groups[0].children.iter().filter(|element| element.marker.is_some_and(|(count, _)| count == 1)).map(|element| element.id.as_str()).collect();
    assert_eq!((data.len(), with_marker.len(), with_marker[0], with_marker[99]), (0, 100, "e901", "e1000"));
}

#[test]
fn outline_element_update_marker_2() {
    let mut parent = element("A", Range::new(1, 1, 11, 1));
    parent.children = vec![element("A/B", Range::new(2, 4, 5, 4)), element("A/C", Range::new(6, 4, 9, 4))];
    let mut model = group(vec![parent]);
    let check = |model: &mut OutlineModel, data: Vec<OutlineMarker>, parent: Option<usize>, children: [Option<usize>; 2]| {
        model.update_markers(&data);
        let p = &model.groups[0].children[0];
        assert_eq!(p.marker.map(|(count, _)| count), parent);
        assert_eq!(counts(&p.children), children);
    };
    check(&mut model, vec![marker(Range::new(2, 4, 5, 4))], Some(0), [Some(1), None]);
    check(&mut model, vec![marker(Range::new(2, 4, 5, 4)), marker(Range::new(2, 6, 2, 8)), marker(Range::new(7, 6, 7, 8))], Some(0), [Some(2), Some(1)]);
    check(&mut model, vec![marker(Range::new(1, 4, 1, 11)), marker(Range::new(7, 6, 7, 8))], Some(1), [None, Some(1)]);
}

#[test]
fn outline_element_update_marker_multiple_groups() {
    let mut c2 = element("c2", Range::new(1, 1, 7, 1));
    c2.children = vec![element("c2.1", Range::new(1, 3, 2, 19)), element("c2.2", Range::new(4, 1, 6, 10))];
    let mut model = OutlineModel {
        groups: vec![
            OutlineGroup { id: "g1".into(), label: String::new(), children: vec![element("c1", Range::new(1, 1, 11, 1))] },
            OutlineGroup { id: "g2".into(), label: String::new(), children: vec![c2] },
        ],
        children: OutlineChildren::Groups,
    };
    model.update_markers(&[marker(Range::new(1, 1, 2, 8)), marker(Range::new(6, 1, 6, 98))]);
    assert_eq!(model.groups[0].children[0].marker.map(|(count, _)| count), Some(2));
    assert_eq!(counts(&model.groups[1].children[0].children), [Some(1), Some(1)]);
}

/// `create` and `_compact`: empty groups go, one group gives its elements to the root; ids dedupe by start and counter.
#[test]
fn groups_compact_and_ids_dedupe() {
    let one = OutlineModel::new(vec![("A".into(), vec![]), ("B".into(), vec![symbol(Range::new(1, 1, 1, 4), "x"), symbol(Range::new(2, 1, 2, 4), "x"), symbol(Range::new(2, 1, 2, 4), "x")])]);
    assert!(matches!(one.children, OutlineChildren::Elements));
    let ids: Vec<&str> = one.elements().map(|element| element.id.as_str()).collect();
    assert_eq!(ids, ["root/provider_1/x", "root/provider_1/x_2_1", "root/provider_1/x_2_1_0"]);
    let two = OutlineModel::new(vec![("A".into(), vec![symbol(Range::new(1, 1, 1, 4), "x")]), ("B".into(), vec![symbol(Range::new(1, 1, 1, 4), "y")])]);
    assert!(matches!(two.children, OutlineChildren::Groups));
    assert_eq!(two.groups.iter().map(|group| group.label.as_str()).collect::<Vec<_>>(), ["A", "B"]);
}

/// `TreeElement.findId`: only the ids of the same container are taken, and a symbol may bear the id a duplicate would get.
#[test]
fn duplicate_names_get_the_start_then_a_counter_per_container() {
    let at = |line: usize, name: &str| symbol(Range::new(line, 1, line, 4), name);
    let mut parent = at(1, "x");
    parent.children = vec![at(1, "x"), at(2, "x"), at(2, "x")];
    let mut duplicate = at(2, "x");
    duplicate.children = vec![at(2, "x")];
    let model = OutlineModel::new(vec![("A".into(), vec![parent, duplicate, at(2, "x"), at(2, "x"), at(3, "x_4_1"), at(4, "x"), at(4, "x_4_1_0"), at(5, "x/x")]), ("B".into(), vec![at(1, "x")])]);
    let ids = |elements: &[OutlineElement]| elements.iter().map(|element| element.id.clone()).collect::<Vec<_>>();
    let top = &model.groups[0].children;
    assert_eq!(ids(top), ["x", "x_2_1", "x_2_1_0", "x_2_1_1", "x_4_1", "x_4_1_0", "x_4_1_0_4_1", "x/x"].map(|id| format!("root/provider_0/{id}")));
    assert_eq!(ids(&top[0].children), ["x", "x_2_1", "x_2_1_0"].map(|id| format!("root/provider_0/x/{id}")));
    assert_eq!(ids(&top[1].children), ["root/provider_0/x_2_1/x"]);
    assert_eq!(ids(&model.groups[1].children), ["root/provider_1/x"]);
}

/// The ids as they were found before the set: by a scan of the earlier siblings.
fn scanned_id(candidate: &str, start: Option<(usize, usize)>, container_id: &str, siblings: &[String]) -> String {
    let taken = |id: &str| siblings.iter().any(|sibling| sibling == id);
    let mut candidate_id = format!("{container_id}/{candidate}");
    if let Some((line, column)) = start
        && taken(&candidate_id)
    {
        candidate_id = format!("{container_id}/{candidate}_{line}_{column}");
    }
    let mut id = candidate_id.clone();
    let mut index = 0;
    while taken(&id) {
        id = format!("{candidate_id}_{index}");
        index += 1;
    }
    id
}

/// Every symbol under its scanned id, parents first.
fn scanned_elements(symbols: &[DocumentSymbol], container_id: &str, bucket: &mut Vec<(String, DocumentSymbol)>) {
    let mut siblings = Vec::new();
    for symbol in symbols {
        let id = scanned_id(&symbol.name, Some(symbol.range.start), container_id, &siblings);
        siblings.push(id.clone());
        bucket.push((id.clone(), symbol.clone()));
        scanned_elements(&symbol.children, &id, bucket);
    }
}

fn flat_elements(elements: &[OutlineElement], bucket: &mut Vec<(String, DocumentSymbol)>) {
    for element in elements {
        bucket.push((element.id.clone(), element.symbol.clone()));
        flat_elements(&element.children, bucket);
    }
}

/// Trees of few names and starts, so that duplicates, and names equal to a duplicate's id, are common.
#[test]
fn random_symbols_keep_the_ids_of_the_sibling_scan() {
    fn random_symbols(depth: usize, next: &mut impl FnMut(usize) -> usize) -> Vec<DocumentSymbol> {
        let count = if depth == 0 { 0 } else { next(9) };
        let mut symbols = Vec::new();
        for _ in 0..count {
            let name = ["x", "", "x_1_1", "x_1_1_0", "x_1_1_1", "x/x", "x_1", "_1_1"][next(8)];
            let start = (1 + next(2), 1 + next(2));
            let mut symbol = symbol(Range { start, end: (9, 9) }, name);
            symbol.children = random_symbols(depth - 1, next);
            symbols.push(symbol);
        }
        symbols
    }
    for seed in 0..200u64 {
        let mut state = seed * 2654435761 + 1;
        let mut next = |limit: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % limit as u64) as usize
        };
        let answers: Vec<_> = (0..3).map(|order| (format!("Provider {order}"), random_symbols(3, &mut next))).collect();

        let mut expected = Vec::new();
        let mut group_ids: Vec<String> = Vec::new();
        for (order, (label, symbols)) in answers.iter().enumerate() {
            let id = scanned_id(&format!("provider_{order}"), None, "root", &group_ids);
            let mut elements = Vec::new();
            scanned_elements(symbols, &id, &mut elements);
            if !elements.is_empty() {
                group_ids.push(id.clone());
                expected.push((id, label.clone(), elements));
            }
        }
        let mut actual = Vec::new();
        for group in OutlineModel::new(answers).groups {
            let mut elements = Vec::new();
            flat_elements(&group.children, &mut elements);
            actual.push((group.id, group.label, elements));
        }
        assert_eq!(actual, expected, "seed {seed}");
    }
}

/// `getItemEnclosingPosition` and `asListOfDocumentSymbols`.
#[test]
fn enclosing_item_and_flat_list() {
    let mut outer = symbol(Range::new(1, 1, 5, 2), "outer");
    outer.children = vec![symbol(Range::new(2, 3, 3, 4), "inner")];
    let model = OutlineModel::new(vec![("A".into(), vec![outer, symbol(Range::new(7, 1, 7, 9), "last")])]);
    assert_eq!(model.item_enclosing_position((2, 5), None).map(|element| element.symbol.name.as_str()), Some("inner"));
    assert_eq!(model.item_enclosing_position((4, 1), None).map(|element| element.symbol.name.as_str()), Some("outer"));
    assert!(model.item_enclosing_position((6, 1), None).is_none());
    let list: Vec<(String, String)> = model.as_list_of_document_symbols().into_iter().map(|symbol| (symbol.name, symbol.container_name.unwrap())).collect();
    assert_eq!(list, [("outer".into(), String::new()), ("inner".into(), "outer".into()), ("last".into(), String::new())]);
    let path: Vec<&str> = model.path_to("root/provider_0/outer/inner").unwrap().iter().map(|element| element.symbol.name.as_str()).collect();
    assert_eq!(path, ["outer", "inner"]);
}
