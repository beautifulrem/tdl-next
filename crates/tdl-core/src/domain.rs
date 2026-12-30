use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use tdl_protocol::{FileLocation, MessageSummary, OriginRef};
use uuid::Uuid;

use crate::chunk::ChunkBitmap;
use crate::config::Namespace;
use crate::error::CoreError;

/// Wall-clock time for persisted timestamps. Clocks before 1970 map to zero.
pub fn unix_time() -> std::time::Duration {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
}

/// Unix timestamp in milliseconds, saturated to the range of a SQLite integer.
pub fn now_unix_ms() -> i64 {
    i64::try_from(unix_time().as_millis()).unwrap_or(i64::MAX)
}

/// Formats a Unix timestamp in seconds as a UTC `YYYY-MM-DD-HH_MM_SS` filename stamp.
pub fn format_utc_filename_stamp(unix_secs: u64) -> String {
    let days = (unix_secs / 86_400) as i64;
    let secs_of_day = unix_secs % 86_400;
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;

    // Howard Hinnant's civil-from-days algorithm (proleptic Gregorian calendar).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    if month <= 2 {
        year += 1;
    }
    format!("{year:04}-{month:02}-{day:02}-{hour:02}_{minute:02}_{second:02}")
}

/// Globally unique identifier for a persistent transfer task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TransferId(Uuid);

impl TransferId {
    /// Generates a random v4 [`TransferId`].
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }

    /// Constructs a [`TransferId`] directly from 16 raw UUID bytes.
    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(Uuid::from_bytes(bytes))
    }

    /// Returns the underlying [`Uuid`].
    pub const fn as_uuid(self) -> Uuid {
        self.0
    }
}

impl Default for TransferId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for TransferId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl FromStr for TransferId {
    type Err = CoreError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let id = Uuid::parse_str(s)
            .map_err(|e| CoreError::InvalidConfig(format!("invalid transfer ID '{s}': {e}")))?;
        Ok(Self(id))
    }
}

/// Kind of transfer operation managed by the engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TransferKind {
    Download,
    Upload,
    Forward,
}

impl TransferKind {
    /// Returns the canonical lowercase storage/display label.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Download => "download",
            Self::Upload => "upload",
            Self::Forward => "forward",
        }
    }
}

impl fmt::Display for TransferKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Lifecycle state of a transfer task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TransferState {
    Queued,
    Resolving,
    Running,
    Paused,
    WaitingRateLimit,
    Completed,
    Failed,
    Canceled,
}

impl TransferState {
    /// Returns true if the state is strictly terminal (`Completed` or `Canceled`).
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Canceled)
    }

    /// Returns true if the task is currently in-flight (`Resolving`, `Running`, or `WaitingRateLimit`).
    pub const fn is_active(self) -> bool {
        matches!(
            self,
            Self::Resolving | Self::Running | Self::WaitingRateLimit
        )
    }

    /// Returns the canonical lowercase storage/display label.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Resolving => "resolving",
            Self::Running => "running",
            Self::Paused => "paused",
            Self::WaitingRateLimit => "waiting_rate_limit",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Canceled => "canceled",
        }
    }

    /// Validated state transition matrix (rejects self-transitions).
    const fn can_transition(from: Self, to: Self) -> bool {
        match (from, to) {
            (
                Self::Queued,
                Self::Resolving | Self::Running | Self::Paused | Self::Failed | Self::Canceled,
            ) => true,
            (
                Self::Resolving,
                Self::Queued
                | Self::Running
                | Self::Paused
                | Self::WaitingRateLimit
                | Self::Failed
                | Self::Canceled,
            ) => true,
            (
                Self::Running,
                Self::Queued
                | Self::Resolving
                | Self::Paused
                | Self::WaitingRateLimit
                | Self::Completed
                | Self::Failed
                | Self::Canceled,
            ) => true,
            (Self::Paused, Self::Queued | Self::Resolving | Self::Running | Self::Canceled) => true,
            (
                Self::WaitingRateLimit,
                Self::Queued
                | Self::Resolving
                | Self::Running
                | Self::Paused
                | Self::Failed
                | Self::Canceled,
            ) => true,
            (Self::Failed, Self::Queued) => true,
            (Self::Completed, _) | (Self::Canceled, _) => false,
            _ => false,
        }
    }
}

impl fmt::Display for TransferState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Media descriptor with origin context for `FILE_REFERENCE_EXPIRED` refresh.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaDescriptor {
    pub file_name: Option<String>,
    pub mime_type: Option<String>,
    pub size: Option<u64>,
    pub location: FileLocation,
    pub origin: OriginRef,
}

impl TryFrom<MessageSummary> for MediaDescriptor {
    type Error = CoreError;

    fn try_from(msg: MessageSummary) -> Result<Self, Self::Error> {
        let media = msg.media.ok_or_else(|| {
            CoreError::InvalidConfig(format!("message {} has no media attachment", msg.id))
        })?;
        Ok(Self {
            file_name: media.file_name,
            mime_type: media.mime_type,
            size: media.size,
            location: media.location,
            origin: media.origin,
        })
    }
}

/// Persistent transfer task record shared across `tdl-core`, `tdl-storage`, and `tdl-engine`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferTask {
    pub id: TransferId,
    pub namespace: Namespace,
    pub kind: TransferKind,
    pub state: TransferState,
    pub media: Option<MediaDescriptor>,
    pub destination: Option<PathBuf>,
    pub staging_path: Option<PathBuf>,
    pub bitmap: ChunkBitmap,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub rate_limit_until_ms: Option<i64>,
    pub attempt: u32,
    pub last_error: Option<String>,
}

impl TransferTask {
    /// Creates a new `Queued` transfer task.
    pub fn new(namespace: Namespace, kind: TransferKind, total_size: u64, now_ms: i64) -> Self {
        Self {
            id: TransferId::new(),
            namespace,
            kind,
            state: TransferState::Queued,
            media: None,
            destination: None,
            staging_path: None,
            bitmap: ChunkBitmap::new(total_size),
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
            rate_limit_until_ms: None,
            attempt: 0,
            last_error: None,
        }
    }

    /// Returns true if transitioning from the current state to `next` is permitted.
    pub const fn can_transition_to(&self, next: TransferState) -> bool {
        TransferState::can_transition(self.state, next)
    }

    /// Transitions the task to `next`, returning the previous state or [`CoreError::InvalidStateTransition`].
    pub fn transition_to(
        &mut self,
        next: TransferState,
        now_ms: i64,
    ) -> Result<TransferState, CoreError> {
        if !self.can_transition_to(next) {
            return Err(CoreError::InvalidStateTransition {
                from: self.state.to_string(),
                to: next.to_string(),
            });
        }
        let prev = self.state;
        if prev == TransferState::WaitingRateLimit && next != TransferState::WaitingRateLimit {
            self.rate_limit_until_ms = None;
        }
        if next == TransferState::Running {
            self.attempt = self.attempt.saturating_add(1);
        }
        self.state = next;
        self.updated_at_ms = now_ms;
        Ok(prev)
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use tdl_protocol::{PeerIdKind, PeerRefData};

    use super::*;

    const ALL_STATES: [TransferState; 8] = [
        TransferState::Queued,
        TransferState::Resolving,
        TransferState::Running,
        TransferState::Paused,
        TransferState::WaitingRateLimit,
        TransferState::Completed,
        TransferState::Failed,
        TransferState::Canceled,
    ];

    fn arb_state() -> impl Strategy<Value = TransferState> {
        (0..8usize).prop_map(|i| ALL_STATES[i])
    }

    #[test]
    fn media_descriptor_and_transfer_id_roundtrip() {
        let id = TransferId::new();
        let parsed = TransferId::from_str(&id.to_string()).expect("parse uuid");
        assert_eq!(id, parsed);

        let msg = MessageSummary {
            id: 42,
            peer: PeerRefData {
                id: 100,
                kind: PeerIdKind::Channel,
                access_hash: Some(999),
            },
            from_id: None,
            reply_to_msg_id: None,
            reply_to_top_id: None,
            grouped_id: Some(77),
            date: 1_700_000_000,
            text: "caption".into(),
            media: Some(tdl_protocol::MediaSummary {
                file_name: Some("video.mp4".into()),
                mime_type: Some("video/mp4".into()),
                size: Some(4096),
                location: FileLocation::Document {
                    dc_id: 5,
                    id: 10,
                    access_hash: 20,
                    file_reference: vec![1, 2, 3],
                    thumb_size: None,
                },
                origin: OriginRef::Message {
                    peer: PeerRefData {
                        id: 100,
                        kind: PeerIdKind::Channel,
                        access_hash: Some(999),
                    },
                    message_id: 42,
                },
                video_meta: None,
                audio_meta: None,
            }),
            alt_videos: Vec::new(),
            views: None,
            forwards: None,
            mentioned: false,
            silent: false,
            from_scheduled: false,
            pinned: false,
            noforwards: false,
            entities: Vec::new(),
        };

        let desc = MediaDescriptor::try_from(msg).expect("convert");
        assert_eq!(desc.location.dc_id(), 5);
        assert_eq!(desc.file_name.as_deref(), Some("video.mp4"));
        assert_eq!(desc.mime_type.as_deref(), Some("video/mp4"));
        assert_eq!(desc.size, Some(4096));
    }

    #[test]
    fn transition_side_effects_are_enforced() {
        let mut task = TransferTask::new(Namespace::default(), TransferKind::Download, 1024, 100);
        assert_eq!(
            task.transition_to(TransferState::Running, 200).expect("ok"),
            TransferState::Queued
        );
        assert_eq!(task.attempt, 1);

        task.rate_limit_until_ms = Some(500);
        task.transition_to(TransferState::WaitingRateLimit, 250)
            .expect("ok");
        assert_eq!(task.rate_limit_until_ms, Some(500));

        task.transition_to(TransferState::Running, 500).expect("ok");
        assert_eq!(task.rate_limit_until_ms, None);
        assert_eq!(task.attempt, 2);

        task.transition_to(TransferState::Completed, 600)
            .expect("ok");
        assert!(task.state.is_terminal());
        assert!(task.transition_to(TransferState::Queued, 700).is_err());
    }

    #[test]
    fn utc_filename_stamp_formats_epoch_and_leap_boundaries() {
        assert_eq!(format_utc_filename_stamp(0), "1970-01-01-00_00_00");
        assert_eq!(
            format_utc_filename_stamp(1_709_251_199),
            "2024-02-29-23_59_59"
        );
        assert_eq!(
            format_utc_filename_stamp(1_709_251_200),
            "2024-03-01-00_00_00"
        );
        assert_eq!(
            format_utc_filename_stamp(4_107_542_399),
            "2100-02-28-23_59_59"
        );
        assert_eq!(
            format_utc_filename_stamp(4_107_542_400),
            "2100-03-01-00_00_00"
        );
    }

    proptest! {
        #[test]
        fn transfer_state_machine_invariants(steps in proptest::collection::vec(arb_state(), 1..40)) {
            let mut task = TransferTask::new(Namespace::default(), TransferKind::Download, 4096, 0);
            let mut now = 1i64;
            for next in steps {
                let prev = task.state;
                let allowed = TransferState::can_transition(prev, next);
                prop_assert_eq!(allowed, task.can_transition_to(next));
                if prev == next {
                    prop_assert!(!allowed);
                }
                if prev.is_terminal() {
                    prop_assert!(!allowed);
                }
                let res = task.transition_to(next, now);
                prop_assert_eq!(res.is_ok(), allowed);
                if allowed {
                    prop_assert_eq!(task.state, next);
                } else {
                    prop_assert_eq!(task.state, prev);
                }
                now += 10;
            }
        }
    }
}
