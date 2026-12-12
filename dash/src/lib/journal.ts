import { privateLabel, providerName, type Account, type Call, type Client } from './management';

export function requestsFor(calls: Call[], accounts: Account[], clients: Client[], search: string) {
	const names = new Map(accounts.map(a => [a.id, privateLabel(a.name)]));
	const tools = new Map(clients.map(c => [c.id, c.name]));
	const query = search.trim().toLowerCase();
	const attempts = new Map<string, Call[]>();
	for (const call of calls) {
		if (!call.is_retry || !call.request_id) continue;
		const group = attempts.get(call.request_id) ?? [];
		group.push(call);
		attempts.set(call.request_id, group);
	}
	const matches = (c: Call) => [
		c.status, c.model, c.provider, providerName(c.provider), c.account_id, names.get(c.account_id ?? ''),
		tools.get(c.client_id ?? ''), c.error
	].some(label => label != null && String(label).toLowerCase().includes(query));
	return calls.filter(c => !c.is_retry)
		.map(result => ({ result, retries: attempts.get(result.request_id ?? '')?.reverse() ?? [] }))
		.filter(({ result, retries }) => !query || matches(result) || retries.some(matches));
}
