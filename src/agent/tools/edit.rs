//! Exact-text editing with model-friendly recovery: edits
//! match against the LF-normalized file, a failed exact match falls back to
//! fuzzy matching (unicode quotes/dashes/spaces folded to ASCII, fullwidth
//! forms folded, trailing whitespace stripped), CRLF line endings and a
//! leading BOM survive the write, and a fuzzy hit rewrites only the lines it
//! touched — every other line keeps its original bytes. Unmatched, ambiguous
//! or overlapping edits fail with error texts a model can
//! self-correct.

use std::borrow::Cow;

use super::*;

pub(super) struct EditTool;

impl Tool for EditTool {
    fn name(&self) -> &str {
        "edit"
    }
    fn tier(&self) -> Tier {
        Tier::Write
    }
    fn prepare_arguments(&self, args: &Value) -> Value {
        prepare_edit_args(args)
    }
    fn description(&self) -> &str {
        "Edit a single file using exact text replacement (all edits in one call are matched \
         against the original file, not applied incrementally). The result echoes each edited \
         region with its new line numbers — no need to re-read the file to verify."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "Path to the file to edit (relative or absolute)"},
                "edits": {
                    "type": "array",
                    "description": "One or more targeted replacements. Each edit is matched against the original file, not incrementally. Do not include overlapping or nested edits, or large unchanged regions just to connect distant changes: merge edits that touch the same block or nearby lines into one edit instead.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "oldText": {"type": "string", "description": "Exact text to replace: must match a unique, non-overlapping region of the original file."},
                            "newText": {"type": "string", "description": "Replacement text for this targeted edit."}
                        },
                        "required": ["oldText", "newText"]
                    }
                }
            },
            "required": ["path", "edits"]
        })
    }
    fn preview(&self, args: &Value) -> String {
        let args = prepare_edit_args(args);
        let n = args["edits"].as_array().map(|a| a.len()).unwrap_or(0);
        format!(
            "{} ({} change{})",
            args["path"].as_str().unwrap_or("?"),
            n,
            if n == 1 { "" } else { "s" }
        )
    }
    fn diff(&self, args: &Value, cwd: &Path) -> Option<String> {
        let path = resolve_path(cwd, args["path"].as_str().unwrap_or(""));
        let raw = std::fs::read_to_string(&path).ok()?;
        let args = prepare_edit_args(args);
        let pairs = edit_pairs(&args)?;
        // an unlocatable edit simply yields no preview (execute reports it)
        let plan = plan_edits(&raw, &pairs, &path).ok()?;
        let spans: Vec<(usize, usize, &str)> = plan
            .spans
            .iter()
            .map(|s| (s.start, s.end, s.new_text.as_str()))
            .collect();
        Some(change_hunks(plan.match_base(), &spans, 2, DIFF_MAX_LINES))
    }
    fn execute(&self, args: &Value, cwd: &Path, _log: &mut dyn FnMut(ToolProgress)) -> ToolOutput {
        let path = resolve_path(cwd, args["path"].as_str().unwrap_or(""));
        let raw = match std::fs::read_to_string(&path) {
            Ok(r) => r,
            Err(e) => return ToolOutput::err(format!("cannot read {} ({e})", path.display())),
        };
        let args = prepare_edit_args(args);
        let Some(pairs) = edit_pairs(&args) else {
            return ToolOutput::err("edits must be an array");
        };
        let plan = match plan_edits(&raw, &pairs, &path) {
            Ok(p) => p,
            Err(e) => return ToolOutput::err(e),
        };
        let merged = match apply_edits(&plan) {
            Ok(m) => m,
            Err(e) => return ToolOutput::err(e),
        };
        if merged == plan.normalized.as_ref() {
            return ToolOutput::err(no_change_error(&path, plan.spans.len()));
        }
        // write the file back the way it reads: its own dominant line ending
        // and its BOM (both restored after working in LF space)
        let final_text = format!("{}{}", plan.bom, restore_line_endings(&merged, plan.ending));
        match crate::core::fsx::write_atomic(&path, final_text.as_bytes(), None) {
            Ok(()) => {
                let mut out = format!(
                    "Successfully replaced {} block(s) in {}.",
                    plan.spans.len(),
                    path.display()
                );
                let echo = result_echo(&plan, ECHO_MAX_LINES);
                if !echo.is_empty() {
                    out.push_str("\n\n");
                    out.push_str(&echo);
                }
                ToolOutput::ok(out)
            }
            Err(e) => ToolOutput::err(format!("write failed: {e}")),
        }
    }
}

/// One edit located in the match space: `start..end` names the matched
/// `oldText`, `new_text` replaces it, `edit_index` keeps the caller's
/// ordering so error messages can name `edits[i]` the way the model sent it.
pub(super) struct LocatedEdit {
    edit_index: usize,
    start: usize,
    end: usize,
    new_text: String,
}

/// Everything `execute` and `diff` need to apply a batch of edits. Built by
/// [`plan_edits`]; `spans` index into [`EditPlan::match_base`].
pub(super) struct EditPlan<'a> {
    /// whether the raw file began with a BOM (re-attached on write)
    bom: &'a str,
    /// the file's dominant line ending, detected before normalization
    ending: &'static str,
    /// LF-normalized original (BOM stripped): the no-change baseline and the
    /// untouched-line source for a fuzzy write-back
    normalized: Cow<'a, str>,
    /// the fuzzy-normalized form when any edit needed the fallback; `None`
    /// means the spans index `normalized` directly
    fuzzy_base: Option<String>,
    /// located edits, sorted by position
    spans: Vec<LocatedEdit>,
}

impl EditPlan<'_> {
    /// the text the spans index into
    fn match_base(&self) -> &str {
        self.fuzzy_base
            .as_deref()
            .unwrap_or(self.normalized.as_ref())
    }
}

/// Extract the edit pairs from prepared arguments. `None` when `edits` is
/// missing or not an array of objects (the caller reports that shape).
fn edit_pairs(args: &Value) -> Option<Vec<(&str, &str)>> {
    let edits = args["edits"].as_array()?;
    edits
        .iter()
        .map(|e| Some((e["oldText"].as_str()?, e["newText"].as_str()?)))
        .collect()
}

/// the `prepareEditArguments`: models sometimes stringify `edits` or use the
/// legacy flat single-edit shape; salvage both before validation instead of
/// spending a round on a type error.
fn prepare_edit_args(args: &Value) -> Value {
    let mut args = args.clone();
    match args.get("edits") {
        // a stringified array (or single edit) is parsed
        Some(Value::String(s)) => match serde_json::from_str::<Value>(s) {
            Ok(Value::Array(items)) => args["edits"] = Value::Array(items),
            Ok(single @ Value::Object(_)) if single.get("oldText").is_some() => {
                args["edits"] = json!([single]);
            }
            _ => {}
        },
        // a single edit object where the array was expected
        Some(single @ Value::Object(_)) if single.get("oldText").is_some() => {
            args["edits"] = json!([single]);
        }
        _ => {}
    }
    // legacy flat {oldText, newText} rides alongside or instead of `edits`
    if let (Some(Value::String(o)), Some(Value::String(n))) =
        (args.get("oldText"), args.get("newText"))
    {
        let (o, n) = (o.clone(), n.clone());
        let mut list = match args.get("edits") {
            Some(Value::Array(a)) => a.clone(),
            _ => Vec::new(),
        };
        list.push(json!({"oldText": o, "newText": n}));
        if let Some(obj) = args.as_object_mut() {
            obj.insert("edits".to_string(), Value::Array(list));
            obj.remove("oldText");
            obj.remove("newText");
        }
    }
    args
}

/// Plan a batch of edits against `raw` (the file as read): strip the BOM,
/// detect the line ending, normalize to LF, locate every edit exactly or
/// fuzzily, and refuse empty, missing, ambiguous or overlapping matches.
pub(super) fn plan_edits<'a>(
    raw: &'a str,
    edits: &[(&str, &str)],
    path: &Path,
) -> Result<EditPlan<'a>, String> {
    if edits.is_empty() {
        return Err(
            "Edit tool input is invalid. edits must contain at least one replacement.".into(),
        );
    }
    let (bom, content) = match raw.strip_prefix('\u{feff}') {
        Some(rest) => (&raw[..raw.len() - rest.len()], rest),
        None => ("", raw),
    };
    let ending = detect_line_ending(content);
    let normalized = normalize_to_lf(content);
    // each oldText/newText is normalized to LF too: a model quoting a CRLF
    // file back still matches
    let normalized_edits: Vec<(Cow<'_, str>, Cow<'_, str>)> = edits
        .iter()
        .enumerate()
        .map(|(i, (old, new))| {
            let old = normalize_to_lf(old);
            if old.is_empty() {
                return Err(empty_error(path, i, edits.len()));
            }
            Ok((old, normalize_to_lf(new)))
        })
        .collect::<Result<_, _>>()?;
    let edit_count = normalized_edits.len();

    // normalize each needle once: the fallback search and the ambiguity check
    // both need the same string
    let fuzzy_olds: Vec<String> = normalized_edits
        .iter()
        .map(|(old, _)| normalize_for_fuzzy_match(old).into_owned())
        .collect();

    // always needed: ambiguity is judged in fuzzy space even for exact hits
    let fuzzy_base = normalize_for_fuzzy_match(&normalized);

    // First pass: stop at the first edit that only matches fuzzily. When
    // nothing stops it, every exact hit is cached so the all-exact batch never
    // searches twice; a fuzzy batch runs the second pass below.
    let mut exact_hits: Vec<Option<(usize, usize)>> = Vec::with_capacity(normalized_edits.len());
    let mut used_fuzzy = false;
    for (i, (old, _)) in normalized_edits.iter().enumerate() {
        match normalized.find(old.as_ref()) {
            Some(start) => exact_hits.push(Some((start, old.len()))),
            None => {
                exact_hits.push(None);
                if fuzzy_base.find(fuzzy_olds[i].as_str()).is_some() {
                    used_fuzzy = true;
                    break;
                }
            }
        }
    }

    // second pass: exact batches reuse the cached hits; a fuzzy batch locates
    // every edit in fuzzy space with raw-old-first precedence, because an LF
    // offset may shift under trimming/char folding.
    let mut spans: Vec<LocatedEdit> = Vec::with_capacity(normalized_edits.len());
    for (i, (old, new)) in normalized_edits.into_iter().enumerate() {
        let fuzzy_old = fuzzy_olds[i].as_str();
        let hit = if used_fuzzy {
            find_fuzzy(&fuzzy_base, old.as_ref(), fuzzy_old)
        } else {
            exact_hits[i]
        };
        let Some((start, len)) = hit else {
            let hint = nearest_region_hint(&normalized, old.as_ref());
            return Err(not_found_error(path, i, edit_count, hint.as_deref()));
        };
        // ambiguity is judged in fuzzy space : two
        // occurrences differing only in trailing whitespace are already two
        // regions the model cannot tell apart
        let occurrences = count_occurrences(&fuzzy_base, fuzzy_old);
        if occurrences > 1 {
            let lines = occurrence_lines(&fuzzy_base, fuzzy_old);
            return Err(duplicate_error(path, i, edit_count, occurrences, &lines));
        }
        spans.push(LocatedEdit {
            edit_index: i,
            start,
            end: start + len,
            new_text: new.into_owned(),
        });
    }
    spans.sort_by_key(|s| s.start);
    for pair in spans.windows(2) {
        let (a, b) = (&pair[0], &pair[1]);
        if a.end > b.start {
            return Err(format!(
                "edits[{}] and edits[{}] overlap in {}. Merge them into one edit or target \
                 disjoint regions.",
                a.edit_index,
                b.edit_index,
                path.display()
            ));
        }
    }
    let fuzzy_base = used_fuzzy.then(|| fuzzy_base.into_owned());
    Ok(EditPlan {
        bom,
        ending,
        normalized,
        fuzzy_base,
        spans,
    })
}

/// Cap on the echoed edited region: the echo is a confirmation, not a
/// re-read; a host-side cap bounds the tool result besides.
const ECHO_MAX_LINES: usize = 40;

/// The edited regions as they now read: each located edit's new text with
/// the line numbers it landed on, so the result confirms the change and a
/// verification re-read becomes unnecessary. Line numbers count the produced
/// file; every span before one shifts its landing line, and the shift is
/// counted in lines rather than bytes because the fuzzy path keeps untouched
/// lines' original bytes (base and edited text always split into the same
/// number of lines). The displayed lines are the replacement text itself —
/// exact matches reproduce it byte-for-byte; a fuzzy mid-line match may
/// carry the base line's tail after it on the last line.
fn result_echo(plan: &EditPlan<'_>, max_lines: usize) -> String {
    const LINE_CLIP: usize = 500;
    let base = plan.match_base();
    let mut out = String::new();
    let mut line_shift: isize = 0;
    let mut shown = 0usize;
    let mut truncated = false;
    for s in &plan.spans {
        let old_lines = base[s.start..s.end].matches('\n').count() + 1;
        let first_line = (base[..s.start].matches('\n').count() + 1) as isize + line_shift;
        let new_lines: Vec<&str> = s.new_text.split('\n').collect();
        line_shift += new_lines.len() as isize - old_lines as isize;
        if shown >= max_lines {
            truncated = true;
            break;
        }
        if s.new_text.is_empty() {
            let removed = if old_lines == 1 {
                format!("line {first_line}")
            } else {
                format!(
                    "lines {first_line}\u{2013}{}",
                    first_line + old_lines as isize - 1
                )
            };
            out.push_str(&format!(
                "edits[{}] removed the text at {removed}\n",
                s.edit_index
            ));
            continue;
        }
        let last_line = first_line + new_lines.len() as isize - 1;
        let range = if new_lines.len() == 1 {
            format!("line {first_line}")
        } else {
            format!("lines {first_line}\u{2013}{last_line}")
        };
        let label = if plan.spans.len() == 1 {
            range
        } else {
            format!("edits[{}] {range}", s.edit_index)
        };
        out.push_str(&format!("{label}:\n"));
        shown += 1;
        for (i, line) in new_lines.iter().enumerate() {
            if shown >= max_lines {
                truncated = true;
                break;
            }
            let text: String = line.chars().take(LINE_CLIP).collect();
            let suffix = if line.chars().count() > LINE_CLIP {
                "\u{2026}"
            } else {
                ""
            };
            out.push_str(&format!("{}: {text}{suffix}\n", first_line + i as isize));
            shown += 1;
        }
    }
    if truncated {
        out.push_str("\u{b7} more lines not shown\n");
    }
    // the caller joins with one leading "\n\n", so trim the trailing one
    while out.ends_with('\n') {
        out.pop();
    }
    out
}

/// Apply a planned batch: exact matches replace back-to-front on the match
/// text; a fuzzy batch overlays its touched lines onto the original so
/// unchanged lines keep their bytes.
pub(super) fn apply_edits(plan: &EditPlan<'_>) -> Result<String, String> {
    if plan.fuzzy_base.is_none() {
        let mut out = plan.normalized.to_string();
        for s in plan.spans.iter().rev() {
            out.replace_range(s.start..s.end, &s.new_text);
        }
        Ok(out)
    } else {
        preserve_unchanged_lines(&plan.normalized, plan.match_base(), &plan.spans)
    }
}

/// Locate an exact hit in the fuzzy base: its original spelling first (it may
/// still be present), else the precomputed fuzzy form.
fn find_fuzzy(base: &str, old: &str, fuzzy_old: &str) -> Option<(usize, usize)> {
    if let Some(start) = base.find(old) {
        return Some((start, old.len()));
    }
    base.find(fuzzy_old).map(|start| (start, fuzzy_old.len()))
}

/// Both sides normalized, non-overlapping count.
fn count_occurrences(fuzzy_content: &str, fuzzy_old: &str) -> usize {
    if fuzzy_old.is_empty() {
        // an all-whitespace oldText normalizes to empty; the split-count then
        // finds a boundary at every char. The empty-oldText case is refused
        // before this runs, so this only shapes an error message.
        return fuzzy_content.chars().count() + 1;
    }
    fuzzy_content.split(fuzzy_old).count() - 1
}

/// 1-based line number of every occurrence of `needle` in `base` — the
/// "which of the N copies did you mean" anchors a duplicate-match error
/// names instead of leaving the model to re-derive them.
fn occurrence_lines(base: &str, needle: &str) -> Vec<usize> {
    let mut out = Vec::new();
    if needle.is_empty() {
        return out;
    }
    let mut offset = 0usize;
    while let Some(found) = base[offset..].find(needle) {
        let at = offset + found;
        out.push(base[..at].matches('\n').count() + 1);
        offset = at + needle.len();
    }
    out
}

/// Where the text the edit missed almost is: a line-anchored nearest-region
/// search. Each needle line finds its best matching file line (Sørensen–Dice
/// over character bigrams); every file line then accumulates the scores of
/// the anchors that would fall inside a window starting there, and the
/// strongest window is reported with its lines so the next oldText can be
/// corrected in one round instead of re-deriving the region by reading the
/// file again. Best-effort: `None` on huge files or when no line pair
/// resembles at all — a confident wrong hint is worse than none.
fn nearest_region_hint(content: &str, old: &str) -> Option<String> {
    const MAX_HINT_CHARS: usize = 400_000;
    const MAX_HINT_LINES: usize = 20_000;
    const MIN_MEAN_SCORE: f64 = 0.35;
    if content.len() > MAX_HINT_CHARS || content.matches('\n').count() + 1 > MAX_HINT_LINES {
        return None;
    }
    let mut old_lines: Vec<&str> = old.split('\n').collect();
    if old_lines.last().is_some_and(|l| l.is_empty()) {
        old_lines.pop();
    }
    old_lines.retain(|l| !l.trim().is_empty());
    if old_lines.is_empty() {
        return None;
    }
    let mut content_lines: Vec<&str> = content.split('\n').collect();
    if content_lines.last().is_some_and(|l| l.is_empty()) {
        // a trailing newline is a terminator, not an eighth line
        content_lines.pop();
    }
    let window = old_lines.len().min(content_lines.len());
    let old_sets: Vec<Vec<u64>> = old_lines.iter().map(|l| line_bigrams(l)).collect();
    let content_sets: Vec<Vec<u64>> = content_lines.iter().map(|l| line_bigrams(l)).collect();
    // anchor[i] = (best content line for old line i, its dice score)
    let mut anchors: Vec<(usize, f64)> = Vec::with_capacity(old_lines.len());
    for set in &old_sets {
        let mut best = (0usize, 0.0f64);
        for (j, other) in content_sets.iter().enumerate() {
            let score = dice(set, other);
            if score > best.1 {
                best = (j, score);
            }
        }
        anchors.push(best);
    }
    // score(w) = the anchors inside window w; via an offset array so the
    // sweep stays linear
    let last_start = content_lines.len() - window;
    let mut scores = vec![0.0f64; last_start + 2];
    for (line, score) in &anchors {
        let lo = line.saturating_sub(window - 1).min(last_start);
        let hi = (*line).min(last_start);
        scores[lo] += score;
        scores[hi + 1] -= score;
    }
    let mut best = (0usize, f64::MIN);
    let mut running = 0.0f64;
    for (w, add) in scores.iter().enumerate().take(last_start + 1) {
        running += add;
        if running > best.1 {
            best = (w, running);
        }
    }
    if best.1 / (old_lines.len() as f64) < MIN_MEAN_SCORE {
        return None;
    }
    let start = best.0;
    let end = start + window;
    let shown: Vec<String> = content_lines[start..end]
        .iter()
        .take(6)
        .map(|l| {
            let clipped: String = l.chars().take(200).collect();
            clipped
        })
        .collect();
    let more = usize::from(end - start > 6);
    Some(format!(
        "The closest matching region is line{} {}–{} of {}:\n{}{}",
        if window == 1 { "" } else { "s" },
        start + 1,
        end,
        content_lines.len(),
        shown.join("\n"),
        if more == 1 { "\n…" } else { "" }
    ))
}

/// Sorted character-bigram hashes of a line, for the dice similarity below.
fn line_bigrams(line: &str) -> Vec<u64> {
    let mut out: Vec<u64> = line
        .chars()
        .filter(|c| !c.is_whitespace())
        .map(|c| c as u64)
        .collect::<Vec<_>>()
        .windows(2)
        .map(|pair| pair[0] * 0x1_0000_0000 + pair[1])
        .collect();
    out.sort_unstable();
    out
}

/// Sørensen–Dice over two sorted bigram lists: shared bigrams over mean
/// length. Single-char lines have no bigrams; an exact equal pair scores 1,
/// disjoint pairs 0.
fn dice(a: &[u64], b: &[u64]) -> f64 {
    if a.is_empty() || b.is_empty() {
        return f64::from(a.len() == b.len());
    }
    let mut shared = 0usize;
    let mut i = 0usize;
    let mut j = 0usize;
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                shared += 1;
                i += 1;
                j += 1;
            }
        }
    }
    (2.0 * shared as f64 / (a.len() + b.len()) as f64).min(1.0)
}

/// Normalize text for fuzzy matching, strip
/// trailing whitespace per line, fold smart quotes, dashes and special spaces
/// to ASCII. Full NFKC this folds the compatibility set that
/// matters in source files — the fullwidth ASCII forms (U+FF01–U+FF5E, the
/// CJK-input-method spelling of `！Ａｂｃ：`), which NFKC maps by a fixed
/// offset — and leaves rarer compatibility chars (ligatures, circled digits)
/// exact-only: the fallback only fires when the exact match failed, so an
/// uncovered case behaves as it did before, with a clear error.
fn normalize_for_fuzzy_match(text: &str) -> Cow<'_, str> {
    // ASCII without trailing whitespace is already in fuzzy space. Borrowing
    // it still lets the caller perform the full ambiguity check.
    if text.is_ascii()
        && text
            .split('\n')
            .all(|line| line.trim_end().len() == line.len())
    {
        return Cow::Borrowed(text);
    }
    let mapped: String = text
        .chars()
        .map(|c| match c {
            '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => '\'',
            '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' => '"',
            '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
            '\u{00A0}' | '\u{2002}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' => ' ',
            c if ('\u{FF01}'..='\u{FF5E}').contains(&c) => {
                char::from_u32(c as u32 - 0xFEE0).unwrap_or(c)
            }
            c => c,
        })
        .collect();
    // split/join, not lines(): a trailing newline must survive so offsets
    // stay comparable with the original
    Cow::Owned(
        mapped
            .split('\n')
            .map(|l| l.trim_end())
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

/// `\r\n`/`\r` → `\n` .
fn normalize_to_lf(text: &str) -> Cow<'_, str> {
    if !text.contains('\r') {
        return Cow::Borrowed(text);
    }
    Cow::Owned(text.replace("\r\n", "\n").replace('\r', "\n"))
}

/// CRLF wins when the first CRLF precedes the first
/// bare LF (a CRLF implies an LF, so "LF only" is every other case).
fn detect_line_ending(content: &str) -> &'static str {
    match (content.find("\r\n"), content.find('\n')) {
        (Some(c), Some(l)) if c < l => "\r\n",
        _ => "\n",
    }
}

/// the whole file takes its dominant ending back.
fn restore_line_endings(text: &str, ending: &str) -> String {
    if ending == "\r\n" {
        text.replace('\n', "\r\n")
    } else {
        text.to_string()
    }
}

/// Lines with their trailing `\n` kept (the last may lack one) — the
/// `splitLinesWithEndings`.
fn split_lines_with_endings(content: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut start = 0usize;
    for (i, b) in content.bytes().enumerate() {
        if b == b'\n' {
            lines.push(&content[start..=i]);
            start = i + 1;
        }
    }
    if start < content.len() {
        lines.push(&content[start..]);
    }
    lines
}

/// Byte span of every line, trailing `\n` included.
fn line_spans(content: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut off = 0usize;
    for line in split_lines_with_endings(content) {
        spans.push((off, off + line.len()));
        off += line.len();
    }
    spans
}

/// The line range one replacement actually touches (the
/// `getReplacementLineRange`): from the line holding the match start through
/// the line holding its end.
fn replacement_line_range(
    spans: &[(usize, usize)],
    start: usize,
    len: usize,
) -> Result<(usize, usize), String> {
    let start_line = spans
        .iter()
        .position(|&(s, e)| start >= s && start < e)
        .ok_or("Replacement range is outside the base content.")?;
    let mut end_line = start_line;
    while end_line < spans.len() && spans[end_line].1 < start + len {
        end_line += 1;
    }
    if end_line >= spans.len() {
        return Err("Replacement range is outside the base content.".into());
    }
    Ok((start_line, end_line + 1))
}

/// replacements were matched
/// in fuzzy space, but the file only takes the lines they touch from that
/// space — every other line is copied back verbatim, so a fuzzy hit cannot
/// silently re-whitespace the whole file. `original` and `base` (`base` =
/// `fuzzy(original)`) always split into the same lines: the normalization is
/// a one-to-one char map plus per-line trims.
fn preserve_unchanged_lines(
    original: &str,
    base: &str,
    spans: &[LocatedEdit],
) -> Result<String, String> {
    let original_lines = split_lines_with_endings(original);
    let base_spans = line_spans(base);
    if original_lines.len() != base_spans.len() {
        // unreachable by the invariant above; writing the fully normalized
        // text as a fallback would rewrite line endings file-wide, so refuse
        return Err(
            "Cannot preserve unchanged lines: the base content has a different line count.".into(),
        );
    }
    // group replacements into touching line ranges
    struct Group {
        start: usize,
        end: usize,
        spans: Vec<usize>,
    }
    let mut groups: Vec<Group> = Vec::new();
    for (i, s) in spans.iter().enumerate() {
        let (start_line, end_line) = replacement_line_range(&base_spans, s.start, s.end - s.start)?;
        match groups.last_mut() {
            Some(g) if start_line < g.end => {
                g.end = g.end.max(end_line);
                g.spans.push(i);
            }
            _ => groups.push(Group {
                start: start_line,
                end: end_line,
                spans: vec![i],
            }),
        }
    }
    let mut out = String::with_capacity(base.len());
    let mut cursor = 0usize;
    for g in groups {
        out.push_str(&original_lines[cursor..g.start].concat());
        let group_start = base_spans[g.start].0;
        let group_end = base_spans[g.end - 1].1;
        let mut chunk = base[group_start..group_end].to_string();
        for i in g.spans.iter().rev() {
            let s = &spans[*i];
            chunk.replace_range(s.start - group_start..s.end - group_start, &s.new_text);
        }
        out.push_str(&chunk);
        cursor = g.end;
    }
    out.push_str(&original_lines[cursor..].concat());
    Ok(out)
}

fn not_found_error(
    path: &Path,
    edit_index: usize,
    total_edits: usize,
    hint: Option<&str>,
) -> String {
    let mut out = if total_edits == 1 {
        format!(
            "Could not find the exact text in {}. The old text must match exactly including all \
             whitespace and newlines.",
            path.display()
        )
    } else {
        format!(
            "Could not find edits[{edit_index}] in {}. The oldText must match exactly including \
             all whitespace and newlines.",
            path.display()
        )
    };
    if let Some(hint) = hint {
        out.push_str("\n\n");
        out.push_str(hint);
    }
    out
}

fn duplicate_error(
    path: &Path,
    edit_index: usize,
    total_edits: usize,
    occurrences: usize,
    lines: &[usize],
) -> String {
    let where_at = if lines.is_empty() {
        String::new()
    } else {
        let numbered: Vec<String> = lines.iter().take(12).map(|l| l.to_string()).collect();
        let more = usize::from(lines.len() > 12);
        format!(
            " (at line{} {}{})",
            if lines.len() == 1 { "" } else { "s" },
            numbered.join(", "),
            if more == 1 { "…" } else { "" }
        )
    };
    if total_edits == 1 {
        format!(
            "Found {occurrences} occurrences of the text in {}{}. The text must be unique. Please \
             provide more context to make it unique.",
            path.display(),
            where_at
        )
    } else {
        format!(
            "Found {occurrences} occurrences of edits[{edit_index}] in {}{}. Each oldText must be \
             unique. Please provide more context to make it unique.",
            path.display(),
            where_at
        )
    }
}

fn empty_error(path: &Path, edit_index: usize, total_edits: usize) -> String {
    if total_edits == 1 {
        format!("oldText must not be empty in {}.", path.display())
    } else {
        format!(
            "edits[{edit_index}].oldText must not be empty in {}.",
            path.display()
        )
    }
}

fn no_change_error(path: &Path, total_edits: usize) -> String {
    if total_edits == 1 {
        format!(
            "No changes made to {}. The replacement produced identical content. This might \
             indicate an issue with special characters or the text not existing as expected.",
            path.display()
        )
    } else {
        format!(
            "No changes made to {}. The replacements produced identical content.",
            path.display()
        )
    }
}

/// A unified-diff style preview of exact-match edits: one linear walk over
/// the original lines, emitting `@@` headers, context, `-` and `+` rows
/// (plain text; colors are applied at print time). Distant changes become
/// separate hunks; the output is capped at `max_lines` rows.
pub(crate) fn change_hunks(
    original: &str,
    spans: &[(usize, usize, &str)],
    context: usize,
    max_lines: usize,
) -> String {
    if spans.is_empty() || max_lines == 0 {
        return String::new();
    }
    let lines: Vec<&str> = original.split('\n').collect();
    let mut line_starts: Vec<usize> = Vec::with_capacity(lines.len());
    let mut off = 0usize;
    for l in &lines {
        line_starts.push(off);
        off += l.len() + 1;
    }
    let line_of = |byte: usize| -> usize {
        match line_starts.binary_search(&byte) {
            Ok(i) => i,
            Err(i) => i.saturating_sub(1),
        }
    };

    let mut out: Vec<String> = Vec::new();
    let mut shown = 0usize;
    let mut cursor = 0usize; // next original line not yet emitted
    let mut hunk_open = false;
    // the empty split artifact after a trailing newline is not a line
    let real = |i: usize| !(i + 1 == lines.len() && lines[i].is_empty());
    for &(start, end, new) in spans {
        let start_line = line_of(start);
        // the last removed line contains byte end-1
        let end_line = if end == 0 { 0 } else { line_of(end - 1) + 1 };
        let ctx_to = (end_line + context).saturating_sub(1).min(lines.len() - 1);
        let mut ctx_from = start_line.saturating_sub(context);
        // a distant change opens a new hunk; a near one continues the last
        if !hunk_open || ctx_from > cursor {
            if shown >= max_lines {
                break;
            }
            out.push(format!("@@ line {}", ctx_from + 1));
            shown += 1;
            hunk_open = true;
        } else {
            ctx_from = cursor;
        }
        let mut i = ctx_from;
        while i < start_line && shown < max_lines {
            if real(i) {
                out.push(format!("  {}", lines[i]));
                shown += 1;
            }
            i += 1;
        }
        let mut r = start_line;
        while r < end_line && shown < max_lines {
            if real(r) {
                out.push(format!("- {}", lines[r]));
                shown += 1;
            }
            r += 1;
        }
        for l in new.split('\n').filter(|_| !new.is_empty()) {
            if shown >= max_lines {
                break;
            }
            out.push(format!("+ {l}"));
            shown += 1;
        }
        let mut a = end_line;
        while a <= ctx_to && shown < max_lines {
            if real(a) {
                out.push(format!("  {}", lines[a]));
                shown += 1;
            }
            a += 1;
        }
        cursor = ctx_to + 1;
        if shown >= max_lines {
            break;
        }
    }
    if shown >= max_lines {
        out.push("  · more lines not shown".to_string());
    }
    out.join("\n")
}

#[cfg(test)]
mod normalization_tests {
    use super::*;

    #[test]
    fn borrowed_ascii_fuzzy_text_matches_line_trimming_for_every_ascii_character() {
        for byte in 0..=127u8 {
            let ch = char::from(byte);
            for text in [
                format!("a{ch}b\n"),
                format!("a{ch}\n{ch}"),
                format!("{ch}\n\n"),
            ] {
                let expected = text
                    .split('\n')
                    .map(str::trim_end)
                    .collect::<Vec<_>>()
                    .join("\n");
                let actual = normalize_for_fuzzy_match(&text);
                assert_eq!(actual, expected, "input={text:?}");
                assert_eq!(
                    matches!(actual, Cow::Borrowed(_)),
                    expected == text,
                    "input={text:?}"
                );
            }
        }
    }
}
