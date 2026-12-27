//! Content types: reading a request's, and checking it against the accepted
//! ones.

use axum::http::HeaderMap;
use axum::http::header::CONTENT_TYPE;
use twite_core::{Error, Result};

/// Checks a declared content type against patterns such as `image/*`.
pub(crate) fn check_content_type(
    subject: &str,
    content_type: Option<&str>,
    accepted: &[&str],
) -> Result<()> {
    let matches = |actual: &str| {
        let essence = essence(actual);
        accepted
            .iter()
            .any(|pattern| match pattern.strip_suffix("/*") {
                Some("*") => true,
                Some(kind) => essence
                    .split_once('/')
                    .is_some_and(|(actual, _)| actual.eq_ignore_ascii_case(kind)),
                None => essence.eq_ignore_ascii_case(pattern),
            })
    };
    let expected = accepted
        .iter()
        .map(|pattern| format!("`{pattern}`"))
        .collect::<Vec<_>>()
        .join(", ");
    match content_type {
        Some(actual) if matches(actual) => Ok(()),
        Some(actual) => Err(Error::unsupported_media_type(format!(
            "{subject} has the content type `{actual}`; expected {expected}."
        ))),
        None => Err(Error::unsupported_media_type(format!(
            "{subject} has no content type; expected {expected}."
        ))),
    }
}

/// A content type's essence, `type/subtype`, without parameters.
pub(crate) fn essence(content_type: &str) -> &str {
    content_type.split(';').next().unwrap_or_default().trim()
}

/// The `Content-Type` header, if it is text.
pub(crate) fn content_type(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
}

#[cfg(test)]
mod tests {
    use super::{check_content_type, essence};

    #[test]
    fn content_types_match_exactly_by_kind_or_anything() {
        let accepts = |actual, accepted: &[&str]| check_content_type("The body", actual, accepted);

        assert!(accepts(Some("audio/wav"), &["audio/wav"]).is_ok());
        assert!(accepts(Some("Audio/WAV; rate=16000"), &["audio/wav"]).is_ok());
        assert!(accepts(Some("audio/ogg"), &["image/png", "audio/*"]).is_ok());
        assert!(accepts(Some("text/plain"), &["*/*"]).is_ok());

        let error = accepts(Some("image/png"), &["audio/*"]).unwrap_err();
        assert_eq!(
            error.message(),
            "The body has the content type `image/png`; expected `audio/*`."
        );
        let error = accepts(None, &["audio/*", "video/*"]).unwrap_err();
        assert_eq!(
            error.message(),
            "The body has no content type; expected `audio/*`, `video/*`."
        );
    }

    #[test]
    fn the_essence_drops_parameters() {
        assert_eq!(essence("text/plain; charset=utf-8"), "text/plain");
        assert_eq!(essence(" image/png "), "image/png");
    }
}
