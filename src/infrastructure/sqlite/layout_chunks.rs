use std::collections::HashMap;

use crate::application::get_text_units::{RequestedTextUnitKind, TextUnitEnumerationCoverage};
use crate::application::ports::ApplicationError;
use crate::application::text_unit_stream::{
    ParagraphCoverageDesc, ParagraphDesc, SectionCoverageDesc, SectionStreamCounts, SentenceDesc,
    UnitRef, walk_section_stream,
};
use crate::domain::{ParagraphSectionCoverage, SectionId};
use crate::infrastructure::section_layout::{
    LAYOUT_CHUNK_BYTES, LayoutCoverage, LayoutParagraph, LayoutSentence, SectionLayout,
    encode_stream_coverage,
};

use super::{content_class_from_code, sentence_eligibility_from_code};

/// One stored chunk's byte ranges into the whole-section layout. Paragraphs and sentences are
/// contiguous slices; coverage is a contiguous slice too because the chunker only cuts sorted
/// sections, where coverage is ordered by paragraph index.
#[derive(Clone, Debug)]
pub(super) struct ChunkRange {
    pub(super) chunk_no: usize,
    pub(super) first_paragraph_index: usize,
    pub(super) first_sentence_index: usize,
    pub(super) paragraph_slot: usize,
    pub(super) sentence_slot: usize,
    pub(super) paragraph_start: usize,
    pub(super) paragraph_end: usize,
    pub(super) sentence_start: usize,
    pub(super) sentence_end: usize,
    pub(super) coverage_start: usize,
    pub(super) coverage_end: usize,
    /// A chunk that carries only the next sentence run of one paragraph: no paragraph record and
    /// exactly that paragraph's coverage record.
    pub(super) mid_paragraph: bool,
}

/// One chunk ready to write: its ranges and the stream entry offsets the planner would assign.
#[derive(Clone, Debug)]
pub(super) struct ChunkRow {
    pub(super) range: ChunkRange,
    pub(super) paragraph_entry: usize,
    pub(super) sentence_entry: usize,
    pub(super) eligible_paragraph_entry: usize,
    pub(super) eligible_sentence_entry: usize,
    pub(super) paragraph_entries: usize,
    pub(super) paragraph_eligible_entries: usize,
    pub(super) sentence_entries: usize,
    pub(super) sentence_eligible_entries: usize,
}

/// The header row's counters for one kind: summary totals and both coverages, encoded.
pub(super) struct StoredKindSummary {
    pub(super) total_preserve: usize,
    pub(super) total_eligible: usize,
    pub(super) preserve: Vec<u8>,
    pub(super) eligible: Vec<u8>,
}

impl StoredKindSummary {
    pub(super) fn from_counts(counts: &SectionStreamCounts) -> Result<Self, ApplicationError> {
        Ok(Self {
            total_preserve: counts.total_items_preserve,
            total_eligible: counts.total_items_eligible,
            preserve: encode_stream_coverage(&counts.preserve_source)?,
            eligible: encode_stream_coverage(&counts.eligible_only)?,
        })
    }

    pub(super) fn zero() -> Self {
        let coverage = TextUnitEnumerationCoverage {
            owner_chars: 0,
            section_separator_chars: 0,
            sentence_separator_chars: 0,
            paragraph_count: 0,
            sentence_eligible_paragraphs: 0,
            non_prose_paragraphs: 0,
            coarse_structural_paragraphs: 0,
            represented_paragraphs: 0,
            represented_sentences: 0,
            coarse_non_prose_items: 0,
            coarse_structural_items: 0,
            intentionally_skipped: 0,
            unsupported_gaps: 0,
            source_complete: true,
        };
        let encoded = encode_stream_coverage(&coverage)
            .expect("a zero stream coverage always encodes: every value is zero");
        Self {
            total_preserve: 0,
            total_eligible: 0,
            preserve: encoded.clone(),
            eligible: encoded,
        }
    }
}

pub(super) type SectionDescriptors = (
    Vec<ParagraphDesc>,
    Vec<SentenceDesc>,
    Vec<ParagraphCoverageDesc>,
    Option<SectionCoverageDesc>,
);

pub(super) fn build_section_descriptors(
    layout: &SectionLayout,
    section_coverage: Option<&ParagraphSectionCoverage>,
) -> Result<SectionDescriptors, ApplicationError> {
    let paragraphs = layout
        .paragraphs
        .iter()
        .map(|paragraph| ParagraphDesc {
            paragraph_index: paragraph.paragraph_index,
            char_count: paragraph.end - paragraph.start,
        })
        .collect();
    let sentences = layout
        .sentences
        .iter()
        .map(|sentence| SentenceDesc {
            paragraph_index: sentence.paragraph_index,
            sentence_index: sentence.sentence_index,
            char_count: sentence.end - sentence.start,
        })
        .collect();
    let coverage = layout
        .coverage
        .iter()
        .map(|coverage| {
            Ok(ParagraphCoverageDesc {
                paragraph_index: coverage.paragraph_index,
                content_class: content_class_from_code(i64::from(coverage.content_class))?,
                eligibility: sentence_eligibility_from_code(i64::from(coverage.eligibility))?,
                separator_chars: coverage.separator_chars,
            })
        })
        .collect::<Result<Vec<_>, ApplicationError>>()?;
    let section_coverage = section_coverage.map(|coverage| SectionCoverageDesc {
        owner_chars: coverage.owner_chars,
        separator_chars: coverage.separator_chars,
        paragraph_count: coverage.paragraph_count,
    });
    Ok((paragraphs, sentences, coverage, section_coverage))
}

fn uvarint_len(value: u64) -> usize {
    let mut value = value;
    let mut len = 1;
    while value >= 0x80 {
        value >>= 7;
        len += 1;
    }
    len
}

fn zigzag_len(value: i64) -> usize {
    let encoded = ((value as u64) << 1) ^ ((value >> 63) as u64);
    uvarint_len(encoded)
}

fn delta_len(value: usize, previous: usize) -> usize {
    zigzag_len(value as i64 - previous as i64)
}

fn paragraph_cost(
    paragraph: &LayoutParagraph,
    first_index: usize,
    previous: Option<&LayoutParagraph>,
) -> usize {
    let previous_source = previous.map_or(0, |value| value.source_order);
    let previous_start = previous.map_or(0, |value| value.start);
    let previous_end = previous.map_or(0, |value| value.end);
    uvarint_len((paragraph.paragraph_index - first_index) as u64)
        + delta_len(paragraph.source_order, previous_source)
        + delta_len(paragraph.start, previous_start)
        + delta_len(paragraph.end, previous_end)
}

fn sentence_cost(
    sentence: &LayoutSentence,
    first_index: usize,
    previous: Option<&LayoutSentence>,
) -> usize {
    let previous_source = previous.map_or(0, |value| value.source_order);
    let previous_start = previous.map_or(0, |value| value.start);
    let previous_end = previous.map_or(0, |value| value.end);
    let previous_parent_start = previous.map_or(0, |value| value.parent_start);
    let previous_parent_end = previous.map_or(0, |value| value.parent_end);
    uvarint_len((sentence.paragraph_index - first_index) as u64)
        + uvarint_len(sentence.sentence_index as u64)
        + delta_len(sentence.source_order, previous_source)
        + delta_len(sentence.start, previous_start)
        + delta_len(sentence.end, previous_end)
        + delta_len(sentence.parent_start, previous_parent_start)
        + delta_len(sentence.parent_end, previous_parent_end)
}

fn coverage_cost(
    coverage: &LayoutCoverage,
    first_index: usize,
    previous: Option<&LayoutCoverage>,
) -> usize {
    let previous_start = previous.map_or(0, |value| value.paragraph_start);
    let previous_end = previous.map_or(0, |value| value.paragraph_end);
    uvarint_len((coverage.paragraph_index - first_index) as u64)
        + delta_len(coverage.paragraph_start, previous_start)
        + delta_len(coverage.paragraph_end, previous_end)
        + uvarint_len(u64::from(coverage.content_class))
        + uvarint_len(u64::from(coverage.eligibility))
        + uvarint_len(coverage.paragraph_chars as u64)
        + uvarint_len(coverage.sentence_chars as u64)
        + uvarint_len(coverage.separator_chars as u64)
        + uvarint_len(coverage.coarse_only_chars as u64)
        + uvarint_len(coverage.sentence_count as u64)
}

/// Cuts a sorted layout into chunks of about [`LAYOUT_CHUNK_BYTES`]. A paragraph whose sentences
/// alone exceed the budget gets one chunk with its paragraph record and then chunks carrying only
/// its coverage record and the next sentence run. An unsorted layout is one chunk, so in-chunk
/// semantics are exactly the linear scan's.
pub(super) fn build_chunk_ranges(layout: &SectionLayout, sorted: bool) -> Vec<ChunkRange> {
    let whole = !sorted
        || layout.paragraphs.is_empty()
        || layout
            .coverage
            .windows(2)
            .any(|pair| pair[0].paragraph_index >= pair[1].paragraph_index);
    if whole {
        let first_paragraph_index = layout
            .paragraphs
            .iter()
            .map(|paragraph| paragraph.paragraph_index)
            .chain(
                layout
                    .sentences
                    .iter()
                    .map(|sentence| sentence.paragraph_index),
            )
            .chain(
                layout
                    .coverage
                    .iter()
                    .map(|coverage| coverage.paragraph_index),
            )
            .min()
            .unwrap_or(0);
        return vec![ChunkRange {
            chunk_no: 0,
            first_paragraph_index,
            first_sentence_index: 0,
            paragraph_slot: 0,
            sentence_slot: 0,
            paragraph_start: 0,
            paragraph_end: layout.paragraphs.len(),
            sentence_start: 0,
            sentence_end: layout.sentences.len(),
            coverage_start: 0,
            coverage_end: layout.coverage.len(),
            mid_paragraph: false,
        }];
    }

    let mut coverage_slots = HashMap::new();
    for (slot, coverage) in layout.coverage.iter().enumerate() {
        coverage_slots.insert(coverage.paragraph_index, slot);
    }
    let mut sentences_by_paragraph: HashMap<usize, Vec<usize>> = HashMap::new();
    for (slot, sentence) in layout.sentences.iter().enumerate() {
        sentences_by_paragraph
            .entry(sentence.paragraph_index)
            .or_default()
            .push(slot);
    }

    fn regular_range(
        paragraph_index: usize,
        paragraph_slot: usize,
        sentence_slot: usize,
        coverage_slot: Option<usize>,
    ) -> ChunkRange {
        let (coverage_start, coverage_end) =
            coverage_slot.map(|slot| (slot, slot + 1)).unwrap_or((0, 0));
        ChunkRange {
            chunk_no: 0,
            first_paragraph_index: paragraph_index,
            first_sentence_index: 0,
            paragraph_slot,
            sentence_slot,
            paragraph_start: paragraph_slot,
            paragraph_end: paragraph_slot,
            sentence_start: sentence_slot,
            sentence_end: sentence_slot,
            coverage_start,
            coverage_end,
            mid_paragraph: false,
        }
    }

    fn mid_range(
        paragraph_index: usize,
        paragraph_slot: usize,
        sentence_slot: usize,
        sentence_index: usize,
        coverage_slot: Option<usize>,
    ) -> ChunkRange {
        let (coverage_start, coverage_end) =
            coverage_slot.map(|slot| (slot, slot + 1)).unwrap_or((0, 0));
        ChunkRange {
            chunk_no: 0,
            first_paragraph_index: paragraph_index,
            first_sentence_index: sentence_index,
            paragraph_slot,
            sentence_slot,
            paragraph_start: paragraph_slot,
            paragraph_end: paragraph_slot,
            sentence_start: sentence_slot,
            sentence_end: sentence_slot,
            coverage_start,
            coverage_end,
            mid_paragraph: true,
        }
    }

    fn flush(pending: &mut Option<(ChunkRange, usize)>, chunks: &mut Vec<ChunkRange>) {
        if let Some((mut range, _)) = pending.take() {
            range.chunk_no = chunks.len();
            chunks.push(range);
        }
    }

    let mut chunks = Vec::new();
    let mut pending: Option<(ChunkRange, usize)> = None;
    let mut sentence_cursor = 0usize;

    for (p_slot, paragraph) in layout.paragraphs.iter().enumerate() {
        let sentence_slots = sentences_by_paragraph
            .get(&paragraph.paragraph_index)
            .cloned()
            .unwrap_or_default();
        let coverage_slot = coverage_slots.get(&paragraph.paragraph_index).copied();

        if let Some((range, estimated)) = pending.as_ref() {
            let paragraph_estimate = paragraph_cost(paragraph, range.first_paragraph_index, None);
            let coverage_estimate = coverage_slot.map_or(0, |slot| {
                coverage_cost(&layout.coverage[slot], range.first_paragraph_index, None)
            });
            let non_empty = range.paragraph_end > range.paragraph_start
                || range.sentence_end > range.sentence_start;
            if range.mid_paragraph
                || (non_empty
                    && *estimated + paragraph_estimate + coverage_estimate > LAYOUT_CHUNK_BYTES)
            {
                flush(&mut pending, &mut chunks);
            }
        }
        if pending.is_none() {
            pending = Some((
                regular_range(
                    paragraph.paragraph_index,
                    p_slot,
                    sentence_cursor,
                    coverage_slot,
                ),
                8,
            ));
        }

        {
            let (range, estimated) = pending.as_mut().expect("a chunk must be open");
            *estimated += paragraph_cost(paragraph, range.first_paragraph_index, None);
            if let Some(slot) = coverage_slot {
                *estimated +=
                    coverage_cost(&layout.coverage[slot], range.first_paragraph_index, None);
                if range.coverage_end == 0 {
                    range.coverage_start = slot;
                    range.coverage_end = slot + 1;
                } else {
                    range.coverage_start = range.coverage_start.min(slot);
                    range.coverage_end = range.coverage_end.max(slot + 1);
                }
            }
            range.paragraph_end = p_slot + 1;
        }

        let mut previous_sentence: Option<&LayoutSentence> = None;
        for sentence_slot in sentence_slots {
            let sentence = &layout.sentences[sentence_slot];

            if let Some((range, estimated)) = pending.as_ref() {
                let sentence_estimate =
                    sentence_cost(sentence, range.first_paragraph_index, previous_sentence);
                let non_empty = range.paragraph_end > range.paragraph_start
                    || range.sentence_end > range.sentence_start;
                if !range.mid_paragraph
                    && non_empty
                    && *estimated + sentence_estimate > LAYOUT_CHUNK_BYTES
                {
                    flush(&mut pending, &mut chunks);
                }
            }
            if pending.is_none() {
                pending = Some((
                    mid_range(
                        paragraph.paragraph_index,
                        p_slot,
                        sentence_slot,
                        sentence.sentence_index,
                        coverage_slot,
                    ),
                    8,
                ));
            }

            let flush_mid = {
                let (range, estimated) = pending.as_mut().expect("a chunk must be open");
                let shrunk =
                    sentence_cost(sentence, range.first_paragraph_index, previous_sentence);
                *estimated += shrunk;
                range.sentence_end = sentence_slot + 1;
                range.mid_paragraph && *estimated + 64 > LAYOUT_CHUNK_BYTES
            };
            previous_sentence = Some(sentence);
            sentence_cursor = sentence_slot + 1;
            if flush_mid {
                flush(&mut pending, &mut chunks);
            }
        }

        if pending
            .as_ref()
            .is_some_and(|(range, _)| range.mid_paragraph)
        {
            flush(&mut pending, &mut chunks);
        }
    }
    flush(&mut pending, &mut chunks);
    chunks
}

/// Encodes one chunk's local layout: paragraph indices are relative to the chunk's first paragraph
/// and every delta base starts at zero, which `SectionLayout::encode` does for any slice.
pub(super) fn chunk_layout(layout: &SectionLayout, range: &ChunkRange) -> SectionLayout {
    let first = range.first_paragraph_index;
    let relative = |paragraph_index: usize| paragraph_index - first;
    let mut paragraphs = Vec::new();
    let mut sentences = Vec::new();
    if range.mid_paragraph {
        // A mid chunk keeps the paragraph record so the stream walk can emit its sentence run.
        // The write path still records `paragraph_count = 0`, and reassembly drops the duplicate.
        let mut paragraph = layout.paragraphs[range.paragraph_start].clone();
        paragraph.paragraph_index = relative(paragraph.paragraph_index);
        paragraphs.push(paragraph);
    } else {
        for paragraph in &layout.paragraphs[range.paragraph_start..range.paragraph_end] {
            let mut paragraph = paragraph.clone();
            paragraph.paragraph_index = relative(paragraph.paragraph_index);
            paragraphs.push(paragraph);
        }
    }
    for sentence in &layout.sentences[range.sentence_start..range.sentence_end] {
        let mut sentence = sentence.clone();
        sentence.paragraph_index = relative(sentence.paragraph_index);
        sentences.push(sentence);
    }
    let coverage = layout.coverage[range.coverage_start..range.coverage_end]
        .iter()
        .map(|coverage| {
            let mut coverage = coverage.clone();
            coverage.paragraph_index = relative(coverage.paragraph_index);
            coverage
        })
        .collect();
    SectionLayout {
        paragraphs,
        sentences,
        coverage,
    }
}

/// Assigns every planner entry to the chunk that holds its unit, and returns the two kinds'
/// header summaries plus the per-chunk stream starts.
pub(super) fn plan_chunk_starts(
    section_id: &SectionId,
    layout: &SectionLayout,
    section_coverage: Option<&ParagraphSectionCoverage>,
    chunks: &mut [ChunkRow],
) -> Result<(StoredKindSummary, StoredKindSummary, Option<String>), ApplicationError> {
    let (paragraphs, sentences, coverage, section_coverage) =
        build_section_descriptors(layout, section_coverage)?;
    let mut summaries = Vec::with_capacity(2);
    for kind in [
        RequestedTextUnitKind::Paragraph,
        RequestedTextUnitKind::Sentence,
    ] {
        let mut cursor = 0usize;
        let counts = walk_section_stream(
            section_id,
            &paragraphs,
            section_coverage.as_ref(),
            &sentences,
            &coverage,
            kind,
            &mut |entry| {
                let slot = match entry.unit {
                    UnitRef::Paragraph(slot) | UnitRef::Sentence(slot) => slot,
                };
                // Entries arrive in array order, so the cursor only moves forward.
                loop {
                    if cursor >= chunks.len() {
                        break;
                    }
                    let (start, end) = match entry.unit {
                        UnitRef::Paragraph(_) => (
                            chunks[cursor].range.paragraph_start,
                            chunks[cursor].range.paragraph_end,
                        ),
                        UnitRef::Sentence(_) => (
                            chunks[cursor].range.sentence_start,
                            chunks[cursor].range.sentence_end,
                        ),
                    };
                    if start <= slot && slot < end {
                        break;
                    }
                    if slot >= end {
                        cursor += 1;
                        continue;
                    }
                    cursor += 1;
                }
                if let Some(chunk) = chunks.get_mut(cursor) {
                    let counts = match (kind, entry.unit) {
                        (RequestedTextUnitKind::Paragraph, _) => (
                            &mut chunk.paragraph_entries,
                            &mut chunk.paragraph_eligible_entries,
                        ),
                        (RequestedTextUnitKind::Sentence, _) => (
                            &mut chunk.sentence_entries,
                            &mut chunk.sentence_eligible_entries,
                        ),
                    };
                    *counts.0 += 1;
                    if entry.eligible {
                        *counts.1 += 1;
                    }
                }
            },
        );
        match counts {
            Ok(counts) => summaries.push(StoredKindSummary::from_counts(&counts)?),
            Err(error) => {
                let message = match error {
                    ApplicationError::InvalidRequest(message) => message,
                    other => other.to_string(),
                };
                return Ok((
                    StoredKindSummary::zero(),
                    StoredKindSummary::zero(),
                    Some(message),
                ));
            }
        }
    }
    let paragraph_summary = summaries.remove(0);
    let sentence_summary = summaries.remove(0);

    let mut paragraph_entry = 0usize;
    let mut eligible_paragraph_entry = 0usize;
    let mut sentence_entry = 0usize;
    let mut eligible_sentence_entry = 0usize;
    for chunk in chunks.iter_mut() {
        chunk.paragraph_entry = paragraph_entry;
        chunk.eligible_paragraph_entry = eligible_paragraph_entry;
        chunk.sentence_entry = sentence_entry;
        chunk.eligible_sentence_entry = eligible_sentence_entry;
        paragraph_entry += chunk.paragraph_entries;
        eligible_paragraph_entry += chunk.paragraph_eligible_entries;
        sentence_entry += chunk.sentence_entries;
        eligible_sentence_entry += chunk.sentence_eligible_entries;
    }
    Ok((paragraph_summary, sentence_summary, None))
}
