//! Errors a project operation can safely report to the studio.
use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
};
use thiserror::Error;

#[derive(Debug, Clone, Copy, Error)]
pub(crate) enum ProjectError {
    #[error("{0}")]
    BadRequest(&'static str),
    #[error("Set up sign-in to share apps in Lumi.")]
    SignInRequired,
    #[error("{0}")]
    NotFound(&'static str),
    #[error("{0}")]
    Conflict(&'static str),
    #[cfg(feature = "microvm")]
    #[error("Only a network operator can review port requests.")]
    OperatorRequired,
    #[cfg(feature = "microvm")]
    #[error(
        "Could not open {protocol} port {port}. Check the host address and whether the port is in use."
    )]
    PortUnavailable { protocol: &'static str, port: u16 },
    #[cfg(feature = "microvm")]
    #[error("All machines are busy. Wait a moment or stop an unused app and try again.")]
    Capacity,
    #[error("{0}")]
    Unavailable(&'static str),
    #[error("Lumi could not complete this project operation. Please try again.")]
    Internal,
}

impl ProjectError {
    fn status(self) -> StatusCode {
        match self {
            Self::BadRequest(_) => StatusCode::BAD_REQUEST,
            Self::SignInRequired => StatusCode::FORBIDDEN,
            Self::NotFound(_) => StatusCode::NOT_FOUND,
            Self::Conflict(_) => StatusCode::CONFLICT,
            #[cfg(feature = "microvm")]
            Self::PortUnavailable { .. } => StatusCode::CONFLICT,
            #[cfg(feature = "microvm")]
            Self::OperatorRequired => StatusCode::FORBIDDEN,
            #[cfg(feature = "microvm")]
            Self::Capacity => StatusCode::SERVICE_UNAVAILABLE,
            Self::Unavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
            Self::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

impl From<anyhow::Error> for ProjectError {
    fn from(error: anyhow::Error) -> Self {
        let public = error
            .downcast_ref::<Self>()
            .copied()
            .unwrap_or(Self::Internal);
        if public.status().is_server_error() {
            // The request span provides the trace ID. Error strings and chains
            // can contain project files, guest output or connection details.
            let io = error
                .downcast_ref::<std::io::Error>()
                .map(std::io::Error::kind);
            let sqlite = error
                .downcast_ref::<rusqlite::Error>()
                .and_then(rusqlite::Error::sqlite_error_code);
            let panic = error
                .downcast_ref::<tokio::task::JoinError>()
                .map(tokio::task::JoinError::is_panic);
            tracing::error!(io_error = ?io, sqlite_error = ?sqlite, task_panicked = panic, "Project operation failed");
        }
        public
    }
}

impl IntoResponse for ProjectError {
    fn into_response(self) -> Response {
        let mut response = (self.status(), self.to_string()).into_response();
        if self.status() == StatusCode::SERVICE_UNAVAILABLE {
            response.headers_mut().insert(
                axum::http::header::RETRY_AFTER,
                axum::http::HeaderValue::from_static("10"),
            );
        }
        response
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unclassified_errors_hide_private_details() {
        let error = ProjectError::from(anyhow::anyhow!("private guest output"));
        assert_eq!(
            error.to_string(),
            "Lumi could not complete this project operation. Please try again."
        );
        assert_eq!(
            error.into_response().status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    #[test]
    fn classified_errors_keep_their_status_through_context() {
        use ProjectError::*;
        for (error, status) in [
            (BadRequest("Unknown action."), StatusCode::BAD_REQUEST),
            (SignInRequired, StatusCode::FORBIDDEN),
            (NotFound("Version unavailable."), StatusCode::NOT_FOUND),
            (Conflict("Project changed."), StatusCode::CONFLICT),
            (
                Unavailable("Workspace unavailable."),
                StatusCode::SERVICE_UNAVAILABLE,
            ),
            (Internal, StatusCode::INTERNAL_SERVER_ERROR),
        ] {
            let cause = anyhow::anyhow!("private")
                .context(error)
                .context("private detail");
            let public = ProjectError::from(cause);
            assert_eq!(public.to_string(), error.to_string());
            assert_eq!(public.into_response().status(), status);
        }
    }
}
