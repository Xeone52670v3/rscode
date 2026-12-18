import { expect, test } from 'bun:test';
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fetchedBuiltinNames, shipsFetchedFile } from './shipped-files.ts';

test("a package ships upstream's built-in extensions and the port's", () => {
	const tmp = mkdtempSync(join(tmpdir(), 'builtins-'));
	const [upstream, port] = [join(tmp, 'upstream.json'), join(tmp, 'port.json')];
	writeFileSync(upstream, JSON.stringify({ builtInExtensions: [{ name: 'ms-vscode.js-debug' }] }));
	writeFileSync(port, JSON.stringify({ portBuiltInExtensions: [{ name: 'tombi-toml.tombi' }] }));
	expect(fetchedBuiltinNames(upstream, port)).toEqual(['ms-vscode.js-debug', 'tombi-toml.tombi']);
	expect(fetchedBuiltinNames(port, port)).toEqual(['tombi-toml.tombi']);
	rmSync(tmp, { recursive: true, force: true });
});

test("a package ships js-debug's Windows module of its own target only", () => {
	const module = (arch: string) => `js-debug/src/win32-app-container-tokens.win32-${arch}-msvc-4ZJZ3U55.node`;
	expect([shipsFetchedFile(module('x64'), 'win32-x64'), shipsFetchedFile(module('arm64'), 'win32-x64')]).toEqual([true, false]);
	expect([shipsFetchedFile(module('x64'), 'linux-x64'), shipsFetchedFile(module('arm64'), 'darwin-arm64')]).toEqual([false, false]);
	expect([shipsFetchedFile('js-debug/src/extension.js', 'linux-x64'), shipsFetchedFile('js-debug/src/extension.js.map', 'linux-x64')]).toEqual([true, false]);
});
