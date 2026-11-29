use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;

use super::lexical::{
    LEXICAL_SEARCH_INDEX_VERSION, LexicalQuery, MAX_SNIPPET_CHARS, diversity_permutation,
    fold_lower, match_snippet, score_with_query, text_unit_location,
};
use super::sqlite::{
    MatchMode, ScanOptions, ScannedUnitHit, SqliteDocumentRepository, SqliteTextUnitIndex,
};
use crate::application::get_text_units::EffectiveTextUnitKind;
use crate::application::ports::{
    ApplicationError, DocumentRepository, LEXICAL_TOKENIZER_VERSION, LexicalScanResult,
    LexicalSearchHit, OwnedStreamUnit, SearchHit, SearchHitKind, SearchIndex, TextUnitIndex,
};
use crate::domain::{
    Document, DocumentId, DocumentSegmentation, NormalizedDocumentHash, Section, SectionId,
    TextLocator,
};

/// The most folded titles the memo holds; a fuller map is dropped rather than grown without a bound.
const FOLDED_TITLE_MEMO_CAP: usize = 8192;

/// Lexical search over the stored section text: no full-text index is built, the candidates are found by
/// scanning `section_text_v3` and the unit boundaries of `section_layout_v2`.
pub struct SqliteSearchIndex {
    repository: Arc<dyn DocumentRepository>,
    units: Arc<SqliteTextUnitIndex>,
    /// The folded, lowercased form of every section title already answered, keyed by the title.
    /// `collect_section_hits` needs it once per section per query, and the fold of a title is a pure
    /// function of it, so one memo turns a per-query scan of every title into one lookup.
    folded_titles: std::sync::Mutex<std::collections::HashMap<Box<str>, Arc<str>>>,
}

impl SqliteSearchIndex {
    pub fn new(repository: Arc<dyn DocumentRepository>, units: Arc<SqliteTextUnitIndex>) -> Self {
        Self {
            repository,
            units,
            folded_titles: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    /// The folded, lowercased form of one section title, memoized across queries.
    fn folded_title(&self, title: &str) -> Arc<str> {
        if let Ok(mut memo) = self.folded_titles.lock() {
            if let Some(folded) = memo.get(title) {
                return Arc::clone(folded);
            }
            let folded: Arc<str> = Arc::from(fold_lower(title).as_ref());
            if memo.len() >= FOLDED_TITLE_MEMO_CAP {
                memo.clear();
            }
            memo.insert(Box::from(title), Arc::clone(&folded));
            return folded;
        }
        Arc::from(fold_lower(title).as_ref())
    }

    /// Opens its own repository and text-unit store on `path` (tests, tools).
    pub fn open(path: impl AsRef<Path>) -> Result<Self, ApplicationError> {
        let path = path.as_ref();
        let repository = Arc::new(SqliteDocumentRepository::open(path)?);
        let units = Arc::new(SqliteTextUnitIndex::open(path)?);
        Ok(Self::new(repository, units))
    }

    /// Stores the segmentation of `document` unless its units are already stored for the same
    /// normalized hash.
    async fn ensure_segmentation(
        &self,
        document: Arc<Document>,
        normalized_document_hash: NormalizedDocumentHash,
        segmentation: Arc<DocumentSegmentation>,
    ) -> Result<(), ApplicationError> {
        if self.units.stored_unit_hash(&document.id).await?.as_ref()
            == Some(&normalized_document_hash)
        {
            return Ok(());
        }
        self.units
            .replace_document_segmentation(&document, segmentation)
            .await
    }

    /// One strict or relaxed pass: the section title hits and the paragraph and sentence hits,
    /// diversity-ordered and truncated, plus the count of retrievable matching units. The count
    /// comes from the scan alone and the title matches are added here, because the scan counts
    /// only the units whose text it scanned.
    #[allow(clippy::too_many_arguments)]
    async fn scan_pass(
        &self,
        document: &Document,
        normalized_document_hash: &NormalizedDocumentHash,
        raw_query: &str,
        query: &Arc<LexicalQuery>,
        mode: MatchMode,
        limit: usize,
        options: ScanOptions,
    ) -> Result<(Vec<LexicalSearchHit>, usize), ApplicationError> {
        let mut titles = Vec::new();
        for section in &document.root_sections {
            collect_section_hits(
                document,
                section,
                normalized_document_hash,
                raw_query,
                query,
                mode,
                &mut titles,
                &mut |title| self.folded_title(title),
            );
        }

        let Some((section_ids, scanned, matches)) = self
            .units
            .scan_lexical(
                &document.id,
                normalized_document_hash,
                Arc::clone(query),
                mode,
                limit,
                options,
            )
            .await?
        else {
            return Err(ApplicationError::DocumentNotFound);
        };

        // The scan's hits and the title hits share one ordering — score, kind, section id, unit
        // start — which is exactly the order `compare_hits` gives the converted hits, so the
        // merged order is the sorted order the diversity permutation expects. Conversion is lazy:
        // a unit hit is read from the store only when it survives the truncation.
        let titles_len = titles.len();
        let mut pending: Vec<PendingHit> = scanned
            .into_iter()
            .map(|hit| {
                let section_id = section_ids[hit.section].clone();
                PendingHit {
                    score: hit.score,
                    kind: hit.kind,
                    start: hit.start,
                    section_id,
                    payload: PendingPayload::Unit(hit),
                }
            })
            .collect();
        for title in titles {
            pending.push(PendingHit {
                score: title.score,
                kind: title.candidate_kind,
                start: title
                    .text_locator
                    .normalized_range
                    .map(|range| range.start())
                    .unwrap_or_default(),
                section_id: title.section_id.clone(),
                payload: PendingPayload::Title(Box::new(title)),
            });
        }
        // The scan already returns its hits in this exact order, so the sort only merges the rare
        // title hits in; without them the input order already is the sorted order.
        if titles_len > 0 {
            pending.sort_by(compare_pending);
        }

        // The best hit per section first, then the second hits: a page of `limit` covers up to
        // `limit` sections instead of one section's whole match list. Truncating after this
        // reordering is why the scan keeps up to `limit` hits per section rather than overall.
        let order = diversity_permutation(&pending, |hit| &hit.section_id);
        let mut slots: Vec<Option<PendingPayload>> =
            pending.into_iter().map(|hit| Some(hit.payload)).collect();
        let mut hits = Vec::new();
        for index in order.into_iter().take(limit) {
            match slots[index].take().expect("a pending hit is taken once") {
                PendingPayload::Title(title) => hits.push(*title),
                PendingPayload::Unit(hit) => {
                    hits.push(
                        self.unit_hit(document, &section_ids, raw_query, hit)
                            .await?,
                    );
                }
            }
        }
        Ok((hits, matches + titles_len))
    }

    /// The converted hit of one scanned unit: its stored text, snippet and canonical locator.
    async fn unit_hit(
        &self,
        document: &Document,
        section_ids: &[SectionId],
        raw_query: &str,
        hit: ScannedUnitHit,
    ) -> Result<LexicalSearchHit, ApplicationError> {
        let ScannedUnitHit {
            section,
            kind,
            paragraph_index,
            sentence_index,
            score,
            ..
        } = hit;
        let section_id = section_ids[section].clone();
        let found = document.find_section(&section_id).ok_or_else(|| {
            ApplicationError::IndexFailed(format!(
                "search hit section {} is missing from the canonical document",
                section_id.0
            ))
        })?;
        let (unit_kind, wanted_sentence) = match kind {
            SearchHitKind::Paragraph => (EffectiveTextUnitKind::Paragraph, None),
            SearchHitKind::Sentence => (EffectiveTextUnitKind::Sentence, sentence_index),
            SearchHitKind::Section => {
                return Err(ApplicationError::IndexFailed(
                    "a lexical scan must not report a section unit".into(),
                ));
            }
        };
        let unit = self
            .units
            .section_unit(
                &document.id,
                &section_id,
                unit_kind,
                paragraph_index,
                wanted_sentence,
            )
            .await?
            .ok_or_else(|| {
                ApplicationError::IndexFailed(format!(
                    "search unit {paragraph_index}{} of section {} is not stored",
                    wanted_sentence
                        .map(|sentence| format!("#sentence:{sentence}"))
                        .unwrap_or_default(),
                    section_id.0
                ))
            })?;
        Ok(convert_unit_hit(document, found, unit, raw_query, score))
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_section_hits(
    document: &Document,
    section: &Section,
    normalized_document_hash: &NormalizedDocumentHash,
    raw_query: &str,
    query: &LexicalQuery,
    mode: MatchMode,
    hits: &mut Vec<LexicalSearchHit>,
    folded_title: &mut dyn FnMut(&str) -> Arc<str>,
) {
    let lowered = folded_title(&section.title);
    let score = match mode {
        MatchMode::Strict => {
            if query.strict_match(&section.title, &lowered) {
                Some(score_with_query(
                    query,
                    &lowered,
                    SearchHitKind::Section,
                    query.token_count(),
                    None,
                ))
            } else {
                None
            }
        }
        MatchMode::Relaxed => {
            let matched = query.relaxed_count(&section.title, &lowered);
            if matched > 0 {
                Some(score_with_query(
                    query,
                    &lowered,
                    SearchHitKind::Section,
                    matched,
                    None,
                ))
            } else {
                None
            }
        }
    };
    if let Some(score) = score {
        hits.push(LexicalSearchHit {
            section_id: section.id.clone(),
            title: section.title.clone(),
            source: document.source.clone(),
            snippet: match_snippet(&section.title, raw_query, MAX_SNIPPET_CHARS),
            score,
            location: section.location.clone(),
            candidate_kind: SearchHitKind::Section,
            text_locator: TextLocator::for_section_with_hash(
                document,
                section,
                normalized_document_hash,
            ),
            tokenizer_version: LEXICAL_TOKENIZER_VERSION.into(),
        });
    }
    for child in &section.children {
        collect_section_hits(
            document,
            child,
            normalized_document_hash,
            raw_query,
            query,
            mode,
            hits,
            folded_title,
        );
    }
}

/// One hit waiting for the diversity ordering: a scanned unit not yet converted (so the store read
/// and the snippet happen only for hits that make the page) or an already-built section title hit.
enum PendingPayload {
    Unit(ScannedUnitHit),
    // Boxed: a title hit is rare and large, while a scanned unit is small and numerous.
    Title(Box<LexicalSearchHit>),
}

struct PendingHit {
    score: f32,
    kind: SearchHitKind,
    start: usize,
    section_id: SectionId,
    payload: PendingPayload,
}

/// The total order `compare_hits` gives the converted hits: score, then kind, then section id,
/// then the start of the unit.
fn compare_pending(left: &PendingHit, right: &PendingHit) -> std::cmp::Ordering {
    right
        .score
        .total_cmp(&left.score)
        .then_with(|| {
            super::lexical::candidate_kind_order(left.kind)
                .cmp(&super::lexical::candidate_kind_order(right.kind))
        })
        .then_with(|| left.section_id.0.cmp(&right.section_id.0))
        .then_with(|| left.start.cmp(&right.start))
}

fn convert_unit_hit(
    document: &Document,
    section: &Section,
    unit: OwnedStreamUnit,
    raw_query: &str,
    score: f32,
) -> LexicalSearchHit {
    match unit {
        OwnedStreamUnit::Paragraph(paragraph) => LexicalSearchHit {
            section_id: section.id.clone(),
            title: section.title.clone(),
            source: document.source.clone(),
            snippet: match_snippet(&paragraph.text, raw_query, MAX_SNIPPET_CHARS),
            score,
            location: text_unit_location(section, paragraph.paragraph_index, None),
            candidate_kind: SearchHitKind::Paragraph,
            text_locator: TextLocator::for_paragraph(document, section, &paragraph),
            tokenizer_version: LEXICAL_TOKENIZER_VERSION.into(),
        },
        OwnedStreamUnit::Sentence(sentence) => LexicalSearchHit {
            section_id: section.id.clone(),
            title: section.title.clone(),
            source: document.source.clone(),
            snippet: match_snippet(&sentence.text, raw_query, MAX_SNIPPET_CHARS),
            score,
            location: text_unit_location(
                section,
                sentence.paragraph_index,
                Some(sentence.sentence_index),
            ),
            candidate_kind: SearchHitKind::Sentence,
            text_locator: TextLocator::for_sentence(document, section, &sentence),
            tokenizer_version: LEXICAL_TOKENIZER_VERSION.into(),
        },
    }
}

#[async_trait]
impl SearchIndex for SqliteSearchIndex {
    fn tokenizer_version(&self) -> &'static str {
        LEXICAL_TOKENIZER_VERSION
    }

    fn index_version(&self) -> &'static str {
        LEXICAL_SEARCH_INDEX_VERSION
    }

    fn prewarm(&self, document_id: &DocumentId, normalized_document_hash: &NormalizedDocumentHash) {
        self.units
            .prewarm_scan_text(document_id, normalized_document_hash);
    }

    async fn index(&self, document: &Document) -> Result<(), ApplicationError> {
        let segmentation = Arc::new(document.try_segmentation().map_err(|error| {
            ApplicationError::IndexFailed(format!(
                "cannot build lexical candidates from persisted block evidence: {error}"
            ))
        })?);
        let normalized_document_hash = document.normalized_document_hash();
        self.ensure_segmentation(
            Arc::new(document.clone()),
            normalized_document_hash,
            segmentation,
        )
        .await
    }

    async fn index_with_segmentation(
        &self,
        document: Arc<Document>,
        normalized_document_hash: NormalizedDocumentHash,
        segmentation: Arc<DocumentSegmentation>,
    ) -> Result<(), ApplicationError> {
        self.ensure_segmentation(document, normalized_document_hash, segmentation)
            .await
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
        self.search_lexical_with_options(document_id, query, limit, ScanOptions::production())
            .await
    }

    async fn search_lexical_in(
        &self,
        document: &Document,
        normalized_document_hash: &NormalizedDocumentHash,
        query: &str,
        limit: usize,
    ) -> Result<LexicalScanResult, ApplicationError> {
        self.search_lexical_in_with_options(
            document,
            normalized_document_hash,
            query,
            limit,
            ScanOptions::production(),
        )
        .await
    }
}

impl SqliteSearchIndex {
    /// Test only: the whole warm of one document, synchronously and at most `steps` sections.
    #[doc(hidden)]
    pub fn prewarm_blocking(
        &self,
        document_id: &DocumentId,
        normalized_document_hash: &NormalizedDocumentHash,
        steps: usize,
    ) -> Result<usize, ApplicationError> {
        self.units
            .prewarm_scan_text_blocking(document_id, normalized_document_hash, steps)
    }

    /// Test only: how many section texts the scan text cache holds, and whether the document it
    /// holds outgrew the cap. `None` when nothing is cached.
    #[doc(hidden)]
    pub fn scan_text_cache_state(&self) -> Option<(usize, bool)> {
        self.units.scan_text_cache_state()
    }

    /// Test only: the warm bounded by `budget_ms` like the background one (`0` warms nothing).
    #[doc(hidden)]
    pub fn prewarm_blocking_budgeted(
        &self,
        document_id: &DocumentId,
        normalized_document_hash: &NormalizedDocumentHash,
        budget_ms: u64,
        steps: usize,
    ) -> Result<usize, ApplicationError> {
        self.units.prewarm_scan_text_bounded_blocking(
            document_id,
            normalized_document_hash,
            budget_ms,
            steps,
        )
    }

    /// Test only: holds the store's foreground signal, so a test can prove the warm yields.
    #[doc(hidden)]
    pub fn hold_foreground(&self) -> impl Drop + '_ {
        self.units.hold_foreground()
    }

    /// [`SearchIndex::search_lexical`] with the scan's cache, thread count and pruning spelled out.
    /// The plain options — no cache, one thread, no pruning — are the scan of R2c step 3, so tests
    /// can prove the fast scan equal to it.
    #[doc(hidden)]
    pub async fn search_lexical_with_options(
        &self,
        document_id: &DocumentId,
        query: &str,
        limit: usize,
        options: ScanOptions,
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
        // A caller that has no document in hand (a standalone index, a test) loads it here, light:
        // the scan reads section ids and titles and takes the text from `section_text_v3`.
        let Some((document, normalized_document_hash)) = self
            .repository
            .get_rebuilt_with_hash(document_id, false)
            .await?
        else {
            return Err(ApplicationError::DocumentNotFound);
        };
        self.search_lexical_in_with_options(
            &document,
            &normalized_document_hash,
            query,
            limit,
            options,
        )
        .await
    }

    /// The scan over `document`, which the caller already loaded. This is the same scan as
    /// [`Self::search_lexical_with_options`] without the document load.
    pub async fn search_lexical_in_with_options(
        &self,
        document: &Document,
        normalized_document_hash: &NormalizedDocumentHash,
        query: &str,
        limit: usize,
        options: ScanOptions,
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
        let Some(lexical) = LexicalQuery::new(query) else {
            return Err(ApplicationError::InvalidRequest(
                "search query must contain searchable terms".into(),
            ));
        };
        let lexical = Arc::new(lexical);

        let mut result = self
            .scan_pass(
                document,
                normalized_document_hash,
                query,
                &lexical,
                MatchMode::Strict,
                limit,
                options,
            )
            .await?;
        // Strict all-token matching is authoritative. Only a zero-hit multi-token query falls back to
        // the any-token ranking; single-token queries never relax. The result says when the
        // fallback ran: a relaxed answer silently ignores the unmatched query tokens otherwise.
        let mut relaxed = false;
        if result.0.is_empty() && lexical.token_count() > 1 {
            result = self
                .scan_pass(
                    document,
                    normalized_document_hash,
                    query,
                    &lexical,
                    MatchMode::Relaxed,
                    limit,
                    options,
                )
                .await?;
            relaxed = true;
        }
        // The hits are already diversity-ordered and truncated inside the pass, in the same total
        // order `compare_hits` would give them round by round.
        Ok(LexicalScanResult {
            hits: result.0,
            total: result.1,
            relaxed,
        })
    }
}
