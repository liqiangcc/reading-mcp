// pdg5 (pdfc2 PR-3, refs #232): two widenings of PDF-7a's caption-table class, PDF-only like
// PDF-6d/6e/6f/7a/7d/7e.
//
// 1. Any of a block's first two non-empty lines may open with a caption marker. A table's caption
//    is often printed under its header row, so `Group    alpha   s.e.    t` above `Table 7 ...`
//    still labels the block. The second line only counts when the first line is a row of cells: a
//    heading or a line of prose above a caption is a paragraph the extractor merged around a
//    figure, and calling that merge a table would hide its prose.
// 2. The numeric-share bar drops from 0.60 to 0.40, so a table body whose cells are words (a
//    header row, a label column) is a table too.
//
// The block becomes the existing non-prose class `table` before the #139 guard runs: one honest
// coarse unit instead of a refused paragraph or a run of junk sentences. A prose paragraph that
// mentions a table, and a caption further down than the second line, stay prose. Every other
// format keeps the all-formats classes byte for byte.

use std::collections::BTreeMap;

use reading_mcp::domain::{
    ContentHash, Document, DocumentId, DocumentSource, Location, MediaType, ParagraphContentClass,
    Section, SectionId, SentenceEligibility,
};

fn document_with_media_type(content: &str, media_type: &str) -> Document {
    Document {
        id: DocumentId("doc:pdf7f-caption-second-line".into()),
        source: DocumentSource("memory:pdf7f-caption-second-line".into()),
        title: "PDF-7f caption on the second line".into(),
        media_type: MediaType(media_type.into()),
        content_hash: ContentHash("sha256:raw".into()),
        metadata: BTreeMap::new(),
        root_sections: vec![Section {
            id: SectionId("section://root".into()),
            parent_id: None,
            title: "Root".into(),
            level: 1,
            content: content.into(),
            location: Location {
                section_path: vec!["Root".into()],
                ..Location::default()
            },
            children: vec![],
        }],
    }
}

fn assert_table(content: &str) {
    let document = document_with_media_type(content, "application/pdf");
    let set = document.sentence_text_units();

    assert!(set.units.is_empty());
    assert_eq!(set.coverage.len(), 1);
    assert_eq!(set.coverage[0].content_class, ParagraphContentClass::Table);
    assert_eq!(
        set.coverage[0].eligibility,
        SentenceEligibility::CoarseParagraphOnly
    );
    assert_eq!(
        set.coverage[0].coarse_only_chars,
        set.coverage[0].paragraph_chars
    );
}

/// A header row over a caption line over four numeric rows. The numeric share (0.66) clears even
/// PDF-7a's 0.60, so only the second-line caption scan makes this a table.
const CAPTION_ON_SECOND_LINE: &str = "Group    alpha   s.e.    t\n\
                                      Table 7 CH-3 alphas and standard errors\n\
                                      CH-3     0.11    0.03    3.67\n\
                                      CH-5     0.19    0.05    3.80\n\
                                      All      0.27    0.04    6.75";

#[test]
fn a_pdf_caption_on_the_second_line_over_a_numeric_body_is_a_table() {
    assert_table(CAPTION_ON_SECOND_LINE);
}

#[test]
fn the_same_second_line_caption_stays_prose_in_plain_text() {
    // PDF-only, like the guard: a plain-text block keeps today's class and verdict.
    let document = document_with_media_type(CAPTION_ON_SECOND_LINE, "text/plain");
    let set = document.sentence_text_units();

    assert_eq!(
        set.coverage[0].content_class,
        ParagraphContentClass::ProseOrUnknown
    );
}

/// A header-row table: the caption leads, the body is a header row of words over two numeric
/// rows. Its numeric share is 0.54 — above the new 0.40 bar, below PDF-7a's 0.60 — so only the
/// bar drop makes this a table.
const HEADER_ROW_TABLE: &str = "Table 4 Relation classification on the test split\n\
                                Relationship   SPO   Class   F1\n\
                                direct         0.87  0.81    0.84\n\
                                inverse        0.72  0.68    0.70\n\
                                symmetric      0.64  0.59    0.61";

#[test]
fn a_pdf_header_row_table_is_a_table() {
    assert_table(HEADER_ROW_TABLE);
}

#[test]
fn the_same_header_row_table_stays_prose_in_plain_text() {
    let document = document_with_media_type(HEADER_ROW_TABLE, "text/plain");
    let set = document.sentence_text_units();

    assert_eq!(
        set.coverage[0].content_class,
        ParagraphContentClass::ProseOrUnknown
    );
}

#[test]
fn a_pdf_prose_paragraph_that_mentions_a_table_on_its_second_line_stays_prose() {
    // "Table 3" opens the second line, so the caption scan matches, but the body is prose: the
    // numeric share (0.17) keeps the block's class and its sentences.
    let document = document_with_media_type(
        "Our estimates are stable across the three samples.\n\
         Table 3 reports the second specification, which differs only in the sample window.\n\
         We therefore prefer the simpler specification.",
        "application/pdf",
    );
    let set = document.sentence_text_units();

    assert_eq!(
        set.coverage[0].content_class,
        ParagraphContentClass::ProseOrUnknown
    );
    assert_eq!(set.coverage[0].eligibility, SentenceEligibility::Eligible);
    assert_eq!(set.units.len(), 3);
}

#[test]
fn a_pdf_caption_line_over_a_prose_body_on_the_second_line_stays_prose() {
    let document = document_with_media_type(
        "The first column holds the treatment group and the second the control.\n\
         Table 3 reports the second specification, which differs only in the sample window.\n\
         Both are stable across the window.",
        "application/pdf",
    );
    let set = document.sentence_text_units();

    assert_eq!(
        set.coverage[0].content_class,
        ParagraphContentClass::ProseOrUnknown
    );
    assert_eq!(set.coverage[0].eligibility, SentenceEligibility::Eligible);
    assert_eq!(set.units.len(), 3);
}

#[test]
fn a_pdf_caption_under_a_heading_stays_prose() {
    // The first line is a heading, not a row of cells: the caption under it is inside a paragraph
    // the extractor merged, and the block keeps its prose class and its sentences. (The numeric
    // share here is 0.64, so only the header-row test keeps this block out of `table`.)
    let document = document_with_media_type(
        "A. Experimental Setup\n\
         Table 7 CH-3 alphas and standard errors\n\
         CH-3     0.11    0.03    3.67\n\
         CH-5     0.19    0.05    3.80\n\
         All      0.27    0.04    6.75",
        "application/pdf",
    );
    let set = document.sentence_text_units();

    assert_eq!(
        set.coverage[0].content_class,
        ParagraphContentClass::ProseOrUnknown
    );
}

#[test]
fn a_pdf_caption_on_the_third_line_is_not_the_block_label() {
    // Only the first two lines may label the block; a caption under the header row and its first
    // data row is body text.
    let document = document_with_media_type(
        "Group    alpha   s.e.    t\n\
         CH-3     0.11    0.03    3.67\n\
         Table 7 CH-3 alphas and standard errors\n\
         CH-5     0.19    0.05    3.80",
        "application/pdf",
    );
    let set = document.sentence_text_units();

    assert_eq!(
        set.coverage[0].content_class,
        ParagraphContentClass::ProseOrUnknown
    );
}

#[test]
fn a_pdf_numeric_block_with_no_caption_line_stays_prose() {
    // The bar drop alone is not enough: without a caption marker in the first two lines the block
    // keeps its class.
    let document = document_with_media_type(
        "Group    alpha   s.e.    t\n\
         CH-3     0.11    0.03    3.67\n\
         CH-5     0.19    0.05    3.80\n\
         All      0.27    0.04    6.75",
        "application/pdf",
    );
    let set = document.sentence_text_units();

    assert_eq!(
        set.coverage[0].content_class,
        ParagraphContentClass::ProseOrUnknown
    );
}
