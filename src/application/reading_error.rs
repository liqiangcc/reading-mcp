//! The closed error vocabulary of the v2 `open` and `read` tools.
//!
//! The v1 tools keep their own `ApplicationError` mapping. The v2 tools speak only the codes of the
//! approved contract, so every failure passes through this type before it reaches the wire.

use crate::application::ports::{ApplicationError, SourceViewLimitDetail};

/// The v2 error codes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadingErrorCode {
    NotOpened,
    UnknownHandle,
    StaleHandle,
    TooLong,
    InvalidArgument,
    TooLarge,
    BlockedSource,
    FetchFailed,
    OcrRequired,
    Unreadable,
    Internal,
    EmptySection,
}

impl ReadingErrorCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotOpened => "not_opened",
            Self::UnknownHandle => "unknown_handle",
            Self::StaleHandle => "stale_handle",
            Self::TooLong => "too_long",
            Self::InvalidArgument => "invalid_argument",
            Self::TooLarge => "too_large",
            Self::BlockedSource => "blocked_source",
            Self::FetchFailed => "fetch_failed",
            Self::OcrRequired => "ocr_required",
            Self::Unreadable => "unreadable",
            Self::Internal => "internal",
            Self::EmptySection => "empty_section",
        }
    }
}

/// A v2 tool failure: a code, the field the caller must fix, and a short internal detail.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadingError {
    pub code: ReadingErrorCode,
    /// The request field that caused an `invalid_argument`, when one field is at fault.
    pub field: Option<&'static str>,
    /// Internal detail. Never sent as-is; the tool layer turns it into a Chinese hint.
    pub detail: String,
    /// The character count of the first item, for `too_long`.
    pub chars: Option<usize>,
    /// The page count of an `ocr_required` answer, when the parser measured it.
    pub pages: Option<usize>,
    /// The character count an `ocr_required` answer found, when the parser measured it.
    pub characters: Option<usize>,
    /// The rare-case payloads, all behind one box so the `Err` side of `Result` stays small:
    /// a source-view limit, a stale remap, or the next readable section of an empty section.
    pub detail_extra: Option<Box<ReadingErrorExtra>>,
}

/// The payload an error code carries only in its rare cases. Exactly one field is ever filled.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadingErrorExtra {
    /// The page, limit kind and numbers behind a source-view `too_large`
    /// answer, when the renderer reported them.
    pub source_view: Option<Box<SourceViewLimitDetail>>,
    /// The current handle a proven `stale_handle` remap names.
    pub retry_handle: Option<Box<String>>,
    /// The stale handle or cursor the caller sent, when the tool needs it to rebuild its arguments
    /// (`cite` replaces one element of its `at` array).
    pub retry_source: Option<Box<String>>,
    /// The first readable section after the empty one an `empty_section` answer names:
    /// `(handle, title)`, or `None` when the document has no readable section after it.
    pub empty_section_next: Option<Box<(String, String)>>,
}

impl ReadingErrorExtra {
    fn one(field: impl FnOnce(&mut Self)) -> Box<Self> {
        let mut extra = Self {
            source_view: None,
            retry_handle: None,
            retry_source: None,
            empty_section_next: None,
        };
        field(&mut extra);
        Box::new(extra)
    }
}

impl ReadingError {
    /// The source-view limit evidence, when the error carries it.
    pub fn source_view(&self) -> Option<&SourceViewLimitDetail> {
        self.detail_extra.as_deref()?.source_view.as_deref()
    }

    /// The proven current handle of a stale handle or cursor, when the error carries it.
    pub fn retry_handle(&self) -> Option<&str> {
        self.detail_extra
            .as_deref()?
            .retry_handle
            .as_deref()
            .map(String::as_str)
    }

    /// The stale handle or cursor the caller sent, when the error carries it.
    pub fn retry_source(&self) -> Option<&str> {
        self.detail_extra
            .as_deref()?
            .retry_source
            .as_deref()
            .map(String::as_str)
    }

    /// The first readable section after an empty section, `(handle, title)`, when there is one.
    pub fn empty_section_next(&self) -> Option<&(String, String)> {
        self.detail_extra.as_deref()?.empty_section_next.as_deref()
    }
}

impl ReadingError {
    pub fn new(code: ReadingErrorCode, detail: impl Into<String>) -> Self {
        Self {
            code,
            field: None,
            detail: detail.into(),
            chars: None,
            pages: None,
            characters: None,
            detail_extra: None,
        }
    }

    /// Attaches the proven current handle of a stale handle or cursor.
    pub fn with_retry(mut self, source: impl Into<String>, handle: impl Into<String>) -> Self {
        let source = Some(Box::new(source.into()));
        let handle = Some(Box::new(handle.into()));
        match self.detail_extra.as_deref_mut() {
            Some(extra) => {
                extra.retry_source = source;
                extra.retry_handle = handle;
            }
            None => {
                self.detail_extra = Some(ReadingErrorExtra::one(|extra| {
                    extra.retry_source = source;
                    extra.retry_handle = handle;
                }));
            }
        }
        self
    }

    pub fn invalid(field: &'static str, detail: impl Into<String>) -> Self {
        Self {
            field: Some(field),
            ..Self::new(ReadingErrorCode::InvalidArgument, detail)
        }
    }

    pub fn not_opened() -> Self {
        Self::new(
            ReadingErrorCode::NotOpened,
            "the document is not open in this server",
        )
    }

    pub fn unknown_handle(detail: impl Into<String>) -> Self {
        Self::new(ReadingErrorCode::UnknownHandle, detail)
    }

    pub fn stale_handle(detail: impl Into<String>) -> Self {
        Self::new(ReadingErrorCode::StaleHandle, detail)
    }

    /// The `from` named a section that carries no text. `next` is the first readable section the
    /// walk would have continued from, when one exists.
    pub fn empty_section(detail: impl Into<String>, next: Option<(String, String)>) -> Self {
        Self {
            detail_extra: next.map(|next| {
                ReadingErrorExtra::one(|extra| extra.empty_section_next = Some(Box::new(next)))
            }),
            ..Self::new(ReadingErrorCode::EmptySection, detail)
        }
    }

    pub fn too_long(chars: usize) -> Self {
        Self {
            chars: Some(chars),
            ..Self::new(
                ReadingErrorCode::TooLong,
                format!("the first item contains {chars} characters"),
            )
        }
    }
}

impl From<ApplicationError> for ReadingError {
    fn from(error: ApplicationError) -> Self {
        let detail = error.to_string();
        // `ocr_required` keeps the parser's evidence, so the v2 hint can say what the source lacks.
        // The layout backend's worker path measures neither count and stays unmeasured.
        // `source_view` keeps the renderer's limit evidence the same way, so the
        // hint names the page, the limit and the two numbers.
        let (pages, characters, detail_extra) = match &error {
            ApplicationError::OcrRequired(evidence) => (evidence.pages, evidence.characters, None),
            ApplicationError::SourceViewLimitExceeded(detail) => (
                None,
                None,
                Some(ReadingErrorExtra::one(|extra| {
                    extra.source_view = Some(Box::new(*detail))
                })),
            ),
            _ => (None, None, None),
        };
        // No wildcard arm: a new `ApplicationError` variant must pick its v2 code here.
        let code = match &error {
            ApplicationError::DocumentNotFound => ReadingErrorCode::NotOpened,
            ApplicationError::SectionNotFound => ReadingErrorCode::UnknownHandle,
            ApplicationError::StaleDocument(_)
            | ApplicationError::StaleLocator(_)
            | ApplicationError::StaleStructure(_) => ReadingErrorCode::StaleHandle,
            ApplicationError::InvalidRequest(_)
            | ApplicationError::InvalidLocator(_)
            | ApplicationError::InvalidCursor(_)
            | ApplicationError::StaleCursor(_)
            | ApplicationError::CursorTargetMismatch(_)
            | ApplicationError::CursorEncodingFailed(_) => ReadingErrorCode::InvalidArgument,
            ApplicationError::ResourceLimitExceeded(_)
            | ApplicationError::OcrResourceLimit
            | ApplicationError::SourceViewLimitExceeded(_) => ReadingErrorCode::TooLarge,
            ApplicationError::BlockedSource(_) | ApplicationError::AuthenticationFailed(_) => {
                ReadingErrorCode::BlockedSource
            }
            ApplicationError::OcrRequired(_)
            | ApplicationError::OcrNoSupportedProjection
            | ApplicationError::OcrFailed
            | ApplicationError::OcrUnavailable => ReadingErrorCode::OcrRequired,
            ApplicationError::RetrievalFailed(_)
            | ApplicationError::OcrBusy
            | ApplicationError::OcrTimeout => ReadingErrorCode::FetchFailed,
            ApplicationError::ParseFailed(_) | ApplicationError::UnsupportedTextEncoding(_) => {
                ReadingErrorCode::Unreadable
            }
            ApplicationError::RepositoryFailed(_)
            | ApplicationError::CacheFailed(_)
            | ApplicationError::IndexFailed(_)
            | ApplicationError::TextUnitIndexFailed(_)
            | ApplicationError::SourceViewFailed(_) => ReadingErrorCode::Internal,
        };
        Self {
            pages,
            characters,
            detail_extra,
            ..Self::new(code, detail)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ReadingErrorCode;

    #[test]
    fn codes_are_the_contract_strings() {
        assert_eq!(ReadingErrorCode::NotOpened.as_str(), "not_opened");
        assert_eq!(ReadingErrorCode::UnknownHandle.as_str(), "unknown_handle");
        assert_eq!(ReadingErrorCode::StaleHandle.as_str(), "stale_handle");
        assert_eq!(ReadingErrorCode::TooLong.as_str(), "too_long");
        assert_eq!(
            ReadingErrorCode::InvalidArgument.as_str(),
            "invalid_argument"
        );
        assert_eq!(ReadingErrorCode::TooLarge.as_str(), "too_large");
        assert_eq!(ReadingErrorCode::BlockedSource.as_str(), "blocked_source");
        assert_eq!(ReadingErrorCode::FetchFailed.as_str(), "fetch_failed");
        assert_eq!(ReadingErrorCode::OcrRequired.as_str(), "ocr_required");
        assert_eq!(ReadingErrorCode::Unreadable.as_str(), "unreadable");
        assert_eq!(ReadingErrorCode::Internal.as_str(), "internal");
        assert_eq!(ReadingErrorCode::EmptySection.as_str(), "empty_section");
    }
}
