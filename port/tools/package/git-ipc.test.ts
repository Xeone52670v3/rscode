import { expect, test } from 'bun:test';
import { once } from 'node:events';
import { mkdtempSync, realpathSync, rmSync } from 'node:fs';
import { Agent, createServer, request } from 'node:http';
import { connect } from 'node:net';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { randomUUID } from 'node:crypto';

test('the Git IPC transport listens before publishing the handle and closes its connections', async () => {
	const temp = realpathSync(tmpdir());
	const root = mkdtempSync(join(temp, 'rscode-git-ipc-'));
	const windows = process.platform === 'win32';
	const pipe = windows ? `\\\\.\\pipe\\rscode-git-test-${randomUUID()}` : join(root, 'git.sock');
	const server = createServer((req, res) => { req.resume(); req.on('end', () => res.end('ok')); });
	const agent = new Agent({ keepAlive: windows });
	let close: (() => void) | undefined;
	let socket: ReturnType<typeof connect> | undefined;
	let idle: ReturnType<typeof connect> | undefined;
	const post = () => new Promise<string>((resolve, reject) => {
		const req = request({ socketPath: pipe, path: '/', method: 'POST', agent }, res => {
			let body = '';
			res.on('data', data => body += data);
			res.on('end', () => resolve(body));
			res.on('error', reject);
		});
		req.on('socket', value => socket = value);
		req.on('error', reject);
		req.end('fixture');
	});
	try {
		const patch = join(import.meta.dir, '../../patches/extensions-git-ipc.patch');
		const module = 'extensions/git/out/ipc/ipcTransport.js';
		const applied = Bun.spawnSync(['git', 'apply', `--include=${module}`, patch], { cwd: root });
		expect(applied.exitCode).toBe(0);
		const { listenIPC } = require(join(root, module));
		close = await listenIPC(server, pipe);
		expect(await post()).toBe('ok');
		if (windows) {
			await expect(listenIPC(createServer(), pipe)).rejects.toMatchObject({ code: 'EADDRINUSE' });
			expect(await post()).toBe('ok');
			expect(socket?.destroyed).toBe(false);
			const accepted = once(server, 'connection');
			idle = connect(pipe);
			await Promise.all([accepted, once(idle, 'connect')]);
			const closed = Promise.all([once(socket!, 'close'), once(idle, 'close')]);
			close!();
			close = undefined;
			await closed;
		}
	} finally {
		idle?.destroy();
		agent.destroy();
		close?.();
		if (dirname(realpathSync(root)) === temp) rmSync(root, { recursive: true });
	}
});
