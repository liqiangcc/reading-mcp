//! Page-furniture removal for extracted PDF text (pgf PR-1, MCP-82).
//!
//! A page number, a running head, a digit-masked footer whose date or volume varies, or an arXiv
//! margin stamp is not prose: it sits where a sentence should be or glued onto one (the census in
//! `.agent-ops/reports/pgf-report.md` counts 4,431 reader units carrying it on the 123-input
//! corpus, 1,516 of them sentences cut in two). One pass over the extracted pages drops it before
//! the sections are built, using nothing but the page number and the chunk order — the positional
//! band of PDF-7b-A §3.5 is approximated by the first/last two text lines of a page (`pgf-report`
//! §4: 95.9% of the furniture at 99.6% precision, no coordinates needed).
//!
//! The removal is line-level and edge-anchored: a line that *is* furniture is dropped, a line
//! that starts or ends with furniture is trimmed at that edge only, and furniture inside a line
//! is left alone — a string match there would delete real prose (a bare `7` also appears in body
//! text, the 26.8% false-removal risk the report measures). Detection is per document: the tests
//! are document-wide repetition and a document-wide printed-to-physical page-number offset, never
//! the text alone, so a number in prose, a table's row-number column and a line that repeats
//! because the prose repeats are all kept.

use std::collections::HashMap;

use super::pdf::PageText;

/// The cheap pass's band proxy: the first/last two non-empty lines of the page's text stand in
/// for the top/bottom margin band.
const FURNITURE_EDGE_LINES: usize = 2;
/// A running head repeats on at least this share of the document's pages (PDF-7b-A §3.5).
const FURNITURE_REPEAT_PAGE_SHARE: f64 = 0.30;
/// …but never on fewer than this many pages outright.
const FURNITURE_MIN_REPEAT_PAGES: usize = 3;
/// A repeated edge line shorter than this is a table cell or a heading word, not furniture.
const FURNITURE_MIN_REPEAT_CHARS: usize = 8;
/// The widest page number the pass accepts (`\\d{1,4}` of the reference).
const FURNITURE_MAX_PAGE_NUMBER_DIGITS: usize = 4;

/// A small FNV-style hasher for the furniture pass's string-keyed maps: the keys are short
/// lettered strings and the tables are tiny, so the default SipHash costs more than the hashing.
type FurnitureMap<V> = HashMap<String, V, std::hash::BuildHasherDefault<FurnitureHasher>>;

/// One detection worker's harvest: the document's edge lines in page order, its share of the
/// printed-to-physical offset votes, and the per-page line tables the strip phase would
/// otherwise recompute — the scan already paid for them.
type FurnitureScan = (
    Vec<(u32, String)>,
    HashMap<i64, usize>,
    Vec<(usize, Vec<PageLine>)>,
);

#[derive(Default)]
struct FurnitureHasher(u64);

impl std::hash::Hasher for FurnitureHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 = (self.0 ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
}

/// The whitespace/control fold a line is compared and matched by: every whitespace or control
/// character is one space, runs collapsed, ends trimmed. A broken font encoding maps a space to
/// U+0000 (`S\x00Kotlyk`), so control characters fold with the spaces.
fn furniture_norm(text: &str) -> String {
    furniture_norm_cow(text).into_owned()
}

/// The Cow form of the normaliser: a line that is already normal — single spaces, no controls,
/// no leading or trailing whitespace — borrows instead of allocating. Most lines are, so most
/// callers scan once and keep nothing.
fn furniture_norm_cow(text: &str) -> std::borrow::Cow<'_, str> {
    // The clean test must match the normaliser exactly: anything `is_whitespace()` or
    // `is_control()` collapses, so a line is already normal precisely when its only whitespace
    // characters are single interior ASCII spaces. Non-ASCII whitespace (NBSP and friends) is
    // whitespace too, so high bytes take the slow scan.
    let bytes = text.as_bytes();
    let ascii_clean = !bytes.is_empty()
        && bytes[0] != b' '
        && bytes[bytes.len() - 1] != b' '
        && !bytes.iter().any(|byte| byte.is_ascii_control())
        && !bytes.windows(2).any(|pair| pair == b"  ");
    let clean = ascii_clean
        && if bytes.iter().any(|byte| *byte >= 0x80) {
            !text
                .chars()
                .any(|character| character.is_whitespace() || character.is_control())
        } else {
            true
        };
    if clean {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut pending_space = false;
    for character in text.chars() {
        if character.is_whitespace() || character.is_control() {
            pending_space = !out.is_empty();
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(character);
        }
    }
    std::borrow::Cow::Owned(out)
}

/// `mask_digits`: every run of ASCII digits becomes one `#`, so a footer whose date or volume
/// varies (`SIGIR '#, July 17–21, 2024`) still repeats as one key.
fn furniture_mask_digits(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_digits = false;
    for character in text.chars() {
        if character.is_ascii_digit() {
            if !in_digits {
                out.push('#');
            }
            in_digits = true;
        } else {
            in_digits = false;
            out.push(character);
        }
    }
    out
}

/// The arXiv margin stamp's spine: `arXiv:` then `\d{4}.\d{4,5}v\d+`, optional
/// whitespace after the colon. Returns the byte length of the match at the start of `text`.
fn arxiv_stamp_len_at(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let rest = bytes.strip_prefix(b"arXiv:")?;
    let mut index = 0usize;
    while rest
        .get(index)
        .is_some_and(|byte| byte.is_ascii_whitespace())
    {
        index += 1;
    }
    let digits = |bytes: &[u8], start: usize, min: usize, max: usize| -> Option<usize> {
        let mut end = start;
        while bytes.get(end).is_some_and(|byte| byte.is_ascii_digit()) && end - start < max {
            end += 1;
        }
        (end - start >= min).then_some(end)
    };
    index = digits(rest, index, 4, 4)?;
    if rest.get(index) != Some(&b'.') {
        return None;
    }
    index += 1;
    index = digits(rest, index, 4, 5)?;
    if rest.get(index) != Some(&b'v') {
        return None;
    }
    index += 1;
    index = digits(rest, index, 1, usize::MAX)?;
    // The canonical margin stamp carries a bracketed category and the submission date after the
    // spine (`arXiv:2403.19012v2 [cs.CL] 23 Apr 2024`); both are part of the stamp. Neither is
    // required — a citation in prose stops at the spine, and so does a stamp without them.
    let mut end = index;
    let skip_spaces = |bytes: &[u8], mut at: usize| -> usize {
        while bytes.get(at).is_some_and(|byte| byte.is_ascii_whitespace()) {
            at += 1;
        }
        at
    };
    let after_spine = skip_spaces(rest, index);
    if rest.get(after_spine) == Some(&b'[')
        && let Some(close) = rest[after_spine..].iter().position(|byte| *byte == b']')
    {
        let bracket_end = skip_spaces(rest, after_spine + close + 1);
        end = bracket_end.max(after_spine + close + 1);
        // The date: one or two digits, a month word, four digits (`23 Apr 2024`).
        let mut cursor = bracket_end;
        if let Some(day_end) = digits(rest, cursor, 1, 2) {
            let month_start = skip_spaces(rest, day_end);
            if month_start > day_end {
                let mut month_end = month_start;
                while rest
                    .get(month_end)
                    .is_some_and(|byte| byte.is_ascii_alphabetic())
                {
                    month_end += 1;
                }
                let year_start = skip_spaces(rest, month_end);
                if month_end > month_start
                    && year_start > month_end
                    && let Some(year_end) = digits(rest, year_start, 4, 4)
                {
                    cursor = year_end;
                    end = cursor;
                }
            }
        }
    }
    Some(b"arXiv:".len() + end)
}

/// Where an arXiv stamp match ends inside `text`, searched anywhere in it: `(start, end)` byte
/// offsets. Implemented without a regex dependency: scan for `arXiv:` and validate the spine.
fn arxiv_stamp_span(text: &str) -> Option<(usize, usize)> {
    let mut cursor = 0usize;
    while let Some(relative) = text[cursor..].find("arXiv:") {
        let start = cursor + relative;
        if let Some(length) = arxiv_stamp_len_at(&text[start..]) {
            return Some((start, start + length));
        }
        cursor = start + 1;
    }
    None
}

/// The printed page number a whole normalised line carries, when it is one of the page-number
/// shapes: a bare number, `- 12 -`, `Page 12`, `12 of 300`, `12/300` or `Page 12 of 300`.
/// Anything else — a year in prose, a section number with a title — is not a page-number line.
fn printed_page_number(text: &str) -> Option<u32> {
    let tokens = text.split(' ').collect::<Vec<_>>();
    let digits = |token: &str| -> Option<u32> {
        if token.is_empty()
            || token.len() > FURNITURE_MAX_PAGE_NUMBER_DIGITS
            || !token.bytes().all(|byte| byte.is_ascii_digit())
        {
            return None;
        }
        token.parse().ok()
    };
    let mut body_tokens = tokens.as_slice();
    if let Some(first) = body_tokens.first()
        && first.eq_ignore_ascii_case("page")
    {
        body_tokens = &body_tokens[1..];
    }
    match body_tokens {
        [only] => {
            // A bare number, or `- 12 -` with the dashes attached (`-12-`), or `12/300`.
            if let Some(value) = digits(only) {
                return Some(value);
            }
            let inner = only
                .trim_start_matches(['-', '\u{2013}', '\u{2014}'])
                .trim_end_matches(['-', '\u{2013}', '\u{2014}']);
            if inner.len() < only.len()
                && let Some(value) = digits(inner)
            {
                return Some(value);
            }
            if let Some((left, right)) = only.split_once('/')
                && let Some(value) = digits(left)
                && digits(right).is_some()
            {
                return Some(value);
            }
            None
        }
        [left, middle, right] => {
            let dash = |token: &str| matches!(token, "-" | "\u{2013}" | "\u{2014}");
            if dash(left) && dash(right) {
                return digits(middle);
            }
            if (middle.eq_ignore_ascii_case("of") || *middle == "/")
                && let Some(value) = digits(left)
                && digits(right).is_some()
            {
                return Some(value);
            }
            None
        }
        _ => None,
    }
}

/// One non-empty text line of a page: its byte range in `page.text` (content only — leading and
/// trailing whitespace of the line is outside it) and its position among the page's non-empty
/// lines, which is what makes it an edge line.
struct PageLine {
    start: usize,
    end: usize,
    index: usize,
}

/// The non-empty lines of `text` in order. "Empty" is decided after the whitespace/control fold,
/// so a line of control characters does not count as a text line either.
fn page_lines(text: &str) -> (Vec<PageLine>, usize) {
    let mut lines = Vec::new();
    let mut index = 0usize;
    let mut byte = 0usize;
    for raw in text.split('\n') {
        let line_start = byte;
        let line_end = byte + raw.len();
        byte = line_end + 1;
        let content = raw.trim();
        // A line the fold would erase holds only whitespace and control characters: the test
        // reads the bytes once instead of building the fold's string to throw it away.
        if content
            .chars()
            .all(|character| character.is_whitespace() || character.is_control())
        {
            continue;
        }
        let leading = raw.len() - raw.trim_start().len();
        lines.push(PageLine {
            start: line_start + leading,
            end: line_start + leading + content.len(),
            index,
        });
        index += 1;
    }
    let count = index;
    (lines, count)
}

/// Whether `index` is one of the first or last `FURNITURE_EDGE_LINES` non-empty lines of a page
/// that holds `count` of them.
fn furniture_at_edge(index: usize, count: usize) -> bool {
    index < FURNITURE_EDGE_LINES || index + FURNITURE_EDGE_LINES >= count
}

/// The number of haystack characters the key consumes from the front, matching the wildcards
/// of the digit-masked keys: a key space matches one or more whitespace/control characters, a
/// key `#` (in a masked key) one or more digits.
fn furniture_prefix_match(key_chars: &[char], hay_chars: &[char], masked: bool) -> Option<usize> {
    let mut pos = 0usize;
    for &key_char in key_chars {
        let remaining = &hay_chars[pos.min(hay_chars.len())..];
        if key_char == ' ' {
            let mut end = 0usize;
            while end < remaining.len()
                && (remaining[end].is_whitespace() || remaining[end].is_control())
            {
                end += 1;
            }
            if end == 0 {
                return None;
            }
            pos += end;
            continue;
        }
        if key_char == '#' && masked {
            let mut end = 0usize;
            while end < remaining.len() && remaining[end].is_ascii_digit() {
                end += 1;
            }
            if end == 0 {
                return None;
            }
            pos += end;
            continue;
        }
        if pos < hay_chars.len() && hay_chars[pos] == key_char {
            pos += 1;
        } else {
            return None;
        }
    }
    Some(pos)
}

/// Whether the byte range of `content` outside `[start, end)` holds anything but whitespace and
/// control characters on both sides: the two emptiness tests of the arXiv stamp rule.
fn furniture_blank(text: &str) -> bool {
    text.chars()
        .all(|character| character.is_whitespace() || character.is_control())
}

/// Skips whitespace/control characters forward from `cursor` (absolute byte offset in `content`,
/// bounded at `end`).
fn skip_blank_forward(content: &str, mut cursor: usize, end: usize) -> usize {
    while cursor < end {
        let character = content[cursor..end].chars().next().unwrap();
        if !character.is_whitespace() && !character.is_control() {
            break;
        }
        cursor += character.len_utf8();
    }
    cursor
}

/// Skips whitespace/control characters backward from `end` (absolute byte offset in `content`,
/// bounded below by `start`).
fn skip_blank_backward(content: &str, start: usize, mut end: usize) -> usize {
    while end > start {
        let character = content[start..end].chars().next_back().unwrap();
        if !character.is_whitespace() && !character.is_control() {
            break;
        }
        end -= character.len_utf8();
    }
    end
}

/// Whether a candidate key is lettered enough to be furniture: running heads, names, titles
/// and conference footers are words, while the prose noise that repeats at a line edge — a
/// broken equation's fragment like `|𝛾(𝑢+𝑤)−` — is punctuation and digits. Two alphabetic
/// characters is the bar.
fn furniture_is_lettered(text: &str) -> bool {
    text.chars()
        .filter(|character| character.is_alphabetic())
        .count()
        >= 2
}

/// Whether a token run reads as furniture rather than a prose opener — the census unit pass's
/// `NON_PROSE_TOKEN_RE` exactly: at least one token carries a digit, a bracket or a section
/// mark, or is a small-caps word made only of uppercase letters, `&`, `.` and `-` (`CHAPTER`,
/// `S.`). `MoDiTalker` fails this test: a one-word head that is neither is only caught when it
/// repeats as a whole line, which is the verbatim test above.
fn furniture_run_is_non_prose(run: &str) -> bool {
    run.split(' ').any(|token| {
        token.chars().any(|character| {
            character.is_ascii_digit()
                || matches!(
                    character,
                    '[' | ']' | '(' | ')' | '|' | '/' | '\u{00A7}' | '\u{2022}' | '\u{00B7}'
                )
        }) || (token.chars().count() >= 2
            && token.chars().all(|character| {
                !character.is_alphabetic()
                    || character.is_uppercase()
                    || matches!(character, '&' | '.' | '-')
            })
            && token.chars().any(|character| character.is_uppercase()))
    })
}

/// The most tokens an opening or closing run of a furniture key may hold: a running head is two
/// to eight words (`S. Kim et al.`, `CHAPTER 5. SOLUTIONS TO SELECTED EXERCISES`); a longer run
/// is already the sentence.
const FURNITURE_MAX_RUN_TOKENS: usize = 8;

/// The repeated opening and closing token runs of the document's digit-stripped edge lines.
///
/// For every token count up to `FURNITURE_MAX_RUN_TOKENS` the lines vote with their opening (or
/// closing) run of that many non-digit tokens; the winner is the *longest* run that still covers
/// enough pages — a shorter one is a truncation of it, a longer one is already into the body. A
/// run shorter than two tokens or eight characters is never furniture, and the run must not end
/// inside a word: it is whole tokens by construction.
/// Counts the distinct entries of a sorted slice — the election page lists are sorted by
/// construction, so this is a scan where the naive count allocates a copy.
trait SortedDedupCount {
    fn dedup_count(&self) -> usize;
}
impl SortedDedupCount for Vec<u32> {
    fn dedup_count(&self) -> usize {
        let mut count = 0usize;
        let mut last: Option<u32> = None;
        for page in self {
            if Some(*page) != last {
                count += 1;
                last = Some(*page);
            }
        }
        count
    }
}

/// Merges one page number into an ascending list of pages. Election inputs arrive in page
/// order, so the append fast path almost always hits; the binary-search fallback keeps a
/// worker-boundary overlap correct without the linear scan that made the merge quadratic.
fn push_page_sorted(pages: &mut Vec<u32>, page: u32) {
    if pages.last() == Some(&page) {
        return;
    }
    match pages.binary_search(&page) {
        Ok(_) => {}
        Err(position) => pages.insert(position, page),
    }
}

fn furniture_edge_token_runs(
    edge_lines: &[(String, Vec<u32>)],
    needed: f64,
    require_dense: bool,
) -> Vec<String> {
    // Two passes. The first counts how many distinct pages each single opening (or closing)
    // token covers; the second extends the runs of the lines whose first token already clears
    // the bar — every longer run is a subset of its first token's lines, so no other line can
    // elect anything. Both passes are per-line and run across scoped workers.
    fn non_digit_token_spans(text: &str) -> Vec<(usize, usize)> {
        // (start, end) byte spans of the space-separated non-digit tokens.
        let mut spans = Vec::new();
        let mut cursor = 0usize;
        for piece in text.split(' ') {
            let start = cursor;
            cursor += piece.len() + 1;
            if piece.is_empty() || piece.bytes().all(|byte| byte.is_ascii_digit()) {
                continue;
            }
            spans.push((start, start + piece.len()));
        }
        spans
    }
    // Precompute every line's spans once (cheap, per line).
    let span_table: Vec<Vec<(usize, usize)>> = edge_lines
        .iter()
        .map(|(text, _)| non_digit_token_spans(text))
        .collect();

    let workers = 4.min(edge_lines.len().div_ceil(256).max(1));
    let mut winners = Vec::new();
    for closing in [false, true] {
        // Pass one: first-token page coverage, per worker then merged.
        let count_chunk = |lines: &[(String, Vec<u32>)], spans_slice: &[Vec<(usize, usize)>]| {
            let mut first: FurnitureMap<Vec<u32>> = FurnitureMap::default();
            for ((text, line_pages), spans) in lines.iter().zip(spans_slice.iter()) {
                let mut ordered = spans.clone();
                if closing {
                    ordered.reverse();
                }
                let Some((start, end)) = ordered.first().copied() else {
                    continue;
                };
                let token = &text[start..end];
                if let Some(pages) = first.get_mut(token) {
                    for page in line_pages {
                        push_page_sorted(pages, *page);
                    }
                } else {
                    first.insert(token.to_string(), line_pages.clone());
                }
            }
            first
        };
        let chunks: Vec<FurnitureMap<Vec<u32>>> = if workers <= 1 {
            vec![count_chunk(edge_lines, &span_table)]
        } else {
            let chunk_len = edge_lines.len().div_ceil(workers);
            std::thread::scope(|scope| {
                let handles = (0..edge_lines.len())
                    .step_by(chunk_len)
                    .map(|start| {
                        let end = (start + chunk_len).min(edge_lines.len());
                        let lines = &edge_lines[start..end];
                        let spans = &span_table[start..end];
                        scope.spawn(move || count_chunk(lines, spans))
                    })
                    .collect::<Vec<_>>();
                handles
                    .into_iter()
                    .map(|handle| {
                        handle
                            .join()
                            .expect("furniture token count worker panicked")
                    })
                    .collect()
            })
        };
        let mut first_token_pages: FurnitureMap<Vec<u32>> = FurnitureMap::default();
        for partial in chunks {
            for (token, pages) in partial {
                if let Some(merged) = first_token_pages.get_mut(token.as_str()) {
                    for page in pages {
                        push_page_sorted(merged, page);
                    }
                } else {
                    first_token_pages.insert(token, pages);
                }
            }
        }
        let plausible: std::collections::HashSet<&str> = first_token_pages
            .iter()
            .filter(|(_, pages)| {
                // The page lists are sorted by construction (every merge goes through
                // `push_page_sorted`), so the distinct count is a scan, not a sort.
                pages.dedup_count() as f64 >= needed
            })
            .map(|(token, _)| token.as_str())
            .collect();
        if plausible.is_empty() {
            continue;
        }

        // Pass two: extend the plausible lines' runs, per worker then merged.
        let extend_chunk = |lines: &[(String, Vec<u32>)], spans_slice: &[Vec<(usize, usize)>]| {
            let mut by_length: Vec<FurnitureMap<Vec<u32>>> = (0..=FURNITURE_MAX_RUN_TOKENS)
                .map(|_| FurnitureMap::default())
                .collect();
            for ((text, line_pages), spans) in lines.iter().zip(spans_slice.iter()) {
                let mut ordered = spans.clone();
                if closing {
                    ordered.reverse();
                }
                if ordered.is_empty() {
                    continue;
                }
                let (start, end) = ordered[0];
                if !plausible.contains(&text[start..end]) {
                    continue;
                }
                if require_dense && (line_pages.dedup_count() as f64) < needed {
                    // Exact-repeat semantics: a run is a truncation of this line, so its
                    // electorate is a subset of the line's own pages, and a line under the bar
                    // elects nothing. Sparse lines still pass the plausible test whenever a
                    // prose opener is shared — "The" opens a third of the document — and
                    // skipping them is what keeps pass two proportional to the furniture.
                    continue;
                }
                for (index, _) in ordered.iter().take(FURNITURE_MAX_RUN_TOKENS).enumerate() {
                    let run_text: &str = if closing {
                        let count = index + 1;
                        let tail = &ordered[..count];
                        let first = tail.iter().map(|(start, _)| *start).min().unwrap_or(0);
                        let last_end = tail.iter().map(|(_, end)| *end).max().unwrap_or(0);
                        if first < last_end {
                            &text[first..last_end]
                        } else {
                            continue;
                        }
                    } else {
                        let count = index + 1;
                        let first = ordered[0].0;
                        let last_end = ordered[..count]
                            .iter()
                            .map(|(_, end)| *end)
                            .max()
                            .unwrap_or(0);
                        if first < last_end {
                            &text[first..last_end]
                        } else {
                            continue;
                        }
                    };
                    // Skipped digit tokens break the contiguity: a slice across a digit hole
                    // contains the digits, which the run semantics says are absent.
                    if !run_text.split(' ').all(|token| {
                        !token.bytes().all(|byte| byte.is_ascii_digit()) || token.is_empty()
                    }) {
                        continue;
                    }
                    if let Some(pages) = by_length[index + 1].get_mut(run_text) {
                        for page in line_pages {
                            push_page_sorted(pages, *page);
                        }
                    } else {
                        by_length[index + 1].insert(run_text.to_string(), line_pages.clone());
                    }
                }
            }
            by_length
        };
        let partials: Vec<Vec<FurnitureMap<Vec<u32>>>> = if workers <= 1 {
            vec![extend_chunk(edge_lines, &span_table)]
        } else {
            let chunk_len = edge_lines.len().div_ceil(workers);
            std::thread::scope(|scope| {
                let handles = (0..edge_lines.len())
                    .step_by(chunk_len)
                    .map(|start| {
                        let end = (start + chunk_len).min(edge_lines.len());
                        let lines = &edge_lines[start..end];
                        let spans = &span_table[start..end];
                        scope.spawn(move || extend_chunk(lines, spans))
                    })
                    .collect::<Vec<_>>();
                handles
                    .into_iter()
                    .map(|handle| {
                        handle
                            .join()
                            .expect("furniture run extension worker panicked")
                    })
                    .collect()
            })
        };
        let mut by_length: Vec<FurnitureMap<Vec<u32>>> = (0..=FURNITURE_MAX_RUN_TOKENS)
            .map(|_| FurnitureMap::default())
            .collect();
        for partial in partials {
            for (length, table) in partial.into_iter().enumerate() {
                for (run, pages) in table {
                    if let Some(merged) = by_length[length].get_mut(run.as_str()) {
                        for page in pages {
                            push_page_sorted(merged, page);
                        }
                    } else {
                        by_length[length].insert(run, pages);
                    }
                }
            }
        }
        // The longest run that still covers enough pages wins over every shorter truncation of
        // it; shorter truncations of a *different* run still stand on their own.
        let mut elected: Vec<String> = Vec::new();
        for length in (1..=FURNITURE_MAX_RUN_TOKENS).rev() {
            for (run, pages) in &by_length[length] {
                let distinct = {
                    let mut sorted = pages.clone();
                    sorted.sort_unstable();
                    sorted.dedup();
                    sorted.len()
                };
                if (distinct as f64) < needed {
                    continue;
                }
                if run.chars().count() < FURNITURE_MIN_REPEAT_CHARS {
                    continue;
                }
                let covered = elected
                    .iter()
                    .any(|winner| winner == run || winner.starts_with(&format!("{run} ")));
                if !covered {
                    elected.push(run.clone());
                }
            }
        }
        winners.extend(elected);
    }
    winners
}

/// The document-wide evidence one pass over the pages builds: the repeated edge-line set, the
/// digit-masked edge-line set, and the printed-to-physical page-number offset./// The document-wide evidence one pass over the pages builds: the repeated edge-line set, the
/// digit-masked edge-line set, and the printed-to-physical page-number offset.
struct FurnitureEvidence {
    /// The dominant `physical page − printed number` offset; the printed number of a candidate
    /// line must sit within ±1 of `page − delta`.
    page_number_delta: Option<i64>,
    /// The per-page line tables the detection scan computed, so the strip phase walks them
    /// instead of scanning every page a second time.
    line_tables: Vec<(usize, Vec<PageLine>)>,
    /// Whole-line key lookup: the strip tests every edge line against the repeated sets, and a
    /// line that matches no key — most of them — should cost a hash, not a scan of every key.
    repeated_set: std::collections::HashSet<String>,
    repeated_masked_set: std::collections::HashSet<String>,
    /// The keys pre-decoded for the matcher: the strip tests them against every edge line, and
    /// decoding them per line per key — what the byte-oriented helpers did — dominated the
    /// strip's cost.
    compiled: CompiledFurnitureKeys,
}

impl FurnitureEvidence {
    fn key_count(&self) -> usize {
        self.compiled.chars.len()
    }

    /// `furniture_prefix_len` on the pre-decoded key: the byte cap still applies, and the
    /// matcher itself allocates nothing but the window's character decode.
    fn compiled_prefix_len(&self, index: usize, haystack: &str) -> Option<usize> {
        let byte_len = self.compiled.byte_lens[index];
        let wildcards = self.compiled.wildcards[index];
        let cap = byte_len + wildcards + 1;
        let haystack = if haystack.len() > cap {
            let mut end = cap.min(haystack.len());
            while !haystack.is_char_boundary(end) {
                end += 1;
            }
            &haystack[..end.min(haystack.len())]
        } else {
            haystack
        };
        let hay_chars: Vec<char> = haystack.chars().collect();
        furniture_prefix_match(
            &self.compiled.chars[index],
            &hay_chars,
            self.compiled.masked[index],
        )
        .map(|chars| {
            hay_chars[..chars]
                .iter()
                .map(|character| character.len_utf8())
                .sum()
        })
    }

    /// The reversed twin of `compiled_prefix_len`: no string reversal, the window is walked
    /// backwards against the reversed key.
    fn compiled_suffix_len(&self, index: usize, haystack: &str) -> Option<usize> {
        let byte_len = self.compiled.byte_lens[index];
        let wildcards = self.compiled.wildcards[index];
        let cap = byte_len + wildcards + 1;
        let haystack = if haystack.len() > cap {
            let mut start = haystack.len() - cap.min(haystack.len());
            while !haystack.is_char_boundary(start) {
                start -= 1;
            }
            &haystack[start..]
        } else {
            haystack
        };
        let hay_chars: Vec<char> = haystack.chars().rev().collect();
        furniture_prefix_match(
            &self.compiled.reversed[index],
            &hay_chars,
            self.compiled.masked[index],
        )
        .map(|chars| {
            hay_chars[..chars]
                .iter()
                .map(|character| character.len_utf8())
                .sum()
        })
    }
}

impl FurnitureEvidence {
    /// Whether `value` is the page number `page` would print under the document's offset.
    fn is_page_number(&self, page: u32, value: u32) -> bool {
        let Some(delta) = self.page_number_delta else {
            return false;
        };
        let expected = i64::from(page) - delta;
        (i64::from(value) - expected).abs() <= 1
    }

    fn needed_pages(page_count: usize) -> f64 {
        (FURNITURE_MIN_REPEAT_PAGES as f64).max(FURNITURE_REPEAT_PAGE_SHARE * page_count as f64)
    }
}

/// Builds the furniture evidence from one pass over the document's pages.
fn detect_furniture_evidence(pages: &[PageText]) -> FurnitureEvidence {
    let needed = FurnitureEvidence::needed_pages(pages.len());
    // The normalised text of every edge line of the document, plus every line's digit-only
    // votes for the printed-to-physical offset map. Bare digit lines vote anywhere on the
    // page — they can only elect an offset, never be removed mid-page — while glued digits vote
    // only inside the fixpoint below, once the keys around them are stripped.
    let scan_chunk = |pages: &[PageText]| -> FurnitureScan {
        let mut edge_lines: Vec<(u32, String)> = Vec::new();
        let mut deltas: HashMap<i64, usize> = HashMap::new();
        let mut tables: Vec<(usize, Vec<PageLine>)> = Vec::new();
        for (page_index, page) in pages.iter().enumerate() {
            let (lines, count) = page_lines(&page.text);
            tables.push((page_index, lines));
            let lines = &tables.last().expect("just pushed").1;
            for line in lines {
                let body = &page.text[line.start..line.end];
                let at_edge = furniture_at_edge(line.index, count);
                // The byte-level fast path: a line that holds letters votes nothing (the digit
                // votes are digit-only lines or digit tokens), so only edge lines ever get
                // normalised — which is also why the scan skips interior lines only: an edge
                // line is normalised either way, lettered or not. Most of a document's lines
                // are interior, and most of them end here.
                if !at_edge
                    && body
                        .bytes()
                        .any(|byte| byte.is_ascii_alphabetic() || byte >= 0x80)
                {
                    continue;
                }
                let text = furniture_norm(body);
                if text.is_empty() {
                    continue;
                }
                let mut votes: Vec<u32> = Vec::new();
                if text.len() <= FURNITURE_MAX_PAGE_NUMBER_DIGITS
                    && text.bytes().all(|byte| byte.is_ascii_digit())
                    && let Ok(value) = text.parse::<u32>()
                {
                    votes.push(value);
                }
                if let Some(value) = printed_page_number(&text) {
                    votes.push(value);
                }
                if at_edge {
                    edge_lines.push((page.number, furniture_edge_window(&text)));
                    // A digit token at either end of an edge line seeds the offset election
                    // even before anything is stripped — the census cheap pass's own
                    // electorate. The election itself is the protection: furniture numbers
                    // agree on one offset across the document, prose numbers do not.
                    for token in [leading_digit_token(&text), trailing_digit_token(&text)]
                        .into_iter()
                        .flatten()
                    {
                        if token.0 < text.len() {
                            votes.push(token.1);
                        }
                    }
                }
                for value in votes {
                    *deltas
                        .entry(i64::from(page.number) - i64::from(value))
                        .or_insert(0) += 1;
                }
            }
        }
        (edge_lines, deltas, tables)
    };
    let workers = 4.min(pages.len().div_ceil(128));
    let chunks: Vec<FurnitureScan> = if workers <= 1 {
        vec![scan_chunk(pages)]
    } else {
        let chunk = pages.len().div_ceil(workers);
        std::thread::scope(|scope| {
            let handles = (0..pages.len())
                .step_by(chunk)
                .map(|start| {
                    let end = (start + chunk).min(pages.len());
                    let slice = &pages[start..end];
                    scope.spawn(move || {
                        let (edge_lines, deltas, mut tables) = scan_chunk(slice);
                        for table in tables.iter_mut() {
                            table.0 += start;
                        }
                        (edge_lines, deltas, tables)
                    })
                })
                .collect::<Vec<_>>();
            handles
                .into_iter()
                .map(|handle| handle.join().expect("furniture detection worker panicked"))
                .collect()
        })
    };
    let mut edge_lines: Vec<(u32, String)> = Vec::new();
    let mut seed_deltas: HashMap<i64, usize> = HashMap::new();
    let mut delta_order: Vec<i64> = Vec::new();
    let mut line_tables: Vec<(usize, Vec<PageLine>)> = Vec::new();
    for (chunk_lines, chunk_deltas, chunk_tables) in chunks {
        edge_lines.extend(chunk_lines);
        line_tables.extend(chunk_tables);
        for (delta, count) in chunk_deltas {
            let entry = seed_deltas.entry(delta).or_insert_with(|| {
                delta_order.push(delta);
                0
            });
            *entry += count;
        }
    }
    let distinct_pages = |numbers: &[u32]| -> usize {
        let mut unique = numbers.to_vec();
        unique.sort_unstable();
        unique.dedup();
        unique.len()
    };
    fn elect_delta(delta_order: &[i64], deltas: &HashMap<i64, usize>, needed: f64) -> Option<i64> {
        delta_order
            .iter()
            .filter(|delta| deltas.get(*delta).copied().unwrap_or(0) as f64 >= needed)
            .max_by_key(|delta| deltas.get(*delta).copied().unwrap_or(0))
            .copied()
    }
    let mut repeated: Vec<String> = Vec::new();
    let mut repeated_masked: Vec<String> = Vec::new();
    let mut deltas = seed_deltas.clone();
    let mut page_number_delta = elect_delta(&delta_order, &deltas, needed);
    // The fixpoint: a running head glued behind the page number is invisible until the number
    // is stripped, and the number is invisible until the head is. Each round strips the edge
    // lines with the keys and the offset elected so far and re-votes everything; the loop ends
    // when a round elects nothing new, and in practice takes two rounds.
    for _round in 0..2 {
        // Strip every edge line with the evidence of the round so far. `digit_votable` is the
        // lines the keys (not the digits) were actually trimmed off: only they re-vote their
        // exposed number — the digit of a line that kept its prose beside it can be a table's
        // row number, which must never elect an offset.
        let mut digit_votable: Vec<(u32, String)> = Vec::new();
        let nothing_elected =
            repeated.is_empty() && repeated_masked.is_empty() && page_number_delta.is_none();
        let compiled = CompiledFurnitureKeys::compile(&repeated, &repeated_masked);
        let strip_chunk = |lines: &[(u32, String)],
                           compiled: &CompiledFurnitureKeys,
                           delta: Option<i64>|
         -> FurnitureStripRound {
            let mut votable = Vec::new();
            let stripped = lines
                .iter()
                .map(|(page, text)| {
                    let key_stripped = strip_edge_line_compiled(text, compiled, None, *page);
                    let stripped = strip_edge_line_compiled(text, compiled, delta, *page);
                    if key_stripped != *text && key_stripped != stripped {
                        votable.push((*page, key_stripped));
                    }
                    (*page, stripped)
                })
                .collect::<Vec<_>>();
            (stripped, votable)
        };
        let stripped_lines = if nothing_elected {
            // Round zero: there is nothing to strip yet, so the lines vote as they are.
            edge_lines.clone()
        } else {
            let workers = 4.min(edge_lines.len().div_ceil(512).max(1));
            let mut results: Vec<FurnitureStripRound> = if workers <= 1 {
                vec![strip_chunk(&edge_lines, &compiled, page_number_delta)]
            } else {
                let chunk_len = edge_lines.len().div_ceil(workers);
                std::thread::scope(|scope| {
                    let handles = (0..edge_lines.len())
                        .step_by(chunk_len)
                        .map(|start| {
                            let end = (start + chunk_len).min(edge_lines.len());
                            let lines = &edge_lines[start..end];
                            let keys = &compiled;
                            let delta = page_number_delta;
                            scope.spawn(move || strip_chunk(lines, keys, delta))
                        })
                        .collect::<Vec<_>>();
                    handles
                        .into_iter()
                        .map(|handle| handle.join().expect("furniture strip worker panicked"))
                        .collect()
                })
            };
            let mut stripped = Vec::new();
            for (lines, votable) in results.drain(..) {
                stripped.extend(lines);
                digit_votable.extend(votable);
            }
            stripped
        };
        // Re-vote the glued digits on the stripped lines. Only a digit exposed by the
        // stripping votes — one whose neighbours were furniture, not one that sits at the end
        // of real prose: the test is that the stripped line holds nothing but that digit and
        // the furniture tokens around it, so a table row number landing at a page edge, which
        // keeps the table's prose beside it, cannot elect an offset.
        for (page, text) in &digit_votable {
            let mut votes: Vec<u32> = Vec::new();
            for token in [leading_digit_token(text), trailing_digit_token(text)]
                .into_iter()
                .flatten()
            {
                votes.push(token.1);
            }
            votes.sort_unstable();
            votes.dedup();
            for value in votes {
                let delta = i64::from(*page) - i64::from(value);
                if !delta_order.contains(&delta) {
                    delta_order.push(delta);
                }
                *deltas.entry(delta).or_insert(0) += 1;
            }
        }
        let new_delta = elect_delta(&delta_order, &deltas, needed);
        if new_delta == page_number_delta && !repeated.is_empty() {
            // The keys are stable when the offset is: the only thing a round changes is which
            // digits are stripped, and a round that strips the same digits elects the same keys.
            break;
        }
        // Only round zero elects keys. Round one's electorate differs from round zero's by
        // the digits the offset now strips, and the keys it could still uncover are chapter
        // titles glued behind their numbers — the corpus census measures the whole difference
        // at a handful of units across 122 inputs, while the round costs a full second pass
        // over every edge line of the document. The digits still vote in round one (the vote
        // loop above runs first), so the offset itself keeps its fixpoint.
        if _round > 0 {
            break;
        }
        // Re-elect the keys on the digit-free lines: the exact and masked whole-line repeats
        // first, then the token-prefix/suffix runs.
        fn digit_free_chunk<'x>(
            lines: &'x [(u32, String)],
        ) -> Vec<(u32, std::borrow::Cow<'x, str>)> {
            digit_free_chunk_inner(lines)
        }
        fn digit_free_chunk_inner<'x>(
            lines: &'x [(u32, String)],
        ) -> Vec<(u32, std::borrow::Cow<'x, str>)> {
            lines
                .iter()
                .map(|(page, text)| {
                    let mut stripped = text.as_str();
                    if let Some((length, _)) = leading_digit_token(stripped)
                        && stripped[length..].starts_with(' ')
                    {
                        stripped = stripped[length..].trim_start_matches(' ');
                    }
                    if let Some((length, _)) = trailing_digit_token(stripped)
                        && stripped[..stripped.len() - length].ends_with(' ')
                    {
                        stripped = stripped[..stripped.len() - length].trim_end_matches(' ');
                    }
                    // A borrow whenever nothing was trimmed: most lines keep no edge digit,
                    // and the string is only materialised for the few that do.
                    if stripped.len() == text.len() {
                        (*page, std::borrow::Cow::Borrowed(text.as_str()))
                    } else {
                        (*page, std::borrow::Cow::Owned(stripped.to_string()))
                    }
                })
                .collect::<Vec<_>>()
        }
        let digit_free: Vec<(u32, std::borrow::Cow<'_, str>)> = {
            let workers = 4.min(stripped_lines.len().div_ceil(512).max(1));
            if workers <= 1 {
                digit_free_chunk(&stripped_lines)
            } else {
                let chunk_len = stripped_lines.len().div_ceil(workers);
                std::thread::scope(|scope| {
                    let handles = (0..stripped_lines.len())
                        .step_by(chunk_len)
                        .map(|start| {
                            let end = (start + chunk_len).min(stripped_lines.len());
                            let lines = &stripped_lines[start..end];
                            scope.spawn(move || digit_free_chunk(lines))
                        })
                        .collect::<Vec<_>>();
                    handles
                        .into_iter()
                        .map(|handle| handle.join().expect("furniture digit-free worker panicked"))
                        .flat_map(|chunk| chunk.into_iter())
                        .collect::<Vec<_>>()
                })
            }
        };
        // Dedupe before electing: a furniture document repeats the same edge line on nearly
        // every page, and the elections' cost is per line, not per distinct line. The page
        // list of a deduped entry is what every election downstream consumes.
        let mut unique_lines: FurnitureMap<Vec<u32>> = FurnitureMap::default();
        let mut unique_order: Vec<String> = Vec::new();
        for (page, text) in &digit_free {
            let text = text.as_ref();
            if text.is_empty() {
                continue;
            }
            if let Some(pages) = unique_lines.get_mut(text) {
                if pages.last() != Some(page) {
                    pages.push(*page);
                }
            } else {
                unique_lines.insert(text.to_string(), vec![*page]);
                unique_order.push(text.to_string());
            }
        }
        let mut edge_masked: FurnitureMap<Vec<u32>> = FurnitureMap::default();
        for text in &unique_order {
            let pages = &unique_lines[text.as_str()];
            let masked = furniture_mask_digits(text);
            if masked == *text {
                // No digits to mask: the masked electorate is this line's verbatim electorate,
                // already keyed under the same text — no need to duplicate it.
                continue;
            }
            if let Some(entry) = edge_masked.get_mut(masked.as_str()) {
                for page in pages {
                    push_page_sorted(entry, *page);
                }
            } else {
                edge_masked.insert(masked, pages.clone());
            }
        }
        let mut new_repeated = repeated.clone();
        for (text, numbers) in &unique_lines {
            if distinct_pages(numbers) as f64 >= needed
                && text.chars().count() >= FURNITURE_MIN_REPEAT_CHARS
                && furniture_is_lettered(text)
                && !new_repeated.contains(text)
            {
                new_repeated.push(text.clone());
            }
        }
        let unique_pairs: Vec<(String, Vec<u32>)> = unique_order
            .iter()
            .map(|text| (text.clone(), unique_lines[text.as_str()].clone()))
            .collect();
        // The unmasked and the masked token-run elections are independent computations over
        // the same immutable input: they run side by side. The masked side's preparation —
        // masking and re-deduping the lines — is part of its worker.
        // Token-prefix/suffix runs elect in round zero only. Round one's electorate differs
        // from round zero's by the digits the offset now strips, and a run's letters are
        // exactly what the digits are not — the census measures the difference at a handful of
        // units corpus-wide, while the round costs a second pass over every edge line.
        let skip_runs = _round > 0;
        let masked_side = std::thread::scope(|scope| {
            let pairs = &unique_pairs;
            let handle = scope.spawn(move || {
                // The masked lines dedupe again: a running head whose only variety is the
                // chapter number collapses to one line here, which is exactly what makes its
                // electorate the union of the varieties' pages.
                let mut masked_unique: FurnitureMap<Vec<u32>> = FurnitureMap::default();
                let mut masked_order: Vec<String> = Vec::new();
                for (text, line_pages) in pairs {
                    let masked = furniture_mask_digits(text);
                    if let Some(pages) = masked_unique.get_mut(masked.as_str()) {
                        for page in line_pages {
                            push_page_sorted(pages, *page);
                        }
                    } else {
                        masked_unique.insert(masked.clone(), line_pages.clone());
                        masked_order.push(masked);
                    }
                }
                // Only a run containing `#` is ever admitted from this side, and a masked line
                // without one is byte-identical to its unmasked form — the unmasked election
                // already considers it with the same pages. Filtering here keeps exactly the
                // input the masked election can win with, no semantics touched.
                let masked_pairs: Vec<(String, Vec<u32>)> = masked_order
                    .iter()
                    .filter(|text| text.contains('#'))
                    .map(|text| (text.clone(), masked_unique[text.as_str()].clone()))
                    .collect();
                if masked_pairs.is_empty() {
                    return Vec::new();
                }
                furniture_edge_token_runs(&masked_pairs, needed, false)
            });
            let unmasked_runs = furniture_edge_token_runs(&unique_pairs, needed, true);
            (
                unmasked_runs,
                handle.join().expect("masked run election worker panicked"),
            )
        });
        let (unmasked_runs, masked_runs) = if skip_runs {
            (Vec::new(), Vec::new())
        } else {
            masked_side
        };
        for run in unmasked_runs {
            if furniture_run_is_non_prose(&run)
                && furniture_is_lettered(&run)
                && !new_repeated.contains(&run)
            {
                new_repeated.push(run);
            }
        }
        new_repeated.sort();
        let mut new_masked = repeated_masked.clone();
        for (masked, numbers) in &edge_masked {
            if distinct_pages(numbers) as f64 >= needed
                && masked.contains('#')
                && masked.chars().count() >= FURNITURE_MIN_REPEAT_CHARS
                && !new_masked.contains(masked)
            {
                new_masked.push(masked.clone());
            }
        }
        for run in masked_runs {
            if run.contains('#')
                && furniture_run_is_non_prose(&run)
                && furniture_is_lettered(&run)
                && !new_masked.contains(&run)
            {
                new_masked.push(run);
            }
        }
        new_masked.sort();
        if new_delta == page_number_delta
            && new_repeated == repeated
            && new_masked == repeated_masked
        {
            break;
        }
        repeated = new_repeated;
        repeated_masked = new_masked;
        page_number_delta = new_delta;
    }
    let compiled_evidence = CompiledFurnitureKeys::compile(&repeated, &repeated_masked);
    FurnitureEvidence {
        repeated_set: repeated.iter().cloned().collect(),
        repeated_masked_set: repeated_masked.iter().cloned().collect(),
        page_number_delta,
        line_tables,
        compiled: compiled_evidence,
    }
}

/// One edge line with the furniture elected so far trimmed off it: the keys off its start and
/// end, then the page number off either edge. This is the detection pass's view of the same
/// trimming `strip_furniture_line` performs; it never cuts inside the line.
/// The furniture keys decoded for the char matcher: compiling them once per election round
/// (or once per document in the strip phase) instead of per line is the difference between
/// O(keys) and O(keys × lines) allocation.
struct CompiledFurnitureKeys {
    chars: Vec<Vec<char>>,
    reversed: Vec<Vec<char>>,
    byte_lens: Vec<usize>,
    wildcards: Vec<usize>,
    masked: Vec<bool>,
}

impl CompiledFurnitureKeys {
    fn compile(repeated: &[String], repeated_masked: &[String]) -> Self {
        let all: Vec<&String> = repeated.iter().chain(repeated_masked.iter()).collect();
        let masked: Vec<bool> = std::iter::repeat_n(false, repeated.len())
            .chain(std::iter::repeat_n(true, repeated_masked.len()))
            .collect();
        CompiledFurnitureKeys {
            chars: all.iter().map(|key| key.chars().collect()).collect(),
            reversed: all.iter().map(|key| key.chars().rev().collect()).collect(),
            byte_lens: all.iter().map(|key| key.len()).collect(),
            wildcards: all
                .iter()
                .map(|key| {
                    key.chars()
                        .filter(|character| *character == ' ' || *character == '#')
                        .count()
                })
                .collect(),
            masked,
        }
    }
}

fn strip_edge_line_compiled(
    text: &str,
    keys: &CompiledFurnitureKeys,
    delta: Option<i64>,
    page: u32,
) -> String {
    // The matcher works on characters, so the line and the keys are decoded once and the loop
    // slides a window over them: a strip is always edge-consumption, and `text[a..b]` at the
    // end is the whole result. Anything else allocated per key per pass here.
    let hay: Vec<char> = text.chars().collect();
    // `byte_offsets[i]` is the byte offset of the i-th character, so a char window's byte
    // length — the comparison the byte-oriented rules use — is a subtraction instead of a
    // per-key rescan.
    let mut byte_offsets = Vec::with_capacity(hay.len() + 1);
    {
        let mut offset = 0usize;
        for character in &hay {
            byte_offsets.push(offset);
            offset += character.len_utf8();
        }
        byte_offsets.push(offset);
    }
    let mut a = 0usize;
    let mut b = hay.len();
    // A char-index window maps back to bytes through the line itself, walked once at the end.
    let slice_chars = |window: &[char], start: usize, end: usize| -> String {
        window[start..end].iter().collect()
    };
    loop {
        let before_a = a;
        let before_b = b;
        for index in 0..keys.chars.len() {
            if b <= a {
                break;
            }
            let window_bytes = byte_offsets[b] - byte_offsets[a];
            // The byte-length guard of the trimming rule: the key must leave at least one byte
            // of the line behind it.
            if window_bytes <= keys.byte_lens[index] {
                continue;
            }
            let window = &hay[a..b];
            let key_chars = &keys.chars[index];
            // Prefix match.
            if window.len() > key_chars.len()
                && let Some(consumed) =
                    furniture_prefix_match(key_chars, window, keys.masked[index])
                && consumed < window.len()
                && window[consumed] == ' '
            {
                let mut rest = consumed;
                while rest < window.len() && window[rest] == ' ' {
                    rest += 1;
                }
                a += rest;
                continue;
            }
            // Suffix match: the prefix matcher on reversed windows. The window is reversed per
            // key at the moment; a line with no suffix match anywhere reverses once per key —
            // but the window only ever shrinks, so the reversals shorten as the loop strips.
            if window.len() > key_chars.len() {
                let reversed_window: Vec<char> = window.iter().rev().copied().collect();
                if let Some(consumed) = furniture_prefix_match(
                    &keys.reversed[index],
                    &reversed_window,
                    keys.masked[index],
                ) && consumed < reversed_window.len()
                    && reversed_window[consumed] == ' '
                {
                    let mut rest = consumed;
                    while rest < reversed_window.len() && reversed_window[rest] == ' ' {
                        rest += 1;
                    }
                    b -= rest;
                }
            }
        }
        if let Some(delta) = delta {
            // One digit trim per edge, exactly as the strip phase: detection must see the same
            // lines the removal produces.
            let expected = i64::from(page) - delta;
            let matches = |value: u32| (i64::from(value) - expected).abs() <= 1;
            let body = slice_chars(&hay, a, b);
            let mut led = false;
            if let Some((length, value)) = leading_digit_token(&body)
                && length < body.len()
                && matches(value)
                && body[length..].starts_with(' ')
            {
                let mut rest = length;
                let bytes = body.as_bytes();
                while rest < body.len() && bytes[rest] == b' ' {
                    rest += 1;
                }
                a += body[..rest].chars().count();
                led = true;
            }
            let _ = led;
            let body = slice_chars(&hay, a, b);
            if let Some((length, value)) = trailing_digit_token(&body)
                && length < body.len()
                && matches(value)
                && body[..body.len() - length].ends_with(' ')
            {
                let mut start = body.len() - length;
                let bytes = body.as_bytes();
                while start > 0 && bytes[start - 1] == b' ' {
                    start -= 1;
                }
                b -= body[start..].chars().count();
            }
        }
        if a == before_a && b == before_b {
            break;
        }
    }
    slice_chars(&hay, a, b)
}

/// The new content of one line after its furniture is trimmed: `(start, end)` byte offsets
/// within the line's own content slice. `(0, len)` is "unchanged", an empty range is "the whole
/// line was furniture".
fn strip_furniture_line(
    content: &str,
    page: u32,
    at_edge: bool,
    evidence: &FurnitureEvidence,
) -> (usize, usize) {
    let mut start = 0usize;
    let mut end = content.len();
    let mut leading_digit_trimmed = false;
    let mut trailing_digit_trimmed = false;
    loop {
        if start >= end {
            break;
        }
        let body = &content[start..end];
        let text = furniture_norm_cow(body);
        // A line that *is* one repeated furniture line (exact, or its digit-masked form) is
        // furniture outright — but only at an edge: a line the prose genuinely repeats sits
        // mid-page.
        if at_edge {
            if evidence.repeated_set.contains(text.as_ref()) {
                start = end;
                break;
            }
            let masked = furniture_mask_digits(&text);
            if evidence.repeated_masked_set.contains(&masked) {
                start = end;
                break;
            }
            // A line that is exactly the page's own number, in any of the page-number shapes.
            if let Some(value) = printed_page_number(&text)
                && evidence.is_page_number(page, value)
            {
                start = end;
                break;
            }
        }
        // An arXiv margin stamp anywhere in the line: dropped when it covers the whole line,
        // trimmed when it opens or closes it, left alone inside — a string cut there would
        // delete real prose.
        if let Some((span_start, span_end)) = arxiv_stamp_span(body) {
            let before_blank = furniture_blank(&body[..span_start]);
            let after_blank = furniture_blank(&body[span_end..]);
            if before_blank && after_blank {
                start = end;
                break;
            }
            if before_blank {
                start = skip_blank_forward(content, start + span_end, end);
                continue;
            }
            if after_blank {
                end = skip_blank_backward(content, start, start + span_start);
                continue;
            }
        }
        // Furniture glued onto real text at the line's start or end is trimmed there — at the
        // page's edges only, which is both the cheap pass's detection scope and the precision
        // test: mid-page the same words are prose. A bare digit prefix or suffix trims only
        // when it is this page's own number, so prose numbers and table row numbers are never
        // touched.
        if !at_edge {
            break;
        }
        let mut trimmed = false;
        for index in 0..evidence.key_count() {
            if let Some(length) = evidence.compiled_prefix_len(index, body)
                && length < body.len()
                && body[length..]
                    .chars()
                    .next()
                    .is_some_and(|character| character.is_whitespace() || character.is_control())
            {
                start = skip_blank_forward(content, start + length, end);
                trimmed = true;
                break;
            }
            if let Some(length) = evidence.compiled_suffix_len(index, body)
                && length < body.len()
                && body[..body.len() - length]
                    .chars()
                    .next_back()
                    .is_some_and(|character| character.is_whitespace() || character.is_control())
            {
                end = skip_blank_backward(content, start, end - length);
                trimmed = true;
                break;
            }
        }
        if trimmed {
            continue;
        }
        if at_edge {
            // A page-number token glued to the line's start (`2 S. Kim et al. input.`) or end
            // (`…the returns on 5`), but only when it is this page's own printed number. Each
            // edge yields at most one digit trim: without that limit a math-heavy line, whose
            // trailing formulae end in number after number, is eaten digit by digit until
            // nothing of the line is left.
            if !leading_digit_trimmed
                && let Some((length, value)) = leading_digit_token(body)
                && length < body.len()
                && evidence.is_page_number(page, value)
                && body[length..]
                    .chars()
                    .next()
                    .is_some_and(char::is_whitespace)
            {
                start = skip_blank_forward(content, start + length, end);
                leading_digit_trimmed = true;
                continue;
            }
            if !trailing_digit_trimmed
                && let Some((length, value)) = trailing_digit_token(body)
                && length < body.len()
                && evidence.is_page_number(page, value)
                && body[..body.len() - length]
                    .chars()
                    .next_back()
                    .is_some_and(char::is_whitespace)
            {
                end = skip_blank_backward(content, start, end - length);
                trailing_digit_trimmed = true;
                continue;
            }
        }
        break;
    }
    (start, end)
}

/// A digit token (1–4 digits) at the start of `text`: `(length, value)`.
fn leading_digit_token(text: &str) -> Option<(usize, u32)> {
    let mut end = 0usize;
    for character in text.chars() {
        if character.is_ascii_digit() && end < FURNITURE_MAX_PAGE_NUMBER_DIGITS {
            end += 1;
        } else {
            break;
        }
    }
    if end == 0 {
        return None;
    }
    text[..end].parse().ok().map(|value| (end, value))
}

/// A digit token (1–4 digits) at the end of `text`: `(length, value)`.
fn trailing_digit_token(text: &str) -> Option<(usize, u32)> {
    let mut length = 0usize;
    for character in text.chars().rev() {
        if character.is_ascii_digit() && length < FURNITURE_MAX_PAGE_NUMBER_DIGITS {
            length += 1;
        } else {
            break;
        }
    }
    if length == 0 {
        return None;
    }
    text[text.len() - length..]
        .parse()
        .ok()
        .map(|value| (length, value))
}

/// Applies the byte removals to one chunk, splitting it where a removal cuts it in two, and
/// re-trims the pieces — the same shape `normalized_page_text` already publishes (a chunk never
/// carries leading or trailing whitespace). `edits` are byte ranges of the page text, sorted.
fn subtract_edits_from_chunk(
    chunk_start: usize,
    chunk: &str,
    edits: &[(usize, usize)],
) -> Vec<String> {
    let chunk_end = chunk_start + chunk.len();
    let mut pieces = Vec::new();
    let mut cursor = chunk_start;
    for &(edit_start, edit_end) in edits {
        if edit_end <= chunk_start || edit_start >= chunk_end {
            continue;
        }
        let cut_start = edit_start.max(chunk_start);
        let cut_end = edit_end.min(chunk_end);
        if cut_start > cursor {
            pieces.push(&chunk[cursor - chunk_start..cut_start - chunk_start]);
        }
        cursor = cursor.max(cut_end);
    }
    if chunk_end > cursor {
        pieces.push(&chunk[cursor - chunk_start..]);
    }
    pieces
        .into_iter()
        .map(|piece| piece.trim().to_string())
        .filter(|piece| !piece.is_empty())
        .collect()
}

/// Drops the page furniture out of every page's text and chunks in place.
///
/// The text and the chunks are rebuilt from the same byte removals, so the invariant the heading
/// inference relies on — every chunk occurs in the page text in order — survives the pass: a
/// removal inside a chunk splits it in two, a removal at its edge trims it, and an empty chunk is
/// dropped. When the removal leaves nothing on the page the page's text is empty, exactly as an
/// extraction error already leaves it.
/// Furniture is a small part of any real document's text — 0.6% of the census corpus's
/// characters. A document whose removals would exceed this share is not a document with
/// furniture; it is one whose pages genuinely repeat their text (a fixture or a proof sheet),
/// and the pass leaves it alone rather than eating its body.
const FURNITURE_MAX_REMOVED_SHARE: f64 = 0.25;

/// The strip phase's per-page edit list, the bytes the removals cover and the document's text
/// size: the three facts `remove_page_furniture` needs before it can apply anything.
type FurnitureEditPlan = (Vec<(usize, Vec<(usize, usize)>)>, usize, usize);

/// One detection round's strip output: the edge lines with the round's evidence trimmed off,
/// and the lines the keys (rather than the digits) exposed — the only lines allowed to re-vote
/// their numbers.
type FurnitureStripRound = (Vec<(u32, String)>, Vec<(u32, String)>);

/// The number of page chunks the strip phase is spread over. Detection itself is a single
/// pass over the edge lines; the strip scans every page's lines, and the pages are independent
/// once the evidence is fixed.
fn page_furniture_edits(pages: &[PageText], evidence: &FurnitureEvidence) -> FurnitureEditPlan {
    let workers = 4.min(pages.len().div_ceil(64));
    if workers <= 1 {
        return page_furniture_edits_range(pages, evidence, 0..pages.len(), 0);
    }
    let chunk = pages.len().div_ceil(workers);
    let mut results: Vec<FurnitureEditPlan> = std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for start in (0..pages.len()).step_by(chunk) {
            let end = (start + chunk).min(pages.len());
            let slice = &pages[start..end];
            handles.push(scope.spawn(move || {
                let (mut edits, removed, total) =
                    page_furniture_edits_range(slice, evidence, 0..slice.len(), start);
                for edit in edits.iter_mut() {
                    edit.0 += start;
                }
                (std::mem::take(&mut edits), removed, total)
            }));
        }
        handles
            .into_iter()
            .map(|handle| handle.join().expect("furniture strip worker panicked"))
            .collect()
    });
    let mut edits = Vec::new();
    let mut removed = 0usize;
    let mut total = 0usize;
    for (mut page_edits, chunk_removed, chunk_total) in results.drain(..) {
        edits.append(&mut page_edits);
        removed += chunk_removed;
        total += chunk_total;
    }
    (edits, removed, total)
}

fn page_furniture_edits_range(
    pages: &[PageText],
    evidence: &FurnitureEvidence,
    range: std::ops::Range<usize>,
    global_offset: usize,
) -> FurnitureEditPlan {
    let mut page_edits: Vec<(usize, Vec<(usize, usize)>)> = Vec::new();
    let mut removed_bytes = 0usize;
    let mut total_bytes = 0usize;
    for page_index in range {
        let page = &pages[page_index];
        total_bytes += page.text.len();
        // The detection scan already walked this page's lines; the strip reuses its table
        // instead of scanning the bytes again. Pages the scan missed (none in practice) fall
        // back to a fresh scan.
        let scanned = evidence
            .line_tables
            .binary_search_by_key(&(page_index + global_offset), |(index, _)| *index)
            .ok()
            .map(|position| evidence.line_tables[position].1.as_slice());
        let owned;
        let lines: &[PageLine] = match scanned {
            Some(lines) => lines,
            None => {
                owned = page_lines(&page.text).0;
                &owned
            }
        };
        let count = lines.len();
        if lines.is_empty() {
            continue;
        }
        let mut edits: Vec<(usize, usize)> = Vec::new();
        // The arXiv stamp is the only thing an interior line can lose, so a page without the
        // string anywhere skips the interior scan outright — the memchr over the page is one
        // pass where per-line checks are one per line.
        let page_has_stamp = page.text.contains("arXiv");
        let evidence_empty = evidence.key_count() == 0 && evidence.page_number_delta.is_none();
        if evidence_empty && !page_has_stamp {
            // No keys, no offset, no stamp: nothing on this page can be trimmed, and the line
            // walk below would test every line to the same effect.
            continue;
        }
        for line in lines {
            let content = &page.text[line.start..line.end];
            // Interior lines are only ever touched for the arXiv stamp: everything else the
            // pass removes is edge furniture.
            if !furniture_at_edge(line.index, count)
                && (!page_has_stamp || !content.contains("arXiv"))
            {
                continue;
            }
            if evidence_empty && furniture_at_edge(line.index, count) && !content.contains("arXiv")
            {
                // No keys, no offset: the only edge-line removal left is the stamp.
                continue;
            }
            let (start, end) = strip_furniture_line(
                content,
                page.number,
                furniture_at_edge(line.index, count),
                evidence,
            );
            if start == 0 && end == content.len() {
                continue;
            }
            // Removing a whole line takes one of its line breaks with it, so two body lines
            // separated only by furniture do not become a blank-line paragraph break they never
            // had. Trailing whitespace of the line goes with the trimmed content.
            if start >= end {
                if line.end < page.text.len() && page.text.as_bytes()[line.end] == b'\n' {
                    edits.push((line.start, line.end + 1));
                } else if line.start > 0 && page.text.as_bytes()[line.start - 1] == b'\n' {
                    edits.push((line.start - 1, line.end));
                } else {
                    edits.push((line.start, line.end));
                }
                continue;
            }
            if start > 0 {
                edits.push((line.start, line.start + start));
            }
            if end < content.len() {
                edits.push((line.start + end, line.end));
            }
        }
        if edits.is_empty() {
            continue;
        }
        edits.sort_unstable();
        edits.dedup();
        // Adjacent removals merge (a trimmed line end and a dropped next line share no byte,
        // but a dropped line plus its newline can abut the next edit).
        let mut merged: Vec<(usize, usize)> = Vec::with_capacity(edits.len());
        for edit in edits {
            if let Some(last) = merged.last_mut()
                && edit.0 <= last.1
            {
                last.1 = last.1.max(edit.1);
                continue;
            }
            merged.push(edit);
        }
        removed_bytes += merged.iter().map(|(start, end)| end - start).sum::<usize>();
        page_edits.push((page_index, merged));
    }
    (page_edits, removed_bytes, total_bytes)
}

pub(crate) fn remove_page_furniture(pages: &mut [PageText]) {
    if pages.is_empty() {
        return;
    }
    let evidence = detect_furniture_evidence(pages);
    let (page_edits, removed_bytes, total_bytes) = page_furniture_edits(pages, &evidence);
    // The all-or-nothing guard: furniture never approaches a tenth of a document's text, so a
    // removal plan that would is a misread of a repetitive document, not furniture.
    if total_bytes == 0 || removed_bytes as f64 > FURNITURE_MAX_REMOVED_SHARE * total_bytes as f64 {
        return;
    }
    // Applying one page's edits is independent of every other page, so the rebuilds spread
    // over scoped workers; each worker owns a disjoint slice of the pages.
    fn apply_page_edits(page: &mut PageText, edits: &[(usize, usize)]) {
        let mut text = String::with_capacity(page.text.len());
        let mut cursor = 0usize;
        for &(start, end) in edits {
            text.push_str(&page.text[cursor..start]);
            cursor = end;
        }
        text.push_str(&page.text[cursor..]);
        let original = std::mem::replace(&mut page.text, text);
        // Each chunk is located in the original text in order, the removals are subtracted from
        // its range, and the surviving pieces — trimmed, empties dropped — are the new chunks.
        let mut chunks = Vec::new();
        let mut scan = 0usize;
        for chunk in std::mem::take(&mut page.chunks) {
            let Some(relative) = original[scan..].find(chunk.as_str()) else {
                // A chunk the text no longer explains is kept as it is rather than dropped:
                // losing text silently is worse than a stale piece.
                chunks.push(chunk);
                continue;
            };
            let chunk_start = scan + relative;
            scan = chunk_start + chunk.len();
            chunks.extend(subtract_edits_from_chunk(chunk_start, &chunk, edits));
        }
        page.chunks = chunks;
    }
    let apply_workers = 4.min(page_edits.len().div_ceil(64).max(1));
    if apply_workers <= 1 {
        for (page_index, edits) in &page_edits {
            apply_page_edits(&mut pages[*page_index], edits);
        }
    } else {
        // Split into contiguous spans of the edit list, then hand each worker the page slice
        // its span covers — the spans are disjoint because the edits are in page order.
        let span_len = page_edits.len().div_ceil(apply_workers);
        let mut spans: Vec<(usize, usize)> = Vec::new(); // (first page, past-last page)
        for chunk in page_edits.chunks(span_len) {
            let first = chunk[0].0;
            let last = chunk[chunk.len() - 1].0 + 1;
            spans.push((first, last));
        }
        std::thread::scope(|scope| {
            // `rest` must be advanced to each span's first page before its slice is taken:
            // `split_at_mut` counts from the slice's start, and the spans of a document with
            // furniture-free pages do not tile the page list — the pages before the first span
            // and the gaps between spans are skipped over here.
            let mut rest = pages;
            let mut cursor = 0usize;
            let mut handles = Vec::new();
            for (span, edits_chunk) in spans.iter().zip(page_edits.chunks(span_len)) {
                let skip = span.0 - cursor;
                let (_, tail) = rest.split_at_mut(skip);
                rest = tail;
                let (slice, tail) = rest.split_at_mut(span.1 - span.0);
                rest = tail;
                cursor = span.1;
                let first = span.0;
                handles.push(scope.spawn(move || {
                    for (page_index, edits) in edits_chunk {
                        apply_page_edits(&mut slice[*page_index - first], edits);
                    }
                }));
            }
            for handle in handles {
                handle.join().expect("furniture apply worker panicked");
            }
        });
    }
}

/// The most of a line's start or end the furniture pass ever reads: no key is longer than a
/// running head, and the digit tokens are a handful of characters. A glued edge line is the
/// page's whole body — thousands of characters — and capping it is the difference between the
/// pass costing O(edge) per page and O(page).
const FURNITURE_EDGE_WINDOW: usize = 160;

/// The line's text truncated to the window the furniture pass reads: the first
/// `FURNITURE_EDGE_WINDOW` bytes for prefix work, the last for suffix work. Detection votes
/// with the truncated line because a key longer than the window would already be prose.
fn furniture_edge_window(text: &str) -> String {
    if text.len() <= 2 * FURNITURE_EDGE_WINDOW {
        return text.to_string();
    }
    let mut head_end = FURNITURE_EDGE_WINDOW;
    while !text.is_char_boundary(head_end) {
        head_end += 1;
    }
    let mut tail_start = text.len() - FURNITURE_EDGE_WINDOW;
    while !text.is_char_boundary(tail_start) {
        tail_start -= 1;
    }
    let mut out = String::with_capacity(2 * FURNITURE_EDGE_WINDOW + 1);
    out.push_str(&text[..head_end]);
    out.push('\u{0}');
    out.push_str(&text[tail_start..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    /// Three long sentences, unique to each fixture page: the page is the size of a real one,
    /// the furniture on it is a few percent of its text — as in any real document — and the
    /// filler itself exercises the mid-page protection.
    fn filler_lines(page_index: usize) -> [String; 3] {
        const WORDS: [&str; 8] = [
            "alpha", "beta", "gamma", "delta", "epsilon", "zeta", "eta", "theta",
        ];
        let tag = WORDS[page_index % WORDS.len()];
        [
            format!("The experimental setup follows the standard protocol for the {tag} series."),
            format!("Every measurement in the {tag} series was repeated three times and averaged."),
            format!("The ablation study of the {tag} series removes one component at a time."),
        ]
    }

    /// Pages whose chunks are one per text line, as the backend emits them for one-block lines.
    /// Each given page's lines are padded with the filler before the last two, so the fixture
    /// reads like a real page: furniture at the edges, prose in the middle.
    fn furniture_test_pages(texts: &[&[&str]]) -> Vec<PageText> {
        texts
            .iter()
            .enumerate()
            .map(|(index, lines)| {
                let mut all = Vec::new();
                let split = lines.len().saturating_sub(2).max(1);
                all.extend(lines[..split].iter().map(|line| line.to_string()));
                all.extend(filler_lines(index));
                all.extend(lines[split..].iter().map(|line| line.to_string()));
                let text = all.join("\n");
                let chunks = text
                    .split('\n')
                    .map(str::trim)
                    .filter(|line| !line.is_empty())
                    .map(str::to_string)
                    .collect();
                PageText {
                    number: index as u32 + 1,
                    text,
                    chunks,
                }
            })
            .collect()
    }

    /// Every chunk still occurs in the page text in order — the invariant `find_heading_cut`
    /// scans by.
    fn assert_chunks_in_text(pages: &[PageText]) {
        for page in pages {
            let mut cursor = 0usize;
            for chunk in &page.chunks {
                let Some(relative) = page.text[cursor..].find(chunk.as_str()) else {
                    panic!(
                        "page {} chunk {chunk:?} missing from text {:?}",
                        page.number, page.text
                    );
                };
                cursor += relative + chunk.len();
            }
        }
    }

    /// A bare page number as its own edge line is dropped on every page of a document whose
    /// printed numbers run with the physical pages.
    #[test]
    fn furniture_page_number_own_line_is_dropped() {
        let mut pages = furniture_test_pages(&[
            &[
                "One opening line.",
                "The first page has its own words.",
                "1",
            ],
            &[
                "Second page text.",
                "The second page reads differently.",
                "2",
            ],
            &["Third page text.", "A third page says something else.", "3"],
            &["Fourth page text.", "And the fourth unlike the rest.", "4"],
        ]);
        remove_page_furniture(&mut pages);
        for page in &pages {
            assert!(
                !page
                    .text
                    .split('\n')
                    .any(|line| line.trim() == page.number.to_string()),
                "page {} keeps its number: {:?}",
                page.number,
                page.text
            );
            assert!(
                page.text.contains("standard protocol"),
                "page {}",
                page.number
            );
        }
        assert_chunks_in_text(&pages);
    }

    /// A page number glued onto the start of the page's first line is trimmed, and the real text
    /// behind it stays.
    #[test]
    fn furniture_page_number_prefix_is_trimmed() {
        let mut pages = furniture_test_pages(&[
            &["1 Introduction text begins.", "The first page body."],
            &["2 Experiments continue here.", "The second page body."],
            &["3 Results are discussed now.", "The third page body."],
            &["4 Related work closes it.", "The fourth page body."],
        ]);
        remove_page_furniture(&mut pages);
        assert!(
            pages[1].text.starts_with("Experiments continue here."),
            "{:?}",
            pages[1].text
        );
        assert!(!pages[1].text.starts_with('2'));
        assert_chunks_in_text(&pages);
    }

    /// A page number glued onto the end of the page's last line — `the returns on 5` — is
    /// trimmed, sentence tail and all.
    #[test]
    fn furniture_page_number_suffix_is_trimmed() {
        let mut pages = furniture_test_pages(&[
            &["The first page opens here.", "we show the returns on 1"],
            &["A second page starts now.", "the factors load on 2"],
            &["The third page begins here.", "results are robust to 3"],
            &["And a fourth page follows.", "the appendix lists the 4"],
        ]);
        remove_page_furniture(&mut pages);
        assert!(
            pages[2].text.trim_end().ends_with("results are robust to"),
            "{:?}",
            pages[2].text
        );
        assert!(!pages[2].text.contains("robust to 3"));
        assert_chunks_in_text(&pages);
    }

    /// A running head repeated on enough pages is dropped wherever it heads the page.
    #[test]
    fn furniture_running_head_is_dropped() {
        let mut pages = furniture_test_pages(&[
            &[
                "S. Kim et al.",
                "First page body text.",
                "The first closing line.",
            ],
            &[
                "S. Kim et al.",
                "Second page body text.",
                "The second closing line.",
            ],
            &[
                "S. Kim et al.",
                "Third page body text.",
                "The third closing line.",
            ],
            &[
                "S. Kim et al.",
                "Fourth page body text.",
                "The fourth closing line.",
            ],
        ]);
        remove_page_furniture(&mut pages);
        for page in &pages {
            assert!(!page.text.contains("S. Kim et al."), "page {}", page.number);
            assert!(page.text.contains("body text."), "page {}", page.number);
            assert!(page.text.contains("closing line."), "page {}", page.number);
        }
        assert!(!pages[0].text.contains("Kim"));
        assert_chunks_in_text(&pages);
    }

    /// A footer whose date varies page to page is caught by the digit-masked repeat:
    /// `SIGIR Conference, July 11, 2021, Beijing` masks to one key.
    #[test]
    fn furniture_masked_running_footer_is_dropped() {
        let mut pages = furniture_test_pages(&[
            &[
                "First page body text.",
                "The first closing words.",
                "SIGIR Conference, July 11, 2021, Beijing",
            ],
            &[
                "Second page body text.",
                "The second closing words.",
                "SIGIR Conference, July 15, 2022, Beijing",
            ],
            &[
                "Third page body text.",
                "The third closing words.",
                "SIGIR Conference, July 23, 2023, Beijing",
            ],
            &[
                "Fourth page body text.",
                "The fourth closing words.",
                "SIGIR Conference, July 21, 2024, Beijing",
            ],
        ]);
        remove_page_furniture(&mut pages);
        for page in &pages {
            assert!(!page.text.contains("SIGIR"), "page {}", page.number);
            assert!(page.text.contains("closing words."), "page {}", page.number);
        }
        assert_chunks_in_text(&pages);
    }

    /// The arXiv margin stamp goes wherever it lands: as its own line, and glued to the start of
    /// the page's first line of prose.
    #[test]
    fn furniture_arxiv_stamp_is_dropped() {
        let mut pages = furniture_test_pages(&[
            &[
                "arXiv:2403.19012v2 [cs.CL] 23 Apr 2024",
                "First body line of the page.",
                "End of page one.",
            ],
            &[
                "Second page body text.",
                "No stamp here at all.",
                "End of page two.",
            ],
        ]);
        remove_page_furniture(&mut pages);
        assert!(!pages[0].text.contains("arXiv"), "{:?}", pages[0].text);
        assert!(pages[0].text.contains("First body line of the page."));
        assert!(pages[1].text.contains("Second page body text."));
        let mut glued = furniture_test_pages(&[&[
            "arXiv:2403.19012v2 [cs.CL] 23 Apr 2024 only needs to generate options.",
            "End of the page.",
        ]]);
        remove_page_furniture(&mut glued);
        assert!(
            glued[0].text.starts_with("only needs to generate options."),
            "{:?}",
            glued[0].text
        );
        assert_chunks_in_text(&glued);
    }

    /// Negative: a number in prose is never dropped — it sits mid-line and mid-page, and even at
    /// the edge it is not the page's printed number.
    #[test]
    fn furniture_keeps_a_number_in_prose() {
        let mut pages = furniture_test_pages(&[
            &[
                "Page one opens here.",
                "The model overview comes first.",
                "The model has 7 layers in total.",
                "It wins by 3 points overall.",
                "End of the first page here.",
                "1",
            ],
            &[
                "Page two opens here.",
                "The experiments are set up next.",
                "The model has 7 layers in total.",
                "It wins by 3 points overall.",
                "End of the second page here.",
                "2",
            ],
            &[
                "Page three opens here.",
                "The results are presented now.",
                "The model has 7 layers in total.",
                "It wins by 3 points overall.",
                "End of the third page here.",
                "3",
            ],
            &[
                "Page four opens here.",
                "The discussion closes the paper.",
                "The model has 7 layers in total.",
                "It wins by 3 points overall.",
                "End of the fourth page here.",
                "4",
            ],
        ]);
        remove_page_furniture(&mut pages);
        for page in &pages {
            // The printed number goes; every number in prose stays.
            assert!(
                page.text.contains("has 7 layers in total."),
                "page {}",
                page.number
            );
            assert!(
                page.text.contains("wins by 3 points overall."),
                "page {}",
                page.number
            );
        }
        assert_chunks_in_text(&pages);
    }

    /// Negative: a line that repeats because the prose repeats stays — it repeats mid-page, not
    /// at the edge.
    #[test]
    fn furniture_keeps_prose_that_repeats_mid_page() {
        let mut pages = furniture_test_pages(&[
            &[
                "Opening line one.",
                "The first middle line.",
                "The results are significant.",
                "Closing words one.",
                "Closing line of page one.",
            ],
            &[
                "Opening line two.",
                "The second middle line.",
                "The results are significant.",
                "Closing words two.",
                "Closing line of page two.",
            ],
            &[
                "Opening line three.",
                "The third middle line.",
                "The results are significant.",
                "Closing words three.",
                "Closing line of page three.",
            ],
            &[
                "Opening line four.",
                "The fourth middle line.",
                "The results are significant.",
                "Closing words four.",
                "Closing line of page four.",
            ],
        ]);
        let before = pages.clone();
        remove_page_furniture(&mut pages);
        for (page, original) in pages.iter().zip(before.iter()) {
            assert_eq!(page.text, original.text, "page {}", page.number);
        }
    }

    /// Negative: a table's row-number column is digit lines at every value, so no single
    /// printed-to-physical offset can describe them — none of them is dropped, even when one
    /// lands at the page's edge.
    #[test]
    fn furniture_keeps_a_tables_row_number_column() {
        let rows = (1..=8)
            .map(|row| row.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        let mut filler = filler_lines(0).join("\n");
        filler.push('\n');
        let text =
            format!("Table 3: results per configuration.\n{filler}{rows}\nEnd of the table.");
        let mut pages = furniture_test_pages(&[
            &[
                "Second page, plain body text.",
                "More of the body.",
                "End of page.",
            ],
            &[
                "Third page, plain body text.",
                "More of the body.",
                "End of page.",
            ],
        ]);
        let table_chunks = text
            .split('\n')
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect();
        pages.insert(
            0,
            PageText {
                number: 1,
                text: text.clone(),
                chunks: table_chunks,
            },
        );
        let before = pages.clone();
        remove_page_furniture(&mut pages);
        for (page, original) in pages.iter().zip(before.iter()) {
            assert_eq!(page.text, original.text, "page {}", page.number);
        }
    }

    /// Negative: equation numbers `(1)`, `(2)`, `(3)` mask to `(#)` and repeat at the edge of a
    /// maths paper — but they are shorter than a furniture line and carry a single digit group,
    /// so they stay.
    #[test]
    fn furniture_keeps_masked_equation_numbers() {
        let mut pages = furniture_test_pages(&[
            &[
                "Body text of page one.",
                "The first middle line.",
                "Some equations follow first.",
                "(1)",
            ],
            &[
                "Body text of page two.",
                "The second middle line.",
                "Some equations follow second.",
                "(2)",
            ],
            &[
                "Body text of page three.",
                "The third middle line.",
                "Some equations follow third.",
                "(3)",
            ],
            &[
                "Body text of page four.",
                "The fourth middle line.",
                "Some equations follow fourth.",
                "(4)",
            ],
        ]);
        let before = pages.clone();
        remove_page_furniture(&mut pages);
        for (page, original) in pages.iter().zip(before.iter()) {
            assert_eq!(page.text, original.text, "page {}", page.number);
        }
    }

    /// A page-number prefix glued inside one chunk is cut out of the chunk: the chunk loses the
    /// number but keeps its line.
    #[test]
    fn furniture_chunks_follow_the_removals() {
        let build = |number: u32, first: &str, body: &str| {
            let filler = filler_lines((number - 1) as usize).join("\n");
            let text = format!("{first}\n{filler}\n{body}");
            PageText {
                number,
                chunks: text
                    .split('\n')
                    .map(str::trim)
                    .filter(|line| !line.is_empty())
                    .map(str::to_string)
                    .collect(),
                text,
            }
        };
        let mut pages = vec![
            build(1, "1 Introduction text begins.", "The first body."),
            build(2, "2 Experiments continue here.", "The second body."),
            build(3, "3 Results are discussed now.", "The third body."),
        ];
        remove_page_furniture(&mut pages);
        assert_eq!(
            pages[0].chunks[0], "Introduction text begins.",
            "the trimmed chunk loses the page number but keeps its line: {:?}",
            pages[0].chunks
        );
        assert_chunks_in_text(&pages);
    }

    /// The printed-to-physical offset map covers a working paper whose front matter is
    /// unnumbered: the number prints from the third page on, at a constant offset.
    #[test]
    fn furniture_page_number_offset_map_handles_unnumbered_front_matter() {
        let mut pages = furniture_test_pages(&[
            &["Cover title of the paper.", "Front matter, no number."],
            &["Abstract page of the paper.", "Still no printed number."],
            &["First numbered body page.", "The first body words.", "1"],
            &["Second numbered body page.", "The second body words.", "2"],
            &["Third numbered body page.", "The third body words.", "3"],
        ]);
        remove_page_furniture(&mut pages);
        assert!(pages[0].text.contains("Front matter, no number."));
        assert!(pages[1].text.contains("Still no printed number."));
        for page in &pages[2..] {
            assert!(
                !page
                    .text
                    .split('\n')
                    .any(|line| line.trim() == (page.number - 2).to_string()),
                "page {} keeps its number: {:?}",
                page.number,
                page.text
            );
            assert!(page.text.contains("body words."), "page {}", page.number);
        }
        assert_chunks_in_text(&pages);
    }

    /// A document whose pages genuinely repeat their text — a fixture or a proof sheet — is not
    /// a document with furniture: the removal plan would eat its body, so the pass leaves it
    /// alone.
    #[test]
    fn furniture_pass_bails_when_the_removals_would_eat_the_document() {
        let line = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        let mut pages = (1..=9u32)
            .map(|number| PageText {
                number,
                text: line.to_string(),
                chunks: vec![line.to_string()],
            })
            .collect::<Vec<_>>();
        let before = pages.clone();
        remove_page_furniture(&mut pages);
        for (page, original) in pages.iter().zip(before.iter()) {
            assert_eq!(page.text, original.text, "page {}", page.number);
        }
    }
}
