//! Domain records and distinct lifecycle concepts (K05).
//!
//! JSON is one possible boundary via Serde; constructors and deserialization
//! enforce the same invariants. Persistence and state transitions are separate.

use serde::{Deserialize, Deserializer, Serialize};
use std::{error::Error, fmt, str::FromStr};
use uuid::Uuid;

/// A domain value failed validation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ValidationError(&'static str);

impl fmt::Display for ValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl Error for ValidationError {}

macro_rules! domain_id {
    ($name:ident) => {
        #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize)]
        #[serde(transparent)]
        pub struct $name(Uuid);

        impl $name {
            /// Creates a fresh version 4 identifier.
            pub fn new() -> Self {
                Self(Uuid::new_v4())
            }

            pub fn as_uuid(&self) -> Uuid {
                self.0
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }

        impl TryFrom<Uuid> for $name {
            type Error = ValidationError;

            fn try_from(value: Uuid) -> Result<Self, Self::Error> {
                if value.is_nil() {
                    return Err(ValidationError("nil UUID is not a domain identifier"));
                }
                Ok(Self(value))
            }
        }

        impl FromStr for $name {
            type Err = ValidationError;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                let id = Uuid::parse_str(value).map_err(|_| ValidationError("invalid UUID"))?;
                Self::try_from(id)
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt::Display::fmt(&self.0, f)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let id = Uuid::deserialize(deserializer)?;
                Self::try_from(id).map_err(serde::de::Error::custom)
            }
        }
    };
}

domain_id!(ProjectId);
domain_id!(TaskId);
domain_id!(RunId);
// Opaque identifier only; it is not a credential or a credential resolver.
domain_id!(CredentialReference);

/// A task's lifecycle is independent of an individual execution outcome.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum TaskState {
    Open,
    Completed,
}

/// An execution outcome does not establish task completion.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum RunOutcome {
    Succeeded,
    Failed,
}

/// Quality evidence is tracked separately from execution and synchronization.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum QualityState {
    Pending,
    Passed,
    Failed,
}

/// External synchronization does not establish internal acceptance.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum SyncState {
    Pending,
    Succeeded,
    Failed,
}

/// A task record; its identity and owning project are immutable.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "TaskData")]
pub struct Task {
    id: TaskId,
    project_id: ProjectId,
    title: String,
    state: TaskState,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskData {
    id: TaskId,
    project_id: ProjectId,
    title: String,
    state: TaskState,
}

impl TryFrom<TaskData> for Task {
    type Error = ValidationError;

    fn try_from(value: TaskData) -> Result<Self, Self::Error> {
        Self::new(value.id, value.project_id, value.title, value.state)
    }
}

impl Task {
    pub fn new(
        id: TaskId,
        project_id: ProjectId,
        title: String,
        state: TaskState,
    ) -> Result<Self, ValidationError> {
        if title.trim().is_empty() {
            return Err(ValidationError("task title must not be blank"));
        }
        Ok(Self {
            id,
            project_id,
            title,
            state,
        })
    }

    pub fn id(&self) -> TaskId {
        self.id
    }
    pub fn project_id(&self) -> ProjectId {
        self.project_id
    }
    pub fn title(&self) -> &str {
        &self.title
    }
    pub fn state(&self) -> TaskState {
        self.state
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TASK_ID: &str = "550e8400-e29b-41d4-a716-446655440000";
    const PROJECT_ID: &str = "d9428888-122b-4e6f-9800-000000000001";

    #[test]
    fn task_json_round_trip_preserves_ids_and_state() {
        let task = Task::new(
            TASK_ID.parse().unwrap(),
            PROJECT_ID.parse().unwrap(),
            "Example".into(),
            TaskState::Open,
        )
        .unwrap();
        let json = serde_json::to_string(&task).unwrap();
        let decoded: Task = serde_json::from_str(&json).unwrap();
        assert_eq!(task, decoded);
        assert_eq!(decoded.id().to_string(), TASK_ID);
        assert_eq!(decoded.project_id().to_string(), PROJECT_ID);
    }

    #[test]
    fn typed_ids_round_trip_and_generated_ids_are_v4() {
        let id = RunId::new();
        assert_eq!(id.as_uuid().get_version_num(), 4);
        assert_eq!(id, id.to_string().parse().unwrap());
        assert_eq!(
            id,
            serde_json::from_str(&serde_json::to_string(&id).unwrap()).unwrap()
        );
    }

    #[test]
    fn rejects_malformed_and_nil_ids_at_all_boundaries() {
        for invalid in ["bad", "00000000-0000-0000-0000-000000000000"] {
            assert!(invalid.parse::<TaskId>().is_err());
            assert!(invalid.parse::<ProjectId>().is_err());
            assert!(invalid.parse::<RunId>().is_err());
            assert!(serde_json::from_str::<TaskId>(&format!("\"{invalid}\"")).is_err());
        }
        assert!(TaskId::try_from(Uuid::nil()).is_err());
    }

    #[test]
    fn rejects_blank_title_for_constructor_and_deserialization() {
        assert!(Task::new(
            TASK_ID.parse().unwrap(),
            PROJECT_ID.parse().unwrap(),
            " \t".into(),
            TaskState::Open
        )
        .is_err());
        let json = format!(
            r#"{{"id":"{TASK_ID}","project_id":"{PROJECT_ID}","title":"  ","state":"open"}}"#
        );
        assert!(serde_json::from_str::<Task>(&json).is_err());
    }

    #[test]
    fn rejects_invalid_record_fields_and_lifecycle_values() {
        for json in [
            format!(r#"{{"id":"bad","project_id":"{PROJECT_ID}","title":"x","state":"open"}}"#),
            format!(
                r#"{{"id":"{TASK_ID}","project_id":"00000000-0000-0000-0000-000000000000","title":"x","state":"open"}}"#
            ),
            format!(
                r#"{{"id":"{TASK_ID}","project_id":"{PROJECT_ID}","title":"x","state":"unknown"}}"#
            ),
            format!(
                r#"{{"id":"{TASK_ID}","project_id":"{PROJECT_ID}","title":"x","state":"open","extra":true}}"#
            ),
        ] {
            assert!(serde_json::from_str::<Task>(&json).is_err());
        }
    }
}
