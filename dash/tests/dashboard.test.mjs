import { after, before, test } from 'node:test';
import assert from 'node:assert/strict';
import { fileURLToPath } from 'node:url';
import { createServer } from 'vite';

let server, render, DataViews, SetupTool;
before(async () => {
  server = await createServer({ root: fileURLToPath(new URL('../', import.meta.url)), server: { middlewareMode: true }, appType: 'custom', logLevel: 'error' });
  ({ render } = await server.ssrLoadModule('svelte/server'));
  ({ default: DataViews } = await server.ssrLoadModule('/src/lib/components/data-views.svelte'));
  ({ default: SetupTool } = await server.ssrLoadModule('/src/lib/components/setup-tool.svelte'));
  const { setLanguage } = await server.ssrLoadModule('/src/lib/i18n.svelte.ts');
  setLanguage('en');
});
after(async () => { await server?.close(); });

const accounts = [{ id: 'a', name: 'ChatGPT', provider: 'codex', enabled: true }];
const calls = [
  { id: '2', request_id: 'pair', account_id: 'a', provider: 'codex', model: 'gpt-test', status: 200 },
  { id: '1', request_id: 'pair', account_id: 'b', provider: 'copilot', model: 'gpt-test', status: 429, error: 'rate limit', is_retry: true },
  { id: '3', account_id: 'a', provider: 'codex', model: 'older', status: 429, error: 'rate limit' }
];
function view(screen) {
  return render(screen === 'quickstart' ? SetupTool : DataViews, {props:{ screen, summary: {}, calls, accounts, navigate() {}, connect() {}, updated() {} }}).body;
}
test('a failed attempt stays under the final response and shows its HTTP code', () => {
  const html = view('activity');
  assert.match(html, /429/);
  assert.match(html, /<details/);
  assert.equal((view('overview').match(/gpt-test/g) ?? []).length, 1);
});
test('start a tool with one existing account, without leaving the guide', () => {
  const html = view('quickstart');
  assert.match(html, /Boite/);
  assert.match(html, /ChatGPT/);
  assert.match(html, /Create.*key/i);
});
test('search understands the labels and HTTP codes visible on screen, even for retries', async () => {
  const { requestsFor } = await server.ssrLoadModule('/src/lib/journal.ts');
  const search = text => requestsFor(calls, accounts, [], text).map(r => r.result.id);
  assert.deepEqual(search(' 429 '), ['2', '3']);
  assert.deepEqual(search('chatgpt'), ['2', '3']);
  assert.deepEqual(search('GitHub Copilot'), ['2']);
  assert.deepEqual(search('rate limit'), ['2', '3']);
  assert.deepEqual(search('other'), []);
  assert.equal(requestsFor([calls[1]], accounts, [], '').length, 0);
});

test('checking a key stays on the dashboard origin and refuses redirects', async t => {
  const { management } = await server.ssrLoadModule('/src/lib/management.ts');
  const get = t.mock.method(globalThis, 'fetch', async () => Response.json({ data: [] }));
  await management.checkKey('test-key');
  const [[url, options]] = get.mock.calls.map(c => c.arguments);
  assert.equal(url, '/admin/api/clients/models');
  assert.equal(options.headers['x-api-key'], 'test-key');
  assert.equal(options.redirect, 'error');
  assert.equal(options.cache, 'no-store');
});

test('a custom endpoint on a known API host shows that brand on its pool', async () => {
  const { accountMark, pools } = await server.ssrLoadModule('/src/lib/management.ts');
  const endpoint = (route, base_url) => ({ id: route, name: route, provider: 'openai_compatible', route, base_url });
  assert.equal(accountMark(endpoint('mistral-julio', 'https://api.mistral.ai/v1')), 'mistral');
  assert.equal(accountMark(endpoint('openrouter', 'https://openrouter.ai/api/v1')), 'openrouter');
  assert.equal(accountMark(endpoint('nexus', 'https://api.fireworks.ai/inference/v1')), 'fireworks');
  assert.equal(accountMark(endpoint('private', 'https://llm.example/v1')), 'openai_compatible');
  assert.equal(accountMark({ provider: 'codex' }), 'codex');
  assert.deepEqual(pools([endpoint('mistral', 'https://api.mistral.ai/v1')]).map(pool => pool.mark), ['mistral']);
  const { default: ProviderMark } = await server.ssrLoadModule('/src/lib/components/provider-mark.svelte');
  for (const provider of ['mistral', 'openrouter', 'fireworks']) assert.match(render(ProviderMark, { props: { provider } }).body, /<img/);
});

test('a route lists each quota it reports once, to hide from Boite', async () => {
  const { quotaLines, quotaPools } = await server.ssrLoadModule('/src/lib/management.ts');
  const endpoint = (route, quota_supported) => ({ id: route, name: route, provider: 'openai_compatible', route, base_url: 'https://llm.example/v1', quota_supported });
  const accounts = [endpoint('openrouter', true), endpoint('deepseek', false), { id: 'claude', name: 'Home', provider: 'claude' }, { id: 'qwen', name: 'Home', provider: 'qwen' }];
  const providers = [{ id: 'openai_compatible', quota: false }, { id: 'claude', quota: true }, { id: 'qwen', quota: false }];
  assert.deepEqual(quotaPools(accounts, providers).map(pool => pool.id), ['openrouter', 'claude']);
  const daily = { id: 'openrouter-free-daily', label: 'Free models daily' };
  const quotas = [
    { account_id: 'openrouter', windows: [daily], credits: [{ id: 'openrouter-key', label: 'Key spending cap' }, daily] },
    { account_id: 'claude', windows: [{ id: 'weekly', label: 'Weekly' }], credits: [{ id: 'extra-usage', label: 'Extra usage', enabled: false }] }
  ];
  assert.deepEqual(quotaLines([accounts[0]], quotas).map(line => [line.id, line.window]), [['openrouter-free-daily', true], ['openrouter-key', false]]);
  assert.deepEqual(quotaLines([accounts[2]], quotas).map(line => line.id), ['weekly', 'extra-usage']);

  const { default: AccountsView } = await server.ssrLoadModule('/src/lib/components/accounts-view.svelte');
  const { body } = render(AccountsView, { props: { accounts: [accounts[0]], hiddenAccountIds: new Set(), quotas, settings: {}, providers, busy: '' } });
  assert.match(body, /Quotas in Boite<\/button>/);
  assert.doesNotMatch(body, /In Boite \/ clients/);
});

test('a budget in any ISO currency reads as money', async () => {
  const { creditValue } = await server.ssrLoadModule('/src/lib/management.ts');
  assert.match(creditValue(45, 'EUR'), /€/);
  assert.match(creditValue(3.5, 'USD'), /\$/);
});
