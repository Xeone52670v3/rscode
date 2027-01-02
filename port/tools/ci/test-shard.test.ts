import { afterAll, expect, test } from 'bun:test';
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

const folder = mkdtempSync(join(tmpdir(), 'test-shard-'));
afterAll(() => rmSync(folder, { recursive: true }));

/** Runs one shard of a stand-in test binary: `list` answers `--list`, `run` everything else. */
function shard(name: string, list: string, run = 'printf "%s\\n" "$@"') {
	const binary = join(folder, 'binary');
	writeFileSync(binary, `#!/bin/bash\nif [[ $1 == --list ]]; then\n${list}\nelse\n${run}\nfi\n`, { mode: 0o755 });
	const result = Bun.spawnSync(['bash', join(import.meta.dir, 'test-shard'), binary, '--nocapture'], { env: { ...process.env, TEST_SHARD: name } });
	return { exitCode: result.exitCode, args: result.stdout.toString().split('\n').filter(Boolean) };
}

const FIVE = 'printf "%s: test\\n" a::one a::two b::one b::two c::one';

test('the shards together run each test once, by its exact name', () => {
	expect(shard('1/2', FIVE)).toEqual({ exitCode: 0, args: ['--nocapture', '--exact', 'a::one', 'b::one', 'c::one'] });
	expect(shard('2/2', FIVE)).toEqual({ exitCode: 0, args: ['--nocapture', '--exact', 'a::two', 'b::two'] });
	expect(shard('3/3', FIVE).args).toEqual(['--nocapture', '--exact', 'b::one']);
});

test('a binary without tests for the shard is not started, since no filter would run all of them', () => {
	expect(shard('1/2', 'true')).toEqual({ exitCode: 0, args: [] });
	expect(shard('2/2', 'echo "only: test"')).toEqual({ exitCode: 0, args: [] });
});

test('a shard that does not exist fails instead of running no test or another shard', () => {
	for (const name of ['1/0', '0/2', '3/2', '2', '']) {
		expect([name, shard(name, FIVE)]).toEqual([name, { exitCode: 1, args: [] }]);
	}
});

test('a failing test and a binary that cannot list its tests fail the shard', () => {
	expect(shard('1/2', FIVE, 'exit 101').exitCode).toBe(101);
	expect(shard('1/2', 'exit 3').exitCode).not.toBe(0);
});
