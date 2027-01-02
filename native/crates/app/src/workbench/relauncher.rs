//! workbench/contrib/relauncher: `SettingsChangeRelauncher` asks to restart when a setting that applies only at
//! startup changes, and `hostService.restart` relaunches the app with its arguments.

use gpui::{AppContext, Context, PromptLevel, Window};
use serde_json::Value;

use super::Workbench;
use super::explorer_actions::confirm;

/// The settings `SettingsChangeRelauncher.update` observes on macOS; the chat and agent host ones are left out with
/// AI (port/notes.md). `window.titleBarStyle` counts only for `native` and `custom`.
const RELAUNCH_SETTINGS: [&str; 9] = [
    "window.titleBarStyle",
    "window.nativeTabs",
    "window.nativeFullScreen",
    "window.clickThroughInactive",
    "security.workspace.trust.enabled",
    "security.restrictUNCAccess",
    "accessibility.verbosity.debug",
    "workbench.enableExperiments",
    "telemetry.feedback.enabled",
];
/// Observed while the product's quality is not `stable`.
const PPE_SETTING: &str = "_extensionsGallery.enablePPE";

/// `ChangeObserver` per setting: the last value seen, `None` before the first.
#[derive(Default)]
pub struct Relauncher {
    seen: Vec<Option<Value>>,
}

impl Relauncher {
    /// `ChangeObserver.handleChange` over every observed value: true when one changed after the first look.
    pub fn handle_change(&mut self, values: Vec<Value>) -> bool {
        if self.seen.is_empty() {
            self.seen = vec![None; values.len()];
        }
        let mut changed = false;
        for (seen, value) in self.seen.iter_mut().zip(values) {
            changed |= seen.as_ref().is_some_and(|seen| *seen != value);
            *seen = Some(value);
        }
        changed
    }
}

impl Workbench {
    /// `update(false)` after a change of the defaults (`ConfigurationTarget.DEFAULT`): the observers take the new
    /// values without asking.
    pub(super) fn observe_relaunch_settings(&mut self) {
        let values = observed_values(|key| self.setting(key));
        self.relauncher.handle_change(values);
    }

    /// Runs on every render, so every settings write path reaches it, as `onDidChangeConfiguration` does upstream.
    pub(super) fn check_relaunch_settings(&mut self, window: &Window, cx: &mut Context<Self>) {
        let values = observed_values(|key| self.setting(key));
        if !self.relauncher.handle_change(values) || !window.is_window_active() {
            return;
        }
        let name = crate::product::name_long();
        let message = crate::nls::localize_key(Some("vs/workbench/contrib/relauncher/browser/relauncher.contribution#relaunchSettingMessage"), "A setting has changed that requires a restart to take effect.").into_owned();
        let detail = crate::nls::localize_args("vs/workbench/contrib/relauncher/browser/relauncher.contribution#relaunchSettingDetail", "Press the restart button to restart {0} and enable the setting.", &[name]);
        cx.spawn_in(window, async move |workbench, cx| {
            if confirm(&workbench, cx, PromptLevel::Info, message, Some(detail), &crate::nls::localize_key(Some("vs/workbench/contrib/relauncher/browser/relauncher.contribution#restart"), "&&Restart")).await {
                let _ = cx.update(|_, cx| relaunch(cx));
            }
        })
        .detach();
    }
}

/// The values `check_relaunch_settings` compares, in RELAUNCH_SETTINGS order, then `window.controlsStyle` off macOS
/// (relauncher.contribution.ts `!isMacintosh`), then the PPE gallery setting.
fn observed_values(setting: impl Fn(&str) -> Value) -> Vec<Value> {
    let mut values: Vec<Value> = RELAUNCH_SETTINGS
        .iter()
        .map(|key| match (*key, setting(key)) {
            ("window.titleBarStyle", style) if style != "native" && style != "custom" => Value::Null,
            (_, value) => value,
        })
        .collect();
    if !cfg!(target_os = "macos") {
        values.push(setting("window.controlsStyle"));
    }
    if !crate::product::is_stable() {
        values.push(setting(PPE_SETTING));
    }
    values
}

/// `INativeHostService.relaunch`: the same executable and arguments start again, then this process quits.
pub fn relaunch(cx: &mut gpui::App) {
    let mut args = std::env::args_os();
    let argv0 = args.next();
    let executable = std::env::current_exe().ok().or_else(|| argv0.map(std::path::PathBuf::from)).expect("the executable");
    let args: Vec<_> = args.collect();
    cx.spawn(async move |cx| {
        let outcome = cx
            .background_spawn(async move { relaunch_with(crate::launch::SHUTDOWN_TIMEOUT, || std::process::Command::new(executable).args(args).spawn().map(|_| ())) })
            .await;
        match outcome {
            Ok(None) => {
                let _ = cx.update(|cx| cx.quit());
            }
            Ok(Some(launches)) => {
                let _ = cx.update(|cx| crate::launch::handle_launches(launches, cx));
            }
            Err(error) => eprintln!("relaunching: {error:#}"),
        }
    })
    .detach();
}

/// Return a new receiver on spawn failure so the current process can continue serving launches.
fn relaunch_with(
    timeout: std::time::Duration,
    spawn: impl FnOnce() -> std::io::Result<()>,
) -> anyhow::Result<Option<futures::channel::mpsc::UnboundedReceiver<crate::launch::Launch>>> {
    use anyhow::Context as _;

    let socket = crate::launch::shutdown_with_timeout(timeout).context("could not release the launch listener")?.context("no active launch listener")?;
    if let Err(error) = spawn() {
        eprintln!("relaunching: {error}");
        return crate::launch::listen(&socket).map(Some).context("could not restore the launch listener");
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::Relauncher;
    use serde_json::json;

    #[test]
    fn only_a_change_after_the_first_look_asks() {
        let mut relauncher = Relauncher::default();
        assert!(!relauncher.handle_change(vec![json!(false), json!("custom")]));
        assert!(!relauncher.handle_change(vec![json!(false), json!("custom")]));
        assert!(relauncher.handle_change(vec![json!(true), json!("custom")]));
        assert!(!relauncher.handle_change(vec![json!(true), json!("custom")]));
    }

    #[test]
    fn window_controls_style_is_observed_off_macos() {
        let values = super::observed_values(|key| json!(key == "window.controlsStyle"));
        assert_eq!(values.contains(&json!(true)), !cfg!(target_os = "macos"));
    }

    #[test]
    fn a_stable_build_does_not_observe_the_ppe_gallery() {
        for (quality, observed) in [(Some("stable"), false), (Some("insider"), true), (None, true)] {
            let _quality = crate::product::test_quality::set(quality);
            let values = super::observed_values(|key| json!(key == super::PPE_SETTING));
            assert_eq!(values.contains(&json!(true)), observed, "{quality:?}");
        }
    }

    #[test]
    fn failed_relaunch_restores_launch_forwarding() {
        use crate::launch::{self, Launch, tests::TestListener};
        let fixture = TestListener::new();
        let _original = launch::listen(&fixture.socket).unwrap();
        let mut attempted = false;
        let mut restored = super::relaunch_with(launch::SHUTDOWN_TIMEOUT, || {
            attempted = true;
            launch::tests::assert_released(&fixture.socket);
            Err(std::io::ErrorKind::NotFound.into())
        })
        .unwrap()
        .expect("resume accepting launches after the failed spawn");
        assert!(attempted);
        let args = vec!["rscode".to_owned(), "after-relaunch".to_owned()];
        assert!(launch::send_to_running_instance(&fixture.socket, &args, &fixture.dir).unwrap());
        let Ok(Launch::Open { args: sent, cwd, .. }) = restored.try_recv() else { panic!("expected the new listener to forward the launch") };
        assert_eq!(sent, args);
        assert_eq!(cwd, fixture.dir);
    }

    #[test]
    fn a_relaunch_timeout_resumes_forwarding_to_the_original_ui_without_spawning() {
        use crate::launch::{self, Launch, tests::TestListener};

        let fixture = TestListener::new();
        let mut original = launch::listen(&fixture.socket).unwrap();
        let stalled = launch::tests::stalled_diagnostics_writer(&fixture.socket, &mut original);
        let result = super::relaunch_with(std::time::Duration::from_millis(100), || panic!("a failed release must not spawn another instance"));
        let Err(error) = result else { panic!("release should time out on the blocked writer") };
        assert_eq!(error.downcast_ref::<std::io::Error>().unwrap().kind(), std::io::ErrorKind::TimedOut);
        assert!(matches!(launch::listen(&fixture.socket), Err(error) if error.kind() == std::io::ErrorKind::AddrInUse));
        drop(stalled);
        let args = vec!["rscode".to_owned(), "after-timeout.txt".to_owned()];
        assert!(launch::send_to_running_instance(&fixture.socket, &args, &fixture.dir).unwrap());
        let Ok(Launch::Open { args: sent, cwd, .. }) = original.try_recv() else { panic!("the original UI must still receive launches") };
        assert_eq!((sent, cwd), (args, fixture.dir.clone()));
    }

    #[test]
    fn relaunch_without_an_active_listener_does_not_spawn() {
        let _fixture = crate::launch::tests::TestListener::new();
        let result = super::relaunch_with(crate::launch::SHUTDOWN_TIMEOUT, || panic!("must release the old listener before spawning"));
        assert!(result.is_err());
    }
}
