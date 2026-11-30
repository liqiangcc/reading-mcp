//! The segmentation guard's eligibility verdict, rehearsed outside the segmentation itself
//! (pgf PR-2, MCP-82).
//!
//! `paragraph_is_sentence_eligible` answers the question the PDF page-break join needs before
//! it merges two pages into one paragraph: would this text, as one fallback PDF paragraph,
//! segment into sentences, or would the missing-space/bibliographic guard keep it coarse? The
//! logic is the same sequence the segmentation runs for a `ProseOrUnknown` fallback paragraph
//! of a PDF — the per-paragraph glue count, the document/paragraph name exemption and the
//! per-sentence re-check — so a join decision can be made on the verdict the merged paragraph
//! will actually get, not on a guess. The duplication is deliberate: the rehearsal borrows the
//! same `pub(crate)` counting functions rather than copying their rules.

use crate::domain::NormalizedTextRange;

use super::segmentation::{
    FallbackGuardProfile, classify_fallback_paragraph_content, contains_doubled_character_token,
    count_glue_events, has_bibliographic_metadata_run, looks_like_caption_table_block,
    paragraph_is_references_block, repeated_name_tokens, sentence_ranges,
};

use super::text_unit::ParagraphContentClass;

/// The same threshold the segmentation uses: `MIN_MISSING_SPACE_GLUE_EVENTS`.
const MIN_MISSING_SPACE_GLUE_EVENTS: usize = 3;

/// Whether `text`, read as one fallback paragraph of a PDF, would be sentenced rather than
/// kept coarse. Mirrors the PDF-prose branch of the segmentation's eligibility decision:
/// non-prose classes are out (the join only sees prose), the doubled-token and bibliographic
/// rules refuse outright, and the glue count is re-checked per sentence with the repeated-name
/// exemption exactly as the segmentation does it. The name set is the paragraph's own: the
/// document-wide set the segmentation builds can only exempt more, so a verdict computed with
/// the smaller set never claims eligibility the real segmentation would deny.
pub(crate) fn paragraph_is_sentence_eligible(text: &str) -> bool {
    if text.trim().is_empty() {
        return true;
    }
    if classify_fallback_paragraph_content(text) != ParagraphContentClass::ProseOrUnknown {
        return false;
    }
    let guard = FallbackGuardProfile::PdfProse;
    // The PDF-7a caption-table verdict of #334 runs before the guard in the segmentation and
    // turns the paragraph coarse without any guard evidence, so the rehearsal must mirror it:
    // a caption line over a numeric body is a table, and a table is never sentenced.
    if looks_like_caption_table_block(text) {
        return false;
    }
    let references_block = paragraph_is_references_block(text, guard);
    if contains_doubled_character_token(text)
        || (has_bibliographic_metadata_run(text, guard) && !references_block)
    {
        return false;
    }
    let chars = text.chars().collect::<Vec<_>>();
    if count_glue_events(&chars, true, None) < MIN_MISSING_SPACE_GLUE_EVENTS {
        return true;
    }
    let names = repeated_name_tokens(&chars);
    let repeated = (!names.is_empty()).then_some(&names);
    if count_glue_events(&chars, true, repeated) < MIN_MISSING_SPACE_GLUE_EVENTS {
        return true;
    }
    // The per-sentence re-check: the paragraph stays eligible unless one of its own sentences
    // carries the missing-space count. `pdf_sentence_rules = false` matches the segmentation's
    // verdict ranges exactly.
    let Ok(whole) = NormalizedTextRange::new(0, chars.len()) else {
        return true;
    };
    let ranges = sentence_ranges(text, whole, false);
    !ranges.iter().any(|range| {
        range.slice(text).is_ok_and(|sentence| {
            let sentence_chars = sentence.chars().collect::<Vec<_>>();
            count_glue_events(&sentence_chars, true, repeated) >= MIN_MISSING_SPACE_GLUE_EVENTS
        })
    })
}

#[cfg(test)]
mod tests {
    use super::paragraph_is_sentence_eligible;

    #[test]
    fn clean_prose_is_eligible() {
        assert!(paragraph_is_sentence_eligible(
            "The model includes the market factor as well as size and value factors"
        ));
    }

    #[test]
    fn glued_prose_is_not_eligible() {
        let glued = "firstStrongInference secondStrongInference thirdStrongInference";
        assert!(!paragraph_is_sentence_eligible(glued));
    }

    #[test]
    fn scattered_events_do_not_add_up_across_sentences() {
        // One glue junction per sentence never concentrates in a single sentence, so the
        // per-sentence re-check keeps the paragraph eligible.
        let text = "Alpha betaGamma delta. Epsilon zetaEta theta. Iota kappaLambda mu.";
        assert!(paragraph_is_sentence_eligible(text));
    }
}
