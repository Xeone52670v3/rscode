import * as path from 'node:path';
import * as vscode from 'vscode';
import type { LanguageClient, Range, WorkspaceEdit } from 'vscode-languageclient/node';
import { getLanguageForUri, isSupportedLanguageMode } from '../../../native/target/tsrs/typescript/packages/vscode-typescript/src/util';

// languageFeatures/fileReferences.ts. TypeScript 7 has no fileReferences request, but it answers which imports a rename
// of the file would change: those are its references. Nothing is renamed.
export function registerFileReferences(server: () => Promise<LanguageClient>) {
	void vscode.commands.executeCommand('setContext', 'tsSupportsFileReferences', true);
	return vscode.commands.registerCommand('typescript.findAllFileReferences', async (resource = vscode.window.activeTextEditor?.document.uri) => {
		if (!resource) return void vscode.window.showErrorMessage(vscode.l10n.t('Find file references failed. No resource provided.'));
		const document = await vscode.workspace.openTextDocument(resource);
		if (!isSupportedLanguageMode(document)) return void vscode.window.showErrorMessage(vscode.l10n.t('Find file references failed. Unsupported file type.'));
		if (resource.scheme !== 'file') return void vscode.window.showErrorMessage(vscode.l10n.t('Find file references failed. Unknown file type.'));

		const progress = { location: vscode.ProgressLocation.Window, title: vscode.l10n.t('Finding file references') };
		await vscode.window.withProgress(progress, async (_progress, token) => {
			const client = await server();
			const newUri = resource.with({ path: path.posix.join(path.posix.dirname(resource.path), '__references__' + path.posix.basename(resource.path)) });
			const edit = await client.sendRequest<WorkspaceEdit | null>('workspace/willRenameFiles', { files: [{ oldUri: resource.toString(), newUri: newUri.toString() }] }, token);
			await showInReferencesView(resource, importLocations(edit));
		});
	});
}

// The rename also edits `paths` in tsconfig.json, which upstream does not list.
export function importLocations(edit: WorkspaceEdit | null) {
	const locations: vscode.Location[] = [];
	function add(file: string, edits: readonly { range: Range }[]) {
		const uri = vscode.Uri.parse(file);
		if (!getLanguageForUri(uri)) return;
		for (const { range: { start, end } } of edits) {
			locations.push(new vscode.Location(uri, new vscode.Range(start.line, start.character, end.line, end.character)));
		}
	}
	// Match vscode-languageclient's asWorkspaceEdit: documentChanges takes precedence.
	if (edit?.documentChanges) {
		for (const change of edit.documentChanges) {
			if ('textDocument' in change) add(change.textDocument.uri, change.edits);
		}
	} else if (edit?.changes) {
		for (const [file, edits] of Object.entries(edit.changes)) add(file, edits);
	}
	return locations;
}

async function showInReferencesView(resource: vscode.Uri, locations: vscode.Location[]) {
	const config = vscode.workspace.getConfiguration('references');
	const existing = config.inspect<string>('preferredLocation');
	await config.update('preferredLocation', 'view');
	try {
		await vscode.commands.executeCommand('editor.action.showReferences', resource, new vscode.Position(0, 0), locations);
	} finally {
		await config.update('preferredLocation', existing?.workspaceFolderValue ?? existing?.workspaceValue);
	}
}
