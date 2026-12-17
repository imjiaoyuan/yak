use super::edit::{change_hunks, plan_edits};
use super::*;

fn write_atomic(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    crate::core::fsx::write_atomic(path, bytes, None)
}

#[test]
fn atomic_write_replaces_content_and_leaves_no_temp_behind() {
    let dir = crate::core::testutil::scratch_dir("atomic");
    let path = dir.join("doc.md");
    std::fs::write(&path, "old").unwrap();

    write_atomic(&path, b"new content").unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "new content");
    let leftovers: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.unwrap().file_name().into_string().ok())
        .filter(|n| n.ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "stray temp files: {leftovers:?}");

    // a fresh file lands too (no permissions to carry over)
    let fresh = dir.join("new.txt");
    write_atomic(&fresh, b"hi").unwrap();
    assert_eq!(std::fs::read_to_string(&fresh).unwrap(), "hi");
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn atomic_write_keeps_the_existing_mode_over_the_rename() {
    use std::os::unix::fs::PermissionsExt;
    let dir = crate::core::testutil::scratch_dir("atomic-mode");
    let path = dir.join("run.sh");
    std::fs::write(&path, "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();

    write_atomic(&path, b"#!/bin/sh\necho ok\n").unwrap();
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o755, "the executable bit must survive the rewrite");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_change_hunks_single_edit_with_context() {
    let original = "one\ntwo\nthree\nfour\nfive\n";
    let start = original.find("three").unwrap();
    let spans = [(start, start + 5, "THREE")];
    let out = change_hunks(original, &spans, 1, 30);
    assert_eq!(out, "@@ line 2\n  two\n- three\n+ THREE\n  four");
}

#[test]
fn test_change_hunks_distant_edits_open_two_hunks() {
    let original = "a\nb\nc\nd\ne\nf\ng\nh\ni\nj\n";
    let s1 = original.find("b").unwrap();
    let s2 = original.find("i").unwrap();
    let spans = [(s1, s1 + 1, "B"), (s2, s2 + 1, "I")];
    let out = change_hunks(original, &spans, 1, 30);
    assert_eq!(
        out,
        "@@ line 1\n  a\n- b\n+ B\n  c\n@@ line 8\n  h\n- i\n+ I\n  j"
    );
}

#[test]
fn test_change_hunks_deletion_has_no_empty_addition() {
    let original = "x\ny\nz\n";
    let start = original.find("y").unwrap();
    let spans = [(start, start + 2, "")]; // "y\n" removed
    let out = change_hunks(original, &spans, 0, 30);
    assert_eq!(out, "@@ line 2\n- y");
}

#[test]
fn not_found_edit_names_the_closest_region() {
    let content = "one\ntwo\nthree\nfour\nfive\nsix\nseven\n";
    let edits = [("six\nseven!", "six\nseven")];
    let err = match plan_edits(content, &edits, Path::new("f.txt")) {
        Err(e) => e,
        Ok(_) => panic!("expected a not-found error"),
    };
    assert!(err.contains("Could not find the exact text"), "{err}");
    assert!(
        err.contains("closest matching region is lines 6–7 of 7"),
        "{err}"
    );
    assert!(err.contains("\nsix\nseven"), "{err}");
}

#[test]
fn not_found_edit_stays_silent_when_no_line_resembles() {
    let content = "aaaa\nbbbb\ncccc\n";
    let edits = [("zzzzzz\nqqqqqq\nwwwwww", "x")];
    let err = match plan_edits(content, &edits, Path::new("f.txt")) {
        Err(e) => e,
        Ok(_) => panic!("expected a not-found error"),
    };
    assert!(!err.contains("closest matching region"), "{err}");
}

#[test]
fn duplicate_edit_names_the_occurrence_lines() {
    let content = "a\nrepeat\nb\nrepeat\nc\n";
    let edits = [("repeat", "x")];
    let err = match plan_edits(content, &edits, Path::new("f.txt")) {
        Err(e) => e,
        Ok(_) => panic!("expected a duplicate error"),
    };
    assert!(err.contains("Found 2 occurrences"), "{err}");
    assert!(err.contains("(at lines 2, 4)"), "{err}");
}

#[test]
fn test_change_hunks_caps_output() {
    let original: String = (0..50).map(|i| format!("line{i}\n")).collect();
    let spans = [(0, original.len(), "new content")];
    let out = change_hunks(&original, &spans, 2, 5);
    assert_eq!(out.lines().count(), 6); // 5 rows + the marker
    assert!(out.ends_with("· more lines not shown"));
}

#[test]
fn test_change_hunks_multiline_replacement() {
    let original = "fn a() {}\nfn b() {}\n";
    let start = original.find("fn b() {}").unwrap();
    let spans = [(start, start + 10, "fn b() {\n    todo!();\n}")];
    let out = change_hunks(original, &spans, 1, 30);
    assert_eq!(
        out,
        "@@ line 1\n  fn a() {}\n- fn b() {}\n+ fn b() {\n+     todo!();\n+ }"
    );
}

#[test]
fn test_change_hunks_trailing_newline_no_artifact() {
    let original = "first line\nhello world\nlast line\n";
    let start = original.find("hello world").unwrap();
    let spans = [(start, start + 11, "hello diff preview")];
    let out = change_hunks(original, &spans, 2, 30);
    println!("{out}");
    assert_eq!(
        out,
        "@@ line 1\n  first line\n- hello world\n+ hello diff preview\n  last line"
    );
}

#[test]
fn truncate_tail_returns_whole_output_already_within_its_caps() {
    let text: String = (0..1500).map(|i| format!("line {i}\n")).collect();
    let (tail, truncated) = truncate_tail(&text, MAX_LINES, MAX_BYTES, MAX_TOKENS);
    assert!(!truncated);
    assert_eq!(tail, text.trim_end());
    // a CJK payload within the byte and line caps still crosses the token cap
    let cjk = "汉".repeat(13_000);
    let (tail, truncated) = truncate_tail(&cjk, MAX_LINES, usize::MAX, MAX_TOKENS);
    assert!(truncated);
    assert!(crate::agent::compact::text_tokens(&tail) <= MAX_TOKENS);
}

#[test]
fn truncate_tail_caps_lines_and_bytes() {
    let text = (1..=3000)
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    let (tail, truncated) = truncate_tail(&text, MAX_LINES, MAX_BYTES, MAX_TOKENS);
    assert!(truncated);
    assert!(tail.lines().next().unwrap().parse::<usize>().unwrap() > 1000);
    let wide = vec!["x".repeat(300); 3000].join("\n");
    let (tail, truncated) = truncate_tail(&wide, MAX_LINES, MAX_BYTES, MAX_TOKENS);
    assert!(truncated);
    assert!(tail.len() <= MAX_BYTES + 300);
}

#[test]
fn validation_bounces_bad_args() {
    let schema = json!({
        "type": "object",
        "properties": {"path": {"type": "string"}, "n": {"type": "integer"}},
        "required": ["path"]
    });
    let check = |args: Value| {
        let mut args = args;
        validate(&schema, &mut args)
    };
    assert!(check(json!({"path": "x"})).is_ok());
    assert!(check(json!({})).is_err());
    assert!(check(json!({"path": 3})).is_err());
    assert!(check(json!({"path": "x", "n": 5})).is_ok());
    assert!(check(json!({"path": "x", "n": "five"})).is_err());
    assert!(check(json!("not an object")).is_err());
}

#[test]
fn validation_coerces_numeric_and_boolean_strings() {
    // numeric coercion: "50" is an offset, "true" is a flag — a type spelling
    // must not cost the model a round
    let schema = json!({
        "type": "object",
        "properties": {
            "path": {"type": "string"},
            "offset": {"type": "integer"},
            "ratio": {"type": "number"},
            "flag": {"type": "boolean"}
        },
        "required": ["path"]
    });
    let mut args = json!({"path": "f", "offset": "50", "ratio": "1.5", "flag": "true"});
    assert!(validate(&schema, &mut args).is_ok());
    assert_eq!(args["offset"], json!(50));
    assert_eq!(args["ratio"], json!(1.5));
    assert_eq!(args["flag"], json!(true));

    // a non-numeric string still fails, with the argument named
    let mut args = json!({"path": "f", "offset": "middle"});
    let err = validate(&schema, &mut args).unwrap_err();
    assert!(err.contains("'offset'"), "{err}");
}

#[test]
fn validation_drops_optional_nulls_and_keeps_required_ones() {
    let schema = json!({
        "type": "object",
        "properties": {
            "path": {"type": "string"},
            "limit": {"type": "integer"}
        },
        "required": ["path"]
    });
    // "limit": null on an optional field is an omission, not a type error
    let mut args = json!({"path": "f", "limit": null});
    assert!(validate(&schema, &mut args).is_ok());
    assert!(args.get("limit").is_none(), "the null is dropped");
}

#[test]
fn edit_requires_unique_matches_and_no_overlap() {
    let dir = crate::core::testutil::scratch_dir("edit");
    let file = dir.join("a.txt");
    std::fs::write(&file, "one\ntwo\nthree\n").unwrap();

    let dup = EditTool.execute(
        &json!({"path": file.display().to_string(), "edits": [{"oldText": "o", "newText": "0"}]}),
        Path::new("."),
        &mut |_| {},
    );
    assert!(dup.is_error(), "'o' appears twice and must be rejected");

    let missing = EditTool.execute(
        &json!({"path": file.display().to_string(), "edits": [{"oldText": "nope", "newText": "x"}]}),
        Path::new("."),
        &mut |_| {},
    );
    assert!(missing.is_error());

    let overlap = EditTool.execute(
        &json!({"path": file.display().to_string(), "edits": [
            {"oldText": "two", "newText": "2"},
            {"oldText": "one\ntwo", "newText": "A"}
        ]}),
        Path::new("."),
        &mut |_| {},
    );
    assert!(overlap.is_error(), "overlapping spans must be rejected");

    let ok = EditTool.execute(
        &json!({"path": file.display().to_string(), "edits": [
            {"oldText": "one", "newText": "1"},
            {"oldText": "three", "newText": "3"}
        ]}),
        Path::new("."),
        &mut |_| {},
    );
    assert!(!ok.is_error(), "{}", ok.content);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "1\ntwo\n3\n");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn edit_result_echoes_the_edited_region_with_new_line_numbers() {
    let dir = crate::core::testutil::scratch_dir("edit-echo");
    let file = dir.join("a.txt");
    std::fs::write(&file, "one\ntwo\nthree\nfour\n").unwrap();
    let out = EditTool.execute(
        &json!({"path": file.display().to_string(),
                "edits": [{"oldText": "two", "newText": "TWO\nTWO-2"}]}),
        Path::new("."),
        &mut |_| {},
    );
    assert!(!out.is_error(), "{}", out.content);
    assert!(
        out.content.starts_with("Successfully replaced 1 block(s)"),
        "{}",
        out.content
    );
    assert!(
        out.content.contains("lines 2\u{2013}3:\n2: TWO\n3: TWO-2"),
        "{}",
        out.content
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn edit_result_echo_names_later_edits_with_shifted_line_numbers() {
    let dir = crate::core::testutil::scratch_dir("edit-echo-shift");
    let file = dir.join("a.txt");
    std::fs::write(&file, "a\nb\nc\nd\n").unwrap();
    let out = EditTool.execute(
        &json!({"path": file.display().to_string(), "edits": [
            {"oldText": "b", "newText": "B1\nB2"},
            {"oldText": "d", "newText": "D"}
        ]}),
        Path::new("."),
        &mut |_| {},
    );
    assert!(!out.is_error(), "{}", out.content);
    assert!(
        out.content
            .contains("edits[0] lines 2\u{2013}3:\n2: B1\n3: B2"),
        "{}",
        out.content
    );
    assert!(
        out.content.contains("edits[1] line 5:\n5: D"),
        "{}",
        out.content
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn edit_result_echo_caps_at_the_line_limit() {
    let dir = crate::core::testutil::scratch_dir("edit-echo-cap");
    let file = dir.join("a.txt");
    std::fs::write(&file, "x\ny\n").unwrap();
    let new_text = (0..100)
        .map(|i| format!("row{i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let out = EditTool.execute(
        &json!({"path": file.display().to_string(),
                "edits": [{"oldText": "y", "newText": new_text}]}),
        Path::new("."),
        &mut |_| {},
    );
    assert!(!out.is_error(), "{}", out.content);
    assert!(
        out.content.contains("lines 2\u{2013}101"),
        "{}",
        out.content
    );
    assert!(
        out.content.contains("\u{b7} more lines not shown"),
        "{}",
        out.content
    );
    assert!(out.content.matches('\n').count() < 60, "{}", out.content);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn edit_result_echo_reports_a_removal_without_lines() {
    let dir = crate::core::testutil::scratch_dir("edit-echo-remove");
    let file = dir.join("a.txt");
    std::fs::write(&file, "one\ntwo\n").unwrap();
    let out = EditTool.execute(
        &json!({"path": file.display().to_string(),
                "edits": [{"oldText": "two", "newText": ""}]}),
        Path::new("."),
        &mut |_| {},
    );
    assert!(!out.is_error(), "{}", out.content);
    assert!(
        out.content.contains("edits[0] removed the text at line 2"),
        "{}",
        out.content
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn edit_result_echo_line_numbers_hold_for_crlf_files() {
    let dir = crate::core::testutil::scratch_dir("edit-echo-crlf");
    let file = dir.join("a.txt");
    std::fs::write(&file, "first\r\nsecond\r\n").unwrap();
    let out = EditTool.execute(
        &json!({"path": file.display().to_string(),
                "edits": [{"oldText": "second", "newText": "2nd"}]}),
        Path::new("."),
        &mut |_| {},
    );
    assert!(!out.is_error(), "{}", out.content);
    assert!(out.content.contains("line 2:\n2: 2nd"), "{}", out.content);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn edit_keeps_crlf_endings_and_a_bom_through_a_rewrite() {
    let dir = crate::core::testutil::scratch_dir("edit-crlf");
    let file = dir.join("win.txt");
    std::fs::write(&file, "\u{feff}one\r\ntwo\r\n").unwrap();

    // the model quotes the file back with \n: it still matches, and the
    // file's CRLF endings and BOM survive the write
    let out = EditTool.execute(
        &json!({"path": file.display().to_string(), "edits": [
            {"oldText": "one\ntwo", "newText": "ONE\nTWO"}
        ]}),
        Path::new("."),
        &mut |_| {},
    );
    assert!(!out.is_error(), "{}", out.content);
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "\u{feff}ONE\r\nTWO\r\n"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn edit_fuzzy_fallback_recovers_unicode_variants_and_keeps_other_lines_verbatim() {
    let dir = crate::core::testutil::scratch_dir("edit-fuzzy");
    let file = dir.join("doc.md");
    let original = "say \u{201c}hello\u{201d} \u{2014} now\nkeep me   \n";
    std::fs::write(&file, original).unwrap();

    // the ASCII spelling matches the smart-quote/em-dash line
    let out = EditTool.execute(
        &json!({"path": file.display().to_string(), "edits": [
            {"oldText": "say \"hello\" - now", "newText": "speak"}
        ]}),
        Path::new("."),
        &mut |_| {},
    );
    assert!(!out.is_error(), "{}", out.content);
    // only the touched line is rewritten; the untouched line keeps its exact
    // bytes, trailing whitespace included
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "speak\nkeep me   \n"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn edit_fuzzy_fallback_folds_fullwidth_forms() {
    let dir = crate::core::testutil::scratch_dir("edit-fullwidth");
    let file = dir.join("cjk.txt");
    std::fs::write(&file, "\u{ff58}\u{ff1d}\u{ff11}\u{ff1b}\n").unwrap();

    let out = EditTool.execute(
        &json!({"path": file.display().to_string(), "edits": [
            {"oldText": "x=1;", "newText": "y=2;"}
        ]}),
        Path::new("."),
        &mut |_| {},
    );
    assert!(!out.is_error(), "{}", out.content);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "y=2;\n");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn edit_reports_which_edit_failed_and_writes_nothing() {
    let dir = crate::core::testutil::scratch_dir("edit-index");
    let file = dir.join("a.txt");
    std::fs::write(&file, "one\ntwo\n").unwrap();

    let out = EditTool.execute(
        &json!({"path": file.display().to_string(), "edits": [
            {"oldText": "one", "newText": "1"},
            {"oldText": "missing", "newText": "x"}
        ]}),
        Path::new("."),
        &mut |_| {},
    );
    assert!(out.is_error());
    assert!(out.content.contains("edits[1]"), "{}", out.content);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "one\ntwo\n");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn edit_reports_a_replacement_that_changes_nothing() {
    let dir = crate::core::testutil::scratch_dir("edit-nochange");
    let file = dir.join("a.txt");
    std::fs::write(&file, "one\n").unwrap();

    let out = EditTool.execute(
        &json!({"path": file.display().to_string(), "edits": [
            {"oldText": "one", "newText": "one"}
        ]}),
        Path::new("."),
        &mut |_| {},
    );
    assert!(out.is_error());
    assert!(out.content.contains("No changes made"), "{}", out.content);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn edit_salvages_stringified_and_flat_legacy_arguments() {
    let dir = crate::core::testutil::scratch_dir("edit-args");
    let file = dir.join("a.txt");

    // edits as a JSON string (a model quoting its own array)
    std::fs::write(&file, "one\n").unwrap();
    let out = EditTool.execute(
        &json!({"path": file.display().to_string(),
                "edits": "[{\"oldText\": \"one\", \"newText\": \"1\"}]"}),
        Path::new("."),
        &mut |_| {},
    );
    assert!(!out.is_error(), "{}", out.content);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "1\n");

    // the legacy flat single-edit shape
    std::fs::write(&file, "one\n").unwrap();
    let out = EditTool.execute(
        &json!({"path": file.display().to_string(), "oldText": "one", "newText": "2"}),
        Path::new("."),
        &mut |_| {},
    );
    assert!(!out.is_error(), "{}", out.content);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "2\n");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn edit_rejects_an_exact_hit_that_is_a_fuzzy_duplicate() {
    let dir = crate::core::testutil::scratch_dir("edit-fuzzy-duplicate");
    let file = dir.join("a.txt");
    let original = "target\nmiddle\ntarget \n";
    assert_eq!(original.matches("target\n").count(), 1);
    std::fs::write(&file, original).unwrap();

    // the exact spelling occurs once, but the trailing-space copy is the same
    // region in fuzzy space, so the model cannot distinguish them
    let out = EditTool.execute(
        &json!({"path": file.display().to_string(), "edits": [
            {"oldText": "target\n", "newText": "X\n"}
        ]}),
        Path::new("."),
        &mut |_| {},
    );
    assert!(out.is_error(), "{}", out.content);
    assert!(
        out.content.contains("Found 2 occurrences"),
        "{}",
        out.content
    );
    assert!(out.content.contains("lines 1, 3"), "{}", out.content);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), original);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn edit_mixes_exact_and_fuzzy_edits_and_keeps_untouched_bytes() {
    let dir = crate::core::testutil::scratch_dir("edit-mixed");
    let file = dir.join("mixed.txt");
    std::fs::write(
        &file,
        "\u{feff}alpha\r\nsay \u{201c}hi\u{201d}\r\nkeep me   \r\nomega\r\n",
    )
    .unwrap();

    let out = EditTool.execute(
        &json!({"path": file.display().to_string(), "edits": [
            {"oldText": "alpha", "newText": "ALPHA"},
            {"oldText": "say \"hi\"", "newText": "speak"},
            {"oldText": "omega", "newText": "OMEGA"}
        ]}),
        Path::new("."),
        &mut |_| {},
    );
    assert!(!out.is_error(), "{}", out.content);
    // the exact edits are re-located after the fuzzy line's trailing-space
    // trim; the untouched line keeps its trailing spaces, and the BOM/CRLF
    // endings survive
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "\u{feff}ALPHA\r\nspeak\r\nkeep me   \r\nOMEGA\r\n"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn edit_fuzzy_hit_still_prefers_the_raw_old_spelling_in_fuzzy_space() {
    let dir = crate::core::testutil::scratch_dir("edit-fuzzy-precedence");
    let file = dir.join("wide.txt");
    // the fullwidth line normalizes to "foo bar\n"; the raw "foo " is present
    // there, so the replacement must consume the trailing space too
    std::fs::write(&file, "\u{ff46}\u{ff4f}\u{ff4f} bar\n").unwrap();

    let out = EditTool.execute(
        &json!({"path": file.display().to_string(), "edits": [
            {"oldText": "foo ", "newText": "X"}
        ]}),
        Path::new("."),
        &mut |_| {},
    );
    assert!(!out.is_error(), "{}", out.content);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "Xbar\n");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[ignore = "manual edit-planning benchmark"]
fn benchmark_plan_edits_large_file() {
    let mut content = String::with_capacity(2 << 20);
    for i in 0..40_000u32 {
        if i == 20_000 {
            content.push_str("fn handler_20000() { let note = 'x'; } // fuzzy target\n");
        } else {
            content.push_str(&format!("fn handler_{i}() {{ let value = {i}; }}\n"));
        }
    }
    let exact_olds: Vec<String> = [0u32, 9_999, 19_999, 29_999, 39_999]
        .into_iter()
        .map(|i| format!("let value = {i};"))
        .collect();
    let exact_news: Vec<String> = (0..exact_olds.len())
        .map(|i| format!("let value = 1_{i};"))
        .collect();
    let exact_pairs: Vec<(&str, &str)> = exact_olds
        .iter()
        .zip(&exact_news)
        .map(|(o, n)| (o.as_str(), n.as_str()))
        .collect();
    let mut mixed_olds = exact_olds.clone();
    mixed_olds.push("let note = \u{2018}x\u{2019};".to_string());
    let mut mixed_news = exact_news.clone();
    mixed_news.push("let note = \"y\";".to_string());
    let mixed_pairs: Vec<(&str, &str)> = mixed_olds
        .iter()
        .zip(&mixed_news)
        .map(|(o, n)| (o.as_str(), n.as_str()))
        .collect();
    let all_fuzzy_olds: Vec<String> = exact_olds
        .iter()
        .map(|o| o.replace("let", "\u{ff4c}\u{ff45}\u{ff54}"))
        .collect();
    assert!(
        all_fuzzy_olds
            .iter()
            .all(|old| !content.contains(old.as_str())),
        "an all-fuzzy needle must miss exact matching"
    );
    let all_fuzzy_pairs: Vec<(&str, &str)> = all_fuzzy_olds
        .iter()
        .zip(&exact_news)
        .map(|(o, n)| (o.as_str(), n.as_str()))
        .collect();

    let path = Path::new("bench.txt");
    println!("file bytes: {}", content.len());
    for (label, pairs) in [
        ("exact", exact_pairs),
        ("mixed-fuzzy", mixed_pairs),
        ("all-fuzzy", all_fuzzy_pairs),
    ] {
        let mut samples: Vec<std::time::Duration> = (0..15)
            .map(|_| {
                let started = std::time::Instant::now();
                let planned = plan_edits(&content, &pairs, path).is_ok();
                let elapsed = started.elapsed();
                assert!(planned);
                elapsed
            })
            .collect();
        samples.sort_unstable();
        println!(
            "{label:>12}: min={:?} p50={:?}",
            samples[0],
            samples[samples.len() / 2]
        );
    }
}

#[test]
fn bash_output_beyond_pipe_buffer_does_not_deadlock() {
    // ~108KB of output used to fill the 64KiB pipe and hang until timeout
    let out = BashTool.execute(
        &json!({"command": "seq 1 20000", "timeout": 30}),
        Path::new("."),
        &mut |_| {},
    );
    assert!(!out.is_error(), "{}", out.content);
    // truncated to the last MAX_LINES lines (plus the truncation marker)
    assert!(out.content.lines().count() < 20000);
    assert!(out.content.contains("20000"));
}

/// The deadline and the output are independent facts: a command killed
/// at its limit keeps the partial output it already printed, so the
/// model can read what explains the timeout instead of a bare verdict.
#[cfg(unix)]
#[test]
fn truncated_command_output_spills_the_full_text_to_a_named_file() {
    let dir = crate::core::testutil::scratch_dir("spill");
    let big: String = (0..6000).map(|i| format!("line-{i}\n")).collect();
    let out = truncate_with_spill_in(&dir, &big);
    assert!(out.contains("[Showing lines "), "{}", out);
    assert!(out.contains("Full output: "), "{}", out);
    // the named file holds the full output, so the model can read the rest
    // on demand instead of re-running the command
    let path = out
        .split("Full output: ")
        .nth(1)
        .unwrap()
        .trim_end_matches(']');
    let full = std::fs::read_to_string(Path::new(path)).unwrap();
    assert_eq!(full, big);
    // the tail survives the cut, where a command's failure lands
    assert!(out.contains("line-5999"), "{}", out);

    // under the cap: no note, no spill (lines().join drops the trailing
    // newline, the same as the truncation path has always done)
    let out = truncate_with_spill_in(&dir, "tiny\n");
    assert_eq!(out, "tiny");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_timed_out_command_keeps_its_partial_output() {
    let out = BashTool.execute(
        &json!({"command": "echo partial-before-deadline; sleep 30", "timeout": 1}),
        Path::new("."),
        &mut |_| {},
    );
    assert!(out.is_error());
    assert!(
        out.content.contains("partial-before-deadline"),
        "partial output must survive the kill: {}",
        out.content
    );
    assert!(
        out.content.contains("timed out after 1s"),
        "{}",
        out.content
    );
}

#[cfg(unix)]
#[test]
fn tool_output_strips_ansi_before_it_reaches_the_model() {
    // a --color=always row would otherwise ride into the context as escape
    // bytes and render through wrap paths that count them as zero cells
    let out = BashTool.execute(
        &json!({"command": "printf 'a\\033[31mred\\033[0mb\\n'"}),
        Path::new("."),
        &mut |_| {},
    );
    assert!(!out.is_error(), "{}", out.content);
    assert!(
        !out.content.contains('\x1b'),
        "{}",
        out.content.escape_debug()
    );
    assert_eq!(out.content, "aredb");
}

fn read_execute(dir: &std::path::Path, args: Value) -> ToolOutput {
    ReadTool.execute(&args, dir, &mut |_| {})
}

#[test]
fn read_tool_windows_with_a_continuation_note() {
    let dir = crate::core::testutil::scratch_dir("read");
    let file = dir.join("notes.txt");
    let body: Vec<String> = (1..=10).map(|i| format!("line-{i}")).collect();
    std::fs::write(&file, body.join("\n")).unwrap();

    let out = read_execute(&dir, json!({"path": "notes.txt", "offset": 3, "limit": 4}));
    assert!(!out.is_error());
    assert_eq!(
        out.content,
        "line-3\nline-4\nline-5\nline-6\n\n[Showing lines 3-6 of ≥7. Use offset=7 to continue.]"
    );

    // a window that reaches EOF reports no continuation note
    let out = read_execute(&dir, json!({"path": "notes.txt", "offset": 8, "limit": 5}));
    assert_eq!(out.content, "line-8\nline-9\nline-10");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn read_tool_caps_at_read_max_lines() {
    let dir = crate::core::testutil::scratch_dir("readcap");
    let body: Vec<String> = (1..=2600).map(|i| format!("row-{i}")).collect();
    std::fs::write(dir.join("big.txt"), body.join("\n")).unwrap();
    let out = read_execute(&dir, json!({"path": "big.txt"}));
    assert!(out.content.starts_with("row-1\n"), "{}", out.content);
    assert!(out.content.contains("\nrow-2000\n"), "{}", out.content);
    assert!(!out.content.contains("row-2001"));
    assert!(out.content.contains("Use offset=2001"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn read_tool_byte_cut_note_points_at_unseen_lines() {
    // 600 wide lines ≈ 184KB: the 2000-line window does not cut, and the
    // 50KB byte cap cuts around line ~170 — the note must resume at
    // the first line the model has not actually seen, not at 2001
    let dir = crate::core::testutil::scratch_dir("readcut");
    let body: Vec<String> = (0..600).map(|_| "x".repeat(300)).collect();
    std::fs::write(dir.join("wide.txt"), body.join("\n")).unwrap();
    let out = read_execute(&dir, json!({"path": "wide.txt"}));
    assert!(!out.is_error());
    // byte cap cut well before the 500-line window: fewer than 500 lines
    let body = out.content.split("\n\n[").next().unwrap();
    let shown = body.lines().count();
    assert!(shown > 150 && shown < 250, "shown={shown}");
    let resume = out
        .content
        .split("Use offset=")
        .nth(1)
        .and_then(|rest| {
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            digits.parse::<usize>().ok()
        })
        .expect("note present");
    assert_eq!(resume, shown + 1, "resume at the first unseen line");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn read_names_the_bash_way_past_an_oversized_single_line() {
    // the line the offset points at is over the whole cap: reporting a
    // "showing lines" note over nothing would send the model stepping
    // offsets forever, so say how to get past it
    let dir = crate::core::testutil::scratch_dir("readhuge");
    let mut line = "x".repeat(60 * 1024);
    line.push('\n');
    std::fs::write(dir.join("huge.txt"), format!("{line}tail\n")).unwrap();
    let out = read_execute(&dir, json!({"path": "huge.txt"}));
    assert!(!out.is_error());
    assert_eq!(
        out.content,
        "[Line 1 is 60.0KB, exceeds 50.0KB limit. Use bash: sed -n '1p' huge.txt | head -c 51200]"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn read_tool_refuses_binary_naming_format_and_size() {
    let dir = crate::core::testutil::scratch_dir("readbin");
    std::fs::write(dir.join("aln.bam"), b"BAM\x01data").unwrap();
    std::fs::write(dir.join("paper.pdf"), b"%PDF-1.4 fake").unwrap();
    std::fs::write(dir.join("blob.dat"), b"xx\0yy").unwrap();

    let out = read_execute(&dir, json!({"path": "aln.bam"}));
    assert!(out.is_error());
    assert!(
        out.content
            .ends_with("aln.bam: binary format (bam, 8 B), use bash"),
        "{}",
        out.content
    );

    let out = read_execute(&dir, json!({"path": "paper.pdf"}));
    assert!(out.is_error());
    assert!(
        out.content
            .ends_with("paper.pdf: binary format (pdf, 13 B), use bash"),
        "{}",
        out.content
    );

    // unknown binary extension gets the size without inventing a format
    let out = read_execute(&dir, json!({"path": "blob.dat"}));
    assert!(out.is_error());
    assert!(
        out.content
            .ends_with("blob.dat: binary format (5 B), use bash"),
        "{}",
        out.content
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn read_tool_attaches_image_for_vision_models() {
    let dir = crate::core::testutil::scratch_dir("readimg");
    // a tiny PNG signature; the read tool routes by extension, so the
    // exact body is irrelevant to the test
    std::fs::write(dir.join("pic.png"), b"\x89PNG\r\n\x1a\n").unwrap();
    let out = read_execute(&dir, json!({"path": "pic.png"}));
    assert!(!out.is_error(), "{}", out.content);
    assert!(out.content.contains("vision attachment"), "{}", out.content);
    assert_eq!(out.attachments.len(), 1);
    assert_eq!(out.attachments[0].mime_type, "image/png");
    assert!(!out.attachments[0].base64_data.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn read_tool_offset_past_end_and_empty_file() {
    let dir = crate::core::testutil::scratch_dir("readend");
    std::fs::write(dir.join("small.txt"), b"a\nb\n").unwrap();
    std::fs::write(dir.join("empty.txt"), b"").unwrap();

    let out = read_execute(&dir, json!({"path": "small.txt", "offset": 9}));
    assert!(out.is_error());
    assert_eq!(
        out.content,
        "offset 9 is past the end of the file (2 lines)"
    );

    let out = read_execute(&dir, json!({"path": "empty.txt"}));
    assert!(!out.is_error());
    assert_eq!(out.content, "");

    let out = read_execute(&dir, json!({"path": "missing.txt"}));
    assert!(out.is_error());
    assert!(out.content.starts_with("cannot read"), "{}", out.content);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The tool definitions ride the head of every request, so they are the
/// clearest fixed cost in the loop: a slack sentence here is paid on every
/// round of every session. They sit inside the cached prefix, which makes it
/// easy to let them grow unnoticed (the first round pays, the rest are cache
/// reads), so the budget is asserted rather than left to review.
#[test]
fn tool_defs_stay_under_the_wire_budget() {
    let mut total = 0;
    for t in builtin_tools() {
        let one = serde_json::json!({
            "name": t.name(), "description": t.description(), "parameters": t.parameters()
        });
        let n = one.to_string().len();
        assert!(
            n < 1_300,
            "`{}` serializes to {n} bytes; trim its description or schema",
            t.name()
        );
        total += n;
    }
    assert!(
        total < 5_700,
        "tool definitions total {total} bytes (budget 5700) — trim before adding"
    );
}

#[test]
fn the_registry_holds_exactly_the_surviving_builtins() {
    let names: Vec<String> = builtin_tools()
        .iter()
        .map(|t| t.name().to_string())
        .collect();
    assert_eq!(names, vec!["read", "write", "edit", "bash"]);
}

#[test]
fn plain_names_and_patterns_pick_the_allowlist() {
    let tools: Vec<String> = ["read", "write", "edit", "bash"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let pick = |csv: &str| -> Vec<String> {
        select_tools(
            &tools,
            &csv.split(',')
                .map(|s| s.trim().to_string())
                .collect::<Vec<_>>(),
        )
        .unwrap()
    };
    assert_eq!(pick("read,edit"), vec!["read", "edit"]);
    // a pattern keeps every match, in registry order (w* hits write only)
    assert_eq!(pick("w*"), vec!["write"]);
    assert_eq!(pick("*"), tools.clone());
    assert_eq!(pick("r*d"), vec!["read"]);
}

#[test]
fn a_typo_in_a_plain_selection_fails_loudly() {
    let tools: Vec<String> = ["read", "bash"].iter().map(|s| s.to_string()).collect();
    let err = select_tools(&tools, &["raed".to_string()]).unwrap_err();
    assert!(err.contains("unknown tool 'raed'"), "{err}");
    assert!(err.contains("available: read, bash"), "{err}");
}

#[test]
fn modifiers_add_and_remove_without_replacing_the_set() {
    let tools: Vec<String> = ["read", "write", "edit"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let run = |csv: &str| {
        select_tools(
            &tools,
            &csv.split(',')
                .map(|s| s.trim().to_string())
                .collect::<Vec<_>>(),
        )
        .unwrap()
    };
    // remove one, keep the rest
    assert_eq!(run("-edit"), vec!["read", "write"]);
    // add a name the registry does not carry yet is refused (nothing to add);
    // an existing one re-added is a no-op
    assert_eq!(run("+read"), tools.clone());
    // order matters: -a,+a ends without it, +a,-a also without it
    assert_eq!(run("+edit,-edit"), vec!["read", "write"]);
    // removing everything is the same empty selection error
    assert!(
        select_tools(
            &tools,
            &"-read,-write,-edit"
                .split(',')
                .map(|s| s.trim().to_string())
                .collect::<Vec<_>>()
        )
        .is_err()
    );
}

#[test]
fn modifiers_cannot_mix_with_plain_names_or_patterns() {
    let tools: Vec<String> = vec!["read".to_string()];
    let mixed = select_tools(&tools, &["+read".into(), "bash".into()]).unwrap_err();
    assert!(mixed.contains("cannot be mixed"), "{mixed}");
    let pattern = select_tools(&tools, &["+gr*".into()]).unwrap_err();
    assert!(pattern.contains("not patterns"), "{pattern}");
}

#[test]
fn pattern_matching_honors_leading_trailing_and_inner_stars() {
    assert!(tool_pattern_match("mcp__radius__*", "mcp__radius__search"));
    assert!(!tool_pattern_match("mcp__radius__*", "mcp__other__search"));
    assert!(tool_pattern_match("*search*", "mcp__radius__search"));
    assert!(tool_pattern_match("read", "read"));
    assert!(!tool_pattern_match("read", "readonly"));
    // a trailing star is a prefix match: it consumes the rest of the name
    assert!(tool_pattern_match("re*", "read"));
    assert!(!tool_pattern_match("re*", "write"));
    // a pattern without a trailing star must consume the whole name
    assert!(!tool_pattern_match("*ad", "readx"));
    assert!(tool_pattern_match("*ad", "read"));
    // an inner star spans any run
    assert!(tool_pattern_match("r*d", "read"));
    assert!(tool_pattern_match("r*d", "rod"));
    assert!(!tool_pattern_match("r*d", "redx"));
}

#[test]
fn truncate_tail_counts_the_json_escaped_form() {
    // a payload of newlines: raw len is well under the cap, but the wire
    // form doubles every byte — the tail must shrink until the escaped
    // form fits, not just the raw one
    let text = "\n".repeat(40 * 1024);
    let (tail, truncated) = truncate_tail(&text, MAX_LINES, MAX_BYTES, MAX_TOKENS);
    assert!(truncated);
    assert!(
        json_escaped_len(&tail) <= MAX_BYTES,
        "escaped len {}",
        json_escaped_len(&tail)
    );
    // quotes and backslashes double too
    let quotes = "\"".repeat(40 * 1024);
    let (tail, _) = truncate_tail(&quotes, MAX_LINES, MAX_BYTES, MAX_TOKENS);
    assert!(json_escaped_len(&tail) <= MAX_BYTES);
    // control characters become 6-byte escapes
    let ctl = "\u{1}".repeat(10 * 1024);
    let (tail, truncated) = truncate_tail(&ctl, MAX_LINES, MAX_BYTES, MAX_TOKENS);
    assert!(truncated);
    assert!(json_escaped_len(&tail) <= MAX_BYTES);
    // plain ASCII with no escapes: the cap is the raw len, unchanged
    let plain = "a".repeat(MAX_BYTES + 5000);
    let (tail, _) = truncate_tail(&plain, MAX_LINES, MAX_BYTES, MAX_TOKENS);
    assert!(tail.len() <= MAX_BYTES);
    assert!(json_escaped_len(&tail) <= MAX_BYTES + 2);
}

#[test]
fn json_escaped_len_matches_serde_for_the_hot_characters() {
    for s in [
        "",
        "plain text",
        "with \"quotes\"",
        "back\\slash",
        "new\nline\r\n",
        "tab\there",
        "\u{1}\u{7f}",
        "汉字 ünïcødé",
    ] {
        let serde_len = serde_json::to_string(s).unwrap().len();
        assert_eq!(json_escaped_len(s), serde_len, "{s:?}");
    }
}

#[test]
fn repeat_folding_preserves_unique_lines_and_the_full_original() {
    let dir = crate::core::testutil::scratch_dir("fold-output");
    let text = format!(
        "start\n{}warning: unique diagnostic\n",
        "进度相同\n".repeat(1200)
    );
    let out = truncate_with_spill_in(&dir, &text);
    assert!(out.contains("1199 more identical lines folded"));
    assert!(out.contains("warning: unique diagnostic"));
    assert!(out.len() < text.len() / 10);
    let path = out
        .split("Full output: ")
        .nth(1)
        .unwrap()
        .trim_end_matches(']');
    assert_eq!(std::fs::read_to_string(path).unwrap(), text);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn repeat_folding_leaves_short_runs_and_small_results_alone() {
    assert!(fold_repeated_lines(&"same\n".repeat(20)).is_none());
    // past the size gate, an actual run folds; varied output does not build
    // the folded candidate at all
    let long = "same\n".repeat(1200);
    assert!(fold_repeated_lines(&long).is_some());
    let varied: String = (0..2000).map(|i| format!("row {i}\n")).collect();
    assert!(fold_repeated_lines(&varied).is_none());
    let text = format!("{}\n{}\nunique", "x".repeat(2500), "x".repeat(2500));
    assert!(
        fold_repeated_lines(&text).is_none(),
        "two identical lines survive"
    );
    let text = format!(
        "{}\n{}\n{}",
        "x".repeat(1500),
        "y".repeat(1500),
        "x".repeat(1500)
    );
    assert!(
        fold_repeated_lines(&text).is_none(),
        "nonconsecutive duplicates survive"
    );
}

#[test]
fn structured_output_is_capped_without_repeat_folding() {
    let dir = crate::core::testutil::scratch_dir("structured-output");
    let text = "identical\n".repeat(600);
    let out = format_output_in(&dir, &text, false, true);
    assert_eq!(out, text.trim_end());
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_failed_output_archive_is_reported_without_losing_the_tail() {
    let dir = crate::core::testutil::scratch_dir("failed-spill");
    let blocked = dir.join("file");
    std::fs::write(&blocked, "not a directory").unwrap();
    let text: String = (0..3000).map(|i| format!("row {i}\n")).collect();
    let out = truncate_with_spill_in(&blocked, &text);
    assert!(out.contains("row 2999"));
    assert!(out.contains("cannot save full output:"));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn folding_and_truncation_keep_the_original_and_mark_both_changes() {
    let dir = crate::core::testutil::scratch_dir("fold-and-cut");
    let text = format!(
        "{}{}",
        "same\n".repeat(1000),
        (0..3000)
            .map(|i| format!("diagnostic {i}\n"))
            .collect::<String>()
    );
    let out = format_output_in(&dir, &text, true, true);
    assert!(out.contains("Repeated lines folded; output truncated"));
    assert!(out.contains("[output truncated to fit the context window]"));
    assert!(out.contains("diagnostic 2999"));
    let path = out
        .split("Full output: ")
        .nth(1)
        .unwrap()
        .trim_end_matches(']');
    assert_eq!(std::fs::read_to_string(path).unwrap(), text);
    std::fs::remove_dir_all(dir).unwrap();
}
