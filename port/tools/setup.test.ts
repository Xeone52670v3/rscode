import { afterEach, expect, test } from 'bun:test';
import { chmodSync, cpSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';

const version = '1.151.0';
const roots: string[] = [];
afterEach(() => roots.splice(0).forEach(root => rmSync(root, { recursive: true })));

// A checkout with port/tools/setup and stand-ins for every tool it runs. Each stand-in that changes something logs its call.
// PATH holds only its bin/, so a tool of the machine that runs the test cannot stand in for a missing one.
function checkout(os: 'Darwin' | 'Linux') {
	const root = mkdtempSync(join(tmpdir(), 'setup-test-'));
	roots.push(root);
	const script = (path: string, body: string) => {
		mkdirSync(dirname(join(root, path)), { recursive: true });
		writeFileSync(join(root, path), `#!/bin/bash\n${body}\n`);
		chmodSync(join(root, path), 0o755);
	};
	const log = `echo "$(basename "$0") $*" >> "${root}/calls"`;
	mkdirSync(join(root, 'native'));
	mkdirSync(join(root, 'port/tools'), { recursive: true });
	cpSync(join(import.meta.dir, 'setup'), join(root, 'port/tools/setup'));
	script('port/tools/build/fetch-builtin-extensions', log);
	script('port/tools/build/fetch-ghostty-zig-packages', log);
	const versions = { rustc: 'rustc 1.100.0', node: 'v24.1.0', cmake: 'cmake version 4.1.0', jq: 'jq-1.7.1', zig: '0.17.1', xcodebuild: 'Xcode 26.1' };
	for (const [tool, output] of Object.entries(versions)) {
		script(`bin/${tool}`, `echo "${output}"`);
	}
	for (const tool of ['cargo-gc', 'xcrun', 'pkg-config', 'clang', 'g++', 'make', 'python3', 'unzip', 'curl', 'patch']) {
		script(`bin/${tool}`, 'true');
	}
	for (const tool of ['basename', 'cat', 'dirname', 'grep', 'head', 'mkdir', 'rm', 'sed', 'sort']) {
		symlinkSync(Bun.which(tool)!, join(root, 'bin', tool));
	}
	script('bin/uname', `echo ${os}`);
	script('bin/bun', `if [[ $1 == --version ]]; then echo 1.4.5; else ${log}; fi`);
	const release = `mkdir -p upstream/.git && printf '{\\n  "version": "${version}",\\n}\\n' > upstream/package.json`;
	script('bin/git', `${log}\ncase "$*" in clone*) ${release} ;; *checkout*) ${release}; rm -rf upstream/out ;; esac`);
	script('bin/npx', `${log}\nif [[ "$*" == *compile ]]; then mkdir -p out; fi`);
	return {
		root,
		script,
		run(...args: string[]) {
			rmSync(join(root, 'calls'), { force: true });
			const run = Bun.spawnSync(['/bin/bash', join(root, 'port/tools/setup'), ...args], { env: { PATH: `${root}/bin`, HOME: root } });
			const calls = existsSync(join(root, 'calls')) ? readFileSync(join(root, 'calls'), 'utf8').split('\n').slice(0, -1).map(call => call.trimEnd()) : [];
			return { exitCode: run.exitCode, stdout: run.stdout.toString(), stderr: run.stderr.toString(), calls };
		},
	};
}

const clone = `git clone --branch ${version} --depth 1 https://github.com/microsoft/vscode upstream`;
const compile = ['npx -y pnpm@12.26.0 install', 'npx -y pnpm@12.26.0 run compile'];
const portInputs = ['fetch-builtin-extensions', 'fetch-ghostty-zig-packages', 'bun port/tools/build/build-exthost'];

test('a fresh clone gets the source, its compile and the extension host, and a second run repeats neither clone nor compile', () => {
	const { run } = checkout('Darwin');
	const first = run();
	expect(first).toMatchObject({ exitCode: 0, stderr: '', calls: [clone, ...compile, ...portInputs] });
	expect(first.stdout).toStartWith('Ready.');
	expect(run()).toMatchObject({ exitCode: 0, calls: portInputs });
});

test('every missing, old or failing tool is named at once, before anything is fetched', () => {
	const { root, run, script } = checkout('Darwin');
	script('bin/rustc', 'echo "rustc 1.100.0"; echo "error: Permission denied" >&2; exit 1');
	script('bin/bun', 'echo 1.3.9');
	script('bin/zig', 'echo 0.18.0');
	rmSync(join(root, 'bin/cmake'));
	script('bin/xcrun', 'exit 72');
	const result = run();
	expect(result).toMatchObject({ exitCode: 1, stdout: '', calls: [] });
	expect(result.stderr.trimEnd().split('\n')).toEqual([
		'error: Permission denied',
		'Install these, then run port/tools/setup again:',
		'  Metal toolchain: xcodebuild -downloadComponent metalToolchain',
		'  Rust 1.100 or newer: https://rustup.rs',
		'  Bun 1.4.5 or newer, found 1.3.9: https://bun.sh',
		'  CMake 3.5 or newer: brew install cmake',
		'  Zig 0.17.1, on PATH or named by ZIG: https://ziglang.org/download/#release-0.17.1',
	]);
});

test('a step that fails stops the run and is repeated by the next one', () => {
	const { run, script } = checkout('Darwin');
	script('bin/npx', 'exit 1');
	expect(run()).toMatchObject({ exitCode: 1, stdout: '', calls: [clone] });
	script('bin/npx', 'mkdir -p out');
	expect(run()).toMatchObject({ exitCode: 0, calls: portInputs });
});

test.each(['clang', 'pkg-config', 'curl', 'patch'])('Linux names its development packages when %s is missing', missing => {
	const { root, run } = checkout('Linux');
	expect(run().exitCode).toBe(0);
	rmSync(join(root, 'bin', missing));
	const result = run();
	expect(result.exitCode).toBe(1);
	expect(result.stderr).toContain('sudo apt-get install -y build-essential clang pkg-config');
	expect(result.stderr).not.toContain('Xcode');
});

test('a source left at an older release moves to the port\'s release and compiles again', () => {
	const { root, run } = checkout('Darwin');
	run();
	writeFileSync(join(root, 'upstream/package.json'), '{\n  "version": "1.150.0",\n}\n');
	expect(run()).toMatchObject({
		exitCode: 0,
		calls: [`git -C upstream fetch --depth 1 origin tag ${version} --no-tags`, `git -C upstream checkout --quiet ${version}`, ...compile, ...portInputs],
	});
});

test('an old source without its own .git is left alone', () => {
	const { root, run } = checkout('Darwin');
	mkdirSync(join(root, 'upstream'));
	writeFileSync(join(root, 'upstream/package.json'), '{\n  "version": "1.150.0",\n}\n');
	const result = run('--source');
	expect(result).toMatchObject({ exitCode: 1, calls: [] });
	expect(result.stderr).toContain('remove it');
});

test('--source needs only git, and an unknown argument fetches nothing', () => {
	const { run, script } = checkout('Darwin');
	expect(run('--sources')).toMatchObject({ exitCode: 2, calls: [] });
	script('bin/node', 'exit 127');
	expect(run('--source')).toMatchObject({ exitCode: 0, calls: [clone] });
});

test('the release is the one the app reports', () => {
	const main = readFileSync(join(import.meta.dir, '../../native/crates/app/src/main.rs'), 'utf8');
	expect(main).toContain(`_ => "${version}".to_owned()`);
	expect(readFileSync(join(import.meta.dir, 'setup'), 'utf8')).toContain(`\nversion=${version}\n`);
});
