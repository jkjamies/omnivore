mod comment;
pub mod diff;
mod pr_client;
pub mod source;

pub use comment::{
    comment_marker, generate_comment, generate_comment_full, generate_comment_with_thresholds,
    CommentThresholds,
};
pub use diff::{compute_patch_coverage, PatchCoverage, PatchFileUncovered};
pub use pr_client::GitHubClient;
