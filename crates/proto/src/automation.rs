//! Typed, secret-free automation definitions and schedule validation.

use chrono::{DateTime, Datelike, NaiveTime, TimeZone, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use std::str::FromStr;

use crate::HarnessId;

pub const AUTOMATION_NAME_MAX_CHARS: usize = 200;
pub const AUTOMATION_INSTRUCTIONS_MAX_CHARS: usize = 20_000;
pub const AUTOMATION_TARGET_MAX_COUNT: usize = 100;
pub const AUTOMATION_TOOL_MAX_COUNT: usize = 500;

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutomationTarget {
    pub environment_id: String,
    pub space_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Automation {
    pub id: String,
    pub version: u64,
    pub name: String,
    pub instructions: String,
    pub owner_environment_id: String,
    pub harness: HarnessId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Composio tool slugs explicitly authorized for unattended runs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_composio_tools: Vec<String>,
    pub targets: Vec<AutomationTarget>,
    pub trigger: AutomationTrigger,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// Legacy permissions selector retained for serialized compatibility.
    /// Automation dispatch no longer branches on this field.
    #[serde(default)]
    pub mode: AutomationMode,
    /// Durable activation boundary for recurring schedules. Set by the engine
    /// when a definition is created, its trigger changes, or it is resumed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule_start_at: Option<DateTime<Utc>>,
}

fn default_enabled() -> bool {
    true
}

/// Legacy permissions value retained for older automation records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AutomationMode {
    #[default]
    ReadOnly,
    Edit,
}

impl Automation {
    pub fn validate(&self) -> Result<(), AutomationValidationError> {
        if self.id.trim().is_empty() {
            return Err(AutomationValidationError::EmptyId);
        }
        if self.name.trim().is_empty() {
            return Err(AutomationValidationError::EmptyName);
        }
        if self.name.chars().count() > AUTOMATION_NAME_MAX_CHARS {
            return Err(AutomationValidationError::NameTooLong);
        }
        if self.instructions.trim().is_empty() {
            return Err(AutomationValidationError::EmptyInstructions);
        }
        if self.instructions.chars().count() > AUTOMATION_INSTRUCTIONS_MAX_CHARS {
            return Err(AutomationValidationError::InstructionsTooLong);
        }
        if self.owner_environment_id.trim().is_empty() {
            return Err(AutomationValidationError::EmptyOwnerEnvironment);
        }
        if self.targets.is_empty() {
            return Err(AutomationValidationError::NoTargets);
        }
        if self.targets.len() > AUTOMATION_TARGET_MAX_COUNT {
            return Err(AutomationValidationError::TooManyTargets);
        }
        if self.allowed_composio_tools.len() > AUTOMATION_TOOL_MAX_COUNT {
            return Err(AutomationValidationError::TooManyAllowedTools);
        }
        let mut allowed_tools = std::collections::HashSet::new();
        if self
            .allowed_composio_tools
            .iter()
            .any(|tool| tool.trim().is_empty() || !allowed_tools.insert(tool))
        {
            return Err(AutomationValidationError::InvalidAllowedTools);
        }
        let mut targets = std::collections::HashSet::new();
        for target in &self.targets {
            if target.environment_id.trim().is_empty() || target.space_id.trim().is_empty() {
                return Err(AutomationValidationError::EmptyTargetIdentity);
            }
            if !targets.insert(target) {
                return Err(AutomationValidationError::DuplicateTarget);
            }
        }
        self.trigger.validate()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum AutomationTrigger {
    /// Invoked explicitly by the user; no background schedule/event worker exists.
    Manual,
    Once {
        at: DateTime<Utc>,
    },
    Recurring {
        cadence: RecurrenceCadence,
        timezone: String,
    },
    Event {
        kind: AutomationEventKind,
        #[serde(default)]
        debounce_seconds: u32,
        /// Empty means all configured targets; otherwise these ids are a subset
        /// of target `space_id`s in the same environment as this event source.
        #[serde(default)]
        space_ids: Vec<String>,
    },
}

impl AutomationTrigger {
    pub fn validate(&self) -> Result<(), AutomationValidationError> {
        match self {
            Self::Manual | Self::Once { .. } => Ok(()),
            Self::Recurring { cadence, timezone } => {
                cadence.validate()?;
                validate_timezone(timezone).map(|_| ())
            }
            Self::Event {
                debounce_seconds,
                space_ids,
                ..
            } => {
                if *debounce_seconds > 86_400 {
                    return Err(AutomationValidationError::InvalidDebounce);
                }
                let mut ids = std::collections::HashSet::new();
                if space_ids
                    .iter()
                    .any(|id| id.trim().is_empty() || !ids.insert(id))
                {
                    return Err(AutomationValidationError::InvalidEventFilter);
                }
                Ok(())
            }
        }
    }

    pub fn due_state(&self, now: DateTime<Utc>) -> ScheduleDueState {
        match self {
            Self::Manual => ScheduleDueState::ManualOnly,
            Self::Once { at } if now < *at => ScheduleDueState::Scheduled,
            Self::Once { at } if now == *at => ScheduleDueState::Due,
            Self::Once { .. } => ScheduleDueState::Missed,
            Self::Recurring { .. } => ScheduleDueState::Recurring,
            Self::Event { .. } => ScheduleDueState::EventDriven,
        }
    }

    /// Calculate the first occurrence strictly after `after`; missed occurrences
    /// are skipped rather than returned as a backlog.
    pub fn next_occurrence(&self, after: DateTime<Utc>) -> Option<DateTime<Utc>> {
        self.next_occurrence_after(after, after)
    }

    /// Calculate the first occurrence after `after` while retaining the cadence
    /// phase established at `anchor`. Calendar recurrences already have a fixed
    /// wall-clock phase; this matters for elapsed-hour recurrences.
    pub fn next_occurrence_after(
        &self,
        anchor: DateTime<Utc>,
        after: DateTime<Utc>,
    ) -> Option<DateTime<Utc>> {
        match self {
            Self::Manual => None,
            Self::Once { at } => (*at > after).then_some(*at),
            Self::Recurring { cadence, timezone } => {
                let tz = Tz::from_str(timezone).ok()?;
                cadence.next_after(anchor, after, tz)
            }
            Self::Event { .. } => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "unit", content = "value", rename_all = "camelCase")]
pub enum RecurrenceCadence {
    EveryHours(u16),
    Daily { hour: u8, minute: u8 },
    Weekly { weekday: u8, hour: u8, minute: u8 },
}

impl RecurrenceCadence {
    fn validate(self) -> Result<(), AutomationValidationError> {
        match self {
            Self::EveryHours(0 | 25..) => Err(AutomationValidationError::InvalidCadence),
            Self::Daily { hour, minute } if hour > 23 || minute > 59 => {
                Err(AutomationValidationError::InvalidCadence)
            }
            Self::Weekly {
                weekday,
                hour,
                minute,
            } if weekday > 6 || hour > 23 || minute > 59 => {
                Err(AutomationValidationError::InvalidCadence)
            }
            _ => Ok(()),
        }
    }

    fn next_after(
        self,
        anchor: DateTime<Utc>,
        after: DateTime<Utc>,
        timezone: Tz,
    ) -> Option<DateTime<Utc>> {
        match self {
            Self::EveryHours(hours) => {
                let interval_ms = chrono::Duration::hours(i64::from(hours)).num_milliseconds();
                if interval_ms <= 0 {
                    return None;
                }
                let elapsed_ms = after.signed_duration_since(anchor).num_milliseconds();
                let intervals = elapsed_ms.div_euclid(interval_ms).checked_add(1)?.max(1);
                let offset_ms = interval_ms.checked_mul(intervals)?;
                anchor.checked_add_signed(chrono::Duration::milliseconds(offset_ms))
            }
            Self::Daily { hour, minute } => {
                self.next_calendar_time(after, timezone, hour, minute, None)
            }
            Self::Weekly {
                weekday,
                hour,
                minute,
            } => self.next_calendar_time(after, timezone, hour, minute, Some(weekday)),
        }
    }

    fn next_calendar_time(
        self,
        after: DateTime<Utc>,
        timezone: Tz,
        hour: u8,
        minute: u8,
        weekday: Option<u8>,
    ) -> Option<DateTime<Utc>> {
        let local_after = after.with_timezone(&timezone);
        let local_date = local_after.date_naive();
        for offset in 0..=14 {
            let date = local_date.checked_add_days(chrono::Days::new(offset))?;
            if let Some(target_weekday) = weekday
                && date.weekday().num_days_from_monday() as u8 != target_weekday
            {
                continue;
            }
            let local_time = NaiveTime::from_hms_opt(u32::from(hour), u32::from(minute), 0)?;
            let local = date.and_time(local_time);
            let candidate = match timezone.from_local_datetime(&local) {
                chrono::LocalResult::Single(value) => Some(value.with_timezone(&Utc)),
                chrono::LocalResult::Ambiguous(first, second) => {
                    [first.with_timezone(&Utc), second.with_timezone(&Utc)]
                        .into_iter()
                        .filter(|value| *value > after)
                        .min()
                }
                chrono::LocalResult::None => None,
            };
            if let Some(candidate) = candidate.filter(|value| *value > after) {
                return Some(candidate);
            }
        }
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AutomationEventKind {
    SessionCompleted,
    ProjectFilesChanged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduleDueState {
    ManualOnly,
    Scheduled,
    Due,
    Missed,
    Recurring,
    EventDriven,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AutomationRunStatus {
    Scheduled,
    Running,
    Waiting,
    NeedsAttention,
    Succeeded,
    Failed,
    Interrupted,
    Missed,
    Paused,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AutomationTargetRunStatus {
    Scheduled,
    Running,
    Waiting,
    NeedsAttention,
    Succeeded,
    Failed,
    Interrupted,
    Missed,
    Unavailable,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutomationTargetRun {
    pub target: AutomationTarget,
    pub status: AutomationTargetRunStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl AutomationTargetRunStatus {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Succeeded
                | Self::Failed
                | Self::Interrupted
                | Self::Missed
                | Self::Unavailable
                | Self::Cancelled
        )
    }
}

impl AutomationRunStatus {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Succeeded | Self::Failed | Self::Interrupted | Self::Missed | Self::Paused
        )
    }
}

/// Run-level status derived from its targets: attention first, then any
/// in-flight target keeps the run open; once all settle, any non-success
/// fails the run.
pub fn aggregate_run_status(targets: &[AutomationTargetRun]) -> AutomationRunStatus {
    use AutomationTargetRunStatus as T;
    let any = |status: T| targets.iter().any(|t| t.status == status);
    if any(T::NeedsAttention) {
        AutomationRunStatus::NeedsAttention
    } else if any(T::Running) {
        AutomationRunStatus::Running
    } else if any(T::Waiting) {
        AutomationRunStatus::Waiting
    } else if any(T::Scheduled) {
        AutomationRunStatus::Scheduled
    } else if targets.iter().all(|t| t.status == T::Missed) {
        AutomationRunStatus::Missed
    } else if targets.iter().all(|t| t.status == T::Succeeded) {
        AutomationRunStatus::Succeeded
    } else if targets
        .iter()
        .all(|t| matches!(t.status, T::Interrupted | T::Missed | T::Cancelled))
        && any(T::Interrupted)
    {
        AutomationRunStatus::Interrupted
    } else if targets
        .iter()
        .all(|t| matches!(t.status, T::Succeeded | T::Cancelled))
        && any(T::Cancelled)
    {
        AutomationRunStatus::Paused
    } else {
        AutomationRunStatus::Failed
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutomationRun {
    pub id: String,
    pub automation_id: String,
    /// Stable occurrence/event identifier used for idempotent dispatch.
    pub source_id: String,
    pub started_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<DateTime<Utc>>,
    pub status: AutomationRunStatus,
    pub targets: Vec<AutomationTargetRun>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutomationValidationError {
    EmptyId,
    EmptyName,
    NameTooLong,
    EmptyInstructions,
    InstructionsTooLong,
    EmptyOwnerEnvironment,
    NoTargets,
    TooManyTargets,
    TooManyAllowedTools,
    InvalidAllowedTools,
    EmptyTargetIdentity,
    DuplicateTarget,
    InvalidCadence,
    InvalidTimezone,
    InvalidDebounce,
    InvalidEventFilter,
}

impl std::fmt::Display for AutomationValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for AutomationValidationError {}

pub fn validate_timezone(timezone: &str) -> Result<Tz, AutomationValidationError> {
    Tz::from_str(timezone.trim()).map_err(|_| AutomationValidationError::InvalidTimezone)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn definition() -> Automation {
        Automation {
            id: "automation-1".into(),
            version: 1,
            name: "Daily review".into(),
            instructions: "Review open tasks".into(),
            owner_environment_id: "local".into(),
            harness: HarnessId::Codex,
            model: Some("gpt-test".into()),
            allowed_composio_tools: vec![],
            targets: vec![AutomationTarget {
                environment_id: "local".into(),
                space_id: "space-1".into(),
            }],
            trigger: AutomationTrigger::Once {
                at: Utc.with_ymd_and_hms(2030, 1, 1, 10, 0, 0).unwrap(),
            },
            enabled: true,
            mode: AutomationMode::ReadOnly,
            schedule_start_at: None,
        }
    }

    #[test]
    fn mode_defaults_to_read_only_for_older_records() {
        let mut json = serde_json::to_value(definition()).unwrap();
        json.as_object_mut().unwrap().remove("mode");
        json.as_object_mut().unwrap().remove("allowedComposioTools");
        let parsed: Automation = serde_json::from_value(json).unwrap();
        assert_eq!(parsed.mode, AutomationMode::ReadOnly);
        assert!(parsed.allowed_composio_tools.is_empty());
    }

    #[test]
    fn run_status_aggregates_targets() {
        use AutomationTargetRunStatus as T;
        let agg = |statuses: &[T]| {
            let rows: Vec<_> = statuses
                .iter()
                .map(|&status| AutomationTargetRun {
                    target: AutomationTarget {
                        environment_id: "local".into(),
                        space_id: "s".into(),
                    },
                    status,
                    chat_id: None,
                    detail: None,
                })
                .collect();
            aggregate_run_status(&rows)
        };
        assert_eq!(
            agg(&[T::Succeeded, T::Running]),
            AutomationRunStatus::Running
        );
        assert_eq!(
            agg(&[T::Running, T::NeedsAttention]),
            AutomationRunStatus::NeedsAttention
        );
        assert_eq!(
            agg(&[T::Succeeded, T::Succeeded]),
            AutomationRunStatus::Succeeded
        );
        assert_eq!(agg(&[T::Succeeded, T::Failed]), AutomationRunStatus::Failed);
        assert_eq!(
            agg(&[T::Cancelled, T::Interrupted]),
            AutomationRunStatus::Interrupted
        );
        assert_eq!(agg(&[T::Missed, T::Missed]), AutomationRunStatus::Missed);
        assert_eq!(
            agg(&[T::Succeeded, T::Cancelled]),
            AutomationRunStatus::Paused
        );
        assert_eq!(agg(&[T::Failed, T::Cancelled]), AutomationRunStatus::Failed);
        assert!(T::Missed.is_terminal());
        assert!(AutomationRunStatus::Paused.is_terminal());
        assert_eq!(
            agg(&[T::Succeeded, T::Scheduled]),
            AutomationRunStatus::Scheduled
        );
    }

    #[test]
    fn automation_rejects_blank_fields_and_duplicate_targets() {
        let mut automation = definition();
        automation.name = "  ".into();
        assert!(automation.validate().is_err());

        automation = definition();
        automation.targets.push(automation.targets[0].clone());
        assert!(automation.validate().is_err());
    }

    #[test]
    fn automation_rejects_invalid_timezone_and_accepts_empty_event_filter() {
        assert!(validate_timezone("Mars/Olympus").is_err());
        validate_timezone("Europe/Paris").unwrap();
        let trigger = AutomationTrigger::Event {
            kind: AutomationEventKind::ProjectFilesChanged,
            debounce_seconds: 2,
            space_ids: Vec::new(),
        };
        assert!(
            trigger.validate().is_ok(),
            "empty means all automation targets"
        );
    }

    #[test]
    fn automation_rejects_oversize_fields_and_empty_targets() {
        let mut automation = definition();
        automation.name = "n".repeat(AUTOMATION_NAME_MAX_CHARS + 1);
        assert_eq!(
            automation.validate(),
            Err(AutomationValidationError::NameTooLong)
        );

        automation = definition();
        automation.instructions = "i".repeat(AUTOMATION_INSTRUCTIONS_MAX_CHARS + 1);
        assert_eq!(
            automation.validate(),
            Err(AutomationValidationError::InstructionsTooLong)
        );

        automation = definition();
        automation.targets.clear();
        assert_eq!(
            automation.validate(),
            Err(AutomationValidationError::NoTargets)
        );
    }

    #[test]
    fn automation_validates_composio_tool_allowlist() {
        let mut automation = definition();
        automation.allowed_composio_tools = vec!["GMAIL_SEARCH_EMAILS".into()];
        assert!(automation.validate().is_ok());

        automation.allowed_composio_tools = vec!["GMAIL_SEARCH_EMAILS".into(); 2];
        assert_eq!(
            automation.validate(),
            Err(AutomationValidationError::InvalidAllowedTools)
        );

        automation.allowed_composio_tools = vec![" ".into()];
        assert_eq!(
            automation.validate(),
            Err(AutomationValidationError::InvalidAllowedTools)
        );

        automation.allowed_composio_tools = (0..=AUTOMATION_TOOL_MAX_COUNT)
            .map(|index| format!("TOOL_{index}"))
            .collect();
        assert_eq!(
            automation.validate(),
            Err(AutomationValidationError::TooManyAllowedTools)
        );
    }

    #[test]
    fn recurring_and_event_triggers_reject_invalid_settings() {
        let recurring = AutomationTrigger::Recurring {
            cadence: RecurrenceCadence::Daily {
                hour: 24,
                minute: 0,
            },
            timezone: "UTC".into(),
        };
        assert_eq!(
            recurring.validate(),
            Err(AutomationValidationError::InvalidCadence)
        );
        let event = AutomationTrigger::Event {
            kind: AutomationEventKind::ProjectFilesChanged,
            debounce_seconds: 86_401,
            space_ids: vec![],
        };
        assert_eq!(
            event.validate(),
            Err(AutomationValidationError::InvalidDebounce)
        );
    }

    #[test]
    fn one_time_schedule_is_missed_after_its_due_instant() {
        let trigger = AutomationTrigger::Once {
            at: Utc.with_ymd_and_hms(2030, 1, 1, 10, 0, 0).unwrap(),
        };
        let now = Utc.with_ymd_and_hms(2030, 1, 1, 10, 0, 1).unwrap();
        assert_eq!(trigger.due_state(now), ScheduleDueState::Missed);
    }

    #[test]
    fn recurring_schedule_skips_missed_occurrences() {
        let trigger = AutomationTrigger::Recurring {
            cadence: RecurrenceCadence::EveryHours(1),
            timezone: "UTC".into(),
        };
        let after = Utc.with_ymd_and_hms(2030, 1, 1, 9, 0, 0).unwrap();
        let next = trigger.next_occurrence(after).unwrap();
        assert_eq!(next, Utc.with_ymd_and_hms(2030, 1, 1, 10, 0, 0).unwrap());
    }

    #[test]
    fn daily_schedule_handles_iana_timezone_and_dst_gap() {
        let trigger = AutomationTrigger::Recurring {
            cadence: RecurrenceCadence::Daily {
                hour: 2,
                minute: 30,
            },
            timezone: "America/New_York".into(),
        };
        let after = Utc.with_ymd_and_hms(2030, 3, 10, 6, 0, 0).unwrap();
        let next = trigger.next_occurrence(after).unwrap();
        assert_eq!(
            next.with_timezone(&"America/New_York".parse::<Tz>().unwrap())
                .date_naive()
                .day(),
            11
        );
    }

    #[test]
    fn automation_wire_types_round_trip_without_credentials() {
        let mut automation = definition();
        automation.allowed_composio_tools = vec!["GMAIL_SEARCH_EMAILS".into()];
        let encoded = serde_json::to_string(&automation).unwrap();
        assert!(!encoded.contains("token"));
        assert_eq!(
            serde_json::from_str::<Automation>(&encoded).unwrap(),
            automation
        );
    }
}
