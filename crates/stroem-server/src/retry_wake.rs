//! The retry wake-up of `type: task` steps (task step retry spec 2026-12-09
//! § 4.6): the only code that creates a retry child.
//!
//! The task dispatch pass creates a child for a row at `retry_attempt > 0`
//! only inside a retry-wake [`scope`]; every other `advance` leaves such a
//! row `ready` for the retry loop. The scope is a tokio task-local, so work
//! spawned on another task leaves it (fail-safe: the row waits for the next
//! tick). It carries the loop's heartbeat: every per-row loop that an
//! `advance` runs calls [`beat`], a no-op outside the scope.

use std::future::Future;
use std::sync::Arc;

use crate::state::Heartbeat;

tokio::task_local! {
    static RETRY_WAKE: Arc<Heartbeat>;
}

/// Run `f` inside the retry-wake scope, beating `beat` at each unit of
/// progress that `f` reports through [`beat`].
pub async fn scope<F: Future>(beat: Arc<Heartbeat>, f: F) -> F::Output {
    RETRY_WAKE.scope(beat, f).await
}

/// Whether the current task runs inside a retry-wake [`scope`].
pub fn in_scope() -> bool {
    RETRY_WAKE.try_with(|_| ()).is_ok()
}

/// One unit of progress inside the scope; a no-op outside it.
pub fn beat() {
    let _ = RETRY_WAKE.try_with(|hb| hb.beat());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_scope_is_seen_inside_and_beats_only_there() {
        assert!(!in_scope());
        beat(); // a no-op outside the scope
        let hb = Arc::new(Heartbeat::default());
        scope(Arc::clone(&hb), async {
            assert!(in_scope());
            beat();
        })
        .await;
        assert!(
            hb.age().is_some(),
            "a beat inside the scope reaches the heartbeat"
        );
        assert!(!in_scope());
        // Work spawned on another task leaves the scope.
        let inner = scope(Arc::new(Heartbeat::default()), async {
            tokio::spawn(async { in_scope() }).await.unwrap()
        })
        .await;
        assert!(!inner);
    }
}
