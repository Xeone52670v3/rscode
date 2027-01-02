import { expect, test } from 'bun:test';
import { join } from 'node:path';
import { runInNewContext } from 'node:vm';

async function loadBridge(token?: string) {
	// Run the inline part of BRIDGE_SCRIPT without the document-start polyfills that follow it.
	const source = await Bun.file(join(import.meta.dir, '../../../native/crates/app/src/webview.rs')).text();
	const script = source.match(/const BRIDGE_SCRIPT: &str = concat!\(\s*r#"([\s\S]*?)"#/);
	if (!script) throw new Error('Missing BRIDGE_SCRIPT');
	const sent: string[] = [];
	const native = { postMessage: (text: string) => sent.push(text) };
	const bridge = token === undefined ? script[1] : `(() => { const webviewBridgeToken = ${JSON.stringify(token)}; ${script[1]} })();`;
	const { port, host } = runInNewContext(`${bridge}
		const port = {};
		window.postMessage({ channel: 'webview-ready' }, '*', [port]);
		({ port, host: globalThis.__vscodeWebviewHost })`, { window: { webkit: { messageHandlers: { vscodeWebviewHost: native } } } });
	return { port, host, sent };
}

test('the webview bridge drops mouse activity reports but forwards extension messages with the same name', async () => {
	const { port, sent } = await loadBridge();
	const report = { channel: 'did-mouse-move', data: { screenX: 10, screenY: 20 } };
	port.onmessage({ data: report });
	port.onmessage({ data: { channel: 'onmessage', data: { message: report } } });
	expect(sent.map(text => JSON.parse(text))).toEqual([
		{ channel: 'webview-ready' },
		{ channel: 'onmessage', data: { message: JSON.stringify(report), buffers: [] } },
	]);
});

test('ready, port and Find messages use the same prefix only with a WebKitGTK token', async () => {
	for (const token of [undefined, 'view-token']) {
		const { port, host, sent } = await loadBridge(token);
		port.onmessage({ data: { channel: 'did-focus', data: null } });
		host.findFocus(true);
		host.findFocus(false);
		host.findHidden();
		expect(sent).toEqual([
			{ channel: 'webview-ready' },
			{ channel: 'did-focus', data: null },
			{ channel: 'find-focus', data: { focused: true } },
			{ channel: 'find-focus', data: { focused: false } },
			{ channel: 'find-hidden', data: null },
		].map(message => (token ?? '') + JSON.stringify(message)));
	}
});
