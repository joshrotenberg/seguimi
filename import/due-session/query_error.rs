//! Errors shared by local session queries.

use std::{error::Error, fmt};

use crate::NoSession;

/// A local session query that could not be completed.
#[derive(Debug, PartialEq)]
#[non_exhaustive]
pub enum SessionError {
    /// No single session has the id that was given.
    Refused(NoSession),
    /// Something could not be read. The session is named when it is known.
    Failed {
        /// Human-readable description of the failed operation.
        message: String,
        /// Native ID of the session involved, if known.
        session_id: Option<String>,
    },
}

impl fmt::Display for SessionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(error) => error.fmt(formatter),
            Self::Failed { message, .. } => formatter.write_str(message),
        }
    }
}

impl Error for SessionError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Refused(error) => Some(error),
            Self::Failed { .. } => None,
        }
    }
}
