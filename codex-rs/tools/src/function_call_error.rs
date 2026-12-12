use thiserror::Error;

/// Error returned while executing a model-visible tool invocation.
#[derive(Debug, Error, PartialEq)]
pub enum FunctionCallError {
    #[error("{0}")]
    RespondToModel(String),
    #[error("LocalShellCall without call_id or id")]
    MissingLocalShellCallId,
    /// Preparation failed before the underlying action executed.
    #[error("{0}")]
    FailedBeforeExecution(String),
    /// The tool was stopped before its underlying action executed.
    #[error("{0}")]
    Blocked(String),
    #[error("Fatal error: {0}")]
    Fatal(String),
}
