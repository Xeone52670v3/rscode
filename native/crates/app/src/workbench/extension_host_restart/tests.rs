use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use exthost::proposed_api::{Environment, ProposedApi};
use exthost::scan::{ScannedExtension, scan_extension};
use gpui::TestAppContext;
use serde_json::json;

use crate::extension_host_start::{HostLaunch, HostProcess};
use crate::host_sync::HostSync;
use crate::languages::Languages;
use crate::theme::load_theme;
use crate::workbench::Workbench;

/// relauncher.contribution.ts `onConfigurationChange`: an extension's new default of a restart setting does not ask
/// to restart (`ConfigurationTarget.DEFAULT`), a user's change does.
#[gpui::test]
fn a_changed_default_does_not_ask_to_restart(cx: &mut TestAppContext) {
    let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
    let theme = load_theme(&[scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap()], "Dark Modern").unwrap();
    let dir = std::env::temp_dir().join(format!("rscode-restart-default-{}", std::process::id()));
    let settings = std::sync::Arc::new(std::sync::Mutex::new(config::service::Settings::load(config::registry::Registry::with_extensions(&[]), dir.join("User"), None)));
    let (workbench, cx) = cx.add_window_view(|_, cx| Workbench::new(theme, app_root.clone(), None, Languages::new(&[]), settings, HostSync::new(std::sync::mpsc::channel().0), cx));
    workbench.update(cx, |workbench, _| workbench.settings.lock().unwrap().update_value("window.dialogStyle", Some(&json!("custom")), config::service::Target::User, None, &[]).unwrap());
    let render = |cx: &mut gpui::VisualTestContext| {
        cx.update(|window, _| {
            window.activate_window();
            window.refresh();
        });
        cx.run_until_parked();
    };
    render(cx);
    let description = json!({ "contributes": { "configurationDefaults": { "accessibility.verbosity.debug": false } } });
    workbench.update(cx, |workbench, cx| workbench.set_running_extensions_after_restart(vec![ScannedExtension { id: "pub.defaults".into(), location: dir.clone(), description: description.into() }], cx));
    render(cx);
    assert_eq!(workbench.read_with(cx, |workbench, _| workbench.setting("accessibility.verbosity.debug")), json!(false));
    assert!(workbench.read_with(cx, |workbench, _| workbench.dialogs.is_empty()), "a new default does not ask");
    workbench.update(cx, |workbench, _| workbench.update_setting("accessibility.verbosity.debug", json!(true)));
    render(cx);
    assert_eq!(workbench.read_with(cx, |workbench, _| workbench.dialogs.len()), 1, "a user's change asks");
    let _ = std::fs::remove_dir_all(dir);
}

#[gpui::test]
fn a_host_restart_gives_the_extensions_the_proposals_its_window_allows(cx: &mut TestAppContext) {
    let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
    let theme = load_theme(&[scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap()], "Dark Modern").unwrap();
    let dir = std::env::temp_dir().join(format!("code-gpui-restart-proposals-{}", std::process::id()));
    let settings = std::sync::Arc::new(std::sync::Mutex::new(config::service::Settings::load(config::registry::Registry::with_extensions(&[]), dir.join("User"), None)));
    let (workbench, cx) = cx.add_window_view(|_, cx| Workbench::new(theme, app_root.clone(), None, Languages::new(&[]), settings, HostSync::new(std::sync::mpsc::channel().0), cx));
    let running = workbench.update(cx, |workbench, _| {
        let stable = Environment { is_built: true, is_extension_development: false, quality: Some("stable"), enabled_proposed_api: None };
        workbench.proposed_api = ProposedApi::new(&stable, &json!({ "vscode.sample": ["activeComment"] }));
        let description = json!({ "identifier": { "value": "vscode.sample" }, "isBuiltin": true, "enabledApiProposals": ["activeComment", "agentEditorComments"] });
        workbench.extensions_viewlet.builtins = vec![ScannedExtension { id: "vscode.sample".into(), location: dir.clone(), description: description.into() }];
        workbench.extensions_to_run()
    });
    assert_eq!(running[0].description["enabledApiProposals"], json!(["activeComment"]));
}

/// A window whose host restarts run a silent host (`HostProcess::Silent`): each start sends its init data and the
/// host's end of the connection to the returned receiver.
fn silent_host_window<'a>(cx: &'a mut TestAppContext, name: &str) -> (gpui::Entity<Workbench>, &'a mut gpui::VisualTestContext, Receiver<(serde_json::Value, exthost::SilentPeer)>, PathBuf) {
    // The exthost-session thread wakes the window's status loop.
    cx.executor().allow_parking();
    let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
    let theme = load_theme(&[scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap()], "Dark Modern").unwrap();
    let dir = std::env::temp_dir().join(format!("rscode-restart-{name}-{}", std::process::id()));
    let settings = std::sync::Arc::new(std::sync::Mutex::new(config::service::Settings::load(config::registry::Registry::with_extensions(&[]), dir.join("settings/User"), None)));
    let (workbench, cx) = cx.add_window_view(|_, cx| Workbench::new(theme, app_root.clone(), None, Languages::new(&[]), settings, HostSync::new(std::sync::mpsc::channel().0), cx));
    let (opened, host_opened) = std::sync::mpsc::channel();
    workbench.update(cx, |workbench, _| {
        workbench.extensions_viewlet.user = Some(exthost::extension_management::UserExtensions::new(dir.join("extensions"), "1.148.0"));
        workbench.host_launch = Some(HostLaunch { process: HostProcess::Silent(opened), user_data: dir.join("user-data") });
    });
    (workbench, cx, host_opened, dir)
}

/// Restart Extension Host, and the started host's init data and end of the connection.
fn restart_silent_host(workbench: &gpui::Entity<Workbench>, cx: &mut gpui::VisualTestContext, host_opened: &Receiver<(serde_json::Value, exthost::SilentPeer)>) -> (serde_json::Value, exthost::SilentPeer) {
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command("workbench.action.restartExtensionHost", Vec::new(), window, cx)));
    cx.run_until_parked();
    host_opened.recv_timeout(Duration::from_secs(10)).expect("the restart starts a host")
}

/// abstractExtensionService.ts `_startExtensionHostsIfNecessary`: a restarted host starts as the window's first one,
/// with the window's user data folder (main.rs `--user-data-dir`), not one derived again from the settings path.
#[gpui::test]
fn a_host_restart_starts_the_host_as_the_window_did(cx: &mut TestAppContext) {
    let (workbench, cx, host_opened, dir) = silent_host_window(cx, "start");
    let (init, peer) = restart_silent_host(&workbench, cx, &host_opened);
    drop(peer);
    assert_eq!(init["environment"]["globalStorageHome"], exthost::scan::file_uri(&dir.join("user-data/User/globalStorage")));
    assert_eq!(workbench.read_with(cx, |workbench, _| workbench.extension_host_starts), 1);
    let _ = std::fs::remove_dir_all(dir);
}

/// A notebook with a non-default selection and a reference held by the outgoing host.
fn show_notebook(workbench: &gpui::Entity<Workbench>, cx: &mut gpui::VisualTestContext, dirty: bool) -> (String, u64, String) {
    let uri = json!({ "scheme": "untitled", "path": "/Untitled-1.ipynb" });
    let key = crate::notebook::uri_string(&uri);
    let cells = ["first", "second"].map(|source| json!({ "cellKind": 2, "language": "python", "source": source, "outputs": [], "metadata": {} }));
    workbench.update_in(cx, |w, window, cx| {
        w.host.notebooks.held.push(key.clone());
        w.add_notebook(uri, "jupyter-notebook", &json!({ "metadata": {}, "cells": cells }), dirty, cx);
        w.show_notebook(&key, &json!({ "selections": [{ "start": 1, "end": 2 }] }), window, cx).unwrap();
        (key.clone(), w.host.notebooks.model(&key).unwrap().instance_id, w.active_notebook_editor().unwrap().id.clone())
    })
}

/// A real host launch replaces HostSync. The next editor change must find the same notebook and cell models.
#[gpui::test]
fn notebook_host_restart_preserves_the_visible_editor_and_rebinds_its_kernel(cx: &mut TestAppContext) {
    let (workbench, cx, host_opened, dir) = silent_host_window(cx, "notebook");
    let (key, instance, editor_id) = show_notebook(&workbench, cx, false);
    let kernel = json!({ "id": "test.kernel", "notebookType": "jupyter-notebook" });
    workbench.update(cx, |w, cx| {
        let notebooks = &mut w.host.notebooks;
        let uri = notebooks.model(&key).unwrap().uri.clone();
        notebooks.serializers.push(crate::notebook::Serializer { handle: 1, view_type: "jupyter-notebook".into(), options: json!({}), registration: json!({}) });
        notebooks.renderer_messages.insert("renderer".into(), vec![(editor_id.clone(), json!("pending"))]);
        notebooks.kernels.add(2, &kernel);
        notebooks.kernels.select(Some("test.kernel"), "jupyter-notebook", &uri);
        notebooks.kernels.start_cell(&key, 0);
        notebooks.kernels.variable_requests.insert("pending".into(), vec![json!("old")]);
        // Only the old host holds this second notebook.
        let other = json!({ "scheme": "untitled", "path": "/Untitled-2.ipynb" });
        notebooks.held.push(crate::notebook::uri_string(&other));
        w.add_notebook(other, "jupyter-notebook", &json!({ "metadata": {}, "cells": [] }), false, cx);
    });
    let (_, peer) = restart_silent_host(&workbench, cx, &host_opened);
    workbench.update(cx, |w, cx| {
        let notebooks = &w.host.notebooks;
        assert_eq!(notebooks.sent_editors, std::slice::from_ref(&editor_id));
        assert_eq!(notebooks.sent_active.as_ref(), Some(&editor_id));
        assert_eq!(notebooks.sent_documents.len(), 1);
        assert_eq!(notebooks.sent_documents[0].0, key);
        assert!(notebooks.held.is_empty() && notebooks.serializers.is_empty() && notebooks.renderer_messages.is_empty());
        assert!(notebooks.kernels.kernels.is_empty() && notebooks.kernels.running.is_empty() && notebooks.kernels.variable_requests.is_empty());
        let editor = w.active_notebook_editor().unwrap();
        assert_eq!(editor.id, editor_id);
        assert_eq!(editor.focus, 1);
        assert_eq!(editor.selections, [(1, 2)]);
        let model = notebooks.model(&key).unwrap();
        assert_eq!(model.instance_id, instance);
        assert_eq!(w.cell_text(&model.cells[1].uri), "second");
        assert!(w.host.has_document(w.cell_model(&model.cells[1].uri).unwrap()));
        let associations = w.host.notebooks.kernels.add(3, &kernel);
        assert_eq!(associations.len(), 1);
        assert!(associations[0].selected && associations[0].kernel_handle == 3);
        w.apply_notebook_edits(&key, &[json!({ "editType": 5, "metadata": { "edited": true } })], cx).unwrap();
        assert!(w.host.notebooks.model(&key).unwrap().dirty);
    });
    drop(peer);
    let _ = std::fs::remove_dir_all(dir);
}

/// mainThreadNotebookDocumentsAndEditors.ts `_updateState`: on crash recovery the unsaved notebook is
/// published once, before its cell documents. Its dirty bit travels separately.
#[gpui::test]
fn notebook_host_restart_republishes_the_dirty_model_before_its_cells(cx: &mut TestAppContext) {
    let (workbench, cx, _, dir) = silent_host_window(cx, "notebook-delta");
    let (key, _, editor_id) = show_notebook(&workbench, cx, true);
    let (sender, receiver) = std::sync::mpsc::channel();
    workbench.update(cx, |w, cx| {
        w.stop_extension_host(cx);
        w.replace_host(HostSync::new(sender));
        w.extension_host_started(cx);
        assert!(w.active_notebook_editor().unwrap().visible_ranges.is_none());
        w.editors_changed(cx);
        assert!(w.host.notebooks.model(&key).unwrap().dirty);
    });
    let sent: Vec<_> = receiver.try_iter().collect();
    let index = |method: &str| sent.iter().position(|message| message.method == method).unwrap();
    assert_eq!(sent.iter().filter(|message| message.method == "$acceptDocumentAndEditorsDelta").count(), 1);
    let notebook = index("$acceptDocumentAndEditorsDelta");
    assert!(notebook < index("$acceptDocumentsAndEditorsDelta"));
    let delta = &sent[notebook].args[0][exthost::rpc::WITH_BUFFERS_KEY];
    assert_eq!(delta["addedDocuments"][0]["cells"][1]["source"], json!(["second"]));
    assert_eq!(delta["addedEditors"][0]["id"], editor_id);
    assert_eq!(delta["addedEditors"][0]["selections"], json!([{ "start": 1, "end": 2 }]));
    assert_eq!(sent[index("$acceptDirtyStateChanged")].args, [delta["addedDocuments"][0]["uri"].clone(), json!(true)]);
    for event in ["onNotebook:jupyter-notebook", "onNotebook:*"] {
        assert!(sent.iter().any(|message| message.method == "$activateByEvent" && message.args[0] == event));
    }
    let _ = std::fs::remove_dir_all(dir);
}

/// A stopped host can still answer a call or expire a reference. The same URI and cell handle may
/// already have another owner by then.
#[gpui::test]
fn notebook_host_restart_ignores_stale_replies_and_reference_timers(cx: &mut TestAppContext) {
    let (workbench, cx, _, dir) = silent_host_window(cx, "notebook-replies");
    let (old_sender, old_receiver) = std::sync::mpsc::channel();
    workbench.update(cx, |w, _| w.host = HostSync::new(old_sender));
    let (key, _, _) = show_notebook(&workbench, cx, false);
    let kernel = json!({ "id": "test.kernel", "notebookType": "jupyter-notebook", "supportedLanguages": ["python"] });
    let (uri, handle) = workbench.update_in(cx, |w, window, cx| {
        let model = w.host.notebooks.model(&key).unwrap();
        let (uri, handle) = (model.uri.clone(), model.cells[0].handle);
        drop(w.handle_notebook_request("MainThreadNotebookDocuments", "$tryOpenNotebook", std::slice::from_ref(&uri), window, cx));
        w.host.notebooks.kernels.add(1, &kernel);
        w.host.notebooks.kernels.select(Some("test.kernel"), "jupyter-notebook", &json!({ "scheme": "untitled", "path": "/closed.ipynb" }));
        drop(w.execute_notebook_cells(&key, vec![handle], window, cx));
        w.register_cell_status_bar_provider(2, None, "jupyter-notebook".into(), cx);
        (uri, handle)
    });
    cx.run_until_parked();
    let mut pending: Vec<_> = old_receiver.try_iter().collect();
    let executed = pending.iter_mut().find(|call| call.method == "$executeCells").unwrap().reply.take().unwrap();
    let status = pending.iter_mut().find(|call| call.method == "$provideNotebookCellStatusBarItems" && call.args[2] == 0).unwrap().reply.take().unwrap();
    let (sender, receiver) = std::sync::mpsc::channel();
    workbench.update_in(cx, |w, window, cx| {
        w.stop_extension_host(cx);
        w.replace_host(HostSync::new(sender));
        w.extension_host_started(cx);
        w.host.notebooks.held.push(key.clone());
        drop(w.handle_notebook_request("MainThreadNotebookKernels", "$addKernel", &[json!(3), kernel], window, cx));
        assert!(w.host.notebooks.kernels.start_cell(&key, handle));
        w.register_cell_status_bar_provider(2, None, "jupyter-notebook".into(), cx);
    });
    let mut current: Vec<_> = receiver.try_iter().collect();
    let associations: Vec<_> = current.iter().filter(|message| message.method == "$acceptNotebookAssociation").map(|message| message.args.clone()).collect();
    assert_eq!(associations, [vec![json!(3), uri, json!(true)]]);
    let replacement = current.iter_mut().find(|call| call.method == "$provideNotebookCellStatusBarItems" && call.args[2] == 0).unwrap().reply.take().unwrap();
    replacement.send(Ok(json!({ "items": [{ "text": "new" }], "cacheId": 1 }))).unwrap();
    cx.run_until_parked();
    executed.send(Ok(json!(null))).unwrap();
    status.send(Ok(json!({ "items": [{ "text": "old" }], "cacheId": 1 }))).unwrap();
    cx.executor().advance_clock(Duration::from_secs(3 * 60));
    cx.run_until_parked();
    workbench.read_with(cx, |w, _| {
        assert_eq!(w.host.notebooks.held, std::slice::from_ref(&key));
        assert!(w.host.notebooks.kernels.state(&key, handle).is_some());
        assert_eq!(w.notebook_views.status_bars.items(&key, handle)[0]["text"], "new");
    });
    let _ = std::fs::remove_dir_all(dir);
}

/// Save Workspace As from an empty window restarts the old workspace's host when the backup move fails.
/// A modified interactive scratchpad gets no save prompt, so its live model and input must survive the restart.
#[gpui::test]
fn notebook_host_restart_keeps_the_interactive_scratchpad_after_a_failed_workspace_move(cx: &mut TestAppContext) {
    let (workbench, cx, host_opened, dir) = silent_host_window(cx, "notebook-workspace-move");
    let user_data = dir.join("user-data");
    let target = dir.join("saved.code-workspace");
    let id = exthost::session::workspace_id(&config::workspace::Workspace::unread(target.clone()));
    std::fs::create_dir_all(user_data.join("Backups")).unwrap();
    std::fs::write(user_data.join("Backups").join(&id), "occupied").unwrap();
    cx.update(|_, cx| {
        let shared_storage = std::sync::Arc::new(std::sync::Mutex::new(storage::Storage::in_memory()));
        cx.set_global(crate::AppState { args: Vec::new(), runtime: exthost::Runtime::Bun, user_data: user_data.clone(), app_root: dir.clone(), builtins: Vec::new(), user_extensions_folder: dir.join("extensions"), shared_storage });
    });
    workbench.update_in(cx, |w, window, cx| {
        w.start_backups(&user_data, None, window, cx);
        drop(w.execute_command("_interactive.open", Vec::new(), window, cx));
    });
    cx.run_until_parked();
    workbench.update_in(cx, |w, window, cx| {
        w.host.notebooks.kernels.add(1, &json!({ "id": "test.kernel", "notebookType": "interactive", "supportedLanguages": ["plaintext"] }));
        drop(w.execute_command("type", vec![json!({ "text": "first" })], window, cx));
        drop(w.execute_command("interactive.execute", Vec::new(), window, cx));
    });
    cx.run_until_parked();
    let (home, instance, version, editor_id) = workbench.update_in(cx, |w, window, cx| {
        drop(w.execute_command("type", vec![json!({ "text": "draft" })], window, cx));
        let editor = w.active_notebook_editor().unwrap();
        let model = w.host.notebooks.model(&editor.notebook).unwrap();
        assert!(model.scratchpad && model.modified && !model.dirty);
        (w.lifecycle.backups.home.clone().unwrap(), model.instance_id, model.snapshot_version_id, editor.id.clone())
    });
    workbench.update_in(cx, |w, window, cx| w.create_and_enter_workspace(Vec::new(), Some(target), window, cx));
    cx.run_until_parked();
    let (_, peer) = host_opened.recv_timeout(Duration::from_secs(10)).expect("the old workspace's host restarted");
    workbench.update_in(cx, |w, window, cx| {
        assert!(w.workspace().is_none());
        assert_eq!(w.lifecycle.backups.home.as_ref(), Some(&home));
        assert!(w.notifications.model.items.iter().any(|item| item.severity == crate::notifications::Severity::Error && item.message.raw.contains(id.as_str())));
        let editor = w.active_notebook_editor().unwrap();
        assert_eq!(editor.id, editor_id);
        assert!(editor.input_focused && w.host.notebooks.interactive_window_open);
        let model = w.host.notebooks.model(&editor.notebook).unwrap();
        assert_eq!((model.instance_id, model.snapshot_version_id), (instance, version));
        assert!(model.scratchpad && model.modified && !model.dirty);
        assert_eq!(w.cell_text(&model.cells[0].uri), "first");
        let input = w.editors.active().unwrap();
        assert!(w.host.has_document(input));
        assert_eq!(input.document().lines.join("\n"), "draft");
        assert_eq!(w.active_interactive().unwrap().history.current(), "draft");
        drop(w.execute_command("interactive.history.previous", Vec::new(), window, cx));
        assert_eq!(w.editors.active().unwrap().document().lines.join("\n"), "first");
    });
    drop(peer);
    let _ = std::fs::remove_dir_all(dir);
}

/// abstractExtensionService.ts `_onExtensionHostCrashed` -> `_doStopExtensionHosts`: a host whose session fails after
/// the handshake has gone as an exited one has, and takes the commands it registered (MainThreadCommands) with it.
#[gpui::test]
fn a_failed_hosts_commands_go_with_it(cx: &mut TestAppContext) {
    let (workbench, cx, host_opened, dir) = silent_host_window(cx, "failed");
    let (_, peer) = restart_silent_host(&workbench, cx, &host_opened);
    workbench.update_in(cx, |workbench, window, cx| {
        let register = exthost::session::ForwardedRequest { req: 1, proxy: "MainThreadCommands", method: "$registerCommand".into(), args: vec![json!("ext.cmd")] };
        drop(workbench.handle_host_request(register, window, cx));
    });
    cx.run_until_parked();
    let registered = |cx: &mut gpui::VisualTestContext| workbench.read_with(cx, |workbench, _| workbench.commands.get("ext.cmd").is_some());
    assert!(registered(cx));
    // The host process goes: its end of the connection closes and the session fails.
    drop(peer);
    let deadline = Instant::now() + Duration::from_secs(10);
    while registered(cx) {
        assert!(Instant::now() < deadline, "the failed host's command is still registered");
        std::thread::sleep(Duration::from_millis(10));
        cx.run_until_parked();
    }
    let _ = std::fs::remove_dir_all(dir);
}

/// localProcessExtensionHost.ts `start` listens for the process's exit only once it spawned it: a host that never
/// started fires no exit, so an extension development window stays open.
#[gpui::test]
fn a_host_that_never_started_leaves_an_extension_development_window_open(cx: &mut TestAppContext) {
    let (workbench, cx, host_opened, dir) = silent_host_window(cx, "unstarted");
    workbench.update(cx, |workbench, _| workbench.extension_development = true);
    // Nothing takes the host's end of the connection, so the start fails before any handshake.
    drop(host_opened);
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command("workbench.action.restartExtensionHost", Vec::new(), window, cx)));
    cx.run_until_parked();
    assert_eq!(workbench.read_with(cx, |workbench, _| workbench.extension_host_starts), 1, "the restart starts a host");
    // The session thread sends its failure line, then ends: once it has, the status loop has the line.
    let mut ended = workbench.update(cx, |workbench, _| workbench.lifecycle.session_ended.take()).expect("the host's session is watched");
    let deadline = Instant::now() + Duration::from_secs(10);
    let ended = loop {
        match ended.try_recv() {
            Ok(None) => {
                assert!(Instant::now() < deadline, "the failed start's session did not end");
                std::thread::sleep(Duration::from_millis(10));
            }
            result => break result,
        }
    };
    assert_eq!(ended, Ok(Some(())), "the session thread ended without sending its line");
    cx.run_until_parked();
    assert_eq!(cx.windows().len(), 1, "the failed start closed the window");
    let _ = std::fs::remove_dir_all(dir);
}

/// mainThreadLanguageFeatures.ts disposes only the host's providers: the editor worker's link and word-based providers
/// and the output's link provider stay registered when the host stops.
#[gpui::test]
fn a_host_stop_keeps_the_workbench_s_own_providers(cx: &mut TestAppContext) {
    let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
    let theme = load_theme(&[scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap()], "Dark Modern").unwrap();
    let dir = std::env::temp_dir().join(format!("rscode-restart-providers-{}", std::process::id()));
    let settings = std::sync::Arc::new(std::sync::Mutex::new(config::service::Settings::load(config::registry::Registry::with_extensions(&[]), dir.join("User"), None)));
    let (workbench, cx) = cx.add_window_view(|_, cx| Workbench::new(theme, app_root.clone(), None, Languages::new(&[]), settings, HostSync::new(std::sync::mpsc::channel().0), cx));
    workbench.update(cx, |workbench, cx| {
        workbench.language_features.register("$registerHoverProvider", vec![json!(1), json!("*")]);
        workbench.register_decoration_type("type1", &json!({}), cx);
        workbench.stop_extension_host(cx);
    });
    workbench.read_with(cx, |workbench, _| {
        assert!(workbench.language_features.registration(1).is_none(), "the host's provider goes");
        assert!(workbench.editors.decoration_types.is_empty(), "the host's decoration type goes (MainThreadTextEditors)");
        for handle in [crate::workbench::links::WORKER_LINK_PROVIDER, crate::workbench::links::OUTPUT_LINK_PROVIDER, crate::workbench::suggest_controller::WORD_BASED_PROVIDER] {
            assert!(workbench.language_features.registration(handle).is_some(), "provider {handle} outlives the extension host");
        }
    });
    let _ = std::fs::remove_dir_all(dir);
}

/// mainThreadCustomEditors.ts `dispose` (rscode#1988): a stopped host's custom editor providers go with it, so the
/// next host registers the same view type again instead of getting "Provider for ... already registered".
#[gpui::test]
fn a_restarted_host_registers_its_custom_editors_again(cx: &mut TestAppContext) {
    let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
    let theme = load_theme(&[scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap()], "Dark Modern").unwrap();
    let dir = std::env::temp_dir().join(format!("rscode-restart-custom-editors-{}", std::process::id()));
    let settings = std::sync::Arc::new(std::sync::Mutex::new(config::service::Settings::load(config::registry::Registry::with_extensions(&[]), dir.join("User"), None)));
    let (workbench, cx) = cx.add_window_view(|_, cx| Workbench::new(theme, app_root.clone(), None, Languages::new(&[]), settings, HostSync::new(std::sync::mpsc::channel().0), cx));
    let extension = json!({ "id": "port.test", "location": { "scheme": "file", "path": "/ext" } });
    let register = |method: &str, view_type: &str, workbench: &gpui::Entity<Workbench>, cx: &mut gpui::VisualTestContext| {
        let args = [extension.clone(), json!(view_type), json!({}), json!({}), json!(false)];
        match workbench.update_in(cx, |workbench, window, cx| workbench.handle_custom_editors_request(method, &args, window, cx)) {
            crate::commands::Outcome::Ready(result) => result,
            crate::commands::Outcome::Pending(_) => panic!("a registration answers at once"),
        }
    };
    for (method, view_type) in [("$registerCustomEditorProvider", "test.document"), ("$registerTextEditorProvider", "test.text")] {
        assert!(register(method, view_type, &workbench, cx).is_ok(), "the first host registers {view_type}");
    }
    workbench.update(cx, |workbench, cx| workbench.stop_extension_host(cx));
    for (method, view_type) in [("$registerCustomEditorProvider", "test.document"), ("$registerTextEditorProvider", "test.text")] {
        assert_eq!(register(method, view_type, &workbench, cx), Ok(serde_json::Value::Null), "the next host registers {view_type} again");
    }
    let _ = std::fs::remove_dir_all(dir);
}

/// abstractExtensionService.ts `_doStopExtensionHostsWithVeto`: a running debug session (debugService.ts `onWillStop`)
/// vetoes Restart Extension Host; Cancel keeps the host, Restart Anyway stops and starts it.
#[gpui::test]
fn a_debug_session_vetoes_the_restart_until_confirmed(cx: &mut TestAppContext) {
    let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
    let theme = load_theme(&[scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap()], "Dark Modern").unwrap();
    let dir = std::env::temp_dir().join(format!("rscode-restart-veto-{}", std::process::id()));
    let settings = std::sync::Arc::new(std::sync::Mutex::new(config::service::Settings::load(config::registry::Registry::with_extensions(&[]), dir.join("User"), None)));
    let (sender, receiver) = std::sync::mpsc::channel();
    let (workbench, cx) = cx.add_window_view(|_, cx| Workbench::new(theme, app_root.clone(), None, Languages::new(&[]), settings, HostSync::new(sender), cx));
    workbench.update(cx, |workbench, _| {
        workbench.settings.lock().unwrap().update_value("window.dialogStyle", Some(&json!("custom")), config::service::Target::User, None, &[]).unwrap();
        workbench.debug.sessions.push(crate::debug::session::Session::new("s".into(), 1, json!({ "name": "Launch", "type": "node", "request": "launch" }), json!({}), None, json!({})));
    });
    let restart = |cx: &mut gpui::VisualTestContext| {
        workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command("workbench.action.restartExtensionHost", Vec::new(), window, cx)));
        cx.run_until_parked();
    };
    let stopped = || receiver.try_iter().any(|message| message.method == "stopExtensionHost");
    let answer = |button: usize, expected: (&str, Option<&str>), cx: &mut gpui::VisualTestContext| {
        workbench.update(cx, |workbench, cx| {
            let dialog = &workbench.dialogs[0].dialog;
            assert_eq!((dialog.message.as_str(), dialog.detail.as_deref()), expected);
            workbench.close_custom_dialog(button, cx);
        });
        cx.run_until_parked();
    };
    restart(cx);
    answer(1, ("Please confirm restart of extensions.", Some("A debug session is still running that would terminate.")), cx);
    assert!(!stopped(), "a veto keeps the host");
    let _pack = crate::nls::test_pack::set(json!({
        "vs/workbench/services/extensions/common/abstractExtensionService": {"extensionStopVetoMessage": "Erweiterungen neu starten?"},
        "vs/workbench/contrib/debug/browser/debugService": {"active debug session": "Eine Debugsitzung läuft noch."}
    }));
    restart(cx);
    answer(0, ("Erweiterungen neu starten?", Some("Eine Debugsitzung läuft noch.")), cx);
    assert!(stopped());
}

/// The peer of the host the window starts next without being asked to, as `restart_silent_host` answers an asked one.
fn next_silent_host(cx: &mut gpui::VisualTestContext, host_opened: &Receiver<(serde_json::Value, exthost::SilentPeer)>) -> Option<exthost::SilentPeer> {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        cx.run_until_parked();
        if let Ok((_, peer)) = host_opened.recv_timeout(Duration::from_millis(10)) {
            return Some(peer);
        }
    }
    None
}

/// The key of the prompt the crash past the limit shows, the only notification of the window.
fn crash_prompt(workbench: &gpui::Entity<Workbench>, cx: &mut gpui::VisualTestContext) -> u64 {
    let deadline = Instant::now() + Duration::from_secs(10);
    let shown = loop {
        cx.run_until_parked();
        let shown: Vec<_> = workbench.read_with(cx, |workbench, _| workbench.notifications.model.items.iter().map(|item| (item.key, item.severity, item.message.raw.clone(), item.primary.iter().map(|action| action.label.clone()).collect::<Vec<_>>())).collect());
        if !shown.is_empty() {
            break shown;
        }
        assert!(Instant::now() < deadline, "the crash does not ask");
        std::thread::sleep(Duration::from_millis(10));
    };
    let [(key, severity, message, choices)] = &shown[..] else { panic!("one prompt, not {shown:?}") };
    assert_eq!((*severity, message.as_str()), (crate::notifications::Severity::Error, "Extension host terminated unexpectedly 3 times within the last 5 minutes."));
    assert_eq!(choices, &["Start Extension Bisect", "Restart Extension Host", "Learn More"]);
    *key
}

/// nativeExtensionService.ts `_onExtensionHostCrashed`: a host that crashed is started again, with a status message.
#[gpui::test]
fn a_crashed_host_is_started_again(cx: &mut TestAppContext) {
    let (workbench, cx, host_opened, dir) = silent_host_window(cx, "crashed");
    let (_, peer) = restart_silent_host(&workbench, cx, &host_opened);
    drop(peer);
    let peer = next_silent_host(cx, &host_opened).expect("the crashed host is started again");
    let status = |cx: &mut gpui::VisualTestContext| workbench.read_with(cx, |workbench, _| workbench.status_message.as_ref().map(|(message, _)| message.clone()));
    assert_eq!(status(cx).as_deref(), Some("The extension host terminated unexpectedly. Restarting..."));
    cx.executor().advance_clock(Duration::from_secs(5));
    cx.run_until_parked();
    assert_eq!(status(cx), None, "the message hides after 5 s");
    assert!(workbench.read_with(cx, |workbench, _| workbench.notifications.model.items.is_empty()), "the first crash does not ask");
    drop(peer);
    let _ = std::fs::remove_dir_all(dir);
}

/// nativeExtensionService.ts `_onExtensionHostCrashed` past the limit of `ExtensionHostCrashTracker`: the third crash
/// within 5 minutes leaves the window without a host and asks. Restart Extension Host starts one, whose crash asks again.
#[gpui::test]
fn the_third_crash_within_five_minutes_asks_before_a_restart(cx: &mut TestAppContext) {
    let (workbench, cx, host_opened, dir) = silent_host_window(cx, "crash-limit");
    let (_, peer) = restart_silent_host(&workbench, cx, &host_opened);
    drop(peer);
    for crash in 1..3 {
        drop(next_silent_host(cx, &host_opened).unwrap_or_else(|| panic!("crash {crash} starts the host again")));
    }
    let key = crash_prompt(&workbench, cx);
    assert_eq!(workbench.read_with(cx, |workbench, _| workbench.extension_host_starts), 3, "the third crash starts no host");
    workbench.update_in(cx, |workbench, window, cx| workbench.run_notification_action(key, 1, window, cx));
    drop(next_silent_host(cx, &host_opened).expect("Restart Extension Host starts a host"));
    let key = crash_prompt(&workbench, cx);
    workbench.update_in(cx, |workbench, window, cx| workbench.run_notification_action(key, 2, window, cx));
    cx.run_until_parked();
    assert_eq!(cx.opened_url().as_deref(), Some("https://aka.ms/vscode-extension-bisect"));
    assert_eq!(workbench.read_with(cx, |workbench, _| workbench.extension_host_starts), 4, "Learn More starts no host");
    let _ = std::fs::remove_dir_all(dir);
}

/// Disposing the old host manager on restart removes its exit listener. If its exit is already queued, the
/// replacement still has the full crash allowance of nativeExtensionService.ts `_onExtensionHostCrashed`.
#[gpui::test]
fn an_intentional_restart_preserves_the_replacement_hosts_crash_allowance(cx: &mut TestAppContext) {
    let (workbench, cx, host_opened, dir) = silent_host_window(cx, "restart-before-crashes");
    let (_, old_peer) = restart_silent_host(&workbench, cx, &host_opened);
    let stopped = workbench.read_with(cx, |workbench, _| workbench.extension_host_starts);
    let (_, mut current_peer) = restart_silent_host(&workbench, cx, &host_opened);
    drop(old_peer);
    workbench.update_in(cx, |workbench, window, cx| workbench.extension_host_exited(stopped, window, cx));
    cx.run_until_parked();
    assert_eq!(workbench.read_with(cx, |workbench, _| workbench.extension_host_starts), stopped + 1);

    for crash in 1..=2 {
        drop(current_peer);
        current_peer = next_silent_host(cx, &host_opened).unwrap_or_else(|| panic!("crash {crash} must restart automatically"));
        assert_eq!(workbench.read_with(cx, |workbench, _| workbench.extension_host_starts), stopped + 1 + crash);
    }
    drop(current_peer);
    crash_prompt(&workbench, cx);
    assert_eq!(workbench.read_with(cx, |workbench, _| workbench.extension_host_starts), stopped + 3);
    let _ = std::fs::remove_dir_all(dir);
}

/// abstractExtensionService.ts `ExtensionHostCrashTracker`: crashes older than 5 minutes do not count.
#[test]
fn only_three_crashes_within_five_minutes_stop_the_automatic_restart() {
    let mut tracker = super::CrashTracker::default();
    let start = Instant::now();
    let restarts = [0, 100, 299, 301, 600, 601].map(|seconds| tracker.register_crash(start + Duration::from_secs(seconds)));
    // At 301 the crash at 0 is gone, at 600 only the one at 301 is left, and at 601 that one is 5 minutes old and counts.
    assert_eq!(restarts, [true, true, false, false, true, false]);
}
