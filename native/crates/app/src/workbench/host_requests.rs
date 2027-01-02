//! The MainThread* requests the session thread blocks on: mainThreadDocuments.ts, mainThreadEditors.ts with
//! mainThreadEditor.ts. `main_thread_commands.rs::route` names them; they arrive through `main_thread.rs`.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Instant;

use config::configuration::Overrides;
use config::indentation::creation_options;
use config::workspace::Workspace;
use exthost::main_thread::serialized_error;
use exthost::main_thread_files::resource;
use exthost::settings_file_system;
use files::encoding;
use gpui::{AppContext, Context, Window};
use serde_json::{Value, json};

use super::Workbench;
use super::auto_save::SaveReason;
use super::bulk_text_edits::document_end;
use super::snippet_controller::SnippetInsert;
use super::snippet_variables::SnippetVariables;
use super::text_files::{Stat, read_with_stat, stat};
use super::model_events::Cursor;
use crate::editor::Reveal;
use crate::editor::{
    CursorEdit, EditReason, OpenEditor, OpenError, Position, Replace, Selection, SnippetText, TextDocument, VerticalReveal, char_column, end_of, expand_snippet,
    on_disk, selections_after, split_fragment, split_query, text_between, uri_string,
};
use crate::commands::Outcome;
use crate::editor::decoration_types::{DecorationType, TextDecoration};
use crate::editor::gutter_icon::{GutterIcon, IconSource, icon_rule};
use crate::editor::injected_text::InjectionOwner;
use crate::languages::Languages;
use crate::host_sync::snapshot_id;
use crate::main_thread::normalize_document_uri;

#[cfg(test)]
mod tests;

type HostResult = Result<Value, Value>;

/// editor.ts `EditorActivation.RESTORE`: the editor shows in its group, which does not become the active one.
const ACTIVATION_RESTORE: i64 = 2;

/// The editor returned to the host and the changes to announce once its group is back in place.
struct ShownTextEditor {
    group: u32,
    id: Option<String>,
    notebook: Option<String>,
    moved: bool,
    scrolled: bool,
    at_start: bool,
}

const TOO_LARGE_FOR_SYNCING: &str = "Files above 50MB cannot be synchronized with extensions.";

fn cannot_open(scheme: &str, path: &Path, detail: &str) -> Value {
    serialized_error(&format!("cannot open {}. Detail: {detail}", uri_string(scheme, path)))
}

impl Workbench {
    pub(crate) fn register_decoration_type(&mut self, key: &str, options: &Value, cx: &mut Context<Self>) {
        let order = self.editors.next_decoration_order;
        self.editors.next_decoration_order += 1;
        if let Some(replaced) = self.editors.decoration_types.insert(key.to_string(), DecorationType::new(options, order)) {
            self.release_gutter_icons(replaced.gutter_icons, cx);
        }
        // The base icon shows under the theme kinds whose own object has none.
        let themed = [icon_rule(&options["light"]), icon_rule(&options["dark"])];
        let unthemed = themed.each_ref().map(Option::is_none);
        let rules = [(icon_rule(options), unthemed, false)].into_iter().chain(themed.into_iter().zip([[true, false], [false, true]]).map(|(rule, kinds)| (rule, kinds, true)));
        for (rule, kinds, themed) in rules {
            let Some((source, size)) = rule.filter(|_| kinds != [false, false]) else { continue };
            match source {
                IconSource::Bytes(bytes) => self.set_gutter_icon(key, kinds, GutterIcon::new(bytes, size, themed), cx),
                // shortcut: the file service reads no `https` icon, which upstream's CSS loads; fetch it if an extension uses one.
                IconSource::File(resource) => {
                    let (key, bytes, start) = (key.to_string(), self.host.read_file(resource), self.extension_host_starts);
                    cx.spawn(async move |workbench, cx| {
                        let Ok(Ok(bytes)) = bytes.await else { return };
                        let icon = GutterIcon::new(bytes, size, themed);
                        let _ = workbench.update(cx, |workbench, cx| {
                            // A restarted host counts its keys from the start again.
                            if !workbench.is_current_host(start) || workbench.editors.decoration_types.get(&key).is_none_or(|current| current.order != order) {
                                return;
                            }
                            workbench.set_gutter_icon(&key, kinds, icon, cx);
                            cx.notify();
                        });
                    })
                    .detach();
                }
            }
        }
        cx.notify();
    }

    /// Sets the icon of a registered type under the light and the dark theme kinds of `kinds`.
    fn set_gutter_icon(&mut self, key: &str, kinds: [bool; 2], icon: Option<GutterIcon>, cx: &mut Context<Self>) {
        let Some(decoration_type) = self.editors.decoration_types.get_mut(key) else { return };
        let mut replaced = [None, None];
        for ((slot, old), _) in decoration_type.gutter_icons.iter_mut().zip(&mut replaced).zip(kinds).filter(|(_, shown)| *shown) {
            if let Some(icon) = &icon {
                icon.image.claim_asset(cx);
            }
            *old = std::mem::replace(slot, icon.clone());
        }
        self.release_gutter_icons(replaced, cx);
    }

    /// Frees the decoded images of icons no type has any more: GPUI keeps both an image it decoded and its texture
    /// until told otherwise.
    pub(super) fn release_gutter_icons(&self, icons: [Option<GutterIcon>; 2], cx: &mut gpui::App) {
        for image in icons.into_iter().flatten().map(|icon| icon.image) {
            let used = self.editors.decoration_types.values().flat_map(|decoration_type| decoration_type.gutter_icons.iter().flatten()).any(|icon| icon.image.id() == image.id());
            // Deferred, because the texture is found through a window, and this one is being updated.
            cx.defer(move |cx| {
                if let Some(window) = cx.windows().first().filter(|_| !used) {
                    let _ = window.update(cx, |_, window, cx| {
                        if let Some(rendered) = image.clone().get_render_image(window, cx) {
                            cx.drop_image(rendered, Some(window));
                        }
                    });
                }
                image.release_asset(cx);
            });
        }
    }

    pub(crate) fn remove_decoration_type(&mut self, key: &str, cx: &mut Context<Self>) {
        if let Some(removed) = self.editors.decoration_types.remove(key) {
            self.release_gutter_icons(removed.gutter_icons, cx);
        }
        for editor in self.editors.all_editors_mut() {
            editor.replace_decorations(key, Vec::new());
        }
        cx.notify();
    }

    /// The group whose active editor is the host's text editor `id`.
    fn host_editor_group(&self, id: &str) -> Option<u32> {
        self.groups_in_grid_order().into_iter().find(|&group| self.editors.group_active(group).is_some_and(|(editor, _)| snapshot_id(editor) == id))
    }

    // mainThreadEditors.ts: an editor the host no longer has is left alone, without an error.
    pub(crate) fn show_host_editor(&mut self, args: &[Value], window: &mut Window, cx: &mut Context<Self>) -> HostResult {
        let Some(group) = self.host_editor_group(args.first().and_then(Value::as_str).unwrap_or_default()) else { return Ok(Value::Null) };
        let uri = self.editors.group_active(group).expect("found above").0.document().uri();
        let position = args.get(1).cloned().unwrap_or(Value::Null);
        self.try_show_text_document(&uri, &json!({ "position": position, "preserveFocus": false }), window, cx)?;
        Ok(Value::Null)
    }

    pub(crate) fn hide_host_editor(&mut self, args: &[Value], window: &mut Window, cx: &mut Context<Self>) -> HostResult {
        let Some(group) = self.host_editor_group(args.first().and_then(Value::as_str).unwrap_or_default()) else { return Ok(Value::Null) };
        self.focus_group(group, window, cx);
        let index = self.editors.active_index().expect("the group shows the editor");
        // shortcut: answers before a dirty editor's save prompt closes it, upstream awaits closeEditor; route through the forwarded requests if an extension awaits it.
        drop(self.close_editors(vec![index], window, cx));
        Ok(Value::Null)
    }

    /// Runs `run` with the host's text editor `args[0]` active: a group's active editor or a peek widget's editor.
    pub(crate) fn with_host_editor(&mut self, args: &[Value], run: impl FnOnce(&mut Self) -> HostResult) -> HostResult {
        let id = args.first().and_then(Value::as_str).unwrap_or_default();
        let group = self.host_editor_group(id);
        let peek = self.editors.peek_editors.iter().map(|peek| &peek.editor).find(|editor| snapshot_id(editor) == id).map(|editor| editor.model_id);
        let result = match (group, peek) {
            (Some(group), _) => self.with_group(group, run),
            (None, Some(peek)) => self.with_code_editor(peek, run),
            (None, None) => Err(serialized_error(&format!("Illegal argument: TextEditor({id})"))),
        };
        self.invalidate_shared_highlights();
        result
    }

    pub(crate) fn set_host_decorations(&mut self, key: &str, mut decorations: Vec<TextDecoration>, cx: &mut Context<Self>) -> HostResult {
        // shortcut: `display: none` of a type's `light` or `dark` object follows a theme kind switch at the next set.
        let dark = !self.theme.kind.is_light();
        let (stickiness, is_whole_line, hides_text) = self.editors.decoration_types.get(key).map(|decoration_type| (decoration_type.stickiness, decoration_type.style(false).is_whole_line, decoration_type.style(dark).hides_text)).unwrap_or_default();
        let editor = self.editors.active_mut().expect("with_host_editor made it active");
        // textModel.ts `_validateRangeRelaxedNoAllocations`: an extension's range is kept inside the model and ordered,
        // its UTF-16 columns as chars.
        let document = editor.document();
        let clamp = |position: Position| match document.lines.get(position.line) {
            Some(text) => Position::new(position.line, char_column(text, position.column)),
            None => {
                let last = document.lines.len() - 1;
                Position::new(last, document.lines[last].chars().count())
            }
        };
        for decoration in &mut decorations {
            let (start, end) = (clamp(decoration.start), clamp(decoration.end));
            (decoration.start, decoration.end) = (start.min(end), start.max(end));
            decoration.stickiness = stickiness;
            decoration.is_whole_line = is_whole_line;
            decoration.hides_text = hides_text;
        }
        drop(document);
        editor.text_decorations.retain(|decoration| decoration.key != key);
        editor.text_decorations.extend(decorations);
        editor.refresh_hidden_text();
        let injections = self.decoration_content_text(self.editors.active().expect("found above"));
        self.editors.active_mut().expect("found above").set_injected_text(InjectionOwner::DecorationContent, injections);
        // The editor draws its decorations: the parts that show it draw again, not the whole Workbench.
        self.notify_active_editor_parts(cx);
        Ok(Value::Null)
    }

    /// `BoundModelReferenceCollection`: models the host opened and no editor shows are disposed after 3 minutes.
    pub(crate) fn release_host_models(&mut self, cx: &mut Context<Self>) {
        let count = self.editors.models.len();
        let scm_inputs = self.scm_input_models();
        // A notebook cell's text model lives as long as its notebook, a playground snippet's as long as the playground.
        let playground_open = self.playground_open();
        let next_expiry = self.editors.release_models_except(Instant::now(), |model| {
            let scheme = model.document().scheme.clone();
            matches!(scheme.as_str(), crate::notebook::CELL_SCHEME | super::interactive::INPUT_SCHEME | super::comments::INPUT_SCHEME)
                || (playground_open && scheme == super::walkthrough_part::SNIPPET_SCHEME)
                || scm_inputs.iter().any(|(scheme, path)| model.document().is(scheme, path))
                || self.command_models.iter().any(|(scheme, path)| model.document().is(scheme, path))
        });
        if self.editors.models.len() != count {
            self.editors_changed(cx);
        }
        self.schedule_host_model_release(next_expiry, cx);
    }

    /// The `setTimeout` of `BoundModelReferenceCollection.add`: the models go when their reference expires, without
    /// waiting for the next host call.
    fn schedule_host_model_release(&mut self, next_expiry: Option<Instant>, cx: &mut Context<Self>) {
        let Some(next_expiry) = next_expiry else {
            self.host_model_release = None;
            return;
        };
        if self.host_model_release.as_ref().is_some_and(|(scheduled, _)| *scheduled == next_expiry) {
            return;
        }
        let task = cx.spawn(async move |workbench, cx| {
            cx.background_executor().timer(next_expiry.saturating_duration_since(Instant::now())).await;
            let _ = workbench.update(cx, |workbench, cx| {
                workbench.host_model_release = None;
                workbench.release_host_models(cx);
            });
        });
        self.host_model_release = Some((next_expiry, task));
    }

    /// textEditorService.ts `createTextEditor` and textModelResolverService.ts `createModelReference` use the
    /// same URI as mainThreadDocuments.ts. A text content provider alone does not give a scheme file semantics.
    fn has_document_file_system(&self, scheme: &str) -> bool {
        self.has_file_system_provider(scheme) || matches!(scheme, "vscode" | config::service::layout::LAYOUT_SETTINGS_SCHEME | exthost::main_thread_files::DEBUG_MEMORY_SCHEME)
    }

    fn normalized_editor_uri(&self, uri: &Value) -> Option<Value> {
        uri["scheme"].as_str().filter(|scheme| self.has_document_file_system(scheme))?;
        normalize_document_uri(uri)
    }

    /// `$tryOpenDocument`: the model of a file, of the bytes an extension's file system provider read
    /// (`provider_content` an array) or of a content provider's text (a string), opened without an editor and kept
    /// while the host references it. `options.encoding` decodes a new model, or a clean open one again.
    pub(crate) fn try_open_document(&mut self, uri: &Value, options: &Value, provider_content: &Value, ignore_path_case: bool, cx: &mut Context<Self>) -> HostResult {
        self.open_document_model(uri, options, provider_content, ignore_path_case, false, cx)
    }

    /// `try_open_document` for an extension's `openTextDocument` and `showTextDocument`, which reject a file that seems
    /// binary (textFileEditorModel.ts `acceptTextOnly`). The diff editors keep such a file open as text.
    pub(crate) fn try_open_text_document(&mut self, uri: &Value, options: &Value, provider_content: &Value, ignore_path_case: bool, cx: &mut Context<Self>) -> HostResult {
        let normalized = if provider_content.is_array() { normalize_document_uri(uri) } else { self.normalized_editor_uri(uri) };
        self.open_document_model(normalized.as_ref().unwrap_or(uri), options, provider_content, ignore_path_case, true, cx)
    }

    fn open_document_model(&mut self, uri: &Value, options: &Value, provider_content: &Value, ignore_path_case: bool, accept_text_only: bool, cx: &mut Context<Self>) -> HostResult {
        let (scheme, ref path) = uri_parts(uri)?;
        // uriIdentityService.ts `asCanonicalUri`: where the provider ignores path case, the casing opened first wins.
        if ignore_path_case {
            let (name, query) = split_query(scheme, path);
            let lowercase = name.to_string_lossy().to_lowercase();
            let first_casing = self.editors.all_editors().find_map(|model| {
                let document = model.document();
                if document.scheme != scheme || document.path == *path {
                    return None;
                }
                let (name, other_query) = split_query(scheme, &document.path);
                (other_query == query && name.to_string_lossy().to_lowercase() == lowercase).then(|| document.uri())
            });
            if let Some(uri) = first_casing {
                return self.open_document_model(&uri, options, provider_content, false, accept_text_only, cx);
            }
        }
        // `Path` compares `/ws//a` and `/ws/a` equal. extHostDocuments.ts looks up the exact URI sent by
        // HostSync, including the spelling of a model another entry point already opened. Content-only schemes
        // keep the URI their provider was given.
        let provider = provider_content.is_array() || self.has_document_file_system(scheme);
        let opened_uri = |document: &TextDocument| if provider { document.uri() } else { uri.clone() };
        let too_large = || cannot_open(scheme, path, TOO_LARGE_FOR_SYNCING);
        let binary = || {
            let detail = crate::nls::localize_key(Some("vs/workbench/services/textfile/browser/textFileService#fileBinaryError"), "File seems to be binary and cannot be opened as text");
            serialized_error(&format!("cannot open {}. Detail: {detail}", uri_string(scheme, path)))
        };
        let unreadable = |error: std::io::Error| serialized_error(&format!("cannot open {}. Detail: {}", uri_string(scheme, path), crate::nls::localize_args("vs/platform/files/common/fileService#err.read", "Unable to read file '{0}' ({1})", &[&path.to_string_lossy(), &error.to_string()])));
        let requested = options["encoding"].as_str();
        // Open Anyway gives one group a text model of its own, and a workspace edit can reach a placeholder's: neither is replaced.
        let is_placeholder = |editor: &OpenEditor| matches!(editor.document().open_error, Some(OpenError::Binary(_))) && !editor.is_dirty();
        let is_open = |placeholder: bool| self.editors.all_editors().any(|editor| editor.document().is(scheme, path) && is_placeholder(editor) == placeholder);
        if accept_text_only && is_open(true) && !is_open(false) {
            // `files_changed` leaves a placeholder alone: the file may be text by now.
            let bytes = self.read_bytes(scheme, path).map_err(unreadable)?;
            if encoding::detect(&bytes).seems_binary {
                return Err(binary());
            }
            let document = TextDocument::from_bytes(scheme, path, &bytes, requested, &self.languages, &self.settings.lock().unwrap());
            if document.too_large_for_syncing {
                return Err(too_large());
            }
            self.editors.resolve_placeholder(document);
            self.editors_changed(cx);
            cx.notify();
        }
        if let Some(model) = self.editors.model_mut(scheme, path) {
            if model.document().too_large_for_syncing {
                return Err(too_large());
            }
            model.text_model_mut().add_host_reference(Instant::now());
            let opened = opened_uri(&model.document());
            if let Some(requested) = requested {
                let provider_bytes = provider_content.is_array().then(|| serde_json::from_value(provider_content.clone()).expect("bytes from main_thread.rs"));
                self.set_model_encoding(&opened, scheme, path, requested, provider_bytes, cx)
                    .map_err(|detail| serialized_error(&format!("cannot open {}. Detail: {detail}", uri_string(scheme, path))))?;
            }
            return Ok(opened);
        }
        let document = match (scheme, provider_content) {
            (config::service::layout::LAYOUT_SETTINGS_SCHEME, _) => self.layout_settings_document(path).map_err(|error| serialized_error(&error))?,
            // The disk branch keeps the stat for the save conflict check, but only when it reads the provider's file: a
            // `vscode-userdata` path keeps its query, and on Windows its `/C:/...` form (`uri_parts`).
            (scheme, Value::Array(_)) if !on_disk(scheme) || Path::new(&crate::uri::fs_path("file", uri["authority"].as_str().unwrap_or_default(), uri["path"].as_str().unwrap_or_default())) != path => {
                let bytes: Vec<u8> = serde_json::from_value(provider_content.clone()).expect("bytes from main_thread.rs");
                if accept_text_only && encoding::detect(&bytes).seems_binary {
                    return Err(binary());
                }
                TextDocument::from_bytes(scheme, path, &bytes, requested, &self.languages, &self.settings.lock().unwrap())
            }
            (_, Value::String(text)) => TextDocument::from_text(scheme, path, text, encoding::UTF8.into(), None, &self.languages, &self.settings.lock().unwrap()),
            (scheme, _) if on_disk(scheme) => {
                let bytes = self.read_bytes(scheme, path).map_err(unreadable)?;
                if accept_text_only && encoding::detect(&bytes).seems_binary {
                    return Err(binary());
                }
                TextDocument::from_bytes(scheme, path, &bytes, requested, &self.languages, &self.settings.lock().unwrap())
            }
            // mainThreadDocuments.ts `_handleUntitledScheme`: an untitled model for the path, never over an existing file.
            ("untitled", _) if path.exists() => return Err(serialized_error(&format!("cannot open {}. Detail: file already exists", uri_string(scheme, path)))),
            ("untitled", _) => {
                let mut document = TextDocument::untitled(path, "", None, &self.languages, &self.settings.lock().unwrap());
                document.encoding = requested.map_or(document.encoding, str::to_string);
                document
            }
            ("vscode", _) => {
                let default_settings = self.preferences_content(path);
                let bytes = settings_file_system::read_file(&self.settings.lock().unwrap(), &resource(uri), default_settings)
                    .map_err(|error| serialized_error(&format!("cannot open {}. Detail: {error}", uri_string(scheme, path))))?;
                let text = String::from_utf8(bytes).expect("schemas and default settings are JSON text");
                TextDocument::from_text(scheme, path, &text, encoding::UTF8.into(), None, &self.languages, &self.settings.lock().unwrap())
            }
            // textModelResolverService.ts `ensureResolvedTextModelContent`: an inmemory resource resolves only to a model it has.
            ("inmemory", _) => {
                let uri = uri_string(scheme, path);
                return Err(serialized_error(&format!("cannot open {uri}. Detail: Unable to resolve text model content for resource {uri}")));
            }
            _ => return Err(serialized_error(&format!("cannot open {scheme}:{}. Detail: Unable to resolve resource {scheme}:{}", path.display(), path.display()))),
        };
        if document.too_large_for_syncing {
            return Err(too_large());
        }
        let index = self.editors.open_model(document);
        let model = &mut self.editors.models[index];
        let opened = opened_uri(&model.document());
        model.text_model_mut().add_host_reference(Instant::now());
        model.text_model_mut().associated_file = scheme == "untitled";
        self.editors_changed(cx);
        // `_handleUntitledScheme` ends in `_doCreateUntitled`, which marks the host's document dirty.
        if scheme == "untitled" {
            self.host.send("ExtHostDocuments", "$acceptDirtyStateChanged", vec![opened.clone(), json!(true)]);
        }
        Ok(opened)
    }

    /// editorExtensions.ts `registerModelAndPositionCommand`: `handler` runs with a model of its first argument, which
    /// `createModelReference` loads when none is open and holds until the result. A file is read off the main thread.
    pub(super) fn register_model_command(&mut self, id: impl Into<String>, handler: impl Fn(&mut Self, Vec<Value>, &mut Context<Self>) -> Outcome + 'static) {
        let handler = Rc::new(handler);
        self.commands.register(id, move |workbench, args, _, cx| {
            let Some((resource, (scheme, path))) = args.first().and_then(|uri| Some((uri.clone(), uri_parts(uri).ok()?))) else { return Outcome::error("Illegal argument") };
            if workbench.editors.model(scheme, &path).is_some() {
                return handler(workbench, args, cx);
            }
            let scheme = scheme.to_owned();
            let (sender, receiver) = futures::channel::oneshot::channel();
            let handler = handler.clone();
            let held = (scheme.clone(), path.clone());
            let hold = held.clone();
            let run = move |workbench: &mut Self, opened: HostResult, cx: &mut Context<Self>| {
                let outcome = match opened {
                    Ok(_) => handler(workbench, args, cx),
                    Err(error) => Outcome::Ready(Err(error)),
                };
                cx.spawn(async move |workbench, cx| {
                    let result = match outcome {
                        Outcome::Ready(result) => Ok(result),
                        Outcome::Pending(result) => result.await,
                    };
                    drop(result.map(|result| sender.send(result)));
                    let _ = workbench.update(cx, |workbench, cx| {
                        if let Some(index) = workbench.command_models.iter().position(|model| *model == held) {
                            workbench.command_models.swap_remove(index);
                        }
                        workbench.release_host_models(cx);
                    });
                })
                .detach();
            };
            if !on_disk(&scheme) {
                let content = workbench.needs_host_text(&resource).then(|| workbench.host.call("workbench", "resolveTextContent", vec![resource.clone()]));
                cx.spawn(async move |workbench, cx| {
                    let content = match content {
                        Some(content) => content.await.ok().and_then(Result::ok).unwrap_or_default(),
                        None => Value::Null,
                    };
                    let _ = workbench.update(cx, |workbench, cx| {
                        workbench.command_models.push(hold);
                        let opened = workbench.open_command_document(&resource, &scheme, &path, &content, cx);
                        run(workbench, opened, cx);
                    });
                })
                .detach();
                return Outcome::Pending(receiver);
            }
            let read = cx.background_spawn({
                let path = path.clone();
                async move { read_with_stat(&path) }
            });
            cx.spawn(async move |workbench, cx| {
                let read = read.await;
                let seen = read.as_ref().ok().and_then(|(stat, _)| *stat);
                let Ok(opened) = workbench.update(cx, |workbench, cx| {
                    workbench.command_models.push(hold);
                    workbench.open_read_model(&scheme, &path, read, cx)
                }) else {
                    return;
                };
                // The file may have changed since the read, when there was no model to reload.
                let changed = cx.background_spawn({
                    let path = path.clone();
                    async move { stat(&path).filter(|disk| Some(*disk) != seen).and_then(|_| read_with_stat(&path).ok()) }
                });
                let changed = changed.await;
                let _ = workbench.update(cx, |workbench, cx| {
                    let opened = opened.and_then(|opened| match changed {
                        Some(read) => workbench.update_read_model(&scheme, &path, seen, read, cx),
                        None => Ok(opened),
                    });
                    run(workbench, opened, cx);
                });
            })
            .detach();
            Outcome::Pending(receiver)
        });
    }

    /// `try_open_document` for a command, which holds the model itself.
    fn open_command_document(&mut self, resource: &Value, scheme: &str, path: &Path, content: &Value, cx: &mut Context<Self>) -> HostResult {
        // Another open may have made the model meanwhile.
        if self.editors.model(scheme, path).is_some() {
            return Ok(Value::Null);
        }
        let opened = self.try_open_document(resource, &Value::Null, content, false, cx)?;
        if let Some(model) = self.editors.model_mut(scheme, path) {
            model.text_model_mut().host_reference = None;
        }
        Ok(opened)
    }

    /// `try_open_document` for a file that was read already.
    fn open_read_model(&mut self, scheme: &str, path: &Path, read: std::io::Result<(Option<Stat>, Vec<u8>)>, cx: &mut Context<Self>) -> HostResult {
        // Another open may have made the model meanwhile.
        if self.editors.model(scheme, path).is_some() {
            return Ok(Value::Null);
        }
        let (stat, bytes) = read.map_err(|failed| cannot_open(scheme, path, &crate::nls::localize_args("vs/platform/files/common/fileService#err.read", "Unable to read file '{0}' ({1})", &[&path.to_string_lossy(), &failed.to_string()])))?;
        self.keep_stat(scheme, path, stat);
        let document = TextDocument::from_bytes(scheme, path, &bytes, None, &self.languages, &self.settings.lock().unwrap());
        if document.too_large_for_syncing {
            return Err(cannot_open(scheme, path, TOO_LARGE_FOR_SYNCING));
        }
        self.editors.open_model(document);
        self.editors_changed(cx);
        Ok(Value::Null)
    }

    /// `reload_model` with a file read again since `seen`, unless the model was edited or reloaded meanwhile.
    fn update_read_model(&mut self, scheme: &str, path: &Path, seen: Option<Stat>, (stat, bytes): (Option<Stat>, Vec<u8>), cx: &mut Context<Self>) -> HostResult {
        let reloaded = self.text_files.stats.get(&(scheme.to_owned(), path.to_path_buf())).copied() != seen;
        let Some(model) = self.editors.model(scheme, path).filter(|model| !reloaded && !model.is_dirty()) else { return Ok(Value::Null) };
        let text = encoding::decode(&bytes, &model.document().encoding);
        if crate::editor::too_large_for_syncing(&text) {
            return Err(cannot_open(scheme, path, TOO_LARGE_FOR_SYNCING));
        }
        self.update_model(scheme, path, &text, true, cx);
        self.keep_stat(scheme, path, stat);
        Ok(Value::Null)
    }

    /// `setEncoding(encoding, EncodingMode.Decode)` of an open model: an untitled model takes the encoding, a clean
    /// file model is read again in it (`forceResolveFromFile`) and takes the encoding the read settled on. A model of an
    /// extension's file system provider is decoded from `provider_bytes`, which the session thread read through it.
    pub(super) fn set_model_encoding(&mut self, uri: &Value, scheme: &str, path: &Path, requested: &str, provider_bytes: Option<Vec<u8>>, cx: &mut Context<Self>) -> Result<(), String> {
        let model = self.editors.model_mut(scheme, path).expect("the caller found the model");
        if model.document().encoding == requested {
            return Ok(());
        }
        if scheme == "untitled" {
            model.document_mut().encoding = requested.to_string();
            self.host.send("ExtHostDocuments", "$acceptEncodingChanged", vec![uri.clone(), json!(requested)]);
            return Ok(());
        }
        if model.is_dirty() {
            return Err("Cannot re-open a dirty text document with different encoding. Save it first.".into());
        }
        // Before the read, as `read_bytes`.
        let stat = on_disk(scheme).then(|| super::text_files::stat(path)).flatten();
        let bytes = match on_disk(scheme) {
            true => Some(std::fs::read(path).map_err(|error| crate::nls::localize_args("vs/platform/files/common/fileService#err.read", "Unable to read file '{0}' ({1})", &[&path.to_string_lossy(), &error.to_string()]))?),
            false => provider_bytes,
        };
        if let Some(stat) = stat {
            self.text_files.stats.insert((scheme.to_string(), path.to_path_buf()), stat);
        }
        let settings = self.settings.lock().unwrap();
        let resource = on_disk(scheme).then_some(path);
        let detected = bytes.as_deref().and_then(|bytes| crate::encoding_guess::detect(bytes, &settings, resource, false));
        let language = model.document().language_id.clone();
        let resolved = encoding::read_encoding(&settings, &Overrides { resource, override_identifier: Some(&language) }, Some(requested), detected.as_deref());
        drop(settings);
        if model.document().encoding != resolved {
            model.document_mut().encoding = resolved.clone();
            self.host.send("ExtHostDocuments", "$acceptEncodingChanged", vec![uri.clone(), json!(resolved)]);
        }
        if let Some(bytes) = bytes {
            self.replace_model_text(scheme, path, encoding::decode(&bytes, &resolved), true, cx);
        }
        Ok(())
    }

    /// `PreferencesService.getDefaultSettingsContent` for the extension host's `vscode://defaultsettings` reads; null
    /// for any other resource.
    pub(crate) fn default_settings_content(&self, uri: &Value) -> Value {
        uri_parts(uri).ok().and_then(|(_, path)| self.preferences_content(&path)).map_or(Value::Null, Value::String)
    }

    /// textFileService.ts `resolveDecoding`, `validateDetectedEncoding` and `resolveEncoding`, which the extension host
    /// asks for `workspace.decode` and `workspace.encode`. Settings are read for the open model's language, else the
    /// language of the path (textResourceConfiguration.ts `getLanguage`).
    pub(crate) fn resolve_text_file_encoding(&self, method: &str, uri: &Value, second: &Value, third: &Value) -> Value {
        let parts = uri_parts(uri).ok();
        let settings = self.settings.lock().unwrap();
        let language = parts.as_ref().and_then(|(scheme, path)| match self.editors.model(scheme, path) {
            Some(model) => Some(model.document().language_id.clone()),
            None => crate::editor::language_of_path(scheme, path, &self.languages, &settings),
        });
        let resource = parts.as_ref().filter(|(scheme, _)| *scheme == "file").map(|(_, path)| path.as_path());
        let overrides = Overrides { resource, override_identifier: language.as_deref() };
        let setting = |key| settings.get_value(Some(key), &overrides).unwrap_or(Value::Null);
        match method {
            "$resolveDecoding" => json!({
                "preferredEncoding": encoding::read_encoding(&settings, &overrides, second["encoding"].as_str(), None),
                "guessEncoding": setting("files.autoGuessEncoding"),
                "candidateGuessEncodings": setting("files.candidateGuessEncodings"),
            }),
            "$validateDetectedEncoding" => json!(encoding::read_encoding(&settings, &overrides, third["encoding"].as_str(), second.as_str())),
            _ => {
                let (encoding, add_bom) = encoding::write_encoding(&settings, &overrides, second["encoding"].as_str());
                json!({ "encoding": encoding, "addBOM": add_bom })
            }
        }
    }

    /// mainThreadLanguages.ts `$changeLanguage`: a registered language for the model, opened when needed.
    pub(crate) fn change_host_language(&mut self, uri: &Value, language_id: &Value, cx: &mut Context<Self>) -> HostResult {
        let language_id = language_id.as_str().unwrap_or_default();
        if !self.languages.is_registered(language_id) {
            return Err(serialized_error(&format!("Unknown language id: {language_id}")));
        }
        let (scheme, ref path) = uri_parts(uri)?;
        if self.editors.model(scheme, path).is_none() {
            self.try_open_document(uri, &Value::Null, &Value::Null, false, cx)?;
        }
        self.text_files.preferred_languages.insert((scheme.to_string(), path.clone()));
        self.set_model_language(scheme, path, language_id, cx);
        Ok(Value::Null)
    }

    /// mainThreadLanguages.ts `$tokensAtPosition`: the standard type and range of the token at the position, none
    /// for a model that is not open.
    pub(crate) fn tokens_at_position(&self, scheme: &str, path: &Path, position: &Value) -> Value {
        let Some(editor) = self.editors.model(scheme, path) else { return Value::Null };
        let document = editor.document();
        let line_number = position["lineNumber"].as_u64().unwrap_or(1) as usize;
        let Some(line) = document.lines.get(line_number.saturating_sub(1)) else { return Value::Null };
        let index = line_number - 1;
        let column = crate::editor::char_column(line, (position["column"].as_u64().unwrap_or(1) as usize).saturating_sub(1));
        let offset = line.char_indices().nth(column).map_or(line.len(), |(offset, _)| offset);
        let mut start = 0;
        for (end, token_type, _) in document.tokens.line_tokens(&document.lines, index) {
            if end > offset || end >= line.len() {
                let utf16 = |byte: usize| line[..byte.min(line.len())].encode_utf16().count() + 1;
                return json!({ "type": token_type as u8, "range": { "startLineNumber": line_number, "startColumn": utf16(start), "endLineNumber": line_number, "endColumn": utf16(end) } });
            }
            start = end;
        }
        Value::Null
    }

    /// `$computeFullSyntaxHighlighting`: the source's TextMate tokens in the language (by id or name) as UTF-16 lengths
    /// with their theme foreground index and font style, a 1-long token per newline, and the theme's color map.
    pub(crate) fn full_syntax_highlighting(&self, source: &str, language: &str) -> Value {
        let color_map: Vec<String> = self.theme.tokens.color_map().iter().map(|color| css_hex_alpha(color)).collect();
        let language = if self.languages.is_registered(language) { Some(language) } else { self.languages.id_by_name(language) };
        let Some(grammar) = language.and_then(|language| self.languages.grammars.grammar(language)) else {
            let tokens = if source.is_empty() { json!([]) } else { json!([{ "length": source.encode_utf16().count(), "foreground": 0, "fontStyle": 0 }]) };
            return json!({ "tokens": tokens, "colorMap": color_map });
        };
        let mut tokens: Vec<Value> = Vec::new();
        let mut state = None;
        let lines: Vec<&str> = source.split('\n').collect();
        for (index, line) in lines.iter().enumerate() {
            let Ok((line_tokens, next)) = grammar.tokenize_line(line, state.as_ref()) else { break };
            state = Some(next);
            // tokenizeLine2 emits a token where the metadata changes, so neighbors with one style are one token.
            let mut runs: Vec<(usize, usize, i32)> = Vec::new();
            for token in &line_tokens {
                let style = self.theme.tokens.style(&token.scopes);
                let font_style = style.font_style.max(0);
                let length = line[token.start.min(line.len())..token.end.min(line.len())].encode_utf16().count();
                match runs.last_mut() {
                    Some(last) if last.1 == style.foreground && last.2 == font_style => last.0 += length,
                    _ => runs.push((length, style.foreground, font_style)),
                }
            }
            tokens.extend(runs.into_iter().filter(|run| run.0 > 0).map(|(length, foreground, font_style)| json!({ "length": length, "foreground": foreground, "fontStyle": font_style })));
            if index + 1 < lines.len() {
                tokens.push(json!({ "length": 1, "foreground": 0, "fontStyle": 0 }));
            }
        }
        json!({ "tokens": tokens, "colorMap": color_map })
    }

    /// `$tryCreateDocument`: a new untitled model named `Untitled-<n>` with the first free n.
    pub(crate) fn try_create_document(&mut self, options: &Value, cx: &mut Context<Self>) -> HostResult {
        let path = (1..).map(|n| PathBuf::from(format!("Untitled-{n}"))).find(|path| self.editors.model("untitled", path).is_none()).expect("a free name");
        let content = options["content"].as_str().unwrap_or_default();
        let language = self.untitled_language(options["language"].as_str().map(str::to_string));
        let mut document = TextDocument::untitled(&path, content, language.as_deref(), &self.languages, &self.settings.lock().unwrap());
        document.encoding = options["encoding"].as_str().map_or(document.encoding, str::to_string);
        let uri = document.uri();
        let index = self.editors.open_model(document);
        self.editors.models[index].text_model_mut().add_host_reference(Instant::now());
        self.editors_changed(cx);
        // mainThreadDocuments.ts `_doCreateUntitled` tells the host the new document is dirty, whatever the model says.
        self.host.send("ExtHostDocuments", "$acceptDirtyStateChanged", vec![uri.clone(), json!(true)]);
        Ok(uri)
    }

    /// `$onVirtualDocumentChange`: a content provider's new text replaces the model's through `computeMoreMinimalEdits`,
    /// so the change events carry only the changed chars.
    pub(crate) fn virtual_document_change(&mut self, uri: &Value, value: &Value, cx: &mut Context<Self>) -> HostResult {
        let (scheme, ref path) = uri_parts(uri)?;
        let Some(model) = self.editors.model(scheme, path) else { return Ok(Value::Null) };
        let document = model.document();
        let whole = vec![(Position::new(0, 0), document_end(&document.lines), value.as_str().unwrap_or_default().to_string())];
        let edits = super::format::more_minimal_edits(&document.lines, whole).into_iter().map(|(start, end, text)| (start, end, text, false)).collect();
        drop(document);
        self.apply_model_edits(scheme, path, edits, true, cx);
        Ok(Value::Null)
    }

    /// New text for a model in one edit, after which the model is clean with `clean`: a content provider's model is
    /// no text file model, and a file read again matches the disk.
    pub(super) fn replace_model_text(&mut self, scheme: &str, path: &Path, text: String, clean: bool, cx: &mut Context<Self>) {
        let end = document_end(&self.editors.model(scheme, path).expect("the caller found the model").document().lines);
        self.apply_model_edits(scheme, path, vec![(Position::new(0, 0), end, text, false)], clean, cx);
    }

    fn apply_model_edits(&mut self, scheme: &str, path: &Path, edits: Vec<(Position, Position, String, bool)>, clean: bool, cx: &mut Context<Self>) {
        let model = self.editors.model_mut(scheme, path).expect("the caller found the model");
        let change = model.execute_edits(edits, None, EditReason::ApplyEdits);
        if clean {
            model.mark_saved();
        }
        if let Some(change) = change {
            self.model_content_changed(Some(change), crate::workbench::model_events::Cursor::model_change(), cx);
        }
    }

    /// `$trySaveDocument`: `textFileService.save`, true once the model is saved, after its dialogs; a clean model is not
    /// written. extension_host_restart.rs `serve_main_thread_requests` awaits the answer.
    pub(crate) fn try_save_document(&mut self, uri: &Value, cx: &mut Context<Self>) -> Result<futures::channel::oneshot::Receiver<bool>, Value> {
        let (scheme, ref path) = uri_parts(uri)?;
        let Some(model) = self.editors.model_mut(scheme, path) else { return Ok(saved_already(false)) };
        // textFileService.ts `save`: an untitled model saves as its associated file, or as the path the save dialog picks.
        if scheme == "untitled" && model.text_model().associated_file && (self.skip_dialogs || !path.exists()) {
            return Ok(saved_already(self.do_save_as(scheme, path, path.clone(), Default::default(), cx)));
        }
        Ok(self.save_model(scheme.to_string(), path.clone(), SaveReason::Explicit, cx))
    }

    /// First half of `$trySaveDocument` through a provider: false without a model, true when clean, else the bytes to write.
    pub(crate) fn provider_save_bytes(&mut self, uri: &Value, cx: &mut Context<Self>) -> HostResult {
        let (scheme, ref path) = uri_parts(uri)?;
        match self.editors.model(scheme, path) {
            None => return Ok(json!(false)),
            Some(model) if !model.is_dirty() => return Ok(json!(true)),
            Some(_) => self.run_save_participants(scheme, path, SaveReason::Explicit, super::text_input::SavePhase::All, cx),
        }
        Ok(json!(self.editors.model(scheme, path).expect("participants keep the model").saved_bytes()))
    }

    /// Second half: the provider wrote the bytes, so the model is clean.
    pub(crate) fn provider_saved(&mut self, uri: &Value, cx: &mut Context<Self>) -> HostResult {
        let (scheme, ref path) = uri_parts(uri)?;
        let Some(model) = self.editors.model_mut(scheme, path) else { return Ok(json!(false)) };
        model.mark_saved();
        // The next save compares with the version the provider wrote.
        if let Some(stat) = on_disk(scheme).then(|| super::text_files::stat(path)).flatten() {
            self.text_files.stats.insert((scheme.to_string(), path.to_path_buf()), stat);
        }
        let model = self.editors.model(scheme, path).expect("just saved");
        self.host.send_saved(&self.editors, model, true);
        cx.notify();
        Ok(json!(true))
    }

    /// mainThreadEditors.ts `$tryShowTextDocument` supplies `EditorActivation.RESTORE` for `preserveFocus`.
    /// Without it, editorGroupFinder.ts `findGroup` can activate the column named by `_workbench.open`.
    pub(crate) fn host_show_text_document(&mut self, uri: &Value, mut options: Value, window: &mut Window, cx: &mut Context<Self>) -> HostResult {
        if options["preserveFocus"] == true {
            options["activation"] = json!(ACTIVATION_RESTORE);
        }
        self.try_show_text_document(uri, &options, window, cx)
    }

    /// editorGroupView.ts `doShowEditor`: restore the target without activating its group. Even a failed open
    /// can already have switched groups. Publish the editor changes only after restoring the group and part.
    pub(crate) fn try_show_text_document(&mut self, uri: &Value, options: &Value, window: &mut Window, cx: &mut Context<Self>) -> HostResult {
        let shown = if options["activation"] == ACTIVATION_RESTORE {
            let active = self.editors.id;
            self.show_preserving_group(cx, |workbench, cx| {
                let shown = workbench.open_text_editor(uri, options, window, cx)?;
                // snippetController2.ts listens to its own editor, but the suggest widget belongs to the active one.
                if shown.group != active && shown.moved {
                    let _ = workbench.update_snippet_session();
                }
                Ok(shown)
            })
        } else {
            self.open_text_editor(uri, options, window, cx)
        }?;
        let active = shown.group == self.editors.id;
        // notebookEditorWidget.ts uses setSelection. editorOptions.ts defaults to TextEditorSelectionSource.NAVIGATION.
        let source = if shown.notebook.is_some() { "api" } else { options["selectionSource"].as_str().unwrap_or("code.navigation") };
        if active {
            self.marked_text = None;
            // historyService.ts hears the selection before the active editor changes, so a jump records its origin.
            if shown.moved || !shown.at_start && self.navigation_editor_changed() {
                self.record_opened_selection(crate::navigation::Reason::of_source(source));
            }
        }
        self.editors_changed(cx);
        if let Some(key) = &shown.notebook {
            self.update_notebook_cell_status_bars(key, cx);
        }
        if active {
            if shown.moved {
                self.cursor_position_changed(Cursor { moved: true, source, reveal: Reveal::Nothing }, cx);
            }
            if shown.scrolled {
                self.editor_scrolled(cx);
            }
        } else if let Some((editor, viewport)) = self.editors.group_active(shown.group) {
            // mainThreadEditor.ts observes each editor. The active editor's history, scrollbars and other
            // listeners must not receive the background selection or scroll.
            if shown.moved {
                self.host.send_selection(editor, source);
            }
            if shown.scrolled {
                self.host.send_editor_visible_ranges(editor, viewport);
            }
        }
        Ok(json!(shown.id))
    }

    /// Open the tab and apply the selection while the target group's editor and viewport are in the fields.
    fn open_text_editor(&mut self, uri: &Value, options: &Value, window: &mut Window, cx: &mut Context<Self>) -> Result<ShownTextEditor, Value> {
        let notebook = if uri["scheme"] == crate::notebook::CELL_SCHEME { self.show_notebook_of_cell(uri, options, window, cx) } else { None };
        if notebook.is_none() {
            self.open_text_document_tab(uri, options, window, cx)?;
            if options["preserveFocus"] != true {
                window.focus(&self.editor_focus, cx);
            }
        }
        // mainThreadEditors.ts returns the composite's active code editor at the time of opening.
        let mut shown = ShownTextEditor { group: self.editors.id, id: None, notebook, moved: false, scrolled: false, at_start: true };
        let Some(editor) = self.editors.active().filter(|editor| shown.notebook.is_none() || editor.document().scheme == crate::notebook::CELL_SCHEME) else { return Ok(shown) };
        shown.id = Some(snapshot_id(editor));
        let surrounding = self.surrounding_lines(editor);
        if !options["selection"].is_null() {
            // The previous viewport can belong to a different language. Use the revealed editor's margins.
            let mut viewport = self.editors.viewport;
            (viewport.sticky_scroll_lines, viewport.surrounding_lines) = (self.sticky_scroll_lines(editor), surrounding);
            let editor = self.editors.active_mut().expect("just shown");
            let (start, end) = selection_range(editor, &options["selection"]);
            let before = (editor.selections.clone(), editor.scroll);
            editor.move_to(start, false);
            editor.move_to(end, true);
            shown.moved = editor.selections != before.0;
            shown.at_start = end == Position::new(0, 0);
            // editorOptions.ts `applyTextEditorOptions`, notebookEditorWidget.ts `setOptions`.
            let reveal = match options["selectionRevealType"].as_u64() {
                _ if shown.notebook.is_some() => VerticalReveal::CenterIfOutsideViewport,
                Some(1) => VerticalReveal::CenterIfOutsideViewport,
                Some(2) => VerticalReveal::NearTop,
                Some(3) => VerticalReveal::NearTopIfOutsideViewport,
                _ => VerticalReveal::Center,
            };
            editor.reveal_range(start, end, reveal, viewport);
            shown.scrolled = editor.scroll != before.1;
        }
        // A background reveal can arrive before another layout. Store the language setting with
        // this group before show_preserving_group restores the active one.
        self.editors.viewport.surrounding_lines = surrounding;
        Ok(shown)
    }

    /// Open the text model in the requested group, preview unless pinned.
    fn open_text_document_tab(&mut self, uri: &Value, options: &Value, window: &mut Window, cx: &mut Context<Self>) -> Result<(), Value> {
        let normalized = self.normalized_editor_uri(uri);
        let uri = normalized.as_ref().unwrap_or(uri);
        let (scheme, ref path) = uri_parts(uri)?;
        let matches = |editor: &OpenEditor| editor.document().matches_tab_resource(scheme, path);
        let position = &options["position"];
        let mut add_column = None;
        if !self.enter_requested_modal_group(position, window, cx) {
            self.leave_panel_group();
            if let Some(column) = position.as_i64().filter(|column| *column >= 0 || *column == -2) {
                match self.existing_column(column, Some((scheme, path))) {
                    Some(group) => self.activate_group(group),
                    None => add_column = Some(column),
                }
            } else if let Some(group) = self.reveal_group(options, matches) {
                self.activate_group(group);
            } else {
                self.enter_modal_group_for_all(window, cx);
                // As in `leave_locked_group`, prefer an unlocked group to creating one beside the locked group.
                if self.editors.locked.contains(&self.editors.id) && !self.editors.editors.iter().any(matches) {
                    if let Some(group) = self.editors.group_ids_mru().into_iter().find(|group| self.part_of_group(*group).is_some() && !self.editors.locked.contains(group)) {
                        self.activate_group(group);
                    } else {
                        add_column = Some(super::webview_panels::SIDE_GROUP);
                    }
                }
            }
        }
        let pinned = options["pinned"] == json!(true);
        if add_column.is_none() && let Some(index) = self.editors.editors.iter().position(matches) {
            self.editors.activate(index);
            if pinned {
                self.editors.pin(index);
            }
            return Ok(());
        }
        // Adding a column changes the split sizes and exits maximization. Wait until the model is available
        // so a failed show leaves the old layout intact.
        let model = if let Some(index) = self.editors.models.iter().position(matches) {
            index
        } else if scheme == config::service::layout::LAYOUT_SETTINGS_SCHEME {
            let document = self.layout_settings_document(path).map_err(|error| serialized_error(&error))?;
            self.editors.open_model(document)
        } else if on_disk(scheme) {
            let document = self.read_document(scheme, path).map_err(|error| serialized_error(&crate::nls::localize_args("vs/platform/files/common/fileService#err.read", "Unable to read file '{0}' ({1})", &[&path.to_string_lossy(), &error.to_string()])))?;
            self.editors.open_model(document)
        } else {
            return Err(serialized_error(&format!("Unable to resolve resource {scheme}:{}", path.display())));
        };
        if let Some(column) = add_column {
            self.add_column(column);
        }
        // editorGroupView.ts pins a dirty editor when it opens.
        let preview = !pinned && !self.editors.models[model].is_dirty();
        self.editors.show_model(model, preview);
        Ok(())
    }

    /// editorCommands.ts `_workbench.open`: a resource in the editor group, a web link in the browser.
    /// `api_open_editor` of a resource no model holds yet and no file is: its text comes from the extension host's
    /// content or file system provider first (textFileEditorModel.ts reads through `fileService`).
    pub(super) fn api_open_editor_resolving(&mut self, args: Vec<Value>, window: &mut Window, cx: &mut Context<Self>) -> Outcome {
        if !self.needs_host_text(args.first().unwrap_or(&Value::Null)) {
            return Outcome::Ready(self.api_open_editor(&args, window, cx));
        }
        let (sender, receiver) = futures::channel::oneshot::channel();
        let resource = args[0].clone();
        self.with_host_text(resource, window, cx, move |workbench, window, cx| drop(sender.send(workbench.api_open_editor(&args, window, cx))));
        Outcome::Pending(receiver)
    }

    /// Whether `try_show_text_document` needs the resource's text from the extension host first: no model holds it,
    /// and it is not a file, an untitled document or the layout settings, which the workbench reads itself.
    pub(super) fn needs_host_text(&self, resource: &Value) -> bool {
        match uri_parts(resource) {
            Ok((scheme, path)) => !matches!(scheme, "file" | "untitled" | "command" | crate::notebook::CELL_SCHEME | config::service::layout::LAYOUT_SETTINGS_SCHEME) && !on_disk(scheme) && self.editors.model(scheme, &path).is_none(),
            Err(_) => false,
        }
    }

    /// `ITextModelService.createModelReference` before `then`: a resource that `needs_host_text` gets its model from
    /// the scheme's content provider, else its file system provider, on the session thread (rscode#1150). A resource
    /// the workbench resolves itself runs `then` now. A provider that fails leaves no model, so `then` shows the error
    /// `try_show_text_document` gives for it.
    pub(super) fn with_host_text(&mut self, resource: Value, window: &mut Window, cx: &mut Context<Self>, then: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static) {
        let resource = self.normalized_editor_uri(&resource).unwrap_or(resource);
        if !self.needs_host_text(&resource) {
            return then(self, window, cx);
        }
        let content = self.host.call("workbench", "resolveTextContent", vec![resource.clone()]);
        cx.spawn_in(window, async move |workbench, cx| {
            let content = content.await.ok().and_then(Result::ok);
            workbench
                .update_in(cx, |workbench, window, cx| {
                    // The read may have activated a file system provider, or another open made the model meanwhile.
                    if let Some(content) = content {
                        let normalized = if content.is_array() { normalize_document_uri(&resource) } else { None };
                        let resource = normalized.as_ref().unwrap_or(&resource);
                        if workbench.needs_host_text(resource)
                            && let Err(error) = workbench.try_open_document(resource, &Value::Null, &content, false, cx)
                        {
                            eprintln!("[Text Model] cannot open {resource}: {error}");
                        }
                    }
                    then(workbench, window, cx);
                })
                .ok();
        })
        .detach();
    }

    pub(super) fn api_open_editor(&mut self, args: &[Value], window: &mut Window, cx: &mut Context<Self>) -> HostResult {
        let resource = args.first().unwrap_or(&Value::Null);
        if let Some(link) = resource.as_str() {
            // extHostApiCommands.ts lets only http and https strings through; the opener service shows them in the browser.
            if !matches!(link.split(':').next(), Some("http" | "https")) {
                return Err(serialized_error(&crate::nls::localize_args("vs/workbench/browser/parts/editor/editorPanes#editorOpenErrorDialog", "Unable to open '{0}'", &[link])));
            }
            drop(self.open_link(super::opener::Target::Text(link.to_owned()), super::opener::OpenOptions::default(), window, cx));
            return Ok(Value::Null);
        }
        let (scheme, _) = uri_parts(resource)?;
        match scheme {
            // "do not allow to execute commands from here"
            "command" => return Ok(Value::Null),
            // An untitled resource with a path opens as an untitled editor saved to that file.
            "untitled" => drop(self.try_open_document(resource, &Value::Null, &Value::Null, false, cx)?),
            _ => {}
        }
        let column_and_options = args.get(1).unwrap_or(&Value::Null);
        let mut options = column_and_options[1].clone();
        // `_workbench.open` and `_workbench.openWith` carry the column in the options already.
        if (options.is_object() || options.is_null()) && options["position"].is_null() {
            options["position"] = column_and_options[0].clone();
        }
        self.try_show_text_document(resource, &options, window, cx)?;
        Ok(Value::Null)
    }

    /// `setSelections`: one cursor per selection, the first the primary one; nothing scrolls.
    pub(crate) fn set_host_selections(&mut self, selections: &Value, cx: &mut Context<Self>) -> HostResult {
        let editor = self.editors.active_mut().expect("with_host_editor made it active");
        let selections: Vec<Selection> = selections
            .as_array()
            .into_iter()
            .flatten()
            .map(|selection| Selection {
                anchor: position(editor, &selection["selectionStartLineNumber"], &selection["selectionStartColumn"]),
                head: position(editor, &selection["positionLineNumber"], &selection["positionColumn"]),
            })
            .collect();
        if selections.is_empty() {
            return Ok(Value::Null);
        }
        editor.set_selections(selections);
        self.editor_cursor_changed(Cursor { moved: true, source: "api", reveal: Reveal::Nothing }, cx);
        Ok(Value::Null)
    }

    /// mainThreadEditor.ts `revealRange`: `TextEditorRevealType` Default, InCenter, InCenterIfOutsideViewport, AtTop.
    pub(crate) fn reveal_host_range(&mut self, range_value: &Value, reveal_type: &Value, cx: &mut Context<Self>) -> HostResult {
        let reveal = match reveal_type.as_u64() {
            Some(1) => VerticalReveal::Center,
            Some(2) => VerticalReveal::CenterIfOutsideViewport,
            Some(3) => VerticalReveal::Top,
            _ => VerticalReveal::Simple,
        };
        // A background group or peek may not have laid out since its options changed.
        self.refresh_surrounding_lines();
        // mainThreadEditor.ts `_revealRange` scrolls with `ScrollType.Smooth`.
        let scrolled = self.scroll_smoothly(cx, |editor, viewport| {
            let (start, end) = range(editor, range_value);
            editor.reveal_range(start, end, reveal, viewport);
        });
        if scrolled {
            self.editor_scrolled(cx);
        }
        Ok(Value::Null)
    }

    /// mainThreadEditor.ts `setConfiguration`: `_setIndentConfiguration` (tab size, indent size and spaces, or "auto" to
    /// detect them again from the text), then the code editor's `cursorStyle` and `lineNumbers`.
    pub(crate) fn set_host_options(&mut self, options: &Value, cx: &mut Context<Self>) -> HostResult {
        let editor = self.editors.active_mut().expect("with_host_editor made it active");
        if options["tabSize"] == json!("auto") || options["insertSpaces"] == json!("auto") {
            let created = creation_options(&self.settings.lock().unwrap().configuration, &editor.document().path, &editor.document().language_id);
            let insert_spaces = options["insertSpaces"].as_bool().unwrap_or(created.insert_spaces);
            let tab_size = options["tabSize"].as_u64().map_or(created.tab_size, |size| size as usize);
            editor.detect_indentation(insert_spaces, tab_size);
        } else {
            let mut indentation = editor.document().indentation;
            if let Some(insert_spaces) = options["insertSpaces"].as_bool() {
                indentation.insert_spaces = insert_spaces;
            }
            if let Some(tab_size) = options["tabSize"].as_u64() {
                indentation.tab_size = tab_size as usize;
            }
            match &options["indentSize"] {
                Value::Number(size) => indentation.indent_size = size.as_u64().map(|size| size as usize),
                Value::String(size) if size == "tabSize" => indentation.indent_size = None,
                _ => {}
            }
            editor.set_indentation(indentation);
        }
        // `cursorStyleToString`
        match options["cursorStyle"].as_u64() {
            Some(1) => editor.cursor_style_override = Some("line"),
            Some(2) => editor.cursor_style_override = Some("block"),
            Some(3) => editor.cursor_style_override = Some("underline"),
            Some(4) => editor.cursor_style_override = Some("line-thin"),
            Some(5) => editor.cursor_style_override = Some("block-outline"),
            Some(6) => editor.cursor_style_override = Some("underline-thin"),
            _ => {}
        }
        if !options["lineNumbers"].is_null() {
            editor.line_numbers_override = Some(match options["lineNumbers"].as_u64() {
                Some(1) => "on",
                Some(2) => "relative",
                Some(3) => "interval",
                _ => "off",
            });
        }
        let editor = self.editors.active().expect("with_host_editor made it active");
        let options = self.host_editor_options(editor);
        // The editor draws the cursor style and the line numbers, the status bar the indentation.
        if self.host.send_options(editor, options) {
            self.notify_active_editor_parts(cx);
        }
        Ok(Value::Null)
    }

    /// mainThreadEditor.ts `applyEdits`: false when the model moved past the host's version.
    pub(crate) fn apply_host_edits(&mut self, version: &Value, edits: &Value, options: &Value, cx: &mut Context<Self>) -> HostResult {
        let editor = self.editors.active_mut().expect("with_host_editor made it active");
        if version.as_u64() != Some(editor.text_model().version_id.into()) {
            return Ok(json!(false));
        }
        if let Some(eol_change) = options["setEndOfLine"].as_u64().and_then(|sequence| editor.push_eol(sequence)) {
            self.editor_content_changed(Some(eol_change), Cursor::model_change(), cx);
        }
        let editor = self.editors.active_mut().expect("with_host_editor made it active");
        let edits = edits
            .as_array()
            .into_iter()
            .flatten()
            .map(|edit| {
                let (start, end) = range(editor, &edit["range"]);
                (start, end, edit["text"].as_str().unwrap_or_default().to_string(), edit["forceMoveMarkers"] == json!(true))
            })
            .collect();
        if options["undoStopBefore"] == json!(true) {
            editor.push_undo_stop();
        }
        let change = editor.execute_edits(edits, None, EditReason::Unknown("MainThreadTextEditor"));
        if options["undoStopAfter"] == json!(true) {
            editor.push_undo_stop();
        }
        if change.is_some() {
            self.editor_content_changed(change, Cursor { moved: true, source: "MainThreadTextEditor", reveal: Reveal::All }, cx);
        }
        Ok(json!(true))
    }

    /// mainThreadEditor.ts `insertSnippet`: the snippet replaces every range, and each copy's first tab stop is selected.
    pub(crate) fn insert_host_snippet(&mut self, version: &Value, template: &Value, ranges: &Value, options: &Value, window: &mut Window, cx: &mut Context<Self>) -> HostResult {
        let clipboard = cx.read_from_clipboard().and_then(|item| item.text());
        let editor = self.editors.active_mut().expect("with_host_editor made it active");
        if version.as_u64() != Some(editor.text_model().version_id.into()) {
            return Ok(json!(false));
        }
        window.focus(&self.editor_focus, cx);
        let mut ranges: Vec<(Position, Position)> = ranges.as_array().into_iter().flatten().map(|value| range(editor, value)).collect();
        if ranges.is_empty() {
            ranges = editor.selections.iter().map(|selection| (selection.start(), selection.end())).collect();
        }
        let template = template.as_str().unwrap_or_default();
        let keep_whitespace = options["keepWhitespace"] == json!(true);
        let snippets: Vec<_> = ranges.into_iter().map(|(start, end)| (start, end, template, keep_whitespace)).collect();
        let insert = SnippetInsert { snippets: &snippets, clipboard: clipboard.as_deref(), undo_stop_before: options["undoStopBefore"] == json!(true), undo_stop_after: options["undoStopAfter"] == json!(true), reason: "snippet" };
        self.insert_snippets(insert, cx);
        Ok(json!(true))
    }
}

/// `SnippetSession`: each template, with whitespace adjusted unless kept, replaces its range; the selections are
/// each copy's first tab stop. The expanded templates come back in the order given.
pub(super) fn snippet_edits(editor: &OpenEditor, languages: &Languages, workspace: Option<&Workspace>, snippets: &[(Position, Position, &str, bool)], clipboard: Option<&str>) -> (Vec<(Position, Position, String, bool)>, Vec<Selection>, Vec<SnippetText>) {
    let mut cursor_edits = Vec::new();
    let mut texts = Vec::new();
    let now = chrono::Local::now();
    let TextDocument { scheme, path, .. } = &*editor.document();
    let path = split_query(scheme, split_fragment(scheme, path).0).0;
    for (cursor_index, &(start, end, template, keep_whitespace)) in snippets.iter().enumerate() {
        let line_indent: String = editor.document().lines[start.line].chars().take(start.column).take_while(|c| *c == ' ' || *c == '\t').collect();
        let snippet = expand_snippet(template, &line_indent, !keep_whitespace, editor.document().indentation, |name| {
            snippet_variable(name, editor, path, languages, start, end, clipboard).or_else(|| {
                let comments = editor.comments_at(languages, start.line, start.column);
                SnippetVariables { path: Some(path), comments, cursor_index, workspace, now }.resolve(name)
            })
        });
        let prefix = |chars: usize| snippet.text.chars().take(chars).collect::<String>();
        let selection = Selection { anchor: end_of(start, &prefix(snippet.selection.start)), head: end_of(start, &prefix(snippet.selection.end)) };
        cursor_edits.push(CursorEdit::new(vec![Replace::new(start, end, snippet.text.clone())], selection));
        texts.push(snippet);
    }
    let before: Vec<Selection> = snippets.iter().map(|&(start, end, _, _)| Selection { anchor: start, head: end }).collect();
    let selections = selections_after(&cursor_edits, &before);
    let edits = cursor_edits.into_iter().flat_map(|edit| edit.replaces).map(|replace| (replace.start, replace.end, replace.text, false)).collect();
    (edits, selections, texts)
}

/// `Color.Format.CSS.formatHexA`: `#rrggbbaa` in lower case; the empty first entry stays empty.
fn css_hex_alpha(color: &str) -> String {
    match color.len() {
        0 => String::new(),
        7 => format!("{}ff", color.to_lowercase()),
        _ => color.to_lowercase(),
    }
}

/// snippetVariables.ts: the selection, model and file variables; `SnippetVariables` has the rest. `path` is the model's
/// `uri.fsPath`.
fn snippet_variable(name: &str, editor: &OpenEditor, path: &Path, languages: &Languages, start: Position, end: Position, clipboard: Option<&str>) -> Option<String> {
    let lines = &editor.document().lines;
    match name {
        "CLIPBOARD" => clipboard.map(str::to_owned),
        "SELECTION" | "TM_SELECTED_TEXT" => Some(text_between(lines, start, end)).filter(|text| !text.is_empty()),
        "TM_CURRENT_LINE" => Some(lines[end.line].clone()),
        "TM_CURRENT_WORD" => editor.document().word_at(languages, end.line, end.column).map(|word| lines[end.line].chars().skip(word.start).take(word.len()).collect()),
        "TM_LINE_INDEX" => Some(end.line.to_string()),
        "TM_LINE_NUMBER" => Some((end.line + 1).to_string()),
        "TM_FILENAME" => Some(path.file_name().unwrap_or_default().to_string_lossy().into_owned()),
        "TM_FILENAME_BASE" => path.file_stem().map(|stem| stem.to_string_lossy().into_owned()),
        "TM_DIRECTORY" => path.parent().map(|parent| parent.to_string_lossy().into_owned()),
        "TM_FILEPATH" => Some(path.to_string_lossy().into_owned()),
        _ => None,
    }
}

pub(super) fn saved_already(saved: bool) -> futures::channel::oneshot::Receiver<bool> {
    let (sender, receiver) = futures::channel::oneshot::channel();
    _ = sender.send(saved);
    receiver
}

/// The scheme and path a model is keyed by; the authority of a non-file URI leads its path as `//authority`,
/// which `TextDocument::uri` splits off again.
pub(crate) fn uri_parts(uri: &Value) -> Result<(&str, PathBuf), Value> {
    let part = |key: &str| uri[key].as_str().unwrap_or_default();
    let (scheme, authority, path, query) = (part("scheme"), part("authority"), part("path"), part("query"));
    // editor.rs `split_query`: a non-file query stays in the model's path.
    let mut query = if query.is_empty() || scheme == "file" { String::new() } else { format!("?{query}") };
    // editor.rs `split_fragment`: a notebook cell's or playground snippet's fragment too.
    if crate::editor::has_fragment(scheme) {
        query.push('#');
        query.push_str(part("fragment"));
    }
    match (scheme, authority) {
        ("", _) => Err(serialized_error("Invalid uri. Scheme and authority or path must be set.")),
        ("file", _) | (_, "") if path.is_empty() => Err(serialized_error("Invalid uri. Scheme and authority or path must be set.")),
        ("file", _) if cfg!(windows) => Ok((scheme, PathBuf::from(crate::uri::fs_path(scheme, authority, path)))),
        ("file", _) | (_, "") => Ok((scheme, PathBuf::from(format!("{path}{query}")))),
        _ => Ok((scheme, PathBuf::from(format!("//{authority}{path}{query}")))),
    }
}

/// `IRange`, 1-based with UTF-16 columns, validated against the model as `validateRange` does.
pub(super) fn range(editor: &OpenEditor, range: &Value) -> (Position, Position) {
    let start = position(editor, &range["startLineNumber"], &range["startColumn"]);
    let end = position(editor, &range["endLineNumber"], &range["endColumn"]);
    if end < start { (end, start) } else { (start, end) }
}

/// editorOptions.ts `applyTextEditorOptions`: a selection without its end is the caret at its start.
pub(super) fn selection_range(editor: &OpenEditor, selection: &Value) -> (Position, Position) {
    let start = position(editor, &selection["startLineNumber"], &selection["startColumn"]);
    let end_line = selection.get("endLineNumber").filter(|line| !line.is_null()).unwrap_or(&selection["startLineNumber"]);
    let end_column = selection.get("endColumn").filter(|column| !column.is_null()).unwrap_or(&selection["startColumn"]);
    let end = position(editor, end_line, end_column);
    if end < start { (end, start) } else { (start, end) }
}

/// `validatePosition`: before the first line is its start, after the last line is its end.
fn position(editor: &OpenEditor, line: &Value, column: &Value) -> Position {
    let lines = &editor.document().lines;
    let line_number = line.as_f64().unwrap_or(1.);
    if line_number < 1. {
        return Position::new(0, 0);
    }
    if line_number > lines.len() as f64 {
        let last = lines.len() - 1;
        return Position::new(last, lines[last].chars().count());
    }
    let line = line_number as usize - 1;
    let column = (column.as_f64().unwrap_or(1.) as usize).saturating_sub(1);
    Position::new(line, char_column(&lines[line], column))
}

