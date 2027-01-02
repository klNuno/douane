import { after, before, test } from 'node:test';
import assert from 'node:assert/strict';
import { fileURLToPath } from 'node:url';
import { readFileSync } from 'node:fs';
import { createServer } from 'vite';

let server, View, Resets, render;
before(async () => {
  server = await createServer({ root: fileURLToPath(new URL('../', import.meta.url)), server: { middlewareMode: true }, appType: 'custom', logLevel: 'error' });
  ({ default: View } = await server.ssrLoadModule('/src/lib/components/quotas-view.svelte'));
  ({ default: Resets } = await server.ssrLoadModule('/src/lib/components/account-resets.svelte'));
  ({ render } = await server.ssrLoadModule('svelte/server'));
  const { setLanguage } = await server.ssrLoadModule('/src/lib/i18n.svelte.ts');
  setLanguage('en');
});
after(async () => { await server?.close(); });

function page(options = {}) {
  const { enabled = true, hidden = false, known = true, current = 50, credits = [] } = options;
  const pace = 'pace' in options ? options.pace : true;
  return render(View, { props: {
    accounts: [{ id: 'a', provider: 'claude', name: 'A', status: 'ready', enabled }, { id: 'b', provider: 'codex', name: 'B', status: 'ready', enabled: true }],
    hiddenAccountIds: new Set(hidden ? ['a'] : []),
    quotas: ['a', 'b'].map(account_id => ({ account_id, updated_at: '2026-10-30T12:00:00Z', credits, windows: [{ id: 'weekly', label: 'Weekly', remaining_percent: current, reset_at: known ? '2026-10-31T12:00:00Z' : null }] })),
    busy: '', settings: { show_provider_pace: pace }, resetUpdated() {}, manageAccounts() {}, refresh() {}
  } }).body;
}
const tags = (body, role) => [...body.matchAll(new RegExp(`<[^>]+role="${role}"[^>]*>`, 'g'))].map(([tag]) => tag);

test('provider pace is hidden unless enabled in settings', () => {
  for (const pace of [false, undefined]) {
    assert.equal(tags(page({ pace }), 'meter').filter(tag => tag.includes('pace')).length, 0);
    assert.equal(tags(page({ pace }), 'meter').length, 2);
  }
});

test('quotas only display data and resets; account management lives elsewhere', () => {
  const body = page();
  assert.doesNotMatch(body, /Connect an account|In Boite \/ clients|Rename account|Quotas in Boite<\/button>/);
});

test('quotas can be refreshed from the quotas page, all at once or per account', () => {
  const body = page();
  // PR46 dropped both buttons from this page, leaving refresh only on Accounts.
  assert.match(body, /aria-label="Refresh quotas"/);
  assert.match(body, /aria-label="Refresh A"/);
  assert.match(body, /aria-label="Refresh B"/);
});

test('reset requires an explicit typed confirmation before its submit button is enabled', () => {
  const body = render(Resets, { props: { account: { id: 'reset-test', name: 'A', provider: 'claude', enabled: true }, busy: '', updated: async () => {} } }).body;
  assert.match(body, /Type reset to confirm/);
  assert.match(body, /<input[^>]+required/);
  assert.match(body, /<button[^>]+disabled[^>]*>Use 1 reset<\/button>/);
});

test('one pace line per provider is computed from the current weekly reading, with no history', () => {
  // 50% used with 1 day of 7 left: 50 / (6/7 * 100) = 58% of the sustainable pace.
  const body = page();
  const lines = tags(body, 'meter').filter(tag => tag.includes('pace'));
  assert.equal(lines.length, 2);
  assert.ok(lines.every(tag => tag.includes('aria-valuenow="58"')));
  assert.equal((body.match(/Under-used/g) ?? []).length, 2);
  assert.equal(tags(body, 'meter').length, 4);
  assert.doesNotMatch(body, /Not enough data|Overall pace|At reset \(estimate\)/);
  assert.equal(tags(page({ current: 0 }), 'meter').filter(tag => tag.includes('aria-valuenow="117"')).length, 2);
});

test('the header holds title, provider tabs, search and sort in one toolbar', () => {
  const header = page().match(/<header class="quota-toolbar[\s\S]*?<\/header>/)?.[0] ?? '';
  assert.match(header, /<h1[^>]*>Quotas<\/h1>/);
  assert.match(header, /provider-tabs/);
  assert.match(header, /type="search"/);
  assert.match(header, /<select/);
  // Counts live in each provider heading; the tabs stay short so the line holds them.
  assert.doesNotMatch(header, /count-badge/);
  assert.doesNotMatch(header, /search-input[^"]*filled/);
});

test('the toolbar search overrides the mobile minimum and tabs are re-measured when they resize', () => {
  const source = readFileSync(new URL('../src/lib/components/quotas-view.svelte', import.meta.url), 'utf8');
  // app.css gives every search input min-width: 140px on phones, which pushed the toolbar off a 390px screen.
  assert.match(source, /\.quota-filters \.search-input \{[^}]*min-width: 40px/);
  // A late web font widens the tabs without resizing the toolbar, so the stacking decision must observe the tabs themselves.
  assert.match(source, /new ResizeObserver\(\(\) => tabsVersion\+\+\)/);
  // At 320px the collapsed search, sort and refresh need 212px beside a 157px cell: the search slid under the title.
  assert.match(source, /titleWidth \+ filtersNeed \+ 16 > toolbarWidth/);
  assert.match(source, /class:filters-row=\{filtersRow\}/);
});

test('extra usage is hidden when it is off or reports nothing', () => {
  const credit = extra => ({ id: 'extra', label: 'Extra usage', unit: 'USD', ...extra });
  assert.doesNotMatch(page({ credits: [credit({ enabled: false })] }), /Extra usage/);
  assert.doesNotMatch(page({ credits: [credit({ enabled: true })] }), /Extra usage/);
  assert.match(page({ credits: [credit({ enabled: true, remaining: 12 })] }), /Extra usage/);
});

test('unknown estimates are visibly partial; disabled and hidden accounts leave the page', () => {
  const body = page({ known: false });
  assert.match(body, /No reset date yet/);
  assert.ok(tags(body, 'meter').filter(tag => tag.includes('pace')).every(tag => !tag.includes('aria-valuenow')));
  // 2026-11-11: a disabled account or one hidden in Accounts shows neither its row nor its pool.
  for (const body of [page({ enabled: false, pace: false }), page({ hidden: true, pace: false })]) {
    assert.equal(tags(body, 'meter').length, 1);
    assert.doesNotMatch(body, />A</);
    assert.match(body, />B</);
  }
  const all = render(View, { props: { accounts: [{ id: 'a', provider: 'claude', name: 'A', status: 'disabled', enabled: false }, { id: 'b', provider: 'codex', name: 'B', status: 'ready', enabled: true }], hiddenAccountIds: new Set(['b']), quotas: [], busy: '', settings: {}, resetUpdated() {}, manageAccounts() {}, refresh() {} } }).body;
  assert.match(all, /No account to show/);
  assert.ok(tags(page({ current: null }), 'meter').every(tag => !tag.includes('aria-valuenow')));
});

test('API grants stay separate from subscription meters, including zero and disabled accounts', () => {
  const grant = { remaining_usd: 0, limit_usd: 100, observed_at: '2026-10-29T12:00:00Z' };
  const accounts = [
    { id: 'zero', provider: 'codex', name: 'Design', enabled: true },
    { id: 'off', provider: 'openai_compatible', name: 'Offline', enabled: false, quota_supported: false, base_url: 'https://api.anthropic.com/v1' },
    { id: 'hidden', provider: 'claude', name: 'Hidden', enabled: true }
  ];
  const renderPage = api_credits => render(View, { props: {
    accounts, hiddenAccountIds: new Set(['hidden']), busy: '', settings: { api_credits },
    quotas: [{ account_id: 'zero', windows: [{ id: 'weekly', label: 'Weekly', remaining_percent: 67 }] }],
    resetUpdated() {}, manageAccounts() {}, refresh() {}
  } }).body;
  const body = renderPage({ zero: grant, off: { ...grant, remaining_usd: 43.25 }, hidden: grant });
  assert.match(body, /API credits/);
  assert.match(body, /Offline/);
  assert.match(body, /Disabled/);
  assert.doesNotMatch(body, /Hidden|Refresh Offline/);
  assert.match(body, /\$43\.25/);
  assert.deepEqual(tags(body, 'meter').map(tag => tag.match(/aria-valuenow="([^"]+)"/)?.[1]).sort(), ['0', '43.25', '67']);
  const expired = renderPage({ off: { ...grant, remaining_usd: 87, observed_at: '2020-10-29T12:00:00Z', expires_at: '2020-10-30T00:00:00Z' } });
  assert.match(expired, /Expired/);
  assert.doesNotMatch(expired, /\$87/);
  assert.match(renderPage({}), /Offline/);
  assert.ok(tags(renderPage({}), 'meter').some(tag => !tag.includes('aria-valuenow')));
});

test('API credit accounts stay below subscriptions under every sort order', () => {
  const accounts = [
    { id: 'c2', provider: 'claude', name: 'Crédits API · beta', enabled: true, status: 'ready', api_key: true },
    { id: 's2', provider: 'claude', name: 'delaware', enabled: true, status: 'ready' },
    { id: 'c1', provider: 'claude', name: 'Crédits API · alpha', enabled: true, status: 'ready', api_key: true },
    { id: 's1', provider: 'claude', name: 'andorre', enabled: true, status: 'ready' }
  ];
  const quotas = [
    { account_id: 's1', windows: [{ id: 'weekly', label: 'Weekly', remaining_percent: 80 }] },
    { account_id: 's2', windows: [{ id: 'weekly', label: 'Weekly', remaining_percent: 40 }] },
    { account_id: 'c1', windows: [{ id: 'api-credits', label: 'API credits', remaining_percent: 100 }] },
    { account_id: 'c2', windows: [{ id: 'api-credits', label: 'API credits', remaining_percent: 1 }] }
  ];
  const titles = sort => {
    const body = render(View, { props: { accounts, hiddenAccountIds: new Set(), quotas, busy: '', settings: {}, sort, resetUpdated() {}, manageAccounts() {}, refresh() {} } }).body;
    return [...body.matchAll(/<h3 class="account-title[^"]*">([\s\S]*?)<\/h3>/g)].map(([, inner]) => inner.replace(/<!--[\s\S]*?-->|<[^>]+>/g, '').trim());
  };
  assert.deepEqual(titles('name'), ['andorre', 'delaware', 'Crédits API · alpha', 'Crédits API · beta']);
  assert.deepEqual(titles('remaining'), ['delaware', 'andorre', 'Crédits API · beta', 'Crédits API · alpha']);
});
