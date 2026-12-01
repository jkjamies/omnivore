mod comment;
mod pr_client;
pub mod source;

pub use comment::{
    comment_marker, generate_comment, generate_comment_with_thresholds, CommentThresholds,
};
pub use pr_client::GitHubClient;
