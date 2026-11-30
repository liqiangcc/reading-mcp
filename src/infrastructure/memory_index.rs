use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};

use async_trait::async_trait;

use crate::application::ports::{
    ApplicationError, LEXICAL_TOKENIZER_VERSION, LexicalScanResult, LexicalSearchHit, SearchHit,
    SearchHitKind, SearchIndex,
};
use crate::domain::{
    Document, DocumentId, DocumentSegmentation, NormalizedDocumentHash, SectionId,
};

use super::lexical::{
    LexicalCandidate, LexicalQuery, MAX_SNIPPET_CHARS, build_lexical_candidates, compare_hits,
    diversity_permutation, lexical_candidates_from_units, match_snippet, relaxed_score_candidate,
    score_candidate,
};

#[derive(Default)]
pub struct InMemorySearchIndex {
    documents: RwLock<HashMap<DocumentId, Vec<LexicalCandidate>>>,
}

impl InMemorySearchIndex {
    fn store_candidates(
        &self,
        document_id: &DocumentId,
        candidates: Vec<LexicalCandidate>,
    ) -> Result<(), ApplicationError> {
        self.documents
            .write()
            .map_err(|_| ApplicationError::IndexFailed("search index lock poisoned".into()))?
            .insert(document_id.clone(), candidates);
        Ok(())
    }
}

#[async_trait]
impl SearchIndex for InMemorySearchIndex {
    fn supports_precise_lexical_candidates(&self) -> bool {
        true
    }

    fn tokenizer_version(&self) -> &'static str {
        LEXICAL_TOKENIZER_VERSION
    }

    async fn index(&self, document: &Document) -> Result<(), ApplicationError> {
        let candidates = build_lexical_candidates(document)?;
        self.store_candidates(&document.id, candidates)
    }

    async fn index_with_segmentation(
        &self,
        document: Arc<Document>,
        normalized_document_hash: NormalizedDocumentHash,
        segmentation: Arc<DocumentSegmentation>,
    ) -> Result<(), ApplicationError> {
        let (paragraphs, sentences) =
            segmentation.materialize(&document, &normalized_document_hash);
        let candidates =
            lexical_candidates_from_units(&document, &paragraphs.units, &sentences.units);
        self.store_candidates(&document.id, candidates)
    }

    async fn search(
        &self,
        document_id: &DocumentId,
        query: &str,
        limit: usize,
    ) -> Result<Vec<SearchHit>, ApplicationError> {
        Ok(self
            .search_lexical(document_id, query, limit)
            .await?
            .hits
            .into_iter()
            .map(|hit| SearchHit {
                section_id: hit.section_id,
                title: hit.title,
                source: hit.source,
                snippet: hit.snippet,
                score: hit.score,
                location: hit.location,
            })
            .collect())
    }

    async fn search_lexical(
        &self,
        document_id: &DocumentId,
        query: &str,
        limit: usize,
    ) -> Result<LexicalScanResult, ApplicationError> {
        if query.trim().is_empty() {
            return Err(ApplicationError::InvalidRequest(
                "search query must not be empty".into(),
            ));
        }
        if limit == 0 {
            return Ok(LexicalScanResult {
                hits: vec![],
                total: 0,
                relaxed: false,
            });
        }

        let documents = self
            .documents
            .read()
            .map_err(|_| ApplicationError::IndexFailed("search index lock poisoned".into()))?;
        let candidates = documents
            .get(document_id)
            .ok_or(ApplicationError::DocumentNotFound)?;

        let Some(lexical) = LexicalQuery::new(query) else {
            return Err(ApplicationError::InvalidRequest(
                "search query must contain searchable terms".into(),
            ));
        };
        let mut scored = candidates
            .iter()
            .filter_map(|candidate| {
                score_candidate(candidate, &lexical).map(|score| (candidate, score))
            })
            .collect::<Vec<_>>();
        // Strict all-token match is authoritative. Only when it yields nothing
        // on a multi-token query do we fall back to a deterministic any-token
        // (OR) ranking; single-token queries are never relaxed. The result then says so: the
        // caller must know some query tokens never matched.
        let mut relaxed = false;
        if scored.is_empty() && lexical.token_count() > 1 {
            scored = candidates
                .iter()
                .filter_map(|candidate| {
                    relaxed_score_candidate(candidate, &lexical).map(|score| (candidate, score))
                })
                .collect::<Vec<_>>();
            relaxed = true;
        }
        // A paragraph copy is answered by the sentence that matched in it, so the copy is neither
        // a retrievable hit nor a match: it would take a page slot from a unit the caller can read.
        let matched_paragraphs: HashSet<(SectionId, usize)> = scored
            .iter()
            .filter(|(candidate, _)| candidate.candidate_kind == SearchHitKind::Sentence)
            .filter_map(|(candidate, _)| {
                candidate
                    .text_locator
                    .paragraph_index
                    .map(|paragraph| (candidate.section_id.clone(), paragraph))
            })
            .collect();
        let scored = scored
            .into_iter()
            .filter(|(candidate, _)| {
                candidate.candidate_kind != SearchHitKind::Paragraph
                    || !candidate
                        .text_locator
                        .paragraph_index
                        .is_some_and(|paragraph| {
                            matched_paragraphs.contains(&(candidate.section_id.clone(), paragraph))
                        })
            })
            .collect::<Vec<_>>();
        // Every retrievable matching unit counts: a sentence, a paragraph no sentence of which
        // matched, or a section title.
        let total = scored.len();
        let mut hits = scored
            .into_iter()
            .map(|(candidate, score)| LexicalSearchHit {
                section_id: candidate.section_id.clone(),
                title: candidate.title.clone(),
                source: candidate.source.clone(),
                snippet: match_snippet(&candidate.searchable_text, query, MAX_SNIPPET_CHARS),
                score,
                location: candidate.location.clone(),
                candidate_kind: candidate.candidate_kind,
                text_locator: candidate.text_locator.clone(),
                tokenizer_version: LEXICAL_TOKENIZER_VERSION.into(),
            })
            .collect::<Vec<_>>();

        hits.sort_by(compare_hits);
        let order = diversity_permutation(&hits, |hit| &hit.section_id);
        let mut hits: Vec<LexicalSearchHit> = {
            let mut slots: Vec<Option<LexicalSearchHit>> = hits.into_iter().map(Some).collect();
            order
                .into_iter()
                .take(limit)
                .map(|index| slots[index].take().expect("a hit is taken once"))
                .collect()
        };
        hits.shrink_to_fit();
        Ok(LexicalScanResult {
            hits,
            total,
            relaxed,
        })
    }
}
