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
/// result and belongs to the turn it ran in. Returns whether any pixels were
/// dropped.
pub(crate) fn budget_images(msgs: &mut [Msg]) -> bool {
    let mut changed = false;
    let mut turns_left = IMAGE_TURNS_KEPT;
    let mut remaining = IMAGE_BYTES_KEPT;
    for msg in msgs.iter_mut().rev() {
        let keep_pixels = turns_left > 0;
        let is_user = matches!(msg, Msg::User { .. });
        let attachments = match msg {
            Msg::User { attachments, .. } | Msg::ToolResult { attachments, .. } => {
                Some(attachments)
            }
            _ => None,
        };
        if let Some(attachments) = attachments {
            if keep_pixels {
                for attachment in attachments.iter_mut().rev() {
                    if attachment.base64_data.is_empty() || !attachment.is_image() {
                        continue;
                    }
                    let bytes = attachment.base64_data.len().saturating_mul(3) / 4;
                    if bytes > remaining {
                        attachment.base64_data.clear();
                        changed = true;
                    } else {
                        remaining -= bytes;
                    }
                }
            } else {
                for attachment in attachments.iter_mut() {
                    if attachment.base64_data.is_empty() || !attachment.is_image() {
                        continue;
                    }
                    attachment.base64_data.clear();
                    changed = true;
                }
            }
        }
        if is_user && turns_left > 0 {
            turns_left -= 1;
        }
    }
    changed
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

#[cfg(test)]
mod tests {
    use super::*;

    fn image_turn(text: &str) -> Msg {
        Msg::User {
            text: text.into(),
            attachments: vec![crate::core::attachments::from_bytes(
                Some("image/png"),
                vec![1, 2, 3],
            )],
        }
    }

    #[test]
    fn budget_reports_its_change_once_and_clears_old_turns() {
        let mut msgs = vec![
            image_turn("one"),
            Msg::assistant("ok"),
            image_turn("two"),
            image_turn("three"),
        ];
        assert!(budget_images(&mut msgs));
        assert!(!budget_images(&mut msgs), "second pass is a no-op");
        match &msgs[0] {
            Msg::User { attachments, .. } => assert!(attachments[0].base64_data.is_empty()),
            _ => unreachable!(),
        }
    }

    #[test]
    fn byte_budget_drops_over_cap_images_in_the_kept_window() {
        let payload = vec![0u8; IMAGE_BYTES_KEPT];
        let big = Msg::User {
            text: "new".into(),
            attachments: vec![crate::core::attachments::from_bytes(
                Some("image/png"),
                payload,
            )],
        };
        let mut msgs = vec![image_turn("old"), big, image_turn("newer")];
        assert!(budget_images(&mut msgs));
        match &msgs[1] {
            Msg::User { attachments, .. } => {
                assert!(
                    attachments[0].base64_data.is_empty(),
                    "over the kept byte cap"
                )
            }
            _ => unreachable!(),
        }
        match &msgs[2] {
            Msg::User { attachments, .. } => {
                assert!(
                    !attachments[0].base64_data.is_empty(),
                    "newest image survives"
                )
            }
            _ => unreachable!(),
        }
    }
}
