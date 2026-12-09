//! Lazy re-ingest behind the v2 handle readers.
//!
//! A parser deploy does not rewrite stored documents at startup. The first handle read after that
//! deploy is therefore the first moment at which the server can both prove the old layout against
//! the new one and answer with a remap. This object performs that re-ingest through the ordinary
//! `open_document` pipeline, serialized per server so concurrent stale reads do not parse the same
//! source twice.
//!
//! A row written by *another* fingerprint is a deploy to recover from; a row carrying the
//! in-progress sentinel is a write that has not finished, and is never recovered from here. The
//! write that set it is already producing exactly those rows, and a read that started a second
//! ingest would re-arm the marker after `open` had answered — so a client reading alongside an
//! `open` with refresh would find the document unreadable again for another whole write.
//!
//! Which writer set the sentinel decides what such a read does, and the `reingest` lock tells them
//! apart. An `open` (or a crash-left sentinel) holds no lock: the read takes the lock at once,
//! sees the sentinel again under it, and answers `not_opened`, exactly as it would for a document
//! that was never opened. A deploy recovery *does* hold the lock for its whole write: the read
//! waits for it, re-checks, finds the recovered row and reads normally. So the sentinel is only
//! ever answered `not_opened` after the read owns the lock — never from the pre-lock check, where
//! a recovery that started a moment earlier would look exactly like a stalled write.

use std::sync::Arc;

use tokio::sync::Mutex;

use crate::application::open_document::{OpenDocumentCommand, OpenDocumentUseCase};
use crate::application::ports::{
    DocumentKeyRow, DocumentRepository, INGEST_IN_PROGRESS_FINGERPRINT, RetrievalOptions,
    TextUnitIndex,
};
use crate::application::reading_error::ReadingError;
use crate::application::short_handle::handle_checksum;

pub(crate) struct HandleRecovery {
    open_document: Arc<OpenDocumentUseCase>,
    repository: Arc<dyn DocumentRepository>,
    text_unit_index: Arc<dyn TextUnitIndex>,
    ingest_fingerprint: String,
    /// One lazy re-ingest at a time. Re-ingests are already serialized by SQLite, but this lock
    /// keeps duplicate parses and their peak memory off a concurrent burst of stale reads.
    reingest: Mutex<()>,
}

impl HandleRecovery {
    pub(crate) fn new(
        open_document: Arc<OpenDocumentUseCase>,
        repository: Arc<dyn DocumentRepository>,
        text_unit_index: Arc<dyn TextUnitIndex>,
        ingest_fingerprint: String,
    ) -> Self {
        Self {
            open_document,
            repository,
            text_unit_index,
            ingest_fingerprint,
            reingest: Mutex::new(()),
        }
    }

    pub(crate) fn accepts(&self, fingerprint: Option<&str>) -> bool {
        fingerprint == Some(self.ingest_fingerprint.as_str())
    }

    /// Whether this row is a write that has not finished: the sentinel a chunked ingest sets in its
    /// first transaction and replaces with the completion marker in its last. A crash leaves it
    /// behind, and the startup cleanup removes the partial rows it guards.
    ///
    /// It is never a fingerprint to re-ingest from. Nothing is stale about those rows — they are
    /// being written right now — and re-ingesting them costs a whole second parse and write that
    /// sets the sentinel again, which is what kept a concurrent reader from reading the document
    /// long after its `open` had answered. It is also not a fingerprint to answer from before
    /// taking the `reingest` lock: the writer may be this object's own deploy recovery, which holds
    /// that lock until its rows are complete.
    fn in_progress(row: &DocumentKeyRow) -> bool {
        row.ingest_fingerprint.as_deref() == Some(INGEST_IN_PROGRESS_FINGERPRINT)
    }

    /// The current document row behind `doc_key`, re-ingesting the stored source first when the
    /// row was written by another ingest fingerprint.
    ///
    /// The pre-lock check only takes a row this server accepts: an accepted row is readable, and
    /// anything else — another fingerprint, or the in-progress sentinel — has to be judged under
    /// the lock, where a recovery in flight is known to be one (it holds the lock) and the wait
    /// ends with the rows it wrote.
    pub(crate) async fn current_row(
        &self,
        doc_key: i64,
    ) -> Result<Option<DocumentKeyRow>, ReadingError> {
        let Some(row) = self.text_unit_index.document_key_row(doc_key).await? else {
            return Ok(None);
        };
        if self.accepts(row.ingest_fingerprint.as_deref()) {
            return Ok(Some(row));
        }

        let _guard = self.reingest.lock().await;
        let Some(mut row) = self.text_unit_index.document_key_row(doc_key).await? else {
            return Ok(None);
        };
        // Under the lock. A recovery that held it has finished: its completion marker is accepted
        // below. A write still in flight is one this object is not running — an `open`, or the
        // remains of a crash — so its sentinel answers `not_opened` and is never parsed again.
        if self.accepts(row.ingest_fingerprint.as_deref()) || Self::in_progress(&row) {
            return Ok(Some(row));
        }

        let Some(header) = self.repository.document_header(&row.document_id).await? else {
            return Ok(Some(row));
        };
        // An unreachable or undecodable source must not make today's stored rows less available
        // than they were before this feature. The checksum still binds the handle to those rows;
        // recovery is best-effort and simply absent when the source cannot be re-ingested.
        let Ok(opened) = self
            .open_document
            .execute(OpenDocumentCommand {
                source: header.source,
                options: RetrievalOptions {
                    auth_profile: None,
                    // A hit means the stored rows were already produced by this fingerprint; a miss
                    // re-ingests. Forcing a refresh here would parse every pre-feature document once
                    // merely to stamp its metadata.
                    force_refresh: false,
                },
            })
            .await
        else {
            return Ok(Some(row));
        };

        let Some(fresh) = self.text_unit_index.document_key_row(doc_key).await? else {
            return Ok(None);
        };
        if self.accepts(fresh.ingest_fingerprint.as_deref()) {
            return Ok(Some(fresh));
        }

        // The open-result cache can be current even when the row predates the metadata column (the
        // first deploy of this feature), because that cache already keyed results by the same ingest
        // fingerprint. In that case `open` is a hit and does not rewrite the row; stamp the metadata
        // once instead of parsing the document on every read.
        if opened.document_id == fresh.document_id {
            let opened_checksum = handle_checksum(
                &opened.document_id,
                &opened.normalized_document_hash,
                &opened.media_type,
            );
            self.text_unit_index
                .mark_ingest_fingerprint(
                    &fresh.document_id,
                    &self.ingest_fingerprint,
                    &opened_checksum,
                )
                .await?;
            row = DocumentKeyRow {
                document_id: fresh.document_id,
                ingest_fingerprint: Some(self.ingest_fingerprint.clone()),
            };
            return Ok(Some(row));
        }
        Ok(Some(fresh))
    }
}
