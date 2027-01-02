import { afterEach, expect, test } from 'bun:test';
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { delimiter, join } from 'node:path';

const dirs: string[] = [];
afterEach(() => {
	for (const dir of dirs.splice(0)) rmSync(dir, { recursive: true, force: true });
});

function script(path: string, body: string) {
	writeFileSync(path, `#!/bin/sh\n${body}\n`);
	chmodSync(path, 0o755);
}

// Starts AppRun as the AppImage does: the executable name filled in, APPDIR set by the runtime. `app` is the body of
// the fake binary, `ldd` the output of the fake ldd, `ldconfig` that of the fake `ldconfig -p` (`null`: it fails). `gles`
// adds the image's gles/none and gles/fallback folders, `arch` is the image's `uname -m`, `libraryPath` the
// LD_LIBRARY_PATH it starts with and `cwd` its folder. A fake zenity records the dialog it would show.
function run({ app, bundled = false, gles = false, arch = 'x86_64', libraryPath = '', cwd = undefined as string | undefined, ldd = '', lddError = '', ldconfig = '' as string | null, display = true, args = [] as string[] }) {
	const dir = mkdtempSync(join(tmpdir(), 'apprun-'));
	dirs.push(dir);
	if (bundled) mkdirSync(join(dir, 'webkit'));
	if (gles) for (const name of ['none', 'fallback']) mkdirSync(join(dir, 'gles', name), { recursive: true });
	const appRun = join(dir, 'AppRun');
	writeFileSync(appRun, readFileSync(join(import.meta.dir, 'AppRun'), 'utf8').replaceAll('@@NAME@@', 'rscode').replaceAll('@@ARCH@@', arch));
	script(join(dir, 'rscode'), app);
	writeFileSync(join(dir, 'ldd.stdout'), ldd);
	writeFileSync(join(dir, 'ldd.stderr'), lddError);
	script(join(dir, 'ldd'), 'cat "$APPDIR/ldd.stdout"; cat "$APPDIR/ldd.stderr" >&2');
	writeFileSync(join(dir, 'ldconfig.stdout'), ldconfig ?? '');
	script(join(dir, 'ldconfig'), ldconfig === null ? 'exit 1' : 'cat "$APPDIR/ldconfig.stdout"');
	script(join(dir, 'zenity'), `printf '%s\\n' "$@" > '${join(dir, 'dialog')}'`);
	const env = { ...process.env, APPDIR: dir, PATH: `${dir}${delimiter}${process.env.PATH}`, DISPLAY: display ? ':0' : '', WAYLAND_DISPLAY: '', LD_LIBRARY_PATH: libraryPath };
	const result = Bun.spawnSync(['sh', appRun, ...args], { env, cwd });
	const dialogFile = join(dir, 'dialog');
	return { code: result.exitCode, stdout: result.stdout.toString(), stderr: result.stderr.toString(), dialog: existsSync(dialogFile) ? readFileSync(dialogFile, 'utf8') : undefined };
}

const loaderFailure = `echo 'rscode: error while loading shared libraries: libwebkit2gtk-4.1.so.0: cannot open shared object file' >&2; exit 127`;
const missingWebKit = '\tlibgtk-3.so.0 => /usr/lib/libgtk-3.so.0 (0x1)\n\tlibwebkit2gtk-4.1.so.0 => not found\n';

test('a missing library is named in a dialog and on stderr, and the loader exit code is kept', () => {
	const { code, stderr, dialog } = run({ app: loaderFailure, ldd: missingWebKit });
	expect(code).toBe(127);
	expect(dialog).toContain('libwebkit2gtk-4.1.so.0');
	expect(dialog).not.toContain('libgtk-3.so.0');
	expect(stderr).toContain('these libraries are missing:\n  libwebkit2gtk-4.1.so.0\n');
});

test('without a display the message goes to stderr only', () => {
	const { code, stderr, dialog } = run({ app: loaderFailure, ldd: missingWebKit, display: false });
	expect(code).toBe(127);
	expect(dialog).toBeUndefined();
	expect(stderr).toContain('libwebkit2gtk-4.1.so.0\n');
});

test('the app gets the arguments and its exit code is passed on, with no dialog', () => {
	const { code, stdout, dialog } = run({ app: `printf '%s|' "$@"; exit 3`, args: ['--new-window', 'a b'] });
	expect(stdout).toBe('--new-window|a b|');
	expect(code).toBe(3);
	expect(dialog).toBeUndefined();
});

test('exit code 127 with every library found shows no dialog', () => {
	const { code, dialog } = run({ app: 'exit 127', ldd: '\tlibwebkit2gtk-4.1.so.0 => /usr/lib/libwebkit2gtk-4.1.so.0 (0x1)\n' });
	expect(code).toBe(127);
	expect(dialog).toBeUndefined();
});

const incompatibleGlibc = "/tmp/app/rscode: /lib/libc.so.6: version `GLIBC_2.39' not found (required by /tmp/app/rscode)\n";

test.each(['stdout', 'stderr'])('a loader version mismatch on %s explains why the app cannot start', stream => {
	const { code, stderr, dialog } = run({
		app: 'exit 1',
		...(stream === 'stdout' ? { ldd: incompatibleGlibc } : { lddError: incompatibleGlibc }),
	});
	expect(code).toBe(1);
	expect(stderr).toContain('incompatible library versions');
	expect(dialog).toContain('GLIBC_2.39');
	expect(dialog).toContain('a compatible RSCode build');
	expect(dialog).not.toContain('sudo apt install');
});

test('an ordinary error exit does not display a loader dialog', () => {
	const { code, stderr, dialog } = run({ app: 'echo ordinary-error >&2; exit 1' });
	expect(code).toBe(1);
	expect(stderr).toBe('ordinary-error\n');
	expect(dialog).toBeUndefined();
});

test.skipIf(process.platform !== 'linux')('WebKit finds helpers under the mount without exporting a library path', () => {
	const { code, stdout } = run({
		bundled: true,
		app: 'test "$(readlink /proc/self/fd/9)" = "$APPDIR/webkit" && test "$WEBKIT_INJECTED_BUNDLE_PATH" = "$APPDIR/webkit/injected-bundle" && echo "$LD_LIBRARY_PATH"',
	});
	expect(code).toBe(0);
	expect(stdout.trim()).toBe('');
});

// A folder holding a libGLESv2.so.2 with an ELF header: 64-bit for x86-64 (e_machine 0x3e) unless told otherwise.
function hostLibrary({ elfClass = 2, machine = 0x3e, folder = '' } = {}) {
	const top = mkdtempSync(join(tmpdir(), 'apprun-host-'));
	dirs.push(top);
	const dir = join(top, folder);
	mkdirSync(dir, { recursive: true });
	const header = new Uint8Array(64);
	header.set([0x7f, 0x45, 0x4c, 0x46, elfClass, 1, 1]);
	header.set([3, 0, machine & 0xff, machine >> 8], 16);
	writeFileSync(join(dir, 'libGLESv2.so.2'), header);
	return dir;
}
// ldconfig -p starts with a header and indents each entry with a tab.
const cache = (...entries: string[]) => `${entries.length} libs found in cache \`/etc/ld.so.cache'\n${entries.map(entry => `\t${entry}\n`).join('')}`;
const noCache = cache();
const glesDescriptor = 'readlink /proc/self/fd/8; echo "path=$LD_LIBRARY_PATH"';
const notLinux = process.platform !== 'linux';
test.skipIf(notLinux)("a host's own libGLESv2 is kept: descriptor 8 names the empty folder (rscode#1211)", () => {
	const ldconfig = cache(`libGLESv2.so.2 (libc6,x86-64) => ${hostLibrary()}/libGLESv2.so.2`);
	const { code, stdout } = run({ bundled: true, gles: true, ldconfig, app: glesDescriptor });
	expect(code).toBe(0);
	expect(stdout).toContain('/gles/none\n');
	expect(stdout).toContain('path=\n');
});
test.skipIf(notLinux)('a cached host copy whose path has a space is kept', () => {
	const ldconfig = cache(`libGLESv2.so.2 (libc6,x86-64) => ${hostLibrary({ folder: 'graphics driver' })}/libGLESv2.so.2`);
	const { code, stdout } = run({ bundled: true, gles: true, ldconfig, app: glesDescriptor });
	expect(code).toBe(0);
	expect(stdout).toContain('/gles/none\n');
});
test.skipIf(notLinux)('a host without libGLESv2 gets the bundled copy through descriptor 8, not a library path', () => {
	const { code, stdout } = run({ bundled: true, gles: true, ldconfig: noCache, app: glesDescriptor });
	expect(code).toBe(0);
	expect(stdout).toContain('/gles/fallback\n');
	expect(stdout).toContain('path=\n');
});
// The cache entry counts only for the image's architecture, and only when its file is there (rscode#1417).
test.skipIf(notLinux).each([
	['x86_64', '(libc6)', true, '/gles/fallback'],
	['x86_64', '(libc6,x86-64, OS ABI: Linux 3.2.0)', true, '/gles/none'],
	['x86_64', '(libc6,x86-64)', false, '/gles/fallback'],
	['aarch64', '(libc6,AArch64)', true, '/gles/none'],
	['aarch64', '(libc6,x86-64)', true, '/gles/fallback'],
])('on %s, a cache entry %s whose file exists: %p, selects %s', (arch, tag, exists, folder) => {
	const path = exists ? `${hostLibrary()}/libGLESv2.so.2` : '/nonexistent/libGLESv2.so.2';
	const { code, stdout } = run({ bundled: true, gles: true, arch, ldconfig: cache(`libGLESv2.so.2 ${tag} => ${path}`), app: glesDescriptor });
	expect(code).toBe(0);
	expect(stdout).toContain(`${folder}\n`);
});
test.skipIf(notLinux)("a host libGLESv2 on LD_LIBRARY_PATH but not in the cache is kept: the RPATH's fallback would hide it", () => {
	const libraryPath = `/nonexistent:${hostLibrary()}`;
	const { code, stdout } = run({ bundled: true, gles: true, libraryPath, ldconfig: noCache, app: glesDescriptor });
	expect(code).toBe(0);
	expect(stdout).toContain('/gles/none\n');
	expect(stdout).toContain(`path=${libraryPath}\n`);
});
// As the loader reads LD_LIBRARY_PATH: `;` separates as `:` does, and an empty entry, a trailing `:` included, is the current folder.
test.skipIf(notLinux).each([
	['/nonexistent;@', undefined],
	[':/nonexistent', '@'],
	['/nonexistent:', '@'],
	['/nonexistent::/nonexistent2', '@'],
])('LD_LIBRARY_PATH %j (@ the host folder) with the folder %j counts the host copy', (template, cwdTemplate) => {
	const host = hostLibrary();
	const libraryPath = template.replace('@', host);
	const { stdout } = run({ bundled: true, gles: true, libraryPath, cwd: cwdTemplate && host, ldconfig: noCache, app: glesDescriptor });
	expect(stdout).toContain('/gles/none\n');
	expect(stdout).toContain(`path=${libraryPath}\n`);
});
test.skipIf(notLinux).each([
	['a 32-bit copy', { elfClass: 1, machine: 0x03 }],
	['an AArch64 copy', { machine: 0xb7 }],
])('%s on LD_LIBRARY_PATH cannot load in an x86-64 image, so it gets the fallback', (_, elf) => {
	const { stdout } = run({ bundled: true, gles: true, libraryPath: hostLibrary(elf), ldconfig: noCache, app: glesDescriptor });
	expect(stdout).toContain('/gles/fallback\n');
});
test.skipIf(notLinux)('an AArch64 image takes an AArch64 copy on LD_LIBRARY_PATH', () => {
	expect(run({ bundled: true, gles: true, arch: 'aarch64', libraryPath: hostLibrary({ machine: 0xb7 }), ldconfig: noCache, app: glesDescriptor }).stdout).toContain('/gles/none\n');
});
test.skipIf(notLinux)('without a linker cache, a host copy on LD_LIBRARY_PATH still counts and none gets the fallback', () => {
	expect(run({ bundled: true, gles: true, libraryPath: hostLibrary(), ldconfig: null, app: glesDescriptor }).stdout).toContain('/gles/none\n');
	// An architecture without default folders here, so the build host's own libraries play no part.
	expect(run({ bundled: true, gles: true, arch: 'riscv64', ldconfig: null, app: glesDescriptor }).stdout).toContain('/gles/fallback\n');
});
