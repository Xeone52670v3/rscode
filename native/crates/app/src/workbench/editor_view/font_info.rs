//! fontInfo.ts `BareFontInfo._create` and fontInfoFromSettings.ts: the code editor's font family, size and line
//! height from `editor.fontFamily`, `editor.fontSize` and `editor.lineHeight`, scaled by the editor zoom, and its
//! weight from `editor.fontWeight`.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use gpui::{FontFallbacks, FontWeight, Window, font};

use super::EDITOR_FONT;
use crate::editor::OpenEditor;
use crate::workbench::Workbench;
use crate::workbench::editor_options::{FONT_FAMILY, FONT_SIZE, FONT_WEIGHT, LINE_HEIGHT};

/// fontInfo.ts `GOLDEN_LINE_HEIGHT_RATIO`.
const GOLDEN_LINE_HEIGHT_RATIO: f32 = if cfg!(target_os = "macos") { 1.5 } else { 1.35 };
/// fontInfo.ts `MINIMUM_LINE_HEIGHT`.
const MINIMUM_LINE_HEIGHT: f32 = 8.;

/// The font a code editor draws its text with, the zoom applied.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(in crate::workbench) struct EditorFont {
    pub(in crate::workbench) family: &'static str,
    pub(in crate::workbench) weight: FontWeight,
    pub(in crate::workbench) size: f32,
    pub(in crate::workbench) line_height: f32,
}

impl Workbench {
    /// fontInfoFromSettings.ts `createBareFontInfoFromValidatedSettings` of `editor`'s options, with the editor zoom.
    pub(in crate::workbench) fn editor_font(&self, editor: &OpenEditor, window: &Window) -> EditorFont {
        let family = resolve_family(&self.editor_option(editor, &FONT_FAMILY), window);
        bare_font_info(family, self.editor_option(editor, &FONT_WEIGHT), self.editor_option(editor, &FONT_SIZE), self.editor_option(editor, &LINE_HEIGHT), self.editor_zoom.multiplier())
    }

    /// `editor_font` outside a code editor: no language override.
    pub(in crate::workbench) fn global_editor_font(&self, window: &Window) -> EditorFont {
        let family = resolve_family(&self.global_editor_option(&FONT_FAMILY), window);
        bare_font_info(family, self.global_editor_option(&FONT_WEIGHT), self.global_editor_option(&FONT_SIZE), self.global_editor_option(&LINE_HEIGHT), self.editor_zoom.multiplier())
    }

    /// `editor_font_info`'s size without its family lookup (a lock and the option's `String`): the em of the
    /// decorations, read once per inlay hint, color box or code lens.
    pub(in crate::workbench) fn editor_font_size(&self, editor: &OpenEditor) -> f32 {
        self.editor_option(editor, &FONT_SIZE) * self.editor_zoom.multiplier()
    }

    /// `editor_font_size` of the active code editor, else the configuration's.
    pub(in crate::workbench) fn active_editor_font_size(&self) -> f32 {
        self.active_editor_option(&FONT_SIZE) * self.editor_zoom.multiplier()
    }

    /// `editor_font`'s family where the editor's text resolved it, for the parts drawn inside it.
    pub(in crate::workbench) fn editor_font_family(&self, editor: &OpenEditor) -> &'static str {
        RESOLVED.lock().unwrap().get(&self.editor_option(editor, &FONT_FAMILY)).copied().unwrap_or(EDITOR_FONT)
    }

    /// `editor_font` as the editor's text resolved it: the font info of the widgets drawn over a code editor.
    pub(in crate::workbench) fn editor_font_info(&self, editor: &OpenEditor) -> EditorFont {
        bare_font_info(self.editor_font_family(editor), self.editor_option(editor, &FONT_WEIGHT), self.editor_option(editor, &FONT_SIZE), self.editor_option(editor, &LINE_HEIGHT), self.editor_zoom.multiplier())
    }

    /// `editor_font_info` of the active code editor, else `global_editor_font_info`.
    pub(in crate::workbench) fn active_editor_font_info(&self) -> EditorFont {
        match self.editors.active() {
            Some(editor) => self.editor_font_info(editor),
            None => self.global_editor_font_info(),
        }
    }

    /// `global_editor_font` as an editor resolved it, else in the port's editor font: the font info of the views
    /// that read the `editor` configuration (`createBareFontInfoFromRawSettings`).
    pub(in crate::workbench) fn global_editor_font_info(&self) -> EditorFont {
        let family = RESOLVED.lock().unwrap().get(&self.global_editor_option(&FONT_FAMILY)).copied().unwrap_or(EDITOR_FONT);
        bare_font_info(family, self.global_editor_option(&FONT_WEIGHT), self.global_editor_option(&FONT_SIZE), self.global_editor_option(&LINE_HEIGHT), self.editor_zoom.multiplier())
    }
}

#[cfg(test)]
impl Workbench {
    /// For tests that measure in the editor's font: macOS's default Menlo 12px with 18px lines, on every platform
    /// (elsewhere upstream's default is 14px at a 1.35 ratio). `editor.lineHeight` 1.5 is a multiple of the size, so
    /// a test that changes `editor.fontSize` gets the same line height everywhere.
    pub(in crate::workbench) fn pin_editor_font(&mut self) {
        // `default_settings` has no user folder to write to: settings of a folder of the test's own.
        if !self.settings.lock().unwrap().user_home().exists() {
            let home = std::env::temp_dir().join(format!("code-gpui-{}-{}", crate::test_name(), std::process::id()));
            std::fs::create_dir_all(&home).unwrap();
            *self.settings.lock().unwrap() = config::service::Settings::load(config::registry::Registry::with_extensions(&[]), home, None);
        }
        self.update_setting("editor.fontFamily", serde_json::json!(EDITOR_FONT));
        self.update_setting("editor.fontSize", serde_json::json!(12));
        self.update_setting("editor.lineHeight", serde_json::json!(1.5));
        assert_eq!(self.global_editor_option(&LINE_HEIGHT), 1.5, "the settings take the pinned font");
    }
}

pub(in crate::workbench) fn bare_font_info(family: &'static str, weight: FontWeight, font_size: f32, line_height: f32, zoom: f32) -> EditorFont {
    let line_height = match line_height {
        0. => GOLDEN_LINE_HEIGHT_RATIO * font_size,
        height if height < MINIMUM_LINE_HEIGHT => height * font_size,
        height => height,
    };
    let line_height = line_height.round().max(MINIMUM_LINE_HEIGHT);
    EditorFont { family, weight, size: font_size * zoom, line_height: (line_height * zoom).trunc() }
}

/// A generic `monospace`, first installed wins: the Linux and Windows text systems match only installed family
/// names (rscode#269). Chromium's own: fontconfig's `monospace` on Linux, Consolas on Windows.
const MONOSPACE_FAMILIES: &[&str] = if cfg!(target_os = "linux") {
    LINUX_MONOSPACE_FAMILIES
} else if cfg!(target_os = "windows") {
    &["Consolas", "Courier New"]
} else {
    &[EDITOR_FONT]
};
const LINUX_MONOSPACE_FAMILIES: &[&str] = &["DejaVu Sans Mono", "Liberation Mono", "Noto Sans Mono", "Ubuntu Mono", "Droid Sans Mono"];

#[cfg(target_os = "linux")]
struct LinuxFonts {
    monospace: Vec<&'static str>,
    families: Vec<String>,
}

#[cfg(target_os = "linux")]
static LINUX_FONTS: std::sync::OnceLock<LinuxFonts> = std::sync::OnceLock::new();

/// Enumerating GPUI's font database is independent of fc-match. Publish both results even on
/// systems without fontconfig's CLI, so icon-only fallback families are still available.
#[cfg(target_os = "linux")]
pub(crate) fn warm_linux_monospace(cx: &mut gpui::App) {
    let text_system = cx.text_system().clone();
    cx.spawn(async move |cx| {
        let fonts = cx.background_executor().spawn(async move {
            let alias = probe_fontconfig_monospace();
            let monospace = alias.as_deref().map(intern).into_iter().chain(LINUX_MONOSPACE_FAMILIES.iter().copied()).collect();
            LinuxFonts { monospace, families: text_system.all_font_names() }
        }).await;
        cx.update(|cx| {
            if LINUX_FONTS.set(fonts).is_ok() {
                let mut editors = RESOLVED.lock().unwrap();
                let mut terminals = RESOLVED_WITH_FALLBACKS.lock().unwrap();
                if !editors.is_empty() || !terminals.is_empty() {
                    editors.clear();
                    terminals.clear();
                    drop(terminals);
                    drop(editors);
                    cx.refresh_windows();
                }
            }
        });
    })
    .detach();
}

/// Startup can inherit the project's working directory from the CLI before trust is established.
#[cfg(any(target_os = "linux", test))]
fn fontconfig_candidates(path: &std::ffi::OsStr) -> impl Iterator<Item = std::path::PathBuf> + '_ {
    std::env::split_paths(path).filter(|dir| dir.is_absolute()).map(|dir| dir.join("fc-match"))
}

#[cfg(target_os = "linux")]
fn probe_fontconfig_monospace() -> Option<String> {
    use std::os::unix::fs::PermissionsExt;
    let executable = fontconfig_candidates(&std::env::var_os("PATH")?).find(|path| path.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0))?;
    let output = std::process::Command::new(executable).args(["-f", "%{family}\n", "monospace"]).output().ok()?;
    if !output.status.success() {
        return None;
    }
    parse_fc_match_family(&String::from_utf8_lossy(&output.stdout))
}

/// A font can list comma-separated localized family names.
#[cfg(any(target_os = "linux", test))]
fn parse_fc_match_family(output: &str) -> Option<String> {
    output.lines().next()?.split(',').map(str::trim).find(|name| !name.is_empty()).map(str::to_owned)
}

fn monospace_families() -> &'static [&'static str] {
    #[cfg(target_os = "linux")]
    if let Some(fonts) = LINUX_FONTS.get() {
        return &fonts.monospace;
    }
    MONOSPACE_FAMILIES
}

/// terminalConfigurationService.ts getFont appends monospace. A generic name contributes only its
/// first installed face, once, at its first position. Editors stop after the first hit.
fn installed_families<'a>(list: &'a str, monospace: &'a [&'a str], installed: impl Fn(&str) -> Option<String> + 'a) -> impl Iterator<Item = String> + 'a {
    let mut tried_monospace = false;
    list.split(',').chain(["monospace"]).filter_map(move |name| {
        let name = name.trim().trim_matches(['"', '\'']).trim();
        if name.eq_ignore_ascii_case("monospace") {
            if tried_monospace {
                return None;
            }
            tried_monospace = true;
            monospace.iter().copied().find_map(&installed)
        } else if name.is_empty() {
            None
        } else {
            installed(name)
        }
    })
}

static RESOLVED: LazyLock<Mutex<HashMap<String, &'static str>>> = LazyLock::new(Default::default);
type TerminalFamily = (&'static str, Option<FontFallbacks>);
static RESOLVED_WITH_FALLBACKS: LazyLock<Mutex<HashMap<String, TerminalFamily>>> = LazyLock::new(Default::default);

fn linux_font_names() -> &'static [String] {
    #[cfg(target_os = "linux")]
    if let Some(fonts) = LINUX_FONTS.get() {
        return &fonts.families;
    }
    &[]
}

fn canonical_name<'a>(name: &str, families: &'a [String]) -> Option<&'a str> {
    families.iter().find(|family| family.eq_ignore_ascii_case(name)).map(String::as_str)
}

/// CosmicTextSystem::load_family matches exact names. Retry a miss with the installed spelling.
#[cfg(any(target_os = "linux", test))]
fn linux_family(name: &str, lookup: impl Fn(&str) -> Option<String>, names: &[String]) -> Option<String> {
    lookup(name).or_else(|| {
        let canonical = canonical_name(name, names)?;
        if canonical == name { None } else { lookup(canonical) }
    })
}

fn installed_family(window: &Window, name: &str) -> Option<String> {
    // Every macOS ships Menlo. Elsewhere it is probed like any other family.
    if cfg!(target_os = "macos") && name.eq_ignore_ascii_case(EDITOR_FONT) {
        return Some(EDITOR_FONT.to_owned());
    }
    let text_system = window.text_system();
    let lookup = |name: &str| {
        let font_id = text_system.resolve_font(&font(name.to_owned()));
        let resolved = text_system.get_font_for_id(font_id)?;
        resolved.family.eq_ignore_ascii_case(name).then(|| resolved.family.to_string())
    };
    #[cfg(target_os = "linux")]
    {
        linux_family(name, lookup, linux_font_names())
    }
    #[cfg(not(target_os = "linux"))]
    lookup(name)
}

fn first_installed(families: &mut impl Iterator<Item = String>) -> &'static str {
    families.next().as_deref().map_or(EDITOR_FONT, intern)
}

pub(in crate::workbench) fn resolve_family(list: &str, window: &Window) -> &'static str {
    if let Some(family) = RESOLVED.lock().unwrap().get(list) {
        return family;
    }
    let family = first_installed(&mut installed_families(list, monospace_families(), |name| installed_family(window, name)));
    RESOLVED.lock().unwrap().insert(list.to_string(), family);
    family
}

pub(in crate::workbench) fn resolve_family_with_fallbacks(list: &str, window: &Window) -> TerminalFamily {
    if let Some(resolved) = RESOLVED_WITH_FALLBACKS.lock().unwrap().get(list) {
        return resolved.clone();
    }
    let resolved = resolve_families(list, monospace_families(), |name| installed_family(window, name), linux_font_names());
    RESOLVED_WITH_FALLBACKS.lock().unwrap().insert(list.to_owned(), resolved.clone());
    resolved
}

fn resolve_families(list: &str, monospace: &[&str], installed: impl Fn(&str) -> Option<String>, names: &[String]) -> TerminalFamily {
    let mut families = installed_families(list, monospace, &installed);
    let primary = first_installed(&mut families);
    // CosmicTextSystem::font_id requires the primary face to contain 'm'. Its load_family
    // accepts icon-only fallbacks, including ones listed before the first usable text face.
    let fallback = |name: &str| canonical_name(name, names).map(str::to_owned).or_else(|| installed(name));
    let mut fallbacks: Vec<String> = Vec::new();
    let add = |family: String| {
        if !family.eq_ignore_ascii_case(primary) && !fallbacks.iter().any(|existing| existing.eq_ignore_ascii_case(&family)) {
            fallbacks.push(family);
        }
    };
    if names.is_empty() {
        families.for_each(add);
    } else {
        installed_families(list, monospace, fallback).for_each(add);
    }
    (primary, (!fallbacks.is_empty()).then(|| FontFallbacks::from_fonts(fallbacks)))
}

fn intern(family: &str) -> &'static str {
    static FAMILIES: LazyLock<Mutex<Vec<&'static str>>> = LazyLock::new(Default::default);
    let mut families = FAMILIES.lock().unwrap();
    if let Some(interned) = families.iter().find(|interned| **interned == family) {
        return interned;
    }
    let interned: &'static str = Box::leak(family.to_owned().into_boxed_str());
    families.push(interned);
    interned
}

#[cfg(test)]
mod tests;
