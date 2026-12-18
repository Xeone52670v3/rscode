use super::*;

/// fontInfo.ts `BareFontInfo._create`: 0 is the golden ratio of the font size, under 8 a multiple of it, rounded and
/// at least 8; the zoom scales the size and the line height, which `FontInfo` truncates.
#[test]
fn the_line_height_follows_the_font_size_like_upstream() {
    let golden = if cfg!(target_os = "macos") { 1.5 } else { 1.35 };
    assert_eq!(bare_font_info(EDITOR_FONT, gpui::FontWeight::NORMAL, 12., 0., 1.), EditorFont { family: EDITOR_FONT, weight: gpui::FontWeight::NORMAL, size: 12., line_height: (12. * golden as f32).round() });
    assert_eq!(bare_font_info(EDITOR_FONT, gpui::FontWeight::NORMAL, 13.5, 1.6, 1.).line_height, 22.);
    assert_eq!(bare_font_info(EDITOR_FONT, gpui::FontWeight::NORMAL, 12., 30., 1.).line_height, 30.);
    assert_eq!(bare_font_info(EDITOR_FONT, gpui::FontWeight::NORMAL, 6., 1., 1.).line_height, 8.);
    let zoomed = bare_font_info(EDITOR_FONT, gpui::FontWeight::NORMAL, 12., 18., 1.1);
    assert!((zoomed.size - 13.2).abs() < 1e-4);
    assert_eq!(zoomed.line_height, 19.);
}

/// A CSS font-family list keeps its order and drops quotes and blanks. A generic name resolves once.
#[test]
fn a_font_family_list_is_split_like_css() {
    let families: Vec<_> = installed_families(" 'JetBrains Mono', \"Fira Code\",, MonoSpace ", &["A", "B"], |name| Some(name.to_owned())).collect();
    assert_eq!(families, ["JetBrains Mono", "Fira Code", "A"]);
}

/// rscode#269: a Linux installation without Droid Sans Mono should still use a monospace font.
#[test]
fn monospace_takes_the_first_installed_family_else_menlo() {
    let liberation_only = |name: &str| (name == "Liberation Mono").then(|| name.to_owned());
    for list in ["'Droid Sans Mono', monospace", "'No Such Font'"] {
        assert_eq!(installed_families(list, LINUX_MONOSPACE_FAMILIES, liberation_only).next().as_deref(), Some("Liberation Mono"));
        assert_eq!(resolve_families(list, LINUX_MONOSPACE_FAMILIES, liberation_only, &[]), ("Liberation Mono", None));
        assert_eq!(resolve_families(list, LINUX_MONOSPACE_FAMILIES, |_| None, &[]), (EDITOR_FONT, None));
    }
}

#[test]
fn fontconfig_probe_skips_relative_search_directories() {
    use std::path::Path;
    let bin = std::env::current_dir().unwrap().join("bin");
    let path = std::env::join_paths([Path::new(""), Path::new("."), Path::new("tools"), &bin]).unwrap();
    assert_eq!(fontconfig_candidates(&path).collect::<Vec<_>>(), [bin.join("fc-match")]);
}

#[test]
fn parse_fc_match_family_reads_first_localized_name() {
    assert_eq!(parse_fc_match_family("JetBrainsMono Nerd Font\n").as_deref(), Some("JetBrainsMono Nerd Font"));
    assert_eq!(parse_fc_match_family("Noto Sans Mono,Noto Sans Mono CJK\n").as_deref(), Some("Noto Sans Mono"));
    assert_eq!(parse_fc_match_family("  \n"), None);
    assert_eq!(parse_fc_match_family(""), None);
}

/// rscode#1021: model CosmicTextSystem's exact lookup, including a miss before the canonical retry.
#[test]
fn resolve_families_keeps_explicit_fallbacks_in_order_and_deduplicates() {
    let available = ["JetBrains Mono", "Symbols Nerd Font Mono", "MesloLGS NF", "DejaVu Sans Mono"];
    // CosmicTextSystem::can_be_primary requires 'm'. An icon font can still supply fallback glyphs.
    let exact = |name: &str| (name != "Symbols Nerd Font Mono" && available.contains(&name)).then(|| name.to_owned());
    let names = available.map(str::to_owned);
    let installed = |name: &str| linux_family(name, exact, &names);
    assert_eq!(installed("JetBrains Mono").as_deref(), Some("JetBrains Mono"));
    assert!(installed("Symbols Nerd Font Mono").is_none());
    let monospace = ["MesloLGS NF", "DejaVu Sans Mono", "Liberation Mono"];
    let list = "'jetbrains mono', 'symbols nerd font mono', missing, monospace, JetBrains Mono, Symbols Nerd Font Mono";
    let (primary, fallbacks) = resolve_families(list, &monospace, installed, &names);
    assert_eq!(primary, "JetBrains Mono");
    assert_eq!(fallbacks.unwrap().fallback_list(), ["Symbols Nerd Font Mono", "MesloLGS NF"]);
    let (primary, fallbacks) = resolve_families("Symbols Nerd Font Mono, JetBrains Mono", &monospace, installed, &names);
    assert_eq!(primary, "JetBrains Mono");
    assert_eq!(fallbacks.unwrap().fallback_list(), ["Symbols Nerd Font Mono", "MesloLGS NF"]);
    assert_eq!(resolve_families("'No Such Font', monospace", &monospace, installed, &names), ("MesloLGS NF", None));
    assert_eq!(linux_family("meslolgs nf", exact, &names).as_deref(), Some("MesloLGS NF"));
}

/// terminalConfigurationService.ts getFont appends monospace even to a list of installed names.
#[test]
fn terminal_appends_the_system_alias_after_explicit_fallbacks() {
    let available = ["JetBrains Mono", "Symbols Nerd Font Mono", "MesloLGS NF"];
    let installed = |name: &str| available.contains(&name).then(|| name.to_owned());
    let (_, fallbacks) = resolve_families("JetBrains Mono, Symbols Nerd Font Mono", &["MesloLGS NF"], installed, &[]);
    assert_eq!(fallbacks.unwrap().fallback_list(), ["Symbols Nerd Font Mono", "MesloLGS NF"]);
}

/// textEditor.ts `updateEditorConfiguration`: the code editor measures and draws with the user's `editor.fontSize`,
/// `editor.fontFamily`, `editor.fontWeight` and `editor.lineHeight`, its language's block over them.
#[gpui::test]
fn the_code_editor_draws_with_the_configured_font(cx: &mut gpui::TestAppContext) {
    let app_root = std::path::Path::new(env!("VSCODE_SRC")).to_path_buf();
    let themes = exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
    let theme = crate::theme::load_theme(&[themes], "Dark Modern").unwrap();
    let dir = std::env::temp_dir().join(format!("code-gpui-editor-font-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("User")).unwrap();
    let settings = r#"{ "editor.fontSize": 13.5, "editor.fontFamily": "'No Such Font', monospace", "editor.fontWeight": "bold", "[plaintext]": { "editor.lineHeight": 24, "editor.fontWeight": "300" } }"#;
    std::fs::write(dir.join("User/settings.json"), settings).unwrap();
    std::fs::write(dir.join("a.txt"), "a\n").unwrap();
    let settings = config::service::Settings::load(config::registry::Registry::with_extensions(&[]), dir.join("User"), None);
    let settings = std::sync::Arc::new(std::sync::Mutex::new(settings));
    let host = crate::host_sync::HostSync::new(std::sync::mpsc::channel().0);
    let (workbench, cx) = cx.add_window_view(|window, cx| {
        let mut workbench = Workbench::new(theme, app_root, None, crate::languages::Languages::new(&[]), settings, host, cx);
        workbench.open_file(dir.join("a.txt"), true, window, cx);
        workbench
    });
    cx.run_until_parked();
    // `GOLDEN_LINE_HEIGHT_RATIO` of 13.5: 20.25 on macOS, 18.225 elsewhere.
    let golden = if cfg!(target_os = "macos") { 20. } else { 18. };
    workbench.update_in(cx, |workbench, window, _| {
        let metrics = workbench.editor_metrics(workbench.editors.active().unwrap(), window);
        assert_eq!((metrics.font_size, metrics.line_height, metrics.font_weight), (13.5, 24., gpui::FontWeight(300.)));
        assert!(MONOSPACE_FAMILIES.contains(&metrics.font_family) || metrics.font_family == EDITOR_FONT, "{}", metrics.font_family);
        assert_eq!(workbench.global_editor_font(window), EditorFont { family: metrics.font_family, weight: gpui::FontWeight::BOLD, size: 13.5, line_height: golden });
        assert_eq!(workbench.global_editor_font_info().line_height, golden);
    });
    std::fs::remove_dir_all(dir).unwrap();
}
