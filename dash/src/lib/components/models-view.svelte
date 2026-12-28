<script lang="ts">
	import Search from '@lucide/svelte/icons/search';
	import RefreshCw from '@lucide/svelte/icons/refresh-cw';
	import ChevronsUpDown from '@lucide/svelte/icons/chevrons-up-down';
	import ModelGroup from './model-group.svelte';
	import ModelId from './model-id.svelte';
	import AutoModels from './auto-models.svelte';
	import EmptyState from './empty-state.svelte';
	import { ageLabel, autoRoute, formatCount, pools, providerName, type Account, type AutoModel, type Model, type ModelListing } from '$lib/management';
	import { t } from '$lib/i18n.svelte';
	type Group = { id: string; provider: string; mark: string; name: string; models: Model[] };
	let { models, autos, listings = {}, accounts, busy, navigate, toggleModel, setModels, refreshModels, saveAuto, autoUpdated }: { models: Model[]; autos?: AutoModel[]; listings?: Record<string, ModelListing>; accounts: Account[]; busy: string; navigate: (screen: string) => void; toggleModel: (model: Model) => void; setModels: (ids: string[], enabled: boolean) => void; refreshModels: (pool?: string) => void; saveAuto: (auto: AutoModel) => void; autoUpdated: (message: string) => Promise<unknown> } = $props();
	const storageKey = 'douane-models-open';
	let search = $state('');
	let open = $state<Record<string, boolean>>(stored());
	let collapsedInSearch = $state<string[]>([]);
	// Every pool with an account or a model, by name. Auto models have their own section.
	let groups = $derived.by(() => {
		const byId = new Map<string, Group>(pools(accounts).map(pool => [pool.id, { id: pool.id, provider: pool.provider, mark: pool.mark, name: pool.name, models: [] }]));
		for (const model of models) {
			if (model.route === autoRoute) continue;
			const id = model.route || model.provider;
			const group = byId.get(id) ?? { id, provider: model.provider, mark: model.provider, name: model.route ?? providerName(model.provider), models: [] };
			group.models.push(model);
			byId.set(id, group);
		}
		return [...byId.values()].sort((a, b) => a.name.localeCompare(b.name));
	});
	let marks = $derived(Object.fromEntries(groups.map(group => [group.id, group.mark])));
	let query = $derived(search.trim().toLowerCase());
	// A provider name that matches keeps its whole list.
	let shown = $derived(groups.map(group => ({ ...group, shown: !query || group.name.toLowerCase().includes(query) ? group.models : group.models.filter(m => `${m.id} ${m.name ?? ''}`.toLowerCase().includes(query)) })).filter(group => !query || group.shown.length));
	let names = $derived(new Map(models.map(model => [model.id, model.name])));
	// Every name and id its block shows, sources included.
	const autoText = (auto: AutoModel) => [auto.name, ...[`${autoRoute}/${auto.id}`, ...auto.models].flatMap(id => [id, names.get(id)])].join(' ');
	let shownAutos = $derived((autos ?? []).filter(auto => !query || autoText(auto).toLowerCase().includes(query)));
	let foldable = $derived([...shownAutos.map(auto => `${autoRoute}/${auto.id}`), ...shown.map(group => group.id)]);
	let allOpen = $derived(foldable.length > 0 && foldable.every(isOpen));
	function stored(): Record<string, boolean> {
		try { return JSON.parse(localStorage.getItem(storageKey) ?? '{}'); } catch { return {}; }
	}
	function remember() { try { localStorage.setItem(storageKey, JSON.stringify(open)); } catch { /* The open state is a comfort, not data. */ } }
	function isOpen(id: string) { return query ? !collapsedInSearch.includes(id) : open[id] ?? groups.length === 1; }
	function toggle(id: string) {
		if (query) collapsedInSearch = collapsedInSearch.includes(id) ? collapsedInSearch.filter(item => item !== id) : [...collapsedInSearch, id];
		else { open = { ...open, [id]: !isOpen(id) }; remember(); }
	}
	function toggleAll() {
		const next = !allOpen;
		if (query) collapsedInSearch = next ? [] : foldable;
		else { open = Object.fromEntries(foldable.map(id => [id, next])); remember(); }
	}
	function setShown(list: Model[]) {
		const enable = !list.every(model => model.enabled !== false);
		const ids = list.filter(model => (model.enabled !== false) !== enable).map(model => model.id);
		if (ids.length) setModels(ids, enable);
	}
</script>

<div class="page-heading">
	<div><h1>{t('nav.models')}</h1><p class="page-description">{t('models.description')}</p></div>
	<div class="heading-actions"><span class="muted small">{t('models.count', { count: models.length })}</span><button class="button" disabled={!!busy || !accounts.length} onclick={() => refreshModels()}><RefreshCw size={18} class={busy === 'models:*' ? 'spinning' : ''}/>{t('models.refreshAll')}</button></div>
</div>
<div class="section-toolbar">
	<p>{t('models.endpoint')} <span class="inline-code">/v1/models</span></p>
	<div class="toolbar-controls">
		{#if foldable.length > 1}<button class="button subtle" onclick={toggleAll}><ChevronsUpDown size={17}/>{t(allOpen ? 'models.collapseAll' : 'models.expandAll')}</button>{/if}
		<label class="search-input"><Search size={15}/><input type="search" bind:value={search} oninput={() => collapsedInSearch = []} aria-label={t('models.search')} placeholder={t('models.search')}/></label>
	</div>
</div>

{#if !groups.length}<section class="ledger"><EmptyState title={t('models.emptyTitle')} description={t('models.emptyDescription')} action={t('models.addAccount')} onclick={() => navigate('accounts')}/></section>
{:else if !foldable.length}<section class="ledger"><EmptyState title={t('models.noMatchTitle')} description={t('models.noMatchDescription')}/></section>
{:else}
	{#if autos && (shownAutos.length || !query)}<AutoModels autos={shownAutos} all={autos} {models} {marks} {busy} {isOpen} {toggle} {toggleModel} save={saveAuto} updated={autoUpdated}/>{/if}
	<div class="model-groups">
		{#each shown as group (group.id)}
			{@const enabled = group.models.filter(model => model.enabled !== false).length}
			{@const allOn = group.shown.length > 0 && group.shown.every(model => model.enabled !== false)}
			{@const someOn = group.shown.some(model => model.enabled !== false)}
			{@const listing = listings[group.id]}
			<ModelGroup id={group.id} name={group.name} mark={group.mark} label={t('models.group', { name: group.name })} count={t('models.enabledCount', { enabled, count: group.models.length })} expanded={isOpen(group.id)} toggle={() => toggle(group.id)}>
				{#snippet actions()}
					{#if listing?.stale}<span class="state-badge warning" title={t('models.staleTitle', { name: group.name })}><span class="status-pip"></span>{t('models.stale')}</span>
					{:else if listing}<span class="refreshed" title={new Date(listing.refreshed_at).toLocaleString()}>{t('models.refreshed', { age: ageLabel(listing.refreshed_at) })}</span>{/if}
					<button class="icon-button" disabled={!!busy} onclick={() => refreshModels(group.id)} title={t('models.refreshPool', { name: group.name })} aria-label={t('models.refreshPool', { name: group.name })}><RefreshCw size={18} class={busy === `models:${group.id}` || busy === 'models:*' ? 'spinning' : ''}/></button>
					<button class="switch" class:on={allOn} class:partial={someOn && !allOn} role="switch" aria-checked={allOn ? 'true' : someOn ? 'mixed' : 'false'} title={t(allOn ? 'models.disableShown' : 'models.enableShown', { name: group.name })} aria-label={t(allOn ? 'models.disableShown' : 'models.enableShown', { name: group.name })} disabled={!!busy || !group.shown.length} onclick={() => setShown(group.shown)}><span></span></button>
				{/snippet}
				{#if !group.shown.length}<p class="pool-empty">{t('models.poolEmpty')}</p>
				{:else}<div class="table-scroll"><table><thead><tr><th>{t('table.model')}</th><th class="context">{t('table.context')}</th><th class="available">{t('table.available')}</th></tr></thead><tbody>
					{#each group.shown as model (model.id)}
						<tr class:off={model.enabled === false}>
							<td><span class="model-name">{model.name ?? model.id}</span><ModelId id={model.id}/></td>
							<td class="context tabular muted">{formatCount(model.context_length ?? undefined)}</td>
							<td class="available"><button class="switch" class:on={model.enabled !== false} role="switch" aria-checked={model.enabled !== false} aria-label={t('common.enable', { name: model.name ?? model.id })} disabled={!!busy} onclick={() => toggleModel(model)}><span></span></button></td>
						</tr>
					{/each}
				</tbody></table></div>{/if}
			</ModelGroup>
		{/each}
	</div>
{/if}

<style>
	.toolbar-controls { display: flex; align-items: center; gap: 10px; }
	.model-groups { display: grid; grid-template-columns: minmax(0,1fr); gap: 14px; }
	.refreshed { color: var(--faint); font-size: 14px; white-space: nowrap; }
	.switch.partial { border-color: var(--primary); background: #5478f640; }
	.switch.partial span { transform: translateX(6.5px); background: #fff; }
	.table-scroll tbody tr:last-child td { border-bottom: 0; }
	.table-scroll td { padding: 13px 18px; }
	.table-scroll th.available, .table-scroll td.available, .table-scroll .context { width: 1%; text-align: right; white-space: nowrap; }
	.table-scroll .context { padding-right: 36px; }
	.table-scroll td.available .switch { margin-left: auto; }
	tr.off .model-name { color: var(--faint); }
	.model-name { display: block; }
	.pool-empty { margin: 0; padding: 20px 18px; color: var(--muted); font-size: 15px; }
	@media(max-width:700px) {
		.refreshed { margin-right: auto; padding-left: 10px; }
		.toolbar-controls { width: 100%; }
		.toolbar-controls .search-input { flex: 1; width: auto; }
		.table-scroll thead { display: none; }
		.table-scroll td { padding: 12px 14px; }
		.table-scroll .context { padding-right: 6px; }
	}
</style>
