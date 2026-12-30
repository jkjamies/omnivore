mod comment;
pub mod diff;
mod pr_client;
pub mod source;

pub use comment::{
    CommentThresholds, comment_marker, generate_comment, generate_comment_full,
    generate_comment_with_thresholds,
};
pub use diff::{PatchCoverage, PatchFileUncovered, compute_patch_coverage};
pub use pr_client::GitHubClient;
