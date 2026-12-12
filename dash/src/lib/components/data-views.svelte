<script lang="ts">
	import Search from '@lucide/svelte/icons/search';
	import { requestsFor } from '$lib/journal';
	import ArrowUpRight from '@lucide/svelte/icons/arrow-up-right';
	import EmptyState from './empty-state.svelte';
	import { formatCount, formatDate, providerName, privateLabel, type Status, type HistoryFilter, type Call, type Account, type Client } from '$lib/management';
	import { t } from '$lib/i18n.svelte';
	let { screen, summary, calls, accounts, clients = [], navigate, filter = {}, changeFilter, nextPage = null }: { screen: string; summary: Status | null; calls: Call[]; accounts: Account[]; clients?: Client[]; navigate: (screen: string) => void; filter?: HistoryFilter; changeFilter: (filter: HistoryFilter) => void; nextPage?: number | null } = $props();
	let search = $state('');
	let pages = $state<(number | undefined)[]>([]);
	function filterBy(patch: HistoryFilter) {
		pages = [];
		changeFilter({ ...filter, ...patch, before: undefined });
	}
	function move(older: boolean) {
		window.scrollTo(0, 0);
		if (older && nextPage) pages.push(filter.before);
		changeFilter({ ...filter, before: older ? nextPage ?? undefined : pages.pop() });
	}
	let clientNames = $derived(new Map(clients.map(client => [client.id, client.name])));
	let accountNames = $derived(new Map(accounts.map(account => [account.id, privateLabel(account.name)])));
	let results = $derived(requestsFor(calls, accounts, clients, ''));
	let filteredCalls = $derived(search.trim() ? requestsFor(calls, accounts, clients, search) : results);
	let successRate = $derived(summary?.requests ? Math.round((summary.requests-summary.errors)/summary.requests*100) : null);
</script>

{#snippet status(call: Call)}
	<span class="http-status" class:error={call.status >= 400 || !!call.error}>{call.status || t('table.error')}</span>
{/snippet}
{#snippet account(call: Call)}
	{accountNames.get(call.account_id ?? '') ?? (call.account_id || t('activity.unknownAccount'))}
{/snippet}
{#if screen === 'overview'}
	<div class="page-heading"><div><h1>{t('nav.overview')}</h1><p class="page-description">{t('overview.description')}</p></div><span class="state-badge" class:inactive={!summary}><span class="status-pip"></span>{t(summary ? 'overview.connected' : 'overview.disconnected')}</span></div>
	<div class="overview-stats"><div><p>{t('overview.activeAccounts')}</p><strong>{summary ? summary.enabled_accounts : '-'}</strong><span>{t('overview.ofAccounts', { count: summary?.accounts ?? 0 })}</span></div><div><p>{t('overview.requests')}</p><strong>{formatCount(summary?.requests)}</strong><span>{t('overview.inFlight', { count: summary?.in_flight ?? 0 })}</span></div><div><p>{t('overview.tokens')}</p><strong>{summary ? formatCount(summary.input_tokens+summary.output_tokens) : '-'}</strong><span>{t('overview.tokensDetail')}</span></div><div><p>{t('overview.cache')}</p><strong>{summary ? formatCount(summary.cache_read_tokens ?? 0) : '-'}</strong><span>{t('overview.cacheDetail')}</span></div><div><p>{t('overview.success')}</p><strong>{successRate == null ? '-' : t('common.percent', { value: successRate })}</strong><span>{t('overview.errors', { count: summary?.errors ?? 0 })}</span></div></div>
	<div class="section-toolbar"><div><h2>{t('overview.recent')}</h2><p>{t('overview.recentDescription')}</p></div><button class="button subtle" onclick={() => navigate('activity')}>{t('overview.viewAll')}<ArrowUpRight size={14}/></button></div>
	<section class="ledger">{#if !results.length}<EmptyState title={t('overview.emptyTitle')} description={t('overview.emptyDescription')} action={t('overview.openQuickstart')} onclick={() => navigate('quickstart')}/>{:else}<div class="table-scroll"><table><thead><tr><th>{t('table.model')}</th><th>{t('table.provider')}</th><th>{t('table.time')}</th><th>{t('table.status')}</th><th>{t('table.duration')}</th></tr></thead><tbody>{#each results.slice(0,8) as { result: call } (call.id)}<tr><td>{call.model}</td><td class="muted">{providerName(call.provider)}</td><td class="muted small">{formatDate(call.started_at)}</td><td>{@render status(call)}</td><td class="tabular muted">{call.latency_ms == null ? '-' : `${call.latency_ms} ms`}</td></tr>{/each}</tbody></table></div>{/if}</section>
{:else if screen === 'activity'}
	<div class="page-heading">
		<div><h1>{t('activity.title')}</h1><p class="page-description">{t('activity.description')}</p></div>
		<span class="muted small">{t(filteredCalls.length === 1 ? 'activity.one' : 'activity.count', { count: filteredCalls.length })}</span>
	</div>
	{#if summary?.dropped_logs}<p class="notice error">{t('activity.incomplete', { count: summary.dropped_logs })}</p>{/if}
	<div class="section-toolbar">
		<label class="search-input"><Search size={15}/><input type="search" bind:value={search} aria-label={t('activity.search')} placeholder={t('activity.searchPlaceholder')}/></label>
		<select value={filter.client || ''} onchange={e => filterBy({ client: e.currentTarget.value })} aria-label={t('nav.clients')}>
			<option value="">{t('activity.allClients')}</option>
			{#each clients as client}<option value={client.id}>{client.name}</option>{/each}
		</select>
		<input type="date" aria-label={t('activity.date')} value={filter.day ?? ''} onchange={e => filterBy({ day: e.currentTarget.value })}/>
		<label class="check-label"><input type="checkbox" checked={filter.errors} onchange={e => filterBy({ errors: e.currentTarget.checked })}/>{t('activity.onlyErrors')}</label>
	</div>
	<section class="ledger">
		{#if !filteredCalls.length}
			<EmptyState title={t(calls.length ? 'activity.noMatchTitle' : 'activity.emptyTitle')} description={t(calls.length ? 'activity.noMatchDescription' : 'activity.emptyDescription')}/>
		{:else}
			{#each filteredCalls as { result: call, retries } (call.id)}
				<article>
					<div class="entry">
						{@render status(call)}
						<div class="identity">
							<strong>{call.model || t('activity.local')}</strong>
							<div class="muted">{#if call.provider}{providerName(call.provider)} · {@render account(call)}{/if}{#if call.client_id && clientNames.has(call.client_id)}<span class="client-tag">{clientNames.get(call.client_id)}</span>{/if}</div>
							{#if call.error}<div class="inline-error">{call.error}</div>{/if}
						</div>
						<div class="numbers muted tabular">{formatCount((call.input_tokens ?? 0)+(call.output_tokens ?? 0))} {t('table.tokens')} · {call.latency_ms ?? '-'} ms</div>
						<time class="muted">{formatDate(call.started_at)}</time>
					</div>
					{#if retries.length}
						<details open={!!search.trim()}>
							<summary>{t(retries.length === 1 ? 'activity.oneRetry' : 'activity.retries', { count: retries.length })}</summary>
							{#each retries as retry}
								<div class="attempt">{@render status(retry)} <span>{providerName(retry.provider)} · {@render account(retry)} · {retry.latency_ms ?? '-'} ms{#if retry.input_tokens || retry.output_tokens}{' · '}{formatCount((retry.input_tokens ?? 0)+(retry.output_tokens ?? 0))} {t('table.tokens')}{/if}{#if retry.error}{' · '}{retry.error}{/if}</span></div>
							{/each}
						</details>
					{/if}
				</article>
			{/each}
		{/if}
	</section>
	{#if pages.length || nextPage}
		<div class="pager">
			<button class="button" disabled={!pages.length} onclick={() => move(false)}>{t('activity.newer')}</button>
			<button class="button" disabled={!nextPage} onclick={() => move(true)}>{t('activity.older')}</button>
		</div>
	{/if}
{/if}

<style>
	.overview-stats { display: grid; grid-template-columns: repeat(5,1fr); border: 1px solid var(--border); border-radius: 14px; background: var(--surface); margin: 28px 0 34px; }.overview-stats>div { padding: 24px 20px; border-right: 1px solid var(--border); }.overview-stats>div:last-child { border: 0; }.overview-stats p { font-size: 15px; color: var(--muted); margin: 0 0 15px; }.overview-stats strong { display: block; font-family: var(--font-display); font-size: 34px; font-weight: 600; letter-spacing: -.045em; font-variant-numeric: tabular-nums; }.overview-stats span { font-size: 15px; color: var(--faint); display: block; margin-top: 12px; }
	.http-status { flex: none; white-space: nowrap; font-size: 15px; color: var(--green); background: #4dd4ac09; border: 1px solid #4dd4ac20; padding: 4px 7px; border-radius: 6px; }.http-status.error { color: var(--red); background: #ff819509; border-color: #ff819530; }.inline-error { max-width: 400px; font-size: 15px; color: var(--red); }.check-label { display: inline-flex; align-items: center; gap: 8px; font-size: 15px; color: var(--muted); }.check-label input { accent-color: var(--primary); }.table-scroll { overflow-x: auto; }.client-tag { display: inline-block; margin-left: 9px; padding: 1px 8px; border: 1px solid #7899ff40; border-radius: 6px; background: #5478f61c; color: #c4d3ff; font-size: 13px; vertical-align: 1px; }
	.section-toolbar { flex-wrap: wrap; }
	.section-toolbar select { width: auto; max-width: min(230px,100%); }
	.pager { display: flex; justify-content: space-between; gap: 12px; margin-top: 16px; }
	@media(max-width:780px) {
		.section-toolbar:has(.search-input) { display: grid; grid-template-columns: repeat(2, minmax(0,1fr)); gap: 10px; align-items: center; }
		.section-toolbar .search-input, .check-label { grid-column: 1 / -1; }
		.section-toolbar input[type=date], .section-toolbar select { width: 100%; min-width: 0; font-size: 14px; padding: 0 8px; }
	}
	article { padding: 16px 20px; font-size: 15px; }
	article + article { border-top: 1px solid var(--border); }
	.entry { display: grid; grid-template-columns: 46px minmax(0,1fr) auto auto; align-items: center; gap: 16px; }
	.identity, .attempt { overflow-wrap: anywhere; min-width: 0; line-height: 1.55; }
	.entry :global(.http-status) { text-align: center; }
	.numbers, time { font-size: 14px; }
	details { margin: 8px 0 0 62px; color: var(--muted); }
	summary { color: var(--blue); cursor: pointer; }
	.attempt { display: flex; gap: 12px; align-items: center; margin-top: 12px; }
	@media(max-width:920px) {
		.entry { grid-template-columns: 46px minmax(0,1fr); align-items: start; gap: 4px 12px; }
		.numbers,time { grid-column: 2; }
		article { padding: 14px; }
		details { margin-left: 58px; }
	}
	@media(max-width:700px) { .overview-stats { grid-template-columns: repeat(2,1fr); }.overview-stats>div { padding: 18px; border-bottom: 1px solid var(--border); }.overview-stats strong { font-size: 26px; } }
</style>
