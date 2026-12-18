use serde::{Deserialize, Serialize};

use crate::deep_diff::DeepTrackDiff;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TrackPick {
    Ours,
    Theirs,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackSideSummary {
    pub name: String,
    pub kind: String,
    pub devices: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(default)]
    pub deleted: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackConflict {
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_id: Option<i64>,
    pub name: String,
    pub kind: String,
    pub ours: TrackSideSummary,
    pub theirs: TrackSideSummary,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ours_diff: Option<DeepTrackDiff>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theirs_diff: Option<DeepTrackDiff>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MergeReport {
    pub tracks_added_from_theirs: Vec<String>,
    pub tracks_taken_from_theirs: Vec<String>,
    pub tracks_removed_from_theirs: Vec<String>,
    pub tracks_kept_from_ours: Vec<String>,
    pub conflicts: Vec<TrackConflict>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum MergeOutcome {
    Clean {
        document: Vec<u8>,
        report: MergeReport,
    },
    Conflicts {
        conflicts: Vec<TrackConflict>,
        report: MergeReport,
    },
}
