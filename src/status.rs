//! Report the program's state to its terminal as OSC 7501, the Program Status
//! Protocol (<https://www.superlogical.com/rex/docs/build/program-status.md>),
//! so a terminal that speaks it (Rex, herdr-core) can show it: a spinner and
//! progress on the tab, a mark when the transfer is done or failed, and a
//! confirmation before closing a pane that is still working.
//!
//! Reports go to `/dev/tty`, so piped or captured output stays clean; without a
//! controlling terminal every report is a silent no-op. Terminals that don't
//! implement OSC 7501 discard it. `NO_PROGRAM_STATUS=1` turns reporting off.

use base64::Engine;
use std::ffi::OsString;
use std::fs::File;
use std::io::Write;
use std::sync::Mutex;

/// Decoded `msg` limit is 2048 bytes; 500 characters fit even at 4 bytes each.
const MAX_MSG_CHARS: usize = 500;

pub struct Status {
    app: &'static str,
    inner: Mutex<Inner>,
}

struct Inner {
    out: Option<File>,
    msg: String,
    progress: Option<u8>,
    last: String,
}

impl Status {
    /// A reporter for `app` that writes to the controlling terminal, or does
    /// nothing if there is none or reporting is off.
    #[must_use]
    pub fn new(app: &'static str) -> Self {
        let out = if enabled(std::env::var_os("NO_PROGRAM_STATUS")) {
            File::options().append(true).open("/dev/tty").ok()
        } else {
            None
        };
        Self::with_output(app, out)
    }

    /// A reporter that reports nothing.
    #[must_use]
    pub fn disabled() -> Self {
        Self::with_output("", None)
    }

    pub(crate) fn with_output(app: &'static str, out: Option<File>) -> Self {
        Self {
            app,
            inner: Mutex::new(Inner {
                out,
                msg: String::new(),
                progress: None,
                last: String::new(),
            }),
        }
    }

    /// Working on `msg`, keeping any progress already reported.
    pub fn working(&self, msg: &str) {
        let mut inner = self.lock();
        inner.msg = sanitize(msg);
        self.emit_working(&mut inner);
    }

    /// Working, `done` of `total` through; reported only as the percentage changes.
    pub fn progress(&self, done: u64, total: u64) {
        if total == 0 {
            return;
        }
        let pct =
            u8::try_from(u128::from(done.min(total)) * 100 / u128::from(total)).unwrap_or(100);
        let mut inner = self.lock();
        if inner.progress != Some(pct) {
            inner.progress = Some(pct);
            self.emit_working(&mut inner);
        }
    }

    pub fn done(&self, msg: &str) {
        self.emit_final("done", msg);
    }

    pub fn error(&self, msg: &str) {
        self.emit_final("error", msg);
    }

    /// Interrupted by the user, per the protocol.
    pub fn idle(&self) {
        self.emit_final("idle", "");
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn emit_working(&self, inner: &mut Inner) {
        let pairs = match inner.progress {
            Some(pct) => format!("state=working:progress={pct}"),
            None => "state=working".to_string(),
        };
        let msg = inner.msg.clone();
        self.emit(inner, &pairs, &msg);
    }

    fn emit_final(&self, state: &str, msg: &str) {
        let mut inner = self.lock();
        self.emit(&mut inner, &format!("state={state}"), &sanitize(msg));
    }

    fn emit(&self, inner: &mut Inner, pairs: &str, msg: &str) {
        let Some(out) = inner.out.as_mut() else {
            return;
        };
        let mut pairs = format!("{pairs}:app={}", self.app);
        if !msg.is_empty() {
            pairs += ":msg=";
            pairs += &base64::engine::general_purpose::STANDARD.encode(msg);
        }
        if pairs == inner.last {
            return;
        }
        // One write, so the report can't interleave with progress bar output
        let _ = out.write_all(format!("\x1b]7501;{pairs}\x1b\\").as_bytes());
        inner.last = pairs;
    }
}

/// Reporting is on unless turned off.
fn enabled(no_status: Option<OsString>) -> bool {
    no_status.is_none_or(|v| v.is_empty())
}

/// One line without control characters, short enough for the `msg` limit.
fn sanitize(msg: &str) -> String {
    msg.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(MAX_MSG_CHARS)
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use tempfile::NamedTempFile;

    /// A reporter writing to a temp file, and a reader for what it wrote.
    pub(crate) fn file_status(app: &'static str) -> (Status, impl Fn() -> String) {
        let file = NamedTempFile::new().unwrap();
        let status = Status::with_output(app, Some(file.reopen().unwrap()));
        (status, move || {
            std::fs::read_to_string(file.path()).unwrap()
        })
    }

    fn report(pairs: &str) -> String {
        format!("\x1b]7501;{pairs}\x1b\\")
    }

    fn b64(s: &str) -> String {
        base64::engine::general_purpose::STANDARD.encode(s)
    }

    #[test]
    fn reports_working_progress_and_done() {
        let (status, read) = file_status("cpx");
        status.working("a => b");
        status.progress(0, 0);
        status.progress(10, 1000);
        status.progress(19, 1000);
        status.working("a => b");
        status.progress(1000, 1000);
        status.done("Copied 1 KiB");
        assert_eq!(
            read(),
            [
                report(&format!("state=working:app=cpx:msg={}", b64("a => b"))),
                report(&format!(
                    "state=working:progress=1:app=cpx:msg={}",
                    b64("a => b")
                )),
                report(&format!(
                    "state=working:progress=100:app=cpx:msg={}",
                    b64("a => b")
                )),
                report(&format!("state=done:app=cpx:msg={}", b64("Copied 1 KiB"))),
            ]
            .concat()
        );
    }

    #[test]
    fn reports_idle_and_error_with_a_clean_one_line_msg() {
        let (status, read) = file_status("mvx");
        status.idle();
        status.error(&format!("bad\npath\x1b[31m{}", "x".repeat(600)));
        let want_msg = format!("bad path [31m{}", "x".repeat(MAX_MSG_CHARS - 13));
        assert_eq!(
            read(),
            report("state=idle:app=mvx")
                + &report(&format!("state=error:app=mvx:msg={}", b64(&want_msg)))
        );
    }

    #[test]
    fn enabled_unless_turned_off() {
        assert!(enabled(None));
        assert!(enabled(Some("".into())));
        assert!(!enabled(Some("1".into())));
    }
}
