# Strøm TODO

Consolidated from [codebase-review-2026-03-01.md](codebase-review-2026-03-01.md) and development memory.
Last updated: 2026-06-03.

---

## Security

- [ ] **Caller input rendered into an action `env:` value can name a `ref+` secret reference** (pre-existing, found in the Codex review of `fix/worker-state-lines`, 2026-12-09). The server renders `env:` templates such as `X: "{{ input.x }}"`; the worker then resolves every env value that starts with `ref+` through `vals` (`stroem-worker/src/secrets.rs`, called from `executor.rs` before the runner starts). A caller who can trigger such a task can pass `ref+…` as input and have the worker resolve any reference its credentials can read; the script then sees the secret and can print it to the job log, state or artifacts. Fix options: resolve `ref+` only in values whose `ref+` comes from the workspace YAML (not from a rendered input/state/output value), or mark rendered values so the worker skips them. The e2e fixture `state-lines` works around it with a literal `v:` prefix.
- [ ] **Configurable per-route auth rate limits** — limits are hard-coded in `build_api_routes` (login 3 s/burst 10, refresh 2 s/15, logout/me/OIDC 3 s/20, API keys 1 s/60); only an all-or-nothing `auth.rate_limit.enabled` switch exists (tests, 2026-10-06). `/api/auth/me` is JWT-authenticated yet limited per IP, and the UI calls refresh + me on every page load, so the limit caps page loads per IP. User deferred per-route config.
- [ ] **`ClientIpExtractor` trusts client-supplied `X-Forwarded-For` / `X-Real-IP`** — the first value from any client is used, so a client can pick a fresh rate-limit bucket per request and bypass the login brute-force limit. Needs a trusted-proxy setting.
- [ ] **Refresh-token rotation has no grace window** — `auth::refresh` deletes the old token before issuing the new one, so a refresh request the browser aborts after the server processed it (navigation mid-restore) logs the user out on the next page load (401). Consider a short reuse window.
- [x] **Double render of action defaults** (R26) — `merge_action_defaults` rendered string defaults twice. Real reach: in production the defaults context is `{"secret": owner_secrets}` only, so the caller-`input` smuggling vector was latent; the reachable effect was an owner secret whose resolved value contains `{{` being evaluated a second time. Fixed in PR #8; tests `template::tests::merge_action_defaults_renders_a_string_default_exactly_once`, `template::tests::test_merge_action_defaults_renders_a_self_referencing_default_once`, integration `test_xws_task_default_is_rendered_exactly_once`.
- [x] Verify `merge_action_defaults`-style double rendering does not exist elsewhere — `render_value_deep` has no other caller; task-input `merge_defaults` renders once.
- [ ] Task-input OBJECT defaults' nested templates are not rendered by `merge_defaults`, while action object defaults are (pre-existing difference).
- [ ] **`vals` deadline is classified secret-class by the PinStore** — the deadline's type is lost inside `ValsFailure` (`TimedOut` is still classified secret-class by `is_vals_failure`), so a `vals` timeout becomes `PinUnavailable` (secret-class) although `docs/internal/architecture/git-refs.md` says a deadline is never secret-class. Decide and align (spec 2026-10-06 § 3.7).
- [x] **Worker logs rendered secret values at INFO/WARN** — `execute_step` is `#[tracing::instrument]`ed on the full `ClaimedStep`, whose `action_spec.env` already contains rendered secrets (DB passwords, SMTP creds, API keys). Every log line inside the span carries them in plaintext (seen in prod `stroem-worker` pod logs 2026-09-02). Fixed: sensitive fields on `ClaimedStep`/`ClaimResponse` and the worker-API request bodies are `stroem_common::secret::Secret<T>` (`redact` crate) so `Debug` is redacted by construction; `execute_step` span is `skip_all` with id fields; server handlers `skip(state, req)`. Wire format unchanged (`serialize_opt_secret`).
- [ ] **Config secrets are plain `String`s** — `AgentProviderConfig.api_key` (stroem-agent), `WorkerConfig.worker_token`, server `jwt_secret`/`refresh_secret`/OIDC `client_secret`/`worker_token`. Nothing `Debug`-logs the config today, but a stray `{:?}` would leak them. Wrap in `stroem_common::secret::Secret<String>` (config crate deserialize is transparent) — follow-up to the worker-log fix.
- [x] **Tera render errors can leak secret values into persisted step errors** — Tera's `try_get_value!` embeds the offending value in filter errors: `{{ secret.db.host | round }}` yielded ``Filter `round` was called on an incorrect value: got "db.internal.prod"``. Every claim-time render failure formatted that chain with `format!("{:#}", e)` and handed it to `fail_claimed_step`, which persisted it to `job_step.error_message` + `retry_history`, wrote it to the job log, and returned it in the 422 body; `redact_response` masked `error_message` but not `retry_history`. Fixed at the choke point: `fail_claimed_step` now takes the `WorkspaceSet` and scrubs known secret values (`workspace_set::redact_secrets_in_str`, sharing the primitive with `redact_json`) before anything is logged, persisted or returned, so the value never reaches the database — all five claim-time render paths covered. `redact_response` also masks `retry_history` now, for rows written before the fix. Regression tests: `test_claim_render_error_does_not_leak_secret_values` (integration, exercises the real claim endpoint), `test_redact_response_redacts_retry_history`, and three unit tests on the primitive incl. the empty-secret guard.
- [x] **Cascade-time render errors do not scrub connection secrets reached via `{{ input.* }}`** — residual of the 2026-09-11 render-error scrub. `cascade::run` and `fail_task_step` scrub with `collect_config_secret_values` (the workspace's own `secrets:`), because they are pure / transaction-scoped and cannot build a `WorkspaceSet`. Job input can also carry RESOLVED connection values, and a `secret: true` connection property reached through `{{ input.conn.password | round }}` in a `when:`, `for_each:`, `type: task` input or approval message would still be quoted verbatim in the persisted error. The claim-time paths do not have this gap — `fail_claimed_step` uses the full `collect_redaction_values(&ws_set)`. Fix needs the connection-property schema at cascade time; job-detail redaction (`redaction::job_redaction`, formerly `redact_response`) masks `error_message` + `retry_history` on read in the meantime, so the exposure is the job log and the DB row, not the job-detail API. **Closed 2026-10-06 by the Tera 2 upgrade:** template errors are value-free by construction (fixed category, position, at most a type or filter name), so a cascade-time render error can no longer quote a connection secret.
- [ ] **`fail_task_step`'s two render-error callers have no dedicated regression test** — the `type: task` step-input and approval-message paths (`settlement/dispatch.rs`) are covered by the shared primitive's unit tests and by scrubbing at the choke point, but neither was driven by its own failing test the way the claim path (`test_claim_render_error_does_not_leak_secret_values`) and the cascade path (`when_condition_error_does_not_leak_secret_values`) were. Needs a testcontainer fixture with a suspended approval step.
- [ ] **Rendered secrets in Kube pod spec `env`** — the Kube runner passes rendered `env` (incl. secrets) as plain pod env vars, readable via `kubectl describe pod` by anyone with pod read access in the runner namespace. Consider projecting them through a per-step ephemeral `Secret` object (owner-ref'd to the pod) instead.
- [x] Worker token exposed in K8s pod spec — moved to env var
- [x] WebSocket log streaming has no auth — added AuthUser extractor
- [x] CORS allows Any origin — restricted to configured base_url
- [x] OIDC state cookie missing Secure flag — conditional on HTTPS
- [x] Refresh token in localStorage — moved to HttpOnly cookie
- [x] Pod manifest overrides can escalate privileges — blocklist added
- [x] `subtle::ct_eq` short-circuits on length — SHA-256 hash before compare
- [x] No rate limiting on auth endpoints — per-IP via tower-governor
- [ ] Secrets passed as env vars to containers (visible in pod spec, /proc/environ)
- [ ] Webhook secret accepted in query string (logged by proxies) — deprecate in favor of Authorization header
- [ ] No per-worker authorization: any worker can complete any step, access any workspace
- [ ] Refresh tokens not invalidated on password change (30-day window)
- [x] Error messages leak internal details — `AppError::Internal` logs server-side, returns generic "Internal server error" to clients
- [ ] `vals` CLI executed via PATH — susceptible to binary replacement
- [x] `file_path` not shell-escaped in `build_container_file_cmd` — interpolated raw into `sh -c` strings. Fixed: `shell_escape()` applied in non-passthrough branches. Passthrough (exec-form) branches unaffected.
- [x] `interpreter_override` not shell-escaped at point of use in container commands — validation restricts charset to `[a-zA-Z0-9._\-/+]` which is safe. Added SECURITY comment at interpolation sites documenting the invariant.
- [ ] **Worker state endpoints trust a caller-supplied `job_id`** (git refs, accepted risk) — `GET /worker/state/{ws}/{task}?job_id=`, `GET /worker/global-state/{ws}?job_id=` and both uploads derive the state partition from whatever job the caller names, under the shared worker token, so any worker can read or write any job's state partition — now per ref too. Same trust model as before (the NULL partition was already open to any worker), widened to ref partitions. Follow-up: bind the job to the calling worker's claim. See also "No per-worker authorization" above.
- [ ] **Redaction closure: known gaps** (git refs spec § 7.4) — (1) an event-source emitted job has no lineage link to its consumer job, so a ref'd consumer step's output copied into the emitted job's input is not followed; (2) retention deletes a source before its receivers and the lineage FKs are `ON DELETE SET NULL`, so in that window a receiver's closure loses the deleted source's pins; (3) agent task-tool children skip `MAX_TASK_DEPTH` (pre-existing) — a deeper tree now hits the closure's depth bound and fails closed (everything masked) instead of leaking.
- [x] **Task-retry lineage edge is stamped after the retry job commits** (fixed 2026-10-05: `CreationMode::Retry` links the chain inside the creation transaction) — `settlement/retry.rs::create_retry_job` commits the retry job (with the failed job's replayed input, which can carry a hook payload) before a separate transaction stamps `retry_of_job_id`. In that window — or for good if the second transaction fails — the retry job's redaction closure misses its original. Stamp the link inside the creation transaction.
- [ ] **`hook_chain_depth` does not follow `retry_of_job_id`** (pre-existing) — a task retry resets the hook-chain count, so an indirect T ↔ U `on_error` cycle with `retry:` escapes `MAX_HOOK_CHAIN_DEPTH`. The redaction closure's retry-hop cap (33) fails closed on such chains; a hook + retry interleave can need 36 hops.
- [x] **Plaintext secrets behind derived `Debug`** — `redaction::RedactionMemo` and `JobRedaction::Values` derive `Debug` over plaintext secret values (`docs/internal/architecture/templating-and-secrets.md` § Secrets in logs, `Secret<T>` convention). Hand-write redacting impls, as `Pinned` does, or wrap the values. — Fixed (final review M3): hand-written impls print counts only; test `redaction::tests::redaction_debug_never_prints_secret_values`.
- [ ] **Re-run status oracle** (git refs, T20) — for a caller holding a source job UUID, re-run answers differ by case: unknown → 400 `Source job … not found`; pinned + denied → 404 `Task not found`; unpinned + denied → 403. Existence and pinned-ness are observable (no job data). Follows the chosen check order (ACL first on the pinned path); recorded as a known oracle.
- [x] **Pinned re-run / restart authorise on the SOURCE's `task_folder` only** — the folder the task declares at the re-resolved commit (the new job's `task_folder`) is not checked, so a task moved into a stricter folder on its branch can still be re-run or restarted by a user allowed the old folder. `TODO(git-refs)` in `web/api/pinned_source.rs`. — Fixed (final review I3): both entry points also require `Run` there (`tasks::require_task_run`); test `pinned_rerun_and_restart_require_run_on_the_folder_at_the_new_commit`.
- [ ] **`[pin]` job-log lines can expose the git remote URL** — the claim's Released / CapReached lines and settlement's `not available yet` line carry the `PinUnavailable` text, scrubbed only of secret values; libgit2 errors can quote the remote URL and `git_auth` values are not in the redaction set. Visible to anyone with View on the task.
- [ ] **`PinUnavailable` can carry loader text** — a `sops`/`vals` failure is classified transient (for its first hour, then `PinLoadFailed`, which is withheld) and its message lands in `[pin]` lines (scrubbed with the live set), despite the "no config text" comments on `redaction::pin_failure_log_text` / `pin_error_for_user`. Audit the message or withhold it like `PinLoadFailed`.
- [ ] **Single-step hook jobs are authorised as `_hook:{action}` at the root folder** (pre-existing, recorded by the git-refs audit, spec § 7.9) — a rule granting the root `_hook:*` grants View on every hook payload of that workspace, and so on the source step errors it quotes, even when the source job's own folder is denied.
- [x] **`rmcp` 1.8.0 — unauthenticated session-table leak DoS (GHSA-9pj6-vhgr-3mwh, high)** — the server's `/mcp` endpoint (`crates/stroem-server/src/mcp/mod.rs`) uses `LocalSessionManager`, the vulnerable Streamable-HTTP server transport: `handle_post` allocated a session before validating the request body and never released it on validation failure, so any unauthenticated malformed JSON-RPC POST leaked one session-table entry permanently — real remote DoS. Fixed by bumping `rmcp` 1.8.0 → 3.4.0 (Cargo.toml workspace dep), which also carries the fix for `stateful_mode`/`legacy_session_mode` (renamed; our config already ran stateless, migrated to `.with_legacy_session_mode(false)`). Two other rmcp advisories in the same alert batch were assessed and don't apply here: GHSA-33f5-2c5q-wgwj (OAuth resource-metadata spoofing) only affects rmcp's `auth` client feature, which we don't enable; GHSA-9g45-5xwm-f3wc (custom-header leak on cross-origin redirect) only affects the `custom_headers` config field, and our MCP client (`crates/stroem-agent/src/mcp_client.rs`) only sets the standard `auth_header`/`Authorization`, already excluded from redirect forwarding by reqwest's default policy. API migration: `rmcp::model::Content`/`RawContent` → `ContentBlock` (flat enum, `.as_text()`/`.text()` helpers replace the old `Annotated<RawContent>` wrapper), `ServerInfo` → `ServerConfig` (deprecated alias removed from use). Full workspace test suite (2000+ tests, all crates + integration) green after the bump; `cargo fmt`/`clippy -D warnings` clean.
- [ ] **CodeQL still analyses inline `#[cfg(test)]` modules** (2026-10-17) — `paths-ignore` (`.github/codeql/codeql-config.yml`) excludes test code by path only, so the four modules that produced alerts were moved to sibling `tests.rs` files (`validation`, `workspace_set`, `auth`, `local/validate`). Every other inline test module is still analysed. If alerts come back from another file, move that module the same way, or try the Rust extractor option `CODEQL_EXTRACTOR_RUST_OPTION_CARGO_CFG_OVERRIDES=-test` in `codeql.yml` (documented as "disable a cfg setting"; not verified to drop `cfg(test)` code from extraction).
- [ ] **Dependabot #159: `rsa` 0.9.10 (RUSTSEC-2023-0071 / GHSA-c38w-74pg-36hr, Marvin attack) stays open by decision 2026-12-09 until `openidconnect` 4.1.1 ships** — `rsa` < 0.10 comes from `jsonwebtoken` 11.1.0 (`features = ["rust_crypto"]`) and `openidconnect` 4.0.1; the latest release, 4.1.0, still needs `rsa ^0.9.2`. The upstream fix is on openidconnect-rs `main` (b2ed575e, PR #259, rsa 0.10); its release PR ramosbugs/openidconnect-rs#265 (4.1.1) is still open. Low risk until then: Stroem does no private-key operation through the Rust `rsa` crate (git SSH keys go through libgit2/libssh2, not this crate). Its JWTs are HS256 with `auth.jwt_secret` (`from_secret` in `auth.rs`, `oidc.rs`, `oauth/token.rs`), OIDC authenticates with the client secret, and RS256 is verify-only with the IdP's public key. When 4.1.1 ships, in ONE PR: bump `openidconnect` to 4.1.1 (lock-only under `"4"`) and `jsonwebtoken` 11 → 12 in the workspace `Cargo.toml` (12.0.0 needs `rsa ^0.10`). jsonwebtoken 12 is breaking: `EncodingKey`/`DecodingKey` reject empty HMAC keys (config already enforces a `jwt_secret` of at least 32 bytes, `String::len` in `config.rs`), stricter `sub`/`iss`/`aud` typing, unknown `crit` extensions are rejected, new rust-crypto crate majors. That PR needs a token-compatibility regression test, because open sessions and mixed replicas in a rolling deploy depend on it: the login access JWT (`auth::create_access_token`), the OIDC state cookie JWT (`oidc::create_state_jwt`) and the MCP OAuth access JWT (`oauth/token.rs`, one format for the grant and refresh paths, with `aud`/`iss`/`scope`/`client_id`), minted with jsonwebtoken 11 as fixed strings with a far-future `exp`, still decode after the bump, and the same claims still encode to the same strings (HS256 is deterministic, so this covers both directions). The same PR also needs an RS256 test for the OIDC callback's ID-token check (`web/api/oidc.rs`, `id_token.claims(&client.id_token_verifier(), &nonce)`), because that path moves to `rsa` 0.10 with the openidconnect bump: an ID token signed with a test RSA key verifies against a JWKS that holds its public key, with the nonce. Refresh tokens are opaque DB tokens, not JWTs. No `[patch.crates-io]`, and do not dismiss the alert.
- [ ] **Out-of-range `"css-what": "^8.1.0"` and `"css-select": "^7.0.0"` overrides in `docs/package.json`** (Dependabot #164–#166, 2026-12-11; #171–#176, 2026-12-28) — svgo 4.1.0 (the latest svgo) still declares `css-what ^7.0.0` and `css-select ^6.0.0`. css-what 7 is vulnerable, and css-select 6 needs `domutils ^3.2.2` while the domutils fix is in 4.1.0; css-select 7 depends on `css-what ^8` and `domutils ^4.0.2` (the lock holds 4.1.2; the range alone still admits the vulnerable 4.0.2). All of them are ESM-only (Node >= 20.19). Verified before merge: the docs build does not call svgo (`experimental.svgOptimizer` is not set, Astro imports svgo lazily) and `docs/dist` was byte-identical before and after each of the two changes; svgo uses only `is` / `selectAll` / `selectOne` of css-select, none of the exports that 7 removed; a Node 22 smoke test of svgo `optimize()` / `querySelectorAll()` (ESM and CJS entries) gives the same output as with css-select 6.0.0 + domutils 3.2.2, with one accepted difference: a selector with a part that can never match (`:hover`, `:link`, `[a^=""]`, `:not(*)`, also nested as in `:not(:hover)`) could throw a `TypeError` in the css-select 6 ESM build (it cannot read the named exports of the CommonJS `boolbase` 1) and now gives the same result as the css-select 6 CJS build. By design css-select 7 also changes `:enabled` (form elements only) and adds `:lang()` and `:nth-child(… of S)`. Do not override `nth-check` / `boolbase`: `hast-util-select` needs `nth-check ^2`, so two copies are correct. Remove both overrides when an svgo release depends on css-select `^7` and css-what `^8`; then check that `docs/bun.lock` still holds one css-what >= 8.1.0 and one domutils >= 4.1.0.

## Architecture

- [ ] **json input type follow-ups (spec 2026-10-06 § 13, Architecture)** — plain action hooks never get action defaults or connection resolution (the hook job's task is `_hook:<action>`, which claim cannot find); first claim of a step whose task or flow step was removed passes raw template text to the worker, for every field type (needs a persisted "step.input is raw" marker, or to fail that first claim); the per-config scrub set (`collect_config_secret_values`) walks workspace secrets only, never `secret: true` connection properties, so a connection secret in a cascade / dispatch / hook / event-source error is not scrubbed there (pre-existing); the secret / connection re-run sentinel leaves a field absent when the source lacks it even when required with no default — only `replay_fields` returns 400 (moving the sentinel onto `replay_fields` gives it the same rule).
- [ ] **Agent: typeless `json` tool properties** — if an LLM provider rejects typeless tool-parameter properties, add a per-provider fallback (spec 2026-10-06 D9).
- [x] Job+step creation wrapped in DB transactions
- [x] Worker graceful shutdown via CancellationToken
- [x] Workspace watcher cancellation tokens
- [x] Runner cancellation mechanism (shell/docker/k8s active kill)
- [x] Worker HTTP client request timeouts
- [x] Terminal job handling consolidated into `run_terminal_job_actions`
- [x] `blocking_read()` in async fn fixed — uses async `read().await`
- [x] `block_in_place` in spawned tasks — uses `spawn_blocking`
- [x] Multi-language inline scripts: `type: shell` → `type: script` with `language`, `dependencies`, `interpreter` fields (Python, JS, TS, Go)
- [x] Single-server bottleneck: leader election via pg advisory locks (`leader.rs`); cross-replica events via LISTEN/NOTIFY (`events.rs`) for cancellation, log fan-out, workspace cache invalidation; `/healthz` leader-aware; Helm defaults `replicas: 2` + PDB + preStop + topology spread. See `docs/src/content/docs/operations/high-availability.md`. Remaining for full live-tail HA: shared log volume (RWX EFS/NFS) so log chunks > 7 KB stream cross-replica.
- [x] No metrics/Prometheus endpoint — implemented in v0.15.12. Lean inventory (9 metrics: HTTP RED on `/api/*`, jobs created/completed counters, leader/workers/in-flight/ready/bg-task gauges). Hybrid recording (counters inline via `metrics` facade; gauges sampled at scrape time with 2s timeout per query, queries parallelized via `tokio::join!`). `metrics-exporter-prometheus = "0.18"` no-default-features. Default auth: worker-token Bearer; opt-out via `metrics: { public: true }`. Helm `serviceMonitor.enabled`. See `docs/src/content/docs/operations/metrics.md` and `docs/superpowers/specs/2026-05-19-prometheus-metrics-design.md`.
- [x] No proper health check — `GET /healthz` with DB ping + scheduler/recovery liveness via `BackgroundTasks` atomic flags
- [x] Log retention: local JSONL grows unbounded; no cleanup after S3 upload — `retention_cleanup` in `recovery.rs` deletes local logs and S3 archives for terminal jobs older than `log_retention_days`
- [ ] No API versioning (`/api/` with no version prefix)
- [ ] DB transactions only for job+steps creation; other paths still have TOCTOU races
- [ ] `AppState` is a God Object — no compile-time capability enforcement. Re-confirmed 2026-09-11 (18 fields, 43 files) but deliberately not pursued as a standalone split; see "Corrections to earlier records" in the 2026-09-11 architecture review.
- [x] Error responses — `AppError` enum in `web/error.rs` with `IntoResponse`, all handlers migrated, internal details sanitized
- [x] Step-level timeout, job-level timeout, and cron concurrency policy
- [x] Retry failed workspace loads — placeholder entries with `load_error`, watcher retries on each poll cycle
- [x] Workspace retry: watcher uses `.unwrap()` on `load_error` lock — aligned with `.unwrap_or_else(|e| e.into_inner())` pattern
- [x] Workspace retry: `get_revision()` gated by `load_error` — returns None for errored workspaces
- [x] Workspace retry: documented `names()` excludes `GitSource::new()` failures, `list_workspace_info()` includes both
- [ ] No heartbeat failure → worker re-registration logic
- [x] Store workspace revision (git SHA / folder content hash) on job creation — enables linking jobs to the exact config/scripts version, diffing between runs, and detecting stale workers running old code
- [x] Move agent dispatch from server to workers — workers now claim agent steps, execute LLM calls, and manage MCP connections. Server only validates provider names. stroem-agent crate holds shared dispatch logic.
- [x] No default timeout for running jobs/steps — added `default_step_timeout` / `default_job_timeout` to `ServerConfig` (capped at 24h / 7d). Resolved into a `JobDefaults` Copy struct threaded through `create_job_for_task` / `create_child_job_for_task` / `handle_task_steps`. Applied at job-creation time so the DB row carries the effective timeout (visible via API, enforced by the existing recovery sweep). Hooks, retries, and `type: task` sub-jobs all inherit. Explicit `flow_step.timeout` / `task.timeout` wins. `None` = no default (existing behaviour). 7 unit tests + 5 integration tests.
- [x] Folder workspace revision pinning — server-side TarballCache keyed by (workspace, revision), workers download pinned revision via `?revision=` query param, ClaimResponse includes job revision, stale cache entries cleaned up during retention sweep
- [ ] Step retry is honoured only on the seven `fail_step` paths; `propagate_to_parent` (child failed), `fail_task_step` (dispatch failure) and approval dispatch/render failures bypass it. Decide whether `type: task` / approval steps should retry on those paths (transition candidate). Pre-existing; surfaced during the step-cascade design review 2026-09-08. **`type: task` part done 2026-12-09 (Phase B, task step retry):** a current child's `failed` and a step timeout while the current child is live retry with a new child (`JobStepRepo::fail_or_retry_task`); a cancelled child and every dispatch failure (`fail_task_step`) do not (spec 2026-12-09 D1). The approval part is still open.
- [ ] Approval steps with `retry` configured: a rejected or timed-out approval with budget left returns to `ready` but is excluded from worker claim and from the unmatched-step sweep, and `handle_approval_steps` runs only inside `orchestrate_after_step`, which the retry path skips — the job wedges unless another step completes. Pre-existing. Either reject `retry` on approval steps in validation or re-dispatch the approval on `RetryScheduled`. Surfaced by the fail-or-retry final review 2026-09-08.
- [ ] **Action-level `retry:` is never range-checked** — `validate_retry_config` (1..=10 attempts, delay ≤ 1h) runs on step- and task-level `retry:` only; an action's `retry` reaches `build_step` unchecked (`max_attempts: 50` → 49 retries; `max_attempts: 0` panicked job creation until `retry_cols` saturated it to no retry, 2026-12-09; a saturated `i32::MAX` budget no longer overflows the `[retry]` log counters, which count in `i64`). Found 2026-12-09 (task-step-retry Phase A). Adding the check is an error, so it can break a workspace that loads today: decide error vs. warning. Since Phase B, `build_step` clamps a `type: task` row's budget to the validated range (`clamp_task_retry`, spec 2026-12-09 D9); worker rows are still unchecked.
- [ ] **Cancellation is not durable** (Codex review, 2026-12-09; pre-existing for every cancel path: API, job timeout, recursive child cancel, orphan cleanup) — `Settlement::cancel` commits the job `cancelled` (`JobRepo::cancel`), and only then retires `pending`/`ready` and server-managed steps, signals running workers through the in-memory `cancelled_jobs` set + NOTIFY, and cancels children. If the server stops between those writes, nothing resumes the rest: recovery lists only live jobs, and `check_cancelled` reads only the in-memory set, so a healthy worker's running step is never killed (it ends on its own). Since 2026-12-09 a claim of a `ready` row of the cancelled job cancels it and its siblings and runs terminal handling, so the job is finished once a worker polls; the running worker step is still not killed, and a server-managed `running` row (a `for_each` placeholder, a `type: task` step) that the interrupted cancel did not reach keeps the drain gate closed, so the job gets no terminal handling. Phase 2.1 does not resume it either: it lists only children whose job row is still live. Options: `check_cancelled` falls back to the job row, or a recovery phase that finishes an interrupted cancel (cancelled job with non-terminal steps or live children).
- [ ] **A claim dropped between its commit and its response strands the step `running`** (Codex review, 2026-12-09; pre-existing for every claim) — `claim_ready_step` commits `running` with the worker's id; if the worker hangs up before the handler answers (during `JobRepo::get`, or anywhere before the pinned selection's own task), the worker never got the step and keeps heartbeating, so stale-worker recovery does not fail it. It stays `running` until its step timeout (none without `timeout` / `default_step_timeout`); under a cancelled job it keeps the drain gate closed. Only the pin load (`select_pinned_claim_configs`) and the terminal-job branch (`cancel_claim_of_terminal_job`) run in their own task.
- [ ] **Cancelling a large job tree is serial and unbounded** (Codex review, 2026-12-09; pre-existing) — `Settlement::cancel` recurses over every live descendant one by one, each with an `advance` that can wait on a cold pin. Recovery Phase 2.1 (stale task children) checks its budget and beats only between roots, and Phase 3 (job timeouts) beats between jobs and has no budget at all (it cancels every timed-out job it lists), so one root with hundreds of live descendants (a `for_each` over `type: task`) can hold the sweep, timeout enforcement and the recovery heartbeat during a git outage. Options: beats inside the recursion, or cancel descendants breadth-first across sweeps.
- [ ] **A cancelled job's agent step that waits for task tools is left `ready`** (Codex review, 2026-12-09; pre-existing) — the recursive cancel settles the tool child, and `Settlement::propagate`'s `agent_tool` branch puts the agent step back to `ready` without reading the agent's job status. Since 2026-12-09 the next claim of the row cancels it instead of running it, so no LLM work runs under the cancelled job; until an agent-capable worker polls, the row stays `ready` under a terminal job. Fix: in that branch, mark the step `cancelled` when its job is no longer `pending`/`running`.
- [ ] **A child that settles at creation can lose its own terminal handling** (Codex review, 2026-12-09; pre-existing, narrow) — an all-skipped `type: task` child is `completed` at creation and relies on its creator's `reconcile` to claim it (`dispatch::handle_task_steps_pass` drops the `CreatedJob`). If recovery fails the parent step in that window (a timeout), `get_settled_descendants_with_running_parent_step` no longer lists the child (its parent step left `running`), and the orphan cleanup skips it (already terminal). No worker callback is left, so the child's `on_success` hook, completion metric and log archive can be missed. With task step retry (Phase B) a timeout during the child's initialisation can also make it stale (its step goes back to `ready` or runs a later attempt), and reconcile lists only the current child, so the same loss is reachable once per attempt (spec 2026-12-09 § 5.1). Fix: reconcile claims a drained, unclaimed child whether or not its result can still update the parent.
- [ ] **The task-level retry delay does not apply to a retry job's root `type: task` / approval steps** (code reading, 2026-12-09) — `settlement::retry::create_retry_job` stamps `retry_at` on the retry job's `ready` steps AFTER creation, but creation already dispatched the root task steps (child created, step `running`) and suspended the root approval steps; the task dispatch claim ignores `retry_at` at attempt 0 (the due rule of task step retry, spec 2026-12-09 § 4.2, reads it only at `retry_attempt > 0`). So such a retry runs at once, whatever `delay` says. Since Phase B the stamp is `GREATEST(retry_at, …)` (`JobStepRepo::delay_ready_steps`), so it never shortens a step's own retry delay. Pre-existing; the `retry_at` stamp after creation is already noted under § Retry Mechanism.
- [ ] **A stop during a `type: task` child's initialisation leaves it `pending`** (task step retry spec 2026-12-09 § 5.1; pre-existing for every first child) — creation commits the child (and, since Phase B, the claim), then initialises it: its own dispatch, approval suspension, settlement at creation. A server stop in between leaves a `pending` child; if its only root is an approval, nothing starts it, and the parent step waits until its step timeout (none by default). With retry this is reachable once per attempt. Options: a recovery phase that initialises a `pending` child with no started step, or initialise in the creation transaction where possible.
- [ ] **A templated task ref resolved by a losing dispatcher can choose the commit** (task step retry spec 2026-12-09 § 5.1; pre-existing) — the job-wide pin memo (`job_ref_pin`, first writer wins) is written before the step stamp, so a dispatcher that then loses its claim can still choose the commit that later steps of the job use. A retry never resolves the ref again (§ 4.9), so retry adds no new case.
- [ ] **A long `advance` in recovery Phases 4.5 / 4.6 can read as a stall** (task step retry spec 2026-12-09 § 5.1; pre-existing) — those phases beat once per job; an `advance` whose child initialisation runs longer than recovery's stall threshold (`max(1800, 5 × sweep_interval_secs)`) fails `/livez`. The retry loop beats per row through `retry_wake::beat()` (only inside its scope); recovery is unchanged. Option: a recovery scope with the same per-row beats.
- [ ] **Concurrent `advance` calls of one job duplicate `on_suspended` hooks and can run terminal handling inside a cancel** (task step retry spec 2026-12-09 § 5.1; pre-existing for any two concurrent events of a job) — two `advance` calls can both see an approval (or an agent `ask_user`) step become `suspended` and both fire its hooks; an `advance` between a cancel's job write and its step writes can run the job's terminal handling (hooks, log archive) before the cancel's log line. A slow approval render failure and the approval message write are not guarded on the step's status. The retry loop is one more leader-only, sequential caller, like recovery's phases.
- [ ] **A parent job can settle without `started_at` when its task child finishes first** (Codex implementation review round 3 of task step retry, 2026-12-09; known limit by user decision) — after the child's creation transaction commits, `job_creator::create_job_for_task_inner` marks the parent `running` (`JobRepo::mark_running_if_pending_server`), before the child's initialisation. In that window, or when that write fails transiently (it is logged, not returned, because the committed child must still be initialised), a child whose step a worker on any replica finishes can settle the parent from `pending`: the later update matches no row, the parent has no `started_at`, and the duration statistics (`started_at IS NOT NULL`, `JobRepo` stats queries) do not count it. The job timeout is not affected (`get_timed_out_jobs` lists `pending` jobs from `created_at`). Spec 2026-12-09 § 4.2 keeps the update after the commit: an `UPDATE` of the job row after the claim's `FOR SHARE` could deadlock two dispatchers of one parent. Options: the parent's `pending → running` `UPDATE` first in the creation transaction, before the `FOR SHARE` (it then commits with a winning claim and rolls back with a lost one; a lock-order change, so a spec revision), or a terminal job write that sets `started_at = COALESCE(started_at, …)`.
- [ ] **A lost `COMMIT` acknowledgement of a task child's creation leaves the child uninitialised** (Codex implementation review round 3 of task step retry, 2026-12-09; known limit by user decision) — if PostgreSQL commits the claim and the child but the reply is lost (the connection drops), `tx.commit()` returns an error without the `ChildCommitted` marker, so dispatch classifies it as a pre-commit failure and tries to fail a `ready` row; the write misses (the row is `running`), and the committed child is never initialised. The end state is that of the § 5.1 entry "A stop during a `type: task` child's initialisation" above: a `pending` child and a `running` step until its step timeout. On f70dd8bc (Phase A, two transactions) a lost acknowledgement of the child transaction healed (the step failed from `running`, Phase 2.1 cancelled the child); a lost acknowledgement of the claim transaction did not. Option: a "commit outcome unknown" path that fails the row from `running` or `ready` with the stamp and attempt guard and compensates the child if its row exists.
- [ ] **A legacy worker `for_each` placeholder can be claimed and run** (Codex implementation review round 3 of task step retry, 2026-12-09; pre-existing, unchanged since f70dd8bc) — the worker claim SQL (`JobStepRepo::claim_ready_step`, `job_step.rs`) has no `for_each_expr IS NULL` guard, so a worker-action `for_each` placeholder that the pre-Phase-A timeout bug reset to `ready` at attempt ≥ 1 can be claimed and run once more when its `retry_at` is due (a script that reads no `each` value runs beside its instances). Phase A creates no new such row; the task step retry rollout precondition query lists them. Do not add the guard to the claim SQL alone: the unmatched-step sweep mirrors it (AGENTS.md tripwire).
- [ ] `fail_step` callers other than approval reject pass `expected = []`, so a late failure report (e.g. a worker completion racing a recovery timeout) can revive a `completed`/`cancelled`/`skipped` step into a fresh `ready` retry — identical to the old unguarded `mark_failed`. Consider `expected = [Running, Suspended]` at the recovery and completion sites. Surfaced by the fail-or-retry final review 2026-09-08.
- [ ] Cascade concurrency hardening (advisory lock, row-locked verification, cancellation/task-retry lock order) — spec `docs/superpowers/specs/2026-09-08-cascade-concurrency-hardening-design.md`. Cheaper after candidate 9 of the 2026-09-11 architecture review, which concentrates the write surface this spec attaches to.
- [ ] Remove the `Option<&WorkspaceConfig>` mode from `on_step_completed` (test-only; ~80 call sites pass `None`) — settlement branch.
- [x] Move `build_step_render_context` out of `job_creator.rs` (render-context candidate); `cascade.rs` and `job_creator.rs` currently reference each other. Superseded by candidate 4 of the 2026-09-11 architecture review — the move is one part of consolidating all four render-context builders. — deleted; `render_context::build` owns the context (2026-09-14)
- [ ] Recovery's `mark_failed` on timed-out steps is unguarded and can overwrite a `completed` row.
- [ ] **Reserved step names** — reject flow steps named `input`/`secret`/`state`/`global_state`/`job`/`each` at validation (render_context::FRAMEWORK_KEYS); retires the collision class in the render-context spec §6. Belongs with the validation-module candidate.
- [ ] **Task-state storage hardening** — per-snapshot keys, download by claim-supplied key (wire change), prune surviving-reference check, extractor policy, backfill of pre-047 `state_json`. Problem statement: `docs/superpowers/specs/2026-09-13-task-state-storage-hardening-design.md`.
- [ ] **`DispatchEnv` for settlement dispatch** — `handle_task_steps`, `handle_task_steps_pass` and `dispatch::init` now take 8 parameters each (`#[allow(clippy::too_many_arguments)]` ×3 added in the render-context work); `workspaces`, `pool`, `workspace_config`, `workspace_name`, `defaults`, `snapshots` are one per-entry dispatch environment the state tier already bundles as `Settlement`. A `DispatchEnv<'a>` collapses five arguments and removes all three allows.
- [ ] Cross-workspace `type: task` carried lifecycle risks (same exposure as any `type: task` child today, sharpened by cross-team ownership) — problem statement `docs/superpowers/specs/2026-09-16-task-step-lifecycle-hardening-design.md`:
  - [x] Double dispatch: two concurrent settlement passes can both see a step ready and both create a child. Closed for `type: task` steps 2026-10-23 by `JobStepRepo::claim_task_dispatch` (winner-only `ready` → `running`, conditioned on the task stamp the dispatcher resolved with; since 2026-12-09 `claim_task_dispatch_tx`, in the child's creation transaction). Approval dispatch is still unclaimed (`mark_suspended`).
  - [x] A stale dispatcher can fail a winner's step after another dispatcher already succeeded. Closed for `type: task` steps 2026-10-23: `fail_task_step` writes through `JobStepRepo::fail_task_dispatch` — `ready` before the claim, `running` after it, each only while the row carries the task stamp the dispatcher resolved with.
  - [x] Dispatch is not crash-safe: a crash between marking the step `running` and the child's commit leaves a `running` step with no child and no automatic repair. Closed 2026-12-09 for a crash between the claim and the child (task step retry, spec § 4.2): the claim runs in the child's creation transaction (`JobStepRepo::claim_task_dispatch_tx`). A stop after the commit, during the child's own initialisation, is still open (§ 5.1), and a lost `COMMIT` acknowledgement of that transaction ends the same way (entry "A lost `COMMIT` acknowledgement of a task child's creation" above).
  - [x] A child missed by cancellation's enumeration snapshot when committed just after it, by a dispatcher working from an earlier readiness read. Closed for `type: task` children 2026-12-09 (task step retry, spec § 4.2): the claim locks the parent job `FOR SHARE` and needs it live, so a cancel that commits first makes the claim lose, and a claim that commits first is seen by the cancel's child scan.
  - [x] A timed-out parent step does not cancel its child, and a stale child can settle a retried replacement attempt. Closed 2026-12-09: recovery Phase 2.1 cancels stale children (Phase A), and every child result checks the child's attempt stamp `job.parent_step_attempt` (Phase B).
  - [ ] A job whose task vanished mid-run is not settled by its own steps and stays `running` until a job timeout or an operator cancel.
  - [ ] A child suspended at creation (its first step is an approval) fires no `on_suspended` hook.
  - [ ] Terminal claim and the write to the parent step are not atomic; a crash between them loses that delivery. The parent step stays `running` until its step timeout, which then fails it without retry: a terminal current child is not "live" (task step retry spec 2026-12-09 § 4.4, § 5.1). The same holds for a stop after the child's last step but before its terminal handling.
- [ ] `settlement::dispatch::fail_task_step` never calls `append_server_log`, so `type: task` dispatch failures reach `job_step.error_message` but never the job log (pre-existing; found scrubbing the Task 10 tests for cross-workspace `type: task`).
- [ ] Ancestry-based cycle detection for cross-workspace `type: task` chains — rejected for now: bounded indirect recursion guarded by `when` is a legitimate pattern it would break; today's only bound is `MAX_TASK_DEPTH` (10).
- [ ] Atomic `(config, revision)` read on `WorkspaceManager` — a reload between reading the config snapshot and the revision (cross-workspace `type: task` dispatch, and top-level execute) can pair a stale config with a newer revision.
- [ ] **A job pins its FILES at creation but reads its CONFIG live** (found investigating prod job `7b468338`, 2026-09-24). Pinned when the job is created: `job.revision`, every cross-workspace `job_step.action_revision` (`job_creator.rs`, `for_each` instances copy the placeholder's), the step rows, and `job_step.action_spec`. Read from whatever revision is loaded at claim/advance time: the task's flow (`Settlement::resolve` → `depends_on`/`when`/`for_each`/`continue_*`), the flow-step `input:` templates (`rendering::render_step_input` renders the LIVE flow step; the persisted `job_step.input` is only a fallback), action input defaults and connection-typed inputs (`prepare_step_action_input`, live owner action), secrets, connections, MCP servers and hooks. A `type: task` child is built from the config current at DISPATCH time; a foreign child also gets the owner's current revision. So a job that spans a reload runs old scripts with new wiring, and a renamed input or a new required action field can fail a job mid-way. Fix direction: pin a config snapshot per `(workspace, revision)` (it could share storage with the tarball fix under Bugs) and resolve claims and cascades against the job's pinned revision. **Partly addressed by git refs** (spec `2026-10-02-git-refs-design.md`, merged `51243e5`, 2026-10-05): a job created with `ref:` (`job.git_ref` set) reads its config from its pinned commit everywhere — `Settlement::resolve`, claim, dispatch, hooks, task retry, approvals — through `WorkspaceManager::config_for(ws, Some(&PinRef))` and the PinStore. Jobs without `ref:` still read the LIVE config. Remaining fix direction: resolve every git job's config through the PinStore at its `job.revision` (the store can load any commit still on the remote); folder workspaces have no commit to pin and need a snapshot instead.
- [ ] Same-workspace object values in connection-typed inputs are trusted pass-through, cross-workspace `type: task` inputs included — only a cross-boundary value is required to be a connection name.
- [ ] `JobRepo::list_children` runs on every job detail request, even for jobs with no `type: task` steps.
- [ ] `WorkspaceManager::replace_config_for_test` does not bump `get_revision` — test-only helper, but a gap if a test asserts on revision after using it.
- [ ] Offline `stroem validate` emits two warnings, not one, for a hook action that wraps a `type: task` action naming an unresolved dotted task (once for the hook, once for the wrapped action) — cosmetic, both warn rather than fail.
- [ ] MCP `execute_task` (`crates/stroem-server/src/mcp/tools.rs` ~:524) maps every job-creation error to `internal_err`, so the precise `400`-worthy phrases from cross-workspace `type: task` resolution (`unknown workspace`, `has no task`, self-reference, `resolve connection`) reach MCP clients as internal errors instead of the same 400 the REST API returns — pre-existing, sharpened by cross-workspace `type: task`. Fix: route through `classify_execute_error` (`web/api/mod.rs`) before mapping to an MCP error code.
- [ ] **MCP `rerun_job` takes no inline file objects** (2026-11-21) — a `type: file` override must be a `file_id` from `create_upload_url`. `execute_task` stores inline files (`store_inline_files`) after its own Run check, but for a re-run the Run check lives inside `web/api/rerun.rs::rerun_job`, after the source checks and the pin re-resolution. Fix: let the shared function call back after its Run check (or return the resolved task first) so the tool can store inline files there.
- [ ] **`stroem-api rerun` replays by the SOURCE's field names** (2026-11-21) — it sends `replay_fields` = the source's `raw_input` keys minus the overrides, so a field the task dropped answers 400 (`replay_fields names a field the task does not declare`), and a field the task newly requires is not caught (re-run creation does not check required fields). MCP `rerun_job` replays by the destination task's schema (`rerun::Replay::Unset`) and has neither problem. Fix: an additive REST request field for `Replay::Unset`, released replicas-first (an old replica ignores an unknown field and would run the job with only the overrides).
- [ ] **No integration test for approving an agent `ask_user` step** (pre-existing, noted 2026-11-21) — the agent branch of `web/api/approve.rs::approve_step` (inject the answer into `agent_state`, mark the step `ready`) is reached by REST and MCP `approve_step`, but only `extract_agent_response` has unit tests.

## Simplification (from codex review 2026-03-17)

- [x] Workspace load state: add `is_healthy()` helper on `WorkspaceEntry` to eliminate repeated 6-line guard pattern in 5 accessors
- [x] Extract shared `scan_and_merge_yaml_files()` from `folder.rs` and `library.rs` — deterministic sorted merge order
- [x] `useAsyncData`: keep as-is — 3 call sites, acceptable abstraction tax, stale-response guard is non-trivial
- [x] Merge duplicate API tests: consolidated into `ui/src/lib/__tests__/api.test.ts`, deleted duplicate
- [x] Delete unused UI components: removed `dropdown-menu`, `select`, `collapsible` (367 lines); kept `sheet` (used by sidebar) and `command` (used by combobox-field)
- [ ] Trim sidebar.tsx: 772 lines, 24 exports, only 13 used (46% unused) — low priority

## Code Quality / Rust

- [x] **Repo functions without a production caller after task step retry** (2026-12-09) — `JobStepRepo::claim_task_dispatch` (the two-transaction claim, replaced by `claim_task_dispatch_tx`; only `stroem-db/tests/templated_refs_test.rs` and `stroem-server/tests/git_refs_empty_ref_test.rs` call it) and `JobStepRepo::mark_failed_if_running` (no caller since `propagate` uses `task_step_failed`). Remove them, and move their tests to the new functions. Done 2026-12-09: both removed; their claim tests run `claim_task_dispatch_tx` now (same assertions, at attempt 0).
- [ ] **`stroem-server` declares the `notify` crate but does not use it** (cargo reports `unused dependency notify`; found 2026-12-09, pre-existing). Remove the dependency if nothing needs it.
- [ ] Drop the `source_id` fallback in `settlement/hooks.rs::hook_chain_depth` once every deployment has run a release with migration 048 for longer than `retention.job_days` — until then pre-048 servers (rolling deploy) and not-yet-expired rows can have a hook job with NULL `source_job_id`.

- [x] `context(format!(...))` → `with_context(|| ...)`
- [x] `unwrap()` in production code → `expect()` with invariant description
- [x] Connection pool sized (max=20, min=5)
- [x] Worker tarball extraction wrapped in `spawn_blocking`
- [x] `notify` uses default features (no macos_fsevent hardcode)
- [x] Log file handles cached in DashMap (no open/close per append)
- [x] JSONL log lines use LogEntry struct (no intermediate Value allocation)
- [x] `action_type`, `status`, `source_type` are all String — ActionType/SourceType/JobStatus/StepStatus enums with Display/AsRef/FromStr
- [x] Workspace config deep-cloned on every `get_config_async` — returns `Arc<WorkspaceConfig>`
- [x] UUID parsing boilerplate repeated 6 times in worker API — uses Axum `Path<Uuid>` extractor
- [x] Business logic mixed into web handlers — extracted `rendering.rs` module from `claim_job`
- [x] No validation of `worker_token` length, `jwt_secret` strength, or timeout minimums — `validate()` on ServerConfig/WorkerConfig
- [x] `get_step_log` reads entire file into memory to filter by step name — line-by-line BufReader streaming
- [x] S3 download reads entire object into memory for decompression — streaming GzDecoder + BufReader
- [x] LogBroadcast channels grow unbounded — bounded broadcast + DashMap cleanup already in place
- [x] K8s pod logs fetched only after termination — already streams live via `follow: true` in LogParams
- [x] Missing `#[serde(deny_unknown_fields)]` on config types — added to all config structs
- [x] `validate_dag` clones all step names into HashMap keys — uses `&str` references
- [x] `Vec::remove(0)` in topological sort — already uses VecDeque
- [x] Workspace cache race on concurrent extraction — per-workspace Mutex + atomic rename
- [x] Workspace cache ENOTEMPTY on concurrent step execution — revision-based immutable directories with RAII ref-counted WorkspaceGuard

### Revision-based workspace cache review (2026-03-16)
- [x] `revision_refs` key mismatch: `acquire_guard` keys by raw revision, cleanup keys by sanitized dir name — fixed: `revision_ref_count` now sanitizes before keying
- [x] Empty revision string accepted: creates corrupted layout by extracting into workspace root — fixed: `extract_tarball_inner` rejects empty sanitized revision
- [x] `.current` file not written atomically: crash mid-write leaves truncated revision string — fixed: `atomic_write` helper uses write-to-tmp + rename
- [x] `fetch_add` ordering semantically wrong: `Ordering::Acquire` on increment should be `Relaxed` — fixed
- [x] `copy_dir_all` materializes symlinks as regular files on cross-filesystem fallback path — fixed: symlink branch added
- [x] `revision_refs` / `per_workspace_locks` DashMaps grow unboundedly — fixed: `cleanup_old_revisions` now prunes stale zero-count entries whose directory no longer exists
- [x] Test `test_cleanup_removes_old_revisions` uses 50ms sleep for mtime ordering — fixed: replaced with explicit `set_dir_mtime` using `File::set_times`
- [x] Missing test: empty revision string → `test_empty_revision_rejected`
- [x] Missing test: revision with special chars → `test_special_char_revision_ref_count_consistency`
- [x] Missing test: `ensure_up_to_date` 304 path with missing revision directory → already covered by `test_current_revision_returns_none_when_dir_missing`
- [x] Missing test: all old revisions in-use with `max_retained=0` → `test_cleanup_all_old_revisions_in_use`
- [x] Pre-existing `clippy::result_large_err` failures under clippy 1.98 (`-D warnings`): `oauth/token.rs:438`, `oauth/token.rs:617`, `web/api/middleware.rs:61` — `Err(axum Response)` ≥128 bytes; annotated `#[allow(clippy::result_large_err)]` (boxing would churn every caller) for v0.15.27
- [ ] `CreatedJob` residual hole (settlement branch, 2026-09-09): `create_job_for_task_detailed(..).await?.job_id` moves the id out and drops the struct without finalizing it — `#[must_use]` on `CreatedJob` does not catch field access, only dropping the whole value. Consider returning the id only from `job_created` (and `agent_child_created`) instead of exposing `job_id` as a public field, so a caller physically cannot get an id without also finalizing.
- [ ] CLI summary counts: successful loop iterations count as one step, failed ones individually (spec 2026-09-26 §6).

## Performance

- [ ] **The task step retry loop's listing scans every `ready` row** (`JobRepo::list_due_retry_jobs`, EXPLAIN 2026-12-09 on 200k jobs / 600k steps, 6k `ready`, 1k due: no seq scan, partial index `idx_job_step_ready_at` + `idx_job_status`, hash join, sort, unique; 28 ms cold, 3.9 ms warm). The cursor and the limit apply after the scan, so the cost grows with all `ready` rows (worker steps too) and live jobs, once per `sweep_interval_secs` on the leader. If it grows: a partial index on `job_step (job_id) WHERE status = 'ready' AND action_type = 'task' AND retry_attempt > 0`, in its own migration (AGENTS.md Database tripwire).
- [x] **Opening the job page of a job with a large log OOM-kills every server replica** (prod 2026-09-22 05:56–06:00 UTC, v0.16.5, `jobs/tractor-doohclick` job `cafa14ba`, 3 restarts per replica, `/healthz` 503 for ~4 min). The task writes ~475 k log lines (83 MiB JSONL per run, 6.5–7.7 MiB gzipped in S3); HA mirroring (`events.rs` log-chunk handler calls `append_log`) means EVERY replica holds the full file. `step-detail.tsx` polls `GET /api/jobs/{id}/steps/{step}/logs` every 2 s while the step runs; `get_step_log` accumulates the whole filtered file into one `String`, the handler wraps it in `json!({"logs": ..})` (a second copy) and serializes it (a third) — ~200 MB per poll against a 512 Mi limit with a ~400 MiB resident baseline. Each freshly restarted replica died 10–25 s after becoming Ready because the browser's next poll landed on it. `get_job_logs` and the WS backfill (`ws.rs` sends the entire log as ONE text frame) have the same shape. Fix candidates: (1) tail/offset pagination on both log endpoints (`?tail=N` / `?after=<byte offset>`), with the UI polling only the delta; (2) stream the body (`Body::from_stream`) instead of `Json`; (3) cap the in-memory read (e.g. serve the last N MiB + a "truncated" marker); (4) raise the prod limit — the helmfile in `server-configs` already says 1Gi/2Gi but the deployed release still runs 256Mi/512Mi (never applied since the 2026-09-18 scale analysis). Worker side, `poller.rs` drains the log buffer BEFORE the push and drops the batch on error, so ~4 min of this job's log lines are lost for good (the archive is built from the server's local files). Also: a server outage longer than `heartbeat_timeout_secs` (120 s) + one sweep interval would make Phase 1 of the recovery sweep fail every running step of every healthy worker — no startup grace period; we were spared only because each replica died before its first sweep. — Fixed: bounded tail/full reads (spec 2026-09-22-log-tail-streaming).
- [ ] **Cap concurrent heavy log reads**: a small semaphore (2–4 permits) around the merged full read and the terminal merged tail, answering 503 + Retry-After when exhausted — needs a spec amendment (new response code). Per-read bounds are enforced; concurrency multiplies them.
- [x] **WebSocket backfill-to-live gap** — `ws.rs` read and sent the backfill BEFORE subscribing to the broadcast channel, so chunks pushed in between never reached that connection. The bounded-tail backfill did widen it (`read_tail` pins the file length at open) and CI caught it on v0.16.6; fixed 2026-09-24, see "WebSocket log stream lost chunks" under Bugs Found & Fixed.
- [ ] **Lines appended after the archive upload never reach the archive** — e.g. failed-hook events written to the original job by `settlement/terminal.rs` while the upload is spawned. `server_log` appends them locally, broadcasts and publishes them for mirroring, so peers' files get them, but the archive never does.
- [ ] **The recovery sweep has no startup grace period** — an outage longer than `heartbeat_timeout_secs` + one sweep interval fails every running step of healthy workers on restart.
- [ ] **The worker drops a log batch whose push fails** (`stroem-worker/src/poller.rs`) — the buffer is drained before the push, so a failed push loses that batch for good.
- [x] Partial GIN index on `job_step(status='ready', action_type!='task')` — migration 009
- [x] N+1 queries in orchestration — batch UPDATE
- [x] Log file handle caching — DashMap + AtomicBool
- [x] 4x `get_workspace` in `claim_job` — consolidated to single call
- [x] Vite code splitting for @xyflow/react
- [x] Claim query ordering causes hot-row contention — `ORDER BY random()` in claim query
- [x] Worker poll has no exponential backoff on empty queue — `compute_poll_backoff` with 4× cap
- [x] S3 upload reads entire log into memory + synchronous gzip in async context — `spawn_blocking`
- [x] `LogBroadcast::subscribe` always acquires write lock even when channel exists — read-then-write pattern
- [x] WorkflowDag recalculates full dagre layout on every selectedStep change — split into layout + selection memos
- [x] Job Detail REST polls every 3s while WebSocket already active — adaptive 8s/3s based on running steps
- [ ] **Job-list ACL scope grows with pinned tasks** (git refs) — `acl::build_job_acl_scope` binds 2 parameters per live pair and 3 per distinct pinned `(workspace, task, task_folder)` (`JobRepo::pinned_task_triples`), rebuilt on every `/api/jobs` / `/api/stats` poll per ACL user; unbounded, and a large enough set approaches Postgres's 65 535-parameter limit. `unnest($n::text[])` arrays would remove the limit; caching the triples would remove the per-poll scan.
- [ ] **Redaction closure cost** (git refs) — once any pinned row exists anywhere, every job-detail / webhook / MCP-status call runs one bounded recursive CTE (`JobRepo::redaction_closure_pins`, plan depends on a nested loop over `idx_job_parent`) plus a pin load per distinct commit; a `for_each` fan-out of hundreds of `type: task` children reads every child's step rows per call. Only worker detail memoizes (per request). A cold commit anywhere in the tree 503s the whole outlet during an outage.
- [ ] **Recovery Phase 4.5 during a git outage** — `readvance_stalled_pinned_jobs` is sequential with no per-pin dedupe or negative cache: with a hanging remote and many stalled jobs on one commit a sweep can take N × the pin load timeout (per-job heartbeats keep `/livez` green), and each attempt appends one `[pin] … not available yet` line to that job's log.
- [ ] **PinStore negative caching** — (a `sops`/`vals` failure of a commit is now remembered for 30 s and turns permanent after an hour, final review I2; the rest stands) a failed ls-remote is not cached during an outage; a permanently missing commit (`CommitNotFound`) may be re-fetched on every outlet request; a forced listing refresh on a miss has no minimum interval; ls-remote runs under the per-workspace resolve lock, so a cache hit can wait behind another resolve's ls-remote / fetch, and that lock has no acquire timeout.
- [ ] **Read paths wait the full `load_timeout` on a cold pin** (git refs, final review M5) — `redaction::job_redaction_values_memo` → `pins().ensure` runs under `workspace_reload.load_timeout_secs` (300 s by default), so a cold, large repo can hang a job page, MCP `get_job_status` or a webhook status poll for minutes. Consider a bounded wait (like the claim's `config_by_deadline`) that falls back to 503 "redaction set unavailable, retry" while the load keeps filling the cache.
- [x] **Integration tests start one Postgres container per test** (2026-10-05). Every DB-backed test's setup helper runs `Postgres::default().start()` (testcontainers, `postgres:11-alpine`) and all migrations, so a `cargo test --workspace` (~800 `#[tokio::test]`s) starts hundreds of containers at 1–3 s each, and they cost disk on a nearly full host. They also leak: the stroem-db helper (`crates/stroem-db/tests/common/mod.rs`) `Box::leak`s its container on purpose ("CI runners are ephemeral"), and local runs set `TESTCONTAINERS_RYUK_DISABLED=true` with the `watchdog` feature off (`crates/stroem-server/Cargo.toml`; it panics under parallel startup). So every leaked container survives the run — 20–50 per run observed, removed by hand. Isolation must stay per test: recovery and retention sweeps, `get_stalled_pinned_jobs` and `any_pinned_rows` read the whole database, leader election takes a fixed advisory-lock key, and the event bus uses fixed `LISTEN/NOTIFY` channels. — Implemented via the stroem-test-support crate (one container per test binary, `CREATE DATABASE ... TEMPLATE` isolation) — see `docs/superpowers/specs/2026-10-05-shared-test-postgres-design.md`.
- [x] **51 test binaries for 9 crates** (2026-10-06). Every top-level `tests/*.rs` was its own binary (28 in stroem-server alone), each linking the whole server and starting its own Postgres container; the empty `stroem-server`/`stroem-worker` bin test targets and `stroem-e2e/tests/harness.rs` added three more. Now one `integration` binary per crate (`tests/main.rs`, `autotests = false`, guarded by `stroem-common/tests/test_targets_guard.rs`), 15 in all: the lib unit binaries, the two stroem-cli bins (their modules hold unit tests), and `log_peak_alloc_test` (`harness = false`). `cascading_cancel_counts_parent_exactly_once` now counts on a test-local recorder — sharing a process with every other server test, the global counter also sees their cancellations.
- [x] **Every test binary run left its Postgres container running** (2026-10-07). The per-binary container lives in a `static`, which Rust never drops, so each `cargo test` process left one container plus its data volume behind until a human ran `scripts/test-clean.sh` — 16 from one morning's filtered runs. Now a libc `atexit` handler registered by `stroem-test-support` runs `docker rm --force --volumes` on the process's own container when libtest exits (pass or fail). A failed removal (no `docker` on PATH, daemon unreachable) prints a stderr warning naming the container. A crash, Ctrl-C or `kill -9` still skips the handler; `test-clean.sh` stays for those. Tests: `removal_warning_*`, `shared_container_is_removed_when_its_process_exits` (re-runs its own test binary as a child). Spec revision 14.

### Workspace scale: 50+ repos (2026-09-17)

Full analysis + the decided peek policy: `docs/superpowers/specs/2026-09-17-workspace-scale-design.md`. Measured on prod (`tools`, 9 git workspaces, v0.16.3): workspace load takes **51.1 s** and blocks the listener; cgroup memory sits at **95 % of 512Mi** with 81 reclaim events; `cpu.max` is `500m` so `available_parallelism()` = **1 tokio worker thread**; `/api/jobs/{id}` p99 < 25 ms. Linear extrapolation to 50 workspaces: ~4.7 min startup against a 300 s `startupProbe` budget, and an OOMKill well before that.

- [x] **Envelope first** — `server.resources.limits.cpu: 2` / `requests.cpu: 1`, `limits.memory: 2Gi` in `helm/stroem/values.yaml` + the deployed helmfile; document sizing guidance in `docs/src/content/docs/operations/`. Fixes the startup budget and the single-worker runtime at once. Re-measure startup time and `memory.current` before doing anything else on this list. — done on `feat/workspace-scale-peek-policy` (chart defaults only — the prod helmfile bump and re-measurement against a live cluster are still open).
- [x] **Peek failure must not trigger a full fetch** (DECIDED, spec § 4 — the only part of that spec proposed for approval) — `GitSource::peek_revision` (`git.rs:251-266`) is all `.ok()?`, so a network error returns `None`, and `workspace/mod.rs:835` falls through to a blocking `source.load()`. One remote blip becomes N simultaneous libgit2 fetches on one worker thread — the 2026-09-16 incident shape. Replace the `Option<String>` return with `Peek::{Revision, Unsupported, Failed, LocalInvalid}` (spec § 4.3 classifies every case that returns `None` today); `Failed` skips the tick and keeps the last good config; K=5 consecutive failures force one probe load, counter resets regardless of that load's outcome, failure hands off to the `Errored` backoff ladder (spec § 4.4). **This is a new policy, not an application of "unavailable ≠ removed"** — that rule is about reload failure retaining *schedules*, and last-good config/files serving was deliberately reverted (`docs/internal/architecture/workspaces.md` § Multi-Workspace). — done on `feat/workspace-scale-peek-policy`.
- [x] **Deadline/cancellation contract for workspace load** (spec § 4.5; pinned `git2` is **0.20.4**) — an async timeout cannot interrupt non-yielding blocking work, and `spawn_blocking` does not make it cancellable. Available: `opts::set_server_connect_timeout_in_milliseconds` + `opts::set_server_timeout_in_milliseconds` (process-wide, `unsafe`, set in `main.rs` before any git thread — also bounds `peek_revision`); `transfer_progress` → `false` (cooperative, between reads only); `CheckoutBuilder::notify` → `false` cancels checkout, but **only during the planning pass** (`checkout_get_actions`, libgit2 `checkout.c:2636`) — once removals/writes begin, the whole remaining write phase runs uninterruptibly; it also needs `notify_on(..)`, since notification types default to none. `Repository::reset` accepts the builder — Strøm passes `None` today (`git.rs:88`). **Not** available: DNS bound, total-time bound against a slow-drip remote, `sideband_progress` during ref advertisement (the smart-protocol ref reader never calls it). **Two** unbounded subprocesses need timed wait + `kill` + reap: `sops -d` (`stroem-common/src/sops.rs:14`, `.output()`, called from the YAML scan at `workspace_loader.rs:72`) and `vals` (`template.rs:30-51`, `wait_with_output()`). Deadline expiry must abort the whole load — the scan today turns per-file errors into warnings and would otherwise publish a partial config. Watchdog: `WorkspaceSource::load` becomes synchronous and runs entirely on `spawn_blocking` (`block_in_place` removed — today the YAML/`sops`/`vals` work after the fetch runs directly on a runtime worker, so with one worker thread no timer can fire); admission is ordered and non-blocking (`try_lock_owned` mutex → `try_acquire_owned` permit → record in-flight → spawn), with `Busy`/`Saturated` never counting as a load outcome; the task holds permit + per-workspace mutex until **real** completion (decided 2026-09-18) and applies its own late result; overdue is derived at scrape time, not written. Serving readers must read a separate published snapshot, never the execution mutex. The finalizer releases guard + permit **before** spawning the best-effort peer notification (`pg_notify` has no local deadline). No shutdown bound is part of this item — cut to its own entry (spec § 4.10 (5)). Propagate via `LoadBudget` + `*_with` entry points so the CLI and claim-time rendering are unchanged. — done on `feat/workspace-scale-peek-policy` (git2 bumped to 0.21 for the timeout APIs; see `docs/internal/architecture/workspaces.md` § Multi-Workspace).
- [ ] **Admitted peer reload stalls the event listener** (workspace-scale spec § 4.10 (1), cut from § 4 after round 4) — `events.rs:360` awaits `dispatch` serially, which awaits a full `reload` (`:394`); a slow peer reload delays cancellation and log-chunk notifications on every channel for its whole duration. Pre-existing. § 4 only prevents it getting *worse* (externals `try_lock` the execution mutex, so none queues behind a watcher load held until real completion). Fix shape: dispatch returns after admission; completion observed separately; test an admitted slow reload followed by a cancellation notification.
- [ ] **Peer-notification semantics** (spec § 4.10 (2)) — `stroem_workspace_reloaded` payloads carry only sender + workspace (`events.rs:65`), no revision to dedup on. Peer-triggered reloads do not rebroadcast today (`events.rs:388-405`), which is the only thing preventing an A↔B reload loop; any change that makes them rebroadcast needs origin tagging first. A notification dropped because the receiver is busy converges only by that replica's next poll.
- [ ] **External workspace loads are unbounded** (spec § 4.10 (3)) — API reload, peer reload and `force_refresh` take no load permit and have no watchdog; only the cooperative `LoadBudget` deadlines bound them.
- [ ] **Startup saturation and hung initial loads** (spec § 4.10 (4), belongs with § 3 option 2) — `WorkspaceManager::new` still waits on permits and on any uninterruptible initial load; a hung initial load blocks startup, and with it the listener bind.
- [ ] **No signal-to-exit bound for the server** (spec § 4.10 (5)) — Axum's graceful drain is unbounded (`main.rs:305-311`) and an in-flight refresh request can hold it; tokio then waits indefinitely for running blocking tasks at runtime drop (`task/blocking.rs:27`). Kubernetes `SIGKILL` is the only bound today. Fix shape: explicit runtime `Builder` (already wanted for the `worker_threads` floor), `Runtime::shutdown_timeout` (documented to leave only `spawn_blocking` work behind), and a bounded HTTP drain; test the real signal path with an active hung refresh.
- [x] **stroem-e2e does not compile in isolation** — `cargo test -p stroem-e2e` fails with E0560 (`WorkerConfig` has no field `agents`, harness.rs:230/296) because stroem-e2e depends on stroem-worker with `default-features = false` while the harness sets the `agent`-gated field unconditionally; it only builds under workspace feature unification. Pre-existing (a8aa1c6), not caused by the workspace-scale branch. — Fixed in passing while migrating `harness.rs` off `testcontainers` (the stale `agents: None,` field had drifted off `WorkerConfig`'s current shape entirely, not just a feature-gating issue); see `docs/superpowers/specs/2026-10-05-shared-test-postgres-design.md`.
- [ ] **Git `poll_interval_secs` is uncapped** — found during the final fix wave. `workspace_reload` durations are capped at 24 h and `availability::instant_after` saturates the Errored completion rows, but the watcher's first-tick start (`tokio::time::Instant::now() + jitter_offset(name, poll)`, `watcher.rs`) and `tokio::time::interval(poll)` still take the raw value; an absurd `poll_interval_secs` could overflow there. Cap it in `ServerConfig::validate` (e.g. ≤ 24 h) or saturate the jitter start.
- [ ] **Claim-time `vals` rendering is unbounded** — out of scope for spec § 4.5, which bounds only workspace-load rendering. `render_template` is shared; claim-time rendering will keep `ValsFilter::unbounded()` after that change, so a hung secret backend still stalls a claim.
- [x] **Task-retry handoff window loses the tarball keep-set** — settlement observes the failed job as terminal, then `create_retry_job` creates a retry inheriting `failed_job.revision` (`settlement/retry.rs:149`). A `tarball_cache_cleanup` snapshot (`recovery.rs:443`) taken between the two finds no non-terminal job owning that revision and evicts its archive; the retry's steps then 404 on download if that revision is no longer current. Independent of the workspace-scale spec; found during its round-2 review. Fix candidates: include a job's own revision while `retry_job_id IS NULL AND max_retries > retry_attempt`, or create the retry before the original's terminal write becomes visible to the sweep.
- [x] **Jitter watcher start + `MissedTickBehavior::Delay`** — `start_watchers` (`workspace/mod.rs:767-784`) creates every `interval` at the same instant, so ticks are initially clustered (they do drift apart, and the period is per-workspace configurable). Same commit as the peek change. — done on `feat/workspace-scale-peek-policy`.
- [x] **Serialize watcher reloads with the API path** (spec § 4.6) — the watcher calls `source.load()` directly (`workspace/mod.rs:843`), bypassing the `reload_state` mutex that `reload`/`reload_for_api` hold (`:645-693`), so config and revision install non-atomically (the race at TODO.md:1007). In scope (spec rev 6): every load path holds the execution mutex, acquired with `try_lock` — never `.lock().await` — so nothing queues behind a watcher load held until real completion; every load runs through a detached finalizer that owns the guard and result application, so cancelling an awaiting caller cannot release the guard mid-mutation. The `MAX_CONCURRENT_WORKSPACE_LOADS` semaphore covers **watcher** loads (and startup, as today) only — external loads take no permit (spec § 4.10 (3)). **Availability must be shared, single-writer state** (spec § 4.4): `apply_load_result` is the only writer of availability, published config, published revision and `load_error`, and every load path calls it — a watcher-local state machine silently stops retrying after an *external* reload fails on an unchanged revision (round-2 blocker). **Publication boundary** (spec § 4.6): `GitSource::load` writes `self.revision` *before* YAML/secret loading (`git.rs:236-238`) and `get_revision` reads the source directly (`mod.rs:502`), so a load that fetches B then fails secret rendering publishes revision B next to config A. Return `LoadOutcome { config, warnings, revision }`, publish nothing on failure. The on-disk checkout still ends up at B — inherited byte-identity hazard, not fixed. **Still exposed afterwards**: peer `stroem_workspace_reloaded` reloads (`events.rs:388`, awaited serially — one hung peer reload delays cancellation/log notifications), scheduler `force_refresh` (`scheduler.rs:350`), webhook `force_refresh`. — done on `feat/workspace-scale-peek-policy`.
- [x] **Backoff for errored workspaces** — `workspace/mod.rs:816-822` skips peek and does a full `load()` every tick forever while a workspace is in load error; at 50 repos that is an N-scaling retry storm on top of whatever caused the error. Ladder: start at `poll_interval`, double, cap 15 min (spec § 4.4). — done on `feat/workspace-scale-peek-policy`.
- [x] **Watcher freshness observability** (spec § 4.8) — operators cannot distinguish "fresh" from "quietly skipping for an hour"; `health::background_report` covers three background loops, not watchers. Add `stroem_workspace_last_successful_load_age_seconds`, `stroem_workspace_peek_failures_total`, `stroem_workspace_load_overdue`, and `WorkspaceInfo.last_successful_load`. A remote outage must **not** fail process liveness. — done on `feat/workspace-scale-peek-policy`.
- [x] **`worker_threads` floor in `main.rs`** — `#[tokio::main]` sizes from the cgroup quota; pin `max(4, n)` so the process is not at the mercy of the deployed limit. Belt and braces with the CPU bump; already proposed in TODO.md:989. **Mitigation, not a fix**: the causal link to the 2026-09-16 hang is still unproven, and `GitSource::load` does synchronous YAML/secret work *after* the `block_in_place` region, so `spawn_blocking` alone would not clear the runtime thread either. Run the TODO.md:989 reproduction alongside. — done on `feat/workspace-scale-peek-policy`.
- [x] **Server tarball keep-set ignores `job_step.action_revision`** (spec § 6.3) — `recovery.rs:441-470` builds the keep-set from `SELECT DISTINCT workspace, revision FROM job WHERE status IN ('pending','running')` plus each workspace's current revision. A cross-workspace step claims against `job_step.action_workspace`/`action_revision` (`web/worker_api/jobs.rs:876`), which can be neither. That tarball can therefore already be evicted today — masked only because the worker never evicts its own copy. **Prerequisite for the worker-eviction item below**: extend the keep-set, ship and deploy fleet-wide first, or enabling worker eviction turns this into step failures (`web/worker_api/workspace.rs:76` 404 → `poller.rs:249` step failure).
- [ ] **Worker revision cache never evicts on the pinned path** (spec § 6) — `cleanup_old_revisions` has exactly one call site, `stroem-worker/src/workspace_cache.rs:222`, inside `ensure_up_to_date`; but every server creation path stamps a revision, so `poller.rs:252-258` always takes `ensure_revision` and cleanup never runs. `max_retained_revisions` (default 2) is dead config in production. Prod worker: 2.3 GB across 6 workspaces, 1.6 GB of it three revisions of one repo. Same call site also prunes `revision_refs` and reaps orphaned `.tmp` dirs, so both are equally unreachable. **Not a one-line fix**: (a) `cleanup_old_revisions` (`:451`, `:478-529`) checks refcounts and deletes without holding the per-workspace extraction mutex, and the download path releases that mutex *before* acquiring its `WorkspaceGuard` (`:260-324`) — a revision can be deleted in that window; (b) `.tmp` reaping cannot distinguish a live extraction from an abandoned one; (c) needs the keep-set item above deployed first. Also: nothing ever removes a `{workspace}/` dir for a workspace the worker no longer serves.
- [ ] **Tarball: live path ignores the cache, no single-flight** (spec § 7) — `web/worker_api/workspace.rs:137-198` rebuilds and re-gzips the whole workspace + every library into an in-memory `Vec<u8>` on every un-pinned request, then clones it to write back to the cache it never read. No `Semaphore`, no in-flight dedup: after a change, every worker can trigger a simultaneous full build. Peak memory ≈ concurrent misses × 2 × tarball size. Cache hits are also whole-file `std::fs::read` into memory (`tarball_cache.rs:63-87`), and the cache has no size/count bound — eviction is a leader-only sweep at `retention.interval_secs` (default 3600 s).
- [ ] **Startup should not block the listener** (spec § 3) — `main.rs:96-104` awaits `WorkspaceManager::new` before binding. `/livez` and `/healthz` are already split, so a replica could report "alive, not ready" while loading. Needs a defined answer for a request against a not-yet-loaded workspace: today that classifies 500 via `"is not available"`, which was written for a transient outage, not a cold start — must not make a cold start look like an outage to the scheduler's "unavailable ≠ removed" rule. Own design round.
- [ ] **Shallow clones** — `git.rs:96-106` clones full history with a working tree into `std::env::temp_dir()` (`git.rs:29-32`), i.e. the container writable layer, not a volume, so every restart re-clones all of them. Largest prod repo is 229 MB, nearly all history that is never read. Removing a workspace from config also leaves its clone behind forever.
- [ ] **O(N) per-request fan-outs** (spec § 8, low priority — p99 < 25 ms today, ~100 ms projected at 50) — `collect_redaction_values` over every workspace on every `GET /api/jobs/{id}` (3 s UI poll, `web/api/jobs.rs:492-498`); `resolve_acl_scope` flattening every task of every workspace with the admin short-circuit *after* the collect (`web/api/jobs.rs:1194-1216`, duplicated at `mcp/auth.rs:179`, on 5 s-polled `/api/stats` + `/api/jobs`); `WorkspaceSet::load` per `claim_job` (`web/worker_api/jobs.rs:588`) and per `type: task` flow step inside the loop (`job_creator.rs:431`); `scheduler.rs:155` re-parsing every cron in every workspace on every wake-up; `web/hooks.rs:474` unindexed trigger scan per inbound webhook.
- [ ] **`FolderSource::peek_revision` reads and hashes every file every 30 s** (`workspace/folder.rs:29-61`) — fine for one dev folder, pathological if anyone mounts many checkouts as folder sources.
- [ ] **Library resolution still runs git through `block_in_place` at startup** (`workspace/mod.rs` `LibraryResolver::resolve_all`) — outside spec § 4.5 (0), which only covers `GitSource`; a slow library clone still occupies a runtime worker during startup.

## Frontend

- [ ] **json input type follow-ups (spec 2026-10-06 § 13, Frontend)** — a non-secret string field with a templated default is submitted verbatim by the Run form (the `json` modes are the model to extend to every type); the Run form converts `number` but not `integer` (`execute-input.ts`); `json` in approval forms; `secret: true` on `json`; re-run of a non-secret string field whose value was partially masked in job detail (`"token=••••••"`) submits the marker as data — moving secret/connection replay onto `replay_fields` and offering *Use previous value* for every type closes it.
- [x] **Docs site: root-relative links omit the `/stroem` base** — fixed 2026-10-21: the Sätteri mdast plugin `docs/plugins/base-links.mjs` adds the base to every root-relative Markdown link at build time (unit tests `docs/plugins/base-links.test.mjs`, `bun run test`); the six links written with the base are now base-less; the four dead targets and two dead anchors (`hooks/#on_suspended`, `conditionals/#skip-reasons`) are fixed; the llms generator makes the links absolute. Original note: `docs/astro.config.mjs` sets `base: "/stroem"`, and Astro does not rewrite Markdown links, so the ~90 links written as `](/guides/…)` / `](/operations/…)` render as `href="/guides/…"` and 404 on the published site (only the handful written as `/stroem/…` and the sidebar work). Found while building the git-refs docs, which follow the majority style. Fix with a remark plugin that prefixes the base, or rewrite the links. Re-counted 2026-10-21: ~190 links in 43 files, 77 distinct `href`s in the build; live `/guides/git-refs/` 404, `/stroem/guides/git-refs/` 200. Four of them are dead even with the base: `guides/mcp.md` `/docs/guides/workflow-authoring/`, `/docs/api-reference/`, `/docs/guides/action-types/`, and `guides/task-state.md` `/guides/logs/` (no such page). The opposite mistake — a sidebar `link:` written WITH the base, which Starlight prefixes again (`/stroem/stroem/llms.txt`) — is fixed: sidebar links are base-less.
- [x] **Execute form submits `""` for untouched string fields with no default** — fixed 2026-09-09: `ui/src/lib/execute-input.ts::buildExecuteInput` omits empty no-default fields (unit-tested); `guides/input-and-output.md` § "Empty fields in the UI". Original note: (`ui/src/pages/task-detail.tsx`: `defaults[key] = ""` at init, submit loop sends every key). The key is therefore *present* in `raw_input`/`input`, so `{{ input.x | default(value='...') }}` never fires (Tera `default` = undefined only) and `{{ input.x }}` renders `""`. Bit prod 2026-09-09 (`recalc-pipeline` job 685ea89f: `dataset: ""` → ML prediction asserted `Dataset '' does not exist`). Options: omit never-touched no-default fields from the payload (breaks workflows that read `{{ input.x }}` without `default`, Tera errors on undefined), or document that authors must use `{% if input.x %}` / a resolver step. Decide + document in `guides/workflow-basics.md` Tera section.
- [x] Error boundaries added (per-page + top-level catch-all)
- [x] `useAsyncData` stale-response guard + error state
- [x] `useWorkerNames` singleton cache with 60s TTL
- [x] Dashboard uses server-side `/api/stats` endpoint
- [x] `useAsyncData` resets data on fetcher change
- [x] `apiFetch` handles 204 No Content
- [x] Removed unused `sonner`/`next-themes` deps
- [x] Extracted `formatTime`/`formatDuration` to `lib/formatting.ts`
- [x] Shared `WorkerStatusBadge` component
- [x] StepTimeline `aria-label` and `aria-expanded`
- [x] LogViewer `role="log"` and `aria-label`
- [x] "Live" indicator sr-only text
- [x] Loading spinner inlined ~10 times — use LoadingSpinner component consistently
- [x] `task-detail.tsx` at 877 lines — extract InputFieldRow, ComboboxField
- [x] Array index as React key for log lines (`log-viewer.tsx:88`)
- [x] `listAllTasks` is N+1 (one request per workspace) — add cross-workspace endpoint
- [x] Token refresh deduplication has fragile invariants — encapsulate in class
- [x] `login-callback.tsx` uses `window.location.href` — full page reload loses in-memory token
- [x] `title` attributes used instead of accessible Tooltip components
- [x] `@types/dagre` installed but `@dagrejs/dagre` ships own types — remove
- [x] Both `tw-animate-css` and `tailwindcss-animate` installed — remove unused one
- [x] No sourcemap in production builds
- [x] `vite.config.ts` suppresses proxy errors silently
- [x] Job duration insights: show average/p50/p95 duration for a task and per-step, estimated time remaining on running jobs and individual steps, and a duration history chart on the job detail page (with per-step breakdown) — `GET /api/workspaces/{ws}/tasks/{name}/stats` returns aggregates + per-step breakdown + recent durations; UI shows a `<DurationInsightsCard>` on Task Detail (sparkline + p50/p95 chips + per-step table), an ETA / overrun pill on running jobs in Job Detail, and `p50: Xs` badges on each step in `<StepTimeline>`. ETA algorithm lives in `ui/src/lib/eta.ts`.
- [x] Workspace navigation (2026-09-09): `/workspaces/:workspace` page (tasks + triggers + refresh), Tasks page Merged / By-workspace switch, shared `<TaskTree>`, breadcrumbs link only to real routes, `*` Not Found page; workspace names link to the workspace page everywhere.
- [x] Workspace display name + description (2026-10-19): `workspaces.<name>.display_name` / `.description` in the server config, returned by `GET /api/workspaces` and MCP `list_workspaces`, shown on the Workspaces page, the workspace page header and `stroem-api workspaces`.
- [ ] Workspace display name in the rest of the UI: breadcrumbs (`ui/src/lib/breadcrumbs.ts`), the Tasks page workspace badges and group rows (`<TaskTree>`), and the job header's workspace link still show the key. Each needs the workspace list (or a small name→label lookup hook) where today only the key is at hand.
- [ ] Jobs page: workspace filter (API already supports `?workspace=`); make the per-row workspace badge link to `/jobs?workspace=` once it exists. Deliberately left out of the 2026-09-09 navigation change.
- [ ] Sidebar active-state: `/workspaces/:ws/tasks/:name` highlights *Workspaces* (prefix match). Acceptable under the workspace-as-level model; revisit if a task-centric entry point is added.
- [ ] Log download filename does not sanitise `/` in step names (`ui/src/lib/api.ts::downloadStepLog`).
- [x] Date/datetime inputs (2026-10-07): typeable ISO `YYYY-MM-DD` box + calendar with month/year dropdowns (`ui/src/components/task/date-input.tsx`, parser `ui/src/lib/iso-date.ts`). Fixed `calendar.tsx`'s Tailwind v3 `-[--cell-size]` classes along the way (v4 emits `height: --cell-size`, an invalid declaration — the calendar rendered cramped).
- [x] **Same Tailwind v3 CSS-variable shorthand elsewhere** — fixed 2026-10-07: `w-(--radix-popover-trigger-width)` (`components/task/combobox-field.tsx`, `multi-select-field.tsx`: the dropdown now matches the trigger's width instead of the popover's fixed `w-72`) and `origin-(--radix-…-transform-origin)` (`components/ui/popover.tsx`, `tooltip.tsx`: open animation origin). No `-[--…]` class is left in `ui/src`.
- [x] Syntax highlighting (2026-10-09): JSON in the `json` field editor (CodeMirror 6, lazy chunk `code-editor-impl`) and in every read-only JSON view (job/step input/output, json default/replay) via lezer `highlightCode` (`vendor-lezer`). Languages are keyed by `CodeLanguage` in `ui/src/lib/code-language.ts`.
- [ ] Breadcrumbs nest `<li>` in `<li>`: `app-layout.tsx` renders `<BreadcrumbSeparator />` (an `<li>`) inside `<BreadcrumbItem>`; React logs "`<li>` cannot be a descendant of `<li>`" on every page. Render the separator as a sibling of the item.
- [ ] Root dev configs are stale: `server-config.yaml` uses the removed `workspace:` key (now `workspaces:`) and `worker-config.yaml` has no `capabilities:`, so neither binary starts from them.

## CLI: `stroem run` (local task execution, 2026-03-25)

### Critical (must fix)
- [x] `build_run_config` ignores `--path`, uses `cwd()` instead — fixed: `cmd_run` canonicalizes path, threads `workspace_path: &Path` through `run_dag` → `execute_step` → `build_run_config`
- [x] `continue_on_failure` failures not counted in summary — fixed: added `failed_count: usize` counter, incremented on every failure regardless of `continue_on_failure`

### Important (should fix)
- [x] No `for_each` item count limit — fixed: `MAX_FOR_EACH_ITEMS = 10_000` check in `evaluate_for_each`
- [x] `std::process::exit(1)` bypasses async cleanup — fixed: `cmd_run` returns `Result<bool>`, `main` calls `process::exit(1)` after async cleanup
- [x] Step timeouts silently ignored — fixed: `execute_step` wraps `runner.execute()` in `tokio::time::timeout` when `step.timeout` is set

### Minor
- [x] `ctrlc::set_handler` error silently dropped via `.ok()` — fixed: propagates with `.context()?`
- [x] Path traversal with `action.source` — fixed: canonicalized source path checked with `starts_with(workspace_path)`
- [x] Parallel DAG branches run sequentially — documented as limitation in `docs/src/content/docs/reference/cli.md`
- [x] `sequential: false` on `for_each` not honored — documented as limitation in `docs/src/content/docs/reference/cli.md`

### Missing Tests
- [x] `continue_on_failure = true` — `test_run_continue_on_failure`
- [x] `continue_on_failure` inside `for_each` — `test_run_for_each_continue_on_failure`
- [x] Empty `for_each` array — `test_run_for_each_empty_array`
- [x] Step output used in downstream `when` condition — `test_run_when_with_step_output`
- [x] Invalid `--input` JSON — `test_err_invalid_input_json`
- [ ] Non-object `--input` JSON (e.g., `"[1,2,3]"`) — returns clear error or handles gracefully
- [ ] Action with neither `script` nor `source` — clear error from runner
- [x] Diamond-shaped cascade-skip topology — `test_cascade_skip_diamond` + `test_integ_cascade_skip_diamond_dag`
- [x] Non-existent `--path` workspace directory — `test_err_nonexistent_workspace_path`
- [x] Cyclic DAG rejected before execution starts — `test_err_cyclic_dag_rejected`
- [x] `for_each` template rendering to JSON object (not array) — `test_evaluate_for_each_json_object_errors`
- [x] `for_each` output aggregation accessible by downstream step — `test_integ_for_each_output_accessible_downstream`
- [x] `runner: pod` rejection — `test_validate_actions_rejects_pod_runner`
- [x] `--path` workspace directory used as workdir — `test_integ_workspace_path_used_as_workdir`
- [x] `for_each` exceeds max items — `test_evaluate_for_each_exceeds_limit`

## CLI: Binary Split Review (2026-03-25)

### Critical (must fix)
- [x] `completed_count` usize underflow in `local/run.rs:331` — fixed: uses `saturating_sub` to prevent wrap/panic
- [x] UTF-8 truncation panic in `local/tasks.rs` and `local/actions.rs` — fixed: `truncate_desc` helper uses `char_indices()` for safe boundary + strips newlines
- [x] Release artifact glob in `release.yml:66` — fixed: multi-line path pattern includes both `stroem-*-x86_64-...` and `stroem-x86_64-...`

### Important (should fix)
- [x] `stroem --path /foo run task` silently ignores the global `--path` — fixed: removed Run's own `--path`, now uses global flag
- [x] Per-workspace errors silently swallowed in `remote/tasks.rs` — fixed: prints warning to stderr on non-success response

### Minor
- [x] Path containment check bypassed when `canonicalize()` fails — fixed: prints warning when source path doesn't exist
- [x] Disabled triggers shown without visual indicator — fixed: appends " [disabled]" to trigger name
- [x] Newlines in descriptions break table formatting — fixed: `truncate_desc` strips `\n`/`\r` before truncation

### Missing Tests: New Local Commands
- [x] `inspect` step extras: `for_each`, `when`, `timeout`, `continue_on_failure`, `sequential` display branches
- [x] `inspect` task-level `timeout` display
- [x] `inspect` `on_suspended` hooks display
- [x] `inspect` empty flow (0 steps)
- [x] `tasks` description truncation at boundary (37/40 chars)
- [x] `tasks` sorting order (alphabetical) assertion
- [x] `tasks` folder absent (`-` fallback)
- [x] `actions` description truncation at boundary (27/30 chars)
- [x] `actions` runner/language absent (`-` fallback)
- [x] `triggers` webhook `mode: None` path (defaults to "async")
- [x] `triggers` scheduler with timezone display

### Missing Tests: Argument Parsing
- [x] `logs` subcommand `_requires_job_id` test
- [x] `trigger` short `-w` flag test
- [x] `--path` flag after subcommand (`stroem tasks --path /foo`)
- [ ] `STROEM_TOKEN` / `STROEM_URL` env var parsing untested (requires env manipulation in tests, skipped)

### Missing Tests: Edge Cases
- [x] `for_each` where all iterations fail with `continue_on_failure: true` (regression test for underflow)
- [x] `validate` with malformed YAML file (`.yaml` with invalid syntax)
- [x] `build_client` with non-ASCII token characters (control chars rejected, error propagated)
- [x] Non-ASCII task descriptions at truncation boundary (`truncate_desc_multibyte_safe`)

## Test Coverage

- [ ] `stroem-runner` `kubernetes::tests::inputs_script_404_fails` depends on the host's `curl`: the macOS build 8.14.1 (LibreSSL) exits 0 for `-f --retry` on a 404, so the script reports a size mismatch and the test fails there. Run the script with the curl of the init image, or accept both messages.

### Done
- [x] Orchestrator unit tests (9 integration tests: DAG promotion, failures, continue_on_failure, diamond joins)
- [x] CLI tests (136 unit tests across stroem + stroem-api: arg parsing, URL construction, validation, response checking, local commands, edge cases)
- [x] Frontend Vitest tests (119 tests: StatusBadge, useAsyncData, api.ts, formatting)
- [x] DB-level tests for mark_failed, mark_skipped, mark_cancelled, transaction rollback, parent/child
- [x] E2E: single-step execution, multi-step output propagation
- [x] E2E: failing task, on_error hook fires
- [x] E2E: on_success hook fires
- [x] E2E: worker recovery (stale heartbeat)
- [x] E2E: job cancellation (running + pending)
- [x] E2E: default input values
- [x] E2E: task action sub-jobs (type: task)
- [x] Workspace-level hook fallback for `source_type = "user"` (unit test in hooks.rs)

### Still Missing
- [ ] **CI does not run the UI Vitest suite** — the `Frontend` job in `.github/workflows/ci.yml` runs `bun run lint` and `bunx tsc --noEmit` only; `bun run test` (vitest, 637 tests on 2026-11-22) runs nowhere in CI. Found 2026-11-22 in the npm upgrade: `@tanstack/virtual-core` 3.19 broke 13 `LogViewer` tests (the jsdom layout stub in `ui/src/test/virtualizer-layout.ts` lacked `clientWidth`/`clientHeight`), and CI would have passed. Add a `Unit tests` step (`bun run test`) to that job.
- [x] Version reporting feature tests (DB round-trip, API responses, serde backward compat, /api/config version)
- [x] Worker `execute_claimed_step` integration test (3 wiremock-based tests: happy path, workspace failure, command failure)
- [ ] Live DockerRunner execution tests
- [ ] The two `#[ignore]`d real-Docker tests (`docker::tests::test_docker_echo`, `test_docker_cancellation`) hang when run CONCURRENTLY (default harness threads): `test_docker_echo` never finishes, each passes alone (2 s / 12 s). Seen 2026-10-06 against Docker 29.4 / OrbStack with and without API version negotiation, so it predates bollard 0.21. Suspects: two concurrent `create_image` pulls of `alpine:latest`, or attach-before-start ordering. Run them with `--test-threads=1` until understood.
- [ ] Live KubeRunner execution tests (use testcontainers k3s module; refactor KubeRunner to accept optional kube::Client; NoWorkspace mode first, WithWorkspace needs mock tarball endpoint)
- [x] Runner error path tests (6 tests: shell nonexistent workdir/binary/script, docker container config unit tests)
- [x] `render_connections()` unit test (13 tests in workflow.rs)
- [x] `resolve_connection_inputs()` unit test (17 tests in template.rs)
- [x] `validate_workflow_config_with_libraries()` dedicated tests (8 tests in validation.rs)
- [x] Model deserialization edge cases (TriggerDef accessors, ConnectionDef flatten) — 50+ tests in workflow.rs + validation.rs
- [x] Tag-containment edge cases in `claim_ready_step` (6 tests in stroem-db integration_test.rs)
- [x] Migration idempotency test (2 tests: double-run idempotency, schema completeness check)
- [x] Auth middleware helper function unit tests (14 unit + 30+ integration tests)
- [x] Webhook sync-mode timeout test (integration test in stroem-server: sync returns 202 on timeout, async returns 200)
- [x] Scheduler `fire_trigger` → job creation test (4 integration tests: fires cron, disabled skip, input passthrough, clean shutdown)
- [x] `propagate_to_parent` integration test (5 tests: child completed/failed/cancelled, 3-level nesting, mixed steps)
- [ ] Worker registration retry/backoff test
- [ ] Worker semaphore/max-concurrent limit test
- [ ] E2E: cron scheduler trigger fires job
- [ ] E2E: multi-workspace scenarios
- [x] Playwright: Settings page (API key management) — 10 tests in settings.spec.ts
- [ ] Playwright: OIDC login flow
- [ ] Playwright: webhook trigger display
- [ ] Playwright: Dashboard content
- [x] Full library loading pipeline integration test (2 tests in library.rs: happy path through WorkspaceManager::new + validation failure for missing ref)
- [x] Workspace retry: watcher healthy→errored→healthy full cycle test
- [x] Workspace retry: watcher sets error on continued failure test
- [x] Workspace retry: `get_revision()` returns None for errored-after-healthy workspace test
- [ ] Git workspace source auth failure test
- [ ] **e2e: `{{ state.x }}` in a `when:`** — `tests/e2e.sh` does not exercise cascade-time state; needs a two-run fixture (first run emits `STATE:`, second run's root `when:` reads it). The four per-entry wiring integration tests cover the entries today.

### Script `args` Feature Test Gaps (2026-03-26)
- [x] Validation: `agent` action with `args` rejected
- [x] Validation: `approval` action with `args` rejected
- [x] Server rendering: `render_action_spec` renders args Tera templates (e.g. `["{{ input.x }}"]` → `["prod"]`)
- [x] Server rendering: args with step output context (`{{ build.output.artifact }}`)
- [x] Server rendering: args with secret context (`{{ secret.api_token }}`)
- [x] Server rendering: args with hyphenated step name sanitization
- [x] Executor: `build_run_config` extracts args from action_spec JSON
- [x] Executor: `build_run_config` defaults to empty vec when args key absent
- [x] Executor: non-string values in args array silently dropped (filter_map behavior)
- [x] CLI: `build_run_config` renders args Tera templates
- [x] CLI: args template render error propagated (not silently dropped)
- [x] ShellRunner: shell inline script with args (verify `$1` receives value)
- [x] ShellRunner: shell source file with args (verify positional args)
- [x] ShellRunner: non-shell (Python) with args (verify `sys.argv`)
- [x] DockerRunner: `build_container_config` WithWorkspace + shell + args
- [x] DockerRunner: `build_container_config` WithWorkspace + Python + args
- [x] KubeRunner: `build_pod_json_with_workspace` shell + args
- [x] `build_container_script_cmd` with args for TypeScript, JavaScript, Go languages
- [x] `build_container_file_cmd` with args for TypeScript, JavaScript, Go languages
- [x] `build_container_script_cmd` args with special characters (`$HOME`, backticks, newlines)
- [x] Shell escape assertion: verify single-quote escaping for `it's` → `'it'\''s'`
- [x] Args + dependencies + interpreter ordering (`uv run --with dep script.py arg1`)
- [x] `each` context (`each.item`, `each.index`, `each.total`) now available in `render_action_spec` and `render_image` — works in env, cmd, script, source, manifest, args, and image fields for `for_each` loop instances
- [x] Security: `file_path` shell-escaped in `build_container_file_cmd` non-passthrough branches
- [x] Security: SECURITY comment at `interpreter_override` interpolation sites

### Job Revision Tracking Test Gaps (2026-03-20)
- [x] API detail response (`GET /api/jobs/{id}`) asserts `revision` field in JSON
- [x] API list response (`GET /api/jobs`) asserts `revision` field in JSON
- [x] Hook job inherits `revision` from originating job (end-to-end)
- [x] Sub-job inherits `revision` via `handle_task_steps` (full orchestration path)
- [x] Scheduler-triggered job stores workspace `revision`
- [x] Webhook-triggered job stores workspace `revision`
- [x] MCP `get_job_status` response includes `revision` field
- [x] MCP `list_jobs` response includes `revision` field

## ACL / Authorization

- [x] Database migration: `is_admin` on user, `user_group` table
- [x] Config-driven ACL rules in `server-config.yaml` (`acl:` section)
- [x] `AclEvaluator` module with highest-wins permission evaluation (Run > View > Deny)
- [x] `is_admin` in JWT Claims (backward compat via `#[serde(default)]`)
- [x] Admin middleware helpers (`is_admin()`, `require_admin()`)
- [x] Token creation includes `is_admin`
- [x] Initial user always promoted to admin; first OIDC user becomes admin
- [x] ACL enforcement on all API endpoints (tasks, jobs, workspaces, workers, users, WS)
- [x] Admin-only endpoints: user admin toggle, group CRUD
- [x] Frontend: auth context exposes `isAdmin`/`aclEnabled`, sidebar conditional, task detail `can_execute`, users page admin/group management
- [x] Config parsing tests for ACL section
- [x] ACL evaluator unit tests (19 tests: glob matching, evaluation logic, admin bypass, scoping)
- [ ] Integration tests for ACL enforcement (handler-level with DB)
- [ ] Playwright E2E tests for admin/ACL flows

## Review: ACL Implementation (2026-03-11)

### Critical
- [x] WebSocket ACL bypass: any ACL check failure silently allows upgrade (deny-by-default violated) — `ws.rs`
- [x] Workspace list ACL bypass: ACL errors return ALL workspaces unfiltered — `workspaces.rs`

### Important
- [x] Triggers endpoint has no ACL enforcement — info disclosure — `triggers.rs`
- [x] Workers `get_worker` returns job metadata without ACL filtering — `workers.rs`
- [x] WebSocket double token parsing (fragile duplication) — `ws.rs`
- [x] No group name validation (arbitrary strings accepted) — `users.rs`
- [x] `set_groups` INSERT lacks `ON CONFLICT DO NOTHING` — duplicate groups cause constraint error — `user_group.rs`
- [x] ACL check boilerplate duplicated 5x in `jobs.rs` with inconsistencies — refactor to helper
- [x] `count_with_acl` missing `param_idx += 1` after status binding — `job.rs` (verified: consistent with existing pattern, no fix needed)
- [x] No admin self-demotion guard — `users.rs`

### Minor
- [x] `glob_match` silently wrong with multiple `*` wildcards — `acl.rs`
- [x] Stale JWT `is_admin` (15-min window after admin revocation) — known limitation, documented below

> **Known limitation**: When an admin revokes another user's admin status, the
> user's existing JWT access tokens remain valid (with the old `is_admin: true`)
> until they expire (15 minutes). API key requests always read `is_admin` from
> the DB, so they reflect changes immediately. The 15-minute window is acceptable
> given the access token TTL. Mitigation: use shorter token TTLs or implement a
> token revocation list (not currently planned).
- [x] Frontend race condition in rapid group operations — `user-detail.tsx`
- [x] `user.groups!` non-null assertion should use `?? []` — `user-detail.tsx`
- [x] `getUserGroups` in `api.ts` is dead code (never called) — removed
- [x] Missing `#[tracing::instrument]` on `load_user_acl_context` — `acl.rs`
- [x] Silent error swallowing in `get_user` groups fetch — `users.rs`

## Phase 7: AI Agent Actions

### 7A: Single-turn agent (in progress)
- [x] ActionDef fields (provider, model, system_prompt, prompt, output via OutputDef, temperature, max_tokens, tools, max_turns)
- [x] AgentToolRef enum (Task + Mcp variants)
- [x] ActionType::Agent variant
- [x] validate_agent_action() with 14 unit tests
- [x] compute_required_tags / derive_runner for agent type
- [x] DB migration 023: action_type CHECK + agent_state column
- [x] Worker claim filter: agent steps now claimable by workers with "agent" tag (moved from server-side dispatch)
- [x] AgentsConfig + AgentProviderConfig (shared via stroem-agent crate)
- [x] Agent dispatch: moved from server-side (handle_agent_steps) to worker-side (AgentExecutor) via stroem-agent crate
- [x] Integration into orchestrate_after_step / propagate_to_parent (agent_tool re-claim pattern)
- [x] Structured output via OutputDef → JSON Schema (prompt engineering + JSON parsing)
- [x] Token usage tracking — single-turn now uses `CompletionModel::completion()` via shared `call_completion`, returns real `Usage`
- [x] Retry logic for transient LLM errors (429, 500, 502, 503, 529 + connection/timeout)
- [x] Temperature / max_tokens passthrough to rig agent builder
- [x] Initial agent step dispatch at job creation time (via agents_config parameter)
- [ ] Integration tests with wiremock (mock LLM server)
- [x] Documentation: CLAUDE.md agent section, agent-actions.md user guide

### 7A Review Fixes (2026-03-20)

#### Critical
- [x] `truncate_for_error` panics on multi-byte UTF-8 — fixed: uses `is_char_boundary()` loop — `dispatch.rs`
- [x] Partial GIN index `idx_job_step_ready_claim` predicate mismatch — fixed: rebuilt in migration 023 with `NOT IN ('task', 'agent')` — `023_agent_type.sql`

#### Important
- [x] No cancellation check in dispatch loop — fixed: checks job status != "cancelled" on each iteration — `dispatch.rs`
- [x] No timeout on LLM calls — fixed: 120s `tokio::time::timeout` wrapper — `dispatch.rs`
- [x] `is_transient_error` false positives — fixed: uses specific prefixes (`status: 500`, `http 500`) instead of bare `"500"` — `dispatch.rs`
- [x] ~200 lines duplicated between `handle_agent_steps` and `dispatch_initial_agent_steps` — extracted `resolve_and_render_step` + `execute_single_turn_with_retry` shared helpers — `dispatch.rs`
- [x] Secrets in prompts sent to external LLM APIs — documented in agent-actions.md Security Considerations section
- [ ] No SSRF validation on `api_endpoint` — could point to internal services. Validate against private IP ranges in config — `config.rs`
- [x] Missing `#[serde(deny_unknown_fields)]` on `AgentsConfig` and `AgentProviderConfig` — fixed — `config.rs`
- [x] Unbounded `max_retries` — fixed: validated <= 10 in `ServerConfig::validate()` — `config.rs`
- [x] `for_each` + agent step: `each` variable not injected — fixed: injects `each.item`/`each.index`/`each.total` for loop instances — `dispatch.rs`

#### Minor
- [x] `_meta` field collision — documented as reserved key in agent-actions.md + code comment — `dispatch.rs`
- [x] Empty rendered prompt not caught — fixed: checks `trim().is_empty()` and fails step — `dispatch.rs`
- [x] Token counts logged as if real — fixed: log message no longer mentions token counts — `dispatch.rs`
- [x] API key in `Debug` derive — fixed: manual `Debug` impl redacts `api_key` — `config.rs`
- [x] Misleading retry state machine — fixed: simplified to single `Result` variable — `dispatch.rs`

### 7A Missing Tests

#### Integration tests (need wiremock + testcontainers)
- [ ] Agent-only job: creation → step running → LLM call → step completed → job completed
- [ ] Agent step failure: LLM error → step failed → job failed
- [ ] Chained agent steps: step A output available in step B prompt via `{{ step_a.output.field }}`
- [ ] Mixed workflow: script step → agent step (both on worker)
- [x] Worker claims agent steps with "agent" tag (SQL filter updated)
- [ ] Recovery sweeper ignores agent steps (unmatched step timeout)
- [ ] `when: false` skips agent step without LLM call
- [ ] `continue_on_failure: true` + failed predecessor → agent step still dispatched
- [ ] `for_each` + agent step expansion and dispatch

#### Unit tests
- [x] `truncate_for_error` with multi-byte UTF-8 input (emoji, CJK, exact boundary)
- [x] Unstructured response wraps to `{"text": "..."}` shape
- [x] `_meta` fields present in structured output
- [ ] Retry exhaustion: correct attempt count with transient errors
- [ ] Non-transient error: exactly one attempt, no retry
- [x] `strip_code_fences` with no closing fence (malformed input)
- [ ] Empty prompt after template rendering → step fails
- [x] `dispatch_initial_agent_steps` removed — agent steps now dispatched by workers

### 7B+C: Multi-turn Agent Tools & MCP Client (2026-03-22)

- [x] AgentConversationState types (state.rs)
- [x] `interactive` flag on ActionDef
- [x] McpServerDef struct + mcp_servers on WorkflowConfig/WorkspaceConfig
- [x] Tool definition generation (tools.rs)
- [x] Custom multi-turn dispatch loop (loop_dispatch.rs)
- [x] MCP client manager (mcp_client.rs)
- [x] Dispatch integration — handle_agent_steps branches to loop_dispatch when tools present
- [x] approve_step handler dual-purpose — supports both approval gates and agent ask_user
- [x] propagate_to_parent agent detection — resumes dispatch loop when child jobs complete
- [x] Validation: tools, max_turns, interactive, MCP server defs, workspace-level tool refs
- [x] DB migration 025: agent_tool source_type
- [x] update_agent_state repo helper
- [x] SSE transport for MCP servers (stdio + SSE via Streamable HTTP client)
- [ ] Token usage tracking via CompletionModel (partially implemented)

### 7B+C Review Fixes (2026-03-22)

#### Critical (fixed)
- [x] User response injected into conversation state on ask_user resume — `jobs.rs`
- [x] Actual workspace config resolved on ask_user resume (was `WorkspaceConfig::default()`) — `jobs.rs`
- [x] Tool result injected on task-tool child completion — `job_recovery.rs`
- [x] `env_clear()` on MCP server process + warning log — `mcp_client.rs`

#### Important (fixed)
- [x] `_meta.turns` now uses actual turn count via `DispatchOutcome::Completed.turns` — `dispatch.rs`, `loop_dispatch.rs`
- [x] System prompt uses `preamble` instead of `Message::System` in chat_history — `loop_dispatch.rs`
- [x] 120s timeout on multi-turn LLM calls — `loop_dispatch.rs`
- [x] Cancellation check on each loop iteration — `loop_dispatch.rs`
- [x] `revision` and `agents_config` passed through to child job creation — `loop_dispatch.rs`
- [x] Task tool calls validated against `action_spec.tools` allowed set — `loop_dispatch.rs`
- [x] `is_mcp_tool` validates against actual connection prefixes — `mcp_client.rs`
- [x] `timeout_secs` applied to MCP server init and tool discovery — `mcp_client.rs`
- [x] Redundant dead branch removed — `loop_dispatch.rs`

#### Remaining (not yet fixed)
- [x] Underscore/hyphen normalization collision detection — validation rejects tasks/MCP servers with same normalized name — `validation.rs`
- [ ] No rate limit on tool calls per turn / unbounded JSONB state growth — `loop_dispatch.rs`, `state.rs`
- [ ] TOCTOU race in concurrent tool call resolution — `job_recovery.rs`
- [ ] MCP client shutdown on WaitingForTools — stateful MCP servers lose state — `dispatch.rs`
- [ ] WaitingForTools step stays running forever if child job propagation silently fails — `dispatch.rs`
- [ ] No audit trail for agent-created child jobs — `loop_dispatch.rs`
- [ ] No SSRF validation on MCP server URLs — `mcp_client.rs`

### SSE Transport Review Fixes (2026-03-23)

#### Important (fixed)
- [x] `SseMcpService` + `StdioMcpService` merged into single `RmcpService` — `mcp_client.rs`
- [x] ~50 lines deduped into `discover_and_register()` helper — `mcp_client.rs`
- [x] `auth_token: Option<String>` field added to `McpServerDef`, `env` docs clarified — `workflow.rs`, `mcp_client.rs`
- [x] `timeout_secs` doc comment clarified (init + discovery + calls) — `workflow.rs`

#### Minor (fixed)
- [x] URL validated for http/https scheme in `validate_mcp_servers` — `validation.rs`
- [ ] `reqwest::Client::default()` per SSE connection — no shared connection pool (acceptable at current scale) — `mcp_client.rs`

#### Tests (added)
- [x] `is_mcp_tool()` — 6 tests: matching, no prefix, unknown server, hyphenated, prefix only, empty — `mcp_client.rs`
- [x] `tool_definitions()` — 4 tests: single/multi server, hyphenated names, empty — `mcp_client.rs`
- [x] `call_tool()` — 6 tests: routing, unknown server, no prefix, hyphenated tools, overlapping prefixes — `mcp_client.rs`

### 7B: Multi-turn + tools + ask_user (depends on 5d + 7A)
- [x] Strom task tools via rig Tool trait (StromTaskTool)
- [x] Built-in ask_user tool (reuses Phase 5d suspended status)
- [x] agent_state conversation persistence in DB
- [x] Multi-turn dispatch loop with max_turns
- [x] Concurrent tool calls (parallel child jobs)
- [x] Tool definition generation from task input schemas

### 7C: MCP client tools (depends on 7B)
- [x] McpServerDef in workspace YAML (mcp_servers section)
- [x] MCP client manager via rmcp
- [x] MCP tool discovery + execution
- [x] Mixed sync (MCP) / async (task) tool calls

### rig-core 0.36 → 0.43 upgrade follow-ups (2026-10-06)
- [ ] **Native structured output** — rig's `CompletionRequest::output_schema` sends the provider's own JSON-schema mode. We still inject `OutputDef::to_json_schema()` into the system prompt and parse the reply (`dispatch::build_effective_system` / `build_final_output`); switching is a behaviour change, kept out of the upgrade.
- [ ] **Structured retry classification** — `provider::is_transient_error` still matches error text (kept as-is; `CompletionCallError` restores the transport cause rig 0.43 dropped from the chain). rig's `ProviderError::is_retryable()` is the typed classification (it also retries 408/425/504 and truncated replies); adopt it deliberately.
- [ ] **`api_key` for ollama / llamafile is ignored** — unchanged behaviour, but rig 0.43 can now send it (`OllamaConfig::with_api_key`, llama.cpp `OptionalBearer`) for proxied/secured daemons.
- [ ] **OpenAI Responses API** — rig now defaults `type: openai` to Responses; we pin Chat Completions (`OpenAI::chat`) to keep the wire. Decide whether to move.
- [ ] **Rolling deploys mixing rig 0.36 and 0.43 workers** — 0.43 workers lift 0.36-era `agent_state.messages` (`legacy_history`), but a 0.36 worker cannot read history a 0.43 worker saved and silently drops those messages. Upgrade all agent-capable workers together (or let suspended agent steps drain first).
- [ ] **Endpoint paths rig changed upstream** — with a custom `api_endpoint`, `perplexity` now posts to `{endpoint}/chat/completions` (0.36: `{endpoint}/v1/chat/completions`; the default URL is Perplexity's documented one either way).

### Tera 2 follow-ups (2026-10-06)
- [ ] **Opt-in server-side debug log of `vals` stderr** — vals stderr is now visible only through local `stroem validate` / `stroem run` (server logs are value-free, and local runs use the operator's credentials, so a pod-only failure such as a missing IAM permission may not reproduce). An opt-in debug log would restore server-side visibility. User decision pending.
- [ ] **Extend `stroem validate` to every template field** — it compiles only `when`, `for_each` and agent prompts (plus secrets/connections at workspace load); script/env/input/args/manifest/approval/hook templates are first compiled at claim time, so an unknown filter there fails the step, not validation.
- [ ] **Restore `matching` / `spaceless` via tera-contrib `regex`** (ruling R23) — dropped in Tera 2 and documented in the upgrade guide; revisit if users ask.
- [x] Task 11: json_encode "sorted keys" wording (spec says parity with Tera 1)
- [ ] Task 11: conditionals.md note lacks pointer to `?.`/default for a null step output
- [ ] Task 1: add `assert!(is_vals_failure(&err.context(..)))` (wrapped-context detection) — lost with the deleted is_vals_failure_recognises test
- [ ] Task 1: `run_with_deadline` `wait()`/`try_wait()` failures are also labelled "vals could not be started" (`SpawnFailed`)
- [ ] Task 1: assert an exact column number once (off-by-one guard for start_col + 1)
- [ ] Task 1: validation-level tests for unknown-filter rejection in when/for_each/prompt and no expression in the message
- [ ] Task 1: check_template_syntax catch-all also rejects Io/Utf8Conversion kinds (stricter than spec wording; harmless)
- [ ] Task 1: tera_engine::base() dead code behind #[allow(dead_code)]
- [ ] Task 2: forged-throw test should also assert message == "undefined variable or field"
- [ ] Task 2: drift sub-shapes not exercised ("exists but its value is undefined", test/function hint forms, 7 of 8 constants)
- [ ] Task 2: context-conversion case checks only message (no canary/Display/Debug)
- [ ] Task 2: removed-builtin hint ignores Tera 1 kind (e.g. "filter `range`" though range was a function) — per-kind lists
- [ ] Task 2: enrich returns Tera's text slices (byte-equal) instead of &'static list entries; truncated "Invalid type" returns None instead of the generic sentence
- [ ] Task 3: `now` match arm `(_, true) if utc` awkward
- [ ] Task 3: tests missing slice floats/start>=end, filter without value, date naive/float, default boolean=true on undefined
- [ ] Task 4: CLI has no no-echo test for the invalid-JSON for_each path
- [ ] Task 4: truth table lacks "-0", "0e0", "NaN", " 0 ", "[ ]" rows
- [ ] Task 4: stale test name test_for_each_non_json_error_without_object_hint
- [ ] Task 5: comment that FRAMEWORK_KEYS and TERA_KEYWORDS are disjoint (log_lines branch relies on it)
- [ ] Task 5: test that a hyphenated non-keyword step (say-hello) yields no collision
- [x] Task 5: docs should mention `state is defined` now true without a snapshot (check T11 upgrade guide)
- [ ] Task 6: test_resolve_unavailable_workspace_is_distinct_error lacks `!contains("broken")`
- [ ] Task 6: typed classification (anyhow::Error::new(kind).context(label)) instead of phrase matching
- [ ] Task 6: models/workflow.rs test placed above `use super::*;`
- [ ] Task 7: redundant `{ }` block around scrubbed logging (~326)
- [ ] Task 7: scrub_env_error / scrub_hook_error duplicate — one helper in workspace_set
- [ ] Task 6: field-labelled type-ref resolution failure now matches no classifier phrase → 500 (structural, non-author condition; reviewer judged acceptable)
- [ ] Task 8: context guard in raw_detail_guard.rs is single-line only (multi-line with_context(|| { format!(..) }) skipped) — weak regression guard
- [ ] Task 9: proof values are hard-coded copies of fixture secrets — derive from the fixture (or assert yaml.contains(value))
- [ ] Task 9: no positive scrub test left (fail_task_step/fail_claimed_step/cascade scrub with value-bearing text) — seam test with synthetic text or TODO.md entry
- [ ] Task 9: test_claim_fails_agent_step_with_real_prompt_render_error lacks absence of nonexistent_var; jobs.rs `!contains("each")` → "each.item"
- [ ] Task 10: the § 3.9 item 3 comment could say Tera 1 errored here

### OutputDef Unification Review Fixes (2026-03-20)

#### Critical
- [x] `OutputDef.properties` missing `#[serde(default)]` — fixed: added `#[serde(default)]` — `workflow.rs`

#### Important
- [x] Non-deterministic property order in `to_json_schema()` — fixed: changed `HashMap` to `BTreeMap` — `workflow.rs`
- [x] Output field type validation only runs for `type: agent` — fixed: moved to `validate_action()` for all types — `validation.rs`

#### Tests Added
- [x] Backward compat: YAML with `output_schema:` parses but `action.output` is `None` — `workflow.rs`
- [x] Empty properties: `to_json_schema()` on empty `properties` map produces valid schema — `workflow.rs`
- [x] All-required fields: every field `required: true`, verify `required` array fully populated — `workflow.rs`
- [x] Non-agent action with output: `type: script` + `output` with invalid type now rejected — `validation.rs`
- [x] `type: text` rejected on agent output: tests InputFieldDef/OutputFieldDef type divergence — `validation.rs`
- [x] Mixed-type `options` array round-trips through `to_json_schema()` — `workflow.rs`
- [x] `OutputDef` parses from YAML without `properties` key (serde default) — `workflow.rs`

### 7B: Multi-turn + tools + ask_user (depends on 5d + 7A)
- [x] Strom task tools via rig Tool trait (StromTaskTool)
- [x] Built-in ask_user tool (reuses Phase 5d suspended status)
- [x] agent_state conversation persistence in DB
- [x] Multi-turn dispatch loop with max_turns
- [x] Concurrent tool calls (parallel child jobs)
- [x] Tool definition generation from task input schemas

### 7C: MCP client tools (depends on 7B)
- [x] McpServerDef in workspace YAML (mcp_servers section)
- [x] MCP client manager via rmcp
- [x] MCP tool discovery + execution
- [x] Mixed sync (MCP) / async (task) tool calls

### 7D: Move Agent Dispatch to Workers (2026-03-23)

- [x] `stroem-agent` shared crate (config, state, tools, provider, dispatch, loop_dispatch, mcp_client)
- [x] Extended ClaimResponse with agent fields (provider name, rendered prompt, MCP servers, agent_state, task tool schemas)
- [x] 3 new worker API endpoints (task-tool, suspend, agent-state)
- [x] Worker-side AgentExecutor with WorkerAgentContext (HTTP-based AgentContext impl)
- [x] Agent step routing in worker poller (agent steps skip workspace download)
- [x] Claim SQL updated: agent steps claimable by workers with "agent" tag
- [x] `compute_required_tags("agent")` returns `["agent"]`
- [x] Server-side dispatch removed: deleted `crates/stroem-server/src/agent/` module entirely
- [x] `rig-core` removed as direct server dependency (transitive via stroem-agent for shared types)
- [x] `propagate_to_parent` handles `agent_tool` child completions: injects results into `resolved_tool_results`, marks step ready for re-claim
- [x] `approve_step` handles agent ask_user: injects response into `agent_state`, marks step ready for re-claim
- [x] `ResolvedToolResult` struct + `resolved_tool_results` field on `AgentConversationState`
- [x] Worker config: `agents: Option<AgentsConfig>` + `tags: ["script", "agent"]`

### 7D Review Fixes (2026-03-23)

#### Critical
- [x] `agent_suspend_step` status transition broken — fixed: single atomic SQL transitions from `running` to `suspended` while setting output — `worker_api/jobs.rs`

#### Important
- [x] Raw SQL UPDATEs lack status guards — fixed: added `AND status = 'running'` / `AND status = 'suspended'` guards — `job_recovery.rs`, `web/api/jobs.rs`
- [x] Task tool parameter schemas lost on worker side — fixed: `TaskToolInfo.parameters_schema` carries pre-built JSON Schema from server — `loop_dispatch.rs`, `agent_executor.rs`
- [x] `resolved_tool_results.drain(..)` before LLM call can lose data — fixed: uses `.iter().clone()` then `.clear()` after injection — `loop_dispatch.rs`
- [x] No tools-list validation on `agent_task_tool` endpoint — fixed: validates task_name against step's `action_spec.tools` array — `worker_api/jobs.rs`
- [x] Agent log events not pushed to server — fixed: `WorkerAgentContext::log` calls `client.push_logs()` — `agent_executor.rs`
- [x] `unwrap_or_default()` on `serde_json::to_value` silently destroys conversation state — fixed: uses `.context()?` — `job_recovery.rs`
- [x] Duplicated system prompt / response parsing logic — fixed: inline code replaced with calls to `build_effective_system` / `build_final_output` — `dispatch.rs`
- [x] MCP server auth tokens over-shared — fixed: filters to only MCP servers referenced by step's tools — `worker_api/jobs.rs`

#### Minor
- [x] Unused `_cancel_token` parameter — documented cancellation gap in doc comment — `agent_executor.rs`
- [x] Double `get_steps_for_job` in claim handler — fixed: reuses `all_steps_for_job` from earlier fetch — `worker_api/jobs.rs`
- [x] `.unwrap()` on hardcoded YAML in `build_tool_definitions` — changed to `.expect()` — `loop_dispatch.rs`
- [x] Prompt template render errors silently dropped — fixed: `tracing::warn!` on render failure — `worker_api/jobs.rs`
- [ ] No retry on transient HTTP errors in worker agent context methods (task-tool, suspend, agent-state) — `client.rs`
- [x] Deterministic "jitter" in retry backoff — documented as intentional trade-off — `dispatch.rs`
- [ ] No worker identity verification on new endpoints — any authenticated worker can call task-tool/suspend/agent-state for any job/step — `worker_api/jobs.rs`

### 7D Missing Tests

#### Critical (zero coverage on core logic)
- [ ] `dispatch_agent_loop` — happy path (no tools), task tool call, ask_user, resume with resolved_tool_results, max turns exceeded, cancellation. Needs mock `AgentContext` — `loop_dispatch.rs`
- [ ] `propagate_to_parent` agent_tool branch — completed child, failed child, partial resolution, missing agent_state fallback — `job_recovery.rs`
- [x] `execute_agent_step` early-return error paths — 6 tests: missing provider, missing config, unknown provider, empty/missing prompt, missing action_spec — `agent_executor.rs`

#### Important (new endpoints/paths with no tests)
- [ ] `agent_task_tool` / `agent_suspend_step` / `agent_save_state` handler tests — `worker_api/jobs.rs`
- [ ] `approve_step` agent ask_user path — valid agent_state, missing agent_state fallback, wrong action_type — `web/api/jobs.rs`
- [ ] Worker client methods — `agent_task_tool`, `agent_suspend_step`, `agent_save_state` request/response format — `client.rs`

#### Medium (public function gaps)
- [x] `build_effective_system` — 4 tests: all combinations of system_prompt ± output schema — `dispatch.rs`
- [x] `build_final_output` — 7 tests: structured output, code fences, non-object error, invalid JSON, unstructured fallback — `dispatch.rs`
- [ ] Worker poller agent routing — workspace download skipped, WaitingForTools/Suspended don't report completion — `poller.rs`
- [x] `state.rs` — 3 tests: `resolved_tool_results` round-trip, empty omission, backward compat — `state.rs`

## Phase 5: Advanced Flow Control

- [x] 5a: Conditional flow steps (`when` expressions) — model, template evaluation, orchestrator, DB migration, validation, API, UI, docs, tests
- [x] 5b: For-each loops (fan-out/fan-in) — `for_each` + `sequential` on FlowStep, expand/check/aggregate in job_creator.rs, `each` variable, DB migration 022, validation, API, UI, docs
- [x] 5b review fixes (see Review section below)
- [ ] 5c: While loops (retry-until patterns)
- [x] 5d: Approval gates — `type: approval` action, `suspended` step status, `message` Tera template, `on_suspended` hooks, approve/reject API, recovery timeout, cancellation, frontend approval card

### 5d Review Fixes (2026-03-20)

#### Critical
- [x] Race condition: `approve_step`/`reject_step` repo methods with `WHERE status = 'suspended'` guard — `job_step.rs`
- [x] `on_suspended` hooks fire for root approval steps — `fire_initial_suspended_hooks()` called from all callers (tasks.rs, scheduler.rs, hooks.rs, mcp/tools.rs) — `job_creator.rs`
- [x] `on_suspended` hooks fire from `propagate_to_parent` — snapshot-diff pattern added — `job_recovery.rs`

#### Important
- [x] Input validation on approve — required fields enforced server-side against action's input schema — `jobs.rs`
- [x] `approval_message` preserved after approve — output merged not overwritten — `jobs.rs`
- [x] `rejection_reason` truncated to 4096 bytes (UTF-8 safe) — `jobs.rs`
- [x] `approval_message`/`approval_fields` surfaced unconditionally for `action_type == "approval"` — `jobs.rs`

#### Minor
- [x] Frontend: client-side validation of required approval fields before submit — `approval-card.tsx`
- [x] Frontend: `options` field renders as ComboboxField — `approval-card.tsx`
- [x] Frontend: `boolean` field renders as Checkbox — `approval-card.tsx`
- [x] Frontend: static indicator on suspended badge (no pulse) — `status-badge.tsx`
- [x] Frontend: "Waiting since" shown on suspended steps — `approval-card.tsx`
- [x] Warning log when approval message template is missing — `job_creator.rs`
- [x] Design doc migration number stale (says 023, actual is 024) — fixed in phase5d-approval-gates.md

#### Tests
- [x] Integration: approval happy path (suspend → approve → downstream runs)
- [x] Integration: rejection path (reject → step fails → downstream skipped → job fails)
- [x] Integration: cancel job with suspended step → step cancelled
- [x] Integration: root step suspends immediately
- [x] Integration: approval message in API response
- [x] Unit: `approve_step` returns 409 for non-suspended step
- [x] Unit: `approve_step` returns 404 for missing step
- [x] Unit: rejection reason truncation (ASCII, multi-byte UTF-8, exact boundary)
- [x] Unit: approval output merge preserves message
- [ ] Integration: approval timeout → recovery sweeper fails step (needs mock time)
- [ ] Integration: `on_suspended` hooks fire (needs hook workspace setup)
- [ ] Unit: `approve_step` returns 403 for View-only user (needs auth setup)
- [ ] Unit: approval step with `when: false` is skipped not suspended
- [ ] Unit: `for_each` + approval: `each` variable in message template rendering

## Review: Phase 5a Conditional Flow Steps (2026-03-12)

### Critical
- [x] Stale render context in cascade loop — context built once before loop; steps skipped/failed in iteration N invisible to condition evaluations in iteration N+1. Rebuild context inside loop after each pass. — `orchestrator.rs:25-62`, `job_creator.rs:155-169`
- [x] Missing `AND status = 'pending'` guard on `mark_skipped` — concurrent orchestrator+recovery can overwrite completed/running steps — `job_step.rs:527`
- [x] Missing `AND status = 'pending'` guard on `mark_failed` in `promote_ready_steps` — guarded inline SQL used instead of shared helper — `job_step.rs:498-512`

### Important
- [x] Failed steps excluded from render context — `continue_on_failure` + `when` referencing a failed step causes undefined variable error. Include failed steps with `{"output": null, "error": "..."}` — `job_creator.rs`
- [x] Case-sensitive truthiness in `evaluate_condition` — `"False"`, `"FALSE"`, `"null"`, `"none"` now falsy (case-insensitive) — `template.rs:94-101`
- [x] Condition evaluated from in-memory `flow_step.when` instead of DB `step.when_condition` — now uses `step.when_condition` from JobStepRow — `job_step.rs:449`
- [x] No infinite loop guard on cascade — `task.flow.len() + 1` safety bound with tracing::warn — `orchestrator.rs:39`, `job_creator.rs:161`
- [x] Batch `to_skip` and `to_fail` in `promote_ready_steps` — `to_skip` batched with `ANY($2)`; `to_fail` uses inline guarded SQL — `job_step.rs:481-512`
- [x] `when_condition` set twice in job detail API — removed flow config override, DB value is source of truth — `jobs.rs`

### Test Coverage
- [x] Integration: `promote_ready_steps` with actual `when` conditions (true→ready, false→skipped, error→failed) — `orchestrator_test.rs`
- [x] Integration: orchestrator `on_step_completed` with `workspace_config = Some(...)` and conditional steps (5 tests)
- [x] Integration: cascade — `when`-skipped step → downstream also skipped
- [x] Integration: root step `when` condition at job creation (immediate skip + cascade) — `integration_test.rs`
- [x] Integration: all steps conditional, all false → job completes as `completed`
- [x] Unit: `build_step_render_context` with skipped step → `{"output": null}`
- [x] Unit: `when` condition referencing skipped step's null output — `orchestrator_test.rs`
- [x] Integration: `when_condition` visible in job detail API response — `integration_test.rs`
- [x] Integration: `continue_on_failure` + skipped dependency + `when` condition interaction
- [x] Integration: `type: task` step with `when` condition (should skip without creating child job) — `integration_test.rs`
- [x] Integration: `when` with `render_context = None` leaves step as `pending` (recovery sweeper path) — `orchestrator_test.rs`
- [x] Unit: empty `when: ""` behavior documented — `orchestrator_test.rs`

## Review: Skipped-Deps-As-Satisfied (2026-03-14)

### Critical
- [x] `continue_on_failure: true` + all-deps-skipped incorrectly cascade-skips the step — guard on `!flow_step.continue_on_failure` — `job_step.rs:465`

### Test Coverage
- [x] Cancelled dep blocks step without `continue_on_failure` — Test 23 `orchestrator_test.rs`
- [x] Cancelled dep + `continue_on_failure: true` → step proceeds — Test 24 `orchestrator_test.rs`
- [x] All-deps-skipped + `continue_on_failure: true` → step proceeds (after bug fix) — Test 25 `orchestrator_test.rs`
- [x] Truthy `when` + all-deps-skipped → cascade-skip takes precedence — Test 26 `orchestrator_test.rs`
- [x] 3+ dep fan-in with heterogeneous statuses (1 completed + 2 skipped → runs) — Test 27 `orchestrator_test.rs`
- [x] `skip_unreachable_steps` does NOT treat skipped dep as blocking (regression guard) — `job_step_status_tests.rs`

## Review: Phase 5b For-Each Loops

### Critical
- [x] `type: task` + `for_each` broken — `propagate_to_parent` does not call `check_loop_completion` or `expand_for_each_steps` on parent job. Fixed: wired both into `propagate_to_parent` — `job_recovery.rs`
- [x] Non-atomic expansion — `expand_for_each_steps` did INSERT + N UPDATEs + mark_running separately. Fixed: added loop fields to `NewJobStep`/`StepInsertRow`, single INSERT — `job_step.rs`, `job_creator.rs`
- [x] DAG renders loop instance steps — Fixed: filter `loop_source !== null` before building nodes — `workflow-dag.tsx`

### Important
- [x] `mark_running_server` has no status guard — Fixed: added `AND status = 'pending'` — `job_step.rs`
- [x] Cancellation doesn't handle for_each placeholders — Fixed: added `cancel_server_managed_steps()` for running steps with `worker_id IS NULL` — `job_step.rs`, `cancellation.rs`
- [x] Progress badge only counts `completed` — Fixed: counts all terminal, shows failed count separately — `step-timeline.tsx`
- [x] `instancesExpanded` state resets on re-render — Fixed: lifted to `StepTimeline` level, keyed by step name — `step-timeline.tsx`
- [x] Dead `placeholderNames` set — Fixed: removed — `step-timeline.tsx`
- [x] Missing index on `loop_source` — Fixed: added partial index — `022_for_each.sql`
- [x] `skip_unreachable_steps` doesn't guard for_each placeholders — Fixed: added `for_each_expr.is_some()` guard — `job_step.rs`
- [x] `set_loop_metadata` removed — no longer needed after atomic expansion fix
- [x] Aria: "show N iterations" button — Fixed: added `aria-expanded` — `step-timeline.tsx`
- [x] `indented` padding — Fixed: uses `cn()` — `step-timeline.tsx`
- [x] `for_each` display truncation — Fixed: shows `[N items]` for arrays > 5 — `task-detail.tsx`

### Minor
- [x] `each.total` not exposed — Fixed: added to template context — `rendering.rs`, `job_creator.rs`
- [x] Instance step names leak into `build_step_render_context` — Fixed: filtered out `loop_source.is_some()` — `job_creator.rs`
- [x] `for_each_expr` stores JSON-serialized value — Fixed: stores raw string for templates, JSON for arrays — `job_creator.rs`
- [ ] `loop_total` redundantly stored per-instance row — derivable from COUNT, can drift on partial retries — `022_for_each.sql`
- [x] No empty-loop state in UI — Fixed: shows "0 iterations" badge — `step-timeline.tsx`

### Missing Test Coverage
- [ ] Integration: parallel for_each expansion + completion + output aggregation
- [ ] Integration: sequential for_each — promotion chain + failure stops remaining
- [ ] Integration: `type: task` + `for_each` (child job per instance, propagation)
- [ ] Integration: for_each with `continue_on_failure: true` and some failed instances
- [ ] Integration: cancellation mid-loop (all instances + placeholder cleaned up)
- [ ] Integration: recovery sweep with for_each instances
- [ ] Integration: concurrent expansion idempotency
- [ ] Integration: for_each root step (no deps)
- [ ] Integration: nested for_each (loop depends on loop)
- [ ] Integration: for_each with `when` condition false → step skipped without expansion
- [ ] Integration: for_each with empty array → step skipped
- [ ] Integration: for_each with dynamic template expression from upstream output
- [x] Unit: rollup output aggregation ordered by loop_index — `check_loop_completion` replaced by cascade rule R6; covered by `rollup_completed_orders_by_index_with_null_for_missing_output_and_cancelled_ok` — `crates/stroem-server/src/cascade.rs`

### Minor
- [x] Test 12 comment says "skipped as unreachable" but cascade-skip now happens in `promote_ready_steps` — update comment — `orchestrator_test.rs`

## Review: KubeRunner Log Stream Reconnection

### Critical
- [x] Dedup only skips 1 line but `sinceTime` is second-precision — Fixed: HashSet dedup over entire last second, timestamps enabled on all connections — `kubernetes.rs`

### Important
- [x] `parse_k8s_timestamp` failure silently drops `since_time` — Fixed: log warning + fall back to `since_seconds: Some(5)` — `kubernetes.rs`
- [x] No exponential backoff — Fixed: `min(1 << attempt, 30)` seconds — `kubernetes.rs`
- [x] `stderr_lines = stderr` overwrites termination reason — Fixed: `stderr_lines.extend(stderr)` — `kubernetes.rs`

### Minor
- [x] Lines without space in reconnect mode — Fixed: always use timestamps, consistent parsing — `kubernetes.rs`
- [x] `saw_any_line` semantics — Fixed: renamed to `received_any_data`, set before dedup skip — `kubernetes.rs`

### Test Coverage
- [x] Unit: `split_timestamp_line` normal + no-space + empty
- [x] Unit: `truncate_to_second` with nanos, no fraction, millis, no-Z
- [x] Unit: `parse_k8s_timestamp` valid RFC3339, valid no-nanos, invalid
- [ ] Integration: dedup with multiple lines at same timestamp (needs mock K8s API)
- [ ] Integration: clean EOF path, max reconnect exhaustion (needs mock K8s API)

## Review: Health Check + AppError Migration (2026-03-15)

### Critical
- [x] `middleware.rs:33` — `user_id()` returns 500 → changed to 401 Unauthorized
- [x] `auth.rs:112,170` — "Auth not configured" returns 404 → changed to 400 BadRequest

### Important
- [x] `health.rs:15` — `SELECT 1` wrapped in `tokio::time::timeout(3s, ...)`
- [x] `tasks.rs:335` — `create_job_for_task` validation errors now mapped to 400 BadRequest
- [x] AliveGuard extracted to `state.rs` as `pub(crate)`, removed from scheduler.rs and recovery.rs
- [x] `health.rs` test `test_alive_guard_drop_clears_flag` now tests real `AliveGuard`

### Minor
- [x] `api_keys.rs` — added `.context()` to all `ApiKeyRepo` calls
- [x] `jobs.rs:169,508` — `.into_response()` is actually required (return type is `Result<Response, _>`) — verified correct

### Minor
- [x] Validation doesn't catch typos in `when` variable references (step names) — documented as known limitation with comment — `validation.rs`
- [x] Two-pass validation silently passes unknown Tera filters — clarifying comment added — `validation.rs`
- [x] 13-element tuple in `create_steps_tx` replaced with `StepInsertRow` named struct — `job_step.rs`
- [x] Double step-list fetch per cascade iteration — TODO comment added for future optimization — `orchestrator.rs`
- [x] `REPEATABLE READ` transaction for `promote_ready_steps` — TODO comment added for future hardening — `job_step.rs`

## Roadmap Items (from review)

- [x] MCP server endpoint (Phase 7a): 8 tools, Streamable HTTP transport, auth support
- [x] MCP per-tool ACL enforcement (Phase 7a follow-up)
- [x] Event source triggers (Phase 5e): `type: event_source` trigger with stdout JSON-line protocol, exponential backoff restart policy, backpressure via `max_in_flight`, EventSourceManager background task
- [ ] Structured `ask_user` input: allow agent to pass a JSON schema with `ask_user` so the UI renders form fields instead of free-text (same pattern as approval gate `approval_fields`)
- [x] Leader election via pg advisory locks for scheduler/recovery — implemented in `leader.rs` + `events.rs` (LISTEN/NOTIFY event bus); `/healthz` is now leader-aware; see operations/high-availability.md.
- [ ] Generate OpenAPI spec with `utoipa`
- [ ] S3 as primary log store (eliminate local file dependency)
- [ ] Server push to workers (replace polling)
- [ ] Circuit breaker for worker→server communication
- [ ] Retry for final log flush and S3 upload
- [ ] Extract `stroem-orchestrator` crate (orchestrator, job_creator, job_recovery, hooks, scheduler)
- [ ] Kube runner artifact mount (sidecar uploader) — `/artifacts/` is not exposed on kube runners today; matches the existing state file-mount gap. Likely needs an init/sidecar that scans the emptyDir after main exits and POSTs to the worker upload endpoint.
- [x] linux aarch64 releases — `release.yml` builds the binaries natively on `ubuntu-24.04-arm` (four `*-aarch64-unknown-linux-gnu.tar.gz` assets) and publishes multi-arch (`linux/amd64,linux/arm64`) release images.
- [ ] Multi-arch `latest` / `sha-*` images from `build.yml` (needs native per-arch image builds + a manifest merge; today `linux/amd64` only) — open decision.
- [ ] `aarch64-apple-darwin` build of the `stroem` CLI — open decision.
- [x] **`retry:` on `type: task` steps (Phase B)** — done 2026-12-09 on `feat/task-step-retry` (the server switch `task_step_retry` was removed before release, user decision 2026-12-10): a failed attempt starts a new child job (step- and action-level `retry:`); the retry loop `retry_wake` creates every retry child; `child_jobs[].attempt` + UI "attempt N". Known limits are the 2026-12-09 entries under Architecture (spec § 5.1). Design spec `docs/superpowers/specs/2026-12-09-task-step-retry-design.md` (branch `feat/task-step-retry`): which failures retry (child failed / cancelled, timeout, dispatch failures), telling a stale child of an earlier attempt from the current one (a current-child id on the step row, which also closes the status-guard limit of the fix), `retry_history` lineage with each failed child's job id, `continue_on_failure` / `for_each` / hooks / settlement claim / dispatch claim and stamp / Restart / cancellation, rollout. Removes the validation warnings.

## Review: Unmatched Step Recovery (2026-03-05)

### Critical
- [x] `get_unmatched_ready_steps()` missing `AND action_type != 'task'` — task steps wrongly failed when no workers active
- [x] Add config validation: `unmatched_step_timeout_secs >= 5`

### Important
- [x] Rewrite SQL predicate `ready_at + interval < NOW()` → `ready_at < NOW() - interval` for index seekability
- [x] Add partial B-tree index on `ready_at WHERE status = 'ready'` in migration 016
- [x] Add test: inactive worker with matching tags must not protect step from Phase 4
- [x] Add test: zero workers registered — unmatched step should be failed
- [x] Add test: `type: task` step not failed when no workers active
- [x] Add test: empty `required_tags` step not failed when any active worker exists
- [x] Add test: config validation rejects `unmatched_step_timeout_secs < 5`

### Minor
- [x] Existing DB tests (`test_create_steps_and_claim`, `test_promote_ready_steps`) don't assert `ready_at`
- [x] Config parse test `test_parse_config_recovery_defaults` doesn't assert `unmatched_step_timeout_secs == 30`

## Review: Webhook Job Status Endpoint (2026-03-12)

### Critical
- [x] Secret leaked via `#[tracing::instrument]` — `webhook_job_status` only skips `state`; `query` (contains secret) and `headers` (contains Bearer token) logged in traces. Also `webhook_handler` doesn't skip `query`.
- [x] `webhook_handler` race guard missing `Cancelled` status — lines 112-114 only check `Completed | Failed`, inconsistent with new code that correctly includes `Cancelled`

### Important
- [x] `HashMap` reconstruction for secret validation — `StatusQuery.secret` round-tripped through HashMap for `extract_secret` compatibility. Refactor `validate_webhook_secret` to accept `Option<&str>` directly.
- [x] `Lagged` broadcast error silently treated as timeout — wildcard arm catches both timeout and `RecvError::Lagged`; should re-query DB on Lagged
- [x] Missing `Cache-Control: no-store` on webhook job status responses — mutable job status could be cached by intermediaries

### Minor
- [x] Duplicated terminal-status check (lines 293-295 and 307-309) — extract `is_terminal_status()` helper
- [x] Response struct vs `json!()` inconsistency — refactored `webhook_handler` to use typed `WebhookAsyncResponse`/`WebhookSyncResponse` structs — `hooks.rs`
- [x] Response missing timestamps (`created_at`, `completed_at`) — available on JobRow but not returned
- [x] UUID error message phrasing — fixed to `"Invalid job ID"` consistent with API — `hooks.rs`

### Test Coverage
- [x] Integration: malformed UUID returns 400 — `integration_test.rs`
- [x] Integration: unknown webhook returns 404 — `integration_test.rs`
- [x] Integration: unknown job_id returns 404 — `integration_test.rs`
- [x] Integration: IDOR — API-sourced job returns 404 — `integration_test.rs`
- [x] Integration: IDOR — job from different webhook returns 404 — `integration_test.rs`
- [x] Integration: secret required but missing returns 401 — `integration_test.rs`
- [x] Integration: valid secret (query param and Bearer) returns 200 — `integration_test.rs`
- [x] Integration: default no-wait returns current status — `integration_test.rs`
- [x] Integration: wait on terminal job returns immediately — `integration_test.rs`
- [x] Integration: wait timeout returns 202 — (covered by existing sync mode tests)
- [x] Integration: cancelled job treated as terminal — `integration_test.rs`

## Review: MCP Server Endpoint (2026-03-12)

### Critical
- [x] `source_type = "mcp"` violates DB CHECK constraint — `tools.rs:283` passes `"mcp"` but constraint only allows `trigger/user/api/webhook/hook/task`. Every `execute_task` call fails. Fix: migration `019_mcp_source_type.sql`
- [x] `"mcp"` missing from hooks `is_top_level` check — `hooks.rs:67-69` only matches `api|user|trigger|webhook`. MCP jobs won't fire workspace-level hook fallbacks. Fix: add `"mcp"` to match
- [x] Auth not enforced on MCP endpoint — `auth.rs` functions wired via task_local middleware + per-tool ACL checks

### Important
- [x] `can_execute` hardcoded — now uses ACL scope to determine Run vs View permission
- [x] Missing `#[tracing::instrument]` on public MCP functions — violates project convention
- [x] `not_found` uses wrong JSON-RPC error code — `tools.rs:133` maps "not found" to `invalid_params` (-32602). Should use custom code or `internal_error`
- [x] `list_jobs` limit accepts negative values — `tools.rs:416` `.min(100)` without `.max(1)`. Negative LIMIT = no limit in Postgres
- [x] `task.flow` iteration order is non-deterministic — `get_task` iterates HashMap, random step order each call

### Minor
- [x] `format_logs` timestamp slicing — uses `find('T')` instead of fixed offset
- [x] `json_result` error fallback doesn't JSON-escape error message — `tools.rs:142-143`
- [x] Double `Utc::now()` in `auth.rs:71-72` — minor TOCTOU; synthetic `exp` misleading for API key path
- [x] No audit trail for MCP operations — `source_id` now set to user email from auth context

### Test Coverage
- [x] Integration: `execute_task` → `get_job_status` happy path — `mcp_test.rs`
- [x] Integration: MCP endpoint disabled returns 404 — `mcp_test.rs`
- [x] Integration: `tools/list` returns all 8 tools — `mcp_test.rs`
- [x] Integration: parameter validation (invalid UUID, invalid status) — `mcp_test.rs`
- [x] Unit: `McpConfig` parsing (enabled/disabled/absent/unknown fields) — 4 tests in config.rs
- [x] Unit: `format_logs` edge cases (missing fields, short timestamps, Unicode) — 6 tests in tools.rs
- [x] Auth: 401 without token when auth enabled — `mcp_test.rs`
- [x] Regression: MCP-created jobs fire hooks correctly — `mcp_test.rs`

## MCP / CLI read parity (2026-11-21)

Every non-admin UI read in MCP and `stroem-api`; each MCP tool calls the
same `pub(crate)` function as its REST handler (`docs/internal/architecture/agents-and-mcp.md` § MCP Server).

- [x] `get_job_status` = REST job detail (`jobs::job_detail`): input, output, steps' input/output/retry history, links, `child_jobs`, `derived_jobs`, `input_files`; capped at 256 KiB of compact JSON (`cap_job_detail`, `truncated_values`); `stroem-api status` prints input/output and step outputs, `--json` the raw detail
- [x] `list_triggers` / `list_attention_triggers` (`triggers::{workspace_triggers, attention_triggers}`); `stroem-api triggers [-w WS] [--attention]`
- [x] `list_jobs` gains `search`, `source_type`, `offset`, `total` (`jobs::job_list`); `stroem-api jobs --workspace --task --status --search --offset`
- [x] `refresh_workspace` (`workspaces::refresh`, shared cooldown); `stroem-api refresh <WS>`
- [x] `get_task_stats` / `get_stats` (`tasks::task_stats`, `jobs::dashboard_stats`); `stroem-api stats [-w WS --task T]`
- [x] `list_workers` / `get_worker` (`workers::{worker_list, worker_detail}`); `stroem-api workers [ID]`
- [x] `get_input_file` (`input_files::job_input_file` + `stream::read_bounded`, 1 MiB); `stroem-api input-file <JOB> <FIELD> [-o PATH]`, streamed
- [x] `get_job_logs` description states the 4 MiB `tail_bytes` maximum; no full log over MCP (user decision: one message, logs can be 80 MiB)
- [ ] `get_job_status` cap replaces content values only: a job with thousands of steps (a `for_each` of 10 000) still gives an answer over 256 KiB, built whole in memory like the REST job detail. A step page (`steps_offset`/`steps_limit`) would bound it.
- [ ] `GET /api/workspaces/{ws}/triggers` (and MCP `list_triggers`) answers an empty list for a workspace in which the caller sees no task, while `refresh` answers 404 for the same caller — the trigger list confirms that the workspace exists. Pre-existing REST behaviour, mirrored.
- [ ] `GET /api/workers` (and MCP `list_workers`) has no ACL: any authenticated user sees every worker's name, tags and version. Pre-existing REST behaviour, mirrored.
- [ ] The older MCP read tools keep their own code (Codex, 2026-11-21): `get_task` (no `triggers`, `connections`, `can_execute`; flow as a summary list), `list_workspaces`, `list_tasks` (ACL from `resolve_acl_scope`, not the REST visibility rule), `get_job_logs` (its own lookup and ACL check around the shared `log_storage.read_tail`), `list_artifacts`, `get_artifact`. Moving them onto the REST functions changes their JSON keys (REST task detail uses `id`, and its `name` is the display name), so it needs a decision on MCP compatibility first.
- [ ] MCP not-found answers use the JSON-RPC `internal_error` code (pre-existing convention, `tools.rs::not_found`); `app_error` keeps it for REST `NotFound`. A client cannot tell "not found" from a server fault by code.

## Review: Timezone Support for Cron Triggers (2026-03-16)

### Important
- [x] Timezone tests use `Utc::now()` — pinned `now` for determinism in scheduler tests; triggers API test uses `Utc::now()` internally (can't inject), documented
- [x] `test_compute_next_run_with_timezone` now asserts exact UTC offset (01:00 UTC for 02:00 Copenhagen in winter)

### Test Coverage
- [x] YAML deserialization round-trip for `timezone` field — `workflow.rs`
- [x] Empty string `timezone: ""` rejected by validation — `validation.rs`
- [x] Hot-reload timezone removal (Some → None resets state) — `scheduler.rs`
- [x] `TriggerInfo` JSON serialization includes/omits `timezone` — `triggers.rs`
- [x] `compute_next_runs` with timezone and count > 1 (ordering) — `triggers.rs`
- [x] Runtime invalid timezone fallback to UTC in scheduler — `scheduler.rs`
- [x] DST spring-forward gap: trigger fires at first valid time — `scheduler.rs`
- [x] DST fall-back ambiguity: trigger fires once — `scheduler.rs`

## Review: Remove `cmd` from `type: script` (2026-03-17)

### Critical
- [x] `docs/public/llms.txt` line ~15 says `type: script` requires `cmd` or `script` — must say `script` or `source` (auto-generated from doc sources, fix source + regenerate)
- [x] `docs/public/llms.txt` line ~420 states `cmd:` is still accepted on `type: script` via backward compat — factually wrong, remove
- [x] `docs/src/content/docs/reference/worker-api.md` line ~91 — worker API example shows `"cmd"` in `action_spec` for a script step — external worker implementations will use wrong key
- [x] `workspace-ops/.workflows/healthcheck.yaml` and `notify.yaml` — live workflow YAML files using `type: shell` + `cmd:`, will fail validation on load
- [x] `crates/stroem-server/src/workspace/library.rs` line ~1040 — test fixture creates `type: script` + `cmd: echo hi`

### Important
- [x] `crates/stroem-worker/src/executor.rs` lines 211-213 — old in-flight jobs with `"cmd"` in action_spec get misleading error "must contain 'script' or 'source'"; should detect `cmd` key and provide actionable message
- [x] `crates/stroem-server/tests/integration_test.rs` — test `test_cmd_rendering_failure_fails_step` has stale name and 3+ comments referencing `cmd` instead of `script`

### Minor
- [x] `crates/stroem-common/src/validation.rs` line ~1172 — test named `test_validate_action_script_cmd_deprecated_warning` but now tests error, not warning
- [x] No explicit executor test for `type: docker` + `cmd` flowing through to `RunConfig.cmd`

## Review: Skipped Job Status (2026-03-18)

### Important
- [x] Scheduler: double serialization of `tstate.input` + `.ok()` inconsistency — reuse `input.clone()` from line 266 instead of re-serializing

### Test Coverage
- [x] Integration: `create_skipped()` DB test (testcontainers) — assert `completed_at IS NOT NULL`, `started_at IS NULL`, `status = 'skipped'`, no steps, not counted as active, included in retention sweep, appears in status counts
- [ ] E2E: cron trigger with `concurrency: skip` + active job → verify skipped job appears in `GET /api/jobs?status=skipped` and `GET /api/stats` shows `skipped >= 1`

## Data Retention (review findings 2026-03-18)

- [x] FK violation on `parent_job_id`: migration 020 adds `ON DELETE SET NULL` to `job.parent_job_id`, `job.worker_id`, `job_step.worker_id`.
- [x] FK violation on `job.worker_id` and `job_step.worker_id`: same migration.
- [x] Unbounded result set: `get_old_terminal_jobs()` now takes `batch_size` param with `LIMIT` clause (default 1000).
- [x] N+1 query: returns `RetentionJobInfo` struct with metadata directly, eliminating per-job `get()`.
- [x] Zero-value config validation: `worker_retention_hours` and `log_retention_days` must be >= 1 if set.
- [x] Retention interval: `retention_interval_secs` config (default 3600) with `last_retention_run` atomic tracking in AppState.

## Review: Event Source Triggers (2026-03-27)

### Critical
- [x] `source_id` format mismatch: worker now builds source_id from action_spec `workspace` + `action_name` to match server's `"{workspace}/{trigger_name}"` format.
- [x] Worker now calls `report_step_start()` at the start of `execute_event_source` so jobs transition to `running`.
- [ ] Resolved secrets stored in plaintext in `action_spec` JSON in `job_step` table. Consistent with regular step behavior but longer exposure window. TODO added for resolving at claim time.

### Important
- [x] Fingerprint now includes `task`, `input`, `restart_policy`, `backoff_secs`, `max_in_flight`.
- [x] Duplicate active jobs: reconciliation HashMap changed to `Vec` per source_id, duplicates cancelled.
- [x] Semaphore-full race: worker now reports step failure when event source semaphore is full.
- [x] Step completion: supervision loop now reports step completion to server on exit (all paths).
- [x] Worker shutdown now drains both regular and event source semaphores.

### Minor
- [x] `max_in_flight` backpressure implemented via tokio::sync::Semaphore in stdout processing.
- [x] K8s pod name now includes random UUID suffix to avoid collision on restart.
- [ ] K8s pod log stream can't distinguish stdout from stderr — known limitation of `log_stream` API.
- [x] Minimum 1s delay on success restart to prevent tight-loop spinning.
- [x] `merge_input` doc corrected from "deep-merge" to "shallow-merge".
- [x] 256KB body size limit added to emit endpoint via `DefaultBodyLimit`.
- [ ] No rate limiting on emit endpoint — mitigated by `max_in_flight` backpressure on worker side.
- [x] Docker containers now have `no-new-privileges` security option.
- [x] Emit endpoint validates `source_id` against workspace triggers (type, enabled, target task).

### Missing Tests
- [x] `compute_fingerprint` — determinism, order-independence, field sensitivity, None vs empty (6 tests)
- [x] `reconcile` integration tests — create/replace/skip/cancel branches (5 integration tests)
- [x] `emit_event` HTTP handler — happy path, 404, auth, invalid source_id (4 integration tests)
- [ ] `process_stdout_lines` — valid JSON, malformed, empty lines, cancellation, EOF (requires mock client)
- [x] Backoff formula — extracted to `compute_backoff_delay` with 5 unit tests
- [x] `max_event_sources` config — default value (5), explicit value (2 unit tests)
- [ ] Poller event source semaphore branching (requires mock server, lower priority)
- [x] DB migration — source_type + action_type CHECK constraints (2 integration tests)
- [x] `restart_policy_str` round-trip for all three variants

## Git refs follow-ups (spec 2026-10-02 § 16)

Feature: `ref:` (branch | tag | full SHA) on flow-step actions, `type: task` actions and scheduler/webhook triggers; jobs on a ref are pinned to one commit (spec `docs/superpowers/specs/2026-10-02-git-refs-design.md`, `docs/internal/architecture/git-refs.md` § Git refs, user docs `guides/git-refs.md` + `operations/migration-049-050.md`). Security and performance follow-ups are filed under § Security and § Performance above.

### Done (also fixes for deployments that never use `ref:`)

- [x] Cross-workspace steps keyed task state on the owner workspace — a cross-workspace step read `(action owner, caller task)` and its upload failed the workspace check. Fixed: the state coordinates come from the job (`web/worker_api/state.rs::StateCoords::of_job`; `?job_id=` on downloads, path ignored on uploads).
- [x] Sync webhook output unredacted — fixed: both sync branches and every branch of `GET /hooks/{name}/jobs/{id}` redact with the per-job set (`redaction::redact_job_output`); a transiently incomplete set answers 503 with `job_id`.
- [x] Webhook trigger not revalidated after `force_refresh` — fixed: authenticate against the cached definition first (no unauthenticated git refresh), then re-match on the refreshed config (gone → 404, errored → 500) and re-authenticate against the fresh secret.
- [x] MCP `get_job_status` and worker detail returned step `error_message` raw — fixed: per-job redaction, fail-closed (MCP error / masked row).
- [x] MCP `list_jobs` filtered ACL in Rust after `LIMIT` (denied jobs could fill the page) — fixed: SQL-side `JobRepo::list_with_acl` with the shared `JobAclScope`.
- [x] An old revision of a git workspace 404'd once it left the replica's tarball cache — fixed: built from a PinStore checkout (`pin-{sha}` cache key, no `.git`), 503 + `Retry-After` while the remote is unreachable, worker makes up to 12 requests 5 s apart.
- [x] Owner-side claim render errors of cross-workspace actions were scrubbed, not withheld — fixed: withheld by origin at claim (`rendering.rs::withheld_owner_error`).
- [x] Claim-time failures and recovery phases 1–2 could overwrite a step that completed or was reclaimed meanwhile — fixed: `Settlement::claimed_step_failed` (`expected = [Running]` + `expected_claim`).

### Roadmap

- [ ] Per-run ref override (API / UI / MCP / CLI) — the feature-branch testing case.
- [ ] Ref allow-list / trust gate per owner workspace (+ "a SHA must be reachable from an allowed ref"). Today anyone who can merge a `ref:` anywhere can run any ref of any git workspace with its secrets (accepted risk, spec § 12).
- [ ] Warm-up on publish (resolve + load a config's static refs in the background) and/or a background branch tracker; today the first pinned run after a push or restart pays fetch + checkout + load.
- [ ] `ref` on hooks (incl. a hook calling a ref'd `type: task` action), event sources, agent task tools and agent actions (agent MCP / task tools must be built from the action owner's pinned config — same work as cross-workspace agent actions).
- [ ] Ref-partitioned manual state upload (`POST …/state?ref=`).
- [ ] UI Re-run / Restart of a pinned job whose task does not exist on the default branch (the task page reads the live config).
- [ ] Pinning definitions for UNPINNED jobs (today's live-config drift).
- [ ] Libraries at a ref; bare-repo `git gc` in the PinStore; sharing pins across replicas.

### Pre-existing, found during the design (not made worse)

- [ ] The tarball-cache cleanup runs on the leader only (`recovery.rs`) while the cache is replica-local — followers never clean.
- [ ] `fail_or_retry` with an empty expected list accepts any status, so a recovery sweep can race a worker's completion (only the release path, `fail_claimed_step` and recovery phases 1–2 are guarded now).
- [ ] Cancellation is two non-atomic calls (`JobRepo::cancel`, then `cancel_pending_steps`) and the claim SQL does not check the job's status — a worker can claim a `ready` sibling in between. (`release_claim` cancels siblings itself when it finds the job terminal.)
- [ ] Job log lines are never value-redacted on read (REST, WebSocket, MCP `get_job_logs`).
- [ ] Job detail `child_jobs[]` shows a child's id / workspace / task / status / ref / revision under the PARENT's ACL (identifiers only; redaction skips the field whole, so no content field may ever be added to it).

### Behaviour gaps and deferred decisions

- [ ] **Permanent pin error at `advance`** fails the job (one transaction with `cancel_pending_steps_tx`), but terminal handling has no definitions: no hooks, no task retry, no completion notify (a sync webhook waits for its timeout and answers 202), and the job log is never archived. A pin-failed job also neither cancels its children nor signals running workers (same class as the cancel gaps).
- [ ] **Transient pin error on an already-terminal pinned job** (a cancel, or local-mode `complete_job`, advanced on a cold replica during an outage): the one-shot claim is taken and propagation runs, but hooks, retry, notify and archive are skipped for good (spec-sanctioned, "same as a missing workspace"). Fix: skip the claim on a transient error and widen the stalled-job query to unclaimed terminal pinned jobs.
- [ ] **`on_suspended` hooks are dropped for good** on a transient pin outage at suspend time (logged `[hooks] on_suspended hooks not fired: …`); that line can also be logged when no hook exists (noise).
- [ ] **`type: task` dispatch fails the step on a TRANSIENT pin error** — dispatch has no release path; needs a cold replica plus a git outage.
- [ ] **`agent_task_tool` answers 500 for every pin-load error**, including permanent ones (not classified 400).
- [ ] **Pin keep-set read is not atomic with job creation** — a pin resolved for a not-yet-committed job is protected only by `keep_recent_per_workspace` (default 5) and the in-use lease.
- [ ] **An unavailable LIVE action owner at claim fails the step** (consuming a retry attempt) instead of releasing it — ruling at Task 12; only `PinUnavailable` releases.
- [ ] **A claim lost after its answer was sent** (network drop, or the handler dropped during rendering after the configs arrived) is unprotected — pre-existing class. A spawned claim-selection task that panics leaves the step `running` until recovery or a timeout.
- [ ] **Webhook handler leftovers** — the non-refresh branch reads the config twice (`find_webhook_trigger`, then `get_workspace`; pre-existing two-read window, return the snapshot from the match); the sync completion arm answers a generic 500 without `job_id` on a DB error while re-loading the job (fall back to 202 `{job_id}`).
- [ ] **`GET /api/jobs?task_name=` without `workspace`** narrows for ACL users but not for admin / no-ACL callers (inconsistent).
- [ ] **`dispatch::init` falls back to the NULL state partition** on a `JobRepo::get` error (a cross-partition read on a DB error only).
- [ ] **MaskAll masks nested timestamps inside content fields** — a permanently unloadable pin degrades the approval form more than needed.
- [ ] **Silent error drops on redaction paths** — worker-detail DB errors become a masked row without a log; job detail's `config_for(...).ok()` drops its error; the redaction union is not deduplicated (k + 1 copies of the live values).
- [ ] **Owner-side withholding policy** — untagged `prepare` errors are SHOWN across a boundary by default (fail-open for future paths; consider withhold-unless-`Caller`-tagged); the action body is withheld even when the failing value is the caller's (over-withholding, per spec); the owner-side predicate is duplicated in `settlement/dispatch.rs` and `web/worker_api/rendering.rs` (move to stroem-common); the chain shows `resolving ActionDefault inputs`, a Debug-ish name.
- [ ] **`RoleScope.others` is documented as live** but the server passes `WorkspaceSet::load(…, Some(job cfg))`, an override of the job's own workspace; a qualified self-reference (`own.conn`) in a two-commit bucket falls back to the other commit through the merged view.
- [ ] **Message wording** — `[pin] … not available yet on this server` is also used for a "worker stopped waiting" release; "Template rendering failed at claim time" also covers pin and unloaded-owner failures; "action owner: workspace '…' is not available" is duplicated (`web/worker_api/jobs.rs` vs `rendering.rs`) and says "not available" even for an unknown workspace; the `PinLoadWithheld` backstop sentence lacks `@ref`; the status lists in `pinned_source.rs` docs omit `PinLoadFailed` / `CommitNotFound`.
- [ ] **A scheduler fire with a cold or slow ref resolves inline** (final review M4) — `trigger_target::resolve_trigger_target` runs ls-remote (`peek_timeout`) and a fetch (its own 300 s `load_timeout`) behind the per-workspace resolve lock, which has no acquire timeout, then `ensure` under another 300 s budget. One fire can outlast the scheduler's 300 s stall threshold, so the leader's `/livez` fails and the pod restarts (and with the default temporary `pin_store.dir` the next fire re-clones). Bound target resolution below the threshold, or beat during it. Listed under `docs/internal/architecture/operations.md` § Health Check "Known gap".
- [ ] **Superseded-revision tarballs of ORDINARY jobs no longer fall back to the live cache during a git outage** (final review M6) — `worker_api/workspace.rs::serve_pinned_revision` serves every git `?revision=` that is not the healthy current one from the PinStore (`pin-{sha}`) and never consults the live `(ws, sha)` tarball-cache entry (T14 ruling), so an outage now fails steps the cached live tarball used to serve (documented in `operations/migration-049-050.md`). Consider falling back to the live entry on `PinUnavailable`.
- [ ] **A stale sops/vals failure record skips the one-hour window** (final fix re-review) — `PinStore::record_secret_failure` keeps `first_seen` however old the last failure is, so a replica that saw one secret-class failure of a commit and never loaded it successfully afterwards escalates an unrelated short blip ≥ 1 h later straight to the permanent `PinLoadFailed` (step fails at claim / job fails at settlement instead of releasing or waiting). A gap reset would stop rarely viewed old jobs from ever escalating; pick a rule (e.g. reset when `last_failed` is older than the window).
- [ ] **The sops/vals negative cache is checked only on entry to `PinStore::ensure`**, not inside the single-flight `get_or_try_init` closure, so concurrent waiters behind a failing secret-class load each run their own load in turn (one sops/vals run per waiter per burst, not per request).
- [ ] **Job lists treat pinned jobs differently when the task is not in the live config** (final review M7) — `acl::build_job_acl_scope` evaluates the ACL over every distinct pinned `(workspace, task, task_folder)` triple, so the lists include pinned `_hook:*` jobs and pinned jobs of tasks gone from the live config, while their unpinned equivalents never appear (live pairs come only from live tasks). Decide one rule for both.

### Code quality

- [ ] The "ref without commit" guard exists in three places (`fire_single_hook` could take `Option<&PinRef>`).
- [ ] `job_creator::pin_at_ref` re-reads the `RefMemo` right after inserting into it (redundant: nothing else inserts within one creation); `resolve_task_for_step` and `resolve_step_action` carry `world: &RefWorld` + `memo: &RefMemo` as two parameters — one creation-context struct would remove both `#[allow(clippy::too_many_arguments)]` (Task 24b review). No `RefMemo` unit test.
- [ ] `trigger_target::resolve_trigger_target` calls `pins().ensure` a second time to get the `Arc<Pinned>` (an eviction between the calls gives a spurious MISSED); return the `Pinned` from `resolve_task_for_step`. The MISSED log does not name the failing stage.
- [ ] PinStore: `ensure` creates a slot and a `not_git` metric series before checking the source; permits can park on one workspace's repo lock, starving others; orphaned published dirs are kept until the next `open()`; `tree()` re-implements `ensure_commit`'s body; resolve-path fetches take no load permit, and a dropped resolve leaves a detached fetch holding the repo mutex; `hold_loads_for_test` is compiled into production (a `test-hooks` feature could gate all such hooks).
- [ ] `stroem_common::git_ref::is_valid_refname` does not reject a leading `-` or a bare `HEAD` (surfaces later as a resolve error); `check_git_ref` discards the parsed spec, so later code re-parses.
- [ ] `release_claim`: `pin_releases + 1 > max` vs `>=`; its terminal check treats unknown statuses as terminal; rollback errors dropped with `.ok()`. A failed release whose handler is gone is dropped silently (add `tracing::error!`).
- [ ] The compile-time claim-budget assert compares literals — move the worker's default request timeout to stroem-common and warn at startup when `pin_store.claim_load_budget_secs` is not below it.
- [ ] Stale comments: the HA-gate comment near the top of `recovery.rs::run_loop` and the `settlement/mod.rs` `resolve` doc. (The Phase 4.5 "never listed twice" doc was fixed by the final review, M8.)
- [ ] Worker detail repeats `acl::job_folder`'s live lookup, and runs it for pinned rows; the ACL → status mapping is duplicated in `web/api/tasks.rs` (the execute route and the pinned re-run's target check now share `require_task_run`; the source checks still map `check_job_acl` inline); the `"redaction set unavailable, retry"` literal appears in four places (shared const).
- [ ] Claim-time rendering after config selection is still unbounded by the claim budget (pre-existing, see "Claim-time `vals` rendering is unbounded").

### Missing tests

- [ ] `ensure_revision` actually calling `download_pinned_with_retry`; the live/pinned tarball-cache scenario tests wait 500 ms for the detached cache put (poll for the cache file instead).
- [ ] Scheduler MISSED side effects for an unknown workspace, a task absent at the ref and a folder owner (only a missing ref is covered).
- [ ] State: `?job_id=<nonexistent>` → 404; handler-level per-ref prune; `download_global_state` passes `""` as the task.
- [ ] Claim: the inherited self-qualified prefix strip through an input default; a cold-replica test proving the 500 is `PinUnavailable`; a malformed `ref` on a `type: task` action (F43).
- [x] Re-run / restart of a pinned source whose task changed `folder` at the new tip. (`pinned_rerun_restart_test.rs::pinned_rerun_and_restart_require_run_on_the_folder_at_the_new_commit`, final review I3.)
- [ ] e2e: an unpinned job with a step `action_ref` / `task_ref` pin; `v1.0.0` is a lightweight tag (annotated-tag peel not exercised end to end); `tests/.e2e-refs` is not in `.dockerignore`; `safe.directory = *` via `/etc/gitconfig` unverified until the full e2e run.
- [ ] PinStore: re-init of an unusable bare repo, `remote_set_url`, an expired budget; the waiter test does not pin the fail-fast check (`gate.entered == 1`); "at most one forced refresh" is shown by inspection only.
- [ ] Withholding guards for the `image` and agent-prompt claim sites; `unpinned_roles_match_prepare_action_input_cross` checks only wrapper plumbing.
- [ ] Test-only cleanup: `rp_` / `af_` / `rr_bounded` copies of `common::pinned::bounded`; leftover `#[allow(dead_code)]` stubs in `git_refs_read_paths_test.rs`; an inverted `STEP_IDENTIFIER_KEYS` assert in `read_path_audit_test.rs`; its header comment overstates "(deny + mask)" coverage; a stroem-db test relies on `create_job`'s source type differing from `trigger`.

## Templated refs follow-ups (spec 2026-10-15 § 14)

Feature: `ref: "{{ … }}"` on flow steps, `type: task` actions and webhook triggers (spec `docs/superpowers/specs/2026-10-15-templated-refs-design.md`, `docs/internal/architecture/git-refs.md` § Git refs, guide `guides/git-refs.md` § Templated refs, `operations/migration-051-052.md`).

- [x] An empty rendered value meaning "no ref" (D6 option A). Done 2026-10-23 (`git_ref::rendered_ref_value`; flow step, `type: task` dispatch and webhook; tests `tests/git_refs_empty_ref_test.rs`).
- [ ] An empty templated ref on a later step of an unpinned job reads its action definition from the live config at promotion, not at creation, while its files stay the job's revision (an un-ref'd step reads both at creation). Loading the config at `job.revision` through the PinStore would make them equal, at the cost of a pin load (and a git failure mode) per resolution.
- [ ] A trust gate for templated refs (`ref_allow` globs, or an owner-workspace policy).
- [ ] Close the transformed-secret path (D13): a restricted ref grammar, or masking ref identifiers in every outlet.
- [ ] A `type: task` ref and its child input from ONE evaluation of the caller's step input (§ 5.6 renders it twice).
- [ ] A privacy flag through `PinStore::ensure` / `ensure_tree` for a full-SHA ref whose value a `vals` secret holds (§ 10.3).
- [ ] Wait through a temporary git failure at promotion instead of failing the step (D7).
- [ ] A creation-time pre-check for templates that read only `input` (D8).
- [ ] Per-run ref override from API / UI / MCP / CLI (GR § 16).
- [ ] The claim SQL does not read the job's status: a `ready` step can be claimed between `JobRepo::cancel` and `cancel_pending_steps` (pre-existing, every step kind).
- [ ] Idempotent `type: approval` dispatch, then recovery of a `ready` task / approval row left by a crash (lifecycle-hardening spec). `type: task` dispatch has one winner since 2026-10-23; since 2026-12-09 (task step retry) its claim and the child insert are one transaction (`JobStepRepo::claim_task_dispatch_tx`).
- [ ] A cascade error after a server-side step failure is logged and swallowed: `dispatch::orchestrate_after_server_step_failure` (task / approval dispatch failures) and the deferred failure path in `settlement::deferred` (same pattern). A transient DB error there leaves dependents `pending` under a `running` job; for an UNPINNED job no recovery phase revisits it (Phase 4.5 lists pinned jobs only, Phase 4.6 needs a `ready` deferred row), so it waits for the job timeout or an operator cancel (pre-existing; Codex implementation review 2026-10-16).
- [ ] The dispatch round of `advance` / `init` (`settlement::deferred::DispatchRounds`, final review 2026-10-16) repeats only for a NEW deferred `ready` row. A plain `type: task` step promoted by an APPROVAL dispatch failure (`fail_task_step` → cascade, after the round's task dispatch) is still not dispatched until the next advance, and no recovery phase re-advances a `ready` task row (pre-existing). Widening the repeat condition to any newly `ready` `task` / `approval` row would close it, but changes jobs without `ref:`, so it was left out of the templated-refs branch.
- [ ] Templated refs on hooks, event sources, agent task tools, scheduler triggers.
- [ ] `idx_job_step_ready_claim` (GIN on `required_tags`) is not used by the claim or the unmatched sweep — GIN `jsonb_ops` cannot serve `<@`; the claim uses `idx_job_step_ready_ability` and the unmatched sweep `idx_job_step_ready_at`. Decide: drop it, or replace it with an index the claim can use (measured 2026-10-16).
- [ ] A failed literal connection pre-check at resolution reports the generic `Unresolvable` sentence; give it its own value-free kind without changing the creation-time 400 classification.
- [ ] Deep `type: task` nesting can exhaust a debug-build thread stack before `MAX_TASK_DEPTH` stops it (observed 2026-10-16: a templated self-call recursed until SIGABRT in a test, before the dispatch self-reference check existed); measure the release-build 2 MiB worker thread and decide whether creation needs an explicit depth check before the recursive Box::pin.

## Bugs Found & Fixed
- [x] **A timed-out `type: task` step with `retry:` started a second child while the first one still ran, and a stale child overwrote the step** (user report "Strøm ignores retry on a `type: task` step", 2026-12-09; reproduced by `task_step_retry_test.rs`). `retry:` (step- or action-level) on a `type: task` step was ignored when the child failed (`propagate` → plain `mark_failed`), but `build_step` persists the budget on the row, and the recovery step-timeout phase reached `fail_or_retry` for the row (no `worker_id`, so no claim check): the step went back to `ready` with `retry_attempt = 1`, nothing cancelled the child, and the next `advance` dispatched a second child. `propagate` wrote the parent step with no status guard, so a child that settled after a timeout failed its step turned the step `completed` under a `failed` job. The server `default_step_timeout` gives every task step a timeout, so no explicit `timeout:` was needed. Fixed (`fix/task-step-retry-timeout`): `build_step` writes no retry columns for a `type: task` row and `fail_or_retry` never retries one; a new recovery Phase 2.1 cancels every live `type: task` child whose parent step is no longer `running` (retried on each sweep); `propagate` writes only a `running` parent step (the `agent_tool` fallback excepted); validation also warns for `retry:` on a `type: task` action; `guides/retry.md` no longer says a failed subtask does not trigger the parent's task-level retry (it does, when the top-level parent job fails). Known limit: rows a pre-fix replica already reset to `ready`; rollout: every server replica first. Phase B (2026-12-09, `feat/task-step-retry`) replaced the never-retry rule and the validation warnings with a real retry (Roadmap).
- [x] **A `for_each` step with a `timeout` shorter than the whole loop stranded the job** (Codex review of the fix above, 2026-12-09; pre-existing). The placeholder row carries `timeout_secs` and is `running` for the whole loop, so recovery Phase 2 failed it once `timeout` elapsed from the loop's start (the server `default_step_timeout` too); cascade R5/R6 act only on a `running` placeholder, so a sequential loop's pending instances stayed pending and the job never settled. A placeholder with a retry budget went back to `ready` instead (a deferred `type: task` placeholder then dispatched a child of its own). Fixed: `get_timed_out_steps` skips placeholders (the timeout applies per instance) and `fail_or_retry` never retries one (`for_each_timeout_applies_per_instance_not_to_the_loop`).
- [x] **The kill report of a cancelled job's running step retried the step** (Codex review, 2026-12-09; pre-existing for every cancel). A cancelled job's worker reports the killed step `exit_code -1`; `complete_step` → `fail_or_retry` put a step with a retry budget back to `ready`, and a worker claimed and ran it again (the claim SQL does not read the job status). Fixed: `fail_or_retry` locks the job row `FOR SHARE` first and never retries a step of a job that is not `pending`/`running` (`cancelled_child_step_with_retry_is_not_retried`, `user_cancel_of_job_with_retryable_running_step_does_not_retry`). The reverse order (the retry commits, then the cancel, and a worker claims the `ready` row before `cancel_pending_steps` retires it; Codex round 2) is closed at claim: the claim handler cancels a claimed step of a job that is no longer `pending`/`running` (with its siblings) and runs terminal handling, instead of running it (`claim_of_a_cancelled_jobs_retry_does_not_run_it`).
- [x] **No leader for 16.5 h: a frozen node kept the leader lock** (prod 2026-10-19 ~09:50 → 2026-10-20 02:17 UTC, v0.18.1/0.18.3; `recalc-nightly` and every other cron trigger in the window missed). The leader pod's node went silent to Kubernetes (Karpenter `NodeRepair=false`), the process crawled on, and the node's kernel kept the `stroem-leader` session to RDS alive, so `pg_try_advisory_lock` failed for every other replica until the node was terminated. Fixed (spec `docs/superpowers/specs/2026-10-20-leader-stale-lock-design.md`, branch `fix/leader-stale-lock`): leader lease (`idle_session_timeout` 30 s, simple-protocol queries on the lock-holding session), leader validity (`is_leader()` lapses 20 s after the last successful ping was sent; ping/acquire timeouts), self-release when a gated loop is `Stalled` or `Stopped` for 30 s, a `leader:` config section (`lease_secs`, `self_release_after_secs`), follower logs naming the lock holder, scheduler beats before its first trigger load. Shared test image → `postgres:15-alpine`. Follow-ups: § "Leader election follow-ups" below; missed-fire replay still open (2026-09-16 entry).
- [ ] **Event-source reconcile probably cancels emitted jobs as "duplicate" consumers** (found by code reading during the trigger-run-status spec, 2026-10-20; no test, not seen in prod data). `event_source.rs::load_active_event_source_jobs` loads every non-terminal job with `source_type = 'event_source'`, grouped by `source_id`. Emitted jobs (`web/worker_api/event_source.rs::emit_event`) carry the same `source_type` and `source_id` as their consumer; only `task_name` (the trigger's `target_task`) differs, and their input has no `_fingerprint`. So in reconcile step 3 the consumer (fingerprint match) is kept and every pending/running emitted job of that trigger is cancelled ("cancelling duplicate job"), every `RECONCILE_INTERVAL_SECS` (30 s). With no live consumer, an emitted job is kept as `keep_idx = 0`, then cancelled for its empty fingerprint and a new consumer is created; step 5's `terminal_by_source` can likewise pick an emitted job's terminal row and apply the restart policy to it. Fix: filter both loaders on the consumer marker — `input ? '_fingerprint'`, present on every consumer since v0.14.0 (the trigger-run-status spec uses it, §5.1) — never on the trigger's current `task`, which can change; test: emit while the consumer runs, run `reconcile`, assert the emitted job is not cancelled. Related quirk: an emitted payload that carries its own `_event_source` or `_fingerprint` key (emitted input = trigger `input` defaults merged with the payload, `stroem-worker/src/executor.rs`) is treated as a consumer by the claim (`_event_source`) and by the trigger last-run lookup (`_fingerprint`); strip or reject those keys in `emit_event`.
- [x] **`runner: pod` steps run the workspace's LIVE files, never the step's pinned revision** (prod job `f3059681`, `jobs/recalc-pipeline`, 2026-10-12, found by checking a report that `ref:` steps ran `master`). `KubeRunner::build_pod_spec` (`stroem-runner/src/kubernetes.rs`) has the init container fetch `{server}/worker/workspace/{ws}.tar.gz` with no `?revision=`, so `download_workspace` serves the healthy current revision. The claim's `revision` (`step.action_revision ?? job.revision`) reaches only the worker's own `ensure_revision`, which `runner: docker` (bind mount of that dir) and `runner: local` use, but a pod does not. The URL dates from KubeRunner's first commit (d995b92), before revision pinning existed. The action spec (env, `source:` path) IS rendered from the pinned config, so a pod step gets the pinned YAML with the live files. Affected: a flow step with `ref:` (the four beta/stage ML steps of `recalc-pipeline` since the jobs repo's `182f60a`, 2026-10-08, ran `master` code with `dataset_target`/`model_environment` beta/stage — proven for `ml-impressions-beta`/`-stage` by the log: only company 7977 in the V2 loop and the `impressions_calculation.py:171` warning text, both `master`-only), a pinned job (trigger `ref:`), a cross-workspace action whose owner moved after job creation, and an ordinary job whose workspace moved mid-run (earlier and later pod steps run different code). Not affected: `type: pod` (no workspace). Fix: carry the revision to the runner (no field for it in `RunConfig` today) and add `?revision=` to the init URL. HA caveat: a revision that is not the replica's healthy current one goes through `serve_pinned_revision`, which answers 503 + `Retry-After: 5` while that replica's PinStore is cold — the worker's `ensure_revision` warms only the replica it reached — so the init `curl -sSf` needs `--retry`. Tests: extend the init-command test in `kubernetes.rs` to assert `?revision=`; a `tests/e2e.sh` § 20 case for a pod step at a non-current ref; note in `guides/git-refs.md` until fixed. **Fixed (worker-only change):** `RunConfig.workspace_revision` (the claim's `revision`, set in `executor.rs::build_run_config`) → `KubeRunner::workspace_tarball_url` adds `?revision=` (form-encoded); `workspace_init_script` downloads to a file with `curl --retry 11 --retry-delay 5`, then `tar xzf` behind `&&`. The old `curl | tar` also exited 0 when curl failed (tar's status, 0 on empty input with bsdtar), so a failed download could start the step with an empty workspace. Tests: `test_init_container_fetches_the_steps_revision`, `test_init_container_without_revision_fetches_live_workspace`, `test_workspace_tarball_url_encodes_revision`, and two that run the real script with curl against wiremock (`…_retries_unavailable_pin_then_extracts`, `…_fails_when_revision_is_gone`); `executor::tests::test_build_run_config_carries_claimed_revision`. No e2e case: `tests/e2e.sh` has no Kubernetes. Behaviour change: a pod step whose revision cannot be served (folder workspace moved, replica without the cached revision; commit force-pushed away) now fails instead of running live files — the same rule `local`/`docker` steps already had. Verified in `curlimages/curl:latest` (curl 8.22, BusyBox tar, uid 100): `/tmp` is writable, `tar xzf … -C` extracts, 503 is retried. Inherits the live-checkout archive race of a request for the CURRENT revision (see "Last-good serving", P1), like every runner.
- [ ] **A pod action's `manifest` can replace the `workspace-init` command and so drop revision pinning** (Codex review of the pod-revision fix, 2026-10-12). `merge_json` merges `initContainers` by `name`, and `validate_pod_overrides` checks only `privileged` / `allowPrivilegeEscalation`. Rejecting the override would break a custom `kubernetes.init_image` that needs its own command. Options: give the init container the tarball URL in an env var (e.g. `STROEM_WORKSPACE_URL`) so an override can stay pinned, then warn (or reject) when an override's command does not reference it; or restore the managed command and the `workspace` mount after the merge and add a separate config for the download command. Documented in `guides/runners.md` for now.
- [ ] **Job stuck `running` after its last step completed: nothing re-drives a job whose settlement was skipped** (prod job `e333e093`, `ai_traffic_model/weekly`, 2026-09-23 15:12 UTC, v0.16.5). The only step is `completed` (output `ok: true`), the job row is still `running`, `metrics_recorded_at` is NULL (terminal claim never ran) and the log is gone (it existed only on the handling replica's local disk and is archived only by terminal handling; both replicas were replaced by the 0.16.6/0.16.7 deploys). `complete_step` (`web/worker_api/jobs.rs`) commits `mark_completed` and THEN calls `step_settled` — two steps, not one transaction. Any gap between them strands the job for good. (a) `Settlement::resolve` returns `Ok(None)` when `get_config` is `None` (workspace in load error) or the task is missing, and `advance` then returns `Ok(())` for a non-terminal job, with only a `tracing::error!` to stdout and nothing in the job log. In 0.16.5 a single failed git poll (`peek_revision` → `None` → full `load` → error) made the workspace unavailable until the next tick. Since 0.16.6 a peek failure is skipped, but a failed LOAD still makes it unavailable. (b) The request dies after the commit (replica killed, or the worker's 30 s timeout drops the connection and hyper cancels the handler); `report_step_complete` is sent once and never retried (`poller.rs`). The trigger for `e333e093` could not be identified (server/worker logs gone, kubectl credentials expired); siblings `0aa431f9` (same worker, same revision, 15:14:23) and `bd83e55a` settled normally, and no `ai-traffic-model` commit landed between 15:03 and 15:38. No recovery phase covers "non-terminal job, no live step": Phase 3 only catches jobs with a `timeout`. Fix candidates: a recovery phase that calls `Settlement::advance` for jobs with no `ready`/`running`/`suspended`/`pending`-promotable step (after a grace period); write `resolve`'s early return to the job's `_server` log; make `report_step_complete` retry (`mark_completed` is unguarded, so a replay re-drives `advance`).
- [ ] **A `runner: pod` step is failed when its worker dies, although its pod runs on and succeeds** (prod job `71845d1f`, `ai_traffic_model/historical-backfill` re-run, 2026-10-12, v0.18.1). Karpenter force-evicted worker `stroem-worker-5b9f7c7968-dc2jb` (worker id `78fa876e`) at ~13:08 UTC when its spot node (`default-kwfdn`) was reclaimed. The step pod `stroem-71845d1f-historical-backfill-run` was on another node, kept running and exited 0 at 13:25:15 with its `OUTPUT:` line. Recovery Phase 1 had already failed the step at 13:10:42 (`Worker heartbeat timeout`), so the four downstream steps were skipped `unreachable` and the job failed. The output, and the log after 13:08:52, exist only in the pod. Restart From Step cannot recover it: a restart from a dependent carries the step as `failed`, and a bare `depends_on` omits the dependent again. Same worker loss also failed event-source consumer `11b276d2`. Earlier case of the same class: `eb6bceac` (2026-08-25, Karpenter drain). Fix candidates: (1) a KubeRunner step records its pod name on the step row, and recovery adopts the pod (another worker re-attaches, or the server reads the pod's terminal state and log) instead of failing it; (2) stale-worker recovery skips `runner: pod` steps whose pod still exists and is not terminal; (3) ops: run `stroem-worker` on on-demand capacity (both prod workers are on `karpenter.sh/capacity-type: spot` nodes).
- [ ] **A worker that shuts down loses its running steps although Kubernetes gives it time** (found with prod job `d9f79f72`, 2026-12-28; linked to the entry above, "A `runner: pod` step is failed when its worker dies"). Karpenter consolidated the worker's node (voluntary, `Underutilized`), so the worker got a SIGTERM. In `stroem-worker/src/poller.rs`, `run_worker` stops the heartbeat task on the same token that stops the poll loop, then drains for a hardcoded `DRAIN_TIMEOUT_SECS` = 30 s, although the Helm chart gives the worker pod `terminationGracePeriodSeconds: 300`. After the drain the process exits: its step pods run on, and recovery fails the steps after `heartbeat_timeout_secs`. A drain longer than that timeout would also be failed by recovery, because no heartbeat is sent. Do: (1) keep the heartbeat until the drain ends; (2) make the drain time configurable and default it below the Helm grace period; (3) hand running pod steps over to another worker (adopt the pod, candidate 1 of the entry above). Ops workaround: `karpenter.sh/do-not-disrupt: "true"` on worker and step pods.
- [ ] **A pinned revision 404s once its workspace moves, unless THIS replica happened to cache it** (prod job `7b468338`, `ai_traffic_model/backfill` re-run, 2026-09-24, v0.16.7). Step `ml-impressions[0]` (cross-workspace `jobs_beta.ml-traffic-impressions`, `action_revision` `c6125799`, stamped at creation 14:16:34 UTC) failed at 14:49:48 with `Revision 'c6125799…' no longer available for workspace 'jobs_beta'`. `jobs_beta` had moved to `18e9c94f` at 14:17:05 and to `c2029126` at 14:40:09. The keep-set (`JobRepo::tarball_keep_revisions`) did list `c6125799`, but there was nothing to keep. `TarballCache` is filled only on demand: `web/worker_api/workspace.rs` writes a revision the first time a worker downloads it WHILE it is still current. The directory (`log_storage.local_dir/../tarball_cache` = `/var/stroem/tarball_cache`) is in the container's writable layer, per replica, so every restart empties it. The only earlier download of `c6125799` (source job `64cbab91`, 10:48 UTC) was served by pods that the 0.16.7 deploy replaced at 13:55. The same hole affects a job's OWN revision: a job whose first step is claimed after a reload, a download that lands on the other replica, or any restart between two steps. A cross-workspace step makes it much more likely because the owner's revision is pinned at creation but may be fetched for the first time 30+ minutes later. Fix candidates: (1) snapshot on pin — build the tarball when a load publishes a new revision (also removes the live-checkout race noted under "Last-good serving"); (2) store tarballs in the shared `BlobArchive` (S3) keyed by `(workspace, revision)` and read local → blob → current-build → 404, with the retention sweep pruning the blob store by the same keep-set; (3) for git sources, rebuild a missed revision from the clone's commit tree (the clones are full, not shallow). Libraries are bundled into the tarball at their CURRENT revision, and that still breaks (3). Recommended: (1) + (2). **Partly addressed by git refs** (merged `51243e5`, 2026-10-05): `download_workspace` now serves a git `?revision=` that is not the healthy current one from the PinStore (`serve_pinned_revision`, cache key `pin-{sha}`), rebuilt from the PinStore's own bare clone of the remote — fix candidate (3) — so a superseded revision no longer 404s for ordinary or pinned jobs while the commit is still on the remote. Still open: folder workspaces (no history to rebuild from); a commit force-pushed away and garbage-collected (404 `CommitNotFound`); a git outage on a replica that has not fetched the commit (503 `Retry-After: 5`, the worker retries for about a minute, then the step fails); the library caveat above. Candidates (1) + (2) would still close those.
- [x] **WebSocket log stream lost chunks pushed right after connect** (CI failure of `test_ws_live_log_streaming` on the v0.16.6 release commit, 2026-09-24). `handle_ws` read the backfill and only then subscribed to the job's broadcast channel; `LogBroadcast::broadcast` is a no-op without a subscriber, so a chunk pushed between the backfill's read point and the subscribe reached neither. Pre-existing, but 0.16.6 widened the window: `read_tail` pins the file length when it opens the file, where the old `get_log` read to EOF. Fixed: `subscribe_then_backfill` subscribes first (a chunk pushed during the read may now arrive twice). Regression test: `ws::tests::chunk_pushed_while_backfill_is_read_is_delivered_live`. Exact de-duplication (chunk offsets) deliberately not done — the UI does not use the WebSocket. Same change (Codex review): `handle_ws` called `remove_channel` while its own receiver was still alive, so the no-receivers check never passed and every job ever viewed over the WebSocket kept its channel allocated (not its chunks — Tokio frees queued values when the last receiver drops) for the life of the process; subscribing first also added an early exit that skipped cleanup entirely. `forward` now owns the receiver, so every exit drops it before cleanup. Regression tests: `ws_viewer_close_removes_job_channel`, `ws_viewer_dropped_with_backfill_pending_removes_job_channel` (ha_test.rs).
- [ ] **WebSocket live delivery has silent gaps** (Codex review, 2026-09-24; pre-existing). A viewer more than `CHANNEL_CAPACITY` (256) chunks behind gets `RecvError::Lagged` and skips the oldest with only a server-side warning; a single line over `NOTIFY_MAX_BYTES` pushed through another replica is signal-only and never reaches this replica's viewers (`events.rs` logs it and moves on). Options: send the client a gap marker, or re-read the local tail server-side on `Lagged`. Neither recovers a signal-only chunk on a peer: its bytes were never written to that replica's file (a running job's tail reads only the local file), see "In HA the replica that wins the terminal claim may not hold the complete local log". Also missing: a deterministic integration test of the backfill/live handoff (pause a real backfill after its read point, push through the worker API, assert delivery) — today only the `subscribe_then_backfill` unit test pins the order.
- [ ] **Pod names can still collide when sanitization maps two step names to one** (found in the Codex review of the label fix, 2026-09-24). `x[0]` (a `for_each` instance) and a literal step `x-0`, or `a_b` and `a-b`, give the same short pod name; only a name over 63 chars gets a hash. The job-id prefix (8 chars, never sanitized) is also the only per-job part. The `x[0]` case only became reachable with the label fix: before it, a `for_each` instance's pod was rejected at creation (unless a manifest override replaced the label). The `a_b`/`a-b` case predates it. (The retry of a step whose earlier pod still exists is fixed; see the entry below.)
- [x] **A pod step's retry could never succeed after its worker died** (prod job `d9f79f72`, `jobs/recalc-pipeline`, v0.18.7, 2026-12-28). The dead worker's pod kept its name and kept running; both retries failed in under 100 ms with 409 `AlreadyExists`. Fixed on `fix/pod-retry-name-conflict`: the attempt is in the pod name, and a retry deletes the earlier attempt's pod and waits until it is gone (`pod_replace.rs`); worker `start`/`complete` reports are fenced on the attempt. Spec `2026-12-28-pod-retry-name-conflict-design.md`.
- [ ] **A stale worker's other calls are not fenced on the attempt** (spec 2026-12-28 § 4) — only `start` and `complete` carry `retry_attempt`. The state and global-state uploads, the artifact upload and `delete_step_artifacts`, and the agent endpoints (`task-tool`, `suspend`, `agent-state`) accept a superseded attempt. A worker that was cut off after its step succeeded can upload state or replace artifacts of the attempt that runs now. Log lines interleave. Agent steps also: a resumed agent step keeps its `retry_attempt`, so a late failure report of the worker that suspended it passes the fence (it needs the claim identity), and `poller.rs` runs an agent although its `start` failed with a transport error.
- [ ] **A stale worker between `start` and pod create can still start a second writer** (spec 2026-12-28 § 4, narrow) — its pod appears after the retry listed the pods. Candidate: list again after the create and give way to a later attempt. Also: pod logs are read by name, so with a fixed manifest `metadata.name` a stale worker can read the replacement's log; check the UID after the stream opens.
- [ ] **A DockerRunner container outlives its worker** (checked 2026-12-28) — no name conflict (the Docker daemon names the containers), but nothing stops the container of a dead worker, so a retry can run beside it when the daemon survives the worker (host socket). Containers carry no job/step label to find them by.
- [ ] **A manifest override of `metadata.name` breaks pod tracking** — the pod is created under the override's name, but KubeRunner's GET/log/delete calls still use the computed `pod_name` (`kubernetes.rs` `execute`). Either reject `metadata.name` in `validate_pod_overrides` or read the name back from the built spec. `metadata.labels` overrides are not validated either and can reintroduce an invalid label value.
- [x] **Every `for_each` instance on a pod runner failed to start** (prod jobs `64cbab91`, `1b1c30e6`, 2026-09-23/24, `ai_traffic_model/backfill` step `ml-impressions[0]`). KubeRunner put the raw step name into the `stroem.io/step` label; `[`/`]` are not allowed in a Kubernetes label value, so the API server rejected the pod with a 422 before it existed. The raw label dates from KubeRunner's first commit (d995b92), before `for_each` existed, so every `for_each` instance on a pod runner hit it unless a manifest override replaced the label. `continue_on_failure: true` on the step hid it: the job stayed green and the downstream merge ran without the step's output. Fixed: `KubeRunner::step_labels` runs every label value through `sanitize_label_value` (`[-A-Za-z0-9_.]`, ≤ 63 chars, alphanumeric ends; already-valid values unchanged) and the raw name goes into the `stroem.io/step-name` annotation. Same fix: a pod name longer than 63 chars was cut at the end — where the instance index lives — so `step[10]` and `step[11]` of a long-named loop collided; `pod_name` now ends a truncated name in an FNV-1a hash of the untruncated inputs (a 32-bit hash: collisions are unlikely, not impossible). Regression tests: `test_step_labels_for_each_instance_are_valid`, `test_pod_name_for_each_instances_with_long_names_stay_distinct` (`kubernetes.rs`).
- [x] **Worker log pushes over 2 MiB were rejected with 413 and silently dropped** (big-log e2e, 2026-09-23) — fixed: `push_logs` chunks requests at 1 MiB. A step whose output arrives faster than the worker's 1s periodic flush (e.g. a tight loop that finishes in well under a second) sent its entire buffered log in one unconditional "final push" request; `POST /worker/jobs/{id}/logs` has no `DefaultBodyLimit` override, so it fell back to axum's default 2 MiB limit and rejected anything bigger with 413, logged only as a `WARN` and never retried — the step still reported `completed` but its log was permanently unrecoverable (`x-stroem-log-source: none` forever). Found via the Task 16 `big-log` e2e fixture (20000 fast `echo`s), which reproduced it deterministically. Fixed: `stroem-worker::client::push_logs` now splits into sequential requests of at most `LOG_PUSH_MAX_BYTES` (1 MiB) each, estimating size with `serde_json::to_vec` per entry plus a small envelope constant; stops at the first failed chunk and names it in the error.
- [ ] **A single log line whose JSON exceeds the server's 2 MiB body limit is still rejected (413) and dropped** — `push_logs`'s chunking (above) isolates an oversized entry into a chunk of its own rather than splitting it further, so a single line bigger than the server's body limit still fails outright.
- [x] **A completed sibling laundered an upstream failure: a step with mixed dependencies ran although one of them was skipped `unreachable`** (prod 2026-09-17, `jobs/recalc-pipeline` restart `3d2553df`: `ml-prediction-master` OOM-killed → `ml-impressions-master` skipped `unreachable` → the `for_each` merge, with two completed siblings, expanded anyway, and aggregation, monitoring and the JCDecaux upload followed). `cascade.rs::deps_satisfied` counted every `skipped` dependency as satisfied and the taint check ran only under `all_deps_skipped` — the continue-when-skipped spec had decided that deliberately (§13). Fixed 0.16.5: `dep_tainted` (skipped `unreachable` or NULL reason) counts like a FAILED dependency in `deps_satisfied` and `any_dep_carries_failure`, so R2, R3 and the R4 placeholder branch skip the dependent `unreachable` unless it has `continue_on_failure`; by-choice skips still count as satisfied. Spec revision 4 (`2026-09-09-continue-when-skipped-design.md`). Behaviour change, in the release notes.
- [x] **`for_each` placeholder directly downstream of a FAILED step is never skipped → job stuck `running`** (found by Codex review of the restart spec, 2026-09-07). `skip_unreachable_steps` ignores placeholders (`job_step.rs:819-822`) and `expand_for_each_steps` just `continue`s when a dep is failed/cancelled (`job_creator.rs:722-737`); the 2026-09-02 fix covered only the *skipped*-dep case. Fix: in `expand_for_each_steps`, mark the placeholder `skipped` when a dep is failed/cancelled and the flow step is not `continue_on_failure`. Hotfix candidate. Spec §13/P1.
- [x] **`type: agent` steps cannot be claimed by any worker** — `claim_ready_step` and the unmatched-step sweep exclude `action_type = 'agent'` (`job_step.rs:319`, `:967`). Regression from retry commit `ed67c76` (2026-04-08), which re-added `'agent'` to the `NOT IN` list after agent dispatch had moved worker-side; no test claims an agent step and prod has never run one, so it went unnoticed. Fix: drop `'agent'` from both lists + an integration test that claims an agent step with the `agent` capability. Spec §13/P2.
- [x] **Jobs that settle at creation skip terminal handling** (no hooks, log archive, metrics) — creator marks terminal directly (`job_creator.rs:414-428`), only worker `complete_job` and cancellation call `handle_job_terminal`. Also the creator's check ignores `continue_on_failure`/`cancelled` and drops output vs `orchestrator.rs:132-203`. Fix planned in restart spec §4.3 (shared `settle_if_all_terminal` + `terminal_at_creation`). Spec §13/P3-P4. Fixed: creation-settlement unification plan (2026-09-07) — `orchestrator::settle_if_all_terminal` shared by orchestrator and creator, `job_recovery::finalize_created_job` runs `handle_job_terminal` once when `terminal_at_creation`.
- [x] **Child `type: task` job that settles synchronously at creation never propagates to the parent step** (parent stays `running`) — `job_creator.rs:616-654` logs the child id only; propagation lives in terminal handling. Spec §13/P5. Fixed: creation-settlement unification plan (2026-09-07) — `job_recovery::reconcile_settled_children` picks up children settled at creation, called from every creation entry point and after `handle_task_steps`.
- [x] **`rerun` jobs are not top-level for workspace hooks** (`hooks.rs:95-98` lists api/user/trigger/webhook/mcp/retry) — a re-run's failure fires task-level hooks only. Spec §13/P6. Fixed: creation-settlement unification plan (2026-09-07) — `hooks::is_top_level_source` now also includes `rerun` and `restart`.
- [ ] **Scheduler stopped firing on a live leader after every git workspace errored at once** (prod 2026-09-16 20:50 UTC, v0.16.3; `recalc-nightly` and all other triggers missed until restart). GitHub transiently rejected the SSH key for all repos → six workspaces went to load-error placeholders for ~60 s → `load_triggers` saw zero triggers. Event-source manager and recovery sweeper recovered; the scheduler task never logged again although it did not exit (`/healthz` green, leader lock held, no wedged DB session, workspace `RwLock`s readable). By code reading `run_loop` should recover via the 60 s empty-map fallback, so the hang point is unknown. Thread dump of the hung leader (2026-09-17 07:28 CEST): only two threads — main in `futex_wait_queue`, ONE `tokio-rt-worker` idle in `ep_poll`; nothing blocked in a syscall, so the scheduler task is stranded/never woken rather than stuck in git or the DB. Prod runs a SINGLE-worker runtime: the Helm CPU limit is `500m`, `available_parallelism()` honours the cgroup quota and returns 1, and `#[tokio::main]` sizes from it — so every `GitSource::load` `block_in_place` hands off the only core (eight of them overlapped at 20:49:58–20:50:06, exactly when the scheduler's sleep expired). Repro to try: `worker_threads = 1`, several git sources failing concurrently, a task sleeping across the window. Consider an explicit `worker_threads` floor (e.g. `max(4, n)`) in `main.rs` and moving git fetch to `spawn_blocking`. Hardening DONE on branch `fix/scheduler-liveness-last-good-config` (Codex-reviewed, thread 01a0adf3): (1) `/livez` liveness probe — per-loop monotonic `Heartbeat`, beats per unit of work, separate from `/healthz` readiness (`docs/internal/architecture/operations.md` § Health Check); (2) "unavailable ≠ removed" — the scheduler keeps the schedule of a workspace in load error and a fire inside the outage is logged MISSED with no side effects (`docs/internal/architecture/workspaces.md` § Multi-Workspace). NOT done, on purpose: keeping the event-source consumer alive through an outage — `/worker/event-source/emit` 404s while the workspace is unavailable and `stroem-worker/src/executor.rs` sends each payload once and drops it on error, so a retained consumer would discard queue messages; needs emit retry/backpressure on a 503-style "unavailable" response first (then also: observe `desired` and `unavailable` in ONE pass, and let `triggers: false` override unavailability). STILL OPEN: root cause of the hang + the single-worker runtime (repro: `worker_threads = 1`, several git sources failing concurrently, a task sleeping across the window; consider a `worker_threads` floor and `spawn_blocking` for git fetch); missed-fire catch-up for cron triggers (scheduler state is in-memory only, a fire inside an outage is logged MISSED and never replayed); a single work unit with an unbounded external call (`force_refresh` git reload with no timeout, `vals` subprocess) can still outlast its stall threshold — put a timeout around `source.load()`.
- [ ] **Last-good serving: keep a workspace runnable through a failed reload** (option 3 of the 2026-09-16 incident follow-up; needs a spec + Codex gate). A first attempt (`is_servable()` = healthy OR `source.revision()` unchanged since the last good load) was reverted after Codex review (thread 01a0adf3) because a revision cannot vouch for a LIVE, MUTABLE checkout: (P1) the worker tarball is archived from the live clone dir, so a download racing the next `reset --hard` (or a fresh re-clone) caches B/mixed files under revision A, and the worker trusts its revision dir forever — this race already exists for healthy reloads, last-good serving widens it to the whole recovery window; (P2) the watcher calls `source.load()` outside `reload_state`, so an API reload can install config A while recording the watcher's revision B; (P2) a FAILED `remote.fetch` can still move refs/packfiles under `.git`, which IS in the tarball; (P3) a same-revision failure in secret/connection rendering would serve previously resolved credentials indefinitely, and cross-workspace error classification shifts (stale owner ⇒ `has no action` 400 instead of 500). Design must cover: immutable per-revision snapshots (or a lock spanning the archive read), watcher + API loads serialized with config and revision returned as ONE load result, `.git` excluded from the tarball or from the identity guarantee, `None == None` revisions never treated as identity, an explicit staleness policy, and tests for archive contents during recovery.
- [ ] **Task retry copies resolved `job.input`**, so a rotated/deleted/un-shared connection keeps supplying old credentials to retry jobs (`job_recovery.rs:912-927`; objects pass `resolve_connection_inputs` untouched, `template.rs:593-603`). Consider replaying `raw_input`. Spec §13/P7.
- [x] **Post-commit job initialisation errors return 500 and leave a committed `pending` job** (`job_creator.rs:352-401`). Spec §13/P8. Fixed: creation-settlement unification plan (2026-09-07) — post-commit init errors now fail the live steps (`[creation] initialisation failed: …`) and mark the job failed instead of surfacing a 500.
- [ ] **`agent_suspend_step` replays pending tool-call children before the suspend UPDATE, which can match zero rows** (found during Restart From Step doc pass, 2026-09-08). The handler replays already-resolved task-tool children first, then runs its `WHERE status = 'running'` transition to `suspended`; if that replay resolves the last pending tool call, the step is no longer `running` by the time the UPDATE runs, so it matches zero rows (the affected-rows count is not checked) and `on_suspended` still fires for a step that was never actually left suspended. Currently unreachable in production because `loop_dispatch` handles `ask_user` before pushing any task-tool calls, so a suspend request never arrives with tool children still pending — but the ordering is fragile and should be fixed defensively (check tool state before racing the UPDATE, or check `rows_affected`) rather than relying on that call-order invariant. `crates/stroem-server/src/web/worker_api/jobs.rs`.
- [ ] **Restart From Step follow-ups** (spec `docs/superpowers/specs/2026-09-07-restart-from-step-design.md` §8, shipped 2026-09-08 without these): artifact carry-over (a rerun step reading `/artifacts/` from a carried-over upstream step finds nothing — artifacts are per-job); state-snapshot pinning (carried/rerun steps see the *latest* task-state snapshot at claim time, never the one the source job actually saw); `POST /api/jobs/{id}/restart` returns `400` for an unloaded workspace or a task removed from it, where some other endpoints treat workspace unavailability as 404/500 — worth reconciling for consistency; restarting a job that is NOT top-level is now rejected outright (400) rather than creating a detached job tree, so if child restarts are ever wanted they need `parent_job_id`/`parent_step_name` threaded through `create_restart_job` as a deliberate design change.
- [x] **Restart dialog shows `carried_failed_tolerated`** (Restart From Step follow-up, 2026-09-08): done with Restart failed steps (2026-11-02) — a muted note lists tolerated carried failures in both modes and points to Restart failed steps.
- [ ] **Restart failed steps: instance-level loop restart** (spec `docs/superpowers/specs/2026-11-02-restart-failed-steps-design.md` § 3): a `for_each` loop with failed instances reruns as a whole; restarting only the failed instances is not supported.
- [ ] **Restart failed steps skips a cancelled-only loop** (same spec § 3): a placeholder whose instances are all `cancelled` rolls up `completed` (`docs/internal/architecture/job-lifecycle.md` § For-Each Loops, pre-existing quirk), so an all-failed restart carries it instead of rerunning it. Goes away if the rollup is fixed.
- [ ] **An old server binary cannot start after a newer migration** (found 2026-11-02, Codex review of the restart-failed-steps spec): `run_migrations` uses the default sqlx migrator, which refuses an applied migration the binary does not know (`VersionMissing`). A pod restart of an old replica mid-rollout, or a rollback, fails to start until `DELETE FROM _sqlx_migrations WHERE version = N`. True for every migration; only the restart-failed-steps guide documents it (055 is `IF NOT EXISTS` so it re-applies). Consider `set_ignore_missing(true)` plus an explicit schema-version check, and an operations page on rollback.
- [ ] **Restart confirm dialog can act on a stale plan** (final review Minor 2, 2026-09-08): `handleRestart` fetches the dry-run plan, `confirmRestart` sends a second request that recomputes it against whatever flow is loaded then. A workspace reload in between changes what runs without changing what the user was shown. The 201 body echoes the authoritative `restart_steps` but `ui/src/components/step-timeline.tsx` discards everything except `job_id`. Documented in the guide for now; compare the two plans and warn, or show the authoritative list on the new job page.
- [ ] **Nested interactive elements in the `for_each` loop header** (final review Minor 6, 2026-09-08, pre-existing pattern): the `Restart from here` `<button>` sits inside the `role="button"` group header in `ui/src/components/step-timeline.tsx`. Click and keydown propagation are stopped so behaviour is correct, but the nesting is invalid ARIA and a screen reader announces a control inside a control.
- [ ] **`parse_uuid_param` runs before the 401 check in `restart_job`** (final review Minor 8, 2026-09-08): an unauthenticated caller can distinguish a malformed job id from a well-formed one. Cosmetic; `require_auth` already fronts the route.
- [ ] **`Seed.status` is a bare `String`** (`crates/stroem-db/src/repos/job_step.rs`, final review Minor 10, 2026-09-08) rather than `StepStatus`. Values only ever come from a source row that already satisfies the DB constraint, so it is safe — the type just does not say so.
- [x] **Task-level retry only runs in `orchestrate_after_step`**; a root job whose last live step is a `type: task` child reaches terminal via `propagate_to_parent` and never gets a retry job (pre-existing, found in Task 4 re-review of the creation-settlement unification plan, 2026-09-07). Fixed: settlement branch, 2026-09-09 — `terminal::plan`/`Settlement::advance` evaluate the retry decision once, uniformly, for every path into terminal handling (propagation included).
- [ ] **`claim_terminal_handling` returns `false` on a transient CAS DB error → terminal handling silently dropped** (found in Task 4 re-review of the creation-settlement unification plan, 2026-09-07). Logging fixed in the Plan A final-review fix wave (`error!` + a `[orchestration] terminal handling claim failed: …` `_server` log line on the job). Still open: nothing retries the claim, so the job's hooks/archive/propagation stay dropped for good.
- [ ] **Cancelling a job with both a live child job and a running worker step can archive a truncated log** (found in the Plan A final review, 2026-09-07; `job_recovery.rs` `propagate_to_parent`). `JobRepo::cancel` stamps the parent terminal while its worker steps are still writing, so the child's `propagate_to_parent` wins `claim_terminal_handling` and runs `close_log` + the archive upload before the worker step finishes. The later `orchestrate_after_step` used to re-upload the complete log and is now correctly skipped by the claim. The local JSONL is still complete and reads fall back to it, so this only surfaces after local retention expires or on a peer replica.
- [ ] **In HA the replica that wins the terminal claim may not hold the complete local log** (Codex review of Plan A, 2026-09-07). Log chunks larger than `NOTIFY_MAX_BYTES` degrade to signal-only and stay on the publishing replica (`web/worker_api/jobs.rs` `append_log`), so a peer that wins `claim_terminal_handling` uploads whatever its own local JSONL happens to contain. Pre-existing HA logging limitation, now compounded: the single claim means there is exactly one archive attempt rather than one per observation. Fix: mirror oversize chunks through the archive or a DB-backed spool before the terminal upload, or have the upload read from whichever replica holds the segments.
- [ ] **A parent cancelled before `finalize_created_job` permanently hides an unhandled terminal child** (Codex review of Plan A, 2026-09-07; S4). `get_settled_descendants_with_running_parent_step` requires the spawning parent step to be `running`, but cancellation flips server-managed parent steps to `cancelled` (`job_step.rs`) and `get_child_jobs` only returns pending/running children. A child that settles during creation while its parent is being cancelled therefore never reaches the terminal claim: its own hooks, completion metric and log archive are lost. Fix: discover unhandled terminal descendants independently of whether propagation is still applicable, finalise their own effects, and propagate only into a live parent execution.
- [ ] **`job_completion` notifications are replica-local** (Codex review of Plan A, 2026-09-07; S5). `job_completion.rs` delivers through an in-process `HashMap` of channels and `events.rs` carries no completion channel, so a sync-webhook waiter on replica A gets nothing when replica B wins the terminal claim; after its initial DB recheck the POST waits only on `rx.recv()` and can return `202 running` for a finished job. Pre-existing under HA, but the exactly-once claim makes it deterministic rather than racy. Fix: publish completion over the `LISTEN/NOTIFY` bus, keep local waiter delivery outside the exclusive claim, and add a periodic/final DB recheck.
- [ ] **Reconciliation traversal is Θ(N²) for wide fan-out** (Codex review of Plan A, 2026-09-07; S6). `reconcile_settled_children` iterates a materialised child list and each successful propagation re-enters reconciliation, so N terminal siblings produce N, N−1, … candidate sets plus N nested frames even at depth one; the recursive CTE also materialises full `job` rows for historical terminal branches before filtering. Fix: one iterative, deduplicated queue per operation, traversing ids rather than `j.*`; benchmark wide and deep trees.
- [ ] **A hook whose action is `type: approval` is created `ready` and nothing ever dispatches it** (Codex review of the settlement branch, 2026-09-09). `fire_single_hook` builds a one-step hook job through `job_creator::build_step` and finalizes it with `Settlement::job_created`; a fresh non-terminal hook job does not run `advance`, so the approval step never reaches `suspended`. Workers skip approval steps and so does the unmatched-step sweep, leaving the hook job `running` until its timeout (if any). Pre-existing before the settlement module. Fix: run approval dispatch for a newly created hook job, or reject `type: approval` hook actions at validation.
- [ ] **Creation-time compensation does not fence late writes or stop dispatched children** (Codex review of Plan A, 2026-09-07; S2 remainder). The compensating `failed` write is now atomic, but `complete_step` / `complete_job` updates are unconditional, so a worker that already claimed a committed `ready` row can overwrite the compensated failure and complete a job whose failure hooks and metric have already consumed the claim. Children dispatched before the initialisation error are likewise not cancelled. Fix: reject writes against an aborted/finalised execution (status-guarded updates), and explicitly stop or reconcile already-dispatched children.
- [x] **Job stuck `running` after a `type: task` step failed at server-side dispatch** (prod job `201012e5`, 2026-09-07). `handle_task_steps` marked the step failed and `continue`d without re-running the orchestrator (unlike `handle_approval_steps`), so dependents stayed `pending` forever; the `render_input_map` branch was worse — it `?`-returned and left the step `ready`, retried on every orchestration. Fixed: all four branches go through `fail_task_step` (mark failed + `orchestrate_after_server_step_failure`), and `handle_task_steps` loops passes until no failure. Test: `test_task_step_dispatch_failure_cascades_and_fails_job`.
- [x] **Task-level retry never fires in production** (found 2026-09-07; broadened by the Codex review of Plan A, 2026-09-07): `TaskDef.retry` is validated and documented, but no writer sets `job.max_retries` from `task.retry.max_attempts` at job creation, so `orchestrate_after_step`'s task-level check sees NULL and `try_retry_job` is never reached — for ANY production-created job, not just the `type: task`-last-step case tracked above. Integration tests only pass because they set the column with raw SQL (`UPDATE job SET max_retries = 1`). Separately, the creation-failure path calls `handle_job_terminal`, whose resolved-task branch runs terminal actions with no retry evaluation at all. Fix: persist `max_attempts - 1` into `job.max_retries` in `create_job_for_task_inner` (and carry it through `set_retry_link` for the chain), centralise retry eligibility in the claimed terminal routine so every path evaluates it once, and test through the real creation path with no SQL fixture repair — including a retry that itself fails during initialisation. Fixed: settlement branch, 2026-09-09 (D3) — `job.max_retries` is now written at creation from `task.retry.max_attempts - 1` for every creation mode; retry is decided once in `terminal::plan`, including for jobs that fail at creation and for a retry job that itself fails at creation.

- [x] **Job stuck `running` when a `for_each` step is cascade-skipped after an upstream failure** (prod job `54b3c7b8`, 2026-09-02). `orchestrator::on_step_completed` runs its promote/skip cascade and then checks `all_steps_terminal`, but `skip_unreachable_steps` and `promote_ready_steps` deliberately ignore `for_each` placeholders — those are only skipped later by `job_creator::expand_for_each_steps`, which `orchestrate_after_step` (and the `propagate_to_parent` path, and `orchestrate_after_approval_failure` which never calls it at all) invokes *after* the terminal check. Result: placeholder becomes `skipped`, every step is terminal, nobody re-runs the job-status check, job stays `running` forever and no `on_error` hook fires; the recovery sweep only catches it if the task has a `timeout`. Fixed: `expand_for_each_steps` now runs inside the orchestrator's cascade loop (as `create_job_for_task_inner` already did at creation time); redundant post-orchestrator calls removed from `job_recovery.rs`. Regression tests: `test_failed_upstream_skips_for_each_placeholder_and_fails_job`, `test_for_each_placeholder_skip_cascades_to_downstream_step` in `orchestrator_test.rs`.
- [x] MCP `get_artifact` refused all non-textual artifacts (`MCP_TEXT_PREFIXES` guard), so agents couldn't fetch images/PDFs/archives. Now classifies by content-type via `artifact_content` in `mcp/tools.rs`: text → inline text, `image/*` → MCP image block, other binary → base64 blob resource; 1 MiB cap unchanged (larger → HTTP artifact API). Also fixed the stale "eight tools" MCP doc that omitted `list_artifacts`/`get_artifact`.
- [x] MCP `execute_task` silently dropped input when a client sent `input` as a JSON-encoded string (not an object): the string flowed into `merge_defaults`, whose `.as_object().unwrap_or(&empty)` treated it as empty and ran the task with defaults only (`raw_input` stored the string verbatim, so the loss was invisible). Fixed with `normalize_task_input` in `mcp/tools.rs` — parses a stringified object back into JSON and rejects non-object input with `invalid_params` instead of failing silently.
- [x] MCP unreachable behind reverse proxy at a public host: rmcp 1.8 Streamable-HTTP transport's DNS-rebinding `Host` allow-list defaulted to loopback-only, rejecting all real traffic *after* OAuth/auth succeeded (surfaced to clients as "credentials rejected on reconnect"). Fixed by deriving `allowed_hosts` from `auth.base_url` + loopback + optional `mcp.allowed_hosts`/`allowed_origins` in `build_mcp_routes`.
- [x] Workspace-level hooks not firing for authenticated API jobs — `source_type = "user"` missing from `is_top_level` check (v0.5.9)
- [x] Template render errors passed raw templates instead of failing steps (v0.5.8)
- [x] Worker `report_step_start` sent no JSON body → steps stuck
- [x] Worker `push_logs` sent wrong format → logs never stored
- [x] Tera hyphen bug: step names with hyphens → sanitize to underscores in template context
- [x] Relative script paths don't resolve via `current_dir`

## Leader election follow-ups (spec 2026-10-20 leader-stale-lock)
- [ ] **Missed cron fires are never replayed** — after any handover (frozen leader: `lease + 2 × acquire_timeout + retry_interval`, ~55 s with the default lease; stalled or stopped scheduler: the stall + `leader.self_release_after_secs`, default 30 s) followers have advanced the due triggers without firing them. Same item as "missed-fire catch-up" in the 2026-09-16 scheduler entry; needs durable per-occurrence state.
- [ ] **Duplicate cron fire on an immediate handover** (spec § 5.2.2) — after a shutdown, self-release or early session end the old leader's in-flight batch can fire an occurrence the new leader also fires, if the new leader acquires within milliseconds of the due time. Durable occurrence deduplication (e.g. a unique `(trigger, scheduled_at)` row) shares its design with replay.
- [ ] **No write-level fencing of leader work** (spec § 5.2.3) — in-flight gated work (one recovery sweep, one event-source reconcile, a scheduler batch) continues after leadership ends. A fence needs gated writes on the lock-holding session, or an epoch row read `FOR SHARE` in every gated transaction and bumped by each new leader. Not a `pg_locks` check (the session can end between check and commit).
- [x] **A leader whose gated loop panicked (`Stopped`) keeps the lock** (spec § 4.4, open question Q3) — unbounded when the kubelet cannot act. Fixed in spec revision 6: the fitness probe also reports a loop that beat and then exited, and `/livez` fails on it on every replica (§ 4.4.1), so a released replica is restarted. Without liveness probes, a single replica now pauses ALL leader work until restarted (documented; `leader.self_release_after_secs: 0` keeps the old behaviour).
- [ ] **Delayed delivery of the frozen leader's last ping** (spec § 5.1) — on a degraded network one in-flight ping can arrive up to the client kernel's TCP retransmission limit (~15.5 min) after the freeze and restart the lease. A per-socket `TCP_USER_TIMEOUT` would bound it; sqlx's `PgConnectOptions` does not expose it.
- [ ] **Recovery sweep re-checks leadership only once per sweep** (spec § 4.5) — per-unit checks were dropped because aborting phase 1 after `mark_stale_inactive` strands the dead worker's running steps (the next sweep only rediscovers `active` workers). Making every phase restartable is a prerequisite.

## Retry Mechanism Review (Phase 5f, 2026-04-08)

### Critical (must fix)
- [x] `agent_state` not cleared on step retry — added `agent_state = NULL, suspended_at = NULL` to `reset_for_retry` SET clause
- [x] Task-level retry fires on child jobs — added `parent_job_id.is_none()` guard before `try_retry_job`
- [x] Claim query index regression — updated NOT IN list to `('task', 'agent', 'approval', 'event_source')` matching GIN index predicate
- [x] FK `retry_of_job_id` without `ON DELETE SET NULL` — changed to `ON DELETE SET NULL` in migration

### Important (should fix)
- [x] Loop instance retry vs placeholder state — moved retry intercept before `check_loop_completion` so failed instances with retries get reset before placeholder aggregation
- [x] Deterministic jitter — replaced with `rand::random::<u64>() % jitter_max`
- [x] `try_retry_job` not transactional — wrapped set_retry_fields + set_retry_job_id + retry_at UPDATE in `pool.begin()` / `tx.commit()` transaction
- [x] Missing index on `retry_of_job_id` — added `CREATE INDEX idx_job_retry_of ON job(retry_of_job_id) WHERE retry_of_job_id IS NOT NULL`
- [x] "waiting for retry" badge frozen in UI — extended polling guard with `hasRetryPending` check

### Minor
- [ ] TOCTOU between `get_step` and `reset_for_retry` — log message/delay based on stale data (DB state is correct, low practical risk). (`crates/stroem-server/src/job_recovery.rs`)
- [x] `ready_at` set to future timestamp on retry — changed to `ready_at = NOW()` (retry_at still controls claimability)
- [x] No unit tests for `compute_retry_delay` — added 5 tests: fixed, exponential, capped, default strategy, jitter bounds
- [x] Retry badge accessibility — extended step row `aria-label` with attempt/retry info
- [x] Retry history React key not scoped to parent step — changed to `retry-${attempt.attempt}`

### Missing Tests
- [x] `compute_retry_delay` unit tests: fixed delay, exponential delay, min(6) cap, jitter output
- [x] Step retry integration test: `test_step_retry_resets_failed_step` — fail → reset → retry_attempt incremented → retry_history populated
- [x] Retries exhausted integration test: `test_step_retry_exhausted_fails_job` — step stays failed, job fails
- [x] Claim respects `retry_at`: `test_step_retry_claim_respects_retry_at` — step not claimable before backoff expires
- [x] Task retry integration test: `test_task_retry_creates_new_job_on_failure` — job fails → new retry job created → linked properly
- [x] Task retry exhausted: `test_task_retry_exhausted_fires_hooks` — `on_error` hooks fire only on final failure
- [x] `continue_on_failure` + step retry: `test_step_retry_with_continue_on_failure` — retry first, `continue_on_failure` after exhaustion
- [x] Step retry success on second attempt: `test_step_retry_success_on_second_attempt`
- [x] Child job retry blocked: `test_task_retry_child_job_no_retry` — `type: task` child jobs do not trigger task-level retry
- [x] Edge case: `test_retry_edge_zero_max_retries_no_retry_job` — max_retries=0 means no retry

### Documentation
- [x] Update `docs/src/content/docs/reference/workflow-yaml.md` with retry fields for step, action, and task
- [x] Add retry guide/section to `docs/src/content/docs/guides/retry.md`
- [x] Regenerate `docs/public/llms.txt` (via generate-llms-txt.ts update + docs build)

## Task State Snapshots Review (Phase 6a, 2026-04-08)

### Critical (must fix)
- [x] `STATE:` lines read from already-drained log buffer — always empty. Fixed: collect STATE: lines before the final drain. (Incomplete: the 1 s log pusher drained them too; fully fixed 2026-12-09, see "Defects found during the review" below.)

### Important (should fix)
- [x] Kubernetes state volumes are emptyDir but never populated — documented as known limitation with comment in kubernetes.rs
- [x] Orphaned archive blobs on DB insert failure — added compensating delete on insert failure
- [x] `extract_state_json` aborts scan on any tarball entry error — changed to `continue` on entry errors
- [x] S3 `retrieve` swallows all errors as "not found" — now returns `Err` for non-NoSuchKey errors
- [x] `insert` + `prune` not atomic — added `insert_and_prune` method with transaction wrapping
- [x] Docker NoWorkspace mode sets `STATE_DIR` env var but doesn't mount state dirs — guarded env var injection with `WithWorkspace` check

### Minor
- [x] Non-deterministic ordering on timestamp ties — added `id DESC` tiebreaker to all ORDER BY clauses
- [x] TempDir creation failure silently disables state — added `warn` log on failure
- [ ] Blocking tar/gzip I/O in async context — acceptable for small snapshots, consider `spawn_blocking` for large ones. (`crates/stroem-worker/src/poller.rs:55-81`)
- [ ] No decompressed size limit — acceptable given 50MB upload limit. Low risk.
- [x] `InMemoryStateArchive` uses `.unwrap()` on poisoned RwLock — changed to `unwrap_or_else(|e| e.into_inner())`
- [x] `storage_key` function does not sanitize workspace/task_name — added `..` → `__` sanitization

### Missing Tests
- [x] `TaskStateRepo` integration tests — 6 tests: insert+get_latest, get_by_id, list, prune, delete_all, FK ON DELETE SET NULL
- [ ] Worker API state endpoint tests — upload happy path, download 204/200, job ownership validation, pruning, storage-not-configured 404, stale DB reference → 204
- [x] Tera state injection test — 2 tests: with state_json Some and None
- [x] `extract_state_json` unit tests — 7 tests: valid, missing, invalid JSON, empty bytes, corrupt gzip, multiple files, nested path
- [x] `build_state_tarball` / `extract_state_tarball` roundtrip test — 5 tests: dir_has_content, tarball roundtrip, malformed, empty dir
- [x] `LocalStateArchive` unit tests — 8 tests: store/retrieve, missing key, delete, path traversal, InMemoryArchive, key format
- [x] Docker runner state mount test — 2 tests: with state dirs, without state dirs
- [x] Kube runner state volume test — 2 tests: with state dirs, without state dirs
- [x] STATE: line merge logic test — extract merge logic into testable function. `StateLines` (`stroem-worker/src/state_lines.rs`, 2026-12-09) with unit tests.
- [ ] Concurrent upload race condition test — two uploads for same task, verify invariant after both prune calls

### Documentation
- [x] Add user-facing docs in `docs/src/content/docs/guides/task-state.md` — usage, STATE: protocol, /state mount, examples
- [x] Regenerate `docs/public/llms.txt` (added task-state.md to generate-llms-txt.ts sections)

## Global Workspace State Review (Phase 6a.2, 2026-04-10)

### Important (should fix)
- [x] `WorkspaceStateRepo` integration tests — 3 tests added: insert+get_latest, insert_and_prune, delete_all
- [x] Docker runner test for global state bind mounts — `test_global_state_dir_bind_mount_with_workspace`
- [x] Kube runner test for global state volumes — `test_global_state_volumes_present_when_global_state_dir_set` + `test_no_global_state_volumes_when_global_state_dir_none`

### Minor
- [x] Duplicate lock acquisition for STATE: + GLOBAL_STATE: collection — combined into single pass
- [x] Shared `max_snapshots` config — added `global_max_snapshots: Option<usize>` to `StateStorageConfig` and `StateStorage`, with `global_max_snapshots()` fallback accessor
- [x] `task_name` column in `workspace_state` — renamed to `written_by_task` with SQL COMMENT
- [x] Redundant `is_some()` + `if let Some` pattern — collapsed to single `if let Some(ref storage)` for both task and global state lookups
- [x] "Deep-merge" comment is misleading — changed to "Shallow merge (top-level key overwrite)"
- [x] `max_snapshots` doc comment on `StateStorage` — updated to say "per task", added doc for `global_max_snapshots()`

### Missing Tests
- [x] `WorkspaceStateRepo` integration tests — insert+get_latest, insert_and_prune, delete_all isolation
- [x] Docker global state bind mount test — verifies `/global-state:ro` and `/global-state-out:rw`
- [x] Kube global state volume test — verifies `global-state-vol`/`global-state-out-vol` present and absent
- [x] State merge logic tests — extracted `merge_state_entries()` function with 6 unit tests: empty, single object, multiple distinct keys, last-writer-wins, non-objects skipped, all non-objects returns None

## Future: Snapshot Management API (follow-up to archive-upload v1)

**v1 status**: shipped on branch `feat/state-upload` (commits `7d12461`..`09d5507`). Design: `docs/internal/2026-04-21-state-upload-design.md`. Plan: `docs/internal/2026-04-21-state-upload-plan.md`. E2E test added but **not yet run** — operator should run `./tests/e2e.sh` before merging.

Shipping v1 as archive-only upload (`POST /api/workspaces/{ws}/tasks/{task}/state` and `POST /api/workspaces/{ws}/state`, whole gzip tarball → one new snapshot, synthetic `source_type="upload"` job for audit). These are the follow-ups for a richer snapshot-management experience:

- [ ] **Multi-file upload in one request** (option β) — `multipart/form-data` with `file=@...` (repeatable), `state_json=...`, `base=latest|empty`, `merge_json=true|false`. Server unpacks latest (if `base=latest`), overlays uploaded files, deep-merges `state_json`, repacks as new snapshot. Subsumes archive-only case (a single `tar` field could carry a pre-built archive).
- [ ] **Individual file download** — `GET /api/workspaces/{ws}/tasks/{task}/state/files/{path}` to retrieve one file from the latest snapshot without pulling the whole tarball. Symmetric `GET /api/workspaces/{ws}/state/files/{path}` for global.
- [ ] **State JSON read/patch** — `GET /api/workspaces/{ws}/tasks/{task}/state/json` returns the current `state.json`; `PATCH` with a JSON merge-patch document creates a new snapshot with merged values. Parallels global.
- [ ] **List snapshot contents** — `GET /api/workspaces/{ws}/tasks/{task}/state/files` returns `[{path, size, sha256}]` for the latest snapshot. Useful for UI and debugging.
- [ ] **Snapshot history + rollback** — `GET /api/workspaces/{ws}/tasks/{task}/state/snapshots` lists prior snapshots with IDs; `POST .../state/snapshots/{id}/restore` creates a new snapshot copied from an older one (for "oops, revert").
- [ ] **Delete-files directive** — form field `delete_paths=a.pem&delete_paths=b.json` in β multipart removes listed files from the `base=latest` overlay before repacking.
- [ ] **If-Match / content-hash guard** — optional header `If-Match: <snapshot_id>` on mutating calls, rejects with 409 if the snapshot has advanced since the client last read. Prevents last-writer-wins surprises when multiple operators/automations touch the same task state.
- [ ] **Session-based editor** (option γ) — only if β+download+patch prove insufficient. `POST /state/edit` opens a session, PUT/DELETE files, PATCH JSON, `POST commit` materializes one snapshot. Server-side scratch dir + TTL + cleanup. Probably overkill; defer until a concrete use case demands it.
- [ ] **UI affordance** — drag-drop file upload on task detail page, JSON editor for `state.json`, diff viewer against previous snapshot.

## State Upload v1 Review (2026-04-22)

Findings from parallel review agents (code-reviewer + security-auditor + database-optimizer + qa-expert) on branch `feat/state-upload`. Verdict: Needs Attention before merge. No critical exploitable vulnerabilities given auth-gated access, but several important correctness/security issues and test coverage gaps.

### Important — fix before merge

- [x] **Decompression bomb in `unpack_tarball`** — `crates/stroem-server/src/web/api/state_upload.rs:161`. `Vec::with_capacity(entry.size() as usize)` + `read_to_end` has no per-entry or aggregate cap. A ~4 MB gzip can balloon to gigabytes on unpack before the 50 MB post-repack check fires. **Fix**: use `entry.take(MAX_SNAPSHOT_BYTES as u64 + 1)` or accumulate a running byte count and error past the cap. Apply to both uploaded and prior-snapshot unpack paths.
- [x] **`source_id` misreports API-key auth as user email** — `state_upload.rs:295` (`resolve_source_id`). Always emits `user:{email}` regardless of auth method, contradicting design spec §"Synthetic seed job" (spec says `api_key:{key_prefix}` for API keys). Audit trail can't distinguish SSO sessions from CI pipelines. **Fix**: branch on `auth_user.is_api_key` and emit `api_key:{first 8 chars}` for API-key callers. — Fixed: `format_source_id` helper branches on `is_api_key`; `api_key_prefix` wired from DB row through `AuthUser`.
- [x] **Dead `insert_synthetic_upload_job` function** — `state_upload.rs:207-241`. `pub async fn` tagged `#[allow(dead_code)]`, disconnected from both handlers (which inline their own INSERT). Signature diverges from what actually runs. **Fix**: either delete entirely or refactor both `commit_*` functions to call it. The `#[allow(dead_code)]` is hiding what would otherwise be a compiler warning. — Fixed: function deleted; paired test `synthetic_upload_job_is_inserted` removed (covered by round-trip tests).
- [x] **`has_root_state_json` double-decompresses the repacked tarball** — `state_upload.rs:266-270, 458`. Called from both commit functions after `build_snapshot` already unpacked+repacked. **Fix**: return `has_json: bool` alongside bytes from `build_snapshot` directly. Performance + correctness risk (two unpack paths could disagree). — Fixed: `build_snapshot` now returns `(Vec<u8>, bool)`; `has_root_state_json` deleted; both commit helpers accept `has_json` as a parameter.
- [x] **ACL silent pass-through when `auth_user` is None + ACL configured** — `state_upload.rs:311` (`check_run_permission`). The outer `if let Some(auth) = auth_user` skips the entire ACL check when `auth_user` is None, even if `state.acl.is_configured()`. Currently shielded by upstream `require_auth`, but any middleware reordering creates an authz bypass. **Fix**: if ACL is configured and `auth_user.is_none()`, return `Unauthorized`.
- [x] **`tracing::instrument` doesn't skip `params`** — `state_upload.rs:334, 548`. Query param values (user-supplied, potentially secrets despite docs warning) land in tracing spans at DEBUG. No redaction backstop. **Fix**: add `params` to `skip(...)` list on both handler attributes.
- [x] **Path traversal in tarball entries accepted** — `state_upload.rs:152-157` (`unpack_tarball`). Strips `./` but does not reject `..` components or absolute paths. A malicious `../../etc/passwd` entry gets stored verbatim in the archive. Workers are shielded by container boundaries today, but a future CLI `download` command could be tricked into writing outside the intended directory. **Fix**: in `unpack_tarball`, reject any entry whose path contains `..` as a component or starts with `/`.

### Missing tests — add alongside fixes

- [x] **51 MB body returns 413** — untested; `DefaultBodyLimit` layer is wired but never exercised by an integration test. Add to `tests/state_upload_test.rs`. Synthesise `vec![0u8; 50 * 1024 * 1024 + 1]` as raw body.
- [x] **Malformed/corrupted gzip body returns 400** — untested. Send non-gzip bytes (`b"not gzip"`) and assert `BAD_REQUEST`. Add to `tests/state_upload_test.rs`.
- [x] **Path-traversal tarball entry** — no test asserts behavior (rejection vs sanitisation). Add unit test to `state_upload.rs` after deciding on Important #7's fix.
- [x] **Symlink/hardlink tarball entries are skipped** — code path at `state_upload.rs:148-150` exists but untested. Use `tar::Header::new_gnu()` with `entry_type` set to `tar::EntryType::Symlink`. Add to unit tests.
- [x] **Merge with prior state.json + no query params preserves prior verbatim** — the "read-modify-rewrite with no changes" case. Add to unit tests in `state_upload.rs`.
- [x] **Merge with empty-prior (no state.json) + new query params creates state.json** — specific combination untested. Add to unit tests.
- [x] **Missing workspace → 404** for both endpoints. Add to integration tests.
- [x] **Missing task → 404** for task endpoint. Add to integration tests.
- [x] **State storage not configured → 404** — `build_test_app` always wires it. Add a `build_test_app_no_storage` variant and one test per endpoint.
- [x] **Max_snapshots pruning removes archive blobs on disk** — current `upload_merge_mode_preserves_prior_files` counts rows but doesn't verify physical blob deletion. Upload 6 snapshots with `max_snapshots=5`, verify 5 rows + 1 blob deleted from the local archive dir. Account for the fire-and-forget `tokio::spawn` prune (short sleep/yield after the 6th upload).
- [x] **API-key `source_id` format** — unit tests for `format_source_id` (api_key path, jwt path, missing-prefix fallback) added to `state_upload.rs`. End-to-end integration test added: `upload_task_state_api_key_source_id_is_api_key_prefix` in `state_upload_test.rs` (Package D).
- [x] **Non-admin user hitting global endpoint returns 403** — covered by `upload_global_state_non_admin_forbidden` integration test in `state_upload_test.rs` (Package D). Also added: `upload_global_state_admin_succeeds` (source_id attribution) and `upload_no_token_returns_401` (missing-token 401 path).
- [x] **`GET /api/jobs?source_type=upload` filter returns upload jobs** — added `source_type` query param to `ListJobsQuery`, validation against `VALID_SOURCE_TYPES`, and wired it through all 6 `JobRepo` methods (`list`, `count`, `list_by_task`, `count_by_task`, `list_with_acl`, `count_with_acl`). Integration tests in `state_upload_test.rs`: `upload_jobs_discoverable_via_source_type_filter`, `list_jobs_rejects_invalid_source_type_filter`, `source_type_filter_excludes_non_matching_jobs`.

### Minor — nice to have

- [x] **CLI swallows response-body read errors** — `crates/stroem-cli/src/remote/state.rs:69`. `response.text().await.unwrap_or_default()` gives user "upload failed: 500 — " with no detail. Use `.context("read response body")?` or log the error.
- [x] **CLI basename collision silently overwrites** — `remote/state.rs:86-91`. `./certs/cert.pem` and `./backup/cert.pem` both map to `cert.pem`; second wins. Add a duplicate-basename check with a clear error, or at minimum a `tracing::warn!`.
- [x] **Prior snapshot fetch in merge mode has no size cap** — `state_upload.rs:373`. Low risk (own storage), but a defensive `bytes.len() <= MAX_SNAPSHOT_BYTES` assertion after retrieval would be robust against a mis-sized snapshot written by a past/future version.
- [x] **Route `DefaultBodyLimit` layer applied per-route instead of router-level** — `crates/stroem-server/src/web/api/mod.rs:264-273`. Pattern is consistent with `worker_api/mod.rs:92-98`; added a one-line comment linking the two for clarity.
- [x] **SQL duplication between handlers and `insert_and_prune` repo methods** — Refactored both `TaskStateRepo::insert_and_prune` and `WorkspaceStateRepo::insert_and_prune` to accept `&mut Transaction<'_, Postgres>` + optional `snapshot_id`. `commit_task_upload` / `commit_global_upload` now delegate to the repo methods; worker upload handlers wrap in their own transaction.
- [x] **`UPDATE job SET output` round-trip could be eliminated** — `state_upload.rs:535, 758`. `snapshot_id` now generated before the tx; initial `INSERT INTO job` carries the final `output` directly. Saves one statement per upload.
- [x] **No index on `job.source_type`** — migration `031_job_source_type_index.sql` adds a partial index (WHERE source_type NOT IN ('api', 'trigger')) for audit queries.
- [x] **CLI: `state.json` passed as a file** — client-side guard added in `build_tarball`; server rejects with clear message. Unit test added.
- [x] **CLI: paths with spaces / unicode in filename** — `build_tarball_handles_unicode_and_spaces_in_basenames` unit test added.
- [x] **Concurrent uploads for same (ws, task) stress test** — `concurrent_uploads_preserve_max_snapshots_invariant` integration test added in `state_upload_test.rs`; uses `tokio::task::JoinSet` for N=10 concurrent uploads, asserts all 201, row count within [1, N] (upper bound, not exact — see concurrency note below), and no dangling blobs.
- [ ] **Prune raciness under concurrent uploads** — surfaced by the stress test above. Root cause: the DELETE... OFFSET prune runs in a separate statement from the INSERT, and concurrent transactions don't see each other's uncommitted rows, so each computes OFFSET against its own snapshot and under-prunes. Result: after N concurrent uploads with max_snapshots=5, the count can sit at 5..N temporarily until the next non-concurrent upload prunes it back. Rarely observed in practice (upload is operator-driven, low-concurrency). Long-term fixes: (a) run the INSERT + prune under SERIALIZABLE with retry loop, (b) use SELECT ... FOR UPDATE SKIP LOCKED on the candidate-for-deletion rows, (c) extract a single-writer background pruner. Not blocking v1; affects worker-written snapshots too (pre-existing since Phase 6a.2).
- [x] **E2E suite not yet run end-to-end** — `tests/e2e.sh` ran green on 2026-04-23. Found and fixed two pre-existing Phase 6a bugs in the process: (a) `main.rs` never constructed `StateStorage` from config (always passed `None` to `AppState::new`); (b) `render_action_spec` didn't include `state`/`global_state` in its template context, so `{{ state.* }}` in script/cmd/env/source/args/manifest bodies always resolved to undefined. Both fixed.

### Cleared by review (non-issues)

- Migration 030 is safe and consistent with previous `source_type` CHECK migrations (005, 019, 025, 026, 027). `IF EXISTS` guard makes it idempotent.
- Pruning correctness: the code uses sequential statements (not CTEs). PostgreSQL sees prior-statement effects across a transaction, so the prune `ORDER BY created_at DESC OFFSET max_snapshots` correctly preserves the newly-inserted row (it's the newest by `created_at`).
- Transaction ordering: archive write → DB tx → compensating storage.delete on tx failure is correct. Compensating path fires for `pool.begin()` failures as well.
- `ON DELETE SET NULL` retention interaction: when the job-retention sweeper prunes a synthetic upload job, state rows become orphaned with `job_id = NULL`. Existing readers in `TaskStateRepo` / `WorkspaceStateRepo` already type `job_id` as `Option<Uuid>`. No regression.

## Review: Job Duration Insights (2026-05-16)

### Important

- [x] Step-stats ordering is broken across day boundaries — `crates/stroem-db/src/repos/job_step.rs`. **Fixed**: CTE now selects `started_at AS job_started_at` and `ORDER BY AVG(EXTRACT(EPOCH FROM (s.started_at - r.job_started_at))) ASC`.
- [x] Missing composite index for the stats hot path. **Fixed**: added migration `crates/stroem-db/migrations/036_job_duration_index.sql` with partial index `idx_job_task_completed_at` covering all three hot-path queries.
- [x] `instancesBySource` rebuilt every render in `ui/src/components/step-timeline.tsx`. **Fixed**: wrapped Map construction + `topLevelSteps` filter in `useMemo(() => …, [steps])` so the 1s ETA ticker no longer triggers the rebuild.
- [x] Three sequential DB round-trips per request — `crates/stroem-server/src/web/api/tasks.rs`. **Fixed**: parallelized with `tokio::try_join!`; combined context string includes `{ws}/{name}`.
- [x] Negative durations from clock skew not defended. **Fixed**: added `AND completed_at >= started_at` to `get_task_duration_stats` inner subquery (`job.rs`), `get_recent_durations` (`job.rs`), and `get_step_duration_stats_for_task` WHERE clause (`job_step.rs`).

### Minor

- [x] No `ORDER BY` tie-breaker. **Fixed**: added `, job_id` as secondary sort to all three queries (`job.rs` get_task_duration_stats, get_recent_durations; `job_step.rs` recent_jobs CTE).
- [x] Sparkline `xStep` recomputed in render loop. **Fixed**: `xStep` is now returned from the `useMemo` and reused inside the circle map.
- [x] `sparkValues` NaN guard. **Fixed**: `duration-insights-card.tsx` adds `.filter((v): v is number => v != null)` after `.map`.
- [x] `new Date(step.retry_at) > new Date()` in render — `step-timeline.tsx`. **Fixed**: derived `isRetryPending` as a pre-render boolean comparing `step.retry_at` against the threaded `now` prop; the badge is hidden when `now` is absent rather than falling back to an impure call.
- [x] Rerun inclusion policy. **Fixed**: rustdoc paragraph added to `DurationStatsRow` (`crates/stroem-db/src/repos/job.rs`) noting `rerun` + `retry` jobs are counted as independent runs and that the `completed_at >= started_at` filter is in effect.
- [x] `.context()` strings include workspace+task. **Fixed**: the combined `tokio::try_join!` error in the handler carries `format!("get_task_stats {ws}/{name}")`. Repo-level context strings intentionally left bare so each caller adds its own.
- [ ] No `#[serde(deny_unknown_fields)]` on `TaskStatsQuery`. **Deferred** — consistent with codebase; not exploitable. Skip unless we standardise across all query types.

### Missing Tests — DB integration (added to `crates/stroem-db/tests/integration_test.rs`)

- [x] `test_task_duration_stats_single_sample` — one completed job, all aggregates equal the single value
- [x] `test_task_duration_stats_zero_ms_duration` — `started_at == completed_at`; verifies `percentile_cont` returns 0.0 and `sample_size == 1`
- [x] `test_step_duration_stats_includes_for_each_placeholder` — placeholder included with loop-spanning duration; instances excluded
- [x] `test_recent_durations_tie_breaker_deterministic` — three jobs with identical `completed_at`; two consecutive calls return identical order
- [x] `test_step_duration_stats_handles_partial_coverage` — step present in only the most recent of three jobs; `sample_size == 1`
- [x] `test_task_duration_stats_excludes_negative_duration` — clock-skew anomaly excluded; `sample_size == 0`

### Missing Tests — Server handler (added to `crates/stroem-server/tests/duration_stats_test.rs`)

- [x] `test_stats_nonexistent_workspace_returns_404`
- [x] `test_stats_missing_task_returns_404`
- [x] `test_stats_zero_completed_runs` — `sample_size: 0`, all aggregates null
- [x] `test_stats_limit_zero_clamped` — `?limit=0` → window=1
- [x] `test_stats_limit_large_clamped` — `?limit=9999` → window=500
- [x] `test_stats_limit_negative_clamped` — `?limit=-5` → window=1
- [x] `test_stats_limit_non_numeric_returns_400` — `?limit=abc` → 400
- [ ] ACL Deny → 404 and ACL View → 200 — **not added**; the existing handler-test infrastructure doesn't yet stand up an ACL-configured server. Tracked under "Integration tests for ACL enforcement (handler-level with DB)" in the ACL section above (line 316).

### Missing Tests — Frontend (added to `ui/src/components/__tests__/`)

- [x] `sparkline.test.tsx` (5 tests) — empty array, single value, all-identical (verifies y is at the top with t=1.0), p95 > all data, aria-label content
- [x] `duration-insights-card.test.tsx` (8 tests) — loading, error, insufficient-data, boundary at `sample_size === minSample`, happy path, race condition on unmount, stale-fetch ignore on props change
- [x] `step-timeline.test.tsx` (6 tests) — p50 badge present/absent/missing-from-map; for_each instance rows get no badge; overrun coloring on/off
- [ ] `JobDetailPage` ETA pill state transitions — **not added**; page too heavy to render in isolation under jsdom (depends on react-router, auth context, WebSocket hook). The interaction is covered indirectly via the StepTimeline and DurationInsightsCard tests.
- [ ] Playwright E2E `duration-insights.spec.ts` — **not added**; E2E harness has no seeded fixtures pre-populating 5+ completed runs, and the `getTaskStats` endpoint is real-DB-backed with no mock path in the Playwright context. Unit + integration coverage via Vitest mocks is the appropriate boundary.

### Cleared by review (non-issues)

- Sparkline "all-identical values" denominator-of-1 concern raised by QA — `min` is hardcoded to `0`, so `(max - 0) || 1` ≥ 1 and points map correctly to `t = 1.0`. Not a bug.
- SQL injection on `ws` / `name` — fully parameterized via `.bind()` in all three queries. No string interpolation of user input into SQL.
- ACL flow on `get_task_stats` matches sibling `get_task` (Deny→404, View→200). Consistent with the rest of the API and read-only semantics.
- Workspace existence leak via differing 404 messages — pre-existing across the codebase (`get_task`, `execute_task`); not introduced here.
- Per-worker rate limiting not specific to this endpoint — global protected-routes rate limiting is a platform-wide concern, not blocking this feature.
- `f64` precision for durations — 2^53 ms ≈ 285k years; no realistic loss.
- Concurrent-read safety under `READ COMMITTED` — analytical read-only `SELECT`s; no isolation upgrade warranted.

## Review: Default Step/Job Timeouts (2026-05-16)

Three review agents (rust code review, rust patterns, qa-expert) checked the feature end-to-end. No critical or important findings. All polish items + missing tests now resolved.

### Minor (all fixed)
- [x] `JobDefaults::from(...)` recomputed inside the `fire_hooks` loop — hoisted once before the loop in both `fire_hooks` and `fire_suspended_hooks` (`crates/stroem-server/src/hooks.rs`).
- [x] Duplicate `JobDefaults::from_config` inherent method + `From<&ServerConfig>` impl — dropped `from_config`, inlined body into the trait impl (`crates/stroem-server/src/config.rs`).
- [x] Magic numbers `86400` / `604800` duplicated between `config.rs` validation and `stroem-common/src/validation.rs` — extracted `MAX_STEP_TIMEOUT_SECS` / `MAX_JOB_TIMEOUT_SECS` constants in `stroem-common::validation`; both call sites reference them.

### Missing tests (all added)
- [x] `test_only_step_default_set_job_timeout_is_null` — asymmetric defaults assert both columns
- [x] `test_explicit_larger_task_timeout_beats_smaller_default` — opt-out via explicit > default; catches `min()` regressions
- [x] `test_explicit_smaller_step_timeout_beats_larger_default` — explicit < default; catches `max()` regressions
- [x] `test_for_each_instances_inherit_step_default` — verify for_each instance rows inherit the default transitively from the placeholder
- [x] `test_retry_job_inherits_defaults` — exercise the retry call site at `job_recovery.rs:847`
- [x] `test_only_step_default_converts_correctly` — config unit test for partial JobDefaults conversion
- [x] `test_only_job_default_converts_correctly` — mirror for the job side
- [x] `test_default_job_timeout_zero_rejected_at_parse` — mirror the existing step-side zero-rejection test

### Cleared by review (non-issues)
- All 9 production call sites correctly thread `JobDefaults::from(state.config.as_ref())`. No `JobDefaults::default()` leakage in prod.
- `.expect("validated to fit i32")` paths are unreachable in production (caps are well below `i32::MAX`; `load_config` runs `validate()` before any production caller).
- HumanDuration rejects zero at parse-time, so `.or()` semantics are correct (`Some(0)` is impossible).
- No DB migration needed — `timeout_secs` columns predate the feature.
- No borrow-across-await: `state.config.as_ref()` produces a `Copy` value synchronously before any `.await`.
- Single-step (non-task) hook jobs intentionally do NOT inherit `default_step_timeout`; consistent with existing design where hook steps never had per-step timeouts. Task-type hooks go through `create_job_for_task` and do inherit.
- Operator UX risk of tiny defaults (`1s`) — addressed by the existing docs noting the opt-out via the per-task max value.

## Review: HA / Multi-Replica Server (2026-05-17)

5-agent review (rust-engineer, code-reviewer, security-auditor, database-optimizer, qa-expert) of `leader.rs`, `events.rs`, scheduler/recovery/event_source gates, `cancellation.rs` + `worker_api/jobs.rs` + `workspace/mod.rs` publishers, `web/health.rs`, `config::log_ha_diagnostics`, `helm/stroem/values.yaml`, and `tests/ha_test.rs`.

### Critical (must fix)
- [x] `crates/stroem-server/src/leader.rs:137` — `PgConnection::connect(db_url)` has no timeout. During an RDS Multi-AZ failover the leader's reconnect attempts can block for the OS TCP timeout (~2 min), `try_acquire` doesn't return, the outer `tokio::select!` doesn't fire, cancellation is also blocked. Fix: append `?connect_timeout=5` to the URL or build via `PgConnectOptions::connect_timeout(Duration::from_secs(5))`.
- [x] `crates/stroem-server/src/web/hooks.rs:70` — webhook `force_refresh: true` calls `workspaces.reload()` but does NOT publish `stroem_workspace_reloaded`. Replica B keeps serving stale revision until its own 30s poll. Fix: emit `state.event_bus.publish_workspace_reloaded(&wh.ws_name).await` after `reload()` succeeds.
- [x] `crates/stroem-server/src/scheduler.rs:284` — same bug for cron `force_refresh`. New-leader-after-failover could fire triggers with a stale revision. Same fix.
- [x] `crates/stroem-server/src/state.rs:128-141` — `append_server_log` broadcasts locally but never `publish_log_chunk()`. WS viewers on followers miss `[recovery]`, `[hooks]`, orchestration error lines (all written by leader-only code). Fix: append `self.event_bus.publish_log_chunk(job_id, &chunk).await;` after the local broadcast.
- [x] `crates/stroem-server/src/config.rs:479-497` (`log_ha_diagnostics`) — 4-byte SHA-256 prefix of `jwt_secret`/`refresh_secret` at INFO turns "guess a weak secret" into an offline confirmable oracle when logs ship to multi-tenant SIEMs / Loki / support bundles. Especially risky given the README suggests `"placeholder"` as a default. Fix: drop the fingerprint; replace with a boolean `"HA: jwt_secret loaded, len=N"` or expose parity via an authed `/internal/secret-parity` endpoint.

### Important (should fix)
- [x] `crates/stroem-server/src/web/health.rs:34-85` — unauthenticated `/healthz` discloses `is_leader: bool` and `"follower"` vs `"ok"` per-task strings, enabling external scanners to deterministically target the leader pod for DoS. Fix: keep `/healthz` minimal (200 if DB+process alive); move leader/role detail to authed `/healthz/detail` or strip `/healthz` from public ingress.
- [x] Helm has no auto-generated `auth.jwt_secret` — `helm/stroem/values.yaml:27-30` defaults `replicas: 2`. Users who don't manually pin `STROEM__AUTH__JWT_SECRET` (or who templated it with `randAlphaNum`) silently split-brain on every `helm install`. Fix: add `templates/secret.yaml` using `lookup` for idempotent secret create, or fail `helm template` when `replicas > 1 && auth enabled && jwt_secret unset`.
- [x] `crates/stroem-server/src/leader.rs:107` — `is_leader()` lags up to 5s after primary loss because `SELECT 1` ping uses the same `RETRY_INTERVAL`. Old leader keeps gating background tasks during the window. Fix: document the bound explicitly, or run the ping on a separate faster cadence (e.g. 1s).
- [x] `crates/stroem-server/src/events.rs:182-185` — doc-comment is misleading. `PgListener::recv()` actually has internal auto-reconnect (sqlx 0.8 `eager_reconnect=true` default); our outer `ListenerExit::Disconnected` loop only fires on fatal errors. Either reword the comment, or drop the outer wrapper and rely entirely on the inner reconnect.

### Minor
- [x] `crates/stroem-server/src/recovery.rs:282-291` — `last_retention_run: AtomicI64` is no longer cross-replica coordinating (each replica has its own counter). A leader flip resets the rate-limit, causing one extra (idempotent) retention run after failover. Document or remove the atomic.
- [x] `crates/stroem-server/src/leader.rs:29` — `LEADER_LOCK_KEY` shares the global `pg_advisory_lock` namespace with any co-tenant app on the same Postgres user. Co-tenant could maliciously hold the key (liveness-only impact). Document in HA guide: "use a dedicated Postgres role for Strøm".
- [x] HA adds 4 always-on connections outside the pool (1 leader + 1 listener × 2 replicas). Document the per-replica connection-count formula (`replicas × ~22` worst case) in `docs/src/content/docs/operations/high-availability.md`.
- [x] Missing `#[tracing::instrument]` on `events.rs` public async fns and `leader.rs::start`/`try_acquire` (CLAUDE.md convention).
- [x] `crates/stroem-server/tests/ha_test.rs:70` — `RecoveryConfig` constructed without `..Default::default()`; fragile if fields are added. Confirmed: line did not have the splat; added `..Default::default()`.
- [x] `crates/stroem-server/src/workspace/mod.rs:568-577` — watcher's Err branch (load failed) doesn't publish a "workspace_errored" event. Peers may show healthy state for a workspace that's broken on the watcher's replica. Low priority; document as known behaviour or add a new channel.

### Missing tests — Must
- [x] `cancel_job_with_no_running_steps_does_not_publish_notify` (tests/ha_test.rs) — verify the conditional `if has_running_steps` publish branch in `cancellation.rs:82-100`.
- [x] `notify_workspace_reloaded_propagates_and_triggers_reload` (tests/ha_test.rs) — channel is wired in `events.rs::dispatch` but has zero integration test.
- [x] `healthz_leader_reports_stopped_when_scheduler_guard_dropped` (tests/ha_test.rs) — leader path must return 503 + `checks.scheduler == "stopped"` when scheduler guard drops.
- [x] `healthz_follower_reports_follower_not_503` (tests/ha_test.rs) — follower must return 200 + `checks.scheduler == "follower"` when scheduler guard drops.
- [x] `follower_skips_sweep_each_tick` (in-module `recovery.rs`) — drive `run_loop` with `is_leader() == false`; assert no DB sweep calls.

### Missing tests — Should
- [x] `listener_reconnects_after_disconnect` (tests/ha_test.rs) — `pg_terminate_backend` the listener PID, assert recovery and post-reconnect delivery.
- [x] `follower_skips_reconcile` (in-module `event_source.rs`) — same pattern as recovery.
- [x] `follower_advances_last_run_and_next_run_without_firing` (in-module `scheduler.rs`) — implemented. Extracted the per-tick state advance into `pub(crate) fn advance_state_after_tick` shared by both the leader and follower branches in `run_loop`; made `TriggerState` `pub(crate)` so the test can build a due fixture directly. Test asserts `last_run` moves to `now` and `next_run` recomputes into the future within the cron's interval.
- [x] `log_ha_diagnostics_fingerprint_changes_with_different_secrets` — replaced per instructions by `log_ha_diagnostics_logs_presence_no_secret_bytes` (config.rs in-module): asserts `len=` appears and raw secret bytes do not.

### Missing tests — Nice-to-have
- [x] `worker_log_post_reaches_ws_viewer_on_peer_replica` (tests/ha_test.rs) — implemented. Builds replica A's full router via `build_router`, POSTs a worker log payload through the real auth middleware + handler stack, asserts a `log_broadcast` subscriber on replica B (the same channel the WS handler reads after backfill) receives the chunk via the NOTIFY → dispatch → broadcast path. Validates JSONL shape (step + stream fields) to catch chunk-format regressions.
- [x] `leader_connection_lost_triggers_reflag_to_follower` (tests/ha_test.rs) — forcibly terminate the leader's advisory-lock connection via `pg_terminate_backend`, assert `is_leader()` returns `false` within one retry interval.
- [x] `double_leader_race_both_attempt_simultaneously` (tests/ha_test.rs) — start 3 replicas at the same tick, assert exactly one leader after 3s.
- [x] `log_ha_diagnostics_no_op_when_auth_absent` (in-module `config.rs`) — `auth: None` produces no panic and no fingerprint emission.

### Cleared by review (non-issues — recording so future reviews don't re-flag)
- `leader.rs` `PgConnection` does NOT silently auto-reconnect (verified against sqlx source). The `SELECT 1` ping correctly detects connection death and flips `is_leader` to false.
- `leader.rs` Drop ordering on cancellation is correct — `is_leader.store(false)` happens before `conn` is dropped, no await between, lock released by Postgres on TCP close.
- `pg_try_advisory_lock` is non-blocking per Postgres docs; no live-lock risk when both replicas race on startup.
- `cancellation.rs:82-100` does NOT hold a std::sync RwLock across `.await` — guard scope ends at the `if` block.
- `workspace/mod.rs` block-scoped guards correctly satisfy Send; `last_revision = new_revision` after publish preserves sequencing for peer reloads.
- `pg_notify($1, $2)` via bind parameters is SQL-injection safe; payload JSON is typed-deserialized on the receiver and broadcast keyed by `job_id` which is already ACL-gated in the WS subscribe path (`web/api/ws.rs:76-125`).
- Replica-ID spoofing requires DB write access (already full compromise); no new privilege escalation.
- `start_watchers` signature change has only 5 call sites, all updated (`main.rs` + 4 tests in `workspace/mod.rs`).
- AliveGuard semantics preserved on followers: loops still spawn the guard, so `health.rs` reports `"ok"` for the loop running (just not doing work).
- No new DB migrations needed — advisory locks and LISTEN/NOTIFY are session-level, not schema.

## Review: Prometheus Metrics (2026-05-19)

Initial implementation:
- Spec: `docs/superpowers/specs/2026-05-19-prometheus-metrics-design.md`
- Plan: `docs/superpowers/plans/2026-05-19-prometheus-metrics.md`
- Commits: T1–T12 (server + tests), T13–T16 (helm + docs + CI + tracking)

### Important findings raised during review (all resolved)
- [x] Task 4 missed propagating `metrics: None` to 41 `ServerConfig` literals in `crates/stroem-server/tests/` — fixed in follow-up commit
- [x] Task 8 sequential DB queries diverged from spec — refactored to `tokio::join!` so worst-case scrape latency stays at 2s (not 6s)
- [x] Task 9 reviewer mis-identified `MatchedPath` behaviour under `nest`; the fix-up commit instead documented the Axum 0.8 behaviour and added an assertion locking in the `/api/*` prefix
- [x] Task 11 counter placement was in the wrong function (`handle_job_terminal` only covers ~20% of terminal transitions). Relocated to `run_terminal_job_actions` which is the actual shared funnel called by `orchestrate_after_step`, `propagate_to_parent`, and `handle_job_terminal`.
- [x] Task 12 jobs_in_flight assertions weren't scoped to the right metric — tightened to `lines().find(|l| starts_with(METRIC) && contains(label))`

### Deferred / out of scope for v1
- [ ] Per-workspace and per-task labels (cardinality risk; opt-in mechanism TBD)
- [ ] Worker-side `/metrics` endpoint (separate scope decision)
- [ ] NOTIFY publish/receive counters (medium-tier metric inventory)
- [ ] Step counters by `action_type` (medium-tier)
- [ ] OpenTelemetry exporter (use `metrics` facade swap if/when needed)
- [ ] Grafana dashboard JSON shipped in-tree

### Post-merge review findings (2026-05-19, 5-agent /review)

#### Critical (resolved)
- [x] **Double-count of `stroem_jobs_completed_total` on cascading cancel** (commits `72dee2d` + `004959a`) — confirmed via code trace. Added migration `037_job_metrics_recorded.sql` with `metrics_recorded_at TIMESTAMPTZ` column; `record_job_completed` now does an atomic `UPDATE … WHERE metrics_recorded_at IS NULL RETURNING job_id` so only the first path to detect terminal state increments the counter. Regression test `cascading_cancel_counts_parent_exactly_once` exercises the parent→child cancel scenario.

#### Important (resolved)
- [x] **`stroem_leader_status` re-exposes leader identity in public mode** (commit `5b7b550`) — `gather_gauges` now guards `gauge!(STROEM_LEADER_STATUS)` behind `if !metrics_public`. Regression test was attempted but removed because the shared global recorder retains gauge values across tests in the same process — coverage instead via (a) the positive `leader_gauge_is_one_for_always_leader` test in private mode, and (b) code review of the guard. **Follow-up coverage gap**: a robust regression test would need `metrics::with_local_recorder` scoping per test.
- [x] **`worker_token` credential reuse for Prometheus scrapes** (commit `e3663ae`) — added `MetricsConfig.token: Option<String>`; middleware prefers it when set, falls back to `worker_token`. Tests: `metrics_token_overrides_worker_token` + auth edge-case tests.
- [x] **Counter call sites tested only via in-test macro injection** (commits `72dee2d` + `80f432d`) — `cascading_cancel_counts_parent_exactly_once` exercises both `jobs_created_total` and `jobs_completed_total` via the production code path.
- [x] **`record_job_completed` `propagate_to_parent` call site uncovered** — covered by the same cascading-cancel test above.
- [ ] **`track_http_metrics` 5xx status label untested** (qa, conf 85) — deferred: no clean route to trigger 5xx in test environment without adding a synthetic always-500 handler. The middleware records `response.status().as_u16().to_string()` unconditionally so the label format is type-system-guaranteed; absence of a test is the actual gap. Low risk for v1.
- [x] **Auth/error responses on `/metrics` return `application/json`** (commit `5fb8239`) — dedicated `metrics_auth_middleware` returns `text/plain` 401s. Tests: `metrics_unauthorized_response_is_text_plain`.
- [x] **No `Cache-Control: no-store` header on `/metrics`** (commit `5fb8239`) — added. Tests: `metrics_success_response_has_cache_control_no_store`.

#### Minor (mostly resolved)
- [x] **`match status.as_str()` uses string literals** (commit `5b7b550`) — replaced with `JobStatus::Pending.as_ref()` / `JobStatus::Running.as_ref()` (enum lives in `stroem-common`).
- [x] **`bool_to_f64` helper** (commit `5b7b550`) — replaced with `f64::from(b)`, helper deleted.
- [x] **Helm `worker_token: "change-me-in-production"` plaintext default** (commit `d2642e4`) — `config.rs::validate()` emits `tracing::warn!` when the runtime value matches the literal default.
- [x] **`replica_id` UUID visible in public-mode scrape** (commit `d2642e4`) — documented as an accepted trade-off in `operations/metrics.md`.
- [x] **Doc note on multi-replica `delta(stroem_steps_ready)`** (commit `d2642e4`) — added "Multi-replica note" recommending `delta(max(stroem_steps_ready) without (replica_id) [10m])`.
- [x] **Auth edge cases on `/metrics`** (commit `e3663ae`) — covered by `metrics_auth_rejects_bearer_with_empty_token` + `metrics_auth_rejects_lowercase_bearer`.
- [ ] **`route="unknown"` fallback untested** — deferred. Low risk: requires a request that bypasses Axum's matcher entirely, which the integration test harness doesn't trivially exercise.
- [x] **`_ => {}` catch-all in `sample_jobs_in_flight`** (commit `5b7b550`) — now emits `tracing::warn!` with the unexpected status value.
- [x] **Duplicate `Router::new()` in `web/mod.rs`** (commit `5b7b550`) — refactored to construct base router once with conditional `.layer()`.
- [x] **`#[tracing::instrument]` on `install_recorder`** (commit `5b7b550`) — removed.
- [ ] **`source_type.to_owned()` in `job_creator.rs` counter** — kept as-is; allocation per job creation is acceptable. Revisit if `metrics-rs` ever accepts `Arc<str>` labels.

#### Follow-up coverage gaps (out of scope for v1)
- [ ] Robust regression test for `stroem_leader_status` public-mode stripping — needs `metrics::with_local_recorder` per-test scoping to escape the shared global recorder's gauge persistence.
- [ ] `track_http_metrics` 5xx status label test — needs a synthetic always-500 route gated to `#[cfg(test)]`.
- [ ] `route="unknown"` fallback path test.

## Review: HA Log Mirroring (2026-05-21)

Multi-replica fix for the "Waiting for logs…" flicker and missing finished-job logs. Changes:
- `events.rs`: split oversize `stroem_job_log_chunk` NOTIFY payloads on jsonl line boundaries; receiver dispatch now mirrors chunks into its own `log_storage.append_log` so REST reads on any replica return the same bytes.
- `NOTIFY_MAX_BYTES` lowered 7000 → 3500 to keep JSON-encoded payload under Postgres' 8 KB hard limit with worst-case escape inflation.
- UI: `step-detail.tsx` + `server-events.tsx` no longer overwrite already-loaded logs with `""` on a subsequent poll routed to a replica that doesn't yet have the file.
- Docs updated; 4 new splitter unit tests + 2 new HA integration tests.

### Important findings (post-merge /review, 3-agent)

- [x] **Stale `hasLogsRef` across step changes** — `ui/src/components/step-detail.tsx`. Fixed: ref reset at the top of the `useEffect` body and `fetchLogs` moved inside the effect so a `let cancelled` flag can guard the in-flight `setLogs`/ref mutation against step changes and unmount.
- [x] **`NOTIFY_MAX_BYTES` doc-comment overstates the safety guarantee** — `events.rs:43-57`. Reworded: comment now states the 2× expansion holds for typical worker stdout/stderr (where `\"` and `\n` dominate), explicitly notes that control bytes < 0x20 (other than `\n`/`\r`/`\t`) expand 6× as `\u00XX` and that pathological all-control-byte content can exceed 8 KB. Constant value left at 3500.
- [x] **`std::fs::read_to_string` inside async `wait_for`** — `ha_test.rs`. Added a sibling `wait_for_async` helper that takes an async predicate; the two mirror tests now use `tokio::fs::read_to_string(...).await` inside it.
- [x] **Stale `7000` references in tests** — `ha_test.rs`. `NOTIFY_MAX_BYTES` added to the `use stroem_server::events::` import; the multi-line guard now reads `> NOTIFY_MAX_BYTES`; stale `(7000)` parentheticals dropped from comments.

### Minor findings

- [x] **`publish_log_chunk` is not cancel-safe across segments** — `events.rs`. Added a paragraph in the doc-comment warning that the sequential loop is load-bearing for per-segment ordering on receivers and must not be parallelized or placed in a `select!` arm where the future may be dropped mid-iteration.
- [ ] **Persistent `append_log` errors produce unrate-limited `warn!` per chunk** — `events.rs:379-385`. Acceptable; flag for cleanup only if disk-full incidents prove noisy in production logs. **Deferred — no production observation yet.**
- [x] **`ui/src/hooks/use-job-logs.ts` has zero callers**. Deleted.

### Missing tests

#### High priority
- [x] **Mixed inline + signal-only chunk on the mirror path** — added `notify_log_chunk_mixed_inline_and_signal_partial_mirrors` (ha_test.rs). Publishes `small + huge + small`; asserts B's file contains the two small lines but not the huge one.
- [x] **Splitter edge cases** — added 4 events.rs unit tests: empty input, bare `\n`, oversize no-newline tail, two consecutive oversize lines.
- [x] **Self-NOTIFY does not double-write publisher's own disk** — extended `notify_self_emitted_does_not_double_broadcast` to also call `append_log` before publishing and assert the file contains the line exactly once after the NOTIFY round-trip window.
- [x] **Receiver disk-write failure path** — added `notify_log_chunk_mirror_disk_failure_does_not_break_listener`. Replica B's `log_storage.local_dir` is unwritable; the test asserts no panic, the broadcast still fires, and subsequent NOTIFYs continue to be delivered.

#### Nice to have
- [x] **`split_jsonl_chunk(_, 0)` boundary** — added `split_jsonl_chunk_zero_max_bytes_every_line_signals_only`.
- [x] **Three-replica concurrent publishers** — added `notify_log_chunk_three_replica_fanout_no_corruption`. A and C publish 50 chunks each via `tokio::join!`; B's mirror contains all 100 unique identifiers exactly once.
- [x] **Reconnect-window gap on `stroem_job_log_chunk`** — added `notify_log_chunk_lost_during_listener_gap_documented`. Publishes chunk-1 with listener up, kills listener, publishes chunk-2 into the gap, restarts listener, publishes chunk-3; asserts B has chunk-1 and chunk-3 but not chunk-2.
- [x] **UI E2E flicker regression** — added `empty poll from replica does not clear displayed logs (no flicker)` in `ui/e2e/log-streaming.spec.ts`. Waits for real logs, intercepts exactly one subsequent `getStepLogs` as `{ logs: "" }`, asserts displayed content unchanged after 3 s, then unroutes and confirms normal polling resumes.

## Review: Artifacts Feature (2026-06-03)

Five-agent review (security-auditor, rust-engineer, database-optimizer, react-specialist, qa-expert) of the `feat/artifacts` branch (28 commits introducing BlobArchive trait, job_artifact schema/repo, worker scan+upload+retry+cleanup, runner mounts, user API list/download with inline-when-safe, MCP tools, CLI, UI section, hook context, retention sweep).

### Critical findings

- [ ] **TOCTOU race on per-job size cap** — `web/worker_api/artifacts.rs:120-140`. Read existing total → read replacing-row size → put blob → upsert row, with no transaction or lock. Two `for_each` instances uploading concurrent distinct names both pass the cap check and collectively exceed `max_job_bytes` by up to `N × max_file_bytes`. Fix: wrap in a transaction with `SELECT 1 FROM job WHERE id = $1 FOR UPDATE`, or use a single CTE INSERT that enforces the cap as a WHERE clause.
- [ ] **`LocalBlobArchive::put` non-atomic write — silent corruption window** — `blob_storage.rs:103-110`. Sequence is `File::create` (truncates existing) → `write_all` → `flush` → write `.ct` sidecar. If `flush` fails after `create`, the data file is truncated and the stale `.ct` from the previous upload remains. A subsequent `get` returns truncated bytes with the previous content-type. Fix: write to `{path}.tmp.{rand}`, fsync, write sidecar to `{path}.ct.tmp`, fsync, atomic rename both into place. Unlink temp files on error.
- [ ] **Worker fully controls served Content-Type → inline-when-safe bypass** — `web/worker_api/artifacts.rs:144-148` → `web/api/artifacts.rs:156-158`. A malicious task uploads HTML/JS bytes claiming `Content-Type: application/pdf` (which is on `SAFE_INLINE`); the download handler serves it inline. `nosniff` blocks naïve sniffing, but PDFs rendered by PDF.js have historical CVEs (script execution via embedded JS). Fix: either drop `application/pdf` and `text/markdown` from `SAFE_INLINE` (force download for everything except images / plain text), or sniff body magic bytes at upload time and reject mismatched `Content-Type`.
- [ ] **`DefaultBodyLimit::max(100 * 1024 * 1024)` hardcoded, independent of config** — `web/worker_api/mod.rs:104`. Operators raising `max_file_bytes` above 100 MiB get axum-level 413s before the handler runs; operators lowering it below 100 MiB still let axum buffer 100 MiB per concurrent request before the handler rejects. Fix: wire `DefaultBodyLimit` from `state.config.artifact_storage.max_file_bytes` at router construction time, or use streaming body extraction with an inline cap.

### Important findings

- [ ] **Retention sweep silently orphans blobs when backend removed mid-deployment** — `recovery.rs:351-389`. The `if let Some(ref blob)` guard skips cleanup but `delete_for_job` still runs. Fix: refuse to delete artifact rows when the table is non-empty for the job but no backend is configured; log loudly.
- [ ] **`build_hook_context` swallows DB errors with `unwrap_or_default()`** — `hooks.rs:289-306`. Transient DB failures render hook templates with an empty `artifacts` list instead of failing. Fix: propagate via `?` like the sibling `get_steps_for_job`.
- [ ] **`download_artifact` loads full blob into memory before serving** — `web/api/artifacts.rs:115-171`. Up to 100 MiB allocation per concurrent download. `BlobArchive::get_stream` exists. Fix: use `get_stream` + `Body::from_stream`.
- [x] **Filename spoofing via RFC 6266 `filename*=` parameter** — `web/api/artifacts.rs:69-71`. `sanitize_filename` strips `"`, `\r`, `\n` but leaves `;`, allowing a stored artifact named `report;filename*=UTF-8''evil.html` to override the download filename via the extension parameter (browsers prefer `filename*=` over `filename=`). Fix: also strip `;`, `\`, control chars; or use only `filename*=UTF-8''<percent-encoded>` and drop the legacy `filename="..."` form. **Fixed** (15e316c0): `sanitize_filename` (`web/api/artifacts.rs:85`) replaces `"`, `;`, `\` and every control char with `_`; tests `sanitize_filename_strips_semicolon` / `_backslash` / `_all_ascii_control_chars`. Verified 2026-12-09.
- [ ] **Worker upload/delete handlers don't check job status** — `web/worker_api/artifacts.rs:151-155, 199-203`. Anyone with the worker token can attach blobs to completed/cancelled jobs indefinitely. Fix: gate on `job.status NOT IN ('completed', 'failed', 'cancelled')`.
- [ ] **`upload_with_retry` clones `Vec<u8>` body on every attempt** — `crates/stroem-worker/src/poller.rs:142-170`. 100 MiB × N memory cost on failure paths. Fix: pass `Bytes` (refcounted clone) instead of `Vec<u8>`.
- [ ] **`S3BlobArchive::delete_prefix` ignores per-object errors** — `blob_storage.rs:265-309`. `delete_objects` response can return partial success with an `errors` array; current code only checks the API call itself. Fix: inspect `errors`, return `Err` if any.
- [ ] **`dir_has_content` uses sync `std::fs::read_dir` in async fn** — `crates/stroem-worker/src/poller.rs:84-88`. Blocks the tokio thread on slow filesystems. Fix: use `tokio::fs::read_dir` or `spawn_blocking`.
- [ ] **`WalkDir::into_iter().filter_map(|e| e.ok())` swallows scan errors** — `crates/stroem-worker/src/artifacts.rs:38-42`. Permission-denied subdirectories disappear from the result with no warning. Fix: split error iter, log a warning per failed entry.
- [ ] **Missing index `(job_id, step_name)`** — `migrations/038_job_artifact.sql:11`. `delete_for_step` index-scans on `job_id` then filters in-heap. Fix: `CREATE INDEX ix_job_artifact_job_step ON job_artifact(job_id, step_name)`.
- [ ] **Redundant index `ix_job_artifact_job_id`** — `migrations/038_job_artifact.sql:11`. `UNIQUE(job_id, name)` already covers `WHERE job_id = $1` prefix queries. Drop the redundant index to halve write amplification.
- [ ] **No upper-bound `CHECK` on `job_artifact.size_bytes`** — `migrations/038_job_artifact.sql:8`. App enforces 100 MiB but DB ceiling is `BIGINT`. Risk: `SUM(size_bytes)` near `i64::MAX` could overflow the `as i64` cast. Fix: `CHECK (size_bytes <= 1099511627776)` (1 TiB ceiling).
- [ ] **`hook.artifacts` URL uses relative path; no public base URL** — `hooks.rs::build_hook_context`. Slack/email hooks need an absolute URL. Fix: read a `public_base_url` from config and prefix.
- [ ] **UI artifact links missing `download` attribute for attachment path** — `ui/src/components/artifact-list.tsx:64`. If server miscategorises a MIME or browser overrides `Content-Disposition`, the file opens in the current SPA tab and loses state. Fix: `download={a.name}` on non-safe path.
- [ ] **UI uses `rel="noreferrer"` only; spec-cleaner form is `rel="noopener noreferrer"`** — `ui/src/components/artifact-list.tsx:64`. Modern browsers treat as equivalent but the explicit form survives stricter linters/auditors.
- [ ] **UI links lack `aria-label` with artifact name** — `ui/src/components/artifact-list.tsx:58`. Screen reader hears "Open ↗" / "Download" repeatedly with no context. Fix: `aria-label={safe ? \`Open ${a.name} in new tab\` : \`Download ${a.name}\`}`.
- [ ] **UI silently swallows artifact fetch errors** — `ui/src/pages/job-detail.tsx:74-78`. Empty section indistinguishable from a 403/500. Fix: track a `fetchError` boolean, render a muted error row inside the section.

### Minor findings

- [ ] **`.ct` sidecar naming replaces extension instead of appending** — `blob_storage.rs:106-110`. `foo.tar.gz` → `foo.tar.ct` (round-trip self-consistent but external scanners can't tell blobs from sidecars). Fix: use `file_name() + ".ct"`.
- [ ] **`validate_path_segment` allows leading/trailing ASCII spaces** — `web/worker_api/artifacts.rs:39-58`. `" evil"` accepted as step_name. Low impact; consider trimming or rejecting.
- [ ] **Windows reserved names (`CON`, `NUL`, `COM1`...) not rejected** — `web/worker_api/artifacts.rs::validate_artifact_name`. Low-impact since workers target Linux but would alias on Windows hosts.
- [x] **No `Cache-Control` header on artifact downloads** — `web/api/artifacts.rs:115-171`. Browser disk cache could replay to a subsequent unauthenticated session on the same machine. Suggest `Cache-Control: private, max-age=0, must-revalidate`. **Fixed** (fc85f318): the download sets `Cache-Control: private, max-age=0, must-revalidate` (`web/api/artifacts.rs:200`); test `artifact_api_test::download_attachment_path_sets_cache_control`. Verified 2026-12-09.
- [ ] **`total_size_for_job` returns `(Option<i64>,)` but `COALESCE` makes it non-null** — `repos/job_artifact.rs:141-144`. Dead `unwrap_or(0)` path. Cosmetic but misleading.
- [ ] **`upsert` always generates `Uuid::new_v4()`, discarded on conflict** — `repos/job_artifact.rs:38-82`. Harmless but wasteful and confusing — caller receives the existing row's id, not the generated one.
- [ ] **MIME icon matching uses `.endsWith("gzip")` / `.endsWith("tar")`** — `ui/src/components/artifact-list.tsx:28-30`. Loose: `application/notatar` would match. Use exact equality / Set.
- [ ] **Long artifact names truncate in UI with no tooltip** — `ui/src/components/artifact-list.tsx:55`. Add `title={a.name}`.
- [ ] **`humanSize` returns NaN/empty for negative values** — `ui/src/components/artifact-list.tsx`. Defensive only; `size_bytes` has `CHECK >= 0` server-side.

### Missing tests — critical

- [ ] **`upload_with_retry` retry-then-cleanup path** — `crates/stroem-worker/src/poller.rs:142`. Wire wiremock to return 500 three times; verify DELETE cleanup endpoint is called once and `complete` is reported with a non-zero exit code.
- [ ] **Failed step (exit non-zero) skips artifact upload** — `crates/stroem-worker/src/poller.rs:686-704`. Plant a file in `/artifacts/`, exit 1, assert zero calls to the upload endpoint.
- [ ] **Cancelled step does not upload artifacts** — same branch as above. Plant file, cancel mid-execution, assert no upload.
- [ ] **Retention sweep skips job when `blob.delete_prefix` fails** — `recovery.rs:366-374`. Use a `BlobArchive` impl whose `delete_prefix` returns Err; assert the job row survives the sweep.
- [ ] **Empty `/artifacts/` directory on success — step succeeds, no upload** — `crates/stroem-worker/src/poller.rs::execute_step_tests`.
- [ ] **CLI `download_artifact` with `--output` nested path** — `crates/stroem-cli/src/remote/artifacts.rs:83-87`. Mock HTTP, verify parent dirs are created and file is written to the correct path.
- [ ] **S3 backend end-to-end via router** — currently only the trait impl is tested directly against MinIO. Add a router-based upload/list/download test using `S3BlobArchive` from MinIO.

### Missing tests — important (boundaries)

- [ ] File exactly at `max_file_bytes` (passes) and one byte over (413).
- [ ] Per-job total exactly at cap (passes) and one byte over (413).
- [ ] Name at 255 chars (passes) and 256 chars (rejected).
- [ ] Subdirectory artifact end-to-end (upload `reports/q1.html` → list → download via `%2F` encoding).
- [ ] Concurrent `for_each` upload of same filename — race + last-writer-wins.
- [ ] MCP `get_artifact` at 1 MiB exactly (passes) and one byte over (rejected).
- [ ] MCP `list_artifacts` with ACL Deny → tool error (not empty list).
- [ ] `sniff_with_name` for all 8 extension branches (only `md` currently covered).
- [ ] `disposition_for` SVG and JavaScript → attachment.
- [ ] `LocalBlobArchive::get` without `.ct` sidecar → `application/octet-stream` fallback.
- [ ] Worker upload when `artifact_blob` is `None` → 500 with clear error.
- [ ] `delete_step_artifacts` for unknown job → 404.
- [ ] `step_supports_artifacts` unit test (excludes `agent`/`approval`/`task`, includes `script`/`docker`/`pod`).
- [ ] UI fetch failure: Playwright route mock returns 500; assert section absent and no uncaught console error.

### Well-covered areas (snapshot)

- Full upload → DB row → blob persistence chain.
- Per-file cap rejection (413) and per-job cumulative cap rejection (413).
- Same-name replace-by-upsert semantics at repo + HTTP level.
- Step-scoped delete cleanup (rows + blobs), idempotent DELETE endpoint.
- List/download via user API (200/404), inline-vs-attachment dispatch decisions, `X-Content-Type-Options: nosniff` always present.
- Retention sweep blob-before-row ordering with post-sweep verification.
- MCP `list_artifacts` / `get_artifact` text/binary/oversize/missing/invalid paths.
- `validate_artifact_name` and `validate_path_segment` traversal/control-char unit tests (including the post-smoke regression fix at `3f027f3`).
- `scan_artifacts` recursion, symlink skipping, control-char rejection.
- `BlobArchive` trait default-impl streaming, `delete_prefix`, local roundtrip, key path-traversal rejection.
- DB repo upsert / replace / delete_for_job / delete_for_step.
- `DockerRunner::build_container_config` mounts `/artifacts:rw` in both WithWorkspace and NoWorkspace modes.
- `hook.artifacts` Tera iteration and field access.
- E2E shell + Playwright happy-path coverage.

## Cross-Workspace References (2026-07-30)

Feature: a flow step's `action:` may be `owner_ws.action`, resolved live against the owner workspace's config at job creation, no library needed. Owner-context execution (files/secrets/connections resolve against the owner); precedence is library-first then workspace; open access (no ACL gate); an unresolvable action reference — unknown workspace, or a known workspace with no such action — returns 400, not 500 (transient owner-workspace-unavailable is still 500, that's a load/health condition, not a caller error).

- Spec: `docs/superpowers/specs/2026-07-29-cross-workspace-references-design.md`
- Plan: `docs/superpowers/plans/2026-07-30-cross-workspace-references.md`
- Commits: `073f9f1` (400-not-500 connection fix) .. `1a54ba1` (e2e test), migration `043_job_step_action_workspace.sql`
- Docs: `docs/src/content/docs/guides/cross-workspace-references.md`, `docs/internal/architecture/workspaces.md` § Cross-Workspace References

### Done
- [x] `parse_qualified_ref` (stroem-common) + connection-error 500→400 fix
- [x] `job_step.action_workspace`/`action_revision` columns (migration 043)
- [x] Job-creation-time cross-workspace action resolution, stamps owner ws + pinned revision
- [x] Claim-time owner-context rendering (`RenderContext.action_workspace`, bare-name lookup, owner secrets/connections) + worker fetches owner tarball (no worker code change)
- [x] Local-library dotted-action regression from the claim-time change (bare-name strip was unconditional) — fixed, regression test added
- [x] Validation accepts cross-workspace `workspace.item` action references (`validate_workflow_config_with_cross_workspace_resolver`)
- [x] E2E test: `test.remote-cat` cross-workspace action reference proves owner-workspace files are used (added to `tests/e2e.sh`, NOT run locally — Docker disk exhaustion in dev env, not a code defect; **must verify in CI before merge**)
- [x] Guide + CLAUDE.md documentation (this task)
- [x] Doc-review fix: `web/api/tasks.rs::is_user_error` didn't match the cross-workspace "workspace has no action" error message, so a typo'd cross-workspace action reference (owner workspace exists, action doesn't) returned 500 instead of 400 — added `"has no action"` to the substring allowlist; regression test `test_execute_task_cross_workspace_unknown_action_returns_400` (RED on 500, GREEN after the fix)

### Deferred follow-ups
- [x] Qualified connection references used outside a cross-workspace action's own input resolution (e.g. an explicit `jobs.clickhouse-prod` from an arbitrary field, not the connection input of a `jobs`-owned action) — `resolve_connection_inputs` still takes a single `&WorkspaceConfig`, not a resolver — done via `WorkspaceLookup` + `WorkspaceSet`, see "Cross-Workspace Connections" below
- [x] Qualified connection-type references (`type: jobs.clickhouse` on a caller-declared input) — done, see "Cross-Workspace Connections" below
- [x] Cross-workspace `type: task` actions — `task: owner_ws.some_task` now resolves (`job_creator::resolve_task_ref` + `settlement/dispatch.rs::handle_task_steps_pass`); see `docs/superpowers/specs/2026-09-16-cross-workspace-task-actions-design.md`, `docs/internal/architecture/workspaces.md` § Cross-Workspace References, and the new carried-risk / cycle-detection / atomic-revision items above
- [ ] Cross-workspace `agent` steps render prompt/system_prompt/MCP/task-tools against the CALLER's workspace config, not the owner's (only script/docker/pod action bodies + their connection inputs are owner-aware)
- [ ] Cross-workspace hook actions — `hooks.rs` has no `parse_qualified_ref` usage; hook action validation (`validate_hook_action_exists`) was deliberately left untouched to match
- [ ] Wire workspace-config validation (`validate_workflow_config_with_libraries` / the new cross-workspace-resolver variant) into the server's actual load/reload pipeline — pre-existing gap for ANY action reference (not introduced by this feature); today job-creation-time resolution is the only real safety net, giving a precise 400 rather than a validation-time error
- [ ] Confirm `./tests/e2e.sh` section 17 (cross-workspace action) actually passes in CI — it was written and is believed correct by construction but was never observed to run to completion locally

## Cross-Workspace Connections (2026-09-06)

Feature: a connection-typed input (task- or action-level) may name another workspace's connection (`ws.conn`) or type (`type: ws.type`), independently addressable and matched by canonical `(workspace, type)` pair. Per-connection `shared: true` gates cross-workspace use (default `false`); unshared foreign references are 400 at job creation / a failed step at claim. Task-detail dropdown lists shared foreign connections as `workspace.name`. Job-detail redaction now masks every loaded workspace's `secrets` plus connection properties marked `secret: true`.

- Spec: `docs/superpowers/specs/2026-09-06-cross-workspace-connections-design.md`
- Docs: `docs/src/content/docs/guides/cross-workspace-references.md` ("Connections" section), `docs/src/content/docs/guides/connections.md`, `docs/internal/architecture/workspaces.md` § Cross-Workspace References and § Connections

### Done
- [x] Cross-workspace connections: qualified connection/type references (`ws.conn`, `type: ws.type`), per-connection `shared: true` gate, dropdown, cross-workspace redaction (2026-09-06)
- [x] `WorkspaceLookup` trait (stroem-common) + `WorkspaceSet` (server, snapshots all healthy configs via `get_all_configs()`, no prefix scan) + `SingleWorkspace` (CLI) implementations
- [x] Canonical `(workspace, type)` matching (`template::canonical_type_ref`) so same-named types in different workspaces never collide
- [x] Provenance-aware two-pass resolution for cross-workspace actions (`prepare_action_input_cross`): caller-supplied names resolve caller-then-owner-if-shared; owner's own defaults resolve ungated
- [x] `merge_action_defaults` renders only default-filled fields, never re-rendering caller-supplied values against the owner's secrets — closes a cross-workspace secret-exfiltration path via Tera string-literal tricks
- [x] Literal flow-step connection values pre-checked at job creation (`job_creator::precheck_literal_connection_inputs`); templated ones fail the step at claim (422, `error_message` set)
- [x] `classify_execute_error` is two-tier: precise phrases (`is not shared`, `unknown workspace`, `has no connection`) are matched anywhere in the full error context chain (`{:#}`); legacy broad phrases (`not found`, `does not exist`, `resolve connection`, `has no action`, `required`, `invalid`, `validation`) are matched on the outermost message only, so an inner infra-layer error can't be misread as a user mistake; `is not available` (configured-but-unloaded workspace) is checked first, anywhere in the chain, and always stays 500
- [x] E2E test: cross-workspace shared connection scenario (`tests/e2e.sh`)

### Follow-ups
- [ ] Redaction material (secret-marked connection values) is computed from currently-loaded workspace configs, not persisted with the job — if an owner workspace becomes unhealthy or rotates a secret, already-created jobs are not (or are incorrectly) redacted until the owner reloads. (Values from pinned commits are now covered: the per-job redaction set adds every pinned commit's secrets, fail-closed — git refs 2026-10-02. Live configs still behave as described.)
- [ ] Connection/action resolution errors are classified by substring matching on the error chain (`classify_execute_error`) rather than a typed error enum — brittle if wording changes; a `ConnectionResolutionError` (or similar) type would let the classification be exhaustive-matched instead
- [ ] `WorkspaceManager::has_workspace` ignores source-construction failures (`load_errors`), unlike the new `configured_names()` — a workspace whose source failed to construct (e.g. bad `GitSource::new()`) reads as nonexistent for action-reference detection instead of unavailable
- [ ] `Debug` for `ConnectionDef` / `WorkspaceConfig` is not redacted — a stray `{:?}` log line can leak secret-marked connection values or workspace secrets (existing gap, sharpened by cross-workspace connections widening who can trigger resolution of a given connection)
- [ ] YAML deserialisation errors on a bad `shared:` value (or any connection field) report `serde_yaml`'s file/line/column, not the connection name — a path-aware deserializer would let the error name the connection directly
- [ ] Task-detail dropdown canonicalisation (`canonical_type_ref` over every loaded workspace) is recomputed on every request; memoise per workspace-config-generation if this shows up in profiling
- [ ] `WorkspaceSet::load` is called once per flow step inside `handle_task_steps`'s loop (`job_creator.rs`) — hoist it out of the loop to snapshot once per job creation instead of once per step
- [x] `handle_task_steps` swallows some connection/action resolution errors rather than propagating them to the caller as a 400 — fixed: a `prepare_action_input` failure now marks the step failed (mirroring the depth-exceeded branch) instead of `tracing::warn!`-ing and falling through with the unresolved input; regression test `test_task_step_bad_connection_fails_step_not_swallowed`
- [ ] CLI `SingleWorkspace`'s workspace-name sentinel (used to detect a dotted/qualified reference so `stroem run`/`validate` can print the "requires a server" message) is a magic string rather than a typed variant — worth a small refactor
- [ ] No CLI-level (`crates/stroem-cli`) tests directly exercise `cmd_validate`/`cmd_run` against a workspace containing a qualified cross-workspace reference — current coverage is at the `stroem-common`/`stroem-server` layer only

## Per-Server Trigger Suppression (2026-09-07)

Feature: `workspaces.<name>.triggers: false` in the server config loads a workspace (tasks, actions, connections all usable manually) but never fires its cron schedules, webhooks, or event sources on that server. Server-side only — does not travel with the repository; per-trigger `enabled: false` in workspace YAML remains the repo-level switch.

- Docs: `docs/src/content/docs/guides/multi-workspace.md` ("Disabling triggers per server"), `guides/triggers.md` (note), `getting-started/configuration.md`, `reference/api.md`, `docs/internal/architecture/workspaces.md` § Multi-Workspace

### Done
- [x] `WorkspaceSourceDef::{Folder,Git}.triggers: bool` (default `true`), `WorkspaceSourceDef::triggers_enabled()`; env override via `lenient_bool` (tagged-enum serde buffering bypasses the `config` crate's string→bool coercion)
- [x] `WorkspaceManager::triggers_enabled(name)` + `triggers_disabled` set captured before source construction (covers `load_errors` placeholders); `with_triggers_disabled(name)` builder (pub — used by unit and integration tests, which build managers via `from_config`/`from_entries`)
- [x] Skip in `scheduler::load_triggers`, `event_source::collect_desired` (running consumers get cancelled by reconcile), `web/hooks::find_webhook_trigger` (404, same as `enabled: false`)
- [x] `WorkspaceInfo.triggers_enabled` → `GET /api/workspaces`, UI Workspaces page "Triggers" column with `off` badge, `stroem-api workspaces` TRIGGERS column with `(off)`, startup log line
- [x] Unit tests: config parse/default/reject/env-override, manager flag (healthy, failed-load, construction-failure rows), each consumer skips a disabled workspace and still serves an enabled one, UI badge test

### Follow-ups
- [ ] Env override of OTHER fields inside `WorkspaceSourceDef` (`poll_interval_secs` as `STROEM__WORKSPACES__<NAME>__POLL_INTERVAL_SECS=120`) hits the same tagged-enum limitation and arrives as a string → deserialize error. Pre-existing, not introduced here. Fix by a lenient u64 deserializer, or by restructuring `workspaces:` entries into a struct with `#[serde(flatten)] source` so plain fields get the `config` crate's coercion.
- [ ] No runtime toggle: changing `triggers` requires a config edit + restart (the scheduler/event-source hot-reload re-reads workspace YAML, not the server config). An admin API/UI toggle persisted in the DB would be the next step if operators need it live.
- [ ] Trigger list API/UI (`/api/workspaces/{ws}/triggers`, task-detail trigger cards) does not yet annotate individual triggers as "suppressed on this server" — only the workspace row carries `triggers_enabled`.
- [ ] E2E (`tests/e2e.sh`) does not cover the flag; unit coverage on each consumer plus the router-level integration test `test_workspace_triggers_disabled_reported_and_webhook_hidden` was judged sufficient for v1.

## continue_when_skipped + Skip Reasons (2026-09-09)

- [ ] Expose `skip_reason` in the Tera template context (`{{ step.skip_reason }}`) so a `when` can branch on why an upstream step was skipped.
- [x] `stroem run` (CLI) aborts on the first untolerated failure instead of skipping dependents as `unreachable`; pre-existing divergence from the server, now documented. — Resolved by the 2026-10-01 dependency-conditions redesign (Task 6): `run.rs` now shares `stroem_common::gate::gate` with the server cascade and no longer aborts on an untolerated failure.
- [ ] `hook.failed_steps` has no skipped-steps counterpart; add `hook.skipped_steps` with reasons if a hook ever needs it.
- [ ] Restart carries a legacy `NULL` `skip_reason` verbatim into the new job (spec §5), so "every new skipped row has a reason" has a carry-over exception; NULL stays tainted. Document the exception next to the writer-contract test or normalise on carry-over.
- [ ] `three_pass_chain_reasons_match_statuses` asserts only the final plan/snapshot; it does not pin per-pass visibility. Expose pass boundaries (e.g. a `run` variant that records per-pass changes) and assert them.

## Dependency Conditions (2026-10-01)

Typed per-edge outcome acceptance (`depends_on` as `{step, accept}` / `all` / `any`,
`continue_on_failure` now self-scoped only, `continue_when_skipped` retired) shipped
on top of the 2026-09-26 dependency-gate work. Spec:
`docs/superpowers/specs/2026-10-01-dependency-conditions-design.md`. Everything the
spec's 12 sections and appendix called for was implemented and tested
(`stroem-server` full suite + `./tests/e2e.sh` green); the items below are things
the plan's own review process surfaced but that fell outside every task's
enumerated scope.

- [x] **UI skip-reason label said "upstream failed" for `unreachable`** — `ui/src/lib/skip-reason.ts::skipBadgeLabel`/`skipExplanation`. Spec §2.1/§8 explicitly flagged this label as going stale under `accept`: `cascade` rows now read as `unreachable` too (a choice-class block, not a failure), and a step can be `omitted` for reasons that have nothing to do with an upstream step *failing* at all — e.g. `{step: x, accept: [failed]}` is unsatisfied, and the dependent omitted, precisely when `x` *succeeds*. No implementation task in this plan had touched `skip-reason.ts`; fixed during the docs pass — badge text is now the outcome-neutral `"not satisfied"`, the explanation drops the dead `continue_on_failure` wording, and the `cascade` explanation is reframed as describing pre-0.18 rows only (that reason is never written by new code). Updated test fixtures: `skip-reason.test.ts`, `step-timeline.test.tsx`, `step-detail.test.tsx`. This is a retroactive UI-only change — see the [0.18 upgrade guide](/operations/upgrade-0-18-dependency-conditions/)'s checklist.
- [ ] **Cancelled-only loop rollup is inconsistent with job status** (spec §4/§12, confirmed pre-existing and NOT introduced or changed by this redesign — tracked here now because this plan's own review was the first place it was written down). `cascade.rs`'s rollup only checks for *failed* instances (`any_failed`) to decide `Completed` vs. `Failed`; a `for_each` loop whose instances are all `cancelled` (no `failed` instances) rolls up `Completed` regardless of `continue_on_failure` or of what any dependent's `accept` set says — matching the documented rule ("only failed instances fail a loop; cancelled instances count as terminal but do not," `docs/internal/architecture/job-lifecycle.md` § For-Each Loops). A dependent downstream of the placeholder sees `Completed` and runs normally, while the job can still independently settle `Cancelled` (because the underlying instance *rows* are `Cancelled`). Resolving it means deciding whether instance-row cancellations should ever be excluded from job-status consideration — a real product question, left as a follow-up.
- [ ] **Ordinary (non-loop) failed steps still mask their retained `output`** (spec §12, explicit non-goal). The render-context fix that lets a dependent read a tolerated loop-placeholder failure's output (`render_context.rs`, `StepView::is_placeholder`) is deliberately scoped to `for_each` placeholders only. A rejected approval step already stores `output` (e.g. `{"approval_message": ...}`) before failing, and the terminal-failure `UPDATE` never clears it — but the render context still nulls it for any non-placeholder failed row. Whether ordinary failed steps should also expose retained output to templates is a separate product decision (blast radius: hooks, dependent templates that have never been able to see this before) — not accidentally adopted here, and not yet scheduled.
- [ ] `settlement/hooks.rs::build_failed_steps` has no unit test for a loop instance failing while its placeholder ends up `cancelled` (not `failed`) — the logic is correct by inspection (the `placeholders_with_failed_instance` lookup keys off the instance row's own status, not the placeholder's) but untested. Low priority, test-coverage gap.
- [x] **`ui/src/pages/task-detail.tsx`'s step-description line (~line 438-439) rendered two now-stale flag-derived strings**: `step.continue_when_skipped && <>dependents continue when skipped</>` — this field can never carry a live value for a workspace config created/edited after 0.18.0 (the backend's `legacy_continue_when_skipped` is detection-only; `continue_when_skipped` is rejected by `validate_task_dependency_shape`, called at job-creation time and by `stroem run`, not a YAML parse error), so the clause was dead for every new config and only ever rendered for a pre-0.18 config loaded as-is before someone fixes it to use `accept`. Right next to it, `step.continue_on_failure && <>catches failures (dependents run)</>` was actively **wrong**, not just dead: `continue_on_failure` no longer makes dependents run at all (that's `depends_on`'s `accept` sets, self-scoped accounting only per spec §6). Fixed in the final whole-branch-review fix round: the catches-failures line now says "failure doesn't fail the job", the legacy-flag line now says "continue_when_skipped is ignored (removed in 0.18...)".
- [ ] `mcp/tools.rs`'s `FlowStepSummary.depends_on` dedups the flattened dependency names through a `BTreeSet`, which reorders the summary's `depends_on` alphabetically instead of preserving authored order. Cosmetic, low priority.
- [ ] Duplicate dependency names (e.g. a step referenced from two different `any`/`all` branches with different `accept` sets — legitimate per spec §8) still display with duplicates in `ui/src/pages/task-detail.tsx`'s "depends on: ..." text and `crates/stroem-cli/src/local/inspect.rs`'s equivalent. The functional topo-sort/DAG-edge bugs around this were fixed earlier in this plan; this is display text only, still showing the raw non-deduped list.
- [ ] `mcp/tools.rs`'s dependency-flattening (`FlowStepSummary.depends_on`, see the `BTreeSet` reorder item above) loses `accept`-set information entirely, not just reordering it — an LLM calling `get_task` sees only a flat list of dependency NAMES, with no way to tell that one is optional/conditionally-accepted (`accept: [completed, failed]`) versus a plain must-complete dependency. Fixing this means giving the MCP-facing summary type a richer shape than a bare name list.
- [ ] No writer-contract test covers a RESTART carrying a step forward into the new `depends_on`/`accept` model — the existing writer-contract tests (every `status='skipped'` write takes a `SkipReason`) don't exercise `JobStepRepo::seed_steps_tx`'s carried-over rows alongside a dependent whose edge uses the new `accept` shape. Narrower, still-live survivor of a removed "Cascade test gaps" TODO line that otherwise named retired-flag-specific or now-covered-elsewhere sub-items.

## Trigger Run Status (2026-10-20)

Accepted limitations of the last-run and missed-run status (spec `docs/superpowers/specs/2026-10-20-trigger-run-status-design.md` §8). Each is a possible follow-up.

- [ ] A trigger re-enabled after `enabled: false` (or a workspace switched back from `triggers: false`) shows the fire times it skipped while disabled as missed, until it fires again. The database does not record when it was enabled.
- [ ] A changed cron or timezone is evaluated against a last run made under the old schedule; this can show a false mark until the trigger fires once on the new schedule.
- [ ] Job retention (`retention.job_days`) can delete the last run of a rarely firing trigger: it then shows "never" and no mark.
- [ ] A trigger renamed in YAML is a new trigger (new `source_id`): "never" until it fires.
- [ ] The Dashboard card skips workspaces in load error; their triggers reappear after the workspace loads.
- [ ] A manual run, Re-run or Restart does not clear the missed mark or the "last run failed" state. This is a user decision (spec §5.1), not a bug; revisit only if the user asks.

## Job Derived Runs (2026-10-22)

Job detail lists a job's Restarts and Re-runs (`derived_jobs[]`, "Later runs" card). Known limits, each a possible follow-up:

- [ ] `derived_jobs[]` is not bounded: an API client that re-runs one source job thousands of times makes every job-detail poll of that source list (and ACL-check) every run — and an open page of a settled top-level job polls every 30 s (10 s while a later run is live). The UI shows only five. A `LIMIT` plus a total count would bound it.
- [ ] "+N more" is plain text: the Jobs page has no `source_job_id` filter to link to.
- [ ] MCP `get_job_status` does not report the derived runs (it builds its own response).

## File Inputs (2026-10-30)

Spec `docs/superpowers/specs/2026-10-29-file-inputs-design.md`, plan `docs/superpowers/plans/2026-10-30-file-inputs.md`.

- [ ] **Helm DinD: every `runner: docker` bind mount is empty** (spec § 6.3 pre-implementation check, done 2026-10-30). The `dind` sidecar (`helm/stroem/templates/worker-deployment.yaml`) mounts only `dind-storage`, `dind-certs` and `runner-startup`; the worker's temp dirs and `workspace-cache` are not shared with it. `DockerRunner` uses `HostConfig.binds` (the `-v` form), and the Docker daemon resolves a bind source on ITS file system and creates a missing source as an empty directory, without an error. So in a Helm DinD deployment a `runner: docker` / `type: docker` step sees an empty `/workspace`, `/state`, `/global-state`, `/inputs`, and writes to `/artifacts` and `/state-out` are lost. Reproduced locally: a `docker:27-dind` daemon plus a client container that shares only its network namespace (the pod topology); the client created `/tmp/stroem-inputs-x/file_abc/r.csv` and `docker run -v /tmp/stroem-inputs-x:/inputs:ro alpine` listed an empty `/inputs` (`cat` exit 1). Not verified in a real cluster. Fix (out of scope of file inputs): one shared `emptyDir` mounted at the SAME path in the worker and the sidecar, with the worker's temp root (`TMPDIR`) and `workspace_cache_dir` on it. Documented as a limitation in the file-inputs guide.
- [ ] Pod `/state` and `/global-state` volumes are always empty `emptyDir`s that nothing fills (`kubernetes.rs:179-208`, comment `:195-199`), although `guides/task-state.md:124-127` says otherwise (spec U7, separate task). The file-inputs init container (`stroem-inputs-init`) is a reusable shape for the repair.
- [ ] A pod init-container failure (`workspace-init` or `stroem-inputs-init`: download, size or digest mismatch) surfaces as exit 1 with no reason text: `classify_pod_status` reads only the `step` container, and logs stream only from `step`. Reading `init_container_statuses[*].state.terminated` (and the init container's log tail) would explain it.
- [ ] Non-goals of v1 (spec § 15): files from webhooks (multipart), scheduler triggers, event sources, hooks and agent task tools; more than one file per field; file name / size / content type in templates; an artifact of one job as the file input of another; secret masking of file content; Kube artifacts (existing).
- [ ] The worker token is a plain env value in both pod init containers (existing exposure, not widened).
- [ ] **Pod pending timeout counts the init downloads.** `PENDING_TIMEOUT_SECS` (600, `crates/stroem-runner/src/kubernetes.rs`) runs while `stroem-inputs-init` downloads, and every step downloads every file of its job (spec U9). Several 100 MiB files, or `curl --retry` on 5xx answers, can reach it; the step then fails with "Pod stuck in Pending state …", whose hint (check events, missing volumes, unschedulable) points the wrong way. Fix: stop the pending clock while an init container is running, or give the init phase its own budget.
- [ ] **`default:` on a `file` field is merged unattached.** `stroem validate` rejects it, but the server does not validate workspaces at load. `task_file_values` checks the input as submitted, then `merge_defaults` adds the default to `job.input` with no `job_input_file` row: the field renders as the literal default (not a path) and no file reaches the step. Fix: skip `file` fields in `merge_defaults`, or fail creation on such a default.
- [ ] **Orphan worker inputs trees after SIGKILL / OOM.** `InputsDirGuard` removes `{temp}/stroem-inputs-{uuid}` on drop only; a killed worker leaves the tree (dirs `0555`, files `0444` inside the `0700` wrapper, so a plain `rm -rf` by another user fails). No startup sweep exists. A sweep of `temp_dir()/stroem-inputs-*` must not delete a second worker's live directories on the same host (e.g. only wrappers whose owner process is gone, or a per-worker parent directory).
- [ ] **The claim-time path refresh is skipped when preparation returns early.** `merge_missing_action_fields(…, persisted)` refreshes a merged file path to a re-claimed `runner: local` step's new `inputs_dir`, but `prepare_step_action_input` returns before it when the task or the flow step is gone from the workspace (task removed mid-run) or the persisted input schema is empty. The retried step then gets the earlier claim's path under the old, deleted `inputs_dir`. Same class as the task-removed-mid-run gaps of `type: task`.
- [ ] **File field accessibility (UI).** `ui/src/components/task/file-input-field.tsx`: the Choose file / Replace / Remove / Cancel buttons carry no field name for screen readers (a form with two file fields has two identical "Remove" buttons; an `aria-label` such as "Remove data_file" or `aria-describedby` on the field label would fix it), and the move to the `ready` state (upload finished, name and size shown) is not announced (no live region). The progress bar and the error `role="alert"` are announced.
- [ ] **Restart `dry_run` skips the file check.** `POST /api/jobs/{id}/restart` with `dry_run: true` returns the plan before `create_restart_job` (`web/api/jobs.rs`), so `task_file_values` and the attachment never run: the preview answers ok where the real restart answers 400 — for example when the task now declares a `required` file field that the source job has no file for. Same class as the required-input check, which `CreationMode::Restart` also runs only on the real restart.
- [ ] **The webhook `?secret=` query is recorded in the DEBUG request span** (pre-existing, found in the file-inputs Codex round 1). `web::span_uri` (`web/mod.rs`, the `TraceLayer`'s `make_span_with`) hides only the `/api/uploads/{token}` path segment and keeps every query verbatim, so `/hooks/{name}?secret=…` writes the webhook secret into the span at DEBUG. `span_uri` is the place to redact it (drop or mask the `secret` query parameter).
- [ ] **`job_step.pin_releases` also counts input-file claim releases, and a step retry does not reset it** (pre-existing pattern of the pin path). `release_or_fail_claim` is shared by a transient pin failure and an unreadable `job_input_file` read, so both use up one `MAX_PIN_RELEASES` (30) budget per step row, and `fail_or_retry` keeps the counter, so a retried attempt starts with the releases of the earlier attempts.
- [ ] **Real-daemon Docker tests hang after the container exits** (2026-10-30, OrbStack, Docker 29.8.2). `stroem-runner` `docker::tests::docker_step_reads_input_file` (new, `#[ignore]`) and the pre-existing `docker::tests::test_docker_echo` both time out (124) after the container has exited, also when run alone — not the concurrent-run hang recorded earlier in this file. `docker_step_reads_input_file` passed in 3.00 s against the same daemon earlier the same day, and the pre-existing test hangs the same way, so the file-inputs branch is not the cause; the cause is not known. Investigate the `DockerRunner` wait / attach sequence (log stream end vs `wait_container`) against this daemon version.

## Review: Architecture / Deepening Review (2026-09-11)

Architecture review at v0.16.3 (`e02a089`) scoped to the hot spots of the last 200 commits, using the deep-module vocabulary (module / interface / depth / seam / adapter / leverage / locality). Four parallel explore agents (creation, claim-and-execute, orchestration, model+validation), then merged with the 2026-09-08 architecture review (11 candidates: 3 shipped, 5 independently re-derived, 3 carried forward) and reconciled against `codebase-review-2026-03-01.md`. Every claim below was verified by direct file read at 0.16.3.

### Defects found during the review (triage independently of any refactor)

- [x] **`STATE:` / `GLOBAL_STATE:` lines are silently dropped** — `crates/stroem-worker/src/poller.rs:51,297-306,563-588`. The scan at `:564` is commented "Collect STATE: and GLOBAL_STATE: lines BEFORE draining the log buffer", guarding the *final* drain at `:588`. It is blind to the log pusher at `:297-306`, which calls the same `drain_log_buffer` (`buf.drain(..)`, `:51`) **every 1s** for the whole step. Only state lines emitted in the last sub-second window survive; everything earlier is gone. Breaks Phase 6a / 6a.2 state snapshots for any step that emits state before its final second. Fix: collect markers as lines are produced (see candidate 7), not by rescanning a shared buffer another task is emptying. Regression test must emit a `STATE:` line, sleep past a flush, then end the step. **Fixed 2026-12-09** (`fix/worker-state-lines`): the step's log callback (`executor.rs`) feeds every line to a `StateLines` collector (`stroem-worker/src/state_lines.rs`) when it arrives, before any drain; it keeps only the merged objects. Tests: `poller.rs` `execute_step_tests::state_lines_*` (state printed 2 s before the end, a flush asserted in between) + `tests/e2e.sh` § 15b.
- [ ] **Decide: a failed or cancelled step still persists its state** — `stroem-worker/src/poller.rs` uploads `/state-out` and the `STATE:` / `GLOBAL_STATE:` objects when `result.is_ok()`. That is also true for a non-zero exit and for a cancel (the runners return `Ok` with exit code `-1`); only a worker timeout or a runner error is `Err`. Artifacts require `exit_code == 0`. Before the fix above, most state lines of such a step were lost anyway; now its full state persists. Keep, or gate state on exit code 0 like artifacts (user decision; a behaviour change, with docs in `guides/task-state.md`).
- [ ] **Runner line delivery limits the `STATE:` / `GLOBAL_STATE:` / `OUTPUT:` protocol** (pre-existing, found in the Codex review of `fix/worker-state-lines`, 2026-12-09). The worker's `StateLines` collector (`stroem-worker/src/state_lines.rs`) sees exactly what the runners pass to the log callback:
  - Docker (`stroem-runner/src/docker.rs`, the attach loop): bollard's non-TTY decoder yields one frame per read of the container's output — one write, or several writes that the pipe joined, even when each was flushed — and the runner passes the frame (trailing `\n` stripped) as ONE line. A frame with several lines (block-buffered Python stdout, one `printf` with two `\n`, two quick flushed writes) becomes one log entry with embedded newlines; `parse_state_line` / `parse_output_line` then reject it (trailing content, or the marker is not at the start), and a line split across two writes is broken. Fix: split each frame on `\n` and carry a partial last line to the next frame of the same stream.
  - Kubernetes (`stroem-runner/src/kubernetes.rs`, `drain_log_stream` and the live stream loop): the pod log merges stdout and stderr and every line is labelled `Stdout`, so a `STATE:` line on stderr counts on this runner only. Documented in `guides/task-state.md`; a fix needs separate streams from the API, or an accepted rule.
  - Bounded waits: the kube runner aborts the log task after a 10 s drain timeout and the shell runner waits 500 ms for its readers after a cancel; a line delivered later is lost from the job log and from state. On a successful pod with a lagging log stream that can drop the final checkpoint.
- [ ] **Claim-time state snapshot and mounted `/state` can disagree** — `web/worker_api/jobs.rs` (claim resolves a snapshot to render `{{ state.* }}` and returns `state_storage_key`) vs `crates/stroem-worker/src/poller.rs:368,428` (reads the key only as `.is_some()`, discards the value) and `state.rs:329` (`TaskStateRepo::get_latest` runs again). A concurrent upload between claim and mount makes the rendered template and the mounted directory reference different snapshots. Fix: have the worker fetch by the pinned key rather than re-resolving latest.
- [ ] **Task-retry backoff is racy** (the `retry_of_job_id` half is fixed: `CreationMode::Retry` writes the chain in the creation transaction; the `retry_at` delay below is still stamped after the commit) — `crates/stroem-server/src/settlement/retry.rs:139-190`. The comment at `:151` claims the transaction keeps the retry job from being "visible in a partial state", but `create_job_for_task_detailed` has **already committed** the job with steps in `ready` and no `retry_at`. A worker can claim them before the patch transaction lands, so the configured delay is not reliably honoured. Fix: pass retry lineage + delay as creation inputs so one transaction produces a correct row (this is the unfinished half of "resolve retry policy once, at creation" from the 2026-09-08 review; the failure half shipped as `JobStepRepo::fail_or_retry`).
- [x] **Tera context differs per field, silently** — four render-context builders (`web/worker_api/rendering.rs:68-122,233-268,366-397` + `job_creator.rs:601-663`). Observed divergences: `{{ state.x }}` resolves in `script:` but renders empty in `image:` (`render_image` never inserts `state`); an `agent` step inside a `for_each` cannot use `{{ each.item }}` (`web/worker_api/jobs.rs:740` uses a builder with no loop injection); a `when:` expression sees a failed dependency's `.error` but step inputs do not. See candidate 4. — one owner: `render_context::build` (2026-09-14)

### Deepening candidates

Ordered as in the review. Strength in parentheses.

- [ ] **1 · Give the action model a shape** (Strong) — `crates/stroem-common/src/models/workflow.rs`, `validation.rs:1141-1469`. `ActionDef` is a 34-field union carrying the fields of seven unrelated action types, so **37 mutual-exclusion rules** exist only to re-establish by hand what the shape gave away ("Script actions must not have 'image'" `:1141`, "Docker actions must not have script" `:1297`, "Task actions must not have cmd, script, image, runner, or manifest" `:1431`). Symptom: `trivial_script_action` in `crates/stroem-server/tests/integration_test.rs` spells out ~40 fields, 36 of them `None`, to say "run this script". Deepen: make the action type the variant so illegal combinations stop being expressible; the 37 rules and their tests delete. Same shape recurs in `RunConfig` (20 fields, 54 hand-written literals, no `Default`).
- [ ] **2 · Put the config rules where the server can reach them** (Strong) — `crates/stroem-common/src/validation.rs`, `crates/stroem-server/src/workspace/{folder,git,mod}.rs`, `crates/stroem-cli/src/local/{validate,run}.rs`. Three public validation entries have **one production caller between them**, and it is the CLI: `validate_workflow_config` ← `stroem-cli/src/local/validate.rs:21` only; `validate_workflow_config_with_libraries` ← tests only; `validate_workflow_config_with_cross_workspace_resolver` ← its own unit tests only. Grepping `validat` across `folder.rs`, `git.rs` and `workspace_loader.rs` returns one hit, a hostname in a test fixture. `stroem run` doesn't use it either — it has its own 30-line `validate_actions_local` (`local/run.rs:95-128`), so `stroem run` can execute what `stroem validate` rejects. Wider than the gap `docs/internal/architecture/workspaces.md` § Cross-Workspace References records (which names only `_with_libraries`). Deepen: one module owning "is this config usable, and if not, whose fault", returning a typed verdict consumed by load, run and job creation. **Constraint:** deployed workspaces have never been checked — land as warnings, measure against real workspaces, then promote to errors.
- [ ] **3 · One implementation of the flow rules** (Strong) — `crates/stroem-server/src/cascade.rs` vs `crates/stroem-cli/src/local/run.rs` (136 flow-rule references). The CLI re-implements `when`, `for_each`, `sequential`, cascade-skip, `continue_on_failure` and `continue_when_skipped` separately from the cascade, and they have already diverged (the CLI never produces `unreachable`; see the two pre-existing CLI items in the continue_when_skipped section above). Every rule change costs two commits: 0.16.3 needed `487c7a3` (cascade) + `d97e864` (CLI); 0.16.2 needed `f30a36d` + `c5d1f50`. Deepen: `cascade::run` is already pure and writes nothing — give it an in-memory adapter and let the CLI drive the same rules. Two adapters (Postgres, in-memory) make the seam real, and the CLI inherits the cascade unit suite.
- [x] **4 · One owner for the render context** (Strong — top recommendation) — `web/worker_api/rendering.rs:68-122,233-268,366-397`, `job_creator.rs:601-663`, `web/worker_api/jobs.rs:740`. "What can an author reference here" has four answers and no owner; see the divergence defect above. 53 unit tests sit on the four builders, yet the bug that shipped was in the wiring between them (`crates/stroem-server/tests/integration_test.rs:2670` — "`claim_job` used to pass `owner_config.as_deref()`…" — needed a testcontainer to catch a one-argument mistake). The "deferred" cross-workspace agent-prompt gap in `docs/internal/architecture/workspaces.md` § Cross-Workspace References *is* the fourth builder never learning about `owner_config`. Deepen: one module builds the step render context; which input, whose secrets, loop-or-not and which statuses become data it is given. Supersedes the existing Architecture item "Move `build_step_render_context` out of `job_creator.rs`". Was #7 of the 2026-09-08 review and still open. — shipped in the render-context-owner branch; spec `docs/superpowers/specs/2026-09-11-render-context-owner-design.md`
- [ ] **5 · Creation is a module, not a call plus two obligations** (Strong) — `job_creator.rs:195`, `settlement/{mod,dispatch,hooks}.rs`. `create_job_for_task_inner` takes **14 parameters** (one, `_agents_config`, is dead but threaded from 6 call sites) behind three `#[allow(clippy::too_many_arguments)]` entries, and does not finish the job: every caller must *also* call `fire_initial_suspended_hooks(&state, &workspace, &ws, &task, job_id)` (5 args, no `#[must_use]`; since git refs it is `fire_initial_suspended_hooks(&state, job_id)` and derives the config from the job row — the obligation itself is unchanged) and then `job_created(created)`. Applied at **6 of 9** creation sites. `CreatedJob`'s doc claims "nothing else can act on the terminal-at-creation flag", but `new` is `pub(crate)` and `settlement/hooks.rs:674` mints `CreatedJob::new(job_id, false)` on a hand-built row without checking — the token is forgeable in-crate. The settlement work deepened the *terminal* half of `advance` completely and left the *non-terminal* half (cascade → task dispatch → reconcile → approval dispatch → suspended hooks) as three partial copies with divergent error policies: `docs/internal/architecture/job-lifecycle.md` § Settlement states D1 ("a dispatch error is logged, not propagated") as an interface fact, and `dispatch::init` deliberately does the opposite. `fire_initial_suspended_hooks` fires for *every* suspended step while `dispatch_approvals` fires only for *newly* suspended ones — safe today only because no creation site reaches both, enforced by nothing. `Settlement` already carries exactly pool + workspaces + defaults, which every caller re-derives. Deepen: one entry that moves a job's non-terminal rows, with the hook firing inside it. Was #4 of the 2026-09-08 review.
- [ ] **6 · Stop reading English to pick a status code** (Strong) — `web/api/mod.rs:392-417`, `crates/stroem-common/src/template.rs`, `job_creator.rs:337`. `classify_execute_error` picks 400 vs 500 by substring-matching a rendered `anyhow` chain with **11 prose probes** in two tiers (some matched against the full `{:#}` chain, some against the outermost message only), governed by a 40-line doc comment; one test exists purely to stop a Postgres `"does not exist"` being misread as an author mistake. All five unit tests build hand-written `anyhow` chains and never call the real resolver, so rewording a `bail!` in `stroem-common` passes every test while silently regressing 400→500. The site that *knows* a reference is unresolvable throws that knowledge away into a `String`. Deepen: typed resolution error carried as data; the classifier becomes a total `match`. Was #5 of the 2026-09-08 review. Shares its destination with candidate 2.
- [ ] **7 · Give the step's stdout protocol one owner** (Strong) — `crates/stroem-runner/src/traits.rs`, `shell.rs:187`, `docker.rs:324`, `kubernetes.rs:771,922`, `crates/stroem-worker/src/poller.rs:563-588`. One stdout stream is parsed by two crates handling disjoint prefixes in six bespoke loops: `parse_output_line` at four sites inside the runner crate (Kubernetes parses in two separate loops), `parse_state_line` / `parse_global_state_line` only in the worker. Nothing owns precedence, repeats, or a line matching two prefixes. Three four-line parsers carry **13 unit tests** between them while the composition has none — and the composition is where the data-loss defect above lives. Deepen: one reader consumes the stream and yields log lines plus every parsed channel. Was #8 of the 2026-09-08 review.
- [ ] **8 · Let the claim say which kind of work it is** (Worth exploring) — `web/worker_api/jobs.rs:64-168`, `crates/stroem-worker/src/client.rs:19-124,292-326`. `ClaimResponse` has **24 fields, 23 of them `Option`**: "no work", "script step" and "agent step" are one type and the worker reconstructs which it got from which fields are `Some`. Declared three times (server `ClaimResponse`, worker `ClaimResponse`, worker `ClaimedStep`) and joined by a hand-written adapter whose only work is unwrapping six Options. `state_has_json` / `global_state_has_json` are **never read** by the worker (only `: None` in test literals); `state_storage_key` / `global_state_storage_key` are read only as `.is_some()`. Deepen: an enum over the outcomes, declared once. **Constraint:** wire format between server and worker — a mixed fleet must keep working, so serialise compatibly or version the endpoint. **Refuted during review:** the three runners do *not* duplicate env or script setup (all share `script_exec.rs`; env conversion is one line each), and the `Runner` trait itself is deep (one method).
- [ ] **9 · One write standard on `job_step`** (Strong) — `crates/stroem-db/src/repos/job_step.rs:361-490` (guarded `_tx` family, returns row counts) vs `:665-720` (unguarded `mark_*` family), plus 27 raw `sqlx::query` statements across 14 server files including 4 of the 7 settlement modules. 79 public methods across `JobRepo` (38) + `JobStepRepo` (41), roughly one per statement, with the sequencing — and the correctness — in the callers. Two write families with different safety properties, chosen per call site; the multi-row rule is prose. Deepen: one guarded standard shaped around intentions. `fail_or_retry` and `settle` already work this way and are the model. Was #3 of the 2026-09-08 review. **Scheduling:** doing this before the deferred `cascade-concurrency-hardening` spec makes that spec cheaper — it attaches its protection to exactly this surface.
- [ ] **10 · A step session on the worker, behind a server port** (Strong) — `crates/stroem-worker/src/poller.rs:190-598`, `client.rs`, `agent_executor.rs:28`, `crates/stroem-agent/src/loop_dispatch.rs:28`. `execute_claimed_step` interleaves seven resource lifecycles in ~410 lines (agent short-circuit that skips every teardown below it, tarball guard, two spawned tasks, task state tempdir/download/extract, the same again `global_`-prefixed, artifacts tempdir, executor with timeout/grace/abort, marker scrape, two uploads, artifact upload with retry+rollback, result assembly). `ServerClient` is a concrete struct with 18 endpoints and **no trait** — it is the worker crate's only missing seam, so its 8 tests assert wiremock route regexes rather than intent, and state upload is untested end to end. Deepen: an RAII session (`open` / `run` / `settle`) owning the tempdirs and settle rules, talking to the server through a port. **Precedent exists in-repo:** `AgentContext` (`loop_dispatch.rs:28`) is already such a port with an HTTP adapter (`WorkerAgentContext`). **Promoted from "Worth exploring" (2026-09-08 #9):** that rating rested on "the worker has had no recent prod bugs", which no longer holds — the state-loss defect lives inside this function, in the composition the missing seam makes untestable.
- [ ] **11 · A step-environment contract** (Worth exploring) — `crates/stroem-worker/src/executor.rs` (`select_runner`, the `ARTIFACTS_DIR` table, `STROEM_*` written into env), `crates/stroem-runner/src/traits.rs`, `kubernetes.rs` (reads `STROEM_*` back out of env), `crates/stroem-cli/src/local/run.rs`. "What environment does a step get" needs six files across three crates; the step's identity travels to the runner through the same env map a user's action can write, so an action setting `STROEM_JOB_ID` changes pod naming. The capability matrix is stated four times — including in `RunConfig.artifacts_out_dir`'s doc comment ("Set only for runners that support artifacts… Unset for Kube modes (deferred)"), which makes the caller responsible for knowing each adapter's capabilities — and "where is `/artifacts` here" is decided twice, at `executor.rs:179-184` and again inside each runner. `stroem run` silently lacks state and artifacts. Deepen: one module computing env, mounts and support for both worker and CLI; typed identity on `RunConfig`; `Runner::capabilities()` replacing the doc comment and the empty-string arm. Was #10 of the 2026-09-08 review. Pairs with candidate 3 (sharing flow rules with the CLI is worth little if `stroem run` still gives steps a different environment) and candidate 8.
- [ ] **12 · Retire the literal status and action-type sets** (Worth exploring; do after candidate 9) — 103 status literals in `crates/stroem-db/src` SQL; `crates/stroem-common/src/models/job.rs:56,69` (`JobStatus::is_terminal`, `is_terminal_status`) exist and are bypassed by inline `matches!`. The claim predicate `action_type NOT IN (...)` has been revised in four migrations (023 → 024 → 026 → 044) and must stay identical to two Rust copies (`job_step.rs:570`, `:1116`) or the planner drops the partial index; regression `ed67c76` was exactly this drift. "Top level" is encoded twice in two directions — allow-list of 8 (`settlement/hooks.rs:78`) vs deny-list of 4 (`DERIVED_SOURCE_TYPES`, `web/api/jobs.rs:674`) — and the deny-list is re-typed by hand into `ui/src/lib/job-status.ts:13`. Deepen: const slices on the existing enums bound as query arrays, plus one parity test for the index predicate (SQL text cannot bind a const). Absorbs the triplicated routing predicate. Was #11 of the 2026-09-08 review.

### Corrections to earlier records

- [ ] `validation.rs` is **not** a 7,669-line implementation: impl ends at `:1994`, tests run to the end — 1,994 impl lines, 5,675 test lines, 261 test functions. Same pattern across the area (`workflow.rs` 1,097/3,555, `template.rs` 892/2,308, `config.rs` 672/1,995, `workspace/mod.rs` 897/1,832). The 2026-03-01 review's "`stroem-common` becoming a monolith" concern, and its suggested `stroem-orchestrator` crate extraction, rest on that miscount — and the cascade/settlement modules did the separation in place. Treat the crate-split suggestion as superseded; do not re-propose on line count.
- [ ] The 2026-09-08 review cited a "3-element terminal set missing `skipped`" in `web/worker_api/artifacts.rs:172,:293`. Re-checked: both sites test a **job** status, and jobs are never `skipped` (only steps are), so the set is correct as written. That example does not hold; the surrounding argument for candidate 12 stands on its other evidence.
- [ ] `AppState` as a God Object (open in the Architecture section above; originally 2026-03-01) — re-confirmed at 18 fields reached by 43 of the server's source files, but deliberately **not** raised as a candidate: splitting it on its own moves complexity rather than concentrating it. The useful form is specific — `Settlement` already holds exactly pool/workspaces/defaults, candidate 5 extends that to creation, candidate 10 does it for the worker seam. Let narrow capability structs accumulate from real modules instead of legislating a split.

### Checked and found already deep — do not re-propose

- `cascade::run` and its phase model; `settle::decide`; `terminal::plan`; `dispatch::init`; the terminal half of `advance` (drain → claim → plan → propagate).
- `restart::compute_restart_set`; `WorkspaceSet` + `Lookup`; `prepare_action_input_cross`.
- The `Runner` trait (one method); `script_exec.rs`, shared by all three runners.
- `JobStepRepo::fail_or_retry`; `JobRepo::settle`.
- **Refuted:** `CreationMode` is not scattered — matched at three points inside one 220-line window (`job_creator.rs:231,292,454`).
- **Considered and rejected:** the scheduler / recovery / event_source loops repeat an identical `AliveGuard` + `is_leader()` + `select!{sleep, cancelled}` shape, but at ~15 lines each, extracting it concentrates almost nothing.
