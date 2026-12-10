//! `STATE:` / `GLOBAL_STATE:` stdout lines, collected as the runner produces
//! them.
//!
//! The step's log callback feeds every line here when it arrives, before the
//! log pusher can drain it from the log buffer, so a state line counts however
//! early in the step it is printed. Only the merged objects are kept, never the
//! lines: memory grows with the number of distinct top-level keys, not with the
//! number of state lines.

use serde_json::{Map, Value};
use std::sync::{Arc, Mutex};
use stroem_runner::LogStream;

/// The merged `STATE:` and `GLOBAL_STATE:` objects of one step.
#[derive(Debug, Default)]
pub struct StateLines {
    state: Map<String, Value>,
    global: Map<String, Value>,
}

/// A [`StateLines`] shared by the step's log callback and the poller.
pub type SharedStateLines = Arc<Mutex<StateLines>>;

impl StateLines {
    /// Record one log line. Only stdout lines count. The line's JSON object is
    /// merged at top level into the earlier ones (last writer wins); a line
    /// whose JSON is not an object is ignored.
    pub fn observe(&mut self, stream: &LogStream, line: &str) {
        if *stream != LogStream::Stdout {
            return;
        }
        if let Some(value) = stroem_runner::parse_state_line(line) {
            merge_object(&mut self.state, value);
        } else if let Some(value) = stroem_runner::parse_global_state_line(line) {
            merge_object(&mut self.global, value);
        }
    }

    /// The merged task state (`state.json`), or `None` if no key was set.
    pub fn state(&self) -> Option<&Map<String, Value>> {
        (!self.state.is_empty()).then_some(&self.state)
    }

    /// The merged global workspace state (`state.json`), or `None` if no key
    /// was set.
    pub fn global_state(&self) -> Option<&Map<String, Value>> {
        (!self.global.is_empty()).then_some(&self.global)
    }
}

fn merge_object(into: &mut Map<String, Value>, value: Value) {
    if let Value::Object(object) = value {
        into.extend(object);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn observe_all(lines: &[(LogStream, &str)]) -> StateLines {
        let mut collected = StateLines::default();
        for (stream, line) in lines {
            collected.observe(stream, line);
        }
        collected
    }

    fn stdout(lines: &[&str]) -> StateLines {
        let lines: Vec<_> = lines.iter().map(|l| (LogStream::Stdout, *l)).collect();
        observe_all(&lines)
    }

    fn as_value(map: Option<&Map<String, Value>>) -> Option<Value> {
        map.map(|m| Value::Object(m.clone()))
    }

    #[test]
    fn nothing_observed_is_no_state() {
        let collected = StateLines::default();
        assert!(collected.state().is_none());
        assert!(collected.global_state().is_none());
    }

    #[test]
    fn single_object() {
        let collected = stdout(&[r#"STATE: {"cursor": "abc", "count": 42}"#]);
        assert_eq!(
            as_value(collected.state()),
            Some(json!({"cursor": "abc", "count": 42}))
        );
        assert!(collected.global_state().is_none());
    }

    #[test]
    fn prefix_without_a_space() {
        let collected = stdout(&[r#"STATE:{"a": 1}"#, r#"GLOBAL_STATE:{"g": 1}"#]);
        assert_eq!(as_value(collected.state()), Some(json!({"a": 1})));
        assert_eq!(as_value(collected.global_state()), Some(json!({"g": 1})));
    }

    #[test]
    fn distinct_keys_merge() {
        let collected = stdout(&[
            r#"STATE: {"cursor": "abc"}"#,
            r#"STATE: {"count": 42}"#,
            r#"STATE: {"last_run": "2026-01-01"}"#,
        ]);
        assert_eq!(
            as_value(collected.state()),
            Some(json!({"cursor": "abc", "count": 42, "last_run": "2026-01-01"}))
        );
    }

    #[test]
    fn last_writer_wins_in_arrival_order() {
        let collected = stdout(&[
            r#"STATE: {"cursor": "first", "shared": "old"}"#,
            r#"STATE: {"cursor": "second"}"#,
            r#"STATE: {"cursor": "final", "shared": "new"}"#,
        ]);
        assert_eq!(
            as_value(collected.state()),
            Some(json!({"cursor": "final", "shared": "new"}))
        );
    }

    #[test]
    fn merge_is_shallow() {
        let collected = stdout(&[
            r#"STATE: {"nested": {"a": 1, "b": 2}}"#,
            r#"STATE: {"nested": {"b": 3}}"#,
        ]);
        assert_eq!(
            as_value(collected.state()),
            Some(json!({"nested": {"b": 3}}))
        );
    }

    #[test]
    fn non_objects_are_skipped() {
        let collected = stdout(&[
            r#"STATE: {"key": "value"}"#,
            "STATE: [1, 2, 3]",
            r#"STATE: "just a string""#,
            "STATE: 42",
            r#"STATE: {"other": true}"#,
        ]);
        assert_eq!(
            as_value(collected.state()),
            Some(json!({"key": "value", "other": true}))
        );
    }

    #[test]
    fn only_non_objects_or_empty_objects_is_no_state() {
        let collected = stdout(&["STATE: [1, 2]", r#"STATE: "string""#, "STATE: {}"]);
        assert!(collected.state().is_none());
    }

    #[test]
    fn invalid_json_and_other_lines_are_ignored() {
        let collected = stdout(&[
            "STATE: not json",
            "GLOBAL_STATE: {broken",
            r#"OUTPUT: {"key": 1}"#,
            "plain log line",
            r#"  STATE: {"indented": 1}"#,
        ]);
        assert!(collected.state().is_none());
        assert!(collected.global_state().is_none());
    }

    #[test]
    fn stderr_lines_are_not_state() {
        let collected = observe_all(&[
            (LogStream::Stderr, r#"STATE: {"from_stderr": 1}"#),
            (LogStream::Stderr, r#"GLOBAL_STATE: {"g_from_stderr": 1}"#),
            (LogStream::Stdout, r#"STATE: {"from_stdout": 1}"#),
        ]);
        assert_eq!(as_value(collected.state()), Some(json!({"from_stdout": 1})));
        assert!(collected.global_state().is_none());
    }

    #[test]
    fn task_and_global_state_stay_apart() {
        let collected = stdout(&[
            r#"STATE: {"k": "task"}"#,
            r#"GLOBAL_STATE: {"k": "global"}"#,
            r#"STATE: {"t": 1}"#,
            r#"GLOBAL_STATE: {"g": 1}"#,
        ]);
        assert_eq!(
            as_value(collected.state()),
            Some(json!({"k": "task", "t": 1}))
        );
        assert_eq!(
            as_value(collected.global_state()),
            Some(json!({"k": "global", "g": 1}))
        );
    }
}
