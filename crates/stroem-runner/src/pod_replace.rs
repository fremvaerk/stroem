//! Creating a step's pod when an earlier attempt of the step may have left one.
//!
//! A worker deletes its own pods, so the pod of a dead worker stays: it keeps
//! its name and may still write the data the retry is about to write. Before a
//! retry creates its pod it deletes the earlier attempts' pods and waits until
//! they are gone (spec 2026-12-28-pod-retry-name-conflict-design.md).

use crate::traits::StepClaim;
use anyhow::{anyhow, bail, Result};
use k8s_openapi::api::core::v1::{Pod, PodSpec};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use kube::api::{Api, DeleteParams, ListParams, PostParams, Preconditions};
use std::collections::HashSet;
use std::future::Future;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// Label carrying the full job id; set after the manifest merge.
pub(crate) const JOB_ID_LABEL: &str = "stroem.io/job-id";
/// Annotation carrying the step's exact name. The `stroem.io/step` label only holds a
/// sanitized form (`step[0]` → `step-0`); annotation values have no character restrictions.
pub(crate) const STEP_NAME_ANNOTATION: &str = "stroem.io/step-name";
/// Annotation carrying the attempt; absent when the attempt is unknown.
pub(crate) const ATTEMPT_ANNOTATION: &str = "stroem.io/attempt";

/// Bounds of the wait for an earlier attempt's pod.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ReplaceTiming {
    pub poll: Duration,
    /// How long to wait for the pods to be gone ...
    pub gone_timeout: Duration,
    /// ... or a pod's own grace period plus this, when that is longer.
    pub grace_margin: Duration,
    /// Limit of one API call; an expired call counts as a transient error.
    pub call_timeout: Duration,
}

impl Default for ReplaceTiming {
    fn default() -> Self {
        Self {
            poll: Duration::from_secs(2),
            gone_timeout: Duration::from_secs(300),
            grace_margin: Duration::from_secs(60),
            call_timeout: Duration::from_secs(30),
        }
    }
}

enum Relation {
    /// Another job's or another step's pod.
    Foreign,
    /// An earlier attempt of this step: may be deleted.
    Superseded,
    /// This step, but not provably an earlier attempt: must be kept.
    NotOlder(String),
}

/// Record the claim on the pod. Called after the manifest merge, so that no
/// override can change what [`relation`] relies on.
pub(crate) fn stamp_identity(pod: &mut Pod, claim: &StepClaim) {
    pod.metadata
        .labels
        .get_or_insert_default()
        .insert(JOB_ID_LABEL.to_string(), claim.job_id.clone());
    let annotations = pod.metadata.annotations.get_or_insert_default();
    annotations.insert(STEP_NAME_ANNOTATION.to_string(), claim.step_name.clone());
    match claim.attempt {
        Some(n) => annotations.insert(ATTEMPT_ANNOTATION.to_string(), n.to_string()),
        None => annotations.remove(ATTEMPT_ANNOTATION),
    };
}

/// Names and the sanitized step label prove nothing (`a_b` / `a-b`): only
/// the full job id and the exact step name do.
fn relation(claim: &StepClaim, meta: &ObjectMeta) -> Relation {
    let label = meta.labels.as_ref().and_then(|l| l.get(JOB_ID_LABEL));
    let annotation = |key| meta.annotations.as_ref().and_then(|a| a.get(key));
    if label != Some(&claim.job_id) || annotation(STEP_NAME_ANNOTATION) != Some(&claim.step_name) {
        return Relation::Foreign;
    }
    let theirs = annotation(ATTEMPT_ANNOTATION);
    let superseded = match (claim.attempt, theirs) {
        // Nothing can precede the first attempt.
        (Some(0), _) => false,
        (Some(mine), Some(theirs)) => theirs.parse::<u32>().is_ok_and(|t| t < mine),
        // No attempt recorded: an older worker's or older server's pod.
        (Some(_), None) | (None, None) => true,
        // Unknown against a numbered attempt: cannot prove which is newer.
        (None, Some(_)) => false,
    };
    if superseded {
        return Relation::Superseded;
    }
    let show = |a: Option<String>| a.unwrap_or_else(|| "unknown".to_string());
    Relation::NotOlder(format!(
        "pod '{}' of step '{}' already exists and does not belong to an earlier attempt \
             (its attempt: {}, this attempt: {}); it was not deleted",
        name_of(meta),
        claim.step_name,
        show(theirs.cloned()),
        show(claim.attempt.map(|n| n.to_string())),
    ))
}

/// Where to look for an earlier attempt's pod.
#[derive(Clone, Copy)]
enum Search<'a> {
    /// Every pod of the job; pods of other steps are skipped.
    Job,
    /// The pod that holds the name we need; another step's pod is an error.
    Name(&'a str),
}

pub(crate) enum Created {
    Pod(Box<Pod>),
    Cancelled,
}

/// Why a wait or a call ended without a result.
enum Stop {
    Cancelled,
    Failed(anyhow::Error),
}

impl From<anyhow::Error> for Stop {
    fn from(e: anyhow::Error) -> Self {
        Stop::Failed(e)
    }
}

/// Answer of an API call that did not end the replacement.
enum Reply<T> {
    Ok(T),
    /// 404, or 409 on a delete: the object with this UID is not there.
    Gone,
    /// Transport error, timeout, 429 or 5xx: ask again until the limit.
    Transient(anyhow::Error),
}

fn name_of(meta: &ObjectMeta) -> &str {
    meta.name.as_deref().unwrap_or("?")
}

/// Delete parameters that match only this pod by its UID, so that a pod
/// created later under the same name is never deleted by mistake.
///
/// With a grace period of 0 (a manifest can set it) the API server drops the
/// object without asking the node, where the container may still write: ask for
/// 1 s instead, so that "gone" always means that the container stopped.
pub(crate) fn delete_only(uid: Option<&str>, spec: Option<&PodSpec>) -> DeleteParams {
    let grace = spec.and_then(|s| s.termination_grace_period_seconds);
    DeleteParams {
        grace_period_seconds: (grace == Some(0)).then_some(1),
        preconditions: uid.map(|uid| Preconditions {
            uid: Some(uid.to_string()),
            resource_version: None,
        }),
        ..DeleteParams::default()
    }
}

/// Create `pod`, first deleting the pods of earlier attempts of the same step
/// and waiting until they are gone.
///
/// Fails without creating anything when such a pod does not go away in time,
/// or when a pod that must be kept is in the way.
pub(crate) async fn create_pod(
    pods: &Api<Pod>,
    pod: &Pod,
    claim: Option<&StepClaim>,
    timing: ReplaceTiming,
    cancel: &CancellationToken,
    log: &(dyn Fn(String) + Send + Sync),
) -> Result<Created> {
    let replacer = Replacer {
        pods,
        claim,
        timing,
        cancel,
        log,
        started: Instant::now(),
    };
    match replacer.run(pod).await {
        Ok(created) => Ok(Created::Pod(Box::new(created))),
        Err(Stop::Cancelled) => Ok(Created::Cancelled),
        Err(Stop::Failed(e)) => Err(e),
    }
}

struct Replacer<'a> {
    pods: &'a Api<Pod>,
    claim: Option<&'a StepClaim>,
    timing: ReplaceTiming,
    cancel: &'a CancellationToken,
    log: &'a (dyn Fn(String) + Send + Sync),
    started: Instant,
}

impl Replacer<'_> {
    async fn run(&self, pod: &Pod) -> Result<Pod, Stop> {
        // The first attempt has no predecessor, and an unknown attempt always
        // uses the first attempt's name: both rely on the 409 below.
        if let Some(claim) = self.claim {
            if claim.attempt.is_some_and(|n| n > 0) {
                self.clear(claim, Search::Job).await?;
            }
        }
        let name = name_of(&pod.metadata);
        let mut retried = false;
        loop {
            if self.cancel.is_cancelled() {
                return Err(Stop::Cancelled);
            }
            // Not raced against the cancellation: a dropped create can still
            // have created the pod.
            let error = match self.pods.create(&PostParams::default(), pod).await {
                Ok(created) => return Ok(created),
                Err(e) => e,
            };
            let name_taken = matches!(&error, kube::Error::Api(s) if s.is_already_exists());
            let expired = retried && self.started.elapsed() >= self.timing.gone_timeout;
            match self.claim {
                Some(claim) if name_taken && !expired => {
                    self.clear(claim, Search::Name(name)).await?;
                }
                _ => {
                    return Err(anyhow::Error::from(error)
                        .context("Failed to create pod")
                        .into())
                }
            }
            if retried {
                self.pause().await?;
            }
            retried = true;
        }
    }

    /// Delete the superseded pods `search` finds; return once it finds none.
    async fn clear(&self, claim: &StepClaim, search: Search<'_>) -> Result<(), Stop> {
        let mut limit = self.timing.gone_timeout;
        let mut announced = HashSet::new();
        loop {
            let last = match self.find(search).await? {
                Reply::Ok(found) => {
                    let superseded = select_superseded(claim, search, found)?;
                    if superseded.is_empty() {
                        return Ok(());
                    }
                    let mut last = anyhow!("the pod is still terminating");
                    for meta in &superseded {
                        if let Some(grace) = meta.deletion_grace_period_seconds {
                            let grace = Duration::from_secs(u64::try_from(grace).unwrap_or(0));
                            limit = limit.max(grace.saturating_add(self.timing.grace_margin));
                        }
                        if announced.insert(meta.uid.clone()) {
                            (self.log)(format!(
                                "Pod {} of an earlier attempt still exists: deleting it and \
                                 waiting until it is gone",
                                name_of(meta)
                            ));
                        }
                        if meta.deletion_timestamp.is_none() {
                            if let Reply::Transient(e) = self.delete(meta).await? {
                                last = e;
                            }
                        }
                    }
                    last
                }
                Reply::Gone => return Ok(()),
                Reply::Transient(e) => e,
            };
            if self.started.elapsed() >= limit {
                return Err(last
                    .context(format!(
                        "The pod of an earlier attempt of step '{}' was not gone after {}s; \
                         no new pod was created, because both could run at the same time",
                        claim.step_name,
                        self.started.elapsed().as_secs()
                    ))
                    .into());
            }
            self.pause().await?;
        }
    }

    async fn find(&self, search: Search<'_>) -> Result<Reply<Vec<ObjectMeta>>, Stop> {
        match search {
            Search::Job => {
                let job_id = self.claim.map_or("", |i| i.job_id.as_str());
                let params = ListParams::default().labels(&format!("{JOB_ID_LABEL}={job_id}"));
                let what = "Failed to list the pods of earlier attempts (needs the `list` \
                            permission on pods)";
                let reply = self.call(what, self.pods.list_metadata(&params)).await?;
                Ok(match reply {
                    Reply::Ok(list) => {
                        Reply::Ok(list.items.into_iter().map(|p| p.metadata).collect())
                    }
                    // A 404 here is not "no pods": the namespace is missing.
                    Reply::Gone => return Err(anyhow!(what).into()),
                    Reply::Transient(e) => Reply::Transient(e),
                })
            }
            Search::Name(name) => {
                let what = "Failed to read the pod that holds the name";
                let reply = self.call(what, self.pods.get_metadata(name)).await?;
                Ok(match reply {
                    Reply::Ok(pod) => Reply::Ok(vec![pod.metadata]),
                    Reply::Gone => Reply::Gone,
                    Reply::Transient(e) => Reply::Transient(e),
                })
            }
        }
    }

    async fn delete(&self, meta: &ObjectMeta) -> Result<Reply<()>, Stop> {
        let (Some(name), Some(uid)) = (meta.name.as_deref(), meta.uid.as_deref()) else {
            return Err(anyhow!("a pod of an earlier attempt has no name or UID").into());
        };
        let what = "Failed to read the pod of an earlier attempt";
        let pod = match self.call(what, self.pods.get(name)).await? {
            Reply::Ok(pod) => pod,
            Reply::Gone => return Ok(Reply::Gone),
            Reply::Transient(e) => return Ok(Reply::Transient(e)),
        };
        let params = delete_only(Some(uid), pod.spec.as_ref());
        tracing::info!("Deleting pod {name} ({uid}) of an earlier attempt");
        let reply = self
            .call(
                "Failed to delete the pod of an earlier attempt",
                self.pods.delete(name, &params),
            )
            .await?;
        Ok(match reply {
            Reply::Ok(_) => Reply::Ok(()),
            Reply::Gone => Reply::Gone,
            Reply::Transient(e) => Reply::Transient(e),
        })
    }

    /// One API call, bounded and cancellable. A 4xx that asking again cannot
    /// change (403) ends the replacement.
    async fn call<T>(
        &self,
        what: &'static str,
        call: impl Future<Output = kube::Result<T>>,
    ) -> Result<Reply<T>, Stop> {
        let result = tokio::select! {
            biased;
            () = self.cancel.cancelled() => return Err(Stop::Cancelled),
            result = tokio::time::timeout(self.timing.call_timeout, call) => result,
        };
        let error = match result {
            Ok(Ok(value)) => return Ok(Reply::Ok(value)),
            Ok(Err(e)) => e,
            Err(_) => return Ok(Reply::Transient(anyhow!("{what}: no answer in time"))),
        };
        match &error {
            kube::Error::Api(s) if s.is_not_found() || s.is_conflict() => Ok(Reply::Gone),
            kube::Error::Api(s) if (400..500).contains(&s.code) && s.code != 429 => {
                Err(anyhow::Error::from(error).context(what).into())
            }
            _ => {
                tracing::warn!("{what}: {error:#}");
                Ok(Reply::Transient(anyhow::Error::from(error).context(what)))
            }
        }
    }

    async fn pause(&self) -> Result<(), Stop> {
        tokio::select! {
            biased;
            () = self.cancel.cancelled() => Err(Stop::Cancelled),
            () = tokio::time::sleep(self.timing.poll) => Ok(()),
        }
    }
}

/// The pods among `found` that may be deleted; an error when one is in the
/// way and must be kept.
fn select_superseded(
    claim: &StepClaim,
    search: Search<'_>,
    found: Vec<ObjectMeta>,
) -> Result<Vec<ObjectMeta>> {
    let mut superseded = Vec::new();
    for meta in found {
        match relation(claim, &meta) {
            Relation::Superseded => superseded.push(meta),
            Relation::NotOlder(why) => bail!(why),
            Relation::Foreign => {
                if let Search::Name(name) = search {
                    bail!(
                        "Failed to create pod: the name '{name}' is already used by a pod that \
                         does not belong to step '{}' of this job; it was not deleted",
                        claim.step_name
                    );
                }
            }
        }
    }
    Ok(superseded)
}

#[cfg(test)]
mod tests;
