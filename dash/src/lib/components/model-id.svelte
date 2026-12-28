<script lang="ts">
	import Copy from '@lucide/svelte/icons/copy';
	import Check from '@lucide/svelte/icons/check';
	import { copyText } from '$lib/clipboard';
	import { t } from '$lib/i18n.svelte';
	let { id }: { id: string } = $props();
	let copied = $state(false);
	let timer: ReturnType<typeof setTimeout> | undefined;
	async function copy() {
		clearTimeout(timer);
		try { await copyText(id); copied = true; timer = setTimeout(() => copied = false, 1500); } catch { copied = false; }
	}
</script>

<button class="model-id" onclick={copy} title={t('models.copyId', { id })} aria-label={t('models.copyId', { id })}>{id}{#if copied}<Check size={14}/>{:else}<Copy size={14}/>{/if}</button>

<style>
	.model-id { display: inline-flex; align-items: center; gap: 7px; max-width: 100%; margin-top: 3px; padding: 0; border: 0; background: transparent; color: var(--muted); font-family: var(--account-font); font-size: 14px; text-align: left; overflow-wrap: anywhere; cursor: copy; }
	.model-id :global(svg) { flex-shrink: 0; opacity: 0; transition: opacity 120ms; }
	.model-id:hover { color: var(--text); }
	.model-id:hover :global(svg), .model-id:focus-visible :global(svg) { opacity: 1; }
	@media(max-width:700px) { .model-id { font-size: 13px; } }
</style>
