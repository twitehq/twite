//! [`TaskStatus`], [`TaskInfo`], and the codes of task errors.

use std::fmt;
use std::str::FromStr;

use jiff::Timestamp;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// The code of errors for task ids that do not exist, or have expired.
pub const TASK_NOT_FOUND: &str = "task_not_found";

/// The code of errors for tasks that have not finished yet.
///
/// For asking for their result, and for retrying them.
pub const TASK_NOT_FINISHED: &str = "task_not_finished";

/// The code of errors for tasks that were cancelled or have finished.
///
/// For the result of a cancelled task, and for cancelling a task that has
/// already finished.
pub const TASK_FINISHED: &str = "task_finished";

/// The code of errors for retrying a task that cannot be retried.
///
/// A task cannot be retried once it completed, or once its request is no longer
/// kept.
pub const TASK_NOT_RETRYABLE: &str = "task_not_retryable";

/// The code of the error kept for tasks the server stopped.
pub const TASK_INTERRUPTED: &str = "task_interrupted";

/// The code of the error kept for tasks that ran out of time.
pub const TASK_TIMED_OUT: &str = "task_timed_out";

/// The code of the error kept for tasks with too large a response.
pub const TASK_RESULT_TOO_LARGE: &str = "task_result_too_large";

/// The code of errors for an `Idempotency-Key` used for another request.
pub const IDEMPOTENCY_KEY_REUSED: &str = "idempotency_key_reused";

/// Where a task is in its life: pending, running, or finished.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    JsonSchema
)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum TaskStatus {
    /// Accepted, waiting for a free slot.
    Pending,
    /// Its handler is running.
    Running,
    /// Its handler responded with a success status.
    Completed,
    /// Its handler responded with an error status, panicked, ran out of time,
    /// or the server stopped while it ran.
    Failed,
    /// Cancelled before it finished.
    Canceled,
}

impl TaskStatus {
    /// Every status, in the order of a task's life.
    const ALL: [Self; 5] = [
        Self::Pending,
        Self::Running,
        Self::Completed,
        Self::Failed,
        Self::Canceled,
    ];

    /// The status's name, as it is serialized: `"pending"` for
    /// [`Pending`](Self::Pending).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Canceled => "canceled",
        }
    }

    /// Whether the task has stopped: completed, failed or cancelled.
    #[must_use]
    pub const fn is_finished(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Canceled)
    }
}

/// Reads a status's name, as [`as_str`](TaskStatus::as_str) writes it.
impl FromStr for TaskStatus {
    type Err = UnknownStatus;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|status| status.as_str() == name)
            .ok_or(UnknownStatus)
    }
}

/// The error of parsing a name that is not a [`TaskStatus`]'s.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnknownStatus;

impl fmt::Display for UnknownStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("unknown task status")
    }
}

impl std::error::Error for UnknownStatus {}

/// A task's status and timestamps, as `GET {endpoint}/tasks/{id}` returns
/// them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[non_exhaustive]
pub struct TaskInfo {
    /// The task's id.
    pub id: String,
    /// Where the task is in its life.
    pub status: TaskStatus,
    /// When the task was submitted. Serialized in RFC 3339, as every
    /// timestamp here.
    #[schemars(with = "Rfc3339")]
    pub created_at: Timestamp,
    /// When its handler started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<Rfc3339>")]
    pub started_at: Option<Timestamp>,
    /// When it finished.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<Rfc3339>")]
    pub finished_at: Option<Timestamp>,
    /// The task this one retries, for a task made with
    /// `POST {endpoint}/tasks/{id}/retry`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_of: Option<String>,
}

/// A timestamp's schema: an RFC 3339 string.
struct Rfc3339;

impl JsonSchema for Rfc3339 {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "Rfc3339".into()
    }

    fn inline_schema() -> bool {
        true
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({"type": "string", "format": "date-time"})
    }
}

#[cfg(test)]
mod tests {
    use super::{TaskStatus, UnknownStatus};

    #[test]
    fn statuses_are_named_as_serialized() {
        for status in TaskStatus::ALL {
            let json = serde_json::to_string(&status).unwrap();
            assert_eq!(json, format!("\"{}\"", status.as_str()));
            assert_eq!(status.as_str().parse(), Ok(status));
        }
        assert_eq!("done".parse::<TaskStatus>(), Err(UnknownStatus));
    }
}
