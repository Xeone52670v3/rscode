//! MainThreadConfiguration (workbench/api/browser/mainThreadConfiguration.ts): the window's settings as the
//! extension host sees them, and the writes `WorkspaceConfiguration.update` makes.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use config::configuration::Overrides;
use config::model::Change;
use config::registry::Scope;
use config::service::{Settings, Target};
use serde_json::{Value, json};

use crate::rpc::{Arg, Message, Reply};

pub struct MainThreadConfiguration {
    pub settings: Arc<Mutex<Settings>>,
    /// `configurationScopes` go to the host only in a development run, as upstream's `!isBuilt || isExtensionDevelopment`.
    pub send_scopes: bool,
}

impl MainThreadConfiguration {
    pub fn new(settings: Arc<Mutex<Settings>>, send_scopes: bool) -> Self {
        MainThreadConfiguration { settings, send_scopes }
    }

    /// `_getConfigurationData`: the argument of `$initializeConfiguration` and `$acceptConfigurationChanged`.
    pub fn configuration_data(&self) -> Value {
        configuration_data(&self.settings.lock().unwrap(), self.send_scopes)
    }

    /// Request `req` from the host without a workbench to write through: the `$acceptConfigurationChanged` arguments
    /// to send first if a setting changed, and the reply.
    pub fn serve(&mut self, req: u32, method: &str, args: &[Arg]) -> (Option<Vec<Value>>, Message) {
        let request = self.write_request(method, args);
        let change = write(&mut self.settings.lock().unwrap(), &request);
        match change {
            Ok(change) => ((!change.keys.is_empty()).then(|| self.change_args(&change)), Message::ReplyOk { req, value: Reply::Empty }),
            Err(message) => (None, error_reply(req, &message)),
        }
    }

    /// The write `$updateConfigurationOption(target, key, value, overrides, scopeToLanguage)` or
    /// `$removeConfigurationOption(target, key, overrides, scopeToLanguage)` asks for, the argument of the workbench's
    /// `updateConfiguration`. A missing target comes from `deriveConfigurationTarget`, and the language block is written
    /// only when asked to or when the target already sets the key inside it.
    pub fn write_request(&self, method: &str, args: &[Arg]) -> Value {
        let arg = |index: usize| match args.get(index) {
            Some(Arg::Json(value)) => Some(value.clone()),
            _ => None,
        };
        let (value, overrides, scope_to_language) = match method {
            "$updateConfigurationOption" => (arg(2), arg(3), arg(4)),
            _ => (None, arg(2), arg(3)),
        };
        let key = arg(1).and_then(|key| key.as_str().map(str::to_owned)).unwrap_or_default();
        let overrides = overrides.unwrap_or(Value::Null);
        let resource = file_path(&overrides["resource"]);
        let override_identifier = overrides["overrideIdentifier"].as_str().map(str::to_owned);
        let settings = self.settings.lock().unwrap();
        let target = arg(0).and_then(|target| target.as_u64()).and_then(Target::from_number).unwrap_or_else(|| derive_target(&settings, &key, resource.is_some()));
        let inspected = settings.configuration.inspect(&key, &Overrides { resource: resource.as_deref(), override_identifier: override_identifier.as_deref() });
        let overridden = match target {
            Target::WorkspaceFolder => inspected.workspace_folder.override_value,
            Target::Workspace => inspected.workspace.override_value,
            // Memory and remote user values are not ported; their override is always unset.
            Target::Memory | Target::UserRemote => None,
            _ => inspected.user_local.override_value,
        };
        let identifiers: Vec<String> = match (scope_to_language.and_then(|scope| scope.as_bool()), override_identifier) {
            (Some(true), Some(identifier)) => vec![identifier],
            (None, Some(identifier)) if overridden.is_some() => vec![identifier],
            _ => Vec::new(),
        };
        let mut request = json!({ "target": target as u64, "key": key, "resource": resource, "overrideIdentifiers": identifiers });
        if let Some(value) = value {
            request["value"] = value;
        }
        request
    }

    fn change_args(&self, change: &Change) -> Vec<Value> {
        changed_args(&self.settings.lock().unwrap(), self.send_scopes, change)
    }
}

/// `ConfigurationEditing.writeConfiguration` of a `write_request`.
pub fn write(settings: &mut Settings, request: &Value) -> Result<Change, String> {
    let target = request["target"].as_u64().and_then(Target::from_number).expect("write_request names a target");
    let identifiers: Vec<String> = request["overrideIdentifiers"].as_array().into_iter().flatten().filter_map(|identifier| identifier.as_str().map(str::to_owned)).collect();
    let resource = request["resource"].as_str().map(PathBuf::from);
    settings.update_value(request["key"].as_str().unwrap_or_default(), request.get("value"), target, resource.as_deref(), &identifiers)
}

/// `deriveConfigurationTarget`. A folder of another scheme keeps the workspace target: the port writes folder settings
/// only to a local path.
fn derive_target(settings: &Settings, key: &str, local_resource: bool) -> Target {
    let in_workspace_file = settings.workspace.as_ref().is_some_and(|workspace| workspace.file.is_some());
    let folder_scoped = settings.registry.property(key).is_some_and(|property| matches!(property.scope, Scope::Resource | Scope::LanguageOverridable));
    if local_resource && in_workspace_file && folder_scoped { Target::WorkspaceFolder } else { Target::Workspace }
}

/// A failed write rejects with the `ConfigurationEditingError` message.
pub fn error_reply(req: u32, message: &str) -> Message {
    let error = json!({ "$isError": true, "name": "CodeExpectedError", "message": message, "stack": "", "noTelemetry": true });
    Message::ReplyErr { req, error: Some(error) }
}

fn configuration_data(settings: &Settings, send_scopes: bool) -> Value {
    let mut data = settings.configuration.to_data();
    data["configurationScopes"] = if send_scopes { settings.registry.scopes() } else { json!([]) };
    data
}

/// The `$acceptConfigurationChanged` arguments for a change the workbench wrote.
pub fn changed_args(settings: &Settings, send_scopes: bool, change: &Change) -> Vec<Value> {
    vec![configuration_data(settings, send_scopes), change.to_json()]
}

/// The file path of a `file:` `UriComponents`; other schemes are in no folder.
fn file_path(uri: &Value) -> Option<PathBuf> {
    (uri["scheme"] == "file").then(|| PathBuf::from(config::uri::json_fs_path(uri)))
}

#[cfg(test)]
mod tests {
    use config::registry::Registry;

    use super::*;

    /// A profile with no user `settings.json` still carries an extension's `contributes.configuration` defaults to the
    /// host: `configurationExtensionPoint.ts` registers them and `mainThreadConfiguration.ts` `_getConfigurationData`
    /// sends the defaults model, so `workspace.getConfiguration('git').get('autoRepositoryDetection')` reads `true`
    /// without any settings file (rscode#434 suspected the opposite).
    #[test]
    fn an_extension_s_declared_defaults_reach_the_initialize_data() {
        let package = json!({
            "name": "git",
            "displayName": "Git",
            "main": "./main",
            "contributes": { "configuration": { "title": "Git", "properties": {
                "git.enabled": { "type": "boolean", "scope": "resource", "default": true },
                "git.autoRepositoryDetection": { "type": ["boolean", "string"], "enum": [true, false, "subFolders", "openEditors"], "default": true },
                "git.repositoryScanMaxDepth": { "type": "number", "scope": "resource", "default": 1 },
            } } },
        });
        let registry = Registry::with_extensions(&[("vscode.git", &package)]);
        // A profile that holds no settings file at all, as a fresh install has. Its own path: on Windows the app crate's
        // tests that change a setting create /nonexistent/User.
        let settings = Arc::new(Mutex::new(Settings::load(registry, PathBuf::from("/nonexistent/fresh-install"), None)));
        let configuration = MainThreadConfiguration::new(settings, false);
        let data = configuration.configuration_data();
        let git = &data["defaults"]["contents"]["git"];
        assert_eq!(git["autoRepositoryDetection"], json!(true), "{data:#}");
        assert_eq!((&git["enabled"], &git["repositoryScanMaxDepth"]), (&json!(true), &json!(1)));
        // The keys list the host parses the model with names them too (`Configuration.parse`).
        let keys = data["defaults"]["keys"].as_array().expect("the defaults model lists its keys");
        assert!(keys.iter().any(|key| key == "git.autoRepositoryDetection"), "git.autoRepositoryDetection is not among the keys");
        // The user layer is empty, so nothing shadows the default.
        assert_eq!(data["userLocal"]["keys"], json!([]));
    }

    /// mainThreadConfiguration.ts `deriveConfigurationTarget`.
    #[test]
    fn an_update_without_a_target_writes_a_resource_setting_to_its_folder_in_a_workspace_file() {
        let package = json!({
            "name": "test",
            "contributes": { "configuration": { "properties": {
                "test.resource": { "type": "number", "scope": "resource" },
                "test.language": { "type": "number", "scope": "language-overridable" },
                "test.window": { "type": "number", "scope": "window" },
            } } },
        });
        let home = PathBuf::from("/nonexistent/derive-target");
        let configuration = |workspace_file: Option<PathBuf>| {
            let registry = Registry::with_extensions(&[("test.test", &package)]);
            let workspace = config::workspace::Workspace { file: workspace_file, folders: Vec::new(), transient: false };
            MainThreadConfiguration::new(Arc::new(Mutex::new(Settings::load(registry, home.join("User"), Some(workspace)))), false)
        };
        let resource = json!({ "resource": { "scheme": "file", "path": "/nonexistent/derive-target/a/file.txt" } });
        let target = |configuration: &MainThreadConfiguration, key: &str, overrides: &Value| {
            let args = [Arg::Undefined, Arg::Json(json!(key)), Arg::Json(json!(2)), Arg::Json(overrides.clone())];
            configuration.write_request("$updateConfigurationOption", &args)["target"].clone()
        };

        let workspace_file = configuration(Some(home.join("two.code-workspace")));
        assert_eq!(target(&workspace_file, "test.resource", &resource), json!(Target::WorkspaceFolder as u64));
        assert_eq!(target(&workspace_file, "test.language", &resource), json!(Target::WorkspaceFolder as u64));
        assert_eq!(target(&workspace_file, "test.window", &resource), json!(Target::Workspace as u64));
        assert_eq!(target(&workspace_file, "test.resource", &Value::Null), json!(Target::Workspace as u64));

        let folder = configuration(None);
        assert_eq!(target(&folder, "test.resource", &resource), json!(Target::Workspace as u64));
    }
}
