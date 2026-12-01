---
title: Configuration
description: 'Every environment variable of the self-hosted GitHub Actions cache server: API_BASE_URL, storage and database drivers, direct downloads, eviction, token validation, cleanup jobs, the management API, owner allowlist and event log.'
---

Every variable is also a command-line flag of the same name in kebab case, e.g. `API_BASE_URL` is `--api-base-url`. A flag overrides its variable. Run the binary with `--help` to list them all. An empty variable counts as unset.

The server refuses to start on invalid configuration. A missing required value or a value that does not parse exits with code `2`, a conflicting combination of variables with code `1`.

| Variable | Default |
| --- | --- |
| [`API_BASE_URL`](#api_base_url) | required |
| [`PORT`](#port) | `3000` |
| [`HOST`](#host) | all interfaces |
| [`DEFAULT_ACTIONS_RESULTS_URL`](#default_actions_results_url) | `https://results-receiver.actions.githubusercontent.com` |
| [`DEBUG`](#debug) | unset |
| [`STORAGE_DRIVER`](#storage_driver) | `filesystem` |
| [`DB_DRIVER`](#db_driver) | `sqlite` |
| [`ENABLE_DIRECT_DOWNLOADS`](#enable_direct_downloads) | `false` |
| [`DIRECT_DOWNLOAD_URL_TTL_SECONDS`](#direct_download_url_ttl_seconds) | `600` |
| [`EAGER_MERGE`](#eager_merge) | `false` |
| [`MAX_CONCURRENT_MERGES`](#max_concurrent_merges) | `16` |
| [`DOWNLOAD_IDLE_TIMEOUT_MS`](#download_idle_timeout_ms) | `300000` |
| [`CACHE_CLEANUP_OLDER_THAN_DAYS`](#cache_cleanup_older_than_days) | `90` |
| [`CACHE_MAX_SIZE_BYTES`](#cache_max_size_bytes) | unset |
| [`CACHE_FILESYSTEM_MAX_USAGE_PERCENT`](#cache_filesystem_max_usage_percent) | `90` |
| [`ORPHANED_STORAGE_GRACE_PERIOD_HOURS`](#orphaned_storage_grace_period_hours) | `24` |
| [`DISABLE_CLEANUP_JOBS`](#disable_cleanup_jobs) | `false` |
| [`ACTIONS_TOKEN_ISSUER`](#actions_token_issuer) | `https://token.actions.githubusercontent.com` |
| [`ACTIONS_TOKEN_JWKS_URL`](#actions_token_jwks_url) | discovered from the issuer |
| [`ACTIONS_TOKEN_AUDIENCE`](#actions_token_audience) | unset |
| [`SKIP_TOKEN_VALIDATION`](#skip_token_validation) | `false` |
| [`UNSAFE_ALLOW_DIRECT_DOWNLOADS_WITHOUT_TOKEN_VALIDATION`](#unsafe_allow_direct_downloads_without_token_validation) | `false` |
| [`MANAGEMENT_API_KEY`](#management_api_key) | unset |
| [`ALLOWED_OWNER_IDS`](#allowed_owner_ids) | unset |
| [`REQUIRE_OWNER_ALLOWLIST`](#require_owner_allowlist) | `false` |
| [`EVENTS_RETENTION_DAYS`](#events_retention_days) | `30` |
| [`EVENT_QUEUE_CAPACITY`](#event_queue_capacity) | `10000` |
| [`LOOKUP_DEADLINE_MS`](#lookup_deadline_ms) | `0` (off) |
| [`TURBO_ENABLED`](#turborepo-remote-cache) | `false` |
| [`TURBO_TOKEN_SECRET`](#turborepo-remote-cache) | none |
| [`TURBO_TOKEN_SECRET_PREVIOUS`](#turborepo-remote-cache) | none |
| [`TURBO_MAX_ARTIFACT_BYTES`](#turborepo-remote-cache) | `2147483648` |
| [`TURBO_MAX_BYTES`](#turborepo-remote-cache) | `42949672960` |

## Server

### `API_BASE_URL`

- Required
- Example: `http://cache-server.internal:3000`

The URL runners use to reach this server. Upload and download URLs handed to runners start with it, so every runner must be able to reach it.

### `PORT`

- Default: `3000`

The port the server should listen on.

### `HOST`

- Default: all interfaces

The interface the server should listen on.

### `DEFAULT_ACTIONS_RESULTS_URL`

- Default: `https://results-receiver.actions.githubusercontent.com`

The upstream GitHub Actions Results service that requests the cache server does not handle (e.g. artifact uploads/downloads) are transparently forwarded to. On **GitHub Enterprise Server** this must point at your instance's Results host (see [GitHub Enterprise Server](/guides/github-enterprise-server)).

### `DEBUG`

- Optional

Any value enables debug logging.

## Storage and database

### `STORAGE_DRIVER`

- Default: `filesystem`

The storage driver to use for storing cache data. For more information, see [storage drivers](/storage-drivers).

### `DB_DRIVER`

- Default: `sqlite`

The database driver to use for storing cache metadata. For more information, see [database drivers](/database-drivers).

## Downloads and merges

### `ENABLE_DIRECT_DOWNLOADS`

- Default: `false`

If set to `true`, will send a signed URL to the runner. The runner can then download the cache directly from the storage provider. This is useful if you have a large cache and don't want to proxy the download through the cache server.

:::caution
The actions runner needs to be able to reach the storage provider directly to use direct downloads.
:::

A signed URL is a storage credential, so the server refuses to start with both `ENABLE_DIRECT_DOWNLOADS=true` and [`SKIP_TOKEN_VALIDATION=true`](#skip_token_validation), unless [`UNSAFE_ALLOW_DIRECT_DOWNLOADS_WITHOUT_TOKEN_VALIDATION`](#unsafe_allow_direct_downloads_without_token_validation) is set. The filesystem storage driver has no direct downloads.

:::caution[BuildKit on S3 or GCS]
BuildKit's `type=gha` cache resumes a dropped download with an `x-ms-range` header. Azure Blob Storage honors it, but S3 and GCS ignore it and send the whole object, which BuildKit writes at the wrong offset. The build then fails on a corrupted layer. With BuildKit on S3 or GCS, leave direct downloads off. The server itself honors `x-ms-range`.
:::

### `DIRECT_DOWNLOAD_URL_TTL_SECONDS`

- Default: `600`
- Range: `1` to `3600`
- Helm: `config.directDownloadUrlTtlSeconds`

How long a signed direct-download URL stays valid. A shorter lifetime limits the replay of a leaked URL. Clients that fetch the URL some time after receiving it, such as BuildKit, need a longer one.

### `EAGER_MERGE`

- Default: `false`

Cache data arrives in parts. By default the server merges them into one object on the first download, so with `ENABLE_DIRECT_DOWNLOADS` the first restore of every entry is still proxied through the server. With `EAGER_MERGE=true` the merge starts right after the upload completes, and the first restore can be a direct download.

On S3, GCS and Azure Blob Storage the server streams the parts through itself into the merged object, so every upload is read back once. On the filesystem driver the merge is a kernel copy (`copy_file_range`). Eager and lazy merges share the [`MAX_CONCURRENT_MERGES`](#max_concurrent_merges) limit.

:::caution
Every entry occupies twice its size until the parts cleanup job removes the parts, including entries that are never restored.
:::

### `MAX_CONCURRENT_MERGES`

- Default: `16`

How many merges one process runs at once, eager or lazy. Past that limit, restores stream the parts and a later download does the merge.

### `DOWNLOAD_IDLE_TIMEOUT_MS`

- Default: `300000`

Closes a connection whose client has not read a response for this long. `0` disables it.

## Eviction and cleanup

### `CACHE_CLEANUP_OLDER_THAN_DAYS`

- Default: `90`

The number of days to keep stale cache data and metadata before deleting it. Set to `0` to disable cache cleanup. A negative value fails startup.

### `CACHE_MAX_SIZE_BYTES`

- Optional

Hard cap, in bytes, on the total size of finalized cache payloads. When set, the server runs **capacity-based eviction** after each completed upload: if the total exceeds this budget, the least-recently-used cache entries are deleted until usage is back down to 90% of the budget. Recency is the last time an entry was downloaded, falling back to when it was last saved. Entries with an in-progress download are never evicted.

Applies to any storage driver. Leave unset for unlimited object storage, or use `CACHE_FILESYSTEM_MAX_USAGE_PERCENT` below to cap by disk usage instead.

:::tip
Eviction runs _after_ an upload finalizes, so the total may briefly exceed the budget under concurrent uploads. Leave headroom for in-flight uploads.
:::

### `CACHE_FILESYSTEM_MAX_USAGE_PERCENT`

- Default: `90`
- Only applies to the `filesystem` storage driver when `CACHE_MAX_SIZE_BYTES` is **not** set.

Maximum percentage of the storage volume's total capacity (including data outside the cache directory) that may be used before capacity-based eviction starts reclaiming space. Ignored when `CACHE_MAX_SIZE_BYTES` is set.

### `ORPHANED_STORAGE_GRACE_PERIOD_HOURS`

- Default: `24`

How long a storage folder that no database record references must stay untouched before cleanup deletes it. At least `1`.

### `DISABLE_CLEANUP_JOBS`

- Default: `false`

Disables all cleanup jobs. Each job runs once at startup, then once per period:

| Period     | Job                                                                             |
| ---------- | ------------------------------------------------------------------------------- |
| 5 minutes  | Delete uploads without activity for over a minute                               |
| 10 minutes | Delete parts of merged entries, storage locations without an entry, and apply retention policies |
| 1 hour     | Reset stalled merges and expired leases, and prune old events                   |
| 24 hours   | Delete entries older than `CACHE_CLEANUP_OLDER_THAN_DAYS`, and orphaned storage |

## Token validation

### `ACTIONS_TOKEN_ISSUER`

- Default: `https://token.actions.githubusercontent.com`

The OIDC issuer whose signature the cache server verifies on runner tokens. It must match the `iss` claim of a runner's OIDC token exactly. The signing keys are looked up from the issuer's OIDC discovery document (`{issuer}/.well-known/openid-configuration`), so the JWKS location is picked up automatically.

Change this if your runner tokens are not issued by `https://token.actions.githubusercontent.com`:

- **GitHub Enterprise Server**, where tokens are issued by your own instance (see [GitHub Enterprise Server](/guides/github-enterprise-server)).
- **GitHub Enterprise Cloud with a [customized issuer](https://docs.github.com/en/enterprise-cloud@latest/actions/reference/security/oidc#customizing-the-issuer-value-for-an-enterprise)**, where the issuer becomes `https://token.actions.githubusercontent.com/<enterpriseSlug>`. Nothing else is needed: the JWKS stays at the default host, and discovery finds it there.

### `ACTIONS_TOKEN_JWKS_URL`

- Optional
- Default: discovered from [`ACTIONS_TOKEN_ISSUER`](#actions_token_issuer)

Explicit JWKS endpoint, skipping OIDC discovery. You should not need this: the URL is normally discovered from the issuer, and if discovery is unavailable the server falls back to `{issuer}/.well-known/jwks`. Set it only if your deployment serves its keys somewhere neither of those finds. A warning naming the fallback URL is logged when discovery fails.

### `ACTIONS_TOKEN_AUDIENCE`

- Optional
- Example: `https://github.com/my-org`

Comma-separated list of accepted `aud` claims. When set, a runner token must carry one of them. Unset skips the audience check. A value that lists no audience (e.g. `,`) fails startup.

### `SKIP_TOKEN_VALIDATION`

- Default: `false`

Skip verification of the GitHub token used for computing the cache scope. This is useful for testing and development purposes, but should not be used in production. Cannot be combined with [`ENABLE_DIRECT_DOWNLOADS`](#enable_direct_downloads) unless [`UNSAFE_ALLOW_DIRECT_DOWNLOADS_WITHOUT_TOKEN_VALIDATION`](#unsafe_allow_direct_downloads_without_token_validation) is set.

### `UNSAFE_ALLOW_DIRECT_DOWNLOADS_WITHOUT_TOKEN_VALIDATION`

- Default: `false`

Allows `ENABLE_DIRECT_DOWNLOADS=true` together with `SKIP_TOKEN_VALIDATION=true`. Anyone who can reach the server then gets signed storage URLs for any repository's cache. For local testing only.

## Management API

### `MANAGEMENT_API_KEY`

Set this to a random string to enable the management API. Unset or empty disables it. Docs can be found at `https://<your-cache-server-url>/management-api/_docs`.

The API shares the port of the cache protocol, so anything that can reach the cache server can try keys. The key is compared in constant time, 30 wrong attempts within a minute make the API answer `429` to every request (even with the right key) until that minute ends, and no CORS headers are sent. Where it matters, do not publish the port beyond the network that needs it.

`DELETE /management-api/storage-locations/{id}` answers `409` while the storage location is being downloaded.

## Tenancy, events and readiness

These options belong to the W3 fork and are read from the environment only, not as flags. With none of them set, the server behaves like upstream.

### `ALLOWED_OWNER_IDS`

- Optional
- Example: `174719341,98765`

Comma-separated numeric organization ids, as in the runner token's `repository_owner_id` claim (`gh api orgs/<name>` shows it as `id`). Only enforced with [`REQUIRE_OWNER_ALLOWLIST`](#require_owner_allowlist). The ids are added to those stored through `PUT /management-api/allowed-owners`; they cannot be removed through the API. They may use the cache and nothing else: [artifacts](#artifacts) are enabled per owner through the API only. A value that is not a list of numbers fails startup.

### `REQUIRE_OWNER_ALLOWLIST`

- Default: `false`

When `true`, a request whose token names an owner that is not allowed, or no owner, is answered `401` with `{"code":"unauthenticated","msg":"owner not allowed"}`, for lookups and saves alike. The allowed owners are the union of [`ALLOWED_OWNER_IDS`](#allowed_owner_ids) and the stored list. An owner stored with `"cache": false` is refused with the same answer even when this is off. The stored list is read at startup and updated by this process, so a second replica on the same database picks up changes after a restart.

### `EVENTS_RETENTION_DAYS`

- Default: `30`

Days of event history kept; the hourly cleanup deletes older events, in statements of 5000 rows with a short pause between them, so a large backlog does not hold the database. `0` keeps them forever. Disabled by `DISABLE_CLEANUP_JOBS` like every cleanup task.

### `EVENT_QUEUE_CAPACITY`

- Default: `10000`

Events wait in memory for a background writer that inserts them in batches of up to 200 rows or every 500 ms. A request never waits for the database to record an event. When the queue is full, new events are dropped (and logged), so a slow database costs history, not latency. A crash loses the events of its last half second.

### `LOOKUP_DEADLINE_MS`

- Default: `0` (off)

How long `GetCacheEntryDownloadURL` may take. A lookup that exceeds it is answered as a cache miss (`ok: false`), so a job restores nothing and continues instead of stalling behind a slow database or storage backend, and a `lookup_timeout` event is recorded. The lookup is dropped at the deadline; it is safe to drop at any point: its database changes are single transactions that roll back, and a direct-download lease it took is released at once. A timed-out lookup therefore leaves no lease, row or counter behind. Saves and downloads are not affected.

### Turborepo remote cache

Off unless `TURBO_ENABLED=true`; off, every path under `/v8` answers 404. Turning it on requires `TURBO_TOKEN_SECRET` (at least 32 bytes). An owner uses it only with the `turbo` flag of `PUT /management-api/allowed-owners` (default `false`).

- `GET`, `HEAD` and `PUT /v8/artifacts/{hash}`, `POST /v8/artifacts` (batch query `{"hashes":[...]}`), `POST /v8/artifacts/events` (accepted and discarded) and `GET /v8/artifacts/status` speak the protocol of the `turbo` client. The bytes are stored under `turbo/<ownerId>/<hash>/blob`, the metadata in `w3_turbo_artifacts` with the key `(ownerId, hash)`. The tenant is the owner of the token; `teamId` and `slug` are ignored.
- `Authorization: Bearer <jwt>`: an HS256 token with `iss` `zr-dashboard`, `aud` `zr-turbo`, `own` (numeric owner id), `mode` (`rw` or `ro`), `exp`, `ep` (the owner's epoch) and optionally `repo`, `lease` and `run`. The header `kid` (`current` or `previous`) picks `TURBO_TOKEN_SECRET` or `TURBO_TOKEN_SECRET_PREVIOUS`; without a `kid` both are tried. To rotate a key, move it to `..._PREVIOUS`, set a new `TURBO_TOKEN_SECRET`, and remove the old one when its tokens have expired.
- Answers: `401` for a missing, malformed, wrongly signed or expired token; `403` with `remote_caching_disabled` for an owner without the flag or a token of a revoked epoch (turbo stops asking for the rest of its run); `403` with `forbidden` for a `PUT` with a `ro` token; `404` for an unknown hash; `413` above `TURBO_MAX_ARTIFACT_BYTES` (default 2 GiB).
- `POST /management-api/turbo/revoke` with `{"ownerId":"174719341"}` raises the owner's `turboEpoch` and returns it; tokens minted for an older epoch are refused. `PUT /allowed-owners` keeps the epoch.
- Limits: `TURBO_MAX_BYTES` (default 40 GiB) is what all turbo artifacts may occupy together, and the policy field `turboMaxBytes` (default 30 GiB) what one organization may (set per owner, or in the global policy; policies naming a repository do not apply). An upload that cannot fit is refused with `403` and `remote_caching_over_limit`; otherwise the least recently read artifacts (of the organization, then of everyone) are evicted after each upload, and again by the scheduled policy cleanup. `turboIdleTtlDays` (default 14) expires artifacts that were not read for that long, `turboUntrustedTtlDays` (default 3) those written by a token with the optional claim `"trusted": false`. The trust bit is stored per artifact; artifacts of untrusted tokens are readable like any other. Turbo's bytes count towards `CACHE_MAX_SIZE_BYTES` when it is set.
- Observability: events `turbo_hit`, `turbo_miss` (a `GET` and each hash of a batch query; `HEAD` is not logged), `turbo_put` and `turbo_rejected` (`scope` is the reason: `bad_token`, `flag_off`, `epoch`, `read_only`, `over_limit`, `too_large`) in `GET /management-api/events`; metrics `turbo_requests_total{result}`, `turbo_stored_bytes`, `turbo_put_bytes_total`, `turbo_auth_failures_total` and `turbo_analytics_events_total` (no tenant labels). `GET /management-api/turbo/usage?ownerId=&top=` lists artifacts, bytes, cap and the last 24 hours per organization. `DELETE /management-api/turbo/artifacts?ownerId=&olderThanDays=&all=&dryRun=` deletes (dry run unless `dryRun=false`; audited as `purge_turbo_artifacts`).
- `scripts/turbo-smoke.sh` drives a real `turbo` binary against a server (`SERVER_BIN=<binary>` starts a throwaway one): miss, upload, remote hit, partial hit, read-only token, bad, expired and revoked tokens, and an unreachable server.

### Policies

`GET /management-api/policies` returns `{"items":[...]}`; `PUT` with the same shape replaces the whole list atomically (`400` for a limit below 1, a non-numeric `ownerId` or the same policy twice). An item is `{"ownerId":"174719341"|null,"repoId":"123"|null,"maxBytes":..|null,"keepNewestPerVersion":..|null,"prScopeTtlHours":..|null,"idleTtlDays":..|null,"shareAcrossRepos":"off"|"default-branch"|"all"|null,"artifactRetentionDays":..|null}`; ids may be sent as numbers (`400` for any other `shareAcrossRepos`). Both ids `null` is the global default.

For each entry, each limit comes from the most specific item that sets it: owner and repository, then repository, then owner, then the default. `null` defers to the next item. The limits:

- `idleTtlDays`: delete entries not restored or saved for that long.
- `prScopeTtlHours`: the same for entries whose scope starts with `refs/pull/`.
- `keepNewestPerVersion`: keep only the newest N saves of each repository, scope, version and key family. The key family is the key without its run-specific tail: trailing `-` separated segments are dropped while they are a hex string of 6 or more characters with a letter in it (a hash), a number of 8 or more digits (a run id) or a UUID; a short number (an attempt) is dropped only right behind one of those. `pnpm-cache-Linux-x64-123baa0095a0` is in family `pnpm-cache-Linux-x64`, `deps-ubuntu-abc123def` in `deps-ubuntu` and `zr-canary-46235780074-1` in `zr-canary`; the first segment is always kept. Keys that differ before the tail, such as one per operating system, are separate families, so N=2 keeps two caches of each. A short number on its own is part of the key, so matrix legs such as `deps-node-18` and `deps-node-20`, or `deps-ubuntu-20-04` and `deps-ubuntu-22-04`, are separate families. A tail word that is also valid hex of 6 or more letters (`decade`) is taken for a hash.
- `artifactRetentionDays`: the longest a [self-hosted artifact](#artifacts) is kept; resolved like the others, 30 without a policy. It is applied when the artifact is uploaded.
- `maxBytes`: a size cap. On an item with a repository it caps that repository; on an owner-only item it caps the owner's total across repositories; on the default item it is the cap of each repository without one of its own. Over the cap, the least recently used entries (last restore, else last save) are deleted until usage is at 90% of it. Sizes are the payload bytes recorded at upload.

Enforcement is the `cleanup:policies` task, every 10 minutes (and at startup), in this order: age limits, keep-newest, repository caps, owner caps, then the global [`CACHE_MAX_SIZE_BYTES`](#cache_max_size_bytes) or filesystem budget. A cap can therefore be exceeded for up to ten minutes. Deletions use the same guards as every other cleanup: an entry whose data a download or merge is reading is skipped and judged again by the next run. Entries saved before owners were recorded have no owner, so only repository and default items apply to them, owner-only caps do not count them and a delete by `ownerId` does not match them; use `repoId` filters for that data. An entry whose size was never recorded counts as 0 bytes toward caps, so they may evict less than the real disk use suggests. [`DISABLE_CLEANUP_JOBS`](#disable_cleanup_jobs) disables the task.

### Sharing across repositories

`shareAcrossRepos` lets a restore fall back to entries of the other repositories of the same organization. It is resolved like the limits (owner and repository, repository, owner, default; `null` inherits), and without any policy it is `off`, which keeps upstream's behaviour of a cache per repository. It is read when a restore misses, from a copy of the policies refreshed every 10 seconds. A `PUT` takes effect at once on the process that received it; on other replicas a change, including setting `off`, can take up to 10 seconds to stop sharing.

- `off`: only the repository's own entries.
- `default-branch`: also entries other repositories saved from their default branch, as far as the token shows (see below). It is not a guarantee: the server sees only the token, not the workflow trigger, so a `pull_request_target`, `workflow_run` or `issue_comment` workflow that runs pull request code with a default-branch write token saves entries that count as default branch. Do not use sharing in an organization where such workflows build or cache untrusted code.
- `all`: also any entry of another repository, whatever scope it was saved under, including pull request and feature branch entries. Use it only if every repository of the organization is trusted with the others' caches: a job that can save a poisoned entry in one repository can then feed it to the rest.

The order of a restore is fixed. First the repository's own entries, exactly as before: the key over the token's readable scopes, then each restore key as a prefix. Only if that finds nothing is the organization searched: entries with the same `ownerId`, another repository, the same `version`, an exact match of the key before a prefix match, then the same for each restore key, the entries saved from a default branch before the others, then the newest first (the `default-branch` mode only has the former). An entry of the repository itself therefore always wins, even over a newer or more exact entry of another repository. Entries of another organization, and entries saved without an owner (before owners were recorded, or by a token that names none), are never served, and a token without an owner never shares. The [owner allowlist](#allowed_owner_ids) is unaffected. Saves are unchanged: always the repository's own write scope.

An entry is recorded as saved from the default branch (`savedFromDefaultBranch`, shown by the cache entry endpoints) when the saving token's only grant is writable and is not a `refs/pull/` or `refs/tags/` scope: a job on the default branch gets one scope. A job on another branch or a pull request also gets a read-only grant of the default branch next to its writable one, so it is not recorded as the default branch. That a feature-branch token always carries the default-branch read grant is UNVERIFIED against real tokens; if one lacked it, its saves would count as default branch. Entries from before this setting existed are recorded as `false`, so `default-branch` serves nothing until they are saved again. This inference is UNVERIFIED for tag, `schedule` and `workflow_dispatch` runs against live GitHub tokens; where unsure it records `false`, which only keeps an entry out of `default-branch` sharing.

A restore served this way is logged as `restore_hit` or `restore_partial` with `orgShared: true` and `sourceRepoId` set to the repository the entry belongs to (`repoId` stays the requesting repository, `scope` is the entry's scope). Every other event has `orgShared: false` and `sourceRepoId: null`.

### Tenancy and event endpoints

All need the `X-Api-Key` header ([`MANAGEMENT_API_KEY`](#management_api_key)) and are listed in the OpenAPI docs.

- `GET /management-api/allowed-owners` returns `{"ownerIds":[...],"owners":[{"id":"174719341","cache":true,"artifacts":false}],"envOwnerIds":[...],"enforced":true}`. `PUT` replaces the stored owners, takes effect at once and survives restarts. It takes `{"owners":[{"id":"174719341","cache":true,"artifacts":false}]}` (`cache` defaults to `true`, `artifacts` to `false`), or the original `{"ownerIds":["174719341"]}`, which means cache only, or both (an id in both takes its flags from `owners`); at least one of them is required. `ownerIds` in the answer lists every stored id whatever its flags, so a client that edits it and writes it back through `ownerIds` resets all flags to cache only: write `owners` back instead.
- `GET /management-api/events` lists events, newest first: `ownerId`, `repoId`, `runId`, `jobId`, `kind`, `since` (milliseconds since the Unix epoch), `limit` (1 to 500, default 100) and `cursor` (the `nextCursor` of the previous page). The response is `{"items":[...],"nextCursor":null}`. `kind` is one of `restore_hit` (exact key), `restore_partial` (found by a restore key or key prefix), `restore_miss`, `save` (finalized, with its size), `save_rejected` (no write scope, reservation conflict or unknown upload), `artifact_upload` (an artifact was finalized, with its size), `artifact_download` (a download URL for an artifact was issued to a job), `lookup_timeout` (a lookup exceeded [`LOOKUP_DEADLINE_MS`](#lookup_deadline_ms) and was answered as a miss) and `auth_rejected`. An item has `id`, `at`, `kind`, `key`, `version`, `scope`, `ownerId`, `repoId`, `runId`, `jobId`, `runnerId`, `bytes`, `durationMs`, `sourceRepoId` and `orgShared` (see [sharing across repositories](#sharing-across-repositories)); those that do not apply are `null` (`orgShared` is `false`). A restore names the matched key (the requested key on a miss); `durationMs` is the lookup time, or for a save the time from reservation to finalization. `ownerId`, `runId`, `jobId` and `runnerId` come from the token's `repository_owner_id`, `run_id`, `job_id` and `runner_id` claims. An `auth_rejected` event is logged only for a token whose signature was valid (so it carries those claims), and at most once per job and minute; requests with a missing or invalid token are not logged.
- `GET /management-api/cache-entries` items carry `sizeBytes` (`null` until the data is merged), `createdAt` (the last save of the key, in milliseconds) and `lastAccessedAt` (the latest download of the data, else the save) besides the entry's columns. `sort` (`lastAccessed`, `size` or `created`) and `order` (`asc` or `desc`, default `desc`) reorder the list; without `sort` it is newest save first. `scope` filters by exact ref (`refs/heads/main`), `keyPrefix` by key prefix.
- `GET /management-api/usage` takes `groupBy` (`owner`, the default, `repo` or `scope`), `ownerId` and `repoId`, and returns `{"items":[{"ownerId":..|null,"repoId":"..","scope":"..","entries":3,"bytes":160,"artifacts":2,"artifactBytes":900,"lastAccessedAt":..|null}],"totalBytes":..,"totalArtifactBytes":..}`, largest first. `artifacts` and `artifactBytes` count [self-hosted artifacts](#artifacts) apart from the cache (`bytes` and `totalBytes` never include them); they are present when grouping by `owner` or `repo`, where an owner or repository with only artifacts has an item with 0 `entries`. `repoId` is present when grouping by `repo` or `scope`, `scope` when grouping by `scope`; `ownerId` is `null` for entries saved before owners were recorded. `bytes` are the payload sizes recorded at upload; `lastAccessedAt` is the latest restore of the group's data, else the latest save.
- `DELETE /management-api/cache-entries` takes `key`, `version`, `scope`, `repoId`, `ownerId`, `keyPrefix` and `scopePrefix` (query or JSON body), all of which must match; prefixes are case-sensitive and literal. With no filter it answers `400` unless `all=true`. It returns `{"deletedEntries":2,"deletedBytes":30}`. `DELETE /management-api/cache-entries/{id}` deletes one entry, and answers `404` without an audit row for an id that does not exist. `GET /management-api/cache-entries` accepts the same filters except `all`, in the order `updatedAt` descending, then `id`.
- Every management deletion (bulk, by id, of a storage location, and of an artifact: action `delete_artifact`), every `PUT` of policies or allowed owners, and every cleanup run that evicted entries by policy (one summary row, actor `cleanup`, action `policy_eviction`, with the count per reason in `filter`) writes an audit row naming the `x-actor` request header (default `api`). `GET /management-api/audit?limit=` (1 to 500, default 100) returns `{"items":[{"at","actor","action","filter","deletedEntries","deletedBytes"}]}`, newest first. Filter values of a bulk delete may be at most 512 characters (`400` otherwise).

Entries and uploads record the saving token's owner (`ownerId`, also shown by the cache entry endpoints); entries saved before the upgrade have none until they are saved again.

### `GET /health/ready`

Answers `200 ready` when the database answers a query and storage can write, read back and delete an object, all within one second; otherwise `503`. The answer is reused for two seconds, so polling it does not multiply the probes. Use it for alerts and load balancers. `GET /health` still only says the process is up.

## Artifacts

The fork can also store the artifacts of `actions/upload-artifact` and `actions/download-artifact` v4 and later (the `ArtifactService` of the same Twirp API), for the organizations that opt in. It is off for everyone until an owner is stored with `"artifacts": true` through `PUT /management-api/allowed-owners`, whether or not [`REQUIRE_OWNER_ALLOWLIST`](#require_owner_allowlist) is on, so installing this version moves no one's artifacts off GitHub. For every other owner, and for a request whose token does not verify or names no owner, the artifact requests are forwarded to GitHub unchanged, like every other request the server does not handle.

**Self-hosted artifacts are not GitHub artifacts.** They do not appear on the run page or in GitHub's REST API (`GET /repos/.../actions/artifacts` and the artifact download endpoints do not know them), and the `artifact-url` output of `upload-artifact` points at a GitHub page that does not exist (404). `download-artifact` works inside the run, and from other runs only through GitHub's API, which does not see them: a workflow that downloads an artifact of another run (`run-id`, `github-token`) needs the artifact on GitHub. Use the [management API](#artifact-endpoints) or the dashboard to inspect, download and delete them. `actions/upload-pages-artifact` and `actions/deploy-pages` also use the artifact service: keep those workflows on an owner without artifacts, or have the runner leave them alone.

- **Scoping.** An artifact belongs to its repository and workflow run, and its name is unique within them (a second upload of a name is `409`; `overwrite: true` deletes first). Every request carries `workflow_run_backend_id` and `workflow_job_run_backend_id`; the run must be the token's `Actions.Results:<run>:<job>` scope (`scp` claim) or the request is refused `403` and logged as `auth_rejected`. `CreateArtifact` and `FinalizeArtifact` also need the token's own job; the other three accept the job that uploaded the artifact, because that is the job id `@actions/artifact` sends from a later job. `CreateArtifact` accepts `version` 4 and 7 (toolkit 6.x sends 7); both are stored as v4. `ListArtifacts`, `GetSignedArtifactURL` and `DeleteArtifact` only see the artifacts of the token's own run, so a job can read what earlier jobs of its run uploaded and nothing else, and never another run, repository or organization.
- **Storage.** The zip is uploaded as blocks to a signed URL on this server, like a cache entry (same block upload handlers, same storage driver, in a folder of its own), and downloaded with a plain `GET` of the URL `GetSignedArtifactURL` returns (`/artifact-download/{secret}`; the secret is the capability, like a cache download URL). Artifacts are never merged, evicted for the cache budget or counted in it: with the filesystem driver and no `CACHE_MAX_SIZE_BYTES`, though, the budget is a share of the disk, which artifacts also fill. A deletion while a download is running can cut that download short. Range requests are not served.
- **Retention.** The expiry an upload asks for (`expires_at`, from `retention-days`) is capped at the policy's [`artifactRetentionDays`](#policies), and an upload that asks for none gets that long (default 30). Expired artifacts disappear from every endpoint at once and are deleted by the `cleanup:artifacts` task, every 10 minutes. The finalized size is the one stored; the digest is the `sha256:` hash `upload-artifact` sends.
- **Capacity.** Artifacts are never evicted, only expired or deleted. With `CACHE_MAX_SIZE_BYTES` set, `CreateArtifact` answers `429 resource_exhausted` while the stored artifact bytes (all owners, expired-but-not-yet-cleaned ones included) are at or above that size; the cache budget itself is enforced separately and does not count artifacts.
- **Events.** `artifact_upload` when an upload is finalized (with `bytes`) and `artifact_download` when a download URL is issued, both with the job's `runId` and `jobId`, `key` set to the artifact name.

### Artifact endpoints

- `GET /management-api/artifacts` takes `ownerId`, `repoId`, `runId` (the numeric run id of the token, as in GitHub's run URL), `runBackendId`, `name`, `limit` (1 to 500, default 100) and `cursor`, and returns `{"items":[...],"nextCursor":null}`, newest first, without expired artifacts. An item is `{"id":12,"ownerId","repoId","runId","jobId","runBackendId","jobBackendId","name","version":4,"sizeBytes","digest","createdAt","expiresAt"}`, times in milliseconds since the Unix epoch.
- `GET /management-api/artifacts/{id}/download` streams the zip (`application/zip`, `content-length`, `content-disposition: attachment; filename="<name>.zip"`), `404` for an unknown or expired artifact. Not audited.
- `DELETE /management-api/artifacts/{id}` deletes the artifact and its data and answers `{"id":12,"deletedBytes":2048}`, or `404` without an audit row. The audit row has action `delete_artifact`, the `x-actor` header, and `{"id","name","ownerId","repoId","runId"}` as its filter.

Driver-specific variables are on the [storage driver](/storage-drivers) and [database driver](/database-drivers) pages.
