<script lang="ts" generics="Item extends { id: string; name: string }">
	import type { Snippet } from 'svelte';
	import ArrowUp from '@lucide/svelte/icons/arrow-up';
	import ArrowDown from '@lucide/svelte/icons/arrow-down';
	import { t } from '$lib/i18n.svelte';
	/** A list the service goes through from the top. `label` replaces the plain name, `end` adds a control to each row. */
	let { items, busy, move, label, end }: { items: Item[]; busy: string; move: (index: number, by: number) => void; label?: Snippet<[Item]>; end?: Snippet<[Item]> } = $props();
</script>

<ol class:with-end={end}>{#each items as item, index (item.id)}<li><span class="position tabular">{index + 1}</span>{#if label}{@render label(item)}{:else}<span class="order-name">{item.name}</span>{/if}<button type="button" class="icon-button" title={t('settings.orderUp', { name: item.name })} aria-label={t('settings.orderUp', { name: item.name })} disabled={!!busy || index === 0} onclick={() => move(index, -1)}><ArrowUp size={18}/></button><button type="button" class="icon-button" title={t('settings.orderDown', { name: item.name })} aria-label={t('settings.orderDown', { name: item.name })} disabled={!!busy || index === items.length - 1} onclick={() => move(index, 1)}><ArrowDown size={18}/></button>{@render end?.(item)}</li>{/each}</ol>

<style>
	ol { margin: 0; padding: 0; list-style: none; }
	li { display: grid; grid-template-columns: 26px 1fr auto auto; align-items: center; gap: 6px; padding: 5px 8px 5px 16px; border-bottom: 1px solid var(--border); font-size: 15px; }
	.with-end li { grid-template-columns: 26px 1fr auto auto auto; }
	li:last-child { border-bottom: 0; }
	.position { color: var(--faint); }
	.order-name { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
	li :global(.icon-button:disabled) { opacity: .3; cursor: default; }
	@media(max-width:700px) { .with-end li { grid-template-columns: 20px 1fr auto auto auto; gap: 2px; padding: 5px 4px 5px 14px; } }
</style>
