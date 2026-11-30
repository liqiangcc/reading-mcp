//! The v2 `search` tool: v1 lexical search, answered as handles a caller can read.
//!
//! The ranking is exactly the v1 `search_document` ranking. Each hit is converted to the handle of
//! the unit its resolved locator names — a sentence, a paragraph (a list item, blockquote, code
//! block or unsplit paragraph) or a section (a title match) — so `read(from=hit)` opens the unit the
//! match was found in, and the snippet is bounded so a hit costs a handful of tokens.

use std::sync::Arc;

use crate::application::handle_reading::resolve_header;
use crate::application::handle_recovery::HandleRecovery;
use crate::application::ports::{DocumentRepository, TextUnitIndex};
use crate::application::reading_error::ReadingError;
use crate::application::search_document::{
    SearchCandidateKind, SearchDocumentCommand, SearchDocumentUseCase,
};
use crate::application::short_handle::{
    SectionHandle, paragraph_handle, parse_handle, sentence_handle,
};
use crate::domain::SectionId;

/// The longest snippet a hit carries, in characters.
pub const MAX_SNIPPET_CHARS: usize = 120;
/// The default and largest `limit` a v2 search accepts.
pub const DEFAULT_SEARCH_LIMIT: usize = 10;
pub const MAX_SEARCH_LIMIT: usize = 50;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchReadingCommand {
    /// A document handle.
    pub doc: String,
    pub query: String,
    pub limit: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchReadingHit {
    /// The handle of the unit the match was found in: a sentence, paragraph or section handle.
    pub handle: String,
    pub snippet: String,
    /// What `handle` names, so a caller knows whether the hit is a sentence, a whole paragraph or
    /// a section reached by its title.
    pub kind: SearchCandidateKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchReadingResult {
    /// The number of units the query matches in the document — a sentence, a paragraph no
    /// sentence of which matched, or a section title — not the size of this page. It counts
    /// exactly the hits this tool can return, so a page that is not cut by `limit` holds them all.
    pub total: usize,
    /// The sections named by the hits, in first-hit order: (section handle, title).
    pub sections: Vec<(String, String)>,
    pub hits: Vec<SearchReadingHit>,
    /// Whether the strict all-token query matched nothing and the hits are the relaxed any-token
    /// ranking: some query tokens never matched. `false` when every hit is strict.
    pub relaxed: bool,
}

pub struct SearchReadingUseCase {
    repository: Arc<dyn DocumentRepository>,
    text_unit_index: Arc<dyn TextUnitIndex>,
    search_document: Arc<SearchDocumentUseCase>,
    handle_recovery: Option<Arc<HandleRecovery>>,
}

impl SearchReadingUseCase {
    pub fn new(
        repository: Arc<dyn DocumentRepository>,
        text_unit_index: Arc<dyn TextUnitIndex>,
        search_document: Arc<SearchDocumentUseCase>,
    ) -> Self {
        Self {
            repository,
            text_unit_index,
            search_document,
            handle_recovery: None,
        }
    }

    pub(crate) fn with_handle_recovery(mut self, recovery: Arc<HandleRecovery>) -> Self {
        self.handle_recovery = Some(recovery);
        self
    }

    pub async fn execute(
        &self,
        command: SearchReadingCommand,
    ) -> Result<SearchReadingResult, ReadingError> {
        if command.limit == 0 || command.limit > MAX_SEARCH_LIMIT {
            return Err(ReadingError::invalid(
                "limit",
                format!("limit must be between 1 and {MAX_SEARCH_LIMIT}"),
            ));
        }
        let handle = parse_handle(&command.doc).map_err(|error| {
            ReadingError::invalid(
                "doc",
                format!("doc must be a document handle: {}", error.message),
            )
        })?;
        let resolved = resolve_header(
            self.text_unit_index.as_ref(),
            &self.repository,
            &handle,
            self.handle_recovery.as_deref(),
        )
        .await?;

        let found = self
            .search_document
            .execute(SearchDocumentCommand {
                document_id: resolved.id().clone(),
                query: command.query,
                limit: command.limit,
            })
            .await?;

        let mut sections: Vec<(String, String)> = Vec::new();
        // Every returned hit with the section and paragraph it belongs to, so a paragraph hit that
        // duplicates a sentence hit of the same paragraph can be dropped after the loop. The scan
        // already drops that copy before it fills a page (it is not a retrievable hit), so this is
        // the guard for an index that reports the copy anyway.
        let mut pending: Vec<(SearchReadingHit, SectionId, Option<usize>)> = Vec::new();
        let mut sentence_paragraphs: Vec<(SectionId, usize)> = Vec::new();
        for hit in found.hits {
            // A paragraph copy is answered by the sentence that matched in it, so a prose
            // paragraph's copy is dropped below when one of its sentences is a hit.
            let paragraph_index = hit.text_locator.paragraph_index;
            let sentence_index = hit.text_locator.sentence_index;
            match hit.candidate_kind {
                // A sentence and a paragraph hit name a paragraph; a section hit names only the
                // section. A hit without the index its kind needs is not readable, so it is skipped.
                SearchCandidateKind::Sentence
                    if paragraph_index.is_none() || sentence_index.is_none() =>
                {
                    continue;
                }
                SearchCandidateKind::Paragraph if paragraph_index.is_none() => continue,
                _ => {}
            }
            let section_key = self
                .text_unit_index
                .section_key(resolved.id(), &hit.section_id)
                .await?
                .ok_or_else(|| {
                    ReadingError::stale_handle(format!(
                        "section {} has no stored section key",
                        hit.section_id.0
                    ))
                })?;
            let section = SectionHandle {
                document: resolved.handle.clone(),
                section_key,
            };
            let section_handle = section.to_string();
            if !sections.iter().any(|(known, _)| *known == section_handle) {
                sections.push((section_handle.clone(), hit.title));
            }
            let handle = match (hit.candidate_kind, paragraph_index, sentence_index) {
                (SearchCandidateKind::Sentence, Some(paragraph_index), Some(sentence_index)) => {
                    sentence_paragraphs.push((hit.section_id.clone(), paragraph_index));
                    sentence_handle(&section, paragraph_index, sentence_index)
                }
                (SearchCandidateKind::Paragraph, Some(paragraph_index), _) => {
                    paragraph_handle(&section, paragraph_index)
                }
                // A section hit is reached by its title; the section handle reads from its start.
                _ => section_handle,
            };
            pending.push((
                SearchReadingHit {
                    handle,
                    snippet: truncate_snippet(&hit.snippet),
                    kind: hit.candidate_kind,
                },
                hit.section_id,
                paragraph_index,
            ));
        }
        let hits = pending
            .into_iter()
            .filter(|(hit, section_id, paragraph_index)| {
                hit.kind != SearchCandidateKind::Paragraph
                    || !sentence_paragraphs
                        .iter()
                        .any(|(sentence_section, sentence_paragraph)| {
                            sentence_section == section_id
                                && Some(*sentence_paragraph) == *paragraph_index
                        })
            })
            .map(|(hit, _, _)| hit)
            .collect::<Vec<_>>();
        Ok(SearchReadingResult {
            total: found.total,
            sections,
            relaxed: found.relaxed,
            hits,
        })
    }
}

/// The first `MAX_SNIPPET_CHARS` characters of `snippet`, with an ellipsis when it was cut.
fn truncate_snippet(snippet: &str) -> String {
    let mut chars = snippet.chars();
    let head = chars.by_ref().take(MAX_SNIPPET_CHARS).collect::<String>();
    if chars.next().is_some() {
        let mut cut = head;
        cut.pop();
        cut.push('…');
        cut
    } else {
        head
    }
}
