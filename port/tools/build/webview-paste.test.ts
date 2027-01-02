import { expect, test } from 'bun:test';
import { createHash } from 'node:crypto';
import { existsSync } from 'node:fs';
import { join } from 'node:path';
import { runInNewContext } from 'node:vm';
import { vscodeSrc } from '../lib/vscode-src.ts';

const page = join(vscodeSrc, 'src/vs/workbench/contrib/webview/browser/pre/index.html');

// The tools-only CI job has no VS Code checkout. Apply the patch to stdout to keep upstream untouched.
test.skipIf(!existsSync(vscodeSrc))('WebView2 keeps paste, while other clipboard shortcuts still reach the workbench', () => {
	const patch = join(import.meta.dir, '../../patches/src-webview-paste.patch');
	const result = Bun.spawnSync(['patch', '-s', '-o', '-', '-i', patch, page]);
	expect(result.exitCode).toBe(0);
	const html = result.stdout.toString().replaceAll('\r\n', '\n');
	const script = html.match(/<script async type="module">([\s\S]*?)<\/script>/)![1];
	expect(html).toContain(`'sha256-${createHash('sha256').update(script).digest('base64')}'`);

	// Run the host page's keydown handler and its predicates without a DOM or access to the real clipboard.
	const handler = script.slice(script.indexOf('const handleInnerKeydown ='), script.indexOf('const handleInnerKeyup ='));
	const predicates = script.slice(script.indexOf('function isCopyPasteOrCut('), script.indexOf('// #region Mouse activity forwarding'));
	const events: string[] = [];
	const keydown = runInNewContext(`${handler}\n${predicates}\nhandleInnerKeydown`, {
		onElectron: true, forwardKeyEvent: (name: string) => events.push(name),
	});
	const press = (keyCode: number, ctrlKey: boolean, shiftKey = false, altKey = false) => {
		events.length = 0;
		keydown({ keyCode, ctrlKey, shiftKey, altKey, preventDefault: () => events.push('preventDefault') });
		return events;
	};
	expect(press(86, true)).toEqual([]); // Ctrl+V
	expect(press(86, true, true)).toEqual([]); // Ctrl+Shift+V
	expect(press(45, false, true)).toEqual([]); // Shift+Insert
	const forwarded = ['preventDefault', 'did-keydown'];
	expect(press(67, true)).toEqual(forwarded); // Copy
	expect(press(88, true)).toEqual(forwarded); // Cut
	expect(press(88, true, true)).toEqual(forwarded); // Extensions
	expect(press(86, true, false, true)).toEqual(forwarded); // Ctrl+Alt+V
});

test.skipIf(!existsSync(vscodeSrc))('the webview bridge forwards keydowns and extension messages but skips key release reports', async () => {
	const html = await Bun.file(page).text();
	const handlers = html.slice(html.indexOf('const handleInnerKeydown ='), html.indexOf('// #region Mouse activity forwarding'));
	const source = await Bun.file(join(import.meta.dir, '../../../native/crates/app/src/webview.rs')).text();
	const bridge = source.match(/const BRIDGE_SCRIPT: &str = concat!\(\s*r#"([\s\S]*?)"#/);
	if (!bridge) throw new Error('Missing BRIDGE_SCRIPT');

	const sent: unknown[] = [];
	const native = { postMessage: (text: string) => sent.push(JSON.parse(text)) };
	const { down, up, host } = runInNewContext(`${bridge[1]}
		const port = {};
		window.postMessage({ channel: 'webview-ready' }, '*', [port]);
		const hostMessaging = { postMessage: (channel, data) => port.onmessage({ data: { channel, data } }) };
		${handlers}
		({ down: handleInnerKeydown, up: handleInnerKeyup, host: hostMessaging })`, {
		window: { webkit: { messageHandlers: { vscodeWebviewHost: native } } }, onElectron: true, keyEventToken: 'test',
	});

	const keys = [{ key: 'a', keyCode: 65 }, { key: 'Enter', keyCode: 13 }, { key: 'Enter', keyCode: 13, ctrlKey: true }];
	for (const key of keys) {
		down(key);
		up(key);
	}
	const message = { channel: 'did-keyup' };
	host.postMessage('onmessage', { message });
	expect(sent).toEqual([
		{ channel: 'webview-ready' },
		...keys.map(key => ({ channel: 'did-keydown', data: { ...key, keyEventToken: 'test' } })),
		{ channel: 'onmessage', data: { message: JSON.stringify(message), buffers: [] } },
	]);
});
