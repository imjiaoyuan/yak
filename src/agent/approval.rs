//! Tool approval is a plugin surface now (the `approval` example's
//! fail-closed `tool_call` gate decides allow/deny/ask); the core keeps only
//! the ask UI and the tool-tier classification the read-only parallel batch
//! needs.

use std::io::Write;

use crate::agent::{ApprovalRequest, ApprovalResponse};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tier {
    /// read-only filesystem access
    Read,
    /// mutates the workspace but runs no arbitrary code
    Write,
    /// shells out or spawns processes
    Exec,
}

impl Tier {
    /// An extension may declare a tool's tier (its `initialize` reply or a
    /// manifest `tier:` field). This is a trust decision made by whoever
    /// installed the extension: a tool claiming `read` joins the read-only
    /// parallel batch, so only lower the tier for tools you would let run anyway.
    pub fn parse(s: &str) -> Option<Tier> {
        match s.trim().to_ascii_lowercase().as_str() {
            "read" | "readonly" | "read-only" => Some(Tier::Read),
            "write" => Some(Tier::Write),
            "exec" | "execute" => Some(Tier::Exec),
            _ => None,
        }
    }
}

/// y/N/a prompt on the terminal. Fails closed (Deny) when no interactive
/// terminal is available.
pub fn prompt_approval(req: &ApprovalRequest) -> ApprovalResponse {
    let verb = crate::agent::tools::display_verb(req.tool);
    // the same activity line the tool log prints (bold $, command in green)
    crate::agent::tools::print_action_line(verb, req.preview, req.diff);
    if !req.reason.is_empty() {
        let p = crate::theme::err();
        if let Some(pattern) = req.pattern {
            // the matched ask-list pattern is the thing to read: bold on red
            eprintln!(
                "{}  gate hit:{} {}{}{pattern}{}{} — asks every time; a spares it for the session{}",
                p.dim, p.reset, p.bold, p.red, p.reset, p.dim, p.reset
            );
        } else {
            eprintln!("{}  {}{}", p.dim, req.reason, p.reset);
        }
    }
    use crate::term::lineedit::{ApprovalKey, read_approval_key};
    eprint!(
        "  {}{}Allow?{} {}[Y/n/a]{} ",
        crate::theme::err().bold,
        crate::theme::err().cyan,
        crate::theme::err().reset,
        crate::theme::err().bold,
        crate::theme::err().reset
    );
    let _ = std::io::stderr().flush();
    match read_approval_key() {
        Some(ApprovalKey::Yes) => ApprovalResponse::Allow,
        Some(ApprovalKey::Always) => ApprovalResponse::AllowSession,
        // n, ctrl-c, ctrl-d, esc → deny; the tool result carries the reason
        Some(_) => ApprovalResponse::Deny,
        // no raw terminal: fail closed with a hint
        None => {
            if let Some(pattern) = req.pattern {
                eprintln!(
                    "Error: '{pattern}' is gated but no terminal is available to \
                     approve it. Approve interactively, or adjust the approval gate's rules."
                );
            } else {
                eprintln!(
                    "Error: approval needed for '{tool}' but no terminal is available. \
                     Allow it in the approval gate's rules.",
                    tool = req.tool,
                );
            }
            ApprovalResponse::Deny
        }
    }
}
