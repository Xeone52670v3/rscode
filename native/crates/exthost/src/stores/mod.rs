//! The extension stores (port/notes.md "Extension stores"): galleries that speak extensionGalleryService.ts's
//! protocol (`vscode.rs`: Open VSX and compatible), in the order of `extensions.stores`, which is their priority. The
//! product's stores are the setting's default and merge with the user's entries by id; a policy or
//! `extensions.gallery.serviceUrl` replaces the list and locks it. Every call that depends on a store's kind goes through
//! `Client`. The shared model is upstream's `IGalleryExtension` with the store it came from.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::bail;
use serde_json::{Map, Value};

use crate::scan::ScannedExtension;
use vscode::{Gallery, InstallError};

pub(crate) mod static_registry;
pub use static_registry::{PageSnapshot, RegistryPackage};
pub mod vscode;
pub mod zed;

/// The setting that lists the stores.
pub const SETTING: &str = "extensions.stores";
/// The policy that locks `extensions.stores`.
pub const POLICY: &str = "ExtensionStores";
/// Upstream's `ExtensionGalleryServiceUrlConfigKey`: one gallery in place of the product's.
pub const SERVICE_URL_SETTING: &str = "extensions.gallery.serviceUrl";
/// The installed extension's description key with the id of the store it came from (`metadata.store`).
pub const STORE_KEY: &str = "store";
/// Upstream's `ExtensionRequestsTimeoutConfigKey`: the timeout of every request to a store, in milliseconds.
pub const REQUEST_TIMEOUT_SETTING: &str = "extensions.requestTimeout";

/// The longest timeout, in milliseconds: 24 days, under the `long` of milliseconds curl keeps on Windows.
const LONGEST_REQUEST_TIMEOUT: u64 = 24 * 24 * 60 * 60 * 1000;
static REQUEST_TIMEOUT: AtomicU64 = AtomicU64::new(60_000);

/// extensionGalleryService.ts `getRequestTimeout`: a number of milliseconds from 0 up, else 60000. Upstream's
/// requestService.ts sets no timeout for 0; here 0 and a longer value are the longest timeout.
pub fn request_timeout_of(setting: Option<&Value>) -> Duration {
    let millis = match setting.and_then(Value::as_f64) {
        Some(millis) if millis == 0.0 => LONGEST_REQUEST_TIMEOUT,
        Some(millis) if millis > 0.0 => (millis as u64).clamp(1, LONGEST_REQUEST_TIMEOUT),
        _ => 60_000,
    };
    Duration::from_millis(millis)
}

/// The value of `extensions.requestTimeout`, an application setting, for the requests of every store from now on.
pub fn set_request_timeout(setting: Option<&Value>) {
    REQUEST_TIMEOUT.store(request_timeout_of(setting).as_millis() as u64, Ordering::Relaxed);
}

fn request_timeout() -> Duration {
    Duration::from_millis(REQUEST_TIMEOUT.load(Ordering::Relaxed))
}

/// The protocol a store speaks, the `type` of its entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StoreKind {
    #[default]
    VsCode,
    Zed,
    Static,
}

impl StoreKind {
    pub fn parse(text: &str) -> Option<StoreKind> {
        match text {
            "vscode" => Some(StoreKind::VsCode),
            "static" => Some(StoreKind::Static),
            "zed" => Some(StoreKind::Zed),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            StoreKind::VsCode => "vscode",
            StoreKind::Zed => "zed",
            StoreKind::Static => "static",
        }
    }

    /// The `verify` of an entry of the kind that names none.
    pub fn default_verify(self) -> Verify {
        match self {
            StoreKind::VsCode | StoreKind::Zed | StoreKind::Static => Verify::Gallery,
        }
    }
}

/// What a store's packages must carry before they install, the `verify` of its entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verify {
    /// The gallery's signature, checked as `downloadExtension` checks the product gallery's.
    Gallery,
    /// No signature is asked: the package rests on the TLS connection to the store alone.
    None,
}

impl Verify {
    pub fn parse(value: &Value) -> Option<Verify> {
        match value.as_str()? {
            "gallery" => Some(Verify::Gallery),
            "none" => Some(Verify::None),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Verify::Gallery => "gallery",
            Verify::None => "none",
        }
    }
}

/// Who put a store in the list, which decides how far its own claims are believed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// The setting's default, product.json `extensionStores`.
    Product,
    /// An organization's `ExtensionStores` or `ExtensionGalleryServiceUrl` policy.
    Policy,
    /// The user's settings.
    User,
}

/// `IExtensionGalleryManifest.capabilities.signing`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Signing {
    pub all_private_repository_signed: bool,
    pub all_public_repository_signed: bool,
}

impl Signing {
    /// Whether an extension of the store, private or public, must carry a signature: an unsigned one installs only
    /// through Install Anyway, and its download fails the `NotSigned` check.
    pub fn requires(self, private: bool) -> bool {
        if private { self.all_private_repository_signed } else { self.all_public_repository_signed }
    }
}

/// One store of the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Store {
    /// The store's identity: `metadata.store` of what it installs and its cache folder.
    pub id: String,
    /// Display text only.
    pub name: String,
    pub kind: StoreKind,
    pub url: String,
    pub enabled: bool,
    pub verify: Verify,
    pub origin: Origin,
    pub public_key: Option<String>,
}

impl Store {
    /// Settings affecting the source or its trust policy. A display-name change preserves the source.
    pub fn same_source(&self, other: &Store) -> bool {
        self.id == other.id && self.kind == other.kind && self.url == other.url && self.origin == other.origin && self.verify == other.verify && self.public_key == other.public_key
    }

    /// The `signing` capability its `verify` gives: `gallery` is upstream's product gallery, which signs every public
    /// extension.
    pub fn signing(&self) -> Option<Signing> {
        match self.verify {
            Verify::Gallery => Some(Signing { all_private_repository_signed: false, all_public_repository_signed: true }),
            Verify::None => None,
        }
    }

    /// Whether its claims about an extension are believed (`PrivateMarketplace`, a verified publisher domain) and its
    /// publishers keep upstream's bare trust key: upstream believes its one gallery because the product or a policy
    /// names it, and so does the port for the stores the product or a policy names.
    pub fn is_managed(&self) -> bool {
        self.origin != Origin::User
    }

    /// The authority a trust key names the store's publishers under: none for a managed store; the host and port of a
    /// store the user added, so that one publisher name on two galleries is two publishers.
    pub fn publisher_authority(&self) -> Option<String> {
        if self.kind == StoreKind::Static {
            return Some(static_registry::identity(self));
        }
        if self.is_managed() && !(self.kind == StoreKind::Zed && self.url == zed::CATALOG_URL) {
            return None;
        }
        url_authority(&self.url).map(|(_, authority)| authority.to_ascii_lowercase())
    }

    /// The entry of a store the user adds, without the fields that hold their default.
    pub fn to_value(&self) -> Value {
        let mut entry = Map::new();
        entry.insert("id".into(), self.id.clone().into());
        entry.insert("name".into(), self.name.clone().into());
        entry.insert("type".into(), self.kind.as_str().into());
        entry.insert("url".into(), self.url.clone().into());
        if let Some(key) = &self.public_key {
            entry.insert("publicKey".into(), key.clone().into());
        }
        if !self.enabled {
            entry.insert("enabled".into(), false.into());
        }
        if self.verify != self.kind.default_verify() {
            entry.insert("verify".into(), self.verify.as_str().into());
        }
        Value::Object(entry)
    }

    fn client(&self, product_version: &str, cache: &static_registry::Cache) -> Client {
        match self.kind {
            StoreKind::Static => {
                Client::Static(static_registry::Registry::new(self, product_version, cache))
            }
            StoreKind::VsCode => Client::VsCode(Gallery::new(self, product_version)),
            StoreKind::Zed => Client::Zed(zed::ZedStore { id: self.id.clone(), publisher_authority: self.publisher_authority(), url: self.url.clone(), product_version: product_version.into() }),
        }
    }
}

/// Add Store's probe of a URL: the kind that answers and whether the extensions it lists carry a signature.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Probe {
    pub kind: StoreKind,
    pub signs: bool,
}

/// The protocol of one store. Every call of the stores that depends on the kind is one `match` here, so a new kind is
/// a variant and a file beside `vscode.rs`.
enum Client {
    Static(static_registry::Registry),
    VsCode(Gallery),
    Zed(zed::ZedStore),
}

impl Client {
    fn query(&self, options: &QueryOptions, cursor: &mut Option<PageSnapshot>) -> anyhow::Result<(Vec<GalleryExtension>, usize)> {
        match self {
            Client::Static(registry) => registry.query(options, cursor),
            Client::VsCode(gallery) => gallery.query(options),
            Client::Zed(zed) => zed.query(options),
        }
    }

    fn get_extensions(&self, infos: &[ExtensionInfo], compatible: bool) -> anyhow::Result<Vec<GalleryExtension>> {
        match self {
            Client::Static(registry) => registry.get_extensions(infos),
            Client::VsCode(gallery) => gallery.get_extensions(infos, compatible),
            Client::Zed(zed) => zed.get_extensions(infos),
        }
    }

    fn installable(&self, id: &str, version: Option<&str>, pre_release: bool) -> anyhow::Result<GalleryExtension> {
        match self {
            Client::Static(registry) => registry.installable(id, version, pre_release),
            Client::VsCode(gallery) => gallery.installable_extension(id, version, pre_release),
            Client::Zed(zed) => zed.installable_extension(id, version),
        }
    }

    fn versions(&self, id: &str, uuid: Option<&str>, include_pre_release: bool) -> anyhow::Result<Vec<GalleryVersion>> {
        match self {
            Client::Static(registry) => registry.versions(id, include_pre_release),
            Client::VsCode(gallery) => gallery.get_all_compatible_versions(id, uuid, include_pre_release),
            Client::Zed(zed) => zed.versions(id),
        }
    }

    fn dependencies(&self, id: &str, dependencies: &[String], pack: &[String], installed: &[ScannedExtension], pre_release: bool) -> anyhow::Result<Vec<GalleryExtension>> {
        match self {
            Client::Static(registry) => {
                registry.dependencies(id, dependencies, pack, installed, pre_release)
            }
            Client::VsCode(gallery) => gallery.dependencies_and_packs(id, dependencies, pack, installed, pre_release),
            Client::Zed(_) => Ok(Vec::new()),
        }
    }

    fn download(&self, extension: &GalleryExtension, operation: Operation, folder: &Path, verify_signature: bool) -> anyhow::Result<PathBuf> {
        match self {
            Client::Static(registry) => registry.download(extension, folder),
            Client::VsCode(gallery) => gallery.download(extension, operation, folder, verify_signature),
            Client::Zed(zed) => zed.download(extension, folder),
        }
    }

    fn readme(&self, extension: &GalleryExtension) -> anyhow::Result<String> {
        match self {
            Client::Static(registry) => registry.details(extension, false),
            Client::VsCode(gallery) => gallery.get_readme(extension),
            Client::Zed(zed) => Ok(zed::readme(extension.repository.as_deref(), &extension.name, &extension.description, &zed.product_version)),
        }
    }

    fn changelog(&self, extension: &GalleryExtension) -> anyhow::Result<String> {
        match self {
            Client::Static(registry) => registry.details(extension, true),
            Client::VsCode(gallery) => gallery.get_changelog(extension),
            Client::Zed(_) => Ok(String::new()),
        }
    }

    /// Whether the URL answers the kind's protocol, and whether its extensions are signed.
    fn probe(&self) -> Option<bool> {
        match self {
            Client::Static(_) => None,
            Client::VsCode(gallery) => gallery.probe(),
            Client::Zed(zed) => zed.answers_queries().then_some(false),
        }
    }

    /// The VS Code gallery of a vscode store, for what only that protocol offers (VSIX downloads, language packs).
    fn into_gallery(self) -> Option<Gallery> {
        match self {
            Client::Static(_) => None,
            Client::VsCode(gallery) => Some(gallery),
            Client::Zed(_) => None,
        }
    }
}

/// An entry of the user's `extensions.stores` that is left out, by its index in the array.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingProblem {
    pub index: usize,
    pub message: String,
}

/// The settings the list is made of. `product` is the setting's default, `user` the user's own value.
#[derive(Debug, Clone, Copy, Default)]
pub struct StoreSettings<'a> {
    pub product: Option<&'a Value>,
    pub user: Option<&'a Value>,
    /// The `ExtensionStores` policy: the whole list.
    pub policy: Option<&'a Value>,
    /// `extensions.gallery.serviceUrl` when it is not empty, and whether a policy set it.
    pub service_url: Option<(&'a str, bool)>,
}

/// What locks the list, so that Manage Stores and the setting cannot change it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lock {
    /// The `ExtensionStores` policy.
    Policy,
    /// `extensions.gallery.serviceUrl`, from the settings or its `ExtensionGalleryServiceUrl` policy.
    ServiceUrl,
}

/// What `Stores::updates` asks of an installed extension: its id, uuid and channel, and the store its install recorded.
pub type UpdateQuery = (ExtensionInfo, Option<String>);

/// What an update check found, and the stores that failed to answer: a partial answer keeps its matches
/// and still reports the failure, so an incomplete check never looks successful.
#[derive(Debug, Default)]
pub struct UpdateCheck {
    /// The latest compatible version of each installed extension a store answered for.
    pub extensions: Vec<GalleryExtension>,
    /// One error per store that failed, in the order the stores were asked.
    pub errors: Vec<anyhow::Error>,
}

/// The `UpdateQuery` of an installed extension.
pub fn update_query(extension: &ScannedExtension) -> UpdateQuery {
    let info = ExtensionInfo {
        id: extension.id.clone(),
        uuid: extension.description["uuid"].as_str().map(str::to_owned),
        version: None,
        pre_release: extension.description["preRelease"] == true,
    };
    (info, recorded_source(extension))
}

fn recorded_source(extension: &ScannedExtension) -> Option<String> {
    let store = extension.description[STORE_KEY].as_str()?;
    Some(match extension.description["registrySource"].as_str() {
        Some(source) => format!("{store}@{source}"),
        None => store.to_owned(),
    })
}

/// Where an installed extension updates from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstalledStore<'a> {
    /// Not installed from a store: a VSIX, a folder, a built-in. Updates come from the first store that has it.
    None,
    Enabled(&'a Store),
    Disabled(&'a Store),
    /// The store it came from is no longer in the list: it is never updated.
    Removed(String),
}

/// One store's answer to a search, so that a store that fails leaves the others' results standing.
#[derive(Debug)]
pub struct StorePage {
    pub snapshot: Option<PageSnapshot>,
    /// The store's id.
    pub store: String,
    /// The page and the store's total, or why the store did not answer.
    pub result: Result<(Vec<GalleryExtension>, usize), String>,
}

/// The stores in their order, entries that cannot be used left out.
#[derive(Debug, Clone, Default)]
pub struct Stores {
    stores: Vec<Store>,
    lock: Option<Lock>,
    product_version: String,
    registry_cache: static_registry::Cache,
}

impl Stores {
    pub fn new(stores: Vec<Store>, product_version: &str) -> Stores {
        Stores { stores, lock: None, product_version: product_version.into(), registry_cache: Default::default() }
    }

    /// The list of the settings. The `ExtensionStores` policy is the whole list; else `extensions.gallery.serviceUrl` is
    /// one vscode store; else the product's stores merge with the user's entries by id. The problems name the user's
    /// entries that are left out; one of the product or a policy is reported on stderr.
    pub fn from_settings(settings: &StoreSettings, product_version: &str) -> (Stores, Vec<SettingProblem>) {
        if let Some(policy) = settings.policy {
            let (stores, problems) = full_entries(policy, Origin::Policy);
            report("policy", problems);
            return (Stores { stores, lock: Some(Lock::Policy), product_version: product_version.into(), registry_cache: Default::default() }, Vec::new());
        }
        if let Some((url, policy)) = settings.service_url {
            let origin = if policy { Origin::Policy } else { Origin::User };
            let url = url.trim().trim_end_matches('/');
            let host = url_authority(url).map(|(host, _)| host.to_owned()).unwrap_or_default();
            let entry = serde_json::json!({ "id": store_id_from_host(&host, |_| false), "name": host, "type": "vscode", "url": url });
            let (stores, problems) = full_entries(&Value::Array(vec![entry]), origin);
            report(SERVICE_URL_SETTING, problems);
            return (Stores { stores, lock: Some(Lock::ServiceUrl), product_version: product_version.into(), registry_cache: Default::default() }, Vec::new());
        }
        let (product, problems) = settings.product.map(|product| full_entries(product, Origin::Product)).unwrap_or_default();
        report("product", problems);
        let (stores, problems) = merge(product, settings.user);
        (Stores { stores, lock: None, product_version: product_version.into(), registry_cache: Default::default() }, problems)
    }

    /// `from_settings` of a window's configuration: the setting's default, the user's value, and the policies.
    pub fn from_configuration(configuration: &config::configuration::Configuration, product_version: &str) -> (Stores, Vec<SettingProblem>) {
        let overrides = config::configuration::Overrides::default();
        let stores = configuration.inspect(SETTING, &overrides);
        let service_url = configuration.inspect(SERVICE_URL_SETTING, &overrides);
        let user_service_url = service_url.user_local.value.as_ref().or(service_url.application.value.as_ref());
        let service_url = match (service_url.policy_value.as_ref().and_then(Value::as_str), user_service_url.and_then(Value::as_str)) {
            (Some(url), _) if !url.trim().is_empty() => Some((url, true)),
            (_, Some(url)) if !url.trim().is_empty() => Some((url, false)),
            _ => None,
        };
        let settings = StoreSettings {
            product: stores.default_value.as_ref(),
            user: stores.user_local.value.as_ref().or(stores.application.value.as_ref()),
            policy: stores.policy_value.as_ref(),
            service_url,
        };
        Stores::from_settings(&settings, product_version)
    }

    /// Add Store's probe: the kind whose protocol the URL answers; None when it answers none.
    pub fn probe(url: &str, product_version: &str) -> Option<Probe> {
        let kinds = [StoreKind::VsCode, StoreKind::Zed];
        kinds.into_iter().find_map(|kind| {
            let store = Store {
                id: String::new(),
                name: String::new(),
                kind,
                url: url.into(),
                enabled: true,
                verify: kind.default_verify(),
                public_key: None,
                origin: Origin::User,
            };
            store
                .client(product_version, &Default::default())
                .probe()
                .map(|signs| Probe { kind, signs })
        })
    }

    /// Return the signed registry id only after checking the independently supplied key and revision.
    pub fn probe_static(url: &str, product_version: &str, public_key: &str) -> Option<String> {
        static_registry::probe(url, product_version, public_key).ok()
    }

    /// What locks the list, if anything does.
    pub fn lock(&self) -> Option<Lock> {
        self.lock
    }

    /// Every store, the disabled ones too.
    pub fn all(&self) -> &[Store] {
        &self.stores
    }

    pub fn enabled(&self) -> impl Iterator<Item = &Store> {
        self.stores.iter().filter(|store| store.enabled)
    }

    /// The store of `id`.
    pub fn get(&self, id: &str) -> Option<&Store> {
        self.stores.iter().find(|store| store.id == id)
    }

    /// Resolve an id before trying display names. An earlier store's name must not shadow a recorded id.
    pub fn find(&self, text: &str) -> Option<&Store> {
        self.stores.iter().find(|store| store.id.eq_ignore_ascii_case(text))
            .or_else(|| self.stores.iter().find(|store| store.name.eq_ignore_ascii_case(text)))
    }

    /// The stores of `@store:<text>`: the store `find` gives when it is enabled; empty when there is none.
    pub fn only(&self, text: &str) -> Stores {
        let store = self.find(text).filter(|store| store.enabled);
        Stores { stores: store.cloned().into_iter().collect(), lock: self.lock, product_version: self.product_version.clone(), registry_cache: self.registry_cache.clone() }
    }

    /// The VS Code galleries of the enabled stores, in order, for what only that protocol offers.
    pub fn galleries(&self) -> impl Iterator<Item = Gallery> + '_ {
        self.enabled().filter_map(|store| store.client(&self.product_version, &self.registry_cache).into_gallery())
    }

    /// Whether the store of `extension` requires its signature (`Signing::requires`).
    pub fn requires_signature(&self, extension: &GalleryExtension) -> bool {
        self.get(&extension.store).and_then(Store::signing).is_some_and(|signing| signing.requires(extension.private))
    }

    /// The store an installed extension came from, by the id its install recorded.
    pub fn installed_store(&self, extension: &ScannedExtension) -> InstalledStore<'_> {
        self.recorded_store(recorded_source(extension).as_deref())
    }

    fn recorded_store(&self, id: Option<&str>) -> InstalledStore<'_> {
        let Some(id) = id else { return InstalledStore::None };
        let (id, source) = id
            .split_once('@')
            .map_or((id, None), |(id, source)| (id, Some(source)));
        match self.get(id) {
            Some(store)
                if (store.kind == StoreKind::Static)
                    .then(|| static_registry::identity(store))
                    .as_deref()
                    != source =>
            {
                InstalledStore::Removed(id.into())
            }
            Some(store) if store.enabled => InstalledStore::Enabled(store),
            Some(store) => InstalledStore::Disabled(store),
            None => InstalledStore::Removed(id.into()),
        }
    }

    /// The store an install of `id` comes from: an installed extension's own store, else `requested` (the store of the
    /// row it was installed from), else none, so the enabled stores are asked in order. An installed extension whose
    /// store is disabled or removed is refused.
    pub fn install_store(&self, id: &str, installed: Option<&ScannedExtension>, requested: Option<&str>) -> anyhow::Result<Option<String>> {
        match installed.map(|extension| self.installed_store(extension)) {
            Some(InstalledStore::Enabled(store)) => Ok(Some(store.id.clone())),
            Some(InstalledStore::Disabled(store)) => bail!(InstallError::StoreDisabled(id.into(), store.name.clone())),
            Some(InstalledStore::Removed(store)) => bail!(InstallError::StoreRemoved(id.into(), store)),
            Some(InstalledStore::None) | None => Ok(requested.map(str::to_owned)),
        }
    }

    /// Revalidate the source of a pick or a prompt against the current profile and settings. A display name can
    /// change, but a different source must never inherit the user's choice, even for the same version.
    pub fn check_install_source(&self, id: &str, installed: Option<&ScannedExtension>, source: &Store) -> anyhow::Result<()> {
        let selected = self.install_store(id, installed, Some(&source.id))?;
        let active = self.enabled_store(id, &source.id)?;
        if selected.as_deref() != Some(source.id.as_str()) || !active.same_source(source) {
            bail!(InstallError::SourceChanged(id.into()));
        }
        Ok(())
    }

    /// The enabled store `id`, or why there is none.
    fn enabled_store(&self, extension: &str, id: &str) -> anyhow::Result<&Store> {
        match self.get(id) {
            Some(store) if store.enabled => Ok(store),
            Some(store) => bail!(InstallError::StoreDisabled(extension.into(), store.name.clone())),
            None => bail!(InstallError::StoreRemoved(extension.into(), id.into())),
        }
    }

    /// The stores to ask for `extension`: `store` alone, else every enabled store in order.
    fn stores_for(&self, extension: &str, store: Option<&str>) -> anyhow::Result<Vec<&Store>> {
        let stores: Vec<&Store> = match store {
            Some(store) => vec![self.enabled_store(extension, store)?],
            None => self.enabled().collect(),
        };
        if stores.is_empty() {
            bail!(InstallError::NoStore(extension.into()));
        }
        Ok(stores)
    }

    /// `query` in every enabled store at once: one page per store, in order.
    pub fn search(&self, options: &QueryOptions) -> Vec<StorePage> {
        let pages: Vec<(String, usize)> = self.enabled().map(|store| (store.id.clone(), options.page_number)).collect();
        self.search_pages(&pages, options)
    }

    /// `query` at a page of its own in each named enabled store at once, in the order given: the pager asks only the
    /// stores with more results, each for its next page.
    pub fn search_pages(&self, pages: &[(String, usize)], options: &QueryOptions) -> Vec<StorePage> {
        self.search_pages_with_snapshots(pages, options, &[])
    }

    /// One page on the caller's worker. A streaming view already schedules each store independently.
    pub fn search_page(&self, id: &str, options: &QueryOptions, snapshot: Option<PageSnapshot>) -> Option<StorePage> {
        let store = self.get(id).filter(|store| store.enabled)?;
        Some(self.search_store(store, options, snapshot))
    }

    pub fn search_pages_with_snapshots(&self, pages: &[(String, usize)], options: &QueryOptions, snapshots: &[(String, PageSnapshot)]) -> Vec<StorePage> {
        std::thread::scope(|scope| {
            let searches: Vec<_> = pages
                .iter()
                .filter_map(|(id, page)| self.get(id).filter(|store| store.enabled).map(|store| (store, *page)))
                .map(|(store, page)| scope.spawn(move || self.search_store(store, &QueryOptions { page_number: page, ..options.clone() }, snapshots.iter().find(|(id, _)| id == &store.id).map(|(_, snapshot)| snapshot.clone()))))
                .collect();
            searches.into_iter().map(|search| search.join().expect("a store search does not panic")).collect()
        })
    }

    fn search_store(&self, store: &Store, options: &QueryOptions, mut snapshot: Option<PageSnapshot>) -> StorePage {
        let result = store.client(&self.product_version, &self.registry_cache).query(options, &mut snapshot);
        StorePage { store: store.id.clone(), snapshot, result: result.map_err(|error| format!("{error:#}")) }
    }

    /// `getExtensions` across the enabled stores in order: each store is asked for the ids no earlier store had. An id
    /// that no store had while a store failed answers that store's error.
    pub fn get_extensions(&self, infos: &[ExtensionInfo], compatible: bool) -> anyhow::Result<Vec<GalleryExtension>> {
        self.get_extensions_while(infos, compatible, || true).expect("an unconditional lookup stays live")
    }

    /// An ordered lookup can outlive its view while one store answers. Stop before asking another store and
    /// discard any partial results when the view retires the query.
    pub fn get_extensions_while(&self, infos: &[ExtensionInfo], compatible: bool, is_live: impl Fn() -> bool) -> Option<anyhow::Result<Vec<GalleryExtension>>> {
        let mut found: Vec<GalleryExtension> = Vec::new();
        let mut errors = Vec::new();
        for store in self.enabled() {
            let wanted: Vec<ExtensionInfo> = infos.iter().filter(|info| !found.iter().any(|extension| extension.id.eq_ignore_ascii_case(&info.id))).cloned().collect();
            if wanted.is_empty() {
                break;
            }
            if !is_live() {
                return None;
            }
            match self.ask(store, &wanted, compatible) {
                Ok(extensions) => found.extend(extensions),
                Err(error) => errors.push(error),
            }
        }
        if !is_live() {
            return None;
        }
        let missing = infos.iter().any(|info| !found.iter().any(|extension| extension.id.eq_ignore_ascii_case(&info.id)));
        if missing && !errors.is_empty() {
            return Some(Err(errors.remove(0)));
        }
        Some(Ok(infos.iter().filter_map(|info| found.iter().find(|extension| extension.id.eq_ignore_ascii_case(&info.id)).cloned()).collect()))
    }

    /// `getExtensions` in one store, its answer kept to the ids asked: a store never answers for another's extension.
    fn ask(&self, store: &Store, infos: &[ExtensionInfo], compatible: bool) -> anyhow::Result<Vec<GalleryExtension>> {
        let extensions = store.client(&self.product_version, &self.registry_cache).get_extensions(infos, compatible).map_err(|error| anyhow::anyhow!("{}: {error:#}", store.name))?;
        Ok(extensions.into_iter().filter(|extension| infos.iter().any(|info| info.id.eq_ignore_ascii_case(&extension.id))).collect())
    }

    /// `installable_extension` in `store`, else in the first enabled store that has the extension.
    pub fn installable_extension(&self, id: &str, version: Option<&str>, pre_release: bool, store: Option<&str>) -> anyhow::Result<GalleryExtension> {
        let mut last_error = None;
        let skip_zed = store.is_none() && zed::zed_id(id).is_none();
        for store in self.stores_for(id, store)? {
            if skip_zed && store.kind == StoreKind::Zed {
                continue;
            }
            match store.client(&self.product_version, &self.registry_cache).installable(id, version, pre_release) {
                Ok(extension) => return Ok(extension),
                Err(error) => last_error = Some(error),
            }
        }
        Err(last_error.unwrap_or_else(|| InstallError::NotFound(id.into(), None).into()))
    }

    /// `getAllDepsAndPackExtensions` in `store`, else in the first enabled store: what an install brings along.
    pub fn dependencies_and_packs(&self, store: Option<&str>, id: &str, dependencies: &[String], pack: &[String], installed: &[ScannedExtension], pre_release: bool) -> anyhow::Result<Vec<GalleryExtension>> {
        if dependencies.is_empty() && pack.is_empty() {
            return Ok(Vec::new());
        }
        let store = self.stores_for(id, store)?[0];
        store.client(&self.product_version, &self.registry_cache).dependencies(id, dependencies, pack, installed, pre_release)
    }

    /// `getAllCompatibleVersions` in `store`, else in the first enabled store that knows the extension; an earlier
    /// store's error wins over a later store's empty answer.
    pub fn get_all_compatible_versions(&self, id: &str, uuid: Option<&str>, include_pre_release: bool, store: Option<&str>) -> anyhow::Result<Vec<GalleryVersion>> {
        Ok(self.compatible_versions_with_store(id, uuid, include_pre_release, store)?.map(|(_, versions)| versions).unwrap_or_default())
    }

    /// Keep the answering store with the versions so the install can use the same source after the picker closes.
    pub fn compatible_versions_with_store(&self, id: &str, uuid: Option<&str>, include_pre_release: bool, store: Option<&str>) -> anyhow::Result<Option<(Store, Vec<GalleryVersion>)>> {
        let mut last = Ok(None);
        for store in self.stores_for(id, store)? {
            let versions = store.client(&self.product_version, &self.registry_cache).versions(id, uuid, include_pre_release);
            match versions {
                Ok(versions) if !versions.is_empty() => return Ok(Some((store.clone(), versions))),
                Ok(_) => {}
                Err(error) => last = Err(error),
            }
        }
        last
    }

    /// The latest compatible version of each installed user extension in the store it came from; one not installed from
    /// a store asks the enabled stores in order. An extension whose store is disabled or removed is not asked for.
    pub fn updates(&self, installed: &[UpdateQuery]) -> UpdateCheck {
        let mut by_store: Vec<(&Store, Vec<ExtensionInfo>)> = Vec::new();
        let mut storeless = Vec::new();
        for (info, store) in installed {
            match self.recorded_store(store.as_deref()) {
                InstalledStore::Enabled(store) => match by_store.iter_mut().find(|(asked, _)| asked.id == store.id) {
                    Some((_, infos)) => infos.push(info.clone()),
                    None => by_store.push((store, vec![info.clone()])),
                },
                InstalledStore::None => storeless.push(info.clone()),
                InstalledStore::Disabled(_) | InstalledStore::Removed(_) => {}
            }
        }
        let mut found = Vec::new();
        let mut errors = Vec::new();
        for (store, infos) in by_store {
            match self.ask(store, &infos, true) {
                Ok(extensions) => found.extend(extensions),
                Err(error) => errors.push(error),
            }
        }
        // A storeless extension belongs to the first enabled store that has it, so a store that fails
        // ends the lookup for the ids still left: a later store must not take them over (rscode#2118).
        let mut storeless_found: Vec<GalleryExtension> = Vec::new();
        for store in self.enabled() {
            let wanted: Vec<ExtensionInfo> = storeless.iter().filter(|info| !storeless_found.iter().any(|extension| extension.id.eq_ignore_ascii_case(&info.id))).cloned().collect();
            if wanted.is_empty() {
                break;
            }
            match self.ask(store, &wanted, true) {
                Ok(extensions) => storeless_found.extend(extensions),
                Err(error) => {
                    errors.push(error);
                    break;
                }
            }
        }
        found.extend(storeless.iter().filter_map(|info| storeless_found.iter().find(|extension| extension.id.eq_ignore_ascii_case(&info.id)).cloned()));
        UpdateCheck { extensions: found, errors }
    }

    /// The client of the store an extension came from.
    fn client_of(&self, extension: &GalleryExtension) -> anyhow::Result<Client> {
        match self.get(&extension.store) {
            Some(store)
                if store.kind != extension.store_kind
                    || (store.kind == StoreKind::Static
                        && (!store.enabled
                            || store.publisher_authority() != extension.publisher_authority)) =>
            {
                bail!(InstallError::SourceChanged(extension.id.clone()))
            }
            Some(store) => Ok(store.client(&self.product_version, &self.registry_cache)),
            None => bail!(InstallError::StoreRemoved(extension.id.clone(), extension.store.clone())),
        }
    }

    /// `ExtensionsDownloader.download` into the store's folder of `folder` with the checks of the extension's store.
    pub fn download(&self, extension: &GalleryExtension, operation: Operation, folder: &Path, verify_signature: bool) -> anyhow::Result<PathBuf> {
        static CLEAN_UP: std::sync::Once = std::sync::Once::new();
        CLEAN_UP.call_once(|| clean_up_downloads(folder));
        self.client_of(extension)?.download(extension, operation, folder, verify_signature)
    }

    /// `download` of each extension, `OVERLAP` at once: their files in the same order, or the first error once the
    /// others ended (`joinAllSettled`). What they downloaded stays in `folder` for the next try.
    pub fn download_all(&self, extensions: &[GalleryExtension], operation: Operation, folder: &Path, verify_signature: bool) -> anyhow::Result<Vec<PathBuf>> {
        overlapping(extensions, |extension| self.download(extension, operation, folder, verify_signature)).into_iter().collect()
    }

    /// The workbench narrows the list to a single VSIX source before opening the pickers.
    pub fn vsix_versions(&self, id: &str) -> anyhow::Result<Vec<GalleryVersion>> {
        if let Some(gallery) = self.galleries().next() {
            return gallery.get_all_versions(id);
        }
        self.get_all_compatible_versions(id, None, true, None)
    }

    pub fn vsix_for_platform(&self, info: &ExtensionInfo, compatible: bool, platform: &'static str) -> anyhow::Result<Vec<GalleryExtension>> {
        let infos = std::slice::from_ref(info);
        if let Some(gallery) = self.galleries().next() {
            return gallery.get_extensions_for_platform(infos, compatible, platform);
        }
        self.get_extensions(infos, compatible)
    }

    pub fn save_vsix(&self, extension: &GalleryExtension, location: &Path) -> anyhow::Result<()> {
        match self.client_of(extension)? {
            Client::VsCode(gallery) => gallery.download_to(extension, location),
            Client::Static(registry) => registry.save(extension, location),
            Client::Zed(_) => bail!("A Zed package is not a VSIX"),
        }
    }

    pub fn get_readme(&self, extension: &GalleryExtension) -> anyhow::Result<String> {
        self.client_of(extension)?.readme(extension)
    }

    pub fn get_changelog(&self, extension: &GalleryExtension) -> anyhow::Result<String> {
        self.client_of(extension)?.changelog(extension)
    }
}

/// NSURLSession opens 6 connections to an HTTP/1.1 host. A request past them waits with its timeout running.
pub const OVERLAP: usize = 6;

/// `ask` for each item, `OVERLAP` at once, the answers in the items' order. A thread ends with its first failure, so a
/// store that never answers costs one timeout and not one per item.
fn overlapping<T: Sync, R: Send + Sync>(items: &[T], ask: impl Fn(&T) -> anyhow::Result<R> + Sync) -> Vec<anyhow::Result<R>> {
    let answers: Vec<OnceLock<anyhow::Result<R>>> = items.iter().map(|_| OnceLock::new()).collect();
    let next = AtomicUsize::new(0);
    let take = || {
        let index = next.fetch_add(1, Ordering::Relaxed);
        Some((index, items.get(index)?))
    };
    std::thread::scope(|scope| {
        for _ in 0..OVERLAP.min(items.len()) {
            scope.spawn(|| {
                while let Some((index, item)) = take() {
                    if answers[index].get_or_init(|| ask(item)).is_err() {
                        return;
                    }
                }
            });
        }
    });
    answers.into_iter().map(|answer| answer.into_inner().unwrap_or_else(|| Err(anyhow::anyhow!("Not asked: the requests before it failed.")))).collect()
}

/// A problem of a list that is not the user's, which no settings.json marker can show.
fn report(source: &str, problems: Vec<SettingProblem>) {
    for problem in problems {
        eprintln!("[extensions] {source} store {}: {}", problem.index, problem.message);
    }
}

/// The stores of a full list (the product's or a policy's): each entry names every field but `enabled` and `verify`.
fn full_entries(value: &Value, origin: Origin) -> (Vec<Store>, Vec<SettingProblem>) {
    let mut stores: Vec<Store> = Vec::new();
    let mut problems = Vec::new();
    for (index, entry) in value.as_array().into_iter().flatten().enumerate() {
        match added_store(entry, origin).and_then(|store| unique(&stores, store)) {
            Ok(store) => stores.push(store),
            Err(message) => problems.push(SettingProblem { index, message }),
        }
    }
    (stores, problems)
}

/// The product's stores merged with the user's entries by id: an entry with a product store's id changes only the
/// fields it names, any other entry adds a store. The order is the product's stores the user does not name, then the
/// user's entries in their order.
fn merge(product: Vec<Store>, user: Option<&Value>) -> (Vec<Store>, Vec<SettingProblem>) {
    let entries = user.and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    let named = |store: &Store| entries.iter().any(|entry| entry["id"].as_str() == Some(store.id.as_str()));
    let mut stores: Vec<Store> = product.iter().filter(|store| !named(store)).cloned().collect();
    let mut seen: Vec<&str> = Vec::new();
    let mut problems = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        let id = entry["id"].as_str().unwrap_or_default();
        let store = if !id.is_empty() && seen.contains(&id) {
            Err(format!("The store '{id}' is listed more than once; only the first entry is used."))
        } else {
            match product.iter().find(|store| store.id == id) {
                Some(store) => Ok(changed_store(store, entry)),
                None => added_store(entry, Origin::User).map(|store| (store, None)),
            }
        };
        seen.push(id);
        match store.and_then(|(store, problem)| Ok((unique(&stores, store)?, problem))) {
            Ok((store, problem)) => {
                stores.push(store);
                problems.extend(problem.map(|message| SettingProblem { index, message }));
            }
            Err(message) => problems.push(SettingProblem { index, message }),
        }
    }
    (stores, problems)
}

/// `store`, unless an earlier store has its id or its URL.
fn unique(stores: &[Store], store: Store) -> Result<Store, String> {
    if let Some(other) = stores.iter().find(|other| other.id == store.id) {
        return Err(format!("The store '{}' is listed more than once; only the first entry is used.", other.id));
    }
    if let Some(other) = stores.iter().find(|other| same_url(&other.url, &store.url)) {
        return Err(format!("The store '{}' has the URL of the store '{}'; only the first entry is used.", store.id, other.id));
    }
    Ok(store)
}

/// The store of an entry that names every field but `enabled` (true) and `verify` (its kind's); fields it does not
/// know are ignored.
fn added_store(entry: &Value, origin: Origin) -> Result<Store, String> {
    let id = entry["id"].as_str().filter(|id| is_store_id(id)).ok_or_else(|| "A store is ignored: its id must be lower-case letters, digits and '-', and not a device name.".to_owned())?;
    let fields = || -> Result<Store, String> {
        let kind = kind(&entry["type"])?;
        let url = store_url(&entry["url"])?;
        let name = text(entry, "name")?.unwrap_or(id);
        let enabled = flag(entry, "enabled")?.unwrap_or(true);
        let verify = verify(entry)?.unwrap_or(kind.default_verify());
        check_verification(kind, verify)?;
        let public_key = static_registry::pin(kind, entry)?;
        Ok(Store {
            id: id.into(),
            name: name.into(),
            kind,
            url,
            enabled,
            verify,
            origin,
            public_key,
        })
    };
    fields().map_err(|reason| format!("The store '{id}' is ignored: {reason}"))
}

/// A product store with the fields the user's entry changes, and why a field it names was not used. A field this build
/// cannot honor turns the store off, as an entry asking for a check or a protocol the build lacks must not install
/// with less; a URL of the user's makes it the user's store.
fn changed_store(product: &Store, entry: &Value) -> (Store, Option<String>) {
    let mut store = product.clone();
    let id = &product.id;
    let mut changes = || -> Result<(), String> {
        if let Some(kind) = entry.get("type") {
            store.kind = self::kind(kind)?;
        }
        if let Some(url) = entry.get("url") {
            store.url = store_url(url)?;
            if store.url != product.url {
                store.origin = Origin::User;
            }
        }
        if product.kind == StoreKind::Static {
            if store.kind != product.kind
                || store.url != product.url
                || entry
                    .get("publicKey")
                    .is_some_and(|key| key.as_str() != product.public_key.as_deref())
            {
                return Err("a product registry's URL, protocol and public key are pinned.".into());
            }
        } else {
            store.public_key = static_registry::pin(store.kind, entry)?;
            if store.kind == StoreKind::Static {
                store.origin = Origin::User;
            }
        }
        // An exception for a pinned source catalog must never carry over to another endpoint or protocol.
        if product.url == zed::CATALOG_URL && (store.url != product.url || store.kind != product.kind) {
            store.verify = store.kind.default_verify();
        }
        if let Some(name) = text(entry, "name")? {
            store.name = name.into();
        }
        if let Some(enabled) = flag(entry, "enabled")? {
            store.enabled = enabled;
        }
        if let Some(verify) = verify(entry)? {
            store.verify = verify;
        }
        check_verification(store.kind, store.verify)
    };
    match changes() {
        Ok(()) => (store, None),
        Err(reason) => (Store { enabled: false, ..product.clone() }, Some(format!("The store '{id}' is turned off: {reason}"))),
    }
}

fn check_verification(kind: StoreKind, verify: Verify) -> Result<(), String> {
    if kind == StoreKind::Static && verify == Verify::None {
        return Err("static registries require signature verification.".into());
    }
    if kind == StoreKind::Zed && verify != Verify::None {
        return Err("Zed packages are unsigned. Set 'verify' to 'none' to allow them.".into());
    }
    Ok(())
}

fn kind(kind: &Value) -> Result<StoreKind, String> {
    kind.as_str()
        .and_then(StoreKind::parse)
        .ok_or_else(|| "its type must be \"vscode\", \"zed\" or \"static\".".to_owned())
}

fn text<'a>(entry: &'a Value, key: &str) -> Result<Option<&'a str>, String> {
    match entry.get(key) {
        None => Ok(None),
        Some(Value::String(text)) if !text.trim().is_empty() => Ok(Some(text.trim())),
        Some(_) => Err(format!("its {key} must be a text.")),
    }
}

fn flag(entry: &Value, key: &str) -> Result<Option<bool>, String> {
    match entry.get(key) {
        None => Ok(None),
        Some(Value::Bool(flag)) => Ok(Some(*flag)),
        Some(_) => Err(format!("its {key} must be true or false.")),
    }
}

fn verify(entry: &Value) -> Result<Option<Verify>, String> {
    match entry.get("verify") {
        None => Ok(None),
        Some(value) => Verify::parse(value).map(Some).ok_or_else(|| "its verify must be \"gallery\" or \"none\".".to_owned()),
    }
}

fn store_url(url: &Value) -> Result<String, String> {
    let url = url.as_str().map(|url| url.trim().trim_end_matches('/')).unwrap_or_default();
    if !is_store_url(url) {
        return Err("its URL must start with https://, or with http:// for localhost.".into());
    }
    Ok(url.into())
}

/// A store id: lower-case ASCII letters, digits and `-`, at most 64, and not a name Windows keeps for a device, as it
/// names a cache folder.
pub fn is_store_id(id: &str) -> bool {
    const DEVICES: [&str; 4] = ["con", "prn", "aux", "nul"];
    let device = DEVICES.contains(&id) || ((id.starts_with("com") || id.starts_with("lpt")) && id.len() == 4 && id.as_bytes()[3].is_ascii_digit());
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-') && !device
}

/// Add Store's id for a store on `host`: the host's letters and digits joined by `-`, numbered when `taken` says the id
/// is in use.
pub fn store_id_from_host(host: &str, taken: impl Fn(&str) -> bool) -> String {
    let mut base = String::new();
    for part in host.to_ascii_lowercase().split(|c: char| !c.is_ascii_alphanumeric()).filter(|part| !part.is_empty()) {
        if !base.is_empty() {
            base.push('-');
        }
        base.push_str(part);
    }
    base.truncate(60);
    let base = if is_store_id(&base) { base } else { format!("store-{base}").trim_end_matches('-').to_owned() };
    std::iter::once(base.clone()).chain((2..).map(|number| format!("{base}-{number}"))).find(|id| !taken(id)).expect("an unused id")
}

/// A URL's host and its authority (the host with its port, and user info if any); None when it has no host.
pub fn url_authority(url: &str) -> Option<(&str, &str)> {
    let (_, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host_and_port = authority.rsplit_once('@').map_or(authority, |(_, host)| host);
    let host = match host_and_port.strip_prefix('[') {
        Some(bracketed) => bracketed.split_once(']').map(|(host, _)| host)?,
        None => host_and_port.split(':').next().unwrap_or_default(),
    };
    (!host.is_empty()).then_some((host, authority))
}

/// Two store URLs are one store when their scheme and authority match ignoring case and their paths match exactly.
pub fn same_url(a: &str, b: &str) -> bool {
    let split = |url: &str| -> (String, String) {
        let (scheme, rest) = url.split_once("://").unwrap_or(("", url));
        let (authority, path) = rest.find('/').map_or((rest, ""), |slash| rest.split_at(slash));
        (format!("{scheme}://{authority}").to_ascii_lowercase(), path.to_owned())
    };
    split(a) == split(b)
}

/// A store URL: https, or http on the loopback host, where no network carries the packages. No user info and no
/// `\` either: WHATWG parsers read `https://a.example\@b.example` as host `a.example`, this one as `b.example`.
pub fn is_store_url(url: &str) -> bool {
    let Some((scheme, _)) = url.split_once("://") else { return false };
    let Some((host, authority)) = url_authority(url) else { return false };
    if authority.contains('@') || url.chars().any(|c| c == '\\' || c.is_whitespace() || c.is_control()) {
        return false;
    }
    match scheme.to_ascii_lowercase().as_str() {
        "https" => true,
        "http" => ["localhost", "127.0.0.1", "::1"].iter().any(|loopback| host.eq_ignore_ascii_case(loopback)),
        _ => false,
    }
}

/// `getTargetPlatform(platform, arch)`; also the update feed's platform name.
#[cfg(target_os = "macos")]
pub const CURRENT_TARGET_PLATFORM: &str = if cfg!(target_arch = "aarch64") { "darwin-arm64" } else { "darwin-x64" };
#[cfg(target_os = "linux")]
pub const CURRENT_TARGET_PLATFORM: &str = if cfg!(target_arch = "aarch64") { "linux-arm64" } else { "linux-x64" };
#[cfg(target_os = "windows")]
pub const CURRENT_TARGET_PLATFORM: &str = if cfg!(target_arch = "aarch64") { "win32-arm64" } else { "win32-x64" };
pub const UNDEFINED: &str = "undefined";
pub const UNIVERSAL: &str = "universal";
pub const UNKNOWN: &str = "unknown";

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Asset {
    pub uri: String,
    pub fallback_uri: String,
}

/// `IGalleryExtension`, with the store it came from.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct GalleryExtension {
    pub store_kind: StoreKind,
    pub authors: Vec<String>,
    pub provides: Vec<String>,
    pub id: String,
    pub uuid: String,
    pub name: String,
    pub version: String,
    pub display_name: String,
    pub publisher_id: String,
    pub publisher: String,
    pub publisher_display_name: String,
    pub description: String,
    pub install_count: f64,
    pub rating: f64,
    pub rating_count: f64,
    pub categories: Vec<String>,
    pub tags: Vec<String>,
    pub release_date: String,
    pub last_updated: String,
    pub all_target_platforms: Vec<&'static str>,
    pub target_platform: &'static str,
    pub is_pre_release_version: bool,
    pub has_pre_release_version: bool,
    pub engine: String,
    pub dependencies: Vec<String>,
    pub extension_pack: Vec<String>,
    pub localized_languages: Vec<String>,
    pub download: Asset,
    pub manifest: Option<Asset>,
    pub readme: Option<Asset>,
    pub changelog: Option<Asset>,
    pub license: Option<Asset>,
    pub icon: Option<Asset>,
    pub signature: Option<Asset>,
    pub registry_package: Option<std::sync::Arc<RegistryPackage>>,
    pub public_key: Option<String>,
    pub repository: Option<String>,
    pub preview: bool,
    pub is_signed: bool,
    pub blocked: bool,
    pub private: bool,
    pub detail_link: String,
    /// `publisherLink`: none, as the Open VSX product configuration has no `publisherUrl`.
    pub publisher_link: Option<String>,
    /// `publisherDomain`: the domain link and whether the gallery verified it.
    pub publisher_domain: Option<(String, bool)>,
    /// The id of the store it came from.
    pub store: String,
    /// The store's `publisher_authority`.
    pub publisher_authority: Option<String>,
}

impl GalleryExtension {
    pub fn display_name_or_id(&self) -> &str {
        if self.display_name.is_empty() { &self.id } else { &self.display_name }
    }

    /// The key of `extensions.trustedPublishers`: the lower-case publisher, after its store's authority when it has one
    /// (`<host>/<publisher>`).
    pub fn publisher_trust_key(&self) -> String {
        let publisher = self.publisher.to_lowercase();
        match &self.publisher_authority {
            Some(authority) => format!("{authority}/{publisher}"),
            None => publisher,
        }
    }
}

/// A trust key's authority, if any, and its publisher: the reverse of `GalleryExtension::publisher_trust_key`.
pub fn split_trust_key(key: &str) -> (Option<&str>, &str) {
    match key.split_once('/') {
        Some((authority, publisher)) => (Some(authority), publisher),
        None => (None, key),
    }
}

/// `TargetPlatformToString`.
pub fn target_platform_label(platform: &str) -> &str {
    match platform {
        "win32-x64" => "Windows 64 bit",
        "win32-arm64" => "Windows ARM",
        "linux-x64" => "Linux 64 bit",
        "linux-armhf" => "Linux ARM",
        "alpine-x64" => "Alpine Linux 64 bit",
        "alpine-arm64" => "Alpine ARM 64",
        "web" => "Web",
        "linux-arm64" => "Linux ARM 64",
        "darwin-x64" => "Mac",
        "darwin-arm64" => "Mac Silicon",
        platform => platform,
    }
}

/// `IGalleryExtensionVersion`.
#[derive(Debug, Clone, PartialEq)]
pub struct GalleryVersion {
    pub version: String,
    /// `lastUpdated`, an ISO date.
    pub date: String,
    pub is_pre_release_version: bool,
    pub target_platforms: Vec<&'static str>,
}

/// `IExtensionInfo`.
#[derive(Debug, Clone, Default)]
pub struct ExtensionInfo {
    pub id: String,
    pub uuid: Option<String>,
    pub version: Option<String>,
    pub pre_release: bool,
}

/// `IQueryOptions`.
#[derive(Debug, Clone, Default)]
pub struct QueryOptions {
    pub text: String,
    pub page_size: Option<usize>,
    /// The pager's page, from 1; 0 reads as 1.
    pub page_number: usize,
    pub sort_by: Option<SortBy>,
    pub sort_order: Option<u8>,
    pub include_pre_release: bool,
}

/// `SortBy` with the values of the gallery manifest's sorting capability.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortBy {
    NoneOrRelevance = 0,
    LastUpdatedDate = 1,
    Title = 2,
    PublisherName = 3,
    InstallCount = 4,
    AverageRating = 6,
    PublishedDate = 10,
    WeightedRating = 12,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    Install,
    Update,
}

/// `ExtensionKey.toString()`: `<id>-<version>`, with `-<targetPlatform>` unless the gallery names none.
pub fn extension_key(extension: &GalleryExtension) -> String {
    match extension.target_platform {
        UNDEFINED => format!("{}-{}", extension.id, extension.version),
        platform => format!("{}-{}-{platform}", extension.id, extension.version),
    }
}

/// `EXTENSION_IDENTIFIER_REGEX`.
pub fn is_extension_identifier(id: &str) -> bool {
    let part = |part: &str| part.chars().next().is_some_and(|first| first.is_ascii_alphanumeric()) && part.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    id.split_once('.').is_some_and(|(publisher, name)| part(publisher) && part(name))
}

fn replace(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    use std::io::Write;
    let tmp = temporary_location(path)?;
    let mut file = std::fs::File::create_new(&tmp)?;
    let result = file.write_all(bytes).and_then(|_| file.sync_all());
    drop(file);
    if let Err(error) = result.and_then(|_| std::fs::rename(&tmp, path)) {
        let _ = std::fs::remove_file(tmp);
        return Err(error.into());
    }
    Ok(())
}

/// Where `replace` writes before the rename. It starts with a `.`, as `ExtensionsDownloader` names its `.<uuid>`, so
/// `clean_up_downloads` never reads it as a package: `a.b-2.0.0-linux-x64.<n>.tmp` would parse as version 2.0.0.
fn temporary_location(path: &Path) -> anyhow::Result<PathBuf> {
    let name = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    Ok(path.with_file_name(format!(".{name}.{}.tmp", getrandom::u64()?)))
}

/// `ExtensionsDownloader`'s `cache`.
const CACHED_PACKAGES: usize = 20;

/// `ExtensionsDownloader.cleanUp`, per store folder.
pub fn clean_up_downloads(folder: &Path) {
    let mut newest: HashMap<(std::ffi::OsString, String), ((u64, u64, u64), PathBuf, std::time::SystemTime)> = HashMap::new();
    let mut outdated = Vec::new();
    for store in std::fs::read_dir(folder).into_iter().flatten().flatten() {
        for package in std::fs::read_dir(store.path()).into_iter().flatten().flatten() {
            let name = package.file_name();
            let Some((id, version)) = name.to_str().and_then(parse_extension_key) else { continue };
            let Ok(modified) = package.metadata().and_then(|metadata| metadata.modified()) else { continue };
            let key = (store.file_name(), id.to_lowercase());
            if newest.get(&key).is_none_or(|(kept, ..)| version > *kept) {
                outdated.extend(newest.insert(key, (version, package.path(), modified)).map(|(_, older, _)| older));
            } else {
                outdated.push(package.path());
            }
        }
    }
    let mut kept: Vec<_> = newest.into_values().collect();
    kept.sort_by_key(|(_, _, modified)| *modified);
    let surplus = kept.len().saturating_sub(CACHED_PACKAGES);
    outdated.extend(kept.into_iter().take(surplus).map(|(_, path, _)| path));
    for path in outdated {
        let _ = std::fs::remove_file(path);
    }
}

/// `ExtensionKey.parse`.
fn parse_extension_key(key: &str) -> Option<(&str, (u64, u64, u64))> {
    key.match_indices('-').rev().find_map(|(at, _)| {
        let (id, rest) = (&key[..at], &key[at + 1..]);
        let version = match rest.split_once('-') {
            Some((_, "")) => return None,
            Some((version, _)) => version,
            None => rest,
        };
        let number = |part: &str| if part.bytes().all(|byte| byte.is_ascii_digit()) { part.parse::<u64>().ok() } else { None };
        let mut parts = version.split('.').map(number);
        let (Some(Some(major)), Some(Some(minor)), Some(Some(patch)), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else { return None };
        id.split_once('.').filter(|(publisher, name)| !publisher.is_empty() && !name.is_empty()).map(|_| (id, (major, minor, patch)))
    })
}

/// Where the package of `extension` is kept in `folder` (`CachedExtensionVSIXs`): its store's folder, so that two
/// stores' packages of one id and version stay apart, and the extension's key, which the store chose and which is
/// checked to be one plain file name.
pub fn download_location(extension: &GalleryExtension, folder: &Path) -> anyhow::Result<PathBuf> {
    let key = extension_key(extension).to_lowercase();
    if !is_folder_name(&key) {
        bail!("The store '{}' sent an invalid extension id or version: '{key}'.", extension.store);
    }
    let folder = folder.join(&extension.store);
    std::fs::create_dir_all(&folder)?;
    Ok(folder.join(key))
}

/// A name that stays one entry of the folder it is joined to on every platform: not empty, no separator, no drive or
/// stream `:`, no `..`, no leading `.` (an install in progress), no trailing `.` or space and no control character,
/// which Windows drops or refuses.
pub(crate) fn is_folder_name(name: &str) -> bool {
    !name.is_empty() && !name.starts_with('.') && !name.ends_with(['.', ' ']) && !name.contains(['/', '\\', ':']) && !name.contains("..") && !name.chars().any(char::is_control)
}

#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
#[cfg(test)]
mod tests;
