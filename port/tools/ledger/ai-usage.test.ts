import { expect, test } from 'bun:test';
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { addCalls, antigravityConversation, chart, readLines, readUsage } from './ai-usage.ts';

const prices = [
	{ id: 'anthropic/claude-opus-5', name: 'Anthropic: Claude Opus 5', pricing: { prompt: '9', completion: '9' } },
	{ id: 'anthropic/claude-opus-5.6', name: 'Anthropic: Claude Opus 5.6', pricing: { prompt: '4', completion: '20', input_cache_read: '0.5', input_cache_write: '5', input_cache_write_1h: '8' } },
	{ id: 'openai/gpt-6.3-astra', name: 'OpenAI: GPT-6.3 Astra', pricing: { prompt: '2', completion: '10', overrides: [{ min_prompt_tokens: 100, prompt: '3' }] } },
];
const before = { until: { Agent: 1000, 'Claude Code': 1000, Codex: 5000, Antigravity: 1000 }, sessions: 10, cachePaid: 0, cacheFull: 0, models: {} };
const call = { tool: 'Agent' as const, session: 'a', id: '1', time: 2000, model: 'usagefleet/claude/claude-opus-5-6', input: 1, cacheRead: 2, cacheWrite: 3, cacheWrite1h: 1, output: 1 };

test('a call is priced once, with its cache reads and both kinds of cache write', () => {
	const after = addCalls(before, [call, { ...call, session: 'fork of a' }], prices);
	expect(after.models).toEqual({ 'Claude Opus 5.6': { calls: 1, input: 1, cacheRead: 2, cacheWrite: 3, output: 1, cost: 4 + 1 + 10 + 8 + 20 } });
	expect([after.sessions, after.cachePaid, after.cacheFull]).toEqual([11, 1, 8]);
});

test('a second run over the same logs adds nothing, and each tool has its own cutoff', () => {
	const once = addCalls(before, [call], prices);
	expect(addCalls(once, [call], prices)).toEqual(once);
	expect(addCalls(once, [{ ...call, tool: 'Codex', id: '2', time: 4000 }], prices)).toEqual(once);
});

test('a session that continues after a run is not a new session', () => {
	const once = addCalls(before, [call], prices);
	expect(addCalls(once, [call, { ...call, id: '2', time: 3000 }], prices).sessions).toBe(11);
});

test('a long prompt takes the higher price, and a model without a price or a call without a count fails', () => {
	const long = { ...call, model: 'gpt-6.3-astra', input: 100, cacheRead: 0, cacheWrite: 0, cacheWrite1h: 0 };
	expect(addCalls(before, [long], prices).models['GPT-6.3 Astra'].cost).toBe(310);
	expect(() => addCalls(before, [{ ...call, model: 'unknown-1' }], prices)).toThrow('unknown-1');
	expect(() => addCalls(before, [{ ...call, output: undefined as unknown as number }], prices)).toThrow('cannot price');
});

test('the rows of one Antigravity call become one call, with its own time and the model any of them names', () => {
	const strings = ['', 'gemini-4-hydrogen'];
	const conversation: Parameters<typeof antigravityConversation>[1] = {
		m: [[1530, null]],
		c: [
			[3000, 0, 0, 1, 2, 0, 3, 0, 0, 1530, 0, 2, [7, 'x']],
			[2000, 1, 0, 1, 2, 0, 3, 0, 0, 1530, 4, 1, [7, 'x']],
			[4000, 1, 0, 5, 0, 0, 1, 0, 0, 1530, 4, 2, [7, 'y']],
		],
	};
	const calls = antigravityConversation('a', conversation, strings);
	expect(calls.map(({ time, model, input }) => [time, model, input])).toEqual([[3000, 'gemini-4-hydrogen', 1], [4000, 'gemini-4-hydrogen', 5]]);
	expect(new Set(calls.map(({ id }) => id)).size).toBe(2);
});

test('a log read in chunks gives whole lines, without the one still being written', () => {
	const folder = mkdtempSync(join(tmpdir(), 'ai-usage-'));
	try {
		const file = join(folder, 'log.jsonl');
		writeFileSync(file, 'zażółć\n\na line longer than a chunk\nunfinished');
		for (const chunkSize of [1, 7, 1024]) {
			expect([...readLines(file, chunkSize)]).toEqual(['zażółć', '', 'a line longer than a chunk']);
		}
	} finally {
		rmSync(folder, { recursive: true });
	}
});

test('the chart carries the totals the next run starts from', () => {
	const after = addCalls(before, [call], [{ ...prices[1], name: 'A & </metadata>' }]);
	const svg = chart(after);
	expect(readUsage(svg)).toEqual(after);
	expect(svg).not.toContain('A & ');
});
