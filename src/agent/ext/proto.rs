use super::*;
use std::sync::Condvar;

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

/// Serialize one host-built frame as a newline-terminated JSON line. Every
/// outbound frame goes through this helper so no reply can omit the delimiter
/// the line protocol depends on.
pub(super) fn frame_line(frame: &Value) -> String {
    let mut line = serde_json::to_string(frame).expect("host-built frame serializes");
    line.push('\n');
    line
}

/// Writer sentinel: every host frame is JSON plus a newline, so an empty
/// string cannot collide. It tells the writer thread to close the child's
/// stdin, which delivers EOF to a plugin that only exits on end of input.
pub(super) const CLOSE_STDIN: &str = "";

/// Outbound frame and queue ceilings. A single frame may use the same 32 MiB
/// ceiling as a provider request body, so legitimate large tool arguments are
/// not silently cut; the queue is bounded by frames and bytes, with a small
/// reserved headroom so an interrupt or shutdown frame can still be queued
/// when ordinary traffic has filled the pipe.
pub(super) const MAX_OUTBOUND_FRAME_BYTES: usize = 32 * 1024 * 1024;
pub(super) const MAX_OUTBOUND_FRAMES: usize = 64;
pub(super) const MAX_OUTBOUND_BYTES: usize = 64 * 1024 * 1024;
const CONTROL_RESERVE_FRAMES: usize = 8;
const CONTROL_RESERVE_BYTES: usize = 1024 * 1024;
/// Per-request provider-event queue bound. Overflow fails that request loudly
/// instead of blocking the reader or growing memory without bound.
pub(super) const MAX_PENDING_FRAMES: usize = 128;

struct OutboundInner {
    state: Mutex<OutboundState>,
    ready: Condvar,
}

struct OutboundState {
    queue: VecDeque<String>,
    bytes: usize,
    closed: bool,
    fatal: Option<String>,
}

/// Bounded host-to-child writer queue. Producers never block the reader or a
/// request waiter: a full queue returns a loud error, and control frames may
/// use the reserved headroom. The writer thread is the only consumer.
#[derive(Clone)]
pub(super) struct Outbound {
    inner: Arc<OutboundInner>,
}

impl Outbound {
    pub(super) fn new() -> Self {
        Outbound {
            inner: Arc::new(OutboundInner {
                state: Mutex::new(OutboundState {
                    queue: VecDeque::new(),
                    bytes: 0,
                    closed: false,
                    fatal: None,
                }),
                ready: Condvar::new(),
            }),
        }
    }

    pub(super) fn push(&self, line: String) -> Result<(), String> {
        self.push_limited(line, false)
    }

    pub(super) fn push_control(&self, line: String) -> Result<(), String> {
        self.push_limited(line, true)
    }

    fn push_limited(&self, line: String, control: bool) -> Result<(), String> {
        let payload = line.strip_suffix('\n').unwrap_or(&line);
        if payload.len() > MAX_OUTBOUND_FRAME_BYTES {
            return Err(format!(
                "outbound extension frame of {} bytes exceeds the {} byte limit",
                payload.len(),
                MAX_OUTBOUND_FRAME_BYTES
            ));
        }
        let mut state = crate::core::sync::lock(&self.inner.state);
        if let Some(fatal) = &state.fatal {
            return Err(fatal.clone());
        }
        if state.closed {
            return Err("extension pipe closed".to_string());
        }
        let (max_frames, max_bytes) = if control {
            (MAX_OUTBOUND_FRAMES, MAX_OUTBOUND_BYTES)
        } else {
            (
                MAX_OUTBOUND_FRAMES - CONTROL_RESERVE_FRAMES,
                MAX_OUTBOUND_BYTES - CONTROL_RESERVE_BYTES,
            )
        };
        if state.queue.len() >= max_frames || state.bytes + line.len() > max_bytes {
            return Err(format!(
                "outbound extension queue exceeded ({} frames, {} bytes); the extension is not reading stdin",
                state.queue.len(),
                state.bytes
            ));
        }
        state.bytes += line.len();
        state.queue.push_back(line);
        self.inner.ready.notify_one();
        Ok(())
    }

    pub(super) fn pop(&self) -> Option<String> {
        let mut state = crate::core::sync::lock(&self.inner.state);
        loop {
            if let Some(line) = state.queue.pop_front() {
                state.bytes -= line.len();
                return Some(line);
            }
            if state.closed {
                return None;
            }
            state = self
                .inner
                .ready
                .wait(state)
                .unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Last-resort failure: record a loud reason for every waiter, clear the
    /// queued frames so nothing else dispatches after the break, and wake the
    /// writer so it exits.
    pub(super) fn fail(&self, reason: String) {
        let mut state = crate::core::sync::lock(&self.inner.state);
        if state.fatal.is_none() {
            state.fatal = Some(reason);
        }
        state.closed = true;
        state.queue.clear();
        state.bytes = 0;
        self.inner.ready.notify_all();
    }

    pub(super) fn fatal(&self) -> Option<String> {
        crate::core::sync::lock(&self.inner.state).fatal.clone()
    }

    pub(super) fn is_closed(&self) -> bool {
        crate::core::sync::lock(&self.inner.state).closed
    }

    pub(super) fn close(&self) {
        let mut state = crate::core::sync::lock(&self.inner.state);
        state.closed = true;
        // a fatal close must release queued frames and never dispatch them;
        // graceful shutdown uses the CLOSE_STDIN sentinel, not close()
        state.queue.clear();
        state.bytes = 0;
        self.inner.ready.notify_all();
    }
}

pub(super) fn writer_loop(mut stdin: ChildStdin, outbound: Outbound) {
    while let Some(line) = outbound.pop() {
        if line == CLOSE_STDIN {
            break;
        }
        if stdin.write_all(line.as_bytes()).is_err() {
            outbound.close();
            return;
        }
        let _ = stdin.flush();
    }
    outbound.close();
    // `stdin` drops here: the pipe closes and the child reads EOF
}

/// Read reply lines, correlate by id, dim non-matching lines into the tail.
/// Decode a newline-delimited reader line by line, lossily: one byte that is
/// not valid UTF-8 must not end the stream. A legacy-codepage byte on stderr
/// (a Windows console writing cp1252) would otherwise cost every later
/// diagnostic, and a garbled line on stdout would cost the replies with it.
const MAX_FRAME_BYTES: usize = 1024 * 1024;
pub(super) const OVERSIZED_FRAME: &str = "[oversized extension frame discarded]";

pub(super) fn lossy_lines<'a>(
    reader: &'a mut impl BufRead,
    buf: &'a mut Vec<u8>,
) -> impl Iterator<Item = String> + 'a {
    let mut discarding = false;
    std::iter::from_fn(move || {
        if discarding {
            // the sentinel was already yielded; drain the rest of that
            // oversized line and continue with the next complete line
            loop {
                let available = reader.fill_buf().ok()?;
                if available.is_empty() {
                    return None;
                }
                if let Some(position) = available.iter().position(|b| *b == b'\n') {
                    reader.consume(position + 1);
                    discarding = false;
                    break;
                }
                let take = available.len();
                reader.consume(take);
            }
        }
        buf.clear();
        let mut oversized = false;
        loop {
            let available = reader.fill_buf().ok()?;
            if available.is_empty() {
                return if buf.is_empty() && !oversized {
                    None
                } else if oversized {
                    Some(OVERSIZED_FRAME.to_string())
                } else {
                    Some(String::from_utf8_lossy(buf).into_owned())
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
            if oversized {
                if newline.is_none() {
                    // reject the frame immediately instead of waiting for a
                    // newline that a wedged writer may never send; the next
                    // iterator call keeps discarding through that newline
                    discarding = true;
                }
                return Some(OVERSIZED_FRAME.to_string());
            }
            if newline.is_some() {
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
    owner: &str,
    pending: &PendingMap,
    dead: &Arc<AtomicBool>,
    oversized: &AtomicBool,
    tail: &Mutex<VecDeque<String>>,
    lanes: &Mutex<VecDeque<(String, String)>>,
    model: &super::ModelCell,
    model_allowed: bool,
    writer: &Outbound,
    child: &Mutex<std::process::Child>,
    cancels: &super::ModelCancels,
) {
    let mut reader = BufReader::new(stdout);
    let mut buf = Vec::new();
    let mut oversized_frame = false;
    for line in lossy_lines(&mut reader, &mut buf) {
        if line == OVERSIZED_FRAME {
            // An oversized reply may belong to an in-flight tool. Kill and
            // reap the child promptly instead of waiting out its timeout or
            // running it twice, then fail every waiter with the size error.
            oversized_frame = true;
            oversized.store(true, Ordering::Relaxed);
            cancels.cancel_all();
            retire_child(child);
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
                    if let Err(error) = writer.push_control(frame_line(&reply)) {
                        writer.fail(format!(
                            "model_request error reply could not be delivered: {error}"
                        ));
                    }
                }
                if kind == "interaction_request"
                    && let Some(id) = value.get("id")
                {
                    let reply = json!({
                        "id": id,
                        "error": format!(
                            "unsupported interaction_request frame version; this host writes v {FRAME_VERSION}"
                        )
                    });
                    if let Err(error) = writer.push_control(frame_line(&reply)) {
                        writer.fail(format!(
                            "interaction_request error reply could not be delivered: {error}"
                        ));
                    }
                }
                if kind == "provider_event"
                    && let Some(id) = value.get("id").and_then(Value::as_u64)
                    && let Some(waiter) = crate::core::sync::lock(pending).remove(&id)
                {
                    deliver_reply(
                        waiter,
                        super::Wait::Reply(Err(format!(
                            "unsupported provider_event frame version; this host writes v {FRAME_VERSION}"
                        ))),
                    );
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
                let id = value.get("id").unwrap_or(&empty).clone();
                let params = value.get("params").unwrap_or(&empty).clone();
                super::handle_model_request(model, model_allowed, &id, &params, writer, cancels);
            } else if kind == "interaction_request" {
                let empty = Value::Null;
                let id = value.get("id").unwrap_or(&empty);
                let method = value.get("method").unwrap_or(&empty);
                let params = value.get("params").unwrap_or(&empty);
                super::interaction::handle_interaction_request(
                    model, owner, id, method, params, writer, dead,
                );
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
                    if let Some(waiter) = sender {
                        deliver_reply(
                            waiter,
                            super::Wait::Reply(Err(
                                "provider_event frame needs an \"event\" object".to_string(),
                            )),
                        );
                    }
                    continue;
                };
                let sender = crate::core::sync::lock(pending).get(&id).cloned();
                if let Some(waiter) = sender {
                    if !waiter.deliver_event(event) {
                        crate::core::sync::lock(pending).remove(&id);
                        let _ = writer.push_control(super::interrupt_frame(id));
                    }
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
            if let Some(waiter) = sender {
                deliver_reply(
                    waiter,
                    super::Wait::Reply(Err(format!(
                        "extension reply used frame version {:?}; this host writes v {FRAME_VERSION}",
                        value.get("v")
                    ))),
                );
            }
            continue;
        }
        if let Some(waiter) = sender {
            let result = if value.get("error").is_some() {
                Err(value["error"]
                    .as_str()
                    .unwrap_or("extension error")
                    .to_string())
            } else {
                Ok(value)
            };
            deliver_reply(waiter, super::Wait::Reply(result));
        }
    }
    // the process is gone: fail everything still waiting (the pending map
    // holds a sender clone, so waiters alone would never see a disconnect).
    // Marking dead under the same mutex as registration closes the window
    // where a new waiter inserts after the EOF drain missed it.
    let mut pending = crate::core::sync::lock(pending);
    dead.store(true, Ordering::Relaxed);
    cancels.cancel_all();
    let reason = if oversized_frame {
        "extension stdout frame exceeded 1 MiB".to_string()
    } else {
        "extension closed its stdout".to_string()
    };
    for (_, waiter) in pending.drain() {
        deliver_reply(waiter, super::Wait::Reply(Err(reason.clone())));
    }
}

fn deliver_reply(waiter: super::PendingWaiter, wait: super::Wait) {
    if waiter.tx.try_send(wait).is_err() {
        waiter.overflow.store(true, Ordering::Relaxed);
    }
}

fn retire_child(child: &Mutex<std::process::Child>) {
    let mut child = crate::core::sync::lock(child);
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    crate::platform::kill_process_tree(child.id());
    let _ = child.kill();
    let _ = child.wait();
}
