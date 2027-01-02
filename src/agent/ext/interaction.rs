//! Transport-neutral host broker for plugin-initiated user interactions.
//!
//! A resident plugin asks the host to confirm, select or input something over
//! the same newline-delimited protocol as `model_request`:
//!
//! ```text
//! ← {"id":"i1","type":"interaction_request","v":1,"method":"confirm","params":{"message":"Continue?"}}
//! → {"id":"i1","result":true}
//! ```
//!
//! The broker only emits structured request events and waits for the owning
//! transport (RPC) to answer by request id. It never renders UI or shares the
//! approval path: approval stays a separate gate decision.

use std::collections::{HashMap, HashSet};
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::ModelCell;
use super::proto::{Outbound, frame_line};

/// Interaction methods a plugin may request.
pub const INTERACTION_METHODS: &[&str] = &["confirm", "select", "input"];

/// Hard per-request deadline. A transport answer may arrive at any time before
/// this; a missing, disconnected or interrupted requester still ends promptly.
pub(super) const INTERACTION_TIMEOUT: Duration = Duration::from_secs(300);

/// Wait slice so interruption and plugin disconnect are noticed promptly.
const POLL_SLICE: Duration = Duration::from_millis(40);
/// Bound concurrent pending requests so a broken plugin cannot grow state
/// or threads without limit.
const MAX_PENDING: usize = 64;

enum Reply {
    Value(Value),
    Cancelled,
}

struct Pending {
    owner: String,
    seq: u64,
    method: String,
    params: Value,
    tx: SyncSender<Reply>,
}

struct State {
    methods: Option<HashSet<String>>,
    closed: bool,
    pending: HashMap<String, Pending>,
}

/// Owns pending plugin interactions for one host/session. The transport
/// installs an emitter, declares which methods its client supports, answers
/// `pending()` requests with `respond`, and closes the broker on disconnect.
pub struct InteractionBroker {
    emitter: Box<dyn Fn(Value) + Send + Sync>,
    state: Mutex<State>,
    next: AtomicU64,
    workers: AtomicUsize,
}

struct InteractionSlot(Arc<InteractionBroker>);

impl Drop for InteractionSlot {
    fn drop(&mut self) {
        self.0.workers.fetch_sub(1, Ordering::Release);
    }
}

impl InteractionBroker {
    /// Build a broker whose emitter publishes one complete
    /// `{"type":"interaction_request","request":..,"method":..,"params":..}`
    /// event to the owning transport. The emitter must not block on the
    /// response; responses arrive later through [`Self::respond`].
    pub fn new<F>(emitter: F) -> Arc<Self>
    where
        F: Fn(Value) + Send + Sync + 'static,
    {
        Arc::new(Self {
            emitter: Box::new(emitter),
            state: Mutex::new(State {
                methods: None,
                closed: false,
                pending: HashMap::new(),
            }),
            next: AtomicU64::new(1),
            workers: AtomicUsize::new(0),
        })
    }

    /// Replace the set of interaction methods the connected client supports.
    /// Until this is called, every method is explicitly unsupported.
    pub fn configure<I, S>(&self, methods: I) -> Result<(), String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut supported = HashSet::new();
        for method in methods {
            let method = method.as_ref();
            if !INTERACTION_METHODS.contains(&method) {
                return Err(format!(
                    "unsupported interaction method '{method}' (supported: {})",
                    INTERACTION_METHODS.join(", ")
                ));
            }
            supported.insert(method.to_string());
        }
        let mut state = crate::core::sync::lock(&self.state);
        if state.closed {
            return Err("interaction broker is closed".to_string());
        }
        if !state.pending.is_empty() {
            return Err("cannot change interaction methods while requests are pending".to_string());
        }
        state.methods = Some(supported);
        Ok(())
    }

    /// Snapshot of pending interactions in arrival order, for transport
    /// state queries.
    pub fn pending(&self) -> Value {
        let state = crate::core::sync::lock(&self.state);
        let mut entries: Vec<(&String, &Pending)> = state.pending.iter().collect();
        entries.sort_by_key(|(_, pending)| pending.seq);
        Value::Array(
            entries
                .into_iter()
                .map(|(id, pending)| {
                    json!({
                        "request": id,
                        "owner": pending.owner,
                        "method": pending.method,
                        "params": pending.params,
                    })
                })
                .collect(),
        )
    }

    /// Deliver a client answer for one pending request. Returns `Ok(false)`
    /// for an unknown or already-resolved request id. `cancelled: true` ends
    /// the plugin request with cancellation; otherwise `value` is validated
    /// against the request method before delivery, and a malformed value
    /// leaves the request pending and returns `Err`.
    pub fn respond(
        &self,
        request_id: impl AsRef<str>,
        value: impl Into<Option<Value>>,
        cancelled: bool,
    ) -> Result<bool, String> {
        let request_id = request_id.as_ref();
        let value = value.into();
        if cancelled && value.is_some() {
            return Err("a cancelled interaction response must not carry a value".to_string());
        }
        if !cancelled && value.is_none() {
            return Err(
                "an interaction response needs a value unless cancelled is true".to_string(),
            );
        }
        let mut state = crate::core::sync::lock(&self.state);
        let Some(pending) = state.pending.get(request_id) else {
            return Ok(false);
        };
        if !cancelled {
            validate_response(
                &pending.method,
                &pending.params,
                value.as_ref().expect("checked"),
            )?;
        }
        let pending = state
            .pending
            .remove(request_id)
            .expect("pending exists while state is locked");
        let reply = if cancelled {
            Reply::Cancelled
        } else {
            Reply::Value(value.expect("checked"))
        };
        // Send while holding the same admission lock so timeout/abort cannot
        // observe the request as gone before its delivered reply is queued.
        pending
            .tx
            .send(reply)
            .map_err(|_| format!("interaction requester for '{request_id}' is gone"))?;
        Ok(true)
    }

    /// Cancel every pending interaction and reject new ones.
    pub fn close(&self) {
        let cancelled: Vec<Pending> = {
            let mut state = crate::core::sync::lock(&self.state);
            state.closed = true;
            state.pending.drain().map(|(_, pending)| pending).collect()
        };
        for pending in cancelled {
            let _ = pending.tx.send(Reply::Cancelled);
        }
    }

    /// Settle admitted workers before a normal RPC exit so close events are
    /// emitted before the process goes away. Teardown remains bounded.
    pub fn shutdown(&self) -> Result<(), String> {
        self.close();
        self.settle_workers(Duration::from_secs(2))
    }

    /// Wait for workers to emit their close events after cancellation.
    pub fn settle_workers(&self, timeout: Duration) -> Result<(), String> {
        let deadline = Instant::now() + timeout;
        while self.workers.load(Ordering::Acquire) != 0 {
            if Instant::now() >= deadline {
                return Err("interaction workers did not settle before deadline".to_string());
            }
            std::thread::sleep(POLL_SLICE);
        }
        Ok(())
    }

    /// Cancel every pending interaction while keeping the broker usable.
    pub fn cancel_all(&self) {
        let cancelled: Vec<Pending> = {
            let mut state = crate::core::sync::lock(&self.state);
            state.pending.drain().map(|(_, pending)| pending).collect()
        };
        for pending in cancelled {
            let _ = pending.tx.send(Reply::Cancelled);
        }
    }

    fn reserve_worker(self: &Arc<Self>) -> Result<InteractionSlot, String> {
        let mut count = self.workers.load(Ordering::Relaxed);
        loop {
            if count >= MAX_PENDING {
                return Err(format!("too many interaction workers (max {MAX_PENDING})"));
            }
            match self.workers.compare_exchange_weak(
                count,
                count + 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Ok(InteractionSlot(self.clone())),
                Err(current) => count = current,
            }
        }
    }

    fn check_supported(&self, method: &str) -> Result<(), String> {
        check_supported_state(&crate::core::sync::lock(&self.state), method)
    }

    fn remove_pending(&self, id: &str) -> Option<Pending> {
        crate::core::sync::lock(&self.state).pending.remove(id)
    }

    #[cfg(test)]
    fn request<F>(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        abort: F,
    ) -> Result<Value, String>
    where
        F: FnMut() -> Option<String>,
    {
        self.request_owned("fixture", method, params, timeout, abort)
    }

    fn request_owned<F>(
        &self,
        owner: &str,
        method: &str,
        params: Value,
        timeout: Duration,
        mut abort: F,
    ) -> Result<Value, String>
    where
        F: FnMut() -> Option<String>,
    {
        if let Some(reason) = abort() {
            return Err(reason);
        }
        validate_request(method, &params)?;
        let (id, rx) = {
            let mut state = crate::core::sync::lock(&self.state);
            check_supported_state(&state, method)?;
            if state.pending.len() >= MAX_PENDING {
                return Err(format!(
                    "too many pending interaction requests (max {MAX_PENDING})"
                ));
            }
            let seq = self.next.fetch_add(1, Ordering::Relaxed);
            let id = format!("interaction-{seq}");
            let (tx, rx) = sync_channel(1);
            state.pending.insert(
                id.clone(),
                Pending {
                    owner: owner.to_string(),
                    seq,
                    method: method.to_string(),
                    params: params.clone(),
                    tx,
                },
            );
            (id, rx)
        };
        let event = json!({
            "type": "interaction_request",
            "request": id,
            "owner": owner,
            "method": method,
            "params": params,
        });
        if std::panic::catch_unwind(AssertUnwindSafe(|| (self.emitter)(event))).is_err() {
            self.remove_pending(&id);
            return Err("interaction event emitter panicked".to_string());
        }
        let deadline = Instant::now() + timeout;
        let (outcome, status) = loop {
            if let Ok(reply) = rx.try_recv() {
                match reply {
                    Reply::Value(value) => break (Ok(value), "answered"),
                    Reply::Cancelled => {
                        break (Err("interaction cancelled".to_string()), "cancelled");
                    }
                }
            }
            if let Some(reason) = abort() {
                if self.remove_pending(&id).is_some() {
                    break (Err(reason), "abandoned");
                }
                match rx.try_recv() {
                    Ok(Reply::Value(value)) => break (Ok(value), "answered"),
                    Ok(Reply::Cancelled) => {
                        break (Err("interaction cancelled".to_string()), "cancelled");
                    }
                    Err(_) => break (Err(reason), "abandoned"),
                }
            }
            let now = Instant::now();
            if now >= deadline {
                if self.remove_pending(&id).is_none() {
                    match rx.try_recv() {
                        Ok(Reply::Value(value)) => break (Ok(value), "answered"),
                        Ok(Reply::Cancelled) => {
                            break (Err("interaction cancelled".to_string()), "cancelled");
                        }
                        Err(_) => {}
                    }
                }
                let secs = timeout.as_secs() + u64::from(timeout.subsec_nanos() > 0);
                break (
                    Err(format!("interaction '{method}' timed out after {secs}s")),
                    "timeout",
                );
            }
            let wait = (deadline - now).min(POLL_SLICE);
            match rx.recv_timeout(wait) {
                Ok(Reply::Value(value)) => break (Ok(value), "answered"),
                Ok(Reply::Cancelled) => {
                    break (Err("interaction cancelled".to_string()), "cancelled");
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    self.remove_pending(&id);
                    break (Err("interaction cancelled".to_string()), "abandoned");
                }
            }
        };
        let closed = json!({
            "type": "interaction_closed", "request": id,
            "owner": owner, "method": method, "status": status,
        });
        if std::panic::catch_unwind(AssertUnwindSafe(|| (self.emitter)(closed))).is_err() {
            return Err("interaction close event emitter panicked".to_string());
        }
        outcome
    }
}

fn check_supported_state(state: &State, method: &str) -> Result<(), String> {
    if state.closed {
        return Err("interaction broker is closed".to_string());
    }
    let Some(supported) = &state.methods else {
        return Err(format!(
            "unsupported interaction method '{method}': the client announced no interaction methods"
        ));
    };
    if !supported.contains(method) {
        return Err(format!(
            "unsupported interaction method '{method}': not announced by the client"
        ));
    }
    Ok(())
}

/// Validate method and params before anything is emitted. Only structured,
/// bounded fields are accepted; raw UI payloads such as HTML are refused.
pub(super) fn validate_request(method: &str, params: &Value) -> Result<(), String> {
    if !INTERACTION_METHODS.contains(&method) {
        return Err(format!(
            "unsupported interaction method '{method}' (supported: {})",
            INTERACTION_METHODS.join(", ")
        ));
    }
    let Some(object) = params.as_object() else {
        return Err(format!("interaction '{method}' params must be an object"));
    };
    if params.to_string().len() > 32 * 1024 {
        return Err("interaction params exceed 32 KiB".to_string());
    }
    let allowed: &[&str] = match method {
        "confirm" => &["title", "message", "prompt"],
        "input" => &["title", "message", "prompt", "default", "placeholder"],
        "select" => &["title", "message", "prompt", "options", "default"],
        _ => unreachable!("method checked above"),
    };
    for (key, value) in object {
        if !allowed.contains(&key.as_str()) {
            return Err(format!(
                "interaction '{method}' params do not support field '{key}'"
            ));
        }
        if key == "options" {
            continue;
        }
        let Some(text) = value.as_str() else {
            return Err(format!(
                "interaction '{method}' field '{key}' must be a string"
            ));
        };
        if text.len() > 8192 {
            return Err(format!(
                "interaction field '{key}' exceeds 8192 UTF-8 bytes"
            ));
        }
        if matches!(key.as_str(), "title" | "message" | "prompt") && text.trim().is_empty() {
            return Err(format!(
                "interaction '{method}' field '{key}' must not be empty"
            ));
        }
    }
    let has_text = ["title", "message", "prompt"]
        .iter()
        .any(|key| object.get(*key).is_some());
    match method {
        "confirm" => {
            if !has_text {
                return Err(
                    "interaction 'confirm' params need a non-empty 'title', 'message' or 'prompt'"
                        .to_string(),
                );
            }
        }
        "input" => {
            if !has_text {
                return Err(
                    "interaction 'input' params need a non-empty 'title', 'message' or 'prompt'"
                        .to_string(),
                );
            }
        }
        "select" => {
            let Some(options) = object.get("options") else {
                return Err("interaction 'select' params need an 'options' list".to_string());
            };
            let Some(options) = options.as_array() else {
                return Err("interaction 'select' field 'options' must be a list".to_string());
            };
            if options.len() > 128 {
                return Err("interaction 'select' allows at most 128 options".to_string());
            }
            if options.is_empty() {
                return Err(
                    "interaction 'select' field 'options' must contain at least one option"
                        .to_string(),
                );
            }
            let mut seen = HashSet::new();
            for option in options {
                let Some(option) = option.as_str() else {
                    return Err(
                        "interaction 'select' options must be non-empty strings".to_string()
                    );
                };
                if option.len() > 1024 {
                    return Err("interaction option exceeds 1024 UTF-8 bytes".to_string());
                }
                if option.trim().is_empty() {
                    return Err(
                        "interaction 'select' options must be non-empty strings".to_string()
                    );
                }
                if !seen.insert(option) {
                    return Err(format!(
                        "interaction 'select' options contain duplicate '{option}'"
                    ));
                }
            }
            if let Some(default) = object.get("default") {
                let default = default.as_str().expect("validated string");
                if !seen.contains(default) {
                    return Err(
                        "interaction 'select' default must match one of the options".to_string()
                    );
                }
            }
        }
        _ => unreachable!("method checked above"),
    }
    Ok(())
}

fn validate_response(method: &str, params: &Value, value: &Value) -> Result<(), String> {
    match method {
        "confirm" => {
            if value.is_boolean() {
                Ok(())
            } else {
                Err("interaction 'confirm' response must be a boolean".to_string())
            }
        }
        "input" => {
            if value.as_str().is_some_and(|text| text.len() <= 32 * 1024) {
                Ok(())
            } else {
                Err("interaction 'input' response must be a string of at most 32 KiB".to_string())
            }
        }
        "select" => {
            let Some(choice) = value.as_str() else {
                return Err("interaction 'select' response must be a string".to_string());
            };
            let offered = params
                .get("options")
                .and_then(Value::as_array)
                .is_some_and(|options| {
                    options.iter().any(|option| option.as_str() == Some(choice))
                });
            if offered {
                Ok(())
            } else {
                Err(format!(
                    "interaction 'select' response '{choice}' is not one of the offered options"
                ))
            }
        }
        _ => Err(format!("unsupported interaction method '{method}'")),
    }
}

fn broker_for(model: &ModelCell) -> Option<Arc<InteractionBroker>> {
    crate::core::sync::lock(model)
        .interaction_broker
        .as_ref()
        .map(Arc::clone)
}

fn send_reply(writer: &Outbound, id: &Value, mut frame: Value, kind: &str) {
    frame["id"] = id.clone();
    if let Err(error) = writer.push_control(frame_line(&frame)) {
        writer.fail(format!("{kind} reply could not be delivered: {error}"));
    }
}

/// Handle one plugin-originated `interaction_request` frame on its reader
/// thread. Validation and unsupported failures reply immediately with the
/// plugin's exact id; a supported request runs on a worker so the reader
/// stays responsive to replies, interrupts and further plugin frames.
pub(super) fn handle_interaction_request(
    model: &ModelCell,
    owner: &str,
    id: &Value,
    method: &Value,
    params: &Value,
    writer: &Outbound,
    dead: &Arc<AtomicBool>,
) {
    handle_interaction_request_with_timeout(
        model,
        owner,
        id,
        method,
        params,
        writer,
        dead,
        INTERACTION_TIMEOUT,
    );
}

#[allow(clippy::too_many_arguments)] // requester identity plus its protocol/reply channels
pub(super) fn handle_interaction_request_with_timeout(
    model: &ModelCell,
    owner: &str,
    id: &Value,
    method: &Value,
    params: &Value,
    writer: &Outbound,
    dead: &Arc<AtomicBool>,
    timeout: Duration,
) {
    let Some(method) = method.as_str() else {
        send_reply(
            writer,
            id,
            json!({"error": "interaction_request needs a \"method\" string"}),
            "interaction_request",
        );
        return;
    };
    if let Err(reason) = validate_request(method, params) {
        send_reply(writer, id, json!({"error": reason}), "interaction_request");
        return;
    }
    let Some(broker) = broker_for(model) else {
        send_reply(
            writer,
            id,
            json!({"error": "interaction request is unsupported: this host has no interaction broker"}),
            "interaction_request",
        );
        return;
    };
    if let Err(reason) = broker.check_supported(method) {
        send_reply(writer, id, json!({"error": reason}), "interaction_request");
        return;
    }
    let slot = match broker.reserve_worker() {
        Ok(slot) => slot,
        Err(error) => {
            send_reply(writer, id, json!({"error": error}), "interaction_request");
            return;
        }
    };
    let id = id.clone();
    let owner = owner.to_string();
    let method = method.to_string();
    let params = params.clone();
    let writer = writer.clone();
    let dead = Arc::clone(dead);
    std::thread::spawn(move || {
        let _slot = slot;
        let abort = || {
            if crate::core::http::interrupted() {
                Some("interaction interrupted".to_string())
            } else if dead.load(Ordering::Relaxed) || writer.fatal().is_some() || writer.is_closed()
            {
                Some("extension disconnected during interaction".to_string())
            } else {
                None
            }
        };
        let outcome = broker.request_owned(&owner, &method, params, timeout, abort);
        let frame = match outcome {
            Ok(value) => json!({"result": value}),
            Err(error) => json!({"error": error}),
        };
        send_reply(&writer, &id, frame, "interaction_request");
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::agent::ext::manifest::ExtManifest;
    #[cfg(unix)]
    use crate::agent::ext::tests::{connect_stub_manifest, write_stub_extension};
    #[cfg(unix)]
    use crate::agent::ext::{ModelCell, empty_model_cell, test_host_context};

    #[test]
    fn worker_admission_is_bounded_before_threads_are_spawned() {
        let broker = InteractionBroker::new(|_| {});
        let slots: Vec<_> = (0..MAX_PENDING)
            .map(|_| broker.reserve_worker().unwrap())
            .collect();
        assert!(broker.reserve_worker().is_err());
        drop(slots);
        assert!(broker.reserve_worker().is_ok());
    }

    #[test]
    fn interaction_payloads_and_input_answers_are_bounded() {
        assert!(validate_request("input", &json!({"prompt": "x".repeat(8193)})).is_err());
        let options: Vec<_> = (0..129).map(|i| i.to_string()).collect();
        assert!(validate_request("select", &json!({"options": options})).is_err());
        assert!(validate_request("select", &json!({"options": ["x".repeat(1025)]})).is_err());
        assert!(validate_response("input", &json!({}), &json!("x".repeat(32769))).is_err());
    }

    #[test]
    fn reconfiguration_refuses_pending_requests_and_preserves_origin() {
        let (broker, events) = broker_with_events(&["confirm"]);
        let worker = broker.clone();
        let request = std::thread::spawn(move || {
            worker.request_owned(
                "fixture-owner",
                "confirm",
                json!({"message": "Continue?"}),
                Duration::from_secs(2),
                || None,
            )
        });
        let deadline = Instant::now() + Duration::from_secs(1);
        while broker.pending().as_array().unwrap().is_empty() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(1));
        }
        let pending = broker.pending();
        assert_eq!(pending[0]["owner"], "fixture-owner");
        assert!(broker.configure(["input"]).unwrap_err().contains("pending"));
        broker
            .respond(
                pending[0]["request"].as_str().unwrap(),
                Some(json!(true)),
                false,
            )
            .unwrap();
        assert_eq!(request.join().unwrap().unwrap(), json!(true));
        assert_eq!(
            crate::core::sync::lock(&events)[0]["owner"],
            "fixture-owner"
        );
        broker.configure(["input"]).unwrap();
    }

    fn broker_with_events(methods: &[&str]) -> (Arc<InteractionBroker>, Arc<Mutex<Vec<Value>>>) {
        let events = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&events);
        let broker = InteractionBroker::new(move |event| {
            crate::core::sync::lock(&captured).push(event);
        });
        broker.configure(methods).unwrap();
        (broker, events)
    }

    #[test]
    fn broker_emits_a_request_and_accepts_confirmation() {
        let (broker, events) = broker_with_events(&["confirm"]);
        let worker = Arc::clone(&broker);
        let handle = std::thread::spawn(move || {
            worker.request(
                "confirm",
                json!({"message": "Continue?"}),
                Duration::from_secs(2),
                || None,
            )
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        let event = loop {
            if let Some(event) = crate::core::sync::lock(&events).first().cloned() {
                break event;
            }
            assert!(
                Instant::now() < deadline,
                "interaction event was not emitted"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(event["type"], "interaction_request");
        assert_eq!(event["method"], "confirm");
        assert_eq!(event["params"]["message"], "Continue?");
        let request = event["request"].as_str().unwrap().to_string();
        assert_eq!(broker.pending()[0]["request"], request.as_str());
        assert_eq!(broker.respond(&request, Some(json!(true)), false), Ok(true));
        assert_eq!(handle.join().unwrap(), Ok(json!(true)));
        assert_eq!(broker.pending(), json!([]));
        assert_eq!(
            broker.respond(&request, Some(json!(true)), false),
            Ok(false)
        );
    }

    #[test]
    fn broker_validates_select_responses_and_keeps_the_request_pending_on_error() {
        let (broker, events) = broker_with_events(&["select"]);
        let worker = Arc::clone(&broker);
        let handle = std::thread::spawn(move || {
            worker.request(
                "select",
                json!({"message": "Pick one", "options": ["alpha", "beta"]}),
                Duration::from_secs(2),
                || None,
            )
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        let request = loop {
            if let Some(event) = crate::core::sync::lock(&events).first().cloned() {
                break event["request"].as_str().unwrap().to_string();
            }
            assert!(Instant::now() < deadline, "select event was not emitted");
            std::thread::sleep(Duration::from_millis(10));
        };
        let error = broker
            .respond(&request, Some(json!("gamma")), false)
            .unwrap_err();
        assert!(error.contains("offered options"), "{error}");
        assert_eq!(broker.pending().as_array().unwrap().len(), 1);
        assert_eq!(
            broker.respond(&request, Some(json!("beta")), false),
            Ok(true)
        );
        assert_eq!(handle.join().unwrap(), Ok(json!("beta")));
    }

    #[test]
    fn broker_rejects_malformed_params_and_unsupported_methods_loudly() {
        let (broker, events) = broker_with_events(&["confirm"]);
        for (method, params, needle) in [
            ("confirm", json!({}), "non-empty"),
            (
                "confirm",
                json!({"message": "ok", "html": "<b>x</b>"}),
                "do not support field 'html'",
            ),
            ("select", json!({"options": []}), "at least one option"),
            ("input", json!({"message": 5}), "must be a string"),
            (
                "shell",
                json!({"message": "x"}),
                "unsupported interaction method",
            ),
        ] {
            let error = broker
                .request(method, params, Duration::from_secs(1), || None)
                .unwrap_err();
            assert!(error.contains(needle), "{method}: {error}");
        }
        let unannounced = broker
            .request(
                "select",
                json!({"options": ["a"]}),
                Duration::from_secs(1),
                || None,
            )
            .unwrap_err();
        assert!(unannounced.contains("unsupported"), "{unannounced}");
        assert!(crate::core::sync::lock(&events).is_empty());
        assert_eq!(broker.pending(), json!([]));
    }

    #[test]
    fn broker_cancel_and_close_end_pending_waits() {
        let (broker, events) = broker_with_events(&["input"]);
        let worker = Arc::clone(&broker);
        let handle = std::thread::spawn(move || {
            worker.request(
                "input",
                json!({"message": "Name"}),
                Duration::from_secs(5),
                || None,
            )
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        let request = loop {
            if let Some(event) = crate::core::sync::lock(&events).first().cloned() {
                break event["request"].as_str().unwrap().to_string();
            }
            assert!(Instant::now() < deadline, "input event was not emitted");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(broker.respond(&request, None, true), Ok(true));
        assert_eq!(handle.join().unwrap().unwrap_err(), "interaction cancelled");
        let lock = crate::core::sync::lock(&events);
        let close = lock
            .iter()
            .find(|event| {
                event["type"] == "interaction_closed" && event["request"] == request.as_str()
            })
            .unwrap();
        assert_eq!(close["status"], "cancelled");
        drop(lock);
        broker.settle_workers(Duration::from_secs(1)).unwrap();

        let worker = Arc::clone(&broker);
        let handle = std::thread::spawn(move || {
            worker.request(
                "input",
                json!({"message": "Again"}),
                Duration::from_secs(5),
                || None,
            )
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if crate::core::sync::lock(&events)
                .iter()
                .filter(|event| event["type"] == "interaction_request")
                .count()
                == 2
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "second input event was not emitted"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        broker.close();
        assert_eq!(handle.join().unwrap().unwrap_err(), "interaction cancelled");
        let closed = broker
            .request(
                "input",
                json!({"message": "No"}),
                Duration::from_secs(1),
                || None,
            )
            .unwrap_err();
        assert!(closed.contains("closed"), "{closed}");
    }

    #[test]
    fn broker_deadline_and_abort_reply_loudly() {
        let (broker, events) = broker_with_events(&["confirm"]);
        let error = broker
            .request(
                "confirm",
                json!({"message": "Wait"}),
                Duration::from_millis(60),
                || None,
            )
            .unwrap_err();
        assert!(error.contains("timed out after 1s"), "{error}");
        assert_eq!(broker.pending(), json!([]));
        let events = crate::core::sync::lock(&events);
        assert_eq!(events.len(), 2);
        assert_eq!(events[1]["type"], "interaction_closed");
        assert_eq!(events[1]["status"], "timeout");
        drop(events);

        let error = broker
            .request(
                "confirm",
                json!({"message": "Interrupted"}),
                Duration::from_secs(5),
                || Some("interrupted".to_string()),
            )
            .unwrap_err();
        assert_eq!(error, "interrupted");
        assert_eq!(broker.pending(), json!([]));
    }

    #[cfg(unix)]
    #[test]
    fn a_plugin_request_round_trips_through_the_broker_and_preserves_its_id() {
        let dir = crate::core::testutil::scratch_dir("ext-interaction-frame");
        let raw = dir.join("reply.raw");
        let script = write_stub_extension(
            "requester",
            &format!(
                r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*)
      printf '{{"id":%s,"result":{{"events":["before_request"]}}}}\n' "$id"
      ;;
    *before_request*)
      printf '{{"id":"ui-1","type":"interaction_request","v":1,"method":"confirm","params":{{"message":"Proceed?"}}}}\n'
      IFS= read -r reply
      printf '%s\n' "$reply" > "{}"
      printf '{{"id":%s,"result":{{"context":"confirmed"}}}}\n' "$id"
      ;;
  esac
done
"#,
                raw.display()
            ),
        );
        let cell: ModelCell = empty_model_cell();
        let broker_cell = Arc::new(Mutex::new(None::<Arc<InteractionBroker>>));
        let emitter_cell = Arc::clone(&broker_cell);
        let emitted = Arc::new(Mutex::new(Vec::new()));
        let emitted_events = Arc::clone(&emitted);
        let broker = InteractionBroker::new(move |event| {
            let broker = crate::core::sync::lock(&emitter_cell).clone().unwrap();
            crate::core::sync::lock(&emitted_events).push(event.clone());
            broker
                .respond(event["request"].as_str().unwrap(), Some(json!(true)), false)
                .unwrap();
        });
        broker.configure(["confirm"]).unwrap();
        *crate::core::sync::lock(&broker_cell) = Some(Arc::clone(&broker));
        crate::core::sync::lock(&cell).interaction_broker = Some(Arc::clone(&broker));
        let ext = connect_stub_manifest(
            &script,
            test_host_context(),
            &cell,
            Some(ExtManifest::default()),
        );
        let reply = ext.fire("before_request", &json!({"turn": 1})).unwrap();
        assert_eq!(reply.unwrap()["context"], "confirmed");
        let deadline = Instant::now() + Duration::from_secs(3);
        let text = loop {
            if let Ok(text) = std::fs::read_to_string(&raw)
                && !text.is_empty()
            {
                break text;
            }
            assert!(Instant::now() < deadline, "interaction reply never arrived");
            std::thread::sleep(Duration::from_millis(20));
        };
        let frame: Value = serde_json::from_str(text.trim()).unwrap();
        assert_eq!(frame["id"], "ui-1", "plugin id must be preserved: {frame}");
        assert_eq!(frame["result"], true, "{frame}");
        let events = crate::core::sync::lock(&emitted);
        assert_eq!(events.len(), 2);
        assert_eq!(events[1]["type"], "interaction_closed");
        assert_eq!(events[1]["request"], events[0]["request"]);
        assert_eq!(events[1]["status"], "answered");
        assert_eq!(events[0]["type"], "interaction_request");
        assert_eq!(events[0]["method"], "confirm");
        drop(ext);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn unsupported_plugin_requests_get_an_explicit_error_reply() {
        let cell: ModelCell = empty_model_cell();
        let broker = InteractionBroker::new(|_| {});
        broker.configure(["confirm"]).unwrap();
        crate::core::sync::lock(&cell).interaction_broker = Some(broker);
        let (writer_side, reader_side) = output_channel_for_test();
        super::handle_interaction_request_with_timeout(
            &cell,
            "fixture",
            &json!("ui-2"),
            &json!("select"),
            &json!({"options": ["a", "b"]}),
            &writer_side,
            &Arc::new(AtomicBool::new(false)),
            Duration::from_millis(100),
        );
        let frame: Value = reader_side.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(frame["id"], "ui-2");
        let error = frame["error"].as_str().unwrap();
        assert!(error.contains("unsupported"), "{error}");
        assert!(error.contains("select"), "{error}");
        writer_side.close();
    }

    #[cfg(unix)]
    #[test]
    fn set_interaction_broker_reaches_freshly_reloaded_residents() {
        use super::super::Extensions;
        use super::super::manifest::discover_in;
        use std::os::unix::fs::PermissionsExt;

        let dir = crate::core::testutil::scratch_dir("ext-interaction-reload");
        let script = dir.join("asker");
        std::fs::write(
            &script,
            r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*)
      printf '{"id":%s,"result":{"events":["before_request"]}}\n' "$id"
      ;;
    *before_request*)
      printf '{"id":"ui-r","type":"interaction_request","v":1,"method":"confirm","params":{"message":"Proceed?"}}\n'
      IFS= read -r reply
      case "$reply" in
        *'"result":true'*) printf '{"id":%s,"result":{"context":"confirmed"}}\n' "$id" ;;
        *) printf '{"id":%s,"result":{"context":"rejected"}}\n' "$id" ;;
      esac
      ;;
  esac
done
"#,
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let broker_cell = Arc::new(Mutex::new(None::<Arc<InteractionBroker>>));
        let emitter_cell = Arc::clone(&broker_cell);
        let broker = InteractionBroker::new(move |event| {
            let broker = crate::core::sync::lock(&emitter_cell).clone().unwrap();
            broker
                .respond(event["request"].as_str().unwrap(), Some(json!(true)), false)
                .unwrap();
        });
        broker.configure(["confirm"]).unwrap();
        *crate::core::sync::lock(&broker_cell) = Some(Arc::clone(&broker));

        let mut host = Extensions::empty();
        host.set_interaction_broker(Arc::clone(&broker));
        let found = discover_in(std::slice::from_ref(&dir), &[], 120).unwrap();
        host.reload_found(found);
        let blocks = host.before_request(1).unwrap();
        assert!(
            blocks.iter().any(|block| block.contains("confirmed")),
            "{blocks:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_plugin_disconnect_clears_its_pending_interaction() {
        let script = write_stub_extension(
            "disconnect-requester",
            r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{"id":%s,"result":{"events":["before_request"]}}\n' "$id" ;;
    *before_request*)
      printf '{"id":"ui-gone","type":"interaction_request","v":1,"method":"confirm","params":{"message":"Gone?"}}\n'
      exit 0
      ;;
  esac
done
"#,
        );
        let cell = empty_model_cell();
        let broker = InteractionBroker::new(|_| {});
        broker.configure(["confirm"]).unwrap();
        crate::core::sync::lock(&cell).interaction_broker = Some(Arc::clone(&broker));
        let ext = connect_stub_manifest(
            &script,
            test_host_context(),
            &cell,
            Some(ExtManifest::default()),
        );
        let error = ext.fire("before_request", &json!({"turn": 1})).unwrap_err();
        assert!(
            error.contains("not running") || error.contains("closed"),
            "{error}"
        );
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if broker.pending() == json!([]) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "disconnected plugin left a pending interaction: {}",
                broker.pending()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(ext);
    }

    fn output_channel_for_test() -> (Outbound, std::sync::mpsc::Receiver<Value>) {
        let (tx, rx) = std::sync::mpsc::channel();
        let outbound = Outbound::new();
        let pop = outbound.clone();
        std::thread::spawn(move || {
            while let Some(line) = pop.pop() {
                if line == super::super::proto::CLOSE_STDIN {
                    break;
                }
                let value: Value = serde_json::from_str(line.trim()).unwrap();
                let _ = tx.send(value);
            }
        });
        (outbound, rx)
    }
}
