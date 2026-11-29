use std::collections::HashMap;

use rusqlite::{Connection, OptionalExtension, params};

use super::section_row_store::section_row_hash;
use super::{
    SectionGroups, StoredUnitDocument, build_section_descriptors, content_class_code, i64_to_usize,
    load_text_slice, sentence_eligibility_code, slice_section_text, stored_normalized_range,
    text_unit_index_error, usize_to_i64,
};
use crate::application::get_text_units::{
    RequestedTextUnitKind, TextUnitCoveragePolicy, TextUnitEnumerationCoverage,
};
use crate::application::ports::{ApplicationError, OwnedStreamUnit, StoredStreamItem};
use crate::application::text_unit_stream::{UnitRef, walk_section_stream};
use crate::domain::{
    NormalizedTextIndex, ParagraphContentClass, ParagraphSectionCoverage, SectionId,
    SectionSegmentation, SentenceTextUnit, TextUnit, TextUnitKind, paragraph_text_unit_id,
    sentence_text_unit_id,
};
use crate::infrastructure::section_layout::{
    LayoutCoverage, LayoutParagraph, LayoutSentence, SectionLayout, decode_paragraph_coverage,
    decode_stream_coverage,
};

/// One `section_layout_v2` row: the counters and coverages the stream reads without touching the
/// layout chunks.
pub(super) struct SectionHeader {
    pub(super) section_key: i64,
    pub(super) char_len: usize,
    pub(super) paragraph_coverage: Option<ParagraphSectionCoverage>,
    pub(super) plan_error: Option<String>,
    pub(super) chunk_count: usize,
    pub(super) paragraph_total_preserve: usize,
    pub(super) paragraph_total_eligible: usize,
    pub(super) sentence_total_preserve: usize,
    pub(super) sentence_total_eligible: usize,
    pub(super) paragraph_preserve_coverage: TextUnitEnumerationCoverage,
    pub(super) paragraph_eligible_coverage: TextUnitEnumerationCoverage,
    pub(super) sentence_preserve_coverage: TextUnitEnumerationCoverage,
    pub(super) sentence_eligible_coverage: TextUnitEnumerationCoverage,
}

/// One decoded `section_layout_chunk_v2` row. `layout` holds indices relative to
/// `first_paragraph_index`; offsets remain section-global.
#[derive(Clone)]
pub(super) struct SectionChunk {
    pub(super) chunk_no: usize,
    pub(super) first_paragraph_index: usize,
    pub(super) paragraph_entry: usize,
    pub(super) sentence_entry: usize,
    pub(super) eligible_paragraph_entry: usize,
    pub(super) eligible_sentence_entry: usize,
    pub(super) paragraph_count: usize,
    pub(super) layout: SectionLayout,
}

impl SectionChunk {
    /// A mid chunk carries the next sentence run of a paragraph and no paragraph entry. The whole
    /// fallback of an empty section also has `paragraph_count == 0` but is chunk 0, never a mid.
    pub(super) fn is_mid_paragraph(&self) -> bool {
        self.paragraph_count == 0 && self.chunk_no > 0
    }
}

/// The header row of `section_id`, read by the 64-bit hash of its id.
///
/// The hash bucket is one row in practice, and the full id is compared after the lookup, so a
/// collision answers `None` rather than another section's header.
pub(super) fn load_section_header(
    connection: &Connection,
    meta: &StoredUnitDocument,
    section_id: &SectionId,
) -> Result<Option<SectionHeader>, ApplicationError> {
    let stored_id_hash = section_row_hash(&section_id.0);
    let row = connection
        .query_row(
            "SELECT section_id, section_key, char_len, paragraph_coverage, plan_error,
                    paragraph_count, sentence_count, chunk_count,
                    total_items_paragraph_preserve, total_items_paragraph_eligible,
                    total_items_sentence_preserve, total_items_sentence_eligible,
                    coverage_paragraph_preserve, coverage_paragraph_eligible,
                    coverage_sentence_preserve, coverage_sentence_eligible
               FROM section_layout_v2
              WHERE doc_key = ?1 AND id_hash = ?2",
            params![meta.doc_key, stored_id_hash],
            |row| {
                let stored_id: String = row.get(0)?;
                let paragraph_coverage: Option<Vec<u8>> = row.get(3)?;
                let paragraph_preserve: Vec<u8> = row.get(12)?;
                let paragraph_eligible: Vec<u8> = row.get(13)?;
                let sentence_preserve: Vec<u8> = row.get(14)?;
                let sentence_eligible: Vec<u8> = row.get(15)?;
                Ok((
                    stored_id,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    paragraph_coverage,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, i64>(6)?,
                    row.get::<_, i64>(7)?,
                    row.get::<_, i64>(8)?,
                    row.get::<_, i64>(9)?,
                    row.get::<_, i64>(10)?,
                    row.get::<_, i64>(11)?,
                    paragraph_preserve,
                    paragraph_eligible,
                    sentence_preserve,
                    sentence_eligible,
                ))
            },
        )
        .optional()
        .map_err(text_unit_index_error)?;
    let Some(row) = row else {
        return Ok(None);
    };
    if row.0 != section_id.0 {
        return Ok(None);
    }
    let _ = (row.5, row.6);
    Ok(Some(SectionHeader {
        section_key: row.1,
        char_len: i64_to_usize(row.2, "char_len")?,
        paragraph_coverage: row
            .3
            .map(|blob| decode_paragraph_coverage(&blob, section_id))
            .transpose()?,
        plan_error: row.4,
        chunk_count: i64_to_usize(row.7, "chunk_count")?,
        paragraph_total_preserve: i64_to_usize(row.8, "paragraph total")?,
        paragraph_total_eligible: i64_to_usize(row.9, "paragraph eligible total")?,
        sentence_total_preserve: i64_to_usize(row.10, "sentence total")?,
        sentence_total_eligible: i64_to_usize(row.11, "sentence eligible total")?,
        paragraph_preserve_coverage: decode_stream_coverage(&row.12)?,
        paragraph_eligible_coverage: decode_stream_coverage(&row.13)?,
        sentence_preserve_coverage: decode_stream_coverage(&row.14)?,
        sentence_eligible_coverage: decode_stream_coverage(&row.15)?,
    }))
}

pub(super) const SECTION_CHUNK_COLUMNS: &str = "chunk_no, first_paragraph_index, first_sentence_index, paragraph_slot, sentence_slot, paragraph_entry, sentence_entry, eligible_paragraph_entry, eligible_sentence_entry, paragraph_count, sentence_count, blob";

pub(super) fn decode_section_chunk_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SectionChunk> {
    let _: i64 = row.get(2)?;
    let _: i64 = row.get(3)?;
    let _: i64 = row.get(4)?;
    let _: i64 = row.get(10)?;
    Ok(SectionChunk {
        chunk_no: row.get::<_, i64>(0)?.try_into().unwrap_or(usize::MAX),
        first_paragraph_index: row.get::<_, i64>(1)?.try_into().unwrap_or(usize::MAX),
        paragraph_entry: row.get::<_, i64>(5)?.try_into().unwrap_or(usize::MAX),
        sentence_entry: row.get::<_, i64>(6)?.try_into().unwrap_or(usize::MAX),
        eligible_paragraph_entry: row.get::<_, i64>(7)?.try_into().unwrap_or(usize::MAX),
        eligible_sentence_entry: row.get::<_, i64>(8)?.try_into().unwrap_or(usize::MAX),
        paragraph_count: row.get::<_, i64>(9)?.try_into().unwrap_or(usize::MAX),
        layout: SectionLayout {
            paragraphs: Vec::new(),
            sentences: Vec::new(),
            coverage: Vec::new(),
        },
    })
}

pub(super) fn decode_section_chunk(
    mut chunk: SectionChunk,
    blob: &[u8],
) -> Result<SectionChunk, ApplicationError> {
    chunk.layout = SectionLayout::decode(blob)?;
    Ok(chunk)
}

pub(super) fn read_section_chunk(
    connection: &Connection,
    sql: &str,
    params: impl rusqlite::Params,
) -> Result<Option<SectionChunk>, ApplicationError> {
    let mut statement = connection
        .prepare_cached(sql)
        .map_err(text_unit_index_error)?;
    let row = statement
        .query_row(params, |row| {
            let chunk = decode_section_chunk_row(row)?;
            let blob: Vec<u8> = row.get(11)?;
            Ok((chunk, blob))
        })
        .optional()
        .map_err(text_unit_index_error)?;
    row.map(|(chunk, blob)| decode_section_chunk(chunk, &blob))
        .transpose()
}

pub(super) fn load_section_chunk_at_paragraph(
    connection: &Connection,
    doc_key: i64,
    section_key: i64,
    paragraph_index: usize,
) -> Result<Option<SectionChunk>, ApplicationError> {
    read_section_chunk(
        connection,
        "SELECT chunk_no, first_paragraph_index, first_sentence_index, paragraph_slot,
                sentence_slot, paragraph_entry, sentence_entry, eligible_paragraph_entry,
                eligible_sentence_entry, paragraph_count, sentence_count, blob
           FROM section_layout_chunk_v2
          WHERE doc_key = ?1 AND section_key = ?2
            AND first_paragraph_index <= ?3 AND paragraph_count > 0
          ORDER BY first_paragraph_index DESC, chunk_no DESC
          LIMIT 1",
        params![doc_key, section_key, usize_to_i64(paragraph_index)?],
    )
}

pub(super) fn load_section_chunk_at_sentence(
    connection: &Connection,
    doc_key: i64,
    section_key: i64,
    paragraph_index: usize,
    sentence_index: usize,
) -> Result<Option<SectionChunk>, ApplicationError> {
    read_section_chunk(
        connection,
        "SELECT chunk_no, first_paragraph_index, first_sentence_index, paragraph_slot,
                sentence_slot, paragraph_entry, sentence_entry, eligible_paragraph_entry,
                eligible_sentence_entry, paragraph_count, sentence_count, blob
           FROM section_layout_chunk_v2
          WHERE doc_key = ?1 AND section_key = ?2
            AND first_paragraph_index <= ?3
            AND (first_paragraph_index < ?3 OR first_sentence_index <= ?4)
          ORDER BY first_paragraph_index DESC, first_sentence_index DESC, chunk_no DESC
          LIMIT 1",
        params![
            doc_key,
            section_key,
            usize_to_i64(paragraph_index)?,
            usize_to_i64(sentence_index)?
        ],
    )
}

pub(super) fn load_section_chunks_from(
    connection: &Connection,
    doc_key: i64,
    section_key: i64,
    from_chunk: usize,
) -> Result<Vec<SectionChunk>, ApplicationError> {
    let mut statement = connection
        .prepare_cached(
            "SELECT chunk_no, first_paragraph_index, first_sentence_index, paragraph_slot,
                    sentence_slot, paragraph_entry, sentence_entry, eligible_paragraph_entry,
                    eligible_sentence_entry, paragraph_count, sentence_count, blob
               FROM section_layout_chunk_v2
              WHERE doc_key = ?1 AND section_key = ?2 AND chunk_no >= ?3
              ORDER BY chunk_no ASC",
        )
        .map_err(text_unit_index_error)?;
    let rows = statement
        .query_map(
            params![doc_key, section_key, usize_to_i64(from_chunk)?],
            |row| {
                let chunk = decode_section_chunk_row(row)?;
                let blob: Vec<u8> = row.get(11)?;
                Ok((chunk, blob))
            },
        )
        .map_err(text_unit_index_error)?;
    let mut chunks = Vec::new();
    for row in rows {
        let (chunk, blob) = row.map_err(text_unit_index_error)?;
        chunks.push(decode_section_chunk(chunk, &blob)?);
    }
    Ok(chunks)
}

pub(super) fn load_section_chunk_at_no(
    connection: &Connection,
    doc_key: i64,
    section_key: i64,
    chunk_no: usize,
) -> Result<Option<SectionChunk>, ApplicationError> {
    read_section_chunk(
        connection,
        "SELECT chunk_no, first_paragraph_index, first_sentence_index, paragraph_slot,
                sentence_slot, paragraph_entry, sentence_entry, eligible_paragraph_entry,
                eligible_sentence_entry, paragraph_count, sentence_count, blob
           FROM section_layout_chunk_v2
          WHERE doc_key = ?1 AND section_key = ?2 AND chunk_no = ?3",
        params![doc_key, section_key, usize_to_i64(chunk_no)?],
    )
}

pub(super) fn reassemble_section_layout(chunks: &[SectionChunk]) -> SectionLayout {
    let mut paragraphs = Vec::new();
    let mut sentences = Vec::new();
    let mut coverage = Vec::new();
    let mut seen_paragraphs = std::collections::HashSet::new();
    let mut seen_coverage = std::collections::HashSet::new();
    for chunk in chunks {
        let base = chunk.first_paragraph_index;
        for paragraph in &chunk.layout.paragraphs {
            let mut paragraph = paragraph.clone();
            paragraph.paragraph_index += base;
            if chunk.is_mid_paragraph() && !seen_paragraphs.insert(paragraph.paragraph_index) {
                continue;
            }
            if !chunk.is_mid_paragraph() {
                seen_paragraphs.insert(paragraph.paragraph_index);
            }
            paragraphs.push(paragraph);
        }
        for sentence in &chunk.layout.sentences {
            let mut sentence = sentence.clone();
            sentence.paragraph_index += base;
            sentences.push(sentence);
        }
        for record in &chunk.layout.coverage {
            let mut record = record.clone();
            record.paragraph_index += base;
            if chunk.is_mid_paragraph() && !seen_coverage.insert(record.paragraph_index) {
                continue;
            }
            if !chunk.is_mid_paragraph() {
                seen_coverage.insert(record.paragraph_index);
            }
            coverage.push(record);
        }
    }
    SectionLayout {
        paragraphs,
        sentences,
        coverage,
    }
}

/// Reads exactly the entries of `[start, end)` from the chunks those entries live in. Each chunk is
/// decoded once and walked with the same planner rules as ingest, so page order and positions match
/// the whole-section plan.
#[allow(clippy::too_many_arguments)]
pub(super) fn collect_chunk_stream_items(
    connection: &Connection,
    meta: &StoredUnitDocument,
    section_id: &SectionId,
    header: &SectionHeader,
    kind: RequestedTextUnitKind,
    policy: TextUnitCoveragePolicy,
    start: usize,
    end: usize,
) -> Result<Vec<StoredStreamItem>, ApplicationError> {
    if start >= end {
        return Ok(Vec::new());
    }
    let Some(mut chunk) = load_section_chunk_for_stream_position(
        connection,
        meta.doc_key,
        header.section_key,
        kind,
        policy,
        start,
    )?
    else {
        return Ok(Vec::new());
    };

    struct PageUnit {
        position: usize,
        chunk_index: usize,
        unit: UnitRef,
        unit_start: usize,
        unit_end: usize,
        content_class: ParagraphContentClass,
        degradation: Option<&'static str>,
        char_count: usize,
    }

    // A page loads its text once, from the first selected unit's start to the last one's end, as
    // the planner-backed index does; each unit keeps its own range into that slice.
    let mut chunks: Vec<SectionChunk> = Vec::new();
    let mut pending: Vec<PageUnit> = Vec::with_capacity(end - start);
    let mut chunk_no = chunk.chunk_no;
    'chunks: loop {
        if kind == RequestedTextUnitKind::Paragraph && chunk.is_mid_paragraph() {
            match load_section_chunk_at_no(
                connection,
                meta.doc_key,
                header.section_key,
                chunk_no + 1,
            )? {
                Some(next) => {
                    chunk = next;
                    chunk_no += 1;
                    continue;
                }
                None => break,
            }
        }
        let chunk_index = chunks.len();
        chunks.push(chunk.clone());
        let (paragraphs, sentences, coverage, section_coverage) =
            build_section_descriptors(&chunk.layout, header.paragraph_coverage.as_ref())?;
        let mut entries = Vec::new();
        walk_section_stream(
            section_id,
            &paragraphs,
            section_coverage.as_ref(),
            &sentences,
            &coverage,
            kind,
            &mut |entry| entries.push(entry),
        )?;

        let mut eligible_local = 0usize;
        for (local_index, entry) in entries.iter().enumerate() {
            if matches!(policy, TextUnitCoveragePolicy::EligibleOnly) && !entry.eligible {
                continue;
            }
            let stream_position = match policy {
                TextUnitCoveragePolicy::PreserveSource => match kind {
                    RequestedTextUnitKind::Paragraph => chunk.paragraph_entry + local_index,
                    RequestedTextUnitKind::Sentence => chunk.sentence_entry + local_index,
                },
                TextUnitCoveragePolicy::EligibleOnly => {
                    let position = match kind {
                        RequestedTextUnitKind::Paragraph => {
                            chunk.eligible_paragraph_entry + eligible_local
                        }
                        RequestedTextUnitKind::Sentence => {
                            chunk.eligible_sentence_entry + eligible_local
                        }
                    };
                    if entry.eligible {
                        eligible_local += 1;
                    }
                    position
                }
            };
            if stream_position >= end {
                break 'chunks;
            }
            if stream_position < start {
                continue;
            }
            let (unit_start, unit_end) = unit_char_range(&chunk.layout, entry.unit)?;
            pending.push(PageUnit {
                position: stream_position,
                chunk_index,
                unit: entry.unit,
                unit_start,
                unit_end,
                content_class: entry.content_class,
                degradation: entry.degradation,
                char_count: entry.char_count,
            });
        }

        chunk_no += 1;
        if chunk_no >= header.chunk_count {
            break;
        }
        let Some(next) =
            load_section_chunk_at_no(connection, meta.doc_key, header.section_key, chunk_no)?
        else {
            break;
        };
        chunk = next;
    }

    let Some((range_start, range_end)) =
        pending.iter().fold(None::<(usize, usize)>, |range, unit| {
            Some(match range {
                None => (unit.unit_start, unit.unit_end),
                Some((start, end)) => (start.min(unit.unit_start), end.max(unit.unit_end)),
            })
        })
    else {
        return Ok(Vec::new());
    };
    let text = load_text_slice(
        connection,
        meta.doc_key,
        header.section_key,
        range_start,
        range_end,
    )?;
    let index = NormalizedTextIndex::new(&text);
    let mut items = Vec::with_capacity(pending.len());
    for unit in pending {
        let chunk = &chunks[unit.chunk_index];
        items.push(StoredStreamItem {
            position: unit.position,
            unit: build_owned_unit(
                meta,
                section_id,
                &chunk.layout,
                chunk.first_paragraph_index,
                unit.unit,
                &index,
                range_start,
            )?,
            content_class: unit.content_class,
            degradation: unit.degradation.map(str::to_owned),
            char_count: unit.char_count,
        });
    }
    Ok(items)
}

pub(super) fn load_whole_section_layout(
    connection: &Connection,
    doc_key: i64,
    section_key: i64,
) -> Result<SectionLayout, ApplicationError> {
    let chunks = load_section_chunks_from(connection, doc_key, section_key, 0)?;
    Ok(reassemble_section_layout(&chunks))
}

pub(super) fn stream_choice_field(
    kind: RequestedTextUnitKind,
    policy: TextUnitCoveragePolicy,
) -> &'static str {
    match (kind, policy) {
        (RequestedTextUnitKind::Paragraph, TextUnitCoveragePolicy::PreserveSource) => {
            "paragraph_entry"
        }
        (RequestedTextUnitKind::Paragraph, TextUnitCoveragePolicy::EligibleOnly) => {
            "eligible_paragraph_entry"
        }
        (RequestedTextUnitKind::Sentence, TextUnitCoveragePolicy::PreserveSource) => {
            "sentence_entry"
        }
        (RequestedTextUnitKind::Sentence, TextUnitCoveragePolicy::EligibleOnly) => {
            "eligible_sentence_entry"
        }
    }
}

pub(super) fn stream_count_field(kind: RequestedTextUnitKind) -> &'static str {
    match kind {
        RequestedTextUnitKind::Paragraph => "paragraph_count > 0",
        // A coarse paragraph is a sentence-stream entry without a sentence record, so a chunk can
        // have stream entries with `sentence_count == 0` but `paragraph_count > 0`.
        RequestedTextUnitKind::Sentence => "(sentence_count > 0 OR paragraph_count > 0)",
    }
}

pub(super) fn load_section_chunk_for_stream_position(
    connection: &Connection,
    doc_key: i64,
    section_key: i64,
    kind: RequestedTextUnitKind,
    policy: TextUnitCoveragePolicy,
    position: usize,
) -> Result<Option<SectionChunk>, ApplicationError> {
    let choice = stream_choice_field(kind, policy);
    let count = stream_count_field(kind);
    let sql = format!(
        "SELECT {SECTION_CHUNK_COLUMNS}
           FROM section_layout_chunk_v2
          WHERE doc_key = ?1 AND section_key = ?2
            AND {choice} <= ?3 AND {count}
          ORDER BY {choice} DESC, chunk_no DESC
          LIMIT 1"
    );
    read_section_chunk(
        connection,
        &sql,
        params![doc_key, section_key, usize_to_i64(position)?],
    )
}
pub(super) fn build_section_layout(
    group: &SectionGroups<'_>,
) -> Result<SectionLayout, ApplicationError> {
    let paragraph_ranges: HashMap<usize, (usize, usize)> = group
        .paragraphs
        .iter()
        .map(|unit| {
            (
                unit.paragraph_index,
                (unit.normalized_range.start(), unit.normalized_range.end()),
            )
        })
        .collect();

    let paragraphs = group
        .paragraphs
        .iter()
        .map(|unit| LayoutParagraph {
            paragraph_index: unit.paragraph_index,
            source_order: unit.source_order,
            start: unit.normalized_range.start(),
            end: unit.normalized_range.end(),
        })
        .collect();

    let sentences = group
        .sentences
        .iter()
        .map(|unit| {
            let (parent_start, parent_end) = paragraph_ranges
                .get(&unit.paragraph_index)
                .copied()
                .ok_or_else(|| {
                ApplicationError::TextUnitIndexFailed(format!(
                    "sentence {} has no persisted parent paragraph range",
                    unit.id.0
                ))
            })?;
            Ok(LayoutSentence {
                paragraph_index: unit.paragraph_index,
                sentence_index: unit.sentence_index,
                source_order: unit.source_order,
                start: unit.normalized_range.start(),
                end: unit.normalized_range.end(),
                parent_start,
                parent_end,
            })
        })
        .collect::<Result<Vec<_>, ApplicationError>>()?;

    let coverage = group
        .sentence_coverage
        .iter()
        .map(|coverage| {
            let (paragraph_start, paragraph_end) = paragraph_ranges
                .get(&coverage.paragraph_index)
                .copied()
                .ok_or_else(|| {
                    ApplicationError::TextUnitIndexFailed(format!(
                        "sentence coverage {} has no persisted paragraph range",
                        coverage.paragraph_id.0
                    ))
                })?;
            Ok(LayoutCoverage {
                paragraph_index: coverage.paragraph_index,
                paragraph_start,
                paragraph_end,
                content_class: u8::try_from(content_class_code(coverage.content_class)).map_err(
                    |_| {
                        ApplicationError::TextUnitIndexFailed(
                            "paragraph content class code does not fit u8".into(),
                        )
                    },
                )?,
                eligibility: u8::try_from(sentence_eligibility_code(coverage.eligibility))
                    .map_err(|_| {
                        ApplicationError::TextUnitIndexFailed(
                            "sentence eligibility code does not fit u8".into(),
                        )
                    })?,
                paragraph_chars: coverage.paragraph_chars,
                sentence_chars: coverage.sentence_chars,
                separator_chars: coverage.separator_chars,
                coarse_only_chars: coverage.coarse_only_chars,
                sentence_count: coverage.sentence_count,
            })
        })
        .collect::<Result<Vec<_>, ApplicationError>>()?;

    Ok(SectionLayout {
        paragraphs,
        sentences,
        coverage,
    })
}

/// The same layout `build_section_layout` derives from units, built straight from the boundaries.
pub(super) fn build_segmentation_section_layout(
    section: &SectionSegmentation,
) -> Result<SectionLayout, ApplicationError> {
    let paragraphs = section
        .paragraphs
        .iter()
        .map(|boundary| LayoutParagraph {
            paragraph_index: boundary.paragraph_index(),
            source_order: boundary.source_order(),
            start: boundary.range().start(),
            end: boundary.range().end(),
        })
        .collect();

    // Both lists are fallible and their length is known: push into an exactly sized Vec instead of
    // collecting into a Result, whose size hint is a lower bound and grows by doubling.
    let mut sentences = Vec::with_capacity(section.sentences.len());
    for boundary in &section.sentences {
        // The parent range is not stored on the boundary: it is always the range of the
        // paragraph this sentence belongs to.
        let parent = section
            .paragraph_range(boundary.paragraph_index())
            .ok_or_else(|| {
                ApplicationError::TextUnitIndexFailed(format!(
                    "Sentence {}#p{}.s{} has no parent Paragraph boundary",
                    section.section_id.0,
                    boundary.paragraph_index(),
                    boundary.sentence_index()
                ))
            })?;
        sentences.push(LayoutSentence {
            paragraph_index: boundary.paragraph_index(),
            sentence_index: boundary.sentence_index(),
            source_order: boundary.source_order(),
            start: boundary.range().start(),
            end: boundary.range().end(),
            parent_start: parent.start(),
            parent_end: parent.end(),
        });
    }

    let mut coverage = Vec::with_capacity(section.sentence_coverage.len());
    for boundary in &section.sentence_coverage {
        coverage.push(LayoutCoverage {
            paragraph_index: boundary.paragraph_index(),
            paragraph_start: boundary.paragraph_range().start(),
            paragraph_end: boundary.paragraph_range().end(),
            content_class: u8::try_from(content_class_code(boundary.content_class())).map_err(
                |_| {
                    ApplicationError::TextUnitIndexFailed(
                        "paragraph content class code does not fit u8".into(),
                    )
                },
            )?,
            eligibility: u8::try_from(sentence_eligibility_code(boundary.eligibility())).map_err(
                |_| {
                    ApplicationError::TextUnitIndexFailed(
                        "sentence eligibility code does not fit u8".into(),
                    )
                },
            )?,
            paragraph_chars: boundary.paragraph_chars(),
            sentence_chars: boundary.sentence_chars(),
            separator_chars: boundary.separator_chars(),
            coarse_only_chars: boundary.coarse_only_chars(),
            sentence_count: boundary.sentence_count(),
        });
    }

    Ok(SectionLayout {
        paragraphs,
        sentences,
        coverage,
    })
}
pub(super) fn unit_char_range(
    layout: &SectionLayout,
    unit: UnitRef,
) -> Result<(usize, usize), ApplicationError> {
    match unit {
        UnitRef::Paragraph(index) => layout
            .paragraphs
            .get(index)
            .map(|paragraph| (paragraph.start, paragraph.end))
            .ok_or_else(|| {
                ApplicationError::TextUnitIndexFailed(format!(
                    "stream references missing paragraph descriptor {index}"
                ))
            }),
        UnitRef::Sentence(index) => layout
            .sentences
            .get(index)
            .map(|sentence| (sentence.start, sentence.end))
            .ok_or_else(|| {
                ApplicationError::TextUnitIndexFailed(format!(
                    "stream references missing sentence descriptor {index}"
                ))
            }),
    }
}

pub(super) fn slice_loaded_text(
    index: &NormalizedTextIndex<'_>,
    base: usize,
    start: usize,
    end: usize,
    what: &str,
) -> Result<String, ApplicationError> {
    let local_start = start.checked_sub(base).ok_or_else(|| {
        ApplicationError::TextUnitIndexFailed(format!(
            "persisted {what} range starts before the loaded section text"
        ))
    })?;
    let local_end = end.checked_sub(base).ok_or_else(|| {
        ApplicationError::TextUnitIndexFailed(format!(
            "persisted {what} range ends before the loaded section text"
        ))
    })?;
    slice_section_text(index, local_start, local_end, what)
}

pub(super) fn build_owned_unit(
    meta: &StoredUnitDocument,
    section_id: &SectionId,
    layout: &SectionLayout,
    first_paragraph_index: usize,
    unit: UnitRef,
    index: &NormalizedTextIndex<'_>,
    base: usize,
) -> Result<OwnedStreamUnit, ApplicationError> {
    match unit {
        UnitRef::Paragraph(unit_index) => {
            let paragraph = layout.paragraphs.get(unit_index).ok_or_else(|| {
                ApplicationError::TextUnitIndexFailed(format!(
                    "stream references missing paragraph descriptor {unit_index}"
                ))
            })?;
            let text = slice_loaded_text(index, base, paragraph.start, paragraph.end, "paragraph")?;
            Ok(OwnedStreamUnit::Paragraph(rebuild_paragraph_unit(
                meta,
                section_id,
                usize_to_i64(paragraph.paragraph_index + first_paragraph_index)?,
                usize_to_i64(paragraph.source_order)?,
                usize_to_i64(paragraph.start)?,
                usize_to_i64(paragraph.end)?,
                text,
            )?))
        }
        UnitRef::Sentence(unit_index) => {
            let sentence = layout.sentences.get(unit_index).ok_or_else(|| {
                ApplicationError::TextUnitIndexFailed(format!(
                    "stream references missing sentence descriptor {unit_index}"
                ))
            })?;
            let text = slice_loaded_text(index, base, sentence.start, sentence.end, "sentence")?;
            Ok(OwnedStreamUnit::Sentence(rebuild_sentence_unit(
                meta,
                section_id,
                usize_to_i64(sentence.paragraph_index + first_paragraph_index)?,
                usize_to_i64(sentence.sentence_index)?,
                usize_to_i64(sentence.source_order)?,
                usize_to_i64(sentence.start)?,
                usize_to_i64(sentence.end)?,
                Some(usize_to_i64(sentence.parent_start)?),
                Some(usize_to_i64(sentence.parent_end)?),
                text,
            )?))
        }
    }
}

pub(super) fn rebuild_paragraph_unit(
    meta: &StoredUnitDocument,
    section_id: &SectionId,
    paragraph_index: i64,
    source_order: i64,
    range_start: i64,
    range_end: i64,
    text: String,
) -> Result<TextUnit, ApplicationError> {
    let paragraph_index = i64_to_usize(paragraph_index, "paragraph_index")?;
    let source_order = i64_to_usize(source_order, "source_order")?;
    let normalized_range = stored_normalized_range(
        i64_to_usize(range_start, "range_start")?,
        i64_to_usize(range_end, "range_end")?,
    )?;
    if normalized_range.len() != text.chars().count() {
        return Err(ApplicationError::TextUnitIndexFailed(format!(
            "persisted unit range length {} does not match text length {}",
            normalized_range.len(),
            text.chars().count()
        )));
    }
    Ok(TextUnit {
        id: paragraph_text_unit_id(
            &meta.document_id,
            &meta.normalized_document_hash,
            section_id,
            paragraph_index,
            normalized_range,
        ),
        document_id: meta.document_id.clone(),
        content_hash: meta.content_hash.clone(),
        normalized_document_hash: meta.normalized_document_hash.clone(),
        owner_section_id: section_id.clone(),
        kind: TextUnitKind::Paragraph,
        paragraph_index,
        source_order,
        normalized_range,
        text,
        segmentation_version: meta.segmentation_version.clone(),
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn rebuild_sentence_unit(
    meta: &StoredUnitDocument,
    section_id: &SectionId,
    paragraph_index: i64,
    sentence_index: i64,
    source_order: i64,
    range_start: i64,
    range_end: i64,
    parent_start: Option<i64>,
    parent_end: Option<i64>,
    text: String,
) -> Result<SentenceTextUnit, ApplicationError> {
    let paragraph_index = i64_to_usize(paragraph_index, "paragraph_index")?;
    let sentence_index = i64_to_usize(sentence_index, "sentence_index")?;
    let source_order = i64_to_usize(source_order, "source_order")?;
    let normalized_range = stored_normalized_range(
        i64_to_usize(range_start, "range_start")?,
        i64_to_usize(range_end, "range_end")?,
    )?;
    if normalized_range.len() != text.chars().count() {
        return Err(ApplicationError::TextUnitIndexFailed(format!(
            "persisted unit range length {} does not match text length {}",
            normalized_range.len(),
            text.chars().count()
        )));
    }
    let parent_range = stored_normalized_range(
        i64_to_usize(
            parent_start.ok_or_else(missing_parent_range)?,
            "parent_start",
        )?,
        i64_to_usize(parent_end.ok_or_else(missing_parent_range)?, "parent_end")?,
    )?;
    Ok(SentenceTextUnit {
        id: sentence_text_unit_id(
            &meta.document_id,
            &meta.normalized_document_hash,
            section_id,
            paragraph_index,
            sentence_index,
            normalized_range,
        ),
        document_id: meta.document_id.clone(),
        content_hash: meta.content_hash.clone(),
        normalized_document_hash: meta.normalized_document_hash.clone(),
        owner_section_id: section_id.clone(),
        paragraph_index,
        sentence_index,
        parent_paragraph_id: paragraph_text_unit_id(
            &meta.document_id,
            &meta.normalized_document_hash,
            section_id,
            paragraph_index,
            parent_range,
        ),
        source_order,
        normalized_range,
        text,
        segmentation_version: meta.segmentation_version.clone(),
    })
}

pub(super) fn missing_parent_range() -> ApplicationError {
    ApplicationError::TextUnitIndexFailed(
        "persisted sentence has no parent paragraph range".to_string(),
    )
}
