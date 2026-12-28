<script lang="ts">
	import type { Snippet } from 'svelte';
	import { slide } from 'svelte/transition';
	import ChevronRight from '@lucide/svelte/icons/chevron-right';
	import ProviderMark from './provider-mark.svelte';
	/** One folded block of the Models page. */
	let { id, name, mark, count, label, expanded, toggle, actions, children }: { id: string; name: string; mark: string; count: string; label: string; expanded: boolean; toggle: () => void; actions: Snippet; children: Snippet } = $props();
</script>

<section class="model-group" class:open={expanded} aria-label={label}>
	<header class="group-head">
		<button class="group-toggle" aria-expanded={expanded} aria-controls="models-{id}" onclick={toggle}>
			<ChevronRight size={18} class="chevron"/>
			<ProviderMark provider={mark} size={26}/>
			<h2>{name}</h2>
			<span class="group-count">{count}</span>
		</button>
		<div class="group-actions">{@render actions()}</div>
	</header>
	{#if expanded}<div id="models-{id}" transition:slide={{ duration: 180 }}>{@render children()}</div>{/if}
</section>

<style>
	.model-group { overflow: clip; border: 1px solid var(--border); border-radius: 13px; background: var(--surface); transition: border-color 160ms; }
	.model-group.open { border-color: #34466a; }
	/* The heading stays in view while a long list scrolls under it. */
	.group-head { position: sticky; top: 0; z-index: 2; display: flex; align-items: center; gap: 10px; padding: 8px 14px 8px 8px; border-radius: 13px; background: var(--surface); }
	.group-toggle { display: flex; flex: 1; align-items: center; gap: 12px; min-width: 0; padding: 9px 10px; border: 0; border-radius: 9px; background: transparent; color: inherit; text-align: left; cursor: pointer; }
	.group-toggle:hover { background: var(--surface-hover); }
	.group-toggle :global(.chevron) { flex-shrink: 0; color: var(--faint); transition: transform 180ms ease; }
	.open .group-toggle :global(.chevron) { transform: rotate(90deg); color: var(--blue); }
	.group-toggle h2 { overflow: hidden; margin: 0; font-family: var(--font-display); font-size: 20px; font-weight: 600; letter-spacing: -.02em; text-overflow: ellipsis; white-space: nowrap; }
	.group-count { margin-left: auto; padding-left: 12px; color: var(--muted); font-size: 15px; font-variant-numeric: tabular-nums; white-space: nowrap; }
	.group-actions { display: flex; align-items: center; gap: 6px; }
	.group-actions :global(.switch) { margin-left: 6px; }
	.open .group-head { border-bottom: 1px solid var(--border); border-radius: 13px 13px 0 0; }
	@media(max-width:700px) {
		.group-head { flex-wrap: wrap; padding: 6px 10px 8px 6px; gap: 4px; }
		.group-toggle { flex-basis: 100%; }
		.group-actions { width: 100%; justify-content: flex-end; }
		.group-actions :global(.state-badge) { margin-right: auto; margin-left: 10px; }
	}
</style>
