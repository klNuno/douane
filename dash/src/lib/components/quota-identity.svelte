<script lang="ts">
	import RotateCcw from '@lucide/svelte/icons/rotate-ccw';
	import Sun from '@lucide/svelte/icons/sun';
	import ProviderMark from './provider-mark.svelte';
	import type { QuotaIdentity } from '$lib/management';
	import { logoFromFile } from '$lib/logo-file';
	import { t } from '$lib/i18n.svelte';
	/** The name and logo a pool has in Boite, where its owner wants others than the default ones. */
	let { id, mark, saved, busy, save }: { id: string; mark: string; saved: QuotaIdentity | undefined; busy: string; save: (identity: QuotaIdentity) => Promise<boolean> } = $props();
	let logo = $derived(saved?.logo ?? null);
	let unreadable = $state(false);
	async function rename(input: HTMLInputElement) {
		const name = input.value.trim();
		if (name !== (saved?.name ?? '')) await save({ name: name || null, logo });
		input.value = saved?.name ?? '';
	}
	async function choose(input: HTMLInputElement, background: 'dark' | 'light') {
		const file = input.files?.[0];
		input.value = '';
		if (!file) return;
		unreadable = false;
		let image: string;
		try { image = await logoFromFile(file); } catch { unreadable = true; return; }
		await save({ name: saved?.name ?? null, logo: background === 'light' && logo ? { ...logo, light: image } : { dark: image } });
	}
</script>

<div class="quota-identity">
	<label class="logo" title={t('quotas.logo')}><input class="file" type="file" accept="image/*" aria-label={t('quotas.logo')} disabled={!!busy} onchange={(event) => choose(event.currentTarget, 'dark')}/>{#if logo}<img src={logo.dark} alt=""/>{:else}<ProviderMark provider={mark} size={22}/>{/if}</label>
	{#if logo}<label class="logo light" title={t('quotas.logoLight')}><input class="file" type="file" accept="image/*" aria-label={t('quotas.logoLight')} disabled={!!busy} onchange={(event) => choose(event.currentTarget, 'light')}/>{#if logo.light}<img src={logo.light} alt=""/>{:else}<Sun size={18}/>{/if}</label>{/if}
	<input class="name" id="quota-name-{id}" value={saved?.name ?? ''} maxlength="80" placeholder={t('quotas.nameDefault')} aria-label={t('quotas.name')} title={t('quotas.name')} disabled={!!busy} onchange={(event) => rename(event.currentTarget)}/>
	{#if saved}<button class="button small" disabled={!!busy} onclick={() => save({})}><RotateCcw size={16}/>{t('quotas.identityReset')}</button>{/if}
	{#if unreadable}<p class="inline-error" role="alert">{t('quotas.logoUnreadable')}</p>{/if}
</div>

<style>
	.quota-identity { display: flex; align-items: center; flex-wrap: wrap; gap: 10px; padding: 8px 0; }
	.logo { position: relative; display: grid; place-items: center; width: 40px; height: 40px; flex: none; border: 1px solid var(--border); border-radius: 10px; cursor: pointer; }
	.logo:hover, .logo:focus-within { border-color: var(--primary); }
	.logo.light { background: #fff; color: #5d6472; }
	.logo img { display: block; width: 22px; height: 22px; object-fit: contain; }
	.file { position: absolute; inset: 0; width: 100%; height: 100%; min-height: 0; padding: 0; opacity: 0; cursor: pointer; }
	.name { flex: 1; min-width: 160px; max-width: 320px; height: 40px; border-radius: 10px; }
	.button { height: 40px; }
	.inline-error { flex-basis: 100%; margin: 0; }
</style>
