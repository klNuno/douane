# douane

[![CI](https://github.com/klNuno/douane/actions/workflows/ci.yml/badge.svg)](https://github.com/klNuno/douane/actions/workflows/ci.yml)
[![License: AGPL-3.0-or-later](https://img.shields.io/badge/license-AGPL--3.0--or--later-blue)](LICENSE)
![Rust 1.90+](https://img.shields.io/badge/rust-1.90%2B-orange)

> [!WARNING]
> douane uses your subscriptions outside the providers' official apps. A provider can treat that as a breach of its terms of service and suspend or ban the account. Use it at your own risk: douane comes with no warranty (see the [license](LICENSE)), and you are responsible for the accounts you connect.

One self-hosted endpoint for every AI subscription you pay for.

douane connects your Claude, ChatGPT (Codex), Antigravity, Muse Code, Grok, GitHub Copilot and OpenCode Go subscriptions, plus any API key you hold, then serves them to any coding tool through OpenAI- and Anthropic-compatible APIs. Antigravity accounts are the exception: they serve only Antigravity's own agent, through the Gemini API. It watches each account's quota, picks the account that should serve the next conversation, and keeps a conversation on the same account so the provider's prompt cache stays warm. A single Rust binary with an embedded dashboard; no Node.js, Docker or external database at runtime.

![Quotas page: accounts grouped by provider, with five-hour and weekly windows, resets and extra credits](docs/images/quotas.png)

## Features

- One base URL and a client key for each of Claude Code, the Grok CLI, Boite and any OpenAI-compatible client.
- Chat Completions, Anthropic Messages and Responses, streaming included, with translation between them; native Codex WebSocket sessions.
- Live quotas per account: five-hour, daily, weekly and monthly windows, reset times, plan tier, extra credits and banked resets, refreshed in the background.
- Four routing strategies, per provider if you like, and failover to another account of the same provider when one runs out.
- Conversation affinity: native session ids and `prompt_cache_key` pin a conversation to its account, so cache reads keep landing.
- Client keys: every call carries a client key, so you see which tool or machine spends what. Limit a client to some accounts, and split each provider's quota windows between clients by percentage.
- Per-account reserve: stop spending an account at 5 % (or any share) of its longest quota window, or of the windows you pick (5 hours, weekly, both), so you keep some for yourself.
- Request history with latency, token and cache counters; never conversation bodies or credentials.
- OAuth and device sign-in from the dashboard, JSON import of existing CLI credentials, and `douanectl` for scripting.
- A dashboard in English and French that follows the browser's language; **Settings** keeps another choice.

## Providers

| Provider | Connect with | Quotas |
| --- | --- | --- |
| Claude (Pro, Max) | OAuth in the dashboard, or credential import | Five-hour, weekly and weekly Opus windows, extra usage, banked resets |
| Claude (API key with prepaid credits) | Import of `{"type":"claude","api_key":"...","name":"..."}` | [Credits left](#claude-api-credits), worked out from the calls |
| Codex (ChatGPT plans) | OAuth in the dashboard, or credential import | Five-hour and weekly windows, credits, banked resets |
| Muse Code (Meta subscription) | Meta device code in the dashboard, or credential import | Subscription windows observed in inference responses |
| Antigravity (for Antigravity's own agent only) | Google OAuth once a client is configured, or import | Per-model quotas |
| Grok (SuperGrok) | Device code in the dashboard | Weekly or monthly credit windows |
| OpenCode Go | Subscription key in the manual form | Five-hour, weekly and monthly windows |
| Gemini CLI, Kimi | Credential import | Read from the provider |
| GitHub Copilot | Device code in the dashboard, or OpenCode's `auth.json` | Monthly premium requests |
| Qwen | Credential import | Not reported |
| Custom endpoints (DeepSeek, OpenRouter, Groq, NVIDIA NIM...) | An API key in the dashboard or `douanectl endpoint add` | OpenRouter key limits and free-model requests, Refuseless credits, Mistral Vibe monthly usage when the key has usage permission, and the five-hour and monthly limits of a Fireworks Nexus plan |

What a provider exposes depends on the account and plan. A quota douane cannot read stays unknown; it is never estimated.

## Quick start

### Executables

Each [release](https://github.com/klNuno/douane/releases/latest) attaches an archive per platform holding `douane`, `douanectl`, the license and this file: `douane-<version>-windows-x64.zip`, `-macos-arm64.tar.gz`, `-macos-x64.tar.gz`, `-linux-x64.tar.gz` and `-linux-arm64.tar.gz`. They need no runtime: Linux builds are static, the Windows build carries its C runtime. `SHA256SUMS` lists every file's checksum and `manifest.json` describes the raw executables for installers.

```sh
tar -xzf douane-<version>-linux-x64.tar.gz
cd douane-<version>-linux-x64 && ./douane --config douane.toml
```

On Windows, unzip the archive and run `douane.exe --config douane.toml` from that folder. The executables are not signed: Windows SmartScreen asks for confirmation on first launch, and macOS needs `xattr -d com.apple.quarantine douane douanectl` after a browser download.

### Douane in Boite

[Boite](https://github.com/mtsu-dev/boite) installs Douane from **Settings > Plugins**: it downloads the executable for its platform from the release named in `boite-plugin.json` at the repository root (written by the first release), checks its SHA-256 and runs it on `127.0.0.1`. Douane's accounts, database and configuration live outside the plugin folder, so uninstalling or updating the plugin keeps the accounts. Each release opens a pull request that moves `boite-plugin.json` to the new executables; Boite offers that version once it is merged.

### Docker

Images for `linux/amd64` and `linux/arm64` are on GitHub Container Registry: `latest` is the last release, `edge` follows `main`.

```sh
docker compose up -d   # with compose.yaml from this repository
```

or without compose:

```sh
docker run -d --name douane --restart unless-stopped --stop-timeout 35 \
  -p 127.0.0.1:8787:8787 -v douane:/data ghcr.io/klnuno/douane:latest
```

Accounts, the database and `douane.toml` live in the `/data` volume; put a configuration file there to change settings. The container runs as uid 65532, so a bind-mounted folder must be writable by that uid. `docker exec douane douanectl status` runs the CLI inside it. The port is published on loopback only: read [Security and data](#security-and-data) before exposing it.

### From source

Build with Rust 1.90 or newer. SQLite is bundled and the dashboard is already compiled into the repository.

```sh
cargo build --workspace --release --locked
```

`target/release` now holds `douane` and the management CLI `douanectl`. Both are self-contained and can be copied to another machine with the same OS and architecture.

Start the service. Without a configuration file it listens on `127.0.0.1:8787` and keeps `auth/` and `douane.sqlite` in the working directory. With one, relative paths resolve from the file's folder, and settings changed in the dashboard are saved back to it. [`douane.example.toml`](douane.example.toml) lists every setting.

```sh
douane --config douane.toml --check   # validate, create nothing
douane --config douane.toml
```

Open `http://127.0.0.1:8787/admin`, choose **Connect an account** and sign in to a provider. When douane runs on another machine, paste the callback URL or code shown by the provider back into the dialog: the provider's localhost redirect does not need to reach the server.

Then create a client on the **Clients** page (or `douanectl client add Desktop --key-file desktop.key`) and point a tool at douane with its key:

```sh
curl http://127.0.0.1:8787/v1/models -H 'Authorization: Bearer dk_...'

curl http://127.0.0.1:8787/v1/chat/completions \
  -H 'Authorization: Bearer dk_...' \
  -H 'Content-Type: application/json' \
  -d '{"model":"<id from /v1/models>","messages":[{"role":"user","content":"Hello"}],"stream":true}'
```

Model ids carry their provider prefix, for example `claude/...` or `codex/...`. The [client key](#client-keys) only identifies the caller to douane: authentication upstream uses the connected subscription.

![Accounts page with plan, state and reserve per account](docs/images/accounts.png)

### Restarts and updates

On SIGTERM or Ctrl-C douane stops accepting connections and lets the requests, streams and WebSocket turns already running finish for `server.shutdown_grace_seconds` (25 by default). What still runs then ends: a stream gets a last `error` event, a request still waiting for its upstream gets a 503, an idle WebSocket closes, and each call is recorded as `douane stopped before the answer finished`. douane then saves its quota readings and request log and exits with status 0.

Keep the grace period below the supervisor's kill delay, or the end of a long answer and the last log rows are lost to SIGKILL: Docker kills after 10 s unless told otherwise (`compose.yaml` sets `stop_grace_period: 35s`, `docker run` takes `--stop-timeout 35`), systemd after `TimeoutStopSec` (90 s by default).

From that stop until the new process listens, new connections are refused; at startup douane reads every provider's catalog before it listens, which takes a few seconds to tens of seconds. A reverse proxy can hold those requests instead of answering 502. Caddy retries a failed connection for any method:

```caddyfile
reverse_proxy 127.0.0.1:8787 {
	lb_try_duration 60s
	lb_try_interval 250ms
}
```

Do not run the new version beside the old one on the same `auth_dir` to avoid that wait: both would rotate the same refresh tokens.

## Clients

On **Set up a tool**, choose Boite, Claude Code or an OpenAI-compatible client. Pick an account or connect one there. The new key can reach only that account. Copy the key before closing the dialog. Douane checks the key against its local model catalog without sending a prompt. The page confirms the first successful request separately.

| Client | Settings |
| --- | --- |
| OpenAI-compatible tools | Base URL `http://127.0.0.1:8787/v1`, API key: a client key `dk_...`, a model id from `/v1/models` |
| Claude Code | `ANTHROPIC_BASE_URL=http://127.0.0.1:8787` (no `/v1`), `ANTHROPIC_AUTH_TOKEN=dk_...` |
| Grok CLI | `XAI_API_KEY=dk_...`, `GROK_MODELS_BASE_URL` and `GROK_XAI_API_BASE_URL` set to `http://127.0.0.1:8787/v1`, `GROK_MODELS_LIST_URL=http://127.0.0.1:8787/v1/models?provider=xai&ids=upstream` |
| [Boite](https://github.com/mtsu-dev/boite) | Subscription proxy set to the dashboard URL, and its key field to a client key: Boite lists the models and draws each account's quota bars from `/v1/quotas`, with the names and logos douane gives them. **Accounts > Quotas in Boite** changes a name or a logo and switches quotas off |

For the Grok CLI, a session saved by `grok login` takes precedence over the key; set `GROK_AUTH_PATH` to a missing file to keep it out.

If clients reach the API at a different address than the dashboard (a reverse proxy, a separate host name), set `server.client_api_base_url` so the generated snippets use it.

## API

| Endpoint | Purpose |
| --- | --- |
| `GET /health` | Service health |
| `GET /v1/models` | Available models, Antigravity's left out; `?provider=xai,claude` filters, `&ids=upstream` lists provider-native ids in the provider's order |
| `GET /v1/quotas` | Quotas per provider, per account or averaged, each provider with its [name and logo](#names-and-logos), for client status bars |
| `POST /v1/chat/completions` | Chat Completions, streaming included |
| `POST /v1/messages` | Anthropic Messages, streaming included |
| `POST /v1/messages/count_tokens` | Claude token counting, relayed to the provider |
| `POST /v1/responses` | Responses, streaming included |
| `POST /v1/responses/compact` | Native compaction on compatible upstreams |
| `GET /v1beta/models`, `POST /v1beta/models/{model}:generateContent`, `:streamGenerateContent` | The Gemini API, served by Antigravity accounts for Antigravity's own clients |
| `GET /v1/responses` (WebSocket) | Native Codex sessions, and a streaming bridge for the other subscriptions |
| `/admin/api/*` | Accounts, clients, quotas, models, request history, settings and OAuth |
| `/v0/management`, `/v8/management` | A CLIProxyAPI-compatible subset of its management API |

Translation between the three dialects covers text, tools and images; provider-specific extensions do not all have an equivalent. A failed request moves to another account only before its first byte reaches the client: started output is never replayed. A same-dialect request returns the provider's own rate-limit headers and request id, and client errors such as an oversized prompt come back as the provider wrote them. Every refusal keeps the first 300 characters of the provider's reply, with tokens redacted, in the call log and the service log; Google refusals keep only their reason code.

### Antigravity

Antigravity accounts serve only the Gemini API route Google's Antigravity
agent uses: Google bans an account it sees used from another tool. douane
checks the client key and the route, not which program calls it. Chat
Completions, Messages and
Responses never reach them; a model only Antigravity serves (an
`antigravity/...` id, `x-douane-provider: antigravity`, or a bare id no other
provider lists) is refused with a 400 before any upstream call, and a model
another provider also serves goes to that provider. `/v1/models` does not list
Antigravity models.

Google's Antigravity ACP server (`agy_acp_server`, the agent Boite and other
ACP hosts start) reaches its models through a custom gateway that speaks the
Gemini API. douane is such a gateway: no Google sign-in on the client, and each
request goes to one of the Antigravity accounts with that account's token and
project.

```sh
# <home>/antigravity-acp/settings.json, <home> being $GEMINI_HOME or ~/.gemini
{"auth":{"type":"gateway"}}
# environment of the ACP server
AGY_LLM_GATEWAY_URL=http://127.0.0.1:8787
AGY_LLM_GATEWAY_API_KEY=<douane client key>
```

The model picker (`/v1beta/models`) lists the Antigravity models the key may
use, by their provider ids. The client names a leveled model by its family and
sends the level (`gemini-3.8-flash` with `thinkingLevel: low`); douane sends it
to `gemini-3.8-flash-low` when the catalog lists that id. Image generators are
left out of the picker, since the agent reads no picture from a conversation
model; its own `generate_image` tool uses them, and douane sends that request
to the image generator the accounts offer. Requests and answers
cross unchanged apart from Cloud Code's envelope. The client keeps its own
signed history: a session that carries signed turns stays on the account that
signed them while it can serve. When that account is limited or out of quota,
the session moves to another account like any other request. Google refuses
a signature made by another account, so douane drops those from the history
it sends and marks the first function call of each model turn with the
validator bypass Google documents for unsigned history; the model loses the
reasoning they carried, not the conversation. Signers are known for the
answers douane relayed since it started: after a restart, older signatures
count as foreign once.

Each Antigravity account lists its own models (`fetchAvailableModels`), and
plans differ: Claude Opus and Sonnet 5.5 are offered to some Google AI Pro
accounts and not to trial or partner ones. The catalog is the union of every
account's list, and a request goes only to the accounts whose own list names its
model. An account that still answers `NOT_FOUND` for a model is skipped for it
for 24 hours or until a restart, the next account is tried, and the account
stays usable.

### OpenCode Go free models

OpenCode Go meters only its paid models. Once their shared allowance is spent, an account keeps serving the models whose id ends in `-free`: its five-hour, weekly and monthly windows, its reserve and the client shares apply to paid models only. A limit a free model hits blocks that model alone.

### Muse Code subscription

Choose **Muse Code** in **Connect an account**, then authorize the displayed device code with your Meta account. This connects the direct Muse Code subscription. Muse models available through OpenCode Go remain a separate provider.

Model ids use `meta/` followed by an id from the account's live catalog. Chat Completions, Messages and Responses clients use the subscription's Responses endpoint. Quotas stay unknown until Meta reports them in an inference response; the last reported windows survive a restart. douane does not switch an inactive subscription to pay-per-token API billing.

### GitHub Copilot clients

Copilot signs in with GitHub's device flow through the OpenCode GitHub app, the way OpenCode does; an existing OpenCode login imports as is (its `auth.json`). The model list is Copilot's own catalog: models whose policy is enabled for the account, each sent to the path Copilot lists for it (`/v1/messages` for Claude models, `/responses`, or `/chat/completions`). A client's own format is forwarded untouched when the model accepts it.

Copilot bills a premium request when its user starts a turn. douane marks tool results and other follow-ups as the agent's own (`x-initiator: agent`), as OpenCode does. The catalog can list a model the plan does not serve; the first `model_not_supported` refusal skips that account for the model for 24 hours or until a restart, hides the model once no account serves it, and the account stays usable.

## Custom endpoints

Any OpenAI-, Anthropic- or Responses-compatible API becomes a route: its keys serve the models it lists under a prefix of your choice, so `deepseek` serves `deepseek/deepseek-v4-pro`. Keys sharing a route rotate and fail over like accounts of one provider; keys on different routes never serve each other's models.

| Field | Meaning |
| --- | --- |
| `route` | Model prefix: 1 to 32 lowercase letters, digits, `-` or `_`, never a provider's name nor `auto` |
| `base_url` | The API root, usually ending in `/v1` |
| `dialect` | What the API speaks: `chat`, `responses` or `messages`; douane translates the client's format to it. Absent forwards the client's format unchanged |
| `models` | Model ids to serve; empty serves every model the API lists at `/v1/models` |
| `image_limit` | Images a Chat request carries at most, 0 to 1000, default 20. Past it, the oldest images become the text `[image omitted: upstream image limit]` and the newest stay. They leave in blocks of half the limit plus one (at 20, the 21st image removes the 11 oldest), so that the provider's prompt cache is lost once per block and not at every image. Mistral answers HTTP 503 to a 21st image, and an agent resends every image of its conversation each turn |
| `metadata` | Entries added to each request's top-level `metadata` object, at most 16; a key the client already set keeps its value. Mistral bills a request carrying `call_type` (as Mistral Vibe sends it) to the Vibe Code monthly allowance and any other to the API budget, so `call_type=main_call` on one key of the route spends Vibe Code while the other keys keep the API budget. HTTP requests only, not the native Responses WebSocket; changing it clears the key's cooldown |

![Connect dialog adding a DeepSeek key as the deepseek route](docs/images/endpoint.png)

The dashboard's **Connect an account** dialog adds one, and each endpoint's pencil edits it in place. From a shell or an agent, the key comes from a file or stdin, never from the command line:

```sh
douanectl endpoint add deepseek https://api.deepseek.com/v1 --key-file deepseek.key --dialect chat
printf %s "$GROQ_API_KEY" | douanectl endpoint add groq https://api.groq.com/openai/v1 --key-file - --dialect chat
douanectl endpoint set deepseek --models deepseek-v4-pro,deepseek-flash
douanectl endpoint set deepseek --key-file new.key
douanectl endpoint set mistral --image-limit 20
douanectl endpoint set <account-id> --metadata call_type=main_call
douanectl endpoint list
douanectl endpoint remove groq
```

The same fields go through `POST /admin/api/accounts/import` with `{"type":"openai_compatible","route":...,"base_url":...,"api_key":...}`, and `PATCH /admin/api/accounts/{id}` changes `route`, `base_url`, `dialect`, `image_limit` (`null` returns to 20), `metadata` (`{}` removes it), `models` or `api_key`; `metadata` is set only this way, after the import. An account without a route keeps its previous behavior under `openai_compatible/`.

The **Models** page lists models under their provider or route, each one folded until opened. A provider rereads its catalog on its own (`POST /admin/api/models/refresh?pool=openrouter`; no `pool` rereads all), and its switch turns every shown model on or off in one write (`PATCH /admin/api/models` with `{"ids":[...],"enabled":false}`). Every catalog is reread each hour, so a model a provider adds or retires shows without a restart. When a live listing fails, the provider keeps its previous models, is marked as such, and is reread after a delay that doubles from one minute to one hour. The catalog of a disabled account is read once per start, then again when you enable the account, and its quotas are read once a day, which keeps its session alive.

Custom endpoints and OpenCode Go take what their own listing leaves out (effort levels, context and output limits, readable names) from the [models.dev](https://models.dev) catalog: the provider is matched by its base URL (Mistral by host), a model by its exact id, and listing facts and effort probes win. An endpoint the catalog does not list whose row says the model reasons (`capabilities.reasoning` or `supports_reasoning`) without naming levels takes the effort list most catalog providers give that exact id. A model the catalog marks without reasoning lists `reasoning_efforts: []`, and models that cannot chat (embedding, OCR, speech) leave the list. douane reads `https://models.dev/api.json` at most once a day, without credentials, keeps the last good copy as `models.dev.json` beside the database and never waits for it to list models.

On OpenRouter, `:batch` rows are left out and each base chat model offers OpenRouter's provider sorting as speed tiers: `service_tier: "priority"` (or `"fast"`) in Chat Completions and Responses, or `speed: "fast"` in Messages, sends the model as `:nitro` (fastest providers first), and `service_tier: "flex"` as `:floor` (cheapest first). The tier field leaves the request; a tier the model does not offer is ignored.

## Auto models

An auto model is one id served by several of your sources, for a model you have through more than one subscription. The **Models** page creates, renames and deletes them, and adds, removes or reorders their sources; each change is saved to the configuration file and counts from the next request. Written in that file by hand, they need a restart:

```toml
[auto_models.deepseek-flash]
name = "DeepSeek Flash"
models = ["deepseek/deepseek-flash", "opencode_go/deepseek-v4.1-flash"] # first choice first
```

Clients then see `auto/deepseek-flash` beside the sources, which stay listed under their own ids. Each request goes to the first source with quota left, paid credits of a subscription after every quota; one that refuses for quota, is down or does not serve the model gives way to the next before anything reaches the client. A conversation stays on the source that last answered it, which holds its prompt cache. douane never uses a source you did not list.

The answer names its source in the `x-douane-source` header, and the model's row in `/v1/models` lists the ones the calling client can reach in `sources`, with the smallest context and output limits of its sources. Chat requests lose DeepSeek's own `thinking` and `store` fields, which other hosts refuse: `thinking` switched off becomes `reasoning_effort: "none"`. When every source is out of quota, the refusal's `retry-after` is the first one back. The Models page switches an auto model off like any other. From a script, `GET /admin/api/auto-models` lists them, `PUT /admin/api/auto-models/{id}` with `{"name":"DeepSeek Flash","models":[...]}` creates or replaces `auto/{id}`, and `DELETE` removes it; a refused list changes nothing. Auto models do not go through the Gemini API.

## Routing and quotas

Pick a strategy in **Settings**, globally or per provider. It applies to new conversations:

| Strategy | Behaviour |
| --- | --- |
| `smart` (default) | Sends 90 % of new conversations to the account whose weekly reset comes within 48 hours, until it is exhausted; otherwise weighs remaining quota against time left, with 20 % plain rotation |
| `reset-first` | Uses the account with the nearest weekly reset (or five-hour one, see Count 5 h), and moves running conversations back to it once their prompt cache has expired |
| `fill-first` | Uses the first eligible account until it becomes unavailable |
| `manual` | Uses the accounts in the order set in **Settings > Consumption order** (`account_order`, account ids per provider; accounts left out follow), and moves running conversations back to the first one once their prompt cache has expired |
| `round-robin` | Rotates through eligible accounts |

**Count 5 h** (`count_five_hour`, a list of providers or custom endpoint routes, empty by default) makes `reset-first` and `smart` look at the nearest reset of the two windows, five-hour or weekly, instead of the weekly one alone: the five-hour quota about to be lost is spent first, then the next account's. An account whose five-hour window has not started counts by its week. That lead changes several times a day, so it never takes a conversation away from a live Claude prompt cache. douane does not track the cache of other providers: under `reset-first`, their running conversations follow the lead. **Settings > Per provider** shows the switch for providers that report a five-hour window, under these two strategies.

**Keep Fable** (`keep_fable`, off by default) works with every strategy: Claude models other than Fable go first to the accounts whose Fable week is used up, for the whole account or for the calling client's share, so the accounts that still have Fable keep their week for it. A running conversation moves to such an account once its prompt cache has expired.

A conversation stays on its account while that account is eligible. douane recognises Codex, Claude and OpenCode session ids, `session_id` headers and `prompt_cache_key`, and keeps Claude cache controls untouched. A custom client should send one stable id per conversation. The affinity table holds 10,000 conversations for 24 hours of inactivity, in memory.

Claude caches a prompt per account, so a conversation that changes account pays to write its whole context again. While that cache is alive (an hour or five minutes after the last request, as the client asked), the conversation and its copies stay on the account that holds it, whatever the strategy and `keep_fable` say. It moves when that account can no longer serve it, after a compaction, or, with `reset-first` and `manual`, when the account they prefer has 5 % or more left in every window within `free_before_reset_hours` of its weekly reset.

When an account is refused, it rests until the provider's own reset (its `retry-after`, Claude's rejected window, Codex's exhausted window), then returns. When a later quota read shows the exhausted Claude or Codex window back at 100 %, the account returns at once, even before that deadline. Accounts whose subscription quota is gone but which still hold usable credits stay available behind accounts with quota left.

A reserve, set per account on the Accounts page or with `PATCH /admin/api/accounts/{id}` and `{"reserve_percent": 5}`, is a hard floor on the account's longest window (monthly over weekly over daily over five-hour): once that window reaches the floor, douane stops using the account, live conversations included, until it resets. To watch other windows, pick them on the Accounts page or send `"reserve_windows": ["five-hour", "weekly"]` (any of `five-hour`, `daily`, `weekly`, `monthly`; `[]` returns to the longest window): the account then stops as soon as one of them reaches the floor. Close to the floor, quotas are reread at most once a minute, so a burst can overshoot by a little.

By default, the last 6 hours before a weekly reset lift the reserve and client shares on longer windows. Five-hour caps stay in force. Change the interval in Settings > End of the week or with `free_before_reset_hours` (0 to 168). Set it to 0 to disable this override. An account whose longest window is a month uses its monthly reset instead. Accounts with only shorter windows never get this override.

### Claude API credits

A Claude API key imported as `{"type":"claude","api_key":"...","name":"..."}` joins the Claude subscriptions: same model ids, same strategy, same client access. Anthropic gives a key no way to read its balance, so record the one its Console shows in `api_credits` (`PATCH /admin/api/settings`, which replaces the whole table):

```json
{"api_credits": {"<account id>": {"observed_at": "2027-01-01T18:00:00Z", "remaining_usd": 198.5, "limit_usd": 200, "expires_at": "2027-01-22T22:57:00Z"}}}
```

douane takes off what the calls it relays cost since, at the list prices of models.dev, and counts on the full amount again each month after `expires_at`. Under `reset-first` and `smart` the expiry counts as the account's reset; in the last 24 hours before it, the key goes before every other account, whatever the strategy, because no five-hour window paces it and unused credits are lost. The balance is an estimate (fast mode and calls made outside douane are not seen), so it never closes the account: when Anthropic answers that the credits are used up, the conversation goes on with another account and the key is asked again a day later. Keys on a custom endpoint hand over the same way.

Banked resets for Claude and Codex appear on each account card. Claude grants two kinds: resets of the whole account, and resets of one model's week (Fable). Each kind has its own button with its count (Weekly, Fable); a click asks for confirmation and uses the one of that kind that expires first; `POST /admin/api/accounts/{id}/resets/redeem` takes `"scope": "account"` or `"model"`, and without it uses the one that expires first. Using one asks for confirmation, and a retried click reuses the same request id, so a double click cannot spend two.

![Overview page: active accounts, requests, tokens, cache reads and recent activity](docs/images/activity.png)

## Client keys

Every `/v1` call needs a client key, sent as the tool's API key (`Authorization: Bearer dk_...` or `x-api-key`); other keys, and every call while no client exists, get 401. Create clients on the **Clients** page, with `POST /admin/api/clients` or `douanectl client add`. The key is shown once; douane keeps only its hash.

- **Access.** A client reaches every account, accounts connected later included, or only the providers, custom routes and single accounts you pick. `/v1/models` and `/v1/quotas` list only what it may use, and `/v1/quotas` leaves disabled accounts out.
- **Shares.** Each share can be up to 100 % of an account's quota. A provider share applies to each of its accounts unless overridden. When shares total 100 % or less, the unassigned part is common. Unused shares on longer windows become common in the last seventh of the window (the last day of a week). With `share_release = "before-reset"`, they stay reserved until the end-of-week override above. Five-hour shares cap their holders and stay reserved until reset.
- **Overlapping shares.** If shares on an account total more than 100 % (for example 95 % and 10 %), each holder has a cap but no guaranteed reservation. Whoever spends first uses the available quota.
- **Limits.** Model families such as Claude's Fable, Opus or Sonnet can have their own weekly limits. A spent Fable share blocks only Fable. A share refusal returns 429 with `Retry-After` for the earliest possible return across the blocking windows, based on the latest readings.
- **Usage.** Providers report usage per account, not per caller, so douane attributes it: each rise of a window goes to the clients whose calls ended on that account since the previous reading, weighted by tokens, or to the calls still running. A rise that no call through douane explains counts as outside use. Calls of several clients interleaving on one account make the split an estimate; one client per account keeps it exact.
- **Consumption.** The **Clients** page shows, over 24 hours, 7 or 30 days, each client's tokens, calls, cache reads and errors, its part of the total, its tokens over time and its models, limits or not. `GET /admin/api/clients/stats?hours=168` returns the same totals by client, provider and model, and by client and hour.
- **Quota bars.** In `/v1/quotas` a share holder sees usage relative to its own budget. A client without a share sees the account percentage it can still use after reservations. If 25 % remains and all of it is reserved for someone else, that client sees 0 % remaining.

```sh
douanectl client add Family --pools claude --share claude=25 --key-file family.key
douanectl client set <client-id> --share claude=25,codex=40
douanectl client set <client-id> --rotate-key --key-file family.key
douanectl client list
```

In Boite, paste the key in the subscription proxy settings.

### Names and logos

Each provider or custom route in `/v1/quotas` comes with a `name` and a `logo`, so a client draws what it receives without knowing any service:

```json
{"provider": "codex", "name": "Codex", "logo": {"dark": "data:image/svg+xml;base64,...", "light": "data:image/svg+xml;base64,..."}, "display": "accounts", "entries": []}
```

`dark` is the image for a dark background. `light` is there when that image would not show on a light one. `logo` is `null` when douane has none. `provider` never changes, whatever the name.

Change both under **Accounts > Quotas in Boite**, or with `quota_identity` in the settings. An image is an SVG, PNG or WebP file as a `data:` URL of 48 KiB at most, 512 KiB for all of them. Boite leaves out a PNG or WebP over 2048 pixels a side; the dashboard makes a large image smaller by itself. douane 0.4.3 and earlier refuse a configuration file that holds `quota_identity`: before going back to one, clear every name and logo with `PATCH /admin/api/settings` and `{"quota_identity": {}}`.

## Security and data

- Credentials stay in `auth_dir` as local files. They never appear in the dashboard, logs or errors, and refresh-token rotation is serialised and written to disk. The management API returns them in one place only, a [configuration export](#export-and-restore).
- On Linux and macOS, `auth_dir` is mode 0700 and each credential file 0600. On Windows, douane removes inherited permissions from `auth_dir` and grants full control to the current user alone; keep the configuration under that user's own profile, for example `%LOCALAPPDATA%\douane`.
- SQLite stores request and attempt IDs, time, model, account, client, status, failure category, latency and token or cache counts. The dashboard counts the final outcome once and keeps usage from all attempts. Old rows remain independent requests.
- When a provider refuses to renew an account's session (Meta aside), douane logs a warning and keeps the time, HTTP status, error code and the provider's sentence in the `session_refusals` table, without any token. Set `DOUANE_ALERT_URL` to also receive a JSON POST (`title`, `message`, `priority`, `source`) once per revoked session; `DOUANE_ALERT_KEY` is sent as `X-API-Key`.
- `GET /admin/api/requests` pages through completed requests with their attempts. Filter by `client`, `errors=true` or the UTC range from `from` (inclusive) to `until` (exclusive) before paging. Pass `next` as `before` for older results. The default limit is 100 requests, at most 500. `/admin/api/calls` still lists individual attempts. Rows with `is_retry` share a `request_id` with their final result.
- The default listener is loopback. To expose douane, put it behind a reverse proxy that authenticates the dashboard, and set `server.management_token_env` to require a bearer token on `/admin/api`. That token is separate from client keys.
- Google OAuth clients for Gemini and Antigravity are read from `oauth-clients.json` beside `auth_dir`, or from `DOUANE_GEMINI_*` and `DOUANE_ANTIGRAVITY_*` environment variables; douane ships none.

## Export and restore

**Settings > Backup** in the dashboard, or `GET /admin/api/export`, downloads `douane-export-<date>.json`: settings, disabled models, every account with its tokens and keys, and the clients with their key hashes, so their keys keep working after a restore. **Restore** reads that file into another douane. Accounts with an existing identity are updated. The others are added. Clients in the file replace existing clients with the same ID or key hash. Settings and disabled models are applied only when asked (`{"bundle": <file>, "settings": true}` on `POST /admin/api/restore`).

The file holds live sign-ins. Refresh tokens rotate on use, so an account must live in one douane at a time: after restoring it elsewhere, remove it from the first one. Keep the file private and delete it once restored.

```sh
douanectl export --output douane-export.json             # owner-only file on Linux and macOS
douanectl --url http://127.0.0.1:8787 restore douane-export.json --settings
```

## Command line

```sh
douanectl health
douanectl status
douanectl accounts
douanectl quotas --refresh
douanectl models
douanectl import account.json --name "Work"
douanectl login codex
douanectl complete <oauth-session-id> --callback-file callback.txt
douanectl disable <account-id>
douanectl enable <account-id>
douanectl remove <account-id>
douanectl endpoint add <route> <base-url> --key-file <file|->
douanectl endpoint set <route|account-id> [--base-url ...] [--dialect ...] [--image-limit <n|default>] [--metadata key=value,...] [--models ...] [--key-file ...]
douanectl client list
douanectl client add <name> [--pools ...] [--accounts ...] [--share pool=percent,...] [--key-file <file>]
douanectl client set <client-id> [--name ...] [--all|--pools ...] [--share ...] [--rotate-key [--keep-old-key]] [--end-old-key]
douanectl client remove <client-id>
douanectl export --output <file>
douanectl restore <file> [--settings]
```

`--url` targets another instance and `DOUANE_MANAGEMENT_TOKEN` supplies the management token. Secrets are read from files, never from arguments.

## Development

```sh
cargo test --workspace --all-targets --locked
```

The dashboard is Svelte 5 in [`dash/`](dash). Changing it needs Node.js 24 and pnpm 11:

```sh
cd dash
pnpm install --frozen-lockfile
pnpm check
pnpm build
```

Commit `dash/build` with the source change, then rebuild Rust to embed it. `pnpm dev` runs the dashboard alone and expects the management API at the same origin or behind a proxy for `/admin/api`. `pnpm mock` serves the built dashboard with sample data on `http://127.0.0.1:5199/admin/`, without douane or any account; the README images come from it.

CI tests Rust on the minimum supported version, checks and builds the dashboard, and builds the Docker image on amd64 and arm64, then runs [`docker/smoke.sh`](docker/smoke.sh) against it; a pull request runs only the jobs its files touch. Tests run against local fake upstreams; they do not prove that a real provider accepts a given account or model.

A release is a tag `vX.Y.Z` equal to the version in `Cargo.toml`: CI runs again, the tested image is published as `X.Y.Z`, `X.Y` and `latest`, and the GitHub release is created.

## Disclaimer

douane is an independent project, not affiliated with Anthropic, OpenAI, Google, xAI or any other provider. Use it with accounts you own and within each provider's terms.

## License

[AGPL-3.0-or-later](LICENSE). The model catalogue in `crates/douane/data` is derived from CLIProxyAPI under the MIT license; see [NOTICE](crates/douane/data/NOTICE). Capabilities of API-key models are read at runtime from [models.dev](https://models.dev) (MIT).
