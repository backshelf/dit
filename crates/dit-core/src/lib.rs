//! The DAW-agnostic core of dit: the object model, the repository, diffs and remotes.

pub mod arrangement;
mod atomic;
pub mod daw;
pub mod deep_diff;
pub mod diff;
#[cfg(any(feature = "store", feature = "remote"))]
pub mod fingerprint;
#[cfg(feature = "remote")]
pub mod llm;
#[cfg(any(feature = "store", feature = "remote"))]
pub mod machine;
pub mod materialise;
pub mod merge;
pub mod meta;
pub mod openset;
#[cfg(feature = "remote")]
pub mod remote;
#[cfg(feature = "store")]
pub mod repo;
#[cfg(feature = "remote")]
pub mod repos;
pub mod store;
pub mod tree;

pub use arrangement::{
    Arrangement, ArrangementClip, ArrangementLocator, ArrangementTrack, MAX_ARRANGEMENT_CLIPS,
    MAX_ARRANGEMENT_LOCATORS, MAX_ARRANGEMENT_NAME_CHARS, arrangement,
};
pub use daw::{
    Backup, Daw, DawError, PartDiff, PartDiffContext, Registry, RegistryError, mask_tree,
    unmask_tree,
};
pub use deep_diff::{
    DeepAutomationDiff, DeepChangeStatus, DeepClipDiff, DeepClipKind, DeepDeviceDiff,
    DeepDeviceParamDiff, DeepDiff, DeepMidiSummary, DeepMixerDiff, DeepPartDiff, DeepRoutingDiff,
    DeepSectionDiff, DeepSendDiff, DeepTrackDiff, DeepValueChange, MAX_DEEP_AUTOMATION_PER_PART,
    MAX_DEEP_CLIPS_PER_TRACK, MAX_DEEP_DEVICES_PER_PART, MAX_DEEP_PARAMS_PER_DEVICE,
    MAX_DEEP_SECTIONS, MAX_DEEP_TRACKS, deep_diff,
};
pub use diff::{
    Clause, ClauseKind, DetailedDiff, DiffSummary, INITIAL_COMMIT, ScalarChange, SectionChange,
    TrackChange, TrackDetail, diff_trees, initial_clauses, replaced_samples, summary_clauses,
    summary_clauses_for_daw, summary_line, summary_line_for_daw,
};
pub use materialise::{MaterialiseError, materialise_xml};
pub use merge::{MergeOutcome, MergeReport, TrackConflict, TrackPick, TrackSideSummary};
pub use meta::{
    ClipCounts, PluginInfo, SampleKind, SampleRef, SetMeta, SetStructure, StructureTrack, TrackKind,
};
pub use openset::{KitStatus, LogState, OpenSet, ScriptKit, Signal, TitleHint};
#[cfg(feature = "store")]
pub use repo::{
    BRANCH_NAME_MAX, BROUGHT_IN, BranchInfo, Commit, CommitKind, DeletedBranch, HistoryEntry,
    ImportReport, MergeResult, MergeState, PendingHubOp, PushSamples, RebaseResult, RebaseState,
    RemoteBinding, RemoteTarget, RenamedBranch, RenamedSet, Repo, RepoError, Save, Segment,
    SetOutcome, Source, branch_file_name, check_branch_name, format_span, set_similarity,
};
#[cfg(feature = "remote")]
pub use repos::RepoList;
#[cfg(feature = "store")]
pub use store::Store;
pub use store::{
    LeafEntry, ObjectId, ObjectKind, ObjectRead, PACK_HEADER_LEN, PartEntry, RawPackHeader,
    StoreError, TreeObject, decode_chunked, decode_pack_header, decode_pack_header_raw,
    decode_tree, decode_tree_text_leaf_ids, encode_chunked, encode_pack_header, encode_pack_record,
    encode_part, encode_tree, read_leaf, read_tree, read_tree_object,
};
pub use tree::{Leaf, LeafKind, Part, PartKind, Tree, join};
