// Serves the built dashboard with sample data, for README captures and UI work
// without a running douane or any real account: `pnpm build && pnpm mock`.
// Client keys, settings and reset results stay in memory. Nothing here reaches a provider.
import { createServer } from 'node:http';
import { readFile } from 'node:fs/promises';
import { extname, join, normalize } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = fileURLToPath(new URL('../build/', import.meta.url));
const port = Number(process.env.PORT ?? 5199);
const now = Date.now();
const at = (hours) => new Date(now + hours * 3600_000).toISOString();
const ago = (minutes) => new Date(now - minutes * 60_000).toISOString();

const account = (id, provider, name, extra = {}) => ({
	id, provider, name, email: null, plan: null, subscription: null, enabled: true, status: 'ready',
	last_error: null, reserve_percent: null, reserve_windows: [], reserve_measured: true, reserve_reached: false,
	created_at: ago(60 * 24 * 20), updated_at: ago(30), ...extra
});
const tier = (id, label, multiplier = null, default_weight = null) => ({ id, label, multiplier, ...(default_weight ? { default_weight } : {}), source: 'provider_usage' });
const accounts = [
	account('acc-publishing', 'openai_compatible', 'Publishing', { base_url: 'https://api.anthropic.com/v1', enabled: false, status: 'disabled', quota_supported: false }),
	account('acc-claude-home', 'claude', 'Home', { email: 'alex@example.com', subscription: tier('ultra', 'Claude Ultra', 20), reserve_percent: 5 }),
	account('acc-claude-work', 'claude', 'Work', { email: 'alex.work@example.com', subscription: tier('ultra', 'Claude Ultra', 20) }),
	account('acc-claude-studio', 'claude', 'Studio', { email: 'studio@example.com', subscription: tier('ultra', 'Claude Ultra', 20) }),
	account('acc-claude-key', 'claude', 'Reserve key', { api_key: true, subscription: { ...tier('api', 'Claude API'), multiplier: null } }),
	account('acc-claude-side', 'claude', 'Side', { email: 'side@example.com', subscription: tier('pro', 'Claude Pro') }),
	// Off the Quotas page because the provider revoked the session.
	account('acc-claude-old', 'claude', 'Old', { email: 'old@example.com', subscription: tier('pro', 'Claude Pro'), enabled: false, status: 'disabled', last_error: "the provider revoked this account's session; reconnect the account" }),
	account('acc-claude-spare', 'claude', 'Spare', { email: 'spare@example.com', subscription: tier('ultra', 'Claude Ultra', 20) }),
	account('acc-codex', 'codex', 'ChatGPT', { email: 'alex@example.com', subscription: tier('pro', 'Codex Pro', null, 20) }),
	account('acc-codex-plus', 'codex', 'Plus', { email: 'plus@example.com', subscription: tier('plus', 'Codex Plus', null, 1) }),
	account('acc-grok', 'xai', 'SuperGrok', { subscription: tier('supergrok', 'SuperGrok') }),
	account('acc-copilot', 'copilot', 'GitHub', { subscription: tier('pro', 'Copilot Pro') }),
	account('acc-go', 'opencode_go', 'OpenCode Go', { subscription: tier('go', 'OpenCode Go') }),
	account('acc-deepseek', 'openai_compatible', 'DeepSeek', { route: 'deepseek', base_url: 'https://api.deepseek.com/v1', dialect: 'chat', models: [] }),
	account('acc-openrouter', 'openai_compatible', 'OpenRouter', { route: 'openrouter', base_url: 'https://openrouter.ai/api/v1', dialect: 'chat', models: [], quota_supported: true }),
	account('acc-nexus', 'openai_compatible', 'Nexus', { route: 'nexus', base_url: 'https://api.fireworks.ai/inference/v1', dialect: 'chat', models: [], quota_supported: true }),
	// One Mistral route: an API key on the API budget, a Vibe key on the Vibe Code allowance.
	account('acc-mistral-api', 'openai_compatible', 'Mistral API', { route: 'mistral', base_url: 'https://api.mistral.ai/v1', dialect: 'chat', models: [], quota_supported: true }),
	account('acc-mistral-vibe', 'openai_compatible', 'Mistral Vibe', { route: 'mistral', base_url: 'https://api.mistral.ai/v1', dialect: 'chat', models: [], metadata: { call_type: 'main_call' }, quota_supported: true })
];
const window = (id, label, remaining_percent, hours) => ({ id, label, remaining_percent, reset_at: hours == null ? null : at(hours) });
const quota = (account_id, windows, extra = {}) => ({
	account_id, windows, credits: [], subscription: accounts.find((a) => a.id === account_id)?.subscription ?? null,
	updated_at: ago(3), error: null, verification_required: false, verification_available: false, ...extra
});
const quotas = [
	quota('acc-claude-home', [window('five-hour', '5 hours', 64, 2.7), window('weekly', 'Weekly', 71, 61), window('seven-day-fable', 'Fable weekly', 12, 61)], {
		// Claude reports extra usage even when it is off; the dashboard hides it.
		credits: [{ id: 'extra-usage', label: 'Extra usage', used: null, limit: null, remaining: null, unit: 'USD', reset_at: null, unlimited: null, enabled: false }]
	}),
	quota('acc-claude-work', [window('five-hour', '5 hours', 34, 1.4), window('weekly', 'Weekly', 22, 110), window('seven-day-opus', 'Opus weekly', 74, 110)]),
	quota('acc-claude-studio', [window('five-hour', '5 hours', 88, 4.2), window('weekly', 'Weekly', 48, 20)]),
	quota('acc-claude-key', [window('monthly', 'API credit', 73, 24 * 21)], {
		credits: [{ id: 'api-credit', label: 'API credit', used: 54.2, limit: 200, remaining: 145.8, unit: 'USD', reset_at: at(24 * 21), unlimited: null, enabled: null }]
	}),
	quota('acc-claude-side', [window('five-hour', '5 hours', 60, 3.1), window('weekly', 'Weekly', 35, 90)]),
	quota('acc-claude-spare', [window('five-hour', '5 hours', 100, 5), window('weekly', 'Weekly', 100, 150)]),
	quota('acc-codex', [window('five-hour', '5 hours', 92, 3.9), window('weekly', 'Weekly', 77, 85)], {
		credits: [{ id: 'credits', label: 'Codex credits', used: null, limit: null, remaining: 1250, unit: 'credits', reset_at: null, unlimited: false, enabled: true }]
	}),
	quota('acc-codex-plus', [window('five-hour', '5 hours', 100, 4.5), window('weekly', 'Weekly', 10, 40)]),
	quota('acc-grok', [window('weekly', 'Weekly', 58, 132)]),
	quota('acc-copilot', [window('premium', 'Premium requests', 81, 24 * 15)]),
	quota('acc-go', [window('five-hour', '5 hours', 100, 5), window('weekly', 'Weekly', 88, 70), window('monthly', 'Monthly', 61, 24 * 15)]),
	quota('acc-mistral-api', [window('mistral-api-monthly', 'API monthly budget', 90, 24 * 16)], {
		credits: [{ id: 'mistral-api-monthly', label: 'API monthly budget', used: 5, limit: 50, remaining: 45, unit: 'EUR', reset_at: at(24 * 16), unlimited: null, enabled: null }]
	}),
	quota('acc-openrouter', [window('openrouter-free-daily', 'Free models daily', 95, 7)], {
		credits: [
			{ id: 'openrouter-key', label: 'Key spending cap', used: 3.5, limit: null, remaining: null, unit: 'USD', reset_at: null, unlimited: true, enabled: null },
			{ id: 'openrouter-free-daily', label: 'Free models daily', used: 50, limit: 1000, remaining: 950, unit: 'requests', reset_at: at(7), unlimited: null, enabled: null }
		]
	}),
	// Fireworks sends the share used and no reset date.
	quota('acc-nexus', [window('nexus-five-hour', '5 hours', 55, null), window('nexus-monthly', 'Monthly', 18, null)]),
	quota('acc-mistral-vibe', [window('mistral-vibe-monthly', 'Vibe Code monthly quota', 62.5, 24 * 16)])
];
// Recorded quota history over the last six days, consistent with the snapshot above:
// each window drains during the day toward its current value and restarts at 100 on reset.
// A point is kept on a 0.5% move, a reset change, or hourly as a heartbeat, like the server.
const HOUR_MS = 3600_000;
const lengths = { 'five-hour': 5, weekly: 168, 'seven-day-opus': 168, 'seven-day-fable': 168, monthly: 24 * 30 };
const activity = (t, phase) => {
	const hour = (new Date(t).getUTCHours() + 1) % 24;
	return hour >= 8 && hour <= 23 ? 1 + 0.7 * Math.sin(t / (3 * HOUR_MS) + phase) : 0.08;
};
const history = [];
quotas.forEach((q, qi) => q.windows.forEach((w, wi) => {
	const hours = lengths[w.id];
	if (!hours || w.remaining_percent == null) return;
	const phase = qi * 1.7 + wi;
	const stepMs = 10 * 60_000, start = now - 6 * 24 * HOUR_MS;
	const reset = Date.parse(w.reset_at);
	const cumulative = (from, to) => { let sum = 0; for (let t = from; t < to; t += stepMs) sum += activity(t, phase); return sum; };
	const points = [];
	let last = null;
	const push = (t, v, r) => {
		if (last && last[2] === Math.floor(r / 1000) && Math.abs(last[1] - v) < 0.5 && t - last[0] * 1000 < HOUR_MS) return;
		last = [Math.floor(t / 1000), Math.round(v * 10) / 10, Math.floor(r / 1000)];
		points.push(last);
	};
	// Walk window by window from six days ago to now; the current window ends at the snapshot value.
	let windowEnd = reset;
	while (windowEnd - hours * HOUR_MS > start) windowEnd -= hours * HOUR_MS;
	for (let end = windowEnd; end - hours * HOUR_MS < now; end += hours * HOUR_MS) {
		const begin = end - hours * HOUR_MS;
		const current = end === reset;
		const target = current ? 100 - w.remaining_percent : [88, 70, 100, 55, 64][(qi + wi + Math.round(end / HOUR_MS)) % 5];
		const total = cumulative(begin, current ? now : end) || 1;
		let acc = cumulative(begin, Math.max(begin, start));
		for (let t = Math.max(begin, start); t < Math.min(end, now); t += stepMs) {
			push(t, Math.max(0, 100 - target * acc / total), end);
			acc += activity(t, phase);
		}
	}
	history.push({ account_id: q.account_id, window_id: w.id, points: points.filter(p => p[0] * 1000 < now - 60_000) });
}));
function quotaHistory(query) {
	const from = Date.parse(query.get('from') ?? ''), to = query.get('to') ? Date.parse(query.get('to')) : Date.now();
	if (!Number.isFinite(from) || !Number.isFinite(to) || to < from || to - from > 45 * 24 * HOUR_MS) return [400, { error: { message: 'from and to must be RFC 3339, at most 45 days apart' } }];
	return {
		series: history.map(({ account_id, window_id, points }) => {
			const before = points.filter(p => p[0] * 1000 < from).at(-1);
			const inside = points.filter(p => p[0] * 1000 >= from && p[0] * 1000 <= to);
			return { account_id, window_id, points: before ? [before, ...inside] : inside };
		}).filter(series => series.points.length)
	};
}
const providers = [
	['claude', 'Claude', true, true], ['codex', 'Codex', true, true], ['meta', 'Muse Code', true, true], ['opencode_go', 'OpenCode Go', false, true],
	['xai', 'Grok', true, true], ['copilot', 'GitHub Copilot', true, true], ['antigravity', 'Antigravity', false, true],
	['kimi', 'Kimi', false, true], ['qwen', 'Qwen', false, false], ['openai_compatible', 'OpenAI-compatible', false, false]
].map(([id, name, oauth, quota]) => ({ id, name, oauth, quota, docs_url: 'https://example.com' }));
const model = (provider, id, name, context_length) => ({ id: `${provider}/${id}`, provider, name, context_length, enabled: true });
const models = [
	model('claude', 'claude-opus-5-5', 'Claude Opus 5.5', 1_000_000), model('claude', 'claude-sonnet-5-5', 'Claude Sonnet 5.5', 1_000_000),
	model('claude', 'claude-haiku-5-5', 'Claude Haiku 5.5', 200_000), model('codex', 'gpt-6.1-sol', 'GPT-6.1 Sol', 1_050_000),
	model('codex', 'gpt-6-luna', 'GPT-6 Luna', 1_000_000), model('xai', 'grok-4.7', 'Grok 4.7', 2_000_000),
	model('copilot', 'gpt-4.1', 'GPT-4.1', 128_000), model('opencode_go', 'glm-5.3-flash', 'GLM 5.3 Flash', 200_000),
	{ ...model('openai_compatible', 'deepseek-v4-pro', 'deepseek-v4-pro', 128_000), id: 'deepseek/deepseek-v4-pro', route: 'deepseek' },
	{ ...model('openai_compatible', 'google/gemma-4-31b-it:free', 'google/gemma-4-31b-it:free', 262_000), id: 'openrouter/google/gemma-4-31b-it:free', route: 'openrouter' }
];
// Auto models, kept in memory like the clients; their catalog rows follow each edit.
const autoModels = [
	{ id: 'night-batch', name: 'Night batch', models: ['deepseek/deepseek-v4-pro'] },
	{ id: 'quick-chat', name: 'Quick chat', models: ['opencode_go/glm-5.3-flash', 'deepseek/deepseek-v4-pro', 'openrouter/google/gemma-4-31b-it:free', 'sample-route/quick-model'] }
];
function catalog() {
	return [...models, ...autoModels.flatMap(({ id, name, models: sources }) => {
		const first = models.find(m => sources.includes(m.id));
		return first ? [{ ...first, id: `auto/${id}`, route: 'auto', provider: 'openai_compatible', name: name ?? first.name, enabled: true }] : [];
	})];
}
function changeAuto(method, id, body) {
	const index = autoModels.findIndex(auto => auto.id === id);
	if (method === 'DELETE') {
		if (index < 0) return [404, { error: { message: 'auto model not found' } }];
		autoModels.splice(index, 1);
		return [204, null];
	}
	if (!body?.models?.length) return [400, { error: { message: `auto model ${id} takes 1 to 16 sources` } }];
	const auto = { id, name: body.name ?? null, models: body.models };
	if (index < 0) autoModels.push(auto); else autoModels[index] = auto;
	autoModels.sort((a, b) => a.id < b.id ? -1 : 1);
	return { auto_model: auto };
}
const traffic = [
	['claude-opus-5-5', 'claude', 'acc-claude-home', 2896], ['gpt-6.1-sol', 'codex', 'acc-codex', 3888], ['claude-sonnet-5-5', 'claude', 'acc-claude-work', 1239],
	['grok-4.7', 'xai', 'acc-grok', 1346], ['claude-opus-5-5', 'claude', 'acc-claude-home', 5530], ['glm-5.3-flash', 'opencode_go', 'acc-go', 2092],
	['deepseek-v4-pro', 'deepseek', 'acc-deepseek', 1730], ['gpt-4.1', 'copilot', 'acc-copilot', 940], ['claude-haiku-5-5', 'claude', 'acc-claude-work', 612],
	['gpt-6-luna', 'codex', 'acc-codex', 7210], ['claude-opus-5-5', 'claude', 'acc-claude-home', 6399], ['google/gemma-4-31b-it:free', 'openrouter', 'acc-openrouter', 2480]
];
// Client keys: kept in memory, so edits show until the server stops.
const client = (id, name, hint, access, shares, account_shares = {}) => ({ id, name, key_hint: `dk_\u2026${hint}`, created_at: ago(60 * 24 * 6), access: { pools: [], accounts: [], ...access }, shares, account_shares });
const clients = [
	client('cl-desktop', 'Desktop', '9f3a', { all: true }, {}),
	client('cl-family', 'Family', '41c7', { all: false, pools: ['claude'] }, { claude: 25 }),
	client('cl-laptop', 'Laptop', 'b80e', { all: false, pools: ['codex', 'claude', 'mistral'], accounts: ['acc-openrouter'] }, { codex: 40 })
];
// A month of hourly traffic per client, quieter at night; '' predates the keys.
const hourly = [];
for (let back = 24 * 30 - 1; back >= 0; back--) {
	const start = new Date(now - back * 3600_000);
	const hour = start.toISOString().slice(0, 13);
	const day = ((start.getUTCHours() + 2) % 24) >= 9;
	for (const [id, scale, phase] of [['cl-desktop', 900_000, 0], ['cl-family', 260_000, 2], ['cl-laptop', 420_000, 5], ['', 120_000, 1]]) {
		if (id === '' && back < 24 * 12) continue;
		const wave = (Math.sin((back + phase) / 5) + 1.2) * (day ? 1 : 0.15);
		if (wave < 0.25) continue;
		hourly.push({ client_id: id, hour, calls: Math.round(wave * 9), tokens: Math.round(wave * scale) });
	}
}
const clientModels = { 'cl-desktop': [['claude', 'claude-opus-5-5', .62], ['codex', 'gpt-6.1-sol', .3], ['claude', 'claude-haiku-5-5', .08]], 'cl-family': [['claude', 'claude-sonnet-5-5', 1]], 'cl-laptop': [['codex', 'gpt-6-luna', .7], ['claude', 'claude-opus-5-5', .3]], '': [['claude', 'claude-opus-5-5', 1]] };
function clientStats(hours) {
	const since = new Date(now - hours * 3600_000).toISOString();
	const rows = hourly.filter((row) => row.hour >= since.slice(0, 13));
	const totals = [];
	for (const [id, list] of Object.entries(clientModels)) {
		const mine = rows.filter((row) => row.client_id === id);
		if (!mine.length) continue;
		const calls = mine.reduce((sum, row) => sum + row.calls, 0), tokens = mine.reduce((sum, row) => sum + row.tokens, 0);
		for (const [provider, model, part] of list) {
			const input = Math.round(tokens * part * 0.96);
			totals.push({ client_id: id, provider, model, calls: Math.max(1, Math.round(calls * part)), errors: id === 'cl-laptop' && model === 'gpt-6-luna' ? 3 : 0, input_tokens: input, output_tokens: Math.round(tokens * part * 0.04), cache_read_tokens: Math.round(input * 0.81), cache_write_tokens: Math.round(input * 0.05), latency_ms: Math.round(calls * part * 7400), last_at: `${mine.at(-1).hour}:41:07Z` });
		}
	}
	return { since, totals, hours: rows };
}
const unix = (hours) => Math.floor((now + hours * 3600_000) / 1000);
const used = (account_id, kind, hours, total, points, outside = 0) => ({ account_id, kind, reset: unix(hours), used: total, clients: points, outside });
const usage = [
	used('acc-claude-home', 'five-hour', 2.7, 36, { 'cl-desktop': 18, 'cl-family': 6, 'cl-laptop': 7 }, 2),
	used('acc-claude-home', 'weekly', 61, 29, { 'cl-desktop': 14, 'cl-family': 9, 'cl-laptop': 4 }, 1),
	used('acc-claude-home', 'weekly-fable', 61, 44, { 'cl-desktop': 19, 'cl-family': 25 }),
	used('acc-claude-work', 'five-hour', 1.4, 66, { 'cl-desktop': 40, 'cl-family': 12, 'cl-laptop': 10 }),
	used('acc-claude-work', 'weekly', 110, 78, { 'cl-desktop': 41, 'cl-family': 21, 'cl-laptop': 9, '': 3 }, 2),
	used('acc-codex', 'five-hour', 3.9, 8, { 'cl-desktop': 3, 'cl-laptop': 5 }),
	used('acc-codex', 'weekly', 85, 23, { 'cl-desktop': 6, 'cl-laptop': 15 }, 1),
	used('acc-go', 'weekly', 70, 12, { 'cl-desktop': 10 }, 2),
	used('acc-go', 'monthly', 24 * 15, 39, { 'cl-desktop': 30 }, 6)
];
const fakeKey = () => `dk_${Array.from({ length: 48 }, () => '0123456789abcdef'[Math.floor(Math.random() * 16)]).join('')}`;
// Individual shares stay within 100%; their sum may exceed it.
function invalidShare(candidate) {
	return [candidate.shares, candidate.account_shares].some(shares => Object.values(shares).some(value => typeof value !== 'number' || !Number.isFinite(value) || value <= 0 || value > 100));
}
const demoKeys = new Map();
function changeClient(method, id, body) {
	if (method === 'POST') {
		const key = fakeKey();
		const created = client(`cl-${Date.now()}`, body.name ?? 'Client', key.slice(-4), body.access ?? { all: true }, body.shares ?? {}, body.account_shares ?? {});
		if (invalidShare(created)) return [400, { error: { message: 'a share must be above 0 and at most 100' } }];
		clients.push(created);
		demoKeys.set(created.id, key);
		return [201, { client: created, key }];
	}
	const index = clients.findIndex((c) => c.id === id);
	if (index < 0) return [404, { error: { message: 'client not found' } }];
	if (method === 'DELETE') { clients.splice(index, 1); return [204, null]; }
	const next = { ...clients[index], ...(body.name ? { name: body.name } : {}), ...(body.access ? { access: body.access } : {}), ...(body.shares ? { shares: body.shares } : {}), ...(body.account_shares ? { account_shares: body.account_shares } : {}) };
	if (invalidShare(next)) return [400, { error: { message: 'a share must be above 0 and at most 100' } }];
	let key = null;
	if (body.rotate_key) { key = fakeKey(); demoKeys.set(id, key); next.key_hint = `dk_\u2026${key.slice(-4)}`; }
	clients[index] = next;
	return [200, { client: next, key }];
}
const calls = Array.from({ length: 60 }, (_, i) => {
	const [m, provider, account_id, latency] = traffic[i % traffic.length];
	const failed = i === 17 || i === 41;
	return {
		id: `call-${i}`, started_at: ago(2 + i * 3.5), model: m, provider, account_id, status: failed ? 429 : 200,
		latency_ms: latency + ((i * 137) % 900), input_tokens: 18_000 + ((i * 7919) % 60_000), output_tokens: 300 + ((i * 271) % 4000),
		cache_read_tokens: 120_000 + ((i * 3571) % 400_000), cache_write_tokens: (i * 613) % 9000,
		error: failed ? 'upstream quota or rate limit reached' : null,
		client_id: provider === 'codex' ? 'cl-laptop' : provider === 'claude' ? ['cl-desktop', 'cl-family', 'cl-laptop'][i % 3] : i % 4 === 3 ? null : 'cl-desktop'
	};
});
// A failed subscription followed by a successful answer on another account.
calls[0].request_id = 'first-attempt';
const firstAttempt = {
	...calls[0], id: calls[0].request_id, is_retry: true, account_id: 'acc-claude-work',
	status: 503, error: 'service unavailable', latency_ms: 85,
	input_tokens: 0, output_tokens: 0, cache_read_tokens: 0, cache_write_tokens: 0
};
const summary = {
	version: '0.3.0', uptime_seconds: 86_400 * 3 + 7200, in_flight: 2, requests: 18_412, errors: 97, accounts: accounts.length,
	enabled_accounts: accounts.length, providers: 7, input_tokens: 58_200_000, output_tokens: 13_000_000,
	cache_read_tokens: 1_510_000_000, cache_write_tokens: 21_000_000, client_api_base_url: 'http://127.0.0.1:8787/v1'
};
const settings = {
	api_credits: {
		'acc-claude-home': { observed_at: ago(12), expires_at: at(192), remaining_usd: 152.48, limit_usd: 200 },
		'acc-publishing': { observed_at: ago(20), expires_at: at(264), remaining_usd: 96.72, limit_usd: 200 },
		'acc-codex': { observed_at: ago(7), remaining_usd: 0, limit_usd: 100 },
		'acc-claude-studio': { observed_at: ago(10) }
	},
	strategy: 'smart', quota_refresh_seconds: 300, free_before_reset_hours: 6, request_timeout_seconds: 180, default_provider: null,
	provider_strategies: { claude: 'reset-first' }, count_five_hour: [], account_order: {}, keep_fable: false, quota_display: {}, quota_windows: {}, quota_identity: {}, show_provider_pace: process.env.MOCK_PACE === '1', plan_weights: {}
};
const resetResults = new Map();
const resets = (id) => {
	const owner = accounts.find((a) => a.id === id);
	const ready = owner && !owner.api_key && ['claude', 'codex'].includes(owner.provider);
	const used = (scope) => [...resetResults.entries()].some(([key, r]) => key.startsWith(`${id}:`) && r.outcome === 'reset' && r.scope === scope);
	const kinds = id === 'acc-claude-home' ? [
		{ scope: 'account', count: 1, next_expires_at: at(24 * 30), label: 'One full limit reset' },
		{ scope: 'model', count: 1, next_expires_at: at(24 * 120), label: 'New model launch: one Fable reset' }
	].filter(kind => !used(kind.scope)) : [];
	return { account_id: id, provider: owner?.provider ?? '', status: ready ? 'ready' : 'unsupported', available_count: ready ? kinds.length : null, next_expires_at: kinds[0]?.next_expires_at ?? null, kinds, held: id === 'acc-claude-studio' ? [{ scope: 'model', count: 2, expires_at: at(24 * 70), label: 'New model launch: Fable resets', reason: 'seven_day' }] : [], error: null };
};

function api(method, path, body, query = new URLSearchParams()) {
	if (method === 'PATCH' && path === '/settings') return Object.assign(settings, body);
	const owned = path.match(/^\/accounts\/([^/]+)$/);
	const patched = owned && accounts.find((a) => a.id === decodeURIComponent(owned[1]));
	if (method === 'PATCH' && patched) {
		for (const key of ['name', 'enabled']) if (body?.[key] !== undefined) patched[key] = body[key];
		patched.status = patched.enabled ? 'ready' : 'disabled';
		return { account: patched };
	}
	const redeem = path.match(/^\/accounts\/([^/]+)\/resets\/redeem$/);
	if (method === 'POST' && redeem) {
		const id = decodeURIComponent(redeem[1]);
		if (!body?.confirmation || !body.request_id) return [400, { error: { message: 'confirmation and request_id required' } }];
		const key = `${id}:${body.request_id}`;
		const kind = resets(id).kinds.find(k => !body.scope || k.scope === body.scope);
		if (!resetResults.has(key)) resetResults.set(key, { request_id: body.request_id, outcome: kind ? 'reset' : 'no_credit', scope: kind?.scope });
		const { scope: _, ...result } = resetResults.get(key);
		return result;
	}
	// A pending device login for the sample dashboard. No provider request or credential is created.
	if (method === 'POST' && path === '/oauth/start' && body?.provider === 'meta') return {
		id: 'sample-meta-device', provider: 'meta', url: 'https://auth.meta.com/oidc/device/', user_code: 'MUSE-DEMO',
		state: '', redirect_uri: '', status: 'pending', interval: 5, expires_at: at(0.25)
	};
	if (method === 'GET' && path === '/oauth/sample-meta-device') return { status: 'pending', interval: 5 };
	const target = path.match(/^\/clients(?:\/([^/]+))?$/);
	if (target && method !== 'GET') return changeClient(method, target[1] && decodeURIComponent(target[1]), body ?? {});
	const auto = path.match(/^\/auto-models\/([^/]+)$/);
	if (auto && ['PUT', 'DELETE'].includes(method)) return changeAuto(method, decodeURIComponent(auto[1]), body);
	if (method === 'POST' && path === '/restore') return { restored: 2, accounts: [], errors: [], settings: false };
	if (method !== 'GET') return { ok: true };
	const reset = path.match(/^\/accounts\/([^/]+)\/resets$/);
	if (reset) return resets(decodeURIComponent(reset[1]));
	if (path === '/quotas/history') return quotaHistory(query);
	if (path === '/clients/stats') return clientStats(Number(query.get('hours') ?? 24));
	switch (path) {
		case '/summary': case '/status': return { ...summary, clients: clients.length };
		case '/clients': return { clients, usage: usage.filter((row) => row.reset * 1000 > Date.now()) };
		case '/providers': return { providers };
		case '/accounts': return { accounts };
		case '/quotas': return { quotas };
		case '/models': return { models: catalog() };
		case '/auto-models': return { auto_models: autoModels };
		case '/requests': {
			const filtered = calls.filter(c => (!query.get('client') || c.client_id === query.get('client'))
				&& (!query.has('errors') || c.error || c.status >= 400)
				&& (!query.has('from') || c.started_at >= query.get('from'))
				&& (!query.has('until') || c.started_at < query.get('until')));
			return { calls: filtered.includes(calls[0]) ? [...filtered, firstAttempt] : filtered, next: null };
		}
		case '/calls': return { calls };
		case '/settings': return settings;
		// Sample records only: the shape of an export, with no real token.
		case '/export': return { format: 'douane-export', version: 1, exported_at: new Date(now).toISOString(), settings, disabled_models: [], accounts: accounts.map(({ id, name, provider }) => ({ id, name, provider, access_token: 'sample' })) };
		default: return null;
	}
}

const types = { '.html': 'text/html', '.js': 'text/javascript', '.css': 'text/css', '.svg': 'image/svg+xml', '.png': 'image/png', '.woff2': 'font/woff2', '.json': 'application/json' };

createServer(async (request, response) => {
	const url = new URL(request.url ?? '/', 'http://localhost');
	if (url.pathname === '/admin/api/clients/models') {
		const owner = clients.find(c => demoKeys.has(c.id) && request.headers['x-api-key'] === demoKeys.get(c.id));
		const pools = accounts.filter(a => owner?.access.accounts.includes(a.id)).map(a => a.route || a.provider);
		const data = models.filter(m => pools.includes(m.id.split('/')[0]));
		response.writeHead(owner ? 200 : 401, { 'content-type': 'application/json' }).end(JSON.stringify({ data }));
		return;
	}
	if (url.pathname.startsWith('/admin/api/')) {
		let input = null;
		if (request.method !== 'GET') {
			const chunks = [];
			for await (const chunk of request) chunks.push(chunk);
			try { input = chunks.length ? JSON.parse(Buffer.concat(chunks).toString()) : null; } catch { input = null; }
		}
		const result = api(request.method ?? 'GET', url.pathname.slice('/admin/api'.length), input, url.searchParams);
		const [status, body] = Array.isArray(result) ? result : [result ? 200 : 404, result ?? { error: { message: 'not in the sample data' } }];
		if (status === 204) { response.writeHead(204).end(); return; }
		response.writeHead(status, { 'content-type': 'application/json' });
		response.end(JSON.stringify(body));
		return;
	}
	if (url.pathname === '/health') {
		response.writeHead(200, { 'content-type': 'application/json' }).end('{"status":"ok"}');
		return;
	}
	const relative = url.pathname.replace(/^\/admin\/?/, '') || 'index.html';
	const file = normalize(join(root, relative));
	try {
		if (!file.startsWith(root)) throw new Error('outside the build');
		const data = await readFile(file);
		response.writeHead(200, { 'content-type': types[extname(file)] ?? 'application/octet-stream' }).end(data);
	} catch {
		const index = await readFile(join(root, 'index.html'));
		response.writeHead(200, { 'content-type': 'text/html' }).end(index);
	}
}).listen(port, '127.0.0.1', () => console.log(`sample dashboard on http://127.0.0.1:${port}/admin/`));
