//! Installing and uninstalling extensions from the workbench (extensions.contribution.ts): the commands, the
//! notification after a VSIX install, and the contributions the workbench reads again once the host runs the change.

use crate::nls::localize_key;
use std::path::{Path, PathBuf};
use std::time::Duration;

use config::configuration::Overrides;
use files::watcher::{Change, Watcher};
use futures::StreamExt;
use futures::channel::mpsc;
use exthost::extension_management::Job;
use anyhow::Context as _;
use exthost::stores::{ExtensionInfo, GalleryExtension, GalleryVersion, Operation, Store, Stores};
use exthost::scan::ScannedExtension;
use futures::channel::oneshot;
use gpui::{Context, PromptLevel, Task, Window};
use serde_json::Value;

use super::Workbench;
use super::host_requests::uri_parts;
use crate::commands::Outcome;
use crate::file_dialog::FileDialog;
use exthost::main_thread::serialized_error;
use crate::notifications::{Notification, Progress, Severity};
use crate::quick_input::{Entry, Item, Kind, QuickInput};

/// `SELECT_INSTALL_VSIX_EXTENSION_COMMAND_ID`.
const SELECT_INSTALL_VSIX: &str = "workbench.extensions.action.installVSIX";
/// `INSTALL_EXTENSION_FROM_VSIX_COMMAND_ID`.
const INSTALL_FROM_VSIX: &str = "workbench.extensions.command.installFromVSIX";

/// A row and the settings it was drawn with. A missing store must fail closed instead of becoming an id lookup.
pub(super) type ExtensionActionSource = std::rc::Rc<(String, Option<Store>)>;

/// extensionManagementService.ts `downloadExtension` reads the global setting unless Install Anyway was
/// explicitly approved. That exception belongs only to the requested package, after its dependencies.
#[derive(Clone, Copy)]
struct SignaturePolicy {
    enabled: bool,
    install_anyway: bool,
}

impl SignaturePolicy {
    fn verify(self, last: bool) -> bool {
        self.enabled && !(last && self.install_anyway)
    }
}

impl Workbench {
    pub(super) fn register_extension_management_commands(&mut self) {
        self.commands.register(SELECT_INSTALL_VSIX, |workbench, _, window, cx| {
            let filters = vec![("VSIX Extensions".to_owned(), vec!["vsix".to_owned()])];
            let dialog = FileDialog { title: Some(localize_key(Some("vs/workbench/contrib/extensions/browser/extensions.contribution#installFromVSIX"), "Install from VSIX").into()), button_label: Some(localize_key(Some("vs/workbench/contrib/extensions/browser/extensions.contribution#installButton"), "&&Install").into_owned()), filters, files: true, multiple: true, ..FileDialog::default() };
            let picked = workbench.show_open_dialog(dialog, cx);
            let (sender, receiver) = oneshot::channel();
            cx.spawn_in(window, async move |workbench, cx| {
                let paths = picked.await.unwrap_or_default();
                if paths.is_empty() {
                    return drop(sender.send(Ok(Value::Null)));
                }
                let uris = paths.iter().map(|path| exthost::scan::file_uri(path)).collect();
                let outcome = workbench.update_in(cx, |workbench, window, cx| workbench.execute_command(INSTALL_FROM_VSIX, vec![Value::Array(uris)], window, cx));
                let result = match outcome {
                    Ok(Outcome::Ready(result)) => result,
                    Ok(Outcome::Pending(pending)) => pending.await.unwrap_or(Ok(Value::Null)),
                    Err(_) => Ok(Value::Null),
                };
                let _ = sender.send(result);
            })
            .detach();
            Outcome::Pending(receiver)
        });
        self.commands.register(INSTALL_FROM_VSIX, |workbench, args, _, cx| {
            let resources = match args.into_iter().next() {
                Some(Value::Array(resources)) => resources,
                Some(resource) => vec![resource],
                None => Vec::new(),
            };
            let mut vsixs = Vec::new();
            for resource in &resources {
                match uri_parts(resource) {
                    Ok((_, path)) => vsixs.push(path),
                    Err(error) => return Outcome::Ready(Err(error)),
                }
            }
            workbench.install_vsixs(vsixs, true, cx)
        });
        self.commands.register_with_constraints("workbench.extensions.installExtension", &[|value| value.is_string() || crate::commands::is_uri(value)], |workbench, args, window, cx| match args.first() {
            Some(Value::String(arg)) => {
                let (id, version) = id_and_version(arg);
                let options = args.get(1).cloned().unwrap_or_default();
                // extensionsWorkbenchService.ts: `preferPreReleases` (not a stable build) when the options do not say.
                let pre_release = options["installPreReleaseVersion"].as_bool().unwrap_or(!crate::product::is_stable());
                match options.get("justification") {
                    Some(justification) => workbench.install_with_justification(id, version, pre_release, justification.clone(), window, cx),
                    None => workbench.install_from_gallery(id, version, pre_release, None, cx),
                }
            }
            Some(uri) => match uri_parts(uri) {
                Ok((_, path)) => workbench.install_vsixs(vec![path], false, cx),
                Err(error) => Outcome::Ready(Err(error)),
            },
            None => Outcome::error(localize_key(Some("vs/workbench/contrib/extensions/browser/extensionsActions#id required"), "Extension id required.")),
        });
        self.commands.register("workbench.extensions.uninstallExtension", |workbench, args, _, cx| {
            let Some(id) = args.first().and_then(Value::as_str).filter(|id| !id.is_empty()) else { return Outcome::error(localize_key(Some("vs/workbench/contrib/extensions/browser/extensionsActions#id required"), "Extension id required.")) };
            if let Some(extension) = workbench.extensions.iter().find(|extension| extension.id.eq_ignore_ascii_case(id))
                && extension.description["isBuiltin"] == true
            {
                return Outcome::error(crate::nls::localize_args("vs/workbench/contrib/extensions/browser/extensionsActions#builtin", "Extension '{0}' is a Built-in extension and cannot be uninstalled", &[id]));
            }
            let id = id.to_owned();
            workbench.reset_extension_enablement(&id);
            workbench.run_extension_jobs(vec![Job::Uninstall(id.clone())], None, cx, move |error| {
                error.replace(&format!("Extension '{id}' is not installed."), &crate::nls::localize_args("vs/workbench/contrib/extensions/browser/extensionsActions#notInstalled", "Extension '{0}' is not installed. Make sure you use the full extension ID, including the publisher, e.g.: ms-dotnettools.csharp.", &[&id]))
            })
        });
    }

    /// `extensionsWorkbenchService.install(vsix)` for each file; `notify` shows the result as INSTALL_FROM_VSIX does.
    /// `installExtensions`: the gallery dependencies and pack members of each VSIX install first, off the UI thread; a
    /// VSIX whose lookup fails installs without them.
    fn install_vsixs(&mut self, vsixs: Vec<PathBuf>, notify: bool, cx: &mut Context<Self>) -> Outcome {
        let done = match (notify, vsixs.len()) {
            (false, _) => None,
            (true, 1) => Some(localize_key(Some("vs/workbench/contrib/extensions/browser/extensions.contribution#InstallVSIXAction.successNoReload"), "Completed installing extension.")),
            (true, _) => Some(localize_key(Some("vs/workbench/contrib/extensions/browser/extensions.contribution#InstallVSIXs.successNoReload"), "Completed installing extensions.")),
        };
        let downloads = self.extension_downloads();
        let signatures = self.signature_policy(false);
        let stores = self.stores.clone();
        let installed = self.installed_for_dependencies();
        let lookup = cx.background_executor().spawn(async move {
            let mut packages = Vec::new();
            let mut queued: Vec<String> = Vec::new();
            for vsix in &vsixs {
                // A VSIX without a readable manifest fails in its own install job, with its error.
                let Ok(manifest) = exthost::extension_management::vsix_manifest(vsix) else { continue };
                let id = exthost::extension_management::gallery_extension_id(&manifest);
                let dependencies = crate::cli_process::string_list(&manifest["extensionDependencies"]);
                let pack = crate::cli_process::string_list(&manifest["extensionPack"]);
                let others = match stores.dependencies_and_packs(None, &id, &dependencies, &pack, &installed, false) {
                    Ok(others) => others,
                    Err(error) => {
                        eprintln!("[extensions] Cannot install dependencies and packed extensions of extension: {id} {error:#}");
                        continue;
                    }
                };
                for other in others {
                    if queued.contains(&other.id.to_lowercase()) {
                        continue;
                    }
                    queued.push(other.id.to_lowercase());
                    packages.push(other);
                }
            }
            (packages, stores, vsixs)
        });
        let (sender, receiver) = oneshot::channel();
        cx.spawn(async move |workbench, cx| {
            let (dependencies, stores, vsixs) = lookup.await;
            let download = async {
                if dependencies.is_empty() {
                    return anyhow::Ok((Vec::new(), stores));
                }
                // A gallery reply may arrive after the profile or its verification policy changed.
                workbench.update(cx, |workbench, _| workbench.check_install_sources(&dependencies, &stores, signatures))??;
                cx.background_executor().spawn(async move {
                    let packages = dependencies.into_iter().map(|other| (other, Operation::Install)).collect();
                    anyhow::Ok((download_all(&stores, packages, &downloads, signatures)?, stores))
                }).await
            };
            let installed = match download.await {
                Ok((mut jobs, stores)) => workbench.update(cx, |workbench, cx| {
                    if let Err(error) = workbench.check_gallery_jobs(&jobs, &stores, signatures) {
                        return workbench.refuse_gallery_install(error, cx);
                    }
                    jobs.extend(vsixs.into_iter().map(Job::InstallVsix));
                    workbench.run_extension_jobs(jobs, done, cx, |error| error)
                }),
                Err(error) => workbench.update(cx, |workbench, cx| workbench.refuse_gallery_install(error, cx)),
            };
            let result = match installed {
                Ok(Outcome::Ready(result)) => result,
                Ok(Outcome::Pending(pending)) => pending.await.unwrap_or(Ok(Value::Null)),
                Err(_) => Ok(Value::Null),
            };
            let _ = sender.send(result);
        })
        .detach();
        Outcome::Pending(receiver)
    }

    /// The stores of `extensions.stores`; an entry they leave out is a warning in settings.json.
    pub(super) fn configured_stores(&self) -> Stores {
        Stores::from_configuration(&self.settings.lock().unwrap().configuration, &crate::VERSION).0
    }

    /// `extensions.stores` changed: the stores follow, an update found in a store that is gone or disabled is dropped,
    /// and a store whose signature check was turned off in settings.json says so, as no dialog asked first.
    pub(super) fn stores_changed(&mut self, cx: &mut Context<Self>) {
        let configured = self.configured_stores();
        let previous = std::mem::replace(&mut self.stores, configured);
        let unverified: Vec<String> = self.stores.enabled().filter(|store| store.signing().is_none() && previous.get(&store.id).is_some_and(|before| before.signing().is_some())).map(|store| store.name.clone()).collect();
        for name in unverified {
            self.notify(Notification::new(Severity::Warning, crate::nls::localize_args("rscode/workbench/extensions#signaturesOff", "The store '{0}' no longer checks signatures: its extensions install without a signature check.", &[&name])));
        }
        self.register_store_searches(&previous);
        let stores = &self.stores;
        // A store id can survive a change of endpoint or signing policy. An old editor must never supply a UUID
        // or an unsigned package's details to a command on the replacement store.
        let current = |gallery: &GalleryExtension| {
            previous.get(&gallery.store).zip(stores.get(&gallery.store)).is_some_and(|(old, active)| active.enabled && active.same_source(old))
        };
        self.extensions_viewlet.gallery.retain(|_, gallery| current(gallery));
        // The markdown, webview and actions belong to one page. Close every tab showing a retired page,
        // leaving local editors and pages whose store only changed its display name alone.
        let retired: Vec<_> = self.extension_editors.iter()
            .filter(|editor| editor.gallery.as_ref().is_some_and(|gallery| !current(gallery)))
            .map(|editor| editor.path.clone())
            .collect();
        if !retired.is_empty() {
            for group in self.editors.group_ids_mru() {
                let tabs: Vec<_> = self.editors.group_tabs(group).0.iter().enumerate().rev().filter_map(|(index, tab)| {
                    let document = tab.document();
                    (document.scheme == super::extension_editor::EXTENSION_EDITOR_SCHEME && retired.contains(&document.path)).then_some(index)
                }).collect();
                if !tabs.is_empty() {
                    // Closing a tab sets a window-wide flag. Handle this group's last tab here, before
                    // editors_changed can apply the flag to the restored or newly activated group.
                    let pending = self.editors.id != group && self.editors.closed_last_editor;
                    self.with_group(group, |workbench| {
                        for index in tabs {
                            workbench.editors.close(index);
                        }
                    });
                    if std::mem::replace(&mut self.editors.closed_last_editor, pending) {
                        self.close_group_if_empty(group, cx);
                    }
                }
            }
            self.editors_changed(cx);
        }
        self.reload_extensions_panes(cx);
        self.refresh_extensions_views(cx);
    }

    /// Where gallery downloads go (`<user data>/CachedExtensionVSIXs`).
    fn extension_downloads(&self) -> PathBuf {
        let settings = self.settings.lock().unwrap();
        settings.user_home().parent().expect("the user home is <user data>/User").join("CachedExtensionVSIXs")
    }

    fn signature_policy(&self, install_anyway: bool) -> SignaturePolicy {
        let enabled = self.settings.lock().unwrap().get_value(Some("extensions.verifySignature"), &Overrides::default()) != Some(Value::Bool(false));
        SignaturePolicy { enabled, install_anyway }
    }

    /// A setting change cannot authorize a download or a submitted job under an obsolete policy. Only VS Code
    /// galleries with signature checks enabled use this setting. An explicit exception does not cover a pack.
    fn check_install_policy(&self, id: &str, source: &Store, signatures: SignaturePolicy, single_package: bool) -> anyhow::Result<()> {
        self.check_install_source(id, source)?;
        if source.kind == exthost::stores::StoreKind::VsCode && source.signing().is_some()
            && signatures.verify(single_package) != self.signature_policy(signatures.install_anyway).verify(single_package)
        {
            anyhow::bail!(exthost::stores::vscode::InstallError::SourceChanged(id.into()));
        }
        Ok(())
    }

    /// Prefer the current profile to the running copy, which may be waiting for a restart.
    pub(super) fn installed_for_gallery(&self, id: &str) -> Option<&ScannedExtension> {
        self.extensions_viewlet.installed.iter().chain(&self.extensions).find(|extension| extension.id.eq_ignore_ascii_case(id))
    }

    /// `installExtensions` reads the whole profile, including disabled copies. Keep running-only entries
    /// until restart, with the profile taking precedence for the manifest of an existing pack.
    fn installed_for_dependencies(&self) -> Vec<ScannedExtension> {
        let mut known = std::collections::HashSet::with_capacity(self.extensions_viewlet.installed.len());
        self.extensions_viewlet.installed.iter().chain(&self.extensions)
            .filter(|extension| known.insert(extension.id.to_ascii_lowercase())).cloned().collect()
    }

    pub(super) fn check_install_source(&self, id: &str, source: &Store) -> anyhow::Result<()> {
        self.stores.check_install_source(id, self.installed_for_gallery(id), source)
    }

    pub(super) fn take_extension_menu_args(&mut self, command: &str, args: &[Value]) -> Option<crate::commands::BuiltinArgs> {
        let source = self.extensions_viewlet.menu_store.take();
        self.extension_action_args(command, args, source)
    }

    /// Only the built-in receives a private store argument. Preserve the row and, for an install or update,
    /// the installed copy's priority across `CommandService.executeCommand` activation.
    pub(super) fn extension_action_args(&self, command: &str, args: &[Value], source: Option<ExtensionActionSource>) -> Option<crate::commands::BuiltinArgs> {
        let source = source?;
        let id = &source.0;
        if !args.first()?.as_str()?.eq_ignore_ascii_case(id) {
            return None;
        }
        let download = match command {
            "extensions.install" | "extensions.installPreRelease" | "extensions.update"
            | "workbench.extensions.action.install.anotherVersion" | "workbench.extensions.action.installUnsigned"
            | "workbench.extensions.action.switchToPreRlease" | "workbench.extensions.action.switchToRelease" => false,
            "workbench.extensions.action.download" | "workbench.extensions.action.downloadPreRelease" | "workbench.extensions.action.downloadSpecificVersion" => true,
            _ => return None,
        };
        let installed = if download || command == "workbench.extensions.action.installUnsigned" {
            Ok(None)
        } else {
            self.stores.install_store(id, self.installed_for_gallery(id), None)
                .map(|store| store.and_then(|id| self.stores.get(&id).cloned()))
                .map_err(|error| install_error(&error))
        };
        Some(Box::new(move |workbench| {
            let (id, row) = source.as_ref();
            let row = row.as_ref().ok_or_else(|| install_error(&exthost::stores::vscode::InstallError::SourceChanged(id.clone()).into()))?;
            workbench.stores.check_install_source(id, None, row).map_err(|error| install_error(&error))?;
            let installed = installed?;
            let target = installed.as_ref().unwrap_or(row);
            if !download {
                workbench.check_install_source(id, target).map_err(|error| install_error(&error))?;
            }
            Ok(vec![Value::String(id.clone()), Value::Bool(false), Value::String(target.id.clone())])
        }))
    }

    /// Validate every source of a shared publisher prompt in one update, before trusting any of its publishers.
    fn check_install_sources(&self, extensions: &[GalleryExtension], stores: &Stores, signatures: SignaturePolicy) -> anyhow::Result<()> {
        for extension in extensions {
            let source = stores.get(&extension.store).context("Missing gallery source")?;
            let single = extensions.len() == 1 && extension.dependencies.is_empty() && extension.extension_pack.is_empty();
            self.check_install_policy(&extension.id, source, signatures, single)?;
        }
        Ok(())
    }

    /// The host receives the entire batch together. A dependency's recorded store can change independently
    /// of the requested extension while the downloads are running, even for an install from a local VSIX.
    fn check_gallery_jobs(&self, jobs: &[Job], stores: &Stores, signatures: SignaturePolicy) -> anyhow::Result<()> {
        for (index, job) in jobs.iter().enumerate() {
            let Job::InstallGallery(_, extension) = job else { continue };
            let source = stores.get(&extension.store).context("Missing gallery source")?;
            self.check_install_policy(&extension.id, source, signatures, index + 1 == jobs.len())?;
            if extension.store_kind == exthost::stores::StoreKind::Static
                && (source.kind != extension.store_kind || source.publisher_authority() != extension.publisher_authority)
            {
                anyhow::bail!(crate::nls::localize_args("rscode/workbench/extensions#registryChanged", "The registry changed while installing. Select the extension again.", &[]));
            }
        }
        Ok(())
    }

    fn refuse_gallery_install(&mut self, error: anyhow::Error, cx: &mut Context<Self>) -> Outcome {
        let error = install_error(&error);
        if error != super::trusted_publishers::CANCELED {
            notify_failure(self, error.clone(), cx);
        }
        Outcome::Ready(Err(serialized_error(&error)))
    }

    /// Resolve an id before asking consent, retaining the exact store that supplied the prompt's details.
    fn gallery_for_prompt(&self, id: String, version: Option<String>, pre_release: bool, store: Option<String>, cx: &Context<Self>) -> Task<anyhow::Result<(GalleryExtension, Store)>> {
        let stores = self.stores.clone();
        cx.background_executor().spawn(async move {
            let extension = stores.installable_extension(&id, version.as_deref(), pre_release, store.as_deref())?;
            let source = stores.get(&extension.store).context("Missing gallery source")?.clone();
            Ok((extension, source))
        })
    }

    /// `extensionsWorkbenchService.installExtension` with `justification`: asks "Would you like to install ..." with the
    /// gallery extension's names before installing; Cancel ends in a `CancellationError`, which no one shows.
    pub(super) fn install_with_justification(&mut self, id: String, version: Option<String>, pre_release: bool, justification: Value, window: &mut Window, cx: &mut Context<Self>) -> Outcome {
        let installed = self.installed_for_gallery(&id);
        let store = match self.stores.install_store(&id, installed, None) {
            Ok(store) => store,
            Err(error) => return self.refuse_gallery_install(error, cx),
        };
        let lookup = self.gallery_for_prompt(id.clone(), version.clone(), pre_release, store, cx);
        let (sender, receiver) = oneshot::channel();
        cx.spawn_in(window, async move |workbench, cx| {
            let (extension, source) = match lookup.await.and_then(|(extension, source)| {
                workbench.update(cx, |workbench, _| workbench.check_install_source(&id, &source))??;
                Ok((extension, source))
            }) {
                Ok(found) => found,
                Err(error) => {
                    let error = install_error(&error);
                    let _ = workbench.update(cx, |workbench, _| workbench.notify_error(error.clone()));
                    return drop(sender.send(Err(serialized_error(&error))));
                }
            };
            let (message, detail, install_label) = install_prompt(&extension.display_name, &extension.publisher_display_name, &justification);
            let Ok(answer) = cx.update(|window, cx| crate::dialog::show_message_box(window, crate::dialog::InTests::Refuse, PromptLevel::Info, &message, Some(&detail), &[&install_label, &localize_key(Some("vs/platform/dialogs/common/dialogs#cancelButton"), "Cancel")], None, cx)) else {
                return;
            };
            if !matches!(answer.await, Ok((0, _))) {
                return drop(sender.send(Err(serialized_error("Canceled"))));
            }
            let Ok(installed) = workbench.update(cx, |workbench, cx| {
                if let Err(error) = workbench.check_install_source(&id, &source) {
                    return workbench.refuse_gallery_install(error, cx);
                }
                workbench.install_from_gallery(id, version, pre_release, Some(source.id), cx)
            }) else { return };
            let result = match installed {
                Outcome::Ready(result) => result,
                Outcome::Pending(pending) => pending.await.unwrap_or(Ok(Value::Null)),
            };
            let _ = sender.send(result);
        })
        .detach();
        Outcome::Pending(receiver)
    }

    /// `extensionsWorkbenchService.install(id)`: the gallery lookup and the download run off the UI thread, then the
    /// host installs the VSIX and starts the extension. A built-in cannot be installed from the gallery.
    /// `store` is the store of the row it installs from; `Stores::install_store` decides.
    pub(crate) fn install_from_gallery(&mut self, id: String, version: Option<String>, pre_release: bool, store: Option<String>, cx: &mut Context<Self>) -> Outcome {
        self.install_from_gallery_verifying(id, version, pre_release, store, None, cx)
    }

    /// `donotVerifySignature` belongs to the unsigned package the user saw in the warning.
    fn install_from_gallery_verifying(&mut self, id: String, version: Option<String>, pre_release: bool, store: Option<String>, approved: Option<Box<GalleryExtension>>, cx: &mut Context<Self>) -> Outcome {
        let installed = self.installed_for_gallery(&id);
        let builtin = installed.is_some_and(|extension| extension.description["isBuiltin"] == true);
        let operation = if installed.is_some() { Operation::Update } else { Operation::Install };
        let store = match self.stores.install_store(&id, installed.filter(|_| !builtin), store.as_deref()) {
            Ok(store) => store,
            Err(error) => return self.refuse_gallery_install(error, cx),
        };
        let downloads = self.extension_downloads();
        let signatures = self.signature_policy(approved.is_some());
        let installed_extensions = self.installed_for_dependencies();
        let lower = id.to_lowercase();
        if !self.extensions_viewlet.installing.contains(&lower) {
            self.extensions_viewlet.installing.push(lower.clone());
            self.refresh_extensions_views(cx);
        }
        let trusted = self.user_trusted_publishers();
        let stores = self.stores.clone();
        let lookup = cx.background_executor().spawn(async move {
            if builtin {
                anyhow::bail!(exthost::stores::vscode::InstallError::NotFound(id, None));
            }
            let extension = stores.installable_extension(&id, version.as_deref(), pre_release, store.as_deref())?;
            if let Some(approved) = approved {
                if extension.is_signed && extension.id.eq_ignore_ascii_case(&approved.id) && extension.store == approved.store {
                    // Refresh the row before asking about publishers or downloading a newly signed package.
                    return Ok((vec![extension], Vec::new(), installed_extensions, stores));
                }
                if approved.is_signed || !super::extensions_list_view::needs_install_anyway(&stores, &extension)
                    || !extension.id.eq_ignore_ascii_case(&approved.id) || extension.store != approved.store
                    || extension.uuid != approved.uuid || extension.publisher_id != approved.publisher_id
                    || extension.version != approved.version || extension.is_pre_release_version != approved.is_pre_release_version
                    || extension.target_platform != approved.target_platform || extension.download != approved.download
                {
                    anyhow::bail!(exthost::stores::vscode::InstallError::SourceChanged(id));
                }
            }
            // Resolve the complete signed selection before consent, including transitive publishers.
            let (mut selection, others) = if extension.store_kind == exthost::stores::StoreKind::Static {
                (stores.dependencies_and_packs(Some(&extension.store), &extension.id, &extension.dependencies, &extension.extension_pack, &installed_extensions, pre_release)?, Vec::new())
            } else {
                (Vec::new(), super::trusted_publishers::other_untrusted_publishers(&stores, &extension, &trusted))
            };
            selection.push(extension);
            Ok((selection, others, installed_extensions, stores))
        });
        let (sender, receiver) = oneshot::channel();
        cx.spawn(async move |workbench, cx| {
            // `installFromGallery`: `checkForTrustedPublishers` runs before the download.
            let download = async {
                let (mut selection, others, installed_extensions, stores) = lookup.await?;
                let requested = selection.last().expect("lookup always includes the requested extension");
                let source = stores.get(&requested.store).context("Missing gallery source")?.clone();
                if signatures.install_anyway && requested.is_signed {
                    workbench.update(cx, |workbench, cx| {
                        workbench.check_install_source(&requested.id, &source)?;
                        workbench.refresh_signed_extension(requested, cx);
                        anyhow::Ok(())
                    })??;
                    anyhow::bail!(super::trusted_publishers::CANCELED);
                }
                confirm_install_publishers(&workbench, &selection, others, &stores, signatures, cx).await?;
                let extension = selection.pop().expect("lookup always includes the requested extension");
                let (stores, extension) = if extension.store_kind != exthost::stores::StoreKind::Static && (!extension.dependencies.is_empty() || !extension.extension_pack.is_empty()) {
                    let (stores, extension, dependencies) = cx.background_executor().spawn(async move {
                        let dependencies = stores.dependencies_and_packs(Some(&extension.store), &extension.id, &extension.dependencies, &extension.extension_pack, &installed_extensions, pre_release)?;
                        anyhow::Ok((stores, extension, dependencies))
                    }).await?;
                    // Resolving a pack may itself wait for the gallery. Revalidate before starting any download.
                    workbench.update(cx, |workbench, _| {
                        workbench.check_install_policy(&extension.id, &source, signatures, dependencies.is_empty())?;
                        workbench.check_install_sources(&dependencies, &stores, SignaturePolicy { install_anyway: false, ..signatures })
                    })??;
                    selection = dependencies;
                    (stores, extension)
                } else {
                    (stores, extension)
                };
                cx.background_executor()
                    .spawn(async move {
                        // `installExtensions`: the dependencies and pack members install before the extension.
                        let publisher = (extension.publisher_trust_key(), extension.publisher_display_name.clone());
                        let mut packages: Vec<_> = selection.into_iter().map(|other| (other, Operation::Install)).collect();
                        packages.push((extension, operation));
                        Ok((download_all(&stores, packages, &downloads, signatures)?, publisher, stores))
                    })
                    .await
            };
            let installed = match download.await {
                Ok((jobs, publisher, stores)) => workbench.update(cx, |workbench, cx| {
                    if let Err(error) = workbench.check_gallery_jobs(&jobs, &stores, signatures) {
                        return workbench.refuse_gallery_install(error, cx);
                    }
                    // `onProfileAwareDidInstallExtensions`: a gallery install trusts its publisher.
                    workbench.trust_publishers(&[publisher]);
                    workbench.run_extension_jobs(jobs, None, cx, |error| error)
                }),
                Err(error) => workbench.update(cx, |workbench, cx| workbench.refuse_gallery_install(error, cx)),
            };
            let result = match installed {
                Ok(Outcome::Ready(result)) => result,
                Ok(Outcome::Pending(pending)) => pending.await.unwrap_or(Ok(Value::Null)),
                Err(_) => Ok(Value::Null),
            };
            let _ = workbench.update(cx, |workbench, cx| {
                workbench.extensions_viewlet.installing.retain(|installing| *installing != lower);
                workbench.refresh_extensions_views(cx);
            });
            let _ = sender.send(result);
        })
        .detach();
        Outcome::Pending(receiver)
    }

    /// `InstallAnotherVersionAction.run`: the compatible versions in a pick, then the picked one installs; the
    /// installed version picked again does nothing.
    pub(super) fn install_another_version(&mut self, id: String, requested: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let installed = self.installed_for_gallery(&id);
        let store = match self.stores.install_store(&id, installed, requested.as_deref()) {
            Ok(store) => store,
            Err(error) => return notify_failure(self, install_error(&error), cx),
        };
        // A gallery UUID belongs only to its store. Different galleries can publish the same id and version.
        let gallery = store.as_deref().and_then(|store| self.displayed_gallery().find(|row| row.store == store && row.id.eq_ignore_ascii_case(&id)));
        let uuid = installed
            .filter(|local| store.is_some() && local.description[exthost::stores::STORE_KEY].as_str() == store.as_deref())
            .and_then(|local| local.description["uuid"].as_str())
            .or_else(|| gallery.map(|row| row.uuid.as_str()))
            .filter(|uuid| !uuid.is_empty())
            .map(str::to_owned);
        let pre_release = match installed {
            Some(local) => local.description["preRelease"] == true,
            None => gallery.is_some_and(|row| row.is_pre_release_version),
        };
        let current = installed.and_then(|local| local.description["version"].as_str()).map(str::to_owned);
        let stores = self.stores.clone();
        let lookup = cx.background_executor().spawn(async move {
            let versions = stores.compatible_versions_with_store(&id, uuid.as_deref(), pre_release, store.as_deref());
            (id, versions)
        });
        cx.spawn_in(window, async move |workbench, cx| {
            let (id, versions) = lookup.await;
            let selection = match versions {
                Ok(versions) => versions,
                Err(error) => return workbench.update(cx, |workbench, cx| notify_failure(workbench, install_error(&error), cx)),
            };
            let Some((source, versions)) = selection else {
                return cx.update(|window, cx| drop(crate::dialog::show_message_box(window, crate::dialog::InTests::Refuse, PromptLevel::Info, &localize_key(Some("vs/workbench/contrib/extensions/browser/extensionsActions#no versions"), "This extension has no other versions."), None, &[&localize_key(Some("vs/platform/dialogs/common/dialogs#okButton"), "&&OK")], None, cx)));
            };
            let input = version_pick(&versions, current.as_deref(), &localize_key(Some("vs/workbench/contrib/extensions/browser/extensionsActions#selectVersion"), "Select Version to Install"));
            let Some(picked) = workbench.update_in(cx, |workbench, window, cx| {
                if let Err(error) = workbench.check_install_source(&id, &source) {
                    notify_failure(workbench, install_error(&error), cx);
                    return None;
                }
                Some(workbench.choose(input, window, cx))
            })? else { return Ok(()) };
            let Some(picked) = picked.await.ok().and_then(Result::ok).and_then(|picked| picked.as_i64()) else { return Ok(()) };
            let version = &versions[picked as usize];
            workbench.update(cx, |workbench, cx| {
                // The profile can change while the picker is open. Check its source before comparing version numbers.
                let installed = workbench.installed_for_gallery(&id);
                if let Err(error) = workbench.stores.check_install_source(&id, installed, &source) {
                    return notify_failure(workbench, install_error(&error), cx);
                }
                if installed.and_then(|local| local.description["version"].as_str()) != Some(version.version.as_str()) {
                    drop(workbench.install_from_gallery(id, Some(version.version.clone()), version.is_pre_release_version, Some(source.id), cx));
                }
            })
        })
        .detach();
    }

    /// `InstallAction.run` for an unsigned gallery extension of a gallery whose repository is all signed: "Install
    /// Anyway" installs it with `donotVerifySignature`.
    pub(super) fn install_unsigned(&mut self, id: String, requested: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let store = match self.stores.install_store(&id, self.installed_for_gallery(&id), requested.as_deref()) {
            Ok(store) => store,
            Err(error) => return notify_failure(self, install_error(&error), cx),
        };
        if requested.is_some() && requested != store {
            let error = exthost::stores::vscode::InstallError::SourceChanged(id);
            return notify_failure(self, install_error(&error.into()), cx);
        }
        // Always resolve the candidate at the selected source. An editor can outlive the search that opened it.
        let lookup = self.gallery_for_prompt(id.clone(), None, false, store, cx);
        cx.spawn_in(window, async move |workbench, cx| {
            let (extension, source) = match lookup.await {
                Ok(found) => found,
                Err(error) => return workbench.update(cx, |workbench, cx| notify_failure(workbench, install_error(&error), cx)),
            };
            let valid = workbench.update(cx, |workbench, cx| {
                if let Err(error) = workbench.check_install_source(&id, &source) {
                    notify_failure(workbench, install_error(&error), cx);
                    return false;
                }
                if extension.is_signed {
                    workbench.refresh_signed_extension(&extension, cx);
                    return false;
                }
                super::extensions_list_view::needs_install_anyway(&workbench.stores, &extension)
            })?;
            if !valid {
                return Ok(());
            }
            let message = crate::nls::localize_args("vs/workbench/contrib/extensions/browser/extensionsActions#not signed", "'{0}' is an extension from an unknown source. Are you sure you want to install?", &[extension.display_name_or_id()]);
            let answer = cx.update(|window, cx| crate::dialog::show_message_box(window, crate::dialog::InTests::Refuse, PromptLevel::Warning, &message, Some(&localize_key(Some("vs/workbench/contrib/extensions/browser/extensionsActions#not signed detail"), "Extension is not signed.")), &[&localize_key(Some("vs/workbench/contrib/extensions/browser/extensionsActions#install anyway"), "Install Anyway"), &localize_key(Some("vs/platform/dialogs/common/dialogs#cancelButton"), "Cancel")], None, cx))?;
            if !matches!(answer.await, Ok((0, _))) {
                return Ok(());
            }
            workbench.update(cx, |workbench, cx| {
                if let Err(error) = workbench.check_install_source(&id, &source) {
                    return notify_failure(workbench, install_error(&error), cx);
                }
                drop(workbench.install_from_gallery_verifying(id, Some(extension.version.clone()), extension.is_pre_release_version, Some(source.id), Some(Box::new(extension)), cx));
            })
        })
        .detach();
    }

    /// extensionsWorkbenchService.ts `downloadVSIX`: `any` picks the version first (`pickVersionToDownload`), more
    /// than one platform asks for one, then the VSIX goes into the picked folder with the progress in a notification.
    pub(super) fn download_vsix(&mut self, id: String, store: Option<String>, version_kind: VersionKind, window: &mut Window, cx: &mut Context<Self>) {
        let stores = match store {
            Some(store) => self.stores.only(&store),
            None => self.stores.clone(),
        };
        cx.spawn_in(window, async move |workbench, cx| {
            let gallery = match first_vsix_store(stores, &id, cx.background_executor()).await {
                Ok(gallery) => gallery,
                Err(error) => return workbench.update(cx, |workbench, cx| notify_failure(workbench, format!("{error:#}"), cx)),
            };
            let mut version = None;
            if version_kind == VersionKind::Any {
                let (all_gallery, all_id) = (gallery.clone(), id.clone());
                let versions = match cx.background_executor().spawn(async move { all_gallery.vsix_versions(&all_id) }).await {
                    Ok(versions) => versions,
                    Err(error) => return workbench.update(cx, |workbench, cx| notify_failure(workbench, format!("{error:#}"), cx)),
                };
                if versions.is_empty() {
                    return cx.update(|window, cx| drop(crate::dialog::show_message_box(window, crate::dialog::InTests::Refuse, PromptLevel::Info, &localize_key(Some("vs/workbench/contrib/extensions/browser/extensionsWorkbenchService#no versions"), "This extension has no other versions."), None, &[&localize_key(Some("vs/platform/dialogs/common/dialogs#okButton"), "&&OK")], None, cx)));
                }
                let input = version_pick(&versions, None, &localize_key(Some("vs/workbench/contrib/extensions/browser/extensionsWorkbenchService#selectVersion"), "Select Version to Download"));
                let picked = workbench.update_in(cx, |workbench, window, cx| workbench.choose(input, window, cx))?;
                let Some(picked) = picked.await.ok().and_then(Result::ok).and_then(|picked| picked.as_i64()) else { return Ok(()) };
                version = Some(versions[picked as usize].clone());
            }
            let info = ExtensionInfo { id: id.clone(), version: version.as_ref().map(|version| version.version.clone()), pre_release: version_kind == VersionKind::Prerelease, ..ExtensionInfo::default() };
            let compatible = version.is_none();
            let executor = cx.background_executor().clone();
            let lookup = |target_platform| {
                let (gallery, info) = (gallery.clone(), info.clone());
                executor.spawn(async move {
                    let found = gallery.vsix_for_platform(&info, compatible, target_platform)?;
                    found.into_iter().next().with_context(|| crate::nls::localize_args("vs/workbench/contrib/extensions/browser/extensionsWorkbenchService#extension not found", "Extension '{0}' not found.", &[&info.id]))
                })
            };
            let found = match lookup(exthost::stores::CURRENT_TARGET_PLATFORM).await {
                Ok(found) => found,
                Err(error) => return workbench.update(cx, |workbench, cx| notify_failure(workbench, format!("{error:#}"), cx)),
            };
            let platforms = version.as_ref().map_or(&found.all_target_platforms, |version| &version.target_platforms);
            let mut options: Vec<(&'static str, &str)> = Vec::new();
            let all_platforms = localize_key(Some("vs/workbench/contrib/extensions/browser/extensionsWorkbenchService#allplatforms"), "All Platforms");
            for &platform in platforms {
                if platform != exthost::stores::UNKNOWN && platform != exthost::stores::UNIVERSAL {
                    options.push((platform, if platform == exthost::stores::UNDEFINED { &all_platforms } else { exthost::stores::target_platform_label(platform) }));
                }
            }
            let mut target_platform = found.target_platform;
            if options.len() > 1 {
                options.sort_by_key(|(_, label)| label.to_lowercase());
                let items = options.iter().enumerate().map(|(handle, (_, label))| Entry::Item(Item { handle: handle as i64, label: (*label).into(), ..Item::default() })).collect();
                let mut input = QuickInput::new(0, Kind::QuickPick);
                input.placeholder = Some(localize_key(Some("vs/workbench/contrib/extensions/browser/extensionsWorkbenchService#platform placeholder"), "Please select the platform for which you want to download the VSIX").into());
                input.set_items(items);
                let picked = workbench.update_in(cx, |workbench, window, cx| workbench.choose(input, window, cx))?;
                let Some(picked) = picked.await.ok().and_then(Result::ok).and_then(|picked| picked.as_i64()) else { return Ok(()) };
                target_platform = options[picked as usize].0;
            }
            let found = match target_platform == found.target_platform {
                true => found,
                false => match lookup(target_platform).await {
                    Ok(found) => found,
                    Err(error) => return workbench.update(cx, |workbench, cx| notify_failure(workbench, format!("{error:#}"), cx)),
                },
            };
            let file_name = match vsix_file_name(&found.id, &found.version, target_platform) {
                Ok(file_name) => file_name,
                Err(error) => return workbench.update(cx, |workbench, cx| notify_failure(workbench, format!("{error:#}"), cx)),
            };
            let dialog = FileDialog { title: Some(localize_key(Some("vs/workbench/contrib/extensions/browser/extensionsWorkbenchService#download title"), "Select folder to download the VSIX").into()), button_label: Some(localize_key(Some("vs/workbench/contrib/extensions/browser/extensionsWorkbenchService#download"), "Download").into()), folders: true, ..FileDialog::default() };
            let picked = workbench.update(cx, |workbench, cx| workbench.show_open_dialog(dialog, cx))?;
            let Some(folder) = picked.await.unwrap_or_default().into_iter().next() else { return Ok(()) };
            let location = folder.join(file_name);
            let mut progress = Notification::new(Severity::Info, localize_key(Some("vs/workbench/contrib/extensions/browser/extensionsWorkbenchService#downloading..."), "Downloading VSIX..."));
            progress.progress = Some(Progress { infinite: true, ..Progress::default() });
            let key = workbench.update(cx, |workbench, cx| {
                cx.notify();
                workbench.notify(progress)
            })?;
            let downloaded = cx.background_executor().spawn(async move { gallery.save_vsix(&found, &location) }).await;
            workbench.update_in(cx, |workbench, window, cx| {
                if let Some(key) = key {
                    workbench.close_notification(key, window, cx);
                }
                match downloaded {
                    Ok(()) => {
                        workbench.notify(Notification::new(Severity::Info, localize_key(Some("vs/workbench/contrib/extensions/browser/extensionsWorkbenchService#download.completed"), "Successfully downloaded the VSIX")));
                    }
                    Err(error) => workbench.notify_error(crate::nls::localize_args("vs/workbench/contrib/extensions/browser/extensionsWorkbenchService#download.failed", "Error while downloading the VSIX: {0}", &[&format!("{error:#}")])),
                }
                cx.notify();
            })
        })
        .detach();
    }

    /// `ExtensionsResource.apply` with a token (userDataProfileImportExport.ts): the gallery extensions of `ids`, one
    /// `requestPublisherTrust` dialog for all their publishers, then `installFromGallery` one at a time with the
    /// progress in a notification. Answers the ids that did not install, each with why.
    pub(crate) fn install_gallery_extensions(&mut self, ids: Vec<String>, window: &mut Window, cx: &mut Context<Self>) -> Task<Vec<(String, String)>> {
        let stores = self.stores.clone();
        let signatures = self.signature_policy(false);
        // Settings import omits running extensions. A disabled local copy can still be in the batch, and
        // must be looked up in its own store before the shared publisher prompt.
        let mut queries = std::collections::BTreeMap::<Option<String>, Vec<ExtensionInfo>>::new();
        let mut failed = Vec::new();
        for id in &ids {
            match stores.install_store(id, self.installed_for_gallery(id), None) {
                Ok(store) => queries.entry(store).or_default().push(ExtensionInfo { id: id.clone(), ..ExtensionInfo::default() }),
                Err(error) => failed.push((id.clone(), install_error(&error))),
            }
        }
        let mut notification = Notification::new(Severity::Info, localize_key(Some("vs/workbench/services/userDataProfile/browser/userDataProfileImportExportService#installing extensions"), "Installing Extensions..."));
        notification.progress = Some(Progress { total: Some(ids.len() as f64), worked: Some(0.), ..Progress::default() });
        let progress = self.notify(notification);
        let lookup = cx.background_executor().spawn(async move {
            let mut found = Vec::new();
            for (store, infos) in queries {
                let selected = store.as_deref().map(|id| stores.only(id));
                match selected.as_ref().unwrap_or(&stores).get_extensions(&infos, false) {
                    Ok(extensions) => {
                        for info in infos.iter().filter(|info| !extensions.iter().any(|extension| extension.id.eq_ignore_ascii_case(&info.id))) {
                            failed.push((info.id.clone(), crate::nls::localize_args("vs/workbench/contrib/extensions/browser/extensionsWorkbenchService#not found", "The extension '{0}' cannot be installed because it was not found.", &[&info.id])));
                        }
                        found.extend(extensions);
                    }
                    Err(error) => failed.extend(infos.into_iter().map(|info| (info.id, format!("{error:#}")))),
                }
            }
            found.sort_by_cached_key(|extension| ids.iter().position(|id| id.eq_ignore_ascii_case(&extension.id)));
            (found, failed, stores)
        });
        cx.spawn_in(window, async move |workbench, cx| {
            let (mut found, mut failed, stores) = lookup.await;
            // Before the dialog, isolate stale entries. Once the user has seen the combined prompt, all its
            // sources must still match or none of the publisher keys can be written.
            let Ok(()) = workbench.update(cx, |workbench, _| found.retain(|extension| {
                if let Err(error) = workbench.check_install_sources(std::slice::from_ref(extension), &stores, signatures) {
                    failed.push((extension.id.clone(), install_error(&error)));
                    return false;
                }
                true
            })) else { return failed };
            if let Err(error) = confirm_install_publishers(&workbench, &found, Vec::new(), &stores, signatures, cx).await {
                let error = install_error(&error);
                failed.extend(found.iter().map(|extension| (extension.id.clone(), error.clone())));
            } else {
                for (index, extension) in found.iter().enumerate() {
                    let installed = workbench.update(cx, |workbench, cx| {
                        if let Err(error) = workbench.check_install_sources(std::slice::from_ref(extension), &stores, signatures) {
                            return Outcome::Ready(Err(serialized_error(&install_error(&error))));
                        }
                        if let Some(item) = progress.and_then(|key| workbench.notifications.model.item_mut(key)) {
                            item.update_message(&crate::nls::localize_args("vs/workbench/services/userDataProfile/browser/extensionsResource#installingExtension", "Installing extension {0}...", &[extension.display_name_or_id()]));
                            item.progress = Some(Progress { total: Some(found.len() as f64), worked: Some(index as f64), ..Progress::default() });
                        }
                        workbench.install_from_gallery(extension.id.clone(), None, false, Some(extension.store.clone()), cx)
                    });
                    let result = match installed {
                        Ok(Outcome::Ready(result)) => result,
                        Ok(Outcome::Pending(pending)) => pending.await.unwrap_or(Ok(Value::Null)),
                        Err(_) => return failed,
                    };
                    if let Err(error) = result {
                        failed.push((extension.id.clone(), error["message"].as_str().unwrap_or_default().to_owned()));
                    }
                }
            }
            if let Some(key) = progress {
                let _ = workbench.update_in(cx, |workbench, window, cx| workbench.close_notification(key, window, cx));
            }
            failed
        })
    }

    /// `MainThreadDownloadService.$download`, downloadService.ts: a file is copied, anything else is fetched with a GET.
    pub(crate) fn download_resource(&mut self, resource: &Value, target: &Value, cx: &mut Context<Self>) -> Outcome {
        let target = match uri_parts(target) {
            Ok((_, path)) => path,
            Err(error) => return Outcome::Ready(Err(error)),
        };
        let part = |key: &str| resource[key].as_str().unwrap_or_default().to_owned();
        let scheme = part("scheme");
        let mut url = format!("{scheme}://{}{}", part("authority"), part("path"));
        if !part("query").is_empty() {
            url += &format!("?{}", part("query"));
        }
        if !part("fragment").is_empty() {
            url += &format!("#{}", part("fragment"));
        }
        let source = PathBuf::from(match part("path") {
            path if cfg!(windows) && scheme == "file" && part("authority").is_empty()
                && matches!(path.as_bytes(), [b'/', drive, b':', b'/', ..] if drive.is_ascii_alphabetic()) => crate::uri::fs_path("file", "", &path),
            path => path,
        });
        let download = cx.background_executor().spawn(async move {
            if scheme != "file" {
                return exthost::request::download(&url, &target).map_err(|error| format!("{error:#}"));
            }
            if target.exists() {
                return Err(crate::nls::localize_args("vs/platform/files/common/fileService#unableToMoveCopyError3", "Unable to move/copy '{0}' because target '{1}' already exists at destination.", &[&source.to_string_lossy(), &target.to_string_lossy()]));
            }
            std::fs::copy(&source, &target).map(drop).map_err(|error| error.to_string())
        });
        let (sender, receiver) = oneshot::channel();
        cx.spawn(async move |_, _| {
            let _ = sender.send(download.await.map(|()| Value::Null).map_err(|error| serialized_error(&error)));
        })
        .detach();
        Outcome::Pending(receiver)
    }

    /// Runs the jobs one after another on the host thread, then reads the contributions of the running extensions once.
    /// The first failure is shown and rejects the command, as `onUnexpectedError` and the rethrow upstream do.
    pub(super) fn run_extension_jobs(&mut self, jobs: Vec<Job>, done: Option<std::borrow::Cow<'static, str>>, cx: &mut Context<Self>, error_text: impl Fn(String) -> String + 'static) -> Outcome {
        let start = self.extension_host_starts;
        let replies: Vec<_> = jobs.into_iter().map(|job| self.host.run_extensions(job)).collect();
        let (sender, receiver) = oneshot::channel();
        cx.spawn(async move |workbench, cx| {
            let mut result = Ok(Value::Null);
            let mut running = None;
            for reply in replies {
                match reply.await.unwrap_or_else(|_| Err(crate::nls::localize_args("rscode/workbench/extensions#hostNotRunning", "The extension host is not running.", &[]))) {
                    Ok(extensions) => running = Some(extensions),
                    Err(error) if result.is_ok() => {
                        let error = error_text(error);
                        if workbench.update(cx, |workbench, cx| { workbench.notify_error(error.clone()); cx.notify(); }).is_err() {
                            return;
                        }
                        result = Err(serialized_error(&error));
                    }
                    Err(_) => {}
                }
            }
            if let Some(running) = running
                && workbench.update(cx, |workbench, cx| {
                    if workbench.is_current_host(start) {
                        workbench.set_running_extensions(running, cx);
                        cx.notify();
                    }
                }).is_err()
            {
                return;
            }
            if let (Ok(_), Some(done)) = (&result, done) {
                let _ = workbench.update(cx, |workbench, cx| {
                    drop(workbench.prompt_notification(Severity::Info, done, &[]));
                    cx.notify();
                });
            }
            let _ = sender.send(result);
        })
        .detach();
        Outcome::Pending(receiver)
    }

    /// extensionsWatcher.ts: the profile's `extensions.json` changes when the CLI or another window installs or
    /// uninstalls; this window then starts and stops those extensions.
    pub fn start_extensions_watcher(&mut self, cx: &mut Context<Self>) {
        let (sender, mut receiver) = mpsc::unbounded::<Vec<Change>>();
        let watcher = match Watcher::new(move |changes| drop(sender.unbounded_send(changes))) {
            Ok(watcher) => watcher,
            Err(error) => return eprintln!("[extensions] Error while initializing Extensions Watcher: {error}"),
        };
        self.extensions_viewlet.profile_watcher = Some(watcher);
        self.watch_profile_extensions();
        cx.spawn(async move |workbench, cx| {
            while let Some(changes) = receiver.next().await {
                if workbench.update(cx, |workbench, cx| workbench.profile_extensions_changed(&changes, cx)).is_err() {
                    return;
                }
            }
        })
        .detach();
    }

    /// `onDidChangeProfiles`: the folder of the current profile's `extensions.json`; a profile switch watches the new one.
    pub(super) fn watch_profile_extensions(&mut self) {
        let viewlet = &mut self.extensions_viewlet;
        let (Some(watcher), Some(user)) = (viewlet.profile_watcher.as_mut(), &viewlet.user) else { return };
        watcher.unwatch(0);
        let folder = user.extensions_file.parent().expect("extensions.json has a folder");
        if let Err(error) = watcher.watch(0, folder, false, &[]) {
            eprintln!("[extensions] {}: {error}", folder.display());
        }
    }

    /// `onDidFilesChange`: a change of `extensions.json` reads it again 100 ms after the last one, as the CLI writes it
    /// once per extension.
    pub(super) fn profile_extensions_changed(&mut self, changes: &[Change], cx: &mut Context<Self>) {
        let Some(user) = &self.extensions_viewlet.user else { return };
        if !changes.iter().any(|change| change.path == user.extensions_file) {
            return;
        }
        self.extensions_viewlet.profile_change = Some(cx.spawn(async move |workbench, cx| {
            cx.background_executor().timer(Duration::from_millis(100)).await;
            let _ = workbench.update(cx, |workbench, cx| drop(workbench.apply_profile_extensions(cx)));
        }));
    }

    /// `onDidChangeExtensionsByAnotherSource`, then `_handleDeltaExtensions`: the enabled user extensions that do not run
    /// start (replacing another copy of their id), and running user extensions no longer installed stop (a built-in with
    /// their id starts instead). What this window installed itself already runs, so it makes no delta.
    pub(super) fn apply_profile_extensions(&mut self, cx: &mut Context<Self>) -> Outcome {
        // A half-written extensions.json reads as an error; its next change brings the rest.
        if !self.rescan_installed_extensions() {
            return Outcome::done();
        }
        let viewlet = &self.extensions_viewlet;
        let user_folder = viewlet.user.as_ref().expect("a scanned profile").folder.clone();
        let is_user = |extension: &ScannedExtension| extension.location.starts_with(&user_folder);
        let mut to_add = Vec::new();
        let mut to_remove = Vec::new();
        for extension in self.local_extensions() {
            let Some(local) = extension.local else { continue };
            if !extension.enablement.is_enabled() || viewlet.development.iter().any(|id| id.eq_ignore_ascii_case(&local.id)) {
                continue;
            }
            let running = self.extensions.iter().find(|running| running.id.eq_ignore_ascii_case(&local.id));
            match running {
                None if is_user(&local) => to_add.push(local),
                Some(running) if running.location != local.location && (is_user(&local) || is_user(running)) => {
                    to_remove.push(running.id.clone());
                    to_add.push(local);
                }
                _ => {}
            }
        }
        for running in &self.extensions {
            let installed = viewlet.installed.iter().any(|extension| extension.id.eq_ignore_ascii_case(&running.id));
            if is_user(running) && !installed {
                to_remove.push(running.id.clone());
            }
        }
        self.refresh_extensions_views(cx);
        if to_add.is_empty() && to_remove.is_empty() {
            return Outcome::done();
        }
        self.run_extension_jobs(vec![Job::Delta(to_add, to_remove)], None, cx, |error| error)
    }

    /// The extension points the workbench reads, after `_doHandleExtensionPoints` with the running extensions.
    pub(super) fn set_running_extensions(&mut self, mut running: Vec<ScannedExtension>, cx: &mut Context<Self>) {
        exthost::zed_manifest::resolve_language_ids(&mut running, &[]);
        self.languages = crate::languages::Languages::new(&running);
        if self.extensions.iter().chain(&running).any(|extension| extension.description.get(exthost::zed_manifest::MANIFEST_KEY).is_some()) {
            self.refresh_tokenizations(cx);
        }
        self.menus = crate::menus::workbench_menus();
        self.menus.extend(crate::menus::extension_menus(&running));
        self.command_icons = crate::menus::command_icons(&running);
        self.submenu_icons = crate::menus::submenu_icons(&running);
        self.submenu_ids = crate::menus::submenu_ids(&running);
        self.set_default_keybindings(crate::keybindings::default_keybindings(&running));
        if let Some(file) = self.keybindings.user_file.clone() {
            self.set_user_keybindings(crate::keybindings::user_keybindings(&file));
        }
        self.set_command_palette_menu(crate::command_palette::menu(&running));
        // The rebuild above drops the items `profiles_changed` adds on top of the core and extension
        // contributions: the Profiles menus, each profile's palette item and the settings import item.
        self.profiles_changed(cx);
        match crate::theme::color_themes(&running) {
            Ok(themes) => self.color_themes = themes,
            Err(error) => eprintln!("[extensions] reading color themes: {error:#}"),
        }
        self.theme.set_extension_colors(&running);
        self.set_tree_views(&running, cx);
        crate::extension_point_messages::report(&running);
        self.host.set_running_extensions(&running);
        self.set_running_rscode_extensions(&running);
        self.set_running_zed_extensions(&running);
        self.extensions = running;
        // workbenchThemeService.ts: a theme registry change restores the themes the settings name, which an install may have brought.
        let previous_theme = self.theme.settings_id.clone();
        self.restore_color_theme(cx);
        if self.theme.settings_id == previous_theme {
            self.customize_theme(cx);
        }
        self.restore_file_icon_theme();
        self.restore_product_icon_theme();
        self.refresh_extensions_views(cx);
        cx.notify();
    }
}

/// `getIdAndVersion`: `publisher.name@1.2.3` or `publisher.name@prerelease`, the id lowercased.
pub(crate) fn id_and_version(arg: &str) -> (String, Option<String>) {
    let split = arg.rsplit_once('@').filter(|(id, version)| {
        let semver = || {
            let core = version.split_once('-').map_or(*version, |(core, _)| core);
            let parts: Vec<&str> = core.split('.').collect();
            parts.len() == 3 && parts.iter().all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
        };
        id.split_once('.').is_some_and(|(publisher, name)| !publisher.is_empty() && !publisher.contains('@') && !name.is_empty()) && (*version == "prerelease" || semver())
    });
    match split {
        Some((id, version)) => (id.to_lowercase(), Some(version.to_owned())),
        None => (arg.to_lowercase(), None),
    }
}

/// The `versionKind` of `downloadVSIX`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum VersionKind {
    Release,
    Prerelease,
    Any,
}

/// `checkForTrustedPublishers` for one install or a whole profile. The authority in a publisher key omits the
/// URL path and verification policy, so the lookup's sources must still match when accepting the dialog.
async fn confirm_install_publishers(workbench: &gpui::WeakEntity<Workbench>, extensions: &[GalleryExtension], others: Vec<super::trusted_publishers::Publisher>, stores: &Stores, signatures: SignaturePolicy, cx: &mut gpui::AsyncApp) -> anyhow::Result<()> {
    let trust = workbench.update(cx, |workbench, cx| {
        workbench.check_install_sources(extensions, stores, signatures)?;
        workbench.check_trusted_publishers(extensions, others, cx)
    })??;
    if let Some(trust) = trust {
        let approved = trust.await.ok().flatten().context(super::trusted_publishers::CANCELED)?;
        workbench.update(cx, |workbench, _| {
            workbench.check_install_sources(extensions, stores, signatures)?;
            workbench.trust_publishers(&approved);
            anyhow::Ok(())
        })??;
    }
    Ok(())
}

/// The version pick of `InstallAnotherVersionAction` and `pickVersionToDownload`: each version with how long ago it
/// shipped, `(pre-release)` and `(current)` after it.
fn version_pick(versions: &[GalleryVersion], current: Option<&str>, placeholder: &str) -> QuickInput {
    let now = chrono::Utc::now().timestamp_millis();
    let mut items = Vec::new();
    for (handle, version) in versions.iter().enumerate() {
        let date = chrono::DateTime::parse_from_rfc3339(&version.date).map_or(now, |date| date.timestamp_millis());
        let mut description = crate::timeline::from_now_ago(date, now);
        if version.is_pre_release_version {
            let pre_release = if current.is_some() { localize_key(Some("vs/workbench/contrib/extensions/browser/extensionsActions#pre-release"), "pre-release") } else { localize_key(Some("vs/workbench/contrib/extensions/browser/extensionsWorkbenchService#pre-release"), "pre-release") };
            description.push_str(&format!(" ({pre_release})"));
        }
        if current == Some(version.version.as_str()) {
            description.push_str(&format!(" ({})", localize_key(Some("vs/workbench/contrib/extensions/browser/extensionsActions#current"), "current")));
        }
        items.push(Entry::Item(Item { handle: handle as i64, id: Some(version.version.clone()), label: version.version.clone(), description: Some(description), ..Item::default() }));
    }
    let mut input = QuickInput::new(0, Kind::QuickPick);
    input.placeholder = Some(placeholder.into());
    input.match_on_detail = true;
    input.set_items(items);
    input
}

/// Keep the same source through the version and platform pickers.
async fn first_vsix_store(stores: Stores, id: &str, executor: &gpui::BackgroundExecutor) -> anyhow::Result<Stores> {
    let info = ExtensionInfo { id: id.into(), ..ExtensionInfo::default() };
    let found = executor.spawn(async move {
        let mut sources = stores.enabled().filter(|store| store.kind != exthost::stores::StoreKind::Zed).map(|store| stores.only(&store.id)).peekable();
        let first = sources.next()?;
        if sources.peek().is_none() {
            return Some(first);
        }
        std::iter::once(first).chain(sources).find(|source| source.get_extensions(std::slice::from_ref(&info), false).is_ok_and(|found| !found.is_empty()))
    }).await;
    found.with_context(|| crate::nls::localize_args("vs/workbench/contrib/extensions/browser/extensionsWorkbenchService#extension not found", "Extension '{0}' not found.", &[id]))
}

/// `<id>-<version>[-<platform>].vsix`; the gallery's id and version are untrusted, so a part that is not a plain file
/// name component (empty, `..`, a separator) is rejected before it is joined to the picked folder.
fn vsix_file_name(id: &str, version: &str, target_platform: &str) -> anyhow::Result<String> {
    for part in [id, version] {
        if part.is_empty() || part.contains(['/', '\\']) || part.contains("..") {
            anyhow::bail!(crate::nls::localize_args("rscode/workbench/extensions#invalidGalleryId", "The gallery sent an invalid extension id or version: '{0}'.", &[part]));
        }
    }
    let suffix = match target_platform {
        exthost::stores::UNDEFINED | exthost::stores::UNIVERSAL | exthost::stores::UNKNOWN => String::new(),
        platform => format!("-{platform}"),
    };
    Ok(format!("{id}-{version}{suffix}.vsix"))
}

/// Keep gallery errors structured until the UI can format them in the active display language.
fn install_error(error: &anyhow::Error) -> String {
    use exthost::stores::vscode::InstallError;
    match error.downcast_ref::<InstallError>() {
        Some(InstallError::NotFound(id, None)) => crate::nls::localize_args("vs/workbench/contrib/extensions/browser/extensionsWorkbenchService#not found", "The extension '{0}' cannot be installed because it was not found.", &[id]),
        Some(InstallError::NotFound(id, Some(version))) => crate::nls::localize_args("vs/workbench/contrib/extensions/browser/extensionsWorkbenchService#not found version", "The extension '{0}' cannot be installed because the requested version '{1}' was not found.", &[id, version]),
        Some(InstallError::Blocked) => localize_key(Some("vs/platform/extensionManagement/common/extensionManagementUtil#blocked by marketplace"), "This extension has been blocked by the Extension Marketplace and must not be used.").into_owned(),
        Some(InstallError::Platform(id, platform)) => crate::nls::localize_args("vs/platform/extensionManagement/common/abstractExtensionManagementService#incompatible platform", "The '{0}' extension is not available in {1} for the {2} platform.", &[id, exthost::product_name(), platform]),
        Some(InstallError::NoRelease(name)) => crate::nls::localize_args("vs/platform/extensionManagement/common/abstractExtensionManagementService#notFoundReleaseExtension", "Can't install release version of '{0}' extension because it has no release version.", &[name]),
        Some(InstallError::Incompatible(id, version)) => crate::nls::localize_args("vs/platform/extensionManagement/common/abstractExtensionManagementService#notFoundCompatibleDependency", "Can't install '{0}' extension because it is not compatible with the current version of {1} (version {2}).", &[id, exthost::product_name(), version]),
        Some(reason @ InstallError::MissingGalleryKey) => crate::nls::localize_args("vs/platform/extensionManagement/node/extensionManagementService#signature verification failed", &reason.to_string(), &["MissingOpenVSXPublicKey"]),
        Some(InstallError::Signature(code)) => crate::nls::localize_args("vs/platform/extensionManagement/node/extensionManagementService#signature verification failed", "Signature verification failed with '{0}' error.", &[code]),
        Some(InstallError::StoreDisabled(id, store)) => crate::nls::localize_args("rscode/workbench/extensions#storeIsDisabled", "The extension '{0}' cannot be installed because its store '{1}' is disabled.", &[id, store]),
        Some(InstallError::StoreRemoved(id, store)) => crate::nls::localize_args("rscode/workbench/extensions#storeWasRemoved", "The extension '{0}' cannot be installed because its store '{1}' was removed.", &[id, store]),
        Some(InstallError::NoStore(id)) => crate::nls::localize_args("rscode/workbench/extensions#noStoreForInstall", "The extension '{0}' cannot be installed because no extension store is enabled. Enable one in Extensions: Manage Stores...", &[id]),
        Some(InstallError::SourceChanged(id)) => crate::nls::localize_args("rscode/workbench/extensions#sourceChanged", "The source of '{0}' changed or was disabled.", &[id]),
        None => format!("{error:#}"),
    }
}

fn notify_failure(workbench: &mut Workbench, message: String, cx: &mut Context<Workbench>) {
    workbench.notify_error(message);
    cx.notify();
}

/// The prompt of `installExtension` with a justification: its message, its detail and the install button's label.
fn install_prompt(display_name: &str, publisher_display_name: &str, justification: &Value) -> (String, String, String) {
    let message = crate::nls::localize_args("vs/workbench/contrib/extensions/browser/extensionsWorkbenchService#installExtensionMessage", "Would you like to install '{0}' extension from '{1}'?", &[display_name, publisher_display_name]);
    let (detail, action) = match justification {
        Value::String(reason) => (reason.clone(), None),
        _ => (justification["reason"].as_str().unwrap_or_default().to_owned(), justification["action"].as_str()),
    };
    let label = match action {
        Some(action) => crate::nls::localize_args("vs/workbench/contrib/extensions/browser/extensionsWorkbenchService#installButtonLabelWithAction", "&&Install Extension and {0}", &[action]),
        None => localize_key(Some("vs/workbench/contrib/extensions/browser/extensionsWorkbenchService#installButtonLabel"), "&&Install Extension").into_owned(),
    };
    (message, detail, label)
}

const PARALLEL_DOWNLOADS: usize = 4;

/// The install jobs of `packages` in their order, downloaded `PARALLEL_DOWNLOADS` at a time as `installExtensions` runs
/// its tasks together.
fn download_all(stores: &Stores, packages: Vec<(GalleryExtension, Operation)>, downloads: &Path, signatures: SignaturePolicy) -> anyhow::Result<Vec<Job>> {
    let next = std::sync::atomic::AtomicUsize::new(0);
    let locations: Vec<std::sync::OnceLock<anyhow::Result<PathBuf>>> = packages.iter().map(|_| std::sync::OnceLock::new()).collect();
    std::thread::scope(|scope| {
        for _ in 0..PARALLEL_DOWNLOADS.min(packages.len()) {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some((extension, operation)) = packages.get(index) else { break };
                    let _ = locations[index].set(stores.download(extension, *operation, downloads, signatures.verify(index + 1 == packages.len())));
                }
            });
        }
    });
    packages.into_iter().zip(locations).map(|((extension, _), location)| Ok(Job::InstallGallery(location.into_inner().expect("every package was downloaded")?, Box::new(extension)))).collect()
}

#[cfg(test)]
#[test]
fn install_prompt_names_the_justification_action() {
    let uri = serde_json::json!({ "reason": "This extension wants to open a URI:\ncode-oss://a.b/c", "action": "Open URI" });
    let (message, detail, label) = install_prompt("B", "A", &uri);
    assert_eq!(message, "Would you like to install 'B' extension from 'A'?");
    assert_eq!(detail, "This extension wants to open a URI:\ncode-oss://a.b/c");
    assert_eq!(label, "&&Install Extension and Open URI");
    assert_eq!(install_prompt("B", "A", &Value::from("why")).2, "&&Install Extension");
}

#[cfg(test)]
#[test]
fn id_and_version_splits_a_version_suffix() {
    assert_eq!(id_and_version("RedHat.vscode-yaml"), ("redhat.vscode-yaml".into(), None));
    assert_eq!(id_and_version("redhat.vscode-yaml@2.0.0"), ("redhat.vscode-yaml".into(), Some("2.0.0".into())));
    assert_eq!(id_and_version("redhat.vscode-yaml@2.0.0-next.1"), ("redhat.vscode-yaml".into(), Some("2.0.0-next.1".into())));
    assert_eq!(id_and_version("redhat.vscode-yaml@prerelease"), ("redhat.vscode-yaml".into(), Some("prerelease".into())));
    assert_eq!(id_and_version("redhat.vscode-yaml@latest"), ("redhat.vscode-yaml@latest".into(), None));
}

#[cfg(test)]
mod tests;
