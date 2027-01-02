//! The views each search shows (extensionsViewlet.ts context keys and `when` clauses) and the gallery dates.

use super::*;
use crate::workbench::manage_stores::tests::{both, gallery, installs, red_hat_in, search, unsigned_gallery, wait, workbench_on_stores};

fn titles(value: &str, has_installed: bool) -> Vec<std::borrow::Cow<'static, str>> {
    visible_views(value, has_installed, true, false).into_iter().map(|view| view.title).collect()
}

#[test]
fn default_views_depend_on_installed_extensions() {
    assert_eq!(titles("", false), ["Installed", "Popular", "Recommended"]);
    assert_eq!(titles("", true), ["Installed", "Recommended"]);
    assert_eq!(titles("@sort:name", true), ["Installed", "Recommended"]);
    assert_eq!(titles("@sort:updateDate", true), ["Installed"]);
}

#[test]
fn searches_pick_their_views() {
    assert_eq!(titles("yaml", true), ["Marketplace"]);
    assert_eq!(titles("@popular", true), ["Marketplace"]);
    assert_eq!(titles("category:themes", true), ["Marketplace"]);
    assert_eq!(titles("@installed", true), ["Installed"]);
    assert_eq!(titles("@installed yaml", true), ["Installed"]);
    assert_eq!(titles("@enabled", true), ["Enabled"]);
    assert_eq!(titles("@disabled", true), ["Disabled"]);
    assert_eq!(titles("@outdated", true), ["Available Updates"]);
    assert_eq!(titles("@updates", true), ["Available Updates", "Recently Updated"]);
    assert_eq!(titles("@builtin", true), ["Features", "Themes", "Programming Languages"]);
    assert_eq!(titles("@builtin json", true), ["Builtin"]);
    assert_eq!(titles("@recommended", true), ["Workspace Recommendations", "Other Recommendations"]);
    assert_eq!(visible_views("@recommended", true, false, false).into_iter().map(|view| view.title).collect::<Vec<_>>(), ["Other Recommendations"]);
    assert_eq!(titles("@restartrequired", true), ["Restart Required"]);
    assert_eq!(titles("@contribute:themes", true), ["Installed"]);
}

#[test]
fn a_virtual_workspace_adds_its_unsupported_views() {
    let titles = |virtual_workspace: bool| visible_views("@workspaceUnsupported", true, true, virtual_workspace).into_iter().map(|view| view.title).collect::<Vec<_>>();
    assert_eq!(titles(false), ["Disabled in Restricted Mode", "Limited in Restricted Mode"]);
    assert_eq!(titles(true), ["Disabled in Restricted Mode", "Limited in Restricted Mode", "Disabled in Virtual Workspaces", "Limited in Virtual Workspaces"]);
    let view = visible_views("@workspaceUnsupported:virtualPartial", true, true, true).into_iter().find(|view| view.title == "Disabled in Virtual Workspaces").unwrap();
    assert!(view.lists_nothing(&view.view_query("@workspaceUnsupported:virtualPartial")));
}

#[test]
fn views_turn_the_search_into_their_query() {
    let view = |value: &str, title: &str| visible_views(value, false, true, false).into_iter().find(|view| view.title == title).unwrap().view_query(value);
    assert_eq!(view("", "Installed"), "@installed");
    assert_eq!(view("@sort:name", "Installed"), "@sort:name @installed");
    assert_eq!(view("", "Popular"), "");
    assert_eq!(view("", "Recommended"), "@recommended:all");
    assert_eq!(view("@updates", "Available Updates"), "@outdated");
    assert_eq!(view("@updates", "Recently Updated"), "@recentlyUpdated");
    assert_eq!(view("@builtin", "Themes"), "@builtin category:themes");
}

#[test]
fn reads_gallery_dates() {
    assert_eq!(iso_millis("1970-01-01T00:00:00.000Z"), Some(0.));
    assert_eq!(iso_millis("2024-03-01T12:30:15.5Z"), Some(1_709_296_215_500.));
    assert_eq!(iso_millis("not a date"), None);
}

/// A reload restores the Extensions side bar container before the installed extensions arrive, with no panes of its
/// own. Installing the scan must rebuild the views so the list is not just the empty body below the search box.
#[gpui::test]
fn installed_extensions_restore_the_extensions_view_after_a_reload(cx: &mut gpui::TestAppContext) {
    let app_root = std::path::Path::new(env!("VSCODE_SRC")).to_path_buf();
    let builtins = vec![exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap()];
    let theme = crate::theme::load_theme(&builtins, "Dark Modern").unwrap();
    let (workbench, cx) = cx.add_window_view(|_, cx| {
        let mut workbench = Workbench::new(theme, app_root, None, crate::languages::Languages::new(&[]), crate::default_settings(), crate::host_sync::HostSync::new(std::sync::mpsc::channel().0), cx);
        workbench.side_bar_view = crate::workbench::search_view::SideBarView::Extensions;
        workbench.set_part_hidden(crate::workbench::layout::Part::SideBar, false, cx);
        workbench
    });
    let user_dir = std::env::temp_dir().join(format!("rscode-extensions-reload-{}-{}", crate::test_name(), std::process::id()));
    let _ = std::fs::remove_dir_all(&user_dir);
    std::fs::create_dir_all(&user_dir).unwrap();

    workbench.update(cx, |workbench, cx| workbench.set_installed_extensions(builtins, UserExtensions::new(user_dir.clone(), "1.151.0"), Vec::new(), cx));
    cx.run_until_parked();

    workbench.read_with(cx, |workbench, _| {
        assert!(!workbench.extensions_viewlet.panes.is_empty(), "the restored Extensions view gets its panes back");
        assert!(workbench.extensions_viewlet.panes.iter().any(|pane| !pane.extensions.is_empty()), "the installed extension is listed");
    });
    let _ = std::fs::remove_dir_all(user_dir);
}

/// Extensions can move from the side bar to a panel or the secondary side bar. Showing that container again must
/// initialize the panes even when the window restored the location without them.
#[gpui::test]
fn showing_extensions_in_a_panel_rebuilds_its_views(cx: &mut gpui::TestAppContext) {
    let app_root = std::path::Path::new(env!("VSCODE_SRC")).to_path_buf();
    let themes = exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
    let theme = crate::theme::load_theme(&[themes], "Dark Modern").unwrap();
    let (workbench, cx) = cx.add_window_view(|_, cx| Workbench::new(theme, app_root, None, crate::languages::Languages::new(&[]), crate::default_settings(), crate::host_sync::HostSync::new(std::sync::mpsc::channel().0), cx));
    let user_dir = std::env::temp_dir().join(format!("rscode-extensions-panel-{}-{}", crate::test_name(), std::process::id()));
    let _ = std::fs::remove_dir_all(&user_dir);
    std::fs::create_dir_all(&user_dir).unwrap();

    workbench.update_in(cx, |workbench, window, cx| {
        workbench.move_view_container(VIEWLET_ID, crate::workbench::layout::Part::Panel, window, cx);
        workbench.set_part_hidden(crate::workbench::layout::Part::Panel, true, cx);
        workbench.extensions_viewlet.panes.clear();
        workbench.set_installed_extensions(Vec::new(), UserExtensions::new(user_dir.clone(), "1.151.0"), Vec::new(), cx);
        workbench.show_view_container(VIEWLET_ID, cx);
    });
    cx.run_until_parked();

    workbench.read_with(cx, |workbench, _| {
        assert_eq!(workbench.active_panel_id(), Some(VIEWLET_ID));
        assert!(!workbench.extensions_viewlet.panes.is_empty(), "showing the panel builds the Extensions views");
    });
    let _ = std::fs::remove_dir_all(user_dir);
}

/// Toggling a hidden secondary side bar initializes the restored Extensions container only after its scan has run,
/// and the scan then builds the views if the reveal came first.
#[gpui::test]
fn revealing_extensions_in_the_secondary_side_bar_waits_for_the_scan(cx: &mut gpui::TestAppContext) {
    let app_root = std::path::Path::new(env!("VSCODE_SRC")).to_path_buf();
    let builtins = vec![exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap()];
    let theme = crate::theme::load_theme(&builtins, "Dark Modern").unwrap();
    let (workbench, cx) = cx.add_window_view(|_, cx| Workbench::new(theme, app_root, None, crate::languages::Languages::new(&[]), crate::default_settings(), crate::host_sync::HostSync::new(std::sync::mpsc::channel().0), cx));
    let user_dir = std::env::temp_dir().join(format!("rscode-extensions-auxiliary-{}-{}", crate::test_name(), std::process::id()));
    let _ = std::fs::remove_dir_all(&user_dir);
    std::fs::create_dir_all(&user_dir).unwrap();

    workbench.update_in(cx, |workbench, window, cx| {
        workbench.move_view_container(VIEWLET_ID, crate::workbench::layout::Part::AuxiliaryBar, window, cx);
        workbench.extensions_viewlet.panes.clear();
        workbench.set_part_hidden(crate::workbench::layout::Part::AuxiliaryBar, true, cx);
        workbench.set_part_hidden(crate::workbench::layout::Part::AuxiliaryBar, false, cx);
    });
    cx.run_until_parked();
    workbench.read_with(cx, |workbench, _| {
        assert!(workbench.extensions_viewlet.panes.is_empty(), "a reveal before the installed-extension scan does not initialize the views");
    });

    workbench.update(cx, |workbench, cx| workbench.set_installed_extensions(builtins, UserExtensions::new(user_dir.clone(), "1.151.0"), Vec::new(), cx));
    cx.run_until_parked();
    workbench.read_with(cx, |workbench, _| {
        assert!(!workbench.extensions_viewlet.panes.is_empty(), "the scan initializes the visible secondary side bar container");
    });

    workbench.update(cx, |workbench, cx| {
        workbench.extensions_viewlet.panes.clear();
        workbench.set_part_hidden(crate::workbench::layout::Part::AuxiliaryBar, true, cx);
        workbench.set_part_hidden(crate::workbench::layout::Part::AuxiliaryBar, false, cx);
    });
    cx.run_until_parked();
    workbench.read_with(cx, |workbench, _| {
        assert!(!workbench.extensions_viewlet.panes.is_empty(), "revealing the secondary side bar rebuilds the cleared views");
    });
    let _ = std::fs::remove_dir_all(user_dir);
}

/// extensionsViewlet.ts `ExtensionsViewPaneContainer`: the views are panes; an empty `OutdatedExtensionsView`
/// collapses to its header (`setExpanded(count > 0)`), and a header click stores the expansion in the container's state.
#[gpui::test]
fn the_views_are_panes_and_an_empty_outdated_view_collapses(cx: &mut gpui::TestAppContext) {
    let app_root = std::path::Path::new(env!("VSCODE_SRC")).to_path_buf();
    let themes = exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
    let theme = crate::theme::load_theme(&[themes], "Dark Modern").unwrap();
    let (sender, messages) = std::sync::mpsc::channel();
    let (workbench, cx) = cx.add_window_view(|_, cx| {
        let mut workbench = Workbench::new(theme, app_root.clone(), None, crate::languages::Languages::new(&[]), crate::default_settings(), crate::host_sync::HostSync::new(sender), cx);
        // An empty window starts without the side bar.
        workbench.set_part_hidden(crate::workbench::layout::Part::SideBar, false, cx);
        workbench
    });
    cx.simulate_resize(gpui::size(gpui::px(1024.), gpui::px(768.)));
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command("workbench.extensions.search", vec![serde_json::json!("@updates")], window, cx)));
    cx.run_until_parked();
    let activations: Vec<_> = messages.try_iter().filter(|message| message.method == "$activateByEvent").map(|message| message.args[0].clone()).collect();
    assert_eq!(activations, ["onCommand:workbench.extensions.search", "onLanguage:plaintext", "onLanguage"], "languageService.ts: the search box's model activates `onLanguage` extensions such as Emmet");
    let outdated = cx.debug_bounds("pane-header-workbench.views.extensions.searchOutdated").expect("Available Updates is a pane");
    let recent = cx.debug_bounds("pane-header-workbench.views.extensions.searchRecentlyUpdated").expect("Recently Updated is a pane");
    assert_eq!(recent.top() - outdated.top(), gpui::px(28.), "the empty Available Updates view is its header");
    cx.simulate_click(outdated.center(), gpui::Modifiers::none());
    cx.run_until_parked();
    let state = workbench.read_with(cx, |workbench, _| workbench.workspace_storage.lock().unwrap().get("workbench.view.extensions.state").map(str::to_owned));
    let state: serde_json::Value = serde_json::from_str(&state.expect("the click stores the views' state")).unwrap();
    assert_eq!(state["workbench.views.extensions.searchOutdated"]["collapsed"], serde_json::json!(false));
}

/// A gallery icon that arrives redraws the view its row drew in (the side bar's), not the Workbench and with it
/// every part.
#[gpui::test]
fn an_arriving_icon_redraws_the_rows_view_alone(cx: &mut gpui::TestAppContext) {
    use std::io::{Read, Write};
    let app_root = std::path::Path::new(env!("VSCODE_SRC")).to_path_buf();
    let themes = exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
    let theme = crate::theme::load_theme(&[themes], "Dark Modern").unwrap();
    let (workbench, cx) = cx.add_window_view(|_, cx| {
        let mut workbench = Workbench::new(theme, app_root.clone(), None, crate::languages::Languages::new(&[]), crate::default_settings(), crate::host_sync::HostSync::new(std::sync::mpsc::channel().0), cx);
        workbench.set_part_hidden(crate::workbench::layout::Part::SideBar, false, cx);
        workbench
    });
    cx.update(|window, cx| drop(window.draw(cx)));
    cx.run_until_parked();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/icon.png", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = stream.read(&mut [0; 1024]).unwrap();
        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
    });
    let side_bar = workbench.read_with(cx, |workbench, _| workbench.part_view_entity(crate::workbench::part_view::CachedPart::Grid(crate::workbench::layout::Part::SideBar)).unwrap().clone());
    let (workbench_notified, side_bar_notified) = (std::rc::Rc::new(std::cell::Cell::new(0)), std::rc::Rc::new(std::cell::Cell::new(0)));
    let _observers = cx.update(|_, cx| {
        let (workbench_seen, side_bar_seen) = (workbench_notified.clone(), side_bar_notified.clone());
        (cx.observe(&workbench, move |_, _| workbench_seen.set(workbench_seen.get() + 1)), cx.observe(&side_bar, move |_, _| side_bar_seen.set(side_bar_seen.get() + 1)))
    });

    let icon = exthost::stores::Asset { uri: url.clone(), fallback_uri: url.clone() };
    workbench.update(cx, |workbench, cx| workbench.request_extension_icon(&icon, side_bar.entity_id(), cx));
    cx.run_until_parked();
    server.join().unwrap();
    assert!(workbench.read_with(cx, |workbench, _| workbench.extensions_viewlet.icons.contains_key(&url)));
    assert_eq!(side_bar_notified.get(), 1, "the row's view draws the icon");
    assert_eq!(workbench_notified.get(), 0, "the workbench stays unnotified");
}

/// extensionsWorkbenchService.ts `toggleApplyExtensionToAllProfiles`: the pack members change scope with the pack,
/// a language pack among them stays as it is.
#[gpui::test]
fn apply_to_all_profiles_toggles_the_pack_and_its_members(cx: &mut gpui::TestAppContext) {
    let root = std::env::temp_dir().join(format!("apply-to-all-profiles-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let user = UserExtensions::new(root.join("extensions"), "1.147.0");
    let manifests = [
        ("pack", serde_json::json!({ "extensionPack": ["port.member", "port.de"] })),
        ("member", serde_json::json!({})),
        ("de", serde_json::json!({ "contributes": { "localizations": [{ "languageId": "de" }] } })),
    ];
    for (name, extra) in manifests {
        let folder = root.join(name);
        std::fs::create_dir_all(&folder).unwrap();
        let mut manifest = serde_json::json!({ "name": name, "publisher": "port", "version": "1.0.0", "engines": { "vscode": "^1.80.0" } });
        manifest.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        std::fs::write(folder.join("package.json"), manifest.to_string()).unwrap();
        user.install_folder(&folder).unwrap();
    }
    let app_root = std::path::Path::new(env!("VSCODE_SRC")).to_path_buf();
    let themes = exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
    let theme = crate::theme::load_theme(&[themes], "Dark Modern").unwrap();
    let (workbench, cx) = cx.add_window_view(|_, cx| {
        let mut workbench = Workbench::new(theme, app_root.clone(), None, crate::languages::Languages::new(&[]), crate::default_settings(), crate::host_sync::HostSync::new(std::sync::mpsc::channel().0), cx);
        workbench.extensions_viewlet.user = Some(user.clone_for_profile());
        workbench.rescan_installed_extensions();
        workbench
    });
    let scoped = |workbench: &Workbench| {
        let mut scoped: Vec<_> = workbench.extensions_viewlet.installed.iter().filter(|extension| extension.description["isApplicationScoped"] == true).map(|extension| extension.id.to_lowercase()).collect();
        scoped.sort();
        scoped
    };
    assert_eq!(workbench.read_with(cx, |workbench, _| scoped(workbench)), ["port.de"]);
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command("workbench.extensions.action.toggleApplyToAllProfiles", vec![serde_json::json!("port.pack")], window, cx)));
    assert_eq!(workbench.read_with(cx, |workbench, _| scoped(workbench)), ["port.de", "port.member", "port.pack"]);
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command("workbench.extensions.action.toggleApplyToAllProfiles", vec![serde_json::json!("port.pack")], window, cx)));
    assert_eq!(workbench.read_with(cx, |workbench, _| scoped(workbench)), ["port.de"]);
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn merged_store_pages_follow_the_sort_and_install_count_for_an_empty_query() {
    let order = |value: &str| merge_order(&gallery_options(&Query::parse(value)));
    for value in ["", "@popular", "@sort:installs", "@sort:installs toml"] {
        assert_eq!(order(value), Some(exthost::stores::SortBy::InstallCount), "{value}");
    }
    assert_eq!(order("toml"), None);
    assert_eq!(order("@sort:name toml"), Some(exthost::stores::SortBy::Title));
    assert_eq!(order("@recentlyPublished"), Some(exthost::stores::SortBy::PublishedDate));
}

/// A store's total counts rows it then drops, so the pager stops once the pages asked cover the total.
#[test]
fn a_store_has_more_until_its_pages_cover_its_total() {
    let paging = |pages_loaded: usize, total: usize| StorePaging { store: "open-vsx".into(), snapshot: None, pages_loaded, total, error: None };
    assert!(paging(1, PAGE_SIZE + 1).has_more());
    assert!(!paging(2, 2 * PAGE_SIZE).has_more(), "the second page was the last, however many rows it kept");
    assert!(!StorePaging { error: Some("offline".into()), ..paging(1, 3 * PAGE_SIZE) }.has_more());
}

/// `CopyExtensionAction`: the link line names the extension's own store, and is left out when its store has no page.
#[test]
fn copied_extension_info_names_its_store_and_skips_a_missing_link() {
    let mut mirror = exthost::stores::test_support::vscode_store("mirror", "https://mirror.example/gallery");
    mirror.name = "Company Mirror".into();
    let stores = exthost::stores::Stores::new(vec![exthost::stores::test_support::vscode_store("open-vsx", "https://open-vsx.org/vscode/gallery"), mirror], "1.148.0");
    let gallery = GalleryExtension { id: "pub.ext".into(), name: "ext".into(), version: "1.0.0".into(), publisher_display_name: "Pub".into(), detail_link: "https://mirror.example/item?itemName=pub.ext".into(), store: "mirror".into(), ..Default::default() };
    let extension = Extension { local: None, gallery: Some(gallery.clone()), state: ExtensionState::Uninstalled, enablement: EnablementState::EnabledGlobally, running: false, restart_required: false };
    let last_line = |extension: &Extension| copy_text(&stores, extension).lines().last().unwrap_or_default().to_owned();
    assert_eq!(last_line(&extension), "Company Mirror Link: https://mirror.example/item?itemName=pub.ext");
    let linkless = Extension { gallery: Some(GalleryExtension { detail_link: String::new(), ..gallery }), ..extension };
    assert_eq!(last_line(&linkless), "Publisher: Pub");
    assert_eq!(gallery_link(&linkless), None, "Copy Link copies nothing for it");
}

/// extensionEnablementService.ts `_isDisabledInEnv`: `--disable-extensions` keeps every user extension out of the
/// window and leaves the built-in ones, and `--disable-extension <id>` names one whatever its origin. Neither is
/// written to storage, so the extensions the host starts with are the only place the flags can take effect.
#[test]
fn the_command_line_flags_disable_extensions_at_startup() {
    let dir = std::env::temp_dir().join(format!("rscode-disable-in-env-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let scan = |name: &str, is_builtin: bool| {
        let folder = dir.join(name);
        std::fs::create_dir_all(&folder).unwrap();
        let manifest = serde_json::json!({ "name": name, "publisher": "test", "version": "1.0.0", "engines": { "vscode": "*" } });
        std::fs::write(folder.join("package.json"), manifest.to_string()).unwrap();
        exthost::scan::scan_extension(&folder, is_builtin).unwrap()
    };
    let extensions = [scan("one", false), scan("two", false), scan("builtin", true)];
    let disabled = |disabled_in_env: &[String], disable_all: bool| disabled_at_startup(&extensions, &mut storage::Storage::in_memory(), None, disabled_in_env, disable_all, &[], None, None);
    assert!(disabled(&[], false).is_empty(), "no flag leaves every extension enabled");
    assert_eq!(disabled(&[], true), ["test.one", "test.two"], "--disable-extensions keeps the built-in extensions");
    assert_eq!(disabled(&["test.TWO".to_owned()], false), ["test.two"], "--disable-extension matches the id ignoring case");
    assert_eq!(disabled(&["test.builtin".to_owned()], false), ["test.builtin"], "--disable-extension names a built-in extension too");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rows_added_above_do_not_move_the_list_under_the_reader() {
    // Two rows come before each row the list had.
    let shifted = |row: usize| Some(row + 2);
    let top = |top: f32, focused: Option<usize>| super::anchored_scroll_top(top, 300., focused, shifted);
    assert_eq!(top(0., None), 0.);
    assert_eq!(top(100., None), 100. + 2. * 72.);
    assert_eq!(top(0., Some(1)), 2. * 72.);
    // A focused row out of sight does not hold a list at its top.
    assert_eq!(top(0., Some(40)), 0.);
    // The focused row wins over the top row, and a row that went leaves the list as it was.
    let swapped = |row: usize| [Some(3), Some(0)].get(row).copied().flatten();
    assert_eq!(super::anchored_scroll_top(10., 300., Some(1), swapped), 0.);
    assert_eq!(super::anchored_scroll_top(200., 300., None, swapped), 200.);
}

/// The request of the store at `index` in the first view's current load.
fn request(workbench: &Workbench, index: usize) -> usize {
    let pane = &workbench.extensions_viewlet.panes[0];
    let PageState::Asked(request) = pane.load.as_ref().expect("a load").pages[index] else { panic!("store {index} answered already") };
    request
}

/// A row for each of `ids`. The real response, when the executor runs, must be ignored.
fn answer(workbench: &mut Workbench, index: usize, ids: &[String], cx: &mut Context<Workbench>) {
    let request = request(workbench, index);
    let store = &workbench.extensions_viewlet.panes[0].stores[index].store;
    let rows: Vec<_> = ids.iter().map(|id| GalleryExtension { id: id.clone(), store: store.clone(), is_signed: true, ..GalleryExtension::default() }).collect();
    let page = StorePage { snapshot: None, store: store.clone(), result: Ok((rows, ids.len())) };
    workbench.store_request_finished(request, Some(StoreReply::Page(1, Some(page))), cx);
}

fn fail(workbench: &mut Workbench, index: usize, cx: &mut Context<Workbench>) {
    let store = workbench.extensions_viewlet.panes[0].stores[index].store.clone();
    let page = StorePage { snapshot: None, store, result: Err("offline".into()) };
    workbench.store_request_finished(request(workbench, index), Some(StoreReply::Page(1, Some(page))), cx);
}

/// Queue more stores than there are I/O slots, then replace the search before the simulated dedicated workers
/// get a turn. Neither the old queue nor dispatched work that has not started yet may contact a store.
#[gpui::test]
fn a_new_search_retires_queued_store_requests(cx: &mut gpui::TestAppContext) {
    use exthost::stores::OVERLAP;
    use exthost::stores::test_support::{serve_logged_gallery, vscode_store};
    let (url, requests) = serve_logged_gallery(Vec::new());
    let count = OVERLAP + 2;
    let stores = (0..count).map(|index| vscode_store(&format!("store-{index}"), &format!("{url}/{index}"))).collect();
    let (_fixture, workbench, cx) = workbench_on_stores("retired-search", both(gallery(), gallery()), cx);
    workbench.update_in(cx, |workbench, window, cx| {
        workbench.stores = Stores::new(stores, &crate::VERSION);
        drop(workbench.execute_command("workbench.extensions.search", vec![json!("retired")], window, cx));
        let viewlet = &workbench.extensions_viewlet;
        let pages = &viewlet.panes[0].load.as_ref().unwrap().pages;
        assert_eq!(viewlet.active_store_requests.len(), OVERLAP);
        assert_eq!(pages.iter().filter(|state| matches!(state, PageState::Asked(_))).count(), OVERLAP);
        assert_eq!(pages.iter().filter(|state| matches!(state, PageState::Queued(..))).count(), 2);
        drop(workbench.execute_command("workbench.extensions.search", vec![json!("@id:retired.lookup")], window, cx));
        let viewlet = &workbench.extensions_viewlet;
        assert_eq!(viewlet.active_store_requests.len(), OVERLAP);
        assert!(viewlet.panes[0].id_lookup.as_ref().unwrap().queued.is_some(), "id lookups share the same limit");
        drop(workbench.execute_command("workbench.extensions.search", vec![json!("current")], window, cx));
        let viewlet = &workbench.extensions_viewlet;
        assert_eq!(viewlet.active_store_requests.len(), OVERLAP);
        let load = viewlet.panes[0].load.as_ref().unwrap();
        assert!(!load.is_done() && load.pages.iter().all(|state| matches!(state, PageState::Queued(..))));
    });
    cx.run_until_parked();
    workbench.read_with(cx, |workbench, _| {
        let viewlet = &workbench.extensions_viewlet;
        assert!(viewlet.active_store_requests.is_empty());
        assert!(viewlet.panes[0].load.is_none() && !viewlet.panes[0].loading);
        assert!(viewlet.panes[0].stores.iter().all(|store| store.pages_loaded == 1));
        assert!(workbench.scoped_progress_bar(VIEWLET_ID).is_none());
    });
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), count);
    assert!(requests.iter().all(|body| body.contains("current") && !body.contains("retired")));
}

/// Use GPUI's production scheduler, as in its platform_scheduler.rs dedicated-thread tests. The test
/// scheduler simulates dedicated threads on the UI test thread, which cannot wait for a held HTTP reply.
#[derive(Default)]
struct GalleryDispatcher(std::sync::atomic::AtomicBool);

impl gpui::PlatformDispatcher for GalleryDispatcher {
    fn is_main_thread(&self) -> bool { false }
    fn dispatch(&self, runnable: gpui::RunnableVariant, _: gpui::Priority) {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        runnable.run();
    }
    fn dispatch_on_main_thread(&self, _: gpui::RunnableVariant, _: gpui::Priority) { panic!("gallery I/O used the UI thread") }
    fn dispatch_after(&self, _: Duration, _: gpui::RunnableVariant) { panic!("unexpected timer") }
    fn spawn_realtime(&self, _: Box<dyn FnOnce() + Send>) { panic!("unexpected realtime thread") }
}

/// Prove a normal `spawn` reaches the shared dispatcher, then require both real gallery operations to avoid it.
#[test]
fn gallery_pages_and_id_lookups_run_without_a_shared_gpui_worker() {
    use std::sync::atomic::Ordering;
    let shared = Arc::new(GalleryDispatcher::default());
    let executor = gpui::ForegroundExecutor::new(shared.clone()).background_executor();
    futures::executor::block_on(executor.spawn(async {}));
    assert!(shared.0.swap(false, Ordering::SeqCst), "the control task must use the shared dispatcher");
    let live = Arc::new(());
    let stores = Stores::new(vec![exthost::stores::test_support::vscode_store("third", &gallery())], &crate::VERSION);
    let page = StoreQuery::Page {
        stores: Arc::new(stores.clone()), store: "third".into(),
        options: QueryOptions { text: "toml".into(), page_number: 1, ..Default::default() }, snapshot: None,
    };
    let ids = StoreQuery::Ids {
        stores, query: "@id:redhat.toml".into(),
        infos: vec![ExtensionInfo { id: "redhat.toml".into(), ..Default::default() }],
    };
    let run = |query: StoreQuery| futures::executor::block_on(query.spawn(&executor, Arc::downgrade(&live)));
    let Some(StoreReply::Page(1, Some(page))) = run(page) else { panic!("the third store did not answer") };
    assert_eq!(page.result.unwrap().0[0].store, "third");
    assert!(!shared.0.load(Ordering::SeqCst), "search_page occupied a shared worker");
    let Some(StoreReply::Ids(_, Ok(found))) = run(ids) else { panic!("the id lookup did not answer") };
    assert_eq!(found[0].id, "redhat.toml");
    assert!(!shared.0.load(Ordering::SeqCst), "get_extensions occupied a shared worker");
}

/// A retired, blocked request must not multiply with each edit to the query. Exercise the real dispatcher
/// for the held request and let the normal search command fetch and display all the healthy replies.
#[gpui::test]
fn repeated_searches_cannot_give_one_slow_store_all_the_workers(cx: &mut gpui::TestAppContext) {
    use crate::workbench::manage_stores::tests::gallery_entry;
    use exthost::stores::OVERLAP;
    use exthost::stores::test_support::{Answer, serve_answers, serve_gallery};
    use futures::FutureExt;
    use std::sync::mpsc;

    let (arrived, slow_requests) = mpsc::channel();
    let (release, held) = mpsc::channel();
    let slow = serve_answers(move |_, body| {
        let _ = arrived.send(body.to_owned());
        if body.contains("held") {
            let _ = held.recv_timeout(Duration::from_secs(30));
        }
        Answer::Body(json!({"results": [{"extensions": [], "resultMetadata": []}]}).to_string().into_bytes())
    });
    let entries = (0..=OVERLAP).map(|index| {
        let id = format!("healthy.term{index}");
        let entry = gallery_entry(&id, &[], &[]);
        (id, entry)
    }).collect();
    let (_fixture, workbench, cx) = workbench_on_stores("slow-store-slots", both(slow, serve_gallery(entries)), cx);
    let dispatcher = Arc::new(GalleryDispatcher::default());
    let executor = gpui::ForegroundExecutor::new(dispatcher.clone()).background_executor();
    let live = Arc::new(());
    let (request, mut pending) = workbench.update(cx, |workbench, _| {
        let query = StoreQuery::Page {
            stores: Arc::new(workbench.stores.clone()), store: "open-vsx".into(),
            options: QueryOptions { text: "held".into(), page_number: 1, ..Default::default() }, snapshot: None,
        };
        let viewlet = &mut workbench.extensions_viewlet;
        let request = viewlet.next_request();
        (request, viewlet.dispatch_store_query(request, Arc::downgrade(&live), query, &executor))
    });
    assert!(slow_requests.recv_timeout(Duration::from_secs(10)).unwrap().contains("held"));
    assert!(!dispatcher.0.load(std::sync::atomic::Ordering::SeqCst));
    drop(live);

    for index in 0..=OVERLAP {
        let filtered = index == OVERLAP;
        let query = if filtered { format!("@store:mirror term{index}") } else { format!("term{index}") };
        workbench.update_in(cx, |workbench, window, cx| {
            drop(workbench.execute_command("workbench.extensions.search", vec![json!(query)], window, cx));
            let viewlet = &workbench.extensions_viewlet;
            assert_eq!(viewlet.active_store_requests.len(), 2, "one held request and one healthy search");
            let load = viewlet.panes[0].load.as_ref().unwrap();
            if !filtered {
                assert!(matches!(load.pages[0], PageState::Queued(..)));
            }
            assert!(matches!(load.pages.last(), Some(PageState::Asked(_))));
        });
        if !filtered {
            wait(cx);
        }
        cx.run_until_parked();
        workbench.read_with(cx, |workbench, _| {
            let viewlet = &workbench.extensions_viewlet;
            assert_eq!(viewlet.active_store_requests.len(), 1);
            assert!(viewlet.active_store_requests.contains_key(&request));
            let pane = &viewlet.panes[0];
            assert_eq!(pane.extensions.len(), 1);
            assert_eq!(pane.extensions[0].store(), Some("mirror"));
            assert_eq!(pane.extensions[0].identifier().id, format!("healthy.term{index}"));
            assert_eq!(pane.loading, !filtered);
            assert_eq!(workbench.scoped_progress_bar(VIEWLET_ID).is_some(), !filtered);
        });
    }
    assert!(slow_requests.try_recv().is_err());
    assert!((&mut pending).now_or_never().is_none(), "Mirror finished before the first store replied");
    release.send(()).unwrap();
    let reply = futures::executor::block_on(pending);
    workbench.update(cx, |workbench, cx| workbench.store_request_finished(request, reply, cx));
    cx.run_until_parked();
    workbench.read_with(cx, |workbench, _| {
        assert!(workbench.extensions_viewlet.active_store_requests.is_empty());
        assert_eq!(workbench.extensions_viewlet.panes[0].extensions[0].store(), Some("mirror"));
    });
    assert!(slow_requests.try_recv().is_err(), "retired searches must not be replayed");
}

/// A filtered lookup shares the page's slot for the same endpoint, but another store can answer immediately.
#[gpui::test]
fn filtered_id_lookups_share_the_worker_limit_of_their_store(cx: &mut gpui::TestAppContext) {
    use exthost::stores::test_support::serve_logged_gallery;
    let (first, requests) = serve_logged_gallery(Vec::new());
    let (_fixture, workbench, cx) = workbench_on_stores("filtered-id-slots", both(first, gallery()), cx);
    workbench.update_in(cx, |workbench, window, cx| {
        drop(workbench.execute_command("workbench.extensions.search", vec![json!("@store:open-vsx retired")], window, cx));
        drop(workbench.execute_command("workbench.extensions.search", vec![json!("@store:open-vsx @id:redhat.toml")], window, cx));
        let viewlet = &workbench.extensions_viewlet;
        assert_eq!(viewlet.active_store_requests.len(), 1);
        assert!(viewlet.panes[0].id_lookup.as_ref().unwrap().queued.is_some());
        drop(workbench.execute_command("workbench.extensions.search", vec![json!("@store:mirror @id:redhat.toml")], window, cx));
        let viewlet = &workbench.extensions_viewlet;
        assert_eq!(viewlet.active_store_requests.len(), 2);
        assert!(viewlet.panes[0].id_lookup.as_ref().unwrap().queued.is_none());
    });
    cx.run_until_parked();
    assert!(requests.lock().unwrap().is_empty());
    workbench.read_with(cx, |workbench, _| {
        assert_eq!(workbench.extensions_viewlet.panes[0].extensions[0].store(), Some("mirror"));
        assert!(workbench.extensions_viewlet.active_store_requests.is_empty());
    });
}

#[gpui::test]
fn an_id_lookup_retired_before_io_never_reaches_a_store(cx: &mut gpui::TestAppContext) {
    let (first, requests) = exthost::stores::test_support::serve_logged_gallery(Vec::new());
    let (_fixture, workbench, cx) = workbench_on_stores("retired-id", both(first, gallery()), cx);
    workbench.update_in(cx, |workbench, window, cx| {
        for id in ["retired.lookup", "redhat.toml"] {
            drop(workbench.execute_command("workbench.extensions.search", vec![json!(format!("@id:{id}"))], window, cx));
        }
        assert_eq!(workbench.extensions_viewlet.active_store_requests.len(), 1);
        assert!(workbench.extensions_viewlet.panes[0].id_lookup.as_ref().unwrap().queued.is_some());
    });
    cx.run_until_parked();
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].contains("redhat.toml") && !requests[0].contains("retired.lookup"));
    workbench.read_with(cx, |workbench, _| {
        let pane = &workbench.extensions_viewlet.panes[0];
        assert_eq!(pane.extensions[0].store(), Some("mirror"));
        assert!(pane.id_lookup.is_none() && !pane.loading);
        assert!(workbench.extensions_viewlet.active_store_requests.is_empty());
        assert!(workbench.scoped_progress_bar(VIEWLET_ID).is_none());
    });
}

/// The first server retires the query while the worker is waiting for its answer. The miss must not
/// trigger a second request, even though the same worker normally tries stores in order.
#[gpui::test]
fn an_id_lookup_retired_during_the_first_request_skips_the_next_store(cx: &mut gpui::TestAppContext) {
    use exthost::stores::test_support::{Answer, serve_answers, serve_logged_gallery, vscode_store};
    use futures::FutureExt;

    let live = Arc::new(());
    let token = Arc::downgrade(&live);
    let owner = std::sync::Mutex::new(Some(live));
    let first = serve_answers(move |_, body| {
        if body.contains("redhat.toml") {
            drop(owner.lock().unwrap().take());
        }
        Answer::Body(json!({"results": [{"extensions": [], "resultMetadata": []}]}).to_string().into_bytes())
    });
    let (second, requests) = serve_logged_gallery(Vec::new());
    let query = StoreQuery::Ids {
        stores: Stores::new(vec![vscode_store("first", &first), vscode_store("second", &second)], &crate::VERSION),
        query: "@id:redhat.toml".into(),
        infos: vec![ExtensionInfo { id: "redhat.toml".into(), ..Default::default() }],
    };
    let pending = query.spawn(&cx.background_executor, token.clone());
    cx.run_until_parked();
    assert_eq!(token.strong_count(), 0, "the first store received the request");
    assert!(requests.lock().unwrap().is_empty(), "the second store must never be contacted");
    assert!(pending.now_or_never().expect("the worker released its slot").is_none());
}

/// The UI lists the third store's rows while earlier replies are pending and sorts again on each arrival.
#[gpui::test]
fn a_third_store_lists_while_two_requests_are_still_pending(cx: &mut gpui::TestAppContext) {
    let mut stores = both(gallery(), gallery());
    stores.as_array_mut().unwrap().push(json!({ "id": "third", "type": "vscode", "name": "Third", "url": gallery() }));
    let (_fixture, workbench, cx) = workbench_on_stores("third-store", stores, cx);
    workbench.update_in(cx, |workbench, window, cx| {
        drop(workbench.execute_command("workbench.extensions.search", vec![json!("toml")], window, cx));
        assert_eq!(workbench.extensions_viewlet.active_store_requests.len(), 3);
    });
    wait(cx);
    workbench.update(cx, |workbench, cx| {
        answer(workbench, 2, &["third.toml".into()], cx);
        let pane = &workbench.extensions_viewlet.panes[0];
        assert_eq!(pane.extensions[0].store(), Some("third"));
        assert!(pane.loading && workbench.scoped_progress_bar(VIEWLET_ID).is_some());
        fail(workbench, 1, cx);
        answer(workbench, 0, &["first.toml".into()], cx);
    });
    cx.run_until_parked();
    workbench.read_with(cx, |workbench, _| {
        let pane = &workbench.extensions_viewlet.panes[0];
        assert_eq!(pane.extensions.iter().map(Extension::store).collect::<Vec<_>>(), [Some("open-vsx"), Some("third")]);
        assert!(pane.has_store_errors() && !pane.loading);
        assert!(workbench.extensions_viewlet.active_store_requests.is_empty());
    });
}

/// A failed store can retry while the other one is out. The first request's reply cannot settle its retry.
#[gpui::test]
fn retry_asks_a_store_while_another_is_out(cx: &mut gpui::TestAppContext) {
    let (_fixture, workbench, cx) = workbench_on_stores("retry-out", both(gallery(), gallery()), cx);
    workbench.update_in(cx, |workbench, window, cx| {
        drop(workbench.execute_command("workbench.extensions.search", vec![json!("toml")], window, cx));
        let failed = request(workbench, 0);
        fail(workbench, 0, cx);
        assert!(workbench.extensions_viewlet.panes[0].stores[0].error.is_some());
        workbench.retry_store(0, "open-vsx", cx);
        assert!(workbench.extensions_viewlet.panes[0].stores[0].error.is_none());
        workbench.store_answered(failed, 1, None, cx);
        assert_ne!(request(workbench, 0), failed);
    });
    wait(cx);
    workbench.update(cx, |workbench, cx| {
        answer(workbench, 1, &["second.toml".into()], cx);
        assert!(workbench.scoped_progress_bar(VIEWLET_ID).is_some());
        assert_eq!(workbench.extensions_viewlet.panes[0].extensions.len(), 1);
        answer(workbench, 0, &["first.toml".into()], cx);
        assert!(workbench.scoped_progress_bar(VIEWLET_ID).is_none());
    });
    cx.run_until_parked();
    workbench.read_with(cx, |workbench, _| {
        let pane = &workbench.extensions_viewlet.panes[0];
        assert_eq!(pane.extensions.iter().map(|row| row.identifier().id).collect::<Vec<_>>(), ["first.toml", "second.toml"]);
        assert!(!pane.loading && !pane.has_store_errors());
    });
}

/// Two retries share a load. An overlapping search retires both the old results and any late errors.
#[gpui::test]
fn a_retry_lists_its_rows_while_the_load_it_joined_is_out(cx: &mut gpui::TestAppContext) {
    let (_fixture, workbench, cx) = workbench_on_stores("retry-joins", both(gallery(), gallery()), cx);
    workbench.update_in(cx, |workbench, window, cx| {
        drop(workbench.execute_command("workbench.extensions.search", vec![json!("toml")], window, cx));
        fail(workbench, 0, cx);
        fail(workbench, 1, cx);
        assert!(workbench.scoped_progress_bar(VIEWLET_ID).is_none());
        workbench.retry_store(0, "open-vsx", cx);
        workbench.retry_store(0, "mirror", cx);
    });
    wait(cx);
    workbench.update_in(cx, |workbench, window, cx| {
        answer(workbench, 1, &["previous.toml".into()], cx);
        let previous = request(workbench, 0);
        let pane = &workbench.extensions_viewlet.panes[0];
        assert!(pane.loading && !pane.has_store_errors());
        assert_eq!(pane.extensions[0].identifier().id, "previous.toml");
        assert!(workbench.scoped_progress_bar(VIEWLET_ID).is_some());
        drop(workbench.execute_command("workbench.extensions.search", vec![json!("yaml")], window, cx));
        let error = StorePage { snapshot: None, store: "open-vsx".into(), result: Err("stale".into()) };
        workbench.store_request_finished(previous, Some(StoreReply::Page(1, Some(error))), cx);
        let pane = &workbench.extensions_viewlet.panes[0];
        assert!(pane.extensions.is_empty() && !pane.has_store_errors() && pane.loading);
        answer(workbench, 0, &["next.yaml".into()], cx);
        assert!(workbench.extensions_viewlet.panes[0].extensions.is_empty(), "the new search has its own grace period");
        fail(workbench, 1, cx);
    });
    cx.run_until_parked();
    workbench.read_with(cx, |workbench, _| {
        let pane = &workbench.extensions_viewlet.panes[0];
        assert_eq!(pane.extensions.iter().map(|row| row.identifier().id).collect::<Vec<_>>(), ["next.yaml"]);
        assert_eq!(pane.stores.iter().map(|store| store.error.as_deref()).collect::<Vec<_>>(), [None, Some("offline")]);
        assert_eq!(pane.total, 1);
        assert!(pane.message.is_none() && !pane.loading);
        assert!(workbench.scoped_progress_bar(VIEWLET_ID).is_none());
    });
}

/// Searches again and lists `ids` from the second store while the first one is out: the tasks that ask the stores do
/// not run before the executor does.
fn list_second_store(workbench: &gpui::Entity<Workbench>, ids: &[String], cx: &mut gpui::VisualTestContext) {
    workbench.update(cx, |workbench, cx| workbench.show_extensions_views(true, cx));
    wait(cx);
    workbench.update(cx, |workbench, cx| answer(workbench, 1, ids, cx));
    workbench.read_with(cx, |workbench, _| {
        let pane = &workbench.extensions_viewlet.panes[0];
        assert!(pane.loading && pane.extensions.len() == ids.len() && pane.extensions.iter().all(|extension| extension.store() == Some("mirror")));
    });
}

/// The scroll of a keyboard move goes to the row that has the focus, though late rows come above it before the frame.
#[gpui::test]
fn late_rows_keep_the_scroll_of_a_keyboard_move(cx: &mut gpui::TestAppContext) {
    // Both stores return the same ids. The last row of the first store must not capture the focus.
    let ids = (0..30).map(|index| format!("publisher.toml{index}")).collect::<Vec<_>>();
    let (_fixture, workbench, cx) = workbench_on_stores("queued", both(gallery(), gallery()), cx);
    search(&workbench, cx, "toml");
    list_second_store(&workbench, &ids, cx);
    workbench.update_in(cx, |workbench, window, cx| {
        workbench.extensions_viewlet.list_focus.clone().focus(window, cx);
        drop(workbench.execute_command("list.focusLast", Vec::new(), window, cx));
        assert_eq!(workbench.extensions_viewlet.focused, Some((0, 29)));
        let pending = |workbench: &Workbench| workbench.extensions_viewlet.panes[0].scroll.0.borrow().deferred_scroll_to_item.map(|item| item.item_index);
        assert_eq!(pending(workbench), Some(29));
        answer(workbench, 0, &ids, cx);
        assert_eq!(pending(workbench), Some(59));
        assert_eq!(workbench.extensions_viewlet.selected, Some((0, 59)));
    });
    cx.update(|window, cx| drop(window.draw(cx)));
    workbench.read_with(cx, |workbench, _| {
        let viewlet = &workbench.extensions_viewlet;
        let (_, row) = viewlet.focused.expect("the focused row");
        let focused = &viewlet.panes[0].extensions[row];
        assert_eq!((row, focused.store(), focused.identifier().id.as_str()), (59, Some("mirror"), "publisher.toml29"));
        let handle = viewlet.panes[0].scroll.0.borrow().base_handle.clone();
        assert!(row_shows(row, -f32::from(handle.offset().y), f32::from(handle.bounds().size.height)), "row {row} at {:?}", handle.offset());
    });
}

/// An id-only install asks the stores in order even with the later row open in an editor. The row's own Install
/// still asks its store.
#[gpui::test]
fn rows_listed_early_do_not_choose_the_store_of_an_install_by_id(cx: &mut gpui::TestAppContext) {
    let (fixture, workbench, cx) = workbench_on_stores("early-install", both(gallery(), gallery()), cx);
    let trusted = [red_hat_in(&workbench, cx, "open-vsx"), red_hat_in(&workbench, cx, "mirror")];
    workbench.update(cx, |workbench, _| workbench.trust_publishers(&trusted));
    search(&workbench, cx, "toml");
    let id = "redhat.toml".to_owned();
    list_second_store(&workbench, std::slice::from_ref(&id), cx);
    workbench.update_in(cx, |workbench, window, cx| {
        let row = workbench.extensions_viewlet.panes[0].extensions[0].clone();
        workbench.show_manage_extension_menu(row, false, gpui::point(gpui::px(0.), gpui::px(0.)), window, cx);
        let actions = &workbench.context_menu.as_ref().expect("the manage menu").levels[0].actions;
        let install = actions.iter().position(|action| matches!(action, crate::menus::MenuAction::Command { id, .. } if id == "extensions.install"));
        workbench.run_context_menu_item(0, install.expect("an Install item"), false, window, cx);
    });
    cx.run_until_parked();
    assert_eq!(installs(&fixture.messages), [(id.clone(), "mirror".to_owned())]);

    list_second_store(&workbench, std::slice::from_ref(&id), cx);
    workbench.update_in(cx, |workbench, window, cx| {
        workbench.extensions_viewlet.list_focus.clone().focus(window, cx);
        drop(workbench.execute_command("list.focusLast", Vec::new(), window, cx));
        let opened = workbench.extension_editors.iter().filter_map(|editor| editor.gallery.as_ref()).find(|gallery| gallery.id == id);
        assert_eq!(opened.expect("the visible row opened in an editor").store, "mirror");
        assert!(workbench.extensions_viewlet.panes[0].loading);
        drop(workbench.execute_command("extensions.install", vec![json!(id)], window, cx));
    });
    cx.run_until_parked();
    assert_eq!(installs(&fixture.messages), [(id, "open-vsx".to_owned())]);
}

/// Runs `command` from the manage menu of the second store's row, over which the first store's row of the same id came
/// while the menu was open.
fn run_from_a_menu_under_a_late_row(workbench: &gpui::Entity<Workbench>, command: &str, is_signed: bool, cx: &mut gpui::VisualTestContext) {
    let trusted = [red_hat_in(workbench, cx, "open-vsx"), red_hat_in(workbench, cx, "mirror")];
    workbench.update(cx, |workbench, _| {
        workbench.load_keybindings(crate::keybindings::default_keybindings(&[]), "/nonexistent/User/keybindings.json".into());
        workbench.trust_publishers(&trusted);
    });
    search(workbench, cx, "toml");
    let ids = ["redhat.toml".to_owned()];
    list_second_store(workbench, &ids, cx);
    workbench.update_in(cx, |workbench, window, cx| {
        let mut row = workbench.extensions_viewlet.panes[0].extensions[0].clone();
        row.gallery.as_mut().expect("a gallery row").is_signed = is_signed;
        workbench.show_manage_extension_menu(row, false, gpui::point(gpui::px(0.), gpui::px(0.)), window, cx);
        answer(workbench, 0, &ids, cx);
        assert_eq!(workbench.find_extension(&ids[0]).unwrap().store(), Some("open-vsx"), "the late row comes first");
        let actions = &workbench.context_menu.as_ref().expect("the manage menu").levels[0].actions;
        let item = actions.iter().position(|action| matches!(action, crate::menus::MenuAction::Command { id, .. } if id == command));
        workbench.run_context_menu_item(0, item.expect("the command's item"), false, window, cx);
    });
    cx.run_until_parked();
}

/// Install Specific Version keeps the store of the row its menu was opened on.
#[gpui::test]
fn a_late_row_does_not_change_the_store_of_a_specific_version(cx: &mut gpui::TestAppContext) {
    let (fixture, workbench, cx) = workbench_on_stores("late-version", both(gallery(), gallery()), cx);
    run_from_a_menu_under_a_late_row(&workbench, "workbench.extensions.action.install.anotherVersion", true, cx);
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert_eq!(installs(&fixture.messages), [("redhat.toml".to_owned(), "mirror".to_owned())]);
}

/// Install Anyway skips the signature check for the package of the row its menu was opened on, not another store's.
#[gpui::test]
fn a_late_row_does_not_change_the_store_of_an_unsigned_install(cx: &mut gpui::TestAppContext) {
    let (fixture, workbench, cx) = workbench_on_stores("late-unsigned", both(gallery(), unsigned_gallery()), cx);
    run_from_a_menu_under_a_late_row(&workbench, "workbench.extensions.action.installUnsigned", false, cx);
    workbench.update(cx, |workbench, cx| {
        assert!(workbench.dialogs.first().expect("the confirmation").dialog.message.contains("unknown source"));
        workbench.close_custom_dialog(0, cx);
    });
    cx.run_until_parked();
    assert_eq!(installs(&fixture.messages), [("redhat.toml".to_owned(), "mirror".to_owned())]);
}
