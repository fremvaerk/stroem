# Pod retry after a lost worker — design

Status: rev 1, 2026-12-28. Branch `fix/pod-retry-name-conflict`.

## 1. Problem

An in-place retry of a `runner: pod` / `type: pod` step cannot succeed after its worker died.

Evidence: prod v0.18.7, job `d9f79f72-…`, 2026-12-28. The worker's last heartbeat was 02:07:01; recovery failed its three steps at 02:10:02. `ml-prediction-master` (`max_retries` 2) was retried at 02:15:02 and 02:20:05 on another worker; both attempts failed in under 100 ms with 409 `AlreadyExists` for `stroem-d9f79f72-recalc-pipeline-ml-prediction-master`.

Cause: `KubeRunner::pod_name` depends on job, task and step only, and every `pods.delete` runs inside the owning worker's `execute()`. A dead worker deletes nothing, so its pod keeps the name — and may keep running and writing the same data as the retry.

Not known: why the worker died, and what the old pods did afterwards.

## 2. Design

### 2.1 The attempt number reaches the runner

The claim response carries `retry_attempt` (`job_step.retry_attempt`, 0 = first run). It is optional on both sides (`ClaimedStep.retry_attempt`, `RunConfig.attempt`): an old worker ignores it, and an old server leaves it `None` = **unknown**, which is not the same as 0. The CLI's local run passes `None`.

`retry_attempt` identifies one execution of a worker step: the only path that puts a step a worker *received* back to `ready` is `fail_or_retry`, which increments it. `release_claim` keeps it, but answers that claim with "no work". Agent steps are re-claimed at the same attempt and never reach a runner. Restart, re-run and task-level retry create new jobs.

### 2.2 Pod name

Attempts 0 and unknown keep today's name. Attempt n ≥ 1 appends `-r{n}-{hash8}` with `hash8 = fnv1a(job, task, step, n)`; the head is cut so that the whole name is ≤ 63 chars, so the attempt is never truncated away. The hash keeps `for_each` instances apart after the cut, and keeps attempt 1 of `x` apart from attempt 0 of a step literally named `x-r1`.

### 2.3 Identity stamps

Set after the manifest merge, so an override cannot change them:

- label `stroem.io/job-id` = full job id. New: today a manifest `metadata.labels` entry can replace it. The other labels stay overridable.
- annotation `stroem.io/step-name` = exact step name (exists today).
- annotation `stroem.io/attempt` = attempt; removed when the attempt is unknown.

A pod **belongs to this step** iff that label and that annotation are both equal. The name and the sanitized step label prove nothing (`a_b`/`a-b`, `x[0]`/`x-0`).

| Existing pod of this step | claimant attempt n ≥ 1 | claimant 0 | claimant unknown |
|---|---|---|---|
| attempt < n | delete | – | – |
| attempt ≥ n | fail, keep pod | fail, keep pod | – |
| annotated, any attempt | – | – | fail, keep pod |
| no attempt annotation (old worker / old server) | delete | fail, keep pod | delete |

"Fail" means: the step attempt fails with an error that names the pod and both attempts. Claimant 0 never replaces: nothing can precede it. An unknown claimant cannot prove it is newer than a numbered pod.

### 2.4 Before create

For attempt n ≥ 1: list pods by `stroem.io/job-id=<job>` in the pod's (possibly overridden) namespace, keep those of this step, apply the table, delete each one, poll until the list has none, then create. Attempts 0 and unknown skip the list (no extra API call or `list` permission on the normal path); they rely on § 2.5.

- Deletes carry a UID precondition; 404 and 409 on delete mean "look again".
- Never `gracePeriodSeconds: 0`: a forced delete removes the object while the container may still write (dead node). The wait is for the object to be **gone**.
- Bound: 300 s, or the pod's `deletionGracePeriodSeconds` + 60 s when that is longer. On expiry the attempt fails; nothing is created. The pod keeps its deletion timestamp, so a later attempt usually succeeds. The wait counts toward the step `timeout`.
- Cancellation ends the wait at once ("Job cancelled").
- Transient API errors (transport, 429, 5xx, a call over 30 s) are retried until the bound. Other 4xx (403 without `list`) fail at once, fail closed.
- One log line per replaced pod goes to the step log.

### 2.5 409 on create

`AlreadyExists` → GET the pod by name. Gone → create again. Not this step's pod → fail (sanitized-name neighbour, today's behaviour with a clearer error). This step's → table § 2.3, delete, wait, create again. Same bound as § 2.4, one deadline for both. This covers old servers and pods of old workers.

Without a job id or step name in the environment (never from the worker) nothing is listed or deleted; a 409 fails as today.

### 2.6 A worker touches only its own pod

`execute` keeps the UID from the create response. All four delete sites send it as a precondition. Both status polls fail with "was replaced by another pod" when the name now has another UID: with an old server two attempts share a name, and a stale worker would otherwise adopt the new attempt's result.

### 2.7 A stale worker's late reports

A partitioned worker can be alive when its step is retried. `complete_step` and `start_step` have no guard today: a late complete settles whatever attempt is current. § 2.4 makes this worse if left alone: deleting the stale worker's pod makes it report "pod not found" within 2 s, which would fail the new attempt.

Fence (small, so in scope; a separate commit): the worker sends `retry_attempt` with `start` and `complete`, optional on both sides.

- `complete` with an attempt ≠ the row's: nothing is written, no orchestration; 200 `{"status":"stale"}`. The comparison is in the same statement / locked transaction as the write.
- `start` with an attempt ≠ the row's: 409. The worker already treats a failed start as fatal for the step, so it creates no pod.
- No attempt in the request (old worker): as today.

A row at the same attempt is written as today, whatever its status.

Logs are append-only: late lines interleave, they overwrite nothing.

## 3. Rollout

No migration. Order: all server replicas, then the workers. Any mix works no worse than today; the full guarantee needs both. With an old server the unsuffixed name + § 2.5 still lets a retry replace an old worker's pod.

## 4. Known limits (TODO.md)

- Late `start`/`complete` from an old worker are not fenced. State snapshot, artifact and agent endpoints are not fenced for any worker; a stale worker whose pod was deleted uploads none of these (its run is an error), one whose pod finished just before can.
- A stale worker that passed `start` just before the retry and has not created its pod yet creates it after the retry's list. The window is the state download and one API call.
- Pods on a dead node stay `Terminating` until Kubernetes removes the node; the attempt then fails after the bound. Use `retry.delay` / more attempts.
- A pod created by an older worker whose manifest replaced `stroem.io/job-id` is not found.
- A manifest that renders another `metadata.namespace` per attempt hides the older pod.
- The pod of a step with no retry left still outlives its worker (existing TODO).

Out of scope: adopting a live pod. DockerRunner has no name conflict (the daemon names containers), but an orphaned container also survives its worker; recorded only.

## 5. Tests

wiremock API server against the create function (`Api<Pod>`, timing passed in): 409 on retry; old pod still running; slow delete; timeout creates nothing; cancel in the wait; neighbours and other jobs never deleted; newer attempt never deleted; UID precondition; 403 list; transient list error; missing attempt. Names: length, `for_each`, attempt, `x-r1`. Stamps survive the merge. DB/server: stale start/complete at another attempt write nothing; missing attempt works as today. Worker: attempt parsed, absent, and sent.
