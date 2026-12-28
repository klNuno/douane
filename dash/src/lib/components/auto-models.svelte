<script lang="ts">
	import Plus from '@lucide/svelte/icons/plus';
	import Pencil from '@lucide/svelte/icons/pencil';
	import Trash2 from '@lucide/svelte/icons/trash-2';
	import X from '@lucide/svelte/icons/x';
	import AutoEditor from './auto-editor.svelte';
	import Modal from './modal.svelte';
	import ModelGroup from './model-group.svelte';
	import ModelId from './model-id.svelte';
	import ModelPicker from './model-picker.svelte';
	import OrderList from './order-list.svelte';
	import ProviderMark from './provider-mark.svelte';
	import { autoRoute, formatCount, management, type AutoModel, type Model } from '$lib/management';
	import { t } from '$lib/i18n.svelte';
	/** `autos` are the ones the search keeps, `all` every one. */
	let { autos, all, models, marks, busy, isOpen, toggle, toggleModel, save, updated }: { autos: AutoModel[]; all: AutoModel[]; models: Model[]; marks: Record<string, string>; busy: string; isOpen: (id: string) => boolean; toggle: (id: string) => void; toggleModel: (model: Model) => void; save: (auto: AutoModel) => void; updated: (message: string) => Promise<unknown> } = $props();
	let editor = $state<{ auto: AutoModel | null } | null>(null);
	let adding = $state<string | null>(null);
	let deleting = $state<AutoModel | null>(null);
	let working = $state(false);
	let failure = $state('');
	let listed = $derived(new Map(models.map(model => [model.id, model])));
	// Antigravity models answer the Gemini API only, which no auto model goes through.
	let sources = $derived(models.filter(model => model.route !== autoRoute && model.provider !== 'antigravity'));
	let addingTo = $derived(all.find(auto => auto.id === adding));
	const fullId = (auto: AutoModel) => `${autoRoute}/${auto.id}`;
	const nameOf = (auto: AutoModel) => auto.name ?? listed.get(fullId(auto))?.name ?? auto.id;
	const mark = (id: string) => marks[id.split('/')[0]] ?? id.split('/')[0];
	// A hand-written file may repeat a source, a list key may not.
	const rows = (auto: AutoModel) => auto.models.map((source, index) => ({ id: auto.models.indexOf(source) === index ? source : `${source} ${index}`, index, source, name: listed.get(source)?.name ?? source }));
	function move(auto: AutoModel, index: number, by: number) {
		const next = [...auto.models];
		[next[index], next[index + by]] = [next[index + by], next[index]];
		save({ ...auto, models: next });
	}
	async function remove() {
		if (!deleting || working) return;
		working = true; failure = '';
		try { await management.deleteAutoModel(deleting.id); deleting = null; await updated(t('notice.autoDeleted')); }
		catch (error) { failure = (error as Error).message; }
		finally { working = false; }
	}
</script>

<section class="autos" aria-labelledby="autos-title">
	<div class="autos-head"><div><h2 id="autos-title">{t('auto.title')}</h2><p>{t('auto.description')}</p></div><button class="button" disabled={!!busy || !sources.length} onclick={() => editor = { auto: null }}><Plus size={18}/>{t('auto.create')}</button></div>
	{#each autos as auto (auto.id)}
		{@const name = nameOf(auto)}
		{@const model = listed.get(fullId(auto))}
		<ModelGroup id={fullId(auto)} {name} mark={autoRoute} label={fullId(auto)} count={t(auto.models.length === 1 ? 'auto.sources.one' : 'auto.sources.other', { count: auto.models.length })} expanded={isOpen(fullId(auto))} toggle={() => toggle(fullId(auto))}>
			{#snippet actions()}
				<button class="icon-button" disabled={!!busy} title={t('auto.rename', { name })} aria-label={t('auto.rename', { name })} onclick={() => editor = { auto }}><Pencil size={17}/></button>
				<button class="icon-button danger" disabled={!!busy} title={t('auto.delete', { name })} aria-label={t('auto.delete', { name })} onclick={() => { failure = ''; deleting = auto; }}><Trash2 size={18}/></button>
				<button class="switch" class:on={model && model.enabled !== false} role="switch" aria-checked={!!model && model.enabled !== false} title={model ? undefined : t('auto.noSource')} aria-label={t('common.enable', { name })} disabled={!!busy || !model} onclick={() => model && toggleModel(model)}><span></span></button>
			{/snippet}
			<p class="auto-id"><ModelId id={fullId(auto)}/>{#if model?.context_length}<span>{t('table.context')} {formatCount(model.context_length)}</span>{/if}</p>
			<OrderList items={rows(auto)} {busy} move={(index, by) => move(auto, index, by)}>
				{#snippet label(row)}
					{@const source = listed.get(row.source)}
					<span class="source" class:off={source?.enabled !== true}><ProviderMark provider={mark(row.source)} size={22}/><span class="source-text"><span>{row.name}</span>{#if row.name !== row.source}<small>{row.source}</small>{/if}{#if !source}<small title={t('auto.unlistedTitle')}>{t('auto.unlisted')}</small>{:else if source.enabled === false}<small>{t('common.disabled')}</small>{/if}</span></span>
				{/snippet}
				{#snippet end(row)}<button type="button" class="icon-button" disabled={!!busy || auto.models.length === 1} title={auto.models.length === 1 ? t('auto.last') : t('auto.remove', { name: row.name })} aria-label={t('auto.remove', { name: row.name })} onclick={() => save({ ...auto, models: auto.models.filter((_, index) => index !== row.index) })}><X size={18}/></button>{/snippet}
			</OrderList>
			<div class="auto-foot"><button class="button small" disabled={!!busy} onclick={() => adding = auto.id}><Plus size={16}/>{t('auto.add')}</button></div>
		</ModelGroup>
	{/each}
</section>

{#if editor}<AutoEditor auto={editor.auto} taken={all.map(auto => auto.id)} choices={sources} {mark} close={() => editor = null} saved={(id) => { const created = !editor?.auto; editor = null; if (created && !isOpen(`${autoRoute}/${id}`)) toggle(`${autoRoute}/${id}`); void updated(t(created ? 'notice.autoCreated' : 'notice.autoSaved')); }}/>{/if}
{#if addingTo}
	{@const auto = addingTo}
	<Modal title={t('auto.addTitle', { name: nameOf(auto) })} close={() => adding = null}>
		<ModelPicker models={sources.filter(model => !auto.models.includes(model.id))} {mark} busy={!!busy} pick={(source) => { save({ ...auto, models: [...auto.models, source] }); adding = null; }}/>
	</Modal>
{/if}
{#if deleting}
	<Modal title={t('auto.deleteTitle', { name: nameOf(deleting) })} close={() => deleting = null} locked={working}>
		<p class="dialog-text">{t('auto.deleteText', { id: fullId(deleting) })}</p>
		{#if failure}<p class="dialog-error" role="alert">{failure}</p>{/if}
		<div class="dialog-actions"><button class="button" disabled={working} onclick={() => deleting = null}>{t('common.cancel')}</button><button class="button danger" disabled={working} onclick={remove}>{t('auto.deleteButton')}</button></div>
	</Modal>
{/if}

<style>
	.autos { display: grid; grid-template-columns: minmax(0,1fr); gap: 14px; margin-bottom: 32px; }
	.autos-head { display: flex; align-items: center; justify-content: space-between; gap: 18px; }
	.autos-head p { max-width: 720px; margin: 6px 0 0; color: var(--muted); font-size: 15px; line-height: 1.5; }
	.icon-button.danger:hover { color: var(--red); }
	.auto-id { display: flex; flex-wrap: wrap; align-items: baseline; justify-content: space-between; gap: 4px 16px; margin: 0; padding: 10px 16px 12px; border-bottom: 1px solid var(--border); color: var(--muted); font-size: 14px; }
	.source { display: flex; align-items: center; gap: 12px; min-width: 0; padding: 6px 0; }
	.source-text { min-width: 0; line-height: 1.4; overflow-wrap: anywhere; }
	.source-text small { display: block; color: var(--muted); font-size: 14px; }
	.source.off { color: var(--faint); }
	.source.off small { color: var(--faint); }
	.auto-foot { padding: 10px 16px; border-top: 1px solid var(--border); }
	@media(max-width:700px) { .source { gap: 9px; } .autos-head { align-items: flex-start; flex-direction: column; gap: 14px; } }
</style>
