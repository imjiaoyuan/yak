//! The interactive REPL: prompt loop, slash commands, banners, model
//! switching, session resume and shell passthrough.

use crate::agent::session::Session;
use crate::core::threads::StoredTurn;
use std::io::Write;

pub fn repl(
    mut session: crate::agent::session::Session,
    mut attachments: Vec<crate::providers::Attachment>,
    mut settings: crate::agent::settings::AgentSettings,
) -> Result<i32, String> {
    let mut editor = crate::term::lineedit::LineEditor::new();
    let live_input = crate::term::lineedit::LiveInput::default();

    // ctrl-c during a running task interrupts it instead of killing the REPL
    crate::term::install_sigint_handler();

    print_banner(&session);
    render_history(&session.seed, &session.tools);
    let (mut skill_names, mut command_names, mut command_set) = completion_data(&session);

    let mut exit_presses = crate::term::DoubleInterrupt::new();
    loop {
        // a ctrl-c landing in the cooked-mode window between prompts arrives
        // as SIGINT (flag already set) instead of a keystroke; count it too
        if crate::core::http::interrupted() {
            crate::core::http::clear_interrupt();
            if exit_presses.pressed() {
                break;
            }
            continue;
        }
        let p = crate::theme::err();
        let prompt = format!("{}>{} ", p.bold, p.reset);
        let help = repl_help(&session);
        let cwd = session.cwd.display().to_string();
        // These lists change only after an extension reload or a command
        // directory change, not after every submitted line.
        let is_command = |buf: &str| slash_command_line(buf, &command_set);
        let completer = |buf: &str| {
            let mut out = completions(buf, &skill_names, &cwd);
            if let Some(arg) = buf.strip_prefix('/')
                && !arg.contains(' ')
            {
                for name in &command_names {
                    if name.starts_with(arg) {
                        out.push(format!("/{name}"));
                    }
                }
                out.sort();
                out.dedup();
            }
            out
        };
        live_input.set_commands(&command_set, &skill_names);
        let result = if let Some(text) = live_input.pop() {
            eprintln!("{prompt}{text}");
            crate::term::lineedit::LineResult::Line(text)
        } else {
            let (draft, cursor) = live_input.take_draft();
            editor.restore_draft(draft, cursor);
            editor.read_line(
                &prompt,
                &help,
                live_input.take_idle_phase(),
                &completer,
                &is_command,
            )
        };
        let line = match result {
            crate::term::lineedit::LineResult::Line(l) => l,
            crate::term::lineedit::LineResult::Eof => break,
            crate::term::lineedit::LineResult::Interrupt => {
                if exit_presses.pressed() {
                    break;
                }
                continue;
            }
        };
        exit_presses.reset();
        let text = line.trim();
        if text.is_empty() {
            continue;
        }
        if text == "/exit" {
            break;
        }
        if let Some(rest) = text.strip_prefix('!') {
            // a shell escape executes work like any tool call: a declared
            // hard dependency that is not ready refuses it too, so a failed
            // `/reload` cannot be worked around from the prompt
            if let Err(e) = session.extensions.ensure_required() {
                eprintln!("Error: {e}");
                continue;
            }
            let status = crate::platform::run_shell_interactive(rest, &session.cwd);
            match status {
                Ok(s) => {
                    if !s.success() {
                        eprintln!(
                            "{}(exited {}){}",
                            crate::theme::err().dim,
                            s.code().unwrap_or(-1),
                            crate::theme::err().reset
                        );
                    }
                }
                Err(e) => eprintln!("Error: {e}"),
            }
            continue;
        }
        // a line whose first word is a path is task text, not a command: a
        // ctrl+v paste substitutes the temp path at the head of the line, and
        // that must reach the auto-attach path below, not a command fallback
        // that never attaches anything
        if text.starts_with('/') && !path_like(text) {
            if repl_command(&mut session, &mut settings, text, &live_input) {
                break;
            }
            (skill_names, command_names, command_set) = completion_data(&session);
            continue;
        }

        let attached = attach_local_files(
            text,
            &mut attachments,
            session
                .model
                .as_ref()
                .is_some_and(|m| m.kind == "anthropic"),
        );
        run_task_logged(
            &mut session,
            text,
            &mut attachments,
            attached > 0,
            &live_input,
        );
    }
    restore_default_sigint();
    Ok(0)
}

fn completion_data(session: &Session) -> (Vec<String>, Vec<String>, Vec<String>) {
    let skills = session
        .extensions
        .skills()
        .into_iter()
        .map(|s| s.name)
        .collect();
    let commands = session.extensions.command_names();
    let mut all: Vec<String> = SLASH_COMMANDS
        .iter()
        .map(|c| c.strip_prefix('/').unwrap_or(c).to_string())
        .collect();
    all.extend(commands.iter().cloned());
    all.sort();
    (skills, commands, all)
}

/// Local file paths mentioned in a prompt ride the message automatically:
/// a whitespace token naming an existing image (always) or PDF (anthropic
/// models support document blocks) loads as an attachment with a dim notice;
/// ctrl+v pastes an image as exactly such a path. A pasted path is often
/// glued to the words typed right after it with no space between (like
/// `…png make-it-this-big`), so the longest existing-file prefix of the
/// token is what counts, not the whole token.
pub(super) fn attach_local_files(
    text: &str,
    queue: &mut Vec<crate::providers::Attachment>,
    supports_pdf: bool,
) -> usize {
    use std::io::Read;
    let mut attached = 0;
    for token in text.split_whitespace() {
        let Some(path_str) = existing_file_prefix(token) else {
            continue;
        };
        let path = std::path::Path::new(path_str);
        let Ok(mut file) = std::fs::File::open(path) else {
            continue;
        };
        let mut probe = [0u8; 64];
        let Ok(n) = file.read(&mut probe) else {
            continue;
        };
        // the one classification point: anything the adapters would not
        // carry as a pixel or a page is not auto-attached
        let mime = match crate::core::attachments::sniff_mime(&probe[..n]) {
            Some(m)
                if crate::core::attachments::kind_of(m)
                    == Some(crate::core::attachments::Kind::Image) =>
            {
                m
            }
            Some("application/pdf") if supports_pdf => "application/pdf",
            _ => continue,
        };
        if let Ok(loaded) = crate::core::attachments::load(path_str, Some(mime)) {
            let req = loaded.request();
            // the text can name a file an -a/queued attachment already
            // carries; one copy per task
            if queue.iter().any(|a| a.path.as_deref() == Some(path_str)) {
                continue;
            }
            // hard-wrapped: a tmp paste path plus its mime runs past 80
            // cells and a soft-wrapped chrome row would leave the terminal's
            // autowrap artifact on the row above the prompt
            let width = crate::term::columns().max(20).saturating_sub(2);
            // a clipboard paste lives under the user tmp dir with an opaque
            // ULID name: the directory says nothing and the full path is
            // noise, so the file name alone carries it
            let tmp = crate::core::config::user_dir().join("tmp");
            let shown = if path.starts_with(&tmp) {
                path.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path_str.to_string())
            } else {
                path_str.to_string()
            };
            let notice = crate::core::render_md::wrap_block(
                &format!("→ attached {shown} ({})", req.mime_type),
                width,
                2,
            );
            eprintln!(
                "{}{notice}{}",
                crate::theme::err().dim,
                crate::theme::err().reset
            );
            queue.push(req);
            attached += 1;
        }
    }
    attached
}

/// The longest prefix of `token` at a char boundary that names an existing
/// file, so a path glued to trailing text still resolves. `None` when no
/// prefix is a file (the common case: a plain word).
fn existing_file_prefix(token: &str) -> Option<&str> {
    if std::path::Path::new(token).is_file() {
        return Some(token);
    }
    // A plain word cannot be a glued path. For path-like tokens, probe only
    // boundaries after common attachment extensions instead of stat-ing every
    // UTF-8 character prefix.
    let extensions = [".png", ".jpg", ".jpeg", ".gif", ".webp", ".pdf"];
    let mut ends = Vec::new();
    for (start, _) in token.char_indices() {
        for ext in extensions {
            if token[start..].starts_with(ext) {
                ends.push(start + ext.len());
            }
        }
    }
    ends.sort_unstable();
    ends.dedup();
    ends.into_iter().rev().find_map(|end| {
        if token.is_char_boundary(end) && std::path::Path::new(&token[..end]).is_file() {
            Some(&token[..end])
        } else {
            None
        }
    })
}

/// One agent task with interrupt chrome — the shared path for typed input
/// and /skill:name. Persistence runs inside run_task. `announced` is true when
/// the caller has just printed one `→ attached …` row per file; the count row
/// would only repeat it.
fn run_task_logged(
    session: &mut Session,
    text: &str,
    attachments: &mut Vec<crate::providers::Attachment>,
    announced: bool,
    live_input: &crate::term::lineedit::LiveInput,
) {
    crate::core::http::clear_interrupt();
    if !announced && !attachments.is_empty() {
        eprintln!(
            "{}→ {} attachment{} ride this task{}",
            crate::theme::err().dim,
            attachments.len(),
            if attachments.len() == 1 { "" } else { "s" },
            crate::theme::err().reset
        );
    }
    // the queue can already crowd the request ceiling: the same heads-up the
    // CLI prints for -a, before the pre-flight refuses anything
    if !attachments.is_empty()
        && let Some(warning) =
            crate::providers::attachment_weight(attachments, session.max_request_bytes)
    {
        eprintln!("Warning: {warning}");
    }
    // cloned in and dropped when the task ends, either way: a failed prompt
    // never lands in the history, so keeping its attachment queued would ride
    // every later, unrelated message (and re-bill the image each time)
    live_input.begin_task();
    let result = session.run_task_live(text, attachments.clone(), live_input);
    use crate::term::lineedit::TaskPhase;
    let phase = match &result {
        Ok((outcome, _)) if outcome.interrupted => TaskPhase::Interrupted,
        Ok(_) => TaskPhase::Ready,
        Err(_) => TaskPhase::Error,
    };
    let remaining = live_input.end_task(phase);
    if remaining > 0 {
        eprintln!("{remaining} unprocessed supplement(s) retained in the input draft");
    }
    match result {
        Ok((outcome, _reasoning)) => {
            attachments.clear();
            if outcome.interrupted {
                if !outcome.final_text.is_empty() && !outcome.final_text.ends_with('\n') {
                    println!();
                }
                eprintln!(
                    "{}interrupted{}",
                    crate::theme::err().dim,
                    crate::theme::err().reset
                );
            }
        }
        Err(e) => {
            eprintln!("Error: {e}");
            attachments.clear();
            // run_task restores the seed so the session survives errors
        }
    }
}

fn restore_default_sigint() {
    crate::term::restore_sigint_handler();
}

/// Home-directory abbreviation for the status line.
fn abbrev_home(path: &str) -> String {
    if let Some(home) = crate::core::paths::home_dir()
        && let Ok(rest) = std::path::Path::new(path).strip_prefix(&home)
    {
        // component-based, so `/home/ann` is not a prefix of
        // `/home/anna/proj` (string-stripping that would print `~a/proj`)
        let rest = rest.to_string_lossy();
        return if rest.is_empty() {
            "~".to_string()
        } else {
            format!("~{}{rest}", std::path::MAIN_SEPARATOR)
        };
    }
    path.to_string()
}

/// Full help page shown on ctrl+o.
fn repl_help(session: &Session) -> String {
    let p = crate::theme::err();
    let mut h = String::from(
        "keys      enter submit · ctrl+j, alt+enter or \\ at end = newline · tab complete · ctrl+g editor",
    );
    h.push_str("\n           ↑/↓ history (or move between lines) · enter during a task adds a supplement · /next queues a separate task · ctrl+o help · esc/ctrl+c interrupt · ctrl+c×2 exit · ctrl+d exit");
    h.push('\n');
    h.push_str(HELP_COMMANDS_LINE);
    h.push('\n');
    h.push_str(&info_rows(session, "    ", true));
    let model = match &session.thinking {
        Some(level) => format!("{} {level}", model_label(session)),
        None => model_label(session),
    };
    h.push_str(&format!("model      {model}\n"));
    format!(
        "{}{}{}",
        p.dim,
        wrap_help_rows(&h, crate::term::columns().saturating_sub(1)),
        p.reset
    )
}

/// Align help values and hard-wrap them without relying on terminal autowrap.
fn wrap_help_rows(text: &str, width: usize) -> String {
    let margin = 11.min(width.saturating_sub(1));
    let mut out = String::new();
    for line in text.lines() {
        let (label, value) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        let wrapped = crate::core::render_md::wrap_block(value.trim_start(), width, margin);
        out.push_str(label);
        if !wrapped.is_empty() {
            out.push_str(&" ".repeat(margin.saturating_sub(label.len())));
            out.push_str(&wrapped[margin..]);
        }
        out.push('\n');
    }
    out
}

/// Names a compact banner row lists inline before it collapses to a count
/// (failures stay named at any size): a small install keeps its names, a
/// large one reads as a number, and the full lists live one ctrl+o away.
const INLINE_CAP: usize = 4;

/// The context/session rows shared by the banner and the ctrl+o page.
/// `full` lists every plugin and skill name — the ctrl+o page wraps these
/// rows at display time. The compact banner form counts the surfaces instead and names
/// only what failed to load, so a broken extension is visible at a glance
/// without two long name rows. `pad` widens labels to the layout column.
fn info_rows(session: &Session, pad: &str, full: bool) -> String {
    let mut rows = String::new();
    // project instructions directly in the working directory, file name only
    let context = ["CLAUDE.md", "AGENTS.md"]
        .iter()
        .find(|name| session.cwd.join(name).is_file())
        .map(|s| s.to_string())
        .unwrap_or_else(|| "none".to_string());
    rows.push_str(&format!(
        "work:{pad}{} · context: {context}\n",
        abbrev_home(&session.cwd.display().to_string())
    ));
    if let Some(cid) = &session.conversation_id {
        rows.push_str(&format!("session:{pad}{cid}\n"));
    }
    // the plugin surface: what is actually mounted right now, so a
    // skill or extension that never loaded is visible here and not only in
    // /help (a label is 7 cells, matching `session`)
    let plugins = session.extensions.plugin_names();
    let skills: Vec<String> = session
        .extensions
        .skills()
        .into_iter()
        .map(|s| s.name.clone())
        .collect();
    if full {
        rows.push_str(&full_row("plugins:", pad, &plugins));
        rows.push_str(&full_row("skills:", pad, &skills));
    } else {
        let mut halves = Vec::new();
        if !plugins.is_empty() {
            halves.push(format!("plugins: {}", compact_surface(&plugins)));
        }
        if !skills.is_empty() {
            halves.push(format!("skills: {}", compact_surface(&skills)));
        }
        if !halves.is_empty() {
            rows.push_str(&format!("{}\n", halves.join(" · ")));
        }
    }
    // sticky persistence failure: the run continues in memory only, and a
    // healthy-looking banner would hide lost work until /resume
    if let Some(e) = &session.persist_error {
        rows.push_str(&format!("persist:{pad}NOT SAVED — {e}\n"));
    }
    rows
}

/// The model shown in the banner: its qualified id, or a
/// pointer to the setup commands when the session has none yet.
fn model_label(session: &Session) -> String {
    match &session.model {
        Some(m) => m.qualified_id(),
        None => "(no model — /model)".to_string(),
    }
}

/// Every name, no cap: the ctrl+o page wraps the resulting row.
fn full_row(label: &str, pad: &str, names: &[String]) -> String {
    if names.is_empty() {
        return String::new();
    }
    format!("{label}{pad}{}\n", names.join(", "))
}

/// One banner half-row's content: the names while the list is small, else
/// a count that still names what failed to load (the `(failed)` marker
/// rides `plugin_names`), never hiding a broken extension behind a number.
fn compact_surface(names: &[String]) -> String {
    if names.len() <= INLINE_CAP {
        return names.join(", ");
    }
    let failed: Vec<&String> = names.iter().filter(|n| n.contains("(failed)")).collect();
    let mut out = names.len().to_string();
    for f in failed {
        out.push_str(&format!(" · {f}"));
    }
    out
}

const SLASH_COMMANDS: &[&str] = &[
    "/help", "/clear", "/exit", "/model", "/resume", "/tree", "/reload",
];

/// The built-in command summary on the ctrl+o help page.
const HELP_COMMANDS_LINE: &str =
    "commands   /model /resume /tree /clear /reload /exit · !cmd runs shell · /help lists all";

/// Whether the line opens with a path rather than a command name. The first
/// word carries a second `/` (`/home/me/shot.png`, `/tmp/x`), or it names an
/// existing file — either way `/` is a root here, not a command sigil.
pub(crate) fn path_like(text: &str) -> bool {
    let word = text.split_whitespace().next().unwrap_or("");
    word.get(1..).is_some_and(|rest| rest.contains('/')) || std::path::Path::new(word).is_file()
}

/// Split a command line at its first whitespace character into the command
/// word, the trimmed argument, and whether a separator was present. Any
/// whitespace counts (space, tab, newline), matching how the rest of the REPL
/// tokenizes text; arguments keep their internal spacing.
fn split_command(text: &str) -> (&str, &str, bool) {
    match text.find(char::is_whitespace) {
        Some(i) => (&text[..i], text[i..].trim(), true),
        None => (text, "", false),
    }
}

/// Edit distance on chars, counting an adjacent transposition as one edit.
fn command_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut d = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    for (i, row) in d.iter_mut().enumerate() {
        row[0] = i;
    }
    for (j, cell) in d[0].iter_mut().enumerate() {
        *cell = j;
    }
    for i in 1..=a.len() {
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            d[i][j] = (d[i - 1][j] + 1)
                .min(d[i][j - 1] + 1)
                .min(d[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                d[i][j] = d[i][j].min(d[i - 2][j - 2] + 1);
            }
        }
    }
    d[a.len()][b.len()]
}

/// The registered command a mistyped `/command` most likely meant. A line
/// opening with a path (`/home/me/shot.png see?`) is task text, never a
/// near miss, and exact or unrelated commands stay ordinary text too.
fn suggest_command(text: &str, commands: &[String]) -> Option<String> {
    if !text.starts_with('/') || path_like(text) {
        return None;
    }
    let word = text.split_whitespace().next()?.strip_prefix('/')?;
    if word.is_empty() {
        return None;
    }
    let mut known: Vec<String> = SLASH_COMMANDS
        .iter()
        .map(|c| c.strip_prefix('/').unwrap_or(c).to_string())
        .collect();
    known.extend(
        commands
            .iter()
            .map(|c| c.strip_prefix('/').unwrap_or(c).to_string()),
    );
    if known.iter().any(|c| c == word) {
        return None;
    }
    let word_len = word.chars().count();
    let mut best: Option<(usize, String)> = None;
    for candidate in known {
        let chars = candidate.chars().count();
        let allowed = if chars >= 5 { 2 } else { 1 };
        let prefix = word_len >= 2 && candidate.starts_with(word);
        if !prefix && word_len.abs_diff(chars) > allowed {
            continue;
        }
        let distance = command_distance(word, &candidate);
        if !prefix && distance > allowed {
            continue;
        }
        let better = match &best {
            None => true,
            Some((best_distance, best_name)) => {
                distance < *best_distance
                    || (distance == *best_distance && candidate.as_str() < best_name.as_str())
            }
        };
        if better {
            best = Some((distance, candidate));
        }
    }
    best.map(|(_, candidate)| candidate)
}

/// The `/help` rows: built-in commands, plugin commands and skills.
fn help_lines(commands: &[String], skills: &[crate::agent::ext::SkillMeta]) -> Vec<String> {
    let mut lines: Vec<String> = [
        "/model         switch model and thinking effort, saved as the global default",
        "/resume [ID]   load a past session (id/prefix, or pick)",
        "/tree          jump between branches of this session",
        "/clear         fresh session",
        "/reload        reload skills/extensions",
        "/exit          quit",
        "during a task: Enter adds a supplement; /next <task> schedules a separate task",
        "paste an image with ctrl+v, or just type its path",
        "multi-line: ctrl+j / alt+enter / \\ at end newline · ctrl+g edits in $EDITOR",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    let mut plugin_commands: Vec<String> = Vec::new();
    for name in commands {
        if plugin_commands.contains(name) {
            continue;
        }
        // skills shown below with their descriptions are not repeated here;
        // any other plugin-registered skill:* command still gets listed
        let shown_as_skill = name
            .strip_prefix("skill:")
            .is_some_and(|skill| skills.iter().any(|s| s.name == skill));
        if shown_as_skill {
            continue;
        }
        let builtin = SLASH_COMMANDS
            .iter()
            .any(|c| c.strip_prefix('/') == Some(name.as_str()));
        if !builtin {
            plugin_commands.push(name.clone());
        }
    }
    if !plugin_commands.is_empty() {
        lines.push("plugin commands — run one with /<name> (tab completes):".to_string());
        lines.extend(plugin_commands.into_iter().map(|name| format!("/{name}")));
    }
    if !skills.is_empty() {
        lines.push("skills — run one with /skill:<name> (tab completes):".to_string());
        for s in skills {
            let hidden = if s.model_invocation { "" } else { " · hidden" };
            let desc = crate::core::text::truncate_chars(&s.description, 64);
            lines.push(format!("/skill:{}{hidden} — {desc}", s.name));
        }
    }
    lines
}

/// Is this buffer a command line for the echo highlight? Only when its
/// first word is a registered command — exact (arguments allowed) or, still
/// being typed, a prefix of one. A `/`-prefixed path matches no name and
/// stays plain; a bare `/` is still deciding and counts as typing.
fn slash_command_line(buf: &str, names: &[String]) -> bool {
    let Some(rest) = buf.strip_prefix('!') else {
        return slash_command_word(buf, names);
    };
    !rest.trim_end().is_empty()
}

fn slash_command_word(buf: &str, names: &[String]) -> bool {
    let Some(rest) = buf.strip_prefix('/') else {
        return false;
    };
    if path_like(buf) {
        return false;
    }
    let (word, _, has_space) = split_command(rest);
    if word.is_empty() {
        return !has_space;
    }
    if rest.starts_with("skill:") && !has_space {
        return true;
    }
    names.iter().any(|n| n == word || n.starts_with(word))
}

/// `/resume [ID]`: with an argument, that conversation (full id or an
/// unambiguous prefix); without one, a picker over this directory's history,
/// newest first. Either way the history replays into this session and the
/// next task appends to the same thread.
fn resume(session: &mut Session, arg: &str) -> Result<(), String> {
    let cid = if arg.is_empty() {
        match crate::commands::threads::pick_thread(&session.cwd, "resume:")? {
            Some(cid) => cid,
            None => return Ok(()),
        }
    } else {
        crate::commands::threads::resolve_prefix(&session.cwd, arg)?
    };
    let store = crate::core::threads::Store::open()?;
    let turns = store.read_thread(&cid)?;
    session.restore_thread(&cid, &turns)?;
    render_history(&session.seed, &session.tools);
    // a remote reply or a scripted `/resume <prefix>` remembers what it
    // landed on; the picker's row was already on screen
    let p = crate::theme::err();
    eprintln!("{}resumed {cid}{}", p.dim, p.reset);
    // the replay above shows the thread as stored; the projection happens
    // before the next request, where it belongs
    session.prune_seed_to_fit();
    session.refresh_extension_context();
    Ok(())
}

/// The picker rows for `/tree`: one per turn in file order, indented to its
/// branch depth, the active branch marked with `*`. Rows are plain text —
/// the picker filters on them, so the depth indent keeps a branch's rows
/// matching a query together.
fn tree_rows(turns: &[StoredTurn], chain: &[usize]) -> Vec<String> {
    let depths = crate::core::threads::tree_depths(turns);
    let on_chain: std::collections::HashSet<usize> = chain.iter().copied().collect();
    turns
        .iter()
        .enumerate()
        .map(|(i, t)| {
            let mark = if on_chain.contains(&i) { "* " } else { "  " };
            let indent = "  ".repeat(depths[i]);
            format!(
                "{mark}{indent}{} · \"{}\"",
                &t.ts[..t.ts.len().min(19)],
                crate::term::render::turn_label(t)
                    .chars()
                    .take(50)
                    .collect::<String>()
            )
        })
        .collect()
}

/// `/tree`: pick any turn of this session and continue from there — the
/// next task branches the thread off that turn instead of extending it.
/// The old rounds are not removed: they stay in the file as a sibling
/// branch (the store is append-only; the transcript never loses a turn),
/// and the tree below shows every branch so the jump can land anywhere.
fn tree_jump(session: &mut Session) -> Result<(), String> {
    let Some(cid) = session.conversation_id.clone() else {
        eprintln!(
            "{}no session yet — /tree needs a saved conversation{}",
            crate::theme::err().dim,
            crate::theme::err().reset
        );
        return Ok(());
    };
    let store = crate::core::threads::Store::open()?;
    let turns = store.read_thread(&cid)?;
    if turns.is_empty() {
        eprintln!(
            "{}empty session{}",
            crate::theme::err().dim,
            crate::theme::err().reset
        );
        return Ok(());
    }
    // the active branch: last line walked back to the root. It matches the
    // seed the session already carries — landing anywhere else is the
    // jump, landing on it is a no-op that still shows the tree.
    let active = crate::core::threads::chain_indices(&turns, turns.len() - 1)?;
    let items: Vec<String> = tree_rows(&turns, &active);
    let Some(picked) =
        crate::term::lineedit::pick("jump to turn (the next task branches here):", &items, true)
    else {
        return Ok(());
    };
    // `picked` indexes the file-order rows, so it may name a turn on a
    // sibling branch — the chain that ends at that turn is its own walk
    // to the root, which is exactly the conversation the jump replays
    let landed = crate::core::threads::chain_indices(&turns, picked)?;
    // A workspace restore must succeed before the transcript moves. Other
    // event hooks stay fail-open; this one cannot silently leave code and
    // conversation on different branches.
    session
        .extensions
        .before_tree(&tree_event_params(&cid, &turns, &active, &landed))?;
    // rebuild the seed from the chain that ends at the picked turn, then
    // arm the branch: the next persisted round lands with the picked
    // turn's id as its parent and the thread grows a branch instead of a
    // continuation
    let rebuilt = crate::agent::session::rebuild_chain(&turns, &landed)?;
    session.seed = rebuilt.messages;
    session.context_marker = None;
    session.usage = rebuilt.usage;
    session.branch_parent = Some(turns[picked].id.clone());
    session.refresh_extension_context();
    let side = if picked + 1 == turns.len() {
        "on the active branch's newest turn"
    } else if active.contains(&picked) {
        "to an earlier turn of the active branch"
    } else {
        "onto another branch"
    };
    eprintln!(
        "{}jumped {side}; the next task branches off it (older rounds stay in the thread){}",
        crate::theme::err().dim,
        crate::theme::err().reset
    );
    Ok(())
}

/// The `session_before_tree` payload: which thread's active branch is
/// about to move, and which turns leave it — the active chain minus the
/// chain the jump landed on. Ids, not labels, because the extension keys
/// its snapshots on what the store persists. The turns stay in the file
/// (the thread only grows); what the extension restores is the workspace
/// those turns wrote.
fn tree_event_params(
    thread: &str,
    turns: &[StoredTurn],
    active: &[usize],
    landed: &[usize],
) -> serde_json::Value {
    let keep: std::collections::HashSet<usize> = landed.iter().copied().collect();
    let dropped: Vec<&str> = active
        .iter()
        .copied()
        .filter(|i| !keep.contains(i))
        .map(|i| turns[i].id.as_str())
        .collect();
    serde_json::json!({
        "thread": thread,
        "kept_turns": landed.len(),
        "dropped_turns": dropped.len(),
        "dropped_ids": dropped,
    })
}

/// Startup banner: bold identity line, then dim label-aligned rows.
fn print_banner(session: &Session) {
    let thinking = session
        .thinking
        .as_deref()
        .map(|l| format!(" {l}"))
        .unwrap_or_default();
    let p = crate::theme::err();
    eprintln!(
        "{p0}yak{r} {d}v{v} ·{r} {b}{m}{t}{r}",
        p0 = p.bold,
        r = p.reset,
        d = p.dim,
        b = p.bold,
        v = crate::VERSION,
        m = model_label(session),
        t = thinking,
    );
    eprint!("{}{}{}", p.dim, info_rows(session, " ", false), p.reset);
}

/// Replay the stored conversation through the same static chrome as live turns.
/// Never execute tools (including filesystem-based diff generation) on replay.
fn render_history(seed: &[crate::providers::Msg], tools: &[Box<dyn super::tools::Tool>]) {
    let p = crate::theme::err();
    for entry in history_entries(seed, tools) {
        match entry {
            HistoryEntry::User(text) => {
                let width = crate::term::columns().saturating_sub(2).max(20);
                let wrapped = crate::core::render_md::wrap_plain(&text, width, 2);
                eprintln!("{}> {wrapped}{}", p.bold, p.reset);
            }
            HistoryEntry::Answer(text) => {
                let shown = crate::core::render_md::render_once(&text, 2);
                print!("{shown}");
                let _ = std::io::stdout().flush();
            }
            HistoryEntry::Action { name, preview } => {
                super::tools::print_action_line(super::tools::display_verb(&name), &preview, None);
            }
            HistoryEntry::Result { summary, is_error } => {
                super::tools::print_result_block(&summary, is_error);
            }
            HistoryEntry::Summary(text) => {
                super::tools::print_output_block(&format!("<summary> {text}"));
            }
        }
    }
}

#[derive(Debug, PartialEq)]
enum HistoryEntry {
    User(String),
    Answer(String),
    Action { name: String, preview: String },
    Result { summary: String, is_error: bool },
    Summary(String),
}

/// No message cap: a long tool sequence must not hide its initiating prompt.
/// A removed extension still gets its generic argument preview; built-in
/// previews remain available even when the current tool selection excludes them.
fn history_entries(
    seed: &[crate::providers::Msg],
    tools: &[Box<dyn super::tools::Tool>],
) -> Vec<HistoryEntry> {
    use crate::providers::Msg;
    let builtins = super::tools::builtin_tools();
    let mut entries = Vec::new();
    for message in seed {
        match message {
            Msg::User { text, .. } => entries.push(HistoryEntry::User(text.clone())),
            Msg::Assistant {
                text, tool_calls, ..
            } => {
                if !text.is_empty() {
                    entries.push(HistoryEntry::Answer(text.clone()));
                }
                for call in tool_calls {
                    let preview = tools
                        .iter()
                        .chain(&builtins)
                        .find(|tool| tool.name() == call.name)
                        .map(|tool| tool.preview(&call.arguments))
                        .unwrap_or_else(|| super::tools::args_preview(&call.name, &call.arguments));
                    entries.push(HistoryEntry::Action {
                        name: call.name.clone(),
                        preview,
                    });
                }
            }
            Msg::ToolResult { content, error, .. } => entries.push(HistoryEntry::Result {
                summary: super::summarize(content),
                is_error: error.is_some(),
            }),
            Msg::Summary { text } => entries.push(HistoryEntry::Summary(text.clone())),
        }
    }
    entries
}

fn completions(buf: &str, skill_names: &[String], cwd: &str) -> Vec<String> {
    if let Some(rest) = buf.strip_prefix('!') {
        return shell_completions(rest, cwd);
    }
    if let Some(arg) = buf.strip_prefix("/skill:") {
        return skill_names
            .iter()
            .filter(|n| n.starts_with(arg))
            .take(12)
            .map(|n| format!("/skill:{n}"))
            .collect();
    }
    if buf.starts_with('/') && !buf.contains(' ') {
        // the mode you are already in is not a completion target
        return SLASH_COMMANDS
            .iter()
            .filter(|c| c.starts_with(buf))
            .map(|c| c.to_string())
            .collect();
    }
    Vec::new()
}

/// Bash-style completion for a `!` shell line: the word at a command
/// position (first word, or right after `|`/`&`/`;`) completes executable
/// names from $PATH, everything else completes paths.
fn shell_completions(rest: &str, cwd: &str) -> Vec<String> {
    let (word, command_position) = shell_word_and_scope(rest);
    if command_position && !word.contains('/') {
        let mut out = path_commands(word);
        // a line-start command replaces the WHOLE word — column 0 — so the
        // candidates must carry the `!` back or the prefix is swallowed
        if bang_prefixed(rest) {
            out = out.into_iter().map(|c| format!("!{c}")).collect();
        }
        out
    } else {
        path_files(word, cwd)
    }
}

/// True when the shell line is just `!<word>`: the completion target is the
/// first word of the line and candidates need the bang.
fn bang_prefixed(rest: &str) -> bool {
    !rest.contains(char::is_whitespace)
}

/// The word being completed, and whether it sits at a command position.
fn shell_word_and_scope(rest: &str) -> (&str, bool) {
    let word = rest
        .rfind(char::is_whitespace)
        .map(|i| rest[i + 1..].trim_start())
        .unwrap_or(rest);
    let segment = rest
        .rfind(['|', '&', ';', '\n'])
        .map(|i| &rest[i + 1..])
        .unwrap_or(rest);
    let command_position = !segment.trim_start().contains(char::is_whitespace);
    (word, command_position)
}

/// Executables on $PATH whose name starts with `prefix`.
fn path_commands(prefix: &str) -> Vec<String> {
    if prefix.is_empty() {
        return Vec::new();
    }
    let Some(path) = std::env::var_os("PATH") else {
        return Vec::new();
    };
    let mut seen = std::collections::BTreeSet::new();
    for dir in std::env::split_paths(&path) {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if seen.len() > 500 {
                break;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with(prefix) && is_executable(&entry) {
                seen.insert(name);
            }
        }
    }
    seen.into_iter().take(200).collect()
}

fn is_executable(entry: &std::fs::DirEntry) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        entry
            .metadata()
            .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(windows)]
    {
        entry
            .path()
            .extension()
            .map(|x| x == "exe" || x == "bat" || x == "cmd")
            .unwrap_or(false)
    }
}

/// Filesystem entries matching the word's directory + prefix, as typed
/// (relative stays relative, `~` scans the home but echoes back as typed).
/// Directories complete with a trailing `/` so tabbing keeps walking.
fn path_files(word: &str, cwd: &str) -> Vec<String> {
    let (dir, base) = match word.rfind('/') {
        Some(i) => (&word[..=i], &word[i + 1..]),
        None => ("", word),
    };
    let scan = crate::agent::tools::resolve_path(
        std::path::Path::new(cwd),
        if dir.is_empty() { "." } else { dir },
    );
    let Ok(entries) = std::fs::read_dir(&scan) else {
        return Vec::new();
    };
    let mut out: Vec<String> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            // hidden entries only when the prefix itself is hidden
            if !name.starts_with(base) || (name.starts_with('.') && !base.starts_with('.')) {
                return None;
            }
            let suffix = if e.path().is_dir() { "/" } else { "" };
            Some(format!("{dir}{name}{suffix}"))
        })
        .collect();
    out.sort();
    out.truncate(200);
    out
}

/// Handle a /command. Returns true when the REPL should exit.
fn command_context(session: &Session) -> serde_json::Value {
    session.context_json()
}

/// The rows a `/command` reply prints: a string result verbatim, its line
/// breaks and Unicode intact, any other value as its pretty JSON form.
fn command_reply_text(reply: &serde_json::Value) -> String {
    match reply.as_str() {
        Some(text) => text.to_string(),
        None => crate::jsonfmt::dumps_indent(reply, 2),
    }
}

/// An extension command's `action: "thinking"` reply. `Ok(None)` asks the
/// host to open its picker; `Ok(Some(level))` carries an explicit level
/// (`None` inside means the model default from `/thinking off`).
fn thinking_action_level(reply: &serde_json::Value) -> Result<Option<Option<String>>, String> {
    match reply.get("level") {
        None => Ok(None),
        Some(serde_json::Value::String(raw)) => {
            crate::providers::parse_thinking_level(raw).map(Some)
        }
        Some(other) => Err(format!(
            "extension thinking action level must be a string, not {other}"
        )),
    }
}

fn repl_command(
    session: &mut Session,
    settings: &mut crate::agent::settings::AgentSettings,
    text: &str,
    live_input: &crate::term::lineedit::LiveInput,
) -> bool {
    let (cmd, arg, _) = split_command(text);
    match cmd {
        "/help" => {
            // one command per line, scannable while the picker is open
            for line in help_lines(
                &session.extensions.command_names(),
                &session.extensions.skills(),
            ) {
                eprintln!(
                    "{}  {line}{}",
                    crate::theme::err().dim,
                    crate::theme::err().reset
                );
            }
        }
        "/model" => {
            let current = session
                .model
                .as_ref()
                .map(|m| m.qualified_id())
                .unwrap_or_default();
            let Some(choice) = crate::commands::models::cascade_model_picker(
                &session.extensions,
                &current,
                session.thinking.as_deref(),
            ) else {
                return false;
            };
            match session.switch_model(&choice.model) {
                Ok(()) => {
                    session.refresh_extension_context();
                    eprintln!(
                        "{}model → {}{}",
                        crate::theme::err().dim,
                        model_label(session),
                        crate::theme::err().reset
                    );
                }
                Err(e) => {
                    eprintln!("Error: {e}");
                    return false;
                }
            }
            if let Some(thinking) = choice.thinking {
                session.thinking = thinking.clone();
                session.refresh_extension_context();
                if let Err(e) = crate::core::config::try_set_default_thinking(thinking.as_deref()) {
                    eprintln!("Warning: could not save thinking: {e}");
                }
            }
            // Save the global default; directory memory belongs to extensions.
            if let Err(e) = crate::core::config::try_set_default_model(&choice.model) {
                eprintln!("Warning: could not save the default: {e}");
            }
        }
        "/clear" => {
            session.clear();
            eprint!("{}", crate::theme::cursor().clear_screen);
            let _ = std::io::stderr().flush();
            print_banner(session);
        }
        "/resume" => {
            if let Err(e) = resume(session, arg) {
                eprintln!("Error: {e}");
            }
        }
        "/tree" => {
            if let Err(e) = tree_jump(session) {
                eprintln!("Error: {e}");
            }
        }
        "/reload" => {
            // incremental: residents whose files did not change keep running
            // (state, live progress and children survive), only new, changed
            // and removed plugins are spawned and dropped
            match session.extensions.reload(&session.cwd) {
                Ok(()) => {
                    *settings = crate::agent::settings::load();
                    session.rebuild_tools();
                    session.refresh_extension_context();
                    eprintln!(
                        "{}reloaded plugin tools and settings{}",
                        crate::theme::err().dim,
                        crate::theme::err().reset
                    );
                }
                Err(e) => eprintln!("plugin reload failed: {e}"),
            }
        }
        "/exit" => return true,
        other => {
            let name = other.strip_prefix('/').unwrap_or(other);
            // an extension-registered command runs out-of-process; its
            // reply either prints (`result`), submits as one agent task
            // (`task` — the /skill:<name> shape: a command whose answer is
            // work for the model, not text for the terminal) or asks the
            // host to fold the context (`action: "compact"` — the manual
            // compaction surface is an extension; the fold engine stays)
            if other.starts_with('/')
                && let Some(ext) = session.extensions.command_owner(name)
            {
                // an extension command executes the plugin out of process;
                // while a declared hard dependency is not ready it is
                // refused like a tool call. Reading commands (/help,
                // /status, …) stay available so the user can diagnose.
                if let Err(e) = session.extensions.ensure_required() {
                    eprintln!("Error: {e}");
                    return false;
                }
                let context = command_context(session);
                match ext.run_command(name, arg, Some(&context)) {
                    Ok(reply) => {
                        let action = reply.get("action").and_then(serde_json::Value::as_str);
                        if action == Some("compact") {
                            let focus = reply
                                .get("focus")
                                .and_then(serde_json::Value::as_str)
                                .filter(|s| !s.trim().is_empty())
                                .map(str::to_string);
                            if let Err(e) = session.compact_manual(focus.as_deref()) {
                                eprintln!("Error: {e}");
                            }
                        } else if action == Some("thinking") {
                            let selected = match thinking_action_level(&reply) {
                                Ok(Some(level)) => Some(level),
                                Ok(None) => crate::commands::models::thinking_picker(
                                    session.thinking.as_deref(),
                                ),
                                Err(e) => {
                                    eprintln!("Error: {e}");
                                    return false;
                                }
                            };
                            if let Some(thinking) = selected {
                                session.thinking = thinking;
                                session.refresh_extension_context();
                                if let Err(e) = crate::core::config::try_set_default_thinking(
                                    session.thinking.as_deref(),
                                ) {
                                    eprintln!("Warning: could not save thinking: {e}");
                                }
                                eprintln!(
                                    "thinking → {}",
                                    session.thinking.as_deref().unwrap_or("model default")
                                );
                            }
                        } else if let Some(task) =
                            reply.get("task").and_then(serde_json::Value::as_str)
                            && !task.trim().is_empty()
                        {
                            let base = session.system.clone();
                            if let Some(system) = reply
                                .get("system")
                                .and_then(serde_json::Value::as_str)
                                .filter(|s| !s.trim().is_empty())
                            {
                                session.system = Some(match &base {
                                    Some(b) => format!("{b}\n\n{system}"),
                                    None => system.to_string(),
                                });
                                session.context_marker = None;
                            }
                            run_task_logged(session, task, &mut Vec::new(), false, live_input);
                            if session.system != base {
                                session.system = base;
                                session.context_marker = None;
                                session.refresh_extension_context();
                            }
                        } else {
                            for line in command_reply_text(&reply).lines() {
                                eprintln!(
                                    "  {}{line}{}",
                                    crate::theme::err().dim,
                                    crate::theme::err().reset
                                );
                            }
                        }
                    }
                    Err(e) => eprintln!("Error: {e}"),
                }
                return false;
            }
            // a mistyped registered command gets a did-you-mean instead of
            // being sent to the model; path-looking lines never reach here
            if let Some(suggestion) = suggest_command(text, &session.extensions.command_names()) {
                eprintln!(
                    "{}unknown command {cmd} — did you mean /{suggestion}?{}",
                    crate::theme::err().dim,
                    crate::theme::err().reset
                );
                return false;
            }
            // not a builtin and not an extension command: plain task text
            // (covers path-looking words like "/home/me/shot.jpg see?").
            run_task_logged(session, text, &mut Vec::new(), false, live_input);
            return false;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::threads::tree_depths;
    use crate::term::render::turn_label;

    #[test]
    fn command_replies_print_strings_as_text_and_other_values_as_json() {
        let text = command_reply_text(&serde_json::json!("model   m · 12 tokens\nsession 01"));
        assert_eq!(text, "model   m · 12 tokens\nsession 01");
        assert!(
            !text.contains("\\n"),
            "string replies must not print JSON escapes"
        );
        let json = command_reply_text(&serde_json::json!({"a": 1}));
        assert_eq!(json, "{\n  \"a\": 1\n}");
    }

    #[test]
    fn extension_thinking_action_accepts_levels_and_requests_the_picker() {
        let absent = serde_json::json!({"action": "thinking"});
        assert_eq!(thinking_action_level(&absent), Ok(None));
        let high = serde_json::json!({"action": "thinking", "level": "high"});
        assert_eq!(thinking_action_level(&high), Ok(Some(Some("high".into()))));
        let off = serde_json::json!({"action": "thinking", "level": "off"});
        assert_eq!(thinking_action_level(&off), Ok(Some(None)));
        let invalid = serde_json::json!({"action": "thinking", "level": "extreme"});
        assert!(thinking_action_level(&invalid).is_err());
        let wrong = serde_json::json!({"action": "thinking", "level": 3});
        assert!(thinking_action_level(&wrong).is_err());
    }

    #[test]
    fn banner_rows_collapse_to_counts_and_full_rows_list_everything() {
        // the compact surface: small installs keep names, large ones read
        // as a count with failures named, never a number hiding a break
        assert_eq!(
            compact_surface(&["demo".into(), "probe".into()]),
            "demo, probe"
        );
        let many: Vec<String> = (0..7).map(|i| format!("s{i}")).collect();
        assert_eq!(compact_surface(&many), "7");
        let mut broken = many.clone();
        broken.push("indexer (failed)".into());
        assert_eq!(compact_surface(&broken), "8 · indexer (failed)");
        // the ctrl+o page's row: every name, no cap
        assert_eq!(full_row("skills:", " ", &[]), "");
        assert_eq!(
            full_row("plugins:", "    ", &[("tool (failed)").into()]),
            "plugins:    tool (failed)\n"
        );
        assert_eq!(
            full_row("skills:", " ", &many),
            "skills: s0, s1, s2, s3, s4, s5, s6\n"
        );
    }

    #[test]
    fn help_rows_align_values_and_keep_row_boundaries() {
        assert_eq!(
            wrap_help_rows(
                "commands   /help lists all\nwork:    ~/projects/yak\nplugins:    demo\nskills:    review\nmodel      provider/model\n",
                100
            ),
            "commands   /help lists all\nwork:      ~/projects/yak\nplugins:   demo\nskills:    review\nmodel      provider/model\n"
        );
    }

    #[test]
    fn help_rows_wrap_wide_text_with_hanging_indent_without_losing_names() {
        let value = "academic-paper, nature-reader, 中文技能, final-skill";
        let wrapped = wrap_help_rows(&format!("skills:    {value}\n"), 32);
        let lines: Vec<_> = wrapped.lines().collect();
        assert!(lines.len() > 1);
        assert!(
            lines
                .iter()
                .all(|line| crate::core::render_md::cell_width(line) <= 32)
        );
        assert!(
            lines[1..]
                .iter()
                .all(|line| line.starts_with("           "))
        );
        assert_eq!(
            lines
                .iter()
                .map(|line| &line[11..])
                .collect::<String>()
                .replace(' ', ""),
            value.replace(' ', "")
        );
    }

    #[test]
    fn home_abbreviation_respects_path_boundaries() {
        let Some(home) = crate::core::paths::home_dir() else {
            return;
        };
        let inside = home.join("proj");
        assert!(
            abbrev_home(&inside.display().to_string()).starts_with('~'),
            "a path under home abbreviates"
        );
        // a sibling sharing only the string prefix of home is left alone
        let sibling = format!(
            "{home_s}x{sep}proj",
            home_s = home.display(),
            sep = std::path::MAIN_SEPARATOR
        );
        assert_eq!(abbrev_home(&sibling), sibling);
    }

    #[test]
    fn history_replay_preserves_the_complete_ordered_conversation() {
        use crate::providers::{Msg, ToolCall};
        let answer = format!("**发布完成**\n\n{}", "长回答".repeat(100));
        let mut seed = vec![Msg::user("发布")];
        for i in 0..50 {
            seed.push(Msg::Assistant {
                text: String::new(),
                tool_calls: vec![ToolCall {
                    id: i.to_string(),
                    name: "bash".into(),
                    arguments: serde_json::json!({"command": "echo hello"}),
                }],
                reasoning: None,
                reasoning_meta: None,
                effort: None,
            });
            seed.push(Msg::ToolResult {
                call_id: i.to_string(),
                name: "bash".into(),
                content: "hello".into(),
                error: None,
                attachments: vec![],
            });
        }
        seed.push(Msg::assistant(&answer));
        let entries = history_entries(&seed, &[]);
        assert_eq!(entries.len(), 102);
        assert_eq!(entries[0], HistoryEntry::User("发布".into()));
        for pair in entries[1..101].as_chunks::<2>().0 {
            assert_eq!(
                pair[0],
                HistoryEntry::Action {
                    name: "bash".into(),
                    preview: "echo hello".into()
                }
            );
            assert_eq!(
                pair[1],
                HistoryEntry::Result {
                    summary: "hello".into(),
                    is_error: false
                }
            );
        }
        assert_eq!(entries[101], HistoryEntry::Answer(answer));
        assert!(history_entries(&[], &[]).is_empty());
    }

    #[test]
    fn history_replay_uses_live_previews_and_result_limits() {
        use crate::providers::{Msg, ToolCall, ToolError};
        let tools = super::super::tools::builtin_tools();
        let args = serde_json::json!({"path": "absent.txt", "offset": 8, "limit": 3});
        let output = (0..15)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let seed = vec![
            Msg::Assistant {
                text: "Checking".into(),
                tool_calls: vec![ToolCall {
                    id: "c".into(),
                    name: "read".into(),
                    arguments: args.clone(),
                }],
                reasoning: None,
                reasoning_meta: None,
                effort: None,
            },
            Msg::ToolResult {
                call_id: "c".into(),
                name: "read".into(),
                content: output.clone(),
                error: Some(ToolError::Denied),
                attachments: vec![],
            },
        ];
        let entries = history_entries(&seed, &tools);
        assert_eq!(entries[0], HistoryEntry::Answer("Checking".into()));
        assert_eq!(
            entries[1],
            HistoryEntry::Action {
                name: "read".into(),
                preview: tools
                    .iter()
                    .find(|t| t.name() == "read")
                    .unwrap()
                    .preview(&args)
            }
        );
        assert_eq!(
            entries[2],
            HistoryEntry::Result {
                summary: super::super::summarize(&output),
                is_error: true
            }
        );
    }

    #[test]
    fn history_replay_retains_removed_extension_calls_and_summaries() {
        use crate::providers::{Msg, ToolCall};
        let args = serde_json::json!({"query": "hello"});
        let entries = history_entries(
            &[
                Msg::Summary {
                    text: "earlier context".into(),
                },
                Msg::Assistant {
                    text: String::new(),
                    tool_calls: vec![ToolCall {
                        id: "c".into(),
                        name: "removed".into(),
                        arguments: args.clone(),
                    }],
                    reasoning: None,
                    reasoning_meta: None,
                    effort: None,
                },
            ],
            &[],
        );
        assert_eq!(entries[0], HistoryEntry::Summary("earlier context".into()));
        assert_eq!(
            entries[1],
            HistoryEntry::Action {
                name: "removed".into(),
                preview: super::super::tools::args_preview("removed", &args)
            }
        );
    }

    #[test]
    fn line_start_command_candidates_carry_the_bang() {
        assert!(bang_prefixed("gi"));
        assert!(bang_prefixed(""));
        // after a space or a pipe the word is no longer the line start
        assert!(!bang_prefixed("cat he"));
        assert!(!bang_prefixed("ls | gr"));
    }

    #[test]
    fn shell_scope_detects_command_positions() {
        assert_eq!(shell_word_and_scope("gi"), ("gi", true));
        assert_eq!(shell_word_and_scope("git che"), ("che", false));
        // right after a pipe or separator is a command position again
        assert_eq!(shell_word_and_scope("ls | gr"), ("gr", true));
        assert_eq!(shell_word_and_scope("cd /tmp; mk"), ("mk", true));
        assert_eq!(shell_word_and_scope("cat sr"), ("sr", false));
        // an explicit path is a path even at a command position
        assert_eq!(shell_word_and_scope("./confi"), ("./confi", true));
        assert_eq!(shell_word_and_scope(""), ("", true));
    }

    #[test]
    fn path_files_complete_as_typed_with_dir_slashes() {
        let dir = crate::core::testutil::scratch_dir("tab");
        std::fs::create_dir_all(dir.join("gamma")).unwrap();
        std::fs::write(dir.join("alpha.txt"), "a").unwrap();
        std::fs::write(dir.join(".hid"), "h").unwrap();
        let cwd = dir.display().to_string();
        assert_eq!(path_files("al", &cwd), vec!["alpha.txt".to_string()]);
        assert_eq!(path_files("ga", &cwd), vec!["gamma/".to_string()]);
        assert_eq!(path_files(".h", &cwd), vec![".hid".to_string()]);
        assert_eq!(path_files("alpha.txt", &cwd), vec!["alpha.txt".to_string()]);
        // empty base lists every visible entry (gamma is empty here)
        assert_eq!(path_files("gamma/", &cwd), Vec::<String>::new());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_pasted_path_glued_to_text_still_attaches() {
        let dir = crate::core::testutil::scratch_dir("autoattach");
        let shot = dir.join("shot.png");
        std::fs::write(&shot, [0x89, b'P', b'N', b'G', 0, 0]).unwrap();
        // ctrl+v drops the path in, then the user keeps typing with no space
        let text = format!("{}make-it-this-big", shot.display());
        let mut queue = Vec::new();
        assert_eq!(attach_local_files(&text, &mut queue, false), 1);
        assert_eq!(queue.len(), 1, "the glued path attaches");
        assert_eq!(queue[0].filename.as_deref(), Some("shot.png"));
        // a second mention of the same file is not a second attachment
        let twice = format!("{} and {}", shot.display(), shot.display());
        assert_eq!(attach_local_files(&twice, &mut queue, false), 0);
        assert_eq!(queue.len(), 1);
        // a plain word names no file and attaches nothing
        let mut none = Vec::new();
        assert_eq!(
            attach_local_files("no file here make-it-this-big", &mut none, false),
            0
        );
        assert!(none.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_line_that_opens_with_a_path_is_task_text_not_a_command() {
        assert!(path_like("/home/me/shot.png look"));
        assert!(path_like("/tmp/x"));
        // a path glued to the words typed right after it (ctrl+v then no space)
        assert!(path_like("/tmp/paste-01.jpg怎么"));
        assert!(path_like("/etc/hosts"));
        // command words, including ones with arguments, stay commands
        assert!(!path_like("/help"));
        assert!(!path_like("/model zai/glm-5.3"));
        assert!(!path_like("/skill:foo"));
        assert!(!path_like("plain task text"));
    }

    #[test]
    fn help_lists_plugin_commands_without_duplicating_skills() {
        let skills = vec![crate::agent::ext::SkillMeta {
            name: "review".into(),
            description: "review code".into(),
            model_invocation: true,
        }];
        let commands = vec![
            "login".to_string(),
            "export".to_string(),
            "login".to_string(),
            "skill:review".to_string(),
            "skill:custom".to_string(),
            "help".to_string(),
        ];
        let lines = help_lines(&commands, &skills);
        assert_eq!(lines.iter().filter(|l| l.as_str() == "/login").count(), 1);
        assert!(lines.iter().any(|l| l.as_str() == "/export"));
        // advertised skill commands stay in the described skills block
        assert_eq!(
            lines
                .iter()
                .filter(|l| l.starts_with("/skill:review"))
                .count(),
            1
        );
        // a skill:* command with no skills metadata still gets listed
        assert_eq!(
            lines
                .iter()
                .filter(|l| l.as_str() == "/skill:custom")
                .count(),
            1
        );
        assert!(lines.iter().any(|l| l.contains("review code")));
        // a plugin advertising a built-in name adds no plugin row for it
        assert!(!lines.iter().any(|l| l.as_str() == "/help"));
    }

    #[test]
    fn expanded_help_omits_removed_thinking_command() {
        assert!(!HELP_COMMANDS_LINE.contains("/thinking"));
        for kept in ["/model", "/resume", "/tree", "/clear", "/reload", "/exit"] {
            assert!(HELP_COMMANDS_LINE.contains(kept), "{kept} should be listed");
        }
    }

    #[test]
    fn near_slash_commands_suggest_registered_command_but_paths_stay_task_text() {
        let commands = vec!["login".to_string(), "export".to_string()];
        assert_eq!(
            suggest_command("/modle", &commands).as_deref(),
            Some("model")
        );
        assert_eq!(suggest_command("/hepl", &commands).as_deref(), Some("help"));
        assert_eq!(
            suggest_command("/modl", &commands).as_deref(),
            Some("model")
        );
        assert_eq!(
            suggest_command("/resum", &commands).as_deref(),
            Some("resume")
        );
        assert_eq!(
            suggest_command("/logni", &commands).as_deref(),
            Some("login")
        );
        assert_eq!(
            suggest_command("/exprot", &commands).as_deref(),
            Some("export")
        );
        // exact and far-away commands are not near misses
        assert_eq!(suggest_command("/model", &commands), None);
        assert_eq!(suggest_command("/frobnicate", &commands), None);
        // path lines remain task text, with or without a trailing argument
        assert_eq!(suggest_command("/home/me/shot.png look", &commands), None);
        assert_eq!(suggest_command("/tmp/x", &commands), None);
        assert_eq!(suggest_command("/tmp", &commands), None);
        assert_eq!(suggest_command("/", &commands), None);
        // a very long unknown token is skipped by length before any matrix
        let long = format!("/{}", "a".repeat(4096));
        assert_eq!(suggest_command(&long, &commands), None);
    }

    #[test]
    fn slash_commands_are_the_pruned_set() {
        let names: Vec<&str> = SLASH_COMMANDS
            .iter()
            .map(|c| c.strip_prefix('/').unwrap())
            .collect();
        for gone in [
            "memory", "init", "settings", "tools", "ask", "quit", "mcp", "skills", "name",
            "thinking", "compact",
        ] {
            assert!(!names.contains(&gone), "{gone} should be gone");
        }
        for kept in ["model", "resume", "clear", "reload", "tree", "help", "exit"] {
            assert!(names.contains(&kept), "{kept} should be listed");
        }
    }

    #[test]
    fn slash_highlight_matches_registered_commands_only() {
        // the editor's echo bolds only what actually dispatches as a
        // command; a `/`-prefixed path is ordinary task text
        let names = ["clear".to_string(), "export".to_string()];
        assert!(slash_command_line("/clear", &names));
        assert!(slash_command_line("/c", &names));
        assert!(slash_command_line("/export /tmp/a.md", &names));
        assert!(slash_command_line("/", &names));
        assert!(slash_command_line("!ls", &names));
        assert!(!slash_command_line("!", &names));
        assert!(!slash_command_line("/home/you/paste.png", &names));
        assert!(!slash_command_line("/no-such-cmd", &names));
        assert!(!slash_command_line("/x /", &names));
        assert!(!slash_command_line("task", &names));
    }

    #[test]
    fn command_split_treats_any_whitespace_as_a_separator() {
        assert_eq!(split_command("/help"), ("/help", "", false));
        assert_eq!(split_command("/help\tignored"), ("/help", "ignored", true));
        assert_eq!(split_command("/model\nhigh"), ("/model", "high", true));
        assert_eq!(split_command("/resume\t01abc"), ("/resume", "01abc", true));
        assert_eq!(
            split_command("/export\t/tmp/a b.md  "),
            ("/export", "/tmp/a b.md", true)
        );
        assert_eq!(split_command("/help   "), ("/help", "", true));
    }

    #[test]
    fn slash_highlight_accepts_whitespace_separators_and_keeps_paths_plain() {
        let names = ["clear".to_string(), "export".to_string()];
        assert!(slash_command_line("/export\t/tmp/a.md", &names));
        assert!(slash_command_line("/export\n/tmp/a.md", &names));
        assert!(slash_command_line("/cle\targ", &names));
        assert!(!slash_command_line("/ \t", &names));
        assert!(!slash_command_line("/no-such-cmd\targ", &names));
        assert!(!slash_command_line("/home/you/paste.png\tlook", &names));
    }

    #[test]
    fn tree_rows_name_a_rounds_action_not_a_blank() {
        use crate::core::threads::StoredTurn;
        use crate::providers::{Msg, ToolCall};
        let call = |name: &str, arguments: serde_json::Value| ToolCall {
            id: "c1".into(),
            name: name.into(),
            arguments,
        };
        let stored = |prompt: &str, response: &str, messages: Vec<Msg>| StoredTurn {
            v: 0,
            id: "t".into(),
            parent: None,
            ts: "2026-09-24T11:14:07".into(),
            mode: "agent".into(),
            model: "m".into(),
            cwd: None,
            system: None,
            prompt: prompt.into(),
            response: response.into(),
            reasoning: None,
            usage: None,
            duration_ms: None,
            options: Vec::new(),
            messages,
        };
        // a tool round reads as the actions it ran, joined
        let tool_round = stored(
            "",
            "",
            vec![Msg::Assistant {
                text: String::new(),
                tool_calls: vec![
                    call("read", serde_json::json!({"path": "R/cli.R"})),
                    call("webfetch", serde_json::json!({"url": "https://x.dev"})),
                ],
                reasoning: None,
                reasoning_meta: None,
                effort: None,
            }],
        );
        assert_eq!(turn_label(&tool_round), "read R/cli.R · webfetch");
        // a user round shows the text, a plain answer its first line
        assert_eq!(
            turn_label(&stored("read cli.R", "", Vec::new())),
            "read cli.R"
        );
        assert_eq!(turn_label(&stored("", "all done", Vec::new())), "all done");
        // nothing to say stays the placeholder, not an empty quote
        assert_eq!(turn_label(&stored("", "", Vec::new())), "--");
    }

    /// The tree view indents a branch one level under its parent and
    /// marks only the active branch: the abandoned sibling sits unmarked
    /// at the same depth as the work that replaced it.
    #[test]
    fn tree_rows_indent_and_mark_the_active_branch() {
        use crate::core::threads::StoredTurn;
        use crate::providers::Msg;
        let turn = |id: &str, parent: Option<String>| StoredTurn {
            v: 0,
            id: id.into(),
            parent,
            ts: "2026-09-24T11:14:07".into(),
            mode: "agent".into(),
            model: "m".into(),
            cwd: None,
            system: None,
            prompt: id.into(),
            response: String::new(),
            reasoning: None,
            usage: None,
            duration_ms: None,
            options: Vec::new(),
            messages: vec![Msg::User {
                text: id.into(),
                attachments: Vec::new(),
            }],
        };
        // root, continuation, abandoned tip; then a branch off the root
        let turns = vec![
            turn("a", None),
            turn("b", None),
            turn("c", None),
            turn("d", Some("a".into())),
        ];
        assert_eq!(tree_depths(&turns), vec![0, 0, 0, 1]);
        // the active chain ends at the branch
        let chain = crate::core::threads::chain_indices(&turns, 3).unwrap();
        assert_eq!(chain, vec![0, 3]);
        let rows = tree_rows(&turns, &chain);
        assert_eq!(rows.len(), 4, "every turn of the file gets a row");
        assert!(
            rows[0].starts_with("* "),
            "the root is on the chain: {}",
            rows[0]
        );
        assert!(rows[1].starts_with("  "), "the sibling is off the chain");
        assert!(
            rows[3].starts_with("*   "),
            "the branch is marked and indented"
        );
        // a bad edge renders at the top level rather than failing the view
        let depths = tree_depths(&[turn("a", None), turn("e", Some("ghost".into()))]);
        assert_eq!(depths[1], 0, "a dangling edge sits at the top");
    }

    #[test]
    fn tree_jump_event_names_what_is_dropped() {
        use crate::providers::Msg;
        let turn = |id: &str| StoredTurn {
            v: 0,
            id: id.into(),
            parent: None,
            ts: "2026-09-24T11:14:07".into(),
            mode: "agent".into(),
            model: "m".into(),
            cwd: None,
            system: None,
            prompt: "p".into(),
            response: String::new(),
            reasoning: None,
            usage: None,
            duration_ms: None,
            options: Vec::new(),
            messages: vec![Msg::User {
                text: "p".into(),
                attachments: Vec::new(),
            }],
        };
        let turns = vec![turn("a"), turn("b"), turn("c"), turn("d")];
        let chain: Vec<usize> = (0..4).collect();
        let p = tree_event_params("thread-1", &turns, &chain, &chain[..2]);
        assert_eq!(p["thread"], "thread-1");
        assert_eq!(p["kept_turns"], 2);
        assert_eq!(p["dropped_turns"], 2);
        assert_eq!(p["dropped_ids"], serde_json::json!(["c", "d"]));
        // jumping to the last turn leaves nothing inactive, but the event
        // still fires: the extension learns the jump happened and that no
        // work is undone
        let none = tree_event_params("thread-1", &turns, &chain, &chain);
        assert_eq!(none["dropped_ids"], serde_json::json!([]));
        // landing on a sibling branch keeps only the shared prefix; the
        // old tip counts as dropped even though it stays in the file
        let sibling = vec![0, 1, 3];
        let crossed = tree_event_params("thread-1", &turns, &chain, &sibling);
        assert_eq!(crossed["dropped_ids"], serde_json::json!(["c"]));
    }
}
