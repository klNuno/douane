<script lang="ts">
	import Search from '@lucide/svelte/icons/search';
	import ProviderMark from './provider-mark.svelte';
	import type { Model } from '$lib/management';
	import { t } from '$lib/i18n.svelte';
	/** Picks one of the listed models, by name, id or source. */
	let { models, mark, busy = false, chosen = '', pick }: { models: Model[]; mark: (id: string) => string; busy?: boolean; chosen?: string; pick: (id: string) => void } = $props();
	let search = $state('');
	let query = $derived(search.trim().toLowerCase());
	let shown = $derived(models.filter(model => !query || `${model.id} ${model.name ?? ''}`.toLowerCase().includes(query)));
</script>

<label class="search-input"><Search size={15}/><input type="search" bind:value={search} aria-label={t('models.search')} placeholder={t('models.search')} onkeydown={(event) => { if (event.key === 'Enter') event.preventDefault(); }}/></label>
<div class="choices">
	{#each shown as model (model.id)}
		<button type="button" class="choice" class:chosen={chosen === model.id} aria-pressed={chosen === model.id} disabled={busy} onclick={() => pick(model.id)}><ProviderMark provider={mark(model.id)} size={20}/><span class="choice-text"><span>{model.name ?? model.id}</span><small>{model.id}</small></span>{#if model.enabled === false}<span class="muted small">{t('common.disabled')}</span>{/if}</button>
	{:else}<p class="muted small">{t('models.noMatchTitle')}</p>{/each}
</div>

<style>
	.search-input { width: 100%; background: var(--background); }
	.choices { height: min(300px,40dvh); margin-top: 10px; overflow-y: auto; border: 1px solid var(--border); border-radius: 11px; background: var(--background); }
	.choice { display: flex; align-items: center; gap: 12px; width: 100%; padding: 10px 14px; border: 0; border-bottom: 1px solid var(--border); background: transparent; text-align: left; font-size: 15px; }
	.choice:last-child { border-bottom: 0; }
	.choice:hover { background: var(--surface-hover); }
	.choice.chosen { background: #5478f622; }
	.choice-text { flex: 1; min-width: 0; overflow-wrap: anywhere; }
	.choice-text small { display: block; margin-top: 2px; color: var(--muted); font-size: 14px; }
	p { margin: 0; padding: 16px 14px; }
</style>
