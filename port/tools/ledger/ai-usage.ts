#!/usr/bin/env bun
// Adds the project's model calls since the last run to the README cost chart, on the `ai-usage` branch of the `rscode` remote.
// The chart's <metadata> holds the totals, so the next run also covers a session that skipped this or whose push lost a race.
import { $, Glob } from 'bun';
import { constants, Database } from 'bun:sqlite';
import { closeSync, existsSync, openSync, readFileSync, readSync, statSync } from 'node:fs';
import { homedir } from 'node:os';
import { basename, join } from 'node:path';

type Tool = 'Agent' | 'Claude Code' | 'Codex' | 'Antigravity';
type Call = { tool: Tool; session: string; id: string; time: number; model: string; input: number; cacheRead: number; cacheWrite: number; cacheWrite1h: number; output: number };
type Totals = { calls: number; input: number; cacheRead: number; cacheWrite: number; output: number; cost: number };
type Usage = { until: Record<Tool, number>; sessions: number; cachePaid: number; cacheFull: number; models: Record<string, Totals> };
type Rates = Partial<Record<'prompt' | 'completion' | 'input_cache_read' | 'input_cache_write' | 'input_cache_write_1h', string>>;
type AntigravityRow = [time: number, model: number, step: unknown, input: number, cacheRead: number, cacheWrite: number, output: number, reasoning: number, id: string | 0, modelKey: number, modelQuality: number, timeQuality: number, keys: (string | number)[]];
type AntigravityConversation = { m: [number, number | null][]; c: AntigravityRow[] };
type Price = { id: string; name: string; pricing: Rates & { overrides?: (Rates & { min_prompt_tokens: number })[] } };

const project = /\/(?:developer|worktrees)\/rscode(?![\w.-])/i;

if (import.meta.main) {
	await main();
}

async function main() {
	$.cwd(join(import.meta.dir, '../../..'));
	await $`git fetch --quiet rscode +refs/heads/ai-usage:refs/remotes/rscode/ai-usage`;
	const parent = (await $`git rev-parse refs/remotes/rscode/ai-usage`.text()).trim();
	const before = readUsage(await $`git show ${parent}:cost.svg`.text());
	const calls = readCalls(before.until);
	const response = await fetch('https://openrouter.ai/api/v1/models');
	if (!response.ok) {
		throw new Error(`OpenRouter prices: HTTP ${response.status}`);
	}
	const { data } = await response.json() as { data: Price[] };
	const after = addCalls(before, calls, data);
	const added = total(after).calls - total(before).calls;
	if (added === 0) {
		console.log('ai-usage: no new model calls');
		return;
	}
	const summary = `${count(added)} calls, ${dollars(total(after).cost - total(before).cost)}`;
	const blob = (await $`git hash-object -w --stdin < ${Buffer.from(chart(after))}`.text()).trim();
	const tree = (await $`git mktree < ${Buffer.from(`100644 blob ${blob}\tcost.svg\n`)}`.text()).trim();
	const commit = (await $`git commit-tree ${tree} -p ${parent} -m ${`Add ${summary}`}`.text()).trim();
	await $`git push --quiet rscode ${commit}:refs/heads/ai-usage`;
	console.log(`ai-usage: added ${summary}; total ${dollars(total(after).cost)}`);
}

export function readUsage(svg: string): Usage {
	return JSON.parse(svg.split('<metadata>')[1].split('</metadata>')[0]);
}

export function addCalls(before: Usage, calls: Call[], prices: Price[]) {
	const after = structuredClone(before);
	const isNew = (call: Call) => call.time > before.until[call.tool];
	const earlierSessions = new Set(calls.filter(call => !isNew(call)).map(call => call.session));
	const newSessions = new Set<string>();
	const counted = new Set<string>();
	for (const call of calls) {
		// A forked or resumed session repeats the records of the one it continues.
		if (!isNew(call) || counted.has(call.id) || call.input + call.cacheRead + call.cacheWrite + call.output === 0) {
			continue;
		}
		counted.add(call.id);
		if (!earlierSessions.has(call.session)) {
			newSessions.add(call.session);
		}
		const { name, pricing } = priceOf(call.model, prices);
		const rate: Rates = { ...pricing };
		for (const override of pricing.overrides ?? []) {
			if (call.input + call.cacheRead + call.cacheWrite >= override.min_prompt_tokens) {
				Object.assign(rate, override);
			}
		}
		const prompt = Number(rate.prompt);
		const cachePaid = call.cacheRead * Number(rate.input_cache_read ?? prompt);
		const write = Number(rate.input_cache_write ?? prompt);
		const write1h = Number(rate.input_cache_write_1h ?? write);
		const cost = call.input * prompt + cachePaid + (call.cacheWrite - call.cacheWrite1h) * write + call.cacheWrite1h * write1h + call.output * Number(rate.completion);
		// A renamed field in a log or the price list gives NaN, which would spoil the stored totals for good.
		if (!(cost >= 0)) {
			throw new Error(`cannot price a ${call.tool} call of ${call.model}: ${JSON.stringify({ call, pricing })}`);
		}
		const model = after.models[name] ??= { calls: 0, input: 0, cacheRead: 0, cacheWrite: 0, output: 0, cost: 0 };
		model.calls++;
		model.input += call.input;
		model.cacheRead += call.cacheRead;
		model.cacheWrite += call.cacheWrite;
		model.output += call.output;
		model.cost += cost;
		after.cachePaid += cachePaid;
		after.cacheFull += call.cacheRead * prompt;
		after.until[call.tool] = Math.max(after.until[call.tool], call.time);
	}
	after.sessions += newSessions.size;
	return after;
}

// Logs name a model `usagefleet/claude/claude-opus-5-6` or `gemini-4-hydrogen-tiered-high`, OpenRouter `anthropic/claude-opus-5.6`.
function priceOf(model: string, prices: Price[]) {
	const name = basename(model).replace(/(\d)-(\d)(?!\d)/, '$1.$2');
	let best: Price | undefined;
	for (const price of prices) {
		const slug = basename(price.id);
		if ((name === slug || name.startsWith(slug + '-')) && slug.length > (best ? basename(best.id).length : 0)) {
			best = price;
		}
	}
	if (!best) {
		throw new Error(`OpenRouter has no price for the model "${model}"`);
	}
	return { name: best.name.split(': ').at(-1)!, pricing: best.pricing };
}

function readCalls(until: Usage['until']) {
	// Other sessions are still writing: a call of the last minute may not be on disk yet, so it waits for the next run.
	const end = Date.now() - 60_000;
	return [...agentCalls(until.Agent), ...claudeCalls(until['Claude Code']), ...codexCalls(until.Codex), ...antigravityCalls(until.Antigravity)]
		.filter(call => call.time <= end);
}

function* logs(folder: string, since: number) {
	const root = join(homedir(), folder);
	for (const file of new Glob('**/*.jsonl').scanSync({ cwd: root, absolute: true })) {
		if (statSync(file).mtimeMs > since) {
			yield { session: basename(file, '.jsonl'), lines: readLines(file) };
		}
	}
}

// Codex writes logs of several GB, more than one string can hold.
export function* readLines(file: string, chunkSize = 8 * 1024 * 1024) {
	const descriptor = openSync(file, 'r');
	try {
		const chunk = Buffer.alloc(chunkSize);
		let rest = Buffer.alloc(0);
		for (let size = readSync(descriptor, chunk); size > 0; size = readSync(descriptor, chunk)) {
			const bytes = Buffer.concat([rest, chunk.subarray(0, size)]);
			const end = bytes.lastIndexOf('\n') + 1;
			yield* bytes.toString('utf8', 0, end).split('\n').slice(0, -1);
			// A last line without its newline is a write in progress: it stays here and is never returned.
			rest = bytes.subarray(end);
		}
	} finally {
		closeSync(descriptor);
	}
}

function* agentCalls(since: number): Generator<Call> {
	for (const { session, lines } of logs('.agents/sessions', since)) {
		let header = '';
		for (const line of lines) {
			if (!header) {
				header = line;
				if (!project.test(JSON.parse(header).cwd)) {
					break;
				}
			}
			if (!line.includes('"type":"usage"')) {
				continue;
			}
			const entry = JSON.parse(line);
			if (entry.type === 'usage') {
				yield {
					tool: 'Agent', session, id: entry.id || `${session} ${entry.timestamp}`, time: entry.timestamp, model: entry.model,
					input: entry.input, cacheRead: entry.cache_read, cacheWrite: entry.cache_write, cacheWrite1h: entry.cache_write_1h ?? 0, output: entry.output,
				};
			}
		}
	}
}

function* claudeCalls(since: number): Generator<Call> {
	for (const { lines } of logs('.claude/projects', since)) {
		for (const line of lines) {
			if (!line.includes('"usage"')) {
				continue;
			}
			const { message, cwd, timestamp, sessionId } = JSON.parse(line);
			if (message?.usage && message.model !== '<synthetic>' && project.test(cwd)) {
				const usage = message.usage;
				yield {
					tool: 'Claude Code', session: sessionId, id: message.id, time: Date.parse(timestamp), model: message.model,
					input: usage.input_tokens, cacheRead: usage.cache_read_input_tokens ?? 0, cacheWrite: usage.cache_creation_input_tokens ?? 0,
					cacheWrite1h: usage.cache_creation?.ephemeral_1h_input_tokens ?? 0, output: usage.output_tokens,
				};
			}
		}
	}
}

function* codexCalls(since: number): Generator<Call> {
	for (const { session, lines } of logs('.codex/sessions', since)) {
		let header = '';
		let model = '';
		for (const line of lines) {
			if (!header) {
				header = line;
				if (!project.test(JSON.parse(header).payload.cwd)) {
					break;
				}
			}
			if (!line.includes('"turn_context"') && !line.includes('"token_count"')) {
				continue;
			}
			const { type, payload, timestamp } = JSON.parse(line);
			if (type === 'turn_context') {
				model = payload.model;
			} else if (payload.type === 'token_count' && payload.info) {
				const usage = payload.info.last_token_usage;
				yield {
					// Codex repeats an event when only its rate limits changed; the running total tells the calls apart.
					tool: 'Codex', session, id: `${session} ${JSON.stringify(payload.info.total_token_usage)}`, time: Date.parse(timestamp), model,
					input: usage.input_tokens - usage.cached_input_tokens, cacheRead: usage.cached_input_tokens, cacheWrite: 0, cacheWrite1h: 0, output: usage.output_tokens,
				};
			}
		}
	}
}

// Antigravity logs protobuf; T3 Code decodes it into this cache whenever its usage page is open.
function* antigravityCalls(since: number): Generator<Call> {
	const cache = JSON.parse(readFileSync(join(homedir(), '.t3/userdata/usage-antigravity-cache-v1.json'), 'utf8'));
	if (cache.version !== 4) {
		throw new Error(`T3 Code's Antigravity cache is version ${cache.version}; check the columns below before you accept it`);
	}
	for (const [file, conversation] of Object.entries<AntigravityConversation>(cache.databases)) {
		if (!conversation.c.some(row => row[0] > since) || !existsSync(file)) {
			continue;
		}
		// A closed WAL database has no -shm file, and SQLite cannot open one read-only without `immutable`.
		const database = new Database(`file:${file}?immutable=1`, constants.SQLITE_OPEN_READONLY | constants.SQLITE_OPEN_URI);
		const metadata = database.query<{ data: Uint8Array }, []>('select data from trajectory_metadata_blob limit 1').get();
		database.close();
		// The workspace folder is at the start; later bytes quote the conversation.
		if (!metadata || !project.test(Buffer.from(metadata.data).toString('latin1', 0, 500))) {
			continue;
		}
		yield* antigravityConversation(basename(file, '.db'), conversation, cache.strings);
	}
}

export function antigravityConversation(session: string, { m, c }: AntigravityConversation, strings: string[]) {
	const models = new Map(m);
	const calls = new Map<string, Call>();
	for (const [time, model, , input, cacheRead, cacheWrite, output, , ownId, modelKey, , , keys] of c) {
		const id = ownId || keys.join(' ');
		const name = strings[models.get(modelKey) ?? model];
		// A call can have two rows: one may lack the model, the other has the start of the conversation as its time.
		const other = calls.get(id);
		calls.set(id, { tool: 'Antigravity', session, id, time: Math.max(time, other?.time ?? 0), model: name || other?.model || '', input, cacheRead, cacheWrite, cacheWrite1h: 0, output });
	}
	return [...calls.values()].filter(call => call.model);
}

function total({ models }: Usage) {
	const sum = { calls: 0, tokens: 0, cacheRead: 0, cost: 0 };
	for (const model of Object.values(models)) {
		sum.calls += model.calls;
		sum.tokens += model.input + model.cacheRead + model.cacheWrite + model.output;
		sum.cacheRead += model.cacheRead;
		sum.cost += model.cost;
	}
	return sum;
}

export function chart(usage: Usage) {
	const rows = Object.entries(usage.models).sort((a, b) => b[1].cost - a[1].cost);
	const { calls, tokens, cacheRead, cost } = total(usage);
	const until = new Date(Math.max(...Object.values(usage.until))).toLocaleDateString('en-US', { month: 'short', day: 'numeric', year: 'numeric', timeZone: 'UTC' });
	const cacheTop = 112 + rows.length * 30;
	const height = cacheTop + 124;
	const [topModel, top] = rows[0];
	return `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 880 ${height}" role="img" aria-labelledby="title description">
<title id="title">Estimated cost by model · Nov 23 – ${until}</title>
<desc id="description">${count(calls)} model calls across ${count(usage.sessions)} sessions cost about ${dollars(cost, 0)}. ${Bun.escapeHTML(topModel)} accounts for ${Math.round(top.cost / cost * 100)}% of it. Cache reads cost ${dollars(usage.cachePaid, 0)} versus ${dollars(usage.cacheFull, 0)} at full input prices.</desc>
<metadata>${JSON.stringify(usage).replaceAll('&', '\\u0026').replaceAll('<', '\\u003c')}</metadata>
<style>
:root{--bg:#fff;--fg:#1f2328;--muted:#59636e;--panel:#f6f8fa;--track:#d1d9e0;--blue:#0969da;--green:#1a7f37}
@media(prefers-color-scheme:dark){:root{--bg:#0d1117;--fg:#e6edf3;--muted:#a0a9b3;--panel:#161b22;--track:#3d444d;--blue:#58a6ff;--green:#3fb950}}
text{font:15px -apple-system,BlinkMacSystemFont,"Segoe UI",sans-serif;font-variant-numeric:tabular-nums;fill:var(--fg);text-anchor:end}
.left{text-anchor:start}
.label{fill:var(--muted);font-size:14px}
.heading{font-size:18px;font-weight:600}
.cost{font-weight:600}
</style>
<rect width="880" height="${height}" rx="10" fill="var(--bg)"/>
<rect width="880" height="60" rx="10" fill="var(--panel)"/>
<text x="16" y="37" class="heading left">≈ ${dollars(cost, 0)}</text>
<text x="864" y="36">${count(usage.sessions)} sessions · ${count(calls)} calls · ${(tokens / 1e9).toFixed(1)} billion tokens · Nov 23 – ${until}</text>
<text x="16" y="88" class="label left">Model</text>
<text x="256" y="88" class="label">Calls</text>
<text x="344" y="88" class="label">Input</text>
<text x="450" y="88" class="label">Cache read</text>
<text x="554" y="88" class="label">Cache write</text>
<text x="640" y="88" class="label">Output</text>
<text x="864" y="88" class="label">Cost (USD)</text>
${rows.map(([name, model], i) => {
		const y = 119 + i * 30;
		return `<text class="left" x="16" y="${y}">${Bun.escapeHTML(name)}</text>
<text x="256" y="${y}">${count(model.calls)}</text><text x="344" y="${y}">${short(model.input)}</text><text x="450" y="${y}">${short(model.cacheRead)}</text><text x="554" y="${y}">${short(model.cacheWrite)}</text><text x="640" y="${y}">${short(model.output)}</text>
<rect x="660" y="${y - 10}" width="106" height="8" rx="3" fill="var(--panel)"/>
<rect x="660" y="${y - 10}" width="${(106 * model.cost / top.cost).toFixed(2)}" height="8" rx="3" fill="var(--blue)"/>
<text x="864" y="${y}" class="cost">${dollars(model.cost)}</text>`;
	}).join('\n')}
<rect y="${cacheTop}" width="880" height="124" rx="10" fill="var(--panel)"/>
<text x="16" y="${cacheTop + 31}" class="heading left">Reading ${(cacheRead / 1e9).toFixed(1)} billion cached tokens</text>
<text x="16" y="${cacheTop + 66}" class="left">Full input price</text>
<rect x="166" y="${cacheTop + 54}" width="600" height="13" rx="4" fill="var(--track)"/>
<text x="864" y="${cacheTop + 66}" class="cost">${dollars(usage.cacheFull, 0)}</text>
<text x="16" y="${cacheTop + 99}" class="left">Cache price</text>
<rect x="166" y="${cacheTop + 87}" width="${(600 * usage.cachePaid / usage.cacheFull).toFixed(2)}" height="13" rx="4" fill="var(--green)"/>
<text x="864" y="${cacheTop + 99}" class="cost" style="fill:var(--green)">${dollars(usage.cachePaid, 0)}</text>
</svg>
`;
}

function count(value: number) {
	return value.toLocaleString('en-US');
}

function dollars(value: number, digits = 2) {
	return value.toLocaleString('en-US', { style: 'currency', currency: 'USD', minimumFractionDigits: digits, maximumFractionDigits: digits });
}

function short(value: number) {
	return value.toLocaleString('en-US', { notation: 'compact', maximumFractionDigits: 2 });
}
