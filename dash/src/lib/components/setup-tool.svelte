<script lang="ts">
	import { onDestroy } from 'svelte';
	import Check from '@lucide/svelte/icons/check';
	import Copy from '@lucide/svelte/icons/copy';
	import KeyRound from '@lucide/svelte/icons/key-round';
	import Plus from '@lucide/svelte/icons/plus';
	import ClientKey from './client-key.svelte';
	import { copyText } from '$lib/clipboard';
	import { management, privateLabel, providerName, type Account, type Status, type Client, type Call } from '$lib/management';
	import { t } from '$lib/i18n.svelte';

	let { accounts, summary, calls, connect, updated, navigate }: {
		accounts: Account[]; summary: Status | null; calls: Call[];
		connect: (select: (id: string) => void) => void; updated: (id: string) => void; navigate: (target: string) => void;
	} = $props();

	const tools = ['Boite', 'Claude Code', 'OpenAI'] as const;
	type Tool = typeof tools[number];
	let tool = $state<Tool>('Boite');
	let name = $state<string>(toolName('Boite'));
	let choice = $state('');
	let saving = $state(false);
	let error = $state('');
	let copied = $state('');
	let created = $state<Client | null>(null);
	let secret = $state('');
	let models = $state<string[] | null>(null);
	let model = $state('');
	let checking = $state(false);
	let checkFailed = $state(false);
	let first = $state<Call | undefined>();
	let mounted = true;
	onDestroy(() => { mounted = false; secret = ''; });

	let eligible = $derived(accounts.filter(a => a.enabled && a.provider !== 'antigravity' && (tool !== 'Claude Code' || a.provider === 'claude')));
	let account = $derived(eligible.find(a => a.id === choice) ?? (!choice ? eligible[0] : undefined));
	let base = $derived(summary?.client_api_base_url ?? (typeof window === 'undefined' ? '' : window.location.origin + '/v1'));
	let address = $derived(tool === 'OpenAI' ? base : base.replace(/\/v1\/?$/, ''));
	let powershell = $derived(`$env:ANTHROPIC_BASE_URL = '${address.replace(/'/g, "''")}'
$env:ANTHROPIC_AUTH_TOKEN = [Net.NetworkCredential]::new('', (Read-Host 'Douane' -AsSecureString)).Password
claude`);
	$effect(() => {
		if (!first && created) {
			first = calls.findLast(c => c.client_id === created?.id && !c.is_retry && c.status >= 200 && c.status < 300 && !c.error);
		}
	});

	function toolName(value: Tool) { return value === 'OpenAI' ? t('provider.openaiCompatible') : value; }
	function choose(value: Tool) {
		name = toolName(value);
		tool = value;
		choice = copied = error = secret = '';
		first = undefined;
		checking = false;
		created = models = null;
		checkFailed = false;
	}
	async function copy(value: string) {
		try { await copyText(value); copied = value; error = ''; }
		catch { error = t('common.copyRefused'); }
	}
	async function verify() {
		checking = true;
		checkFailed = false;
		const id = created?.id;
		try {
			const list = await management.checkKey(secret);
			if (created?.id === id) { models = list.data.map(m => m.id); model = models[0] ?? ''; }
		} catch { if (created?.id === id) checkFailed = true; }
		finally { if (created?.id === id) checking = false; }
	}
	async function create(event: SubmitEvent) {
		event.preventDefault();
		if (saving || !name.trim() || !account) return;
		saving = true;
		error = '';
		try {
			const result = await management.createClient({
				name: name.trim(), access: { all: false, pools: [], accounts: [account.id] }
			});
			if (!mounted) return;
			created = result.client;
			secret = result.key ?? '';
			if (secret) void verify();
			updated(created.id);
		} catch (e) { error = (e as Error).message; }
		finally { saving = false; }
	}
</script>

{#snippet instructions()}
	<div class="copy-field">
		<code>{address}</code>
		<button class="icon-button" onclick={() => copy(address)} aria-label={t('quickstart.copyUrl')}>
			{#if copied === address}<Check size={18}/>{:else}<Copy size={18}/>{/if}
		</button>
	</div>
	{#if tool === 'Claude Code'}
		<p>{t('setup.powershell')}</p>
		<div class="copy-field">
			<code>{powershell}</code>
			<button class="icon-button" onclick={() => copy(powershell)} aria-label={t('quickstart.copyClaude')}>
				{#if copied === powershell}<Check size={18}/>{:else}<Copy size={18}/>{/if}
			</button>
		</div>
	{:else}
		<p>{t(tool === 'Boite' ? 'setup.boite' : 'setup.openai')}</p>
	{/if}
{/snippet}

{#snippet verification()}
	<div role="status">
		{#if checking}<p>{t('setup.checking')}</p>
		{:else if checkFailed}
			<p class="warning">{t('setup.failed')}</p>
			{#if secret}<button class="button small" onclick={verify}>{t('common.retry')}</button>{/if}
		{:else if models?.length}
			<p class="ok"><Check size={16}/> {t(models.length === 1 ? 'setup.verifiedOne' : 'setup.verified', { count: models.length })}</p>
			{#if tool === 'OpenAI'}
				<div class="copy-field">
					<select bind:value={model} aria-label={t('quickstart.chooseModel')}>{#each models as id}<option>{id}</option>{/each}</select>
					<button class="icon-button" aria-label={t('setup.copyModel')} onclick={() => copy(model)}>{#if copied === model}<Check size={17}/>{:else}<Copy size={17}/>{/if}</button>
				</div>
			{/if}
		{:else if models}<p class="warning">{t('setup.empty')}</p>{/if}
		<p class:ok={!!first}>{first ? t('setup.connected', { model: first.model }) : t('setup.waiting')}</p>
	</div>
{/snippet}

<div class="page-heading"><h1>{t('nav.setupTool')}</h1></div>
<div class="guide">
	<div class="tools" role="group" aria-label={t('quickstart.chooseTool')}>
		{#each tools as item}
			<button disabled={saving} aria-pressed={tool === item} onclick={() => tool !== item && choose(item)}>{toolName(item)}</button>
		{/each}
	</div>
	{#if !created}
		<form onsubmit={create}>
			<h2>{t('setup.access')}</h2>
			{#if eligible.length}
				<div class="fields">
					<label>{t('setup.account')}
						<select value={account?.id ?? ''} onchange={event => choice = event.currentTarget.value} disabled={saving}>
							{#if !account}<option value="" disabled>{t('setup.account')}</option>{/if}
							{#each eligible as a}
								<option value={a.id}>{providerName(a.provider)} · {privateLabel(a.name)}</option>
							{/each}
						</select>
					</label>
					<label>{t('clients.name')}<input bind:value={name} maxlength="64" required disabled={saving} autocomplete="off"/></label>
				</div>
				<p>{t('setup.scope')}</p>
				<div class="actions">
					<button class="button primary" disabled={!account || !name.trim() || saving}><KeyRound size={17}/>{t('setup.create')}</button>
					<button type="button" class="button subtle" disabled={saving} onclick={() => connect(id => choice = id)}><Plus size={16}/>{t('common.connectAccount')}</button>
				</div>
			{:else}
				<p>{t(tool === 'Claude Code' ? 'setup.needClaude' : 'setup.needAccount')}</p>
				<button type="button" class="button primary" onclick={() => connect(id => choice = id)}><Plus size={17}/>{t('common.connectAccount')}</button>
			{/if}
		</form>
	{:else}
		<section>
			<h2>{created.name}</h2>
			{@render verification()}
			<div class="actions">
				<button class="button" onclick={() => navigate('clients')}>{t('nav.clients')}</button>
				<button class="button subtle" onclick={() => choose(tool)}>{t('setup.another')}</button>
			</div>
		</section>
	{/if}
	<section>
		<h2>{t('quickstart.baseUrl')}</h2>
		{@render instructions()}
		{#if tool === 'OpenAI' && !models?.length}<button class="button" onclick={() => navigate('models')}>{t('quickstart.chooseModel')}</button>{/if}
	</section>
	{#if error}<p class="dialog-error" role="alert">{error}</p>{/if}
</div>
{#if secret && created}
	<ClientKey name={created.name} key={secret} close={() => secret = ''}>
		{@render instructions()}
		{@render verification()}
		{#if error}<p class="dialog-error" role="alert">{error}</p>{/if}
	</ClientKey>
{/if}

<style>
	.guide { max-width: 720px; }
	.tools { display: flex; padding: 4px; background: var(--sidebar); border-radius: 12px; border: 1px solid var(--border); }
	.tools button { flex: 1; background: transparent; padding: 8px; min-height: 42px; border: none; border-radius: 8px; font-weight: 600; color: var(--muted); }
	.tools button[aria-pressed=true] { background: var(--surface-raised); color: var(--text); }
	.tools button:hover { color: var(--text); }
	form, section { padding: 26px 0; border-bottom: 1px solid var(--border); }
	h2 { margin: 0 0 16px; font-size: 19px; }
	.fields { display: grid; grid-template-columns: 1.4fr 1fr; gap: 16px; }
	label { display: grid; gap: 8px; min-width: 0; color: var(--muted); font-size: 15px; }
	.actions { display: flex; flex-wrap: wrap; gap: 12px; }
	p { margin: 12px 0 16px; color: var(--muted); line-height: 1.5; font-size: 15px; }
	.copy-field { display: flex; gap: 8px; align-items: center; border: 1px solid var(--border); background: var(--background); border-radius: 10px; padding: 6px 10px 6px 14px; }
	.copy-field select, code { flex: 1; min-width: 0; overflow-wrap: anywhere; white-space: pre-wrap; font-size: 15px; line-height: 1.6; }
	.ok { color: var(--green); display: flex; align-items: center; gap: 6px; }
	.warning { color: var(--yellow); }
	@media(max-width:600px) {
		.fields { grid-template-columns: minmax(0,1fr); }
		.tools button { font-size: 14px; padding: 6px 4px; overflow-wrap: anywhere; }
		.actions button { flex: 1 1 100%; }
	}
</style>
