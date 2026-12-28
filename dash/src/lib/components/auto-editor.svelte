<script lang="ts">
	import { untrack } from 'svelte';
	import Modal from './modal.svelte';
	import ModelPicker from './model-picker.svelte';
	import { autoIdOf, autoRoute, management, type AutoModel, type Model } from '$lib/management';
	import { t } from '$lib/i18n.svelte';
	/** Creates an auto model from its first source, or renames an existing one. */
	let { auto, taken, choices, mark, close, saved }: { auto: AutoModel | null; taken: string[]; choices: Model[]; mark: (id: string) => string; close: () => void; saved: (id: string) => void } = $props();
	// The draft starts from the auto model as it was when the dialog opened; refreshes do not reset it.
	const initial = untrack(() => $state.snapshot(auto));
	let name = $state(initial?.name ?? '');
	let typedId = $state<string | null>(null);
	let first = $state('');
	let saving = $state(false);
	let failure = $state('');
	let id = $derived(initial?.id ?? typedId ?? autoIdOf(name));
	async function submit(event: SubmitEvent) {
		event.preventDefault();
		if (saving) return;
		failure = '';
		const target = id.trim();
		// Saving replaces, so a new one must not take the id of another.
		if (!initial && taken.includes(target)) { failure = t('auto.exists', { id: `${autoRoute}/${target}` }); return; }
		saving = true;
		try { await management.saveAutoModel({ id: target, name: name.trim() || null, models: initial?.models ?? [first] }); saved(target); }
		catch (error) { failure = (error as Error).message; }
		finally { saving = false; }
	}
</script>

<Modal title={initial ? t('auto.renameTitle', { id: `${autoRoute}/${initial.id}` }) : t('auto.create')} {close} locked={saving}>
	<form onsubmit={submit} oninput={() => failure = ''}>
		<label class="field"><span>{t('auto.name')}</span><input bind:value={name} required={!initial} maxlength="80" autocomplete="off"/></label>
		{#if !initial}
			<label class="field"><span>{t('auto.id')}</span><span class="id-input"><span>{autoRoute}/</span><input bind:value={() => id, value => typedId = value} required maxlength="80" pattern="[^\/\s]+" autocomplete="off" spellcheck="false"/></span></label>
			<div class="field"><span>{t('auto.first')}</span><div><ModelPicker models={choices} {mark} busy={saving} chosen={first} pick={(source) => first = source}/></div></div>
		{/if}
		{#if failure}<p class="dialog-error" role="alert">{failure}</p>{/if}
		<div class="dialog-actions"><button type="button" class="button" disabled={saving} onclick={close}>{t('common.cancel')}</button><button class="button primary" disabled={saving || (!initial && (!id.trim() || !first))}>{t(initial ? 'common.save' : 'auto.createButton')}</button></div>
	</form>
</Modal>

<style>
	form { display: grid; gap: 18px; }
	form .dialog-error, form :global(.dialog-actions) { margin-top: 0; }
	.field { display: grid; gap: 7px; font-size: 15px; color: var(--muted); }
	.field input { width: 100%; }
	.id-input { display: flex; align-items: center; gap: 8px; }
	.field>div { color: var(--text); }
</style>
