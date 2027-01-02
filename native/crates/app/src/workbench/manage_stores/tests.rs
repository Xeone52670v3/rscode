use exthost::stores::test_support::{Answer, serve_answers, serve_gallery, serve_logged_gallery, unsigned, vscode_store};
use exthost::stores::{SETTING, Stores};
use serde_json::json;

use super::{AddStore, MANAGE_STORES, SEARCH_BY_STORE};
use crate::quick_input::Event;
use crate::workbench::Workbench;

fn stores() -> Stores {
    Stores::new(vec![vscode_store("open-vsx", "https://open-vsx.org/vscode/gallery"), vscode_store("example-com", "https://example.com/")], &crate::VERSION)
}

#[test]
fn a_store_url_is_https_or_loopback_http_and_no_store_has() {
    let stores = stores();
    assert_eq!(super::store_url_error(&stores, "http://example.org").as_deref(), Some("Type an https URL, or an http URL on localhost."));
    assert_eq!(super::store_url_error(&stores, "http://127.0.0.1:8080/registry"), None);
    assert_eq!(super::store_url_error(&stores, "http://localhost:8080"), None);
    assert_eq!(super::store_url_error(&stores, "example.org").as_deref(), Some("Type an https URL, or an http URL on localhost."));
    assert_eq!(super::store_url_error(&stores, "https://open-vsx.org/vscode/gallery/").as_deref(), Some("The store 'open-vsx' has this URL."));
    assert_eq!(super::store_url_error(&stores, "https://example.org/registry"), None);
}

#[test]
fn a_store_name_defaults_to_the_host_and_is_unique() {
    let stores = stores();
    assert_eq!(super::unique_store_name(&stores, "https://registry.example.org/api"), "registry.example.org");
    assert_eq!(super::unique_store_name(&stores, "https://example-com:8080/other"), "example-com (2)");
    assert_eq!(super::store_name_error(&stores, "OPEN-VSX").as_deref(), Some("A store named 'open-vsx' exists."));
    assert_eq!(super::store_name_error(&stores, "").as_deref(), Some("Type a name for the store."));
    assert_eq!(super::store_name_error(&stores, "My \"Mirror\"").as_deref(), Some("A store name cannot contain '\"'."));
    assert_eq!(super::store_name_error(&stores, "Mine"), None);
}

/// A product store gets an entry only while the user turns it off, and the entry names only `enabled`, so a later
/// change of the product's store still reaches the user; a store the user added keeps its entry.
#[test]
fn turning_a_store_on_or_off_writes_only_the_difference_from_the_product() {
    let product = vec![json!({ "id": "open-vsx", "name": "Open VSX", "type": "vscode", "url": "https://open-vsx.org/vscode/gallery" })];
    let mut entries = Vec::new();
    super::set_enabled(&mut entries, &product, "open-vsx", false);
    assert_eq!(entries, [json!({ "id": "open-vsx", "enabled": false })]);
    super::set_enabled(&mut entries, &product, "open-vsx", true);
    assert_eq!(entries, Vec::<serde_json::Value>::new());
    let mut entries = vec![json!({ "id": "open-vsx", "url": "https://mirror.example" }), json!({ "id": "mine", "type": "vscode", "url": "https://mine.example" })];
    super::set_enabled(&mut entries, &product, "open-vsx", false);
    super::set_enabled(&mut entries, &product, "mine", false);
    assert_eq!(entries, [json!({ "id": "open-vsx", "url": "https://mirror.example", "enabled": false }), json!({ "id": "mine", "type": "vscode", "url": "https://mine.example", "enabled": false })]);
    super::set_enabled(&mut entries, &product, "open-vsx", true);
    super::set_enabled(&mut entries, &product, "mine", true);
    assert_eq!(entries, [json!({ "id": "open-vsx", "url": "https://mirror.example" }), json!({ "id": "mine", "type": "vscode", "url": "https://mine.example" })]);
}

pub(in crate::workbench) struct Fixture {
    pub(in crate::workbench) dir: std::path::PathBuf,
    pub(in crate::workbench) messages: std::sync::mpsc::Receiver<crate::host_sync::HostMessage>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A workbench whose user `extensions.stores` are `stores` (none for null), with custom dialogs and the side bar
/// showing; the host is a channel.
pub(in crate::workbench) fn workbench_on_stores<'a>(name: &str, stores: serde_json::Value, cx: &'a mut gpui::TestAppContext) -> (Fixture, gpui::Entity<Workbench>, &'a mut gpui::VisualTestContext) {
    let dir = std::env::temp_dir().join(format!("code-gpui-stores-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let user = dir.join("data/User");
    std::fs::create_dir_all(&user).unwrap();
    let mut settings = json!({ "extensions.verifySignature": false, "window.dialogStyle": "custom" });
    if !stores.is_null() {
        settings[SETTING] = stores;
    }
    std::fs::write(user.join("settings.json"), settings.to_string()).unwrap();
    let app_root = std::path::Path::new(env!("VSCODE_SRC")).to_path_buf();
    let themes = exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
    let theme = crate::theme::load_theme(&[themes], "Dark Modern").unwrap();
    let settings = std::sync::Arc::new(std::sync::Mutex::new(config::service::Settings::load(config::registry::Registry::with_extensions(&[]), user, None)));
    let (sender, messages) = std::sync::mpsc::channel();
    let (workbench, cx) = cx.add_window_view(|_, cx| {
        let mut workbench = Workbench::new(theme, app_root, None, crate::languages::Languages::new(&[]), settings, crate::host_sync::HostSync::new(sender), cx);
        workbench.set_part_hidden(crate::workbench::layout::Part::SideBar, false, cx);
        workbench
    });
    (Fixture { dir, messages }, workbench, cx)
}

pub(in crate::workbench) fn search(workbench: &gpui::Entity<Workbench>, cx: &mut gpui::VisualTestContext, value: &str) {
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command("workbench.extensions.search", vec![json!(value)], window, cx)));
    cx.run_until_parked();
}

/// The first view's rows: id and footer.
fn rows(workbench: &gpui::Entity<Workbench>, cx: &mut gpui::VisualTestContext) -> Vec<(String, String)> {
    workbench.read_with(cx, |workbench, _| workbench.extensions_viewlet.panes[0].extensions.iter().map(|extension| (extension.identifier().id, super::super::extensions_list_view::row_publisher(&workbench.stores, extension))).collect())
}

/// The user's own `extensions.stores`, null when the settings do not name it.
fn stores_setting(workbench: &gpui::Entity<Workbench>, cx: &mut gpui::VisualTestContext) -> serde_json::Value {
    let inspected = workbench.read_with(cx, |workbench, _| workbench.settings.lock().unwrap().configuration.inspect(SETTING, &Default::default()));
    inspected.user_local.value.unwrap_or_default()
}

/// The sample entry's asset URLs point at Open VSX. Keep the tests' downloads on the fixture server too.
pub(in crate::workbench) fn gallery_entry(id: &str, dependencies: &[&str], pack: &[&str]) -> serde_json::Value {
    static ASSETS: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| serve_answers(|path, _| {
        if path.contains("Microsoft.VisualStudio.Services.VSIXPackage") {
            Answer::Body(exthost::zip::write_stored(&[("extension/package.json", b"{}")]))
        } else {
            Answer::NotFound
        }
    }));
    let mut entry = exthost::stores::test_support::gallery_entry(id, dependencies, pack);
    for version in entry["versions"].as_array_mut().unwrap() {
        version["assetUri"] = json!(ASSETS.as_str());
        version["fallbackAssetUri"] = json!(ASSETS.as_str());
        for file in version["files"].as_array_mut().unwrap() {
            file["source"] = json!(ASSETS.as_str());
        }
    }
    entry
}

pub(in crate::workbench) fn gallery() -> String {
    serve_gallery(vec![("redhat.toml".into(), gallery_entry("redhat.toml", &[], &[]))])
}

pub(in crate::workbench) fn unsigned_gallery() -> String {
    serve_gallery(vec![("redhat.toml".into(), unsigned(gallery_entry("redhat.toml", &[], &[])))])
}

/// The product's Open VSX moved to `open_vsx`, and the user's Mirror at `mirror`.
pub(in crate::workbench) fn both(open_vsx: String, mirror: String) -> serde_json::Value {
    json!([{ "id": "open-vsx", "url": open_vsx }, { "id": "mirror", "name": "Mirror", "type": "vscode", "url": mirror }, { "id": "zed-community", "enabled": false }])
}

/// The bundled Zed index can be searched without a configured registry.
#[gpui::test]
fn public_zed_catalog_searches_without_settings(cx: &mut gpui::TestAppContext) {
    let (_fixture, workbench, cx) = workbench_on_stores("public-zed", serde_json::Value::Null, cx);
    search(&workbench, cx, "@store:zed-community Catppuccin");
    assert!(rows(&workbench, cx).contains(&("zed.catppuccin".into(), "catppuccin · Zed Community".into())));
    assert!(stores_setting(&workbench, cx).is_null());
}

/// A search lists every enabled store's results in one view, each row naming its store; `@store:` and Filter > Store
/// narrow it to one store.
#[gpui::test]
fn a_search_merges_the_stores_and_each_row_names_its_store(cx: &mut gpui::TestAppContext) {
    let other = serve_gallery(vec![("beta.toml".into(), gallery_entry("beta.toml", &[], &[]))]);
    let (_fixture, workbench, cx) = workbench_on_stores("merge", both(gallery(), other), cx);
    search(&workbench, cx, "toml");
    assert_eq!(rows(&workbench, cx), [("redhat.toml".to_owned(), "Red Hat · Open VSX".to_owned()), ("beta.toml".to_owned(), "Red Hat · Mirror".to_owned())]);
    search(&workbench, cx, "@store:Mirror toml");
    assert_eq!(rows(&workbench, cx).len(), 1);
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command(&format!("{SEARCH_BY_STORE}open-vsx"), Vec::new(), window, cx)));
    cx.run_until_parked();
    assert_eq!(workbench.read_with(cx, |workbench, _| workbench.extensions_viewlet.search.value.clone()), "@store:\"Open VSX\"");
}

/// Filter > Store must select the clicked store even if its display name is another store's id.
#[gpui::test]
fn the_store_filter_disambiguates_a_name_that_is_another_stores_id(cx: &mut gpui::TestAppContext) {
    use crate::menus::MenuAction;

    let (first, first_requests) = serve_logged_gallery(Vec::new());
    let (second, second_requests) = serve_logged_gallery(Vec::new());
    let mut stores = both(first, second);
    stores[0]["name"] = json!("mirror");
    stores[1]["name"] = json!("Other Gallery");
    let (_fixture, workbench, cx) = workbench_on_stores("filter-name-collision", stores, cx);
    for (name, filter) in [("mirror", "open-vsx"), ("Other Gallery", "Other Gallery")] {
        workbench.update_in(cx, |workbench, window, cx| {
            let actions = super::super::extensions_list_view::extensions_filter_actions(&workbench.stores);
            let store = actions.iter().position(|action| matches!(action, MenuAction::Submenu { title, .. } if title == "Store")).unwrap();
            workbench.show_context_menu_actions(actions, &Default::default(), Default::default(), Vec::new(), window, cx);
            workbench.run_context_menu_item(0, store, false, window, cx);
            let submenu = &workbench.context_menu.as_ref().unwrap().levels[1].actions;
            let item = submenu.iter().position(|action| matches!(action, MenuAction::Command { title, .. } if title == name)).unwrap();
            workbench.run_context_menu_item(1, item, false, window, cx);
            assert_eq!(workbench.extensions_viewlet.search.value, crate::extensions_model::store_filter(filter));
        });
        cx.run_until_parked();
        assert_eq!(!first_requests.lock().unwrap().is_empty(), name == "mirror");
        assert_eq!(!second_requests.lock().unwrap().is_empty(), name == "Other Gallery");
        first_requests.lock().unwrap().clear();
        second_requests.lock().unwrap().clear();
    }
}

/// A store that does not answer gets its error row and the others still list; Retry asks that store alone again.
#[gpui::test]
fn an_unreachable_store_has_an_error_row_and_retry_asks_it_again(cx: &mut gpui::TestAppContext) {
    let other = serve_gallery(vec![("beta.toml".into(), gallery_entry("beta.toml", &[], &[]))]);
    let (_fixture, workbench, cx) = workbench_on_stores("retry", both(exthost::stores::test_support::closed_url(), other), cx);
    search(&workbench, cx, "toml");
    let failed = |workbench: &Workbench| workbench.extensions_viewlet.panes[0].stores.iter().filter(|paging| paging.error.is_some()).map(|paging| paging.store.clone()).collect::<Vec<_>>();
    assert_eq!(workbench.read_with(cx, |workbench, _| (failed(workbench), workbench.extensions_viewlet.panes[0].message.clone())), (vec!["open-vsx".to_owned()], None));
    assert_eq!(rows(&workbench, cx).len(), 1);
    let url = gallery();
    workbench.update(cx, |workbench, cx| {
        let mut stores = workbench.stores.all().to_vec();
        stores[0].url = url;
        workbench.stores = Stores::new(stores, &crate::VERSION);
        workbench.retry_store(0, "open-vsx", cx);
    });
    cx.run_until_parked();
    assert!(workbench.read_with(cx, |workbench, _| failed(workbench).is_empty()));
    assert_eq!(rows(&workbench, cx).iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(), ["beta.toml", "redhat.toml"]);
}

/// With every store disabled a search says so and offers Manage Stores; an `@store:` of a disabled store finds nothing.
#[gpui::test]
fn no_enabled_store_offers_manage_stores(cx: &mut gpui::TestAppContext) {
    let (_fixture, workbench, cx) = workbench_on_stores("none", json!([{ "id": "open-vsx", "enabled": false }, { "id": "zed-community", "enabled": false }]), cx);
    let message = |workbench: &Workbench| (workbench.extensions_viewlet.panes[0].no_stores, workbench.extensions_viewlet.panes[0].message.as_ref().map(|(_, message)| message.clone()));
    search(&workbench, cx, "toml");
    assert_eq!(workbench.read_with(cx, |workbench, _| message(workbench)), (true, Some(super::super::extensions_view::no_stores_message())));
    search(&workbench, cx, "@store:\"Open VSX\" toml");
    assert_eq!(workbench.read_with(cx, |workbench, _| message(workbench)), (false, Some("No extensions found.".to_owned())));
}

fn accept_manage_stores(workbench: &gpui::Entity<Workbench>, cx: &mut gpui::VisualTestContext, selected: &[i64]) {
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command(MANAGE_STORES, Vec::new(), window, cx)));
    cx.run_until_parked();
    workbench.update_in(cx, |workbench, window, cx| {
        drop(workbench.with_current_quick_input(window, cx, |input| {
            input.set_selected_items(selected);
            input.accept_from_ui();
        }))
    });
    cx.run_until_parked();
}

fn move_store(workbench: &gpui::Entity<Workbench>, cx: &mut gpui::VisualTestContext, name: &str, action: &str) {
    workbench.update_in(cx, |workbench, window, cx| {
        drop(workbench.with_current_quick_input(window, cx, |input| {
            let item = &input.rows.iter().find(|row| row.item.label == name).unwrap().item;
            let index = item.buttons.iter().position(|button| button.tooltip.as_deref() == Some(action)).expect("store priority button");
            assert!(item.buttons[index].always_visible);
            input.events.push(Event::TriggerItemButton(item.handle, index as i64, None));
        }))
    });
    cx.run_until_parked();
}

/// Priority changes apply on acceptance, survive a later toggle and leave product URLs and verification inherited.
#[gpui::test]
fn product_store_priority_is_staged_and_survives_toggling(cx: &mut gpui::TestAppContext) {
    let (_fixture, workbench, cx) = workbench_on_stores("priority", serde_json::Value::Null, cx);
    let open = |cx: &mut gpui::VisualTestContext| {
        workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command(MANAGE_STORES, Vec::new(), window, cx)));
        cx.run_until_parked();
    };
    open(cx);
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.with_current_quick_input(window, cx, |input| {
        input.set_value("zed".into());
        assert_eq!(input.order.len(), 1);
    })));
    move_store(&workbench, cx, "Zed Community", "Move Up");
    workbench.update_in(cx, |workbench, window, cx| {
        let input = workbench.quick_inputs.current().unwrap();
        assert_eq!(input.order.len(), 2);
        assert_eq!(input.rows[input.order[0]].item.label, "Zed Community");
        assert_eq!(input.active_handles(), [input.rows[input.order[0]].item.handle]);
        workbench.hide_quick_input_by_id(input.id, window, cx);
    });
    cx.run_until_parked();
    assert!(stores_setting(&workbench, cx).is_null());
    open(cx);
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.with_current_quick_input(window, cx, |input| input.set_selected_items(&[1]))));
    move_store(&workbench, cx, "Open VSX", "Move Down");
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.with_current_quick_input(window, cx, |input| input.accept_from_ui())));
    cx.run_until_parked();
    assert_eq!(stores_setting(&workbench, cx), json!([{ "id": "zed-community" }, { "id": "open-vsx", "enabled": false }]));
    accept_manage_stores(&workbench, cx, &[0, 1]);
    assert_eq!(stores_setting(&workbench, cx), json!([{ "id": "zed-community" }, { "id": "open-vsx" }]));
    workbench.read_with(cx, |workbench, _| {
        let stores = workbench.configured_stores();
        assert_eq!(stores.enabled().map(|store| store.id.as_str()).collect::<Vec<_>>(), ["zed-community", "open-vsx"]);
    });
}

/// Both stores carry the same id. Search and an unqualified install follow the new order, an explicit source wins.
#[gpui::test]
fn store_priority_changes_search_and_install_resolution(cx: &mut gpui::TestAppContext) {
    let mut settings = both(gallery(), gallery());
    settings[1]["extra"] = json!("keep");
    let (_fixture, workbench, cx) = workbench_on_stores("priority-install", settings.clone(), cx);
    search(&workbench, cx, "toml");
    assert_eq!(rows(&workbench, cx)[0].1, "Red Hat · Open VSX");
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command(MANAGE_STORES, Vec::new(), window, cx)));
    cx.run_until_parked();
    move_store(&workbench, cx, "Mirror", "Move Up");
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.with_current_quick_input(window, cx, |input| input.accept_from_ui())));
    cx.run_until_parked();
    settings.as_array_mut().unwrap().swap(0, 1);
    assert_eq!(stores_setting(&workbench, cx), settings);
    assert_eq!(rows(&workbench, cx)[0].1, "Red Hat · Mirror");
    let stores = workbench.read_with(cx, |workbench, _| workbench.configured_stores());
    assert_eq!(stores.installable_extension("redhat.toml", None, false, None).unwrap().store, "mirror");
    assert_eq!(stores.installable_extension("redhat.toml", None, false, Some("open-vsx")).unwrap().store, "open-vsx");
}

/// Manage Stores lists every store, checked while enabled, with Remove Store only on a store the user added;
/// accepting writes `enabled`, and the shown views query the stores again.
#[gpui::test]
fn manage_stores_enables_the_checked_stores_and_the_views_follow(cx: &mut gpui::TestAppContext) {
    let other = serve_gallery(vec![("beta.toml".into(), gallery_entry("beta.toml", &[], &[]))]);
    let (_fixture, workbench, cx) = workbench_on_stores("toggle", both(gallery(), other), cx);
    search(&workbench, cx, "toml");
    assert_eq!(rows(&workbench, cx).len(), 2);
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command(MANAGE_STORES, Vec::new(), window, cx)));
    cx.run_until_parked();
    let shown = workbench.read_with(cx, |workbench, _| {
        let input = workbench.quick_inputs.current().expect("the pick");
        let rows: Vec<_> = input.order.iter().map(|row| (input.rows[*row].item.label.clone(), input.rows[*row].item.buttons.len())).collect();
        (input.title.clone(), input.custom_label.clone(), input.selected_handles(), rows)
    });
    assert_eq!(shown, (Some("Manage Stores".into()), Some("Add Store...".into()), vec![0, 1], vec![("Open VSX".to_owned(), 1), ("Mirror".to_owned(), 3), ("Zed Community".to_owned(), 1)]));
    workbench.update_in(cx, |workbench, window, cx| {
        drop(workbench.with_current_quick_input(window, cx, |input| {
            input.set_selected_items(&[0]);
            input.accept_from_ui();
        }))
    });
    cx.run_until_parked();
    assert_eq!(stores_setting(&workbench, cx)[1]["enabled"], json!(false));
    assert_eq!(workbench.read_with(cx, |workbench, _| workbench.stores.enabled().count()), 1);
    assert_eq!(rows(&workbench, cx), [("redhat.toml".to_owned(), "Red Hat · Open VSX".to_owned())]);
}

/// Without a setting of the user's, accepting Manage Stores unchanged writes nothing; turning the product's store off
/// and on again leaves no setting behind.
#[gpui::test]
fn manage_stores_keeps_an_untouched_setting_empty(cx: &mut gpui::TestAppContext) {
    let (fixture, workbench, cx) = workbench_on_stores("untouched", serde_json::Value::Null, cx);
    let settings_file = fixture.dir.join("data/User/settings.json");
    let before = std::fs::read_to_string(&settings_file).unwrap();
    assert!(workbench.read_with(cx, |workbench, _| workbench.extensions_viewlet.panes.is_empty()), "no view asks the product's Open VSX");
    accept_manage_stores(&workbench, cx, &[0, 1]);
    assert_eq!(std::fs::read_to_string(&settings_file).unwrap(), before);
    accept_manage_stores(&workbench, cx, &[1]);
    assert_eq!(stores_setting(&workbench, cx), json!([{ "id": "open-vsx", "enabled": false }]));
    accept_manage_stores(&workbench, cx, &[0, 1]);
    assert_eq!(stores_setting(&workbench, cx), serde_json::Value::Null);
    assert!(!std::fs::read_to_string(&settings_file).unwrap().contains(SETTING));
}

/// A list an `ExtensionStores` policy sets cannot change: Manage Stores says so instead of opening.
#[gpui::test]
fn a_policy_list_cannot_be_managed(cx: &mut gpui::TestAppContext) {
    let (_fixture, workbench, cx) = workbench_on_stores("policy", json!([{ "id": "open-vsx", "enabled": false }]), cx);
    workbench.update(cx, |workbench, _| {
        let policy = json!([{ "id": "company", "type": "vscode", "url": exthost::stores::test_support::closed_url() }]).to_string();
        workbench.settings.lock().unwrap().set_policy_values([("ExtensionStores".to_owned(), json!(policy))].into());
        workbench.stores = workbench.configured_stores();
    });
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command(MANAGE_STORES, Vec::new(), window, cx)));
    cx.run_until_parked();
    workbench.read_with(cx, |workbench, _| {
        assert!(workbench.quick_inputs.current().is_none());
        assert_eq!(workbench.notifications.model.items[0].message.raw, "The extension stores are set by your organization's policy and cannot be changed.");
        assert_eq!(workbench.stores.all().iter().map(|store| store.id.as_str()).collect::<Vec<_>>(), ["company"]);
    });
}

/// Remove Store of a store extensions were installed from says they stay installed and won't update, then drops it.
#[gpui::test]
fn removing_a_store_with_installed_extensions_asks_first(cx: &mut gpui::TestAppContext) {
    let (fixture, workbench, cx) = workbench_on_stores("remove", both(gallery(), gallery()), cx);
    let installed = exthost::scan::ScannedExtension { id: "redhat.toml".into(), location: fixture.dir.clone(), description: json!({ "name": "toml", "publisher": "redhat", "version": "1.0.0", "store": "mirror" }).into() };
    workbench.update(cx, |workbench, _| workbench.extensions = vec![installed]);
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command(MANAGE_STORES, Vec::new(), window, cx)));
    cx.run_until_parked();
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.with_current_quick_input(window, cx, |input| input.events.push(Event::TriggerItemButton(1, 0, None)))));
    cx.run_until_parked();
    let dialog = workbench.update(cx, |workbench, cx| {
        let shown = workbench.dialogs.first().map(|shown| (shown.dialog.message.clone(), shown.dialog.detail.clone())).expect("the dialog");
        workbench.close_custom_dialog(0, cx);
        shown
    });
    assert_eq!(dialog, ("Remove the store 'Mirror'?".into(), Some("1 extension of this profile installed from it stays installed and won't update.".into())));
    cx.run_until_parked();
    assert_eq!(stores_setting(&workbench, cx).as_array().unwrap().iter().map(|store| store["id"].clone()).collect::<Vec<_>>(), [json!("open-vsx"), json!("zed-community")]);
}

/// Add Store... with `url`: the URL step, the probe, the name step with `name` typed, and the confirmation's message
/// and detail; the confirmation is accepted.
fn add_store(workbench: &gpui::Entity<Workbench>, cx: &mut gpui::VisualTestContext, url: &str, name: &str) -> (String, Option<String>, Option<String>) {
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command(MANAGE_STORES, Vec::new(), window, cx)));
    cx.run_until_parked();
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.with_current_quick_input(window, cx, |input| input.events.push(Event::Custom))));
    cx.run_until_parked();
    workbench.update_in(cx, |workbench, window, cx| {
        let id = workbench.quick_inputs.current().unwrap().id;
        workbench.set_add_store_step(id, AddStore::Probing(url.to_owned()), None);
        workbench.probe_store(id, url.to_owned(), window, cx);
    });
    cx.run_until_parked();
    let proposed = workbench.read_with(cx, |workbench, _| workbench.quick_inputs.current().map(|input| input.input_box.value.clone()));
    workbench.update_in(cx, |workbench, window, cx| {
        drop(workbench.with_current_quick_input(window, cx, |input| {
            input.set_value(name.into());
            input.accept_from_ui();
        }))
    });
    cx.run_until_parked();
    let (message, detail) = workbench.update(cx, |workbench, cx| {
        let shown = workbench.dialogs.first().map(|shown| (shown.dialog.message.clone(), shown.dialog.detail.clone())).expect("the confirmation");
        workbench.close_custom_dialog(0, cx);
        shown
    });
    cx.run_until_parked();
    (message, detail, proposed)
}

/// Add Store... asks an https URL, probes which protocol answers it, proposes the host as the name and confirms before
/// the store joins the setting, its id from the host.
#[gpui::test]
fn add_store_probes_names_and_confirms(cx: &mut gpui::TestAppContext) {
    let (_fixture, workbench, cx) = workbench_on_stores("add", json!([{ "id": "open-vsx", "enabled": false }]), cx);
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command(MANAGE_STORES, Vec::new(), window, cx)));
    cx.run_until_parked();
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.with_current_quick_input(window, cx, |input| input.events.push(Event::Custom))));
    cx.run_until_parked();
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.with_current_quick_input(window, cx, |input| input.set_value("http://example.org".into()))));
    let validation = workbench.read_with(cx, |workbench, _| workbench.quick_inputs.current().and_then(|input| input.validation_message.clone()));
    assert_eq!(validation.as_deref(), Some("Type an https URL, or an http URL on localhost."));
    workbench.update_in(cx, |workbench, window, cx| {
        let id = workbench.quick_inputs.current().unwrap().id;
        workbench.hide_quick_input_by_id(id, window, cx);
    });
    let url = serve_gallery(vec![("pub.a".into(), gallery_entry("pub.a", &[], &[]))]);
    let (message, detail, proposed) = add_store(&workbench, cx, &url, "Local");
    assert_eq!((message.as_str(), detail, proposed.as_deref()), ("Extensions from 'Local' run with your user rights. Only add stores you trust.", None, Some("127.0.0.1")));
    assert_eq!(stores_setting(&workbench, cx), json!([{ "id": "open-vsx", "enabled": false }, { "id": "127-0-0-1", "name": "Local", "type": "vscode", "url": url }]));
    assert_eq!(workbench.read_with(cx, |workbench, _| workbench.stores.enabled().map(|store| store.name.clone()).collect::<Vec<_>>()), ["Zed Community", "Local"]);
}

/// A store whose extensions carry no signature joins with `verify: "none"` only after a confirmation that names the
/// check that is lost.
#[gpui::test]
fn adding_a_store_that_signs_nothing_warns_first(cx: &mut gpui::TestAppContext) {
    let (_fixture, workbench, cx) = workbench_on_stores("add-unsigned", json!([{ "id": "open-vsx", "enabled": false }]), cx);
    let url = serve_gallery(vec![("pub.a".into(), unsigned(gallery_entry("pub.a", &[], &[])))]);
    let (_, detail, _) = add_store(&workbench, cx, &url, "Unsigned");
    assert_eq!(detail.as_deref(), Some("This store does not sign its extensions: they install without a signature check, so a package changed on the way or on the store installs unnoticed."));
    assert_eq!(stores_setting(&workbench, cx)[1]["verify"], json!("none"));
    assert_eq!(workbench.read_with(cx, |workbench, _| workbench.stores.get("127-0-0-1").and_then(exthost::stores::Store::signing)), None);
}

/// The extensions of the gallery installs sent to the host, with the store each came from.
pub(in crate::workbench) fn installs(messages: &std::sync::mpsc::Receiver<crate::host_sync::HostMessage>) -> Vec<(String, String)> {
    messages.try_iter().filter_map(|message| match message.extensions {
        Some((exthost::extension_management::Job::InstallGallery(_, extension), _)) => Some((extension.id, extension.store)),
        _ => None,
    }).collect()
}

/// The trust key of Red Hat in the store `id`, a store the user named.
pub(in crate::workbench) fn red_hat_in(workbench: &gpui::Entity<Workbench>, cx: &mut gpui::VisualTestContext, id: &str) -> (String, String) {
    let authority = workbench.read_with(cx, |workbench, _| workbench.stores.get(id).and_then(exthost::stores::Store::publisher_authority)).expect("a store the user named");
    (format!("{authority}/redhat"), "Red Hat".into())
}

/// An install from a row asks the row's store; the trust dialog names the publisher with where it is registered.
#[gpui::test]
fn a_row_installs_from_its_store_after_trusting_the_publisher(cx: &mut gpui::TestAppContext) {
    let (fixture, workbench, cx) = workbench_on_stores("row-install", both(gallery(), gallery()), cx);
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command("extensions.install", vec![json!("redhat.toml"), json!(false), json!("mirror")], window, cx)));
    cx.run_until_parked();
    let message = workbench.update(cx, |workbench, cx| {
        let message = workbench.dialogs.first().map(|shown| shown.dialog.message.clone()).expect("the trust dialog");
        workbench.close_custom_dialog(0, cx);
        message
    });
    assert_eq!(message, "Do you trust the publisher \"Red Hat\"?");
    cx.run_until_parked();
    let (key, _) = red_hat_in(&workbench, cx, "mirror");
    workbench.read_with(cx, |workbench, _| assert!(workbench.user_trusted_publishers().contains(&key)));
    assert_eq!(installs(&fixture.messages), [("redhat.toml".to_owned(), "mirror".to_owned())]);
}

#[gpui::test]
fn publisher_consent_does_not_authorize_a_replacement_store(cx: &mut gpui::TestAppContext) {
    let (fixture, workbench, cx) = workbench_on_stores("publisher-changed", both(gallery(), gallery()), cx);
    let existing = red_hat_in(&workbench, cx, "open-vsx");
    let target = red_hat_in(&workbench, cx, "mirror");
    workbench.update(cx, |workbench, _| workbench.trust_publishers(std::slice::from_ref(&existing)));
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command("extensions.install", vec![json!("redhat.toml"), json!(false), json!("mirror")], window, cx)));
    cx.run_until_parked();
    workbench.update(cx, |workbench, cx| {
        assert!(workbench.dialogs.first().expect("publisher consent").dialog.message.contains("Red Hat"));
        let mut stores = workbench.stores.all().to_vec();
        stores.iter_mut().find(|store| store.id == "mirror").unwrap().url.push_str("/replacement");
        workbench.stores = Stores::new(stores, &crate::VERSION);
        workbench.close_custom_dialog(0, cx);
    });
    cx.run_until_parked();
    assert_eq!(red_hat_in(&workbench, cx, "mirror"), target, "the trust key alone cannot distinguish paths");
    workbench.read_with(cx, |workbench, _| {
        assert_eq!(workbench.notifications.model.items[0].message.raw, "The source of 'redhat.toml' changed or was disabled.");
        assert_eq!(workbench.user_trusted_publishers(), [existing.0]);
    });
    assert!(installs(&fixture.messages).is_empty());
}

pub(in crate::workbench) fn enable_signature_checks(workbench: &Workbench) {
    workbench.settings.lock().unwrap().update_value("extensions.verifySignature", Some(&json!(true)), config::service::Target::User, None, &[]).unwrap();
}

#[gpui::test]
fn enabling_signature_checks_during_consent_prevents_trust_and_download(cx: &mut gpui::TestAppContext) {
    let (fixture, workbench, cx) = workbench_on_stores("signature-consent", both(gallery(), unsigned_gallery()), cx);
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command("extensions.install", vec![json!("redhat.toml"), json!(false), json!("mirror")], window, cx)));
    cx.run_until_parked();
    workbench.update(cx, |workbench, cx| {
        assert!(workbench.dialogs.first().expect("publisher consent").dialog.message.contains("Red Hat"));
        enable_signature_checks(workbench);
        workbench.close_custom_dialog(0, cx);
    });
    cx.run_until_parked();
    workbench.read_with(cx, |workbench, _| {
        assert!(workbench.user_trusted_publishers().is_empty());
        assert_eq!(workbench.notifications.model.items[0].message.raw, "The source of 'redhat.toml' changed or was disabled.");
    });
    assert!(!fixture.dir.join("data/CachedExtensionVSIXs/mirror").exists());
    assert!(installs(&fixture.messages).is_empty());
}

/// Stop after the worker writes the VSIX but before its reply can submit the job to the host.
#[gpui::test]
fn enabling_signature_checks_after_download_prevents_submission(cx: &mut gpui::TestAppContext) {
    let (fixture, workbench, cx) = workbench_on_stores("signature-submission", both(gallery(), unsigned_gallery()), cx);
    let trusted = red_hat_in(&workbench, cx, "mirror");
    workbench.update_in(cx, |workbench, window, cx| {
        workbench.trust_publishers(std::slice::from_ref(&trusted));
        drop(workbench.execute_command("extensions.install", vec![json!("redhat.toml"), json!(false), json!("mirror")], window, cx));
    });
    let cache = fixture.dir.join("data/CachedExtensionVSIXs/mirror");
    while !cache.exists() {
        assert!(cx.executor().tick(), "the gallery download did not start");
    }
    assert!(std::fs::read_dir(cache).unwrap().next().is_some(), "the worker wrote the package");
    workbench.update(cx, |workbench, _| enable_signature_checks(workbench));
    cx.run_until_parked();
    workbench.read_with(cx, |workbench, _| {
        assert_eq!(workbench.user_trusted_publishers(), [trusted.0]);
        assert_eq!(workbench.notifications.model.items[0].message.raw, "The source of 'redhat.toml' changed or was disabled.");
    });
    assert!(installs(&fixture.messages).is_empty());
}

#[gpui::test]
fn install_anyway_is_an_explicit_exception_for_the_selected_package(cx: &mut gpui::TestAppContext) {
    let (fixture, workbench, cx) = workbench_on_stores("signature-exception", both(gallery(), unsigned_gallery()), cx);
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command("workbench.extensions.action.installUnsigned", vec![json!("redhat.toml"), json!(false), json!("mirror")], window, cx)));
    cx.run_until_parked();
    workbench.update(cx, |workbench, cx| {
        assert!(workbench.dialogs.first().expect("Install Anyway").dialog.message.contains("unknown source"));
        workbench.close_custom_dialog(0, cx);
    });
    cx.run_until_parked();
    workbench.update(cx, |workbench, cx| {
        assert!(workbench.dialogs.first().expect("publisher consent").dialog.message.contains("Red Hat"));
        enable_signature_checks(workbench);
        workbench.close_custom_dialog(0, cx);
    });
    cx.run_until_parked();
    assert_eq!(installs(&fixture.messages), [("redhat.toml".into(), "mirror".into())]);
}

/// Settings import can include a disabled extension that is installed but absent from the running set.
/// Both stores publish it. Its recorded store must not interfere with a genuinely missing extension.
#[gpui::test]
fn profile_import_respects_recorded_stores_and_isolates_disabled_ones(cx: &mut gpui::TestAppContext) {
    use futures::FutureExt;
    for enabled in [true, false] {
        let (first, requests) = serve_logged_gallery(vec![
            ("redhat.toml".into(), gallery_entry("redhat.toml", &[], &[])),
            ("second.yaml".into(), gallery_entry("second.yaml", &[], &[])),
        ]);
        let mut stores = both(first, gallery());
        stores[0]["name"] = json!("mirror"); // A label cannot take over the recorded store id.
        stores[1]["enabled"] = json!(enabled);
        let (fixture, workbench, cx) = workbench_on_stores(&format!("profile-origin-{enabled}"), stores, cx);
        let result = workbench.update_in(cx, |workbench, window, cx| {
            set_installed_toml(workbench, &fixture, "mirror", "1.0.0");
            workbench.extensions.clear();
            workbench.extensions_viewlet.builtins = workbench.extensions_viewlet.installed.clone();
            workbench.extensions_viewlet.disabled_in_env.push("redhat.toml".into());
            workbench.install_gallery_extensions(vec!["redhat.toml".into(), "second.yaml".into()], window, cx)
        });
        cx.run_until_parked();
        assert!(requests.lock().unwrap().iter().all(|body| !body.contains("redhat.toml")), "the earlier store must not supply the installed copy");
        workbench.update(cx, |workbench, cx| {
            assert_eq!(workbench.dialogs.len(), 1, "one publisher prompt for the eligible sources");
            workbench.close_custom_dialog(0, cx);
        });
        cx.run_until_parked();
        let expected = [("redhat.toml", "mirror"), ("second.yaml", "open-vsx")];
        for &(id, store) in &expected[usize::from(!enabled)..] {
            let (job, reply) = fixture.messages.try_iter().find_map(|message| message.extensions).expect("an eligible install");
            let exthost::extension_management::Job::InstallGallery(_, extension) = job else { panic!("expected a gallery package") };
            assert_eq!((extension.id.as_str(), extension.store.as_str()), (id, store));
            reply.send(Ok(Vec::new())).unwrap();
            cx.run_until_parked();
        }
        let failures = result.now_or_never().expect("profile import finished");
        assert_eq!(failures.len(), usize::from(!enabled));
        if !enabled {
            assert_eq!(failures[0].0, "redhat.toml");
            assert!(failures[0].1.contains("disabled"));
        }
        assert!(installs(&fixture.messages).is_empty());
    }
}

/// One changed source invalidates the combined profile prompt before it writes either publisher's trust key.
#[gpui::test]
fn a_profile_publisher_prompt_rechecks_the_verification_policy(cx: &mut gpui::TestAppContext) {
    use futures::FutureExt;
    let mirror = serve_gallery(vec![("second.yaml".into(), gallery_entry("second.yaml", &[], &[]))]);
    let (fixture, workbench, cx) = workbench_on_stores("profile-consent", both(gallery(), mirror), cx);
    let result = workbench.update_in(cx, |workbench, window, cx| {
        workbench.install_gallery_extensions(vec!["redhat.toml".into(), "second.yaml".into()], window, cx)
    });
    cx.run_until_parked();
    workbench.update(cx, |workbench, cx| {
        assert!(workbench.dialogs.first().is_some(), "the combined publisher prompt");
        let mut stores = workbench.stores.all().to_vec();
        let mirror = stores.iter_mut().find(|store| store.id == "mirror").unwrap();
        assert_eq!(mirror.verify, exthost::stores::Verify::Gallery);
        mirror.verify = exthost::stores::Verify::None;
        workbench.stores = Stores::new(stores, &crate::VERSION);
        workbench.close_custom_dialog(0, cx);
    });
    cx.run_until_parked();
    let failures = result.now_or_never().expect("the profile install finished");
    assert_eq!(failures.len(), 2);
    assert!(failures.iter().all(|(_, error)| error == "The source of 'second.yaml' changed or was disabled."));
    workbench.read_with(cx, |workbench, _| assert!(workbench.user_trusted_publishers().is_empty()));
    assert!(installs(&fixture.messages).is_empty());
}

#[gpui::test]
fn a_justified_install_reports_a_source_change_to_its_caller(cx: &mut gpui::TestAppContext) {
    let (fixture, workbench, cx) = workbench_on_stores("justification-changed", both(gallery(), gallery()), cx);
    let result = workbench.update_in(cx, |workbench, window, cx| {
        workbench.execute_command("workbench.extensions.installExtension", vec![json!("redhat.toml"), json!({ "justification": "Open a TOML file." })], window, cx)
    });
    let crate::commands::Outcome::Pending(mut result) = result else { panic!("waiting for the prompt") };
    cx.run_until_parked();
    workbench.update(cx, |workbench, cx| {
        assert!(workbench.dialogs.first().expect("install consent").dialog.message.contains("Would you like to install"));
        set_installed_toml(workbench, &fixture, "mirror", "2.0.0");
        workbench.close_custom_dialog(0, cx);
    });
    cx.run_until_parked();
    let error = result.try_recv().unwrap().expect("an install result").unwrap_err();
    assert_eq!(error["message"], "The source of 'redhat.toml' changed or was disabled.");
    assert!(installs(&fixture.messages).is_empty());
}

fn run_row_menu_action(workbench: &mut Workbench, row: crate::extensions_model::Extension, command: &str, window: &mut gpui::Window, cx: &mut gpui::Context<Workbench>) {
    workbench.show_manage_extension_menu(row, false, gpui::point(gpui::px(0.), gpui::px(0.)), window, cx);
    let actions = &workbench.context_menu.as_ref().expect("the manage menu").levels[0].actions;
    let item = actions.iter().position(|action| matches!(action, crate::menus::MenuAction::Command { id, enabled: true, .. } if id == command));
    workbench.run_context_menu_item(0, item.expect(command), false, window, cx);
}

#[gpui::test]
fn install_anyway_consent_is_only_for_the_selected_store(cx: &mut gpui::TestAppContext) {
    let (fixture, workbench, cx) = workbench_on_stores("unsigned-changed", both(gallery(), unsigned_gallery()), cx);
    let trusted = [red_hat_in(&workbench, cx, "open-vsx"), red_hat_in(&workbench, cx, "mirror")];
    workbench.update(cx, |workbench, _| workbench.trust_publishers(&trusted));
    search(&workbench, cx, "toml");
    workbench.update_in(cx, |workbench, window, cx| {
        let row = workbench.extensions_viewlet.panes[0].extensions[1].clone();
        assert_eq!(row.store(), Some("mirror"));
        run_row_menu_action(workbench, row, "workbench.extensions.action.installUnsigned", window, cx);
    });
    cx.run_until_parked();
    workbench.update(cx, |workbench, cx| {
        assert!(workbench.dialogs.first().expect("unsigned package consent").dialog.message.contains("unknown source"));
        set_installed_toml(workbench, &fixture, "open-vsx", "2.0.0");
        workbench.close_custom_dialog(0, cx);
    });
    cx.run_until_parked();
    workbench.read_with(cx, |workbench, _| assert_eq!(workbench.notifications.model.items[0].message.raw, "The source of 'redhat.toml' changed or was disabled."));
    assert!(installs(&fixture.messages).is_empty());
}

/// The same store signed a new package after the search. Offer the ordinary Install action without carrying
/// the old row's signature exception over to that package or to a different store's copy of the same id.
#[gpui::test]
fn install_anyway_refreshes_a_newly_signed_row_without_installing(cx: &mut gpui::TestAppContext) {
    check_newly_signed_row(cx, false);
}

#[gpui::test]
fn install_anyway_cannot_bypass_a_signature_published_during_the_warning(cx: &mut gpui::TestAppContext) {
    check_newly_signed_row(cx, true);
}

fn changing_gallery(before: serde_json::Value, after: serde_json::Value) -> (String, std::sync::Arc<std::sync::atomic::AtomicBool>) {
    use std::sync::atomic::{AtomicBool, Ordering};
    let changed = std::sync::Arc::new(AtomicBool::new(false));
    let published = changed.clone();
    let url = serve_answers(move |_, _| {
        let package = if published.load(Ordering::Relaxed) { &after } else { &before };
        Answer::Body(json!({"results": [{"extensions": [package], "resultMetadata": [{"metadataType": "ResultCount", "metadataItems": [{"name": "TotalCount", "count": 1}]}]}]}).to_string().into_bytes())
    });
    (url, changed)
}

fn check_newly_signed_row(cx: &mut gpui::TestAppContext, during_warning: bool) {
    use std::sync::atomic::Ordering;
    let entry = gallery_entry("redhat.toml", &[], &[]);
    let (mirror, signed) = changing_gallery(unsigned(entry.clone()), entry);
    let (fixture, workbench, cx) = workbench_on_stores(&format!("now-signed-{during_warning}"), both(unsigned_gallery(), mirror), cx);
    workbench.update(cx, |workbench, _| enable_signature_checks(workbench));
    search(&workbench, cx, "toml");
    workbench.update_in(cx, |workbench, window, cx| {
        let row = workbench.extensions_viewlet.panes[0].extensions[1].clone();
        assert_eq!(row.store(), Some("mirror"));
        assert!(!row.gallery.as_ref().unwrap().is_signed);
        workbench.open_extension_editor(row.clone(), false, window, cx);
        signed.store(!during_warning, Ordering::Relaxed);
        run_row_menu_action(workbench, row, "workbench.extensions.action.installUnsigned", window, cx);
    });
    cx.run_until_parked();
    if during_warning {
        workbench.update(cx, |workbench, cx| {
            assert!(workbench.dialogs.first().expect("Install Anyway").dialog.message.contains("unknown source"));
            signed.store(true, Ordering::Relaxed);
            workbench.close_custom_dialog(0, cx);
        });
        cx.run_until_parked();
    }
    workbench.update_in(cx, |workbench, window, _| {
        assert!(workbench.dialogs.is_empty() && workbench.user_trusted_publishers().is_empty());
        assert!(workbench.extension_editors[0].gallery.as_ref().unwrap().is_signed);
        let pane = &workbench.extensions_viewlet.panes[0];
        // The two gallery results come first, followed by the open editor from the mirror.
        let displayed = workbench.displayed_gallery().map(|gallery| (gallery.store.as_str(), gallery.is_signed)).collect::<Vec<_>>();
        assert_eq!(displayed, [("open-vsx", false), ("mirror", true), ("mirror", true)]);
        let row = &pane.extensions[1];
        assert!(row.gallery.as_ref().unwrap().is_signed);
        let actions = workbench.manage_extension_actions(row, false, window);
        let offers = |command: &str| actions.iter().any(|action| matches!(action, crate::menus::MenuAction::Command { id, enabled: true, .. } if id == command));
        assert!(offers("extensions.install"));
        assert!(!offers("workbench.extensions.action.installUnsigned"));
    });
    assert!(!fixture.dir.join("data/CachedExtensionVSIXs/mirror").exists());
    assert!(installs(&fixture.messages).is_empty());
}

#[gpui::test]
fn install_anyway_rejects_another_unsigned_package_at_the_same_version(cx: &mut gpui::TestAppContext) {
    let original = unsigned(gallery_entry("redhat.toml", &[], &[]));
    let mut replacement = original.clone();
    replacement["extensionId"] = json!("replacement-uuid");
    let (mirror, changed) = changing_gallery(original, replacement);
    let (fixture, workbench, cx) = workbench_on_stores("unsigned-replacement", both(gallery(), mirror), cx);
    workbench.update_in(cx, |workbench, window, cx| {
        enable_signature_checks(workbench);
        drop(workbench.execute_command("workbench.extensions.action.installUnsigned", vec![json!("redhat.toml"), json!(false), json!("mirror")], window, cx));
    });
    cx.run_until_parked();
    workbench.update(cx, |workbench, cx| {
        assert!(workbench.dialogs.first().expect("Install Anyway").dialog.message.contains("unknown source"));
        changed.store(true, std::sync::atomic::Ordering::Relaxed);
        workbench.close_custom_dialog(0, cx);
    });
    cx.run_until_parked();
    workbench.read_with(cx, |workbench, _| {
        assert!(workbench.dialogs.is_empty() && workbench.user_trusted_publishers().is_empty());
        assert_eq!(workbench.notifications.model.items[0].message.raw, "The source of 'redhat.toml' changed or was disabled.");
    });
    assert!(!fixture.dir.join("data/CachedExtensionVSIXs/mirror").exists());
    assert!(installs(&fixture.messages).is_empty());
}

/// An editor can still be open after the search has gone away. Reusing the id of its gallery for a signed
/// replacement must not open Install Anyway on the old unsigned row.
#[gpui::test]
fn install_anyway_does_not_use_a_replaced_stores_open_editor(cx: &mut gpui::TestAppContext) {
    let first = gallery();
    let (fixture, workbench, cx) = workbench_on_stores("unsigned-editor", both(first.clone(), unsigned_gallery()), cx);
    search(&workbench, cx, "@store:mirror toml");
    workbench.update_in(cx, |workbench, window, cx| {
        workbench.extensions_viewlet.list_focus.clone().focus(window, cx);
        drop(workbench.execute_command("list.focusLast", Vec::new(), window, cx));
    });
    search(&workbench, cx, "@installed");
    let (replacement, queries) = serve_logged_gallery(vec![("redhat.toml".into(), gallery_entry("redhat.toml", &[], &[]))]);
    workbench.update_in(cx, |workbench, window, cx| {
        let gallery = workbench.extension_editors[0].gallery.as_ref().expect("the unsigned editor");
        assert_eq!((gallery.store.as_str(), gallery.is_signed), ("mirror", false));
        workbench.write_stores(both(first, replacement).as_array().unwrap().clone(), cx);
        assert!(workbench.extension_editors.is_empty());
        assert!(!workbench.editors.all_tabs().any(|tab| tab.document().scheme == super::super::extension_editor::EXTENSION_EDITOR_SCHEME));
        drop(workbench.execute_command("workbench.extensions.action.installUnsigned", vec![json!("redhat.toml"), json!(false), json!("mirror")], window, cx));
    });
    cx.run_until_parked();
    assert!(!queries.lock().unwrap().is_empty(), "the replacement supplies its own metadata");
    workbench.read_with(cx, |workbench, _| assert!(workbench.dialogs.is_empty() && workbench.user_trusted_publishers().is_empty()));
    assert!(installs(&fixture.messages).is_empty());
}

#[gpui::test]
fn replacing_a_gallery_closes_only_its_pages_and_renaming_keeps_them(cx: &mut gpui::TestAppContext) {
    let first = serve_gallery(vec![("first.toml".into(), gallery_entry("first.toml", &[], &[]))]);
    let mirror = serve_gallery(vec![("second.toml".into(), gallery_entry("second.toml", &[], &[]))]);
    let mut stores = both(first, mirror).as_array().unwrap().clone();
    let (fixture, workbench, cx) = workbench_on_stores("retire-editor", json!(stores), cx);
    workbench.update(cx, |workbench, _| {
        set_installed_toml(workbench, &fixture, "open-vsx", "1.0.0");
        // Keep the fixture's local copy in the rescan on a settings change.
        workbench.extensions_viewlet.builtins = workbench.extensions_viewlet.installed.clone();
    });
    search(&workbench, cx, "toml");
    workbench.update_in(cx, |workbench, window, cx| {
        for id in ["redhat.toml", "first.toml", "second.toml"] {
            let extension = workbench.find_extension(id).unwrap();
            workbench.open_extension_editor(extension, false, window, cx);
        }
        let pages = |workbench: &Workbench| workbench.extension_editors.iter().map(|editor| editor.id.clone()).collect::<Vec<_>>();
        stores[1]["name"] = json!("Renamed");
        workbench.write_stores(stores.clone(), cx);
        assert_eq!(pages(workbench), ["redhat.toml", "first.toml", "second.toml"]);
        stores[1]["url"] = json!(gallery());
        workbench.write_stores(stores, cx);
        assert_eq!(pages(workbench), ["redhat.toml", "first.toml"]);
        assert!(workbench.extension_editors[0].gallery.is_none(), "the local page stays open");
    });
    cx.run_until_parked();
    workbench.read_with(cx, |workbench, _| assert_eq!(workbench.extension_editors.len(), 2));
}

/// editorGroupView.ts `doCloseEditor`: only the group losing its last tab can close. The empty
/// group is either already active or the one activated when the gallery group closes.
#[gpui::test]
fn retiring_a_gallery_group_preserves_the_other_empty_group(cx: &mut gpui::TestAppContext) {
    use crate::editor_grid::Direction;

    let mut stores = both(gallery(), gallery()).as_array().unwrap().clone();
    let (fixture, workbench, cx) = workbench_on_stores("retire-group", json!(stores), cx);
    let path = fixture.dir.join("keep.txt");
    std::fs::write(&path, "keep").unwrap();
    let (file, empty) = workbench.update_in(cx, |workbench, window, cx| {
        workbench.open_file(path.clone(), true, window, cx);
        let file = workbench.editors.id;
        let empty = workbench.add_group_beside(Direction::Right);
        workbench.activate_group(empty);
        (file, empty)
    });
    for gallery_active in [false, true] {
        search(&workbench, cx, "@store:mirror toml");
        workbench.update_in(cx, |workbench, window, cx| {
            let group = workbench.add_group_beside(Direction::Right);
            workbench.activate_group(group);
            let extension = workbench.extensions_viewlet.panes[0].extensions[0].clone();
            assert_eq!(extension.store(), Some("mirror"));
            workbench.open_extension_editor(extension, false, window, cx);
            if !gallery_active {
                workbench.activate_group(empty);
            }
            assert_eq!(workbench.editors.group_ids_mru(), if gallery_active { [group, empty, file] } else { [empty, group, file] });
            stores[1]["url"] = json!(gallery());
            workbench.write_stores(stores.clone(), cx);
            assert_eq!(workbench.editors.group_ids_mru(), [empty, file]);
        });
        cx.run_until_parked();
        workbench.read_with(cx, |workbench, _| {
            assert!(workbench.extension_editors.is_empty());
            assert_eq!(workbench.groups_in_grid_order(), [file, empty]);
            assert_eq!(workbench.editors.id, empty);
            assert!(workbench.editors.editors.is_empty());
            assert!(workbench.editors.group_tabs(file).0[0].document().is("file", &path));
        });
    }
}

#[gpui::test]
fn late_editor_and_update_lookups_cannot_restore_a_retired_gallery(cx: &mut gpui::TestAppContext) {
    let (mirror, requests) = serve_logged_gallery(vec![
        ("redhat.toml".into(), gallery_entry("redhat.toml", &[], &[])),
        ("second.yaml".into(), gallery_entry("second.yaml", &[], &[])),
    ]);
    let first = gallery();
    let (fixture, workbench, cx) = workbench_on_stores("late-gallery", both(first.clone(), mirror), cx);
    workbench.update_in(cx, |workbench, window, cx| {
        set_installed_toml(workbench, &fixture, "mirror", "1.0.0");
        workbench.extensions_viewlet.builtins = workbench.extensions_viewlet.installed.clone();
        workbench.open_gallery_extension_editor("second.yaml".into(), window, cx);
        workbench.check_for_updates(cx);
        workbench.write_stores(both(first, gallery()).as_array().unwrap().clone(), cx);
    });
    cx.run_until_parked();
    let requests = requests.lock().unwrap();
    for id in ["redhat.toml", "second.yaml"] {
        assert!(requests.iter().any(|body| body.contains(id)), "the old store answered for {id}");
    }
    workbench.read_with(cx, |workbench, _| {
        assert!(workbench.extension_editors.is_empty());
        assert!(!workbench.extensions_viewlet.gallery.contains_key("redhat.toml"));
        assert!(workbench.outdated_extensions().is_empty());
    });
    assert!(installs(&fixture.messages).is_empty());
}

#[gpui::test]
fn install_anyway_rechecks_the_store_before_showing_the_prompt(cx: &mut gpui::TestAppContext) {
    let (fixture, workbench, cx) = workbench_on_stores("unsigned-lookup", both(gallery(), unsigned_gallery()), cx);
    workbench.update_in(cx, |workbench, window, cx| {
        drop(workbench.execute_command("workbench.extensions.action.installUnsigned", vec![json!("redhat.toml"), json!(false), json!("mirror")], window, cx));
        let mut stores = workbench.stores.all().to_vec();
        stores.iter_mut().find(|store| store.id == "mirror").unwrap().url.push_str("/replacement");
        workbench.stores = Stores::new(stores, &crate::VERSION);
    });
    cx.run_until_parked();
    workbench.read_with(cx, |workbench, _| {
        assert!(workbench.dialogs.is_empty());
        assert_eq!(workbench.notifications.model.items[0].message.raw, "The source of 'redhat.toml' changed or was disabled.");
    });
    assert!(installs(&fixture.messages).is_empty());
}

/// An installed extension installs again only from the store it came from, and never while that store is disabled or
/// removed.
#[gpui::test]
fn an_installed_extension_installs_only_from_its_enabled_store(cx: &mut gpui::TestAppContext) {
    let (fixture, workbench, cx) = workbench_on_stores("recorded-store", both(gallery(), gallery()), cx);
    let installed = |store: &str| exthost::scan::ScannedExtension { id: "redhat.toml".into(), location: fixture.dir.clone(), description: json!({ "name": "toml", "publisher": "redhat", "version": "0.9.0", "store": store }).into() };
    let trusted = red_hat_in(&workbench, cx, "mirror");
    workbench.update(cx, |workbench, _| {
        workbench.trust_publishers(&[trusted]);
        workbench.extensions = vec![installed("mirror")];
    });
    workbench.update(cx, |workbench, cx| drop(workbench.install_from_gallery("redhat.toml".into(), None, false, Some("open-vsx".into()), cx)));
    cx.run_until_parked();
    assert_eq!(installs(&fixture.messages), [("redhat.toml".to_owned(), "mirror".to_owned())]);
    let refusal = |workbench: &mut Workbench, store: &str, cx: &mut gpui::Context<Workbench>| {
        workbench.extensions = vec![installed(store)];
        match workbench.install_from_gallery("redhat.toml".into(), None, false, None, cx) {
            crate::commands::Outcome::Ready(Err(error)) => error.to_string(),
            _ => panic!("refused at once"),
        }
    };
    workbench.update(cx, |workbench, cx| {
        let mut stores = workbench.stores.all().to_vec();
        stores[1].enabled = false;
        workbench.stores = Stores::new(stores, &crate::VERSION);
        assert!(refusal(workbench, "mirror", cx).contains("cannot be installed because its store 'Mirror' is disabled."));
        assert!(refusal(workbench, "gone", cx).contains("cannot be installed because its store 'gone' was removed."));
    });
    cx.run_until_parked();
    assert_eq!(installs(&fixture.messages), []);
}

/// Accepting Manage Stores without a change writes nothing, and a change leaves the entries the stores leave out as
/// they are.
#[gpui::test]
fn manage_stores_writes_only_a_change_of_the_listed_stores(cx: &mut gpui::TestAppContext) {
    let mut stores = both(gallery(), gallery());
    stores.as_array_mut().unwrap().push(json!({ "id": "broken", "type": "other", "url": "https://broken.example" }));
    let (fixture, workbench, cx) = workbench_on_stores("unchanged", stores, cx);
    let settings_file = fixture.dir.join("data/User/settings.json");
    let before = std::fs::read_to_string(&settings_file).unwrap();
    accept_manage_stores(&workbench, cx, &[0, 1]);
    assert_eq!(std::fs::read_to_string(&settings_file).unwrap(), before);
    accept_manage_stores(&workbench, cx, &[1]);
    let written = stores_setting(&workbench, cx);
    assert_eq!((written[0]["enabled"].clone(), written[1].get("enabled").cloned(), written[3].clone()), (json!(false), None, json!({ "id": "broken", "type": "other", "url": "https://broken.example" })));
}

/// A view rebuilt while its query is out drops the answer to the earlier query: a store search lists its rows once,
/// an `@id:` lookup shows only the last answer.
#[gpui::test]
fn a_view_applies_only_the_answer_to_its_last_query(cx: &mut gpui::TestAppContext) {
    let other = serve_gallery(vec![("beta.toml".into(), gallery_entry("beta.toml", &[], &[]))]);
    let (_fixture, workbench, cx) = workbench_on_stores("stale", both(gallery(), other), cx);
    search(&workbench, cx, "toml");
    workbench.update(cx, |workbench, cx| {
        workbench.show_extensions_views(true, cx);
        workbench.show_extensions_views(true, cx);
    });
    cx.run_until_parked();
    assert_eq!(rows(&workbench, cx).len(), 2);

    search(&workbench, cx, "@id:redhat.toml");
    let found = |workbench: &Workbench| workbench.extensions_viewlet.panes.iter().any(|pane| pane.extensions.iter().any(|extension| extension.identifier().id == "redhat.toml"));
    assert!(workbench.read_with(cx, |workbench, _| found(workbench)));
    workbench.update(cx, |workbench, cx| {
        workbench.show_extensions_views(true, cx);
        let mut stores = workbench.stores.all().to_vec();
        stores[0].url = exthost::stores::test_support::closed_url();
        stores[1].url = exthost::stores::test_support::closed_url();
        workbench.stores = Stores::new(stores, &crate::VERSION);
        workbench.show_extensions_views(true, cx);
    });
    cx.run_until_parked();
    let offline = |workbench: &Workbench| workbench.extensions_viewlet.panes.iter().any(|pane| pane.message.as_ref().is_some_and(|(_, message)| message.starts_with("Unable to search the Marketplace")));
    assert_eq!(workbench.read_with(cx, |workbench, _| (found(workbench), offline(workbench))), (false, true));
}

#[gpui::test]
fn disabling_the_last_store_retires_the_pending_id_query_and_its_progress(cx: &mut gpui::TestAppContext) {
    let (first, requests) = serve_logged_gallery(vec![("redhat.toml".into(), gallery_entry("redhat.toml", &[], &[]))]);
    let (_fixture, workbench, cx) = workbench_on_stores("disable-id", both(first, gallery()), cx);
    let shown = |workbench: &Workbench| workbench.scoped_progress_bar(crate::workbench::extensions_view::VIEWLET_ID).is_some();
    workbench.update_in(cx, |workbench, window, cx| {
        drop(workbench.execute_command("workbench.extensions.search", vec![json!("@id:redhat.toml")], window, cx));
    });
    // Let the gallery answer before retiring this request, leaving its result queued for the UI.
    while requests.lock().unwrap().is_empty() {
        assert!(cx.executor().tick(), "the active id query did not start");
    }
    workbench.update(cx, |workbench, cx| {
        assert!(workbench.extensions_viewlet.panes[0].loading);
        assert!(shown(workbench));
        let mut stores = workbench.stores.all().to_vec();
        for store in &mut stores {
            store.enabled = false;
        }
        workbench.stores = Stores::new(stores, &crate::VERSION);
        workbench.reload_extensions_panes(cx);
        assert!(!shown(workbench));
        assert!(!workbench.extensions_viewlet.panes[0].loading);
    });
    cx.run_until_parked();
    workbench.read_with(cx, |workbench, _| {
        let pane = &workbench.extensions_viewlet.panes[0];
        assert!(pane.no_stores && pane.message.is_some());
        assert_eq!(pane.total, 0);
        assert!(pane.extensions.is_empty());
        assert!(!shown(workbench));
    });
}

/// extensionsViewlet.ts `progress`: the container shows its bar while a view's gallery query is out. It goes with the
/// answer, with a failure and when a local query replaces it; a Retry shows it again.
#[gpui::test]
fn the_view_shows_its_progress_bar_while_a_gallery_query_is_out(cx: &mut gpui::TestAppContext) {
    let (_fixture, workbench, cx) = workbench_on_stores("progress", both(gallery(), exthost::stores::test_support::closed_url()), cx);
    let shown = |workbench: &Workbench| workbench.scoped_progress_bar(crate::workbench::extensions_view::VIEWLET_ID).is_some();
    let start = |value: &str, cx: &mut gpui::VisualTestContext| {
        workbench.update_in(cx, |workbench, window, cx| {
            drop(workbench.execute_command("workbench.extensions.search", vec![json!(value)], window, cx));
            shown(workbench)
        })
    };
    // Popular, the empty search's view: Open VSX answers with no row and the Mirror fails.
    assert!(start("", cx));
    cx.run_until_parked();
    workbench.read_with(cx, |workbench, _| {
        let popular = &workbench.extensions_viewlet.panes[1];
        assert_eq!(popular.descriptor.id, "workbench.views.extensions.popular");
        assert_eq!(popular.stores.iter().map(|paging| paging.error.is_some()).collect::<Vec<_>>(), [false, true]);
        assert!(!shown(workbench));
    });

    let retried = workbench.update(cx, |workbench, cx| {
        workbench.retry_store(1, "mirror", cx);
        shown(workbench)
    });
    assert!(retried);
    cx.run_until_parked();
    assert!(!workbench.read_with(cx, |workbench, _| shown(workbench)));

    assert!(start("toml", cx));
    assert!(start("@id:redhat.toml", cx));
    assert!(!start("@installed", cx));
    cx.run_until_parked();
    assert!(!workbench.read_with(cx, |workbench, _| shown(workbench)));
}

/// Moves the clock without running what is due, so that a store's answer can come after a wait no test has to sit out.
pub(in crate::workbench) fn wait(cx: &gpui::VisualTestContext) {
    cx.executor().dispatcher().as_test().unwrap().scheduler().clock().advance(std::time::Duration::from_secs(5));
}

/// The first view's ids and whether it still loads, each time they change, one task at a time.
fn listings(workbench: &gpui::Entity<Workbench>, cx: &mut gpui::VisualTestContext) -> Vec<(Vec<String>, bool)> {
    let mut seen: Vec<(Vec<String>, bool)> = Vec::new();
    while cx.executor().tick() {
        let now = workbench.read_with(cx, |workbench, _| {
            let pane = &workbench.extensions_viewlet.panes[0];
            (pane.extensions.iter().map(|extension| extension.identifier().id).collect(), pane.loading)
        });
        if seen.last() != Some(&now) {
            seen.push(now);
        }
    }
    seen
}

/// A store that takes long does not hold back the rows of the others, and its own take their place in the stores' order.
#[gpui::test(iterations = 10)]
fn a_slow_store_does_not_hold_back_the_others_rows(cx: &mut gpui::TestAppContext) {
    let other = serve_gallery(vec![("beta.toml".into(), gallery_entry("beta.toml", &[], &[]))]);
    let (_fixture, workbench, cx) = workbench_on_stores("slow", both(gallery(), other), cx);
    search(&workbench, cx, "");
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command("workbench.extensions.search", vec![json!("toml")], window, cx)));
    wait(cx);
    let seen = listings(&workbench, cx);
    assert!(seen.iter().any(|(ids, loading)| *loading && ids.len() == 1), "{seen:?}");
    assert_eq!(seen.last().unwrap(), &(vec!["redhat.toml".to_owned(), "beta.toml".to_owned()], false));
}

/// Stores that answer within the grace period list at once: the rows do not come in two steps.
#[gpui::test(iterations = 10)]
fn stores_that_answer_soon_list_together(cx: &mut gpui::TestAppContext) {
    let other = serve_gallery(vec![("beta.toml".into(), gallery_entry("beta.toml", &[], &[]))]);
    let (_fixture, workbench, cx) = workbench_on_stores("soon", both(gallery(), other), cx);
    search(&workbench, cx, "");
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command("workbench.extensions.search", vec![json!("toml")], window, cx)));
    let seen = listings(&workbench, cx);
    assert!(seen.iter().all(|(ids, loading)| *loading != (ids.len() == 2) && ids.len() != 1), "{seen:?}");
    assert_eq!(rows(&workbench, cx).len(), 2);
}

/// The selection stays on its extension when a late store's rows come before it.
#[gpui::test(iterations = 10)]
fn late_rows_keep_the_selected_extension(cx: &mut gpui::TestAppContext) {
    let other = serve_gallery(vec![("beta.toml".into(), gallery_entry("beta.toml", &[], &[]))]);
    let (_fixture, workbench, cx) = workbench_on_stores("selected", both(gallery(), other), cx);
    search(&workbench, cx, "");
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command("workbench.extensions.search", vec![json!("toml")], window, cx)));
    wait(cx);
    let mut selected = None;
    while cx.executor().tick() {
        workbench.update(cx, |workbench, _| {
            let viewlet = &mut workbench.extensions_viewlet;
            if let ([only], None) = (viewlet.panes[0].extensions.as_slice(), &selected) {
                selected = Some(only.identifier().id);
                (viewlet.focused, viewlet.selected) = (Some((0, 0)), Some((0, 0)));
            }
        });
    }
    workbench.read_with(cx, |workbench, _| {
        let viewlet = &workbench.extensions_viewlet;
        let row = viewlet.panes[0].extensions.iter().position(|extension| Some(extension.identifier().id) == selected);
        assert!(row.is_some());
        assert_eq!((viewlet.focused, viewlet.selected), (row.map(|row| (0, row)), row.map(|row| (0, row))));
    });
}

/// A store's error row above the list, come or gone, does not move the rows of a scrolled list.
#[gpui::test]
fn an_error_row_does_not_move_a_scrolled_list(cx: &mut gpui::TestAppContext) {
    let entries = (0..30).map(|index| format!("p{index}.toml")).map(|id| (id.clone(), gallery_entry(&id, &[], &[]))).collect();
    let (_fixture, workbench, cx) = workbench_on_stores("error-row", both(serve_gallery(entries), gallery()), cx);
    search(&workbench, cx, "toml");
    workbench.update(cx, |workbench, _| workbench.extensions_viewlet.focused = None);
    let set = |error: bool, cx: &mut gpui::VisualTestContext| {
        workbench.update(cx, |workbench, cx| {
            workbench.extensions_viewlet.panes[0].stores[1].error = error.then(|| "offline".into());
            cx.notify();
        });
        cx.run_until_parked();
        cx.update(|window, cx| drop(window.draw(cx)));
    };
    // The list's top edge, and where its first row is drawn.
    let handle = workbench.read_with(cx, |workbench, _| workbench.extensions_viewlet.panes[0].scroll.0.borrow().base_handle.clone());
    let place = || (f32::from(handle.bounds().origin.y), f32::from(handle.bounds().origin.y + handle.offset().y));
    set(false, cx);
    let (edge, top) = place();
    set(true, cx);
    assert!(place().0 > edge && place().1 > top, "a list at its top stays there");
    set(false, cx);
    assert_eq!(place(), (edge, top));

    handle.set_offset(gpui::point(gpui::px(0.), gpui::px(-200.)));
    set(false, cx);
    assert_eq!(place(), (edge, top - 200.));
    set(true, cx);
    assert!(place().0 > edge);
    assert_eq!(place().1, top - 200.);
    set(false, cx);
    assert_eq!(place(), (edge, top - 200.));

    // At the top, a focused row holds the list only while it shows.
    handle.set_offset(gpui::point(gpui::px(0.), gpui::px(0.)));
    for (row, holds) in [(1, true), (29, false)] {
        workbench.update(cx, |workbench, _| workbench.extensions_viewlet.focused = Some((0, row)));
        set(false, cx);
        assert_eq!(place(), (edge, top));
        set(true, cx);
        assert!(place().0 > edge);
        assert_eq!(place().1, if holds { top } else { place().0 }, "focused row {row}");
        set(false, cx);
        assert_eq!(place(), (edge, top));
    }
}

/// The Install of a manage menu asks the store of the row it was opened on, though another store lists the id first.
#[gpui::test]
fn a_manage_menu_installs_from_the_store_of_its_row(cx: &mut gpui::TestAppContext) {
    let (fixture, workbench, cx) = workbench_on_stores("menu-install", both(gallery(), gallery()), cx);
    let trusted = red_hat_in(&workbench, cx, "mirror");
    workbench.update(cx, |workbench, _| workbench.trust_publishers(&[trusted]));
    search(&workbench, cx, "toml");
    assert_eq!(rows(&workbench, cx).iter().map(|(_, footer)| footer.as_str()).collect::<Vec<_>>(), ["Red Hat · Open VSX", "Red Hat · Mirror"]);
    workbench.update_in(cx, |workbench, window, cx| {
        let row = workbench.extensions_viewlet.panes[0].extensions[1].clone();
        run_row_menu_action(workbench, row, "extensions.install", window, cx);
    });
    cx.run_until_parked();
    assert_eq!(installs(&fixture.messages), [("redhat.toml".to_owned(), "mirror".to_owned())]);
    assert_eq!(workbench.read_with(cx, |workbench, _| workbench.extensions_viewlet.menu_store.clone()), None, "a later install has no store of the menu");
    workbench.update_in(cx, |workbench, window, cx| {
        let row = workbench.extensions_viewlet.panes[0].extensions[1].clone();
        workbench.show_manage_extension_menu(row, false, gpui::point(gpui::px(0.), gpui::px(0.)), window, cx);
        workbench.hide_context_menu(window, cx);
        assert_eq!(workbench.extensions_viewlet.menu_store, None, "a dismissed menu leaves no store");
    });
}

fn install_specific_version_on_mirror(workbench: &gpui::Entity<Workbench>, cx: &mut gpui::VisualTestContext) {
    workbench.update_in(cx, |workbench, window, cx| {
        let row = workbench.extensions_viewlet.panes[0].extensions.iter().find(|row| row.store() == Some("mirror")).unwrap().clone();
        run_row_menu_action(workbench, row, INSTALL_SPECIFIC_VERSION, window, cx);
    });
    cx.run_until_parked();
}

const INSTALL_SPECIFIC_VERSION: &str = "workbench.extensions.action.install.anotherVersion";
type ActivationReply = futures::channel::oneshot::Sender<Result<serde_json::Value, serde_json::Value>>;

/// Hold the real command's activation reply until after the click, as in commandService.test.ts
/// "issue #71471: wait for onCommand activation even if a command is registered".
fn pending_extension_command(fixture: &Fixture, workbench: &gpui::Entity<Workbench>, cx: &mut gpui::VisualTestContext, command: &str, click: impl FnOnce(&gpui::Entity<Workbench>, &mut gpui::VisualTestContext)) -> ActivationReply {
    let activation = format!("onCommand:{command}");
    workbench.update(cx, |workbench, _| {
        workbench.host.installed_extensions_registered = true;
        workbench.host.activation_events.insert(activation.clone());
    });
    click(workbench, cx);
    workbench.read_with(cx, |workbench, _| {
        assert!(workbench.context_menu.is_none() && workbench.extensions_viewlet.menu_store.is_none());
        assert!(workbench.quick_inputs.current().is_none(), "activation is still pending");
    });
    fixture.messages.try_iter().find(|message| message.method == "$activateByEvent" && message.args[0] == activation).expect("onCommand activation").reply.unwrap()
}

fn pending_version_command(fixture: &Fixture, workbench: &gpui::Entity<Workbench>, cx: &mut gpui::VisualTestContext) -> ActivationReply {
    pending_extension_command(fixture, workbench, cx, INSTALL_SPECIFIC_VERSION, install_specific_version_on_mirror)
}

fn pending_row_command(fixture: &Fixture, workbench: &gpui::Entity<Workbench>, cx: &mut gpui::VisualTestContext, command: &str) -> ActivationReply {
    let _quality = crate::product::test_quality::set(Some("stable"));
    cx.simulate_resize(gpui::size(gpui::px(1024.), gpui::px(768.)));
    search(workbench, cx, "@store:mirror toml");
    pending_extension_command(fixture, workbench, cx, command, |workbench, cx| {
        let selector = match command {
            "extensions.install" => "extension-button extensions.install",
            "extensions.installPreRelease" => "extension-dropdown extensions.install",
            "extensions.update" => "extension-button extensions.update",
            _ => unreachable!(),
        };
        let button = cx.debug_bounds(selector).expect("row action");
        cx.simulate_click(button.center(), gpui::Modifiers::none());
        if command == "extensions.installPreRelease" {
            workbench.update_in(cx, |workbench, window, cx| {
                let menu = workbench.context_menu.as_ref().expect("release dropdown");
                assert!(matches!(&menu.levels[0].actions[0], crate::menus::MenuAction::Command { id, enabled: true, .. } if id == command));
                workbench.run_context_menu_item(0, 0, false, window, cx);
            });
        }
        cx.run_until_parked();
    })
}

fn command_override_args(workbench: &gpui::Entity<Workbench>, cx: &mut gpui::VisualTestContext, command: &str, activate: ActivationReply) -> Vec<serde_json::Value> {
    let args = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let captured = args.clone();
    workbench.update(cx, |workbench, _| {
        workbench.commands.register(command, move |_, args, _, _| {
            *captured.borrow_mut() = args;
            crate::commands::Outcome::done()
        });
    });
    activate.send(Ok(serde_json::Value::Null)).unwrap();
    cx.run_until_parked();
    args.take()
}

/// The row is always Mirror. An update of an installed copy must protect the recorded source too.
#[gpui::test]
fn row_actions_recheck_their_source_after_activation(cx: &mut gpui::TestAppContext) {
    for (command, target) in [("extensions.install", "mirror"), ("extensions.installPreRelease", "mirror"), ("extensions.update", "open-vsx")] {
        let logged = || serve_logged_gallery(vec![("redhat.toml".into(), gallery_entry("redhat.toml", &[], &[]))]);
        let (first, first_requests) = logged();
        let (mirror, mirror_requests) = logged();
        let (fixture, workbench, cx) = workbench_on_stores(&format!("row-activation-{command}"), both(first, mirror), cx);
        if command == "extensions.update" {
            workbench.update(cx, |workbench, _| set_installed_toml(workbench, &fixture, "open-vsx", "0.9.0"));
        }
        let activate = pending_row_command(&fixture, &workbench, cx, command);
        first_requests.lock().unwrap().clear();
        mirror_requests.lock().unwrap().clear();
        workbench.update(cx, |workbench, _| {
            let mut stores = workbench.stores.all().to_vec();
            let changed = stores.iter_mut().find(|store| store.id == target).unwrap();
            if command == "extensions.installPreRelease" {
                changed.verify = exthost::stores::Verify::None;
            } else {
                changed.url.push_str("/replacement");
            }
            workbench.stores = Stores::new(stores, &crate::VERSION);
        });
        activate.send(Ok(serde_json::Value::Null)).unwrap();
        cx.run_until_parked();
        assert!(first_requests.lock().unwrap().is_empty() && mirror_requests.lock().unwrap().is_empty(), "{command} queried a store");
        workbench.read_with(cx, |workbench, _| assert!(workbench.dialogs.is_empty()));
        assert!(installs(&fixture.messages).is_empty());
    }
}

#[gpui::test]
fn overriding_either_half_of_install_receives_only_public_arguments(cx: &mut gpui::TestAppContext) {
    for command in ["extensions.install", "extensions.installPreRelease"] {
        let (fixture, workbench, cx) = workbench_on_stores(&format!("row-override-{command}"), both(gallery(), gallery()), cx);
        let activate = pending_row_command(&fixture, &workbench, cx, command);
        assert_eq!(command_override_args(&workbench, cx, command, activate), [json!("redhat.toml"), json!(false)]);
        assert!(installs(&fixture.messages).is_empty());
    }
}

#[gpui::test]
fn activated_row_actions_install_from_the_selected_or_recorded_store(cx: &mut gpui::TestAppContext) {
    for (command, target) in [("extensions.install", "mirror"), ("extensions.installPreRelease", "mirror"), ("extensions.update", "open-vsx")] {
        let (fixture, workbench, cx) = workbench_on_stores(&format!("row-target-{command}"), both(gallery(), gallery()), cx);
        let trusted = red_hat_in(&workbench, cx, target);
        workbench.update(cx, |workbench, _| {
            if command == "extensions.update" {
                set_installed_toml(workbench, &fixture, "open-vsx", "0.9.0");
            }
            workbench.trust_publishers(&[trusted]);
        });
        let activate = pending_row_command(&fixture, &workbench, cx, command);
        activate.send(Ok(serde_json::Value::Null)).unwrap();
        cx.run_until_parked();
        assert_eq!(installs(&fixture.messages), [("redhat.toml".into(), target.into())], "{command}");
    }
}

#[gpui::test]
fn a_manage_menu_keeps_its_store_while_waiting_for_activation(cx: &mut gpui::TestAppContext) {
    let (fixture, workbench, cx) = workbench_on_stores("version-activation", both(gallery(), gallery()), cx);
    let trusted = red_hat_in(&workbench, cx, "mirror");
    workbench.update(cx, |workbench, _| {
        workbench.load_keybindings(crate::keybindings::default_keybindings(&[]), "/nonexistent/User/keybindings.json".into());
        workbench.trust_publishers(&[trusted]);
    });
    search(&workbench, cx, "toml");
    let activate = pending_version_command(&fixture, &workbench, cx);
    activate.send(Ok(serde_json::Value::Null)).unwrap();
    cx.run_until_parked();
    workbench.read_with(cx, |workbench, _| assert!(workbench.quick_inputs.current().is_some()));
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert_eq!(installs(&fixture.messages), [("redhat.toml".into(), "mirror".into())]);
}

#[gpui::test]
fn a_replaced_store_gets_no_query_from_a_pending_menu_command(cx: &mut gpui::TestAppContext) {
    let (mirror, requests) = serve_logged_gallery(vec![("redhat.toml".into(), gallery_entry("redhat.toml", &[], &[]))]);
    let (fixture, workbench, cx) = workbench_on_stores("replaced-activation", both(gallery(), mirror), cx);
    search(&workbench, cx, "toml");
    let activate = pending_version_command(&fixture, &workbench, cx);
    requests.lock().unwrap().clear();
    workbench.update(cx, |workbench, _| {
        let mut stores = workbench.stores.all().to_vec();
        stores.iter_mut().find(|store| store.id == "mirror").unwrap().url.push_str("/replacement");
        workbench.stores = Stores::new(stores, &crate::VERSION);
    });
    activate.send(Ok(serde_json::Value::Null)).unwrap();
    cx.run_until_parked();
    assert!(requests.lock().unwrap().is_empty());
    workbench.read_with(cx, |workbench, _| assert!(workbench.quick_inputs.current().is_none()));
}

#[gpui::test]
fn an_extension_overriding_the_menu_command_receives_only_the_id(cx: &mut gpui::TestAppContext) {
    let (fixture, workbench, cx) = workbench_on_stores("override-activation", both(gallery(), gallery()), cx);
    search(&workbench, cx, "toml");
    let activate = pending_version_command(&fixture, &workbench, cx);
    assert_eq!(command_override_args(&workbench, cx, INSTALL_SPECIFIC_VERSION, activate), [json!("redhat.toml")]);
    assert!(installs(&fixture.messages).is_empty());
}

pub(in crate::workbench) fn set_installed_toml(workbench: &mut Workbench, fixture: &Fixture, store: &str, version: &str) {
    let description = json!({ "name": "toml", "publisher": "redhat", "version": version, "store": store, "uuid": "local-redhat.toml" });
    let installed = exthost::scan::ScannedExtension { id: "redhat.toml".into(), location: fixture.dir.clone(), description: description.into() };
    workbench.extensions = vec![installed.clone()];
    workbench.extensions_viewlet.installed = vec![installed];
}

/// Install Specific Version on the second store's row lists that store's versions and installs from it.
#[gpui::test]
fn install_specific_version_installs_from_the_store_of_its_row(cx: &mut gpui::TestAppContext) {
    let (fixture, workbench, cx) = workbench_on_stores("another-version", both(gallery(), gallery()), cx);
    let trusted = red_hat_in(&workbench, cx, "mirror");
    workbench.update(cx, |workbench, _| {
        workbench.load_keybindings(crate::keybindings::default_keybindings(&[]), "/nonexistent/User/keybindings.json".into());
        workbench.trust_publishers(&[trusted]);
    });
    search(&workbench, cx, "toml");
    install_specific_version_on_mirror(&workbench, cx);
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert_eq!(installs(&fixture.messages), [("redhat.toml".to_owned(), "mirror".to_owned())]);
}

/// An existing install takes precedence over the row. Both galleries offer 2.0.0, so check the lookup as well as
/// the job the host receives, including which store's UUID was sent.
#[gpui::test]
fn install_specific_version_lists_and_installs_from_the_recorded_store(cx: &mut gpui::TestAppContext) {
    let logged = || serve_logged_gallery(vec![("redhat.toml".into(), gallery_entry("redhat.toml", &[], &[]))]);
    let (first, first_queries) = logged();
    let (second, second_queries) = logged();
    let (fixture, workbench, cx) = workbench_on_stores("version-origin", both(first, second), cx);
    let trusted = red_hat_in(&workbench, cx, "open-vsx");
    workbench.update(cx, |workbench, _| {
        workbench.load_keybindings(crate::keybindings::default_keybindings(&[]), "/nonexistent/User/keybindings.json".into());
        workbench.trust_publishers(&[trusted]);
        set_installed_toml(workbench, &fixture, "open-vsx", "0.9.0");
    });
    search(&workbench, cx, "toml");
    first_queries.lock().unwrap().clear();
    second_queries.lock().unwrap().clear();
    install_specific_version_on_mirror(&workbench, cx);
    assert!(first_queries.lock().unwrap().iter().any(|query| query.contains("local-redhat.toml")));
    assert!(second_queries.lock().unwrap().is_empty());
    workbench.read_with(cx, |workbench, _| {
        let picker = workbench.quick_inputs.current().expect("the version picker");
        assert_eq!(picker.rows[picker.order[0]].item.label, "2.0.0");
    });
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert_eq!(installs(&fixture.messages), [("redhat.toml".into(), "open-vsx".into())]);
    assert!(second_queries.lock().unwrap().is_empty());
}

#[gpui::test]
fn install_specific_version_refuses_a_disabled_recorded_store_before_the_picker(cx: &mut gpui::TestAppContext) {
    let (fixture, workbench, cx) = workbench_on_stores("version-disabled", both(gallery(), gallery()), cx);
    search(&workbench, cx, "toml");
    workbench.update(cx, |workbench, _| {
        set_installed_toml(workbench, &fixture, "open-vsx", "0.9.0");
        let mut stores = workbench.stores.all().to_vec();
        stores.iter_mut().find(|store| store.id == "open-vsx").unwrap().enabled = false;
        workbench.stores = Stores::new(stores, &crate::VERSION);
    });
    install_specific_version_on_mirror(&workbench, cx);
    workbench.read_with(cx, |workbench, _| {
        assert!(workbench.quick_inputs.current().is_none());
        assert!(workbench.notifications.model.items[0].message.raw.contains("its store 'Open VSX' is disabled"));
    });
    assert!(installs(&fixture.messages).is_empty());
}

/// Another install changed the source while the picker was open. Matching version strings do not authorize a switch.
#[gpui::test]
fn a_version_pick_rejects_a_different_store_even_for_the_same_version(cx: &mut gpui::TestAppContext) {
    let (fixture, workbench, cx) = workbench_on_stores("version-changed", both(gallery(), gallery()), cx);
    let trusted = [red_hat_in(&workbench, cx, "open-vsx"), red_hat_in(&workbench, cx, "mirror")];
    workbench.update(cx, |workbench, _| {
        workbench.load_keybindings(crate::keybindings::default_keybindings(&[]), "/nonexistent/User/keybindings.json".into());
        workbench.trust_publishers(&trusted);
        set_installed_toml(workbench, &fixture, "mirror", "2.0.0");
    });
    search(&workbench, cx, "toml");
    install_specific_version_on_mirror(&workbench, cx);
    workbench.update(cx, |workbench, _| {
        let picker = workbench.quick_inputs.current().expect("the version picker");
        assert_eq!(picker.rows[picker.order[0]].item.label, "2.0.0");
        assert!(picker.rows[picker.order[0]].item.description.as_deref().unwrap().ends_with("(current)"));
        set_installed_toml(workbench, &fixture, "open-vsx", "2.0.0");
    });
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    workbench.read_with(cx, |workbench, _| assert_eq!(workbench.notifications.model.items[0].message.raw, "The source of 'redhat.toml' changed or was disabled."));
    assert!(installs(&fixture.messages).is_empty());
}

/// An id-only lookup uses the first store that has a version. Changing the priority or display name afterwards
/// cannot move that choice to a different store.
#[gpui::test]
fn an_id_only_version_pick_installs_from_the_store_that_answered(cx: &mut gpui::TestAppContext) {
    let (fixture, workbench, cx) = workbench_on_stores("version-order", both(serve_gallery(Vec::new()), gallery()), cx);
    let trusted = red_hat_in(&workbench, cx, "mirror");
    workbench.update_in(cx, |workbench, window, cx| {
        workbench.load_keybindings(crate::keybindings::default_keybindings(&[]), "/nonexistent/User/keybindings.json".into());
        workbench.trust_publishers(&[trusted]);
        drop(workbench.execute_command("workbench.extensions.action.install.anotherVersion", vec![json!("redhat.toml")], window, cx));
    });
    cx.run_until_parked();
    workbench.update(cx, |workbench, _| {
        assert!(workbench.quick_inputs.current().is_some());
        let mut stores = workbench.stores.all().to_vec();
        stores.iter_mut().find(|store| store.id == "mirror").unwrap().name = "Renamed".into();
        stores.insert(0, vscode_store("new", &gallery()));
        workbench.stores = Stores::new(stores, &crate::VERSION);
    });
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert_eq!(installs(&fixture.messages), [("redhat.toml".into(), "mirror".into())]);
}

#[gpui::test]
fn adding_a_zed_registry_merges_search_and_installs_from_the_filtered_row(cx: &mut gpui::TestAppContext) {
    use exthost::stores::test_support::{serve_zed, zed_package, zed_row};

    let (url, _) = serve_zed(vec![zed_row("toml", "1.1.0", &["grammars"], None)], vec![(("toml".into(), "1.1.0".into()), zed_package("toml", "1.1.0"))]);
    let (fixture, workbench, cx) = workbench_on_stores("zed-registry", json!([{ "id": "open-vsx", "url": gallery() }]), cx);
    let (_, warning, _) = add_store(&workbench, cx, &url, "Zed Extensions");
    assert!(warning.unwrap().contains("without a signature check"));
    let settings = stores_setting(&workbench, cx);
    let added = settings.as_array().unwrap().iter().find(|store| store["type"] == "zed").unwrap();
    assert_eq!(added["verify"], "none");
    search(&workbench, cx, "toml");
    assert_eq!(rows(&workbench, cx), [("redhat.toml".into(), "Red Hat · Open VSX".into()), ("zed.toml".into(), "zed-extensions · Zed Extensions".into())]);
    search(&workbench, cx, "@store:\"Zed Extensions\" toml");
    assert_eq!(rows(&workbench, cx), [("zed.toml".into(), "zed-extensions · Zed Extensions".into())]);
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command("extensions.install", vec![json!("zed.toml"), json!(false), added["id"].clone()], window, cx)));
    cx.run_until_parked();
    assert!(installs(&fixture.messages).is_empty());
    workbench.update(cx, |workbench, cx| {
        assert!(workbench.dialogs.first().unwrap().dialog.message.contains("zed-extensions"));
        workbench.close_custom_dialog(0, cx);
    });
    cx.run_until_parked();
    assert_eq!(installs(&fixture.messages), [("zed.toml".into(), added["id"].as_str().unwrap().to_owned())]);
}

#[gpui::test]
fn a_static_store_requires_an_independent_key_before_probing(cx: &mut gpui::TestAppContext) {
    let (_fixture, workbench, cx) = workbench_on_stores("static-key", json!([]), cx);
    let before = stores_setting(&workbench, cx);
    workbench.update_in(cx, |workbench, window, cx| workbench.ask_store_url(window, cx));
    for text in ["https://example.org/index.json", "bad-key"] {
        workbench.update_in(cx, |workbench, window, cx| {
            drop(workbench.with_current_quick_input(window, cx, |input| {
                input.set_value(text.into());
                input.accept_from_ui();
            }));
        });
        cx.run_until_parked();
    }
    workbench.update_in(cx, |workbench, window, cx| {
        let input = workbench.quick_inputs.current().unwrap();
        assert_eq!(input.validation_message.as_deref(), Some("Enter a 32-byte hexadecimal public key."));
        let id = input.id;
        workbench.hide_quick_input_by_id(id, window, cx);
    });
    cx.run_until_parked();
    assert_eq!(stores_setting(&workbench, cx), before);
}

#[gpui::test]
fn signed_theme_requires_separate_store_and_publisher_consent(cx: &mut gpui::TestAppContext) {
    let (fixture, workbench, cx) = workbench_on_stores("theme-store", json!([{"id":"open-vsx","enabled":false}]), cx);
    let (url, pin) = exthost::stores::test_support::serve_theme_registry("themes");
    workbench.update_in(cx, |workbench, window, cx| {
        workbench.load_keybindings(crate::keybindings::default_keybindings(&[]), fixture.dir.join("keybindings.json"));
        drop(workbench.execute_command(MANAGE_STORES, Vec::new(), window, cx));
    });
    cx.run_until_parked();
    cx.simulate_modifiers_change(gpui::Modifiers::alt());
    cx.simulate_keystrokes("alt-enter");
    cx.simulate_modifiers_change(gpui::Modifiers::none());
    assert_eq!(workbench.read_with(cx, |workbench, _| workbench.quick_inputs.current().unwrap().title.clone()).as_deref(), Some("Add Store"));
    for text in [&url, &pin] {
        cx.simulate_input(text);
        assert_eq!(workbench.read_with(cx, |workbench, _| workbench.quick_inputs.current().unwrap().input_box.value.clone()), *text);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
    }
    workbench.update(cx, |workbench, cx| {
        assert!(workbench.dialogs.first().unwrap().dialog.detail.as_deref().unwrap().contains(&pin));
        workbench.close_custom_dialog(0, cx);
    });
    cx.run_until_parked();
    assert!(stores_setting(&workbench, cx).as_array().unwrap().iter().any(|entry| entry["id"] == "themes" && entry["publicKey"] == pin));
    search(&workbench, cx, "@store:themes Graphite");
    assert_eq!(rows(&workbench, cx)[0].0, "rscode.theme");
    workbench.update_in(cx, |workbench, window, cx| {
        let row = &workbench.extensions_viewlet.panes[0].extensions[0];
        let install = workbench.extension_buttons(row, false).remove(0);
        assert_eq!(install.command, "extensions.install");
        drop(install.run(workbench, window, cx));
    });
    cx.run_until_parked();
    assert!(installs(&fixture.messages).is_empty());
    workbench.update(cx, |workbench, cx| {
        assert!(workbench.dialogs.first().unwrap().dialog.detail.as_deref().unwrap().contains("themes"));
        workbench.close_custom_dialog(0, cx);
    });
    cx.run_until_parked();
    assert_eq!(installs(&fixture.messages), [("rscode.theme".into(), "themes".into())]);
}

#[gpui::test]
fn static_registry_updates_wait_for_startup_but_a_manual_check_does_not(cx: &mut gpui::TestAppContext) {
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    let (url, pin, requests) = exthost::stores::test_support::counted_theme_registry("themes", "1.0.0");
    let stores = json!([
        {"id":"open-vsx","url":gallery()},
        {"id":"zed-community","enabled":false},
        {"id":"themes","type":"static","url":url,"publicKey":pin}
    ]);
    let (fixture, workbench, cx) = workbench_on_stores("theme-startup", stores, cx);
    workbench.update(cx, |workbench, cx| {
        let user = exthost::extension_management::UserExtensions::new(fixture.dir.join("extensions"), &crate::VERSION);
        let source = workbench.stores.get("themes").unwrap().publisher_authority().unwrap();
        let installed = vec![
            exthost::scan::ScannedExtension { id: "redhat.toml".into(), location: fixture.dir.join("toml"), description: json!({"name":"toml","publisher":"redhat","version":"99.0.0","store":"open-vsx"}).into() },
            exthost::scan::ScannedExtension { id: "rscode.theme".into(), location: fixture.dir.join("theme"), description: json!({"name":"theme","publisher":"rscode","version":"1.0.0","store":"themes","registrySource":source}).into() },
        ];
        workbench.set_installed_extensions(installed, user, Vec::new(), cx);
    });
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_secs(90));
    cx.run_until_parked();
    assert_eq!(requests.load(Ordering::Relaxed), 0);
    assert!(workbench.read_with(cx, |workbench, _| workbench.extensions_viewlet.gallery.contains_key("redhat.toml")));
    workbench.update(cx, |workbench, cx| workbench.check_for_updates(cx));
    cx.run_until_parked();
    assert_eq!(requests.load(Ordering::Relaxed), 1);
    assert_eq!(workbench.read_with(cx, |workbench, _| workbench.extensions_viewlet.gallery["rscode.theme"].store.clone()), "themes");
    cx.executor().advance_clock(Duration::from_secs(30));
    cx.run_until_parked();
    assert_eq!(requests.load(Ordering::Relaxed), 2);
}

#[gpui::test]
fn workspace_recommendations_do_not_fetch_the_index_during_startup(cx: &mut gpui::TestAppContext) {
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    let (url, pin, requests) = exthost::stores::test_support::counted_theme_registry("themes", "1.0.0");
    let stores = json!([
        {"id":"open-vsx","enabled":false},
        {"id":"zed-community","enabled":false},
        {"id":"themes","type":"static","url":url,"publicKey":pin}
    ]);
    let (fixture, workbench, cx) = workbench_on_stores("theme-recommendations", stores, cx);
    std::fs::create_dir_all(fixture.dir.join(".vscode")).unwrap();
    std::fs::write(fixture.dir.join(".vscode/extensions.json"), r#"{"recommendations":["rscode.theme"]}"#).unwrap();
    workbench.update(cx, |workbench, cx| {
        workbench.settings.lock().unwrap().workspace = Some(config::workspace::Workspace::folder(fixture.dir.clone()));
        workbench.schedule_workspace_recommendations_prompt(cx);
    });
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_secs(5));
    cx.run_until_parked();
    assert_eq!(requests.load(Ordering::Relaxed), 0);
    cx.executor().advance_clock(super::super::extensions_view::REGISTRY_DELAY);
    cx.run_until_parked();
    assert_eq!(requests.load(Ordering::Relaxed), 1);
    assert!(installs(&fixture.messages).is_empty());
}

#[gpui::test]
fn a_local_theme_keeps_store_priority_and_updates_from_its_details(cx: &mut gpui::TestAppContext) {
    use exthost::extension_management::{Job, UserExtensions};
    use std::sync::atomic::Ordering;

    let (url, pin, requests) = exthost::stores::test_support::counted_theme_registry("themes", "2.0.0");
    let other = serve_gallery(vec![("rscode.theme".into(), gallery_entry("rscode.theme", &[], &[]))]);
    let stores = json!([
        {"id":"open-vsx","enabled":false},
        {"id":"zed-community","enabled":false},
        {"id":"themes","type":"static","url":url,"publicKey":pin},
        {"id":"mirror","type":"vscode","url":other}
    ]);
    let (fixture, workbench, cx) = workbench_on_stores("theme-priority", stores, cx);
    let user = UserExtensions::new(fixture.dir.join("extensions"), &crate::VERSION);
    let theme = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../extensions/rscode-theme");
    assert_eq!(user.install_folder(&theme).unwrap().description["version"], "1.0.0");
    workbench.update(cx, |workbench, cx| {
        workbench.settings.lock().unwrap().update_value("extensions.autoUpdate", Some(&json!(false)), config::service::Target::User, None, &[]).unwrap();
        workbench.set_installed_extensions(Vec::new(), user.clone_for_profile(), Vec::new(), cx);
    });
    cx.run_until_parked();
    assert_eq!(requests.load(Ordering::Relaxed), 0);
    assert!(workbench.read_with(cx, |workbench, _| workbench.extensions_viewlet.gallery.is_empty()));
    cx.executor().advance_clock(super::super::extensions_view::REGISTRY_DELAY);
    cx.run_until_parked();
    workbench.update_in(cx, |workbench, window, cx| {
        let extension = workbench.find_extension("rscode.theme").unwrap();
        let gallery = extension.gallery.as_ref().unwrap();
        assert_eq!(gallery.store, "themes");
        workbench.trust_publishers(&[(gallery.publisher_trust_key(), gallery.publisher_display_name.clone())]);
        let button = workbench.extension_buttons(&extension, true).into_iter().find(|button| button.command == "extensions.update").unwrap();
        assert_eq!(button.label, "Update to v2.0.0");
        drop(button.run(workbench, window, cx));
    });
    cx.run_until_parked();
    let (path, gallery) = fixture.messages.try_iter().find_map(|message| match message.extensions {
        Some((Job::InstallGallery(path, gallery), _)) => Some((path, gallery)),
        _ => None,
    }).expect("the update reaches the extension host");
    let updated = user.install_gallery(&path, &gallery).unwrap();
    assert_eq!(updated.description["version"], "2.0.0");
    assert_eq!(updated.description["store"], "themes");
}

#[gpui::test]
fn an_eager_extension_does_not_probe_a_static_store_for_missing_dependencies_at_startup(cx: &mut gpui::TestAppContext) {
    use std::sync::atomic::Ordering;
    let (url, pin, requests) = exthost::stores::test_support::counted_theme_registry("themes", "1.0.0");
    let stores = json!([
        {"id":"open-vsx","enabled":false},
        {"id":"zed-community","enabled":false},
        {"id":"themes","type":"static","url":url,"publicKey":pin}
    ]);
    let (fixture, workbench, cx) = workbench_on_stores("theme-dependency", stores, cx);
    workbench.update(cx, |workbench, cx| {
        workbench.extensions.push(exthost::scan::ScannedExtension {
            id: "example.eager".into(),
            location: fixture.dir.clone(),
            description: json!({"name":"eager","publisher":"example","version":"1.0.0"}).into(),
        });
        let error = exthost::session::ForwardedRequest {
            req: exthost::session::OBSERVED_REQ,
            proxy: "MainThreadExtensionService",
            method: "$onExtensionActivationError".into(),
            args: vec![json!({"value":"example.eager"}), json!({"message":"missing"}), json!({"dependency":"rscode.theme"})],
        };
        drop(workbench.handle_observed_request(&error, cx));
    });
    cx.run_until_parked();
    assert_eq!(requests.load(Ordering::Relaxed), 0);
    cx.executor().advance_clock(super::super::extensions_view::REGISTRY_DELAY);
    cx.run_until_parked();
    assert_eq!(requests.load(Ordering::Relaxed), 1);
    assert!(workbench.read_with(cx, |workbench, _| workbench.notifications.model.items.iter().any(|item| item.message.raw.contains("RSCode Themes"))));
}
