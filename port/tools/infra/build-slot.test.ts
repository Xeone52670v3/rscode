import { expect, test } from 'bun:test';
import { chmodSync, mkdirSync, mkdtempSync, readdirSync, rmSync, utimesSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

// Runs a command through port/tools/infra/build-slot for the build `mine`, with a stand-in df: `free` GB, and 20 more for each build that is gone.
function buildsAfterRun(free: number, command = ['true'], restarted = false) {
	const root = mkdtempSync(join(tmpdir(), 'build-slot-test-'));
	const builds = join(root, 'builds');
	['port-src', 'oldest', 'older', 'mine'].forEach((name, index) => {
		mkdirSync(join(builds, name), { recursive: true });
		utimesSync(join(builds, name), index + 1, index + 1);
	});
	mkdirSync(join(root, 'bin'));
	writeFileSync(join(root, 'bin/df'), `#!/bin/bash\ngone=$((4 - $(ls "${builds}" | wc -l)))\necho header\necho "disk 0 0 $(((${free} + 20 * gone) * 1024 * 1024))"\n`);
	chmodSync(join(root, 'bin/df'), 0o755);
	// While a build is being deleted, a run of its mirror starts and makes its folder again.
	if (restarted) {
		writeFileSync(join(root, 'bin/rm'), `#!/bin/bash\nlast=\${!#}\n[[ $last != "${builds}"/* ]] || mkdir "\${last%.gone}"\nexec /bin/rm "$@"\n`);
		chmodSync(join(root, 'bin/rm'), 0o755);
	}
	const run = Bun.spawnSync([join(import.meta.dir, 'build-slot'), ...command], {
		env: { ...process.env, PATH: `${join(root, 'bin')}:${process.env.PATH}`, PORT_BUILD_SLOTS: '99', PORT_BUILD_SLOT_HELD: '', CARGO_BUILD_BUILD_DIR: join(builds, 'mine') }
	});
	const left = readdirSync(builds).sort();
	rmSync(root, { recursive: true });
	return { exitCode: run.exitCode, left };
}

test('with room on the disk every build stays', () => {
	expect(buildsAfterRun(60)).toEqual({ exitCode: 0, left: ['mine', 'older', 'oldest', 'port-src'] });
});

test('a full disk loses the builds idle the longest, until there is room', () => {
	expect(buildsAfterRun(45).left).toEqual(['mine', 'older', 'port-src']);
});

test('the seed and the build of the run stay on a disk that is still full', () => {
	expect(buildsAfterRun(0).left).toEqual(['mine', 'port-src']);
});

test('a run that starts while its old build is being deleted keeps its new one', () => {
	expect(buildsAfterRun(0, ['true'], true).left).toEqual(['mine', 'older', 'oldest', 'port-src']);
});

test('the exit code is the command\'s', () => {
	expect(buildsAfterRun(60, ['false']).exitCode).toBe(1);
});
