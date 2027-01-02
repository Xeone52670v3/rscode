//! Add Gitignore, the command of the extension codezombiech.gitignore 0.10.0 (src/extension.ts): writes a template of
//! github.com/github/gitignore to a workspace folder. How it differs is in port/notes.md, "Add Gitignore".

use std::io::Write;
use std::path::Path;

use anyhow::Context as _;
use exthost::targz::Package;
use futures::channel::oneshot;
use gpui::{AsyncWindowContext, Context, Task, WeakEntity, Window};
use serde_json::Value;

use super::Workbench;
use crate::commands::Outcome;
use crate::notifications::{Notification, Severity};
use crate::quick_input::{Entry, Item, Kind, QuickInput};

/// The extension's id: its keybindings keep working, and when it is installed its handler runs instead.
pub(crate) const ADD_GITIGNORE: &str = "gitignore.addgitignore";
const TEMPLATES_URL: &str = "https://github.com/github/gitignore/archive/HEAD.tar.gz";

type Pick = oneshot::Receiver<Result<Value, Value>>;

struct Template {
    name: String,
    path: String,
    content: Vec<u8>,
}

impl Workbench {
    pub(super) fn register_add_gitignore_command(&mut self) {
        self.commands.register(ADD_GITIGNORE, |workbench, _, window, cx| {
            workbench.add_gitignore(TEMPLATES_URL.into(), window, cx)
        });
    }

    /// Pending until the file is written, a pick is dismissed or an error shows, so `runCommands` waits for it.
    fn add_gitignore(&mut self, url: String, window: &mut Window, cx: &mut Context<Self>) -> Outcome {
        if self.settings.lock().unwrap().workspace.as_ref().is_none_or(|workspace| workspace.folders.is_empty()) {
            self.notify_error(crate::nls::localize_args("rscode/workbench/addGitignore#noFolder", "No workspace/directory open", &[]));
            return Outcome::done();
        }
        let mut input = QuickInput::new(0, Kind::QuickPick);
        input.placeholder = Some(crate::nls::localize_args("rscode/workbench/addGitignore#selectTemplate", "Select a .gitignore template", &[]));
        input.busy = true;
        let picked = self.choose(input, window, cx);
        let id = self.quick_inputs.current().expect("choose shows its input").id;
        let download = cx.background_executor().spawn(async move { download_templates(&url) });
        let (finished, receiver) = oneshot::channel();
        cx.spawn_in(window, async move |workbench, cx| {
            let added = add_picked_template(&workbench, id, picked, download, cx).await;
            let _ = workbench.update(cx, |workbench, cx| {
                match added {
                    Ok(Some(message)) => _ = workbench.notify(Notification::new(Severity::Info, message)),
                    Ok(None) => {}
                    Err(error) => workbench.notify_error(format!("{error:#}")),
                }
                cx.notify();
            });
            let _ = finished.send(Ok(Value::Null));
        })
        .detach();
        Outcome::Pending(receiver)
    }
}

/// The message of the finished command, or None once the user dismissed a pick.
async fn add_picked_template(workbench: &WeakEntity<Workbench>, id: i64, picked: Pick, download: Task<anyhow::Result<Vec<Template>>>, cx: &mut AsyncWindowContext) -> anyhow::Result<Option<String>> {
    let templates = download.await;
    let templates = workbench.update_in(cx, |workbench, window, cx| {
        let input = workbench.quick_inputs.get_mut(id)?;
        input.busy = false;
        match &templates {
            Ok(templates) => input.set_items(entries(templates.iter().map(|template| (template.name.as_str(), template.path.as_str())))),
            Err(_) => workbench.hide_quick_input_by_id(id, window, cx),
        }
        workbench.flush_quick_input_events(window, cx);
        cx.notify();
        Some(templates)
    })?;
    let Some(templates) = templates.transpose()? else { return Ok(None) };
    let Some(template) = picked_index(picked).await else { return Ok(None) };
    let Template { path: template, content, .. } = &templates[template];

    let (folders, picked) = workbench.update_in(cx, |workbench, window, cx| {
        let folders = workbench.settings.lock().unwrap().workspace.as_ref().map(|workspace| workspace.folders.clone()).unwrap_or_default();
        let picked = if folders.len() > 1 { workbench.pick_workspace_folder(&Value::Null, window, cx) } else { None };
        (folders, picked)
    })?;
    let folder = match picked {
        Some(picked) => picked_index(picked).await,
        None => Some(0),
    };
    let Some(folder) = folder.and_then(|folder| folders.get(folder)) else { return Ok(None) };
    let file = folder.local_path().with_context(|| crate::nls::localize_args("rscode/workbench/addGitignore#notOnDisk", "{0} is not a folder on this disk", &[&folder.name]))?.join(".gitignore");
    // Git does not read a .gitignore that is a symbolic link, and a write would change the link's target.
    anyhow::ensure!(!file.is_symlink(), crate::nls::localize_args("rscode/workbench/addGitignore#symbolicLink", "{0} is a symbolic link, which Git does not read", &[&file.to_string_lossy()]));

    let mut append = false;
    if file.exists() {
        let picked = workbench.update_in(cx, |workbench, window, cx| {
            let mut input = QuickInput::new(0, Kind::QuickPick);
            let append = (crate::nls::localize_args("rscode/workbench/addGitignore#append", "Append", &[]), crate::nls::localize_args("rscode/workbench/addGitignore#appendDetail", "Append to existing .gitignore file", &[]));
            let overwrite = (crate::nls::localize_args("rscode/workbench/addGitignore#overwrite", "Overwrite", &[]), crate::nls::localize_args("rscode/workbench/addGitignore#overwriteDetail", "Overwrite existing .gitignore file", &[]));
            input.set_items(entries([&append, &overwrite].map(|(label, detail)| (label.as_str(), detail.as_str()))));
            workbench.choose(input, window, cx)
        })?;
        let Some(operation) = picked_index(picked).await else { return Ok(None) };
        append = operation == 0;
    }
    write_template(&file, content, append).with_context(|| crate::nls::localize_args("rscode/workbench/addGitignore#write", "writing {0}", &[&file.to_string_lossy()]))?;
    Ok(Some(match append {
        true => crate::nls::localize_args("rscode/workbench/addGitignore#appended", "Appended {0} to the existing .gitignore in the project root", &[template]),
        false => crate::nls::localize_args("rscode/workbench/addGitignore#created", "Created .gitignore file in the project root based on {0}", &[template]),
    }))
}

async fn picked_index(picked: Pick) -> Option<usize> {
    let handle = picked.await.ok()?.ok()?;
    Some(handle.as_u64()? as usize)
}

/// One item per label and description, its handle its index.
fn entries<'a>(items: impl IntoIterator<Item = (&'a str, &'a str)>) -> Vec<Entry> {
    items.into_iter().enumerate().map(|(handle, (label, description))| Entry::Item(Item { handle: handle as i64, label: label.into(), description: Some(description.into()), ..Item::default() })).collect()
}

fn download_templates(url: &str) -> anyhow::Result<Vec<Template>> {
    let response = exthost::request::request(&exthost::request::Request::get(url))?;
    anyhow::ensure!(response.is_success(), crate::nls::localize_args("rscode/workbench/addGitignore#downloadFailed", "Downloading the .gitignore templates failed with status code {0}", &[&response.status.to_string()]));
    templates(&response.body)
}

/// The templates of the repository's root and its `Global` folder, as the extension lists them.
fn templates(archive: &[u8]) -> anyhow::Result<Vec<Template>> {
    let mut templates = Vec::new();
    for (path, content) in Package::open(archive)?.files() {
        // The first component is the archive's own folder, `gitignore-<commit>`.
        let path: Vec<&str> = path.iter().skip(1).filter_map(|part| part.to_str()).collect();
        let ([file] | ["Global", file]) = path[..] else { continue };
        let Some(name) = file.strip_suffix(".gitignore") else { continue };
        templates.push(Template { name: name.into(), path: path.join("/"), content: content.to_vec() });
    }
    templates.sort_by_cached_key(|template| template.name.to_lowercase());
    Ok(templates)
}

fn write_template(file: &Path, content: &[u8], append: bool) -> std::io::Result<()> {
    if !append {
        return std::fs::write(file, content);
    }
    std::fs::OpenOptions::new().append(true).create(true).open(file)?.write_all(&[b"\n", content].concat())
}

#[cfg(test)]
mod tests;
