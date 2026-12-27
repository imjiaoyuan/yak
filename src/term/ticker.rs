//! The spinner: redraws `[3s · phase]` on stderr while a task waits.

use std::io::Write;

/// ~16fps spinner: fast enough to feel alive without hammering the terminal.
const TICK_INTERVAL: std::time::Duration = std::time::Duration::from_millis(60);

/// A provider wait runs this long and the frame says what the silence is:
/// the request is in and the provider is still processing the prompt
/// (queueing, then prefill) before the first token can stream. Tool
/// execution and thinking phases never show it — work or tokens are
/// already flowing there.
const HINT_AFTER: std::time::Duration = std::time::Duration::from_secs(15);

/// The relabel the task view uses while a context fold is in progress. The
/// compacting phase is a real task phase (purple in the footer), not merely a
/// spinner caption.
pub(crate) const COMPACTING_PHASE: &str = "compacting context";

/// Map the spinner's caption and its provider-wait flag to the single footer
/// phase the user sees. Compacting wins over the generic wait: a fold is local
/// maintenance even though the next model request follows it.
pub(crate) fn task_phase(caption: &str, waiting: bool) -> crate::term::lineedit::TaskPhase {
    use crate::term::lineedit::TaskPhase;

    if caption == COMPACTING_PHASE {
        TaskPhase::Compacting
    } else if caption == "thinking ..." {
        TaskPhase::Thinking
    } else if waiting {
        TaskPhase::Waiting
    } else {
        TaskPhase::Running
    }
}

/// Redraws `[3s · phase]` on stderr while stopped=false, only while nothing
/// else prints (model wait, tool execution); stop() erases the line.
pub struct Ticker {
    flag: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    handle: Option<std::thread::JoinHandle<()>>,
    phase: std::sync::Arc<std::sync::Mutex<String>>,
    /// a frame actually reached the screen: nothing was written otherwise,
    /// and `stop` must leave the row alone (an erase over settled text —
    /// or over an empty row — is a redraw nobody asked for)
    painted: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// the current phase is a wait on the provider (next round's first
    /// token), not local work: only such a wait earns the prefill hint
    waiting: std::sync::Arc<std::sync::atomic::AtomicBool>,
    input: Option<crate::term::lineedit::LiveInput>,
}

/// One spinner row: `⠙ 23s · phase`, plus `· waiting for prefill` once a
/// flagged provider wait outlives [`HINT_AFTER`].
fn frame_text(spin: char, secs: f32, phase: &str, hint: bool) -> String {
    if hint {
        format!("{spin} {secs:.0}s · {phase} · waiting for prefill")
    } else {
        format!("{spin} {secs:.0}s · {phase}")
    }
}

impl Ticker {
    pub fn start(phase: &str, input: Option<crate::term::lineedit::LiveInput>) -> Ticker {
        let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let f2 = flag.clone();
        let painted = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let p2 = painted.clone();
        let waiting = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let w2 = waiting.clone();
        let phase = std::sync::Arc::new(std::sync::Mutex::new(phase.to_string()));
        let phase_text = phase.clone();
        let handle = if let Some(display) = &input {
            let initial = crate::core::sync::lock(&phase_text).clone();
            display.set_task_status(task_phase(&initial, false));
            None
        } else {
            Some(std::thread::spawn(move || {
                const SPINNER: &[char] = &['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
                // short sleep slices so stop() joins almost immediately; the
                // spinner itself only redraws every TICK_MS
                let t0 = std::time::Instant::now();
                // the first frame waits a full interval: a wait that ends right
                // away (the round after a settled answer) must not blink a frame
                // under text that is already printed
                let mut last_draw = std::time::Instant::now();
                let mut frame = 0usize;
                let p = crate::theme::err();
                while !f2.load(std::sync::atomic::Ordering::Relaxed) {
                    if last_draw.elapsed() >= TICK_INTERVAL {
                        let secs = t0.elapsed().as_secs_f32();
                        let spin = SPINNER[frame % SPINNER.len()];
                        frame += 1;
                        let phase = crate::core::sync::lock(&phase_text).clone();
                        let hint = w2.load(std::sync::atomic::Ordering::Relaxed)
                            && t0.elapsed() >= HINT_AFTER;
                        let frame_text = frame_text(spin, secs, &phase, hint);
                        let _guard = crate::core::sync::lock(crate::theme::row_lock());
                        let c = crate::theme::cursor();
                        // a hidden cursor for the whole spin: chrome that
                        // repaints around the row (lane blocks) must not leave a
                        // stray cursor parked next to the frame — the spinner owns
                        // the row, so it owns the cursor state too, and `stop`
                        // shows it again
                        eprint!(
                            "{}{}{}{frame_text}{}",
                            c.hide(),
                            c.clear_line,
                            p.gray,
                            p.reset
                        );
                        let _ = std::io::stderr().flush();
                        p2.store(true, std::sync::atomic::Ordering::Relaxed);
                        last_draw = std::time::Instant::now();
                    }
                    std::thread::sleep(std::time::Duration::from_millis(30));
                }
            }))
        };
        Ticker {
            flag: Some(flag),
            handle,
            phase,
            painted,
            waiting,
            input,
        }
    }

    /// Mark the current phase as a provider wait, so a long one explains
    /// itself; local phases (tool execution, streaming thinking) clear it.
    pub fn set_waiting(&self, waiting: bool) {
        self.waiting
            .store(waiting, std::sync::atomic::Ordering::Relaxed);
        self.publish_phase();
    }

    /// Swap the label without restarting the clock: a relabel must never
    /// read as the wait starting over.
    pub fn set_phase(&self, phase: &str) {
        *crate::core::sync::lock(&self.phase) = phase.to_string();
        self.publish_phase();
    }

    fn publish_phase(&self) {
        if let Some(input) = &self.input {
            let phase = crate::core::sync::lock(&self.phase);
            let status = task_phase(
                &phase,
                self.waiting.load(std::sync::atomic::Ordering::Relaxed),
            );
            input.set_task_status(status);
        }
    }

    pub fn stop(&mut self) {
        if let Some(input) = self.input.take() {
            input.set_task_status(crate::term::lineedit::TaskPhase::Running);
            return;
        }
        if let (Some(flag), Some(handle)) = (self.flag.take(), self.handle.take()) {
            flag.store(true, std::sync::atomic::Ordering::Relaxed);
            let _ = handle.join();
            // only retract a row this ticker actually wrote: an erase under a
            // settled answer, or on an empty row, is a redraw of its own
            if self.painted.load(std::sync::atomic::Ordering::Relaxed) {
                let _guard = crate::core::sync::lock(crate::theme::row_lock());
                eprint!(
                    "{}{}",
                    crate::theme::cursor().clear_line,
                    crate::theme::cursor().show()
                );
                let _ = std::io::stderr().flush();
            }
        }
    }
}

impl Drop for Ticker {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Flushes buffered stream bytes during network silence. Chrome boundaries
/// stop and join the timer before printing.
pub struct FlushTicker {
    flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl FlushTicker {
    pub fn start(
        renderer: std::sync::Arc<std::sync::Mutex<crate::term::render::Renderer>>,
    ) -> FlushTicker {
        let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let f2 = flag.clone();
        let handle = std::thread::spawn(move || {
            while !f2.load(std::sync::atomic::Ordering::Relaxed) {
                std::thread::sleep(std::time::Duration::from_millis(12));
                crate::core::sync::lock(&renderer).pump_due();
            }
        });
        FlushTicker {
            flag,
            handle: Some(handle),
        }
    }

    /// Signal the loop to end and join it: after `stop` returns, the
    /// renderer is guaranteed idle, so chrome can print safely.
    pub fn stop(&mut self) {
        self.flag.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for FlushTicker {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefill_hint_rides_only_a_flagged_long_wait() {
        assert_eq!(
            frame_text('⠙', 3.0, "glm-5.3-flash", false),
            "⠙ 3s · glm-5.3-flash"
        );
        assert_eq!(
            frame_text('⠙', 23.0, "glm-5.3-flash", true),
            "⠙ 23s · glm-5.3-flash · waiting for prefill"
        );
    }

    #[test]
    fn compacting_caption_maps_to_compacting_even_after_a_provider_wait() {
        use crate::term::lineedit::TaskPhase;

        assert_eq!(
            task_phase("compacting context", false),
            TaskPhase::Compacting
        );
        assert_eq!(
            task_phase("compacting context", true),
            TaskPhase::Compacting
        );
        assert_eq!(task_phase("thinking ...", false), TaskPhase::Thinking);
        assert_eq!(task_phase("glm-5.3-flash", true), TaskPhase::Waiting);
        assert_eq!(task_phase("running", false), TaskPhase::Running);
    }
}
