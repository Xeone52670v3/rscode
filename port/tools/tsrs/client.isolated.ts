import { expect, mock, test } from 'bun:test';

const microsoft = '../../../native/target/tsrs/typescript/packages/vscode-typescript/src';
const disposable = { dispose() {} };
const listener = () => disposable;

const sent: unknown[][] = [];
let running = () => {};
let extensionsChanged = () => {};
let options: { initializationOptions: { runExternalCode?: boolean }; middleware: object };
let mdx: object | undefined = {};
const untrusted = new Set<string>();
const workspace = {
	isTrusted: true, workspaceFolders: ['a', 'b'].map(uri => ({ uri })), onDidChangeWorkspaceFolders: listener,
	isResourceTrusted: async (uri: string) => !untrusted.has(uri),
};
mock.module('vscode', () => ({
	workspace,
	commands: { executeCommand: listener, registerCommand: listener },
	Uri: { parse: (uri: string) => uri },
	Range: class { constructor(public line: number, public character: number, public endLine: number, public endCharacter: number) {} },
	Location: class { constructor(public uri: string, public range: object) {} },
	extensions: { getExtension: () => mdx, onDidChange: (changed: () => void) => (extensionsChanged = changed, disposable) },
	languages: { createLanguageStatusItem: () => ({ ...disposable }) },
	Disposable: { from: () => disposable },
}));
mock.module(`${microsoft}/client`, () => ({
	Client: class {
		clientOptions = options = { initializationOptions: {}, middleware: { workspace: {} } };
		constructor(_output: object, initialized: () => void) { running = initialized; }
		async start() { running(); }
		async setContentMapperContributions(contributions: unknown[]) { sent.push(contributions); }
	},
}));
mock.module(`${microsoft}/activeJsTsEditorTracker`, () => ({ ActiveJsTsEditorTracker: class {} }));
mock.module(`${microsoft}/commands`, () => ({ registerServerCommands: listener }));
mock.module(`${microsoft}/lspMiddleware`, () => ({ LspMiddlewareRegistry: class {} }));
mock.module(`${microsoft}/projectStatus`, () => ({ ProjectStatus: class { onLanguageServerInitialized() {} } }));
mock.module(`${microsoft}/util`, () => ({
	contentMappersEnabled: () => true, jsTsLanguageModes: [],
	getLanguageForUri: (uri: string) => uri.endsWith('.ts'), isSupportedLanguageMode: () => true,
}));
mock.module(`${microsoft}/workspaceSymbolMiddleware`, () => ({ workspaceSymbolSendRequestMiddleware: {} }));
const { importLocations } = await import('./fileReferences.ts');
mock.module('./pasteImports', () => ({ registerPasteImports: listener }));
const { createClient } = await import('./client.ts');

test('tsrs gets the MDX mapper at each start and when MDX is switched, and runs mappers only where every folder is trusted', async () => {
	const start = async () => {
		await createClient({ path: 'tsrs', version: '7' }, { error() {} } as never, () => true, () => true, mdx => mdx ? ['mdx'] as never : []).start();
		return options.initializationOptions.runExternalCode;
	};

	expect(await start()).toBe(true);
	running();
	mdx = undefined;
	extensionsChanged();
	expect(sent).toEqual([['mdx'], ['mdx'], []]);

	untrusted.add('b');
	expect(await start()).toBe(false);
	untrusted.clear();
	workspace.isTrusted = false;
	expect(await start()).toBe(false);
});

test('file references accept URI-keyed edits, skip config files and prefer versioned edits', () => {
	const uri = 'file:///app.ts';
	const range = { start: { line: 2, character: 4 }, end: { line: 2, character: 9 } };
	const edits = [{ range, newText: './renamed' }];
	const changes = { [uri]: edits, 'file:///tsconfig.json': edits };
	const expected = [{ uri, range: { line: 2, character: 4, endLine: 2, endCharacter: 9 } }];
	expect(importLocations({ changes })).toEqual(expected);
	const documentChanges = [{ kind: 'create' as const, uri }, { textDocument: { uri, version: 1 }, edits }];
	expect(importLocations({ changes: { 'file:///other.ts': edits }, documentChanges })).toEqual(expected);
	expect(importLocations(null)).toEqual([]);
});
