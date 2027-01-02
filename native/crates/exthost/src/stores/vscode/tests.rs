use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use super::*;
use crate::stores::test_support::{Answer, VSCODE_YAML, gallery_entry, serve_answers, serve_gallery, vscode_store};
use crate::stores::{Origin, extension_key};

/// The client of the product's Open VSX store.
fn open_vsx(product_version: &str) -> Gallery {
    Gallery::new(&Store { origin: Origin::Product, ..vscode_store("open-vsx", "https://open-vsx.org/vscode/gallery") }, product_version)
}

fn local(url: &str, product_version: &str) -> Gallery {
    Gallery::new(&vscode_store("local", url), product_version)
}

fn version(number: &str, platform: Option<&str>) -> Value {
    json!({ "version": number, "targetPlatform": platform })
}

fn pre_release(number: &str, platform: Option<&str>) -> Value {
    json!({ "version": number, "targetPlatform": platform, "properties": [{ "key": "Microsoft.VisualStudio.Code.PreRelease", "value": "true" }] })
}

fn sorted(mut versions: Vec<Value>, platform: &str) -> Vec<Value> {
    sort_extension_versions(&mut versions, platform);
    versions
}

#[test]
fn sorting_extension_versions() {
    let single = vec![version("1.1.2", None)];
    assert_eq!(sorted(single.clone(), "darwin-x64"), single);
    let preferred = vec![version("1.1.2", Some("darwin-x64"))];
    assert_eq!(sorted(preferred.clone(), "darwin-x64"), preferred);
    let other = vec![version("1.1.2", Some("darwin-arm64"))];
    assert_eq!(sorted(other.clone(), "win32-x64"), other);
    let plain = vec![version("1.2.4", None), version("1.1.3", None), version("1.1.2", None), version("1.1.1", None)];
    assert_eq!(sorted(plain.clone(), "win32-arm64"), plain);

    let v = vec![version("1.2.4", Some("darwin-arm64")), version("1.2.4", Some("win32-arm64")), version("1.2.4", Some("linux-arm64")), version("1.1.3", None), version("1.1.2", None), version("1.1.1", None)];
    assert_eq!(sorted(v.clone(), "win32-arm64"), [&v[1], &v[0], &v[2], &v[3], &v[4], &v[5]].map(Clone::clone));
    let v = vec![version("1.2.4", None), version("1.2.3", Some("darwin-arm64")), version("1.2.3", Some("win32-arm64")), version("1.2.3", Some("linux-arm64")), version("1.1.2", None), version("1.1.1", None)];
    assert_eq!(sorted(v.clone(), "linux-arm64"), [&v[0], &v[3], &v[1], &v[2], &v[4], &v[5]].map(Clone::clone));
    let v = vec![version("1.2.4", None), version("1.1.2", None), version("1.1.1", None), version("1.0.0", Some("darwin-arm64")), version("1.0.0", Some("win32-arm64"))];
    assert_eq!(sorted(v.clone(), "win32-arm64"), [&v[0], &v[1], &v[2], &v[4], &v[3]].map(Clone::clone));
}

fn latest(versions: &[Value], all: &[&str]) -> Vec<Value> {
    filter_latest_extension_versions_for_target_platform(versions, "win32-x64", all)
}

#[test]
fn filter_latest_versions_keeps_one_release_and_one_pre_release_per_compatible_platform() {
    assert!(latest(&[], &["win32-x64"]).is_empty());
    let one = [version("1.0.0", Some("win32-x64"))];
    assert_eq!(latest(&one, &["win32-x64"]), one);
    let both = [version("1.0.0", Some("win32-x64")), pre_release("0.9.0", Some("win32-x64"))];
    assert_eq!(latest(&both, &["win32-x64"]), both);
    let other_platforms = [version("1.0.0", Some("win32-x64")), version("1.0.0", Some("darwin-x64")), version("1.0.0", Some("linux-x64"))];
    assert_eq!(latest(&other_platforms, &["win32-x64", "darwin-x64", "linux-x64"]), other_platforms);
    let undefined = [version("1.0.0", None), version("0.9.0", None)];
    assert_eq!(latest(&undefined, &["win32-x64"]), [undefined[0].clone()]);

    let v = [
        version("2.0.0", Some("win32-x64")),
        version("2.0.0", Some("darwin-x64")),
        pre_release("2.1.0", Some("win32-x64")),
        pre_release("2.1.0", Some("linux-x64")),
        version("2.0.0", None),
        pre_release("2.1.0", None),
    ];
    assert_eq!(latest(&v, &["win32-x64", "darwin-x64", "linux-x64"]), v[..4]);

    let v = [version("2.0.0", Some("win32-x64")), version("1.9.0", Some("darwin-x64")), version("1.8.0", None)];
    assert_eq!(latest(&v, &["win32-x64", "darwin-x64", "linux-x64"]), v[..2]);
    let v = [version("2.0.0", None), version("1.0.0", Some("win32-x64"))];
    assert_eq!(latest(&v, &["win32-x64", "darwin-x64"]), v[..1]);
}

#[test]
fn filter_latest_versions_prefers_the_platform_build_of_the_same_version() {
    let v = [version("1.0.0", None), version("1.0.0", Some("win32-x64"))];
    assert_eq!(latest(&v, &["win32-x64"]), [v[1].clone()]);
    let v = [pre_release("1.0.0", None), pre_release("1.0.0", Some("win32-x64"))];
    assert_eq!(latest(&v, &["win32-x64"]), [v[1].clone()]);
    let v = [version("1.0.0", Some("universal")), version("1.0.0", Some("win32-x64"))];
    assert_eq!(latest(&v, &["win32-x64"]), [v[1].clone()]);
    let v = [pre_release("1.1.0", None), pre_release("1.1.0", Some("win32-x64")), version("1.0.0", None), version("1.0.0", Some("win32-x64"))];
    assert_eq!(latest(&v, &["win32-x64"]), [v[1].clone(), v[3].clone()]);
    let v = [version("1.0.0", None), version("1.0.0", Some("darwin-x64"))];
    assert_eq!(latest(&v, &["win32-x64", "darwin-x64"]), v);
    let v = [version("1.0.0", None), version("1.0.0", Some("win32-x64")), version("0.9.0", Some("linux-arm64"))];
    assert_eq!(latest(&v, &["win32-x64", "darwin-x64"]), [v[1].clone(), v[2].clone()]);
    let v = [pre_release("0.15.0", None), version("0.14.0", None), version("0.6.0", Some("linux-x64")), pre_release("0.5.1", Some("linux-x64"))];
    assert_eq!(filter_latest_extension_versions_for_target_platform(&v, "linux-x64", &["linux-x64"]), v[..2]);
}

#[test]
fn blocked_is_a_whole_flag_token_or_a_blocking_object() {
    assert!(!is_blocked(&json!({})));
    assert!(is_blocked(&json!({ "flags": "validated, Blocked" })));
    assert!(is_blocked(&json!({ "blocking": { "origin": "policy" } })));
    assert!(!is_blocked(&json!({ "flags": "unblocked" })));
}

#[test]
fn open_vsx_latest_resource_becomes_a_gallery_extension() {
    let raw: Value = serde_json::from_str(VSCODE_YAML).unwrap();
    let all = all_target_platforms(&raw);
    assert_eq!(all, ["universal", "web"]);
    let extension = open_vsx("1.147.0").to_extension(&raw, &raw["versions"][1], &all);
    assert_eq!(extension.id, "redhat.vscode-yaml");
    assert_eq!(extension.uuid, "2061917f-f76a-458a-8da9-f162de22b97e");
    assert_eq!(extension.version, "2.0.0");
    assert_eq!(extension.display_name, "YAML");
    assert_eq!(extension.publisher_display_name, "Red Hat");
    assert_eq!(extension.install_count, 9442034.0);
    assert_eq!(extension.categories, ["Programming Languages", "Linters", "Snippets", "Formatters"]);
    assert_eq!(extension.target_platform, "universal");
    assert_eq!(extension.engine, "^1.91.0");
    assert!(!extension.is_pre_release_version);
    assert!(extension.has_pre_release_version);
    assert_eq!(extension.repository.as_deref(), Some("https://github.com/redhat-developer/vscode-yaml.git"));
    assert_eq!(
        extension.download.uri,
        "https://open-vsx.org/vscode/asset/redhat/vscode-yaml/2.0.0/Microsoft.VisualStudio.Services.VSIXPackage?redirect=true&targetPlatform=universal"
    );
    assert_eq!(extension.readme.unwrap().uri, "https://open-vsx.org/vscode/asset/redhat/vscode-yaml/2.0.0/Microsoft.VisualStudio.Services.Content.Details?targetPlatform=universal");
    assert!(extension.is_signed);
    assert!(extension.public_key.unwrap().starts_with("https://open-vsx.org/api/-/public-key/"));
    assert_eq!(extension.detail_link, "https://open-vsx.org/vscode/item?itemName=redhat.vscode-yaml");
    assert_eq!(extension_key(&open_vsx("1.147.0").to_extension(&raw, &raw["versions"][0], &all)), "redhat.vscode-yaml-2.1.2026112008-universal");
}

#[test]
fn version_choice_follows_the_requested_kind_and_the_engine() {
    let raw: Value = serde_json::from_str(VSCODE_YAML).unwrap();
    let all = all_target_platforms(&raw);
    let gallery = open_vsx("1.147.0");
    let choose = |kind, compatible, gallery: &Gallery| {
        let mut versions = raw["versions"].as_array().unwrap().clone();
        let criteria = VersionCriteria { target_platform: "darwin-arm64", compatible, version: kind };
        gallery.valid_version("redhat.vscode-yaml", &mut versions, &criteria, &all).map(|index| versions[index]["version"].clone())
    };
    assert_eq!(choose(VersionKind::Release, true, &gallery), Some(json!("2.0.0")));
    assert_eq!(choose(VersionKind::Prerelease, true, &gallery), Some(json!("2.1.2026112008")));
    assert_eq!(choose(VersionKind::Latest, true, &gallery), Some(json!("2.1.2026112008")));
    assert_eq!(choose(VersionKind::Exact("2.0.0".into()), true, &gallery), Some(json!("2.0.0")));
    assert_eq!(choose(VersionKind::Exact("1.0.0".into()), false, &gallery), None);
    let old = open_vsx("1.90.0");
    assert_eq!(choose(VersionKind::Release, true, &old), None);
    // Without the compatibility check the latest unblocked version is the fallback.
    assert_eq!(choose(VersionKind::Release, false, &old), Some(json!("2.0.0")));
}

#[test]
fn query_text_filters_and_body() {
    let (rest, filters) = take_query_filters("yaml category:\"Programming Languages\" tag:k8s featured lint");
    assert_eq!(rest, "yaml lint");
    assert_eq!(filters, [(filter::CATEGORY, Some("Programming Languages".into())), (filter::TAG, Some("k8s".into())), (filter::FEATURED, None)]);

    let query = Query::new(50).with_filter(filter::SEARCH_TEXT, &["yaml".into()]);
    assert_eq!(
        query.body(),
        json!({
            "filters": [{
                "criteria": [{ "filterType": 10, "value": "yaml" }, { "filterType": 8, "value": "Microsoft.VisualStudio.Code" }, { "filterType": 12, "value": "4096" }],
                "pageNumber": 1, "pageSize": 50, "sortBy": 0, "sortOrder": 0,
            }],
            "assetTypes": [],
            "flags": 0x20,
        })
    );
}

#[test]
fn extension_identifiers() {
    assert!(is_extension_identifier("redhat.vscode-yaml"));
    assert!(!is_extension_identifier("redhat"));
    assert!(!is_extension_identifier("-a.b"));
    assert!(!is_extension_identifier("a.b/c"));
}

#[test]
fn a_signature_without_a_gallery_key_explains_why_installation_failed() {
    let gallery = open_vsx("1.147.0");
    let raw: Value = serde_json::from_str(VSCODE_YAML).unwrap();
    let mut extension = gallery.to_extension(&raw, &raw["versions"][1], &all_target_platforms(&raw));
    assert!(extension.signature.is_some());
    extension.public_key = None;
    let folder = std::env::temp_dir().join(format!("gallery-key-{}", getrandom::u64().unwrap()));
    let path = download_location(&extension, &folder).unwrap();
    std::fs::write(&path, crate::zip::write_stored(&[("extension/package.json", b"{}")])).unwrap();
    let error = gallery.download(&extension, Operation::Install, &folder, true).unwrap_err();
    assert!(!path.exists());
    std::fs::remove_dir_all(folder).unwrap();
    assert!(error.to_string().contains("public key"), "{error}");
}

#[test]
fn verification_failures_refuse_the_install() {
    assert!(check_verification(None, true, false).is_ok());
    assert!(check_verification(Some(VerificationCode::Success), true, true).is_ok());
    assert!(check_verification(Some(VerificationCode::NotSigned), false, false).is_ok());
    assert_eq!(check_verification(Some(VerificationCode::NotSigned), true, false).unwrap_err().to_string(), "Signature verification failed with 'NotSigned' error.");
    assert!(check_verification(Some(VerificationCode::EntryIsTampered), false, true).is_err());
}

/// abstractExtensionManagementService.ts `getAllDepsAndPackExtensions`: dependencies and pack members, recursively,
/// in query order, without the installed ones.
#[test]
fn dependencies_and_packs_come_along_recursively() {
    let entries = [("a.dep", vec!["a.leaf"], vec![]), ("a.member", vec![], vec!["a.dep"]), ("a.installed", vec![], vec![]), ("a.leaf", vec![], vec![])];
    let entries = entries.into_iter().map(|(id, dependencies, pack)| (id.to_owned(), gallery_entry(id, &dependencies, &pack))).collect();
    let gallery = local(&serve_gallery(entries), "1.147.0");
    let installed = [ScannedExtension { id: "a.installed".into(), location: PathBuf::new(), description: json!({}).into() }];
    let found = gallery.dependencies_and_packs("a.root", &["a.dep".into()], &["a.member".into(), "a.installed".into()], &installed, false).unwrap();
    let ids: Vec<&str> = found.iter().map(|extension| extension.id.as_str()).collect();
    assert_eq!(ids, ["a.dep", "a.leaf", "a.member"]);
}

/// extensionGalleryService.ts `getAllCompatibleVersions`: every version that fits the product, the pre-release ones
/// only when asked for.
#[test]
fn all_compatible_versions_follow_the_kind_and_the_engine() {
    let url = serve_gallery(vec![("a.yaml".to_owned(), gallery_entry("a.yaml", &[], &[]))]);
    let versions = |product_version: &str, include_pre_release| {
        let gallery = local(&url, product_version);
        let found = gallery.get_all_compatible_versions("a.yaml", Some("uuid-a.yaml"), include_pre_release).unwrap();
        found.into_iter().map(|version| (version.version, version.is_pre_release_version, version.date)).collect::<Vec<_>>()
    };
    let release = ("2.0.0".to_owned(), false, "2026-10-16T01:46:39.843678Z".to_owned());
    assert_eq!(versions("1.147.0", false), [release.clone()]);
    assert_eq!(versions("1.147.0", true), [("2.1.2026112008".to_owned(), true, "2026-11-20T08:11:26.894036Z".to_owned()), release]);
    assert_eq!(versions("1.90.0", true), []);
    let unknown = local(&url, "1.147.0");
    assert_eq!(unknown.get_all_compatible_versions("a.other", None, true).unwrap(), []);
}

#[test]
fn all_versions_ignore_the_engine_but_not_the_block() {
    let mut blocked = gallery_entry("b.yaml", &[], &[]);
    blocked["versions"][0]["flags"] = "blocked".into();
    let url = serve_gallery(vec![("a.yaml".to_owned(), gallery_entry("a.yaml", &[], &[])), ("b.yaml".to_owned(), blocked)]);
    let gallery = local(&url, "1.90.0");
    let versions = |id| gallery.get_all_versions(id).unwrap().into_iter().map(|version| (version.version, version.target_platforms)).collect::<Vec<_>>();
    assert_eq!(versions("a.yaml"), [("2.1.2026112008".to_owned(), vec!["universal"]), ("2.0.0".to_owned(), vec!["universal"])]);
    assert_eq!(versions("b.yaml"), [("2.0.0".to_owned(), vec!["universal"])]);
}

/// Every URL a store sends is fetched only over https, or http on the loopback host: a package, its signature and its
/// key over plain http could be swapped together on the way.
#[test]
fn a_store_url_for_an_asset_must_be_https() {
    assert!(local("http://127.0.0.1:1", "1.148.0").get("http://127.0.0.1:1/x.vsix", "*/*").is_err_and(|error| !error.to_string().contains("not https")), "a loopback store may send loopback http");
    let gallery = local("https://gallery.example", "1.148.0");
    for url in ["http://cdn.example/x.vsix", "file:////host/share/key", "http://127.0.0.1:9/x.vsix"] {
        let error = gallery.get(url, "*/*").unwrap_err().to_string();
        assert_eq!(error, format!("The store 'local' sent the URL '{url}', which is not https."));
    }
}

/// `a.<name>` with all its versions, newest first.
fn served(name: &str, versions: Vec<Value>) -> Value {
    json!({ "extensionId": format!("uuid-{name}"), "extensionName": name, "publisher": { "publisherName": "a" }, "versions": versions })
}

fn served_version(number: u64, platform: Option<&str>, pre_release: bool, engine: &str, flags: &str) -> Value {
    let properties = json!([{ "key": "Microsoft.VisualStudio.Code.Engine", "value": engine }, { "key": "Microsoft.VisualStudio.Code.PreRelease", "value": pre_release.to_string() }]);
    json!({ "version": format!("1.{number}.0"), "targetPlatform": platform, "files": [], "flags": flags, "properties": properties })
}

/// `count` extensions `a.e<index>` with the release 1.1.0; the first `pre_releases` also have the pre-release 1.2.0.
fn served_releases(count: usize, pre_releases: usize) -> Vec<Value> {
    let extension = |index: usize| {
        let mut versions = vec![served_version(1, None, false, "^1.90.0", "")];
        if index < pre_releases {
            versions.insert(0, served_version(2, None, true, "^1.90.0", ""));
        }
        served(&format!("e{index}"), versions)
    };
    (0..count).map(extension).collect()
}

fn installed_infos(count: usize) -> Vec<ExtensionInfo> {
    (0..count).map(|index| ExtensionInfo { id: format!("a.e{index}"), uuid: Some(format!("uuid-e{index}")), version: None, pre_release: false }).collect()
}

/// Open VSX over `extensions`: the latest-version resource lists the newest release and pre-release of each platform, the
/// query for the newest versions one per platform, or every version when the gallery `ignores_flags`. The log names each
/// request: `newest` and `all` are the two queries. A request that `cut` picks loses its connection.
fn serve_open_vsx(extensions: Vec<Value>, ignores_flags: bool, cut: impl Fn(&str) -> bool + Send + 'static) -> (String, Arc<Mutex<Vec<String>>>) {
    let newest = |raw: &Value, of_each_kind: bool| {
        let mut seen = Vec::new();
        let mut raw = raw.clone();
        raw["versions"].as_array_mut().unwrap().retain(|version| {
            let slot = (target_platform_of(version), of_each_kind && is_pre_release_version(version));
            let is_newest = !seen.contains(&slot);
            seen.push(slot);
            is_newest
        });
        raw
    };
    let requests = Arc::new(Mutex::new(Vec::new()));
    let log = requests.clone();
    let url = serve_answers(move |path, body| {
        let query: Value = serde_json::from_str(body).unwrap_or_default();
        let newest_only = query["flags"].as_u64().is_some_and(|flags| flags & u64::from(flag::INCLUDE_LATEST_VERSION_ONLY) != 0);
        let request = match path {
            "/extensionquery" if newest_only => "newest",
            "/extensionquery" => "all",
            path => path,
        };
        log.lock().unwrap().push(request.to_owned());
        if cut(request) {
            return Answer::Cut;
        }
        if let Some(name) = path.strip_prefix("/vscode/a/").and_then(|path| path.strip_suffix("/latest")) {
            let raw = extensions.iter().find(|raw| raw["extensionName"] == name);
            return raw.map_or(Answer::NotFound, |raw| Answer::Body(newest(raw, true).to_string().into_bytes()));
        }
        let criteria = query["filters"][0]["criteria"].as_array().unwrap();
        let is_asked = |raw: &&Value| criteria.iter().any(|criterion| criterion["value"] == raw["extensionId"] || criterion["value"] == raw_id(raw));
        let found: Vec<Value> = extensions.iter().filter(is_asked).map(|raw| if newest_only && !ignores_flags { newest(raw, false) } else { raw.clone() }).collect();
        Answer::Body(json!({ "results": [{ "extensions": found }] }).to_string().into_bytes())
    });
    (url, requests)
}

/// `getExtensions` with one latest-version resource after another and no query before them.
fn one_by_one(gallery: &Gallery, infos: &[ExtensionInfo]) -> Vec<GalleryExtension> {
    let mut result = Vec::new();
    let mut to_query = Vec::new();
    for info in infos {
        match gallery.latest_gallery_extension(info, true, CURRENT_TARGET_PLATFORM).unwrap() {
            Some(extension) => result.push(extension),
            None => to_query.push(info.clone()),
        }
    }
    result.extend(gallery.get_extensions_using_query_api(&to_query, true, CURRENT_TARGET_PLATFORM).unwrap());
    let is_missing = |info: &&ExtensionInfo| !result.iter().any(|extension| Some(&extension.uuid) == info.uuid.as_ref());
    let by_name: Vec<ExtensionInfo> = infos.iter().filter(is_missing).map(|info| ExtensionInfo { uuid: None, ..info.clone() }).collect();
    result.extend(gallery.get_extensions_using_query_api(&by_name, true, CURRENT_TARGET_PLATFORM).unwrap());
    result
}

/// What the newest version of each platform does not tell: a release under a newer pre-release of its platform, and
/// the highest number of a store that does not list the newest version first.
#[test]
fn an_answer_that_hides_the_choice_leaves_it_to_the_resource() {
    let hidden_release = vec![
        served_version(3, Some(UNIVERSAL), true, "^1.90.0", ""),
        served_version(2, Some(UNIVERSAL), false, "^1.90.0", ""),
        served_version(1, Some(CURRENT_TARGET_PLATFORM), false, "^1.90.0", ""),
    ];
    let oldest_first = vec![served_version(2, Some(UNIVERSAL), true, "^1.90.0", ""), served_version(3, Some(CURRENT_TARGET_PLATFORM), false, "^1.90.0", "")];
    for (what, versions, pre_release, expected) in [("hidden release", hidden_release, false, "1.2.0"), ("oldest first", oldest_first, true, "1.3.0")] {
        let count = OVERLAP + 1;
        let extensions = (0..count).map(|index| served(&format!("e{index}"), versions.clone())).collect();
        let infos: Vec<ExtensionInfo> = installed_infos(count).into_iter().map(|info| ExtensionInfo { pre_release, ..info }).collect();
        let (url, _) = serve_open_vsx(extensions, false, |_| false);
        let found = local(&url, "1.147.0").get_extensions(&infos, true).unwrap();
        assert_eq!(found.iter().map(|extension| extension.version.as_str()).collect::<Vec<_>>(), vec![expected; count], "{what}");
    }
}

/// Random platforms, pre-releases, engines, blocked versions, foreign uuids and missing extensions: the one query
/// changes which requests run, not which version an extension updates to.
#[test]
fn one_query_chooses_the_versions_the_resources_choose() {
    const PLATFORMS: [&[Option<&str>]; 5] = [&[None], &[Some(UNIVERSAL)], &[Some("alpine-x64"), Some(CURRENT_TARGET_PLATFORM)], &[Some(UNIVERSAL), Some(CURRENT_TARGET_PLATFORM)], &[Some("alpine-x64")]];
    let mut seed: u64 = 1;
    let mut random = |limit: u64| {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (seed >> 33) % limit
    };
    let sorted = |mut extensions: Vec<GalleryExtension>| {
        extensions.iter_mut().for_each(|extension| extension.all_target_platforms.sort());
        extensions.sort_by(|a, b| a.id.cmp(&b.id));
        extensions
    };
    let mut found = 0;
    for round in 0..12 {
        let mut extensions = Vec::new();
        for index in 0..40 {
            let platforms = PLATFORMS[random(5) as usize];
            let mut versions = Vec::new();
            for number in (0..=random(5)).rev() {
                let pre_release = random(3) == 0;
                for platform in platforms {
                    let engine = if random(4) == 0 { "^9.0.0" } else { "^1.90.0" };
                    let flags = if random(10) == 0 { "blocked" } else { "" };
                    if random(5) > 0 {
                        versions.push(served_version(number, *platform, pre_release, engine, flags));
                    }
                }
            }
            extensions.push(served(&format!("e{index}"), versions));
        }
        let mut infos = installed_infos(43);
        for info in &mut infos {
            info.pre_release = random(3) == 0;
            if random(15) == 0 {
                info.uuid = Some("uuid-of-another-gallery".into());
            }
        }
        let (url, _) = serve_open_vsx(extensions, round % 3 == 0, |_| false);
        let gallery = local(&url, "1.147.0");
        let expected = sorted(one_by_one(&gallery, &infos));
        found += expected.len();
        assert_eq!(sorted(gallery.get_extensions(&infos, true).unwrap()), expected, "round {round}");
    }
    assert!(found > 200, "{found} of 516 extensions have a version to compare");
}

/// 40 installed extensions take one query, and a latest-version resource only where the newest version is a pre-release.
#[test]
fn an_update_check_asks_for_every_extension_at_once() {
    let (url, requests) = serve_open_vsx(served_releases(40, 2), false, |_| false);
    let gallery = local(&url, "1.147.0");
    let found = gallery.get_extensions(&installed_infos(40), true).unwrap();
    assert_eq!(found.iter().map(|extension| extension.id.clone()).collect::<Vec<_>>(), (0..40).map(|index| format!("a.e{index}")).collect::<Vec<_>>());
    assert!(found.iter().all(|extension| extension.version == "1.1.0"));
    let mut asked = std::mem::take(&mut *requests.lock().unwrap());
    asked.sort();
    assert_eq!(asked, ["/vscode/a/e0/latest", "/vscode/a/e1/latest", "newest"]);

    gallery.get_extensions(&installed_infos(OVERLAP), true).unwrap();
    assert!(requests.lock().unwrap().iter().all(|request| request.ends_with("/latest")), "one round of resources needs no query");
}

/// A connection that drops in the middle of a body loses nothing while another request answers for its extension.
#[test]
fn a_dropped_request_leaves_the_others_standing() {
    let updates = |cut: fn(&str) -> bool| {
        let (url, requests) = serve_open_vsx(served_releases(40, 2), false, cut);
        let found = local(&url, "1.147.0").get_extensions(&installed_infos(40), true).map(|found| found.len());
        (found.ok(), requests.lock().unwrap().len())
    };
    assert_eq!(updates(|request| request == "newest"), (Some(40), 41), "the resources answer for a dropped query");
    assert_eq!(updates(|request| request == "/vscode/a/e0/latest").0, Some(40), "the query answers for a dropped resource");
    assert_eq!(updates(|request| request == "/vscode/a/e0/latest" || request == "all").0, None, "an extension nothing answers for is an error, not a shorter answer");
    assert_eq!(updates(|_| true), (None, 1 + OVERLAP + 1), "a dead store is asked for one query, one round of resources and the last query");
}
