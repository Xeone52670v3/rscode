import { expect, test } from 'bun:test';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { runInNewContext } from 'node:vm';

const clipboardRs = readFileSync(
	join(import.meta.dir, '../../../native/crates/app/src/webview/linux/clipboard.rs'),
	'utf8',
);

function extractRawConst(name: string): string {
	const match = clipboardRs.match(new RegExp(`const ${name}: &str = r#"([\\s\\S]*?)"#;`));
	if (!match) throw new Error(`Missing ${name} in clipboard.rs`);
	return match[1];
}

const ISOLATED_SCRIPT = extractRawConst('CLIPBOARD_ISOLATED_SCRIPT');
const PAGE_SCRIPT = extractRawConst('CLIPBOARD_PAGE_SCRIPT');

interface Listener {
	fn: (event: any) => void;
	capture: boolean;
}

function createHarness(selection: string) {
	const posted: string[] = [];
	const relayed: Array<{ type: string; detail?: unknown }> = [];
	const timers: Array<() => void> = [];
	const listeners = new Map<string, Listener[]>();

	class FakeDataTransfer {
		store = new Map<string, string>();
		setData(type: string, data: string) {
			this.store.set(type, String(data));
		}
		clearData(type?: string) {
			if (type === undefined) this.store.clear();
			else this.store.delete(type);
		}
	}

	class FakeCustomEvent {
		type: string;
		detail: unknown;
		constructor(type: string, init?: { detail?: unknown }) {
			this.type = type;
			this.detail = init?.detail;
		}
	}

	const win: any = {
		DataTransfer: FakeDataTransfer,
		CustomEvent: FakeCustomEvent,
		HTMLIFrameElement: class {},
		document: {
			activeElement: null,
			addEventListener: () => {},
		},
		navigator: {
			userActivation: { isActive: false },
			clipboard: {
				writeText: async () => {},
				write: async () => {},
			},
		},
		webkit: {
			messageHandlers: {
				rscodeClipboard: {
					postMessage: (text: string) => posted.push(text),
				},
			},
		},
		getSelection: () => ({ toString: () => selection }),
		setTimeout: (fn: () => void) => {
			timers.push(fn);
			return timers.length;
		},
		addEventListener: (type: string, fn: (e: any) => void, capture = false) => {
			const list = listeners.get(type) ?? [];
			list.push({ fn, capture: Boolean(capture) });
			listeners.set(type, list);
		},
		dispatchEvent: (event: any) => {
			if (event.type === '__rscode_cb_data' || event.type === '__rscode_cb_clear') {
				relayed.push({ type: event.type, detail: event.detail });
			}
			const list = listeners.get(event.type) ?? [];
			for (const l of list) {
				if (l.capture) l.fn(event);
			}
			for (const l of list) {
				if (!l.capture) l.fn(event);
			}
		},
	};
	win.window = win;

	runInNewContext(ISOLATED_SCRIPT, { window: win });
	runInNewContext(PAGE_SCRIPT, { window: win });

	const flushTimers = () => {
		while (timers.length > 0) {
			const fn = timers.shift()!;
			fn();
		}
	};

	const dispatchCopy = (opts: { isTrusted: boolean; onCopy?: (event: any) => void; deferFlush?: boolean }) => {
		const clipboardData = new win.DataTransfer();
		const event = {
			type: 'copy',
			isTrusted: opts.isTrusted,
			defaultPrevented: false,
			clipboardData,
			preventDefault() {
				this.defaultPrevented = true;
			},
		};
		const pageListener = opts.onCopy ? { fn: opts.onCopy, capture: false } : null;
		const list = listeners.get('copy') ?? [];
		if (pageListener) list.push(pageListener);
		try {
			win.dispatchEvent(event);
		} finally {
			if (pageListener) {
				const idx = list.indexOf(pageListener);
				if (idx >= 0) list.splice(idx, 1);
			}
		}
		if (!opts.deferFlush) flushTimers();
	};

	return { win, posted, relayed, dispatchCopy, flushTimers };
}

test('canceled trusted copy publishes active clipboardData and ignores unrelated DataTransfer', () => {
	const { win, posted, relayed, dispatchCopy } = createHarness('SELECTED');
	dispatchCopy({
		isTrusted: true,
		onCopy: (e) => {
			e.preventDefault();
			e.clipboardData.setData('text/plain', 'A');
			// Synchronously mutate an unrelated DataTransfer before setTimeout clears pageState.active.
			const unrelated = new win.DataTransfer();
			unrelated.setData('text/plain', 'SPOOF');
			unrelated.clearData('text/plain');
		},
	});
	expect(relayed).toEqual([{ type: '__rscode_cb_data', detail: 'A' }]);
	expect(posted).toEqual(['A']);
});

test('uncanceled trusted copy publishes selection even if custom clipboardData was written', () => {
	const { posted, dispatchCopy } = createHarness('SELECTED');
	dispatchCopy({
		isTrusted: true,
		onCopy: (e) => {
			e.clipboardData.setData('text/plain', 'CUSTOM');
		},
	});
	expect(posted).toEqual(['SELECTED']);
});

test('clearData on active clipboardData clears pending custom text during canceled copy', () => {
	const { posted, relayed, dispatchCopy } = createHarness('SELECTED');
	dispatchCopy({
		isTrusted: true,
		onCopy: (e) => {
			e.preventDefault();
			e.clipboardData.setData('text/plain', 'A');
			e.clipboardData.clearData('text/plain');
		},
	});
	expect(relayed).toEqual([
		{ type: '__rscode_cb_data', detail: 'A' },
		{ type: '__rscode_cb_clear', detail: undefined },
	]);
	expect(posted).toEqual([]);
});

test('untrusted copy events are ignored', () => {
	const { posted, relayed, dispatchCopy } = createHarness('SELECTED');
	dispatchCopy({
		isTrusted: false,
		onCopy: (e) => {
			e.preventDefault();
			e.clipboardData.setData('text/plain', 'SPOOF');
		},
	});
	expect(relayed).toEqual([]);
	expect(posted).toEqual([]);
});

test('untrusted copy with no page handler does not publish the selection', () => {
	const { posted, relayed, dispatchCopy } = createHarness('SELECTED');
	dispatchCopy({ isTrusted: false });
	expect(relayed).toEqual([]);
	expect(posted).toEqual([]);
});

test('two trusted copy events in one frame preserve the first event custom text', () => {
	const { posted, dispatchCopy, flushTimers } = createHarness('SELECTED');
	dispatchCopy({
		isTrusted: true,
		deferFlush: true,
		onCopy: (e) => {
			e.preventDefault();
			e.clipboardData.setData('text/plain', 'FIRST');
		},
	});
	dispatchCopy({
		isTrusted: true,
		deferFlush: true,
		onCopy: (e) => {
			e.preventDefault();
		},
	});
	flushTimers();
	expect(posted).toEqual(['FIRST']);
});

test('paste_script traverses shadow roots into nested same-origin iframes', () => {
	const match = clipboardRs.match(/pub\(super\) fn paste_script[\s\S]*?r#"([\s\S]*?)"#/);
	if (!match) throw new Error('Missing paste_script template in clipboard.rs');
	const script = match[1]
		.replaceAll('{{', '{')
		.replaceAll('}}', '}')
		.replace('{uri_guard}', '')
		.replace('{image_line}', '')
		.replace('{text}', JSON.stringify('PASTED'));

	const received: Array<{ target: string; text: string | undefined }> = [];
	const inserted: string[] = [];

	class FakeDataTransfer {
		store = new Map<string, string>();
		setData(type: string, data: string) {
			this.store.set(type, String(data));
		}
		getData(type: string) {
			return this.store.get(type);
		}
	}
	class FakeClipboardEvent {
		type: string;
		clipboardData: FakeDataTransfer;
		constructor(type: string, init: { clipboardData: FakeDataTransfer }) {
			this.type = type;
			this.clipboardData = init.clipboardData;
		}
	}

	const innerInput = {
		tagName: 'INPUT',
		dispatchEvent(e: FakeClipboardEvent) {
			received.push({ target: 'inner-input', text: e.clipboardData.getData('text/plain') });
			return false;
		},
	};
	const innerWin = {
		DataTransfer: FakeDataTransfer,
		ClipboardEvent: FakeClipboardEvent,
		document: {
			activeElement: innerInput,
			body: innerInput,
			execCommand: (_cmd: string, _ui: boolean, text: string) => inserted.push(text),
		},
	};
	const shadowIframe = {
		tagName: 'IFRAME',
		contentWindow: innerWin,
		dispatchEvent() {
			received.push({ target: 'shadow-iframe', text: undefined });
			return true;
		},
	};
	const shadowHost = {
		tagName: 'DIV',
		shadowRoot: { activeElement: shadowIframe },
	};
	const activeFrameWin = {
		DataTransfer: FakeDataTransfer,
		ClipboardEvent: FakeClipboardEvent,
		document: {
			activeElement: shadowHost,
			body: shadowHost,
			execCommand: () => {},
		},
	};
	const hostDoc = {
		getElementById: (id: string) => (id === 'active-frame' ? { contentWindow: activeFrameWin } : null),
	};

	runInNewContext(script, { document: hostDoc, window: activeFrameWin });
	expect(received).toEqual([{ target: 'inner-input', text: 'PASTED' }]);
	expect(inserted).toEqual([]);
});

test('paste_script skips insertText fallback when uncanceled paste handler moves focus', () => {
	const match = clipboardRs.match(/pub\(super\) fn paste_script[\s\S]*?r#"([\s\S]*?)"#/);
	if (!match) throw new Error('Missing paste_script template in clipboard.rs');
	const script = match[1]
		.replaceAll('{{', '{')
		.replaceAll('}}', '}')
		.replace('{uri_guard}', '')
		.replace('{image_line}', '')
		.replace('{text}', JSON.stringify('SECRET'));

	const inserted: string[] = [];
	class FakeDataTransfer {
		setData() {}
	}
	class FakeClipboardEvent {
		constructor() {}
	}
	const otherField = { tagName: 'INPUT' };
	const doc: any = {
		activeElement: null,
		body: null,
		execCommand: (_cmd: string, _ui: boolean, text: string) => inserted.push(text),
	};
	const originalField = {
		tagName: 'INPUT',
		dispatchEvent() {
			doc.activeElement = otherField;
			return true;
		},
	};
	doc.activeElement = originalField;
	doc.body = originalField;
	const activeFrameWin = {
		DataTransfer: FakeDataTransfer,
		ClipboardEvent: FakeClipboardEvent,
		document: doc,
	};
	const hostDoc = {
		getElementById: (id: string) => (id === 'active-frame' ? { contentWindow: activeFrameWin } : null),
	};

	runInNewContext(script, { document: hostDoc, window: activeFrameWin });
	expect(inserted).toEqual([]);

	const steadyInserted: string[] = [];
	const steadyDoc: any = {
		activeElement: null,
		body: null,
		execCommand: (_cmd: string, _ui: boolean, text: string) => steadyInserted.push(text),
	};
	const steadyField = {
		tagName: 'INPUT',
		dispatchEvent: () => true,
	};
	steadyDoc.activeElement = steadyField;
	steadyDoc.body = steadyField;
	const steadyWin = {
		DataTransfer: FakeDataTransfer,
		ClipboardEvent: FakeClipboardEvent,
		document: steadyDoc,
	};
	const steadyHostDoc = {
		getElementById: (id: string) => (id === 'active-frame' ? { contentWindow: steadyWin } : null),
	};
	runInNewContext(script, { document: steadyHostDoc, window: steadyWin });
	expect(steadyInserted).toEqual(['SECRET']);
});

test('paste_script targets focused host input instead of active-frame', () => {
	const match = clipboardRs.match(/pub\(super\) fn paste_script[\s\S]*?r#"([\s\S]*?)"#/);
	if (!match) throw new Error('Missing paste_script template in clipboard.rs');
	const script = match[1]
		.replaceAll('{{', '{')
		.replaceAll('}}', '}')
		.replace('{uri_guard}', '')
		.replace('{image_line}', '')
		.replace('{text}', JSON.stringify('FIND_QUERY'));

	const received: Array<{ target: string; text: string }> = [];
	const hostInserted: string[] = [];
	const frameInserted: string[] = [];
	class FakeDataTransfer {
		data = new Map<string, string>();
		setData(type: string, value: string) {
			this.data.set(type, value);
		}
	}
	class FakeClipboardEvent {
		clipboardData: FakeDataTransfer;
		constructor(_type: string, init: { clipboardData: FakeDataTransfer }) {
			this.clipboardData = init.clipboardData;
		}
	}
	const frameInput = {
		tagName: 'INPUT',
		dispatchEvent(ev: FakeClipboardEvent) {
			received.push({ target: 'frame-input', text: ev.clipboardData.data.get('text/plain') ?? '' });
			return true;
		},
	};
	const frameWin = {
		DataTransfer: FakeDataTransfer,
		ClipboardEvent: FakeClipboardEvent,
		document: {
			activeElement: frameInput,
			body: frameInput,
			execCommand: (_cmd: string, _ui: boolean, text: string) => frameInserted.push(text),
		},
	};
	const hostInput = {
		tagName: 'INPUT',
		dispatchEvent(ev: FakeClipboardEvent) {
			received.push({ target: 'host-input', text: ev.clipboardData.data.get('text/plain') ?? '' });
			return true;
		},
	};
	const hostBody = { tagName: 'BODY' };
	const hostDoc = {
		activeElement: hostInput,
		body: hostBody,
		getElementById: (id: string) => (id === 'active-frame' ? { tagName: 'IFRAME', contentWindow: frameWin } : null),
		execCommand: (_cmd: string, _ui: boolean, text: string) => hostInserted.push(text),
	};
	const hostWin = {
		DataTransfer: FakeDataTransfer,
		ClipboardEvent: FakeClipboardEvent,
		document: hostDoc,
	};

	runInNewContext(script, { document: hostDoc, window: hostWin });
	expect(received).toEqual([{ target: 'host-input', text: 'FIND_QUERY' }]);
	expect(hostInserted).toEqual(['FIND_QUERY']);
	expect(frameInserted).toEqual([]);
});
