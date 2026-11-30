use std::collections::{BTreeMap, HashMap};

use async_trait::async_trait;
use lopdf::{Document as LopdfDocument, Object, ObjectId, TocType, decode_text_string};

use unicode_normalization::UnicodeNormalization;

use crate::application::ports::{ApplicationError, OcrRequiredDetail, Parser, RetrievedResource};
use crate::domain::{
    ContentHash, Document, Location, NormalizedTextRange, OriginalSourceBinding,
    OriginalSourceBindingMap, OriginalSourceTarget, Section, SectionId,
};

use super::blocking::run_blocking;
use super::common::{content_hash, document_id, slugify, title_from_metadata};

/// Changes whenever the default PDF backend publishes something different for the same bytes. PDF-4a
/// makes an image-only PDF fail with `ocr_required` instead of publishing a few watermark characters,
/// so a stored `ok` from an older build must not shadow the rule on reopen: this bump invalidates the
/// parsed cache and the stored open results for PDFs.
///
/// PDF-6d narrows the #139 fallback guard for PDF prose only (`FallbackGuardProfile`), so the same
/// bytes now segment into different text units: v2 -> v3 makes a stored PDF re-ingest instead of
/// serving the coarse paragraphs the older rule produced. It keys the parsed cache
/// (`CachingParser::cache_key`) and, through `ingest_fingerprint`, the stored open results, so no
/// stored PDF can keep the old units.
///
/// v3 -> v4 is the deploy-time bump for everything merged since the 2026-11-19 deploy. PDF-6f (#251)
/// judges the #139 guard per sentence in a refused PDF paragraph, so those paragraphs now segment
/// into sentences; a stored PDF re-ingests instead of replaying the coarse paragraphs. The
/// normalized text does not change, so handles stay valid.
///
/// v4 -> v5 is the deploy-time bump for PDF-6g (#253): `et al.` and uppercase multi-letter initials
/// no longer end a PDF sentence, so the same bytes segment into different sentence units and a
/// stored PDF re-ingests. Handles do not rely on this bump: `PDF_SENTENCE_RULES_VERSION` in the
/// handle checksum makes every older PDF handle answer `stale_handle`.
///
/// v5 -> v6 is the deploy-time bump for #257 (#255): outline sections are cut at the heading inside
/// the page instead of taking whole pages, so headings that share a page no longer repeat it. The
/// same bytes yield different section contents; the bump keys the parsed cache so no stored PDF can
/// keep the old whole-page sections. The normalized hash covers every section's content, so every
/// older PDF handle answers `stale_handle`.
///
/// v6 -> v7 is the deploy-time bump for #276 (PDF word spacing) and #282 (the CJK gap guard):
/// #276 treats real-valued `TJ` word-gap adjustments (`-314.006`) as word gaps, as lopdf already
/// did for integers, and adds no gap space next to existing whitespace; #282 adds no gap space
/// between two CJK characters. The same bytes can extract to different text, so the bump keys the
/// parsed cache and the stored open results and every older PDF re-extracts on first access. Its
/// handles change only if its normalized text changed: a changed handle answers `stale_handle` with
/// a `retry` when the remap can prove where the text is (#283), while a PDF whose text is identical
/// keeps its handles (verified on CSAPP and Fama-French).
///
/// v7 -> v8 is the deploy-time bump for #293 (`cmf1`): a simple font whose `/Differences` array
/// lopdf cannot fully resolve used to lose the whole array and decode every code with
/// StandardEncoding, ignoring the `/ToUnicode` in the same dictionary. Such a font now decodes
/// through its `/ToUnicode`, or through a tolerant glyph map (base encoding plus every name that
/// resolves, unknown names skipped), and is left alone when that would only add U+FFFD. The same
/// bytes extract to different text for exactly those fonts, so the bump keys the parsed cache and
/// the stored open results and every older PDF re-extracts on first access. Its handles change
/// only if its normalized text changed: a changed handle answers `stale_handle` with a `retry`
/// when the remap can prove where the text is (#283), while a PDF whose text is identical keeps
/// its handles.
///
/// v8 -> v9 is the deploy-time bump for #302 (`pdx1`): a `/ToUnicode` map that names a control
/// character (a broken map names U+0000 for the period glyph) used to publish that character into
/// the text. At the decode choke point every C0 control except the five text whitespace characters
/// now becomes a space, so the same bytes extract to different text for exactly those fonts. The
/// bump keys the parsed cache and the stored open results and every older PDF re-extracts on first
/// access. Its handles change only if its normalized text changed: a changed handle answers
/// `stale_handle` with a `retry` when the remap can prove where the text is (#283).
///
/// v9 -> v10 is the deploy-time bump for the D4 PDF work: #318 (`pgf1`) drops page numbers,
/// running heads, digit-masked footers and arXiv margin stamps from the extracted text, #333
/// (`pdx1`) stops a word gap from becoming a space inside a number and expands the
/// ff/fi/fl/ffi/ffl/ſt/st ligatures, and #335 (`pgf2`) joins two pages whose sentence continues
/// across the break. The same bytes extract to different text for many PDFs, so the bump keys the
/// parsed cache and the stored open results and every older PDF re-extracts on first access. Its
/// handles change only if its normalized text changed: a changed handle answers `stale_handle`
/// with a `retry` when the remap can prove where the text is (#283).
pub const PDF_TEXT_EXTRACTION_VERSION: &str = "pdf-text-extraction/v10";
const MAX_PAGE_DECOMPRESSED_BYTES: usize = 16 * 1024 * 1024;
const PDF_STRUCTURE_PROVENANCE_METADATA_KEY: &str = "pdf_structure_provenance";
const PDF_STRUCTURE_NATIVE_TOC: &str = "native_toc";
const PDF_STRUCTURE_INFERRED_NUMBERED_HEADINGS: &str = "inferred_numbered_headings";
const PDF_STRUCTURE_PAGE_FALLBACK: &str = "page_fallback";
/// How many native-outline entries started their section at a page-boundary fallback because
/// their heading was not found on the entry's start page (`build_toc_sections_inner`).
const PDF_TOC_HEADING_FALLBACKS_METADATA_KEY: &str = "pdf_toc_heading_fallbacks";
const PDF_HEADING_INFERENCE_VERSION_METADATA_KEY: &str = "pdf_heading_inference_version";
const PDF_HEADING_INFERENCE_COUNT_METADATA_KEY: &str = "pdf_heading_inference_count";
const PDF_HEADING_INFERENCE_VERSION: &str = "pdf-numbered-heading-inference/v2";
const MAX_INFERRED_HEADING_CHARS: usize = 160;
const MAX_INFERRED_HEADING_WORDS: usize = 24;
/// Below this many normalized characters per page the PDF is treated as having
/// no usable text layer. The minimum among the 121 text PDFs that open `ok` is
/// 842.6 chars/page, so this leaves a 4.2x margin below every legitimate text
/// PDF and never fires on text length alone.
const OCR_IMAGE_ONLY_MAX_CHARS_PER_PAGE: f64 = 200.0;
/// At or above this mean raster coverage the pages are image-dominated. A text
/// PDF with a cover image, a blank page or a figure appendix stays far below it.
const OCR_IMAGE_ONLY_MIN_RASTER_COVERAGE: f64 = 0.5;

#[derive(Default)]
pub struct PdfParser;

#[derive(Clone, Debug, PartialEq)]
pub(super) struct PageText {
    pub(super) number: u32,
    pub(super) text: String,
    pub(super) chunks: Vec<String>,
}

#[derive(Clone, Debug)]
struct PdfTocEntry {
    level: u8,
    title: String,
    page: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PdfHeadingCandidate {
    number_path: Vec<u32>,
    title: String,
    page: u32,
    global_fragment: usize,
}

#[derive(Clone, Debug)]
struct PdfSourceFragment {
    page: u32,
    global_fragment: usize,
    text: String,
}

#[derive(Clone, Debug, Default)]
struct PageFragments(Vec<(u32, String)>);

impl PageFragments {
    fn push_line(&mut self, page: u32, text: &str) {
        match self.0.last_mut() {
            Some((last_page, fragment)) if *last_page == page => {
                if !fragment.is_empty() {
                    fragment.push('\n');
                }
                fragment.push_str(text);
            }
            _ => self.0.push((page, text.to_string())),
        }
    }
}

/// The separator between two consecutive pieces of one section: a blank line normally — every
/// hard page break is at least a paragraph break in extracted PDF text — but a single line break
/// when the pieces continue one sentence across the page break, because `paragraph_ranges`
/// splits on blank lines and the blank line is the only thing cutting the sentence in two
/// (pgf PR-2, MCP-82). The rule is deliberately textual, matching the census's detection: the
/// left page's last line has no sentence terminal and the right page's first line starts a
/// continuation — lower case, a closing bracket, a digit, or a CJK character that is not a
/// heading. Both pieces are already trimmed of their page furniture, so the test reads the
/// prose, not the page number.
fn page_break_separator(left: &str, right: &str, open_paragraph: &str) -> &'static str {
    if continues_across_page_break(left, right)
        && join_keeps_paragraphs_eligible(open_paragraph, right)
    {
        "\n"
    } else {
        "\n\n"
    }
}

/// The join must never manufacture a coarse verdict. Paragraph eligibility for fallback PDF
/// prose is judged by the missing-space glue, doubled-token and bibliographic rules
/// (`src/domain/segmentation.rs`), and merging pages concentrates their extraction noise into
/// one paragraph: two pages with two glue events each are both fine apart and coarse together.
/// The rehearsal mirrors the segmentation's own per-paragraph and per-sentence passes exactly
/// (same counts, same thresholds, same exemptions) on the paragraph the join would actually
/// produce: `left` is the whole open paragraph so far, not only the previous page, so a chain
/// of individually clean joins cannot add up to a coarse paragraph — the verdict of the final
/// paragraph is the verdict of the last rehearsal. The merged paragraph must stay
/// sentence-eligible, full stop: joining an already-coarse piece with a clean one is not
/// neutral, because the merge drags the clean side's text into the coarse unit, and when both
/// sides are already coarse the reader gains nothing either way. Otherwise the break keeps its
/// blank line.
fn join_keeps_paragraphs_eligible(left: &str, right: &str) -> bool {
    use crate::domain::segmentation_rehearsal as rehearsal;
    let mut merged = String::with_capacity(left.len() + right.len() + 1);
    merged.push_str(left);
    merged.push('\n');
    merged.push_str(right);
    rehearsal::paragraph_is_sentence_eligible(&merged)
}

/// The slice of the section content that forms the paragraph currently open at the page break:
/// everything since the last blank line. This is what the rehearsal must judge, because the
/// join's newline merges into exactly this paragraph.
fn open_paragraph_tail(content: &str) -> &str {
    match content.rfind("\n\n") {
        Some(index) => &content[index + 2..],
        None => content,
    }
}

fn continues_across_page_break(left: &str, right: &str) -> bool {
    let left_last_line = left.rsplit('\n').next().unwrap_or(left).trim();
    let right_first_line = right.split('\n').next().unwrap_or(right).trim();
    if left_last_line.is_empty() || right_first_line.is_empty() {
        return false;
    }
    if ends_with_sentence_terminal(left_last_line) {
        return false;
    }
    let Some(first) = right_first_line.chars().next() else {
        return false;
    };
    if first.is_lowercase() || first.is_ascii_digit() || matches!(first, ')' | ']' | '}') {
        return !starts_like_numbered_heading(right_first_line);
    }
    if is_cjk_character(first) {
        return cjk_line_is_prose(right_first_line);
    }
    false
}

/// A character that ends a sentence: the terminal punctuation of Latin and CJK prose plus the
/// closers that cluster after it (`).`, `。』`, `!"`), so a sentence whose terminal mark carries
/// a trailing quotation mark or bracket still counts as ended.
fn ends_with_sentence_terminal(line: &str) -> bool {
    for character in line.chars().rev() {
        if character.is_whitespace()
            || matches!(
                character,
                ')' | ']' | '}' | '"' | '\'' | '”' | '’' | '』' | '」' | '》' | '〉' | '）'
            )
        {
            // A trailing closer belongs to the terminal cluster (`word.)`, `。』`), so it is
            // skipped with the whitespace.
            continue;
        }
        return matches!(
            character,
            '.' | '!' | '?' | ':' | ';' | '。' | '！' | '？' | '：' | '；'
        );
    }
    false
}

/// `1.2.3 Title` — a digit start is a continuation (an equation's number, `3 variables`) unless
/// the digits carry dotted numbering followed by a capitalised word, which is a numbered
/// heading the inference missed or a section head the text repeats.
fn starts_like_numbered_heading(line: &str) -> bool {
    let bytes = line.as_bytes();
    let mut cursor = 0usize;
    let mut dotted = false;
    while cursor < bytes.len() && bytes[cursor].is_ascii_digit() {
        cursor += 1;
        if cursor < bytes.len() && bytes[cursor] == b'.' {
            dotted = true;
            cursor += 1;
        }
    }
    if !dotted {
        return false;
    }
    line[cursor..]
        .trim_start()
        .chars()
        .next()
        .is_some_and(char::is_uppercase)
}

fn is_cjk_character(character: char) -> bool {
    matches!(
        character,
        '\u{2e80}'..='\u{9fff}' | '\u{f900}'..='\u{faff}' | '\u{ff00}'..='\u{ff65}'
    )
}

/// CJK carries no case, so the continuation test is the line's own shape: body prose carries
/// sentence punctuation inside the line or runs past a heading's length, while a heading is a
/// short bare line (`第三章`, `结论`). The length cutoff is the conservative side of the
/// trade-off the task fixes: a CJK heading shorter than this joins, a continuation shorter
/// than this does not — and a short bare continuation is rare in justified CJK body text.
const CJK_HEADING_MAX_CHARS: usize = 12;

fn cjk_line_is_prose(line: &str) -> bool {
    if starts_like_numbered_heading(line) {
        return false;
    }
    line.chars().count() > CJK_HEADING_MAX_CHARS
        || line
            .chars()
            .any(|character| matches!(character, '，' | '、' | '。' | '；' | '：' | ',' | '.'))
}

/// How the document's sections are decided. Resolved while the object tree is still loaded, so a
/// structure that needs no further look at the tree can release it before the sections are built.
enum PdfStructure {
    Toc(Vec<PdfTocEntry>),
    Inferred {
        headings: Vec<PdfHeadingCandidate>,
        fragments: Vec<PdfSourceFragment>,
    },
    Pages,
}

#[derive(Clone, Debug)]
struct SectionNode {
    id: SectionId,
    parent: Option<usize>,
    title: String,
    level: u8,
    start_page: u32,
    content: String,
    location: Location,
    path: Vec<String>,
}

impl PdfParser {
    pub(super) fn parse_sync(
        &self,
        mut resource: RetrievedResource,
    ) -> Result<Document, ApplicationError> {
        let (pdf, hash) = load_and_release(&mut resource)?;
        let (document, _) = self.build_document(pdf, resource, hash)?;
        Ok(document)
    }

    /// Builds the document from an object tree that is already loaded, so a caller that needed the
    /// tree for its own pass (the page limit, the front-matter evidence) loads the PDF once.
    ///
    /// The tree is released before the sections are built unless the structure needs a second look
    /// at it: then it comes back in the `Some`, which is what the front-matter evidence pass uses.
    pub(super) fn build_document(
        &self,
        mut pdf: LopdfDocument,
        resource: RetrievedResource,
        hash: ContentHash,
    ) -> Result<(Document, Option<LopdfDocument>), ApplicationError> {
        let id = document_id(&resource.final_source, &hash);
        let page_ids = pdf.get_pages().into_iter().collect::<Vec<_>>();
        let page_numbers = page_ids
            .iter()
            .map(|(number, _)| *number)
            .collect::<Vec<_>>();
        if page_numbers.is_empty() {
            return Err(ApplicationError::ParseFailed(
                "PDF does not contain any pages".into(),
            ));
        }

        // The repair copy is a second full object tree, made only for the page text: it is
        // released as soon as the pages are read instead of being carried through the section
        // build and the save.  The fallback-font repair runs last, on whichever tree the pages
        // are read from - a font PDF-6b rewrote has no `/Encoding` left to fall back from - and
        // it rewrites its few font dictionaries in place instead of asking for a second tree:
        // that costs about three times the file size in peak RSS, and the repair reaches a fifth
        // of the corpus.  It is undone right after the pages are read.
        let (mut pages, extraction_errors) = {
            let mut prepared = super::pdf_text_repair::prepare_text_extraction(&pdf);
            let fallback_fonts = match prepared.as_mut() {
                Some(copy) => crate::parsing::pdf_text_repair::repair_fallback_fonts(copy),
                None => super::pdf_text_repair::repair_fallback_fonts(&mut pdf),
            };
            #[cfg(test)]
            held_buffers::repair_copy_present(prepared.is_some());
            let extracted =
                extract_page_texts_raw(prepared.as_ref().unwrap_or(&pdf), &page_numbers);
            fallback_fonts.restore(prepared.as_mut().unwrap_or(&mut pdf));
            #[cfg(test)]
            held_buffers::repair_copy_present(false);
            drop(prepared);
            extracted
        };
        // Page furniture (page numbers, running heads, masked date/volume footers, arXiv
        // margin stamps) is dropped here, once per document and before every consumer of the
        // page text: the scan verdict, the heading inference and the section builders all read
        // the cleaned pages.
        super::pdf_furniture::remove_page_furniture(&mut pages);
        // The two conditions must hold together: almost no text for the page
        // count, and pages that are actually painted by raster images. A text
        // PDF with a cover, a blank page or a figures appendix fails the second.
        if let Some(detail) = image_only_scan_evidence(&pdf, &page_ids, &pages) {
            return Err(ApplicationError::OcrRequired(detail));
        }
        if pages.iter().all(|page| page.text.trim().is_empty()) {
            return Err(ApplicationError::ParseFailed(
                "PDF contains no extractable text; scanned PDFs require OCR, which is not supported in this phase"
                    .into(),
            ));
        }

        let mut metadata = resource.metadata;
        metadata.insert("pdf_version".into(), pdf.version.clone());
        metadata.insert("pdf_page_count".into(), page_numbers.len().to_string());
        if !extraction_errors.is_empty() {
            metadata.insert(
                "pdf_text_extraction_errors".into(),
                extraction_errors.len().to_string(),
            );
        }

        let pdf_title = pdf_title(&pdf);
        if let Some(title) = &pdf_title {
            metadata.insert("pdf_title".into(), title.clone());
        }

        let max_page = *page_numbers.last().unwrap_or(&1);
        let toc = pdf
            .get_toc()
            .ok()
            .map(|toc| normalize_toc(&toc.toc, max_page))
            .filter(|entries| !entries.is_empty());

        if let Some(entries) = &toc {
            metadata.insert("pdf_toc_entries".into(), entries.len().to_string());
        }

        // The structure is decided here, before the object tree is released, so that only the one
        // structure that needs a second look at the tree keeps it alive.
        let structure = match toc {
            Some(entries) => PdfStructure::Toc(entries),
            None => {
                // One fragment list for both the heading inference and the section build. It is a
                // copy of the page text, and building it twice held two of them at the peak.
                let fragments = source_fragments(&mut pages);
                match infer_numbered_headings(&fragments) {
                    Some(headings) => PdfStructure::Inferred {
                        headings,
                        fragments,
                    },
                    None => PdfStructure::Pages,
                }
            }
        };
        // The pages, the title and the outline are read; the front-matter evidence pass is the
        // only thing that still needs the object tree, so it is the only case that keeps it.
        // Everything else releases it before the sections and the stored JSON are built beside it.
        let pdf = if matches!(structure, PdfStructure::Inferred { .. }) {
            Some(pdf)
        } else {
            // Nothing below reads the tree again: release it now instead of at the end of the
            // parse, so it is not held beside the sections and the stored JSON.
            #[cfg(test)]
            held_buffers::tree_present(false);
            drop(pdf);
            None
        };

        let (root_sections, source_bindings) = match structure {
            PdfStructure::Toc(entries) => {
                metadata.insert(
                    PDF_STRUCTURE_PROVENANCE_METADATA_KEY.into(),
                    PDF_STRUCTURE_NATIVE_TOC.into(),
                );
                let ((sections, bindings), heading_fallbacks) =
                    build_toc_sections_inner(&entries, &pages);
                metadata.insert(
                    PDF_TOC_HEADING_FALLBACKS_METADATA_KEY.into(),
                    heading_fallbacks.to_string(),
                );
                (sections, bindings)
            }
            PdfStructure::Inferred {
                headings,
                fragments,
            } => {
                metadata.insert(
                    PDF_STRUCTURE_PROVENANCE_METADATA_KEY.into(),
                    PDF_STRUCTURE_INFERRED_NUMBERED_HEADINGS.into(),
                );
                metadata.insert(
                    PDF_HEADING_INFERENCE_VERSION_METADATA_KEY.into(),
                    PDF_HEADING_INFERENCE_VERSION.into(),
                );
                metadata.insert(
                    PDF_HEADING_INFERENCE_COUNT_METADATA_KEY.into(),
                    headings.len().to_string(),
                );
                build_inferred_heading_sections(&headings, &fragments)
            }
            PdfStructure::Pages => {
                metadata.insert(
                    PDF_STRUCTURE_PROVENANCE_METADATA_KEY.into(),
                    PDF_STRUCTURE_PAGE_FALLBACK.into(),
                );
                build_page_sections(pages)
            }
        };

        let fallback_title = title_from_metadata(&metadata, &resource.final_source);
        let title = pdf_title.unwrap_or(fallback_title);
        #[cfg(test)]
        held_buffers::document_started();
        let mut document = Document {
            id,
            source: resource.final_source,
            title,
            media_type: resource.media_type,
            content_hash: hash,
            metadata,
            root_sections,
        };
        document
            .set_original_source_binding_map(OriginalSourceBindingMap::new(source_bindings))
            .map_err(|error| {
                ApplicationError::ParseFailed(format!(
                    "invalid original PDF source binding evidence: {error}"
                ))
            })?;
        Ok((document, pdf))
    }
}

#[async_trait]
impl Parser for PdfParser {
    async fn parse(&self, resource: RetrievedResource) -> Result<Document, ApplicationError> {
        run_blocking(move || PdfParser.parse_sync(resource)).await
    }
}

/// The page text as the reader sees it: trimmed, with the ligature code points a font's encoding
/// can map to expanded to their letters (U+FB03 `ﬃ` → `ffi`), so `search("efficient")` finds the word a
/// CFF Computer Modern page sets with a single glyph. EPUB text never passes through here.
fn normalize_pdf_text(value: &str) -> String {
    let trimmed = value.trim();
    if !trimmed
        .chars()
        .any(|character| pdf_ligature(character).is_some())
    {
        return trimmed.to_string();
    }
    let mut expanded = String::with_capacity(trimmed.len() + 8);
    for character in trimmed.chars() {
        match pdf_ligature(character) {
            Some(letters) => expanded.push_str(letters),
            None => expanded.push(character),
        }
    }
    expanded
}

#[cfg(test)]
fn extract_page_texts(pdf: &LopdfDocument, page_numbers: &[u32]) -> (Vec<PageText>, Vec<String>) {
    // The production repairs, applied to a copy so the caller keeps the tree it asserted on.
    let mut copy = pdf.clone();
    let mut prepared = super::pdf_text_repair::prepare_text_extraction(&copy);
    let fallback_fonts = match prepared.as_mut() {
        Some(prepared) => super::pdf_text_repair::repair_fallback_fonts(prepared),
        None => super::pdf_text_repair::repair_fallback_fonts(&mut copy),
    };
    let extracted = extract_page_texts_raw(prepared.as_ref().unwrap_or(&copy), page_numbers);
    fallback_fonts.restore(prepared.as_mut().unwrap_or(&mut copy));
    extracted
}

/// Reads every page's text with one content walk per page.
///
/// `Document::extract_text_with_limit` is this same walk with the fragments concatenated and the
/// first error returned, so the page is walked once and both facts are derived from its one
/// result: decoding the page's streams, every font's encoding and every `/ToUnicode` CMap twice
/// per page bought nothing and held a second copy of the page's decoded content at the peak.
fn extract_page_texts_raw(
    pdf: &LopdfDocument,
    page_numbers: &[u32],
) -> (Vec<PageText>, Vec<String>) {
    let mut pages = Vec::with_capacity(page_numbers.len());
    let mut errors = Vec::new();
    // One walk for the whole document: a page's fonts are the previous page's
    // fonts, and a CMap is expensive to parse.
    let mut walk = super::pdf_text_extract::TextWalk::new(pdf);

    for page_number in page_numbers {
        let mut fragments = Vec::new();
        let mut first_error = None;
        for fragment in walk.chunks(&[*page_number], MAX_PAGE_DECOMPRESSED_BYTES) {
            match fragment {
                Ok(fragment) => fragments.push(fragment),
                // The whole page's text is the error, exactly as the concatenating variant
                // returns it: the first failing fragment wins.
                Err(error) => {
                    if first_error.is_none() {
                        first_error = Some(error);
                    }
                }
            }
        }
        // A leader's periods sit in different chunks of the same page, so the runs are found on
        // the page's text and the pieces are cut back out of it: the chunk boundaries, which the
        // heading inference reads, stay where the backend put them.
        let (text, chunks) = normalized_page_text(&fragments);
        let text = match first_error {
            Some(error) => {
                errors.push(format!("page {page_number}: {error}"));
                String::new()
            }
            None => normalize_pdf_text(&text),
        };
        pages.push(PageText {
            number: *page_number,
            text,
            chunks,
        });
    }

    (pages, errors)
}

/// The letters a ligature code point of the `Alphabetic Presentation Forms` block stands for.
///
/// A font whose `/ToUnicode` CMap or resolvable `/Differences` names a ligature glyph decodes
/// it to U+FB00–U+FB06, so a CFF Computer Modern `ffi` reaches the reader as U+FB03 and
/// `search("efficient")` finds nothing while `search("eﬃcient")` finds the line. Expanding the
/// code point in the PDF text path gives the reader and the search index the letters the glyph
/// draws; EPUB text is left exactly as the book wrote it.
fn pdf_ligature(character: char) -> Option<&'static str> {
    Some(match character {
        '\u{fb00}' => "ff",
        '\u{fb01}' => "fi",
        '\u{fb02}' => "fl",
        '\u{fb03}' => "ffi",
        '\u{fb04}' => "ffl",
        '\u{fb05}' => "\u{17f}t",
        '\u{fb06}' => "st",
        _ => return None,
    })
}

/// How many periods a run needs before it is a dot leader or a maths ellipsis.
const SPACED_DOT_RUN_MIN_PERIODS: usize = 3;
/// A run's whitespace gap may hold at most this much before it is page layout rather than the
/// space, tab or single line break a leader or an ellipsis puts between two of its periods.
const SPACED_DOT_RUN_MAX_GAP_BYTES: usize = 64;

/// The normalised text of one page and the chunks the section builders read.
///
/// A table-of-contents dot leader and a maths ellipsis written as spaced periods reach the text as
/// one period per lopdf chunk, separated by a space or by the newline `ET` appends. A period
/// followed by whitespace is a sentence end (`ascii_terminal_is_terminal`), so a twenty-dot leader
/// published twenty one-character sentences: 4,952 of the corpus's 10,841 short units are a lone
/// `.` (PDF-6a §3).
///
/// Each run of `SPACED_DOT_RUN_MIN_PERIODS` or more periods whose gaps are only spaces, tabs or a
/// single line break, with at least one such gap, becomes the same number of adjacent periods. The
/// existing "a period followed by a period is not terminal" rule then keeps the whole run together
/// with one sentence end at its last period. The `…` alternative (one U+2026, never terminal) was
/// measured against it: it also drops the sentence end the leader's last period still owes the
/// reader, so a table-of-contents page merges into one long unit.
///
/// A run of one or two periods, and a single period after whitespace — `… 1 / 2 . (17) Once again`
/// — is a real sentence end and is copied through byte for byte. That case is why this lives in the
/// PDF text path and not in `src/domain/segmentation.rs`: that module is shared with the formats
/// that have no dot leaders, and its version bump would stale every stored EPUB handle.
///
/// The replacement is written into the chunk that holds the run's **first** period, and a chunk
/// that starts inside a run loses the rest of it. A heading line after a leader therefore keeps
/// its own text, and `PageText.text` (the pieces joined) and `PageText.chunks` (the same pieces,
/// trimmed) cannot disagree.
fn normalized_page_text(fragments: &[String]) -> (String, Vec<String>) {
    let mut raw = String::new();
    for fragment in fragments {
        raw.push_str(fragment);
    }
    let runs = spaced_dot_run_ranges(&raw);

    let mut text = String::with_capacity(raw.len());
    let mut chunks = Vec::new();
    let mut run_index = 0usize;
    let mut fragment_start = 0usize;
    for fragment in fragments {
        let fragment_end = fragment_start + fragment.len();
        let mut piece = String::with_capacity(fragment.len());
        let mut cursor = fragment_start;
        while let Some(&(run_start, run_end, periods)) = runs.get(run_index) {
            if run_start >= fragment_end {
                break;
            }
            if run_end <= fragment_start {
                run_index += 1;
                continue;
            }
            if run_start >= fragment_start {
                piece.push_str(&raw[cursor..run_start]);
                piece.push_str(&".".repeat(periods));
            }
            cursor = run_end.min(fragment_end);
            if run_end > fragment_end {
                break;
            }
            run_index += 1;
        }
        piece.push_str(&raw[cursor..fragment_end]);
        text.push_str(&piece);
        let chunk = normalize_pdf_text(&piece);
        if !chunk.is_empty() {
            chunks.push(chunk);
        }
        fragment_start = fragment_end;
    }
    (text, chunks)
}

/// The byte ranges of the spaced period runs in `text`, with the number of periods each holds:
/// `(start, end, periods)`, `end` being the byte just after the run's last period, so the
/// whitespace that follows the run is never part of it.
///
/// A run needs `SPACED_DOT_RUN_MIN_PERIODS` periods and at least one whitespace gap between two of
/// them; adjacent periods extend it without making it spaced, so a plain `...` is found and left
/// as it is. Only spaces, tabs and a single line break may sit in a gap: a blank line, a table's
/// column gap or any other character ends the run there.
fn spaced_dot_run_ranges(text: &str) -> Vec<(usize, usize, usize)> {
    let bytes = text.as_bytes();
    let mut ranges = Vec::new();
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] != b'.' {
            index += 1;
            continue;
        }
        let start = index;
        let mut periods = 1usize;
        let mut end = index + 1;
        let mut spaced = false;
        let mut cursor = index + 1;
        loop {
            let gap_start = cursor;
            while let Some(&byte) = bytes.get(cursor) {
                if matches!(byte, b' ' | b'\t' | b'\n' | b'\r') {
                    cursor += 1;
                } else {
                    break;
                }
            }
            let gap = &bytes[gap_start..cursor];
            // At most one line break: a blank line is not a leader's gap.
            let gap_ok = gap.len() <= SPACED_DOT_RUN_MAX_GAP_BYTES
                && gap
                    .iter()
                    .filter(|&&byte| matches!(byte, b'\n' | b'\r'))
                    .count()
                    <= 1;
            if !gap_ok || bytes.get(cursor) != Some(&b'.') {
                break;
            }
            periods += 1;
            spaced |= cursor > gap_start;
            end = cursor + 1;
            cursor += 1;
        }
        if periods >= SPACED_DOT_RUN_MIN_PERIODS && spaced {
            ranges.push((start, end, periods));
        }
        index = end;
    }
    ranges
}

/// Hashes the raw bytes, loads the object tree and releases the file.
///
/// The tree owns every decoded object, so nothing after this point reads the bytes again: they are
/// released before the page text, the sections and the stored JSON are built beside them instead
/// of at the end of the parse. The file is the largest single buffer a big PDF has (PDF-2c: 45.4
/// MiB of `2401.14345`'s 284.1 MiB peak).
pub(super) fn load_and_release(
    resource: &mut RetrievedResource,
) -> Result<(LopdfDocument, ContentHash), ApplicationError> {
    #[cfg(test)]
    held_buffers::raw_bytes_present(true);
    let hash = content_hash(&resource.bytes);
    let pdf = LopdfDocument::load_mem(&resource.bytes)
        .map_err(|error| ApplicationError::ParseFailed(format!("invalid PDF document: {error}")))?;
    #[cfg(test)]
    held_buffers::tree_present(true);
    #[cfg(test)]
    held_buffers::raw_bytes_present(false);
    drop(std::mem::take(&mut resource.bytes));
    Ok((pdf, hash))
}

/// Test-only record of the large buffers a parse holds before the document is built: the raw PDF
/// bytes, the repair copy of the object tree and the object tree itself. The parse reports what it
/// still holds at the point the document is built, so a change that carries one of them through
/// the section build fails a test instead of silently restoring the peak. Thread-local: tests
/// parse in parallel.
#[cfg(test)]
pub(super) mod held_buffers {
    use std::cell::RefCell;

    #[derive(Default)]
    struct Held {
        raw_bytes: bool,
        raw_bytes_seen: bool,
        repair_copy: bool,
        repair_copy_seen: bool,
        tree: bool,
        at_document_start: Option<(bool, bool, bool)>,
    }

    thread_local! {
        static HELD: RefCell<Held> = RefCell::new(Held::default());
    }

    pub(super) fn raw_bytes_present(present: bool) {
        HELD.with(|held| {
            let mut held = held.borrow_mut();
            held.raw_bytes = present;
            held.raw_bytes_seen |= present;
        });
    }

    pub(super) fn tree_present(present: bool) {
        HELD.with(|held| held.borrow_mut().tree = present);
    }

    pub(super) fn repair_copy_present(present: bool) {
        HELD.with(|held| {
            let mut held = held.borrow_mut();
            held.repair_copy = present;
            held.repair_copy_seen |= present;
        });
    }

    /// Snapshots what the parse still holds at the point it builds the document.
    pub(super) fn document_started() {
        HELD.with(|held| {
            let mut held = held.borrow_mut();
            held.at_document_start = Some((held.raw_bytes, held.repair_copy, held.tree));
        });
    }

    /// Clears the record so one test's parse cannot be read as another's.
    pub(crate) fn reset() {
        HELD.with(|held| *held.borrow_mut() = Held::default());
    }

    /// The raw bytes were held at some point, so the accounting below is wired to this parse.
    pub(crate) fn raw_bytes_were_held() -> bool {
        HELD.with(|held| held.borrow().raw_bytes_seen)
    }

    /// The repair copy was made, so a test that expects it to be released is not vacuous.
    pub(crate) fn repair_copy_was_made() -> bool {
        HELD.with(|held| held.borrow().repair_copy_seen)
    }

    /// `(raw bytes, repair copy, object tree)` still held when the document was built; `None` when
    /// the parse never reached that point.
    pub(crate) fn held_at_document_start() -> Option<(bool, bool, bool)> {
        HELD.with(|held| held.borrow().at_document_start)
    }
}

/// True when the document has almost no text for its page count *and* its pages
/// are dominated by raster images. Either condition alone is not enough.
fn image_only_scan_evidence(
    pdf: &LopdfDocument,
    page_ids: &[(u32, ObjectId)],
    pages: &[PageText],
) -> Option<OcrRequiredDetail> {
    if page_ids.is_empty() {
        return None;
    }
    let characters = pages
        .iter()
        .map(|page| page.text.chars().count())
        .sum::<usize>();
    let chars_per_page = characters as f64 / page_ids.len() as f64;
    if chars_per_page >= OCR_IMAGE_ONLY_MAX_CHARS_PER_PAGE {
        return None;
    }
    let coverage = super::pdf_raster::document_raster_coverage(pdf, page_ids);
    (coverage >= OCR_IMAGE_ONLY_MIN_RASTER_COVERAGE)
        .then_some(OcrRequiredDetail::measured(page_ids.len(), characters))
}

fn pdf_title(pdf: &LopdfDocument) -> Option<String> {
    let info = pdf.trailer.get(b"Info").ok()?;
    let title = match info {
        Object::Reference(id) => pdf.get_dictionary(*id).ok()?.get(b"Title").ok()?,
        Object::Dictionary(dictionary) => dictionary.get(b"Title").ok()?,
        _ => return None,
    };

    decode_text_string(title)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn normalize_toc(entries: &[TocType], max_page: u32) -> Vec<PdfTocEntry> {
    entries
        .iter()
        .filter_map(|entry| {
            let page = u32::try_from(entry.page).ok()?;
            let title = entry.title.trim();
            if page == 0 || page > max_page || title.is_empty() {
                return None;
            }

            Some(PdfTocEntry {
                level: entry.level.clamp(1, 6) as u8,
                title: title.to_string(),
                page,
            })
        })
        .collect()
}

fn infer_numbered_headings(fragments: &[PdfSourceFragment]) -> Option<Vec<PdfHeadingCandidate>> {
    let parsed = fragments
        .iter()
        .filter_map(|fragment| {
            parse_numbered_heading(&fragment.text).map(|(number_path, title)| PdfHeadingCandidate {
                number_path,
                title,
                page: fragment.page,
                global_fragment: fragment.global_fragment,
            })
        })
        .collect::<Vec<_>>();

    let mut accepted = Vec::new();
    let mut expected_top = 1_u32;
    let mut current_top = None;
    let mut expected_child = HashMap::<Vec<u32>, u32>::new();

    for candidate in parsed {
        let top = candidate.number_path[0];
        if candidate.number_path.len() == 1 {
            if top == expected_top && top <= 99 {
                current_top = Some(top);
                expected_top = expected_top.saturating_add(1);
                expected_child
                    .entry(candidate.number_path.clone())
                    .or_insert(1);
                accepted.push(candidate);
            }
            continue;
        }

        if current_top != Some(top) || !has_parent_heading(&accepted, &candidate.number_path) {
            continue;
        }
        let parent = candidate.number_path[..candidate.number_path.len() - 1].to_vec();
        let child = *candidate.number_path.last().unwrap_or(&0);
        let expected = expected_child.entry(parent).or_insert(1);
        if child != *expected {
            continue;
        }
        *expected = (*expected).saturating_add(1);
        expected_child
            .entry(candidate.number_path.clone())
            .or_insert(1);
        accepted.push(candidate);
    }

    let top_level_count = accepted
        .iter()
        .filter(|candidate| candidate.number_path.len() == 1)
        .count();
    let top_level_pages = accepted
        .iter()
        .filter(|candidate| candidate.number_path.len() == 1)
        .map(|candidate| candidate.page)
        .collect::<std::collections::BTreeSet<_>>();
    (top_level_count >= 2 && top_level_pages.len() >= 2).then_some(accepted)
}

/// Splits the page text into its chunks, taking each chunk out of the page instead of copying it:
/// the fragment list owns the strings from here on, so the document's text is not held twice while
/// the headings and the sections are built.
fn source_fragments(pages: &mut [PageText]) -> Vec<PdfSourceFragment> {
    let mut fragments = Vec::new();
    let mut global_fragment = 0_usize;
    for page in pages {
        for text in std::mem::take(&mut page.chunks) {
            fragments.push(PdfSourceFragment {
                page: page.number,
                global_fragment,
                text,
            });
            global_fragment = global_fragment.saturating_add(1);
        }
    }
    fragments
}

fn parse_numbered_heading(fragment: &str) -> Option<(Vec<u32>, String)> {
    let fragment = fragment.trim();
    if fragment.is_empty()
        || fragment.contains('\n')
        || fragment.chars().count() > MAX_INFERRED_HEADING_CHARS
    {
        return None;
    }

    let mut prefix_end = 0_usize;
    for (index, character) in fragment.char_indices() {
        if character.is_ascii_digit() || character == '.' {
            prefix_end = index + character.len_utf8();
        } else {
            break;
        }
    }
    if prefix_end == 0 {
        return None;
    }

    let raw_number = &fragment[..prefix_end];
    let number = raw_number.trim_end_matches('.');
    let title = fragment[prefix_end..]
        .trim_start_matches(|character: char| {
            character.is_whitespace() || matches!(character, '.' | ':' | '-' | '–' | '—')
        })
        .trim();
    if number.is_empty()
        || title.is_empty()
        || title.split_whitespace().count() > MAX_INFERRED_HEADING_WORDS
        || !title.chars().any(char::is_alphabetic)
        || !title.chars().next().is_some_and(char::is_uppercase)
    {
        return None;
    }

    let number_path = number
        .split('.')
        .map(|part| {
            if part.is_empty() || part.len() > 3 || !part.bytes().all(|byte| byte.is_ascii_digit())
            {
                return None;
            }
            let value = part.parse::<u32>().ok()?;
            (value > 0).then_some(value)
        })
        .collect::<Option<Vec<_>>>()?;
    if number_path.is_empty() || number_path.len() > 6 {
        return None;
    }
    Some((number_path, format!("{} {}", number, title)))
}

fn has_parent_heading(accepted: &[PdfHeadingCandidate], path: &[u32]) -> bool {
    if path.len() <= 1 {
        return true;
    }
    let parent = &path[..path.len() - 1];
    accepted
        .iter()
        .rev()
        .any(|candidate| candidate.number_path == parent)
}

fn build_inferred_heading_sections(
    headings: &[PdfHeadingCandidate],
    fragments_source: &[PdfSourceFragment],
) -> (Vec<Section>, Vec<OriginalSourceBinding>) {
    let heading_by_fragment = headings
        .iter()
        .enumerate()
        .map(|(index, heading)| (heading.global_fragment, index))
        .collect::<HashMap<_, _>>();

    let mut fragments = vec![PageFragments::default(); headings.len()];
    let mut preamble = PageFragments::default();
    let mut current_heading = None;
    for fragment in fragments_source {
        if let Some(index) = heading_by_fragment.get(&fragment.global_fragment).copied() {
            current_heading = Some(index);
            continue;
        }
        match current_heading {
            Some(index) => fragments[index].push_line(fragment.page, &fragment.text),
            None => preamble.push_line(fragment.page, &fragment.text),
        }
    }

    let mut nodes = Vec::<SectionNode>::with_capacity(headings.len());
    let mut id_counts = HashMap::<String, usize>::new();
    for (index, heading) in headings.iter().enumerate() {
        let parent = if heading.number_path.len() == 1 {
            None
        } else {
            let parent_path = &heading.number_path[..heading.number_path.len() - 1];
            headings[..index]
                .iter()
                .rposition(|candidate| candidate.number_path == parent_path)
        };
        let mut path = parent
            .map(|parent_index| nodes[parent_index].path.clone())
            .unwrap_or_default();
        path.push(heading.title.clone());
        let base_id = format!(
            "section://{}",
            path.iter()
                .map(|segment| slugify(segment))
                .collect::<Vec<_>>()
                .join("/")
        );
        let count = id_counts.entry(base_id.clone()).or_insert(0);
        *count += 1;
        let id = if *count == 1 {
            base_id
        } else {
            format!("{base_id}-{}", *count)
        };
        nodes.push(SectionNode {
            id: SectionId(id),
            parent,
            title: heading.title.clone(),
            level: heading.number_path.len() as u8,
            start_page: heading.page,
            content: String::new(),
            location: Location::default(),
            path,
        });
    }

    let mut bindings = Vec::new();
    for (index, section_fragments) in fragments.iter().enumerate() {
        let (content, section_bindings, end_page) =
            content_and_bindings_from_fragments(section_fragments, &nodes[index].id);
        bindings.extend(section_bindings);
        nodes[index].content = content;
        nodes[index].location = Location {
            page: Some(nodes[index].start_page),
            chapter: nodes[index].path.first().cloned(),
            section_path: nodes[index].path.clone(),
            native_location: Some(pdf_page_range_location(nodes[index].start_page, end_page)),
            ..Location::default()
        };
    }

    let mut sections = Vec::new();
    let (preamble_content, preamble_bindings, preamble_end_page) =
        content_and_bindings_from_fragments(&preamble, &SectionId("section://preamble".into()));
    if !preamble_content.trim().is_empty() {
        let start_page = preamble.0.first().map(|(page, _)| *page).unwrap_or(1);
        sections.push(Section {
            id: SectionId("section://preamble".into()),
            parent_id: None,
            title: "Preamble".into(),
            level: 1,
            content: preamble_content,
            location: Location {
                page: Some(start_page),
                section_path: vec!["Preamble".into()],
                native_location: Some(pdf_page_range_location(start_page, preamble_end_page)),
                ..Location::default()
            },
            children: Vec::new(),
        });
        bindings.extend(preamble_bindings);
    }
    sections.extend(
        nodes
            .iter()
            .enumerate()
            .filter(|(_, node)| node.parent.is_none())
            .map(|(index, _)| build_section(index, &nodes)),
    );
    (sections, bindings)
}

fn content_and_bindings_from_fragments(
    fragments: &PageFragments,
    owner_section_id: &SectionId,
) -> (String, Vec<OriginalSourceBinding>, u32) {
    let mut content = String::new();
    let mut bindings = Vec::new();
    let mut end_page = fragments.0.first().map(|(page, _)| *page).unwrap_or(1);
    let mut previous: Option<(u32, &str)> = None;
    for (page, fragment) in &fragments.0 {
        let fragment = fragment.trim();
        if fragment.is_empty() {
            continue;
        }
        if !content.is_empty() {
            let separator = match previous {
                Some((previous_page, previous_fragment)) if *page == previous_page + 1 => {
                    page_break_separator(previous_fragment, fragment, open_paragraph_tail(&content))
                }
                _ => "\n\n",
            };
            content.push_str(separator);
        }
        let start = content.chars().count();
        content.push_str(fragment);
        let end = content.chars().count();
        bindings.push(OriginalSourceBinding {
            owner_section_id: owner_section_id.clone(),
            normalized_range: NormalizedTextRange::new(start, end)
                .expect("inferred PDF fragment range must be ordered"),
            target: OriginalSourceTarget::Page { page_number: *page },
        });
        end_page = *page;
        previous = Some((*page, fragment));
    }
    (content, bindings, end_page)
}

fn pdf_page_range_location(start_page: u32, end_page: u32) -> String {
    if end_page > start_page {
        format!("pdf:pages:{start_page}-{end_page}")
    } else {
        format!("pdf:page:{start_page}")
    }
}

/// One section per page, taking each page's text instead of copying it: the page list is dropped
/// right after this, so a copy would be a second full copy of the document's text at the peak.
fn build_page_sections(pages: Vec<PageText>) -> (Vec<Section>, Vec<OriginalSourceBinding>) {
    let mut bindings = Vec::new();
    let sections = pages
        .into_iter()
        .map(|page| {
            let title = format!("Page {}", page.number);
            let id = SectionId(format!("section://page-{}", page.number));
            let content_len = page.text.chars().count();
            if content_len > 0 {
                bindings.push(OriginalSourceBinding {
                    owner_section_id: id.clone(),
                    normalized_range: NormalizedTextRange::new(0, content_len)
                        .expect("page content range must be ordered"),
                    target: OriginalSourceTarget::Page {
                        page_number: page.number,
                    },
                });
            }
            Section {
                id,
                parent_id: None,
                title: title.clone(),
                level: 1,
                content: page.text,
                location: Location {
                    page: Some(page.number),
                    section_path: vec![title],
                    native_location: Some(format!("pdf:page:{}", page.number)),
                    ..Location::default()
                },
                children: vec![],
            }
        })
        .collect();
    (sections, bindings)
}

/// A byte position inside one page's text: where a section starts in document order.
/// Ordering is document order — page first, then the offset inside that page's text.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct TextCut {
    page: u32,
    offset: usize,
}

#[cfg(test)]
fn build_toc_sections(
    entries: &[PdfTocEntry],
    pages: &[PageText],
) -> (Vec<Section>, Vec<OriginalSourceBinding>) {
    build_toc_sections_inner(entries, pages).0
}

/// Sections from the PDF outline (bookmarks).
///
/// An outline entry starts its section at the line on its start page that reads as its
/// heading (`find_heading_cut`), so a page holding three headings is cut three ways instead
/// of being served three times. Entries are cut in outline order and a cut is never placed
/// before the previous one, so every character of the covered page text lands in exactly one
/// section: the first entry starts at the top of its start page (the front matter above its
/// heading stays with it, as before), every later section runs from its own cut to the next
/// entry's cut, and the last runs to the end of the text. The text above a heading on its
/// page therefore belongs to the previous entry in document order, at whatever level, and a
/// parent keeps the text between its own heading and its first child's heading.
///
/// When the heading is not found on the entry's start page the cut falls back to a page
/// boundary: the first page boundary at or after the later of the top of the entry's own
/// start page and the previous section's cut (`fallback_cut`). A fallback cut therefore sits
/// on a page boundary and never goes backwards, so a page is never given to two sections by
/// it; a section can end up empty when the next entry's cut lands on the same boundary, but
/// then the text sits in exactly one neighbour. An entry whose page is already behind the
/// previous cut is out of outline order — its page is long served — so it produces no
/// boundary at all: its section is empty and the previous section runs on to the next cut.
/// The returned count is how many entries took the fallback (the first entry never
/// searches: it keeps its whole start page).
fn build_toc_sections_inner(
    entries: &[PdfTocEntry],
    pages: &[PageText],
) -> ((Vec<Section>, Vec<OriginalSourceBinding>), usize) {
    if entries.is_empty() {
        return ((Vec::new(), Vec::new()), 0);
    }
    let page_map = pages
        .iter()
        .map(|page| (page.number, page))
        .collect::<BTreeMap<_, _>>();
    let mut nodes = Vec::<SectionNode>::with_capacity(entries.len());
    let mut last_at_level: [Option<usize>; 6] = [None; 6];
    let mut id_counts = HashMap::<String, usize>::new();

    for (index, entry) in entries.iter().enumerate() {
        let level_index = usize::from(entry.level - 1);
        let parent = (0..level_index)
            .rev()
            .find_map(|candidate| last_at_level[candidate]);

        for slot in last_at_level.iter_mut().skip(level_index) {
            *slot = None;
        }
        last_at_level[level_index] = Some(index);

        let mut path = parent
            .map(|parent_index| nodes[parent_index].path.clone())
            .unwrap_or_default();
        path.push(entry.title.clone());

        let base_id = format!(
            "section://{}",
            path.iter()
                .map(|segment| slugify(segment))
                .collect::<Vec<_>>()
                .join("/")
        );
        let count = id_counts.entry(base_id.clone()).or_insert(0);
        *count += 1;
        let id = if *count == 1 {
            base_id
        } else {
            format!("{base_id}-{}", *count)
        };

        nodes.push(SectionNode {
            id: SectionId(id),
            parent,
            title: entry.title.clone(),
            level: entry.level,
            start_page: entry.page,
            content: String::new(),
            location: Location::default(),
            path,
        });
    }

    let mut cuts = Vec::<TextCut>::with_capacity(entries.len());
    cuts.push(TextCut {
        page: entries[0].page,
        offset: 0,
    });
    // A suppressed entry produced no boundary: it is an out-of-order outline entry whose
    // claimed page is behind the previous cut, so its section stays empty and the previous
    // section runs on to the next cut instead of the entry dragging its section's text
    // pages backwards or forwards.
    let mut suppressed = vec![false; entries.len()];
    let mut fallbacks = 0_usize;
    for index in 1..entries.len() {
        let entry = &entries[index];
        let previous = cuts[index - 1];
        suppressed[index] = entry.page < previous.page;
        let cut = if suppressed[index] {
            previous
        } else {
            let title_key = heading_key(&entry.title);
            page_map
                .get(&entry.page)
                .and_then(|page| {
                    let min_offset = if previous.page == entry.page {
                        previous.offset
                    } else {
                        0
                    };
                    find_heading_cut(page, &title_key, min_offset)
                })
                .map(|offset| TextCut {
                    page: entry.page,
                    offset,
                })
                .unwrap_or_else(|| {
                    fallbacks += 1;
                    fallback_cut(entry.page, previous)
                })
        };
        cuts.push(cut);
    }

    let mut bindings = Vec::new();
    for index in 0..nodes.len() {
        let start = cuts[index];
        // The next cut that is a boundary ends this section; suppressed entries are passed
        // over so the text they would have claimed stays with this section.
        let end = cuts
            .iter()
            .copied()
            .zip(suppressed.iter().copied())
            .skip(index + 1)
            .find(|(_, is_suppressed)| !is_suppressed)
            .map(|(cut, _)| cut)
            .unwrap_or(TextCut {
                page: u32::MAX,
                offset: 0,
            });
        let mut content = String::new();
        let mut first_page = None;
        let mut last_page = None;
        let mut previous_piece: Option<(u32, &str)> = None;
        for page in pages {
            if suppressed[index] || page.number < start.page || page.number > end.page {
                continue;
            }
            let slice_start = if page.number == start.page {
                start.offset
            } else {
                0
            };
            let slice_end = if page.number == end.page {
                end.offset
            } else {
                page.text.len()
            };
            let Some(piece) = page.text.get(slice_start..slice_end) else {
                continue;
            };
            if piece.is_empty() {
                continue;
            }
            first_page = first_page.or(Some(page.number));
            last_page = Some(page.number);
            if !content.is_empty() {
                // A real page break is the one place a sentence can continue: the piece ends
                // its page, the next piece starts the next page, and the two are consecutive.
                // A mid-page cut (a heading boundary) keeps the blank line it always had.
                // Chained joins are not banned outright: the rehearsal in
                // `join_keeps_paragraphs_eligible` refuses any merge that would manufacture a
                // coarse paragraph, which is exactly the failure mode a ban would guard -
                // while a clean long sentence may legitimately span three pages.
                let separator = match previous_piece {
                    Some((previous_page, previous_text)) if page.number == previous_page + 1 => {
                        page_break_separator(
                            previous_text.trim_end(),
                            piece.trim_start(),
                            open_paragraph_tail(&content),
                        )
                    }
                    _ => "\n\n",
                };
                if separator == "\n" {
                    // The join only holds when the pieces' own edge whitespace does not
                    // re-open the paragraph it was meant to continue: a page whose text
                    // starts with a whitespace-only line (`" \n"` — an extraction artifact
                    // of indented first lines) would put a blank line right after the join's
                    // newline, and trailing whitespace before it would do the same, splitting
                    // the paragraph exactly where the join meant to keep it together. The
                    // piece is trimmed at the push below; the accumulated content here.
                    // Trimming the edge whitespace of a joined piece is what the inferred
                    // builder has always done with its fragments.
                    let trimmed = content.trim_end().len();
                    content.truncate(trimmed);
                }
                content.push_str(separator);
            }
            let range_start = content.chars().count();
            let piece = if content.ends_with('\n') && !content.ends_with("\n\n") {
                piece.trim_start()
            } else {
                piece
            };
            content.push_str(piece);
            let range_end = content.chars().count();
            bindings.push(OriginalSourceBinding {
                owner_section_id: nodes[index].id.clone(),
                normalized_range: NormalizedTextRange::new(range_start, range_end)
                    .expect("section slice range must be ordered"),
                target: OriginalSourceTarget::Page {
                    page_number: page.number,
                },
            });
            previous_piece = Some((page.number, piece));
        }
        let native_location = match (first_page, last_page) {
            (Some(first), Some(last)) => pdf_page_range_location(first, last),
            _ => format!("pdf:page:{}", nodes[index].start_page),
        };

        nodes[index].content = content;
        nodes[index].location = Location {
            page: Some(nodes[index].start_page),
            chapter: nodes[index].path.first().cloned(),
            section_path: nodes[index].path.clone(),
            native_location: Some(native_location),
            ..Location::default()
        };
    }

    let sections = nodes
        .iter()
        .enumerate()
        .filter(|(_, node)| node.parent.is_none())
        .map(|(index, _)| build_section(index, &nodes))
        .collect();
    ((sections, bindings), fallbacks)
}

/// The most chunks a heading can span (`find_heading_cut`): small caps arrive as one short
/// run per capital group — `R EFLECT S UMM` is four pieces — so a heading is a short run of
/// consecutive pieces, not necessarily a single one.
const MAX_HEADING_CHUNKS: usize = 16;

/// The page boundary a not-found entry's section starts at: the first boundary at or after
/// the later of the top of the entry's own page and the previous cut. A previous cut sitting
/// at a page top leaves that same boundary available — the previous section may then end up
/// empty — while a previous cut inside a page owns the rest of that page, so the fallback
/// moves one page boundary later (the only case where a section may start a page after its
/// entry's page). An entry whose page is already behind the previous cut is out of outline
/// order; it is suppressed in `build_toc_sections_inner` and never reaches this function.
fn fallback_cut(entry_page: u32, previous: TextCut) -> TextCut {
    let page = if previous.offset == 0 {
        entry_page
    } else {
        entry_page.max(previous.page.saturating_add(1))
    };
    TextCut { page, offset: 0 }
}

/// The byte offset where the section's heading starts on its page: the first candidate
/// starting at or after `min_offset` that `heading_key_matches`. Candidates are the page's
/// own text pieces — every `\n` line plus every run of up to `MAX_HEADING_CHUNKS` consecutive
/// chunks — because the backend may glue a heading to body text on one extracted line while
/// still emitting it as its own chunk. A mention of the title inside a longer piece, such as
/// "see Related Work" inside a paragraph, is never a candidate: the heading must be the whole
/// piece.
fn find_heading_cut(page: &PageText, title_key: &str, min_offset: usize) -> Option<usize> {
    let text = page.text.as_str();
    let mut best: Option<usize> = None;

    let mut line_start = 0_usize;
    for line in text.split('\n') {
        if line_start >= min_offset
            && starts_like_heading(line)
            && heading_key_matches(&heading_key(line), title_key)
        {
            best = Some(line_start);
            break;
        }
        line_start += line.len() + 1;
    }

    // Each chunk is the trim of its piece of the page text, so it occurs exactly once at or
    // after the previous chunk: a sequential scan recovers its byte offset. Folding every
    // chunk once also lets a run key be the concatenation of its chunks' keys — a `match`
    // run is built only where the first chunk can still start `numbering + title`, and the
    // scan ends at the earliest match found.
    let chunk_keys = page
        .chunks
        .iter()
        .map(|chunk| heading_key(chunk))
        .collect::<Vec<_>>();
    let mut chunk_starts = Vec::with_capacity(page.chunks.len());
    let mut cursor = 0_usize;
    for chunk in &page.chunks {
        let Some(relative) = text[cursor..].find(chunk.as_str()) else {
            break;
        };
        chunk_starts.push(cursor + relative);
        cursor += relative + chunk.len();
    }
    for (index, &start) in chunk_starts.iter().enumerate() {
        if start < min_offset {
            continue;
        }
        if best.is_some_and(|current| start >= current) {
            break;
        }
        let first = &chunk_keys[index];
        if !(starts_like_heading(&page.chunks[index])
            && (title_key.starts_with(first.as_str())
                || is_numbering_prefix(first)
                || numbering_title_span(first, title_key)))
        {
            continue;
        }
        let mut run = String::new();
        for (inner, chunk) in page.chunks.iter().enumerate().skip(index) {
            run.push_str(&chunk_keys[inner]);
            let run_end = chunk_starts[inner] + chunk.len();
            if run.len() > title_key.len() + MAX_NUMBERING_CHARS {
                break;
            }
            // A mention styled into its own chunks ("...and extractive summarization model...")
            // also matches a whole run, but the sentence continues with a lowercase word; a
            // real heading is followed by a new sentence, a list item or the page end.
            if !text[run_end..]
                .chars()
                .find(|character| !character.is_whitespace())
                .is_some_and(|character| character.is_lowercase())
                && heading_key_matches(&run, title_key)
            {
                best = Some(start);
            }
            if inner - index + 1 >= MAX_HEADING_CHUNKS {
                break;
            }
        }
    }
    best
}

/// Whether `text` can begin a heading line or chunk run: a real heading opens with an
/// uppercase letter, a digit or a roman numeral — never a lowercase word. The lowercase
/// `rerandomization` on its own line is a mention of the title inside running text, and
/// the `n` of `2^n.` glued onto `n . B Numerical Computation` is the tail of an equation,
/// not numbering; cutting at either would steal the previous section's running text. A
/// lowercase roman numeral (`iv. methods`) still heads a section.
fn starts_like_heading(text: &str) -> bool {
    let trimmed = text.trim_start();
    let Some(first) = trimmed.chars().next() else {
        return false;
    };
    if !first.is_lowercase() {
        return true;
    }
    let token = trimmed.split_whitespace().next().unwrap_or_default();
    let stem = token.trim_end_matches(['.', ':', ')']);
    stem.len() >= 2 && stem.bytes().all(|byte| b"ivxlcdm".contains(&byte))
}

/// The key a line and an outline title compare by: NFKC (so a ligature equals its letters),
/// the same dash/quote fold the reference probes apply, every whitespace character dropped
/// and case folded — so arXiv's small caps, extracted as `R EFLECT S UMM`, match `Reflect
/// Summ`, and an extracted `BART’s` matches the outline's `BART's`.
fn heading_key(text: &str) -> String {
    text.nfkc()
        .map(|character| match character {
            '\u{2010}'..='\u{2014}' | '\u{2212}' => '-',
            '\u{00AD}' | '\u{200B}' => ' ',
            '\u{2018}' | '\u{2019}' => '\'',
            '\u{201C}' | '\u{201D}' => '"',
            other => other,
        })
        .filter(|character| !character.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect()
}

/// The longest leading token `heading_key_matches` drops as numbering: `appendix` plus a
/// short label is the longest form below.
const MAX_NUMBERING_CHARS: usize = 24;

/// Whether `key` (a `heading_key` result, so case and whitespace are already folded) is
/// exactly the outline title — exactly enough that a body-text mention of the title inside a
/// longer piece cannot match — or the title preceded only by a numbering token.
fn heading_key_matches(key: &str, title_key: &str) -> bool {
    if key == title_key {
        return true;
    }
    for (index, _) in key.char_indices().take(MAX_NUMBERING_CHARS + 1) {
        if index == 0 || !is_numbering_prefix(&key[..index]) {
            continue;
        }
        let remainder = key[index..].trim_start_matches(['.', ':', '-', '–', '—']);
        if remainder == title_key {
            return true;
        }
    }
    false
}

/// Whether `first`, the folded key of a run's first chunk, can begin `numbering + title`
/// across the numbering/title split: some prefix of it is numbering and the rest is the
/// start of the title. Lets `find_heading_cut` skip runs whose first chunk is plain body
/// text without making a glued numbering-plus-title chunk (`3.1.Dataset`) invisible.
fn numbering_title_span(first: &str, title_key: &str) -> bool {
    first
        .char_indices()
        .take(MAX_NUMBERING_CHARS + 1)
        .skip(1)
        .any(|(index, _)| {
            is_numbering_prefix(&first[..index])
                && title_key
                    .starts_with(first[index..].trim_start_matches(['.', ':', '-', '–', '—']))
        })
}

/// Whether `prefix`, a whitespace- and case-folded leading token of a line, is outline
/// numbering rather than title text: digits and dots (`3`, `3.`, `3.1`, `3.1.2.`), a
/// letter-led segment path (`A`, `A.`, `A.2`, `B.1.3`), a roman numeral (`iv`, `IV.`,
/// `xii`), or `appendix` with an optional label (`appendix`, `appendixa`, `appendixb.2`).
fn is_numbering_prefix(prefix: &str) -> bool {
    let stripped = prefix.trim_end_matches(['.', ':']);
    if stripped.is_empty() {
        return false;
    }
    if stripped
        .bytes()
        .all(|byte| byte.is_ascii_digit() || byte == b'.')
        && stripped.bytes().any(|byte| byte.is_ascii_digit())
        && !stripped.starts_with('.')
        && !stripped.contains("..")
    {
        return true;
    }
    if stripped.len() >= 2 && stripped.bytes().all(|byte| b"ivxlcdm".contains(&byte)) {
        return true;
    }
    if let Some(rest) = stripped.strip_prefix("appendix") {
        return rest.is_empty()
            || rest.split('.').all(|part| {
                !part.is_empty()
                    && part.len() <= 3
                    && part.bytes().all(|b| b.is_ascii_alphanumeric())
            });
    }
    let mut chars = stripped.chars();
    if chars
        .next()
        .is_some_and(|character| character.is_ascii_alphabetic())
    {
        let rest = chars.as_str();
        if rest.is_empty() {
            return true;
        }
        if let Some(path) = rest.strip_prefix('.') {
            // Every segment is short: a number (`A.2`, `B.1.3`) or a short letter token
            // (`A.b`, `A.iv`) — never a word, so `c.evaluationmetricsc.1` is not a path.
            return path.split('.').all(|part| {
                !part.is_empty()
                    && (part.bytes().all(|byte| byte.is_ascii_digit())
                        || (part.len() <= 2 && part.bytes().all(|byte| byte.is_ascii_alphabetic())))
            });
        }
    }
    false
}

fn build_section(index: usize, nodes: &[SectionNode]) -> Section {
    let node = &nodes[index];
    let children = nodes
        .iter()
        .enumerate()
        .filter(|(_, candidate)| candidate.parent == Some(index))
        .map(|(child_index, _)| build_section(child_index, nodes))
        .collect();

    Section {
        id: node.id.clone(),
        parent_id: node.parent.map(|parent| nodes[parent].id.clone()),
        title: node.title.clone(),
        level: node.level,
        content: node.content.clone(),
        location: node.location.clone(),
        children,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lopdf::content::{Content, Operation};
    use lopdf::{Dictionary, ObjectId, Stream, StringFormat, dictionary};

    fn page_texts(document: &LopdfDocument) -> Vec<PageText> {
        let pages = document.get_pages().keys().copied().collect::<Vec<_>>();
        let (texts, errors) = extract_page_texts(document, &pages);
        assert!(
            errors.is_empty(),
            "unexpected extraction errors: {errors:?}"
        );
        texts
    }

    fn old_page_texts(document: &LopdfDocument) -> Vec<PageText> {
        let pages = document.get_pages().keys().copied().collect::<Vec<_>>();
        let (texts, errors) = extract_page_texts_raw(document, &pages);
        assert!(
            errors.is_empty(),
            "unexpected extraction errors: {errors:?}"
        );
        texts
    }

    fn byte_text_operations(font: &str, bytes: &[u8]) -> Vec<Operation> {
        vec![
            Operation::new("BT", vec![]),
            Operation::new("Tf", vec![font.into(), 12.into()]),
            Operation::new("Td", vec![72.into(), 720.into()]),
            Operation::new(
                "Tj",
                vec![Object::String(bytes.to_vec(), StringFormat::Literal)],
            ),
            Operation::new("ET", vec![]),
        ]
    }

    fn cjk_font(document: &mut LopdfDocument) -> ObjectId {
        document.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "IMFCTT1",
            "Encoding" => dictionary! {
                "Type" => "Encoding",
                "Differences" => vec![
                    Object::Integer(65),
                    Object::Name(b"uni4E2D".to_vec()),
                    Object::Name(b"uni6587".to_vec()),
                ],
            },
        })
    }

    fn form(
        document: &mut LopdfDocument,
        resources: Dictionary,
        matrix: Option<Vec<Object>>,
        operations: Vec<Operation>,
    ) -> ObjectId {
        let mut dictionary = dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "BBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
            "Resources" => Object::Dictionary(resources),
        };
        if let Some(matrix) = matrix {
            dictionary.set("Matrix", Object::Array(matrix));
        }
        document.add_object(Stream::new(
            dictionary,
            Content { operations }
                .encode()
                .expect("form content encodes"),
        ))
    }

    fn add_page(document: &mut LopdfDocument, operations: Vec<Operation>, resources: Dictionary) {
        let pages_id = document.new_object_id();
        let content_id = document.add_object(Stream::new(
            Dictionary::new(),
            Content { operations }
                .encode()
                .expect("page content encodes"),
        ));
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
            "Resources" => Object::Dictionary(resources),
            "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
        });
        document.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1_i64,
            }),
        );
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        document.trailer.set("Root", catalog_id);
    }

    #[test]
    fn text_inside_a_form_xobject_is_extracted() {
        let mut document = LopdfDocument::with_version("1.5");
        let font_id = cjk_font(&mut document);
        let form_id = form(
            &mut document,
            dictionary! { "Font" => dictionary! { "FX" => font_id } },
            Some(vec![
                1.into(),
                0.into(),
                0.into(),
                1.into(),
                10.into(),
                20.into(),
            ]),
            byte_text_operations("FX", &[65]),
        );
        add_page(
            &mut document,
            vec![
                Operation::new("q", vec![]),
                Operation::new("Do", vec![Object::Name(b"Fm1".to_vec())]),
                Operation::new("Q", vec![]),
            ],
            dictionary! { "XObject" => dictionary! { "Fm1" => form_id } },
        );

        assert_eq!(page_texts(&document)[0].text, "中");
        assert!(old_page_texts(&document)[0].text.is_empty());
    }

    #[test]
    fn form_text_order_follows_the_content_stream() {
        let mut document = LopdfDocument::with_version("1.5");
        let font_id = cjk_font(&mut document);
        let first = form(
            &mut document,
            dictionary! { "Font" => dictionary! { "F1" => font_id } },
            None,
            byte_text_operations("F1", &[65]),
        );
        let second = form(
            &mut document,
            dictionary! { "Font" => dictionary! { "F1" => font_id } },
            None,
            byte_text_operations("F1", &[66]),
        );
        add_page(
            &mut document,
            vec![
                Operation::new("Do", vec![Object::Name(b"Fm1".to_vec())]),
                Operation::new("Do", vec![Object::Name(b"Fm2".to_vec())]),
            ],
            dictionary! {
                "XObject" => dictionary! { "Fm1" => first, "Fm2" => second },
            },
        );

        assert_eq!(page_texts(&document)[0].text, "中\n文");
    }

    #[test]
    fn nested_form_xobjects_are_extracted_once() {
        let mut document = LopdfDocument::with_version("1.5");
        let font_id = cjk_font(&mut document);
        let inner = form(
            &mut document,
            dictionary! { "Font" => dictionary! { "F1" => font_id } },
            None,
            byte_text_operations("F1", &[65]),
        );
        let outer = form(
            &mut document,
            dictionary! { "XObject" => dictionary! { "Inner" => inner } },
            None,
            vec![Operation::new("Do", vec![Object::Name(b"Inner".to_vec())])],
        );
        add_page(
            &mut document,
            vec![Operation::new("Do", vec![Object::Name(b"Outer".to_vec())])],
            dictionary! { "XObject" => dictionary! { "Outer" => outer } },
        );

        assert_eq!(page_texts(&document)[0].text, "中");
    }

    #[test]
    fn cyclic_form_xobject_terminates_and_keeps_its_text() {
        let mut document = LopdfDocument::with_version("1.5");
        let font_id = cjk_font(&mut document);
        let form_id = document.new_object_id();
        let mut operations = byte_text_operations("F1", &[65]);
        operations.push(Operation::new("Do", vec![Object::Name(b"Self".to_vec())]));
        document.set_object(
            form_id,
            Stream::new(
                dictionary! {
                    "Type" => "XObject",
                    "Subtype" => "Form",
                    "BBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
                    "Resources" => dictionary! { "Font" => dictionary! { "F1" => font_id } },
                },
                Content { operations }
                    .encode()
                    .expect("form content encodes"),
            ),
        );
        add_page(
            &mut document,
            vec![Operation::new("Do", vec![Object::Name(b"Self".to_vec())])],
            dictionary! { "XObject" => dictionary! { "Self" => form_id } },
        );

        assert_eq!(page_texts(&document)[0].text, "中");
    }

    #[test]
    fn an_image_only_xobject_leaves_the_extraction_unchanged() {
        let mut document = LopdfDocument::with_version("1.5");
        let form_id = form(
            &mut document,
            Dictionary::new(),
            None,
            vec![Operation::new("q", vec![]), Operation::new("Q", vec![])],
        );
        add_page(
            &mut document,
            vec![Operation::new("Do", vec![Object::Name(b"Fm1".to_vec())])],
            dictionary! { "XObject" => dictionary! { "Fm1" => form_id } },
        );

        assert_eq!(page_texts(&document), old_page_texts(&document));
    }

    #[test]
    fn uni_differences_font_without_to_unicode_is_decoded() {
        let mut document = LopdfDocument::with_version("1.5");
        let font_id = document.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "IMFCTT1",
            "Encoding" => dictionary! {
                "Type" => "Encoding",
                "Differences" => vec![
                    Object::Integer(65),
                    Object::Name(b"uni4E2D".to_vec()),
                    Object::Name(b"uni6587".to_vec()),
                ],
            },
        });
        add_page(
            &mut document,
            byte_text_operations("F1", &[65, 66]),
            dictionary! { "Font" => dictionary! { "F1" => font_id } },
        );

        assert_eq!(page_texts(&document)[0].text, "中文");
    }

    #[test]
    fn uni_differences_font_with_to_unicode_keeps_it() {
        let mut document = LopdfDocument::with_version("1.5");
        let to_unicode = b"/CIDInit /ProcSet findresource begin\n\
            12 dict begin\n\
            begincmap\n\
            /CMapName /Adobe-Identity-UCS def\n\
            /CMapType 2 def\n\
            1 begincodespacerange\n\
            <00> <FF>\n\
            endcodespacerange\n\
            2 beginbfchar\n\
            <41> <4E2D>\n\
            <42> <6587>\n\
            endbfchar\n\
            endcmap\n\
            CMapName currentdict /CMap defineresource pop\n\
            end\n\
            end\n";
        let to_unicode_id =
            document.add_object(Stream::new(Dictionary::new(), to_unicode.to_vec()));
        let font_id = document.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "IMFCTT1",
            "Encoding" => dictionary! {
                "Type" => "Encoding",
                "Differences" => vec![
                    Object::Integer(65),
                    Object::Name(b"uni4E2D".to_vec()),
                    Object::Name(b"uni6587".to_vec()),
                ],
            },
            "ToUnicode" => to_unicode_id,
        });
        add_page(
            &mut document,
            byte_text_operations("F1", &[65, 66]),
            dictionary! { "Font" => dictionary! { "F1" => font_id } },
        );

        assert_eq!(page_texts(&document)[0].text, "中文");
    }

    #[test]
    fn type0_form_font_with_to_unicode_is_extracted() {
        let mut document = LopdfDocument::with_version("1.5");
        let to_unicode = b"/CIDInit /ProcSet findresource begin\n\
            12 dict begin\n\
            begincmap\n\
            /CMapName /Adobe-Identity-UCS def\n\
            /CMapType 2 def\n\
            1 begincodespacerange\n\
            <0000> <FFFF>\n\
            endcodespacerange\n\
            4 beginbfchar\n\
            <0001> <4E2D>\n\
            <0002> <6587>\n\
            <0003> <5B57>\n\
            <0004> <7B26>\n\
            endbfchar\n\
            endcmap\n\
            CMapName currentdict /CMap defineresource pop\n\
            end\n\
            end\n";
        let to_unicode_id =
            document.add_object(Stream::new(Dictionary::new(), to_unicode.to_vec()));
        let font_id = document.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type0",
            "BaseFont" => "TestCJK",
            "Encoding" => "Identity-H",
            "ToUnicode" => to_unicode_id,
        });
        let form_id = form(
            &mut document,
            dictionary! { "Font" => dictionary! { "F1" => font_id } },
            None,
            byte_text_operations("F1", &[0, 1, 0, 2, 0, 3, 0, 4]),
        );
        add_page(
            &mut document,
            vec![Operation::new("Do", vec![Object::Name(b"Fm1".to_vec())])],
            dictionary! { "XObject" => dictionary! { "Fm1" => form_id } },
        );

        assert_eq!(page_texts(&document)[0].text, "中文字符");
    }

    #[test]
    fn adobe_glyph_names_keep_their_old_decoding() {
        let mut document = LopdfDocument::with_version("1.5");
        let font_id = document.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
            "Encoding" => dictionary! {
                "Type" => "Encoding",
                "Differences" => vec![
                    Object::Integer(65),
                    Object::Name(b"A".to_vec()),
                    Object::Name(b"B".to_vec()),
                ],
            },
        });
        add_page(
            &mut document,
            byte_text_operations("F1", &[65, 66]),
            dictionary! { "Font" => dictionary! { "F1" => font_id } },
        );

        assert_eq!(page_texts(&document)[0].text, "AB");
    }

    #[test]
    fn real_valued_tj_word_gaps_are_extracted_as_spaces() {
        let mut document = LopdfDocument::with_version("1.5");
        let font_id = document.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        });
        let string = |text: &str| Object::String(text.as_bytes().to_vec(), StringFormat::Literal);
        add_page(
            &mut document,
            vec![
                Operation::new("BT", vec![]),
                Operation::new("Tf", vec!["F1".into(), 12.into()]),
                Operation::new("Td", vec![72.into(), 720.into()]),
                Operation::new(
                    "TJ",
                    vec![Object::Array(vec![
                        string("economic"),
                        Object::Real(-314.006),
                        string("and"),
                        Object::Real(-314.006),
                        string("financial"),
                        Object::Real(-431.996),
                        string("systems."),
                        Object::Real(-431.996),
                        string("W"),
                        Object::Real(81.998),
                        string("e"),
                        Object::Real(-313.997),
                        string("explore"),
                    ])],
                ),
                Operation::new("ET", vec![]),
            ],
            dictionary! { "Font" => dictionary! { "F1" => font_id } },
        );

        assert_eq!(
            page_texts(&document)[0].text,
            "economic and financial systems. We explore"
        );
    }

    #[test]
    fn fixtures_without_the_two_features_keep_their_old_extraction() {
        let directory =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/scanned_pdf/pdf");
        let mut checked = 0;
        for entry in std::fs::read_dir(&directory).expect("fixture directory") {
            let entry = entry.expect("fixture entry");
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("pdf") {
                continue;
            }
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            let bytes = std::fs::read(&path).expect("fixture bytes");
            let document = LopdfDocument::load_mem(&bytes).expect("fixture loads");
            let old = old_page_texts(&document);
            let new = page_texts(&document);
            assert_eq!(old, new, "fixture {name} changed");
            checked += 1;
        }
        assert!(checked >= 15, "expected 15 unchanged fixtures");
    }

    fn collect_pdf_paths(directory: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        let Ok(entries) = std::fs::read_dir(directory) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                collect_pdf_paths(&path, out);
            } else if path.extension().and_then(|ext| ext.to_str()) == Some("pdf") {
                out.push(path);
            }
        }
    }

    fn measurement_resource(path: &std::path::Path) -> RetrievedResource {
        let source = crate::domain::DocumentSource(format!("file://{}", path.display()));
        RetrievedResource {
            source: source.clone(),
            final_source: source,
            media_type: crate::domain::MediaType("application/pdf".into()),
            bytes: std::fs::read(path).expect("fixture bytes"),
            etag: None,
            last_modified: None,
            metadata: Default::default(),
        }
    }

    /// PDF-4a Step 1: the outcome, text and raster coverage of every PDF fixture
    /// and, through `PDF4A_MEASURE_DIR`, the generated parity PDFs. This is the
    /// "today" table for the design note; it changes no behaviour.
    #[test]
    #[ignore = "pdf4a measurement: run explicitly with --ignored --nocapture"]
    fn pdf4a_measurement_table() {
        let mut paths = Vec::new();
        collect_pdf_paths(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures"),
            &mut paths,
        );
        if let Ok(extra) = std::env::var("PDF4A_MEASURE_DIR") {
            collect_pdf_paths(std::path::Path::new(&extra), &mut paths);
        }
        paths.sort();
        println!("| input | outcome | pages | chars | chars/page | sections | raster coverage |");
        println!("|---|---|---:|---:|---:|---:|---:|");
        for path in &paths {
            let resource = measurement_resource(path);
            let label = path
                .strip_prefix(env!("CARGO_MANIFEST_DIR"))
                .unwrap_or(path)
                .display();
            let pdf = LopdfDocument::load_mem(&resource.bytes).expect("fixture loads");
            let page_ids = pdf.get_pages().into_iter().collect::<Vec<_>>();
            let page_numbers = page_ids
                .iter()
                .map(|(number, _)| *number)
                .collect::<Vec<_>>();
            let prepared = crate::parsing::pdf_text_repair::prepare_text_extraction(&pdf);
            let (pages, _) =
                extract_page_texts_raw(prepared.as_ref().unwrap_or(&pdf), &page_numbers);
            let chars: usize = pages.iter().map(|page| page.text.chars().count()).sum();
            let coverage = crate::parsing::pdf_raster::document_raster_coverage(&pdf, &page_ids);
            let pages = page_ids.len();
            let (outcome, sections) = match PdfParser.parse_sync(resource) {
                Ok(document) => ("ok".to_string(), document.section_count().to_string()),
                Err(ApplicationError::OcrRequired(_)) => {
                    ("ocr_required".to_string(), "-".to_string())
                }
                Err(ApplicationError::ParseFailed(_)) => {
                    ("unreadable".to_string(), "-".to_string())
                }
                Err(error) => (format!("parse_failed: {error}"), "-".to_string()),
            };
            println!(
                "| {} | {} | {} | {} | {:.1} | {} | {:.3} |",
                label,
                outcome,
                pages,
                chars,
                chars as f64 / pages.max(1) as f64,
                sections,
                coverage
            );
        }
    }

    fn build_pdf(
        mut document: LopdfDocument,
        pages: Vec<(Vec<Operation>, Dictionary)>,
    ) -> LopdfDocument {
        let pages_id = document.new_object_id();
        let mut kids = Vec::new();
        for (operations, resources) in pages {
            let content_id = document.add_object(Stream::new(
                Dictionary::new(),
                Content { operations }
                    .encode()
                    .expect("page content encodes"),
            ));
            let page_id = document.add_object(dictionary! {
                "Type" => "Page",
                "Parent" => pages_id,
                "Contents" => content_id,
                "Resources" => Object::Dictionary(resources),
                "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
            });
            kids.push(Object::Reference(page_id));
        }
        let count = kids.len() as i64;
        document.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => kids,
                "Count" => count,
            }),
        );
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        document.trailer.set("Root", catalog_id);
        document
    }

    fn image_xobject(document: &mut LopdfDocument) -> ObjectId {
        document.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 1_i64,
                "Height" => 1_i64,
                "ColorSpace" => "DeviceGray",
                "BitsPerComponent" => 8_i64,
            },
            vec![0_u8],
        ))
    }

    fn image_page_operations() -> Vec<Operation> {
        vec![
            Operation::new("q", vec![]),
            Operation::new(
                "cm",
                vec![
                    595.into(),
                    0.into(),
                    0.into(),
                    842.into(),
                    0.into(),
                    0.into(),
                ],
            ),
            Operation::new("Do", vec![Object::Name(b"Im1".to_vec())]),
            Operation::new("Q", vec![]),
        ]
    }

    fn text_resources(document: &mut LopdfDocument) -> Dictionary {
        // A `Differences` name is what lopdf actually decodes; a bare Helvetica
        // with no encoding extracts nothing.
        let font_id = document.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
            "Encoding" => dictionary! {
                "Type" => "Encoding",
                "Differences" => vec![Object::Integer(65), Object::Name(b"A".to_vec())],
            },
        });
        dictionary! { "Font" => dictionary! { "F1" => font_id } }
    }

    fn parse_bytes(bytes: Vec<u8>) -> Result<Document, ApplicationError> {
        let source = crate::domain::DocumentSource("file:///synthetic.pdf".into());
        PdfParser.parse_sync(RetrievedResource {
            source: source.clone(),
            final_source: source,
            media_type: crate::domain::MediaType("application/pdf".into()),
            bytes,
            etag: None,
            last_modified: None,
            metadata: Default::default(),
        })
    }

    #[test]
    fn an_image_only_page_without_a_text_layer_reports_ocr_required() {
        let mut document = LopdfDocument::with_version("1.5");
        let image = image_xobject(&mut document);
        let mut document = build_pdf(
            document,
            vec![(
                image_page_operations(),
                dictionary! { "XObject" => dictionary! { "Im1" => image } },
            )],
        );
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).expect("pdf saves");

        let error = parse_bytes(bytes).expect_err("an image-only page must not open");
        assert!(matches!(error, ApplicationError::OcrRequired(_)));
        assert!(
            error.to_string().contains("(1 page, 0 characters)"),
            "{error}"
        );
    }

    #[test]
    fn an_image_only_page_with_a_watermark_reports_ocr_required() {
        let mut document = LopdfDocument::with_version("1.5");
        let image = image_xobject(&mut document);
        let mut resources = text_resources(&mut document);
        resources.set("XObject", dictionary! { "Im1" => image });
        let mut operations = image_page_operations();
        operations.extend(byte_text_operations("F1", &[65_u8; 9]));
        let mut document = build_pdf(document, vec![(operations, resources)]);
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).expect("pdf saves");

        let error = parse_bytes(bytes).expect_err("a watermarked scan must not open");
        assert!(matches!(error, ApplicationError::OcrRequired(_)));
        assert!(
            error.to_string().contains("(1 page, 9 characters)"),
            "{error}"
        );
    }

    #[test]
    fn a_text_pdf_with_one_image_page_stays_ok() {
        let mut document = LopdfDocument::with_version("1.5");
        let image = image_xobject(&mut document);
        let mut pages = Vec::new();
        for _ in 0..9 {
            let resources = text_resources(&mut document);
            pages.push((byte_text_operations("F1", &[65_u8; 60]), resources));
        }
        pages.push((
            image_page_operations(),
            dictionary! { "XObject" => dictionary! { "Im1" => image } },
        ));
        let mut document = build_pdf(document, pages);
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).expect("pdf saves");

        let parsed = parse_bytes(bytes).expect("a text PDF with one image page stays ok");
        assert_eq!(
            parsed.metadata.get("pdf_page_count").map(String::as_str),
            Some("10")
        );
    }

    #[test]
    fn a_one_page_text_pdf_with_thirty_characters_stays_ok() {
        let mut document = LopdfDocument::with_version("1.5");
        let resources = text_resources(&mut document);
        let mut document = build_pdf(
            document,
            vec![(byte_text_operations("F1", &[65_u8; 30]), resources)],
        );
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).expect("pdf saves");

        let parsed = parse_bytes(bytes).expect("thirty characters are still a text layer");
        assert_eq!(
            parsed.metadata.get("pdf_page_count").map(String::as_str),
            Some("1")
        );
    }

    /// PDF-2c: the raw bytes and the repair copy are released as soon as the pages are read, not
    /// at the end of the parse. A counter on the buffers the parse holds, not a timing test: the
    /// parse records what it still held at the point it builds the document.
    #[test]
    fn the_parse_releases_the_raw_bytes_and_the_repair_copy_before_building_the_document() {
        // A CJK form XObject needs the repair copy, so both buffers are real in this fixture.
        let mut document = LopdfDocument::with_version("1.5");
        let font_id = cjk_font(&mut document);
        let form_id = form(
            &mut document,
            dictionary! { "Font" => dictionary! { "FX" => font_id } },
            None,
            byte_text_operations("FX", &[65]),
        );
        add_page(
            &mut document,
            vec![Operation::new("Do", vec![Object::Name(b"Fm1".to_vec())])],
            dictionary! { "XObject" => dictionary! { "Fm1" => form_id } },
        );
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).expect("pdf saves");

        held_buffers::reset();
        let parsed = parse_bytes(bytes).expect("the repaired form text parses");
        assert_eq!(parsed.section_count(), 1);

        assert!(
            held_buffers::raw_bytes_were_held(),
            "the parse must account for the raw bytes"
        );
        assert!(
            held_buffers::repair_copy_was_made(),
            "this fixture must need the repair copy, or the assertion below is vacuous"
        );
        assert_eq!(
            held_buffers::held_at_document_start(),
            Some((false, false, false)),
            "the raw bytes, the repair copy and the object tree must all be released before the \
             document is built"
        );
    }

    /// PDF-2c: a multi-page PDF with text pages and an image page keeps exactly the sections,
    /// text, locators and bindings it published before the open's memory was cut. The golden is
    /// generated in CI from the tree *before* the change (`write_mixed_pages_golden`) and
    /// committed, so this compares against the old output, not against the new one.
    #[test]
    fn a_mixed_text_and_image_pdf_keeps_its_golden_sections_and_text() {
        let golden = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/pdf2c-mixed-pages.golden.txt");
        let Ok(expected) = std::fs::read_to_string(&golden) else {
            println!(
                "{} is absent: regenerate it with write_mixed_pages_golden",
                golden.display()
            );
            return;
        };
        let actual = mixed_pages_golden();
        assert_eq!(actual, expected, "the mixed PDF's sections or text changed");
    }

    /// Writes the golden the test above compares against. Ignored: run once, in CI, from the tree
    /// before the change, and commit the printed block as
    /// `tests/fixtures/pdf2c-mixed-pages.golden.txt`.
    #[test]
    #[ignore = "pdf2c golden: run once with --ignored --nocapture and commit the printed block"]
    fn write_mixed_pages_golden() {
        println!("---8<---\n{}---8<---", mixed_pages_golden());
    }

    /// PDF-2c: the `document_json` a save writes for a fixture PDF must stay byte-identical. The
    /// save binds the JSON with a transient copy SQLite makes itself; nothing in this work may
    /// change one stored byte. The golden is generated in CI from the tree before the change
    /// (`write_stored_document_json_golden`) and committed.
    #[tokio::test]
    async fn the_stored_document_json_of_a_fixture_pdf_is_byte_identical() {
        let golden = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/pdf2c-mixed-pages.document-json.golden.txt");
        let stored = stored_document_json().await;
        let Ok(expected) = std::fs::read_to_string(&golden) else {
            println!(
                "{} is absent: regenerate it with write_stored_document_json_golden",
                golden.display()
            );
            return;
        };
        // The golden file ends with the newline an editor keeps; the stored row does not.
        let expected = expected.strip_suffix('\n').unwrap_or(&expected);
        assert_eq!(stored, expected, "the stored document_json changed");
    }

    /// Writes the golden the test above compares against. Ignored: run once, in CI, from the tree
    /// before the change, and commit the printed block as
    /// `tests/fixtures/pdf2c-mixed-pages.document-json.golden.txt`.
    #[tokio::test]
    #[ignore = "pdf2c golden: run once with --ignored --nocapture and commit the printed block"]
    async fn write_stored_document_json_golden() {
        println!("---8<---\n{}---8<---", stored_document_json().await);
    }

    /// The `documents.document_json` row of the mixed-pages fixture, saved through the repository
    /// exactly as an open saves it (without a text-unit index, so the section text stays inline).
    async fn stored_document_json() -> String {
        let directory = tempfile::tempdir().expect("temp directory");
        let path = directory.path().join("stored.sqlite");
        let repository =
            crate::infrastructure::SqliteDocumentRepository::open(&path).expect("repository");
        let document = parse_bytes(mixed_pages_pdf()).expect("the mixed PDF opens");
        let id = document.id.clone();
        crate::application::ports::DocumentRepository::save(&repository, document)
            .await
            .expect("save");
        repository
            .stored_document_json(&id)
            .expect("stored document_json")
    }

    /// Four pages: two plain text pages, a text page that also paints an image, and a page whose
    /// text is short enough that the image-only evidence runs on it.
    fn mixed_pages_golden() -> String {
        let document = parse_bytes(mixed_pages_pdf()).expect("the mixed PDF opens");
        let mut out = String::new();
        out.push_str(&format!("title={}\n", document.title));
        for key in ["pdf_version", "pdf_page_count", "pdf_structure_provenance"] {
            out.push_str(&format!(
                "{key}={}\n",
                document
                    .metadata
                    .get(key)
                    .map(String::as_str)
                    .unwrap_or("-")
            ));
        }
        for section in &document.root_sections {
            push_section_golden(&mut out, section);
        }
        let bindings = document
            .original_source_binding_map()
            .expect("bindings decode")
            .map(|map| map.bindings)
            .unwrap_or_default();
        for binding in bindings {
            out.push_str(&format!("binding={binding:?}\n"));
        }
        out
    }

    /// The bytes of the four-page fixture the two goldens are made from.
    fn mixed_pages_pdf() -> Vec<u8> {
        let mut document = LopdfDocument::with_version("1.5");
        let resources = text_resources(&mut document);
        let image = image_xobject(&mut document);
        let mut text_and_image = resources.clone();
        text_and_image.set("XObject", dictionary! { "Im1" => image });
        let mut short_page = image_page_operations();
        short_page.extend(byte_text_operations("F1", &[65_u8; 12]));
        let text_page =
            |text: &[u8], resources: Dictionary| (byte_text_operations("F1", text), resources);
        let pages = vec![
            text_page(b"First page of the mixed document.", resources.clone()),
            text_page(b"Second page carries a figure.", text_and_image),
            text_page(b"Third page closes the document.", resources.clone()),
            (short_page, resources),
        ];
        let mut document = build_pdf(document, pages);
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).expect("pdf saves");
        bytes
    }

    /// A Type 1 font whose encoding lives in its program: a `/FontFile` with a
    /// cleartext header and no `/ToUnicode` unless `to_unicode` is given.
    fn type1_builtin_font(
        document: &mut LopdfDocument,
        clear: &[u8],
        differences: Option<Vec<Object>>,
        to_unicode: Option<&[u8]>,
    ) -> ObjectId {
        let program = document.add_object(Stream::new(
            dictionary! { "Length1" => clear.len() as i64 },
            clear.to_vec(),
        ));
        let descriptor = document.add_object(dictionary! {
            "Type" => "FontDescriptor",
            "FontName" => "CMR10",
            "Flags" => 4_i64,
            "FontBBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
            "ItalicAngle" => 0_i64,
            "Ascent" => 700_i64,
            "Descent" => -200_i64,
            "CapHeight" => 700_i64,
            "StemV" => 80_i64,
            "FontFile" => program,
        });
        let mut font = dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "CMR10",
            "FirstChar" => 0_i64,
            "LastChar" => 255_i64,
            "FontDescriptor" => descriptor,
        };
        if let Some(differences) = differences {
            font.set(
                "Encoding",
                dictionary! {
                    "Type" => "Encoding",
                    "Differences" => differences,
                },
            );
        }
        if let Some(to_unicode) = to_unicode {
            let stream = document.add_object(Stream::new(Dictionary::new(), to_unicode.to_vec()));
            font.set("ToUnicode", stream);
        }
        document.add_object(font)
    }

    const CMR10_HEADER: &[u8] = b"%!PS-AdobeFont-1.0: CMR10 003.002\n\
        /FontName /CMR10 def\n\
        /Encoding 256 array\n\
        0 1 255 {1 index exch /.notdef put} for\n\
        dup 11 /ff put\n\
        dup 12 /fi put\n\
        dup 14 /ffi put\n\
        dup 58 /period put\n\
        dup 65 /a put\n\
        readonly def\n";

    /// PDF-6b: the OT1 ligature slots and the symbols whose StandardEncoding
    /// meaning is wrong come from the program's own encoding.
    #[test]
    fn type1_builtin_font_decodes_ligatures_and_symbols() {
        let mut document = LopdfDocument::with_version("1.5");
        let font_id = type1_builtin_font(&mut document, CMR10_HEADER, None, None);
        add_page(
            &mut document,
            byte_text_operations("F1", &[14, 58, 11]),
            dictionary! { "Font" => dictionary! { "F1" => font_id } },
        );

        assert_eq!(page_texts(&document)[0].text, "ffi.ff");
        assert_eq!(old_page_texts(&document)[0].text, ":");
    }

    #[test]
    fn type1_builtin_font_keeps_the_codes_its_encoding_does_not_name() {
        let mut document = LopdfDocument::with_version("1.5");
        let font_id = type1_builtin_font(&mut document, CMR10_HEADER, None, None);
        add_page(
            &mut document,
            byte_text_operations("F1", &[66, 65]),
            dictionary! { "Font" => dictionary! { "F1" => font_id } },
        );

        // 66 is not named by the program: StandardEncoding's "B" stays.
        assert_eq!(page_texts(&document)[0].text, "Ba");
    }

    #[test]
    fn type1_builtin_font_follows_the_differences_on_top_of_it() {
        let mut document = LopdfDocument::with_version("1.5");
        let font_id = type1_builtin_font(
            &mut document,
            CMR10_HEADER,
            Some(vec![
                Object::Integer(65),
                Object::Name(b"minus".to_vec()),
                Object::Name(b"alpha".to_vec()),
            ]),
            None,
        );
        add_page(
            &mut document,
            byte_text_operations("F1", &[65, 66]),
            dictionary! { "Font" => dictionary! { "F1" => font_id } },
        );

        assert_eq!(page_texts(&document)[0].text, "\u{2212}\u{3b1}");
    }

    #[test]
    fn a_malformed_type1_program_leaves_the_font_unchanged() {
        let mut document = LopdfDocument::with_version("1.5");
        let broken = b"%!PS-AdobeFont-1.0: CMR10\n\
            /Encoding 256 array\n\
            dup 11 /ff\n\
            readonly def\n";
        let font_id = type1_builtin_font(&mut document, broken, None, None);
        add_page(
            &mut document,
            byte_text_operations("F1", &[65, 11]),
            dictionary! { "Font" => dictionary! { "F1" => font_id } },
        );

        assert_eq!(page_texts(&document), old_page_texts(&document));
        assert_eq!(page_texts(&document)[0].text, "A");
    }

    #[test]
    fn a_type1_builtin_font_with_to_unicode_is_untouched() {
        let mut document = LopdfDocument::with_version("1.5");
        let to_unicode = b"/CIDInit /ProcSet findresource begin\n\
            12 dict begin\n\
            begincmap\n\
            /CMapName /Adobe-Identity-UCS def\n\
            /CMapType 2 def\n\
            1 begincodespacerange\n\
            <00> <FF>\n\
            endcodespacerange\n\
            1 beginbfchar\n\
            <41> <005A>\n\
            endbfchar\n\
            endcmap\n\
            CMapName currentdict /CMap defineresource pop\n\
            end\n\
            end\n";
        let font_id = type1_builtin_font(&mut document, CMR10_HEADER, None, Some(to_unicode));
        add_page(
            &mut document,
            byte_text_operations("F1", &[65, 11]),
            dictionary! { "Font" => dictionary! { "F1" => font_id } },
        );

        // The existing CMap wins: code 0x0B, which the program names `/ff`,
        // stays unmapped and decodes to the replacement character as before.
        assert_eq!(page_texts(&document)[0].text, "Z\u{fffd}");
        assert_eq!(page_texts(&document), old_page_texts(&document));
    }

    /// A Type 1 font with an `/Encoding` `/Differences` array and no embedded
    /// program, so PDF-6b does not apply and `/Encoding` is the only decode
    /// path.  `alpha` resolves in lopdf's glyph table, `phi1` and `emdash.cyr`
    /// do not, and `d51` is an XY-Pic diagram point with no Unicode at all.
    fn differences_font(
        document: &mut LopdfDocument,
        differences: Vec<Object>,
        to_unicode: Option<&[u8]>,
    ) -> ObjectId {
        let mut font = dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "SFRM1000",
            "FirstChar" => 0_i64,
            "LastChar" => 255_i64,
            "Encoding" => dictionary! {
                "Type" => "Encoding",
                "BaseEncoding" => "WinAnsiEncoding",
                "Differences" => differences,
            },
        };
        if let Some(to_unicode) = to_unicode {
            let stream = document.add_object(Stream::new(Dictionary::new(), to_unicode.to_vec()));
            font.set("ToUnicode", stream);
        }
        document.add_object(font)
    }

    fn fallback_differences() -> Vec<Object> {
        vec![
            Object::Integer(65),
            Object::Name(b"alpha".to_vec()),
            Object::Name(b"phi1".to_vec()),
            Object::Name(b"emdash.cyr".to_vec()),
            Object::Name(b"d51".to_vec()),
        ]
    }

    /// One `bfchar` for code 0x41 that deliberately disagrees with the glyph
    /// name `/alpha` at the same code.
    const PARTIAL_TO_UNICODE: &[u8] = b"/CIDInit /ProcSet findresource begin\n\
        12 dict begin\n\
        begincmap\n\
        /CMapName /Adobe-Identity-UCS def\n\
        /CMapType 2 def\n\
        1 begincodespacerange\n\
        <00> <FF>\n\
        endcodespacerange\n\
        1 beginbfchar\n\
        <41> <0416>\n\
        endbfchar\n\
        endcmap\n\
        CMapName currentdict /CMap defineresource pop\n\
        end\n\
        end\n";

    /// MCP-96 A: one unknown `/Differences` name used to throw the whole
    /// encoding away; the font's own `/ToUnicode` now decodes it.
    #[test]
    fn a_differences_name_lopdf_cannot_resolve_decodes_through_to_unicode() {
        let mut document = LopdfDocument::with_version("1.5");
        let font_id = differences_font(
            &mut document,
            fallback_differences(),
            Some(PARTIAL_TO_UNICODE),
        );
        add_page(
            &mut document,
            byte_text_operations("F1", &[65, 66, 67, 68]),
            dictionary! { "Font" => dictionary! { "F1" => font_id } },
        );

        // 0x41 is the `/ToUnicode` answer, not the `/alpha` the name says.  The
        // codes the CMap leaves out come from the tolerant map, so none of them
        // becomes the replacement character.
        assert_eq!(page_texts(&document)[0].text, "\u{416}\u{3d5}\u{2014}D");
        assert_eq!(old_page_texts(&document)[0].text, "ABCD");
    }

    /// MCP-96 B: without a `/ToUnicode` the tolerant map decodes the names that
    /// resolve and leaves the base encoding in place for the ones that do not.
    #[test]
    fn a_differences_name_lopdf_cannot_resolve_decodes_through_the_tolerant_map() {
        let mut document = LopdfDocument::with_version("1.5");
        let font_id = differences_font(&mut document, fallback_differences(), None);
        add_page(
            &mut document,
            byte_text_operations("F1", &[65, 66, 67, 68]),
            dictionary! { "Font" => dictionary! { "F1" => font_id } },
        );

        // `alpha` resolves in lopdf's table, `phi1` and `emdash.cyr` in the TeX
        // table, and `d51` is skipped: code 68 keeps WinAnsi's `D`.
        assert_eq!(page_texts(&document)[0].text, "\u{3b1}\u{3d5}\u{2014}D");
        assert_eq!(old_page_texts(&document)[0].text, "ABCD");
    }

    /// lopdf falls back for reasons other than an unknown name - here an
    /// `/Encoding` dictionary without `/Type /Encoding` - and such a font is
    /// repaired too: the question is put to lopdf, not to the names.
    #[test]
    fn a_font_lopdf_falls_back_for_without_a_type_still_decodes() {
        let mut document = LopdfDocument::with_version("1.5");
        let mut font = dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "SFRM1000",
            "FirstChar" => 0_i64,
            "LastChar" => 255_i64,
        };
        font.set(
            "Encoding",
            dictionary! {
                "BaseEncoding" => "WinAnsiEncoding",
                "Differences" => fallback_differences(),
            },
        );
        let font_id = document.add_object(font);
        add_page(
            &mut document,
            byte_text_operations("F1", &[65, 66, 67, 68]),
            dictionary! { "Font" => dictionary! { "F1" => font_id } },
        );

        assert_eq!(page_texts(&document)[0].text, "\u{3b1}\u{3d5}\u{2014}D");
        assert_eq!(old_page_texts(&document)[0].text, "ABCD");
    }

    /// The fallback repair rewrites the caller's font dictionaries in place and
    /// puts them back exactly as they were, with the synthesised CMaps gone.
    #[test]
    fn the_fallback_repair_is_undone_after_the_page_text() {
        let mut document = LopdfDocument::with_version("1.5");
        let font_id = differences_font(&mut document, fallback_differences(), None);
        add_page(
            &mut document,
            byte_text_operations("F1", &[65]),
            dictionary! { "Font" => dictionary! { "F1" => font_id } },
        );
        let before = document.clone();

        let saved = crate::parsing::pdf_text_repair::repair_fallback_fonts(&mut document);
        let font = document.get_dictionary(font_id).unwrap();
        assert!(
            font.get(b"Encoding").is_err(),
            "the encoding that failed is gone"
        );
        assert!(font.get(b"ToUnicode").is_ok(), "the CMap decodes the font");
        assert!(document.objects.len() > before.objects.len());

        saved.restore(&mut document);
        assert_eq!(
            document.get_dictionary(font_id).unwrap(),
            before.get_dictionary(font_id).unwrap()
        );
        assert_eq!(document.objects.len(), before.objects.len());
    }

    /// MCP-96: a name with no Unicode at a code the base encoding does not
    /// cover reads as nothing today, and a CMap can only turn it into U+FFFD.
    /// Such a font keeps the encoding it has.
    #[test]
    fn a_name_with_no_unicode_at_an_undecodable_code_keeps_the_fallback() {
        let mut document = LopdfDocument::with_version("1.5");
        let font_id = differences_font(
            &mut document,
            vec![
                Object::Integer(0),
                Object::Name(b"d51".to_vec()),
                Object::Integer(65),
                Object::Name(b"phi1".to_vec()),
            ],
            None,
        );
        add_page(
            &mut document,
            byte_text_operations("F1", &[0, 65, 66]),
            dictionary! { "Font" => dictionary! { "F1" => font_id } },
        );

        // Code 0 is an XY-Pic diagram point: StandardEncoding has no glyph for
        // it, and no table has a Unicode for its name.
        assert_eq!(page_texts(&document), old_page_texts(&document));
        assert_eq!(page_texts(&document)[0].text, "AB");
    }

    /// A font whose `/Encoding` resolves decodes exactly as it did, and the
    /// document is not even copied for a repair.
    #[test]
    fn a_resolvable_differences_keeps_todays_decoding() {
        let mut document = LopdfDocument::with_version("1.5");
        let font_id = differences_font(
            &mut document,
            vec![
                Object::Integer(65),
                Object::Name(b"alpha".to_vec()),
                Object::Name(b"beta".to_vec()),
            ],
            None,
        );
        add_page(
            &mut document,
            byte_text_operations("F1", &[65, 66, 90]),
            dictionary! { "Font" => dictionary! { "F1" => font_id } },
        );

        assert!(
            crate::parsing::pdf_text_repair::prepare_text_extraction(&document).is_none(),
            "a resolvable /Encoding needs no repair copy"
        );
        assert_eq!(page_texts(&document), old_page_texts(&document));
        assert_eq!(page_texts(&document)[0].text, "\u{3b1}\u{3b2}Z");
    }

    /// PDF-6c: the normaliser over one page of one chunk.
    fn normalized_dot_runs(value: &str) -> String {
        normalized_page_text(&[value.to_string()]).0
    }

    /// Every code point of the `Alphabetic Presentation Forms` block expands to the letters its
    /// glyph draws.
    #[test]
    fn every_ligature_code_point_becomes_its_letters() {
        for (ligature, letters) in [
            ("\u{fb00}", "ff"),
            ("\u{fb01}", "fi"),
            ("\u{fb02}", "fl"),
            ("\u{fb03}", "ffi"),
            ("\u{fb04}", "ffl"),
            ("\u{fb05}", "\u{17f}t"),
            ("\u{fb06}", "st"),
        ] {
            assert_eq!(
                normalize_pdf_text(&format!("a{ligature}b")),
                format!("a{letters}b")
            );
        }
        assert_eq!(normalize_pdf_text("e\u{fb03}cient"), "efficient");
    }

    /// Text without a ligature is trimmed and otherwise copied through byte for byte.
    #[test]
    fn text_without_a_ligature_is_only_trimmed() {
        assert_eq!(normalize_pdf_text("  plain text  "), "plain text");
        assert_eq!(normalize_pdf_text("\u{fb07}"), "\u{fb07}");
    }

    fn ligature_font(document: &mut LopdfDocument) -> ObjectId {
        document.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "ABCDEF+CMR10",
            "Encoding" => dictionary! {
                "Type" => "Encoding",
                "Differences" => vec![
                    Object::Integer(65),
                    Object::Name(b"ffi".to_vec()),
                ],
            },
        })
    }

    /// A `/Differences` name lopdf resolves decodes to the ligature code point (U+FB03 here);
    /// the page text and its chunk both carry the letters instead.
    #[test]
    fn a_ligature_code_point_in_a_page_becomes_its_letters() {
        let mut document = LopdfDocument::with_version("1.5");
        let font_id = ligature_font(&mut document);
        add_page(
            &mut document,
            byte_text_operations("F1", b"e\x41cient"),
            dictionary! { "Font" => dictionary! { "F1" => font_id } },
        );
        let pages = page_texts(&document);
        assert_eq!(pages[0].text, "efficient");
        assert!(
            pages[0].chunks.iter().any(|chunk| chunk == "efficient"),
            "chunks were {:?}",
            pages[0].chunks
        );
    }

    #[test]
    fn a_space_separated_dot_leader_is_joined() {
        assert_eq!(
            normalized_dot_runs("Chapter 1 . . . . . 7"),
            "Chapter 1 ..... 7"
        );
    }

    #[test]
    fn a_line_break_separated_dot_leader_is_joined() {
        assert_eq!(
            normalized_dot_runs("Chapter 1\n.\n.\n.\n.\n7"),
            "Chapter 1\n....\n7"
        );
    }

    #[test]
    fn a_mixed_dot_leader_is_joined() {
        assert_eq!(normalized_dot_runs(". \n.  .\t."), "....");
    }

    #[test]
    fn a_maths_ellipsis_is_joined() {
        assert_eq!(normalized_dot_runs("1 , . . . , N"), "1 , ... , N");
    }

    #[test]
    fn runs_of_one_and_two_periods_stay_as_they_are() {
        assert_eq!(normalized_dot_runs("1 / 2 . (17)"), "1 / 2 . (17)");
        assert_eq!(normalized_dot_runs("a . . b"), "a . . b");
        assert_eq!(normalized_dot_runs("a\n.\n.\nb"), "a\n.\n.\nb");
        assert_eq!(normalized_dot_runs("..."), "...");
    }

    #[test]
    fn a_blank_line_ends_the_run() {
        assert_eq!(normalized_dot_runs(". .\n\n. . . b"), ". .\n\n... b");
    }

    #[test]
    fn a_sentence_that_ends_with_a_spaced_period_stays() {
        assert_eq!(
            normalized_dot_runs("\u{2026} 1 / 2 . (17) Once again"),
            "\u{2026} 1 / 2 . (17) Once again"
        );
    }

    #[test]
    fn a_leader_split_across_chunks_is_joined_once() {
        let fragments = ["Chapter 1\n", ".\n", ".\n", ".\n", "7\n"]
            .map(str::to_string)
            .to_vec();
        let (text, chunks) = normalized_page_text(&fragments);
        assert_eq!(text, "Chapter 1\n...\n7\n");
        assert_eq!(
            chunks,
            vec!["Chapter 1".to_string(), "...".to_string(), "7".to_string()],
            "the replacement belongs to the chunk that holds the run's first period"
        );
        assert_eq!(
            text,
            normalized_dot_runs("Chapter 1\n.\n.\n.\n7\n"),
            "the chunked run and the whole-page run must agree"
        );
    }

    /// One `BT`/`Tf`/`Td`/`Tj`/`ET` block. lopdf closes a chunk at `ET` and appends the newline
    /// that a real dot leader's whitespace comes from, so a leader built one glyph per block
    /// arrives exactly as the corpus's leaders do: one period per chunk.
    fn line_text_operations(font: &str, text: &str, y: i64) -> Vec<Operation> {
        vec![
            Operation::new("BT", vec![]),
            Operation::new("Tf", vec![font.into(), 12.into()]),
            Operation::new("Td", vec![72.into(), y.into()]),
            Operation::new(
                "Tj",
                vec![Object::String(
                    text.as_bytes().to_vec(),
                    StringFormat::Literal,
                )],
            ),
            Operation::new("ET", vec![]),
        ]
    }

    /// Two pages: a table-of-contents line whose six-period leader is one glyph per chunk and
    /// then its page number, and a body page.
    fn dot_leader_pdf() -> Vec<u8> {
        let mut document = LopdfDocument::with_version("1.5");
        let resources = text_resources(&mut document);
        let mut leader = line_text_operations("F1", "Chapter 1", 720);
        for index in 0..6 {
            leader.extend(line_text_operations("F1", ".", 700 - index * 14));
        }
        leader.extend(line_text_operations("F1", "7", 600));
        let pages = vec![
            (leader, resources.clone()),
            (
                byte_text_operations("F1", b"The second page carries the body text."),
                resources,
            ),
        ];
        let mut document = build_pdf(document, pages);
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).expect("pdf saves");
        bytes
    }

    #[test]
    fn a_dot_leader_line_publishes_no_one_character_unit() {
        let document = parse_bytes(dot_leader_pdf()).expect("the dot-leader PDF opens");
        let units = document.sentence_text_units();
        let texts = units
            .units
            .iter()
            .map(|unit| unit.text.as_str())
            .collect::<Vec<_>>();
        assert!(
            !units.units.iter().any(|unit| unit.text.trim() == "."),
            "the leader still published a one-character unit: {texts:?}"
        );
        assert!(
            units.units.iter().any(|unit| unit.text.contains("......")),
            "the leader did not reach the reader as one run: {texts:?}"
        );
    }

    fn section_content(sections: &[Section], id: &SectionId) -> Option<String> {
        fn find(section: &Section, id: &SectionId) -> Option<String> {
            if &section.id == id {
                return Some(section.content.clone());
            }
            section.children.iter().find_map(|child| find(child, id))
        }
        sections.iter().find_map(|section| find(section, id))
    }

    /// The binding map must validate, and every binding's range must slice its owner's content to
    /// the text of the page it names. `exact` is for the two builders that take the whole page
    /// text; the heading path binds one fragment at a time, so its slice is part of the page.
    fn assert_bindings_slice_their_pages(
        builder: &str,
        sections: &[Section],
        bindings: &[OriginalSourceBinding],
        pages: &[PageText],
        exact: bool,
    ) {
        OriginalSourceBindingMap::new(bindings.to_vec())
            .validate_against_section_lengths(|id| {
                section_content(sections, id).map(|content| content.chars().count())
            })
            .unwrap_or_else(|error| panic!("{builder}: invalid binding map: {error}"));
        assert!(!bindings.is_empty(), "{builder}: no bindings");
        for binding in bindings {
            let content = section_content(sections, &binding.owner_section_id)
                .unwrap_or_else(|| panic!("{builder}: the binding's owner section is missing"));
            let slice = binding
                .normalized_range
                .slice(&content)
                .unwrap_or_else(|error| panic!("{builder}: the range does not slice: {error}"));
            let page_number = match &binding.target {
                OriginalSourceTarget::Page { page_number } => *page_number,
            };
            let page = pages
                .iter()
                .find(|page| page.number == page_number)
                .unwrap_or_else(|| panic!("{builder}: the binding names page {page_number}"));
            if exact {
                assert_eq!(
                    slice, page.text,
                    "{builder}: the page {page_number} binding is not the page's text"
                );
            } else {
                assert!(
                    !slice.trim().is_empty() && page.text.contains(slice.trim()),
                    "{builder}: the page {page_number} binding {slice:?} is not part of the \
                     page's text"
                );
            }
        }
    }

    #[test]
    fn a_normalised_page_keeps_its_bindings_under_every_section_builder() {
        let pdf = LopdfDocument::load_mem(&dot_leader_pdf()).expect("the dot-leader PDF loads");
        let pages = page_texts(&pdf);
        assert_eq!(pages.len(), 2);
        assert!(
            pages[0].text.contains("......"),
            "the leader was not joined: {:?}",
            pages[0].text
        );

        let (sections, bindings) = build_page_sections(pages.clone());
        assert_bindings_slice_their_pages("page fallback", &sections, &bindings, &pages, true);

        let entries = vec![
            PdfTocEntry {
                level: 1,
                title: "Chapter 1".into(),
                page: 1,
            },
            PdfTocEntry {
                level: 1,
                title: "Chapter 2".into(),
                page: 2,
            },
        ];
        let (sections, bindings) = build_toc_sections(&entries, &pages);
        assert_bindings_slice_their_pages("native TOC", &sections, &bindings, &pages, true);

        let mut fragmented = pages.clone();
        let fragments = source_fragments(&mut fragmented);
        let second_page_fragment = fragments
            .iter()
            .find(|fragment| fragment.page == 2)
            .expect("page 2 has a fragment")
            .global_fragment;
        let headings = vec![
            PdfHeadingCandidate {
                number_path: vec![1],
                title: "1 Chapter".into(),
                page: 1,
                global_fragment: fragments[0].global_fragment,
            },
            PdfHeadingCandidate {
                number_path: vec![2],
                title: "2 Chapter".into(),
                page: 2,
                global_fragment: second_page_fragment,
            },
        ];
        let (sections, bindings) = build_inferred_heading_sections(&headings, &fragments);
        assert_bindings_slice_their_pages("inferred headings", &sections, &bindings, &pages, false);
    }

    fn toc_test_pages(texts: &[&str]) -> Vec<PageText> {
        texts
            .iter()
            .enumerate()
            .map(|(index, text)| PageText {
                number: index as u32 + 1,
                text: (*text).to_string(),
                chunks: Vec::new(),
            })
            .collect()
    }

    fn toc_test_entries(entries: &[(u8, &str, u32)]) -> Vec<PdfTocEntry> {
        entries
            .iter()
            .map(|(level, title, page)| PdfTocEntry {
                level: *level,
                title: (*title).to_string(),
                page: *page,
            })
            .collect()
    }

    /// Every section's `(id, title, content)` flattened in document order.
    fn flatten_toc_sections(sections: &[Section]) -> Vec<(String, String, String)> {
        let mut out = Vec::new();
        fn walk(section: &Section, out: &mut Vec<(String, String, String)>) {
            out.push((
                section.id.0.clone(),
                section.title.clone(),
                section.content.clone(),
            ));
            for child in &section.children {
                walk(child, out);
            }
        }
        for section in sections {
            walk(section, &mut out);
        }
        out
    }

    fn whitespace_free(text: &str) -> String {
        text.chars()
            .filter(|character| !character.is_whitespace())
            .collect()
    }

    /// TOC-dup: three headings share one page. Each section starts at its heading and no page
    /// text is served twice; the first entry still owns the front matter above its heading.
    #[test]
    fn toc_sections_cut_each_heading_on_a_shared_page() {
        let pages = toc_test_pages(&["cover\nOne\nbody one\nTwo\nbody two\nThree\nbody three"]);
        let entries = toc_test_entries(&[(1, "One", 1), (1, "Two", 1), (1, "Three", 1)]);
        let (sections, bindings) = build_toc_sections(&entries, &pages);
        assert_bindings_slice_their_pages("native TOC", &sections, &bindings, &pages, false);

        let flat = flatten_toc_sections(&sections);
        assert_eq!(flat.len(), 3);
        assert_eq!(flat[0].2, "cover\nOne\nbody one\n");
        assert_eq!(flat[1].2, "Two\nbody two\n");
        assert_eq!(flat[2].2, "Three\nbody three");
        let joined = flat
            .iter()
            .map(|(_, _, content)| content.as_str())
            .collect::<String>();
        assert_eq!(whitespace_free(&joined), whitespace_free(&pages[0].text));
    }

    /// TOC-dup: a parent whose first child starts on the parent's own page keeps the text
    /// between its own heading and the child's heading instead of whole pages or nothing.
    #[test]
    fn a_toc_parent_keeps_only_its_own_text() {
        let pages = toc_test_pages(&["Chapter\nown words\nSection A\na words\nSection B\nb words"]);
        let entries =
            toc_test_entries(&[(1, "Chapter", 1), (2, "Section A", 1), (2, "Section B", 1)]);
        let (sections, _) = build_toc_sections(&entries, &pages);
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].children.len(), 2);

        let flat = flatten_toc_sections(&sections);
        assert_eq!(flat[0].2, "Chapter\nown words\n");
        assert_eq!(flat[1].2, "Section A\na words\n");
        assert_eq!(flat[2].2, "Section B\nb words");
    }

    /// TOC-dup: a heading that is not on the entry's start page falls back to a page boundary.
    /// `Beta`'s title is absent from page 1 and the previous cut sits at the top of page 1,
    /// so the fallback reuses that same boundary — `Alpha` ends up empty and page 1's text
    /// sits in exactly one neighbour instead of pushing `Beta` a page late. `Gamma` is found
    /// at the top of page 2. Nothing repeats and nothing is lost.
    #[test]
    fn a_toc_entry_whose_heading_is_missing_falls_back_to_a_page_boundary() {
        let pages = toc_test_pages(&["Alpha\nalpha words\nBeta text", "Gamma\ng body"]);
        let entries = toc_test_entries(&[(1, "Alpha", 1), (1, "Beta", 1), (1, "Gamma", 2)]);
        let ((sections, _), fallbacks) = build_toc_sections_inner(&entries, &pages);
        assert_eq!(fallbacks, 1);

        let flat = flatten_toc_sections(&sections);
        assert_eq!(flat[0].2, "");
        assert_eq!(flat[1].2, "Alpha\nalpha words\nBeta text");
        assert_eq!(flat[2].2, "Gamma\ng body");
        let joined = flat
            .iter()
            .map(|(_, _, content)| content.as_str())
            .collect::<String>();
        assert_eq!(
            whitespace_free(&joined),
            whitespace_free(&format!("{}\n{}", pages[0].text, pages[1].text))
        );
    }

    /// TOC-dup: consecutive not-found entries on one page fall back to the same boundary —
    /// each previous section goes empty — instead of pushing one page later every time, so
    /// no section ever starts more than one page after its entry page and the drift cannot
    /// accumulate.
    #[test]
    fn fallback_cuts_on_one_page_do_not_drift() {
        let pages = toc_test_pages(&[
            "p1",
            "p2",
            "p3",
            "p4",
            "five words",
            "six words",
            "seven words",
        ]);
        let entries = toc_test_entries(&[
            (1, "Alpha", 5),
            (1, "Beta", 5),
            (1, "Gamma", 5),
            (1, "Delta", 6),
            (1, "Epsilon", 7),
        ]);
        let ((sections, _), fallbacks) = build_toc_sections_inner(&entries, &pages);
        assert_eq!(fallbacks, 4);

        let flat = flatten_toc_sections(&sections);
        assert_eq!(flat[0].2, "");
        assert_eq!(flat[1].2, "");
        assert_eq!(flat[2].2, "five words");
        assert_eq!(flat[3].2, "six words");
        assert_eq!(flat[4].2, "seven words");
    }

    /// TOC-dup: an out-of-order outline entry whose claimed page is behind the previous cut
    /// produces no boundary — its section is empty and the previous section runs on to the
    /// next cut — so a misplaced entry can never drag a section's text pages away.
    #[test]
    fn an_out_of_order_entry_stays_empty() {
        let pages = toc_test_pages(&[
            "p1",
            "p2",
            "p3",
            "p4",
            "p5",
            "six start\nsix words",
            "seven words",
        ]);
        let entries = toc_test_entries(&[(1, "Six", 6), (1, "Misplaced", 3), (1, "Seven", 7)]);
        let ((sections, _), fallbacks) = build_toc_sections_inner(&entries, &pages);
        // `Misplaced` is suppressed, not a heading fallback; only `Seven` fell back.
        assert_eq!(fallbacks, 1);

        let flat = flatten_toc_sections(&sections);
        assert_eq!(flat[0].2, "six start\nsix words");
        assert_eq!(flat[1].2, "");
        assert_eq!(flat[2].2, "seven words");
    }

    /// TOC-dup: when the heading is not found and the previous section ended on an earlier
    /// page, the fallback cut is the top of the entry's own start page — today's whole-page
    /// shape, without the repeats.
    #[test]
    fn a_fallback_cut_is_the_top_of_the_entry_page() {
        let pages = toc_test_pages(&["Alpha\na text", "plain words\nno heading", "Gamma\ng text"]);
        let entries = toc_test_entries(&[(1, "Alpha", 1), (1, "Beta", 2), (1, "Gamma", 3)]);
        let ((sections, _), fallbacks) = build_toc_sections_inner(&entries, &pages);
        assert_eq!(fallbacks, 1);
        let flat = flatten_toc_sections(&sections);
        assert_eq!(flat[0].2, "Alpha\na text");
        assert_eq!(flat[1].2, "plain words\nno heading");
        assert_eq!(flat[2].2, "Gamma\ng text");
    }

    /// TOC-dup: a lowercase mention of the title on its own line is running text, not the
    /// heading — `rerandomization` sits in the previous section's list and the cut lands
    /// at the numbered `6.1 Rerandomization` line instead.
    #[test]
    fn a_lowercase_mention_of_a_title_does_not_cut() {
        let pages = toc_test_pages(&["Top\nlist tail\nrerandomization\nregression \
                                    adjustment\n6.1 Rerandomization\nreal body"]);
        let entries = toc_test_entries(&[(1, "Top", 1), (2, "Rerandomization", 1)]);
        let (sections, _) = build_toc_sections(&entries, &pages);
        let flat = flatten_toc_sections(&sections);
        assert_eq!(
            flat[0].2,
            "Top\nlist tail\nrerandomization\nregression adjustment\n"
        );
        assert_eq!(flat[1].2, "6.1 Rerandomization\nreal body");
    }

    /// TOC-dup: glued running text that parses as numbering (`n .` — the tail of `2^n.` —
    /// before `B Numerical Computation`) does not pull the cut into the previous section;
    /// the cut lands on the title chunk itself.
    #[test]
    fn glued_equation_tail_does_not_steal_the_cut() {
        let text = "eq 2\nn . B Numerical Computation We perform";
        let page = PageText {
            number: 1,
            text: text.to_string(),
            chunks: ["eq 2", "n . B", "Numerical Computation", "We perform"]
                .iter()
                .map(|chunk| (*chunk).to_string())
                .collect(),
        };
        let entries = toc_test_entries(&[(1, "Intro", 1), (1, "Numerical Computation", 1)]);
        let (sections, _) = build_toc_sections(&entries, &[page]);
        let flat = flatten_toc_sections(&sections);
        assert_eq!(flat[0].2, "eq 2\nn . B ");
        assert_eq!(flat[1].2, "Numerical Computation We perform");
    }

    /// TOC-dup: a lowercase roman numeral is still numbering — `iv. Numerical methods`
    /// cuts at its heading.
    #[test]
    fn a_lowercase_roman_numeral_heading_still_cuts() {
        let pages = toc_test_pages(&["Top\nwords\niv. Numerical methods\nbody"]);
        let entries = toc_test_entries(&[(1, "Top", 1), (1, "Numerical methods", 1)]);
        let (sections, _) = build_toc_sections(&entries, &pages);
        let flat = flatten_toc_sections(&sections);
        assert_eq!(flat[1].2, "iv. Numerical methods\nbody");
    }

    /// TOC-dup: a mention of the next title inside a longer line is not a heading. `Two`
    /// still cuts at the line that is the heading alone.
    #[test]
    fn a_body_text_mention_of_a_later_title_does_not_cut() {
        let pages =
            toc_test_pages(&["One\nwords\nsee Two later for details\nmore words\nTwo\ntwo text"]);
        let entries = toc_test_entries(&[(1, "One", 1), (1, "Two", 1)]);
        let (sections, _) = build_toc_sections(&entries, &pages);
        let flat = flatten_toc_sections(&sections);
        assert_eq!(
            flat[0].2,
            "One\nwords\nsee Two later for details\nmore words\n"
        );
        assert_eq!(flat[1].2, "Two\ntwo text");
    }

    /// TOC-dup: small-caps spacing (`R EFLECT S UMM`) and numbering prefixes (`3.1 `, `A `)
    /// still match the outline title.
    #[test]
    fn small_caps_spacing_and_numbering_prefixes_still_match() {
        let pages = toc_test_pages(&["R EFLECT S UMM\nx\n3.1 Methods\ny\nA Results\nz"]);
        let entries =
            toc_test_entries(&[(1, "Reflect Summ", 1), (1, "Methods", 1), (1, "Results", 1)]);
        let (sections, _) = build_toc_sections(&entries, &pages);
        let flat = flatten_toc_sections(&sections);
        assert_eq!(flat[0].2, "R EFLECT S UMM\nx\n");
        assert_eq!(flat[1].2, "3.1 Methods\ny\n");
        assert_eq!(flat[2].2, "A Results\nz");
    }

    /// TOC-dup: a heading glued to body text inside one extracted line still cuts when the
    /// backend emits it as its own chunks, and a title mention whose chunk run is followed
    /// by lowercase prose does not cut.
    #[test]
    fn a_heading_glued_into_a_line_cuts_at_its_chunks() {
        let text = "words 3.1. Dataset Collection and Annotation\nNext para\nand \
                    extractive summarization model works";
        let page = PageText {
            number: 1,
            text: text.to_string(),
            chunks: [
                "words",
                "3.1.",
                "Dataset",
                "Collection",
                "and",
                "Annotation",
                "Next para",
                "and",
                "extractive",
                "summarization",
                "model works",
            ]
            .iter()
            .map(|chunk| (*chunk).to_string())
            .collect(),
        };
        let entries = toc_test_entries(&[
            (1, "Intro", 1),
            (1, "Dataset Collection and Annotation", 1),
            (1, "Extractive Summarization", 1),
        ]);
        let (sections, _) = build_toc_sections(&entries, &[page]);
        let flat = flatten_toc_sections(&sections);
        assert_eq!(flat[0].2, "words ");
        assert_eq!(
            flat[1].2,
            "3.1. Dataset Collection and Annotation\nNext para\nand extractive summarization \
             model works"
        );
        // The mention of `extractive summarization` continues with a lowercase word, so it
        // is not a heading; the fallback pushes `Extractive Summarization` to the next page
        // boundary, past the last page, so it is empty and nothing repeats.
        assert_eq!(flat[2].2, "");
    }

    /// pgf PR-2: the join rule itself — a sentence continues when the left line has no terminal
    /// and the right line opens with lower case, a closing bracket, a digit or CJK prose.
    #[test]
    fn the_page_break_rule_knows_a_continuation_from_a_new_paragraph() {
        assert!(continues_across_page_break(
            "the returns on",
            "5 percent are significant"
        ));
        assert!(continues_across_page_break(
            "the factor as well as size",
            "incorporating the elements"
        ));
        assert!(continues_across_page_break(
            "(as we show in",
            ") the appendix) the proof"
        ));
        assert!(continues_across_page_break(
            "本章讨论了中国股市的",
            "收益率与风险因子的关系问题"
        ));
        assert!(!continues_across_page_break(
            "the returns on 5.",
            "The next section concludes"
        ));
        assert!(!continues_across_page_break(
            "ends here.",
            "lower case starts a paragraph"
        ));
        assert!(!continues_across_page_break("no terminal", "Introduction"));
        assert!(!continues_across_page_break(
            "no terminal",
            "2.1 Related work"
        ));
        assert!(!continues_across_page_break("本章小结", "结论"));
        assert!(ends_with_sentence_terminal("quoted words."));
        assert!(ends_with_sentence_terminal("bracketed.)"));
        assert!(!ends_with_sentence_terminal("(a parenthesis)"));
    }

    /// pgf PR-2: a sentence split by the page break reaches the TOC section as one line-broken
    /// sentence instead of two paragraphs, so the segmentation keeps it one unit.
    #[test]
    fn a_sentence_crossing_a_toc_page_break_stays_one_unit() {
        let pages = toc_test_pages(&[
            "Chapter\nOur model includes the market factor as well as size",
            "incorporating the China-specific elements. For comparison, we construct more.",
        ]);
        let entries = toc_test_entries(&[(1, "Chapter", 1)]);
        let (sections, _) = build_toc_sections(&entries, &pages);
        let content = flatten_toc_sections(&sections)[0].2.clone();
        assert_eq!(
            content,
            "Chapter\nOur model includes the market factor as well as size\n\
             incorporating the China-specific elements. For comparison, we construct more."
        );
        // One paragraph (no blank line), so the sentence is not cut at the page break.
        assert!(
            !content.contains("\n\n"),
            "the join left a blank line: {content:?}"
        );
    }

    /// pgf PR-2: a heading at the top of the right page is not lower case, a closer, a digit or
    /// CJK prose, so it still starts a new paragraph at the blank line.
    #[test]
    fn a_heading_at_the_top_of_a_page_still_starts_a_new_paragraph() {
        let pages = toc_test_pages(&[
            "Chapter\na sentence that never ends",
            "Results\nbody of the results section.",
        ]);
        let entries = toc_test_entries(&[(1, "Chapter", 1)]);
        let (sections, _) = build_toc_sections(&entries, &pages);
        let content = flatten_toc_sections(&sections)[0].2.clone();
        assert!(
            content.contains("\n\nResults"),
            "the heading was joined: {content:?}"
        );
    }

    /// pgf PR-2: a page ending at a sentence terminal keeps the blank line even when the next
    /// page opens capitalised — the two paragraphs stay split.
    #[test]
    fn a_terminal_before_a_capitalised_page_stays_split() {
        let pages = toc_test_pages(&[
            "Chapter\nthe first paragraph ends on this page.",
            "The next paragraph begins here.",
        ]);
        let entries = toc_test_entries(&[(1, "Chapter", 1)]);
        let (sections, _) = build_toc_sections(&entries, &pages);
        let content = flatten_toc_sections(&sections)[0].2.clone();
        assert!(
            content.contains("page.\n\nThe next"),
            "the paragraphs joined: {content:?}"
        );
    }

    /// pgf PR-2: a CJK sentence crossing the break joins when the right page opens with CJK
    /// prose, but a bare CJK heading (`结论`) is not a continuation.
    #[test]
    fn a_cjk_continuation_joins_but_a_cjk_heading_does_not() {
        let pages = toc_test_pages(&[
            "第一章\n本文研究了中国资本市场的定价效率",
            "以及风险因子在横截面收益中的作用。然后我们总结。",
        ]);
        let entries = toc_test_entries(&[(1, "第一章", 1)]);
        let (sections, _) = build_toc_sections(&entries, &pages);
        let content = flatten_toc_sections(&sections)[0].2.clone();
        assert!(
            content.contains("效率\n以及"),
            "the CJK sentence split: {content:?}"
        );

        let pages = toc_test_pages(&["第一章\n前文尚未结束的句子", "结论\n全章总结如下。"]);
        let (sections, _) = build_toc_sections(&entries, &pages);
        let content = flatten_toc_sections(&sections)[0].2.clone();
        assert!(
            content.contains("\n\n结论"),
            "the CJK heading joined: {content:?}"
        );
    }

    /// pgf PR-2: a figure or table page does not become prose — a table row is upper case or
    /// bare text at the top of the page, so the break keeps its blank line on both sides.
    #[test]
    fn a_table_page_is_not_joined_into_prose() {
        let pages = toc_test_pages(&[
            "Chapter\nTable 7 summarises the results",
            "Method Alpha 0.42 0.31\nMethod Beta 0.51 0.22",
            "As the last column shows, the gaps are small.",
        ]);
        let entries = toc_test_entries(&[(1, "Chapter", 1)]);
        let (sections, _) = build_toc_sections(&entries, &pages);
        let content = flatten_toc_sections(&sections)[0].2.clone();
        assert!(
            content.contains("results\n\nMethod Alpha"),
            "prose was joined into the table: {content:?}"
        );
        // The table page's last row ends in bare digits — no sentence — but the right page
        // opens capitalised, which no continuation starts with, so the prose stays split.
        assert!(
            content.contains("0.22\n\nAs the last column"),
            "the table row was joined into prose: {content:?}"
        );
    }

    /// pgf PR-2: the inferred-numbered-headings builder joins the same way — the fragments of
    /// two adjacent pages continue one sentence with a single line break.
    #[test]
    fn the_inferred_heading_builder_joins_a_sentence_across_the_break() {
        let mut pages = vec![
            PageText {
                number: 1,
                text: "1 Chapter\nthe market factor as well as size".into(),
                chunks: vec![
                    "1 Chapter".into(),
                    "the market factor as well as size".into(),
                ],
            },
            PageText {
                number: 2,
                text: "incorporating the elements. Done.".into(),
                chunks: vec!["incorporating the elements. Done.".into()],
            },
        ];
        let fragments = source_fragments(&mut pages);
        let headings = vec![PdfHeadingCandidate {
            number_path: vec![1],
            title: "1 Chapter".into(),
            page: 1,
            global_fragment: fragments[0].global_fragment,
        }];
        let (sections, _) = build_inferred_heading_sections(&headings, &fragments);
        fn find<'a>(section: &'a Section, title: &str) -> Option<&'a Section> {
            if section.title == title {
                return Some(section);
            }
            section.children.iter().find_map(|child| find(child, title))
        }
        let section = sections
            .iter()
            .find_map(|section| find(section, "1 Chapter"))
            .expect("the inferred section exists");
        assert!(
            section.content.contains("size\nincorporating"),
            "the inferred builder split the sentence: {:?}",
            section.content
        );
    }

    /// TOC-dup: the sections in document order cover exactly the page text the old builder
    /// covered — from the first entry's start page to the last page — with the repeats gone.
    #[test]
    fn joined_toc_sections_cover_the_old_page_text_without_repeats() {
        let pages = toc_test_pages(&[
            "C One\np1 words",
            "lead\nC Two\nt2\nC Three\nt3",
            "C Four\np3 end",
        ]);
        let entries = toc_test_entries(&[
            (1, "C One", 1),
            (1, "C Two", 2),
            (1, "C Three", 2),
            (1, "C Four", 3),
        ]);
        let (sections, _) = build_toc_sections(&entries, &pages);
        let flat = flatten_toc_sections(&sections);
        // `lead` continues `p1 words` across the page break — no terminal on the left, lower
        // case on the right — so the two join with one line break, not a blank line.
        assert_eq!(flat[0].2, "C One\np1 words\nlead\n");
        assert_eq!(flat[1].2, "C Two\nt2\n");
        assert_eq!(flat[2].2, "C Three\nt3");
        assert_eq!(flat[3].2, "C Four\np3 end");

        // The old builder covered pages 1, 2, 2, 2 and 3: the joined text is the same
        // coverage with each page present once.
        let old_coverage = format!(
            "{}\n\n{}\n\n{}",
            pages[0].text, pages[1].text, pages[2].text
        );
        let joined = flat
            .iter()
            .map(|(_, _, content)| content.as_str())
            .collect::<String>();
        assert_eq!(whitespace_free(&joined), whitespace_free(&old_coverage));
    }

    fn push_section_golden(out: &mut String, section: &Section) {
        out.push_str(&format!(
            "section id={} parent={} level={} title={:?} page={:?} native={:?} path={:?}\n",
            section.id.0,
            section
                .parent_id
                .as_ref()
                .map(|id| id.0.as_str())
                .unwrap_or("-"),
            section.level,
            section.title,
            section.location.page,
            section.location.native_location,
            section.location.section_path,
        ));
        out.push_str(&format!("content={:?}\n", section.content));
        for child in &section.children {
            push_section_golden(out, child);
        }
    }
}
