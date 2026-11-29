// PDF-7e, issue #232: the repeated-name exemption is a property of the document, not of the
// paragraph. PDF-6e/7c exempt a `lower_upper` junction when its token repeats inside the
// paragraph; a name the paper is about, though, usually appears once per paragraph and many
// times per document (`arXiv`, `ParSQuAD`, `DeepLabV3`, `MapReduce`, `PhysRevLett`), so those
// paragraphs stayed coarse. One pass over the whole document's text now builds the set.
//
// Only `lower_upper` may consult it: applied to every junction kind, a repeated symbol would
// free the math of a formula-heavy PDF, which is a regression. A PDF-only change, like
// PDF-6d/6e/6f/7c: every other format keeps the guard exactly as #139 wrote it.

use std::collections::BTreeMap;

use reading_mcp::domain::{
    ContentHash, Document, DocumentId, DocumentSource, Location, MediaType, ParagraphContentClass,
    Section, SectionId, SentenceEligibility,
};

/// A document whose sections are root-level siblings, so a name can occur once in one
/// paragraph and twice in the document.
fn document_with_sections(sections: &[(&str, &str)], media_type: &str) -> Document {
    Document {
        id: DocumentId("doc:pdf7e-guard".into()),
        source: DocumentSource("memory:pdf7e-guard".into()),
        title: "PDF-7e guard".into(),
        media_type: MediaType(media_type.into()),
        content_hash: ContentHash("sha256:raw".into()),
        metadata: BTreeMap::new(),
        root_sections: sections
            .iter()
            .enumerate()
            .map(|(index, (title, content))| Section {
                id: SectionId(format!("section://s{index}")),
                parent_id: None,
                title: (*title).into(),
                level: 1,
                content: (*content).into(),
                location: Location {
                    section_path: vec![(*title).into()],
                    ..Location::default()
                },
                children: vec![],
            })
            .collect(),
    }
}

fn eligibility(document: &Document) -> Vec<SentenceEligibility> {
    document
        .sentence_text_units()
        .coverage
        .iter()
        .map(|coverage| coverage.eligibility)
        .collect()
}

// ---------------------------------------------------------------------------------------------
// A name that repeats in the document is not glue.
// ---------------------------------------------------------------------------------------------

/// Three names, each once in this paragraph and once more in the next section: three
/// `lower_upper` junctions, so the guard used to hand the whole paragraph back. `TensorFlow`
/// occurs exactly once here and exactly twice in the document.
const FRAMEWORKS: &str = "TensorFlow, PyTorch and OpenVINO are the three frameworks we compare. \
                          Every model uses the same split.";
const FRAMEWORKS_AGAIN: &str = "The appendix names TensorFlow, PyTorch and OpenVINO once more.";

#[test]
fn a_pdf_paragraph_of_a_document_repeated_name_is_split() {
    assert_eq!(FRAMEWORKS.matches("TensorFlow").count(), 1);
    assert_eq!(
        format!("{FRAMEWORKS}{FRAMEWORKS_AGAIN}")
            .matches("TensorFlow")
            .count(),
        2
    );
    let document = document_with_sections(
        &[("Introduction", FRAMEWORKS), ("Appendix", FRAMEWORKS_AGAIN)],
        "application/pdf",
    );
    let set = document.sentence_text_units();

    assert_eq!(set.coverage.len(), 2);
    assert_eq!(
        set.coverage[0].content_class,
        ParagraphContentClass::ProseOrUnknown
    );
    assert_eq!(set.coverage[0].eligibility, SentenceEligibility::Eligible);
    assert_eq!(set.coverage[0].coarse_only_chars, 0);
    let first: Vec<&str> = set
        .units
        .iter()
        .filter(|unit| unit.owner_section_id == SectionId("section://s0".into()))
        .map(|unit| unit.text.as_str())
        .collect();
    assert_eq!(
        first,
        vec![
            "TensorFlow, PyTorch and OpenVINO are the three frameworks we compare.",
            "Every model uses the same split.",
        ]
    );
}

/// The all-formats profile keeps today's behaviour: the same three junctions still count in
/// plain text and in Markdown, because there the exemption has never existed.
#[test]
fn the_same_document_repeated_name_text_stays_coarse_in_plain_text() {
    let document = document_with_sections(
        &[("Introduction", FRAMEWORKS), ("Appendix", FRAMEWORKS_AGAIN)],
        "text/plain",
    );
    let set = document.sentence_text_units();

    assert!(set.units.is_empty());
    assert_eq!(
        set.coverage[0].eligibility,
        SentenceEligibility::CoarseParagraphOnly
    );
    assert_eq!(
        set.coverage[0].coarse_only_chars,
        set.coverage[0].paragraph_chars
    );
}

#[test]
fn the_same_document_repeated_name_text_stays_coarse_in_markdown() {
    let document = document_with_sections(
        &[("Introduction", FRAMEWORKS), ("Appendix", FRAMEWORKS_AGAIN)],
        "text/markdown",
    );
    let set = document.sentence_text_units();

    assert!(set.units.is_empty());
    assert_eq!(
        set.coverage[0].eligibility,
        SentenceEligibility::CoarseParagraphOnly
    );
}

/// The sibling: `NaturalQuestions` is two words the PDF really separates (`Natural |
/// Questions`), so it is the one junction the document set must never clear. It occurs once in
/// the whole document, as do the two other merged names in the same sentence, so all three
/// still count and the paragraph stays coarse.
const MERGED_NAMES: &str = "The NaturalQuestions corpus and the LiuRobert split and the \
                            ChinaJianan table are all merged in the PDF text.";
const MERGED_NAMES_AGAIN: &str = "A clean sentence follows in the second section.";

#[test]
fn a_pdf_paragraph_of_a_merged_name_that_occurs_once_stays_coarse() {
    assert_eq!(MERGED_NAMES.matches("NaturalQuestions").count(), 1);
    assert_eq!(
        format!("{MERGED_NAMES}{MERGED_NAMES_AGAIN}")
            .matches("NaturalQuestions")
            .count(),
        1
    );
    let document = document_with_sections(
        &[
            ("Introduction", MERGED_NAMES),
            ("Appendix", MERGED_NAMES_AGAIN),
        ],
        "application/pdf",
    );
    let set = document.sentence_text_units();

    assert_eq!(set.coverage.len(), 2);
    assert_eq!(
        set.coverage[0].eligibility,
        SentenceEligibility::CoarseParagraphOnly
    );
    assert_eq!(
        set.coverage[0].coarse_only_chars,
        set.coverage[0].paragraph_chars
    );
    assert_eq!(set.coverage[1].eligibility, SentenceEligibility::Eligible);
}

/// The exemption removes only the name-shaped junction: `NaturalQuestions` and the other two
/// merged names count, and so does the real glue around them.
#[test]
fn a_document_repeated_name_does_not_clear_the_real_glue_in_the_same_sentence() {
    let document = document_with_sections(
        &[
            (
                "Introduction",
                "TensorFlow and NaturalQuestions and LiuRobert and PyTorch and ChinaJianan and \
                 OpenVINO are merged here.",
            ),
            (
                "Appendix",
                "The appendix names TensorFlow, PyTorch and OpenVINO once more.",
            ),
        ],
        "application/pdf",
    );
    let set = document.sentence_text_units();

    // Three of the six junctions are document-repeated names; the three merged names
    // (`NaturalQuestions`, `LiuRobert`, `ChinaJianan`) occur once and keep the sentence refused.
    assert_eq!(
        set.coverage[0].eligibility,
        SentenceEligibility::CoarseParagraphOnly
    );
}

// ---------------------------------------------------------------------------------------------
// Only `lower_upper`: a repeated symbol in another junction kind still counts.
// ---------------------------------------------------------------------------------------------

/// A `2311.05131`-like line: the PDF spaces the math and the extractor glues `:T`, `:A`, `:C`.
/// The symbols repeat all over the document, but the junction kind is `punct_upper`, so nothing
/// is exempt and the paragraph stays coarse. Applied to every kind, the document set would free
/// it - the regression the rule must not have.
const MATH: &str = "We define the maps F :T Ñ K and G :A Ñ B and H :C Ñ D on the space.";
const MATH_AGAIN: &str = "The appendix repeats F :T Ñ K and G :A Ñ B and H :C Ñ D once more.";

#[test]
fn a_pdf_paragraph_of_repeated_math_symbols_stays_coarse() {
    let document = document_with_sections(
        &[("Chapter 1", MATH), ("Chapter 2", MATH_AGAIN)],
        "application/pdf",
    );
    let set = document.sentence_text_units();

    assert!(set.units.is_empty());
    assert_eq!(
        set.coverage[0].eligibility,
        SentenceEligibility::CoarseParagraphOnly
    );
}

/// The sharpest form of the same rule: `NewSeries` is a name-shaped token that repeats in the
/// document, and the token even contains a `lower_upper` junction (`wS`), but the junction the
/// guard counts is `,N` - `punct_upper`. All three occurrences keep counting.
#[test]
fn a_document_repeated_name_in_another_junction_kind_stays_coarse() {
    let document = document_with_sections(
        &[
            (
                "Masthead",
                "Vol.146,NewSeries,No.3642 and Vol.147,NewSeries,No.3643 and \
                 Vol.148,NewSeries,No.3644 appear on the page.",
            ),
            ("Body", "A clean sentence follows in the second section."),
        ],
        "application/pdf",
    );
    let set = document.sentence_text_units();

    assert_eq!(set.coverage.len(), 2);
    assert_eq!(
        set.coverage[0].eligibility,
        SentenceEligibility::CoarseParagraphOnly
    );
    assert_eq!(set.coverage[1].eligibility, SentenceEligibility::Eligible);
}

// ---------------------------------------------------------------------------------------------
// The document set is shared by every paragraph, and the paragraph set still applies.
// ---------------------------------------------------------------------------------------------

/// A name that repeats in the document is exempt in every paragraph that carries it, not only
/// in the paragraph where the second occurrence happens to be.
#[test]
fn every_paragraph_carrying_a_document_repeated_name_is_split() {
    let document = document_with_sections(
        &[
            (
                "First",
                "TensorFlow is the framework. TensorFlow trains every model. TensorFlow serves \
                 the deployment.",
            ),
            (
                "Second",
                "TensorFlow, PyTorch and OpenVINO are compared in the appendix.",
            ),
            (
                "Third",
                "The appendix names TensorFlow, PyTorch and OpenVINO once more.",
            ),
        ],
        "application/pdf",
    );
    let set = document.sentence_text_units();

    assert_eq!(
        eligibility(&document),
        vec![
            SentenceEligibility::Eligible,
            SentenceEligibility::Eligible,
            SentenceEligibility::Eligible,
        ]
    );
    assert_eq!(set.coverage[0].coarse_only_chars, 0);
}

/// The paragraph-local exemption PDF-6e/7c shipped is unchanged: a name that repeats inside one
/// paragraph of a one-paragraph document is still a name.
#[test]
fn a_name_repeated_inside_one_paragraph_is_still_not_glue() {
    let document = document_with_sections(
        &[(
            "Only",
            "TensorFlow is the framework. TensorFlow trains every model. TensorFlow serves the \
             deployment.",
        )],
        "application/pdf",
    );
    let set = document.sentence_text_units();

    assert_eq!(set.coverage[0].eligibility, SentenceEligibility::Eligible);
    assert_eq!(set.units.len(), 3);
}
