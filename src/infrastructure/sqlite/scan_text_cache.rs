use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use rusqlite::{Connection, params};

use crate::application::ports::ApplicationError;
use crate::domain::{DocumentId, NormalizedDocumentHash, TEXT_SEGMENTATION_VERSION};

use super::section_text::{SECTION_TEXT_ENCODING_ZLIB, SECTION_TEXT_ZLIB_EXPANSION_ESTIMATE};
use super::{
    StoredUnitDocument, i64_to_usize, load_section_text_counted, load_stored_document,
    stored_sections, text_unit_index_error,
};
use crate::infrastructure::lexical::{fold_lower, fold_lower_offsets, width_fold};

/// How many MiB of section text the scan text cache keeps by default.
const DEFAULT_SCAN_TEXT_CACHE_MIB: usize = 48;

/// The cap of the scan text cache in bytes, from `READING_MCP_SEARCH_CACHE_MIB`. 0 disables the
/// cache, and a value that is not a number falls back to the default.
fn scan_text_cache_bytes() -> usize {
    let mib = match std::env::var("READING_MCP_SEARCH_CACHE_MIB") {
        Ok(value) => value.trim().parse().unwrap_or(DEFAULT_SCAN_TEXT_CACHE_MIB),
        Err(_) => DEFAULT_SCAN_TEXT_CACHE_MIB,
    };
    mib.saturating_mul(1024 * 1024)
}

/// The fewest normalized chars of section text a scan splits across threads: 1 MiB. UTF-8 bytes are
/// never fewer than chars, so a document below this is below 1 MiB of text as well.
pub(super) const MIN_PARALLEL_TEXT_CHARS: usize = 1024 * 1024;

/// The most threads a scan uses, whatever the host reports.
pub(super) const MAX_SCAN_THREADS: usize = 4;

/// The thread count a scan asks for: `READING_MCP_SEARCH_THREADS`, `min(available_parallelism, 4)` by
/// default. 1 is serial, and a value that is not a number falls back to the default.
fn scan_thread_count() -> usize {
    static HOST: OnceLock<usize> = OnceLock::new();
    let host = *HOST.get_or_init(|| {
        std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(1)
            .clamp(1, MAX_SCAN_THREADS)
    });
    match std::env::var("READING_MCP_SEARCH_THREADS") {
        Ok(value) => value.trim().parse().unwrap_or(host),
        Err(_) => host,
    }
    .clamp(1, MAX_SCAN_THREADS)
}

/// One section's text as a scan reads it, with the lowercase form every pass over it needs.
pub(super) struct ScanSectionText {
    text: Arc<str>,
    lowered: LoweredSectionText,
    /// Whether `lowered` keeps `text`'s byte offsets, so a slice of the text can be answered by the
    /// same slice of `lowered` instead of folding it again.
    aligned: bool,
    /// The byte offsets of every width-folded character in `text`, when the width fold is the only
    /// reason `lowered` is unaligned. Width folding is the only transformation in `fold_lower`
    /// that changes a character's UTF-8 width (three bytes to one), so a slice's byte range in
    /// `text` maps to its range in `lowered` by counting these positions. `None` when another
    /// transformation changed a width too (a lowercasing expansion), when the text never needed
    /// the map, or when it is aligned anyway.
    pub(super) width_positions: Option<Vec<usize>>,
}

enum LoweredSectionText {
    /// `fold_lower` borrowed the text: it folds and lowercases to itself, so every slice does too.
    Borrowed,
    /// The folded, lowercased copy, kept because folding or lowercasing changes the text.
    Owned(Arc<str>),
}

impl ScanSectionText {
    pub(super) fn new(text: String) -> Self {
        let positions: Vec<usize> = text
            .char_indices()
            .filter(|(_, ch)| width_fold(*ch).is_some())
            .map(|(offset, _)| offset)
            .collect();
        let (lowered, aligned) = fold_lower_offsets(&text);
        // The map is exact only when width folding is the one width-changing transformation that
        // applied: every width-folded character shrinks three bytes to one, and nothing else may
        // have changed a width.
        let width_positions = if !aligned
            && !positions.is_empty()
            && lowered.len() + positions.len() * 2 == text.len()
        {
            Some(positions)
        } else {
            None
        };
        let lowered = match lowered {
            Cow::Borrowed(_) => LoweredSectionText::Borrowed,
            Cow::Owned(lowered) => LoweredSectionText::Owned(Arc::from(lowered)),
        };
        Self {
            text: Arc::from(text),
            lowered,
            aligned,
            width_positions,
        }
    }

    /// The folded, lowercased form of one unit slice of this section.
    pub(super) fn lowered_slice<'a>(&'a self, slice: &'a str) -> Cow<'a, str> {
        match &self.lowered {
            // The whole section folds to itself, so every slice of it does too.
            LoweredSectionText::Borrowed => Cow::Borrowed(slice),
            LoweredSectionText::Owned(lowered) => {
                // The slice always comes from `self.text`, so the pointer difference is its byte
                // offset; a slice from anywhere else falls through to the fold below.
                let offset = (slice.as_ptr() as usize).wrapping_sub(self.text.as_ptr() as usize);
                let inside = offset
                    .checked_add(slice.len())
                    .is_some_and(|end| end <= self.text.len());
                if self.aligned {
                    if let Some(slice_lowered) = lowered
                        .get(offset..)
                        .and_then(|rest| rest.get(..slice.len()))
                    {
                        return Cow::Borrowed(slice_lowered);
                    }
                } else if inside && let Some(positions) = &self.width_positions {
                    // Every width-folded character shrank three bytes to one, so the folded range
                    // is the original range minus two bytes per width-folded character inside it.
                    let before = positions.partition_point(|&position| position < offset);
                    let within =
                        positions.partition_point(|&position| position < offset + slice.len());
                    let folded_offset = offset - before * 2;
                    let folded_len = slice.len() - (within - before) * 2;
                    if let Some(slice_lowered) = lowered
                        .get(folded_offset..)
                        .and_then(|rest| rest.get(..folded_len))
                    {
                        return Cow::Borrowed(slice_lowered);
                    }
                }
                fold_lower(slice)
            }
        }
    }

    pub(super) fn text(&self) -> &str {
        &self.text
    }

    pub(super) fn lowered(&self) -> &str {
        match &self.lowered {
            LoweredSectionText::Borrowed => self.text.as_ref(),
            LoweredSectionText::Owned(lowered) => lowered.as_ref(),
        }
    }

    /// The bytes this entry holds: the text plus the owned lowercase copy.
    pub(super) fn bytes(&self) -> usize {
        self.text.len()
            + match &self.lowered {
                LoweredSectionText::Borrowed => 0,
                LoweredSectionText::Owned(lowered) => lowered.len(),
            }
    }
}

/// The section texts cached for one document, and whether the document outgrew the cap.
#[derive(Default)]
pub(super) struct ScanTextSections {
    pub(super) texts: HashMap<i64, Arc<ScanSectionText>>,
    bytes: usize,
    /// The document's text outgrew the cap, so nothing is cached for it any more.
    pub(super) over_cap: bool,
}

/// The section texts of the most recently scanned document. The store is keyed by the stored document
/// meta and checked against it on every scan, so a replaced segmentation, a re-store or a removal
/// leaves it unused; `write_document_sections` drops it as well.
pub(super) struct ScanTextStore {
    doc_key: i64,
    normalized_document_hash: NormalizedDocumentHash,
    cap: usize,
    pub(super) sections: Mutex<ScanTextSections>,
}

impl ScanTextStore {
    fn new(meta: &StoredUnitDocument, cap: usize) -> Self {
        Self {
            doc_key: meta.doc_key,
            normalized_document_hash: meta.normalized_document_hash.clone(),
            cap,
            sections: Mutex::new(ScanTextSections::default()),
        }
    }

    /// Whether this store holds `meta`'s document: the same stored row and the same normalized text.
    fn matches(&self, meta: &StoredUnitDocument) -> bool {
        self.doc_key == meta.doc_key
            && self.normalized_document_hash == meta.normalized_document_hash
    }

    pub(super) fn get(&self, section_key: i64) -> Option<Arc<ScanSectionText>> {
        let sections = self.sections.lock().ok()?;
        sections.texts.get(&section_key).map(Arc::clone)
    }

    /// Caches one section's text. The section that takes the document over the cap drops everything
    /// cached for it: a document over the cap is not cached at all. A section already held is left
    /// alone, so a warm that races a scan over the same section counts its bytes once.
    pub(super) fn insert(&self, section_key: i64, text: Arc<ScanSectionText>) {
        let Ok(mut sections) = self.sections.lock() else {
            return;
        };
        if sections.over_cap || sections.texts.contains_key(&section_key) {
            return;
        }
        sections.bytes += text.bytes();
        if sections.bytes > self.cap {
            *sections = ScanTextSections {
                over_cap: true,
                ..Default::default()
            };
            return;
        }
        sections.texts.insert(section_key, text);
    }

    /// Whether the document's text outgrew the cap, so it is scanned one section at a time.
    pub(super) fn over_cap(&self) -> bool {
        self.sections
            .lock()
            .map(|sections| sections.over_cap)
            .unwrap_or(true)
    }

    /// Records that the document's text cannot be cached at all, without reading any of it: a scan of
    /// it then takes the one-section-at-a-time path from the start, as it does after its first pass.
    fn mark_over_cap(&self) {
        if let Ok(mut sections) = self.sections.lock() {
            *sections = ScanTextSections {
                over_cap: true,
                ..Default::default()
            };
        }
    }
}

/// The scan text store of `meta`'s document: the cached one when it holds that very document, else a
/// new one that replaces it. `None` when the cache is off or its cap is zero.
pub(super) fn scan_text_store(
    cache: &Mutex<Option<Arc<ScanTextStore>>>,
    meta: &StoredUnitDocument,
    options: ScanOptions,
) -> Option<Arc<ScanTextStore>> {
    if !options.cache {
        return None;
    }
    let cap = scan_text_cache_bytes();
    if cap == 0 {
        return None;
    }
    let mut cached = cache.lock().ok()?;
    if let Some(store) = cached.as_ref()
        && store.matches(meta)
    {
        return Some(Arc::clone(store));
    }
    let store = Arc::new(ScanTextStore::new(meta, cap));
    *cached = Some(Arc::clone(&store));
    Some(store)
}

/// Whether the scan text cache is warmed in the background after an open, from
/// `READING_MCP_SCAN_PREWARM`: on unless it is `0`, `false`, `no` or `off`. A value that is neither
/// form falls back to on here; `RuntimeConfig::from_env` rejects it at startup instead.
fn scan_prewarm_enabled() -> bool {
    match std::env::var("READING_MCP_SCAN_PREWARM") {
        Ok(value) => !matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        ),
        Err(_) => true,
    }
}

/// Whether `store` is still the scan text store of the cache: no other document took its slot and it
/// was not dropped.
fn scan_text_cache_holds(
    cache: &Mutex<Option<Arc<ScanTextStore>>>,
    store: &Arc<ScanTextStore>,
) -> bool {
    cache
        .lock()
        .ok()
        .and_then(|cached| cached.as_ref().map(|cached| Arc::ptr_eq(cached, store)))
        .unwrap_or(false)
}

/// The scan text store a warm fills: the cached one when it holds `meta`'s document, a new one when
/// the cache is empty, and `None` when another document holds the slot or the cap is 0. A warm never
/// takes the slot from another document: that document's cached text stays until the next search
/// replaces it, exactly as it does today.
fn scan_text_store_for_warm(
    cache: &Mutex<Option<Arc<ScanTextStore>>>,
    meta: &StoredUnitDocument,
) -> Option<Arc<ScanTextStore>> {
    let cap = scan_text_cache_bytes();
    if cap == 0 {
        return None;
    }
    let mut cached = cache.lock().ok()?;
    match cached.as_ref() {
        Some(store) if store.matches(meta) => Some(Arc::clone(store)),
        Some(_) => None,
        None => {
            let store = Arc::new(ScanTextStore::new(meta, cap));
            *cached = Some(Arc::clone(&store));
            Some(store)
        }
    }
}

/// The largest section text, in bytes, the warm will read: 8 MiB. A section bigger than this turns
/// the warm's per-section read into a whole-document read in miniature, and the old whole-book warm
/// never covered cjk-64mib's only 64 MiB section at all (`warm sections = 0`): it only cost I/O.
pub(super) const MAX_WARM_SECTION_BYTES: usize = 8 * 1024 * 1024;

/// The default time budget of the warm, in milliseconds. The old whole-book warm took 134-230 ms on
/// 宋史 and turned a 173.8 ms first search into a 27.5 ms one, so a quarter of a second buys that win
/// on a medium book and stops there on a bigger one.
const DEFAULT_WARM_BUDGET_MS: u64 = 250;

/// The time budget of the warm, from `READING_MCP_SEARCH_PREWARM_BUDGET_MS`: 250 ms by default and
/// `None` (no warm at all) for 0, which restores the behaviour of a server without a warm exactly.
/// A value that is not a number falls back to the default here; `RuntimeConfig` rejects it at
/// startup instead.
pub(super) fn scan_prewarm_budget() -> Option<Duration> {
    if !scan_prewarm_enabled() || scan_text_cache_bytes() == 0 {
        return None;
    }
    let ms = match std::env::var("READING_MCP_SEARCH_PREWARM_BUDGET_MS") {
        Ok(value) => value.trim().parse().unwrap_or(DEFAULT_WARM_BUDGET_MS),
        Err(_) => DEFAULT_WARM_BUDGET_MS,
    };
    (ms > 0).then(|| Duration::from_millis(ms))
}

/// The foreground work in flight on one store. Every read of the store enters a guard for the
/// duration of its SQLite work; the background warm checks the counter before each section and stops
/// where it is, so a foreground request never queues behind one section read after another. The
/// counter is per store, not global: another store, another server or another test's reads never
/// stop this warm.
#[derive(Default)]
pub(super) struct ForegroundSignal {
    in_flight: AtomicUsize,
}

/// One foreground operation in flight until dropped.
pub(super) struct ForegroundGuard<'a> {
    signal: &'a ForegroundSignal,
}

impl Drop for ForegroundGuard<'_> {
    fn drop(&mut self) {
        self.signal.in_flight.fetch_sub(1, Ordering::Relaxed);
    }
}

impl ForegroundSignal {
    pub(super) fn enter(&self) -> ForegroundGuard<'_> {
        self.in_flight.fetch_add(1, Ordering::Relaxed);
        ForegroundGuard { signal: self }
    }

    /// Whether a foreground operation on this store is running or waiting for it.
    fn busy(&self) -> bool {
        self.in_flight.load(Ordering::Relaxed) > 0
    }
}

/// What the warm's plan decided: the work, the rows the plan read, the document's sections with
/// text, and why there is no work when there is none.
#[derive(Default)]
pub(super) struct WarmPlanOutcome {
    pub(super) plan: Option<WarmPlan>,
    pub(super) rows_read: usize,
    pub(super) sections_total: usize,
    pub(super) skipped: Option<&'static str>,
}

/// The warm's plan: the store to fill, the document's `doc_key`, the sections still cold with the
/// bytes each holds, and the bytes the warm may still read. `skipped` says why there is no plan: the
/// knob or the cache is off, the document's units are not stored for this hash, another document
/// holds the cache slot, the store already holds every section, the largest section is over
/// [`MAX_WARM_SECTION_BYTES`], the document is larger than the cache cap, a foreground request is
/// waiting, or the time budget is already spent.
pub(super) fn scan_warm_plan(
    connection: &Mutex<Connection>,
    cache: &Mutex<Option<Arc<ScanTextStore>>>,
    foreground: &ForegroundSignal,
    document_id: &DocumentId,
    expected_hash: &NormalizedDocumentHash,
    deadline: Option<Instant>,
) -> Result<WarmPlanOutcome, ApplicationError> {
    let mut outcome = WarmPlanOutcome::default();
    let cap = scan_text_cache_bytes();
    if !scan_prewarm_enabled() || cap == 0 {
        outcome.skipped = Some("disabled");
        return Ok(outcome);
    }
    if foreground.busy() {
        outcome.skipped = Some("foreground");
        return Ok(outcome);
    }
    if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
        outcome.skipped = Some("budget");
        return Ok(outcome);
    }
    let lock = || {
        connection
            .lock()
            .map_err(|_| ApplicationError::TextUnitIndexFailed("SQLite lock poisoned".into()))
    };
    let (meta, all_sections) = {
        let connection = lock()?;
        let Some(meta) = load_stored_document(&connection, document_id)? else {
            outcome.skipped = Some("not-stored");
            return Ok(outcome);
        };
        if meta.segmentation_version != TEXT_SEGMENTATION_VERSION
            || meta.normalized_document_hash != *expected_hash
        {
            outcome.skipped = Some("not-stored");
            return Ok(outcome);
        }
        let sections = stored_sections(&connection, meta.doc_key)?;
        (meta, sections)
    };
    outcome.rows_read = all_sections.len();
    outcome.sections_total = all_sections
        .iter()
        .filter(|(_, _, char_len)| *char_len > 0)
        .count();
    // The cached store, when it holds this very document. Another document's cached text is left
    // alone: a warm never takes the slot from it.
    let held = match cache.lock() {
        Ok(cached) => match cached.as_ref() {
            Some(store) if store.matches(&meta) => Some(Arc::clone(store)),
            Some(_) => {
                outcome.skipped = Some("cache-slot-held");
                return Ok(outcome);
            }
            None => None,
        },
        Err(_) => {
            outcome.skipped = Some("cache-poisoned");
            return Ok(outcome);
        }
    };
    // A section the store already holds is not read again, so a second warm after a search, or the
    // warm of a reopen, only fills what is still cold and resumes a budget-limited warm.
    let sections = all_sections
        .into_iter()
        .filter(|(section_key, _, char_len)| {
            *char_len > 0
                && held
                    .as_ref()
                    .is_none_or(|store| store.get(*section_key).is_none())
        })
        .map(|(section_key, _, char_len)| (section_key, char_len))
        .collect::<Vec<_>>();
    if sections.is_empty() {
        outcome.skipped = Some("cached");
        return Ok(outcome);
    }
    if foreground.busy() {
        outcome.skipped = Some("foreground");
        return Ok(outcome);
    }
    if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
        outcome.skipped = Some("budget");
        return Ok(outcome);
    }
    // The skip rule: a section over the warm's per-section bound is left alone with its document.
    let (largest_key, largest_chars) = sections
        .iter()
        .copied()
        .max_by_key(|(_, char_len)| *char_len)
        .expect("a non-empty section list has a largest section");
    if largest_chars > MAX_WARM_SECTION_BYTES {
        outcome.skipped = Some("largest-section");
        return Ok(outcome);
    }
    // A UTF-8 char is at most four bytes, so only a section that could outgrow the bound in bytes
    // needs its stored size measured; the measure reads the chunk lengths, not the text.
    if largest_chars.saturating_mul(4) > MAX_WARM_SECTION_BYTES {
        let bytes = {
            let connection = lock()?;
            stored_section_text_bytes(&connection, meta.doc_key, largest_key)?
        };
        outcome.rows_read += 1;
        if bytes > MAX_WARM_SECTION_BYTES {
            outcome.skipped = Some("largest-section");
            return Ok(outcome);
        }
    }
    let chars: usize = sections.iter().map(|(_, char_len)| *char_len).sum();
    // A UTF-8 char is at most four bytes, so a document of at most `cap / 4` chars certainly fits in
    // `cap` bytes and the warm needs no byte sizes at all.
    if chars <= cap / 4 {
        // The store a scan would fill when the cache is free or already holds this document; another
        // document's cached text is left alone.
        let Some(store) = scan_text_store_for_warm(cache, &meta) else {
            outcome.skipped = Some("cache-slot-held");
            return Ok(outcome);
        };
        outcome.plan = Some(WarmPlan {
            store,
            doc_key: meta.doc_key,
            sections,
            budget: usize::MAX,
        });
        return Ok(outcome);
    }
    // A section of more than `cap / 4` chars may alone be larger than the cap, and measuring it would
    // read that much for nothing: such a document is left alone entirely, and its first search does
    // exactly what it does without a warm.
    if sections.iter().any(|(_, char_len)| *char_len > cap / 4) {
        outcome.skipped = Some("over-cap");
        return Ok(outcome);
    }
    // The document may or may not fit, and no section is large. Measure the stored text bytes of one
    // section at a time, each under its own short connection lock, and give up as soon as the total
    // is over the cap: a document over the cap is then marked over the cap without its text ever
    // being read into memory, which is the state its first scan would end in anyway.
    let mut measured = Vec::with_capacity(sections.len());
    let mut total = 0usize;
    for (section_key, _) in &sections {
        if foreground.busy() {
            outcome.skipped = Some("foreground");
            return Ok(outcome);
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            outcome.skipped = Some("budget");
            return Ok(outcome);
        }
        let bytes = {
            let connection = lock()?;
            stored_section_text_bytes(&connection, meta.doc_key, *section_key)?
        };
        outcome.rows_read += 1;
        total += bytes;
        if total > cap {
            let Some(store) = scan_text_store_for_warm(cache, &meta) else {
                outcome.skipped = Some("cache-slot-held");
                return Ok(outcome);
            };
            store.mark_over_cap();
            outcome.skipped = Some("over-cap");
            return Ok(outcome);
        }
        measured.push((*section_key, bytes));
    }
    let Some(store) = scan_text_store_for_warm(cache, &meta) else {
        outcome.skipped = Some("cache-slot-held");
        return Ok(outcome);
    };
    outcome.plan = Some(WarmPlan {
        store,
        doc_key: meta.doc_key,
        sections: measured,
        budget: cap,
    });
    Ok(outcome)
}

/// What one warm will do: the store to fill, the document, the sections to read with the bytes each
/// holds, and how many bytes of section text it may still read.
pub(super) struct WarmPlan {
    store: Arc<ScanTextStore>,
    doc_key: i64,
    /// `(section_key, bytes)` in section order. The sections that are still cold.
    sections: Vec<(i64, usize)>,
    /// The bytes the warm may read in total: `usize::MAX` when the document certainly fits.
    budget: usize,
}

/// What one warm did: the section texts it stored and the rows it read (the plan's section rows plus
/// every section text chunk).
#[derive(Default)]
pub(super) struct WarmReport {
    pub(super) sections: usize,
    pub(super) rows_read: usize,
}

/// The limits of one warm: a deadline checked before each section and a section cap for tests.
pub(super) struct WarmLimits {
    pub(super) deadline: Option<Instant>,
    pub(super) steps: usize,
}

impl WarmLimits {
    pub(super) fn unbounded(steps: usize) -> Self {
        Self {
            deadline: None,
            steps,
        }
    }
}

/// Fills `plan.store` with the text of its sections, one section at a time, in the order a scan reads
/// them and with the loader a scan uses, so the entries are exactly what a first scan would store.
///
/// Stops at once when a foreground request is running or waiting on this store, when the time budget
/// is spent, when the document outgrew the cap (`over_cap`), when the cache no longer holds the store
/// (the document was replaced, or another document took the slot), when the next section does not fit
/// the remaining byte budget, and after `steps` sections. The connection lock is held for one
/// section's read only and dropped before the text is lowered and inserted, so foreground reads
/// interleave with the warm.
pub(super) fn warm_scan_text(
    connection: &Mutex<Connection>,
    cache: &Mutex<Option<Arc<ScanTextStore>>>,
    foreground: &ForegroundSignal,
    plan: &WarmPlan,
    limits: WarmLimits,
) -> Result<WarmReport, ApplicationError> {
    let mut report = WarmReport::default();
    let mut budget = plan.budget;
    for (section_key, bytes) in plan.sections.iter().take(limits.steps) {
        // Yield first: a foreground request that is running or queued on this store must not wait
        // behind another section read. The warm stops here and the rest stays cold for the next one.
        if foreground.busy() {
            break;
        }
        if limits
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            break;
        }
        if plan.store.over_cap() || !scan_text_cache_holds(cache, &plan.store) {
            break;
        }
        if plan.store.get(*section_key).is_some() {
            continue;
        }
        if *bytes > budget {
            break;
        }
        let (text, chunks) = {
            let connection = connection.lock().map_err(|_| {
                ApplicationError::TextUnitIndexFailed("SQLite lock poisoned".into())
            })?;
            load_section_text_counted(&connection, plan.doc_key, *section_key)?
        };
        report.rows_read += chunks;
        plan.store
            .insert(*section_key, Arc::new(ScanSectionText::new(text)));
        budget = budget.saturating_sub(*bytes);
        report.sections += 1;
        // The warm takes the connection lock once per section, and the scan's foreground reads take
        // the same lock. Nothing is locked here, so yielding gives a waiting foreground read the CPU
        // and the lock before the warm asks for it again: without it a foreground read queues behind
        // one section read after another. Sleeping instead would only spread the collisions over more
        // foreground calls, which measured worse.
        std::thread::yield_now();
    }
    Ok(report)
}

/// The whole warm of one document: the plan, then every section it names.
pub(super) fn warm_scan_document(
    connection: &Mutex<Connection>,
    cache: &Mutex<Option<Arc<ScanTextStore>>>,
    foreground: &ForegroundSignal,
    document_id: &DocumentId,
    expected_hash: &NormalizedDocumentHash,
    deadline: Option<Instant>,
) -> Result<(WarmReport, WarmPlanOutcome), ApplicationError> {
    let outcome = scan_warm_plan(
        connection,
        cache,
        foreground,
        document_id,
        expected_hash,
        deadline,
    )?;
    let Some(plan) = outcome.plan.as_ref() else {
        return Ok((
            WarmReport {
                rows_read: outcome.rows_read,
                ..Default::default()
            },
            outcome,
        ));
    };
    let mut report = warm_scan_text(
        connection,
        cache,
        foreground,
        plan,
        WarmLimits {
            deadline,
            steps: usize::MAX,
        },
    )?;
    report.rows_read += outcome.rows_read;
    Ok((report, outcome))
}

/// The stored text bytes of one section of `doc_key`: what a warm would read for it, which is the
/// text the scan cache will hold. A raw chunk is its own length; a zlib chunk is estimated at
/// [`SECTION_TEXT_ZLIB_EXPANSION_ESTIMATE`] times its stored length, because decompressing it here
/// would read the text the plan exists to avoid reading.
fn stored_section_text_bytes(
    connection: &Connection,
    doc_key: i64,
    section_key: i64,
) -> Result<usize, ApplicationError> {
    let bytes: i64 = connection
        .query_row(
            "SELECT COALESCE(SUM(CASE WHEN encoding = ?3
                                      THEN length(data) * ?4
                                      ELSE length(data) END), 0)
             FROM section_text_v3
             WHERE doc_key = ?1 AND section_key = ?2",
            params![
                doc_key,
                section_key,
                SECTION_TEXT_ENCODING_ZLIB,
                i64::try_from(SECTION_TEXT_ZLIB_EXPANSION_ESTIMATE).unwrap_or(i64::MAX),
            ],
            |row| row.get(0),
        )
        .map_err(text_unit_index_error)?;
    i64_to_usize(bytes, "section text bytes")
}

/// How a lexical scan may use the per-document scan text cache and threads.
///
/// The plain options — no cache, one thread — are exactly the scan of R2c step 3, and exist so that
/// tests can prove the fast scan equal to it.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScanOptions {
    /// Whether the per-document scan text cache may be used.
    pub cache: bool,
    /// The most threads a scan may use; 1 is serial.
    pub threads: usize,
}

impl ScanOptions {
    /// The scan production uses: the cache always, and the thread count the environment asks for.
    pub fn production() -> Self {
        Self {
            cache: true,
            threads: scan_thread_count(),
        }
    }

    /// The scan of R2c step 3: no cache, one thread.
    pub fn plain() -> Self {
        Self {
            cache: false,
            threads: 1,
        }
    }
}

impl Default for ScanOptions {
    fn default() -> Self {
        Self::production()
    }
}
