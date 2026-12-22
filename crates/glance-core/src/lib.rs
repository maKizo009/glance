pub mod arena;
pub mod brand;
pub mod diff;
pub mod format;
pub mod model;
pub mod search;
pub mod security;
pub mod spatial;

pub use arena::{PruneOptions, StableIdRegistry, TreeArena};
pub use brand::BrandConfig;
pub use diff::{NodeChange, TreeDiff, compute_diff};
pub use format::{FormatOptions, estimate_tokens, format_diff, format_snapshot, format_windows};
pub use model::{
    ControlRole, NodeId, NodeSource, NodeState, PatternFlags, RawNode, Rect, WindowInfo,
};
pub use search::{FindMatch, FindOptions, FuzzyFinder, strip_diacritics};
pub use security::{
    AdminAccessMode, AdminPolicy, AdminPolicyStore, ElevationDecision, HardDenyReason,
    check_hard_denylist,
};
pub use spatial::{CoverageReport, OcrBox, SpatialGrid};
