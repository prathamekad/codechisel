use std::path::PathBuf;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ChiselError {
    #[error("path does not exist: {0}")]
    PathNotFound(PathBuf),

    #[error("path escapes repository root: {path} (root: {root})")]
    PathOutsideRoot { path: PathBuf, root: PathBuf },

    #[error("invalid argument: {0}")]
    InvalidArgument(String),

    #[error("not inside a git repository: {0} (pass --all or explicit paths to scan without git)")]
    NotAGitRepo(PathBuf),

    #[error("git command failed: {0}")]
    GitFailed(String),

    #[error("io error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("parser initialization failed for {language}: {message}")]
    ParserInit { language: String, message: String },

    #[error("verification command failed to spawn: {0}")]
    VerifySpawn(String),

    #[error("invalid config {}: {message}", path.display())]
    InvalidConfig { path: PathBuf, message: String },
}

pub type Result<T> = std::result::Result<T, ChiselError>;
