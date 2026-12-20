use super::*;

/// The transport frame envelope revision the host stamps on every request
/// (`"v": 1`). This is not a capability a plugin declares: replies carry
/// only the request id, and this constant stays fixed while protocol
/// generations are negotiated through `protocol_version`. Keep the two
/// apart so a frame-shape check can never be mistaken for a version claim.
pub(super) const FRAME_VERSION: u64 = 1;

/// Protocol generations a plugin may declare, through its sidecar
/// `protocol_version` or its `initialize` reply's `protocol_version`. An
/// absent declaration is the legacy shape (pre-negotiation) and stays
/// accepted; a present one must name a generation in this list.
pub(super) const SUPPORTED_PROTOCOL_VERSIONS: &[u32] = &[1];

/// Every version-negotiation failure starts with this marker. The host
/// treats a stored marker as terminal for the session: replaying the
/// handshake could repeat an extension's initialize side effects, and
/// `/reload` (a fresh `Ext`) is the deliberate way to retry.
pub(super) const PROTOCOL_ERROR_PREFIX: &str = "extension protocol version: ";

pub(super) fn is_terminal_protocol_error(reason: &str) -> bool {
    reason.starts_with(PROTOCOL_ERROR_PREFIX)
}

/// Validate one explicitly declared protocol generation. Both declaration
/// sites (the sidecar and the `initialize` result) share this rule:
/// - absent = `Ok(None)`: legacy plugins predating negotiation keep working;
/// - present but not a positive JSON integer (zero, negative, float, string,
///   boolean, null, out of range) = Err;
/// - positive but not in [`SUPPORTED_PROTOCOL_VERSIONS`] = Err; it is never
///   defaulted to 1.
pub(super) fn declared_protocol_version(value: &Value) -> Result<Option<u32>, String> {
    let Some(raw) = value.get("protocol_version") else {
        return Ok(None);
    };
    let Some(version) = raw
        .as_u64()
        .filter(|version| *version > 0)
        .and_then(|version| u32::try_from(version).ok())
    else {
        return Err(format!(
            "{PROTOCOL_ERROR_PREFIX}\"protocol_version\" must be a positive integer"
        ));
    };
    if !SUPPORTED_PROTOCOL_VERSIONS.contains(&version) {
        let supported = SUPPORTED_PROTOCOL_VERSIONS
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        return Err(format!(
            "{PROTOCOL_ERROR_PREFIX}unsupported protocol_version {version} (this yak supports {supported})"
        ));
    }
    Ok(Some(version))
}

/// Validate the `initialize` reply's declared protocol generation. The
/// sidecar was already checked at discovery by the same rule; this closes
/// the other declaration site, so a plugin that declares only at handshake
/// is held to it too.
pub(super) fn validate_initialize_protocol(result: &Value) -> Result<Option<u32>, String> {
    declared_protocol_version(result)
}

/// Outer frame envelope check, deliberately separate from protocol
/// negotiation. Replies from a legacy plugin carry no `v`; a present `v`
/// must be the transport revision the host writes. This never reads
/// `protocol_version`.
pub(super) fn frame_version_ok(frame: &Value) -> bool {
    match frame.get("v") {
        None => true,
        Some(v) => v.as_u64() == Some(FRAME_VERSION),
    }
}

/// Writer sentinel: every host frame is JSON plus a newline, so an empty
/// string cannot collide. It tells the writer thread to close the child's
/// stdin, which delivers EOF to a plugin that only exits on end of input.
pub(super) const CLOSE_STDIN: &str = "";

pub(super) fn writer_loop(mut stdin: ChildStdin, rx: Receiver<String>) {
    while let Ok(line) = rx.recv() {
        if line == CLOSE_STDIN {
            break;
        }
        if stdin.write_all(line.as_bytes()).is_err() {
            return;
        }
        let _ = stdin.flush();
    }
    // `stdin` drops here: the pipe closes and the child reads EOF
}

/// Read reply lines, correlate by id, dim non-matching lines into the tail.
/// Decode a newline-delimited reader line by line, lossily: one byte that is
/// not valid UTF-8 must not end the stream. A legacy-codepage byte on stderr
/// (a Windows console writing cp1252) would otherwise cost every later
/// diagnostic, and a garbled line on stdout would cost the replies with it.
const MAX_FRAME_BYTES: usize = 1024 * 1024;
const OVERSIZED_FRAME: &str = "[oversized extension frame discarded]";

pub(super) fn lossy_lines<'a>(
    reader: &'a mut impl BufRead,
    buf: &'a mut Vec<u8>,
) -> impl Iterator<Item = String> + 'a {
    std::iter::from_fn(move || {
        buf.clear();
        let mut oversized = false;
        loop {
            let available = reader.fill_buf().ok()?;
            if available.is_empty() {
                return if buf.is_empty() && !oversized {
                    None
                } else {
                    Some(if oversized {
                        OVERSIZED_FRAME.to_string()
                    } else {
                        String::from_utf8_lossy(buf).into_owned()
                    })
                };
            }
            let newline = available.iter().position(|b| *b == b'\n');
            let take = newline.map_or(available.len(), |i| i + 1);
            if !oversized {
                let room = MAX_FRAME_BYTES.saturating_sub(buf.len());
                buf.extend_from_slice(&available[..take.min(room)]);
                if take > room {
                    oversized = true;
                }
            }
            reader.consume(take);
            if newline.is_some() {
                if oversized {
                    return Some(OVERSIZED_FRAME.to_string());
                }
                while matches!(buf.last(), Some(b'\n' | b'\r')) {
                    buf.pop();
                }
                return Some(String::from_utf8_lossy(buf).into_owned());
            }
        }
    })
}

#[allow(clippy::too_many_arguments)] // one per channel the loop serves
pub(super) fn reader_loop(
    stdout: impl std::io::Read,
    pending: &PendingMap,
    dead: &AtomicBool,
    tail: &Mutex<VecDeque<String>>,
    lanes: &Mutex<VecDeque<(String, String)>>,
    model: &super::ModelCell,
    model_allowed: bool,
    writer: &std::sync::mpsc::Sender<String>,
) {
    let mut reader = BufReader::new(stdout);
    let mut buf = Vec::new();
    let mut oversized = false;
    for line in lossy_lines(&mut reader, &mut buf) {
        if line == OVERSIZED_FRAME {
            // An oversized reply may belong to an in-flight tool. Reject the
            // connection instead of waiting out its timeout or running it twice.
            oversized = true;
            break;
        }
        let Ok(mut value) = serde_json::from_str::<Value>(&line) else {
            let mut t = crate::core::sync::lock(tail);
            if t.len() >= TAIL_LINES {
                t.pop_front();
            }
            t.push_back(line);
            continue;
        };
        // a typed frame FROM the child is the child asking the host for
        // something (host request frames never come back on this pipe); lane
        // chrome is typed and id-less and keeps its dedicated path below.
        // Everything else with an id is a reply to a host request.
        let kind = value
            .get("type")
            .and_then(Value::as_str)
            .map(str::to_string);
        if let Some(kind) = kind.as_deref()
            && kind != "lane"
        {
            // A child-originated typed frame is part of the wire envelope,
            // not a protocol declaration: a present `v` must be the
            // transport revision the host writes. An absent one stays the
            // legacy shape (replies never carried it).
            if !frame_version_ok(&value) {
                // An id-bearing model_request has a requester waiting for a
                // reply: answer it explicitly instead of leaving that lane
                // parked until the plugin's own timeout. An id-less frame
                // cannot be correlated to a waiter, so it keeps the ordinary
                // diagnostics-tail noise semantics below.
                if kind == "model_request"
                    && let Some(id) = value.get("id")
                {
                    let reply = json!({
                        "id": id,
                        "error": format!(
                            "unsupported model_request frame version; this host writes v {FRAME_VERSION}"
                        )
                    });
                    let _ = writer.send(format!("{reply}\n"));
                }
                if kind == "provider_event"
                    && let Some(id) = value.get("id").and_then(Value::as_u64)
                    && let Some(tx) = crate::core::sync::lock(pending).remove(&id)
                {
                    let _ = tx.send(super::Wait::Reply(Err(format!(
                        "unsupported provider_event frame version; this host writes v {FRAME_VERSION}"
                    ))));
                }
                let mut t = crate::core::sync::lock(tail);
                if t.len() >= TAIL_LINES {
                    t.pop_front();
                }
                t.push_back(line);
                continue;
            }
            if kind == "model_request" {
                let empty = Value::Null;
                let id = value.get("id").unwrap_or(&empty);
                let params = value.get("params").unwrap_or(&empty);
                super::handle_model_request(model, model_allowed, id, params, writer);
            } else if kind == "provider_event" {
                let Some(id) = value.get("id").and_then(Value::as_u64) else {
                    let mut t = crate::core::sync::lock(tail);
                    if t.len() >= TAIL_LINES {
                        t.pop_front();
                    }
                    t.push_back(line);
                    continue;
                };
                let event = value
                    .as_object_mut()
                    .and_then(|object| object.remove("event"));
                let Some(event) = event.filter(|event| event.is_object()) else {
                    let sender = crate::core::sync::lock(pending).remove(&id);
                    if let Some(tx) = sender {
                        let _ = tx.send(super::Wait::Reply(Err(
                            "provider_event frame needs an \"event\" object".to_string(),
                        )));
                    }
                    continue;
                };
                let sender = crate::core::sync::lock(pending).get(&id).cloned();
                if let Some(tx) = sender {
                    let _ = tx.send(super::Wait::Event(event));
                } else {
                    let mut t = crate::core::sync::lock(tail);
                    if t.len() >= TAIL_LINES {
                        t.pop_front();
                    }
                    t.push_back(line);
                }
            } else if value.get("id").is_none() {
                let mut t = crate::core::sync::lock(tail);
                if t.len() >= TAIL_LINES {
                    t.pop_front();
                }
                t.push_back(line);
            }
            continue;
        }
        let Some(id) = value.get("id").and_then(Value::as_u64) else {
            // an id-less but well-formed frame: a lane status update an
            // extension streams while a call is in flight (see the subagent
            // example). Anything else is protocol noise → the tail.
            if value.get("type").and_then(Value::as_str) == Some("lane") && frame_version_ok(&value)
            {
                let (Some(lane), Some(text)) = (
                    value.get("lane").and_then(Value::as_str),
                    value.get("text").and_then(Value::as_str),
                ) else {
                    let mut t = crate::core::sync::lock(tail);
                    if t.len() >= TAIL_LINES {
                        t.pop_front();
                    }
                    t.push_back(line);
                    continue;
                };
                let mut q = crate::core::sync::lock(lanes);
                if q.len() >= PROGRESS_LINES {
                    q.pop_front();
                }
                q.push_back((lane.to_string(), text.to_string()));
            } else {
                let mut t = crate::core::sync::lock(tail);
                if t.len() >= TAIL_LINES {
                    t.pop_front();
                }
                t.push_back(line);
            }
            continue;
        };
        let sender = crate::core::sync::lock(pending).remove(&id);
        if !frame_version_ok(&value) {
            if let Some(tx) = sender {
                let _ = tx.send(super::Wait::Reply(Err(format!(
                    "extension reply used frame version {:?}; this host writes v {FRAME_VERSION}",
                    value.get("v")
                ))));
            }
            continue;
        }
        if let Some(tx) = sender {
            if value.get("error").is_some() {
                let _ = tx.send(super::Wait::Reply(Err(value["error"]
                    .as_str()
                    .unwrap_or("extension error")
                    .to_string())));
            } else {
                let _ = tx.send(super::Wait::Reply(Ok(value)));
            }
        }
    }
    // the process is gone: fail everything still waiting (the pending map
    // holds a sender clone, so waiters alone would never see a disconnect).
    // Marking dead under the same mutex as registration closes the window
    // where a new waiter inserts after the EOF drain missed it.
    let mut pending = crate::core::sync::lock(pending);
    dead.store(true, Ordering::Relaxed);
    for (_, tx) in pending.drain() {
        let _ = tx.send(super::Wait::Reply(Err(if oversized {
            "extension stdout frame exceeded 1 MiB".to_string()
        } else {
            "extension closed its stdout".to_string()
        })));
    }
}
