use std::time::Duration;

use super::*;
use crate::zip::write_stored;

struct Fixture {
    root: PathBuf,
    extensions: UserExtensions,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!("extension-management-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let extensions = UserExtensions::new(root.join("extensions"), "1.147.0");
        Fixture { root, extensions }
    }

    fn vsix(&self, version: &str, engine: &str) -> PathBuf {
        let manifest = json!({ "name": "Sample", "publisher": "Port", "version": version, "engines": { "vscode": engine }, "main": "./main.js" }).to_string();
        let file = self.root.join(format!("sample-{version}.vsix"));
        let archive = write_stored(&[("extension.vsixmanifest", b"<xml/>"), ("extension/package.json", manifest.as_bytes()), ("extension/main.js", b"exports.activate = () => {};")]);
        std::fs::write(&file, archive).unwrap();
        file
    }

    fn profile_ids(&self) -> Vec<(String, String)> {
        let entries: Vec<Value> = serde_json::from_str(&std::fs::read_to_string(self.extensions.folder.join("extensions.json")).unwrap()).unwrap();
        entries.iter().map(|entry| (entry_id(entry).to_owned(), entry["relativeLocation"].as_str().unwrap().to_owned())).collect()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn installs_a_vsix_into_the_profile() {
    let fixture = Fixture::new("install");
    let installed = fixture.extensions.install_vsix(&fixture.vsix("1.0.0", "^1.80.0")).unwrap();
    assert_eq!(installed.id, "Port.Sample");
    assert_eq!(installed.location, fixture.extensions.folder.join("port.sample-1.0.0"));
    assert!(installed.location.join("main.js").is_file());
    assert_eq!(installed.description["isBuiltin"], json!(false));
    assert_eq!(fixture.profile_ids(), [("port.sample".to_owned(), "port.sample-1.0.0".to_owned())]);
    let metadata = &fixture.extensions.profile().unwrap()[0]["metadata"];
    assert_eq!(metadata["source"], json!("vsix"));
    let scanned = fixture.extensions.scan().unwrap();
    assert_eq!(scanned.iter().map(|extension| extension.id.as_str()).collect::<Vec<_>>(), ["Port.Sample"]);
}

#[test]
fn installs_another_editors_extension_folder_without_its_metadata() {
    let fixture = Fixture::new("folder");
    let folder = fixture.root.join("vscode/port.sample-1.0.0-darwin-arm64");
    std::fs::create_dir_all(folder.join("out")).unwrap();
    let manifest = json!({ "name": "Sample", "publisher": "Port", "version": "1.0.0", "engines": { "vscode": "^1.80.0" }, "__metadata": { "id": "marketplace-uuid", "source": "gallery" } });
    std::fs::write(folder.join("package.json"), manifest.to_string()).unwrap();
    std::fs::write(folder.join("out/main.js"), "exports.activate = () => {};").unwrap();
    let installed = fixture.extensions.install_folder(&folder).unwrap();
    assert_eq!(installed.location, fixture.extensions.folder.join("port.sample-1.0.0"));
    assert!(installed.location.join("out/main.js").is_file());
    assert_eq!(installed.description["uuid"], Value::Null);
    assert_eq!(fixture.profile_ids(), [("port.sample".to_owned(), "port.sample-1.0.0".to_owned())]);
    assert!(folder.join("package.json").is_file(), "the source folder stays");
}

fn missing_link_privilege() -> std::io::Result<()> {
    Err(std::io::Error::from_raw_os_error(1314))
}

/// Exercise the same creation error as a Windows user without Developer Mode even when the account
/// cannot create the real source links in the folder import test.
#[test]
fn only_a_missing_symlink_privilege_allows_copying_a_local_target() {
    let fixture = Fixture::new("link-creation");
    let root = fixture.root.canonicalize().unwrap();
    let source = root.join("file");
    let target = root.join("copy");
    std::fs::write(&source, "ok").unwrap();
    let denied = copy_symlink(&root, &source, &target, || Err(std::io::Error::from_raw_os_error(5)));
    assert_eq!(denied.unwrap_err().downcast_ref::<std::io::Error>().unwrap().raw_os_error(), Some(5));
    assert!(!target.exists());
    copy_symlink(&root, &source, &target, missing_link_privilege).unwrap();
    assert_eq!(std::fs::read(target).unwrap(), b"ok");
}

#[test]
fn failed_folder_copy_preserves_the_installed_version() {
    let fixture = Fixture::new("rejected-copy");
    let installed = fixture.extensions.install_vsix(&fixture.vsix("1.0.0", "^1.80.0")).unwrap();
    let script = installed.location.join("main.js");
    let original = std::fs::read(&script).unwrap();
    let manifest = serde_json::from_slice(&std::fs::read(installed.location.join("package.json")).unwrap()).unwrap();
    let source = fixture.root.join("source");
    std::fs::create_dir(&source).unwrap();
    let result = fixture.extensions.install(&manifest, None, |temp| {
        std::fs::write(temp.join("main.js"), "incomplete")?;
        copy_symlink(&source.canonicalize()?, &script, &temp.join("external"), missing_link_privilege)
    });
    assert!(result.is_err_and(|error| error.to_string().contains("extension link")));
    assert_eq!(std::fs::read(script).unwrap(), original);
    assert_eq!(fixture.profile_ids(), [("port.sample".to_owned(), "port.sample-1.0.0".to_owned())]);
}

/// Inject only the failed OS link creation. The importer must still traverse real source links,
/// finish the staging directory and publish the new version only after all copies succeed.
#[test]
fn symlink_privilege_fallback_stays_in_the_extension_and_rejects_cycles() {
    #[cfg(unix)]
    use std::os::unix::fs::{symlink as link_dir, symlink as link_file};
    #[cfg(windows)]
    use std::os::windows::fs::{symlink_dir as link_dir, symlink_file as link_file};

    let fixture = Fixture::new("symlink-import");
    let source = fixture.root.join("source");
    let manifest = json!({ "name": "Sample", "publisher": "Port", "version": "1.0.0", "engines": { "vscode": "^1.80.0" } });
    std::fs::create_dir_all(source.join("lib")).unwrap();
    std::fs::write(source.join("package.json"), manifest.to_string()).unwrap();
    std::fs::write(source.join("lib/file"), "ok").unwrap();
    let link = link_file(Path::new("lib").join("file"), source.join("file-link"));
    #[cfg(windows)]
    if link.as_ref().is_err_and(|error| error.raw_os_error() == Some(1314)) {
        return;
    }
    link.unwrap();
    link_dir("lib", source.join("dir-link")).unwrap();
    let import = || fixture.extensions.install_folder_with(&source, |_, _, _| missing_link_privilege());
    let installed = import().unwrap().location;
    for path in ["file-link", "dir-link/file"] {
        assert_eq!(std::fs::read(installed.join(path)).unwrap(), b"ok");
    }
    assert!(!installed.join("file-link").is_symlink());
    assert!(!installed.join("dir-link").is_symlink());

    std::fs::write(source.join("lib/file"), "changed").unwrap();
    std::fs::write(fixture.root.join("outside"), "outside").unwrap();
    for target in [Path::new("..").join("outside"), PathBuf::from("missing")] {
        link_file(target, source.join("bad")).unwrap();
        assert!(import().is_err());
        std::fs::remove_file(source.join("bad")).unwrap();
    }
    link_dir(".", source.join("ancestor")).unwrap();
    assert!(import().is_err());
    #[cfg(unix)]
    std::fs::remove_file(source.join("ancestor")).unwrap();
    #[cfg(windows)]
    std::fs::remove_dir(source.join("ancestor")).unwrap();
    link_file("file", source.join("lib/nested")).unwrap();
    assert!(import().is_err(), "a dereferenced directory cannot contain another link");
    assert_eq!(std::fs::read(installed.join("file-link")).unwrap(), b"ok");
    assert_eq!(fixture.profile_ids(), [("port.sample".to_owned(), "port.sample-1.0.0".to_owned())]);
}

#[cfg(unix)]
#[test]
fn importing_a_linked_manifest_keeps_the_source_unchanged() {
    let fixture = Fixture::new("linked-manifest");
    let folder = fixture.root.join("source");
    std::fs::create_dir(&folder).unwrap();
    let manifest = json!({ "name": "Sample", "publisher": "Port", "version": "1.0.0", "engines": { "vscode": "^1.80.0" }, "__metadata": { "source": "gallery" } }).to_string();
    let source = folder.join("manifest.json");
    std::fs::write(&source, &manifest).unwrap();
    std::os::unix::fs::symlink(&source, folder.join("package.json")).unwrap();
    let installed = fixture.extensions.install_folder(&folder).unwrap();
    assert_eq!(std::fs::read_to_string(source).unwrap(), manifest);
    assert!(!installed.location.join("package.json").is_symlink());
}

#[test]
fn keeps_double_spaces_in_manifest_strings() {
    let fixture = Fixture::new("spaces");
    let manifest = json!({ "name": "sample", "publisher": "port", "version": "1.0.0", "engines": { "vscode": "^1.80.0" }, "description": "a  b" }).to_string();
    let vsix = fixture.root.join("spaces.vsix");
    std::fs::write(&vsix, write_stored(&[("extension/package.json", manifest.as_bytes())])).unwrap();
    let installed = fixture.extensions.install_vsix(&vsix).unwrap();
    let written = std::fs::read_to_string(installed.location.join("package.json")).unwrap();
    assert!(written.starts_with("{\n\t\""));
    assert_eq!(serde_json::from_str::<Value>(&written).unwrap()["description"], json!("a  b"));
}

#[test]
fn refuses_an_incompatible_engine() {
    let fixture = Fixture::new("engine");
    let Err(error) = fixture.extensions.install_vsix(&fixture.vsix("1.0.0", "^1.200.0")) else { panic!("installed") };
    assert_eq!(error.to_string(), "Unable to install extension 'port.sample' as it is not compatible with RSCode '1.147.0'.");
    assert!(!fixture.extensions.folder.join("port.sample-1.0.0").exists());
}

#[test]
fn refuses_a_folder_name_outside_the_folder() {
    let fixture = Fixture::new("escape");
    let victim = fixture.root.join("victim");
    std::fs::create_dir_all(&victim).unwrap();
    std::fs::create_dir_all(fixture.extensions.folder.join("port.sample-1")).unwrap();
    let manifest = json!({ "name": "sample", "publisher": "port", "version": "1/../../victim", "engines": { "vscode": "^1.80.0" } }).to_string();
    let vsix = fixture.root.join("escape.vsix");
    std::fs::write(&vsix, write_stored(&[("extension/package.json", manifest.as_bytes())])).unwrap();
    let Err(error) = fixture.extensions.install_vsix(&vsix) else { panic!("installed") };
    assert_eq!(error.to_string(), "VSIX invalid: 'port.sample-1/../../victim' is not a valid extension folder name.");
    assert!(victim.exists());
}

#[test]
fn an_update_marks_the_old_version_for_removal() {
    let fixture = Fixture::new("update");
    fixture.extensions.install_vsix(&fixture.vsix("1.0.0", "^1.80.0")).unwrap();
    fixture.extensions.install_vsix(&fixture.vsix("1.1.0", "^1.80.0")).unwrap();
    assert_eq!(fixture.profile_ids(), [("port.sample".to_owned(), "port.sample-1.1.0".to_owned())]);
    assert_eq!(fixture.extensions.removed().unwrap(), json!({ "port.sample-1.0.0": true }).as_object().unwrap().clone());
    fixture.extensions.clean_up().unwrap();
    assert!(!fixture.extensions.folder.join("port.sample-1.0.0").exists());
    assert!(fixture.extensions.removed().unwrap().is_empty());
}

#[test]
fn gallery_uninstall_marks_and_deletes_the_platform_folder() {
    let fixture = Fixture::new("gallery-platform");
    let gallery = GalleryExtension { id: "port.sample".into(), version: "1.0.0".into(), target_platform: "universal", ..GalleryExtension::default() };
    let vsix = fixture.vsix("1.0.0", "^1.80.0");
    let installed = fixture.extensions.install_gallery(&vsix, &gallery).unwrap();
    let folder_name = installed.location.file_name().unwrap().to_string_lossy().into_owned();
    fixture.extensions.uninstall("port.sample").unwrap();
    assert!(fixture.extensions.removed().unwrap().contains_key(&folder_name));
    fixture.extensions.clean_up().unwrap();
    assert!(!installed.location.exists());
    assert!(fixture.extensions.removed().unwrap().is_empty());
}

#[test]
fn cleanup_removes_folders_from_legacy_platformless_obsolete_keys() {
    let fixture = Fixture::new("legacy-obsolete");
    let gallery = GalleryExtension { id: "port.sample".into(), version: "1.0.0".into(), target_platform: "universal", ..GalleryExtension::default() };
    let vsix = fixture.vsix("1.0.0", "^1.80.0");
    let installed = fixture.extensions.install_gallery(&vsix, &gallery).unwrap();
    fixture.extensions.uninstall("port.sample").unwrap();
    fixture.extensions.write_removed(&[("port.sample-1.0.0".to_owned(), json!(true))].into_iter().collect()).unwrap();
    fixture.extensions.clean_up().unwrap();
    assert!(!installed.location.exists());
    assert!(fixture.extensions.removed().unwrap().is_empty());
}

#[test]
fn uninstall_and_reinstall() {
    let fixture = Fixture::new("uninstall");
    let vsix = fixture.vsix("1.0.0", "^1.80.0");
    fixture.extensions.install_vsix(&vsix).unwrap();
    fixture.extensions.uninstall("port.sample").unwrap();
    assert!(fixture.extensions.scan().unwrap().is_empty());
    assert!(fixture.extensions.uninstall("port.sample").is_err());
    // Reinstalling before a restart unmarks and replaces the folder.
    fixture.extensions.install_vsix(&vsix).unwrap();
    assert!(fixture.extensions.removed().unwrap().is_empty());
    assert_eq!(fixture.extensions.scan().unwrap().len(), 1);
    let leftovers: Vec<_> = std::fs::read_dir(&fixture.extensions.folder).unwrap().flatten().map(|child| child.file_name()).collect();
    assert_eq!(leftovers.len(), 2, "{leftovers:?}");
}

#[test]
fn initializes_the_profile_from_the_folder() {
    let fixture = Fixture::new("initialize");
    let folder = fixture.extensions.folder.join("port.other-2.0.0");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("package.json"), r#"{"name":"other","publisher":"port","version":"2.0.0","engines":{"vscode":"^1.0.0"}}"#).unwrap();
    assert_eq!(fixture.extensions.scan().unwrap()[0].id, "port.other");
    assert_eq!(fixture.profile_ids(), [("port.other".to_owned(), "port.other-2.0.0".to_owned())]);
}

#[test]
fn another_profile_starts_empty_and_keeps_a_folder_in_use() {
    let fixture = Fixture::new("profiles");
    fixture.extensions.install_vsix(&fixture.vsix("1.0.0", "^1.80.0")).unwrap();
    let profiles_home = fixture.root.join("User/profiles");
    let other = UserExtensions { extensions_file: profiles_home.join("p1/extensions.json"), profiles_home: Some(profiles_home.clone()), ..UserExtensions::new(fixture.extensions.folder.clone(), "1.147.0") };
    assert!(other.scan().unwrap().is_empty());
    other.install_vsix(&fixture.vsix("1.0.0", "^1.80.0")).unwrap();
    assert_eq!(other.scan().unwrap().len(), 1);
    let default = UserExtensions { profiles_home: Some(profiles_home), ..UserExtensions::new(fixture.extensions.folder.clone(), "1.147.0") };
    default.uninstall("port.sample").unwrap();
    assert!(default.removed().unwrap().is_empty(), "the other profile still lists the folder");
    other.uninstall("port.sample").unwrap();
    assert_eq!(other.removed().unwrap().len(), 1);
}

/// extensionsScannerService.ts `scanExtensionsFromProfile` and abstractExtensionManagementService.ts
/// `toggleApplicationScope`: an application scoped extension of the default profile is in every profile.
#[test]
fn an_application_scoped_extension_is_in_every_profile() {
    let fixture = Fixture::new("application-scope");
    let profiles_home = fixture.root.join("User/profiles");
    let other = UserExtensions { extensions_file: profiles_home.join("p1/extensions.json"), profiles_home: Some(profiles_home.clone()), ..UserExtensions::new(fixture.extensions.folder.clone(), "1.147.0") };
    std::fs::create_dir_all(&fixture.extensions.folder).unwrap();
    assert!(fixture.extensions.scan().unwrap().is_empty());
    other.install_vsix(&fixture.vsix("1.0.0", "^1.80.0")).unwrap();
    assert!(fixture.extensions.scan().unwrap().is_empty());

    other.toggle_application_scope("port.sample").unwrap();
    let scoped = fixture.extensions.scan().unwrap();
    assert_eq!(scoped.iter().map(|extension| (extension.id.as_str(), &extension.description["isApplicationScoped"])).collect::<Vec<_>>(), [("Port.Sample", &json!(true))]);
    assert_eq!(other.scan().unwrap()[0].description["isApplicationScoped"], json!(true), "the default profile's copy wins");
    let third = UserExtensions { extensions_file: profiles_home.join("p2/extensions.json"), ..other.clone_for_profile() };
    assert_eq!(third.scan().unwrap().len(), 1);

    other.toggle_application_scope("port.sample").unwrap();
    assert!(third.scan().unwrap().is_empty());
    assert_eq!(other.scan().unwrap()[0].description["isApplicationScoped"], json!(false));
    assert_eq!(fixture.extensions.scan().unwrap()[0].description["isApplicationScoped"], json!(false), "the default profile keeps it, unscoped");

    fixture.extensions.toggle_application_scope("port.sample").unwrap();
    assert_eq!(third.scan().unwrap().len(), 1);
    third.uninstall("port.sample").unwrap();
    assert!(fixture.extensions.scan().unwrap().is_empty());
    assert!(third.scan().unwrap().is_empty());
}

/// abstractExtensionManagementService.ts `installExtensions`: a language pack installs into the default profile.
#[test]
fn a_language_pack_installs_for_every_profile() {
    let fixture = Fixture::new("language-pack");
    let manifest = json!({ "name": "pack", "publisher": "Port", "version": "1.0.0", "engines": { "vscode": "^1.80.0" }, "contributes": { "localizations": [{ "languageId": "de" }] } }).to_string();
    let vsix = fixture.root.join("pack.vsix");
    std::fs::write(&vsix, write_stored(&[("extension/package.json", manifest.as_bytes())])).unwrap();
    let profiles_home = fixture.root.join("User/profiles");
    let other = UserExtensions { extensions_file: profiles_home.join("p1/extensions.json"), profiles_home: Some(profiles_home), ..UserExtensions::new(fixture.extensions.folder.clone(), "1.147.0") };
    other.install_vsix(&vsix).unwrap();
    assert_eq!(fixture.profile_ids(), [("port.pack".to_owned(), "port.pack-1.0.0".to_owned())]);
    assert_eq!(fixture.extensions.scan().unwrap()[0].description["isApplicationScoped"], json!(true));
    assert!(other.profile().unwrap().is_empty());
}

#[test]
fn skips_an_invalid_extension() {
    let fixture = Fixture::new("invalid");
    let folder = fixture.extensions.folder.join("port.bad-1.0.0");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("package.json"), r#"{"name":"bad","publisher":"port","version":"1.0.0","engines":{"vscode":"^9.0.0"},"main":"x"}"#).unwrap();
    assert!(fixture.extensions.scan().unwrap().is_empty());
}

#[test]
fn the_installer_runs_jobs_in_order_on_its_own_thread_and_wakes_the_session() {
    let fixture = Fixture::new("installer-order");
    let inbox = crate::Inbox::default();
    let installer = Installer::new(fixture.extensions.clone_for_profile(), Vec::new(), inbox.waker());
    installer.queue(Job::InstallFolder(fixture.root.join("missing")), 1);
    installer.queue(Job::Delta(Vec::new(), vec!["a.b".into()]), 2);
    let done = finished_jobs(&installer, 2);
    assert_eq!(done.iter().map(|(_, reply)| *reply).collect::<Vec<_>>(), [1, 2]);
    assert!(done[0].0.is_err(), "a missing folder does not install");
    assert_eq!(done[1].0.as_ref().unwrap().1, ["a.b"]);
    assert!(matches!(inbox.receiver.recv_timeout(Duration::from_secs(10)), Ok(crate::Incoming::Wake)));
}

/// Waits for `count` jobs of `installer`.
fn finished_jobs(installer: &Installer<i32>, count: usize) -> Vec<(DiskResult, i32)> {
    (0..count).map(|_| installer.done.recv_timeout(Duration::from_secs(10)).expect("the installer answers each job")).collect()
}

fn named_vsix(fixture: &Fixture, name: &str, metadata: Value) -> Job {
    let manifest = json!({ "name": name, "publisher": "port", "version": "1.0.0", "engines": { "vscode": "^1.80.0" }, "__metadata": metadata }).to_string();
    let file = fixture.root.join(format!("{name}.vsix"));
    std::fs::write(&file, write_stored(&[("extension/package.json", manifest.as_bytes())])).unwrap();
    Job::InstallVsix(file)
}

#[test]
fn a_package_with_invalid_metadata_fails_and_the_next_job_installs() {
    let fixture = Fixture::new("installer-metadata");
    let installer = Installer::new(fixture.extensions.clone_for_profile(), Vec::new(), crate::Inbox::default().waker());
    installer.queue(named_vsix(&fixture, "number", json!(1)), 1);
    installer.queue(named_vsix(&fixture, "null", Value::Null), 2);
    let done = finished_jobs(&installer, 2);
    assert_eq!(done[0].0.as_ref().unwrap_err().to_string(), "The __metadata of package.json is not an object.");
    assert!(done[1].0.is_ok());
    assert_eq!(fixture.profile_ids(), [("port.null".to_owned(), "port.null-1.0.0".to_owned())]);
}

#[test]
fn jobs_queued_when_the_session_ends_still_install() {
    let fixture = Fixture::new("installer-dropped");
    let installer = Installer::new(fixture.extensions.clone_for_profile(), Vec::new(), crate::Inbox::default().waker());
    let jobs: Vec<Job> = ["one", "two", "three"].map(|name| named_vsix(&fixture, name, json!({}))).into();
    // Each job holds a sender until the installer has tried to return its result.
    let (reply, done) = channel::<()>();
    for job in jobs {
        installer.queue(job, reply.clone());
    }
    drop(reply);
    drop(installer);
    assert_eq!(done.recv_timeout(Duration::from_secs(10)), Err(std::sync::mpsc::RecvTimeoutError::Disconnected));
    assert_eq!(fixture.profile_ids().len(), 3);
}

/// The installer of an ended session can still run beside the one of the next session or another window.
#[test]
fn installers_of_one_folder_keep_each_others_extensions() {
    let fixture = Fixture::new("installer-shared");
    let installers = [0, 1].map(|_| Installer::new(fixture.extensions.clone_for_profile(), Vec::new(), crate::Inbox::default().waker()));
    let jobs: Vec<Job> = (0..40).map(|index| named_vsix(&fixture, &format!("sample{index}"), json!({}))).collect();
    for (index, job) in jobs.into_iter().enumerate() {
        installers[index % 2].queue(job, 0);
    }
    for installer in &installers {
        assert!(finished_jobs(installer, 20).iter().all(|(result, _)| result.is_ok()));
    }
    assert_eq!(fixture.profile_ids().len(), 40);
}
