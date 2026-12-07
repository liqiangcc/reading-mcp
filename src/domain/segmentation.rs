//! One document's text segmentation as compact boundaries: no unit text, no ids, no hashes.
//!
//! Every consumer at ingest needs boundaries only — the store rebuilds ids and text on read, the
//! reading profile and the PDF inspector need coverage, the EPUB validator needs ranges, indices and
//! orders. Unit structs are materialized from these boundaries where a caller really needs them.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};

use thiserror::Error;

use super::{
    Document, NormalizedBlock, NormalizedBlockKind, NormalizedBlockMap, NormalizedBlockMapError,
    NormalizedDocumentHash, NormalizedTextIndex, NormalizedTextRange, ParagraphContentClass,
    ParagraphSectionCoverage, ParagraphTextUnitSet, Section, SectionId, SentenceEligibility,
    SentenceParagraphCoverage, SentenceTextUnit, SentenceTextUnitSet, TEXT_SEGMENTATION_VERSION,
    TextUnit, TextUnitKind, paragraph_text_unit_id, sentence_text_unit_id,
};

/// Why a document cannot be segmented into boundaries.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum SegmentationError {
    /// The persisted block evidence is invalid.
    #[error(transparent)]
    BlockMap(#[from] NormalizedBlockMapError),
    /// A boundary offset does not fit the compact 32-bit form.
    #[error("text segmentation boundary {field} = {value} does not fit the compact 32-bit form")]
    BoundaryOverflow { field: &'static str, value: usize },
}

/// A normalized text range as two 32-bit offsets.
///
/// `READING_MCP_MAX_NORMALIZED_CHARS` caps a document far below `u32::MAX`, so the compact form is
/// exact for every document that can be opened; a value that does not fit is an error at
/// construction, never a truncation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CompactRange {
    start: u32,
    end: u32,
}

impl CompactRange {
    fn try_new(field: &'static str, range: NormalizedTextRange) -> Result<Self, SegmentationError> {
        Ok(Self {
            start: compact_offset(field, range.start())?,
            end: compact_offset(field, range.end())?,
        })
    }

    fn range(self) -> NormalizedTextRange {
        NormalizedTextRange::new(self.start as usize, self.end as usize)
            .expect("a compact range keeps the order it was built from")
    }
}

fn compact_offset(field: &'static str, value: usize) -> Result<u32, SegmentationError> {
    u32::try_from(value).map_err(|_| SegmentationError::BoundaryOverflow { field, value })
}

/// One section's segmentation as boundaries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SectionSegmentation {
    pub section_id: SectionId,
    /// Exactly the record `collect_section_paragraphs` pushes today.
    pub paragraph_coverage: ParagraphSectionCoverage,
    pub paragraphs: Vec<ParagraphBoundary>,
    pub sentences: Vec<SentenceBoundary>,
    /// One per paragraph, in paragraph order.
    pub sentence_coverage: Vec<SentenceCoverageBoundary>,
}

/// One paragraph boundary in compact form: three 32-bit fields instead of four machine words.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParagraphBoundary {
    paragraph_index: u32,
    source_order: u32,
    range: CompactRange,
}

impl ParagraphBoundary {
    pub fn new(
        paragraph_index: usize,
        source_order: usize,
        range: NormalizedTextRange,
    ) -> Result<Self, SegmentationError> {
        Ok(Self {
            paragraph_index: compact_offset("paragraph.paragraph_index", paragraph_index)?,
            source_order: compact_offset("paragraph.source_order", source_order)?,
            range: CompactRange::try_new("paragraph.range", range)?,
        })
    }

    pub fn paragraph_index(&self) -> usize {
        self.paragraph_index as usize
    }

    pub fn source_order(&self) -> usize {
        self.source_order as usize
    }

    pub fn range(&self) -> NormalizedTextRange {
        self.range.range()
    }
}

/// One sentence boundary in compact form: five 32-bit fields, 20 bytes.
///
/// The parent paragraph range is not stored: it is always the range of the paragraph with
/// `paragraph_index` in the same section, so `SectionSegmentation::paragraph_range` derives it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SentenceBoundary {
    paragraph_index: u32,
    sentence_index: u32,
    source_order: u32,
    range: CompactRange,
}

impl SentenceBoundary {
    pub fn new(
        paragraph_index: usize,
        sentence_index: usize,
        source_order: usize,
        range: NormalizedTextRange,
    ) -> Result<Self, SegmentationError> {
        Ok(Self {
            paragraph_index: compact_offset("sentence.paragraph_index", paragraph_index)?,
            sentence_index: compact_offset("sentence.sentence_index", sentence_index)?,
            source_order: compact_offset("sentence.source_order", source_order)?,
            range: CompactRange::try_new("sentence.range", range)?,
        })
    }

    pub fn paragraph_index(&self) -> usize {
        self.paragraph_index as usize
    }

    pub fn sentence_index(&self) -> usize {
        self.sentence_index as usize
    }

    pub fn source_order(&self) -> usize {
        self.source_order as usize
    }

    pub fn range(&self) -> NormalizedTextRange {
        self.range.range()
    }
}

/// `SentenceParagraphCoverage` without the owner id and the paragraph `TextUnitId`: the paragraph
/// range identifies the paragraph. Every field is 32 bits wide.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SentenceCoverageBoundary {
    paragraph_index: u32,
    paragraph_range: CompactRange,
    content_class: ParagraphContentClass,
    eligibility: SentenceEligibility,
    paragraph_chars: u32,
    sentence_chars: u32,
    separator_chars: u32,
    coarse_only_chars: u32,
    sentence_count: u32,
}

impl SentenceCoverageBoundary {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        paragraph_index: usize,
        paragraph_range: NormalizedTextRange,
        content_class: ParagraphContentClass,
        eligibility: SentenceEligibility,
        paragraph_chars: usize,
        sentence_chars: usize,
        separator_chars: usize,
        coarse_only_chars: usize,
        sentence_count: usize,
    ) -> Result<Self, SegmentationError> {
        Ok(Self {
            paragraph_index: compact_offset("coverage.paragraph_index", paragraph_index)?,
            paragraph_range: CompactRange::try_new("coverage.paragraph_range", paragraph_range)?,
            content_class,
            eligibility,
            paragraph_chars: compact_offset("coverage.paragraph_chars", paragraph_chars)?,
            sentence_chars: compact_offset("coverage.sentence_chars", sentence_chars)?,
            separator_chars: compact_offset("coverage.separator_chars", separator_chars)?,
            coarse_only_chars: compact_offset("coverage.coarse_only_chars", coarse_only_chars)?,
            sentence_count: compact_offset("coverage.sentence_count", sentence_count)?,
        })
    }

    pub fn paragraph_index(&self) -> usize {
        self.paragraph_index as usize
    }

    pub fn paragraph_range(&self) -> NormalizedTextRange {
        self.paragraph_range.range()
    }

    pub fn content_class(&self) -> ParagraphContentClass {
        self.content_class
    }

    pub fn eligibility(&self) -> SentenceEligibility {
        self.eligibility
    }

    pub fn paragraph_chars(&self) -> usize {
        self.paragraph_chars as usize
    }

    pub fn sentence_chars(&self) -> usize {
        self.sentence_chars as usize
    }

    pub fn separator_chars(&self) -> usize {
        self.separator_chars as usize
    }

    pub fn coarse_only_chars(&self) -> usize {
        self.coarse_only_chars as usize
    }

    pub fn sentence_count(&self) -> usize {
        self.sentence_count as usize
    }
}

/// All sections, depth-first pre-order (the order `collect_section_paragraphs` walks).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DocumentSegmentation {
    pub sections: Vec<SectionSegmentation>,
}

impl SectionSegmentation {
    /// The range of the paragraph at the 1-based `paragraph_index` in this section.
    ///
    /// Paragraphs are pushed in index order starting at 1, so the slot is `paragraph_index - 1`;
    /// the index check keeps the answer honest if that ever changes.
    pub fn paragraph_range(&self, paragraph_index: usize) -> Option<NormalizedTextRange> {
        self.paragraphs
            .get(paragraph_index.checked_sub(1)?)
            .filter(|paragraph| paragraph.paragraph_index() == paragraph_index)
            .map(ParagraphBoundary::range)
    }
}

impl DocumentSegmentation {
    pub fn section(&self, section_id: &SectionId) -> Option<&SectionSegmentation> {
        self.sections
            .iter()
            .find(|section| section.section_id == *section_id)
    }

    /// Rebuilds today's unit sets from the boundaries: each unit's text is its slice and its ids come
    /// from the document hash.
    pub fn materialize(
        &self,
        document: &Document,
        normalized_document_hash: &NormalizedDocumentHash,
    ) -> (ParagraphTextUnitSet, SentenceTextUnitSet) {
        let mut paragraph_set = ParagraphTextUnitSet {
            normalized_document_hash: normalized_document_hash.clone(),
            units: Vec::new(),
            coverage: Vec::new(),
        };
        let mut sentence_set = SentenceTextUnitSet {
            normalized_document_hash: normalized_document_hash.clone(),
            units: Vec::new(),
            coverage: Vec::new(),
        };

        for section in &self.sections {
            let source = document
                .find_section(&section.section_id)
                .expect("segmented section must exist in its canonical document");
            let index = source.normalized_text_index();
            paragraph_set
                .coverage
                .push(section.paragraph_coverage.clone());

            for boundary in &section.paragraphs {
                let text = index
                    .slice(boundary.range())
                    .expect("generated paragraph range must be a valid owner slice")
                    .to_string();
                paragraph_set.units.push(TextUnit {
                    id: paragraph_text_unit_id(
                        &document.id,
                        normalized_document_hash,
                        &section.section_id,
                        boundary.paragraph_index(),
                        boundary.range(),
                    ),
                    document_id: document.id.clone(),
                    content_hash: document.content_hash.clone(),
                    normalized_document_hash: normalized_document_hash.clone(),
                    owner_section_id: section.section_id.clone(),
                    kind: TextUnitKind::Paragraph,
                    paragraph_index: boundary.paragraph_index(),
                    source_order: boundary.source_order(),
                    normalized_range: boundary.range(),
                    text,
                    segmentation_version: TEXT_SEGMENTATION_VERSION.into(),
                });
            }

            for boundary in &section.sentences {
                let text = index
                    .slice(boundary.range())
                    .expect("generated sentence range must be a valid owner slice")
                    .to_string();
                let parent_range = section
                    .paragraph_range(boundary.paragraph_index())
                    .expect("generated sentence must have its parent paragraph boundary");
                sentence_set.units.push(SentenceTextUnit {
                    id: sentence_text_unit_id(
                        &document.id,
                        normalized_document_hash,
                        &section.section_id,
                        boundary.paragraph_index(),
                        boundary.sentence_index(),
                        boundary.range(),
                    ),
                    document_id: document.id.clone(),
                    content_hash: document.content_hash.clone(),
                    normalized_document_hash: normalized_document_hash.clone(),
                    owner_section_id: section.section_id.clone(),
                    paragraph_index: boundary.paragraph_index(),
                    sentence_index: boundary.sentence_index(),
                    parent_paragraph_id: paragraph_text_unit_id(
                        &document.id,
                        normalized_document_hash,
                        &section.section_id,
                        boundary.paragraph_index(),
                        parent_range,
                    ),
                    source_order: boundary.source_order(),
                    normalized_range: boundary.range(),
                    text,
                    segmentation_version: TEXT_SEGMENTATION_VERSION.into(),
                });
            }

            for coverage in &section.sentence_coverage {
                sentence_set.coverage.push(SentenceParagraphCoverage {
                    owner_section_id: section.section_id.clone(),
                    paragraph_id: paragraph_text_unit_id(
                        &document.id,
                        normalized_document_hash,
                        &section.section_id,
                        coverage.paragraph_index(),
                        coverage.paragraph_range(),
                    ),
                    paragraph_index: coverage.paragraph_index(),
                    content_class: coverage.content_class(),
                    eligibility: coverage.eligibility(),
                    paragraph_chars: coverage.paragraph_chars(),
                    sentence_chars: coverage.sentence_chars(),
                    separator_chars: coverage.separator_chars(),
                    coarse_only_chars: coverage.coarse_only_chars(),
                    sentence_count: coverage.sentence_count(),
                });
            }
        }

        (paragraph_set, sentence_set)
    }
}

impl Document {
    /// Decodes the persisted block evidence once and segments the document into boundaries.
    pub fn try_segmentation(&self) -> Result<DocumentSegmentation, SegmentationError> {
        let block_map = self.normalized_block_map()?;
        self.build_segmentation(block_map.as_ref())
    }

    pub fn segmentation(&self) -> DocumentSegmentation {
        self.try_segmentation()
            .expect("canonical normalized block map must be valid for text segmentation")
    }

    /// The same segmentation [`Self::segmentation`] builds, from a block map the caller already
    /// holds. A parser that set the map through [`Document::set_normalized_block_map_ref`] segments
    /// from the map it has instead of decoding the metadata JSON back into an identical one.
    pub fn segmentation_from_block_map(
        &self,
        block_map: Option<&NormalizedBlockMap>,
    ) -> DocumentSegmentation {
        self.build_segmentation(block_map)
            .expect("canonical normalized block map must be valid for text segmentation")
    }

    fn build_segmentation(
        &self,
        block_map: Option<&NormalizedBlockMap>,
    ) -> Result<DocumentSegmentation, SegmentationError> {
        SEGMENTATION_BUILDS.fetch_add(1, Ordering::Relaxed);
        let mut sections = Vec::new();
        let mut paragraph_source_order = 0usize;
        let mut sentence_source_order = 0usize;
        // The document already carries the one field that decides the fallback guard's
        // profile and the PDF-6g sentence rules: its media type. No parser-facing API is
        // needed for it.
        let guard = FallbackGuardProfile::for_media_type(&self.media_type);
        let pdf_sentence_rules = guard == FallbackGuardProfile::PdfProse;
        // PDF-7e (#232): the name exemption is a property of the document, not of the
        // paragraph. A camel-case name the paper is about appears once per paragraph and
        // many times per document (`arXiv`, `ParSQuAD`, `TensorFlow`), and the guard cannot
        // tell its junction from glue by its own characters. One pass over the document's
        // text here builds the set every section and every sentence shares, so the guard
        // never recomputes it per paragraph. PDF-only, like PDF-6d/6e/6f/7c.
        let document_names = pdf_sentence_rules.then(|| document_name_tokens(self));

        let profile = SegmentationProfile {
            guard,
            pdf_sentence_rules,
            document_names: document_names.as_ref(),
        };
        for section in &self.root_sections {
            collect_section_segmentation(
                block_map,
                section,
                profile,
                false,
                &mut sections,
                &mut paragraph_source_order,
                &mut sentence_source_order,
            )?;
        }

        Ok(DocumentSegmentation { sections })
    }
}

#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParagraphBoundarySource {
    NativeParagraph,
    NativeBlockQuote,
    NativeListItem,
    NativePreformatted,
    NativeTable,
    Fallback,
}

#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParagraphCandidate {
    pub range: NormalizedTextRange,
    pub source: ParagraphBoundarySource,
}

/// What every section of one segmentation shares: the guard profile its media type selects,
/// whether the PDF-6g sentence rules apply, and the document's repeated-name set (PDF-7e).
#[derive(Clone, Copy)]
struct SegmentationProfile<'a> {
    guard: FallbackGuardProfile,
    pdf_sentence_rules: bool,
    document_names: Option<&'a HashSet<String>>,
}

fn collect_section_segmentation(
    block_map: Option<&NormalizedBlockMap>,
    section: &Section,
    profile: SegmentationProfile<'_>,
    in_references_section: bool,
    out: &mut Vec<SectionSegmentation>,
    paragraph_source_order: &mut usize,
    sentence_source_order: &mut usize,
) -> Result<(), SegmentationError> {
    let SegmentationProfile {
        guard,
        pdf_sentence_rules,
        document_names,
    } = profile;
    // PDF-7d (#232): a references block is not a masthead. The block is found the way a reader
    // finds it: the section title names it, or one of its paragraphs carries the heading, or the
    // paragraph is a numbered citation list. The flag is inherited by child sections, because a
    // `References` section's subsections are still citations. Every other format keeps today's
    // guard, so the flag never leaves a PDF.
    let references_section = guard == FallbackGuardProfile::PdfProse
        && (in_references_section || is_references_section_title(&section.title));
    let index = section.normalized_text_index();
    // The section's own blocks, in map order, are also the lookup table for every paragraph's
    // content class: a paragraph can only be a block of its own section.
    let blocks = section_blocks(block_map, section);
    let candidates = section_paragraph_candidates(&index, &blocks);

    let mut paragraphs = Vec::with_capacity(candidates.len());
    let mut sentences = Vec::new();
    let mut sentence_coverage = Vec::with_capacity(candidates.len());

    // fp1 R-P: the verdict of every original candidate is computed before the debris merge,
    // so the letters a debris line lacks can never change what the caption-table rule or the
    // guard concludes about the prose the debris lands in. A merged paragraph keeps the
    // verdict of the prose candidate it grew from; only its ranges are re-cut over the merged
    // text. Verdicts are None where the merge can only repeat them unchanged (non-PDF).
    let verdicts: Vec<Option<ParagraphVerdict>> = if pdf_sentence_rules {
        candidates
            .iter()
            .map(|candidate| {
                let text = index
                    .slice(candidate.range)
                    .expect("generated paragraph range must be a valid owner slice");
                Some(paragraph_verdict(
                    &index,
                    &blocks,
                    candidate,
                    text,
                    guard,
                    pdf_sentence_rules,
                    document_names,
                    references_section,
                ))
            })
            .collect()
    } else {
        candidates.iter().map(|_| None).collect()
    };
    // fp1 R-P (PDF only): a fallback paragraph with no letter is not a paragraph of its own.
    // PDF extraction puts an equation number, a symbol run or a digit tail on lines of their
    // own, and the blank lines that flank them make them whole paragraphs, where the
    // sentence-level fp1 R-S merge cannot reach them. They are debris of the text around
    // them, so each is kept with the paragraph it belongs to - the preceding one, or the
    // following one at a section start - after its prose neighbour's verdict is fixed.
    // Only Fallback candidates move: a parser-native block that is all symbols is a
    // structural unit the parser meant to emit, and the merge is never asked to second-guess
    // it. A debris paragraph with no prose neighbour keeps its own shape.
    let candidates = if pdf_sentence_rules {
        merge_letterless_fallback_paragraphs(&index, candidates, verdicts)
    } else {
        candidates
            .into_iter()
            .map(|candidate| MergedParagraphCandidate {
                range: candidate.range,
                source: candidate.source,
                verdict: None,
                range_unchanged: true,
            })
            .collect()
    };

    let paragraph_chars = candidates
        .iter()
        .map(|candidate| candidate.range.len())
        .sum::<usize>();
    let owner_chars = index.char_len();
    let native_paragraph_chars = candidates
        .iter()
        .filter(|candidate| candidate.source == ParagraphBoundarySource::NativeParagraph)
        .map(|candidate| candidate.range.len())
        .sum::<usize>();
    let native_structural_container_chars = candidates
        .iter()
        .filter(|candidate| {
            matches!(
                candidate.source,
                ParagraphBoundarySource::NativeBlockQuote | ParagraphBoundarySource::NativeListItem
            )
        })
        .map(|candidate| candidate.range.len())
        .sum::<usize>();
    let native_non_prose_chars = candidates
        .iter()
        .filter(|candidate| {
            matches!(
                candidate.source,
                ParagraphBoundarySource::NativePreformatted | ParagraphBoundarySource::NativeTable
            )
        })
        .map(|candidate| candidate.range.len())
        .sum::<usize>();
    let fallback_chars = candidates
        .iter()
        .filter(|candidate| candidate.source == ParagraphBoundarySource::Fallback)
        .map(|candidate| candidate.range.len())
        .sum::<usize>();

    let paragraph_coverage = ParagraphSectionCoverage {
        owner_section_id: section.id.clone(),
        owner_chars,
        paragraph_chars,
        separator_chars: owner_chars
            .checked_sub(paragraph_chars)
            .expect("paragraph candidates must remain inside the owner Section"),
        paragraph_count: candidates.len(),
        native_paragraph_chars,
        native_structural_container_chars,
        native_non_prose_chars,
        fallback_chars,
    };

    for (offset, merged) in candidates.into_iter().enumerate() {
        let paragraph_index = offset + 1;
        let source_order = *paragraph_source_order;
        *paragraph_source_order += 1;
        let candidate = ParagraphCandidate {
            range: merged.range,
            source: merged.source,
        };
        let text = index
            .slice(candidate.range)
            .expect("generated paragraph range must be a valid owner slice");
        let verdict = match merged.verdict {
            Some(verdict) => verdict,
            None => paragraph_verdict(
                &index,
                &blocks,
                &candidate,
                text,
                guard,
                pdf_sentence_rules,
                document_names,
                references_section,
            ),
        };
        let content_class = verdict.content_class;
        let eligibility = verdict.eligibility;
        // The verdict's cached ranges tile the original prose paragraph; a paragraph that
        // grew by absorbing debris is re-cut over its merged text instead.
        let freed_sentence_ranges = if merged.range_unchanged {
            verdict.freed_sentence_ranges
        } else {
            None
        };

        if eligibility == SentenceEligibility::CoarseParagraphOnly {
            sentence_coverage.push(SentenceCoverageBoundary::new(
                paragraph_index,
                candidate.range,
                content_class,
                eligibility,
                candidate.range.len(),
                0,
                0,
                candidate.range.len(),
                0,
            )?);
        } else {
            let ranges = freed_sentence_ranges
                .unwrap_or_else(|| sentence_ranges(text, candidate.range, pdf_sentence_rules));
            // fxr1 R-B (PDF only): a bare numbering token is not a sentence of its own. PDF
            // extraction puts a list marker, a proof step or a reference year on a line of its
            // own, so the terminal after the number cut it into a unit. The number belongs to
            // the text that follows it in the same paragraph, so its unit is attached to the
            // next one. Only a unit that is *entirely* a number moves: `The answer is 42.` still
            // ends where it did.
            let ranges = if pdf_sentence_rules {
                let ranges = attach_bare_numbering_units(text, candidate.range, ranges);
                // fp1 R-S: a unit with no letter is not a sentence of its own. The pass runs
                // after R-B so a numbering token R-B already attached forward is not pulled
                // back onto the preceding sentence; only the debris R-B does not cover (a
                // symbol run, punctuation alone, a bare number R-B's token shapes do not
                // match, or the number R-B left at a paragraph end) moves here.
                merge_letterless_units(text, candidate.range, ranges)
            } else {
                ranges
            };
            let sentence_chars = ranges.iter().map(|range| range.len()).sum::<usize>();

            for (sentence_offset, range) in ranges.iter().copied().enumerate() {
                sentences.push(SentenceBoundary::new(
                    paragraph_index,
                    sentence_offset + 1,
                    *sentence_source_order,
                    range,
                )?);
                *sentence_source_order += 1;
            }

            let separator_chars =
                candidate.range.len().checked_sub(sentence_chars).expect(
                    "generated sentence ranges must remain inside the containing Paragraph",
                );
            sentence_coverage.push(SentenceCoverageBoundary::new(
                paragraph_index,
                candidate.range,
                content_class,
                eligibility,
                candidate.range.len(),
                sentence_chars,
                separator_chars,
                0,
                ranges.len(),
            )?);
        }

        paragraphs.push(ParagraphBoundary::new(
            paragraph_index,
            source_order,
            candidate.range,
        )?);
    }

    // The sentence count is only known once every paragraph is scanned, so the Vec grew by
    // doubling. Release the overshoot once per section instead of segmenting a second time.
    sentences.shrink_to_fit();

    out.push(SectionSegmentation {
        section_id: section.id.clone(),
        paragraph_coverage,
        paragraphs,
        sentences,
        sentence_coverage,
    });

    for child in &section.children {
        collect_section_segmentation(
            block_map,
            child,
            profile,
            references_section,
            out,
            paragraph_source_order,
            sentence_source_order,
        )?;
    }

    Ok(())
}

/// The verdict one original paragraph candidate earns on its own text: its content class
/// (including the PDF caption-table reclassification), its sentence eligibility under the
/// fallback guard, and the sentence ranges a freed paragraph already paid for. This is
/// exactly the computation main applies to a candidate; fp1 R-P runs it before the debris
/// merge so the letters a debris line lacks can never change the answer the prose gets.
#[allow(clippy::too_many_arguments)]
fn paragraph_verdict(
    index: &NormalizedTextIndex<'_>,
    blocks: &[&NormalizedBlock],
    candidate: &ParagraphCandidate,
    text: &str,
    guard: FallbackGuardProfile,
    pdf_sentence_rules: bool,
    document_names: Option<&HashSet<String>>,
    references_section: bool,
) -> ParagraphVerdict {
    let mut content_class = paragraph_content_class(blocks, candidate.range, text);
    // PDF-7a (#232, pdg5): a caption in a block's first two lines over a numeric body is a
    // table, not prose. It is decided here, before the #139 guard, so the guard never sees the
    // block and the reader gets one non-prose unit instead of a refused paragraph or a run of
    // junk sentences. PDF-only, like PDF-6d/6e/6f: every other format keeps its classes.
    if content_class == ParagraphContentClass::ProseOrUnknown
        && guard == FallbackGuardProfile::PdfProse
        && looks_like_caption_table_block(text)
    {
        content_class = ParagraphContentClass::Table;
    }
    let mut eligibility = match content_class {
        ParagraphContentClass::ProseOrUnknown | ParagraphContentClass::NativeParagraph => {
            SentenceEligibility::Eligible
        }
        ParagraphContentClass::BlockQuote
        | ParagraphContentClass::ListItem
        | ParagraphContentClass::CodeBlock
        | ParagraphContentClass::Preformatted
        | ParagraphContentClass::Table => SentenceEligibility::CoarseParagraphOnly,
    };

    // Fallback-only guard: a ProseOrUnknown paragraph has no parser-native
    // provenance. When its text shows objective merge/corruption evidence
    // (missing-space glue, doubled characters, a bibliographic masthead run),
    // terminal-punctuation splitting would produce a fake clean sentence that
    // hides front matter or extra body text inside one unit. Keep it coarse so
    // strict callers can fail closed instead of trusting the over-claim.
    // The ranges a freed paragraph already paid for: the PDF per-sentence re-check
    // computes them to judge the sentences, and they are exactly what the eligible
    // branch would compute again.
    let mut freed_sentence_ranges = None;
    if eligibility == SentenceEligibility::Eligible
        && content_class == ParagraphContentClass::ProseOrUnknown
        && fallback_guard_can_fire(text)
    {
        if guard == FallbackGuardProfile::PdfProse {
            // PDF-6f (#232): a refused paragraph is re-checked sentence by sentence.
            // The doubled-character and bibliographic rules stay paragraph-wide - a
            // masthead's markers are dense only across sentence boundaries - so a
            // paragraph they flag never reaches the per-sentence pass. Otherwise the
            // paragraph stays refused only when one of its own sentences carries the
            // missing-space count.
            let references_block = references_section
                || (guard == FallbackGuardProfile::PdfProse
                    && paragraph_is_references_block(text, guard));
            if contains_doubled_character_token(text)
                || (has_bibliographic_metadata_run(text, guard) && !references_block)
            {
                eligibility = SentenceEligibility::CoarseParagraphOnly;
            } else {
                let chars = text.chars().collect::<Vec<_>>();
                let paragraph_events = count_glue_events(&chars, true, None);
                if paragraph_events >= MIN_MISSING_SPACE_GLUE_EVENTS {
                    // PDF-7e: the name set is the document's, built once in
                    // `build_segmentation`, so the same set judges every paragraph and
                    // every sentence - a name that repeats across paragraphs, or across
                    // the sentences of one paragraph, is never glue. Only when no
                    // document set is available (never for a PDF) does the paragraph
                    // supply its own, as PDF-6e/7c did.
                    let paragraph_names;
                    let repeated = match document_names {
                        Some(names) => Some(names),
                        None => {
                            paragraph_names = repeated_name_tokens(&chars);
                            (!paragraph_names.is_empty()).then_some(&paragraph_names)
                        }
                    };
                    let paragraph_fires =
                        count_glue_events(&chars, true, repeated) >= MIN_MISSING_SPACE_GLUE_EVENTS;
                    if paragraph_fires {
                        // PDF-6g changes no verdict: the per-sentence re-check judges
                        // `sentence_ranges(text, range, false)`, the exact ranges `main`
                        // uses. Judging the PDF-rule ranges would let an `et al.` or
                        // initials join re-coarsen a paragraph `main` freed, when the
                        // merged sentence reaches MIN_MISSING_SPACE_GLUE_EVENTS - the
                        // same adding-up PDF-6f removed.
                        let ranges = sentence_ranges(text, candidate.range, false);
                        let refused = ranges.iter().any(|range| {
                            index.slice(*range).is_ok_and(|sentence| {
                                let sentence_chars = sentence.chars().collect::<Vec<_>>();
                                count_glue_events(&sentence_chars, true, repeated)
                                    >= MIN_MISSING_SPACE_GLUE_EVENTS
                            })
                        });
                        if refused {
                            eligibility = SentenceEligibility::CoarseParagraphOnly;
                        } else {
                            // The verdict ranges double as the unit ranges unless a
                            // PDF-6g rule could rewrite them; only then does the
                            // eligible branch need the PDF-rule ranges.
                            let units = if pdf_sentence_rules && pdf_sentence_rule_candidate(&chars)
                            {
                                sentence_ranges(text, candidate.range, true)
                            } else {
                                ranges
                            };
                            freed_sentence_ranges = Some(units);
                        }
                    }
                }
            }
        } else if looks_like_unreliable_fallback_text(text, guard) {
            eligibility = SentenceEligibility::CoarseParagraphOnly;
        }
    }

    ParagraphVerdict {
        content_class,
        eligibility,
        freed_sentence_ranges,
    }
}

/// What the verdict pass concludes about one original paragraph candidate, before any
/// debris merge: the content class and sentence eligibility main computes, plus the sentence
/// ranges a freed paragraph already paid for. Everything is exactly what main computes for
/// the candidate as it stands; nothing in it knows about the merge that follows.
struct ParagraphVerdict {
    content_class: ParagraphContentClass,
    eligibility: SentenceEligibility,
    freed_sentence_ranges: Option<Vec<NormalizedTextRange>>,
}

/// One paragraph after the debris merge: the candidate as merged, the verdict of the
/// original candidate its verdict comes from, and whether the range still is that original
/// candidate's range (when it is not, the verdict's cached sentence ranges do not tile the
/// merged text and the sentences are re-cut).
struct MergedParagraphCandidate {
    range: NormalizedTextRange,
    source: ParagraphBoundarySource,
    verdict: Option<ParagraphVerdict>,
    range_unchanged: bool,
}

/// fp1 R-P (PDF only): merge every fallback paragraph that carries no letter into the
/// paragraph it belongs to. Runs of consecutive debris paragraphs move as one: into the
/// preceding prose paragraph when there is one, into the following one at a section start,
/// and when neither neighbour is prose the run itself becomes a single all-symbols paragraph
/// instead of a run of one-line junk paragraphs. Only Fallback candidates merge: a
/// parser-native block keeps the provenance the parser gave it, and merging into one would
/// break the block-range equality `paragraph_content_class` matches on. The merged paragraph
/// carries the verdict of the prose candidate it grew from, so the caption-table rule and
/// the guard are never re-asked a question the debris letters could answer differently.
fn merge_letterless_fallback_paragraphs(
    index: &NormalizedTextIndex<'_>,
    candidates: Vec<ParagraphCandidate>,
    mut verdicts: Vec<Option<ParagraphVerdict>>,
) -> Vec<MergedParagraphCandidate> {
    let mut indexed: Vec<(ParagraphCandidate, Option<ParagraphVerdict>)> = candidates
        .into_iter()
        .zip(verdicts.iter_mut().map(Option::take))
        .collect();
    let is_debris = |candidate: &ParagraphCandidate| {
        candidate.source == ParagraphBoundarySource::Fallback
            && index
                .slice(candidate.range)
                .is_ok_and(|text| !text.chars().any(is_prose_letter))
    };
    let wrap = |(candidate, verdict): (ParagraphCandidate, Option<ParagraphVerdict>)| {
        MergedParagraphCandidate {
            range: candidate.range,
            source: candidate.source,
            verdict,
            range_unchanged: true,
        }
    };
    if indexed.len() < 2 || !indexed.iter().any(|(candidate, _)| is_debris(candidate)) {
        return indexed.into_iter().map(wrap).collect();
    }
    let mut merged: Vec<MergedParagraphCandidate> = Vec::with_capacity(indexed.len());
    let mut iter = indexed.drain(..).peekable();
    while let Some((candidate, verdict)) = iter.next() {
        if !is_debris(&candidate) {
            merged.push(wrap((candidate, verdict)));
            continue;
        }
        // Collect the run of consecutive debris paragraphs this one opens.
        let mut run_end = candidate.range.end();
        while iter.peek().is_some_and(|(next, _)| is_debris(next)) {
            run_end = iter.next().expect("peeked debris must exist").0.range.end();
        }
        // Debris merges only into a paragraph the verdict pass judged sentence-eligible
        // prose. A refused (coarse) or non-prose block keeps exactly the characters base
        // refused, so no input's coarse share can rise from the merge; debris next to one
        // falls through to the all-symbols case below instead.
        let backward = merged.last().is_some_and(|previous| {
            previous.source == ParagraphBoundarySource::Fallback
                && previous.verdict.as_ref().is_some_and(|verdict| {
                    verdict.eligibility == SentenceEligibility::Eligible
                        && matches!(
                            verdict.content_class,
                            ParagraphContentClass::ProseOrUnknown
                                | ParagraphContentClass::NativeParagraph
                        )
                })
        });
        if backward {
            let previous = merged.last_mut().expect("backward target must exist");
            previous.range = NormalizedTextRange::new(previous.range.start(), run_end)
                .expect("merged paragraph ranges must stay ordered");
            previous.range_unchanged = false;
            continue;
        }
        let forward = iter.peek().is_some_and(|(next, next_verdict)| {
            next.source == ParagraphBoundarySource::Fallback
                && next_verdict.as_ref().is_some_and(|verdict| {
                    verdict.eligibility == SentenceEligibility::Eligible
                        && matches!(
                            verdict.content_class,
                            ParagraphContentClass::ProseOrUnknown
                                | ParagraphContentClass::NativeParagraph
                        )
                })
        });
        if forward {
            let (next, next_verdict) = iter.next().expect("forward target must exist");
            merged.push(MergedParagraphCandidate {
                range: NormalizedTextRange::new(candidate.range.start(), next.range.end())
                    .expect("merged paragraph ranges must stay ordered"),
                source: next.source,
                verdict: next_verdict,
                range_unchanged: false,
            });
            continue;
        }
        // No prose neighbour either way: the all-symbols run is one paragraph of its own,
        // with the verdict its own original text earned.
        merged.push(MergedParagraphCandidate {
            range: NormalizedTextRange::new(candidate.range.start(), run_end)
                .expect("merged paragraph ranges must stay ordered"),
            source: candidate.source,
            verdict,
            range_unchanged: run_end == candidate.range.end(),
        });
    }
    merged
}

fn section_blocks<'a>(
    block_map: Option<&'a NormalizedBlockMap>,
    section: &Section,
) -> Vec<&'a NormalizedBlock> {
    match block_map {
        Some(block_map) => block_map
            .blocks
            .iter()
            .filter(|block| block.owner_section_id == section.id)
            .collect(),
        None => Vec::new(),
    }
}

fn section_paragraph_candidates(
    index: &NormalizedTextIndex<'_>,
    blocks: &[&NormalizedBlock],
) -> Vec<ParagraphCandidate> {
    if blocks.is_empty() {
        return fallback_paragraph_candidates(
            index,
            NormalizedTextRange::new(0, index.char_len())
                .expect("whole Section range must be ordered"),
        );
    }

    let mut candidates = Vec::new();
    let mut cursor = 0usize;
    for block in blocks {
        if cursor < block.normalized_range.start() {
            let gap = NormalizedTextRange::new(cursor, block.normalized_range.start())
                .expect("validated block gap must be ordered");
            candidates.extend(fallback_paragraph_candidates(index, gap));
        }
        candidates.push(ParagraphCandidate {
            range: block.normalized_range,
            source: block_paragraph_source(block.kind),
        });
        cursor = block.normalized_range.end();
    }

    if cursor < index.char_len() {
        let tail = NormalizedTextRange::new(cursor, index.char_len())
            .expect("validated trailing gap must be ordered");
        candidates.extend(fallback_paragraph_candidates(index, tail));
    }

    candidates
}

fn block_paragraph_source(kind: NormalizedBlockKind) -> ParagraphBoundarySource {
    match kind {
        NormalizedBlockKind::Paragraph => ParagraphBoundarySource::NativeParagraph,
        NormalizedBlockKind::BlockQuote => ParagraphBoundarySource::NativeBlockQuote,
        NormalizedBlockKind::ListItem => ParagraphBoundarySource::NativeListItem,
        NormalizedBlockKind::Preformatted => ParagraphBoundarySource::NativePreformatted,
        NormalizedBlockKind::Table => ParagraphBoundarySource::NativeTable,
    }
}

/// Splits one block gap into fallback paragraphs, slicing through the section's scalar index so the
/// gap costs O(gap) instead of the O(section) that `NormalizedTextRange::slice` pays per call.
fn fallback_paragraph_candidates(
    index: &NormalizedTextIndex<'_>,
    owner_range: NormalizedTextRange,
) -> Vec<ParagraphCandidate> {
    let slice = index
        .slice(owner_range)
        .expect("fallback range must be a valid Section slice");
    paragraph_ranges(slice)
        .into_iter()
        .map(|range| {
            let range = NormalizedTextRange::new(
                owner_range.start() + range.start(),
                owner_range.start() + range.end(),
            )
            .expect("offset fallback paragraph range must be ordered");
            ParagraphCandidate {
                range,
                source: ParagraphBoundarySource::Fallback,
            }
        })
        .collect()
}

fn paragraph_content_class(
    blocks: &[&NormalizedBlock],
    range: NormalizedTextRange,
    text: &str,
) -> ParagraphContentClass {
    if let Some(block) = find_section_block(blocks, range) {
        return match block.kind {
            NormalizedBlockKind::Paragraph => ParagraphContentClass::NativeParagraph,
            NormalizedBlockKind::BlockQuote => ParagraphContentClass::BlockQuote,
            NormalizedBlockKind::ListItem => ParagraphContentClass::ListItem,
            NormalizedBlockKind::Preformatted => ParagraphContentClass::Preformatted,
            NormalizedBlockKind::Table => ParagraphContentClass::Table,
        };
    }

    classify_fallback_paragraph_content(text)
}

/// The block a whole-map scan finds first: map order is the block order of the section, and the
/// validated map keeps those ranges non-overlapping and in order, so a binary search lands on the
/// same block and ties on a range still resolve to the first block in map order.
fn find_section_block<'a>(
    blocks: &[&'a NormalizedBlock],
    range: NormalizedTextRange,
) -> Option<&'a NormalizedBlock> {
    let position = blocks.partition_point(|block| {
        (block.normalized_range.start(), block.normalized_range.end())
            < (range.start(), range.end())
    });
    blocks
        .get(position)
        .filter(|block| block.normalized_range == range)
        .copied()
}

fn paragraph_ranges(content: &str) -> Vec<NormalizedTextRange> {
    let mut ranges = Vec::new();
    let mut paragraph_start = None;
    let mut paragraph_end = 0usize;
    let mut scalar_offset = 0usize;

    for line in content.split_inclusive('\n') {
        let line_chars = line.chars().count();
        let line_body = strip_line_ending(line);
        let line_body_chars = line_body.chars().count();

        if line_body.trim().is_empty() {
            if let Some(start) = paragraph_start.take() {
                ranges.push(
                    NormalizedTextRange::new(start, paragraph_end)
                        .expect("paragraph boundaries must be ordered"),
                );
            }
        } else {
            paragraph_start.get_or_insert(scalar_offset);
            paragraph_end = scalar_offset + line_body_chars;
        }

        scalar_offset += line_chars;
    }

    if let Some(start) = paragraph_start {
        ranges.push(
            NormalizedTextRange::new(start, paragraph_end)
                .expect("paragraph boundaries must be ordered"),
        );
    }

    ranges
}

/// `pub(crate)` for the PDF page-break join's coarse-verdict rehearsal.
#[doc(hidden)]
pub(crate) fn sentence_ranges(
    text: &str,
    paragraph_range: NormalizedTextRange,
    pdf_sentence_rules: bool,
) -> Vec<NormalizedTextRange> {
    let chars = text.chars().collect::<Vec<_>>();
    let parity = QuoteParity::of(&chars);
    let mut ranges = Vec::new();
    let mut start = skip_whitespace(&chars, 0);
    let mut cursor = start;

    while cursor < chars.len() {
        if let Some(end) = sentence_boundary_end(&chars, start, cursor, pdf_sentence_rules, &parity)
        {
            if start < end {
                ranges.push(
                    NormalizedTextRange::new(
                        paragraph_range.start() + start,
                        paragraph_range.start() + end,
                    )
                    .expect("sentence boundaries must be ordered"),
                );
            }
            start = skip_whitespace(&chars, end);
            cursor = start;
        } else {
            cursor += 1;
        }
    }

    let tail_end = trim_trailing_whitespace(&chars, chars.len());
    if start < tail_end {
        ranges.push(
            NormalizedTextRange::new(
                paragraph_range.start() + start,
                paragraph_range.start() + tail_end,
            )
            .expect("sentence tail boundaries must be ordered"),
        );
    }

    ranges
}

fn sentence_boundary_end(
    chars: &[char],
    start: usize,
    index: usize,
    pdf: bool,
    parity: &QuoteParity,
) -> Option<usize> {
    let end = match chars[index] {
        '。' | '！' | '？' => extend_terminal_cluster(chars, index, parity),
        '．' | '｡' if cjk_full_stop_is_terminal(chars, index) => {
            extend_terminal_cluster(chars, index, parity)
        }
        '!' | '?' if ascii_terminal_is_terminal(chars, index, parity) => {
            extend_terminal_cluster(chars, index, parity)
        }
        '.' if ascii_period_is_terminal(chars, index, pdf, parity) => {
            extend_terminal_cluster(chars, index, parity)
        }
        _ => return None,
    };

    // fq7: a boundary that falls inside an open quotation moves to after the quote that closes
    // it, so the closing quote always stays with the sentence it closes. A quotation that never
    // closes in the paragraph, or a very long one, keeps its inner splits.
    let end = extend_past_open_quote(chars, start, end, parity);

    // ux1 PR 6 (a): a terminal mark that the sentence continues past with a comma is not a
    // sentence end. A quoted title keeps its own `？`/`！`/`.`, and the comma after the closing
    // quote still belongs to the sentence that quotes it (`…“C++ 的坑真的多吗？”，有个基本认识。`).
    // `、` is the list separator after a quoted title (`《…？》、《…？》`), and `；`/`：` open the
    // next clause of the same sentence. Rejecting the boundary leaves the scan running, so the
    // sentence ends at its real terminal mark further on.
    if comma_continues_sentence(chars, end) {
        return None;
    }

    Some(end)
}

/// The comma-like marks a sentence continues through: the CJK `，`/`、`/`；`/`：` and their ASCII
/// forms. Whitespace between the terminal cluster and the comma is allowed - a hard-wrapped line
/// can start with the comma.
fn comma_continues_sentence(chars: &[char], end: usize) -> bool {
    next_non_whitespace(chars, end)
        .is_some_and(|ch| matches!(ch, '，' | '、' | '；' | '：' | ',' | ';'))
}

/// `．` (U+FF0E) and `｡` (U+FF61) are the fullwidth and halfwidth forms of `。`: editions of
/// classical CJK texts set every sentence end with `．`, and the ASCII period rules never see it.
/// They end a sentence exactly where `。` does, and the terminal cluster absorbs a following
/// closer the same way, except when they are list numbering or a decimal point after a digit or
/// a Latin letter (`１．`, `3．`, `A．`, `3．14`). CJK has no decimal separator of this shape, so
/// the guard only has to protect Latin-script numbering inside CJK text.
fn cjk_full_stop_is_terminal(chars: &[char], index: usize) -> bool {
    !index
        .checked_sub(1)
        .and_then(|position| chars.get(position))
        .is_some_and(|ch| is_numbering_or_decimal_neighbour(*ch))
}

/// A character whose following `．` is a numbering or decimal separator, not a sentence end.
fn is_numbering_or_decimal_neighbour(ch: char) -> bool {
    ch.is_ascii_digit()
        || ch.is_ascii_alphabetic()
        || matches!(ch, '\u{FF10}'..='\u{FF19}' | '\u{FF21}'..='\u{FF3A}' | '\u{FF41}'..='\u{FF5A}')
}

fn ascii_terminal_is_terminal(chars: &[char], index: usize, parity: &QuoteParity) -> bool {
    let boundary_end = extend_terminal_cluster(chars, index, parity);
    boundary_end == chars.len() || chars[boundary_end].is_whitespace()
}

fn ascii_period_is_terminal(chars: &[char], index: usize, pdf: bool, parity: &QuoteParity) -> bool {
    if chars.get(index + 1) == Some(&'.') {
        return false;
    }

    // ux1 PR 6 (c): a Latin `.` that continues into another `.` is a path component, not a
    // sentence end - `..`, and the `. .` an extraction spaces out (`所有的.和. .解析为相应目录`).
    // The paragraph's own end is not reached, so the sentence still ends at a real terminal.
    if next_non_whitespace(chars, index + 1) == Some('.') {
        return false;
    }

    let previous = index
        .checked_sub(1)
        .and_then(|position| chars.get(position));
    let next = chars.get(index + 1);

    if previous.is_some_and(|ch| ch.is_ascii_digit()) && next.is_some_and(|ch| ch.is_ascii_digit())
    {
        return false;
    }

    if previous.is_some_and(|ch| is_identifier_char(*ch))
        && next.is_some_and(|ch| is_identifier_char(*ch))
    {
        return false;
    }

    if next.is_some_and(|ch| matches!(ch, '/' | '\\')) {
        return false;
    }

    // sgr1 R-D (PDF only): LaTeX math extraction spaces decimals out (`where 0 . 5 < r < 1`),
    // so the digit/digit guard above cannot see the digit past the space. A period with
    // whitespace on both sides and a digit beyond each side is a decimal point. The
    // sentence-final `0.` shape has no space before the period, so it still splits.
    if pdf && spaced_decimal_point(chars, index) {
        return false;
    }

    let raw_token = preceding_period_token(chars, index);
    let token = raw_token.to_ascii_lowercase();

    // sgr1 R-N (PDF only): `2.2. Title` re-flows so the numbering lands at a line end,
    // `Fig. 3.` splits off its caption, and a contents entry whose line break the extraction
    // dropped splits after its number. The final period of a numbering token that leads a
    // line, a caption or a contents entry is not a sentence end; a cross-reference inside a
    // sentence (`... in Section 2.2. The rest ...`) is not a lead and still ends it.
    if pdf && numbering_lead_period(chars, index) {
        return false;
    }

    // sgr1 R-4 (PDF only): reference-list abbreviations. Journal tokens (`Phys.`, `Rev.`,
    // `Lett.`) chain inside a citation and never end a sentence; cross-reference tokens
    // (`Ref.`, `Sec.`, `App.`, `Chap.`) also start citations but can end a real sentence, so
    // they keep the `etc` shape: terminal only before an uppercase character.
    if pdf
        && index + 1 < chars.len()
        && pdf_reference_abbreviation_is_terminal(chars, index, &token, parity) == Some(false)
    {
        return false;
    }
    if !token.is_empty() && is_protected_abbreviation(&token) && index + 1 < chars.len() {
        // A list-ending abbreviation can also end a sentence. Preserve interior
        // uses ("etc., including" / "etc. and") and title/example abbreviations.
        let terminal_etc = token == "etc"
            && ascii_terminal_is_terminal(chars, index, parity)
            && next_non_whitespace(chars, extend_terminal_cluster(chars, index, parity))
                .is_some_and(|ch| ch.is_uppercase());
        if !terminal_etc {
            return false;
        }
    }

    // PDF-6g R-A (PDF only): `et al.` is terminal only when the next non-whitespace
    // character is uppercase, the same shape the `etc` rule has - `et al. (2019)`,
    // `et al. [13]`, `et al. show` and `et al.,` stay inside the sentence, `et al. The`
    // still ends it.
    if pdf
        && token == "al"
        && index + 1 < chars.len()
        && word_before_period_token(chars, index).is_some_and(|word| word == "et")
    {
        let terminal_al = ascii_terminal_is_terminal(chars, index, parity)
            && next_non_whitespace(chars, extend_terminal_cluster(chars, index, parity))
                .is_some_and(|ch| ch.is_uppercase());
        if !terminal_al {
            return false;
        }
    }

    // PDF-6g R-I-U (PDF only): a period ending a token of two or more single uppercase
    // ASCII letters joined by periods (`E.F`, `K.R`, `J.R.R`) is not terminal when the
    // next non-whitespace character is uppercase - the name-initial case the one-letter
    // check already covers. Lowercase lookalikes (`w.h.p.`, `d.o.f.`, `i.i.d.`) still end
    // their sentence; `u.s.`/`u.k.` keep `is_protected_abbreviation`'s protection above.
    if pdf
        && is_uppercase_initials_token(&raw_token)
        && next_non_whitespace(chars, index + 1).is_some_and(|ch| ch.is_uppercase())
    {
        return false;
    }

    // A single letter is an initial in every format. The mixed-case initials rule
    // (PDF-6g R-I) was measured out: it also merges the sentence-final abbreviations PDFs
    // carry (`w.h.p.`, `d.o.f.` end a sentence more often than they join one). The
    // uppercase-only narrowing (R-I-U) ships instead; the one-letter check itself stays
    // exactly as it was.
    if token.chars().count() == 1
        && token.chars().all(|ch| ch.is_ascii_alphabetic())
        && next_non_whitespace(chars, index + 1).is_some_and(|ch| ch.is_uppercase())
    {
        return false;
    }

    ascii_terminal_is_terminal(chars, index, parity)
}

/// fxr1 R-B (PDF only): attach every sentence range that is nothing but a numbering token to
/// the range that follows it in the same paragraph.
///
/// PDF extraction gives a list marker (`1.`, `(a)`, `iv.`), a proof step (`2.`), a caption
/// label (`Table 2.`) and a reference year (`2016.`, `(2016).`) a line of its own, and the
/// period that closes the number then ends a sentence: the reader sees `1.` and then
/// `Introduction ...` as two units. The number is the lead of the text it introduces, so the
/// two ranges become one. A range that is the last of its paragraph has nothing to attach to
/// and stays as it is.
fn attach_bare_numbering_units(
    text: &str,
    paragraph_range: NormalizedTextRange,
    ranges: Vec<NormalizedTextRange>,
) -> Vec<NormalizedTextRange> {
    if ranges.len() < 2 {
        return ranges;
    }
    let chars = text.chars().collect::<Vec<_>>();
    let mut attached: Vec<NormalizedTextRange> = Vec::with_capacity(ranges.len());
    for range in ranges {
        if let Some(previous) = attached.last_mut() {
            let start = previous.start() - paragraph_range.start();
            let end = previous.end() - paragraph_range.start();
            if is_bare_numbering_unit(&chars[start..end]) {
                *previous = NormalizedTextRange::new(previous.start(), range.end())
                    .expect("attached sentence ranges must stay ordered");
                continue;
            }
        }
        attached.push(range);
    }
    attached
}

/// True when a sentence range is only a numbering token: `1.`, `2.2.`, `iv.`, `(a)`, `a)`,
/// `Table 2.`, `2016.`, `(2016).`. A range that carries any other word (`The answer is 42.`)
/// is not a bare numbering unit.
fn is_bare_numbering_unit(unit: &[char]) -> bool {
    let text = unit.iter().collect::<String>();
    let mut parts = text.split_whitespace();
    let (Some(first), second, third) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    match (second, third) {
        // A caption or theorem label leads the number (`Table 2.`, `Assumption 1.1.`).
        (Some(number), None) => is_caption_label(first) && is_numbering_unit_token(number),
        (None, None) => is_numbering_unit_token(first),
        _ => false,
    }
}

/// A numbering token that closed a sentence: `1.`, `2.2.`, `iv.`, `(a)`, `a)`, `(2016).`.
/// The range ends at the period that closed it, so the token usually carries it.
fn is_numbering_unit_token(token: &str) -> bool {
    let body = token.strip_suffix('.').unwrap_or(token);
    if let Some(inner) = body.strip_prefix('(') {
        return inner.strip_suffix(')').is_some_and(is_numbering_unit_body);
    }
    if let Some(inner) = body.strip_suffix(')') {
        return is_numbering_unit_body(inner);
    }
    is_numbering_unit_body(body)
}

/// The inside of a numbering token: dotted digits, a roman numeral or one letter.
fn is_numbering_unit_body(body: &str) -> bool {
    is_numbering_token(body)
        || (!body.is_empty()
            && body.len() <= 8
            && (body
                .chars()
                .all(|ch| matches!(ch, 'i' | 'v' | 'x' | 'l' | 'c' | 'd' | 'm'))
                || body
                    .chars()
                    .all(|ch| matches!(ch, 'I' | 'V' | 'X' | 'L' | 'C' | 'D' | 'M'))
                || (body.len() == 1 && body.chars().all(|ch| ch.is_ascii_alphabetic()))))
}

/// `0 . 5`: whitespace directly on both sides of the period, a digit beyond each side.
fn spaced_decimal_point(chars: &[char], index: usize) -> bool {
    if index == 0 || !chars[index - 1].is_whitespace() {
        return false;
    }
    if !chars.get(index + 1).is_some_and(|ch| ch.is_whitespace()) {
        return false;
    }
    let previous = chars[..index].iter().rev().find(|ch| !ch.is_whitespace());
    previous.is_some_and(|ch| ch.is_ascii_digit())
        && next_non_whitespace(chars, index + 1).is_some_and(|ch| ch.is_ascii_digit())
}

/// fp1 R-S (PDF only): attach every sentence range that carries no letter to the sentence it
/// belongs to.
///
/// PDF extraction turns an inline or display equation into its own lines, and the bits of
/// punctuation inside it then cut sentence units out of pure debris: a symbol run such as
/// `( 0 , 𝑥𝑥 )`, a punctuation-only unit such as `/`, or a bare number the fxr1 token
/// shapes do not match (`( 7 )`, `42` with no period). None of them is a sentence: the unit
/// is kept with the sentence it belongs to, the preceding one inside the same paragraph -
/// an equation number trails the sentence it closes, and extraction debris usually lands
/// inside or right after one - or, at a paragraph start, the following one. A paragraph
/// that is entirely equations collapses into a single unit instead of a run of junk
/// sentences; that is the choice for an all-math block, and it keeps the math in reading
/// order without claiming the block is prose (the census bar rules out marking it coarse,
/// which would raise the coarse share). The pass runs after fxr1 R-B, so a numbering token
/// already attached forward to the text it introduces is not pulled back; only the debris
/// R-B leaves behind moves. A range that is the only one of its paragraph has nothing to
/// attach to and stays as it is.
fn merge_letterless_units(
    text: &str,
    paragraph_range: NormalizedTextRange,
    ranges: Vec<NormalizedTextRange>,
) -> Vec<NormalizedTextRange> {
    if ranges.len() < 2 {
        return ranges;
    }
    let chars = text.chars().collect::<Vec<_>>();
    let letterless = |range: NormalizedTextRange| {
        !has_prose_letter(
            &chars[range.start() - paragraph_range.start()..range.end() - paragraph_range.start()],
        )
    };
    let mut merged: Vec<NormalizedTextRange> = Vec::with_capacity(ranges.len());
    let mut iter = ranges.into_iter().peekable();
    while let Some(range) = iter.next() {
        if letterless(range) {
            if let Some(previous) = merged.last_mut() {
                // Inside the paragraph the unit belongs to the sentence that precedes it.
                *previous = NormalizedTextRange::new(previous.start(), range.end())
                    .expect("merged sentence ranges must stay ordered");
                continue;
            }
            if iter.peek().is_some() {
                // At a paragraph start there is no preceding sentence, so the debris leads
                // the first sentence that follows it: a run of letterless ranges is kept
                // together and joins that sentence. When no lettered unit follows (an
                // all-math paragraph) the whole run is one unit.
                let mut end = range.end();
                for next in iter.by_ref() {
                    end = next.end();
                    if !letterless(next) {
                        break;
                    }
                }
                merged.push(
                    NormalizedTextRange::new(range.start(), end)
                        .expect("merged sentence ranges must stay ordered"),
                );
                continue;
            }
        }
        merged.push(range);
    }
    merged
}

/// True when the unit carries a letter of any script - the Latin/Greek/Cyrillic alphabet of
/// prose in any language, or a CJK ideograph, kana or hangul, all of which
/// `char::is_alphabetic` covers. The mathematical alphanumeric symbols (U+1D400-U+1D7FF) are
/// the exception: extraction sets math italic and bold letters from that block, so a `
/// 𝑥𝑥` in an equation is alphabetic in Unicode but is math debris here, not prose. Every
/// other letter - including a lone prose variable such as `X` - keeps the unit a sentence.
fn has_prose_letter(unit: &[char]) -> bool {
    unit.iter().any(|ch| is_prose_letter(*ch))
}

/// A letter of any script - the Latin/Greek/Cyrillic alphabet of prose in any language, or
/// a CJK ideograph, kana or hangul, all of which `char::is_alphabetic` covers - except the
/// mathematical alphanumeric symbols (U+1D400-U+1D7FF), which extraction uses for math
/// italic and bold letters and prose never does.
fn is_prose_letter(ch: char) -> bool {
    ch.is_alphabetic() && !matches!(ch, '\u{1D400}'..='\u{1D7FF}')
}

/// The caption and theorem labels whose number can lead a line: `Fig. 3.`, `Table 2.`,
/// `Assumption 1.1.`. Cross-reference labels (`Section`, `Appendix`) are deliberately absent -
/// `... in Section 2.2.` ends a sentence in prose and must keep splitting.
const PDF_CAPTION_LABELS: &[&str] = &[
    "alg",
    "algorithm",
    "algorithms",
    "assumption",
    "claim",
    "corollary",
    "definition",
    "eq",
    "eqs",
    "equation",
    "equations",
    "example",
    "fig",
    "figure",
    "figures",
    "figs",
    "lemma",
    "listing",
    "proposition",
    "remark",
    "step",
    "tab",
    "table",
    "tables",
    "theorem",
];

/// True when the period at `index` closes a numbering token (`3`, `2.2`, `1.1.2`) that leads a
/// line (a re-flowed heading or a bare number unit), a caption line (`Fig. 3.`), or a
/// table-of-contents entry whose line break the extraction dropped (`... proper. 1.3. The
/// generalized vanishing theorem ...`).
fn numbering_lead_period(chars: &[char], index: usize) -> bool {
    let start = period_token_start(chars, index);
    let token = chars[start..index].iter().collect::<String>();
    if !is_numbering_token(&token) {
        return false;
    }
    if starts_line(chars, start) {
        return true;
    }
    // `Fig. 3.` opens a caption line, so the label itself must lead its line: a numbered
    // cross-reference inside prose (`see Figure 3.7. It is believed ...`) still splits.
    if word_before_position(chars, start)
        .is_some_and(|(word, word_start)| is_caption_label(&word) && starts_line(chars, word_start))
    {
        return true;
    }
    // A dotted number that opens right after a sentence end leads a list entry or a heading.
    // A cross-reference closes a sentence from inside it (`... in Section 2.2. The rest ...`)
    // and no terminal precedes it, so it still ends the sentence.
    token.contains('.') && follows_sentence_end(chars, start)
}

/// True when only whitespace separates `position` from a terminal mark.
fn follows_sentence_end(chars: &[char], mut position: usize) -> bool {
    while position > 0 && chars[position - 1].is_whitespace() {
        position -= 1;
    }
    position > 0 && is_terminal_mark(chars[position - 1])
}

/// A numbering token: `3`, `2.2`, `1.1.2` - digits in dot-separated non-empty parts.
fn is_numbering_token(token: &str) -> bool {
    if token.is_empty() || token.len() > 16 {
        return false;
    }
    token
        .split('.')
        .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
}

fn is_caption_label(word: &str) -> bool {
    let word = word.strip_suffix('.').unwrap_or(word).to_ascii_lowercase();
    PDF_CAPTION_LABELS.contains(&word.as_str())
}

/// True when only whitespace separates `position` from the start of its line.
fn starts_line(chars: &[char], mut position: usize) -> bool {
    while position > 0 {
        let ch = chars[position - 1];
        if matches!(ch, '\n' | '\r') {
            return true;
        }
        if !ch.is_whitespace() {
            return false;
        }
        position -= 1;
    }
    true
}

/// Journal abbreviations that never end a sentence, and cross-reference abbreviations that do
/// when the next non-whitespace character is uppercase. None for every other token.
fn pdf_reference_abbreviation_is_terminal(
    chars: &[char],
    index: usize,
    token: &str,
    parity: &QuoteParity,
) -> Option<bool> {
    if matches!(
        token,
        "phys"
            | "rev"
            | "lett"
            | "math"
            | "soc"
            | "proc"
            | "sci"
            | "amer"
            | "comput"
            | "res"
            | "nat"
            | "trans"
            | "inst"
    ) {
        return Some(false);
    }
    if matches!(token, "ref" | "sec" | "app" | "chap") {
        return Some(
            ascii_terminal_is_terminal(chars, index, parity)
                && next_non_whitespace(chars, extend_terminal_cluster(chars, index, parity))
                    .is_some_and(|ch| ch.is_uppercase()),
        );
    }
    None
}

/// A token of two or more single uppercase ASCII letters joined by periods (`E.F`, `J.R.R`).
fn is_uppercase_initials_token(token: &str) -> bool {
    let mut letters = 0usize;
    for part in token.split('.') {
        if part.len() == 1
            && part
                .bytes()
                .next()
                .is_some_and(|byte| byte.is_ascii_uppercase())
        {
            letters += 1;
        } else {
            return false;
        }
    }
    letters >= 2
}

/// True when the text contains a site where a PDF-rule could remove a boundary: an `et al.`
/// period (R-A), a multi-letter initials token (R-I-U), a spaced decimal (R-D), a numbering
/// lead (R-N) or a reference abbreviation (R-4). The check only decides whether a paragraph
/// freed by the per-sentence verdict needs the PDF-rule unit ranges; it never changes a
/// verdict, so matching each rule's own conditions exactly is not required - a candidate that
/// resolves to the same ranges costs one extra segmentation and nothing else.
fn pdf_sentence_rule_candidate(chars: &[char]) -> bool {
    // The re-check only asks whether a token is in a rule's set (`is_some`), never the verdict,
    // so the quote parity the terminal lookups take cannot change this answer.
    let parity = QuoteParity::of(chars);
    chars.iter().enumerate().any(|(index, ch)| {
        if *ch != '.' {
            return false;
        }
        let start = period_token_start(chars, index);
        let token = chars[start..index].iter().collect::<String>();
        let mut parts = token.split('.');
        let dotted_letters = token.len() >= 3
            && parts.all(|part| {
                part.len() == 1
                    && part
                        .chars()
                        .next()
                        .is_some_and(|ch| ch.is_ascii_alphabetic())
            });
        dotted_letters
            || (token.eq_ignore_ascii_case("al")
                && word_before_period_token(chars, index).is_some_and(|word| word == "et"))
            || spaced_decimal_point(chars, index)
            || numbering_lead_period(chars, index)
            || pdf_reference_abbreviation_is_terminal(
                chars,
                index,
                &token.to_ascii_lowercase(),
                &parity,
            )
            .is_some()
    })
}

/// The whitespace-separated word directly before `preceding_period_token`'s token, lowercase
/// (`et` for `et al.`). None when the token does not directly follow whitespace.
fn word_before_period_token(chars: &[char], index: usize) -> Option<String> {
    word_before_position(chars, period_token_start(chars, index)).map(|(word, _)| word)
}

/// The whitespace-separated word ending just before `position`, lowercased, with the position
/// it starts at. None when `position` does not directly follow whitespace.
fn word_before_position(chars: &[char], position: usize) -> Option<(String, usize)> {
    if position == 0 || !chars[position - 1].is_whitespace() {
        return None;
    }
    let mut cursor = position;
    while cursor > 0 && chars[cursor - 1].is_whitespace() {
        cursor -= 1;
    }
    let end = cursor;
    while cursor > 0 && !chars[cursor - 1].is_whitespace() {
        cursor -= 1;
    }
    (end > cursor).then(|| {
        (
            chars[cursor..end].iter().collect::<String>().to_lowercase(),
            cursor,
        )
    })
}

/// Where the straight ASCII quotes are inside a paragraph: `dquote`/`squote[i]` is true when
/// an odd number of delimiter quotes precedes character `i` - the quote at `i` then closes an
/// open quote of the same paragraph. `"` cannot be told from its opening twin by shape, so
/// parity is the only evidence; `'` additionally needs shape evidence, because an apostrophe
/// inside a word (`don't`, `dogs'`) is not a quote delimiter at all.
struct QuoteParity {
    dquote: Vec<bool>,
    squote: Vec<bool>,
    /// fq7: where the innermost double quotation that is open before each character started,
    /// if one is open. A boundary that falls inside a quotation moves behind that quotation's
    /// own closer, and the long-quote guard measures it from its own opening, so every boundary
    /// inside one speech makes the same decision. The innermost one is the quotation a reader
    /// is inside; the outermost would run back over earlier speeches whenever the paragraph
    /// mixes `“` with the straight `"` closer the owner books also use.
    dopen: Vec<u32>,
}

/// The `dopen` value for "no quotation is open".
const NO_QUOTE_OPEN: u32 = u32::MAX;

impl QuoteParity {
    fn of(chars: &[char]) -> Self {
        let len = chars.len() + 1;
        let mut dquote = vec![false; len];
        let mut squote = vec![false; len];
        let mut dopen = vec![NO_QUOTE_OPEN; len];
        let mut double_open = false;
        let mut open_stack: Vec<u32> = Vec::new();
        let mut single_open = false;
        for (index, ch) in chars.iter().copied().enumerate() {
            match ch {
                // The curly CJK quotes wear their direction, so they anchor the state: the
                // owner books open speeches with `“` but close them with the straight `"`
                // as often as with `”`, and a scan that ignores the curly marks never knows
                // a speech is open when the straight closer arrives.
                '“' | '「' | '『' => {
                    double_open = true;
                    open_stack.push(index as u32);
                }
                '”' | '」' | '』' => {
                    double_open = false;
                    open_stack.pop();
                }
                '‘' => single_open = true,
                '’' => single_open = false,
                // `` ` `` opens the single quotation the owner books carry (`說：`…'”) -
                // without it the scan never knows the quotation is open when its apostrophe
                // closer arrives. It only counts before a CJK letter: the Markdown code span
                // is a Latin-shape token and would corrupt the state of prose paragraphs.
                '`' if chars.get(index + 1).is_some_and(|ch| is_cjk_letter(*ch)) => {
                    single_open = true
                }
                '"' => {
                    // The straight double quote wears no direction, so the scan classifies it
                    // by shape instead of counting. Counting flips on every stray quote and
                    // misjudges everything after it: a hard-wrapped CJK dialogue line carries
                    // several speeches per paragraph, so one stray mark poisons the rest.
                    // The closer shape anchors the state; anywhere else the alternating state
                    // decides, exactly like counting does on clean prose. A quote tight
                    // against CJK (`鐫著"點犀"`) toggles the same way; inside a Latin word the
                    // shape is a measurement and never a quote delimiter, but it is too rare
                    // there to pay for.
                    if quote_closes_by_shape(chars, index) || double_open {
                        double_open = false;
                        open_stack.pop();
                    } else {
                        double_open = true;
                        open_stack.push(index as u32);
                    }
                }
                '\'' => {
                    let previous_alnum = index > 0 && chars[index - 1].is_alphanumeric();
                    let next_alnum = chars
                        .get(index + 1)
                        .is_some_and(|next| next.is_alphanumeric());
                    // The same terminal shape the double quote wears: CJK books that quote
                    // with `` `…' `` close the quotation right after the terminal mark, so
                    // the apostrophe there is a closer even when the scan lost track. An
                    // apostrophe inside a word is never a quote delimiter at all, so the
                    // shape only applies outside a word.
                    if !previous_alnum && quote_closes_by_shape(chars, index) {
                        single_open = false;
                    } else if single_open {
                        // Outside a word, the closer shape wins; a trailing possessive
                        // (`dogs'`) is indistinguishable from one and is the accepted cost.
                        if !previous_alnum {
                            single_open = false;
                        }
                    } else if !previous_alnum && next_alnum {
                        single_open = true;
                    }
                }
                _ => {}
            }
            dquote[index + 1] = double_open;
            squote[index + 1] = single_open;
            dopen[index + 1] = open_stack.last().copied().unwrap_or(NO_QUOTE_OPEN);
        }
        Self {
            dquote,
            squote,
            dopen,
        }
    }

    fn dquote_open_before(&self, index: usize) -> bool {
        self.dquote.get(index).copied().unwrap_or(false)
    }

    /// fq7: where the innermost open quotation started before `index`, if one is open.
    fn dquote_open_start_before(&self, index: usize) -> Option<usize> {
        self.dopen
            .get(index)
            .copied()
            .filter(|start| *start != NO_QUOTE_OPEN)
            .map(|start| start as usize)
    }

    fn squote_open_before(&self, index: usize) -> bool {
        self.squote.get(index).copied().unwrap_or(false)
    }
}

/// The closing-quote shape a straight `"` or `'` wears: directly after a terminal mark, or
/// after whitespace that follows a terminal mark when the text continues in CJK - the two ways
/// a hard-wrapped CJK dialogue line ends a speech (`嗎？"`, `好了！\n"`).
fn quote_closes_by_shape(chars: &[char], index: usize) -> bool {
    if index == 0 {
        return false;
    }
    if is_terminal_mark(chars[index - 1]) {
        return true;
    }
    if !chars[index - 1].is_whitespace() {
        return false;
    }
    chars[..index]
        .iter()
        .rev()
        .find(|ch| !ch.is_whitespace())
        .is_some_and(|ch| is_terminal_mark(*ch))
        && chars.get(index + 1).is_some_and(|ch| is_cjk_letter(*ch))
}

/// scl1: after a sentence-ending mark the whole run of closing brackets and quotes belongs to
/// the sentence. Brackets and the curly CJK quotes are unambiguous closers, so they always
/// continue the cluster; `"` and `'` continue it only when they close an open quote of the
/// same paragraph (the `QuoteParity` evidence), so an *opening* quote of the next speech is
/// never swallowed.
fn closer_continues_cluster(chars: &[char], index: usize, parity: &QuoteParity) -> bool {
    match chars[index] {
        '"' => parity.dquote_open_before(index),
        '\'' => parity.squote_open_before(index),
        ch => is_sentence_closer(ch),
    }
}

fn extend_terminal_cluster(chars: &[char], index: usize, parity: &QuoteParity) -> usize {
    extend_closer_cluster(chars, index + 1, parity)
}

/// The cluster that follows a sentence end, from `end` on: terminal marks, closing brackets and
/// closing quotes, and a closer that a hard-wrapped line put behind whitespace.
fn extend_closer_cluster(chars: &[char], mut end: usize, parity: &QuoteParity) -> usize {
    loop {
        let mut extended = false;
        // ux1 PR 6 (b): the run of terminal marks after the closers belongs to the sentence that
        // just ended, so a full stop stranded behind a closing quote is never its own unit
        // (`请参阅“事务处理还是分析？”` | `。` is one sentence, not two).
        while end < chars.len() && is_terminal_mark(chars[end]) {
            end += 1;
            extended = true;
        }
        while end < chars.len() && closer_continues_cluster(chars, end, parity) {
            end += 1;
            extended = true;
        }
        // A hard-wrapped line can put the closer behind the newline (`。《四書》\n”` is how
        // the owner books carry `。”`): whitespace inside a paragraph never opens a new
        // sentence, so a closer that follows only whitespace still belongs to this one.
        let mut probe = end;
        while probe < chars.len() && chars[probe].is_whitespace() {
            probe += 1;
        }
        if probe > end && probe < chars.len() && closer_continues_cluster(chars, probe, parity) {
            end = probe + 1;
            extended = true;
        }
        if !extended {
            break;
        }
    }
    end
}

/// fq7: how many sentences a quotation may hold and still be merged with the clause that opens
/// it. A quotation of up to three sentences (`“甲。乙。丙。”`) becomes one unit with the clause
/// around it, which is what a reader of dialogue expects; a longer one keeps a unit per
/// sentence, because a long speech is read sentence by sentence and its inner splits are the
/// useful ones.
const QUOTE_MERGE_MAX_SENTENCES: usize = 3;

/// fq7: the longest unit a merge may produce, in characters. This is the second half of the
/// long-quote guard: three sentences of a language whose sentences are short stay well inside
/// it (the CJK dialogue this fixes is ~50-120 characters), while a Latin speech of two very long
/// sentences does not, so merging never turns a readable pair of units into one over-long unit.
const QUOTE_MERGE_MAX_CHARS: usize = 300;

/// fq7: a sentence boundary that falls inside an open quotation moves to after the quote that
/// closes it (`他说：“你好。我是谁？”然后走了。` is one unit for the quotation, then the
/// narration), instead of leaving the `“` in one unit and its `”` in the next. The move only
/// happens when the quotation closes later in the same paragraph and the merged unit stays short
/// (see the two guards above); otherwise the inner splits stay.
fn extend_past_open_quote(chars: &[char], start: usize, end: usize, parity: &QuoteParity) -> usize {
    let Some(open) = parity.dquote_open_start_before(end) else {
        return end;
    };
    let Some(closer) = quote_closer_after(chars, end, parity) else {
        return end;
    };
    if inner_terminals(chars, open, closer) > QUOTE_MERGE_MAX_SENTENCES {
        return end;
    }
    let merged = extend_closer_cluster(chars, closer + 1, parity);
    if merged.saturating_sub(start) > QUOTE_MERGE_MAX_CHARS {
        return end;
    }
    merged
}

/// The character that closes the quotation open at `start`, or `None` when the paragraph never
/// closes it. `start` sits inside the innermost open quotation, so its own closer is the first
/// one that brings the nesting back to zero; a nested `「`…`」` consumes its own closer first.
fn quote_closer_after(chars: &[char], start: usize, parity: &QuoteParity) -> Option<usize> {
    let mut depth = 1u32;
    for (index, ch) in chars.iter().copied().enumerate().skip(start) {
        match ch {
            '“' | '「' | '『' => depth += 1,
            '"' if !parity.dquote_open_before(index) => depth += 1,
            '”' | '」' | '』' | '"' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(index);
                }
            }
            _ => {}
        }
    }
    None
}

/// The sentence ends between two positions, counted as runs so `？！` or `...` is one end.
fn inner_terminals(chars: &[char], start: usize, end: usize) -> usize {
    let mut count = 0;
    let mut index = start;
    while index < end {
        if is_terminal_mark(chars[index]) {
            count += 1;
            while index < end && is_terminal_mark(chars[index]) {
                index += 1;
            }
        } else {
            index += 1;
        }
    }
    count
}

fn is_terminal_mark(ch: char) -> bool {
    matches!(ch, '.' | '!' | '?' | '。' | '！' | '？' | '．' | '｡')
}

/// The unambiguous closers: brackets and the curly CJK quotes. The fullwidth `）` and the
/// lenticular `〕` close the defect the owner books measured (a bare `）` as its own unit).
/// A CJK ideograph: the shape evidence for an inline straight-quote opening (`鐫著"點犀"`).
fn is_cjk_letter(ch: char) -> bool {
    matches!(
        ch,
        '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}' | '\u{f900}'..='\u{faff}'
    )
}

fn is_sentence_closer(ch: char) -> bool {
    matches!(
        ch,
        '”' | '’' | ')' | ']' | '}' | '》' | '」' | '』' | '】' | '）' | '〕'
    )
}

fn is_identifier_char(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '_' | '-' | '$')
}

fn preceding_period_token(chars: &[char], index: usize) -> String {
    chars[period_token_start(chars, index)..index]
        .iter()
        .collect()
}

/// The start of the token that `preceding_period_token` reads: the period itself when the
/// character before it cannot continue a token.
fn period_token_start(chars: &[char], index: usize) -> usize {
    let mut start = index;
    while start > 0 {
        let ch = chars[start - 1];
        if ch.is_alphanumeric() || matches!(ch, '.' | '_' | '-') {
            start -= 1;
        } else {
            break;
        }
    }
    start
}

fn is_protected_abbreviation(token: &str) -> bool {
    matches!(
        token,
        "e.g"
            | "i.e"
            | "etc"
            | "vs"
            | "mr"
            | "mrs"
            | "ms"
            | "dr"
            | "prof"
            | "sr"
            | "jr"
            | "fig"
            | "eq"
            | "no"
            | "inc"
            | "ltd"
            | "u.s"
            | "u.k"
    )
}

fn next_non_whitespace(chars: &[char], mut index: usize) -> Option<char> {
    while index < chars.len() {
        if !chars[index].is_whitespace() {
            return Some(chars[index]);
        }
        index += 1;
    }
    None
}

fn skip_whitespace(chars: &[char], mut index: usize) -> usize {
    while index < chars.len() && chars[index].is_whitespace() {
        index += 1;
    }
    index
}

fn trim_trailing_whitespace(chars: &[char], mut end: usize) -> usize {
    while end > 0 && chars[end - 1].is_whitespace() {
        end -= 1;
    }
    end
}

/// `pub(crate)` for the PDF page-break join's coarse-verdict rehearsal.
#[doc(hidden)]
pub(crate) fn classify_fallback_paragraph_content(text: &str) -> ParagraphContentClass {
    if looks_like_fenced_code(text) || looks_like_indented_code(text) {
        ParagraphContentClass::CodeBlock
    } else if looks_like_markdown_table(text) {
        ParagraphContentClass::Table
    } else {
        ParagraphContentClass::ProseOrUnknown
    }
}

const MIN_MISSING_SPACE_GLUE_EVENTS: usize = 3;
const MIN_DOUBLED_RUN_CHARS: usize = 6;
const MIN_BIBLIOGRAPHIC_MARKERS: usize = 4;
const BIBLIOGRAPHIC_WINDOW_WORDS: usize = 10;

/// PDF-7d (#232): a masthead verdict is density plus one strong marker, or a short paragraph.
/// A running head with dates reaches four markers without naming a volume, a DOI or a right, and
/// a paragraph short enough to be a two-line header is cheap to keep coarse; a real masthead has
/// `Vol.146`, `No.3642` or `pp.347-353` in the same window.
const SHORT_MASTHEAD_PARAGRAPH_CHARS: usize = 400;

/// PDF-7d (#232): a numbered citation list (`[1] Author, ... doi:...`) carries a DOI or a volume
/// in every entry, so the paragraph-level bibliographic density fires on it. Two strong markers
/// is what separates such a list from body prose that happens to start with a bracket number.
const MIN_REFERENCES_CITATION_STRONG_MARKERS: usize = 2;

/// The names a references section title or a references heading line can carry. `参考文献` is the
/// Chinese title; the letterspaced LaTeX form (`R EFERENCES`) is matched after whitespace is
/// dropped.
const REFERENCES_NAMES: [&str; 5] = [
    "references",
    "bibliography",
    "literature cited",
    "works cited",
    "参考文献",
];

/// A heading line is short; anything longer is a sentence that mentions a reference, not the
/// heading of a block. The longest letterspaced form here is under 40 characters.
const REFERENCES_HEADING_MAX_CHARS: usize = 64;

/// PDF-7a (#232): the words that open a table, figure, panel, chart, algorithm or listing block.
/// The leading alphabetic run of the block's first line must be one of these, so `Tabletop` and
/// `Figures` are not captions.
const CAPTION_MARKERS: [&str; 8] = [
    "table",
    "fig",
    "figure",
    "panel",
    "chart",
    "algorithm",
    "listing",
    "exhibit",
];

/// The measured threshold for "mostly numeric or whitespace": at least this share of a caption
/// block's characters are digits, numeric punctuation (separators, signs, units) or whitespace.
/// PDF-7a (#232) measured 0.60, where 16 caption blocks reach the bar and every one of them is a
/// numeric body. pdg5 drops it to 0.40: on the 134 measured inputs the caption blocks between
/// 0.40 and 0.60 are table bodies whose cells are words (a header row, a label column), and a
/// prose paragraph that mentions a table is far below the bar.
const CAPTION_TABLE_MIN_NUMERIC_SHARE: f64 = 0.40;

/// PDF-7a (#232, pdg5): how many of a block's leading non-empty lines may open with a caption
/// marker. A table's caption is often printed under its header row, so the second line counts
/// too; a caption further down is body text, not the block's label.
const CAPTION_TABLE_CAPTION_LINES: usize = 2;

/// PDF-7a (#232, pdg5): a block whose first or second line opens with a caption marker and whose
/// body is mostly numeric or whitespace is a table body, not prose. The #139 guard is the wrong
/// tool for it: a table that reaches the bibliographic density is not a masthead, and splitting
/// its caption and cells into "sentences" produces junk. It becomes the existing non-prose class
/// `table` before the guard runs, so it is one honest coarse unit with its own label.
///
/// The second line only labels the block when the first line is a header row. A heading, a running
/// head or a line of prose above a caption is a paragraph the extractor merged around a figure, and
/// calling the whole merge a table would hide its prose; a header row is a row of cells, and the
/// caption under it belongs to the block.
/// `pub(crate)` for the PDF page-break join's coarse-verdict rehearsal.
#[doc(hidden)]
pub(crate) fn looks_like_caption_table_block(text: &str) -> bool {
    let mut lines = text.lines().filter(|line| !line.trim().is_empty());
    let Some(first) = lines.next() else {
        return false;
    };
    // A caption over nothing is a caption, not a table: the block needs a body.
    let Some(second) = lines.next() else {
        return false;
    };
    let caption_line = [first, second]
        .into_iter()
        .take(CAPTION_TABLE_CAPTION_LINES)
        .enumerate()
        .find(|(_, line)| opens_with_caption_marker(line));
    let labels_the_block = match caption_line {
        Some((0, _)) => true,
        Some((_, _)) => looks_like_table_header_row(first),
        None => false,
    };
    labels_the_block && numeric_share(text) >= CAPTION_TABLE_MIN_NUMERIC_SHARE
}

/// A table's header row is a row of cells: at least two columns separated by a run of two or more
/// spaces (or a tab), and no sentence end. `Relationship   SPO   Class   F1` is a header row;
/// `A. Experimental Setup` and a line of prose are not.
fn looks_like_table_header_row(line: &str) -> bool {
    if line.trim_end().ends_with(['.', '!', '?', ':', ';']) {
        return false;
    }
    let mut gaps = 0usize;
    let mut run = 0usize;
    for ch in line.trim().chars() {
        if ch == '\t' {
            gaps += 1;
            run = 0;
        } else if ch == ' ' {
            run += 1;
        } else {
            if run >= 2 {
                gaps += 1;
            }
            run = 0;
        }
    }
    gaps >= 2
}

/// The share of a block's characters that are digits, numeric punctuation or whitespace. A table
/// body is mostly numbers, separators and the spaces between columns; prose is mostly letters.
fn numeric_share(text: &str) -> f64 {
    let mut total = 0usize;
    let mut numeric = 0usize;
    for ch in text.chars() {
        total += 1;
        if ch.is_numeric() || ch.is_whitespace() || is_numeric_punctuation(ch) {
            numeric += 1;
        }
    }
    if total == 0 {
        return 0.0;
    }
    numeric as f64 / total as f64
}

fn opens_with_caption_marker(line: &str) -> bool {
    let marker = line
        .trim_start()
        .chars()
        .take_while(|ch| ch.is_alphabetic())
        .collect::<String>()
        .to_lowercase();
    !marker.is_empty() && CAPTION_MARKERS.contains(&marker.as_str())
}

fn is_numeric_punctuation(ch: char) -> bool {
    matches!(
        ch,
        '.' | ','
            | ';'
            | ':'
            | '-'
            | '+'
            | '−'
            | '–'
            | '—'
            | '/'
            | '\\'
            | '('
            | ')'
            | '['
            | ']'
            | '{'
            | '}'
            | '%'
            | '='
            | '<'
            | '>'
            | '*'
            | '·'
            | '|'
            | '$'
            | '#'
            | '~'
            | '^'
            | '°'
            | '\''
            | '"'
    )
}

/// Proves the fallback guard cannot fire, without running its Unicode-heavy work.
///
/// Every signal needs at least one of:
/// - an ASCII letter or digit (the bibliographic markers, the year and link markers, the
///   digit/uppercase and digit/month glue events);
/// - `)` (the `)provided` glue event);
/// - a cased letter, upper- or lowercase (the punctuation/uppercase, uppercase-run and
///   lowercase/uppercase glue events);
/// - two adjacent equal alphabetic characters (the doubled-character token needs a run of
///   exactly two to count as a doubled run).
///
/// When none is present, all three signals are impossible and skipping the guard cannot
/// change a verdict. CJK text without repeated adjacent characters therefore skips the
/// per-character case lookups and the per-word lowercasing that the guard would do.
#[doc(hidden)]
pub fn fallback_guard_can_fire(text: &str) -> bool {
    if text
        .as_bytes()
        .iter()
        .any(|byte| byte.is_ascii_alphanumeric() || *byte == b')')
    {
        return true;
    }

    let mut previous = None;
    for ch in text.chars() {
        if ch.is_uppercase() || ch.is_lowercase() {
            return true;
        }
        if ch.is_alphabetic() && previous == Some(ch) {
            return true;
        }
        previous = Some(ch);
    }
    false
}

/// The pre-R5b guard verdict, kept for the differential and real-book comparisons.
#[doc(hidden)]
pub fn looks_like_unreliable_fallback_text_unguarded(text: &str) -> bool {
    looks_like_unreliable_fallback_text(text, FallbackGuardProfile::AllFormats)
}

/// Which source a segmentation is running for, as far as the #139 fallback guard is concerned.
///
/// The guard serves every format. Two junction shapes, though, are ordinary text in a PDF
/// paragraph and cannot be told from glue by their own characters:
///
/// - a digit directly before a single capital that ends its token - a model size (`7B`), a
///   dimension (`3D`), a unit (`4K,`), a panel label (`Fig. 3A`);
/// - a camel-case name the paragraph is about, which comes back in every sentence - `ChatGPT`,
///   `LLaMA`, `ArabicaQA`, `CodeLLaMA`.
///
/// Only PDF prose may stop counting them; every other format keeps the guard byte for byte.
/// `pub(crate)` for the PDF page-break join's coarse-verdict rehearsal.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FallbackGuardProfile {
    /// Every format but PDF: the guard exactly as #139 wrote it.
    AllFormats,
    /// PDF fallback paragraphs: the two shapes above are not glue.
    PdfProse,
}

impl FallbackGuardProfile {
    fn for_media_type(media_type: &super::MediaType) -> Self {
        if media_type.is_pdf() {
            Self::PdfProse
        } else {
            Self::AllFormats
        }
    }
}

/// A fallback paragraph that merges heterogeneous fragments (masthead, title, byline,
/// bibliographic metadata) or carries extraction corruption (missing spaces, doubled
/// characters) cannot be trusted to produce honest sentences from terminal punctuation.
/// Detection is limited to objective, document-agnostic evidence.
fn looks_like_unreliable_fallback_text(text: &str, guard: FallbackGuardProfile) -> bool {
    contains_doubled_character_token(text)
        || missing_space_glue_events(text, guard) >= MIN_MISSING_SPACE_GLUE_EVENTS
        || has_bibliographic_metadata_run(text, guard)
}

/// Missing-space concatenation evidence: `StrongInference`, `JohnR.Platt`,
/// `3642SCIENCE`, `,NewSeries`, `others.John`, `)provided`.
fn missing_space_glue_events(text: &str, guard: FallbackGuardProfile) -> usize {
    let chars = text.chars().collect::<Vec<_>>();
    let pdf = guard == FallbackGuardProfile::PdfProse;
    let counted = count_glue_events(&chars, pdf, None);
    if !pdf || counted < MIN_MISSING_SPACE_GLUE_EVENTS {
        return counted;
    }
    // The name exemption can only ever remove events, so only a paragraph that already reaches
    // the threshold pays for the paragraph's token counts.
    let repeated = repeated_name_tokens(&chars);
    if repeated.is_empty() {
        return counted;
    }
    count_glue_events(&chars, pdf, Some(&repeated))
}

/// One pass over every junction. `repeated` is the PDF-only name exemption: `None` counts every
/// junction, as every non-PDF format does. A segmentation passes the document's set (PDF-7e);
/// judging one paragraph on its own passes that paragraph's set (PDF-6e/7c). `pub(crate)` for
/// the PDF page-break join: merging two pages must not manufacture a coarse verdict.
#[doc(hidden)]
pub(crate) fn count_glue_events(
    chars: &[char],
    pdf: bool,
    repeated: Option<&HashSet<String>>,
) -> usize {
    let mut events = 0usize;
    for index in 1..chars.len() {
        let previous = chars[index - 1];
        let current = chars[index];
        let glued = (previous.is_ascii_digit()
            && current.is_uppercase()
            && !(pdf && is_tight_unit_capital(chars, index)))
            || (matches!(previous, ',' | ';' | ':' | '.' | '!' | '?') && current.is_uppercase())
            || (previous == ')' && current.is_alphabetic())
            // An all-caps run immediately continued by a lowercase tail inside
            // one token ("SCIENCEStrong") means two fragments were merged. PDF-7c (#232):
            // in a PDF the shape counts only when both sides are long - a run of 4+
            // continued by a tail of 4+ - because the short shapes are names
            // (`SASRec`, `RESTful`, `MLPs`), and 0 of the 177 junctions the census
            // judged was real glue. Every other format keeps the 3+ run exactly as
            // #139 wrote it.
            || (previous.is_uppercase()
                && current.is_lowercase()
                && if pdf {
                    uppercase_run_ending_at(chars, index - 1) >= 4
                        && lowercase_run_starting_at(chars, index) >= 4
                } else {
                    uppercase_run_ending_at(chars, index - 1) >= 3
                })
            // Interior lowercase->uppercase junction only: single-letter brand
            // prefixes ("iPhone") and surname patterns ("McDonald") are not glue.
            || (previous.is_lowercase()
                && current.is_uppercase()
                && chars
                    .get(index.wrapping_sub(2))
                    .is_some_and(|before| before.is_alphabetic())
                && !is_surname_junction(chars, index)
                && !(pdf
                    && repeated.is_some_and(|tokens| {
                        is_repeated_name_token(chars, index, tokens)
                    })));
        events += usize::from(glued);
    }
    events
}

/// The tokens of a paragraph that occur at least twice, spelled identically, and carry a run of
/// two or more ASCII capitals: `ChatGPT`, `LLaMA`, `ArabicaQA`, `CodeLLaMA`.
///
/// Glue is one word in one place and is almost never repeated exactly, while a name the paragraph
/// is about comes back in every sentence. A token is a maximal run of alphanumeric characters,
/// the same tokenisation the measurement used, and it is counted once per paragraph - the text
/// the guard is handed - in one pass, so the exemption stays O(paragraph).
/// `pub(crate)` for the PDF page-break join's coarse-verdict rehearsal.
#[doc(hidden)]
pub(crate) fn repeated_name_tokens(chars: &[char]) -> HashSet<String> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    count_name_tokens(chars.iter().copied(), &mut counts);
    repeated_from_counts(counts)
}

/// PDF-7e (#232): the same set over the whole document's text, built once in
/// `build_segmentation` before the per-section loop. A name the paper is about appears once per
/// paragraph and many times per document (`arXiv`, `ParSQuAD`, `DeepLabV3`, `MapReduce`,
/// `PhysRevLett`), which is exactly the shape the paragraph-local set of PDF-6e/7c misses. The
/// sections' own content is the text the paragraphs are cut from; section titles are not part of
/// it.
///
/// The shape filter is per token, so it is applied while counting: a document is far too large to
/// hold every token of it in a map, and no token that fails the name shape can ever be exempt.
fn document_name_tokens(document: &Document) -> HashSet<String> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    fn visit(section: &Section, counts: &mut HashMap<String, usize>) {
        count_name_tokens(section.content.chars(), counts);
        for child in &section.children {
            visit(child, counts);
        }
    }
    for section in &document.root_sections {
        visit(section, &mut counts);
    }
    repeated_from_counts(counts)
}

/// Counts the name-shaped tokens of one run of text, in one pass. Tokens are maximal runs of
/// alphanumeric characters; a token that is not name-shaped is dropped rather than counted, since
/// [`is_name_shaped_token`] does not depend on the count.
fn count_name_tokens(chars: impl Iterator<Item = char>, counts: &mut HashMap<String, usize>) {
    let mut token = String::new();
    for ch in chars {
        if ch.is_alphanumeric() {
            token.push(ch);
        } else if !token.is_empty() {
            let done = std::mem::take(&mut token);
            if is_name_shaped_token(&done) {
                *counts.entry(done).or_default() += 1;
            }
        }
    }
    if is_name_shaped_token(&token) {
        *counts.entry(token).or_default() += 1;
    }
}

fn repeated_from_counts(counts: HashMap<String, usize>) -> HashSet<String> {
    counts
        .into_iter()
        .filter(|(_, count)| *count >= 2)
        .map(|(token, _)| token)
        .collect()
}

/// The name shape both repeated-token sets require: a run of two or more ASCII capitals
/// (`ChatGPT`, `LLaMA`), or a capital followed by one interior capital (`TensorFlow`, `PyTorch`).
/// A merged run of ordinary words (`thecaseofRedPajama`) carries neither and keeps counting, and
/// so does a math token (`𝑥𝑖`, `Φ`), whose capitals are not ASCII letters.
fn is_name_shaped_token(token: &str) -> bool {
    has_capital_run(token) || is_capitalized_name_token(token)
}

/// PDF-7c (#232): a repeated token that starts with a capital and carries one interior
/// capital is a name too (`TensorFlow`, `PyTorch`, `LaTeX`, `GitHub`, `OpenAI`, `WebTables`,
/// `EchoMimicV2`) - the two-adjacent-capitals shape PDF-6e wrote is only the acronym-shaped
/// half of them. Starting with a capital is what keeps the shape honest: a merged run of
/// ordinary words (`thecaseofRedPajama`) starts lowercase and keeps counting even when it
/// repeats. Both letters are ASCII, as `has_capital_run` already is, so a garbled text
/// layer's lowercase-led tokens are never names.
fn is_capitalized_name_token(token: &str) -> bool {
    let mut chars = token.chars();
    chars.next().is_some_and(|first| first.is_ascii_uppercase())
        && chars.any(|ch| ch.is_ascii_uppercase())
}

fn has_capital_run(token: &str) -> bool {
    let mut run = 0usize;
    for ch in token.chars() {
        if ch.is_ascii_uppercase() {
            run += 1;
            if run >= 2 {
                return true;
            }
        } else {
            run = 0;
        }
    }
    false
}

fn is_repeated_name_token(chars: &[char], index: usize, tokens: &HashSet<String>) -> bool {
    let mut start = index;
    while start > 0 && chars[start - 1].is_alphanumeric() {
        start -= 1;
    }
    let mut end = index;
    while end + 1 < chars.len() && chars[end + 1].is_alphanumeric() {
        end += 1;
    }
    tokens.contains(&chars[start..=end].iter().copied().collect::<String>())
}

/// A digit directly before a capital run of at most two letters that ends its token: a size
/// (`7B`), a dimension (`3D`), a unit (`36GB`, `4K,`), a protocol (`2PC`, `3PC`), a panel
/// label (`Fig. 3A`). The reference extractor produces these tokens exactly as written, so
/// the guard would be inventing a lost space. The two shapes that carry real glue keep
/// counting: a capital run of three or more (`3642SCIENCE`, `10GUO-DONGHONG`, an author
/// list, the Caesar-shifted `7KHREVHUYDWRU`) and a capital continued by lowercase
/// (`7Binstruct`, `5Gnetwork`).
fn is_tight_unit_capital(chars: &[char], index: usize) -> bool {
    // chars[index] is the uppercase side of the junction.
    let mut run = 0usize;
    while chars
        .get(index + run)
        .is_some_and(|next| next.is_uppercase())
    {
        run += 1;
    }
    run <= 2
        && !chars
            .get(index + run)
            .is_some_and(|next| next.is_alphabetic())
}

fn lowercase_run_starting_at(chars: &[char], index: usize) -> usize {
    let mut run = 0usize;
    while chars
        .get(index + run)
        .is_some_and(|next| next.is_lowercase())
    {
        run += 1;
    }
    run
}

fn is_surname_junction(chars: &[char], index: usize) -> bool {
    // chars[index - 1] is the lowercase side of the junction.
    if chars[index - 1] != 'c' {
        return false;
    }
    (index >= 2 && chars[index - 2] == 'M')
        || (index >= 3 && chars[index - 3] == 'M' && chars[index - 2] == 'a')
}

fn uppercase_run_ending_at(chars: &[char], end: usize) -> usize {
    let mut run = 0usize;
    let mut cursor = end;
    loop {
        if chars[cursor].is_uppercase() {
            run += 1;
        } else {
            break;
        }
        if cursor == 0 {
            break;
        }
        cursor -= 1;
    }
    run
}

/// Extraction corruption that doubles every character ("NNoottee", "WWhhiillee"):
/// an alphabetic token whose characters are almost entirely pairwise-doubled runs.
/// `pub(crate)` for the PDF page-break join's coarse-verdict rehearsal.
#[doc(hidden)]
pub(crate) fn contains_doubled_character_token(text: &str) -> bool {
    let chars = text.chars().collect::<Vec<_>>();
    let mut cursor = 0usize;
    while cursor < chars.len() {
        if !chars[cursor].is_alphabetic() {
            cursor += 1;
            continue;
        }
        let start = cursor;
        while cursor < chars.len() && chars[cursor].is_alphabetic() {
            cursor += 1;
        }
        if cursor - start >= MIN_DOUBLED_RUN_CHARS
            && token_is_pairwise_doubled(&chars[start..cursor])
        {
            return true;
        }
    }
    false
}

fn token_is_pairwise_doubled(token: &[char]) -> bool {
    let mut doubled_runs = 0usize;
    let mut doubled_chars = 0usize;
    let mut index = 0usize;
    while index < token.len() {
        let mut run = 1usize;
        while index + run < token.len() && token[index + run] == token[index] {
            run += 1;
        }
        if run == 2 {
            doubled_runs += 1;
            doubled_chars += 2;
        }
        index += run;
    }
    // Real words contain scattered doubles ("bookkeeping", "committee"); systematic
    // corruption doubles nearly every character.
    doubled_runs >= 3 && doubled_chars * 5 >= token.len() * 4
}

/// Journal-masthead / bibliographic metadata evidence. Citation markers (Vol/No/pp +
/// digits), dates, links, and rights markers also appear inside legitimate prose, so
/// the signal is *density*: a masthead packs several markers into a handful of words
/// while citation-dense prose spreads them across sentences.
///
/// PDF-7d (#232): density alone is not a masthead. A running head plus a date or a volume in
/// the next sentence reaches four markers in ten words and is ordinary body prose. The best
/// window must also carry one *strong* marker - a volume/number/pages word with its number, a
/// DOI or URL, or a rights marker - unless the paragraph is short enough (a two-line header)
/// that keeping it coarse costs almost nothing. Every other format keeps #139's density rule.
/// `pub(crate)` for the PDF page-break join's coarse-verdict rehearsal.
#[doc(hidden)]
pub(crate) fn has_bibliographic_metadata_run(text: &str, guard: FallbackGuardProfile) -> bool {
    let markers = bibliographic_marker_counts(text, guard);
    if markers.len() < MIN_BIBLIOGRAPHIC_MARKERS {
        return false;
    }
    let window = BIBLIOGRAPHIC_WINDOW_WORDS.min(markers.len());
    let mut current = 0usize;
    let mut current_strong = 0usize;
    for marker in &markers[..window] {
        current += marker.count;
        current_strong += usize::from(marker.strong);
    }
    let mut best = current;
    let mut best_strong = current_strong > 0;
    for index in window..markers.len() {
        current += markers[index].count;
        current -= markers[index - window].count;
        current_strong += usize::from(markers[index].strong);
        current_strong -= usize::from(markers[index - window].strong);
        if current > best || (current == best && current_strong > 0) {
            best = current;
            best_strong = current_strong > 0;
        }
    }
    if best < MIN_BIBLIOGRAPHIC_MARKERS {
        return false;
    }
    guard != FallbackGuardProfile::PdfProse
        || best_strong
        || text.chars().count() < SHORT_MASTHEAD_PARAGRAPH_CHARS
}

/// One word's bibliographic evidence: how many markers it carries, and whether one of them is
/// strong (`Vol.146`, `No.3642`, `pp.347`, a DOI or URL, a rights marker). A date is a marker but
/// not a strong one: a running head carries dates without being a masthead.
#[derive(Clone, Copy, Debug, Default)]
struct BibliographicMarker {
    count: usize,
    strong: bool,
}

/// Per-word bibliographic marker counts used for the density check. `guard` decides only the
/// PDF date rule (`PdfProse`): every other format counts a year beside a month as its own marker,
/// exactly as #139 wrote it.
fn bibliographic_marker_counts(
    text: &str,
    guard: FallbackGuardProfile,
) -> Vec<BibliographicMarker> {
    let words = text
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>();
    let mut counts = Vec::with_capacity(words.len());
    for (index, word) in words.iter().enumerate() {
        let lower = word.to_lowercase();
        let next_is_number = words
            .get(index + 1)
            .is_some_and(|next| next.chars().next().is_some_and(|ch| ch.is_ascii_digit()));
        let mut marker = BibliographicMarker::default();
        if matches!(
            lower.as_str(),
            "vol" | "volume" | "no" | "number" | "issue" | "series" | "pp" | "p" | "pages"
        ) && next_is_number
        {
            marker.count += 1;
            // `series` names a series, not a volume, number or page: a masthead's strong marker
            // is a volume/number/pages word followed by its number.
            marker.strong = lower != "series";
        }
        if is_month_word(&lower) && nearby_number(&words, index) {
            marker.count += 1;
        }
        if word.len() == 4
            && word.bytes().all(|byte| byte.is_ascii_digit())
            && let Ok(year) = word.parse::<u32>()
            && (1800..=2099).contains(&year)
            && !(guard == FallbackGuardProfile::PdfProse && near_month_word(&words, index))
        {
            marker.count += 1;
        }
        if lower.contains("http")
            || lower.contains("www.")
            || lower.contains("url")
            || lower == "doi"
        {
            marker.count += 1;
            marker.strong = true;
        }
        if matches!(lower.as_str(), "copyright" | "isbn" | "issn") {
            marker.count += 1;
            marker.strong = true;
        }
        counts.push(marker);
    }
    counts
}

/// PDF-7d (#232): is this paragraph part of a references block, even when the section title does
/// not say so? A line that is a references heading (`References`, `R EFERENCES`) or a numbered
/// citation list with two strong markers is a bibliography, not a masthead.
/// `pub(crate)` for the PDF page-break join's coarse-verdict rehearsal.
#[doc(hidden)]
pub(crate) fn paragraph_is_references_block(text: &str, guard: FallbackGuardProfile) -> bool {
    text.lines().any(is_references_heading_line)
        || (opens_with_numbered_citation(text)
            && strong_marker_count(text, guard) >= MIN_REFERENCES_CITATION_STRONG_MARKERS)
}

/// A section title names a references block when it carries one of the reference names:
/// `References`, `7 References`, `REFERENCES AND NOTES`, `Bibliography`, `Works Cited`.
fn is_references_section_title(title: &str) -> bool {
    let normalized = normalize_heading(title);
    if normalized.is_empty() {
        return false;
    }
    let unspaced = without_whitespace(&normalized);
    REFERENCES_NAMES.iter().any(|name| {
        contains_references_name(&normalized, name) || unspaced.contains(&without_whitespace(name))
    })
}

/// A line of a paragraph is a references heading when it *is* the heading, possibly followed by
/// the first citation (`REFERENCES [1] M. Armbrust ...`) or by a colon. LaTeX letterspaces the
/// word (`R EFERENCES`), so the comparison is repeated with the whitespace dropped.
fn is_references_heading_line(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty()
        || trimmed.len() > REFERENCES_HEADING_MAX_CHARS
        || !references_heading_could_match(trimmed)
    {
        return false;
    }
    let normalized = normalize_heading(trimmed);
    if normalized.is_empty() {
        return false;
    }
    if REFERENCES_NAMES
        .iter()
        .any(|name| starts_with_references_name(&normalized, name))
    {
        return true;
    }
    // `R EFERENCES`, `R E F E R E N C E S`: dropping the whitespace restores the word, and the
    // character after it must not continue it (`Referencesarelisted` is a sentence).
    let unspaced = without_whitespace(&normalized);
    REFERENCES_NAMES.iter().any(|name| {
        let name = without_whitespace(name);
        unspaced.strip_prefix(&name).is_some_and(|rest| {
            !rest
                .chars()
                .next()
                .is_some_and(|ch| ch.is_ascii_lowercase())
        })
    })
}

/// Cheap rejection before `normalize_heading` allocates: the first word that is not a section
/// number has to start with one of the names' first letters. A paragraph's lines are scanned for
/// every PDF prose paragraph, so the common line pays one pass and no allocation.
fn references_heading_could_match(line: &str) -> bool {
    for token in line.split_whitespace().take(3) {
        if token_is_section_number(token) {
            continue;
        }
        let Some(first) = token.chars().find(|ch| ch.is_alphabetic()) else {
            continue;
        };
        return matches!(first.to_ascii_lowercase(), 'r' | 'b' | 'w' | 'l' | '参');
    }
    false
}

fn token_is_section_number(token: &str) -> bool {
    let token = token.trim_matches(['.', ')', ':', '-']);
    if token.is_empty() {
        return false;
    }
    if token.chars().all(|ch| ch.is_ascii_digit()) {
        return true;
    }
    token.len() <= 7
        && token.chars().all(|ch| {
            matches!(
                ch.to_ascii_lowercase(),
                'i' | 'v' | 'x' | 'l' | 'c' | 'd' | 'm'
            )
        })
}

/// A citation list opens with `[n]`: `[1] A. Author, ...`.
fn opens_with_numbered_citation(text: &str) -> bool {
    let mut chars = text.trim_start().chars();
    if chars.next() != Some('[') {
        return false;
    }
    let mut saw_digit = false;
    for ch in chars {
        if ch.is_ascii_digit() {
            saw_digit = true;
            continue;
        }
        return saw_digit && ch == ']';
    }
    false
}

fn strong_marker_count(text: &str, guard: FallbackGuardProfile) -> usize {
    bibliographic_marker_counts(text, guard)
        .iter()
        .filter(|marker| marker.strong)
        .count()
}

/// Lowercase, collapse whitespace, trim punctuation, and drop a leading section number or Roman
/// numeral (`7 References`, `7.1 References`, `IV. Works Cited`).
fn normalize_heading(text: &str) -> String {
    let lowered = text.trim().to_lowercase();
    let collapsed = lowered.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = collapsed
        .trim_matches(|ch: char| !ch.is_alphanumeric())
        .to_string();
    let mut rest = trimmed.as_str();
    loop {
        let next = rest.trim_start_matches(|ch: char| {
            ch.is_ascii_digit() || ch.is_whitespace() || matches!(ch, '.' | ':' | '#' | '-' | '§')
        });
        if next.len() == rest.len() {
            break;
        }
        rest = next;
    }
    if let Some(roman) = roman_numeral_prefix(rest) {
        rest = roman;
    }
    rest.to_string()
}

/// `iv. works cited` -> `works cited`; `references` has no numeral prefix and is returned as is.
fn roman_numeral_prefix(text: &str) -> Option<&str> {
    let numeral_len = text
        .chars()
        .take_while(|ch| {
            matches!(
                ch.to_ascii_lowercase(),
                'i' | 'v' | 'x' | 'l' | 'c' | 'd' | 'm'
            )
        })
        .count();
    if numeral_len == 0 || numeral_len > 6 {
        return None;
    }
    let rest = &text[numeral_len..];
    let trimmed = rest.trim_start_matches(['.', ')', ':', '-', ' ']);
    (trimmed.len() < rest.len()).then_some(trimmed)
}

fn without_whitespace(text: &str) -> String {
    text.chars().filter(|ch| !ch.is_whitespace()).collect()
}

fn contains_references_name(text: &str, name: &str) -> bool {
    if !name.is_ascii() {
        return text.contains(name);
    }
    let mut offset = 0usize;
    while let Some(found) = text[offset..].find(name) {
        let start = offset + found;
        let end = start + name.len();
        let before_ok = text[..start]
            .chars()
            .next_back()
            .is_none_or(|ch| !ch.is_alphanumeric());
        let after_ok = text[end..]
            .chars()
            .next()
            .is_none_or(|ch| !ch.is_alphanumeric());
        if before_ok && after_ok {
            return true;
        }
        offset = end;
    }
    false
}

fn starts_with_references_name(text: &str, name: &str) -> bool {
    let Some(rest) = text.strip_prefix(name) else {
        return false;
    };
    rest.chars().next().is_none_or(|ch| !ch.is_alphanumeric())
}

fn is_month_word(word: &str) -> bool {
    matches!(
        word.get(..3),
        Some(
            "jan"
                | "feb"
                | "mar"
                | "apr"
                | "may"
                | "jun"
                | "jul"
                | "aug"
                | "sep"
                | "oct"
                | "nov"
                | "dec"
        )
    ) && word.chars().all(|ch| ch.is_alphabetic())
}

/// A 4-digit year within +-2 words of a month word is one date, not a second marker. The month
/// marker already prices that date; counting the year again turns `January 2000 through December
/// 2016` into four markers in ten words. A masthead (`Vol.146, No.3642 (Oct.16,1964), pp.347-353`)
/// keeps its volume, number and pages markers, so it still reaches the threshold.
fn near_month_word(words: &[&str], index: usize) -> bool {
    let lo = index.saturating_sub(2);
    let hi = (index + 3).min(words.len());
    words[lo..hi]
        .iter()
        .enumerate()
        .any(|(offset, word)| lo + offset != index && is_month_word(&word.to_lowercase()))
}

fn nearby_number(words: &[&str], index: usize) -> bool {
    let lo = index.saturating_sub(2);
    let hi = (index + 3).min(words.len());
    words[lo..hi].iter().enumerate().any(|(offset, word)| {
        lo + offset != index && word.chars().next().is_some_and(|ch| ch.is_ascii_digit())
    })
}

fn looks_like_fenced_code(text: &str) -> bool {
    let trimmed = text.trim();
    let mut lines = trimmed.lines().filter(|line| !line.trim().is_empty());
    let Some(first) = lines.next() else {
        return false;
    };
    let marker = if first.trim_start().starts_with("```") {
        "```"
    } else if first.trim_start().starts_with("~~~") {
        "~~~"
    } else {
        return false;
    };

    trimmed
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .is_some_and(|line| line.trim_start().starts_with(marker))
}

fn looks_like_indented_code(text: &str) -> bool {
    let mut saw_line = false;
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        saw_line = true;
        if !(line.starts_with('\t') || line.starts_with("    ")) {
            return false;
        }
    }
    saw_line
}

fn looks_like_markdown_table(text: &str) -> bool {
    let lines = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect::<Vec<_>>();
    if lines.len() < 2 || !lines[0].contains('|') || !lines[1].contains('|') {
        return false;
    }

    let delimiter_cells = lines[1]
        .trim()
        .trim_matches('|')
        .split('|')
        .map(str::trim)
        .collect::<Vec<_>>();

    delimiter_cells.len() >= 2
        && delimiter_cells
            .iter()
            .all(|cell| is_table_delimiter_cell(cell))
}

fn is_table_delimiter_cell(cell: &str) -> bool {
    let cell = cell.strip_prefix(':').unwrap_or(cell);
    let cell = cell.strip_suffix(':').unwrap_or(cell);
    cell.len() >= 3 && cell.chars().all(|ch| ch == '-')
}

fn strip_line_ending(line: &str) -> &str {
    let line = line.strip_suffix('\n').unwrap_or(line);
    line.strip_suffix('\r').unwrap_or(line)
}

/// Test hook: how many times any document has been segmented in this process. The open path must
/// segment each document once, and `tests/epub_open_segmentation_once.rs` reads this counter to
/// prove it; the cost is one relaxed increment per build.
#[doc(hidden)]
pub static SEGMENTATION_BUILDS: AtomicUsize = AtomicUsize::new(0);

// ---------------------------------------------------------------------------------------------
// Test-only: the pre-R5b implementations.
//
// `tests/segmentation_speedups.rs` and the real-book check compare each of these against the
// implementation that replaced it, paragraph by paragraph and section by section, on every fixture
// and on real books. They are `#[doc(hidden)]`; no production path calls them.
// ---------------------------------------------------------------------------------------------

/// The candidate list the pre-R5b code built: every block gap sliced with
/// `NormalizedTextRange::slice`, which revalidates the whole section per call.
#[doc(hidden)]
pub fn section_paragraph_candidates_linear_scan(
    section: &Section,
    block_map: Option<&NormalizedBlockMap>,
) -> Vec<ParagraphCandidate> {
    let content = &section.content;
    let Some(block_map) = block_map else {
        return fallback_paragraph_candidates_linear_scan(
            content,
            NormalizedTextRange::new(0, section.normalized_text_len())
                .expect("whole Section range must be ordered"),
        );
    };

    let blocks = block_map
        .blocks
        .iter()
        .filter(|block| block.owner_section_id == section.id)
        .collect::<Vec<_>>();
    if blocks.is_empty() {
        return fallback_paragraph_candidates_linear_scan(
            content,
            NormalizedTextRange::new(0, section.normalized_text_len())
                .expect("whole Section range must be ordered"),
        );
    }

    let mut candidates = Vec::new();
    let mut cursor = 0usize;
    for block in blocks {
        if cursor < block.normalized_range.start() {
            let gap = NormalizedTextRange::new(cursor, block.normalized_range.start())
                .expect("validated block gap must be ordered");
            candidates.extend(fallback_paragraph_candidates_linear_scan(content, gap));
        }
        candidates.push(ParagraphCandidate {
            range: block.normalized_range,
            source: block_paragraph_source(block.kind),
        });
        cursor = block.normalized_range.end();
    }

    if cursor < section.normalized_text_len() {
        let tail = NormalizedTextRange::new(cursor, section.normalized_text_len())
            .expect("validated trailing gap must be ordered");
        candidates.extend(fallback_paragraph_candidates_linear_scan(content, tail));
    }

    candidates
}

fn fallback_paragraph_candidates_linear_scan(
    content: &str,
    owner_range: NormalizedTextRange,
) -> Vec<ParagraphCandidate> {
    let slice = owner_range
        .slice(content)
        .expect("fallback range must be a valid Section slice");
    paragraph_ranges(slice)
        .into_iter()
        .map(|range| {
            let range = NormalizedTextRange::new(
                owner_range.start() + range.start(),
                owner_range.start() + range.end(),
            )
            .expect("offset fallback paragraph range must be ordered");
            ParagraphCandidate {
                range,
                source: ParagraphBoundarySource::Fallback,
            }
        })
        .collect()
}

/// The candidate list the current code builds, for the same section and block map.
#[doc(hidden)]
pub fn section_paragraph_candidates_indexed(
    section: &Section,
    block_map: Option<&NormalizedBlockMap>,
) -> Vec<ParagraphCandidate> {
    let index = section.normalized_text_index();
    let blocks = section_blocks(block_map, section);
    section_paragraph_candidates(&index, &blocks)
}

/// The content class the pre-R5b code found: a linear scan over the whole block map.
#[doc(hidden)]
pub fn paragraph_content_class_whole_map_scan(
    block_map: Option<&NormalizedBlockMap>,
    owner_section_id: &SectionId,
    range: NormalizedTextRange,
    text: &str,
) -> ParagraphContentClass {
    if let Some(block) = block_map.and_then(|map| {
        map.blocks.iter().find(|block| {
            block.owner_section_id == *owner_section_id && block.normalized_range == range
        })
    }) {
        return match block.kind {
            NormalizedBlockKind::Paragraph => ParagraphContentClass::NativeParagraph,
            NormalizedBlockKind::BlockQuote => ParagraphContentClass::BlockQuote,
            NormalizedBlockKind::ListItem => ParagraphContentClass::ListItem,
            NormalizedBlockKind::Preformatted => ParagraphContentClass::Preformatted,
            NormalizedBlockKind::Table => ParagraphContentClass::Table,
        };
    }

    classify_fallback_paragraph_content(text)
}

/// The content class the current code finds: a binary search over the section's own blocks.
#[doc(hidden)]
pub fn paragraph_content_class_in_section(
    block_map: Option<&NormalizedBlockMap>,
    owner_section_id: &SectionId,
    range: NormalizedTextRange,
    text: &str,
) -> ParagraphContentClass {
    let blocks = block_map
        .map(|map| {
            map.blocks
                .iter()
                .filter(|block| block.owner_section_id == *owner_section_id)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    paragraph_content_class(&blocks, range, text)
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap};

    use super::*;
    use crate::domain::{ContentHash, DocumentId, DocumentSource, Location, MediaType, TextUnitId};

    fn section(
        id: &str,
        parent_id: Option<&str>,
        content: &str,
        children: Vec<Section>,
    ) -> Section {
        Section {
            id: SectionId(id.into()),
            parent_id: parent_id.map(|id| SectionId(id.into())),
            title: id.into(),
            level: 1,
            content: content.into(),
            location: Location::default(),
            children,
        }
    }

    fn document(root_sections: Vec<Section>) -> Document {
        let source = DocumentSource("fixture://compact-boundaries".into());
        let content_hash = ContentHash::of_bytes(b"compact-boundaries");
        Document {
            id: DocumentId::derive(&source, &content_hash),
            source,
            title: "Compact boundaries".into(),
            media_type: MediaType("application/epub+zip".into()),
            content_hash,
            metadata: BTreeMap::new(),
            root_sections,
        }
    }

    /// One expected paragraph: its text, its content class and its sentence texts.
    type ExpectedParagraph = (&'static str, ParagraphContentClass, Vec<&'static str>);
    /// One expected section: its id and its paragraphs.
    type ExpectedSection = (&'static str, Vec<ExpectedParagraph>);

    /// Two prose paragraphs (ASCII sentences), one fenced code paragraph, and a nested CJK
    /// section whose source orders continue its parent's.
    fn fixtures() -> Vec<(&'static str, Document)> {
        vec![
            (
                "mixed",
                document(vec![section(
                    "s1",
                    None,
                    "Alpha one. Alpha two.\n\nBeta three! Beta four?\n\n```\ncode block\n```\n",
                    vec![section("s2", Some("s1"), "第一句。第二句！\n", Vec::new())],
                )]),
            ),
            (
                "single",
                document(vec![section(
                    "only",
                    None,
                    "Only one sentence here.\n",
                    Vec::new(),
                )]),
            ),
        ]
    }

    /// Every field the pre-compaction `ParagraphBoundary`, `SentenceBoundary` and
    /// `SentenceCoverageBoundary` stored, read back through the compact accessors.
    #[test]
    fn compact_boundaries_round_trip_every_field() {
        let (label, document) = fixtures().remove(0);
        let segmentation = document.segmentation();

        let expected: Vec<ExpectedSection> = vec![
            (
                "s1",
                vec![
                    (
                        "Alpha one. Alpha two.",
                        ParagraphContentClass::ProseOrUnknown,
                        vec!["Alpha one.", "Alpha two."],
                    ),
                    (
                        "Beta three! Beta four?",
                        ParagraphContentClass::ProseOrUnknown,
                        vec!["Beta three!", "Beta four?"],
                    ),
                    (
                        "```\ncode block\n```",
                        ParagraphContentClass::CodeBlock,
                        vec![],
                    ),
                ],
            ),
            (
                "s2",
                vec![(
                    "第一句。第二句！",
                    ParagraphContentClass::ProseOrUnknown,
                    vec!["第一句。", "第二句！"],
                )],
            ),
        ];

        assert_eq!(label, "mixed");
        assert_eq!(segmentation.sections.len(), expected.len());
        let mut paragraph_source_order = 0usize;
        let mut sentence_source_order = 0usize;

        for (section, (section_id, paragraphs)) in segmentation.sections.iter().zip(expected) {
            assert_eq!(section.section_id.0, section_id);
            let owner = document
                .find_section(&section.section_id)
                .expect("segmented section must exist in its document");
            let index = owner.normalized_text_index();

            assert_eq!(section.paragraphs.len(), paragraphs.len());
            assert_eq!(
                section.sentences.len(),
                paragraphs
                    .iter()
                    .map(|(_, _, sentences)| sentences.len())
                    .sum::<usize>()
            );
            assert_eq!(section.sentence_coverage.len(), paragraphs.len());

            let mut sentence_offset = 0usize;
            for (offset, (boundary, (text, content_class, expected_sentences))) in
                section.paragraphs.iter().zip(paragraphs).enumerate()
            {
                assert_eq!(boundary.paragraph_index(), offset + 1);
                assert_eq!(boundary.source_order(), paragraph_source_order);
                assert_eq!(
                    index
                        .slice(boundary.range())
                        .expect("paragraph range must be an owner slice"),
                    text
                );

                let paragraph_range = boundary.range();
                let coverage = &section.sentence_coverage[offset];
                assert_eq!(coverage.paragraph_index(), offset + 1);
                assert_eq!(coverage.paragraph_range(), paragraph_range);
                assert_eq!(coverage.content_class(), content_class);
                assert_eq!(coverage.sentence_count(), expected_sentences.len());

                let mut sentence_chars = 0usize;
                for (sentence_index, sentence_text) in expected_sentences.iter().enumerate() {
                    let sentence = &section.sentences[sentence_offset];
                    assert_eq!(sentence.paragraph_index(), offset + 1);
                    assert_eq!(sentence.sentence_index(), sentence_index + 1);
                    assert_eq!(sentence.source_order(), sentence_source_order);
                    assert_eq!(
                        index
                            .slice(sentence.range())
                            .expect("sentence range must be an owner slice"),
                        *sentence_text
                    );
                    // The dropped `parent_range`, derived back from the paragraph.
                    assert_eq!(
                        section.paragraph_range(sentence.paragraph_index()),
                        Some(paragraph_range)
                    );
                    sentence_chars += sentence.range().len();
                    sentence_offset += 1;
                    sentence_source_order += 1;
                }

                let paragraph_chars = text.chars().count();
                assert_eq!(coverage.paragraph_chars(), paragraph_chars);
                assert_eq!(coverage.sentence_chars(), sentence_chars);
                // A coarse paragraph keeps its whole text as coarse-only chars and reports no
                // separator chars of its own.
                assert_eq!(
                    coverage.separator_chars(),
                    if expected_sentences.is_empty() {
                        0
                    } else {
                        paragraph_chars - sentence_chars
                    }
                );
                assert_eq!(
                    coverage.coarse_only_chars(),
                    if expected_sentences.is_empty() {
                        paragraph_chars
                    } else {
                        0
                    }
                );
                assert_eq!(
                    coverage.eligibility(),
                    if expected_sentences.is_empty() {
                        SentenceEligibility::CoarseParagraphOnly
                    } else {
                        SentenceEligibility::Eligible
                    }
                );
                paragraph_source_order += 1;
            }
            assert_eq!(sentence_offset, section.sentences.len());
        }

        assert_eq!(paragraph_source_order, 4);
        assert_eq!(sentence_source_order, 6);
    }

    /// The parent range is no longer stored, so it must be exactly what the paragraph of the same
    /// section says it is — for every sentence of every fixture.
    #[test]
    fn derived_parent_range_equals_the_parent_paragraph_for_every_sentence() {
        for (label, document) in fixtures() {
            let segmentation = document.segmentation();
            let hash = document.normalized_document_hash();
            let (_, sentence_units) = segmentation.materialize(&document, &hash);
            let coverage_ids: HashMap<(String, usize), TextUnitId> = sentence_units
                .coverage
                .iter()
                .map(|coverage| {
                    (
                        (
                            coverage.owner_section_id.0.clone(),
                            coverage.paragraph_index,
                        ),
                        coverage.paragraph_id.clone(),
                    )
                })
                .collect();

            let mut sentences = 0usize;
            for section in &segmentation.sections {
                for sentence in &section.sentences {
                    let parent = section
                        .paragraph_range(sentence.paragraph_index())
                        .unwrap_or_else(|| {
                            panic!("fixture {label}: sentence has no parent paragraph")
                        });
                    // Exactly one paragraph contains the sentence text, and it is the one the
                    // sentence names: that range is the value the old struct stored.
                    let containing = section
                        .paragraphs
                        .iter()
                        .filter(|paragraph| {
                            paragraph.range().start() <= sentence.range().start()
                                && sentence.range().end() <= paragraph.range().end()
                        })
                        .collect::<Vec<_>>();
                    assert_eq!(containing.len(), 1, "fixture {label}");
                    assert_eq!(
                        containing[0].paragraph_index(),
                        sentence.paragraph_index(),
                        "fixture {label}"
                    );
                    assert_eq!(containing[0].range(), parent, "fixture {label}");
                    sentences += 1;
                }
            }
            assert!(sentences > 0, "fixture {label} has no sentences");

            // Materialization builds the parent id from the derived range and the coverage id from
            // the paragraph's own range: equal ids prove both ranges are the same value.
            for unit in &sentence_units.units {
                let coverage_id = coverage_ids
                    .get(&(unit.owner_section_id.0.clone(), unit.paragraph_index))
                    .unwrap_or_else(|| {
                        panic!("fixture {label}: sentence paragraph has no coverage")
                    });
                assert_eq!(&unit.parent_paragraph_id, coverage_id, "fixture {label}");
            }
        }
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn a_boundary_that_does_not_fit_32_bits_is_an_error() {
        let range = NormalizedTextRange::new(0, 8).expect("ordered fixture range");
        assert!(SentenceBoundary::new(1, 1, 0, range).is_ok());
        assert!(ParagraphBoundary::new(1, 0, range).is_ok());
        assert_eq!(
            SentenceBoundary::new(usize::MAX, 1, 0, range),
            Err(SegmentationError::BoundaryOverflow {
                field: "sentence.paragraph_index",
                value: usize::MAX,
            })
        );
        assert_eq!(
            ParagraphBoundary::new(1, usize::MAX, range),
            Err(SegmentationError::BoundaryOverflow {
                field: "paragraph.source_order",
                value: usize::MAX,
            })
        );
        assert_eq!(
            SentenceCoverageBoundary::new(
                1,
                range,
                ParagraphContentClass::ProseOrUnknown,
                SentenceEligibility::Eligible,
                8,
                8,
                0,
                0,
                usize::MAX,
            ),
            Err(SegmentationError::BoundaryOverflow {
                field: "coverage.sentence_count",
                value: usize::MAX,
            })
        );
    }

    /// PDF-6d: the four shapes that a PDF paragraph uses for a size, a dimension, a unit and a
    /// panel label stop counting, and only for PDF prose.
    #[test]
    fn a_terminal_single_capital_after_a_digit_is_not_glue_in_pdf_prose() {
        for text in [
            "the 7B model",
            "an 13B-parameter model",
            "a 3D scene",
            "see Fig. 3A for details",
            "2D and 4K and 5G",
        ] {
            assert_eq!(
                missing_space_glue_events(text, FallbackGuardProfile::PdfProse),
                0,
                "{text}"
            );
            // Every other format keeps the junction exactly as #139 wrote it.
            assert_eq!(
                missing_space_glue_events(text, FallbackGuardProfile::AllFormats),
                text.chars()
                    .collect::<Vec<_>>()
                    .windows(2)
                    .filter(|pair| pair[0].is_ascii_digit() && pair[1].is_uppercase())
                    .count(),
                "{text}"
            );
            assert!(
                missing_space_glue_events(text, FallbackGuardProfile::AllFormats) > 0,
                "{text}"
            );
        }
    }

    /// PDF-6d: the two shapes that carry real glue keep counting in a PDF paragraph too.
    #[test]
    fn glue_shapes_after_a_digit_still_count_in_pdf_prose() {
        for (text, expected) in [
            // An uppercase run of three or more: the #139 masthead shape.
            ("Number 3642SCIENCE Strong Inference", 1),
            // An author list and a running header glued to a page number.
            ("10GUO-DONGHONGANDZILILIM", 1),
            // A single capital continued by lowercase: two words merged. The `:A` before it is a
            // second event of its own kind, so the pair counts two.
            ("Birbal:Anefficient7Binstruct-model", 2),
            ("the 5Gnetwork layer", 1),
        ] {
            assert_eq!(
                missing_space_glue_events(text, FallbackGuardProfile::PdfProse),
                expected,
                "{text}"
            );
            assert_eq!(
                missing_space_glue_events(text, FallbackGuardProfile::AllFormats),
                expected,
                "{text}"
            );
        }
    }

    /// PDF-7c (#232): a capital run of one or two that ends its token is a tight unit in a
    /// PDF paragraph (`36GB`, `474GB`, `2PC`, `3PC`); the reference extractor writes it the
    /// same way, so the guard would be inventing a lost space. The shapes that carry real
    /// damage - a run of three or more, a capital continued by lowercase - keep counting.
    #[test]
    fn a_tight_unit_capital_run_after_a_digit_is_not_glue_in_pdf_prose() {
        for text in [
            "36GB of memory",
            "474GB of memory",
            "the 2PC setting",
            "a 95HD panel",
        ] {
            assert_eq!(
                missing_space_glue_events(text, FallbackGuardProfile::PdfProse),
                0,
                "{text}"
            );
            // Every other format keeps the junction exactly as #139 wrote it.
            assert!(
                missing_space_glue_events(text, FallbackGuardProfile::AllFormats) > 0,
                "{text}"
            );
        }
        for (text, expected) in [
            // A run of three or more that ends its token: the shifted raster fixtures
            // and a page number glued to a running header.
            ("7KHREVHUYDWRU opens before sunrise", 1),
            ("the w24458NATIONAL header", 1),
            // A run of two continued by lowercase: two words merged. The `zC` lower->upper
            // junction is a second event of its own kind, so the pair counts two.
            ("the 2.2GHzCPUs setting", 2),
            // The digit->uppercase junction alone, inside one lowercase-led token.
            ("the a2GHzcpus setting", 1),
        ] {
            assert_eq!(
                missing_space_glue_events(text, FallbackGuardProfile::PdfProse),
                expected,
                "{text}"
            );
        }
    }

    /// PDF-6d: the other five junction kinds are untouched in PDF prose, so the shapes the #139
    /// tests pin keep the same count they have today.
    #[test]
    fn every_other_glue_kind_counts_the_same_in_pdf_prose() {
        for text in [
            "StrongInference",
            "JohnR.Platt",
            "others.John",
            ",NewSeries",
            ")provided",
            "Strong InferenceCertain systematic methods",
        ] {
            let expected = missing_space_glue_events(text, FallbackGuardProfile::AllFormats);
            assert!(expected > 0, "{text}");
            assert_eq!(
                missing_space_glue_events(text, FallbackGuardProfile::PdfProse),
                expected,
                "{text}"
            );
        }
    }

    /// PDF-6g fixtures: the four sentences the rules pin, segmented under a PDF document and
    /// under a Markdown document.
    fn pdf6g_sentences(document: &Document) -> Vec<Vec<String>> {
        let segmentation = document.segmentation();
        segmentation
            .sections
            .iter()
            .map(|section| {
                let owner = document
                    .find_section(&section.section_id)
                    .expect("segmented section must exist in its document");
                let index = owner.normalized_text_index();
                section
                    .sentences
                    .iter()
                    .map(|sentence| {
                        index
                            .slice(sentence.range())
                            .expect("sentence range must be an owner slice")
                            .to_owned()
                    })
                    .collect()
            })
            .collect()
    }

    /// PDF-6g ships R-A (`et al.`) and R-I-U (uppercase multi-letter initials): both
    /// keep a name inside one sentence under the PDF rules.
    #[test]
    fn pdf_sentence_rules_keep_initials_and_et_al_inside_the_sentence() {
        for (text, expected) in [
            (
                "E.F. Fama and K.R. French study returns. They find two factors.",
                vec![
                    "E.F. Fama and K.R. French study returns.",
                    "They find two factors.",
                ],
            ),
            (
                "Smith et al. show that X holds. Then Y follows.",
                vec!["Smith et al. show that X holds.", "Then Y follows."],
            ),
            (
                "Smith et al. (2019) report Z.",
                vec!["Smith et al. (2019) report Z."],
            ),
            (
                "as in Smith et al. The next step is W.",
                vec!["as in Smith et al.", "The next step is W."],
            ),
        ] {
            let mut document = document(vec![section("s", None, text, Vec::new())]);
            document.media_type = MediaType("application/pdf".into());
            assert_eq!(pdf6g_sentences(&document), vec![expected], "{text}");
        }
    }

    /// R-I-U is deliberately uppercase-only: the sentence-final abbreviations that sank the
    /// mixed-case R-I rule keep splitting under PDF rules.
    #[test]
    fn pdf_sentence_rules_still_split_lowercase_abbreviation_endings() {
        for (text, expected) in [
            (
                "the bound holds w.h.p. Similarly the next lemma follows.",
                vec![
                    "the bound holds w.h.p.",
                    "Similarly the next lemma follows.",
                ],
            ),
            (
                "we impose the D.b.c. Meanwhile the other case stays open.",
                vec![
                    "we impose the D.b.c.",
                    "Meanwhile the other case stays open.",
                ],
            ),
        ] {
            let mut document = document(vec![section("s", None, text, Vec::new())]);
            document.media_type = MediaType("application/pdf".into());
            assert_eq!(pdf6g_sentences(&document), vec![expected], "{text}");
        }
    }

    /// The verdict is judged on the ranges `main` uses, so a paragraph `main` frees stays
    /// sentence-eligible even when an `et al.` join would put three missing-space glue
    /// events into a single PDF-rule sentence - exactly the adding-up PDF-6f removed.
    /// The paragraph carries 3 glue events total (`,N` once, then `,N` and `,T`), split
    /// 1+2 across the boundary after `al.`: under `main`'s ranges each sentence is under
    /// `MIN_MISSING_SPACE_GLUE_EVENTS`, but under the PDF-rule ranges (`show` is
    /// lowercase, so the boundary is removed) the merged sentence holds all three and the
    /// paragraph would be served whole as a coarse unit.
    #[test]
    fn pdf_verdict_uses_the_main_ranges_not_the_pdf_rule_ranges() {
        let text = "We study ,N X et al. show that a b c ,N ,T holds. Rest follows here.";
        let mut document = document(vec![section("s", None, text, Vec::new())]);
        document.media_type = MediaType("application/pdf".into());
        let segmentation = document.segmentation();
        let section = &segmentation.sections[0];
        assert_eq!(
            section.sentence_coverage[0].eligibility(),
            SentenceEligibility::Eligible
        );
        let owner = document.find_section(&section.section_id).unwrap();
        let index = owner.normalized_text_index();
        let sentences = section
            .sentences
            .iter()
            .map(|sentence| index.slice(sentence.range()).unwrap().to_owned())
            .collect::<Vec<_>>();
        assert_eq!(
            sentences,
            vec![
                "We study ,N X et al. show that a b c ,N ,T holds.",
                "Rest follows here."
            ]
        );
    }

    /// PDF-6g R-I/R-A are PDF-only: the same four strings segment exactly as they did before
    /// the rules in every other format.
    #[test]
    fn non_pdf_formats_keep_the_old_sentence_boundaries() {
        for (text, expected) in [
            (
                "E.F. Fama and K.R. French study returns. They find two factors.",
                vec![
                    "E.F.",
                    "Fama and K.R.",
                    "French study returns.",
                    "They find two factors.",
                ],
            ),
            (
                "Smith et al. show that X holds. Then Y follows.",
                vec!["Smith et al.", "show that X holds.", "Then Y follows."],
            ),
            (
                "Smith et al. (2019) report Z.",
                vec!["Smith et al.", "(2019) report Z."],
            ),
            (
                "as in Smith et al. The next step is W.",
                vec!["as in Smith et al.", "The next step is W."],
            ),
        ] {
            let mut document = document(vec![section("s", None, text, Vec::new())]);
            document.media_type = MediaType("text/markdown".into());
            assert_eq!(pdf6g_sentences(&document), vec![expected], "{text}");
        }
    }

    /// The fullwidth full stop `．` (U+FF0E) and the halfwidth `｡` (U+FF61) end a sentence
    /// where `。` does, in every format, and the terminal cluster absorbs a following closer the
    /// same way. A `．` after a digit or a Latin letter is list numbering or a decimal point
    /// (`１．`, `3．`, `A．`, `3．14`) and does not end the sentence. ASCII `.` behaviour is
    /// unchanged.
    #[test]
    fn fullwidth_full_stop_ends_a_cjk_sentence_without_numbering_guards() {
        for (text, expected) in [
            ("甲．乙。", vec!["甲．", "乙。"]),
            ("甲｡乙。", vec!["甲｡", "乙。"]),
            ("甲．．乙。", vec!["甲．．", "乙。"]),
            ("甲．」乙。", vec!["甲．」", "乙。"]),
            ("甲．”乙。", vec!["甲．”", "乙。"]),
            ("１．概述。", vec!["１．概述。"]),
            ("3．概述。", vec!["3．概述。"]),
            ("A．概述。", vec!["A．概述。"]),
            ("3．14 是圆周率。", vec!["3．14 是圆周率。"]),
            ("甲． 乙。", vec!["甲．", "乙。"]),
            ("甲．3 人。", vec!["甲．", "3 人。"]),
            (
                "Version 3.14 stays. Next one.",
                vec!["Version 3.14 stays.", "Next one."],
            ),
        ] {
            let mut document = document(vec![section("s", None, text, Vec::new())]);
            document.media_type = MediaType("text/markdown".into());
            assert_eq!(pdf6g_sentences(&document), vec![expected], "{text}");
        }
    }

    /// sgr1 R-D (PDF only): LaTeX math extraction spaces decimals out (`0 . 5`), so the
    /// boundary must not land between the two digits. The sentence-final `0.` shape has no
    /// space before the period and still ends the sentence, even when the next sentence
    /// starts with a digit.
    #[test]
    fn pdf_sentence_rules_keep_spaced_decimals_inside_the_sentence() {
        for (text, expected) in [
            (
                "uncertainty from these candidates, where 0 . 5 < r < 1 holds.",
                vec!["uncertainty from these candidates, where 0 . 5 < r < 1 holds."],
            ),
            (
                "the phase boundary sits at p A = 0 . 1 and p C = 0 . 9 here.",
                vec!["the phase boundary sits at p A = 0 . 1 and p C = 0 . 9 here."],
            ),
            (
                "The fraction equals 0. 5 patients were enrolled.",
                vec!["The fraction equals 0.", "5 patients were enrolled."],
            ),
            (
                "The intercept is 0 . 5 and the slope is 2. Then the fit holds.",
                vec![
                    "The intercept is 0 . 5 and the slope is 2.",
                    "Then the fit holds.",
                ],
            ),
        ] {
            let mut document = document(vec![section("s", None, text, Vec::new())]);
            document.media_type = MediaType("application/pdf".into());
            assert_eq!(pdf6g_sentences(&document), vec![expected], "{text}");
        }
    }

    /// sgr1 R-N (PDF only): the final period of a numbering token that leads a line or a
    /// caption stays inside the sentence, so `2.2.` and `Fig. 3.` stop being units of their
    /// own. A cross-reference inside a sentence is not a lead and still ends it.
    #[test]
    fn pdf_sentence_rules_keep_numbering_leads_with_their_heading() {
        for (text, expected) in [
            (
                "2.2. Model architecture. We study two factors.",
                vec!["2.2. Model architecture.", "We study two factors."],
            ),
            (
                "1.1. Setup\nWe study two factors.",
                vec!["1.1. Setup\nWe study two factors."],
            ),
            (
                "Fig. 3. Returns by size group. The spread widens.",
                vec!["Fig. 3. Returns by size group.", "The spread widens."],
            ),
            (
                "Table 2. Results by year. The trend is clear.",
                vec!["Table 2. Results by year.", "The trend is clear."],
            ),
            (
                "We describe the method in Section 2.2. The rest follows.",
                vec![
                    "We describe the method in Section 2.2.",
                    "The rest follows.",
                ],
            ),
            (
                "The result equals 0. 5 patients were enrolled.",
                vec!["The result equals 0.", "5 patients were enrolled."],
            ),
        ] {
            let mut document = document(vec![section("s", None, text, Vec::new())]);
            document.media_type = MediaType("application/pdf".into());
            assert_eq!(pdf6g_sentences(&document), vec![expected], "{text}");
        }
    }

    /// fxr1 R-B (PDF only): a unit that is nothing but a numbering token is not a sentence.
    /// A list marker, a reference year and a caption label are attached to the text that
    /// follows them in the same paragraph; a real one-word sentence stays where it is, and
    /// a non-PDF format keeps the old boundaries. A trailing number R-B cannot attach
    /// forward is no sentence either, so fp1 R-S merges it into the sentence it follows.
    #[test]
    fn pdf_bare_numbering_is_attached_to_the_unit_that_follows_it() {
        for (text, expected) in [
            (
                "The section ends here. 1. Introduction. We study two factors.",
                vec![
                    "The section ends here.",
                    "1. Introduction.",
                    "We study two factors.",
                ],
            ),
            (
                "The list is long. 2.2. Model architecture. The next step follows.",
                vec![
                    "The list is long.",
                    "2.2. Model architecture.",
                    "The next step follows.",
                ],
            ),
            (
                "The entries follow. 2016. A study of invented tests. The next entry follows.",
                vec![
                    "The entries follow.",
                    "2016. A study of invented tests.",
                    "The next entry follows.",
                ],
            ),
            (
                "The entries follow. (2016). A study of invented tests. The next entry follows.",
                vec![
                    "The entries follow.",
                    "(2016). A study of invented tests.",
                    "The next entry follows.",
                ],
            ),
            (
                "The list is long. iv. The fourth step. Then the proof ends.",
                vec![
                    "The list is long.",
                    "iv. The fourth step.",
                    "Then the proof ends.",
                ],
            ),
            (
                "The values are listed below. Table 2. Results by year. The trend is clear.",
                vec![
                    "The values are listed below.",
                    "Table 2. Results by year.",
                    "The trend is clear.",
                ],
            ),
            (
                "The answer is 42. It holds.",
                vec!["The answer is 42.", "It holds."],
            ),
            ("Yes. It does.", vec!["Yes.", "It does."]),
            // fp1 R-S: a number R-B cannot attach forward (it ends the paragraph) is still
            // not a sentence of its own, so it joins the sentence it follows instead.
            ("The list ends here. 3.", vec!["The list ends here. 3."]),
        ] {
            let mut document = document(vec![section("s", None, text, Vec::new())]);
            document.media_type = MediaType("application/pdf".into());
            assert_eq!(pdf6g_sentences(&document), vec![expected], "{text}");
        }

        // The attachment is PDF-only: every other format keeps the old boundaries.
        let mut document = document(vec![section(
            "s",
            None,
            "The section ends here. 1. Introduction. We study two factors.",
            Vec::new(),
        )]);
        document.media_type = MediaType("text/markdown".into());
        assert_eq!(
            pdf6g_sentences(&document),
            vec![vec![
                "The section ends here.",
                "1.",
                "Introduction.",
                "We study two factors.",
            ]]
        );
    }

    /// fp1 R-S (PDF only): a unit with no letter is not a sentence of its own. A symbol
    /// run inside a sentence, a punctuation-only unit and a bare number join the sentence
    /// that precedes them in the same paragraph (or the one that follows at a paragraph
    /// start); a display equation that is all symbols collapses into a single unit instead
    /// of a run of junk sentences. A CJK sentence is letters, so it never moves, and a
    /// numbering token fxr1 R-B already attached forward is not pulled back.
    #[test]
    fn pdf_letterless_units_join_the_sentence_they_belong_to() {
        for (text, expected) in [
            // A symbol run cut out of an inline equation joins the sentence before it.
            (
                "The bound holds here. ( 0 , \u{1D465}\u{1D465} ). The next step follows.",
                vec![
                    "The bound holds here. ( 0 , \u{1D465}\u{1D465} ).",
                    "The next step follows.",
                ],
            ),
            // A punctuation-only unit joins the sentence before it.
            (
                "The first clause ends! /. The second clause follows.",
                vec!["The first clause ends! /.", "The second clause follows."],
            ),
            // A bare number (an equation number between two sentences) joins the sentence
            // before it.
            (
                "The first part ends. ( 7 ). The second part follows.",
                vec!["The first part ends. ( 7 ).", "The second part follows."],
            ),
            // Debris at a paragraph start leads the sentence that follows it.
            (
                "( 9 ) The first sentence of the paragraph.",
                vec!["( 9 ) The first sentence of the paragraph."],
            ),
            // A symbol run at a paragraph start joins the sentence that follows it, and the
            // join is not re-cut as its own unit afterwards.
            (
                "( 0 , \u{1D465}\u{1D465} ) . The sentence follows here.",
                vec!["( 0 , \u{1D465}\u{1D465} ) . The sentence follows here."],
            ),
            // A run of letterless units at a paragraph start is kept together and joins
            // the first lettered unit, instead of leaving a merged-but-still-letterless
            // unit behind.
            (
                "( 1 ) . ( 2 ) . Then it follows.",
                vec!["( 1 ) . ( 2 ) . Then it follows."],
            ),
            // The run joins only the first lettered unit: the sentences after it keep
            // their own boundaries.
            (
                "( 9 ) . ( 10 ) . The first sentence. The second one.",
                vec![
                    "( 9 ) . ( 10 ) . The first sentence.",
                    "The second one.",
                ],
            ),
            // An all-math display block collapses into one unit instead of a run of junk
            // sentences.
            ("( 1 ) . ( 2 ) . = 0 .", vec!["( 1 ) . ( 2 ) . = 0 ."]),
            // A CJK sentence is letters, so it keeps its own boundary in every format.
            (
                "第一句在这里。第二句跟着。",
                vec!["第一句在这里。", "第二句跟着。"],
            ),
        ] {
            let mut document = document(vec![section("s", None, text, Vec::new())]);
            document.media_type = MediaType("application/pdf".into());
            assert_eq!(pdf6g_sentences(&document), vec![expected], "{text}");
        }

        // A numbering token fxr1 R-B attaches forward is not pulled back onto the preceding
        // sentence: `2.` still leads the text it introduces.
        let mut document2 = document(vec![section(
            "s",
            None,
            "The overview ends here. 2. The second section starts. The rest follows.",
            Vec::new(),
        )]);
        document2.media_type = MediaType("application/pdf".into());
        assert_eq!(
            pdf6g_sentences(&document2),
            vec![vec![
                "The overview ends here.",
                "2. The second section starts.",
                "The rest follows.",
            ]]
        );

        // The merge is PDF-only: every other format keeps the old boundaries.
        let mut document3 = document(vec![section(
            "s",
            None,
            "The first clause ends! /. The second clause follows.",
            Vec::new(),
        )]);
        document3.media_type = MediaType("text/markdown".into());
        assert_eq!(
            pdf6g_sentences(&document3),
            vec![vec![
                "The first clause ends!",
                "/.",
                "The second clause follows."
            ]]
        );
    }

    /// fp1 R-P (PDF only): a fallback paragraph with no letter is not a paragraph of its
    /// own. Extraction debris on lines of its own joins the paragraph that precedes it (or
    /// follows it at a section start); an all-symbols run with no prose neighbour becomes
    /// one paragraph instead of a run of one-line junk paragraphs.
    #[test]
    fn pdf_letterless_paragraphs_join_the_paragraph_they_belong_to() {
        // An equation-number line inside prose joins the paragraph before it, so its
        // characters are never a unit of their own.
        let mut doc1 = document(vec![section(
            "s",
            None,
            "The first part ends here.\n\n( 7 )\n\nThe second part follows here.",
            Vec::new(),
        )]);
        doc1.media_type = MediaType("application/pdf".into());
        let segmentation = doc1.segmentation();
        let seg_section = &segmentation.sections[0];
        assert_eq!(
            seg_section.paragraphs.len(),
            2,
            "the debris paragraph merges"
        );
        let sentences = pdf6g_sentences(&doc1);
        let all = sentences.concat().join(" ");
        assert!(
            !sentences.concat().iter().any(|unit| unit.trim() == "( 7 )"),
            "{all}"
        );

        // A debris run at a section start leads the paragraph that follows it.
        let mut doc2 = document(vec![section(
            "s",
            None,
            "( 1 )\n\n( 2 )\n\nThe paragraph starts here. It continues.",
            Vec::new(),
        )]);
        doc2.media_type = MediaType("application/pdf".into());
        let segmentation = doc2.segmentation();
        assert_eq!(
            segmentation.sections[0].paragraphs.len(),
            1,
            "the leading run merges"
        );

        // An all-symbols run with no prose neighbour anywhere in the section is one
        // paragraph, not a run of one-line junk paragraphs.
        let mut doc3 = document(vec![section(
            "s",
            None,
            "( 1 )\n\n= + -\n\n( 2 )",
            Vec::new(),
        )]);
        doc3.media_type = MediaType("application/pdf".into());
        let segmentation = doc3.segmentation();
        assert_eq!(
            segmentation.sections[0].paragraphs.len(),
            1,
            "the all-symbols section is one paragraph"
        );

        // The merge is PDF-only: a non-PDF format keeps the debris paragraphs.
        let mut doc4 = document(vec![section(
            "s",
            None,
            "The first part ends here.\n\n( 7 )\n\nThe second part follows here.",
            Vec::new(),
        )]);
        doc4.media_type = MediaType("text/markdown".into());
        let segmentation = doc4.segmentation();
        assert_eq!(
            segmentation.sections[0].paragraphs.len(),
            3,
            "markdown keeps every paragraph"
        );
    }

    /// sgr1 R-4 (PDF only): journal abbreviations chain inside a citation, and the
    /// cross-reference abbreviations keep the `etc` shape - a real sentence can still end
    /// with `Sec.`/`App.` before an uppercase word. `et al.` stays non-terminal before `(`
    /// and `[`.
    #[test]
    fn pdf_sentence_rules_keep_reference_abbreviations_inside_the_sentence() {
        for (text, expected) in [
            (
                "Phys. Rev. Lett. 12, 345 (2019).",
                vec!["Phys. Rev. Lett. 12, 345 (2019)."],
            ),
            (
                "the value follows from Proc. Math. Phys. 3, 1 (2020).",
                vec!["the value follows from Proc. Math. Phys. 3, 1 (2020)."],
            ),
            (
                "In Ref. [27], an interesting conjecture is stated.",
                vec!["In Ref. [27], an interesting conjecture is stated."],
            ),
            (
                "the estimate of Math. Res. Lett. 4 and Amer. Comput. Soc. 7 holds.",
                vec!["the estimate of Math. Res. Lett. 4 and Amer. Comput. Soc. 7 holds."],
            ),
            (
                "as in Smith et al. [13] and Smith et al. (2019), the bound holds.",
                vec!["as in Smith et al. [13] and Smith et al. (2019), the bound holds."],
            ),
            (
                "The bound is stated in Sec. We then prove it.",
                vec!["The bound is stated in Sec.", "We then prove it."],
            ),
            (
                "The proof is in App. The next chapter covers more.",
                vec!["The proof is in App.", "The next chapter covers more."],
            ),
            (
                "the ratio is bounded, see Ref. The next lemma uses it.",
                vec!["the ratio is bounded, see Ref.", "The next lemma uses it."],
            ),
        ] {
            let mut document = document(vec![section("s", None, text, Vec::new())]);
            document.media_type = MediaType("application/pdf".into());
            assert_eq!(pdf6g_sentences(&document), vec![expected], "{text}");
        }
    }

    /// R-D, R-N and R-4 are PDF-only: every one of their strings segments exactly as it did
    /// before the rules in a non-PDF format.
    #[test]
    fn non_pdf_formats_keep_the_old_numbering_and_reference_boundaries() {
        for (text, expected) in [
            (
                "uncertainty from these candidates, where 0 . 5 < r < 1 holds.",
                vec![
                    "uncertainty from these candidates, where 0 .",
                    "5 < r < 1 holds.",
                ],
            ),
            (
                "2.2. Model architecture. We study two factors.",
                vec!["2.2.", "Model architecture.", "We study two factors."],
            ),
            (
                "Fig. 3. Returns by size group.",
                vec!["Fig. 3.", "Returns by size group."],
            ),
            (
                "Phys. Rev. Lett. 12, 345 (2019).",
                vec!["Phys.", "Rev.", "Lett.", "12, 345 (2019)."],
            ),
        ] {
            let mut document = document(vec![section("s", None, text, Vec::new())]);
            document.media_type = MediaType("text/markdown".into());
            assert_eq!(pdf6g_sentences(&document), vec![expected], "{text}");
        }
    }

    /// scl1: after a sentence-ending mark the run of closing brackets and quotes belongs to
    /// the same sentence. `（……。）` is one unit, and the closing fullwidth bracket is never
    /// split off as a bare `）` unit of its own.
    #[test]
    fn a_closing_bracket_after_a_terminal_mark_stays_in_the_sentence() {
        for (text, expected) in [
            // The owner-book defect: `）` after `。` inside fullwidth parentheses.
            (
                "（你可以先看一下官方文档。）",
                vec!["（你可以先看一下官方文档。）"],
            ),
            // `。）` at the very end of a paragraph, after more prose.
            (
                "他说的办法很简单（就是先跑起来再说。）然后大家就散了。",
                vec!["他说的办法很简单（就是先跑起来再说。）", "然后大家就散了。"],
            ),
            // Nested closers: the curly quote and the fullwidth bracket both stay.
            (
                "他低声说：“就这样吧。”）第二天他离开了。",
                vec!["他低声说：“就这样吧。”）", "第二天他离开了。"],
            ),
            // The closing curly quote after `！` stays with its sentence; the narration
            // after it segments exactly as it did before.
            (
                "“嗯，嗯！”他说。她点了点头。",
                vec!["“嗯，嗯！”", "他说。", "她点了点头。"],
            ),
            // Every closer in the run is absorbed, not just the first.
            ("“就这样。”）”她说。", vec!["“就这样。”）”", "她说。"]),
            // A hard-wrapped line inside the paragraph puts the closer behind the newline;
            // it still belongs to the sentence that ended before it.
            (
                "黛玉道：“只剛念了《四書》。\n”黛玉又問姊妹們讀何書。",
                vec!["黛玉道：“只剛念了《四書》。\n”", "黛玉又問姊妹們讀何書。"],
            ),
        ] {
            let document = document(vec![section("s", None, text, Vec::new())]);
            assert_eq!(pdf6g_sentences(&document), vec![expected], "{text}");
        }
    }

    /// scl1: the ASCII `"` is a closer only when it closes a quote opened earlier in the same
    /// paragraph. English closing quotes keep absorbing, and the opening quote of the next
    /// speech is never swallowed into the previous sentence.
    #[test]
    fn a_straight_double_quote_after_a_terminal_absorbs_only_as_a_closer() {
        for (text, expected) in [
            (
                "He said \"Stop.\" Then he left.",
                vec!["He said \"Stop.\"", "Then he left."],
            ),
            // Two speeches in one paragraph: the second opening quote stays with its speech.
            (
                "\"Yes!\" she said. \"No!\" he answered.",
                vec!["\"Yes!\"", "she said.", "\"No!\"", "he answered."],
            ),
            // The quote after `ended.` opens the next speech (an even number of quotes
            // precedes it), so it is not absorbed into the previous sentence - and the
            // speech it opens still closes correctly.
            (
                "The speech ended. \"Now we go.\"",
                vec!["The speech ended.", "\"Now we go.\""],
            ),
        ] {
            let document = document(vec![section("s", None, text, Vec::new())]);
            assert_eq!(pdf6g_sentences(&document), vec![expected], "{text}");
        }
    }

    /// scl1: the apostrophe rule keeps contractions out of the quote count, so a single-quoted
    /// speech inside a paragraph still closes correctly.
    #[test]
    fn a_straight_single_quote_after_a_terminal_absorbs_only_as_a_closer() {
        for (text, expected) in [
            (
                "He said 'Stop.' Then he left.",
                vec!["He said 'Stop.'", "Then he left."],
            ),
            // `don't` is a contraction, not an opening quote: the speech still balances.
            (
                "'I don't know.' He nodded.",
                vec!["'I don't know.'", "He nodded."],
            ),
        ] {
            let document = document(vec![section("s", None, text, Vec::new())]);
            assert_eq!(pdf6g_sentences(&document), vec![expected], "{text}");
        }
    }

    /// fq7: a sentence boundary that falls inside an open quotation moves to after the quote
    /// that closes it, so a closing quote never opens the next unit. A quotation of up to three
    /// sentences joins the clause that introduces it; a longer one keeps its inner splits.
    #[test]
    fn a_boundary_inside_an_open_quotation_moves_after_the_closing_quote() {
        for (text, expected) in [
            // The owner-book shape: a two-sentence speech inside one paragraph.
            (
                "他说：“你好。我是谁？”然后走了。",
                vec!["他说：“你好。我是谁？”", "然后走了。"],
            ),
            // Three sentences still join; the narration after the quote splits as before.
            (
                "他笑道：“甲一。乙二。丙三。”说完便走了。",
                vec!["他笑道：“甲一。乙二。丙三。”", "说完便走了。"],
            ),
            // Four inner sentences are a long speech: the inner splits stay, and the last one
            // keeps the closing quote (scl1 already absorbs a closer behind a terminal).
            (
                "他说：“甲一。乙二。丙三。丁四。”然后走了。",
                vec!["他说：“甲一。", "乙二。", "丙三。", "丁四。”", "然后走了。"],
            ),
            // The corner quotes `「」` and `『』` close the same way as `”`.
            (
                "他说：「你好。我是谁？」然后走了。",
                vec!["他说：「你好。我是谁？」", "然后走了。"],
            ),
            (
                "他说：『你好。我是谁？』然后走了。",
                vec!["他说：『你好。我是谁？』", "然后走了。"],
            ),
            // English, straight quotes: the interjection and the sentence after it are one
            // speech, and the narration after the closing quote is its own unit.
            (
                "He said \"Stop. Now.\" Then he left.",
                vec!["He said \"Stop. Now.\"", "Then he left."],
            ),
            (
                "“Heavens! What a day!” she said.",
                vec!["“Heavens! What a day!”", "she said."],
            ),
            // A comma behind the moved boundary continues the sentence: the quote is not a
            // sentence end when a comma follows it.
            (
                "他说：“你好。我是谁？”，大家点头。",
                vec!["他说：“你好。我是谁？”，大家点头。"],
            ),
            // The long-quote guard, second half: a Latin speech of two very long sentences would
            // make one 300+ character unit, so it keeps its inner split (and its closer stays
            // behind the last sentence, as it always did).
            (
                "He said \"Alpha one is a deliberately long opening sentence of an invented \
speech that runs on and on, indeed well past the point where a reader wants it to stop. \
Beta two is the second sentence of that same invented speech, and it too runs on and on, \
indeed well past the point where a reader wants it to stop.\" Then he left.",
                vec![
                    "He said \"Alpha one is a deliberately long opening sentence of an invented \
speech that runs on and on, indeed well past the point where a reader wants it to stop.",
                    "Beta two is the second sentence of that same invented speech, and it too runs \
on and on, indeed well past the point where a reader wants it to stop.\"",
                    "Then he left.",
                ],
            ),
        ] {
            let document = document(vec![section("s", None, text, Vec::new())]);
            assert_eq!(pdf6g_sentences(&document), vec![expected], "{text}");
        }
    }

    /// fq7 negatives: a quotation that never closes in the paragraph keeps its inner splits,
    /// and a nested quotation closes at its own closer, never at the inner one's.
    #[test]
    fn an_unclosed_or_nested_quotation_keeps_the_boundary_where_it_is() {
        for (text, expected) in [
            // The quotation never closes: nothing moves.
            (
                "他说：“你好。我是谁？然后走了。",
                vec!["他说：“你好。", "我是谁？", "然后走了。"],
            ),
            // Nested: `「」` closes the inner quotation, so the boundary stops at `」` and the
            // outer `”` keeps its place after the sentence it closes - unchanged behaviour.
            (
                "他说：“她喊道「甲一。乙二。」就走了。”然后大家都笑了。",
                vec![
                    "他说：“她喊道「甲一。乙二。」",
                    "就走了。”",
                    "然后大家都笑了。",
                ],
            ),
            // Nested and never closed by the outer quote: the boundary moves behind the inner
            // `」`, which is the closer of the quotation the boundary fell inside.
            (
                "他说：“她喊道「甲一。乙二。」就走了。",
                vec!["他说：“她喊道「甲一。乙二。」", "就走了。"],
            ),
            // A straight quote that opens the next speech is not a closer, so it does not
            // move the boundary of the speech before it.
            (
                "He said \"Stop.\" \"Now go.\" Then he left.",
                vec!["He said \"Stop.\"", "\"Now go.\"", "Then he left."],
            ),
        ] {
            let document = document(vec![section("s", None, text, Vec::new())]);
            assert_eq!(pdf6g_sentences(&document), vec![expected], "{text}");
        }
    }

    /// scl1: a closing bracket that is not preceded by a terminal mark is untouched - the
    /// rule absorbs closers after a sentence end, it never invents a sentence end at a closer.
    #[test]
    fn a_closing_bracket_without_a_terminal_mark_is_untouched() {
        for (text, expected) in [
            (
                "（你可以先看一下官方文档）然后我们继续。",
                vec!["（你可以先看一下官方文档）然后我们继续。"],
            ),
            (
                "Alpha (beta) gamma. Delta.",
                vec!["Alpha (beta) gamma.", "Delta."],
            ),
        ] {
            let document = document(vec![section("s", None, text, Vec::new())]);
            assert_eq!(pdf6g_sentences(&document), vec![expected], "{text}");
        }
    }

    /// scl1 applies to every format: the same CJK text segments identically under PDF prose
    /// rules and under a Markdown document.
    #[test]
    fn trailing_closers_absorb_in_every_format() {
        let text = "（你可以先看一下官方文档。）";
        for media in ["application/epub+zip", "text/markdown", "application/pdf"] {
            let mut document = document(vec![section("s", None, text, Vec::new())]);
            document.media_type = MediaType(media.into());
            assert_eq!(pdf6g_sentences(&document), vec![vec![text]], "{media}");
        }
    }

    /// ux1 PR 6 (a): a terminal mark before a comma does not end the sentence. A quoted title
    /// keeps its own `？`/`！`, and the comma after the closing quote still belongs to the
    /// sentence that quotes it - the comma opens the next clause of the same sentence.
    #[test]
    fn a_terminal_mark_before_a_comma_does_not_end_the_sentence() {
        for (text, expected) in [
            (
                "你可以先看看那篇“Alpha 和 Beta？”，有个基本认识。",
                vec!["你可以先看看那篇“Alpha 和 Beta？”，有个基本认识。"],
            ),
            // `、` separates two quoted titles inside one list.
            (
                "《甲问？》、《乙答！》两篇都在这里。",
                vec!["《甲问？》、《乙答！》", "两篇都在这里。"],
            ),
            // `；` opens the next clause of the same sentence.
            (
                "他问“这样可以吗？”；随后又摇了摇头。",
                vec!["他问“这样可以吗？”；随后又摇了摇头。"],
            ),
            // `：` introduces what the sentence goes on to say.
            (
                "（参见“Alpha 还是 Beta？”）：这一条已经过时。",
                vec!["（参见“Alpha 还是 Beta？”）：这一条已经过时。"],
            ),
        ] {
            let document = document(vec![section("s", None, text, Vec::new())]);
            assert_eq!(pdf6g_sentences(&document), vec![expected], "{text}");
        }
    }

    /// ux1 PR 6 (b): a run of terminal marks after the closers belongs to the sentence that
    /// just ended, so a full stop stranded behind a closing quote is never a unit of its own.
    #[test]
    fn a_terminal_mark_after_a_closer_belongs_to_the_sentence_that_ended() {
        for (text, expected) in [
            (
                "请参阅“Alpha 还是 Beta？”。",
                vec!["请参阅“Alpha 还是 Beta？”。"],
            ),
            ("他低声说：“就这样。”。", vec!["他低声说：“就这样。”。"]),
            // The closers and the stranded mark both stay, and the next sentence still starts.
            (
                "（参见上文。）。下一句在这里。",
                vec!["（参见上文。）。", "下一句在这里。"],
            ),
        ] {
            let document = document(vec![section("s", None, text, Vec::new())]);
            assert_eq!(pdf6g_sentences(&document), vec![expected], "{text}");
        }
    }

    /// ux1 PR 6 (c): a Latin `.` that continues into another `.` is a path component, not a
    /// sentence end - `..`, and the `. .` an extraction spaces out.
    #[test]
    fn a_latin_period_inside_a_path_does_not_end_the_sentence() {
        let text = "该函数会把.和. .解析为相应目录。";
        let document = document(vec![section("s", None, text, Vec::new())]);
        assert_eq!(pdf6g_sentences(&document), vec![vec![text]]);
    }

    /// ux1 PR 6, the negative case: none of the three rules invents a merge. A quoted question
    /// followed by narration still ends its sentence, a full stop behind a closing quote still
    /// ends it when prose follows, and a real sentence end still splits.
    #[test]
    fn the_new_terminal_rules_never_merge_a_real_sentence_end() {
        for (text, expected) in [
            (
                "他问：“这样可以吗？”随后摇了摇头。",
                vec!["他问：“这样可以吗？”", "随后摇了摇头。"],
            ),
            ("他说“好。”她说“不。”", vec!["他说“好。”", "她说“不。”"]),
            (
                "Alpha ended. Beta began.",
                vec!["Alpha ended.", "Beta began."],
            ),
        ] {
            let document = document(vec![section("s", None, text, Vec::new())]);
            assert_eq!(pdf6g_sentences(&document), vec![expected], "{text}");
        }
    }

    /// The three rules are format-independent: the same bytes segment the same way under the
    /// EPUB, Markdown and PDF prose rules, because they live in the shared splitter.
    #[test]
    fn the_terminal_rules_apply_in_every_format() {
        for (text, expected) in [
            (
                "你可以先看看那篇“Alpha 和 Beta？”，有个基本认识。",
                vec!["你可以先看看那篇“Alpha 和 Beta？”，有个基本认识。"],
            ),
            (
                "请参阅“Alpha 还是 Beta？”。",
                vec!["请参阅“Alpha 还是 Beta？”。"],
            ),
        ] {
            for media in ["application/epub+zip", "text/markdown", "application/pdf"] {
                let mut document = document(vec![section("s", None, text, Vec::new())]);
                document.media_type = MediaType(media.into());
                assert_eq!(
                    pdf6g_sentences(&document),
                    vec![expected.clone()],
                    "{media}: {text}"
                );
            }
        }
    }

    /// PDF-6d: a paragraph of three model-size junctions is not "unreliable" in a PDF and stays
    /// unreliable for every other format.
    #[test]
    fn three_model_sizes_only_stop_being_evidence_for_pdf() {
        let text = "We compare the 7B model with the 13B model and the 3D baseline.";
        assert!(!looks_like_unreliable_fallback_text(
            text,
            FallbackGuardProfile::PdfProse
        ));
        assert!(looks_like_unreliable_fallback_text(
            text,
            FallbackGuardProfile::AllFormats
        ));
    }
}
