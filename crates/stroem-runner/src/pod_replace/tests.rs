use super::*;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const JOB: &str = "d9f79f72-9000-4a89-a204-d134606fb2d4";

/// How the fake API server treats a delete.
#[derive(Clone, Copy)]
enum Deletion {
    /// The pod is gone after this many further reads.
    AfterReads(u32),
    Never,
}

struct FakeState {
    pods: Vec<Value>,
    deletion: Deletion,
    /// Reads left until terminating pods disappear.
    reads_left: Option<u32>,
    /// Status codes answered to the next list calls.
    list_errors: Vec<u16>,
    /// `METHOD name` of every write, in order, with the delete's UID.
    writes: Vec<String>,
    lists: u32,
}

/// An in-memory `pods` API: list by job label, get, create (409), delete (UID
/// precondition).
#[derive(Clone)]
struct FakeApi(Arc<Mutex<FakeState>>);

fn status(code: u16, reason: &str) -> ResponseTemplate {
    ResponseTemplate::new(code).set_body_json(json!({
        "kind": "Status", "apiVersion": "v1", "metadata": {}, "status": "Failure",
        "message": reason, "reason": reason, "code": code
    }))
}

impl Respond for FakeApi {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        let mut s = self.0.lock().unwrap();
        let name = req.url.path().split("/pods/").nth(1).map(str::to_string);
        let find =
            |s: &FakeState, name: &str| s.pods.iter().position(|p| p["metadata"]["name"] == name);
        if req.method.as_str() == "GET" {
            if let Some(n) = s.reads_left {
                if n == 0 {
                    s.pods
                        .retain(|p| p["metadata"].get("deletionTimestamp").is_none());
                    s.reads_left = None;
                } else {
                    s.reads_left = Some(n - 1);
                }
            }
        }
        match (req.method.as_str(), name) {
            ("GET", None) => {
                s.lists += 1;
                if let Some(code) = s.list_errors.pop() {
                    return status(code, "Injected");
                }
                let selector = req
                    .url
                    .query_pairs()
                    .find(|(k, _)| k == "labelSelector")
                    .expect("the list must have a selector")
                    .1
                    .into_owned();
                let (key, value) = selector.split_once('=').unwrap();
                let items: Vec<_> = s
                    .pods
                    .iter()
                    .filter(|p| p["metadata"]["labels"][key] == value)
                    .cloned()
                    .collect();
                ResponseTemplate::new(200).set_body_json(json!({
                    "kind": "PartialObjectMetadataList", "apiVersion": "meta.k8s.io/v1",
                    "metadata": {}, "items": items
                }))
            }
            ("GET", Some(name)) => match find(&s, &name) {
                Some(i) => ResponseTemplate::new(200).set_body_json(&s.pods[i]),
                None => status(404, "NotFound"),
            },
            ("POST", _) => {
                let mut pod: Value = req.body_json().unwrap();
                let name = pod["metadata"]["name"].as_str().unwrap().to_string();
                if find(&s, &name).is_some() {
                    return status(409, "AlreadyExists");
                }
                s.writes.push(format!("POST {name}"));
                pod["metadata"]["uid"] = json!("new");
                s.pods.push(pod.clone());
                ResponseTemplate::new(201).set_body_json(pod)
            }
            ("DELETE", Some(name)) => {
                let body: Value = req.body_json().unwrap();
                let uid = body["preconditions"]["uid"].as_str().unwrap_or("-");
                let grace = body.get("gracePeriodSeconds").and_then(Value::as_i64);
                assert_ne!(grace, Some(0), "a pod must never be deleted by force");
                s.writes.push(format!("DELETE {name} {uid}"));
                let Some(i) = find(&s, &name) else {
                    return status(404, "NotFound");
                };
                if s.pods[i]["metadata"]["uid"] != uid {
                    return status(409, "Conflict");
                }
                if s.pods[i]["spec"]["terminationGracePeriodSeconds"] == 0 && grace.is_none() {
                    panic!("the pod's own grace period of 0 forces the delete");
                }
                s.pods[i]["metadata"]["deletionTimestamp"] = json!("2026-12-28T02:15:02Z");
                s.pods[i]["metadata"]["deletionGracePeriodSeconds"] = json!(0);
                if let Deletion::AfterReads(n) = s.deletion {
                    s.reads_left = Some(n);
                }
                ResponseTemplate::new(200).set_body_json(&s.pods[i])
            }
            other => panic!("unexpected request {other:?}"),
        }
    }
}

struct Fixture {
    _server: MockServer,
    api: FakeApi,
    pods: Api<Pod>,
    log: Arc<Mutex<Vec<String>>>,
}

fn pod(name: &str, job: &str, step: &str, attempt: Option<u32>) -> Value {
    let mut p = json!({
        "apiVersion": "v1", "kind": "Pod",
        "metadata": {
            "name": name, "uid": format!("uid-{name}"),
            "labels": { JOB_ID_LABEL: job }, "annotations": { STEP_NAME_ANNOTATION: step }
        },
        "status": { "phase": "Running" }
    });
    if let Some(n) = attempt {
        p["metadata"]["annotations"][ATTEMPT_ANNOTATION] = json!(n.to_string());
    }
    p
}

async fn fixture(pods: Vec<Value>, deletion: Deletion) -> Fixture {
    let api = FakeApi(Arc::new(Mutex::new(FakeState {
        pods,
        deletion,
        reads_left: None,
        list_errors: Vec::new(),
        writes: Vec::new(),
        lists: 0,
    })));
    let server = MockServer::start().await;
    Mock::given(wiremock::matchers::any())
        .respond_with(api.clone())
        .mount(&server)
        .await;
    // A workspace build enables two rustls providers, so none is the default;
    // the worker's `main` picks ring the same way.
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut config = kube::Config::new(server.uri().parse().unwrap());
    config.default_retry = false;
    let client = kube::Client::try_from(config).unwrap();
    Fixture {
        _server: server,
        api,
        pods: Api::namespaced(client, "jobs"),
        log: Arc::default(),
    }
}

fn timing() -> ReplaceTiming {
    ReplaceTiming {
        poll: Duration::from_millis(5),
        gone_timeout: Duration::from_secs(20),
        grace_margin: Duration::ZERO,
        call_timeout: Duration::from_secs(5),
    }
}

impl Fixture {
    async fn create_with(
        &self,
        name: &str,
        step: &str,
        attempt: Option<u32>,
        timing: ReplaceTiming,
        cancel: &CancellationToken,
    ) -> Result<Created> {
        let claim = StepClaim {
            job_id: JOB.to_string(),
            step_name: step.to_string(),
            attempt,
        };
        let mut new = Pod::default();
        new.metadata.name = Some(name.to_string());
        stamp_identity(&mut new, &claim);
        let log = self.log.clone();
        create_pod(
            &self.pods,
            &new,
            Some(&claim),
            timing,
            cancel,
            &move |line| log.lock().unwrap().push(line),
        )
        .await
    }

    async fn create(&self, name: &str, step: &str, attempt: Option<u32>) -> Result<Created> {
        self.create_with(name, step, attempt, timing(), &CancellationToken::new())
            .await
    }

    fn writes(&self) -> Vec<String> {
        self.api.0.lock().unwrap().writes.clone()
    }

    fn lists(&self) -> u32 {
        self.api.0.lock().unwrap().lists
    }
}

fn error(result: Result<Created>) -> String {
    match result {
        Ok(_) => panic!("expected an error"),
        Err(e) => format!("{e:#}"),
    }
}

#[tokio::test]
async fn first_attempt_creates_without_a_list() {
    let f = fixture(vec![], Deletion::Never).await;
    let Created::Pod(created) = f.create("p", "s", Some(0)).await.unwrap() else {
        panic!("cancelled");
    };
    assert_eq!(created.metadata.uid.as_deref(), Some("new"));
    assert_eq!(f.lists(), 0);
}

/// The prod case: the dead worker's pod still runs when the retry starts.
#[tokio::test]
async fn retry_deletes_the_running_pod_and_waits_until_it_is_gone() {
    let f = fixture(vec![pod("old", JOB, "s", Some(0))], Deletion::AfterReads(4)).await;
    f.create("new", "s", Some(1)).await.unwrap();
    assert_eq!(f.writes(), ["DELETE old uid-old", "POST new"]);
    assert!(f.lists() >= 5, "created before the pod was gone");
    let log = f.log.lock().unwrap();
    assert_eq!(log.len(), 1, "{log:?}");
}

#[tokio::test]
async fn retry_replaces_an_unnumbered_pod_of_an_older_worker() {
    let f = fixture(vec![pod("old", JOB, "s", None)], Deletion::AfterReads(0)).await;
    f.create("new", "s", Some(1)).await.unwrap();
    assert_eq!(f.writes(), ["DELETE old uid-old", "POST new"]);
}

/// An older server sends no attempt, so the retry wants the same name.
#[tokio::test]
async fn unknown_attempt_replaces_the_pod_on_a_name_conflict() {
    let f = fixture(vec![pod("p", JOB, "s", None)], Deletion::AfterReads(3)).await;
    f.create("p", "s", None).await.unwrap();
    assert_eq!(f.writes(), ["DELETE p uid-p", "POST p"]);
    assert_eq!(f.lists(), 0);
}

#[tokio::test]
async fn unknown_attempt_keeps_a_numbered_pod() {
    let f = fixture(vec![pod("p", JOB, "s", Some(0))], Deletion::AfterReads(0)).await;
    let e = error(f.create("p", "s", None).await);
    assert!(e.contains("was not deleted"), "{e}");
    assert!(f.writes().is_empty());
}

#[tokio::test]
async fn pods_that_do_not_go_away_fail_the_step_without_a_second_writer() {
    let f = fixture(vec![pod("old", JOB, "s", Some(0))], Deletion::Never).await;
    let short = ReplaceTiming {
        gone_timeout: Duration::from_millis(50),
        ..timing()
    };
    let e = error(
        f.create_with("new", "s", Some(1), short, &CancellationToken::new())
            .await,
    );
    assert!(e.contains("was not gone after"), "{e}");
    assert_eq!(
        f.writes(),
        ["DELETE old uid-old"],
        "deleted once, no create"
    );
}

#[tokio::test]
async fn a_long_grace_period_extends_the_wait() {
    let mut old = pod("old", JOB, "s", Some(0));
    old["metadata"]["deletionTimestamp"] = json!("2026-12-28T02:15:02Z");
    old["metadata"]["deletionGracePeriodSeconds"] = json!(20);
    let f = fixture(vec![old], Deletion::Never).await;
    f.api.0.lock().unwrap().reads_left = Some(10);
    let short = ReplaceTiming {
        gone_timeout: Duration::from_millis(1),
        ..timing()
    };
    f.create_with("new", "s", Some(1), short, &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(f.writes(), ["POST new"], "already terminating: no delete");
}

#[tokio::test]
async fn a_pod_with_no_grace_period_is_not_deleted_by_force() {
    let mut old = pod("old", JOB, "s", Some(0));
    old["spec"] = json!({ "containers": [], "terminationGracePeriodSeconds": 0 });
    let f = fixture(vec![old], Deletion::AfterReads(2)).await;
    f.create("new", "s", Some(1)).await.unwrap();
    assert_eq!(f.writes(), ["DELETE old uid-old", "POST new"]);
}

/// The worker's own cleanup must not drop the object early either.
#[test]
fn an_own_delete_overrides_only_a_grace_period_of_zero() {
    for (own, sent) in [(None, None), (Some(0), Some(1)), (Some(600), None)] {
        let spec = PodSpec {
            termination_grace_period_seconds: own,
            ..PodSpec::default()
        };
        let params = delete_only(Some("uid"), Some(&spec));
        assert_eq!(params.grace_period_seconds, sent);
        assert_eq!(params.preconditions.unwrap().uid.as_deref(), Some("uid"));
    }
}

#[tokio::test]
async fn cancel_ends_the_wait() {
    let f = fixture(vec![pod("old", JOB, "s", Some(0))], Deletion::Never).await;
    let cancel = CancellationToken::new();
    let stop = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        stop.cancel();
    });
    let result = f
        .create_with("new", "s", Some(1), timing(), &cancel)
        .await
        .unwrap();
    assert!(matches!(result, Created::Cancelled));
    assert_eq!(f.writes(), ["DELETE old uid-old"]);
}

#[tokio::test]
async fn other_steps_and_other_jobs_are_never_deleted() {
    let f = fixture(
        vec![
            pod("neighbour", JOB, "a-b", Some(0)),
            pod("instance", JOB, "a_b[0]", Some(0)),
            pod("other-job", "d9f79f72-other", "a_b", Some(0)),
        ],
        Deletion::AfterReads(0),
    )
    .await;
    f.create("new", "a_b", Some(1)).await.unwrap();
    assert_eq!(f.writes(), ["POST new"]);
}

/// `a_b` and `a-b` sanitize to the same pod name.
#[tokio::test]
async fn a_neighbour_that_holds_the_name_is_kept() {
    for attempt in [None, Some(0), Some(1)] {
        let f = fixture(vec![pod("p", JOB, "a-b", None)], Deletion::AfterReads(0)).await;
        let e = error(f.create("p", "a_b", attempt).await);
        assert!(e.contains("does not belong to step 'a_b'"), "{e}");
        assert!(f.writes().is_empty());
    }
}

/// A stale worker must not remove the pod that replaced its own.
#[tokio::test]
async fn the_same_and_later_attempts_are_never_deleted() {
    for (theirs, mine) in [(2, 1), (1, 1), (1, 0), (0, 0)] {
        let f = fixture(
            vec![pod("p", JOB, "s", Some(theirs))],
            Deletion::AfterReads(0),
        )
        .await;
        let e = error(f.create("p", "s", Some(mine)).await);
        assert!(e.contains("was not deleted"), "{e}");
        assert!(f.writes().is_empty(), "attempt {mine} against {theirs}");
    }
}

#[tokio::test]
async fn a_forbidden_list_fails_at_once_and_creates_nothing() {
    let f = fixture(vec![], Deletion::Never).await;
    f.api.0.lock().unwrap().list_errors = vec![403];
    let e = error(f.create("new", "s", Some(1)).await);
    assert!(e.contains("`list` permission"), "{e}");
    assert!(f.writes().is_empty());
}

#[tokio::test]
async fn transient_list_errors_are_retried() {
    let f = fixture(vec![pod("old", JOB, "s", Some(0))], Deletion::AfterReads(0)).await;
    f.api.0.lock().unwrap().list_errors = vec![503, 429];
    f.create("new", "s", Some(1)).await.unwrap();
    assert_eq!(f.writes(), ["DELETE old uid-old", "POST new"]);
}

#[tokio::test]
async fn a_worker_reads_and_deletes_only_its_own_pod() {
    let f = fixture(vec![pod("p", JOB, "s", None)], Deletion::AfterReads(0)).await;
    let own = crate::kubernetes::get_own_pod(&f.pods, "p", Some("uid-p")).await;
    assert!(own.is_ok());
    let e = crate::kubernetes::get_own_pod(&f.pods, "p", Some("mine"))
        .await
        .unwrap_err();
    assert!(e.to_string().contains("was replaced"), "{e:#}");

    assert!(f
        .pods
        .delete("p", &delete_only(Some("mine"), None))
        .await
        .is_err());
    assert!(f
        .pods
        .get("p")
        .await
        .unwrap()
        .metadata
        .deletion_timestamp
        .is_none());
}
