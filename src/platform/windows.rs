//! Windows console terminal, shell and desktop implementations.
//!
//! All Win32 calls are handwritten FFI into kernel32. No `windows` or
//! `windows-sys` crate is added.

use std::ffi::c_void;
use std::path::Path;
use std::process::Command;
use std::sync::Mutex;
use std::sync::OnceLock;

use super::{Clip, RawByte, TermSize};

const STD_INPUT_HANDLE: u32 = 0xFFFF_FFF6;
const STD_OUTPUT_HANDLE: u32 = 0xFFFF_FFF5;
const STD_ERROR_HANDLE: u32 = 0xFFFF_FFF4;

const ENABLE_PROCESSED_OUTPUT: u32 = 0x0001;
const ENABLE_WRAP_AT_EOL_OUTPUT: u32 = 0x0002;
const ENABLE_VIRTUAL_TERMINAL_PROCESSING: u32 = 0x0004;

const ENABLE_PROCESSED_INPUT: u32 = 0x0001;
const ENABLE_LINE_INPUT: u32 = 0x0002;
const ENABLE_ECHO_INPUT: u32 = 0x0004;
const ENABLE_EXTENDED_FLAGS: u32 = 0x0080;
const ENABLE_VIRTUAL_TERMINAL_INPUT: u32 = 0x0200;

const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
const WAIT_OBJECT_0: u32 = 0;
const KEY_EVENT: u16 = 0x0001;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetStdHandle(n: u32) -> *mut c_void;
    fn GetConsoleMode(h: *mut c_void, mode: *mut u32) -> i32;
    fn SetConsoleMode(h: *mut c_void, mode: u32) -> i32;
    fn ReadConsoleW(h: *mut c_void, buf: *mut u16, len: u32, read: *mut u32, _: *mut c_void)
    -> i32;
    fn PeekConsoleInputW(
        h: *mut c_void,
        record: *mut ConsoleInputRecord,
        len: u32,
        read: *mut u32,
    ) -> i32;
    fn ReadConsoleInputW(
        h: *mut c_void,
        record: *mut ConsoleInputRecord,
        len: u32,
        read: *mut u32,
    ) -> i32;
    fn GetConsoleScreenBufferInfo(h: *mut c_void, info: *mut ConsoleScreenBufferInfo) -> i32;
    fn SetConsoleWindowInfo(h: *mut c_void, absolute: i32, window: *const SmallRect) -> i32;
    fn SetConsoleCtrlHandler(handler: Option<extern "system" fn(u32) -> i32>, add: i32) -> i32;
    fn WaitForSingleObject(h: *mut c_void, ms: u32) -> u32;
}

#[repr(C)]
struct ConsoleCoord {
    x: i16,
    y: i16,
}

#[repr(C)]
struct SmallRect {
    left: i16,
    top: i16,
    right: i16,
    bottom: i16,
}

#[repr(C)]
struct ConsoleScreenBufferInfo {
    size: ConsoleCoord,
    cursor_position: ConsoleCoord,
    attributes: u16,
    window: SmallRect,
    maximum_window_size: ConsoleCoord,
}

/// INPUT_RECORD has a WORD event type, natural alignment, and a 16-byte
/// event union. For KEY_EVENT its first DWORD is the key-down BOOL.
#[repr(C)]
struct ConsoleInputRecord {
    event_type: u16,
    padding: u16,
    event: [u32; 4],
}

/// Win32 raw terminal state.
pub struct RawTerm {
    handle: *mut c_void,
    saved_mode: u32,
    active: bool,
    pending: Option<u16>,
    queue: std::collections::VecDeque<u8>,
}

// The console input handle is process-global and this RawTerm instance is
// moved into the KeyWatcher thread for exclusive single-threaded access.
unsafe impl Send for RawTerm {}

impl RawTerm {
    pub fn acquire(_vtime: u8, _vmin: u8) -> Option<RawTerm> {
        let handle = console_input_handle()?;
        let mut saved_mode = 0;
        if unsafe { GetConsoleMode(handle, &mut saved_mode) } == 0 {
            return None;
        }
        let raw_mode = (saved_mode
            & !(ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT | ENABLE_PROCESSED_INPUT))
            | ENABLE_EXTENDED_FLAGS
            | ENABLE_VIRTUAL_TERMINAL_INPUT;
        if unsafe { SetConsoleMode(handle, raw_mode) } == 0 {
            return None;
        }
        Some(RawTerm {
            handle,
            saved_mode,
            active: true,
            pending: None,
            queue: std::collections::VecDeque::new(),
        })
    }

    pub fn acquire_console(vtime: u8, vmin: u8) -> Option<RawTerm> {
        Self::acquire(vtime, vmin)
    }

    pub fn next_byte(&mut self) -> RawByte {
        if let Some(b) = self.queue.pop_front() {
            return RawByte::Key(b);
        }
        let Some(unit) = self.read_code_unit() else {
            return RawByte::Timeout;
        };
        self.push_unit(unit)
    }

    fn read_code_unit(&mut self) -> Option<u16> {
        let start = std::time::Instant::now();
        loop {
            let remaining = 100u32.saturating_sub(start.elapsed().as_millis() as u32);
            if remaining == 0
                || unsafe { WaitForSingleObject(self.handle, remaining) } != WAIT_OBJECT_0
            {
                return None;
            }
            // The wait handle is signaled for every console input record,
            // including resize, focus and key-up events. ReadConsoleW filters
            // those records and can then block awaiting an actual character.
            // Remove non-character events without extending the poll deadline.
            let mut record = ConsoleInputRecord {
                event_type: 0,
                padding: 0,
                event: [0; 4],
            };
            let mut read = 0;
            if unsafe { PeekConsoleInputW(self.handle, &mut record, 1, &mut read) } == 0
                || read == 0
            {
                return None;
            }
            let virtual_key = (record.event[1] >> 16) as u16;
            let modifier_only = matches!(virtual_key, 0x10..=0x12 | 0x5B..=0x5C | 0xA0..=0xA5)
                && record.event[2] >> 16 == 0;
            if record.event_type != KEY_EVENT || record.event[0] == 0 || modifier_only {
                let _ = unsafe { ReadConsoleInputW(self.handle, &mut record, 1, &mut read) };
                continue;
            }
            let mut unit = 0u16;
            let ok =
                unsafe { ReadConsoleW(self.handle, &mut unit, 1, &mut read, std::ptr::null_mut()) };
            return (ok != 0 && read != 0).then_some(unit);
        }
    }

    fn push_unit(&mut self, unit: u16) -> RawByte {
        if unit < 0x80 {
            return RawByte::Key(unit as u8);
        }
        if let Some(high) = self.pending.take() {
            if (0xDC00..=0xDFFF).contains(&unit) {
                let scalar =
                    0x10000 + (((high as u32 - 0xD800) << 10) | (u32::from(unit) - 0xDC00));
                if let Some(ch) = char::from_u32(scalar) {
                    return self.push_char(ch);
                }
            }
            self.pending = None;
            self.enqueue_char('\u{FFFD}');
            self.enqueue_unit(unit);
            return self.pop_queued_byte();
        }
        if (0xD800..=0xDBFF).contains(&unit) {
            self.pending = Some(unit);
            return self.next_byte();
        }
        if (0xDC00..=0xDFFF).contains(&unit) {
            return self.push_char('\u{FFFD}');
        }
        if let Some(ch) = char::from_u32(u32::from(unit)) {
            self.push_char(ch)
        } else {
            self.push_char('\u{FFFD}')
        }
    }

    fn enqueue_unit(&mut self, unit: u16) {
        if let Some(ch) = char::from_u32(u32::from(unit)) {
            self.enqueue_char(ch);
        } else {
            self.enqueue_char('\u{FFFD}');
        }
    }

    fn enqueue_char(&mut self, ch: char) {
        let mut buf = [0u8; 4];
        let bytes = ch.encode_utf8(&mut buf).as_bytes();
        self.queue.extend(bytes.iter().copied());
    }

    fn push_char(&mut self, ch: char) -> RawByte {
        let mut buf = [0u8; 4];
        let bytes = ch.encode_utf8(&mut buf).as_bytes();
        self.queue.extend(bytes.iter().copied().skip(1));
        RawByte::Key(bytes[0])
    }

    fn pop_queued_byte(&mut self) -> RawByte {
        match self.queue.pop_front() {
            Some(b) => RawByte::Key(b),
            None => RawByte::Timeout,
        }
    }
}

impl Drop for RawTerm {
    fn drop(&mut self) {
        if self.active {
            let _ = unsafe { SetConsoleMode(self.handle, self.saved_mode) };
        }
    }
}

fn console_input_handle() -> Option<*mut c_void> {
    let h = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
    let invalid = h.is_null() || h as usize == usize::MAX;
    (!invalid).then_some(h)
}

/// Whether the user scrolled the console viewport away from the live cursor.
/// While true the TUI defers background writes so continuous output cannot
/// pull the viewport back to the bottom.
pub fn viewport_scrolled_away() -> bool {
    let handle = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
    if handle.is_null() || handle as usize == usize::MAX {
        return false;
    }
    let mut info = unsafe { std::mem::zeroed::<ConsoleScreenBufferInfo>() };
    if unsafe { GetConsoleScreenBufferInfo(handle, &mut info) } == 0 {
        return false;
    }
    let cursor = i32::from(info.cursor_position.y);
    cursor < i32::from(info.window.top) || cursor > i32::from(info.window.bottom)
}

/// Keep the given number of rows below the buffer cursor inside the visible
/// window. Called after a terminal resize shrunk the window: the native
/// console keeps its old viewport top when the height shrinks, which would
/// otherwise leave the inline footer below the visible area.
pub fn ensure_cursor_footer_visible(rows_below_cursor: usize) {
    let handle = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
    if handle.is_null() || handle as usize == usize::MAX {
        return;
    }
    let mut info = unsafe { std::mem::zeroed::<ConsoleScreenBufferInfo>() };
    if unsafe { GetConsoleScreenBufferInfo(handle, &mut info) } == 0 {
        return;
    }
    let height = i32::from(info.window.bottom) - i32::from(info.window.top) + 1;
    let buffer_height = i32::from(info.size.y).max(height);
    let cursor = i32::from(info.cursor_position.y);
    let top = i32::from(info.window.top);
    let bottom = i32::from(info.window.bottom);
    // User input scrolls the viewport back to the composer even when the
    // console cursor was left below a viewport scrolled up for history.
    let desired_bottom = (cursor + rows_below_cursor as i32).min(buffer_height - 1);
    if cursor >= top && desired_bottom <= bottom {
        return;
    }
    let max_top = (buffer_height - height).max(0);
    let new_top = if cursor < top {
        cursor
    } else {
        top + (desired_bottom - bottom)
    };
    let new_top = new_top.clamp(0, max_top);
    let new_bottom = new_top + height - 1;
    let rect = SmallRect {
        left: info.window.left,
        top: new_top as i16,
        right: info.window.right,
        bottom: new_bottom as i16,
    };
    let _ = unsafe { SetConsoleWindowInfo(handle, 1, &rect) };
}

pub fn term_size() -> TermSize {
    let cols = std::env::var("COLUMNS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok());
    let rows = std::env::var("LINES")
        .ok()
        .and_then(|v| v.parse::<usize>().ok());
    let ioctl_size = {
        let h = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
        let invalid = h.is_null() || h as usize == usize::MAX;
        if !invalid {
            let mut info = unsafe { std::mem::zeroed::<ConsoleScreenBufferInfo>() };
            if unsafe { GetConsoleScreenBufferInfo(h, &mut info) } != 0 {
                Some((
                    (i32::from(info.window.right) - i32::from(info.window.left) + 1).max(1)
                        as usize,
                    (i32::from(info.window.bottom) - i32::from(info.window.top) + 1).max(1)
                        as usize,
                ))
            } else {
                None
            }
        } else {
            None
        }
    };
    // the console buffer is the live size; env vars only fall back (see linux)
    let (c, r) = if let Some((ic, ir)) = ioctl_size {
        (ic, ir)
    } else {
        (cols.unwrap_or(80), rows.unwrap_or(24))
    };
    TermSize {
        cols: c.max(1),
        rows: r.max(1),
    }
}

static VT_STATE: OnceLock<Mutex<Option<(u32, u32)>>> = OnceLock::new();

pub fn init_console() {
    let state = VT_STATE.get_or_init(|| Mutex::new(None));
    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_some() {
        return;
    }
    let out = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
    let err = unsafe { GetStdHandle(STD_ERROR_HANDLE) };
    let mut out_valid = !out.is_null() && out as usize != usize::MAX;
    let mut err_valid = !err.is_null() && err as usize != usize::MAX;
    let mut out_mode = 0;
    let mut err_mode = 0;
    if out_valid && unsafe { GetConsoleMode(out, &mut out_mode) } != 0 {
        let enabled = out_mode
            | ENABLE_PROCESSED_OUTPUT
            | ENABLE_VIRTUAL_TERMINAL_PROCESSING
            | ENABLE_WRAP_AT_EOL_OUTPUT;
        let _ = unsafe { SetConsoleMode(out, enabled) };
    } else {
        out_valid = false;
    }
    if err_valid && unsafe { GetConsoleMode(err, &mut err_mode) } != 0 {
        let enabled = err_mode
            | ENABLE_PROCESSED_OUTPUT
            | ENABLE_VIRTUAL_TERMINAL_PROCESSING
            | ENABLE_WRAP_AT_EOL_OUTPUT;
        let _ = unsafe { SetConsoleMode(err, enabled) };
    } else {
        err_valid = false;
    }
    let saved = if out_valid || err_valid {
        Some((out_mode, err_mode))
    } else {
        None
    };
    *guard = saved;
}

pub fn restore_console() {
    let state = VT_STATE.get();
    if let Some(state) = state {
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((out_mode, err_mode)) = guard.take() {
            let out = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
            let err = unsafe { GetStdHandle(STD_ERROR_HANDLE) };
            if (!out.is_null() && out as usize != usize::MAX) && out_mode != 0 {
                let _ = unsafe { SetConsoleMode(out, out_mode) };
            }
            if (!err.is_null() && err as usize != usize::MAX) && err_mode != 0 {
                let _ = unsafe { SetConsoleMode(err, err_mode) };
            }
        }
    }
}

extern "system" fn ctrl_event(_: u32) -> i32 {
    crate::platform::interrupt::request();
    1
}

pub fn install_sigint() {
    let _ = unsafe { SetConsoleCtrlHandler(Some(ctrl_event), 1) };
}

pub fn restore_sigint() {
    let _ = unsafe { SetConsoleCtrlHandler(None, 0) };
    crate::platform::interrupt::clear();
}

/// Create a fresh Windows process group so `taskkill /T` can clean up the
/// whole shell tree on timeout or interrupt.
pub(super) fn configure_shell_command(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    command.creation_flags(CREATE_NEW_PROCESS_GROUP);
}

pub fn kill_process_tree(pid: u32) {
    let _ = Command::new("taskkill")
        .arg("/PID")
        .arg(pid.to_string())
        .arg("/T")
        .arg("/F")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

pub fn default_editor() -> &'static str {
    "notepad"
}

/// Image bytes from the clipboard, if any: PowerShell saves the image to a
/// temp PNG (-STA: clipboard access needs a single-threaded apartment).
pub fn paste_clipboard_image() -> Result<Clip, String> {
    let path = std::env::temp_dir().join(format!("yak-paste-{}.png", std::process::id()));
    let script = format!(
        "Add-Type -AssemblyName System.Windows.Forms; \
         $i = [System.Windows.Forms.Clipboard]::GetImage(); \
         if ($i) {{ $i.Save('{}', [System.Drawing.Imaging.ImageFormat]::Png) }}",
        path.display()
    );
    let ok = Command::new("powershell")
        .args(["-NoProfile", "-STA", "-Command", &script])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !ok {
        let _ = std::fs::remove_file(&path);
        return Err("no image on the clipboard".into());
    }
    let bytes = std::fs::read(&path).unwrap_or_default();
    let _ = std::fs::remove_file(&path);
    if bytes.is_empty() {
        return Err("no image on the clipboard".into());
    }
    Ok(Clip::Bytes(bytes))
}

const SE_FILE_OBJECT: u32 = 1;
const LABEL_SECURITY_INFORMATION: u32 = 0x0010;
const TOKEN_QUERY: u32 = 0x0008;
const TOKEN_INTEGRITY_LEVEL: u32 = 25;

#[link(name = "advapi32")]
unsafe extern "system" {
    fn GetNamedSecurityInfoW(
        object_name: *const u16,
        object_type: u32,
        security_info: u32,
        owner: *mut *mut c_void,
        group: *mut *mut c_void,
        dacl: *mut *mut c_void,
        sacl: *mut *mut c_void,
        security_descriptor: *mut *mut c_void,
    ) -> u32;
    fn SetNamedSecurityInfoW(
        object_name: *const u16,
        object_type: u32,
        security_info: u32,
        owner: *mut c_void,
        group: *mut c_void,
        dacl: *mut c_void,
        sacl: *mut c_void,
    ) -> u32;
    fn OpenProcessToken(process: *mut c_void, desired_access: u32, token: *mut *mut c_void) -> i32;
    fn GetTokenInformation(
        token: *mut c_void,
        class: u32,
        info: *mut c_void,
        length: u32,
        return_length: *mut u32,
    ) -> i32;
    fn GetSidSubAuthority(sid: *mut c_void, index: u32) -> *mut u32;
    fn GetSidSubAuthorityCount(sid: *mut c_void) -> *mut u8;
    fn CloseHandle(handle: *mut c_void) -> i32;
    fn LocalFree(mem: *mut c_void) -> *mut c_void;
}

fn wide_path(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// The last sub-authority of a SID is the integrity RID (0x1000 low,
/// 0x2000 medium, 0x3000 high).
unsafe fn sid_integrity_rid(sid: *mut c_void) -> Option<u32> {
    unsafe {
        if sid.is_null() {
            return None;
        }
        let count = *GetSidSubAuthorityCount(sid) as u32;
        if count == 0 {
            return None;
        }
        Some(*GetSidSubAuthority(sid, count - 1))
    }
}

fn process_integrity_rid() -> Option<u32> {
    unsafe {
        // GetCurrentProcess() always returns this documented pseudo handle.
        let process = -2isize as *mut c_void;
        let mut token = std::ptr::null_mut();
        if OpenProcessToken(process, TOKEN_QUERY, &mut token) == 0 {
            return None;
        }
        let mut needed = 0u32;
        // The sizing call fails on purpose and fills `needed`.
        let _ = GetTokenInformation(
            token,
            TOKEN_INTEGRITY_LEVEL,
            std::ptr::null_mut(),
            0,
            &mut needed,
        );
        let mut rid = None;
        if needed > 0 {
            let mut buffer = vec![0u8; needed as usize];
            if GetTokenInformation(
                token,
                TOKEN_INTEGRITY_LEVEL,
                buffer.as_mut_ptr() as *mut c_void,
                needed,
                &mut needed,
            ) != 0
            {
                // TOKEN_MANDATORY_LABEL opens with the label SID pointer.
                let sid = std::ptr::read(buffer.as_ptr() as *const *mut c_void);
                rid = sid_integrity_rid(sid);
            }
        }
        let _ = CloseHandle(token);
        rid
    }
}

fn object_integrity_rid(path: &Path) -> Option<u32> {
    let wide = wide_path(path);
    unsafe {
        let mut sacl = std::ptr::null_mut();
        let mut security_descriptor = std::ptr::null_mut();
        let status = GetNamedSecurityInfoW(
            wide.as_ptr(),
            SE_FILE_OBJECT,
            LABEL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut sacl,
            &mut security_descriptor,
        );
        if status != 0 || sacl.is_null() {
            if !security_descriptor.is_null() {
                let _ = LocalFree(security_descriptor);
            }
            return None;
        }
        // ACL: revision and size bytes, WORD ACE count at offset 2, ACEs at
        // offset 8. A label SACL's first ACE is SYSTEM_MANDATORY_LABEL_ACE:
        // a 4-byte header and a 4-byte mask before the SID.
        let ace_count = std::ptr::read((sacl as *const u16).add(1));
        let mut rid = None;
        if ace_count > 0 {
            let sid = (sacl as *const u8).add(8).add(8) as *mut c_void;
            rid = sid_integrity_rid(sid);
        }
        let _ = LocalFree(security_descriptor);
        rid
    }
}

fn set_integrity_label(path: &Path, rid: u32) -> bool {
    let wide = wide_path(path);
    // A one-sub-authority SID with identifier authority 16: S-1-16-<rid>.
    let mut sid = [0u8; 12];
    sid[0] = 1; // SID_REVISION
    sid[1] = 1; // sub-authority count
    sid[7] = 16; // identifier authority (the last of its six bytes)
    sid[8..12].copy_from_slice(&rid.to_le_bytes());
    unsafe {
        SetNamedSecurityInfoW(
            wide.as_ptr(),
            SE_FILE_OBJECT,
            LABEL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            sid.as_ptr() as *mut c_void,
        ) == 0
    }
}

/// Lower the mandatory integrity label that blocks a write into `path`.
///
/// A directory labeled above this process's own integrity level denies every
/// write with access denied even when the ACL grants full control — the case
/// when the user directory was created by a more trusted process (an
/// installer, an elevated shell) and yak runs from a restricted terminal.
/// The owner of an object may always rewrite its label, so the repair sets
/// the deepest existing ancestor inside `boundary` (the user profile) to
/// this process's own level and lets creation retry. Everything else — a
/// foreign owner, a directory outside the profile, a matching or missing
/// label — returns `false` and the original error surfaces.
pub fn repair_write_integrity(path: &Path, boundary: &Path) -> bool {
    let Some(target) = path.ancestors().skip(1).find(|p| p.is_dir()) else {
        return false;
    };
    if !target.starts_with(boundary) {
        return false;
    }
    let Some(process_rid) = process_integrity_rid() else {
        return false;
    };
    let Some(object_rid) = object_integrity_rid(&target) else {
        return false;
    };
    if object_rid <= process_rid {
        return false;
    }
    set_integrity_label(&target, process_rid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn run_shell_uses_platform_spec() {
        let outcome = super::super::run_shell_stream(
            "Write-Output hi",
            Path::new("."),
            30,
            &AtomicBool::new(false),
            &mut |_| {},
        );
        assert_eq!(outcome.code, 0);
        assert!(String::from_utf8_lossy(&outcome.stdout).contains("hi"));
        assert!(!outcome.interrupted);
        assert!(!outcome.timed_out);
    }

    #[test]
    fn term_size_is_positive() {
        let size = term_size();
        assert!(size.cols > 0);
        assert!(size.rows > 0);
    }

    #[test]
    fn integrity_repair_round_trips_the_label_and_respects_the_guard() {
        // Windows forbids assigning a label above the caller's own level, so
        // a test process cannot create the blocked state it repairs; what is
        // verifiable here is the FFI read/write pair and the refusal to touch
        // a label at or below the process level. The real blocked-then-healed
        // path was exercised against a trusted installer's directory.
        let Some(process_rid) = process_integrity_rid() else {
            return;
        };
        let dir = crate::core::testutil::scratch_dir("integrity-repair");
        let boundary = match crate::core::paths::home_dir() {
            Some(home) if dir.starts_with(&home) => home,
            // the scratch temp dir must live inside the profile for the
            // boundary check; elsewhere the repair rightly refuses
            _ => return,
        };
        assert!(set_integrity_label(&dir, process_rid));
        assert_eq!(object_integrity_rid(&dir), Some(process_rid));
        let nested = dir.join("blocked");
        // at the process level the label is not the blocker: the repair must
        // leave it alone and report nothing done
        assert!(!repair_write_integrity(&nested, &boundary));
        assert_eq!(object_integrity_rid(&dir), Some(process_rid));
        assert!(std::fs::create_dir_all(&nested).is_ok());
        assert!(std::fs::remove_dir_all(&dir).is_ok());
    }
}
