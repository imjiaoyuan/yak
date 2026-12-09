//! Attachment budgeting at compaction: pixels age out of the context
//! prefix on two axes — a small window of recent user turns and a byte
//! ceiling — so screenshots cannot consume the request budget.

use crate::providers::Msg;

/// How many of the newest user turns keep their pixels on a replay. Every
/// image in the request is billed on every request, so a thread that once
/// carried screenshots would keep paying for them; older turns keep their
/// provenance and the adapters render the dropped payload as a note.
/// A second, parallel cap ages attachments out of the context prefix at
/// compaction time: `compact::KEEP_ATTACHMENT_MESSAGES` (per message, not
/// per user turn) — the two are separate budgets and stay in step only
/// by deliberate change, not by accident.
const IMAGE_TURNS_KEPT: usize = 2;
/// A recent turn can still contain a single huge screenshot. Keep a byte
/// ceiling as well as the turn window so one attachment cannot consume the
/// whole request budget.
const IMAGE_BYTES_KEPT: usize = 8 * 1024 * 1024;

/// Drop the pixels from images older than the newest `IMAGE_TURNS_KEPT` user
/// turns — from tool results too, since a screenshot can enter as a `read`
/// result and belongs to the turn it ran in.
pub(crate) fn budget_images(msgs: &mut [Msg]) {
    let start = image_window_start(msgs).unwrap_or(0);
    for m in &mut msgs[..start] {
        drop_images(m);
    }
    let mut remaining = IMAGE_BYTES_KEPT;
    for m in msgs[start..].iter_mut().rev() {
        let attachments = match m {
            Msg::User { attachments, .. } | Msg::ToolResult { attachments, .. } => attachments,
            _ => continue,
        };
        for attachment in attachments.iter_mut().rev().filter(|a| a.is_image()) {
            let bytes = attachment.base64_data.len().saturating_mul(3) / 4;
            if bytes > remaining {
                attachment.base64_data.clear();
            } else {
                remaining -= bytes;
            }
        }
    }
}

/// Where the kept image window starts: the index of the `IMAGE_TURNS_KEPT`-th
/// newest user turn. The window is anchored to turns, not to image-carrying
/// turns — a lone screenshot must age out as the conversation moves on, or a
/// thread that ever carried one pays for it forever. `None` when the history
/// holds fewer user turns than the cap, so nothing is taken away.
pub(super) fn image_window_start(msgs: &[Msg]) -> Option<usize> {
    // walk from the end; the cap-th newest user turn is where the window
    // opens, and fewer than `IMAGE_TURNS_KEPT` user turns keeps everything.
    // saturating, not `left -= 1`: a cap of 0 must mean "drop everything
    // from the first user turn", not a usize underflow wrapping huge
    let mut left = IMAGE_TURNS_KEPT;
    for (i, m) in msgs.iter().enumerate().rev() {
        if matches!(m, Msg::User { .. }) {
            left = left.saturating_sub(1);
            if left == 0 {
                return Some(i);
            }
        }
    }
    None
}

/// Leave an attachment's provenance and take only its pixels.
fn drop_images(m: &mut Msg) {
    let attachments = match m {
        Msg::User { attachments, .. } => attachments,
        Msg::ToolResult { attachments, .. } => attachments,
        _ => return,
    };
    for a in attachments.iter_mut().filter(|a| a.is_image()) {
        a.base64_data.clear();
    }
}
