import { expect, test } from 'bun:test';
import { AsyncLocalStorage } from 'node:async_hooks';
import { createHash } from 'node:crypto';
import { copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { runInNewContext } from 'node:vm';
import { vscodeSrc } from '../lib/vscode-src.ts';

// Apply both host patches in build-exthost order without changing the VS Code checkout.
function patchedScript() {
	const dir = mkdtempSync(join(tmpdir(), 'webview-menu-'));
	try {
		const page = join(dir, 'index.html');
		copyFileSync(join(vscodeSrc, 'src/vs/workbench/contrib/webview/browser/pre/index.html'), page);
		for (const name of ['src-webview-paste.patch', 'src-webview-window-menu.patch']) {
			const patch = join(import.meta.dir, '../../patches', name);
			expect(Bun.spawnSync(['patch', '-s', '-i', patch, page]).exitCode).toBe(0);
		}
		const html = readFileSync(page, 'utf8').replaceAll('\r\n', '\n');
		const script = html.match(/<script async type="module">([\s\S]*?)<\/script>/)![1];
		expect(html).toContain(`'sha256-${createHash('sha256').update(script).digest('base64')}'`);
		return script;
	} finally {
		rmSync(dir, { recursive: true, force: true });
	}
}

test.skipIf(!existsSync(vscodeSrc))('WebView2 sends the document generation of the frame that raised the menu', () => {
	const script = patchedScript();
	const listener = script.slice(script.indexOf("contentWindow.addEventListener('contextmenu'"), script.indexOf("contentWindow.addEventListener('dragenter'"));
	const listeners: (() => void)[] = [];
	const events: string[][] = [];
	const bind = runInNewContext(`(data) => { ${listener} }`, {
		contentWindow: { addEventListener: (_: string, handler: (e: unknown) => void) => listeners.push(() => handler({ preventDefault() {}, target: null })) },
		hostMessaging: { postMessage: (channel: string, data: { documentGeneration: string }) => events.push([channel, data.documentGeneration]) },
	});
	bind({ documentGeneration: '42' });
	bind({ documentGeneration: '43' });
	listeners[0]();
	listeners[1]();
	expect(events).toEqual([['did-context-menu', '42'], ['did-context-menu', '43']]);
});

// Use the patched registration, local dispatch and RPC entry points with a recording proxy.
function menuCommandHost(calls: unknown[][]) {
	const dir = mkdtempSync(join(tmpdir(), 'webview-command-'));
	try {
		const path = 'src/vs/workbench/api/common';
		mkdirSync(join(dir, path), { recursive: true });
		for (const file of ['extHostCommands.ts', 'extHost.protocol.ts']) {
			copyFileSync(join(vscodeSrc, path, file), join(dir, path, file));
		}
		const patch = join(import.meta.dir, '../../patches/src-extHostCommands.patch');
		expect(Bun.spawnSync(['patch', '-s', '-p1', '-i', patch], { cwd: dir }).exitCode).toBe(0);
		const source = readFileSync(join(dir, path, 'extHostCommands.ts'), 'utf8').replaceAll('\r\n', '\n');
		const fixture = `
			class Commands {
				#proxy = proxy;
				#extHostTelemetry = {};
				${source.match(/readonly #webviewMenus = .*;/)![0]}
				${source.match(/#webviewMenuScope\?: .*;/)![0]}
				_commands = new Map();
				_executionParticipants = [];
				_argumentProcessors = [{ processArgument: context => ({ ...context }) }];
				_logService = { trace() {}, error() {} };
				converter = {};
				_reportTelemetry() {}
				${source.slice(source.indexOf('\n\tregisterCommand(global:'), source.indexOf('\n\tprivate _reportTelemetry('))}
				${source.slice(source.indexOf('\n\t$executeContributedCommand('), source.indexOf('\n\tgetCommands('))}
			}
			globalThis.commands = new Commands();
		`;
		const script = new Bun.Transpiler({ loader: 'ts' }).transformSync(fixture);
		return runInNewContext(script + '\nglobalThis.commands', {
			AsyncLocalStorage,
			StopWatch: { create: () => ({ elapsed: () => 0 }) },
			extHostTypes: { Disposable: class {} },
			proxy: {
				$registerCommand() {},
				$fireCommandActivationEvent() {},
				async $executeCommand(...args: unknown[]) { calls.push(structuredClone(args)); },
			},
			cloneAndChange: (args: unknown[]) => args.slice(),
			revive: (value: unknown) => value,
			isCancellationError: () => false,
			toErrorMessage: (error: Error) => error.message,
		});
	} finally {
		rmSync(dir, { recursive: true, force: true });
	}
}

test.skipIf(!existsSync(vscodeSrc))('only a live webview menu callback can forward its original argument', async () => {
	const copy = 'editor.action.clipboardCopyAction';
	const calls: unknown[][] = [];
	const commands = menuCommandHost(calls);
	let saved: { webview?: string; section?: string };
	commands.registerCommand(true, 'port.local', async (context: object) => {
		expect(context).toBe(saved);
		await Promise.resolve();
		await commands.executeCommand(copy, context);
	});
	commands.registerCommand(true, 'port.item', async (context: typeof saved) => {
		saved = context;
		expect(Reflect.ownKeys(context)).toEqual(['webview', 'section']);
		await commands.executeCommand('port.other', context);
		await commands.executeCommand(copy, { ...context });
		await commands.executeCommand('port.local', context);
		await commands.executeCommand(copy, context);
	});
	const context = { webview: 'preview', section: 'image' };
	await commands.$executeContributedCommand({ id: 'port.item', webviewMenu: 'invocation' }, context);
	await commands.executeCommand(copy, saved!);
	delete saved!.webview;
	await commands.executeCommand(copy, saved!);
	expect(calls).toEqual([
		['port.other', [context], true],
		[copy, [context], true],
		[copy, [context], true, ''],
		[copy, [context], true, 'invocation'],
		[copy, [context], true, ''],
		[copy, [{ section: 'image' }], true, ''],
	]);
});

test.skipIf(!existsSync(vscodeSrc))('a changed or retained menu object never becomes an ordinary clipboard request', async () => {
	const paste = 'editor.action.clipboardPasteAction';
	const calls: unknown[][] = [];
	const commands = menuCommandHost(calls);
	let saved: { webview?: string };
	commands.registerCommand(true, 'port.item', async (context: typeof saved) => {
		saved = context;
		context.webview = 'other';
		await commands.executeCommand(paste, context);
		delete context.webview;
		await commands.executeCommand(paste, context);
		throw new Error('menu failed');
	});
	const failed = commands.$executeContributedCommand({ id: 'port.item', webviewMenu: 'invocation' }, { webview: 'preview' });
	expect(await failed.catch((error: Error) => error.message)).toBe('menu failed');
	await commands.executeCommand(paste, saved!);
	saved!.webview = 'preview';
	await commands.executeCommand(paste, saved!);
	await commands.executeCommand(paste, {});
	expect(calls).toEqual([
		[paste, [{ webview: 'other' }], true, ''],
		[paste, [{}], true, ''],
		[paste, [{}], true, ''],
		[paste, [{ webview: 'preview' }], true, ''],
		[paste, [{}], true],
	]);
});
