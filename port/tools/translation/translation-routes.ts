// Labels whose lookup is not the call around them: a key in the same row, a constant passed to a
// lookup, a tooltip that hover.rs action_title translates, a view title, a menu title in a loop.
// A route counts only with a key: the reference's for the scope, or one whose English default is the label.
type Site = { surface: string; symbol: string; text: string; at: number; end: number; prefix: string; call: string; arg: number; english: string };
export type RouteTables = {
	defaults: Map<string, string>;
	constantKeys: Map<string, string>;
	tooltipKeys: Map<string, string>;
	menuOverrides: Map<string, string>;
	idKeys: Map<string, string[]>;
	nlsKeys: Record<string, Record<string, string>>;
	resolve(name: string): string | undefined;
};

const key = /"(vs\/[^"\s]+#[^"]+)"/g;
const nearby = 8192;

// Functions that hand (title, command) to HoverContent::Action through a local helper or a row of a loop.
const tooltips: Record<string, string[]> = {
	auxiliary_windows: ['editor_window_title_actions'],
	content_hover_view: ['with_verbosity_actions'],
	hierarchy_peek: ['hierarchy_peek_widget'],
	keybindings_editor_view: ['keybindings_editor_widget', 'modal_header', 'keybindings_search', 'keybinding_row'],
	locked_groups: ['lock_group_action', 'empty_group_toolbar'],
	merge_editor_view: ['merge_title_actions', 'merge_result_toolbar', 'merge_input_pane'],
	modal_editor_group: ['modal_editor_title_action'],
	multi_diff_editor_view: ['multi_diff_toolbar'],
	notifications_view: ['notification_item_toolbar'],
	panel: ['panel_part', 'auxiliary_bar_part', 'panel_overflow_action'],
	settings_editor_view: ['settings_editor_widget'],
	side_bar: ['compact_activity_overflow_action'],
	workbench: ['title_bar', 'layout_toggles'],
};

// Lookups whose key a caller passes, or whose match picks the label by a constant.
const lookups: Record<string, string> = {
	'appearance_customization/appearance_editor_widget/Edit Terminal Tab': 'vs/workbench/contrib/terminal/browser/terminalActions#editTerminalTabTitle',
	'commenting_ranges/COMMENTS_ACCESSIBILITY_HELP/Some useful comment commands include:': 'vs/workbench/contrib/comments/browser/commentsAccessibility#commentCommands',
	'debug_view/debug_view_pane/Run': 'vs/workbench/contrib/debug/browser/welcomeView#run',
	'keybindings_editor_view/keybindings_editor_widget/Keyboard Shortcuts': 'vs/workbench/services/preferences/browser/keybindingsEditorInput#keybindingsInputName',
	'profiles_editor_view/profiles_editor_widget/Profiles': 'vs/workbench/contrib/userDataProfile/browser/userDataProfilesEditor#userDataProfiles',
	'quick_open/open_to_side_button/Open to the Bottom': 'vs/workbench/contrib/search/browser/anythingQuickAccess#openToBottom',
	'quick_open/open_to_side_button/Open to the Side': 'vs/workbench/contrib/search/browser/anythingQuickAccess#openToSide',
	'settings_editor_view/settings_editor_widget/Settings': 'vs/workbench/services/preferences/common/preferencesEditorInput#settingsEditor2InputName',
	// workspace_trust_view.rs looks the refusal up from the `Err` that carries it.
	'workspace_trust/UNRESOLVED_SOURCE/The source of this workspace could not be determined. Continue in Restricted Mode until its source can be verified.': 'vs/workbench/services/workspaces/common/workspaceTrust#unresolvedWorkspaceTrustSource',
	'workspace_trust_editor/workspace_trust_editor_widget/Workspace Trust': 'vs/workbench/services/workspaces/browser/workspaceTrustEditorInput#workspaceTrustEditorInputName',
};

export const reviewedLookup = (surface: string, symbol: string, english: string): string | undefined => lookups[surface + '/' + symbol + '/' + english];

// view_panes.rs PaneContainer::container_id.
const paneContainers: Record<string, string> = {
	Explorer: 'workbench.view.explorer',
	Scm: 'workbench.view.scm',
	Search: 'workbench.view.search',
	Debug: 'workbench.view.debug',
	Extensions: 'workbench.view.extensions',
};

export function route(site: Site, tables: RouteTables): { key: string; reason: string } | undefined {
	const { defaults, constantKeys, tooltipKeys, nlsKeys, resolve } = tables;
	const { surface, symbol, text, at, end, prefix, english } = site;

	const row = prefix.slice(-512) + text.slice(end, end + 512).split(/[(){}\[\];]/, 1)[0];
	for (const [, candidate] of row.matchAll(key)) {
		if (defaults.get(candidate) === english) return { key: candidate, reason: 'key in the same row' };
	}
	for (const [, id] of row.matchAll(/"([\w.]+)"/g)) {
		const candidate = tables.idKeys.get(id)?.find(candidate => defaults.get(candidate) === english);
		if (candidate) return { key: candidate, reason: 'key matched by ' + id };
	}
	const reviewed = reviewedLookup(surface, symbol, english);
	if (reviewed) return { key: reviewed, reason: 'reviewed lookup' };

	// By the constant's name: another constant with the same text is not looked up.
	const constant = constantKeys.get(surface + '::' + symbol + '\t' + english) ?? constantKeys.get('::' + symbol + '\t' + english);
	if (constant) return { key: constant, reason: 'constant passed to a lookup' };

	if (tooltips[surface]?.includes(symbol)) {
		const around = text.slice(Math.max(0, at - nearby), at) + text.slice(end, end + nearby);
		const names = [...around.matchAll(/\b[A-Z][A-Z_]{3,}\b/g)].map(([name]) => resolve(name));
		for (const [pair, candidate] of tooltipKeys) {
			const [command, title] = pair.split('\t');
			if (title === english && (around.includes('"' + command + '"') || names.includes(command))) {
				return { key: candidate, reason: 'tooltip for ' + command };
			}
		}
	}

	const scope = viewScope(site, resolve);
	const title = scope && nlsKeys[scope]?.[english];
	if (title) return { key: title, reason: 'view title of ' + scope };

	const menus = menuScopes(site);
	const keys = menus.map(menu => tables.menuOverrides.get(menu + '/' + english) ?? nlsKeys[menu]?.[english]);
	if (keys[0] && keys.every(Boolean)) return { key: keys[0], reason: 'menu title in ' + menus.join(', ') };
}

function viewScope({ surface, symbol, text, at, prefix, call, arg }: Site, resolve: RouteTables['resolve']) {
	const id = (name: string | undefined) => name?.startsWith('"') ? name.slice(1, -1) : name && resolve(name);
	const field = prefix.match(/^\s*id:\s*("[^"]+"|[\w:]+)\s*,[\s\S]*\btitle:\s*$/)?.[1];
	if (field) return id(field);
	if (call === 'composite_label' && arg === 1) return id(prefix.match(/^\s*([\w:]+)\s*,\s*$/)?.[1]);
	if (call === 'view_pane_container' && arg === 1) {
		const [, container, contributed] = prefix.match(/PaneContainer::(\w+)(?:\(([\w:]+)\))?\s*,\s*$/) ?? [];
		return contributed ? id(contributed) : paneContainers[container];
	}
	if (surface === 'debug_view' && symbol === 'debug_view_pane') {
		return id(text.slice(Math.max(0, at - 128), at).match(/(\w+_VIEW)\s*=>\s*\(\s*$/)?.[1]);
	}
}

// menus.rs translates every registered title in the scope of its MenuId, so a title in a loop needs
// the MenuId its MenuItem gets.
function menuScopes({ surface, symbol, text, at, end, prefix }: Site): string[] {
	if (surface !== 'menus') return [];
	if (symbol === 'THEMES_SUBMENU') return ['ThemesSubMenu'];
	if (symbol === 'TITLE_BAR_TOGGLES') return ['TitleBarContext', 'TitleBarTitleContext'];
	if (symbol !== 'build_workbench_menus') return [];
	const own = prefix.match(/^\s*MenuId::(\w+)\s*,/)?.[1];
	if (own) return [own];
	const before = text.slice(0, at);
	const line = before.slice(before.lastIndexOf('\n') + 1);
	const arm = line.match(/^\s*\(MenuId::(\w+), "[^"]+"\) => Some\(Alt/)?.[1];
	if (arm) return [arm];
	if (/^\s*\(_, "moveFileToTrash"\) => Some\(Alt/.test(line)) return ['ExplorerContext'];
	const item = /^\s*menu\b/.test(prefix) ? 'MenuItem {' + prefix : text.slice(end, end + nearby);
	const menu = item.match(/MenuItem \{ menu(?:: MenuId::(\w+))?,/);
	if (!menu) return [];
	if (menu[1]) return [menu[1]];
	const loop = before.slice(before.lastIndexOf('for menu in ['));
	return [...loop.slice(0, loop.indexOf(']')).matchAll(/MenuId::(\w+)/g)].map(([, name]) => name);
}
