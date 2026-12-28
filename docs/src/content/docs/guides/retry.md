---
title: Retry Mechanisms
description: Step-level and task-level retry with backoff strategies for handling transient failures
---

Strøm provides powerful retry mechanisms for handling transient failures. You can retry individual steps with configurable backoff, or retry entire tasks by creating new jobs. This guide covers both strategies and shows when to use each.

## Overview

Strøm has two retry layers:

1. **Step-level retry**: Retries a failed step in-place, with optional backoff between attempts
2. **Task-level retry**: Retries the entire task by creating a new job when the task fails

Both can use **fixed** or **exponential** backoff, with optional **jitter** to prevent thundering herd.

Step-level retry on a `type: task` step re-runs the step with a new child job. See [Retry + task actions](#retry--task-actions).

## Step-Level Retry

Step-level retry retries a single step without re-running dependencies. The step is reset and allows a worker to claim and re-execute it. This is fast and focused, ideal for transient failures.

### Basic syntax

```yaml
tasks:
  main:
    flow:
      fetch:
        action: fetch-data
        retry:
          max_attempts: 3
          delay: "30s"
          backoff: fixed
```

`max_attempts` counts executions including the first; `max_attempts: 1` disables retry for that step.

**Behavior:**
- Attempt 1: Step runs and fails
- Wait 30s
- Attempt 2: Step resets and a worker claims it again
- If Attempt 2 fails, wait 30s again
- Attempt 3: Final attempt
- If all 3 fail, the step fails and downstream steps are skipped

### Backoff strategies

#### Fixed backoff (default)

Same delay between all retry attempts:

```yaml
retry:
  delay: "30s"
  backoff: fixed
```

Use when: Failures are truly transient and waiting a fixed time is sufficient (e.g., temporary network blip).

#### Exponential backoff

Delay doubles after each failure, up to a 64x cap:

```yaml
retry:
  delay: "5s"
  backoff: exponential
```

Delays: 5s, 10s, 20s, 40s, 80s (capped at 320s), 320s, ...

Use when: You expect increasing wait times help (e.g., service warming up, queue draining).

#### Jitter

Add 0–25% random variance to smooth out synchronized retries across many concurrent steps:

```yaml
retry:
  delay: "10s"
  backoff: exponential
  jitter: true
```

With jitter, each delay varies randomly:
- Nominal 10s → actual 7.5s–12.5s
- Nominal 20s → actual 15s–25s

Use when: Running many tasks in parallel (prevents thundering herd at retry windows).

### Example: Unreliable API calls

```yaml
actions:
  call-external-api:
    type: script
    script: |
      curl -f https://api.example.com/data || exit 1
      echo 'OUTPUT: {"status": "success"}'

tasks:
  fetch-and-process:
    flow:
      fetch:
        action: call-external-api
        retry:
          max_attempts: 5
          delay: "10s"
          backoff: exponential
          jitter: true

      process:
        action: process-data
        depends_on: [fetch]
        input:
          data: "{{ fetch.output }}"
```

The `fetch` step will retry up to 5 times with exponential backoff + jitter before failing the entire task.

### Step retry vs. action defaults

Actions can define default retry config, overridable per step:

```yaml
actions:
  unstable-task:
    type: script
    script: "flaky-operation"
    retry:
      max_attempts: 2

tasks:
  main:
    flow:
      step1:
        action: unstable-task
        # Uses action default: 2 max_attempts

      step2:
        action: unstable-task
        retry:
          max_attempts: 5  # Overrides action default
```

**Resolution:** Step-level retry takes precedence. If a step doesn't specify retry, it inherits from the action.

## Task-Level Retry

Task-level retry retries the **entire task** by creating a new job when the task fails. All steps restart from the beginning.

### Basic syntax

```yaml
tasks:
  deploy:
    retry:
      max_attempts: 2
      delay: "60s"
    flow:
      build:
        action: build-app
      test:
        action: run-tests
      deploy:
        action: deploy-app
```

**Behavior:**
- Original job fails (e.g., at `deploy` step)
- Wait 60s
- Server creates a **new job** with the same task and input, starting from `build`
- If new job fails, no further retries (max_attempts: 2 exhausted)
- `on_error` hooks fire only on final failure, not after each retry attempt

### Retry chain

Every retry job's `retry_of_job_id` points at the **first** job of the chain, and each failed attempt's `retry_job_id` points at the attempt that replaced it:

```
Job A (failed at deploy step)      retry_job_id → B
  └─ Job B (failed at test step)   retry_of_job_id → A, retry_job_id → C
      └─ Job C (success)           retry_of_job_id → A
```

In the UI, a retry job shows **retry of `<first job>`** under its title and its attempt number in the **Source** card; a failed attempt that was retried shows a **Retried** link to the next attempt. A job that you [restarted or re-ran](/guides/rerun-and-restart/#re-run) shows a **Later runs** card instead. If the first job has since been deleted by [retention](/operations/retention/), the pointer is cleared (`ON DELETE SET NULL`), and the next retry points at the attempt that just failed instead — not at the earliest attempt that still exists.

### When to use task retry

Use task-level retry when:
- Failures require starting from scratch (e.g., state cleanup)
- Dependencies need reloading (e.g., config refresh)
- Full job restart is acceptable (overhead is small)

Use step retry instead when:
- Failure is isolated to one step (don't restart everything)
- Each attempt is expensive (build steps, deployments)
- You want faster recovery

### Example: Deployment with state recovery

```yaml
tasks:
  deploy-service:
    retry:
      max_attempts: 2
      delay: "30s"
      backoff: exponential
    flow:
      check-health:
        action: check-service-health

      backup:
        action: backup-current-version
        depends_on: [check-health]

      deploy:
        action: deploy-new-version
        depends_on: [backup]

      verify:
        action: verify-deployment
        depends_on: [deploy]

    on_error:
      - action: notify-ops
        input:
          message: "Deploy failed after {{ hook.failed_steps | length }} step(s)"
```

If the deployment fails, the entire task retries — all steps run again with the latest version and state.

## Interactions with Other Features

### Retry + `continue_on_failure`

Step retry exhausts before anything else is decided — `continue_on_failure` and a dependent's `accept` are two separate questions about what happens once it has:

```yaml
flow:
  unstable:
    action: might-fail
    retry:
      max_attempts: 3
    continue_on_failure: true   # unstable's own failure doesn't fail the job

  next:
    action: next-step
    depends_on:
      - step: unstable
        accept: [completed, failed]   # runs even if all 3 retry attempts fail
```

If `unstable` exhausts retries and fails, `next` still runs because its own `depends_on` edge accepts `failed` — that's `next`'s decision, not `unstable`'s. `continue_on_failure` on `unstable` is unrelated to whether `next` runs; it only decides whether the exhausted failure fails the *job*.

### Retry + `for_each` loops

Loop instances inherit the step's retry config:

```yaml
flow:
  process-items:
    action: process
    for_each: ["item-a", "item-b", "item-c"]
    retry:
      max_attempts: 2
    input:
      item: "{{ each.item }}"

  # Each instance (process[0], process[1], process[2]) gets up to 2 attempts
```

If `process[1]` fails, it retries independently; `process[0]` and `process[2]` are unaffected.

### Retry + `when` conditions

Retry only applies if the step actually runs:

```yaml
flow:
  maybe-deploy:
    action: deploy
    when: "{{ input.deploy_now == true }}"
    retry:
      max_attempts: 3
    # If condition is false, step is skipped — no retry attempted
```

### Retry + timeouts

**Step timeout** applies per attempt. **Task timeout** applies to entire retry chain:

```yaml
tasks:
  main:
    timeout: 10m
    flow:
      slow-step:
        action: slow-operation
        timeout: 2m     # 2m per attempt
        retry:
          max_attempts: 3
          delay: "30s"
        # Possible timeline: 2m + 30s + 2m + 30s + 2m = 7m total
        # Well under 10m task timeout
```

If the task timeout is exceeded, all remaining retries are cancelled.

### Retry + hooks

Hooks fire **only on final failure** (after all retries exhausted), not after each retry attempt:

```yaml
tasks:
  main:
    flow:
      unstable:
        action: flaky-operation
        retry:
          max_attempts: 3

    on_error:
      - action: alert-ops
        # Fires only after all 3 attempts fail
```

On success (before exhausting retries), `on_success` hooks fire normally.

### Retry + pods

When a worker dies, the pod of its `runner: pod` or `type: pod` step can keep running. A retry of that step deletes the pod of the earlier attempt and waits until it is gone before it creates its own, so that two attempts do not write the same data at the same time. The step log shows which pod it waits for.

- The wait counts toward the step's `timeout`. It ends after 5 minutes, or after the pod's own `terminationGracePeriodSeconds` plus 1 minute when that is longer. If the pod is still there, the attempt fails and no new pod is created. A pod on a lost node stays until Kubernetes removes the node: choose a `delay` and `max_attempts` that cover this time.
- The worker needs the `list` permission on pods (the Helm chart grants it).
- One narrow case remains: a worker that lost its connection to the server just before it created its pod can create it after the retry has looked for old pods. Make a step safe to run twice if this would damage data.
- Workers that can claim the same pod steps must use the same cluster and namespace; a retry looks for the earlier pod only where its own worker creates pods.

This needs a release after v0.18.7 on every server replica and every worker. Upgrade the servers first, then all workers at once (with the Helm chart: `--set worker.strategy.type=Recreate`), when no pod step with `retry:` runs: while old and new workers run together, an old worker can start a retry beside a pod that still runs.

### Retry + cancellation

When a job is cancelled, its steps are not retried, whatever retry budget they have left. A step that a worker runs is stopped and ends `failed` (or `completed`, if it finished before the worker saw the cancellation). A running `type: task` step, a `type: task` step that waits for its next attempt, and the row of a running `for_each` step, end `cancelled`. This also applies to a child job that the server cancels when its parent `type: task` step times out or retries.

### Retry + task actions

`retry:` on a step whose action is `type: task` (on the step, or on the `type: task` action) re-runs the step with a **new child job** for each attempt. The step's attempt counter and Retry History work as for any other step, and the step's child job links show "attempt N" when the step has more than one child.

```yaml
actions:
  run-subtask:
    type: task
    task: subtask

tasks:
  parent:
    flow:
      spawn-child:
        action: run-subtask
        timeout: 30m            # per attempt
        retry:
          max_attempts: 3       # up to 3 child jobs
          delay: "1m"
```

**Steps from an older release.** Before this release, `retry:` on a `type: task` step had no effect. A step that an older release created never retries, also after the upgrade, and neither do the `for_each` instances expanded from such a step. For the upgrade itself, see [Recovery: Upgrade](/operations/recovery/#upgrade).

**Which failures retry:**

| What happens | Result |
|---|---|
| The child job of the current attempt ends `failed` | The step retries, while it has attempts left |
| The step `timeout` expires while the current child job still runs | The step retries, while it has attempts left. The server cancels the earlier child job |
| The child job ends `cancelled` (a user cancel of the child, or the child's own job `timeout:`) | The step ends `cancelled`, no retry. If the step `timeout` expires while the cancelled child job still stops (a worker step of it has not reported back yet), the step ends `failed` ("Step timed out") instead, also with no retry |
| The server cannot start the child job (an input render error, the nesting depth limit, a `ref:` that cannot load) | The step fails, no retry |
| The parent job is cancelled | No retry (see [Retry + cancellation](#retry--cancellation)) |

When the last attempt fails, `continue_on_failure` applies, as for any other step.

**Each attempt is a whole job.** Each child job runs the full flow of the child task again, from the start. A failed child job fires its own task-level `on_error` hooks, once per failed attempt. The parent's hooks fire only when the parent job ends. The child task's own task-level `retry:` has no effect while it runs as a child job: only a top-level job is retried at task level.

**Input of each attempt.** The server renders the step's `input` again for each attempt, from the step's input at job creation (a workspace edit after the job was created does not change it). The outputs of upstream steps and the job input are the same at each attempt; a secret, a connection or global state can have a new value. A `type: file` input can use any file attached to the parent job, and a template that selects between attached files is rendered again at each attempt. A pinned step (`ref:`) runs the same commit at every attempt.

**Timing.** The server starts the next attempt from a background loop that runs every [`recovery.sweep_interval_secs`](/operations/recovery/#configuration) (60 s by default), on the leader replica. A retry therefore starts up to one sweep interval later than its `delay` says, and later when the loop's pass before it takes long: the loop waits one full interval after each pass, and a pass can be long when many retries are due at the same time (it starts at most 50 jobs) or when an earlier job of the pass takes long to start its retry ([The retry loop](/operations/recovery/#the-retry-loop)).

**Overlap after a timeout.** When the step timeout expires, the server cancels the earlier child job. Worker steps of that child stop at their worker's next cancellation check, so the next attempt can start before they have stopped. A longer `delay` makes this less likely. Make the work of the child task safe to run twice.

**Limits.** For a `type: task` step, the server limits the retry budget to the validated range: at most 10 executions (`max_attempts: 10`), and `delay` at most 1 hour, also for an action-level `retry:` (which validation does not range-check). Every attempt is a job: a `for_each` over N `type: task` instances with `max_attempts: M` can create up to N × M child jobs. A job tree with more than 20 000 jobs has its content masked in the API and UI.

`for_each` over a `type: task` action: each instance retries its own child; the other instances are not affected.

A `type: task` action used directly as a hook (`on_error: - action: run-subtask`) creates a top-level job of the target task: the action's `retry:` does not apply, but the target task's own task-level `retry:` does.

#### Other ways to retry the work

Without `retry:` on the step and on its `type: task` action, the step fails on the first failure of its child job. If the step has a `timeout` and the timeout expires, the step fails and the server cancels the child job. These also retry the work:

- **Retry on the steps of the child task.** They retry in place, inside the child job.
- **Task-level retry on the top-level task.** When the child job fails, the `type: task` step fails. If the parent job then fails too (for example, the step has no `continue_on_failure: true`), the parent's task-level retry creates a new job of the parent task, and that job runs the `type: task` step again with a new child job. Task-level retry fires only when the job itself ends `failed`.

```yaml
tasks:
  parent:
    retry:
      max_attempts: 2           # retries the whole parent job, child included
    flow:
      spawn-child:
        action: run-subtask     # a type: task action

      next:
        action: next-step
        depends_on: [spawn-child]

  subtask:
    flow:
      work:
        action: do-something
        retry:
          max_attempts: 3       # retries this step inside the child job
```

If `work` fails 3 times, `subtask` fails, so `spawn-child` and `parent` fail, and `parent`'s task-level retry creates a new `parent` job. Both kinds also work together with `retry:` on the `type: task` step.

## Limits and Constraints

| Constraint | Limit | Notes |
|-----------|-------|-------|
| `max_attempts` | 1–10 | 1 = no retries (attempt once), 10 = max 9 retries |
| `delay` | 0–3600s (1h) | Can be `0s` for immediate retry, or `1h` for long waits |
| Exponential backoff cap | 64x initial delay | Prevents unbounded growth |
| Step timeout per attempt | Max 24h | Applies to each individual attempt |
| Task timeout (entire retry chain) | Max 7 days | Includes all retry attempts and delays |

## Best Practices

### 1. Use step retry for isolated transient failures

```yaml
retry:
  max_attempts: 3
  delay: "5s"
  backoff: exponential
```

Examples: network timeouts, temporary rate limiting, brief service unavailability.

### 2. Use task retry for cascading or state-dependent failures

```yaml
retry:
  max_attempts: 2
  delay: "60s"
```

Examples: deployment rollback needed, config reload required, full health check.

### 3. Add jitter for high concurrency

```yaml
retry:
  delay: "10s"
  backoff: exponential
  jitter: true  # Spreads out retry waves
```

### 4. Avoid excessive retries

Too many attempts waste time:

```yaml
# Good
retry:
  max_attempts: 3
  delay: "10s"

# Avoid
retry:
  max_attempts: 10  # Likely a sign of deeper issue
  delay: "1s"
```

### 5. Combine with logging for observability

Include details in actions so you can debug:

```yaml
actions:
  call-api:
    type: script
    script: |
      echo "Attempt with timeout..." >&2
      curl --max-time 5 https://api.example.com || {
        echo "Request failed, will retry" >&2
        exit 1
      }

tasks:
  main:
    flow:
      fetch:
        action: call-api
        retry:
          max_attempts: 3
          delay: "10s"
```

### 6. Monitor retry metrics

In the UI:
- View retry attempt count and history on step detail
- Check `retry_of_job_id` on task-retried jobs to trace failure chains
- Use server logs to identify patterns (e.g., if step fails on Attempt 1 every time, increase initial delay)

## Examples

### Example 1: Flaky external API

```yaml
actions:
  fetch-weather:
    type: script
    script: |
      curl -f "https://api.weather.example.com/forecast?lat=55&lon=12" || exit 1

tasks:
  get-forecast:
    input:
      city: { type: string }
    flow:
      weather:
        action: fetch-weather
        retry:
          max_attempts: 5
          delay: "5s"
          backoff: exponential
          jitter: true

      process:
        action: process-forecast
        depends_on: [weather]
        input:
          data: "{{ weather.output }}"
```

Calls the weather API with exponential backoff (5s, 10s, 20s, 40s, 80s) and jitter.

### Example 2: Database migration retry

```yaml
tasks:
  run-migration:
    retry:
      max_attempts: 2
      delay: "30s"
    flow:
      check-db:
        action: health-check-db

      migrate:
        action: run-sql-migration
        depends_on: [check-db]

      verify:
        action: verify-schema
        depends_on: [migrate]

    on_success:
      - action: notify-team
        input:
          message: "Migration {{ hook.task_name }} completed"

    on_error:
      - action: alert-dba
        input:
          message: "Migration failed: {{ hook.error_message }}"
```

Entire migration retries if any step fails, up to 2 total attempts.

### Example 3: Batch processing with step retries

```yaml
tasks:
  process-batch:
    input:
      items: { type: array }
    flow:
      fetch-items:
        action: get-items-from-db
        input:
          filter: "{{ input.filter }}"

      process:
        action: transform-item
        depends_on: [fetch-items]
        for_each: "{{ fetch_items.output.items | json_encode() }}"
        retry:
          max_attempts: 3
          delay: "10s"
          backoff: exponential
        continue_on_failure: true   # an exhausted item doesn't fail the job
        input:
          item: "{{ each.item }}"

      aggregate:
        action: combine-results
        depends_on:
          - step: process
            accept: [completed, failed]
        input:
          results: "{{ process.output }}"
```

Each item is processed with step retry. If any item exhausts its retries, the loop's placeholder rolls up `failed` regardless — `continue_on_failure` on `process` itself only decides whether that failure fails the *job*, not the rollup status. `aggregate`'s own `accept: [completed, failed]` is what lets it run and see the partial array, with `null` for any exhausted item; without it, an exhausted item would skip `aggregate` `unreachable` even with `continue_on_failure` set.

## Troubleshooting

### Steps keep retrying, slowing down the job

**Symptom:** A step retries repeatedly, causing the job to stall.

**Causes:**
- `max_attempts` too high (e.g., 10 with 30s delay = 5 minutes of retrying)
- `delay` too long or `backoff` too aggressive

**Fix:**
- Lower `max_attempts` to 2–3
- Use `fixed` backoff instead of exponential
- Investigate root cause — if failure is consistent, retries won't help

### Hooks fire on each retry attempt

**Symptom:** `on_error` hook fires multiple times during retries.

**Cause:** Misunderstanding — hooks only fire when the step/task is **terminal** (all retries exhausted).

**Verify:** Check hook logs; they should appear once, after the final attempt.

### Task retry creates orphaned jobs

**Symptom:** Retry chain breaks in the UI.

**Cause:** This shouldn't happen; `retry_of_job_id` foreign key ensures referential integrity.

**Fix:** Check logs for errors during retry creation. Contact support if the issue persists.

### Exponential backoff delays feel wrong

**Symptom:** Delays don't seem to match expected exponential growth.

**Cause:** Backoff is capped at 64x the initial delay. With `delay: 10s`, max is 640s (~11 min).

**Verify:** Check the step detail UI, which shows the delay before each retry.

---

See the [Workflow YAML reference](/reference/workflow-yaml/#retry) for complete field documentation.
