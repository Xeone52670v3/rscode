use std::path::Path;

use exthost::scan::scan_extension;
use gpui::{Decorations, TestAppContext, Tiling};

use crate::host_sync::HostSync;
use crate::languages::Languages;
use crate::theme::load_theme;
use crate::workbench::Workbench;

fn workbench<'a>(settings_json: &str, cx: &'a mut TestAppContext) -> (gpui::Entity<Workbench>, &'a mut gpui::VisualTestContext) {
    themed_workbench("Dark Modern", settings_json, cx)
}

fn themed_workbench<'a>(theme: &str, settings_json: &str, cx: &'a mut TestAppContext) -> (gpui::Entity<Workbench>, &'a mut gpui::VisualTestContext) {
    let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
    let themes = scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
    let theme = load_theme(&[themes], theme).unwrap();
    let user = std::env::temp_dir().join(format!("code-gpui-title-bar-style-{}-{:?}", std::process::id(), std::thread::current().id()));
    let _ = std::fs::remove_dir_all(&user);
    std::fs::create_dir_all(&user).unwrap();
    std::fs::write(user.join("settings.json"), settings_json).unwrap();
    let removed = user.clone();
    cx.on_quit(move || drop(std::fs::remove_dir_all(removed)));
    let settings = std::sync::Arc::new(std::sync::Mutex::new(config::service::Settings::load(config::registry::Registry::with_extensions(&[]), user, None)));
    cx.add_window_view(|_, cx| {
        Workbench::new(theme, app_root.clone(), None, Languages::new(&[]), settings, HostSync::new(std::sync::mpsc::channel().0), cx)
    })
}

/// The platform decorates the window with `decorations`, and the window draws again (main.rs's observer does that
/// in the app; auxiliary_windows/tests.rs checks the editor window's).
fn decorate(decorations: Decorations, cx: &mut gpui::VisualTestContext) {
    let window = cx.update(|window, _| window.window_handle());
    cx.simulate_window_decorations_change(window, decorations);
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
}

/// electron-browser titlebarPart.ts: Close is `closeWindow`, which asks the lifecycle first.
#[gpui::test]
fn the_close_control_runs_close_window(cx: &mut TestAppContext) {
    let (workbench, cx) = workbench("{}", cx);
    let runs = std::rc::Rc::new(std::cell::Cell::new(0));
    let counted = runs.clone();
    workbench.update(cx, |workbench, _| {
        workbench.commands.register("workbench.action.closeWindow", move |_, _, _, _| {
            counted.set(counted.get() + 1);
            crate::commands::Outcome::done()
        })
    });
    decorate(Decorations::Client { tiling: Tiling::default() }, cx);
    let control = cx.debug_bounds("window-close").expect("the control is drawn");
    cx.simulate_click(control.center(), gpui::Modifiers::default());
    assert_eq!(runs.get(), 1);
}

/// processExplorer.contribution.ts opens a separate window and saves its bounds when it closes.
#[gpui::test]
fn process_explorer_draws_client_controls_and_closes_only_its_own_window(cx: &mut TestAppContext) {
    use gpui::TestWindowRequest::{Minimize, Zoom};

    let (workbench, cx) = workbench("{}", cx);
    let main = cx.update(|window, _| window.window_handle());
    workbench.update_in(cx, |workbench, window, cx| {
        workbench.execute_command("workbench.action.openProcessExplorer", vec![], window, cx);
    });
    cx.run_until_parked();
    let handle = cx.windows().into_iter().find(|handle| *handle != main).expect("Process Explorer opens");
    let mut explorer = gpui::VisualTestContext::from_window(handle, cx);
    decorate(Decorations::Server, &mut explorer);
    assert!(explorer.debug_bounds("titlebar").is_none());
    assert!(explorer.debug_bounds("window-close").is_none());
    assert!(explorer.debug_bounds("window-resize-right").is_none());
    cx.simulate_window_decorations_change(handle, Decorations::Client { tiling: Tiling::default() });
    cx.run_until_parked();
    assert!(explorer.debug_bounds("titlebar").is_some());
    assert!(explorer.debug_bounds("window-resize-right").is_some());
    explorer.simulate_accessibility_activation();
    let click = |explorer: &mut gpui::VisualTestContext, button: &'static str, label: &str| {
        explorer.update(|window, cx| drop(window.draw(cx)));
        let tree: serde_json::Value = serde_json::from_str(&explorer.update(|window, _| window.debug_a11y_tree_json()).unwrap()).unwrap();
        let nodes = tree["nodes"].as_object().unwrap();
        let node = nodes.values().find(|node| node["aria"]["role"] == "Button" && node["aria"]["label"] == label).unwrap_or_else(|| panic!("missing button: {label}"));
        // GPUI includes the element ID in the accessibility tree only in debug builds.
        if cfg!(debug_assertions) {
            assert_eq!(node["element_id"], format!("{:?}", gpui::ElementId::from(button)), "{label}");
        }
        let control = explorer.debug_bounds(button).expect(button);
        explorer.simulate_click(control.center(), gpui::Modifiers::default());
    };
    click(&mut explorer, "window-minimize", "Minimize");
    click(&mut explorer, "window-maximize", "Maximize");
    click(&mut explorer, "window-maximize", "Restore");
    assert_eq!(explorer.window_requests(), [Minimize, Zoom, Zoom]);
    explorer.simulate_resize(gpui::size(gpui::px(920.), gpui::px(610.)));
    let bounds = explorer.update(|window, _| window.window_bounds().get_bounds().map(|px| f32::from(px).round() as i64));
    click(&mut explorer, "window-close", "Close Window");
    cx.run_until_parked();
    assert_eq!(cx.windows(), vec![main]);
    let saved: serde_json::Value = workbench.read_with(cx, |workbench, _| {
        let storage = workbench.profile_storage.lock().unwrap();
        serde_json::from_str(storage.get("workbench.processExplorerWindowState").unwrap()).unwrap()
    });
    assert_eq!(saved["bounds"], serde_json::json!({ "x": bounds.origin.x, "y": bounds.origin.y, "width": bounds.size.width, "height": bounds.size.height }));
}

/// relauncher.ts: `window.titleBarStyle` applies after a restart, so a window keeps the style it opened with when the
/// restart is declined; with it, `window.controlsStyle` `hidden` (custom title bar only) keeps hiding the controls.
#[gpui::test]
fn a_title_bar_style_change_without_a_restart_keeps_the_window_controls(cx: &mut TestAppContext) {
    let (workbench, cx) = workbench(r#"{ "window.controlsStyle": "hidden", "window.dialogStyle": "custom" }"#, cx);
    decorate(Decorations::Client { tiling: Tiling::default() }, cx);
    assert!(cx.debug_bounds("window-close").is_none());
    let render = |cx: &mut gpui::VisualTestContext| {
        cx.update(|window, _| {
            window.activate_window();
            window.refresh();
        });
        cx.run_until_parked();
    };
    render(cx);
    workbench.update(cx, |workbench, _| workbench.update_setting("window.titleBarStyle", serde_json::json!("native")));
    render(cx);
    assert_eq!(workbench.read_with(cx, |workbench, _| workbench.dialogs.len()), 1, "the change asks to restart");
    workbench.update(cx, |workbench, cx| workbench.close_custom_dialog(1, cx));
    render(cx);
    assert!(workbench.read_with(cx, |workbench, _| workbench.dialogs.is_empty()), "the restart is declined");
    assert!(cx.debug_bounds("window-close").is_none(), "the window keeps its custom title bar's hidden controls");
}

/// relauncher.contribution.ts asks to restart for `window.controlsStyle` off macOS: declined, the controls stay as
/// the app started with them.
#[gpui::test]
fn a_controls_style_change_applies_after_the_restart(cx: &mut TestAppContext) {
    let (workbench, cx) = workbench(r#"{ "window.controlsStyle": "hidden", "window.dialogStyle": "custom" }"#, cx);
    decorate(Decorations::Client { tiling: Tiling::default() }, cx);
    let render = |cx: &mut gpui::VisualTestContext| {
        cx.update(|window, _| {
            window.activate_window();
            window.refresh();
        });
        cx.run_until_parked();
    };
    render(cx);
    workbench.update(cx, |workbench, _| workbench.update_setting("window.controlsStyle", serde_json::json!("custom")));
    render(cx);
    assert_eq!(workbench.read_with(cx, |workbench, _| workbench.dialogs.len()), 1, "the change asks to restart");
    assert!(cx.debug_bounds("window-close").is_none(), "the controls stay hidden until the restart");
}
