// PDF-7d, issue #232: a references block is not a masthead, and a masthead needs a strong marker.
//
// `has_bibliographic_metadata_run` is the right rule for a journal masthead and the wrong one for
// a citation list: a reference line with a year, a volume, pages and a DOI is four markers in ten
// words, and nothing in it is glued. In a PDF, a references block - a `References` section, a
// paragraph that carries the heading (`R EFERENCES`), or a `[n]` citation list with two strong
// markers - no longer fires that rule; the glue rules still judge each sentence. Outside a
// references block the rule now needs a strong marker (a volume/number/pages word with its
// number, a DOI or URL, or a rights marker) or a paragraph short enough to be a two-line header.
// Every other format keeps today's behaviour.

use std::collections::BTreeMap;

use reading_mcp::domain::{
    ContentHash, Document, DocumentId, DocumentSource, Location, MediaType, ParagraphContentClass,
    Section, SectionId, SentenceEligibility,
};

fn section(title: &str, content: &str) -> Section {
    Section {
        id: SectionId(format!(
            "section://{}",
            title.to_lowercase().replace(' ', "-")
        )),
        parent_id: None,
        title: title.into(),
        level: 1,
        content: content.into(),
        location: Location {
            section_path: vec![title.into()],
            ..Location::default()
        },
        children: vec![],
    }
}

fn document_with_sections(sections: Vec<Section>) -> Document {
    Document {
        id: DocumentId("doc:pdf7d-references".into()),
        source: DocumentSource("memory:pdf7d-references".into()),
        title: "PDF-7d references block".into(),
        media_type: MediaType("application/pdf".into()),
        content_hash: ContentHash("sha256:raw".into()),
        metadata: BTreeMap::new(),
        root_sections: sections,
    }
}

fn document_with_content(content: &str) -> Document {
    document_with_sections(vec![section("Introduction", content)])
}

/// The masthead the bibliographic rule was written for: a volume, a number, a date and pages
/// reach four markers in ten words, and three of them are strong.
const SCIENCE_MASTHEAD: &str = "Science, New Series, Vol.146, No.3642 (Oct.16,1964), pp.347-353";

/// A masthead in body prose is still refused. In a references block it is a citation, so the
/// bibliographic rule does not fire and the paragraph is split as ordinary prose.
#[test]
fn a_masthead_stays_coarse_in_an_introduction_and_is_eligible_in_a_references_section() {
    let introduction = document_with_content(SCIENCE_MASTHEAD);
    let set = introduction.sentence_text_units();
    assert!(set.units.is_empty());
    assert_eq!(set.coverage.len(), 1);
    assert_eq!(
        set.coverage[0].eligibility,
        SentenceEligibility::CoarseParagraphOnly
    );
    assert_eq!(
        set.coverage[0].coarse_only_chars,
        set.coverage[0].paragraph_chars
    );

    let references = document_with_sections(vec![section("References", SCIENCE_MASTHEAD)]);
    let set = references.sentence_text_units();
    assert_eq!(set.coverage.len(), 1);
    assert_eq!(
        set.coverage[0].content_class,
        ParagraphContentClass::ProseOrUnknown
    );
    assert_eq!(set.coverage[0].eligibility, SentenceEligibility::Eligible);
    assert_eq!(set.coverage[0].coarse_only_chars, 0);
    assert_eq!(set.units.len(), 1);
    assert_eq!(set.units[0].text, SCIENCE_MASTHEAD);
}

/// A numbered citation list is a references block by its own shape, even when the section title
/// is not `References`. Each entry ends in its own terminal punctuation, so each is one sentence.
#[test]
fn a_numbered_citation_list_is_one_citation_per_sentence() {
    let document = document_with_sections(vec![section(
        "Conclusion",
        "[1] A. Author, \"An invented title,\" in Proceedings of the Test Conference, volume 12, \
         pages 45-56, 2020, doi:10.1000/alpha. [2] B. Writer, \"Another invented title,\" \
         Journal of Examples, volume 3, pages 7-18, 2021, doi:10.1000/beta.",
    )]);
    let set = document.sentence_text_units();

    assert_eq!(set.coverage.len(), 1);
    assert_eq!(set.coverage[0].eligibility, SentenceEligibility::Eligible);
    assert_eq!(set.coverage[0].coarse_only_chars, 0);
    assert_eq!(set.units.len(), 2);
    assert_eq!(
        set.units[0].text,
        "[1] A. Author, \"An invented title,\" in Proceedings of the Test Conference, volume 12, \
         pages 45-56, 2020, doi:10.1000/alpha."
    );
    assert_eq!(
        set.units[1].text,
        "[2] B. Writer, \"Another invented title,\" Journal of Examples, volume 3, pages 7-18, \
         2021, doi:10.1000/beta."
    );
}

/// The running head plus a volume in the next sentence is the shape the strong-marker rule keeps
/// refusing in body prose. It sits at the top of a references block here, so the block rule frees
/// it and the reader gets its sentences.
const RUNNING_HEAD_AND_VOLUME: &str =
    "SIGIR '24, July 14-18, 2024, Washington, USA. Volume 12, Number 3, pages 45-56, 2024.";

#[test]
fn a_running_head_and_a_volume_in_a_references_section_is_eligible() {
    let body = document_with_content(RUNNING_HEAD_AND_VOLUME);
    let set = body.sentence_text_units();
    assert!(set.units.is_empty());
    assert_eq!(
        set.coverage[0].eligibility,
        SentenceEligibility::CoarseParagraphOnly
    );

    let references = document_with_sections(vec![section("References", RUNNING_HEAD_AND_VOLUME)]);
    let set = references.sentence_text_units();
    assert_eq!(set.coverage[0].eligibility, SentenceEligibility::Eligible);
    assert_eq!(set.coverage[0].coarse_only_chars, 0);
    assert_eq!(set.units.len(), 2);
    assert_eq!(
        set.units[0].text,
        "SIGIR '24, July 14-18, 2024, Washington, USA."
    );
    assert_eq!(set.units[1].text, "Volume 12, Number 3, pages 45-56, 2024.");
}

/// A real masthead still refuses in body prose: the best window reaches four markers and carries
/// strong ones (`Vol.146`, `No.3642`, `pp.347-353`), which is what the density rule is for.
#[test]
fn a_science_masthead_still_refuses() {
    let document =
        document_with_content("Science, New Series, Vol.146, No.3642 (Oct.16,1964), pp.347-353");
    let set = document.sentence_text_units();

    assert!(set.units.is_empty());
    assert_eq!(set.coverage.len(), 1);
    assert_eq!(
        set.coverage[0].eligibility,
        SentenceEligibility::CoarseParagraphOnly
    );
    assert_eq!(
        set.coverage[0].coarse_only_chars,
        set.coverage[0].paragraph_chars
    );
}

/// A long paragraph whose only markers are dates is a running head or date-dense prose, not a
/// masthead: it reaches four markers but no strong marker, so the paragraph is freed. The same
/// paragraph with a volume in that window keeps its strong marker and stays coarse.
const DATE_DENSE_TAIL: &str = "the committee met to review the record of the previous cycle and \
                               to plan the next one, and it produced a long report about the \
                               schedule, the budget, the staffing and the open questions that \
                               remained at the end of the review, which the chair circulated to \
                               every member before the following meeting so that each of them \
                               could comment in writing before the vote was taken at the end of \
                               that month.";

#[test]
fn a_long_date_dense_paragraph_is_not_a_masthead_without_a_strong_marker() {
    let date_run = "January 2000 February 2001 March 2002 April 2003";
    let without_volume = format!("{date_run} {DATE_DENSE_TAIL}");
    assert!(without_volume.chars().count() >= 400);
    let document = document_with_content(&without_volume);
    let set = document.sentence_text_units();
    assert_eq!(set.coverage[0].eligibility, SentenceEligibility::Eligible);
    assert_eq!(set.coverage[0].coarse_only_chars, 0);

    let with_volume = format!("{date_run} Vol. 12 {DATE_DENSE_TAIL}");
    let document = document_with_content(&with_volume);
    let set = document.sentence_text_units();
    assert!(set.units.is_empty());
    assert_eq!(
        set.coverage[0].eligibility,
        SentenceEligibility::CoarseParagraphOnly
    );
}

/// The heading line is the other way a reader finds the block: `R EFERENCES` is LaTeX
/// letterspacing, and the extractor can leave the heading at the top of the paragraph it opens.
#[test]
fn a_letterspaced_references_heading_line_marks_the_block() {
    let document = document_with_sections(vec![section(
        "Conclusion",
        "R EFERENCES\nScience, New Series, Vol.146, No.3642 (Oct.16,1964), pp.347-353.",
    )]);
    let set = document.sentence_text_units();

    assert_eq!(set.coverage[0].eligibility, SentenceEligibility::Eligible);
    assert_eq!(set.coverage[0].coarse_only_chars, 0);
    assert_eq!(set.units.len(), 1);
    assert_eq!(
        set.units[0].text,
        "R EFERENCES\nScience, New Series, Vol.146, No.3642 (Oct.16,1964), pp.347-353."
    );
}

/// The block rule is PDF-only: the same references section in plain text keeps today's guard.
#[test]
fn a_references_section_still_refuses_in_plain_text() {
    let mut document = document_with_sections(vec![section("References", SCIENCE_MASTHEAD)]);
    document.media_type = MediaType("text/plain".into());
    let set = document.sentence_text_units();

    assert!(set.units.is_empty());
    assert_eq!(
        set.coverage[0].eligibility,
        SentenceEligibility::CoarseParagraphOnly
    );
}
