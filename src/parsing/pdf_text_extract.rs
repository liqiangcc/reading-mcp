//! PDF text extraction with the spacing semantics of the PDF number type.
//!
//! This is lopdf 0.44's content walk, kept in process and byte-for-byte compatible except for
//! one correction: numeric entries in a `TJ` array are spacing adjustments whether the lexer
//! spelled them as integers (`-300`) or reals (`-300.004`). pdfTeX writes justified text both
//! ways. Treating only the integer spelling as a possible word gap joins the words around every
//! real-valued adjustment.
//!
//! A gap between two CJK characters is never a word boundary, so no space is inserted there:
//! CJK fonts encode justification and compressed punctuation as large negative adjustments.
//!
//! The walk keeps the font encodings of the whole document (`FontEncodings`) instead of
//! resolving one per page, and decodes a one-byte `/ToUnicode` CMap through a table
//! (`CodeTable`) instead of lopdf's generic four-byte walk.  Both produce the same text; the
//! second falls back to lopdf for a run the table cannot answer.

use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;

use lopdf::content::{Content, Operation};
use lopdf::{Dictionary, Document as LopdfDocument, Encoding, Error, Object, ObjectId, Result};

/// lopdf's long-standing word-gap threshold, in thousandths of a text-space unit. A negative
/// adjustment moves the next glyph forward, so `-300` is a 0.3 em extra gap; small positive and
/// negative values are ordinary kerning and never reach this threshold.
const TJ_WORD_GAP_THRESHOLD: f32 = 100.0;

/// One document's page text walk, keeping the font encodings it has already
/// resolved: the caller walks the pages one at a time, so the memo has to live
/// across those calls to be worth anything.
pub(super) struct TextWalk<'a> {
    pdf: &'a LopdfDocument,
    pages: BTreeMap<u32, lopdf::ObjectId>,
    encodings: FontEncodings<'a>,
}

impl<'a> TextWalk<'a> {
    pub(super) fn new(pdf: &'a LopdfDocument) -> Self {
        Self {
            pdf,
            pages: pdf.get_pages(),
            encodings: FontEncodings::default(),
        }
    }

    /// The page text chunks of `page_numbers`, with the same chunk boundaries,
    /// error ordering and decompression limit as
    /// `Document::extract_text_chunks_with_limit`.
    pub(super) fn chunks(
        &mut self,
        page_numbers: &[u32],
        max_decompressed_size: usize,
    ) -> Vec<Result<String>> {
        page_numbers
            .iter()
            .flat_map(|page_number| {
                match extract_text_chunks_from_page(
                    self.pdf,
                    &self.pages,
                    *page_number,
                    max_decompressed_size,
                    &mut self.encodings,
                ) {
                    Ok(chunks) => chunks,
                    Err(error) => vec![Err(error)],
                }
            })
            .collect()
    }
}

/// The encodings of the fonts one document puts on its pages, resolved once per
/// font instead of once per page.
///
/// A font dictionary is shared by every page that sets it, so the page walk used
/// to rebuild its encoding on every page that draws text with it, and a CMap is
/// expensive to parse: 0.2 to 0.8 ms for the 256-code CMaps of a pdfTeX
/// document, against microseconds for a `/Differences` map.  The key is the
/// dictionary's address, which is stable for as long as the document is not
/// mutated, the same key `pdf_layout::FontEncodingMemo` uses.
///
/// A simple font whose only encoding source is its `/ToUnicode` decodes the same
/// as every other font that references that stream, so those share one parse.
#[derive(Default)]
struct FontEncodings<'a> {
    resolved: HashMap<usize, Rc<ResolvedEncoding<'a>>>,
    shared: HashMap<ObjectId, Rc<ResolvedEncoding<'a>>>,
}

/// One font's encoding and, when it decodes through a `/ToUnicode` CMap, the
/// table that answers a one-byte text run.
struct ResolvedEncoding<'a> {
    encoding: Encoding<'a>,
    table: Option<CodeTable>,
}

impl<'a> ResolvedEncoding<'a> {
    /// An encoding with no CMap table, decoded by lopdf.
    #[cfg(test)]
    fn plain(encoding: Encoding<'a>) -> Self {
        Self {
            encoding,
            table: None,
        }
    }

    /// Decode one string operand, through the CMap table when it answers the run.
    fn write_text(&self, bytes: &[u8], text: &mut String) -> Result<()> {
        let start = text.len();
        if let Some(table) = &self.table
            && table.decode_into(bytes, text)
        {
            scrub_controls(text, start);
            return Ok(());
        }
        self.encoding.write_to_string(bytes, text)?;
        scrub_controls(text, start);
        Ok(())
    }
}

/// A `/ToUnicode` CMap can name U+0000 for a glyph, and lopdf writes the NUL through: one
/// corpus document maps its period glyph that way in two Type0 fonts, and its text carried
/// 7,760 U+0000.  A control character is not text - it breaks tokenisation, the lexical index
/// and JSON round-trips - so every C0 control that is not a text whitespace character becomes
/// a space, which keeps the word boundary the glyph stood at.
fn scrub_controls(text: &mut String, start: usize) {
    if !text[start..].chars().any(forbidden_control) {
        return;
    }
    let scrubbed: String = text[start..]
        .chars()
        .map(|c| if forbidden_control(c) { ' ' } else { c })
        .collect();
    text.truncate(start);
    text.push_str(&scrubbed);
}

fn forbidden_control(c: char) -> bool {
    matches!(c, '\u{0}'..='\u{1f}' | '\u{7f}')
        && !matches!(c, '\t' | '\n' | '\r' | '\u{b}' | '\u{c}')
}

impl<'a> FontEncodings<'a> {
    /// The font's encoding, or the error lopdf raised for it.  An error is not
    /// kept: it is reported on every page that sets the font, as it was before.
    fn resolve(
        &mut self,
        pdf: &'a LopdfDocument,
        font: &'a Dictionary,
        max_decompressed_bytes: usize,
    ) -> Result<Rc<ResolvedEncoding<'a>>> {
        let key = font as *const Dictionary as usize;
        if let Some(resolved) = self.resolved.get(&key) {
            return Ok(Rc::clone(resolved));
        }
        let shared_key = to_unicode_only(font);
        if let Some(shared) = shared_key.as_ref().and_then(|id| self.shared.get(id)) {
            let shared = Rc::clone(shared);
            self.resolved.insert(key, Rc::clone(&shared));
            return Ok(shared);
        }
        let encoding = font.get_font_encoding_with_limit(pdf, max_decompressed_bytes)?;
        let resolved = Rc::new(ResolvedEncoding {
            table: CodeTable::build(&encoding),
            encoding,
        });
        if let Some(id) = shared_key {
            self.shared.insert(id, Rc::clone(&resolved));
        }
        self.resolved.insert(key, Rc::clone(&resolved));
        Ok(resolved)
    }
}

/// A `/ToUnicode` CMap as a table of one character per one-byte code.
///
/// lopdf's generic walk accepts source codes of one to four bytes and re-encodes
/// the run to UTF-16 on every call: 611 ns for a ten-byte run against 26 ns for a
/// `/Differences` map, paid once per `Tj`/`TJ` string of the page text.  A CMap
/// that maps every one-byte code to at most one character - the CMaps this build
/// synthesises, and the one-byte CMaps of the corpus - is answered by a table
/// lookup, and a run with a byte the table does not hold is handed back to lopdf,
/// so the decoded text is unchanged.
struct CodeTable {
    /// One character per code, `None` for a code the CMap does not hold or that
    /// decodes to more than one character.
    single: [Option<char>; 256],
}

impl CodeTable {
    fn build(encoding: &Encoding<'_>) -> Option<Self> {
        let Encoding::UnicodeMapEncoding(map) = encoding else {
            return None;
        };
        let mut single = [None; 256];
        for code in 0_u16..=255 {
            let Some(units) = map.get(code as u32, 1) else {
                continue;
            };
            let mut chars = char::decode_utf16(units.iter().copied());
            if let (Some(Ok(character)), None) = (chars.next(), chars.next()) {
                single[code as usize] = Some(character);
            }
        }
        Some(Self { single })
    }

    /// Append the run's characters, or `false` and nothing at all when a byte is
    /// not in the table.
    fn decode_into(&self, bytes: &[u8], out: &mut String) -> bool {
        let start = out.len();
        for byte in bytes {
            match self.single[*byte as usize] {
                Some(character) => out.push(character),
                None => {
                    out.truncate(start);
                    return false;
                }
            }
        }
        true
    }
}

/// The `/ToUnicode` stream of a simple font that has no `/Encoding` to decode
/// with instead, the case where that stream alone decides the encoding.
fn to_unicode_only(font: &Dictionary) -> Option<ObjectId> {
    let subtype = font.get(b"Subtype").and_then(Object::as_name).ok()?;
    if subtype != b"Type1" && subtype != b"TrueType" {
        return None;
    }
    if font.get(b"Encoding").is_ok() {
        return None;
    }
    match font.get(b"ToUnicode").ok()? {
        Object::Reference(id) => Some(*id),
        _ => None,
    }
}

fn extract_text_chunks_from_page<'a>(
    pdf: &'a LopdfDocument,
    pages: &BTreeMap<u32, lopdf::ObjectId>,
    page_number: u32,
    max_decompressed_size: usize,
    encodings: &mut FontEncodings<'a>,
) -> Result<Vec<Result<String>>> {
    let mut chunks = Vec::new();
    let page_id = *pages
        .get(&page_number)
        .ok_or(Error::PageNumberNotFound(page_number))?;
    let fonts = pdf.get_page_fonts(page_id)?;
    let mut page_encodings: BTreeMap<Vec<u8>, Rc<ResolvedEncoding<'a>>> = BTreeMap::new();
    for (name, font) in fonts {
        match encodings.resolve(pdf, font, max_decompressed_size) {
            Ok(resolved) => {
                page_encodings.insert(name, resolved);
            }
            Err(error) => chunks.push(Err(error)),
        }
    }
    let content_data = pdf.get_page_content_with_limit(page_id, max_decompressed_size)?;
    let content = Content::decode(&content_data)?;

    let mut current_encoding = None;
    let mut current_text = String::new();
    let mut tail = TextTail::default();
    for operation in &content.operations {
        match operation.operator.as_ref() {
            "Tf" => {
                let current_font = operation
                    .operands
                    .first()
                    .ok_or_else(|| Error::Syntax("missing font operand".to_string()))?
                    .as_name();
                current_encoding = match current_font {
                    Ok(font) => page_encodings.get(font),
                    Err(error) => {
                        chunks.push(Err(error));
                        None
                    }
                };
                if !current_text.is_empty() {
                    tail.before_flush(&mut current_text);
                }
                if !current_text.is_empty() {
                    chunks.push(Ok(std::mem::take(&mut current_text)));
                }
            }
            "Tj" | "TJ" => {
                if let Some(encoding) = current_encoding
                    && let Err(error) =
                        collect_text(&mut current_text, encoding, &operation.operands, &mut tail)
                {
                    chunks.push(Err(error));
                }
            }
            "'" => {
                if let Some(encoding) = current_encoding {
                    tail.new_line(&mut current_text);
                    if let Err(error) =
                        collect_text(&mut current_text, encoding, &operation.operands, &mut tail)
                    {
                        chunks.push(Err(error));
                    }
                }
            }
            "\"" => {
                if let Some(encoding) = current_encoding {
                    tail.new_line(&mut current_text);
                    if let Some(string_operand) = operation.operands.get(2)
                        && let Err(error) = collect_text(
                            &mut current_text,
                            encoding,
                            std::slice::from_ref(string_operand),
                            &mut tail,
                        )
                    {
                        chunks.push(Err(error));
                    }
                }
            }
            "T*" | "ET" if !current_text.ends_with('\n') => {
                tail.new_line(&mut current_text);
            }
            // The pen moves without drawing: a `TJ` array boundary before a move to a new line
            // separates two runs the page really sets apart (`0 -13.549 Td`), so the space is
            // kept; a move that only advances on the same line continues the run.
            "Td" | "TD" => tail.pen_moved(operation),
            "Tm" => tail.text_matrix(operation),
            _ => {}
        }
    }
    if !current_text.is_empty() {
        chunks.push(Ok(current_text));
    }
    Ok(chunks)
}

/// Where one page's text currently ends, and what the walk owes the run that follows.
///
/// A `TJ` array boundary and a large negative `TJ` adjustment both separate two runs in the
/// content stream, but whether the page really draws a space there depends on the characters on
/// either side - and the next run, which supplies them, may sit in a later array, a later font or
/// a later chunk. So the walk records the gap and resolves it when the next run arrives, instead
/// of writing a space it may have to take back.
#[derive(Default)]
struct TextTail {
    /// The text ends in whitespace, so a gap needs no space of its own.
    whitespace: bool,
    /// The walk owes a space before the next run.
    pending_gap: bool,
    /// The text ends in a space the walk wrote at a `TJ` array boundary and has not decided yet:
    /// a `Td` may have moved the pen (a word gap) or the run may continue a number
    /// (`0.5%`, `10−12`), and only the next run's first character says which.
    separator: bool,
    /// The page moved the pen to a new line after that boundary, so a run that starts with a digit
    /// after a number's punctuation is a new block (`Theorem 4.2.` then `4.5.2`), not the rest of
    /// the number.
    new_line_move: bool,
    /// Where the last `Tm` put the pen, so the next one can tell an advance on the same baseline
    /// (`0.5` set run by run) from a new line. `None` once another operator moves the pen.
    matrix: Option<(f64, f64)>,
    /// The last two characters the walk wrote, ignoring an undecided separator: a `Tf` flush
    /// moves the run that decides it into a fresh chunk, so the text itself no longer holds them.
    last: [Option<char>; 2],
}

impl TextTail {
    /// Ends the line: a `'`, `"`, `T*` or `ET` moves to a new one.
    fn new_line(&mut self, text: &mut String) {
        if !text.ends_with('\n') {
            text.push('\n');
        }
        self.whitespace = true;
        self.separator = false;
        self.matrix = None;
        self.record("\n");
    }

    /// The gap that just ended is a word gap the walk owes the next run.
    fn owe_gap(&mut self) {
        // The separator's space is owed by this gap instead: `start_run` writes one space either
        // way, and never a second one after a space the text already ends with.
        self.pending_gap = true;
        self.separator = false;
        // A gap inside one array is a `TJ` adjustment: no positioning operator sits between the
        // two runs, so an earlier move to a new line says nothing about this gap.
        self.new_line_move = false;
    }

    /// The `TJ` array that just ended separates its run from the next one: a `Td` between them may
    /// have moved the pen, so the space is written here and taken back at the next run if it turns
    /// out to sit inside a number.
    fn end_array(&mut self, text: &mut String) {
        text.push(' ');
        self.whitespace = true;
        self.pending_gap = false;
        self.separator = true;
        self.new_line_move = false;
    }

    /// A `Td`/`TD` moves the pen without drawing. `pdfTeX` writes the advance of an intra-line move
    /// as a positive `dx` (`23.031 0 Td`, the period of `0.5`) and the return to the margin of a
    /// new line as a `dx` of zero or less (`0 -13.549 Td`), so only the latter separates blocks.
    fn pen_moved(&mut self, operation: &Operation) {
        self.matrix = None;
        let dx = operation.operands.first().and_then(number);
        if !matches!(dx, Some(dx) if dx > 0.0) {
            self.new_line_move = true;
        }
    }

    /// `Tm` sets the text matrix outright. Some producers place every run with one (`0.98 0 0 1
    /// 315.088 176.898 Tm` for the `9` of `0.9`), so the run continues the line when the matrix
    /// keeps the baseline and moves the pen to the right.
    fn text_matrix(&mut self, operation: &Operation) {
        let x = operation.operands.get(4).and_then(number);
        let y = operation.operands.get(5).and_then(number);
        let (Some(x), Some(y)) = (x, y) else {
            self.new_line_move = true;
            self.matrix = None;
            return;
        };
        let advanced = self
            .matrix
            .is_some_and(|(last_x, last_y)| last_y == y && x > last_x);
        if !advanced {
            self.new_line_move = true;
        }
        self.matrix = Some((x, y));
    }

    /// A `Tf` is about to flush the text into a chunk. The undecided separator goes with the
    /// chunk's last character, but the run that follows it is decoded into the next chunk, so the
    /// decision moves there: the space is taken out now and owed to that run instead.
    fn before_flush(&mut self, text: &mut String) {
        if self.separator && text.ends_with(' ') {
            text.pop();
            self.whitespace = text.chars().next_back().is_some_and(char::is_whitespace);
        }
    }

    /// Starts the next run, with the space it is owed unless the gap falls inside a word: between
    /// two CJK characters, or inside a number (`0.5%`, `10−12`).
    fn start_run(&mut self, text: &mut String, decoded: &str) {
        if decoded.is_empty() {
            return;
        }
        if self.separator {
            self.separator = false;
            if text.ends_with(' ') {
                if self.inside_number(decoded) {
                    text.pop();
                    self.whitespace = text.chars().next_back().is_some_and(char::is_whitespace);
                }
            } else if !self.whitespace
                && !starts_with_whitespace(decoded)
                && !self.inside_number(decoded)
            {
                text.push(' ');
            }
        }
        if self.pending_gap {
            if !self.whitespace
                && !starts_with_whitespace(decoded)
                && !self.joins_two_cjk(decoded)
                && !self.inside_number(decoded)
            {
                text.push(' ');
            }
            self.pending_gap = false;
        }
        text.push_str(decoded);
        self.whitespace = decoded.chars().next_back().is_some_and(char::is_whitespace);
        self.record(decoded);
    }

    /// The gap falls between two CJK characters, which is never a word boundary.
    fn joins_two_cjk(&self, decoded: &str) -> bool {
        self.last[1].is_some_and(is_cjk) && decoded.chars().next().is_some_and(is_cjk)
    }

    /// The gap falls inside a number, which is never a word boundary either.
    fn inside_number(&self, decoded: &str) -> bool {
        joins_number_punctuation(
            self.last[1],
            self.last[0],
            decoded.chars().next(),
            self.new_line_move,
        )
    }

    /// Keeps the last two characters the walk wrote.
    fn record(&mut self, text: &str) {
        let mut reversed = text.chars().rev();
        match (reversed.next(), reversed.next()) {
            (Some(last), Some(before)) => self.last = [Some(before), Some(last)],
            (Some(last), None) => self.last = [self.last[1], Some(last)],
            (None, _) => {}
        }
    }
}

fn collect_text(
    text: &mut String,
    encoding: &ResolvedEncoding<'_>,
    operands: &[Object],
    tail: &mut TextTail,
) -> Result<()> {
    for operand in operands {
        match operand {
            Object::String(bytes, _) => {
                let mut decoded = String::new();
                encoding.write_text(bytes, &mut decoded)?;
                tail.start_run(text, &decoded);
            }
            Object::Array(array) => {
                collect_array_text(text, encoding, array, tail)?;
                tail.end_array(text);
            }
            _ => {}
        }
    }
    Ok(())
}

fn collect_array_text(
    text: &mut String,
    encoding: &ResolvedEncoding<'_>,
    operands: &[Object],
    tail: &mut TextTail,
) -> Result<()> {
    for operand in operands {
        match operand {
            Object::String(bytes, _) => {
                let mut decoded = String::new();
                encoding.write_text(bytes, &mut decoded)?;
                tail.start_run(text, &decoded);
            }
            Object::Array(array) => {
                collect_array_text(text, encoding, array, tail)?;
                tail.end_array(text);
            }
            Object::Integer(adjustment) if *adjustment < -TJ_WORD_GAP_THRESHOLD as i64 => {
                tail.owe_gap();
            }
            Object::Real(adjustment) if *adjustment < -TJ_WORD_GAP_THRESHOLD => {
                tail.owe_gap();
            }
            _ => {}
        }
    }
    Ok(())
}

/// Whether the gap that just ended falls inside a number, which is never a word boundary: `0.5%`
/// and `10−12` are one token, and pdfTeX writes the side bearing of the period and of the minus as
/// a large negative `TJ` adjustment (or sets the period in another font, so the gap is a `TJ` array
/// boundary), so the gap must not become a space.
///
/// Only a `TJ` gap is suppressed; a real space character in the text is kept (`3 . The` stays
/// apart). A sentence-final `5. Next` keeps the space before the next word because the character
/// after the gap is not a digit. And the punctuation on the left counts only when it already sits
/// next to a digit (`0.5`, `10−12`) and the page did not move the pen between the two runs: a
/// period that ends a word, a sentence or a heading is not inside a number, so `Fig. 3`,
/// `… at all. 1` and `Theorem 4.2.` followed by `4.5.2` keep their space.
fn joins_number_punctuation(
    previous: Option<char>,
    before_previous: Option<char>,
    next: Option<char>,
    new_line_move: bool,
) -> bool {
    let (Some(previous), Some(next)) = (previous, next) else {
        return false;
    };
    if previous.is_ascii_digit() {
        return is_number_punctuation(next);
    }
    // The punctuation is on the left: it is inside a number only when it already sits next to a
    // digit (`0.5`, `10−12`) and the page did not move the pen between the two runs. A period that
    // ends a word, a sentence or a heading is not inside a number, so `Fig. 3`, `… at all. 1` and
    // `Theorem 4.2.` / `4.5.2` keep their space.
    !new_line_move
        && is_number_punctuation(previous)
        && next.is_ascii_digit()
        && before_previous.is_some_and(|character| character.is_ascii_digit())
}

/// The punctuation a number carries inside itself: a decimal point or a thousands separator, a
/// ratio, a percentage, or a sign, plus the maths comparisons pdfTeX sets around a number.
fn is_number_punctuation(character: char) -> bool {
    matches!(
        character,
        '.' | ',' | ':' | ';' | '%' | '\u{2212}' | '+' | '=' | '<' | '>'
    )
}

/// CJK script and CJK-set punctuation: an ideograph (including the extension blocks), a kana,
/// a hangul syllable or jamo, CJK symbols and punctuation, or a fullwidth form.
fn is_cjk(character: char) -> bool {
    matches!(
        character as u32,
        0x1100..=0x11FF   // hangul jamo
        | 0x2E80..=0x2FDF // CJK radicals and kangxi radicals
        | 0x3000..=0x303F // CJK symbols and punctuation
        | 0x3040..=0x30FF // hiragana and katakana
        | 0x3130..=0x318F // hangul compatibility jamo
        | 0x31F0..=0x31FF // katakana phonetic extensions
        | 0x3400..=0x4DBF // CJK unified ideographs extension A
        | 0x4E00..=0x9FFF // CJK unified ideographs
        | 0xA960..=0xA97F // hangul jamo extended-A
        | 0xAC00..=0xD7AF // hangul syllables
        | 0xD7B0..=0xD7FF // hangul jamo extended-B
        | 0xF900..=0xFAFF // CJK compatibility ideographs
        | 0xFE30..=0xFE4F // CJK compatibility forms
        | 0xFF00..=0xFFEF // halfwidth and fullwidth forms
        | 0x20000..=0x2FA1F // extensions B-F and compatibility supplement
        | 0x30000..=0x323AF // extensions G-I
    )
}

/// A `Td`/`TD`/`Tm` operand as a number, when it is one.
fn number(object: &Object) -> Option<f64> {
    match object {
        Object::Integer(value) => Some(*value as f64),
        Object::Real(value) => Some(*value as f64),
        _ => None,
    }
}

fn starts_with_whitespace(text: &str) -> bool {
    text.chars().next().is_some_and(char::is_whitespace)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn winansi_text(operands: Vec<Object>) -> String {
        let mut text = String::new();
        collect_text(
            &mut text,
            &ResolvedEncoding::plain(Encoding::SimpleEncoding(b"WinAnsiEncoding")),
            &operands,
            &mut TextTail::default(),
        )
        .expect("WinAnsi text decodes");
        text
    }

    fn ucs2_text(operands: Vec<Object>) -> String {
        let mut text = String::new();
        collect_text(
            &mut text,
            &ResolvedEncoding::plain(Encoding::SimpleEncoding(b"UniGB-UCS2-H")),
            &operands,
            &mut TextTail::default(),
        )
        .expect("UCS-2 text decodes");
        text
    }

    fn literal_ascii(text: &str) -> Object {
        Object::String(text.as_bytes().to_vec(), lopdf::StringFormat::Literal)
    }

    fn literal_ucs2(text: &str) -> Object {
        Object::String(
            text.encode_utf16()
                .flat_map(|unit| unit.to_be_bytes())
                .collect(),
            lopdf::StringFormat::Literal,
        )
    }

    fn tj(items: Vec<Object>) -> Vec<Object> {
        vec![Object::Array(items)]
    }

    #[test]
    fn a_real_valued_word_gap_gets_a_space() {
        assert_eq!(
            winansi_text(tj(vec![
                literal_ascii("economic"),
                Object::Real(-314.006),
                literal_ascii("and"),
            ])),
            "economic and "
        );
    }

    #[test]
    fn an_integer_word_gap_keeps_the_old_space() {
        assert_eq!(
            winansi_text(tj(vec![
                literal_ascii("economic"),
                Object::Integer(-314),
                literal_ascii("and"),
            ])),
            "economic and "
        );
    }

    #[test]
    fn a_real_gap_after_a_space_glyph_does_not_add_a_second_space() {
        assert_eq!(
            winansi_text(tj(vec![
                literal_ascii("Log "),
                Object::Real(-314.006),
                literal_ascii("processing"),
            ])),
            "Log processing "
        );
    }

    #[test]
    fn a_real_gap_before_a_leading_space_glyph_does_not_add_a_second_space() {
        assert_eq!(
            winansi_text(tj(vec![
                literal_ascii("Log"),
                Object::Real(-314.006),
                literal_ascii(" processing"),
            ])),
            "Log processing "
        );
    }

    #[test]
    fn an_integer_gap_after_a_space_glyph_does_not_add_a_second_space() {
        assert_eq!(
            winansi_text(tj(vec![
                literal_ascii("Log "),
                Object::Integer(-314),
                literal_ascii("processing"),
            ])),
            "Log processing "
        );
    }

    /// `0.5%`: the gap pdfTeX writes for the period's side bearing is not a word gap.
    #[test]
    fn a_real_gap_between_a_digit_and_a_decimal_point_gets_no_space() {
        assert_eq!(
            winansi_text(tj(vec![
                literal_ascii("0"),
                Object::Real(-40.0),
                literal_ascii("."),
                Object::Real(-40.0),
                literal_ascii("5%"),
            ])),
            "0.5% "
        );
    }

    /// `10−12` (U+2212): both gaps around the minus are suppressed.
    #[test]
    fn an_integer_gap_around_a_minus_gets_no_space() {
        assert_eq!(
            ucs2_text(tj(vec![
                literal_ucs2("10"),
                Object::Integer(-120),
                literal_ucs2("\u{2212}"),
                Object::Integer(-120),
                literal_ucs2("12"),
            ])),
            "10\u{2212}12 "
        );
    }

    /// The rule is for a `TJ` gap only: real spaces around a number's punctuation stay.
    #[test]
    fn real_spaces_around_a_period_are_kept() {
        assert_eq!(
            winansi_text(tj(vec![
                literal_ascii("3 "),
                Object::Real(-314.006),
                literal_ascii(". The"),
            ])),
            "3 . The "
        );
    }

    /// A sentence-final number keeps the space before the next word: the character after the gap
    /// is a letter, not a digit.
    #[test]
    fn a_sentence_final_number_keeps_the_space_before_the_next_word() {
        assert_eq!(
            winansi_text(tj(vec![
                literal_ascii("5."),
                Object::Real(-314.006),
                literal_ascii("Next"),
            ])),
            "5. Next "
        );
    }

    /// pdfTeX sets the period of `$0.5\%$` in another font, so the `TJ` array boundary falls
    /// between the digit and the period; that boundary is not a word gap either.
    #[test]
    fn an_array_boundary_between_a_digit_and_a_decimal_point_gets_no_space() {
        assert_eq!(
            winansi_text(vec![
                Object::Array(vec![literal_ascii("is 0")]),
                Object::Array(vec![literal_ascii(".")]),
                Object::Array(vec![literal_ascii("5%")]),
            ]),
            "is 0.5% "
        );
    }

    /// The same boundary between two words is the word gap a `Td` between the arrays moved the
    /// pen for.
    #[test]
    fn an_array_boundary_between_two_words_keeps_its_space() {
        assert_eq!(
            winansi_text(vec![
                Object::Array(vec![literal_ascii("economic")]),
                Object::Array(vec![literal_ascii("growth")]),
            ]),
            "economic growth "
        );
        assert_eq!(
            winansi_text(vec![
                Object::Array(vec![literal_ascii("5.")]),
                Object::Array(vec![literal_ascii("Next")]),
            ]),
            "5. Next "
        );
    }

    /// A period that ends a word is not inside a number: `Fig. 3` and a page number after a
    /// sentence keep their space.
    #[test]
    fn a_period_after_a_word_keeps_the_space_before_a_digit() {
        assert_eq!(
            winansi_text(tj(vec![
                literal_ascii("Fig."),
                Object::Real(-314.006),
                literal_ascii("3"),
            ])),
            "Fig. 3 "
        );
        assert_eq!(
            winansi_text(vec![
                Object::Array(vec![literal_ascii("at all.")]),
                Object::Array(vec![literal_ascii("1")]),
            ]),
            "at all. 1 "
        );
    }

    fn move_to(x: f32, y: f32) -> Operation {
        Operation::new("Td", vec![Object::Real(x), Object::Real(y)])
    }

    /// A move to a new line between two arrays is a new block: a heading that starts with a
    /// number stays apart from the sentence before it.
    #[test]
    fn a_boundary_after_a_move_to_a_new_line_keeps_the_space() {
        for operation in [
            move_to(0.0, -13.549),
            move_to(-155.251, -12.951),
            Operation::new(
                "Tm",
                vec![
                    Object::Real(1.0),
                    Object::Real(0.0),
                    Object::Real(0.0),
                    Object::Real(1.0),
                    Object::Real(72.0),
                    Object::Real(700.0),
                ],
            ),
        ] {
            let mut tail = TextTail::default();
            let mut text = String::new();
            tail.start_run(&mut text, "verifying Theorem 4.2.");
            tail.end_array(&mut text);
            match operation.operator.as_ref() {
                "Tm" => tail.text_matrix(&operation),
                _ => tail.pen_moved(&operation),
            }
            tail.start_run(&mut text, "4.5.2 Heavy-tailed outcome");
            assert_eq!(text, "verifying Theorem 4.2. 4.5.2 Heavy-tailed outcome");
        }
    }

    fn place(x: f32, y: f32) -> Operation {
        Operation::new(
            "Tm",
            vec![
                Object::Real(1.0),
                Object::Real(0.0),
                Object::Real(0.0),
                Object::Real(1.0),
                Object::Real(x),
                Object::Real(y),
            ],
        )
    }

    /// Some producers place every run with its own `Tm`: the `9` of `0.9` is one `3.0 176.898 Tm`
    /// to the right of the period, on the same baseline.
    #[test]
    fn a_text_matrix_that_advances_on_the_baseline_joins_the_number() {
        let mut tail = TextTail::default();
        let mut text = String::new();
        tail.text_matrix(&place(287.884, 176.898));
        tail.start_run(&mut text, "we set \u{3b1} = 0");
        tail.end_array(&mut text);
        tail.text_matrix(&place(312.321, 176.898));
        tail.start_run(&mut text, ".");
        tail.end_array(&mut text);
        tail.text_matrix(&place(315.088, 176.898));
        tail.start_run(&mut text, "9 and");
        assert_eq!(text, "we set \u{3b1} = 0.9 and");
    }

    /// A `Tm` on another baseline is a new block, and the run after it keeps its space.
    #[test]
    fn a_text_matrix_on_another_baseline_keeps_the_space() {
        let mut tail = TextTail::default();
        let mut text = String::new();
        tail.text_matrix(&place(287.884, 176.898));
        tail.start_run(&mut text, "verifying Theorem 4.2.");
        tail.end_array(&mut text);
        tail.text_matrix(&place(72.0, 160.0));
        tail.start_run(&mut text, "4.5.2 Heavy-tailed outcome");
        assert_eq!(text, "verifying Theorem 4.2. 4.5.2 Heavy-tailed outcome");
    }

    /// A move that only advances on the same line continues the number: the period of `0.5` is
    /// set in another font, one `23.031 0 Td` further on.
    #[test]
    fn a_boundary_after_an_advance_on_the_same_line_joins_the_number() {
        let mut tail = TextTail::default();
        let mut text = String::new();
        tail.start_run(&mut text, "we applied + 0");
        tail.end_array(&mut text);
        tail.pen_moved(&move_to(23.031, 0.0));
        tail.start_run(&mut text, ".");
        tail.end_array(&mut text);
        tail.pen_moved(&move_to(3.0, 0.0));
        tail.start_run(&mut text, "5\u{a8}g");
        assert_eq!(text, "we applied + 0.5\u{a8}g");
    }

    /// A gap inside one array is not a new line, whatever move came before it: a letter-spaced
    /// listing sets `4 2 . 5` as one `TJ`, and that is the number `42.5`.
    #[test]
    fn a_gap_inside_an_array_after_a_move_to_a_new_line_joins_the_number() {
        let mut tail = TextTail::default();
        let mut text = String::new();
        collect_text(
            &mut text,
            &ResolvedEncoding::plain(Encoding::SimpleEncoding(b"WinAnsiEncoding")),
            &tj(vec![literal_ascii("elapsed:")]),
            &mut tail,
        )
        .expect("WinAnsi text decodes");
        tail.pen_moved(&move_to(0.0, -12.0));
        collect_text(
            &mut text,
            &ResolvedEncoding::plain(Encoding::SimpleEncoding(b"WinAnsiEncoding")),
            &tj(vec![
                literal_ascii("42"),
                Object::Real(-320.0),
                literal_ascii("."),
                Object::Real(-320.0),
                literal_ascii("5"),
            ]),
            &mut tail,
        )
        .expect("WinAnsi text decodes");
        assert_eq!(text, "elapsed: 42.5 ");
    }

    /// The pen moves for a superscript too, but the number it continues is one token: `10` then
    /// `−` then `12`.
    #[test]
    fn a_superscript_minus_after_a_positioning_operator_joins_the_number() {
        let mut tail = TextTail::default();
        let mut text = String::new();
        tail.start_run(&mut text, "at a scale of 10");
        tail.end_array(&mut text);
        tail.pen_moved(&move_to(184.277, 3.959));
        tail.start_run(&mut text, "\u{2212}");
        tail.end_array(&mut text);
        tail.start_run(&mut text, "12 in this model");
        assert_eq!(text, "at a scale of 10\u{2212}12 in this model");
    }

    /// The CMap table is only a shortcut: a run it answers decodes to exactly
    /// what lopdf's walk produces, and a run with a byte it does not hold is
    /// left to lopdf.
    #[test]
    fn the_cmap_table_decodes_exactly_as_lopdf_does() {
        let full = (0_u8..=255)
            .map(|code| (code, vec![0x20 + (code as u16 % 90)]))
            .collect::<BTreeMap<u8, Vec<u16>>>();
        with_cmap_encoding(&full, |encoding| {
            let table = CodeTable::build(&encoding).expect("a one-byte CMap has a table");
            for bytes in [&b"abc"[..], &[0, 1, 2, 255][..], &b""[..], &[32][..]] {
                let mut lopdf_text = String::new();
                encoding
                    .write_to_string(bytes, &mut lopdf_text)
                    .expect("lopdf decodes the run");
                let mut table_text = String::new();
                assert!(
                    table.decode_into(bytes, &mut table_text),
                    "the table answers the run"
                );
                assert_eq!(table_text, lopdf_text);
            }
        });

        // A code the CMap leaves out makes the whole run lopdf's business, and
        // nothing of the run is left in the output.
        let partial = BTreeMap::from([(65_u8, vec![0x41_u16])]);
        with_cmap_encoding(&partial, |encoding| {
            let table = CodeTable::build(&encoding).expect("a one-byte CMap has a table");
            let mut text = String::from("before ");
            assert!(!table.decode_into(&[65, 66], &mut text));
            assert_eq!(text, "before ");
            assert!(table.decode_into(&[65], &mut text));
            assert_eq!(text, "before A");
        });
    }

    /// Run `check` over the encoding of a font whose only encoding source is a
    /// `/ToUnicode` stream holding `entries`.
    fn with_cmap_encoding<R>(
        entries: &BTreeMap<u8, Vec<u16>>,
        check: impl FnOnce(Encoding<'_>) -> R,
    ) -> R {
        let mut document = LopdfDocument::with_version("1.5");
        let cmap = crate::parsing::pdf_text_repair::build_to_unicode_cmap(entries);
        let stream = document.add_object(lopdf::Stream::new(Dictionary::new(), cmap));
        let mut font = Dictionary::new();
        font.set("Type", Object::Name(b"Font".to_vec()));
        font.set("Subtype", Object::Name(b"Type1".to_vec()));
        font.set("ToUnicode", Object::Reference(stream));
        let encoding = font.get_font_encoding(&document).expect("the CMap parses");
        check(encoding)
    }

    /// The `/ToUnicode` CMap of a synthetic Type0/Identity-H font: code 1 names U+0000, the
    /// way the broken corpus CMap names its period glyph, and the others name real text.
    const TYPE0_CMAP: &[u8] = b"/CIDInit /ProcSet findresource begin\n\
        12 dict begin\n\
        begincmap\n\
        /CMapName /Adobe-Identity-UCS def\n\
        /CMapType 2 def\n\
        1 begincodespacerange\n\
        <0000> <FFFF>\n\
        endcodespacerange\n\
        6 beginbfchar\n\
        <0001> <0000>\n\
        <0002> <0032>\n\
        <0003> <0009>\n\
        <0004> <000A>\n\
        <0005> <0020>\n\
        <0006> <0041>\n\
        endbfchar\n\
        endcmap\n\
        CMapName currentdict /CMap defineresource pop\n\
        end\n\
        end\n";

    /// Run `check` over the encoding of a synthetic Type0/Identity-H font whose `/ToUnicode`
    /// CMap is `cmap`.
    fn with_type0_encoding<R>(cmap: &[u8], check: impl FnOnce(Encoding<'_>) -> R) -> R {
        let mut document = LopdfDocument::with_version("1.5");
        let stream = document.add_object(lopdf::Stream::new(Dictionary::new(), cmap.to_vec()));
        let mut font = Dictionary::new();
        font.set("Type", Object::Name(b"Font".to_vec()));
        font.set("Subtype", Object::Name(b"Type0".to_vec()));
        font.set("BaseFont", Object::Name(b"FixtureCJK".to_vec()));
        font.set("Encoding", Object::Name(b"Identity-H".to_vec()));
        font.set("ToUnicode", Object::Reference(stream));
        let encoding = font.get_font_encoding(&document).expect("the CMap parses");
        check(encoding)
    }

    /// The text `collect_text` decodes `operands` to, through `encoding`.
    fn text_of(encoding: &ResolvedEncoding<'_>, operands: Vec<Object>) -> String {
        let mut text = String::new();
        collect_text(&mut text, encoding, &operands, &mut TextTail::default())
            .expect("the text decodes");
        text
    }

    /// The text of one `TJ` string of the synthetic Type0 font.
    fn type0_text(bytes: &[u8]) -> String {
        with_type0_encoding(TYPE0_CMAP, |encoding| {
            let resolved = ResolvedEncoding {
                table: CodeTable::build(&encoding),
                encoding,
            };
            text_of(
                &resolved,
                tj(vec![Object::String(
                    bytes.to_vec(),
                    lopdf::StringFormat::Literal,
                )]),
            )
        })
    }

    /// The text of one `TJ` string of a one-byte `/ToUnicode` font, decoded through the
    /// `CodeTable` shortcut.
    fn cmap_text(entries: &BTreeMap<u8, Vec<u16>>, bytes: &[u8]) -> String {
        with_cmap_encoding(entries, |encoding| {
            let resolved = ResolvedEncoding {
                table: CodeTable::build(&encoding),
                encoding,
            };
            text_of(
                &resolved,
                tj(vec![Object::String(
                    bytes.to_vec(),
                    lopdf::StringFormat::Literal,
                )]),
            )
        })
    }

    /// One corpus document's Type0 fonts map their period glyph to `<0000>` and lopdf writes
    /// the NUL through; at the decode point it has to become a space.
    #[test]
    fn a_type0_code_that_maps_to_u_0000_becomes_a_space() {
        let text = type0_text(&[0, 1, 0, 2, 0, 1, 0, 2, 0, 1]);
        assert_eq!(text, " 2 2  ");
        assert!(!text.contains('\u{0}'));
    }

    /// The same rule through the one-byte `CodeTable` shortcut, which answers the run before
    /// lopdf is asked.
    #[test]
    fn a_cmap_table_code_that_maps_to_u_0000_becomes_a_space() {
        let entries = BTreeMap::from([(65_u8, vec![0x41_u16]), (66_u8, vec![0x0000_u16])]);
        let text = cmap_text(&entries, b"AB");
        assert_eq!(text, "A  ");
        assert!(!text.contains('\u{0}'));
    }

    /// A tab and a newline are text whitespace, not control characters to scrub.
    #[test]
    fn a_tab_and_a_newline_are_kept() {
        assert_eq!(type0_text(&[0, 3, 0, 6, 0, 4, 0, 6]), "\tA\nA ");
    }

    #[test]
    fn a_gap_after_a_fragment_boundary_sees_the_previous_whitespace_tail() {
        let encoding = ResolvedEncoding::plain(Encoding::SimpleEncoding(b"WinAnsiEncoding"));
        let mut tail = TextTail::default();
        let mut first = String::new();
        collect_text(&mut first, &encoding, &[literal_ascii("Log ")], &mut tail)
            .expect("first fragment decodes");
        let mut second = String::new();
        collect_text(
            &mut second,
            &encoding,
            &tj(vec![Object::Real(-314.006), literal_ascii("processing")]),
            &mut tail,
        )
        .expect("second fragment decodes");
        assert_eq!(first + &second, "Log processing ");
    }

    #[test]
    fn a_kerned_pair_does_not_gain_a_space() {
        for adjustment in [
            Object::Integer(27),
            Object::Real(27.001),
            Object::Real(-27.001),
        ] {
            assert_eq!(
                winansi_text(tj(vec![
                    literal_ascii("wo"),
                    adjustment,
                    literal_ascii("rld")
                ])),
                "world "
            );
        }
    }

    #[test]
    fn a_ligature_does_not_gain_a_space() {
        assert_eq!(
            winansi_text(tj(vec![
                literal_ascii("fi"),
                Object::Real(-1.0),
                literal_ascii("nal"),
            ])),
            "final "
        );
    }

    #[test]
    fn a_letter_spaced_line_does_not_gain_spaces() {
        assert_eq!(
            winansi_text(tj(vec![
                literal_ascii("A"),
                Object::Real(-80.0),
                literal_ascii("B"),
                Object::Real(-80.0),
                literal_ascii("C"),
            ])),
            "ABC "
        );
    }

    #[test]
    fn a_cjk_run_does_not_gain_spaces() {
        assert_eq!(
            ucs2_text(tj(vec![
                literal_ucs2("中"),
                Object::Real(-40.0),
                literal_ucs2("文"),
                Object::Real(-40.0),
                literal_ucs2("字"),
            ])),
            "中文字 "
        );
    }

    #[test]
    fn a_mixed_cjk_latin_line_only_marks_the_word_gap() {
        assert_eq!(
            ucs2_text(tj(vec![
                literal_ucs2("中文"),
                Object::Real(-40.0),
                literal_ucs2("字"),
                Object::Real(-320.0),
                literal_ucs2("Latin"),
            ])),
            "中文字 Latin "
        );
    }

    #[test]
    fn a_real_gap_between_two_cjk_characters_gets_no_space() {
        assert_eq!(
            ucs2_text(tj(vec![
                literal_ucs2("中文"),
                Object::Real(-250.0),
                literal_ucs2("字"),
            ])),
            "中文字 "
        );
    }

    #[test]
    fn an_integer_gap_between_two_cjk_characters_gets_no_space() {
        assert_eq!(
            ucs2_text(tj(vec![
                literal_ucs2("中文"),
                Object::Integer(-500),
                literal_ucs2("字"),
            ])),
            "中文字 "
        );
    }

    #[test]
    fn a_real_cjk_gap_before_latin_keeps_its_space() {
        assert_eq!(
            ucs2_text(tj(vec![
                literal_ucs2("中文"),
                Object::Real(-250.0),
                literal_ucs2("Latin"),
            ])),
            "中文 Latin "
        );
    }

    #[test]
    fn an_integer_cjk_gap_before_latin_keeps_its_space() {
        assert_eq!(
            ucs2_text(tj(vec![
                literal_ucs2("中文"),
                Object::Integer(-250),
                literal_ucs2("Latin"),
            ])),
            "中文 Latin "
        );
    }

    #[test]
    fn a_real_latin_gap_before_cjk_keeps_its_space() {
        assert_eq!(
            ucs2_text(tj(vec![
                literal_ucs2("Latin"),
                Object::Real(-250.0),
                literal_ucs2("中文"),
            ])),
            "Latin 中文 "
        );
    }

    #[test]
    fn an_integer_latin_gap_before_cjk_keeps_its_space() {
        assert_eq!(
            ucs2_text(tj(vec![
                literal_ucs2("Latin"),
                Object::Integer(-250),
                literal_ucs2("中文"),
            ])),
            "Latin 中文 "
        );
    }

    #[test]
    fn a_cjk_gap_before_a_digit_keeps_its_space() {
        assert_eq!(
            ucs2_text(tj(vec![
                literal_ucs2("中文"),
                Object::Integer(-250),
                literal_ucs2("1"),
            ])),
            "中文 1 "
        );
    }

    #[test]
    fn a_gap_between_kana_gets_no_space() {
        assert_eq!(
            ucs2_text(tj(vec![
                literal_ucs2("かな"),
                Object::Real(-250.0),
                literal_ucs2("カナ"),
            ])),
            "かなカナ "
        );
    }

    #[test]
    fn a_gap_between_hangul_syllables_gets_no_space() {
        assert_eq!(
            ucs2_text(tj(vec![
                literal_ucs2("한"),
                Object::Integer(-500),
                literal_ucs2("글"),
            ])),
            "한글 "
        );
    }

    #[test]
    fn a_gap_around_fullwidth_punctuation_gets_no_space() {
        assert_eq!(
            ucs2_text(tj(vec![
                literal_ucs2("中"),
                Object::Real(-250.0),
                literal_ucs2("，"),
                Object::Integer(-250),
                literal_ucs2("。"),
            ])),
            "中，。 "
        );
    }

    #[test]
    fn a_gap_between_extension_block_ideographs_gets_no_space() {
        assert_eq!(
            ucs2_text(tj(vec![
                literal_ucs2("\u{3400}"),
                Object::Integer(-250),
                literal_ucs2("\u{4E00}"),
                Object::Real(-250.0),
                literal_ucs2("\u{20000}"),
                Object::Integer(-500),
                literal_ucs2("\u{20001}"),
            ])),
            "\u{3400}\u{4E00}\u{20000}\u{20001} "
        );
    }
}
