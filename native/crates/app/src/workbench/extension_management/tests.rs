use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use config::registry::Registry;
use config::service::Settings;
use exthost::extension_management::{Job, UserExtensions};
use files::watcher::{Change, ChangeType};
use exthost::stores::test_support::{gallery_entry, serve_gallery};
use exthost::stores::GalleryExtension;
use gpui::{TestAppContext, VisualTestContext};
use serde_json::json;

use crate::host_sync::{HostMessage, HostSync};
use crate::languages::Languages;
use crate::workbench::Workbench;
use crate::workbench::manage_stores::tests as stores;

struct Fixture {
    dir: PathBuf,
    messages: Receiver<HostMessage>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A workbench on a fake gallery of `entries` (id, dependencies, pack) with signature checks off; the downloads of
/// `entries` are in the cache already, and the host is a channel the test reads its jobs from.
fn workbench_on_gallery<'a>(name: &str, entries: &[(&str, &[&str], &[&str])], cx: &'a mut TestAppContext) -> (Fixture, gpui::Entity<Workbench>, &'a mut VisualTestContext) {
    let dir = std::env::temp_dir().join(format!("code-gpui-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let user = dir.join("data/User");
    std::fs::create_dir_all(&user).unwrap();
    std::fs::write(user.join("settings.json"), r#"{ "extensions.verifySignature": false }"#).unwrap();
    let served = entries.iter().map(|(id, dependencies, pack)| (id.to_string(), gallery_entry(id, dependencies, pack))).collect();
    let stores = exthost::stores::test_support::product_gallery(&serve_gallery(served), &crate::VERSION);
    let downloads = dir.join("data/CachedExtensionVSIXs");
    std::fs::create_dir_all(&downloads).unwrap();
    for (id, _, _) in entries {
        let extension = stores.installable_extension(id, None, false, None).unwrap();
        std::fs::write(exthost::stores::download_location(&extension, &downloads).unwrap(), exthost::zip::write_stored(&[("extension/package.json", b"{}")])).unwrap();
    }
    let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
    let themes = exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
    let theme = crate::theme::load_theme(&[themes], "Dark Modern").unwrap();
    let settings = Arc::new(Mutex::new(Settings::load(Registry::with_extensions(&[]), user, None)));
    let (sender, messages) = std::sync::mpsc::channel();
    let (workbench, cx) = cx.add_window_view(|_, cx| {
        let mut workbench = Workbench::new(theme, app_root, None, Languages::new(&[]), settings, HostSync::new(sender), cx);
        workbench.stores = stores;
        workbench.trust_publishers(&[("a".into(), "Red Hat".into())]);
        workbench
    });
    (Fixture { dir, messages }, workbench, cx)
}

/// extensionsActions.ts `InstallAction` on an unsigned extension. A refused prompt and the ordinary install
/// send no job. Explicitly accepting Install Anyway (`donotVerifySignature`) installs that package.
#[gpui::test]
fn install_anyway_installs_an_unsigned_extension(cx: &mut TestAppContext) {
    use crate::workbench::manage_stores::tests::{both, gallery, red_hat_in, unsigned_gallery, workbench_on_stores};

    let (fixture, workbench, cx) = workbench_on_stores("install-unsigned", both(gallery(), unsigned_gallery()), cx);
    let publisher = red_hat_in(&workbench, cx, "mirror");
    workbench.update(cx, |workbench, _| {
        workbench.settings.lock().unwrap().update_value("extensions.verifySignature", Some(&json!(true)), config::service::Target::User, None, &[]).unwrap();
        workbench.trust_publishers(&[publisher]);
    });
    let answer_warning = |button, cx: &mut VisualTestContext| {
        workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command("workbench.extensions.action.installUnsigned", vec![json!("redhat.toml"), json!(false), json!("mirror")], window, cx)));
        cx.run_until_parked();
        workbench.update(cx, |workbench, cx| {
            assert!(workbench.dialogs.first().expect("Install Anyway").dialog.message.contains("unknown source"));
            workbench.close_custom_dialog(button, cx);
        });
        cx.run_until_parked();
    };
    answer_warning(1, cx);
    workbench.update(cx, |workbench, cx| drop(workbench.install_from_gallery("redhat.toml".into(), None, false, Some("mirror".into()), cx)));
    cx.run_until_parked();
    assert_eq!(sent_jobs(&fixture.messages), Vec::<String>::new(), "refused prompt and the signed install send nothing");
    answer_warning(0, cx);
    assert_eq!(sent_jobs(&fixture.messages), ["redhat.toml"]);
}

#[test]
fn install_anyway_keeps_signature_checks_for_pack_members() {
    let policy = super::SignaturePolicy { enabled: true, install_anyway: true };
    assert!(policy.verify(false), "a dependency still needs its signature");
    assert!(!policy.verify(true), "only the requested extension has the exception");
}

/// The gallery's id and version are untrusted: one that would leave the picked folder names no file.
#[test]
fn a_vsix_name_rejects_a_path_from_the_gallery() {
    use super::vsix_file_name;
    assert_eq!(vsix_file_name("a.yaml", "2.0.0", exthost::stores::UNDEFINED).unwrap(), "a.yaml-2.0.0.vsix");
    for (id, version) in [("..", "1.0.0"), ("a/../../b", "1.0.0"), ("a.b", "..\\x"), ("", "1.0.0"), ("a.b", "")] {
        assert!(vsix_file_name(id, version, exthost::stores::UNDEFINED).is_err(), "{id} {version}");
    }
}

/// The jobs sent to the host: a gallery install by its id, a VSIX install as `vsix`.
fn sent_jobs(messages: &Receiver<HostMessage>) -> Vec<String> {
    let mut jobs = Vec::new();
    for message in messages.try_iter() {
        match message.extensions {
            Some((Job::InstallGallery(_, extension), _)) => jobs.push(extension.id),
            Some((Job::InstallVsix(_), _)) => jobs.push("vsix".into()),
            _ => {}
        }
    }
    jobs
}

fn write_vsix(dir: &Path, dependencies: &[&str], pack: &[&str]) -> PathBuf {
    let manifest = json!({ "name": "root", "publisher": "a", "version": "1.0.0", "engines": { "vscode": "^1.0.0" }, "extensionDependencies": dependencies, "extensionPack": pack }).to_string();
    let vsix = dir.join("root.vsix");
    std::fs::write(&vsix, exthost::zip::write_stored(&[("extension/package.json", manifest.as_bytes())])).unwrap();
    vsix
}

/// abstractExtensionManagementService.ts `installExtensions`: a VSIX's dependencies and pack members come from the
/// gallery and install before it.
#[gpui::test]
fn the_dependencies_and_pack_of_a_vsix_install_before_it(cx: &mut TestAppContext) {
    let entries: &[(&str, &[&str], &[&str])] = &[("a.dep", &[], &[]), ("a.member", &[], &[])];
    let (fixture, workbench, cx) = workbench_on_gallery("vsix-dependencies", entries, cx);
    let vsix = write_vsix(&fixture.dir, &["a.dep"], &["a.member"]);
    workbench.update(cx, |workbench, cx| drop(workbench.install_vsixs(vec![vsix], false, cx)));
    cx.run_until_parked();
    assert_eq!(sent_jobs(&fixture.messages), ["a.dep", "a.member", "vsix"]);
}

/// A VSIX ignores its dependencies and pack when the gallery cannot resolve them.
#[gpui::test]
fn a_vsix_installs_alone_when_the_gallery_fails(cx: &mut TestAppContext) {
    let (fixture, workbench, cx) = workbench_on_gallery("vsix-no-gallery", &[], cx);
    let vsix = write_vsix(&fixture.dir, &["a.dep"], &[]);
    workbench.update(cx, |workbench, cx| {
        workbench.stores = exthost::stores::test_support::product_gallery(&exthost::stores::test_support::closed_url(), &crate::VERSION);
        drop(workbench.install_vsixs(vec![vsix], false, cx));
    });
    cx.run_until_parked();
    assert_eq!(sent_jobs(&fixture.messages), ["vsix"]);
}

/// `installFromGallery` then `installExtensions`: dependencies and pack members install before the extension.
#[gpui::test]
fn a_gallery_install_brings_its_dependencies_and_pack_first(cx: &mut TestAppContext) {
    let entries: &[(&str, &[&str], &[&str])] = &[("a.root", &["a.dep"], &["a.member"]), ("a.dep", &["a.leaf"], &[]), ("a.member", &[], &[]), ("a.leaf", &[], &[])];
    let (fixture, workbench, cx) = workbench_on_gallery("gallery-dependencies", entries, cx);
    workbench.update(cx, |workbench, cx| drop(workbench.install_from_gallery("a.root".into(), None, false, None, cx)));
    cx.run_until_parked();
    assert_eq!(sent_jobs(&fixture.messages), ["a.dep", "a.leaf", "a.member", "a.root"]);
}

fn dependency_galleries(dependencies: &[&str]) -> serde_json::Value {
    let mut entries = vec![("second.yaml".into(), stores::gallery_entry("second.yaml", dependencies, &[]))];
    entries.extend(dependencies.iter().map(|id| (id.to_string(), stores::gallery_entry(id, &[], &[]))));
    stores::both(serve_gallery(entries), stores::gallery())
}

fn disabled_mirror_dependency(workbench: &mut Workbench, fixture: &stores::Fixture) {
    stores::set_installed_toml(workbench, fixture, "mirror", "1.0.0");
    workbench.extensions.clear();
    workbench.extensions_viewlet.builtins = workbench.extensions_viewlet.installed.clone();
    workbench.extensions_viewlet.disabled_in_env.push("redhat.toml".into());
}

fn install_with_dependencies(workbench: &mut Workbench, vsix: Option<PathBuf>, cx: &mut gpui::Context<Workbench>) -> crate::commands::Outcome {
    if let Some(vsix) = vsix {
        return workbench.install_vsixs(vec![vsix], false, cx);
    }
    let authority = workbench.stores.get("open-vsx").unwrap().publisher_authority().unwrap();
    workbench.trust_publishers(&[(format!("{authority}/second"), "Second".into())]);
    workbench.install_from_gallery("second.yaml".into(), None, false, Some("open-vsx".into()), cx)
}

/// abstractExtensionManagementService.ts `installExtensions` uses the profile's installed set. An extension
/// disabled there and another still running until restart must both be omitted from dependency jobs.
#[gpui::test]
fn gallery_and_vsix_dependencies_preserve_disabled_and_running_only_copies(cx: &mut TestAppContext) {
    let dependencies = ["redhat.toml", "a.running", "a.missing"];
    for local in [false, true] {
        let (fixture, workbench, cx) = stores::workbench_on_stores(&format!("dependency-profile-{local}"), dependency_galleries(&dependencies), cx);
        let vsix = local.then(|| write_vsix(&fixture.dir, &dependencies, &[]));
        workbench.update(cx, |workbench, cx| {
            disabled_mirror_dependency(workbench, &fixture);
            workbench.extensions.push(exthost::scan::ScannedExtension {
                id: "a.running".into(), location: fixture.dir.clone(),
                description: json!({ "publisher": "a", "name": "running", "version": "1.0.0", "store": "mirror" }).into(),
            });
            drop(install_with_dependencies(workbench, vsix, cx));
        });
        cx.run_until_parked();
        assert_eq!(sent_jobs(&fixture.messages), ["a.missing", if local { "vsix" } else { "second.yaml" }]);
    }
}

#[gpui::test]
fn a_vsix_rechecks_signature_policy_between_dependency_lookup_and_download(cx: &mut TestAppContext) {
    let (gallery, requests) = exthost::stores::test_support::serve_logged_gallery(vec![("redhat.toml".into(), stores::gallery_entry("redhat.toml", &[], &[]))]);
    let (fixture, workbench, cx) = stores::workbench_on_stores("vsix-lookup-policy", stores::both(gallery, stores::gallery()), cx);
    let vsix = write_vsix(&fixture.dir, &["redhat.toml"], &[]);
    let result = workbench.update(cx, |workbench, cx| {
        let pending = workbench.install_vsixs(vec![vsix], false, cx);
        stores::enable_signature_checks(workbench);
        pending
    });
    cx.run_until_parked();
    assert!(requests.lock().unwrap().iter().any(|body| body.contains("redhat.toml")));
    assert!(!fixture.dir.join("data/CachedExtensionVSIXs/open-vsx").exists());
    let crate::commands::Outcome::Pending(mut result) = result else { panic!("waiting for the lookup") };
    let error = result.try_recv().unwrap().expect("the batch was rejected").unwrap_err();
    assert_eq!(error["message"], "The source of 'redhat.toml' changed or was disabled.");
    assert!(sent_jobs(&fixture.messages).is_empty());
}

/// A pending batch must still match each dependency's recorded store and policy once downloads finish.
#[gpui::test]
fn gallery_and_vsix_jobs_recheck_each_dependency_before_submission(cx: &mut TestAppContext) {
    for (local, change) in [(false, "profile"), (true, "profile"), (true, "store"), (true, "policy")] {
        let dependencies = ["redhat.toml"];
        let (fixture, workbench, cx) = stores::workbench_on_stores(&format!("dependency-change-{local}-{change}"), dependency_galleries(&dependencies), cx);
        let vsix = local.then(|| write_vsix(&fixture.dir, &dependencies, &[]));
        let result = workbench.update(cx, |workbench, cx| install_with_dependencies(workbench, vsix, cx));
        let crate::commands::Outcome::Pending(mut result) = result else { panic!("waiting for the downloads") };
        let cache = fixture.dir.join("data/CachedExtensionVSIXs/open-vsx");
        while !cache.exists() {
            assert!(cx.executor().tick(), "the gallery download did not start");
        }
        assert!(std::fs::read_dir(cache).unwrap().next().is_some(), "the worker wrote the package");
        workbench.update(cx, |workbench, _| match change {
            "profile" => disabled_mirror_dependency(workbench, &fixture),
            "store" => {
                let mut current = workbench.stores.all().to_vec();
                current[0].url.push_str("/replacement");
                workbench.stores = exthost::stores::Stores::new(current, &crate::VERSION);
            }
            "policy" => stores::enable_signature_checks(workbench),
            _ => unreachable!(),
        });
        cx.run_until_parked();
        let error = result.try_recv().unwrap().expect("the batch was rejected").unwrap_err();
        assert_eq!(error["message"], "The source of 'redhat.toml' changed or was disabled.");
        assert!(sent_jobs(&fixture.messages).is_empty());
    }
}

/// Starts `workbench` with version 1.0.0 of the gallery extension `a.yaml` installed; the gallery has 2.0.0.
fn start_with_an_outdated_extension(fixture: &Fixture, workbench: &gpui::Entity<Workbench>, cx: &mut VisualTestContext) {
    let description = json!({ "name": "yaml", "publisher": "a", "version": "1.0.0", "uuid": "uuid-a.yaml" });
    let installed = exthost::scan::ScannedExtension { id: "a.yaml".into(), location: fixture.dir.clone(), description: description.into() };
    let user = UserExtensions::new(fixture.dir.join("extensions"), &crate::VERSION);
    workbench.update(cx, |workbench, cx| {
        workbench.extensions = vec![installed.clone()];
        workbench.set_installed_extensions(vec![installed], user, Vec::new(), cx);
    });
    cx.run_until_parked();
}

/// extensionsWorkbenchService.ts `eventuallyCheckForUpdates(true)` then `autoUpdateExtensions`: an outdated extension
/// updates after startup with no command from the user.
#[gpui::test]
fn an_outdated_extension_updates_by_itself_at_startup(cx: &mut TestAppContext) {
    let (fixture, workbench, cx) = workbench_on_gallery("auto-update-startup", &[("a.yaml", &[], &[])], cx);
    start_with_an_outdated_extension(&fixture, &workbench, cx);
    assert_eq!(sent_jobs(&fixture.messages), ["a.yaml"]);
}

/// extensionsWorkbenchService.ts `UpdatesCheckInterval`: a window left open checks again after 12 hours, and reads
/// `extensions.autoCheckUpdates` at that time.
#[gpui::test]
fn an_outdated_extension_updates_by_itself_at_the_next_interval(cx: &mut TestAppContext) {
    let (fixture, workbench, cx) = workbench_on_gallery("auto-update-interval", &[("a.yaml", &[], &[])], cx);
    let auto_check = |on: bool, cx: &mut VisualTestContext| {
        workbench.update(cx, |workbench, _| workbench.settings.lock().unwrap().update_value("extensions.autoCheckUpdates", Some(&json!(on)), config::service::Target::User, None, &[]).unwrap());
    };
    auto_check(false, cx);
    start_with_an_outdated_extension(&fixture, &workbench, cx);
    assert_eq!(sent_jobs(&fixture.messages), Vec::<String>::new(), "the startup check is off");
    auto_check(true, cx);
    cx.executor().advance_clock(Duration::from_secs(12 * 60 * 60));
    cx.run_until_parked();
    assert_eq!(sent_jobs(&fixture.messages), ["a.yaml"]);
}

/// An update installs from the store the check found it in: a storeless install whose update came from the second
/// store does not move to the first store carrying the same id.
#[gpui::test]
fn an_update_installs_from_the_store_that_was_checked(cx: &mut TestAppContext) {
    let (fixture, workbench, cx) = workbench_on_gallery("update-checked-store", &[("a.yaml", &[], &[])], cx);
    let entry = || vec![("a.yaml".to_string(), gallery_entry("a.yaml", &[], &[]))];
    let stores = exthost::stores::Stores::new(
        vec![
            exthost::stores::test_support::vscode_store("first", &serve_gallery(entry())),
            exthost::stores::test_support::vscode_store("mirror", &serve_gallery(entry())),
        ],
        &crate::VERSION,
    );
    let downloads = fixture.dir.join("data/CachedExtensionVSIXs");
    let mut trusted = Vec::new();
    for store in ["first", "mirror"] {
        let extension = stores.installable_extension("a.yaml", None, false, Some(store)).unwrap();
        trusted.push((extension.publisher_trust_key(), extension.publisher_display_name.clone()));
        std::fs::write(exthost::stores::download_location(&extension, &downloads).unwrap(), exthost::zip::write_stored(&[("extension/package.json", b"{}")])).unwrap();
    }
    let description = json!({ "name": "yaml", "publisher": "a", "version": "1.0.0", "uuid": "uuid-a.yaml" });
    let installed = exthost::scan::ScannedExtension { id: "a.yaml".into(), location: fixture.dir.clone(), description: description.into() };
    workbench.update(cx, |workbench, cx| {
        workbench.stores = stores;
        workbench.trust_publishers(&trusted);
        workbench.extensions = vec![installed.clone()];
        workbench.extensions_viewlet.installed = vec![installed];
        workbench.extensions_viewlet.gallery.insert("a.yaml".into(), GalleryExtension { id: "a.yaml".into(), version: "2.0.0".into(), store: "mirror".into(), ..Default::default() });
        let extension = workbench.find_extension("a.yaml").unwrap();
        drop(workbench.update_extension(&extension, cx));
    });
    cx.run_until_parked();
    let job_stores: Vec<String> = fixture
        .messages
        .try_iter()
        .filter_map(|message| match message.extensions {
            Some((Job::InstallGallery(_, extension), _)) => Some(extension.store),
            _ => None,
        })
        .collect();
    assert_eq!(job_stores, ["mirror"]);
}

/// extensionsActions.ts `InstallAnotherVersionAction`: a pre-release install picks from every compatible version, the
/// installed one marked current, and the picked version installs.
#[gpui::test]
fn install_specific_version_installs_the_picked_version(cx: &mut TestAppContext) {
    let (fixture, workbench, cx) = workbench_on_gallery("another-version", &[("a.yaml", &[], &[])], cx);
    let description = json!({ "name": "yaml", "publisher": "a", "version": "2.1.2026112008", "preRelease": true, "uuid": "uuid-a.yaml" });
    let installed = exthost::scan::ScannedExtension { id: "a.yaml".into(), location: fixture.dir.clone(), description: description.into() };
    workbench.update(cx, |workbench, _| {
        workbench.load_keybindings(crate::keybindings::default_keybindings(&[]), "/nonexistent/User/keybindings.json".into());
        workbench.extensions = vec![installed.clone()];
        workbench.extensions_viewlet.installed = vec![installed];
    });
    let enabled = workbench.update_in(cx, |workbench, window, _| {
        let extension = workbench.find_extension("a.yaml").unwrap();
        let actions = workbench.manage_extension_actions(&extension, false, window);
        actions.into_iter().find_map(|action| match action {
            crate::menus::MenuAction::Command { id, enabled, .. } if id == "workbench.extensions.action.install.anotherVersion" => Some(enabled),
            _ => None,
        })
    });
    assert_eq!(enabled, Some(true));
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command("workbench.extensions.action.install.anotherVersion", vec![json!("a.yaml")], window, cx)));
    cx.run_until_parked();
    let picks = workbench.read_with(cx, |workbench, _| {
        let input = workbench.quick_inputs.current().expect("the version pick");
        let rows = input.order.iter().map(|row| (input.rows[*row].item.label.clone(), input.rows[*row].item.description.clone().unwrap_or_default()));
        (input.placeholder.clone().unwrap_or_default(), rows.collect::<Vec<_>>())
    });
    assert_eq!(picks.0, "Select Version to Install");
    let labels: Vec<&str> = picks.1.iter().map(|(label, _)| label.as_str()).collect();
    assert_eq!(labels, ["2.1.2026112008", "2.0.0"]);
    assert!(picks.1[0].1.ends_with(" (pre-release) (current)"), "{}", picks.1[0].1);
    assert!(!picks.1[1].1.contains('('), "{}", picks.1[1].1);
    cx.simulate_keystrokes("down enter");
    cx.run_until_parked();
    assert_eq!(sent_jobs(&fixture.messages), ["a.yaml"]);
}

/// extensionsWorkbenchService.ts `downloadVSIX` with `any`: every version of the gallery extension is offered, then the
/// folder to save the VSIX in is asked for.
#[gpui::test]
fn download_specific_version_picks_a_version_then_a_folder(cx: &mut TestAppContext) {
    let (_fixture, workbench, cx) = workbench_on_gallery("download-version", &[("a.yaml", &[], &[])], cx);
    workbench.update(cx, |workbench, _| workbench.load_keybindings(crate::keybindings::default_keybindings(&[]), "/nonexistent/User/keybindings.json".into()));
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command("workbench.extensions.action.downloadSpecificVersion", vec![json!("a.yaml")], window, cx)));
    cx.run_until_parked();
    let picks = workbench.read_with(cx, |workbench, _| {
        let input = workbench.quick_inputs.current().expect("the version pick");
        let labels = input.order.iter().map(|row| input.rows[*row].item.label.clone());
        (input.placeholder.clone().unwrap_or_default(), labels.collect::<Vec<_>>())
    });
    assert_eq!(picks, ("Select Version to Download".to_string(), vec!["2.1.2026112008".to_string(), "2.0.0".to_string()]));
    cx.simulate_keystrokes("down enter");
    cx.run_until_parked();
    assert!(cx.did_prompt_for_paths(), "the folder dialog opens");
    cx.simulate_path_prompt_response(|options| {
        assert!(options.directories && !options.files);
        None
    });
}

/// The deltas sent to the host: the ids started and the ids stopped.
fn sent_deltas(messages: &Receiver<HostMessage>) -> Vec<(Vec<String>, Vec<String>)> {
    let mut deltas = Vec::new();
    for message in messages.try_iter() {
        if let Some((Job::Delta(to_add, to_remove), _)) = message.extensions {
            deltas.push((to_add.into_iter().map(|extension| extension.id).collect(), to_remove));
        }
    }
    deltas
}

/// extensionsWatcher.ts: an extension the CLI adds to the profile's extensions.json starts in the running window, one
/// it removes stops, and one that already runs makes no delta.
#[gpui::test]
fn extensions_installed_by_another_source_start_and_stop(cx: &mut TestAppContext) {
    let (fixture, workbench, cx) = workbench_on_gallery("extensions-watcher", &[], cx);
    let cli = UserExtensions::new(fixture.dir.join("extensions"), &crate::VERSION);
    workbench.update(cx, |workbench, _| workbench.extensions_viewlet.user = Some(cli.clone_for_profile()));
    let vsix = write_vsix(&fixture.dir, &[], &[]);
    let changed = vec![Change { path: cli.extensions_file.clone(), kind: ChangeType::Updated }];

    let installed = cli.install_vsix(&vsix).unwrap();
    workbench.update(cx, |workbench, cx| workbench.profile_extensions_changed(&changed, cx));
    cx.executor().advance_clock(Duration::from_millis(200));
    cx.run_until_parked();
    assert_eq!(sent_deltas(&fixture.messages), [(vec!["a.root".to_owned()], Vec::new())]);

    workbench.update(cx, |workbench, cx| {
        workbench.extensions = vec![installed];
        drop(workbench.apply_profile_extensions(cx));
    });
    cx.run_until_parked();
    assert_eq!(sent_deltas(&fixture.messages), []);

    cli.uninstall("a.root").unwrap();
    workbench.update(cx, |workbench, cx| workbench.profile_extensions_changed(&changed, cx));
    cx.executor().advance_clock(Duration::from_millis(200));
    cx.run_until_parked();
    assert_eq!(sent_deltas(&fixture.messages), [(Vec::new(), vec!["a.root".to_owned()])]);
}

/// The stores follow `extensions.stores`: a duplicate entry is left out, an update found in a store that is no longer
/// enabled is dropped, and a store switched to `verify: "none"` says so.
#[gpui::test]
fn the_stores_follow_the_setting(cx: &mut TestAppContext) {
    let (_fixture, workbench, cx) = workbench_on_gallery("stores-setting", &[], cx);
    workbench.update(cx, |workbench, cx| {
        let ids = |workbench: &Workbench| workbench.stores.enabled().map(|store| store.id.clone()).collect::<Vec<_>>();
        workbench.stores = workbench.configured_stores();
        assert_eq!(ids(workbench), ["open-vsx", "zed-community"]);
        let update = GalleryExtension { id: "a.yaml".into(), store: "open-vsx".into(), ..GalleryExtension::default() };
        workbench.extensions_viewlet.gallery.insert(update.id.clone(), update);
        let stores = json!([
            { "id": "open-vsx", "enabled": false },
            { "id": "mirror", "type": "vscode", "url": "https://mirror.example" },
            { "id": "mirror", "type": "vscode", "url": "https://other.example" },
        ]);
        let before = workbench.model_creation_options();
        let change = workbench.settings.lock().unwrap().update_value(exthost::stores::SETTING, Some(&stores), config::service::Target::User, None, &[]).unwrap();
        workbench.configuration_changed(&change, before, cx);
        assert_eq!(ids(workbench), ["zed-community", "mirror"]);
        assert_eq!(workbench.stores.all().len(), 3);
        assert!(workbench.extensions_viewlet.gallery.is_empty());

        let before = workbench.model_creation_options();
        let stores = json!([{ "id": "open-vsx", "enabled": false }, { "id": "mirror", "type": "vscode", "url": "https://mirror.example", "verify": "none" }]);
        let change = workbench.settings.lock().unwrap().update_value(exthost::stores::SETTING, Some(&stores), config::service::Target::User, None, &[]).unwrap();
        workbench.configuration_changed(&change, before, cx);
        let messages: Vec<&str> = workbench.notifications.model.items.iter().map(|item| item.message.raw.as_str()).collect();
        assert_eq!(messages, ["The store 'mirror' no longer checks signatures: its extensions install without a signature check."]);
    });
}

#[test]
fn a_missing_gallery_key_uses_the_signature_message_in_the_active_language() {
    let error = anyhow::Error::new(exthost::stores::vscode::InstallError::MissingGalleryKey);
    assert!(super::install_error(&error).contains("public key"));
    let _pack = crate::nls::test_pack::set(json!({
        "vs/platform/extensionManagement/node/extensionManagementService": {
            "signature verification failed": "Signaturkontrollen mislyktes med feilen {0}."
        }
    }));
    assert_eq!(super::install_error(&error), "Signaturkontrollen mislyktes med feilen MissingOpenVSXPublicKey.");
}

#[gpui::test]
fn failed_install_uses_the_gallery_message_and_preserves_the_id(cx: &mut TestAppContext) {
    let _pack = crate::nls::test_pack::set(json!({
        "vs/workbench/contrib/extensions/browser/extensionsWorkbenchService": {
            "not found": "Nie znaleziono rozszerzenia {0}.",
            "not found version": "Brak wersji {1} rozszerzenia {0}."
        }
    }));
    let (_fixture, workbench, cx) = workbench_on_gallery("missing-install", &[], cx);
    for (version, expected) in [(None, "Nie znaleziono rozszerzenia test.missing."), (Some("1.2.3"), "Brak wersji 1.2.3 rozszerzenia test.missing.")] {
        workbench.update(cx, |workbench, cx| drop(workbench.install_from_gallery("test.missing".into(), version.map(str::to_owned), false, None, cx)));
        cx.run_until_parked();
        workbench.read_with(cx, |workbench, _| assert!(workbench.notifications.model.items.iter().any(|item| item.message.raw == expected)));
    }
}

#[gpui::test]
fn refresh_finds_a_local_changelog_with_the_gallery_offline(cx: &mut TestAppContext) {
    let (fixture, workbench, cx) = workbench_on_gallery("offline-changelog", &[], cx);
    let extensions = fixture.dir.join("extensions");
    let folder = extensions.join("fixture.cache-1.0.0");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("package.json"), r#"{"name":"cache","publisher":"fixture","version":"1.0.0","engines":{"vscode":"^1.90.0"}}"#).unwrap();
    std::fs::write(extensions.join("extensions.json"), r#"[{"identifier":{"id":"fixture.cache"},"version":"1.0.0","relativeLocation":"fixture.cache-1.0.0"}]"#).unwrap();
    let (other_group, other_model) = workbench.update_in(cx, |workbench, window, cx| {
        workbench.stores = exthost::stores::test_support::product_gallery(&exthost::stores::test_support::closed_url(), &crate::VERSION);
        workbench.extensions_viewlet.user = Some(UserExtensions::new(extensions, &crate::VERSION));
        workbench.extensions_viewlet.builtins = vec![exthost::scan::scan_extension(&Path::new(env!("VSCODE_SRC")).join("extensions/markdown-language-features"), true).unwrap()];
        assert!(workbench.rescan_installed_extensions());
        let neighbor = workbench.find_extension("vscode.markdown-language-features").unwrap();
        workbench.open_extension_editor(neighbor, false, window, cx);
        let other = (workbench.editors.id, workbench.editors.pane_editor().unwrap().model_id);
        drop(workbench.execute_command("workbench.action.newGroupRight", vec![], window, cx));
        assert_ne!(workbench.editors.id, other.0);
        let extension = workbench.find_extension("fixture.cache").unwrap();
        workbench.open_extension_editor(extension, false, window, cx);
        other
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("extension-changelog-tab").is_none());
    std::fs::write(folder.join("CHANGELOG.md"), "# New history").unwrap();
    workbench.update_in(cx, |workbench, window, cx| {
        drop(workbench.execute_command("workbench.extensions.action.refreshExtension", vec![], window, cx));
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("extension-changelog-tab").is_some());
    workbench.read_with(cx, |workbench, _| {
        assert_eq!(workbench.editors.group_active(other_group).map(|(pane, _)| pane.model_id), Some(other_model));
        assert_eq!(workbench.extension_editors.len(), 2, "refresh keeps the other group's README state");
    });
}

/// The Extensions view's installed Zed package names its languages by the window's ids: its "Shell Script" is
/// VS Code's `shellscript`, not Zed's `shell script`.
#[gpui::test]
fn the_installed_zed_package_s_languages_take_the_window_s_ids(cx: &mut TestAppContext) {
    let (fixture, workbench, cx) = workbench_on_gallery("zed-installed-ids", &[], cx);
    exthost::zed_manifest::test_support::write_package(&fixture.dir.join("extensions/zed.toml-1.1.0"));
    std::fs::write(fixture.dir.join("extensions/extensions.json"), r#"[{ "identifier": { "id": "zed.toml" }, "relativeLocation": "zed.toml-1.1.0", "version": "1.1.0" }]"#).unwrap();
    let shell = exthost::scan::scan_extension(&Path::new(env!("VSCODE_SRC")).join("extensions/shellscript"), true).unwrap();
    workbench.update(cx, |workbench, _| {
        let user = exthost::extension_management::UserExtensions::new(fixture.dir.join("extensions"), &crate::VERSION);
        workbench.extensions_viewlet.builtins = vec![shell];
        workbench.extensions_viewlet.user = Some(user);
        assert!(workbench.rescan_installed_extensions());
        let zed = workbench.extensions_viewlet.installed.iter().find(|extension| extension.id == "zed.toml").unwrap();
        let ids: Vec<&str> = zed.description["contributes"]["languages"].as_array().unwrap().iter().map(|language| language["id"].as_str().unwrap()).collect();
        assert!(ids.contains(&"shellscript") && !ids.contains(&"shell script"), "{ids:?}");
    });
}

/// A Zed package's settings and debuggers: a section of `<server>.*` settings per language server, a binary path
/// per debug adapter, a key another extension registered first stays that extension's; its debug adapters are
/// debug types with their schema for launch and attach.
#[test]
fn a_zed_package_s_settings_and_debuggers_register() {
    let folder = std::env::temp_dir().join(format!("zed-settings-{}", std::process::id()));
    exthost::zed_manifest::test_support::write_package(&folder);
    let zed = exthost::scan::scan_extension(&folder, false).unwrap();
    let first = json!({ "contributes": { "configuration": { "properties": { "taplo.settings": { "type": "object" } } } } });
    // Other windows report scan diagnostics under zed.toml in the process-wide message log.
    // Give this registration its own key so only its configuration diagnostics are observed.
    let registration = "zed.settings-test";
    let registry = Registry::with_extensions(&[("someone.taplo", &first), (registration, &zed.description)]);
    assert!(registry.property("taplo.binary.path").is_some_and(|property| property.schema["type"] == "string" && property.restricted));
    assert!(registry.property("rdbg.binary.path").is_some());
    let messages = crate::workbench::extension_features::extension_messages(registration, &registry);
    assert_eq!(messages, [(crate::notifications::Severity::Warning, "Cannot register 'taplo.settings'. This property is already registered.".to_owned())]);
    let debuggers = config::debuggers::debuggers(&[(zed.id.as_str(), &zed.description)]);
    assert_eq!(debuggers.iter().map(|debugger| (debugger.debug_type.as_str(), debugger.label())).collect::<Vec<_>>(), [("rdbg", "rdbg")]);
    assert_eq!(debuggers[0].contribution["configurationAttributes"]["attach"]["properties"]["script"]["type"], "string");
    std::fs::remove_dir_all(folder).unwrap();
}

/// A Zed package brings its languages, tree-sitter grammars, themes, icon themes and snippets when it starts and
/// takes them along when it stops, without a restart; an open document of its language takes its grammar, its
/// configuration and its outline.
#[gpui::test]
fn a_zed_package_s_contributions_come_and_go_with_it(cx: &mut TestAppContext) {
    let (fixture, workbench, cx) = workbench_on_gallery("zed-contributions", &[], cx);
    let folder = fixture.dir.join("extensions/zed.toml-1.1.0");
    exthost::zed_manifest::test_support::write_package(&folder);
    let zed = exthost::scan::scan_extension(&folder, false).unwrap();
    let file = fixture.dir.join("Cargo.toml");
    std::fs::write(&file, "[package]\nname = \"x\"\n\n[dependencies]\nserde = \"1\"\n").unwrap();
    workbench.update(cx, |workbench, cx| workbench.set_running_extensions(vec![zed.clone()], cx));
    workbench.update_in(cx, |workbench, window, cx| workbench.open_file(file.clone(), true, window, cx));
    cx.run_until_parked();
    workbench.read_with(cx, |workbench, _| {
        let document = workbench.editors.active().unwrap().document();
        assert_eq!(document.language_id, "toml");
        assert!(document.tokens.is_tree_sitter());
        assert_eq!(workbench.languages.comments("toml").line, Some("#"));
        assert_eq!(workbench.color_themes.iter().map(|theme| theme.label.as_str()).collect::<Vec<_>>(), ["Fam Dark", "Fam Light"]);
        assert_eq!(crate::file_icons::file_icon_themes(&workbench.extensions).into_iter().map(|theme| theme.id).collect::<Vec<_>>(), ["Icons"]);
        assert_eq!(workbench.extensions[0].description["contributes"]["snippets"][0]["zedGlobal"], true);
    });
    let uri = json!({ "scheme": "file", "path": file.to_string_lossy() });
    let symbols = workbench.update_in(cx, |workbench, window, cx| workbench.execute_command("_executeDocumentSymbolProvider", vec![uri], window, cx));
    cx.run_until_parked();
    let crate::commands::Outcome::Pending(symbols) = symbols else { panic!("the outline is computed") };
    let symbols = futures::executor::block_on(symbols).unwrap().unwrap();
    let names = |symbols: &serde_json::Value| symbols.as_array().unwrap().iter().map(|symbol| symbol["name"].as_str().unwrap().to_owned()).collect::<Vec<_>>();
    assert_eq!(names(&symbols), ["package", "dependencies"]);
    assert_eq!(names(&symbols[1]["children"]), ["serde"]);

    workbench.update(cx, |workbench, cx| workbench.set_running_extensions(Vec::new(), cx));
    cx.run_until_parked();
    workbench.read_with(cx, |workbench, _| {
        assert!(!workbench.editors.active().unwrap().document().tokens.is_tree_sitter());
        assert!(workbench.color_themes.is_empty());
        assert!(!workbench.languages.is_registered("toml"));
        assert!(!workbench.has_document_symbol_provider(workbench.editors.active().unwrap().model_id));
    });
}

/// The reasons only the port has: a store that is off, removed, missing or changed.
#[test]
fn a_store_that_cannot_install_is_named_in_the_display_language() {
    use exthost::stores::vscode::InstallError;
    let _pack = crate::nls::test_pack::set(crate::nls::test_pack::gaps("de"));
    let (id, store) = ("a.b".to_owned(), "Meins".to_owned());
    for (error, message) in [
        (InstallError::StoreDisabled(id.clone(), store.clone()), "Die Erweiterung „a.b“ kann nicht installiert werden, weil ihr Store „Meins“ deaktiviert ist."),
        (InstallError::StoreRemoved(id.clone(), store), "Die Erweiterung „a.b“ kann nicht installiert werden, weil ihr Store „Meins“ entfernt wurde."),
        (InstallError::NoStore(id.clone()), "Die Erweiterung „a.b“ kann nicht installiert werden, weil kein Erweiterungsstore aktiviert ist. Aktivieren Sie einen unter „Erweiterungen: Stores verwalten...“"),
        (InstallError::SourceChanged(id.clone()), "Die Quelle von „a.b“ hat sich geändert oder wurde deaktiviert."),
    ] {
        assert_eq!(super::install_error(&error.into()), message);
    }
    // The error itself stays English, for a caller without the pack.
    assert_eq!(InstallError::NotFound(id, None).to_string(), "The extension 'a.b' cannot be installed because it was not found.");
}

/// `installExtensions` runs its tasks together, and the dependencies and pack members still install in their order.
#[test]
fn a_pack_downloads_together_into_jobs_in_its_order() {
    let ids = ["a.one", "a.two", "a.three", "a.four", "a.five", "a.six"];
    let stores = exthost::stores::test_support::product_gallery(&serve_gallery(ids.iter().map(|id| (id.to_string(), gallery_entry(id, &[], &[]))).collect()), &crate::VERSION);
    let downloads = std::env::temp_dir().join(format!("code-download-all-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&downloads);
    let packages: Vec<_> = ids
        .iter()
        .map(|id| {
            let extension = stores.installable_extension(id, None, false, None).unwrap();
            std::fs::write(exthost::stores::download_location(&extension, &downloads).unwrap(), exthost::zip::write_stored(&[("extension/package.json", b"{}")])).unwrap();
            (extension, exthost::stores::Operation::Install)
        })
        .collect();
    let jobs = super::download_all(&stores, packages, &downloads, super::SignaturePolicy { enabled: false, install_anyway: false }).unwrap();
    let installed: Vec<&str> = jobs
        .iter()
        .map(|job| match job {
            Job::InstallGallery(_, extension) => extension.id.as_str(),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(installed, ids);
    std::fs::remove_dir_all(&downloads).unwrap();
}
