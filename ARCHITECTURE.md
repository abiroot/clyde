# Architecture

Clyde is a Tauri 2 app: a Rust core (the engine) with a React/TypeScript UI. The
Rust side is the interesting part; the UI is a thin client over it.

## The problem it solves

If you have more than one Claude subscription, switching the *active* account that
plain `claude` uses normally means juggling separate config dirs or re-logging in,
and the configs drift apart.

Claude Code reads its subscription token from one place: the OS keychain item for
its config dir (for the default `~/.claude`, that's the macOS Keychain entry
`Claude Code-credentials`), plus the displayed identity in `~/.claude/.claude.json`
→ `oauthAccount`. So to make `claude` run as a different account, you rewrite those
two things to hold that account's OAuth — in place, preserving everything else.

That is exactly what Clyde does. There is **no proxy** and **no `settings.json`
edit**: Clyde writes the chosen account's credential straight into Claude Code's own
store, and plain `claude` then talks directly to `api.anthropic.com` as that
account — whether or not Clyde is running.

> **Trade-off:** Claude Code reads the keychain credential through a ~30-second
> cache (verified against Claude Code 2.1.222's secure-storage layer), so a
> switch reaches **running sessions within ~30 s** and new runs immediately.
> Two consequences: a long-running session silently continues *as the new
> account* (its quota, its billing), and the session's Claude-in-Chrome browser
> bridge — which re-derives the account identity on every (re)connect — drops
> when the identity changes under it and does not re-pair on its own. The user
> recovers it with `/chrome` → "Reconnect extension", or by restarting the
> session; `set_active_account` reports how many `claude` processes were running
> so the UI can say exactly that. An earlier design used a localhost proxy to
> switch per-request; it was removed in favor of this simpler, proxy-free
> approach.
>
> **Session owners (Claude Code 2.1.341+).** Claude Code now records the login
> each session started on (a `session-owner` transcript row) and, behind the
> server-side flag `tengu_serene_hammock`, stops a session whose login changed:
> "This session belongs to another account, so nothing was sent. Send a message
> to choose which account to use." Left alone, every running session halts at
> the next request after a switch. With **Settings → Sessions → Keep running
> sessions going after a switch** (on by default) Clyde uses Claude Code's own
> two levers (`Core::sync_session_follow`, at startup, before every switch and
> when the setting changes): `CLAUDE_CODE_DISABLE_ACCOUNT_DIALOG=1` in
> `settings.json`'s env, which a session reads when it first checks its owner
> (so it reaches sessions started after it, and provider switches, which can't
> be remembered); and `approvedAccountMoves` in the global config — the keys the
> dialog's "switch without asking from now on" writes,
> `login:<accountUuid>:<orgUuid>>login:<accountUuid>:<orgUuid>`, one per
> direction — for every pair of Clyde's accounts, which is checked on every
> request and so also reaches sessions that were already running. Turning the
> setting off removes only the env key; approvals stay, since some may be the
> user's own.

## Rust modules (`src-tauri/src`)

| Module | Responsibility |
|---|---|
| `model.rs` | Shared types: `Account`, `Credential`, `UsageSnapshot`, and the secret-free view DTOs (`AccountView`, `AppSnapshot`). |
| `vault.rs` | Keychain-backed persistence of Clyde's *own* account list (`keyring` crate). |
| `oauth.rs` | PKCE browser login, profile lookup, and access-token refresh against the Claude OAuth endpoints. |
| `usage.rs` | Parse the `GET /api/oauth/usage` JSON → `UsageSnapshot`. |
| `engine.rs` | The `Core`: in-memory state, the active selection, usage polling, token-refresh machinery, and UI event emission. |
| `claude_sync.rs` | Make a Clyde account the active Claude Code account by rewriting its keychain entry + `.claude.json`. Also self-heals stale legacy proxy integrations. |
| `import_claude.rs` | Discover and import existing logins from Claude Code's own config dirs / keychain entries. |
| `chrome_link.rs` | Read which claude.ai account the Claude-in-Chrome extension is signed into, so the UI can explain why `/chrome` stopped working after a switch. |
| `browser.rs` | Optional account-independent browser tools: find Chrome profiles carrying the Playwright Extension, read its connection token, register Playwright MCP at user scope, and test the connection end to end. |
| `autoswitch.rs` | Pure decision for automatic switching: rules, priority, exclusions, switch-back with headroom. |
| `provider.rs` | Model providers (Kimi Code, Refuseless): keys in the Keychain, live model lists, the settings `env` that routes Claude Code to one (on / blanked / tidied), the `/model` lineup, usage (Kimi plan windows, Refuseless credit). |
| `relay.rs` | Localhost relay (127.0.0.1:47311): injects keys, drops content providers reject, maps model names, translates effort/thinking, and keeps prompt-cache prefixes stable. |
| `routing.rs` | Where requests go: the global provider route, folder pins (`.claude/settings.local.json`), launch pins (`~/.claude/clyde/<target>.json` + `claude-<target>` commands), the `model` / `availableModels` guards. |
| `updater.rs` | Signed self-updates: background checks against GitHub releases, one-click install + relaunch. |
| `commands.rs` | Tauri commands exposed to the UI (the only Rust↔JS surface). |
| `lib.rs` | App wiring: plugins, tray, window behavior, the usage-poll loop. |

## Switching an account

`claude_sync::activate` is the heart of it. Given an account, it:

1. reads the existing `Claude Code-credentials` keychain blob and replaces the
   `claudeAiOauth` object with this account's `accessToken` / `refreshToken` /
   `expiresAt` / `scopes`, writing *this* account's own plan metadata
   (`subscriptionType`, `rateLimitTier`, `isMax`, captured at import) and leaving
   any other top-level keys (e.g. `mcpOAuth`) untouched;
2. updates Claude Code's global config → `oauthAccount` so Claude Code shows the
   right identity.

For (2), Clyde resolves the config file the way Claude Code does (verified
against 2.1.227): `~/.claude/.config.json` when that exists, otherwise
`~/.claude.json`. Earlier versions wrote `~/.claude/.claude.json`, which Claude
Code does not read unless `CLAUDE_CONFIG_DIR` points at `~/.claude` — so the
identity silently went stale while the keychain (the part that actually
authenticates) switched correctly. That file is still updated when it already
exists, so the two can't disagree. The block written includes `accountUuid`,
not just the email: Claude Code compares it against the account its live token
resolves to, and a stale one is what surfaces as "belongs to a different
claude.ai account" on the Chrome bridge.

## Chrome and account switching

Claude Code's browser tools reach the Claude-in-Chrome extension through
`wss://bridge.claudeusercontent.com`, a rendezvous **keyed on account uuid**:
Claude Code joins the room its live token resolves to, the extension joins the
room its own stored `accountUuid` names. Switching accounts moves Claude Code to
a different room and leaves the browser behind, so `/chrome` reports the
extension as not connected.

Clyde cannot move the browser for you. The extension keeps its OAuth tokens in
`chrome.storage.session` (memory-only) and accepts a sign-in only from a
claude.ai page. What it can do is name the problem: `chrome_link.rs` reads the
`accountUuid` the extension persists in its `chrome.storage.local` LevelDB and
compares it to the active account. When Clyde also manages the account the
browser is on, the fix costs one click and no browser interaction — switch Clyde
to it.

### Account-independent browser tools

`browser.rs` sidesteps the rendezvous rather than fighting it. Microsoft's
Playwright MCP, run with `--extension`, connects to its "Playwright Extension"
(Web Store id `mmlmfjhmonkocbjadbfplnigmagldckm`) locally and authenticates with
a per-profile token; nothing on that path carries a Claude account. It is
registered once at **user scope** in Claude Code's global config (via
`claude mcp add --scope user`, with the token in the server's env so Chrome's
approval dialog is skipped), and `write_identity` preserves every key it doesn't
own, so `mcpServers` survives each switch untouched.

The extension keeps its token in its own page's `localStorage` (`auth-token`),
i.e. in the profile's `Local Storage/leveldb`. Clyde finds it with a byte scan of
the `.log`/`.ldb` files (newest first), which covers the uncompressed records
Chrome writes; the UI falls back to a pasted token when that fails. Status
compares the registered token with the profile's current one, so a reinstalled
extension shows up as "Reconnect" instead of silently failing. **Test
connection** spawns the registered command with its env, speaks just enough MCP
over stdio (`initialize`, then `tools/call browser_tabs list`), and reports what
Chrome answered.

The package version is pinned (`MCP_VERSION`) so sessions never run an untried
release. Setup also removes Clyde 1.0's Open Claude in Chrome wiring (its MCP
entry and native-host manifests).

## Auto-switch

`autoswitch::decide` is pure: given the settings, the active id, each account's
latest usage and login health, and whether the user is holding the current
account, it returns `Stay`, `Switch { to, reason }` or `Exhausted`. The engine
calls it after every poll (`Core::auto_switch`) and switches through the same
`set_active` path as a click.

- An account *trips* when its rule's limit is ≥ the threshold, or Anthropic
  reports it `rejected`. Readings older than 10 minutes, or from an account whose
  usage read failed, are never acted on.
- Moving *to* an account needs `HEADROOM` (5) points under its own threshold.
- Switch-back (to a higher-priority account) is skipped while `manual_hold` is
  set — a click in Clyde or an outside `claude /login` sets it; an automatic
  switch clears it — and never runs within 3 minutes of the last switch.

## Updates

`tauri-plugin-updater` with a minisign key: the private key and its password
are the `TAURI_SIGNING_PRIVATE_KEY*` repo secrets (kept locally in
`~/.tauri/clyde-updater.key`, password in the login Keychain under
`clyde-updater-signing-password`), the public key is in `tauri.conf.json`.
`release.yml` builds the signed `.app.tar.gz` and `latest.json`; the endpoint is
`releases/latest/download/latest.json`, so a release only reaches users once it
is published (not while it's a draft). **Losing the private key strands every
installed copy** — they would need a manual reinstall to trust a new key.
## Live usage

So the gauges fill even when no traffic is flowing, `Core::poll_usage` runs on a
120-second loop (`lib.rs`). For each account it calls `GET /api/oauth/usage` — the
same endpoint Claude Code's own status line uses — and parses the JSON
(`{ five_hour, seven_day, ... }`, each `{ utilization 0-100, resets_at }`) into a
`UsageSnapshot`. This sends no messages, so it costs no quota; an earlier version
read rate-limit headers off a throwaway `max_tokens: 1` request, which did.

Before polling, it first reconciles the keychain slot with the vault
(`adopt_active_slot`) — because Claude Code rotates that token on its own, and
Clyde must not fight it over the refresh token. The reconcile is bidirectional
and identity-checked: whichever side holds the newer token generation wins, and
a credential is only ever adopted into the account it provably belongs to.

## Adding accounts

`import_claude` covers the on-machine paths (discover + import from existing config
dirs / keychain entries; or spawn Claude Code's own `/login` in an isolated
profile). `oauth` covers the browser path: a PKCE flow that mirrors Claude Code's
subscription login exactly — these details are load-bearing and were reverse-
engineered from the binary:

- authorize at **`https://claude.com/cai/oauth/authorize`** (not `claude.ai`),
  redirect `https://platform.claude.com/oauth/code/callback`, token exchange at
  `https://platform.claude.com/v1/oauth/token`;
- the query is **form-encoded** (`reqwest::Url::parse_with_params`), the full
  scope set Claude Code itself requests is asked for, in its order (9 scopes as
  of 2.1.346: the earlier six plus `user:plugins user:privacy_consents:write
  org:desktop_config`), and the PKCE **`state` is 32 bytes** — a short state,
  raw-colon encoding, the wrong host, or a scope subset each makes the grant fail
  with a generic "Invalid request format";
- since Claude's access tokens are opaque, an account's email + plan come from
  `GET /api/oauth/profile` after the token is obtained.

Browser- and token-added accounts key their id off the email, so they merge with
the same account if it's later discovered on disk rather than duplicating.

## Token lifecycle

Each account's `refresh_token` lives in Clyde's keychain vault. **Anthropic's
refresh tokens are single-use**: every refresh consumes the old token and issues a
new pair, so whoever holds a stale generation is one refresh attempt away from a
forced logout. Everything below exists to keep all copies on the latest generation:

- `Core::valid_bearer` refreshes an access token when it's within
  `REFRESH_SKEW_MS` (60s) of expiry, serializes concurrent refreshes behind a
  `tokio::Mutex`, and persists the rotated credential. When the account owns the
  keychain slot, the rotation is **pushed back into the keychain**
  (`write_active_credential`, guarded so a `claude /login` the user did in the
  meantime is never clobbered) — otherwise the next `claude` run would try the
  consumed refresh token and log itself out.
- If a refresh of the active account fails, the keychain is re-read and the
  refresh retried once with the live generation — a running `claude` may have
  rotated it after Clyde last synced.
- `resync_credential_from_source` only adopts a source dir's credential when it
  is a strictly newer generation (`Credential::is_newer_than`); source keychains
  go stale the moment Clyde refreshes the account itself.

The UI never sees tokens — only `AccountView` DTOs, pushed over the
`clyde://update` Tauri event.

## Model providers (Kimi Code, Refuseless)

A provider isn't an OAuth account: it's a key (Keychain items `Clyde Kimi`,
`Clyde Refuseless`) and a route. `set_active("kimi")` calls
`routing::enter_provider`, which writes `provider::env_on` into
`~/.claude/settings.json`'s `env` and a `modelPicker` lineup of the provider's
models; switching to a Claude account writes the keychain as usual and then
`routing::leave_provider`: the same keys **empty**, the user's picker and
`model` restored, and an `availableModels` guard of Claude's families.
`Core::effective_active` reports the provider whenever the env routes there,
since the keychain still holds the last Claude login.

Why this reaches running sessions (verified against Claude Code 2.1.312 with
live PTY sessions and mock servers): Claude Code watches its settings files, and
on an `env` change re-applies it into `process.env` and clears its auth caches;
its API client is rebuilt per request from `process.env`. Object.assign
semantics mean a removed key is never unset — hence blanking, and
`provider::tidy` once no `claude` is running. Model aliases
(`ANTHROPIC_DEFAULT_*_MODEL`) remap live; a model a session picked by id
doesn't, which the relay handles (foreign names → the provider's chosen model)
and, on the way back to Claude, the `availableModels` guard (the session falls
back to the default instead of a 404).

Capabilities: Claude Code can't size or configure model ids it doesn't know, so
the env also carries `CLAUDE_CODE_MODEL_CAPABILITIES` (effort, max effort,
thinking per model; `mid_conv_tool_change` off), `CLAUDE_CODE_MAX_CONTEXT_TOKENS`
(the smallest window the provider offers), an auto-compact window
(`CLAUDE_CODE_AUTO_COMPACT_WINDOW`: the card's Compact choice, 256K by default,
never above that window or Claude Code's 1,000,000 ceiling),
`CLAUDE_CODE_DISABLE_1M_CONTEXT=1` (it otherwise assumes the default model is a
1M one) and `CLAUDE_CODE_ATTRIBUTION_HEADER=0`.

`/model` writes its pick into the user's `model` setting. `Core::watch_model_setting`
(every 3 s, on mtime change) restores the user's own value, so new Claude
sessions never start on a name Anthropic doesn't know. The pick stays with the
session that made it — Claude Code holds it in the session and other running
sessions don't follow `model` changes (verified on 2.1.321) — so sessions in
one folder can run different models. Until 1.4 the watcher also made the pick
the provider's model, which moved every session on it.

`modelPicker` is only read from user, `--settings` and managed settings, never
from a folder. While Claude is the global choice and folders are pinned to a
provider, `Core::sync_pin_picker` puts the providers' models in the user's
picker after Claude's lineup (`replaceBuiltInOptions: false`); the user's
`availableModels` guard hides them everywhere except the pinned folders, whose
own allowlist adds them back (Claude Code joins the lists).

Pins: a folder's `.claude/settings.local.json` env outranks the user's and
applies live; flag settings (`--settings`) outrank it too and combine with a
wrapper's own `--settings` (cmux). Auto-switch only edits the user file, so
pins hold. Unpinning removes the keys from the folder and makes sure the user
env names every key (blank on Claude), since a deleted key wouldn't reach a
running session.

Session pins (one running session kept on a Claude account): settings can't
target one process, but every request carries its session's id
(`x-claude-code-session-id`, the same id as `~/.claude/sessions/<pid>.json`;
verified on 2.1.346). While a folder holds a kept session, its local settings
point `ANTHROPIC_BASE_URL` at the relay's `/anthropic/` (with the provider keys
blanked, as for a Claude pin) and set `_CLAUDE_CODE_ASSUME_FIRST_PARTY_BASE_URL=1`,
Claude Code's own switch for treating a base URL as Anthropic. With it a routed
session keeps the full first-party request (beta set, tool search, extended
cache; only its `thread` and `data_flow` bookkeeping fields drop); without it
Claude Code falls back to custom-endpoint mode, which still works. Only
Messages requests go to the base URL; profile, usage and the rest stay direct.
Pins live in `routing.json` keyed by pid plus start time (so a reused pid isn't
taken for the session), are pruned when the process ends (every poll, and while
the Sessions page lists sessions), and the folder goes back to its own pin or to
nothing. `route_folder` is the one writer of a folder's state; `on_exit` takes
routed folders off the relay and startup puts them back. A folder pinned to a
provider can't hold kept sessions (its sessions' model names are the
provider's). The key is in `provider::ENV_KEYS`, so every provider route and
Claude pin writes it blank and a session moved on to a provider stops treating
it as Anthropic.

Logins: Clyde renews or replaces the login in Claude Code's keychain only under
Claude Code's own renewal lock (`~/.claude/.oauth_refresh.lock`, a
proper-lockfile directory, stale after 60 s), and first takes any renewal a
session already made, so the two never send the same single-use refresh token.
A refresh refused with 400/401/403 means the login is gone ("Signed out — sign in
again"); anything else is retried ("Couldn't renew the login; retrying"). The
account a keychain login belongs to is read from `claudeAiOauth.accountUuid`
first, then the config's email. Logs: `~/Library/Logs/Clyde/clyde.log` (never a
token).

The relay (`relay.rs`, paths `/<provider>/…`, optional `/@<model>/`; and
`/anthropic/…`, which sends a kept session's requests to Anthropic with its
account's token and `metadata.user_id` naming that account, and passes every
other session's through untouched):
- drops unsupported content blocks (`tool_addition`: Kimi answers `400 Invalid
  request`, found by capturing and bisecting a real request) and empty messages;
- maps model names the provider doesn't serve to its chosen model, strips `[1m]`;
- effort: the highest level the model offers at or below the requested one, as
  `reasoning_effort` for Refuseless (which ignores `output_config`); thinking
  off becomes `reasoning_effort: off` where allowed, and is dropped for
  thinking-only models (Kimi 400s on it);
- prompt cache (measured on both providers, 2026-10-28): drops the attribution
  line at the top of the system prompt (its per-request fields cost Refuseless
  the whole cache) and, for Refuseless, turns mid-conversation `system` messages
  into `<system-reminder>` text on the user side (Refuseless folds them into the
  system prompt: 0 of ~8K tokens cached with one, 7,936 without). All rewrites
  are pure functions of the request, so prefixes stay identical turn to turn;
  `serde_json`'s `preserve_order` keeps the rest of the body as sent;
- swaps the placeholder token for the real key and streams the response back.

`Core::on_exit` re-points every relayed route (global, folders, launch files)
straight at the provider when Clyde quits; `refresh_routes` moves them back onto
the relay at launch. `cleanup_legacy_integration` (which strips stale localhost
base URLs) spares relay URLs.

Debug builds only: `CLYDE_TEST_KEYS` (JSON of provider keys, skips the Keychain
and the account vault), `CLYDE_TEST_UPSTREAM_<PROVIDER>` and `CLYDE_RELAY_PORT`
run a test copy next to the real Clyde; build it with
`TAURI_CONFIG='{"identifier":"com.clyde.e2e"}'` so the single-instance socket
differs too.

`clyde --switch <who>` and `clyde --pin <target>` reach the running instance through the single-instance
plugin; the switch runs on its own thread because the plugin's accept loop
blocks the runtime worker that would otherwise run it.

