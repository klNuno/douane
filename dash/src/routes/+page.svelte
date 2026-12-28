<script lang="ts">
	import { onMount } from 'svelte';
	import Gauge from '@lucide/svelte/icons/gauge';
	import LayoutDashboard from '@lucide/svelte/icons/layout-dashboard';
	import Users from '@lucide/svelte/icons/users';
	import KeyRound from '@lucide/svelte/icons/key-round';
	import Boxes from '@lucide/svelte/icons/boxes';
	import Activity from '@lucide/svelte/icons/activity';
	import Settings2 from '@lucide/svelte/icons/settings-2';
	import Rocket from '@lucide/svelte/icons/rocket';
	import RefreshCw from '@lucide/svelte/icons/refresh-cw';
	import Menu from '@lucide/svelte/icons/menu';
	import X from '@lucide/svelte/icons/x';
	import QuotasView from '$lib/components/quotas-view.svelte';
	import AccountsView from '$lib/components/accounts-view.svelte';
	import ClientsView from '$lib/components/clients-view.svelte';
	import SetupTool from '$lib/components/setup-tool.svelte';
	import DataViews from '$lib/components/data-views.svelte';
	import ModelsView from '$lib/components/models-view.svelte';
	import SettingsView from '$lib/components/settings-view.svelte';
	import ConnectDialog from '$lib/components/connect-dialog.svelte';
	import RiskNotice from '$lib/components/risk-notice.svelte';
	import { acceptRisk, riskAccepted } from '$lib/risk';
	import DouaneMark from '$lib/components/douane-mark.svelte';
	import { management, formatDate, importErrors, type Account, type Quota, type Provider, type AutoModel, type Model, type ModelListing, type Call, type HistoryFilter, type Status, type Settings, type QuotaDisplay, type QuotaIdentity, type QuotaWindowChoice, type ReserveWindow, type EndpointPatch, type ClientsReport } from '$lib/management';
	import LanguageSetting from '$lib/components/language-setting.svelte';
	import { t, type StringKey } from '$lib/i18n.svelte';
	const groups: { label: StringKey; items: { id: string; label: StringKey; icon: typeof Gauge }[] }[] = [
		{ label:'nav.subscriptions', items:[{ id:'quotas',label:'nav.quotas',icon:Gauge },{ id:'overview',label:'nav.overview',icon:LayoutDashboard },{ id:'accounts',label:'nav.accounts',icon:Users },{ id:'clients',label:'nav.clients',icon:KeyRound },{ id:'models',label:'nav.models',icon:Boxes }] },
		{ label:'nav.service',items:[{ id:'activity',label:'nav.activity',icon:Activity },{ id:'settings',label:'nav.settings',icon:Settings2 },{ id:'quickstart',label:'nav.setupTool',icon:Rocket }] }
	];
	const mobileItems = groups.flatMap(group => group.items).filter(item => ['quotas','accounts','activity','settings'].includes(item.id));
	const hiddenAccountPrefix = 'douane.hiddenAccount.';
	let screen = $state('quotas');
	let mobileOpen = $state(false);
	let connectOpen = $state(false);
	let selectConnected: ((id: string) => void) | undefined;
	let setupClient = $state('');
	function watchClient(id: string) {
		setupClient = id;
		calls = [];
		loadingRequest = null;
		void load(true);
	}
	let riskOpen = $state(false);
	let accounts = $state.raw<Account[]>([]);
	let hiddenAccountIds = $state.raw<ReadonlySet<string>>(new Set());
	let quotas = $state.raw<Quota[]>([]);
	let providers = $state.raw<Provider[]>([]);
	let models = $state.raw<Model[]>([]);
	let autos = $state.raw<AutoModel[]>();
	let modelListings = $state.raw<Record<string, ModelListing>>({});
	let calls = $state.raw<Call[]>([]);
	let summary = $state.raw<Status | null>(null);
	let settings = $state.raw<Settings | null>(null);
	let clients = $state.raw<ClientsReport | null>(null);
	let loading = $state(true);
	let busy = $state('');
	let failure = $state('');
	let notice = $state('');
	let pageTitle = $derived(t(groups.flatMap(g => g.items).find(item => item.id === screen)?.label ?? 'nav.quotas'));
	let filter = $state<HistoryFilter>({});
	let nextPage = $state<number | null>(null);
	function changeFilter(query: HistoryFilter) {
		filter = query;
		calls = [];
		nextPage = null;
		loadingRequest = null;
		void load(true);
	}
	let lastQuotas = $state<string | null>(null);
	let errors = $state<Record<string, string>>({});
	let loadingRequest: Promise<void> | null = null;
	let loadingScreen = '';
	const screens: Record<string, string[]> = {
		quotas: ['accounts', 'quotas', 'providers', 'settings'],
		accounts: ['accounts', 'quotas', 'providers', 'settings'],
		clients: ['accounts', 'clients'],
		settings: ['accounts', 'settings', 'quotas', 'providers', 'clients'],
		models: ['accounts', 'models', 'autos'],
		overview: ['summary', 'calls'],
		activity: ['accounts', 'clients', 'calls', 'summary'],
		quickstart: ['accounts', 'summary', 'providers', 'calls']
	};
	let warnings = $derived([...new Set(screens[screen].flatMap(key => {
		const message = errors[key];
		if (!message) return [];
		return [key === 'quotas' && lastQuotas ? t('page.stale', { time: formatDate(lastQuotas) }) + ' ' + message : message];
	}))].join(' '));
	async function load(silent = false) {
		if (loadingRequest && loadingScreen === screen) return loadingRequest;
		loadingScreen = screen;
		if (!silent) loading = true;
		// Commit independent responses as they arrive. Navigation invalidates older reads.
		const read = async <T,>(key: string, fetch: () => Promise<T>, apply: (data: T) => void) => {
			if (!screens[screen].includes(key) || (key === 'calls' && screen === 'quickstart' && !setupClient)) return;
			try {
				const result = await fetch();
				if (loadingRequest !== current) return;
				apply(result);
				delete errors[key];
			} catch (error) {
				if (loadingRequest !== current) return;
				errors[key] = (error as Error).message;
				if (key === 'summary') summary = null;
			}
		};
		const current: Promise<void> = Promise.all([
			read('accounts', management.accounts, data => accounts = data.accounts),
			read('quotas', management.quotas, data => { quotas = data.quotas; lastQuotas = new Date().toISOString(); }),
			read('providers', management.providers, data => providers = data.providers),
			read('models', management.models, data => { models = data.models; modelListings = data.listings ?? {}; }),
			read('autos', management.autoModels, data => autos = data.auto_models),
			read('calls', () => management.requests(screen === 'activity' ? filter : { client: setupClient }), data => {
				calls = data.calls;
				nextPage = data.next;
			}),
			read('summary', management.status, data => summary = data),
			read('settings', management.settings, data => settings = data),
			read('clients', management.clients, data => clients = data)
		]).then(() => {});
		loadingRequest = current;
		try { await current; }
		finally { if (loadingRequest === current) { loading = false; loadingRequest = null; } }
	}
	function navigate(next: string, client = '') {
		if (next === 'activity') {
			filter = { client };
			nextPage = null;
			calls = [];
			loadingRequest = null;
		}
		if (next !== 'quickstart') setupClient = '';
		if (next !== screen && next === 'overview') calls = [];
		screen = next;
		mobileOpen = false;
		failure = notice = '';
		location.hash = next;
		window.scrollTo(0,0);
		void load(true);
	}
	function hashChange() {
		const hash = location.hash.slice(1);
		if (hash !== screen && groups.flatMap(g => g.items).some(item => item.id === hash)) navigate(hash);
	}
	function readHiddenAccounts() {
		const ids = new Set<string>();
		try {
			for (let index = 0; index < localStorage.length; index++) {
				const key = localStorage.key(index);
				if (key?.startsWith(hiddenAccountPrefix)) ids.add(key.slice(hiddenAccountPrefix.length));
			}
		} catch { /* The preference still works in memory if storage is unavailable. */ }
		return ids;
	}
	function syncHiddenAccounts(event: StorageEvent) {
		if (event.key === null || event.key.startsWith(hiddenAccountPrefix)) hiddenAccountIds = readHiddenAccounts();
	}
	function toggleAccountVisibility(id: string) {
		const next = new Set(hiddenAccountIds);
		const wasHidden = next.delete(id);
		if (!wasHidden) next.add(id);
		hiddenAccountIds = next;
		try {
			const key = hiddenAccountPrefix + id;
			if (wasHidden) localStorage.removeItem(key); else localStorage.setItem(key, '1');
		}
		catch { /* Keep this tab's choice when storage is unavailable. */ }
		notice = t(wasHidden ? 'notice.accountShown' : 'notice.accountHidden');
	}
	async function mutate(name: string, action: () => Promise<unknown>, message = '') {
		if (busy) return false; busy = name; failure = ''; notice = '';
		try { await action(); loadingRequest = null; await load(true); notice = message; return true; }
		catch (error) { failure = (error as Error).message; return false; }
		finally { busy = ''; }
	}
	function refresh(id?: string) { return mutate('quotas', () => management.refreshQuotas(id)); }
	async function setQuotaDisplay(provider: string, display: QuotaDisplay) {
		const next = { ...settings?.quota_display };
		if (display === 'average') next[provider] = display; else delete next[provider];
		await mutate('settings', () => management.settingsSave({ quota_display: next }), t('notice.displaySaved'));
	}
	async function setQuotaWindows(provider: string, choice: QuotaWindowChoice) {
		const next = { ...settings?.quota_windows };
		if (choice.hidden?.length || choice.primary) next[provider] = { hidden: choice.hidden ?? [], primary: choice.primary ?? null }; else delete next[provider];
		await mutate('settings', () => management.settingsSave({ quota_windows: next }), t('notice.windowsSaved'));
	}
	function setQuotaIdentity(pool: string, identity: QuotaIdentity) {
		const next = { ...settings?.quota_identity };
		if (identity.name || identity.logo) next[pool] = identity; else delete next[pool];
		return mutate('settings', () => management.settingsSave({ quota_identity: next }), t('notice.identitySaved'));
	}
	async function rename(account: Account, name: string) {
		if (busy) throw new Error(t('notice.busy'));
		busy = 'rename';
		try { const result = await management.renameAccount(account.id, name); accounts = accounts.map(item => item.id === account.id ? result.account : item); }
		finally { busy = ''; }
	}
	function updateEndpoint(account: Account, patch: EndpointPatch) {
		return mutate('endpoint', () => management.updateEndpoint(account.id, patch), t('notice.endpointSaved'));
	}
	function setReserve(account: Account, reserve: number | null, windows: ReserveWindow[]) {
		return mutate('reserve', () => management.setAccountReserve(account.id, reserve, windows), t(reserve == null ? 'notice.reserveRemoved' : 'notice.reserveSaved'));
	}
	async function importFiles(files: FileList) {
		const selected = Array.from(files);
		await mutate('import',async () => {
			const contents = await Promise.all(selected.map(async file => { if (file.size > 2*1024*1024) throw new Error(t('notice.fileTooLarge', { name: file.name })); try { return { name:file.name,content:JSON.parse(await file.text()) }; } catch { throw new Error(t('notice.invalidJson', { name: file.name })); } }));
			const result = await management.importAccounts(contents);
			if (result.errors?.length) { await load(true); throw new Error(t('notice.partialImport', { count: result.imported, errors: importErrors(result.errors) })); }
			if (!result.imported) throw new Error(t('notice.nothingImported'));
		},t('notice.imported'));
	}
	async function restoreBackup(bundle: unknown, applySettings: boolean) {
		let restored = 0;
		const done = await mutate('restore', async () => {
			const result = await management.restore(bundle, applySettings);
			restored = result.restored;
			if (result.errors?.length) { await load(true); throw new Error(t('notice.partialRestore', { count: result.restored, errors: importErrors(result.errors) })); }
		});
		if (done) notice = t(restored === 1 ? 'notice.restored.one' : 'notice.restored.other', { count: restored });
		return done;
	}
	onMount(() => { hiddenAccountIds = readHiddenAccounts(); riskOpen = !riskAccepted(); hashChange(); void load(); const timer = setInterval(() => { if (!document.hidden && !busy) void load(true); },15_000); return () => clearInterval(timer); });
</script>

<svelte:head><title>{pageTitle} · douane</title><meta name="description" content={t('page.description')}/></svelte:head>
<svelte:window onhashchange={hashChange} onstorage={syncHiddenAccounts} onkeydown={(event) => { if (event.key === 'Escape') mobileOpen = false; }}/>
<svelte:document onvisibilitychange={() => { if (!document.hidden && !busy) void load(true); }}/>

<div class="app-shell">
	{#if mobileOpen}<button class="nav-backdrop" aria-label={t('nav.closeMenu')} onclick={() => mobileOpen = false}></button>{/if}
	<aside id="main-navigation" class="sidebar" class:mobile-open={mobileOpen}>
		<div class="brand"><span class="brand-symbol"><DouaneMark/></span><span>douane</span><button class="icon-button mobile-close" aria-label={t('nav.closeMenu')} onclick={() => mobileOpen = false}><X size={18}/></button></div>
		<nav aria-label={t('nav.main')}>{#each groups as group (group.label)}<div class="nav-group"><p>{t(group.label)}</p>{#each group.items as item (item.id)}{@const Icon = item.icon}<button class="nav-link" class:active={screen === item.id} aria-current={screen === item.id ? 'page' : undefined} onclick={() => navigate(item.id)}><Icon size={17}/><span>{t(item.label)}</span>{#if item.id === 'accounts' && accounts.length}<span class="nav-count">{accounts.length}</span>{:else if item.id === 'clients' && clients?.clients.length}<span class="nav-count">{clients.clients.length}</span>{/if}</button>{/each}</div>{/each}</nav>
	</aside>
	<div class="workspace">
		<main id="main-content">
			{#if failure}<div class="notice error" role="alert"><span>{failure}</span><button class="icon-button" onclick={() => failure = ''} aria-label={t('page.dismissNotice')}><X size={14}/></button></div>{/if}
			{#if warnings}<div class="notice error" role="alert"><span>{warnings}</span><button class="button small" onclick={() => load()} disabled={loading}>{t('common.retry')}</button></div>{/if}
			{#if notice}<div class="notice success" role="status">{notice}<button class="icon-button" onclick={() => notice = ''} aria-label={t('page.dismissNotice')}><X size={14}/></button></div>{/if}
			{#if loading && !accounts.length}<div class="loading-state" role="status"><RefreshCw size={18} class="spinning"/><span>{t('page.loading')}</span></div>{/if}
			{#if screen === 'quotas'}<QuotasView stale={!!errors.quotas || !!errors.accounts} setup={() => navigate('quickstart')} {accounts} {hiddenAccountIds} {quotas} {providers} {busy} {settings} {refresh} resetUpdated={() => load(true)} manageAccounts={() => navigate('accounts')}/>
			{:else if screen === 'accounts'}<AccountsView {accounts} {hiddenAccountIds} {quotas} {settings} {providers} {refresh} {setQuotaDisplay} {setQuotaWindows} {setQuotaIdentity} {busy} {rename} {setReserve} {updateEndpoint} connect={() => connectOpen = true} {importFiles} toggle={(account) => mutate('account',() => management.setAccountEnabled(account.id,!account.enabled),t(account.enabled ? 'notice.accountDisabled' : 'notice.accountEnabled'))} {toggleAccountVisibility} remove={(account) => mutate('account',() => management.deleteAccount(account.id),t('notice.accountDeleted'))}/>
			{:else if screen === 'clients'}<ClientsView activity={id => navigate('activity', id)} report={clients} {accounts} {busy} updated={async (message) => { await load(true); notice = message; }}/>
			{:else if screen === 'settings'}{#if settings}<SettingsView clients={clients?.clients.map(c => c.id) ?? []} {settings} {providers} {accounts} {quotas} {busy} restore={restoreBackup} save={(next) => mutate('settings',() => management.settingsSave(next),t('notice.settingsSaved'))}/>{:else}<div class="page-heading"><div><h1>{t('nav.settings')}</h1><p class="page-description">{t('page.settingsUnavailable')}</p></div></div><LanguageSetting/>{/if}
			{:else if screen === 'models'}<ModelsView {models} {autos} listings={modelListings} {accounts} {busy} {navigate} toggleModel={(model) => mutate('model',() => management.setModelEnabled(model.id,model.enabled === false),t('notice.modelUpdated'))} setModels={(ids, enabled) => mutate('models',() => management.setModelsEnabled(ids,enabled),t('notice.modelsUpdated', { count: ids.length }))} refreshModels={(pool) => mutate(`models:${pool ?? '*'}`,() => management.refreshModels(pool))} saveAuto={(auto) => mutate('auto',() => management.saveAutoModel(auto))} autoUpdated={(message) => mutate('auto',async () => {},message)}/>
			{:else if screen === 'quickstart'}<SetupTool {accounts} {calls} {summary} {navigate} connect={select => { selectConnected = select; connectOpen = true; }} updated={watchClient}/>
			{:else}{#key screen}<DataViews {filter} {changeFilter} {nextPage} {screen} {summary} {calls} {accounts} clients={clients?.clients ?? []} {navigate}/>{/key}{/if}
		</main>
	</div>
</div>
<nav class="mobile-nav" aria-label={t('nav.mobile')}>{#each mobileItems as item (item.id)}{@const Icon = item.icon}<button class:active={screen === item.id} aria-current={screen === item.id ? 'page' : undefined} onclick={() => navigate(item.id)}><Icon size={19}/><span>{t(item.label)}</span></button>{/each}<button onclick={() => mobileOpen = true} aria-label={t('nav.openMenu')} aria-expanded={mobileOpen} aria-controls="main-navigation"><Menu size={19}/><span>{t('nav.menu')}</span></button></nav>
{#if riskOpen}<RiskNotice accept={() => { acceptRisk(); riskOpen = false; }}/>{/if}
{#if connectOpen}<ConnectDialog {providers} setup={screen === 'quickstart'} close={() => { connectOpen = false; selectConnected = undefined; }} completed={id => { if (id) selectConnected?.(id); notice = t('notice.accountConnected'); loadingRequest = null; void load(true); }} {importFiles}/>{/if}
