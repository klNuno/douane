<script lang="ts">
	import SlidersHorizontal from '@lucide/svelte/icons/sliders-horizontal';
	import Star from '@lucide/svelte/icons/star';
	import ProviderMark from './provider-mark.svelte';
	import QuotaIdentityEditor from './quota-identity.svelte';
	import { providerName, privateLabel, quotaLines, usageLabel, type Pool, type Quota, type Settings, type QuotaDisplay, type QuotaIdentity, type QuotaWindowChoice } from '$lib/management';
	import { t } from '$lib/i18n.svelte';
	/** `pools`: the provider itself, or one per route for custom endpoints, which have no average. */
	let { provider, pools, quotas, settings, busy, setQuotaDisplay, setQuotaWindows, setQuotaIdentity }: { provider: string; pools: Pool[]; quotas: Quota[]; settings: Settings | null; busy: string; setQuotaDisplay: (provider: string, display: QuotaDisplay) => Promise<void>; setQuotaWindows: (pool: string, choice: QuotaWindowChoice) => Promise<void>; setQuotaIdentity: (pool: string, identity: QuotaIdentity) => Promise<boolean> } = $props();
	let open = $state(false);
	let routes = $derived(provider === 'openai_compatible');
	function display(id: string): QuotaDisplay { return settings?.quota_display?.[id] ?? 'accounts'; }
	async function chooseDisplay(id: string, select: HTMLSelectElement) { await setQuotaDisplay(id, select.value as QuotaDisplay); select.value = display(id); }
	function choice(id: string) { const saved = settings?.quota_windows?.[id]; const primary = saved?.primary ?? null; return { hidden: (saved?.hidden ?? []).filter(w => w !== primary), primary }; }
	function toggleShown(id: string, line: string) { const current = choice(id); const hidden = current.hidden.includes(line) ? current.hidden.filter(w => w !== line) : [...current.hidden, line]; return setQuotaWindows(id, { ...current, hidden }); }
	function choosePrimary(id: string, window: string | null) { const current = choice(id); return setQuotaWindows(id, { hidden: current.hidden.filter(w => w !== window), primary: window }); }
</script>

<div class="client-quota-settings">{#if settings}{#if !routes}<label class="display-choice" title={t('quotas.displayTitle', { provider: providerName(provider) })}><span>{t('quotas.displayLabel')}</span><select value={display(provider)} disabled={!!busy} onchange={(event) => chooseDisplay(provider, event.currentTarget)}><option value="accounts">{t('quotas.perAccount')}</option><option value="average">{t('quotas.average')}</option></select></label>{/if}<button class="button small windows-toggle" aria-expanded={open} aria-controls="windows-{provider}" title={t('quotas.windowsTitle', { provider: providerName(provider) })} onclick={() => open = !open}><SlidersHorizontal size={16}/>{t('quotas.windows')}</button>{/if}</div>
{#if settings && open}
	<div class="window-choices" id="windows-{provider}" role="group" aria-label={t('quotas.windowsLabel', { provider: providerName(provider) })}>
		{#each pools as pool (pool.id)}
			{@const current = choice(pool.id)}
			{@const lines = quotaLines(pool.accounts, quotas)}
			{#if routes}<h3 class="route-name"><ProviderMark provider={pool.mark} size={18}/>{privateLabel(pool.name)}</h3>{/if}
			<QuotaIdentityEditor id={pool.id} mark={pool.mark} saved={settings.quota_identity?.[pool.id]} {busy} save={(identity) => setQuotaIdentity(pool.id, identity)}/>
			{#each lines as line (line.id)}
				{@const primary = current.primary === line.id}
				{@const shown = primary || !current.hidden.includes(line.id)}
				<div class="window-choice" class:hidden-window={!shown}>
					<span class="window-name">{usageLabel(line.label)}</span>
					{#if line.window || primary}<button class="primary-choice" class:on={primary} aria-pressed={primary} disabled={!!busy} onclick={() => choosePrimary(pool.id, primary ? null : line.id)}><Star size={16}/>{t(primary ? 'quotas.primary' : 'quotas.makePrimary')}</button>{/if}
					<button class="switch" class:on={shown} role="switch" aria-checked={shown} aria-label={t('quotas.showWindow', { label: usageLabel(line.label) })} disabled={!!busy || primary} onclick={() => toggleShown(pool.id, line.id)}><span></span></button>
				</div>
			{:else}<p class="quota-unavailable">{t('quotas.noWindow')}</p>{/each}
			{#if !routes && !current.primary && lines.some(line => line.window)}<p class="window-default">{t('quotas.defaultWindow')}</p>{/if}
		{/each}
	</div>
{/if}

<style>
	.display-choice { display: flex; align-items: center; gap: 10px; font-size: 14px; color: var(--muted); }
	.display-choice select { background: var(--surface); font-size: 14px; max-width: 210px; height: 40px; border-radius: 10px; }
	.windows-toggle { height: 40px; padding: 0 12px; font-size: 14px; }
	.windows-toggle[aria-expanded='true'] { border-color: var(--primary); color: var(--text); }
	.window-choices { display: grid; gap: 4px; margin: 0 0 14px; padding: 10px 16px; border: 1px solid var(--border); border-radius: 12px; background: var(--surface); }
	.window-choice { display: flex; align-items: center; gap: 14px; min-height: 48px; }
	.window-choice { border-top: 1px solid var(--border); }
	.route-name { display: flex; align-items: center; gap: 9px; margin: 14px 0 0; font-size: 15px; font-weight: 600; }
	.route-name:first-child { margin-top: 4px; }
	.window-name { flex: 1; min-width: 0; font-size: 16px; }
	.hidden-window .window-name { color: var(--muted); }
	.primary-choice { display: inline-flex; align-items: center; gap: 7px; min-height: 36px; padding: 0 11px; border: 1px solid transparent; border-radius: 9px; background: transparent; color: var(--muted); font-size: 15px; }
	.primary-choice:hover:not(:disabled) { border-color: var(--border); color: var(--text); }
	.primary-choice.on { border-color: var(--primary); color: var(--text); }
	.primary-choice.on :global(svg) { color: var(--primary); fill: var(--primary); }
	.window-default { margin: 6px 0 4px; font-size: 15px; color: var(--muted); }

	.client-quota-settings { display: flex; gap: 8px; align-items: center; flex-wrap: wrap; }
	.window-choices { flex-basis: 100%; margin: 12px 0 0; }
	@media(max-width:650px) { .client-quota-settings { width: 100%; align-items: flex-end; }.display-choice { flex: 1; min-width: 0; flex-wrap: wrap; gap: 6px; }.display-choice span { font-size: 13px; }.display-choice select { width: 100%; max-width: none; }.window-choice { flex-wrap: wrap; gap: 8px; padding: 8px 0; }.window-name { flex-basis: 100%; }.window-name:has(+.switch) { flex-basis: 0; }.window-choice .switch { margin-left: auto; } }
</style>
