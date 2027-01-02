// Reviewed literals that share their text with an upstream message by accident. Each row names the
// declarations, the exact values and the reason, so the same word on a button stays in scope.
type Row = [symbols: string, values: string[], reason: string];

const app = 'native/crates/app/src/';
const icon = 'codicon name';
const concatenated = 'upstream joins these parts without localize';
const setting = 'setting value';
const path = 'tree, cache or file path';
const wire = 'webview message type';
const failure = 'path or id before an error that has no upstream message';
const directory = 'user data directory';

const rows: Record<string, Row[]> = {
	'argv.rs': [['USER_DATA_DIR', ['Specifies the directory that user data is kept in. Can be used to open multiple distinct instances of Code.'], 'English CLI output before locale resolution']],
	'backups.rs': [['hash_identifier', ['{}/{type_hash}'], path]],
	'cli_process.rs': [
		['run', ['pre-release'], 'command line flag'],
		['install_dependencies_and_packs', ['Error while installing extension {}: {error:#}'], 'English CLI output before locale resolution'],
	],
	'command_palette.rs': [
		['palette_text', ['{0}'], 'message placeholder'],
		['tf_idf_chunk', ['{} - {value}'], 'search index text'],
	],
	'commands.rs': [['error_value', ['Error', 'Error: {message}'], 'JavaScript error name and stack']],
	'default_settings.rs': [['push_setting', ['{display_enum}: {}'], concatenated]],
	'diagnostics.rs': [['machine', ['unknown'], 'CPU model in the English --status report']],
	'diff_editor.rs': [['title', ['{original} \u2194 {modified}', '{label} ({title})'], concatenated]],
	'editor.rs': [['overflowing_char_count', ['{:.1} KB', '{:.1} MB'], concatenated]],
	'editor/clipboard.rs': [['html_font_family', ['{family}, {DEFAULT_FONT_FAMILY}'], 'CSS font list']],
	'editor/section_headers.rs': [['collect_mark_headers', ['separator'], 'regular expression group']],
	'editor_history.rs': [['serialize', ['default'], 'editor id']],
	'explorer.rs': [['restore_view_state', ['expanded'], 'JSON property']],
	'host_sync.rs': [
		['detailed_reason', ['unknown'], 'edit reason sent to the extension host'],
		['diff_tab_dto', ['default'], 'editor id'],
	],
	'keybindings.rs': [
		['source_explanation', ['built-in'], 'keybinding resolver log'],
		['is_modifier_key single_modifier_dispatch electron_accelerator_in', ['Ctrl', 'Shift', 'Alt', 'Super'], 'key code name, dispatch part or Electron accelerator'],
	],
	'keyboard_mapper.rs': [
		['new', ['Key'], 'DOM key code prefix'],
		['pad', ['null'], 'keyboard mapper dump'],
		['to_electron_accelerator', ['Ctrl', 'Shift', 'Alt', 'Super'], 'Electron accelerator'],
	],
	'languages.rs': [['new', ['{path}: {reason:#}'], failure]],
	'languages/grammars.rs': [['outline compile', ['{}: {error}'], failure]],
	'main.rs': [['prepare_window', ['User'], directory]],
	'main_thread.rs': [['as_external_uri', ['workspace'], 'URI path']],
	'main_thread_errors.rs': [['missing_installed_dependency', ['enable'], 'notification action id']],
	'main_thread_github.rs': [['handle_github_request fetch_gist', ['unknown'], 'error code sent to the extension host']],
	'main_thread_progress.rs': [['report_progress', ['message'], 'JSON property']],
	'merge_editor.rs': [['tab_dto', ['default'], 'editor id']],
	'metered_connection.rs': [['<module>', ['Network'], 'macOS framework']],
	'multi_diff_editor.rs': [
		['tab_dto', ['default'], 'editor id'],
		['status', ['R', 'D', 'A'], 'Git status letter'],
	],
	'notebook/kernels.rs': [['binding_key', ['{view_type}/{notebook}'], path]],
	'outline_model.rs': [['find_id', ['{container_id}/{candidate}'], path]],
	'power.rs': [['thermal_state_name', ['unknown'], 'power monitor thermal state']],
	'power/linux.rs': [['thermal_state', ['unknown'], 'power monitor thermal state']],
	'product_icons.rs': [['DEFAULT_PRODUCT_ICON_THEME', ['Default'], 'stored theme id']],
	'profile_template.rs': [['write', ['{}: {error}'], failure]],
	'quick_input.rs': [['title_text', ['{title} ({steps})'], concatenated]],
	'settings_import.rs': [['write save', ['{}: {error}'], failure]],
	'shell_env.rs': [['do_resolve_unix_shell_env', ['null'], 'exit code or signal in a log']],
	'snippets.rs': [['parse_snippet', ['{}/{name}'], path]],
	'syntax/outline.rs': [['CONTEXT_KINDS NODE_KINDS', ['class', 'constructor', 'event', 'field', 'function', 'impl', 'interface', 'method', 'module', 'namespace', 'object', 'operator', 'package', 'property', 'struct'], 'grammar node or keyword']],
	'syntax/tree_sitter.rs': [['capture_syntax_tokens', ['default', '{selector}: {color}'], 'token color test snapshot']],
	'system_wide_keybindings/linux.rs': [['xdg_trigger', ['Ctrl', 'Alt', 'Shift', 'Super'], 'XDG global shortcut trigger']],
	'tasks/configuration.rs': [
		['USER_TASKS_GROUP_KEY', ['settings'], 'recently used task key'],
		['is_user parse_tasks_json', ['User', 'Workspace'], 'literal task source label in taskConfiguration.ts'],
		['parse_tasks_json', ['{task_type}: {value}'], concatenated],
	],
	'terminal/completion_service.rs': [['join_path', ['{base}/{relative}'], path]],
	'terminal/keys.rs': [['evaluate', ['A', 'D', 'R'], 'terminal key sequence letter']],
	'terminal/kitty_keyboard.rs': [['character_code', ['Key'], 'DOM key code prefix']],
	'terminal/link_parsing.rs': [['generate_link_suffix_regex', ['({suffix_clause})'], 'regular expression group']],
	'terminal/osc99.rs': [['message', ['{title}: {body}'], concatenated]],
	'terminal/profiles.rs': [['detect', ['{base} ({count})'], concatenated]],
	'testing_coverage.rs': [['display_percent', ['{display}%'], concatenated]],
	'theme.rs': [['color_customizations', ['default'], setting]],
	'walkthroughs.rs': [
		['BUILT_INS', ['Beginner'], 'walkthrough id'],
		['module_name', ['empty'], 'walkthrough media module'],
	],
	'webview/linux.rs': [
		['paste_from_gtk', ['Paste'], 'WebKit editing command'],
		['paste_image_script', ['null'], 'JavaScript value'],
	],
	'windows_state.rs': [['new_window_bounds', ['default'], setting]],
	'workbench.rs': [
		['new', ['default'], 'application logo variant'],
		['title_bar', ['pinned'], icon],
		['title_decorated', ['{} {title}'], concatenated],
	],
	'workbench/accessible_view.rs': [
		['id', ['editor'], 'accessible view provider id'],
		['accessible_view_content', ['({label})'], concatenated],
	],
	'workbench/actions.rs': [
		['register_workbench_actions', ['default'], 'editor id'],
		['save_confirm_text', ['{}\n{detail}'], concatenated],
	],
	'workbench/activity.rs': [['composite_title', ['{text} - {description}'], concatenated]],
	'workbench/add_gitignore.rs': [
		['add_picked_template', ['Overwrite'], 'English label of the ported gitignore extension'],
		['templates', ['Global'], 'template directory'],
	],
	'workbench/auto_save.rs': [['auto_save_configuration', ['files'], 'settings section']],
	'workbench/backup_tracker.rs': [['backup_home', ['folders'], 'workspace backup JSON property']],
	'workbench/breakpoint_widget.rs': [['breakpoint_icon', ['{text}, {message}', '{name}: {}'], concatenated]],
	'workbench/bulk_undo.rs': [['run_element', ['Error'], 'JavaScript error name']],
	'workbench/color_detector.rs': [['color_decorators_enabled', ['enable'], 'language setting property']],
	'workbench/comment_thread_widget.rs': [['comment_thread_head', ['close'], icon]],
	'workbench/configuration.rs': [['read_provider_folder_settings', ['{}/{name}'], path]],
	'workbench/configuration_migration.rs': [['workbench_migrations', ['default'], setting]],
	'workbench/configuration_resolver.rs': [
		['show_user_input', ['options'], 'input JSON property'],
		['show_user_input', ['{label}: {value}'], concatenated],
	],
	'workbench/content_hover.rs': [['hover_settings', ['enabled'], 'settings key']],
	'workbench/content_hover_view.rs': [['marker_hover_row hover_action_label', ['({code})', '{label} ({})'], concatenated]],
	'workbench/custom_editor_outline.rs': [['aria_label', ['{name}, {detail}'], concatenated]],
	'workbench/custom_editors.rs': [['TEXT_EDITOR_ID open_with_resolver_in_group store_custom_editors_memento rank_of stored_priority memento_contributions notebook_contribution', ['default', 'editor', 'option'], 'editor id, priority or its JSON property']],
	'workbench/customize_layout.rs': [
		['register_customize_layout_commands', ['default'], setting],
		['toggle_customize_layout', ['close'], icon],
		['customize_layout_entries', ['{} ({aria})'], concatenated],
	],
	'workbench/debug_commands.rs': [['debug_context', ['default'], 'context key value']],
	'workbench/debug_console/repl_suggest.rs': [['repl_items', ['property'], 'debug adapter completion type']],
	'workbench/debug_hover.rs': [
		['debug_hover_complex_value', ['Option', 'Alt'], 'literal key name in debugHover.ts'],
		['collect_debug_hover_rows collect_visualized_hover_rows set_debug_hover_descendants_expanded', ['{parent}/{}', '{key}/{}'], path],
	],
	'workbench/debug_toolbar.rs': [['update_debug_status', ['{text} ({})'], concatenated]],
	'workbench/debug_view.rs': [
		['variable_children', ['{parent}/{}'], path],
		['debug_start_label', ['{title} ({key})'], concatenated],
	],
	'workbench/debug_visualizers.rs': [['visualized_rows', ['{key}/{}'], path]],
	'workbench/dialogs.rs': [['about_details', ['Unknown'], 'literal in dialog.ts createNativeAboutDialogDetails']],
	'workbench/disassembly_view.rs': [['DISASSEMBLY_PATH', ['Disassembly'], 'virtual document path']],
	'workbench/editor_commands.rs': [['register_editor_commands', ['{}: {error}'], failure]],
	'workbench/editor_group_watermark.rs': [['OTHER_ENTRIES', ['settings'], icon]],
	'workbench/editor_groups.rs': [['drop_into_prompt', ['Shift'], 'literal PASS_THROUGH_MODIFIER_LABEL in dnd.ts']],
	'workbench/editor_groups/locked_groups.rs': [['empty_group_toolbar', ['close'], icon]],
	'workbench/editor_insets.rs': [['handle_editor_insets_request', ['message'], wire]],
	'workbench/editor_menus.rs': [['register_editor_menu_commands', ['default'], setting]],
	'workbench/editor_options.rs': [['MOUSE_MIDDLE_CLICK_ACTION', ['default'], setting]],
	'workbench/editor_placeholder.rs': [['run_placeholder_action', ['Open Anyway', 'Try Again', 'Show Logs'], 'match on the untranslated action label']],
	'workbench/editor_quick_access.rs': [['editor_pick_items', ['close'], icon]],
	'workbench/editor_view.rs': [
		['editor_title_primary_actions editor_title_close_action tab', ['close', 'pinned'], icon],
		['editor_actions_location', ['default'], setting],
		['editor_title_actions', ['Open Settings (UI)', 'Toggle Layout'], 'element id of a button without a tooltip'],
		['editor_title_hover', ['{name} ({})'], concatenated],
	],
	'workbench/editor_view/cursor_blink.rs': [['EDITOR_OPTION_NAMES', ['find'], 'editor option name']],
	'workbench/editor_view/fit_tabs.rs': [['new', ['User', 'Dark Modern'], 'fixture directory or theme id']],
	'workbench/editor_view/merge_editor_view.rs': [['merge_args', ['Input 1', 'Input 2'], 'literal label in mergeEditor devCommands.ts']],
	'workbench/editor_view/multi_diff_editor_view.rs': [
		['open_scm_history_item_multi_diff', ['{} ({display_id})'], concatenated],
		['json_patch', ['{path}/{}'], path],
	],
	'workbench/editor_view/quick_diff_widget.rs': [['quick_diff_actions', ['close'], icon]],
	'workbench/empty_editor_hint/actions.rs': [
		['empty_editor_hint_entry_groups', ['files'], icon],
		['empty_editor_hint_actions', ['{0}'], 'message placeholder'],
	],
	'workbench/extensions_list_view.rs': [['activation_time', ['{}ms'], 'literal in extensionsWidgets.ts']],
	'workbench/find_widget.rs': [
		['restore_find_state save_find_histories', ['workspace'], setting],
		['find_widget', ['close'], icon],
		['find_announcement', ['{line}, {announcement}'], concatenated],
	],
	'workbench/hierarchy_peek.rs': [['hierarchy_peek_widget', ['close'], icon]],
	'workbench/history_actions.rs': [['record_navigation', ['default'], 'editor id']],
	'workbench/icon_select_box.rs': [['ICONS', ['package', 'key'], icon]],
	'workbench/inline_completions.rs': [
		['stop_inline_completions', ['empty'], 'inline completion end reason'],
		['inline_completions_hover_toolbar', ['{}/{count}'], concatenated],
	],
	'workbench/inspect_tokens.rs': [
		['inspect', ['{textmate_text} ({length})'], concatenated],
		['token_type_name', ['Other', 'Comment'], 'literal token type in inspectEditorTokens.ts'],
	],
	'workbench/interactive.rs': [['interactive_input_hint', ['{0}'], 'message placeholder']],
	'workbench/keybindings_editor_view.rs': [['modal_header', ['close'], icon]],
	'workbench/keyboard.rs': [
		['dispatch_key is_lone_modifier_up is_modifier_name', ['meta', 'function'], 'key name'],
		['workspace_context', ['empty', 'workspace'], 'context key value'],
	],
	'workbench/language_status.rs': [['pin_action', ['pinned'], icon]],
	'workbench/lifecycle.rs': [['backup_failed', ['{}\n{advice}'], concatenated]],
	'workbench/links.rs': [['hover_message', ['{label} ({kb})'], concatenated]],
	'workbench/manage_stores.rs': [
		['store_buttons', ['close'], icon],
		['unique_store_name', ['{host} ({number})'], 'stored name of an extension store'],
		['set_enabled', ['enabled'], 'extension store JSON property'],
	],
	'workbench/marker_navigation.rs': [
		['marker_navigation_widget', ['close'], icon],
		['marker_message marker_aria_label', ['({code})', '{line}, {label}'], concatenated],
	],
	'workbench/media_preview.rs': [
		['register_media_preview_commands handle_media_preview_message', ['default'], 'editor id'],
		['post_media_message', ['message'], wire],
	],
	'workbench/menubar.rs': [['native_menus', ['{0}'], 'message placeholder']],
	'workbench/named_layouts.rs': [
		['DEFAULT_ID', ['default'], 'layout id'],
		['get_settings set_settings create_named_layout delete_named_layout', ['settings'], 'layout storage key'],
	],
	'workbench/notebook_editor.rs': [
		['run_cells_element', ['Error'], 'JavaScript error name'],
		['post post_with_buffer', ['message'], wire],
	],
	'workbench/notebook_editor/find.rs': [
		['notebook_find_research', ['find'], wire],
		['notebook_find_widget', ['close'], icon],
	],
	'workbench/notebook_variables.rs': [['row_key', ['{NOTEBOOK_VARIABLES_VIEW}/{id}'], path]],
	'workbench/notebooks.rs': [
		['notebook_types', ['default'], 'notebook editor priority'],
		['select_kernel', ['{extension}/{id}'], path],
	],
	'workbench/open_editors_view.rs': [['open_editor_row', ['pinned', 'close'], icon]],
	'workbench/opener.rs': [['open_with', ['Error: {message}'], 'JavaScript error text']],
	'workbench/output_compound.rs': [['save_output_as import_log', ['log'], 'file extension']],
	'workbench/panel.rs': [
		['panel_part auxiliary_bar_part', ['close'], icon],
		['panel_tab_hover', ['{title} - {}'], concatenated],
	],
	'workbench/parameter_hints.rs': [
		['parameter_hints_typed', ['enabled'], 'settings key'],
		['parameter_hints_widget', ['{:0digits$}/{}'], concatenated],
	],
	'workbench/part_grid.rs': [['register_layout_actions', ['default'], setting]],
	'workbench/paste_edits.rs': [['show_paste_selector', ['blank'], icon]],
	'workbench/perf_view.rs': [
		['PERF_PATH', ['Startup Performance'], 'virtual document path'],
		['perf_markdown', ['Info', 'Extension', 'Event'], 'literal table header in perfviewEditor.ts'],
	],
	'workbench/preferences.rs': [['reveal_setting', ['object', 'settings'], 'JSON schema type or workspace JSON property']],
	'workbench/preferences/edit_setting.rs': [['update_edit_setting', ['settings'], 'workspace JSON property']],
	'workbench/preferences/unsupported_settings.rs': [['parse_settings', ['settings'], 'workspace JSON property']],
	'workbench/problems_view.rs': [
		['focused_related_message', ['message'], 'JSON property'],
		['problems_marker_row', ['({code})'], concatenated],
	],
	'workbench/profiles_editor_view.rs': [
		['RESOURCES new_profile_error', ['settings'], 'profile resource type'],
		['create_profile_from_form untitled_name', ['{name} {}', '{base} {}'], concatenated],
		['save_profile_template', ['{}: {error}'], failure],
	],
	'workbench/quick_access.rs': [['command_picks', ['close'], icon]],
	'workbench/quick_access/goto_symbol.rs': [['close_kind_separator', ['{0}'], 'message placeholder']],
	'workbench/quick_access/views.rs': [['view_picks', ['{parent} / {}'], concatenated]],
	'workbench/quick_input_view.rs': [['quick_input_button quick_input_row quick_input_separator_row', ['blank'], icon]],
	'workbench/quick_pick_pin.rs': [['pin_button', ['pinned'], icon]],
	'workbench/refactor_preview.rs': [['row_key', ['{category}/{file}'], path]],
	'workbench/references_peek.rs': [['references_peek_widget', ['close'], icon]],
	'workbench/settings_editor_view.rs': [
		['apply_filter_action apply_settings_filter', ['{rest} {word}', '{} {word}', '{filter} {}'], 'Settings query syntax'],
		['settings_tabs setting_indicators', ['{name} ({count})', '{prefix}: {}'], concatenated],
	],
	'workbench/settings_editor_view/list_widget.rs': [['list_data_row', ['close'], icon]],
	'workbench/settings_import.rs': [['write_settings_import', ['{id}: {reason}'], failure]],
	'workbench/snippet_actions.rs': [['configure_snippets', ['({id})'], concatenated]],
	'workbench/task_quick_pick.rs': [['top_level_entries', ['close'], icon]],
	'workbench/task_service.rs': [
		['configured_tasks', ['User'], 'literal task source label in taskConfiguration.ts'],
		['task_launch_config', ['{process} {}'], 'command line'],
	],
	'workbench/terminal_find.rs': [['terminal_find_widget', ['close'], icon]],
	'workbench/terminal_history.rs': [['recent_command_picks recent_cwd_picks', ['close'], icon]],
	'workbench/terminal_initial_hint.rs': [['initial_hint_content', ['{0}'], 'message placeholder']],
	'workbench/terminal_quick_access.rs': [['terminal_picks', ['editor'], 'literal separator in terminalQuickAccess.ts']],
	'workbench/terminal_view.rs': [['profile_description', ['{path} {}'], 'command line']],
	'workbench/testing_coverage_view.rs': [
		['push_coverage_rows', ['{label}/{}'], path],
		['test_coverage_view_pane', ['close'], icon],
	],
	'workbench/testing_filter.rs': [['toggled_text', ['{text} {term}'], 'test filter query']],
	'workbench/testing_peek.rs': [['testing_peek_widget', ['close'], icon]],
	'workbench/testing_results.rs': [
		['id', ['{result}/{task}', '{result}/{test}'], path],
		['results_row', ['close'], icon],
	],
	'workbench/themes.rs': [
		['show_glass_menu', ['{}: {strength}'], 'RSCode menu item, no upstream message'],
		['sync_app_icon', ['default'], 'application icon variant'],
	],
	'workbench/title_bar_actions.rs': [['register_title_bar_actions', ['default'], setting]],
	'workbench/tree_view.rs': [['validate_view_descriptors', ['collapsed'], 'view visibility value']],
	'workbench/trusted_publishers.rs': [['registered_publisher', ['{} on {}'], 'RSCode extension store, no upstream message']],
	'workbench/unattended_restart.rs': [
		['editor_kind', ['default', '{type_id}, {editor_id}'], 'editor id'],
		['describe_blockers', ['{blocker} ({detail})'], 'restart log'],
	],
	'workbench/unusual_line_terminators.rs': [['unusual_line_terminators_setting', ['prompt'], setting]],
	'workbench/user_data_profile.rs': [
		['manage_activity_title', ['{} - {description}'], concatenated],
		['update_current_profile install_template_extensions', ['{}: {error}', '{id}: {reason}'], failure],
	],
	'workbench/variable_menu.rs': [
		['variable_menu_context', ['variable'], 'context key value'],
		['register_variable_menu_commands', ['{}: {value}'], 'copied watch expression'],
	],
	'workbench/view_containers.rs': [['register_view_container_commands', ['{0}'], 'message placeholder']],
	'workbench/view_locations.rs': [
		['moved_view_title', ['{container_title}: {title}'], concatenated],
		['store_moved_view_expanded', ['collapsed'], 'JSON property'],
	],
	'workbench/view_panes.rs': [['view_pane_container', ['{container_title}: {pane_title}'], concatenated]],
	'workbench/view_visibility.rs': [['initial_visibility', ['collapsed'], 'view visibility value']],
	'workbench/views_welcome.rs': [['visible_contents', ['default'], 'welcome view condition']],
	'workbench/webview_panels.rs': [
		['handle_webview_request create_webview', ['message'], wire],
		['webview_styles', ['editor'], 'settings section'],
		['webview_origin', ['{extension_id}/{view_type}'], path],
		['keystroke', ['Key'], 'DOM key code prefix'],
	],
	'workbench/welcome_page.rs': [
		['welcome_start_list', ['{} {shortcut}'], concatenated],
		['post_enabled_context_keys', ['message'], wire],
	],
	'workbench/zed_code.rs': [['status_value', ['failed'], 'extension status value']],
	'zed_theme.rs': [
		['ANSI', ['Black', 'Blue', 'Cyan', 'Green', 'Magenta', 'Red', 'White', 'Yellow'], 'terminal color id'],
		['icon_associations', ['collapsed', 'expanded'], 'Zed icon theme property'],
	],
};

export function literalInvariant(file: string, symbol: string, english: string): string | undefined {
	if (!file.startsWith(app)) return;
	return rows[file.slice(app.length)]?.find(([symbols, values]) => symbols.split(' ').includes(symbol) && values.includes(english))?.[2];
}
