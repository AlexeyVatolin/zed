use super::TerminalAgentSession;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use sha2::{Digest as _, Sha256};
use std::time::{SystemTime, UNIX_EPOCH};
use subtle::ConstantTimeEq as _;
use uuid::Uuid;

const PREFIX: &[u8] = b"\x1b]7577;";
const MAX_REPORT: usize = 2048;

pub(super) struct Report {
    body: String,
    foreground: u32,
}

/// Recognize Codex's OSC 7577 frames on the live PTY only. The regular
/// terminal parser does not expose unknown OSCs, and replaying the journal
/// must never change a binding.
pub struct CodexReports {
    pending: Vec<u8>,
    sender: smol::channel::Sender<Report>,
}

impl CodexReports {
    pub(super) fn new(sender: smol::channel::Sender<Report>) -> Self {
        Self {
            pending: Vec::new(),
            sender,
        }
    }

    pub fn process(&mut self, bytes: &[u8], foreground: impl Fn() -> Option<u32>) {
        if self.pending.is_empty() && !bytes.contains(&0x1b) {
            return;
        }
        for &byte in bytes {
            if self.pending.len() < PREFIX.len() {
                if PREFIX.get(self.pending.len()) == Some(&byte) {
                    self.pending.push(byte);
                } else {
                    self.pending.clear();
                    if byte == 0x1b {
                        self.pending.push(byte);
                    }
                }
                continue;
            }
            if self.pending.last() == Some(&0x1b) {
                if byte == b'\\'
                    && let Some(body) = self.pending.get(PREFIX.len()..self.pending.len() - 1)
                    && let Ok(body) = std::str::from_utf8(body)
                    && let Some(foreground) = foreground()
                {
                    // Don't block PTY reads if the worker is saving a checkpoint.
                    if self
                        .sender
                        .force_send(Report {
                            body: body.to_owned(),
                            foreground,
                        })
                        .is_err()
                    {
                        return;
                    }
                }
                self.pending.clear();
                if byte == b']' {
                    self.pending.extend_from_slice(b"\x1b]");
                }
            } else if self.pending.len() < MAX_REPORT - 1
                && (byte.is_ascii_graphic() || byte == 0x1b)
            {
                self.pending.push(byte);
            } else {
                self.pending.clear();
            }
        }
    }
}

pub(super) struct Registration {
    token: String,
    last_time: u64,
    pid: Option<i32>,
}

impl Registration {
    pub(super) fn new(token: String) -> Self {
        Self {
            token,
            last_time: 0,
            pid: None,
        }
    }

    pub(super) fn active(&self) -> bool {
        self.pid.is_some()
    }

    pub(super) fn apply(&mut self, report: Report, session: &mut TerminalAgentSession) -> bool {
        let Ok(now) = SystemTime::now().duration_since(UNIX_EPOCH) else {
            return false;
        };
        let Some((pid, time, id)) = self.verify(&report.body, now.as_secs()) else {
            return false;
        };
        // The wrapper is normally the process group leader, not the TUI.
        if unsafe { libc::getpgid(pid) } != report.foreground as i32 {
            return false;
        }
        self.pid = Some(pid);
        self.last_time = time;
        if session.session_id == id {
            return false;
        }
        session.session_id = id;
        true
    }

    fn verify(&self, frame: &str, now: u64) -> Option<(i32, u64, Option<String>)> {
        let (body, mac) = frame.rsplit_once(":mac=")?;
        let digest = Sha256::new_with_prefix(body)
            .chain_update(b":")
            .chain_update(&self.token)
            .finalize();
        if !bool::from(format!("{digest:x}").as_bytes().ct_eq(mac.as_bytes())) {
            return None;
        }
        let mut fields = body.split(':');
        let pid = fields.next()?.strip_prefix("pid=")?.parse::<i32>().ok()?;
        let time = fields.next()?.strip_prefix("time=")?.parse::<u64>().ok()?;
        if pid <= 0
            || self.pid.is_some_and(|owner| owner != pid)
            || now.abs_diff(time) > 60
            || time < self.last_time
        {
            return None;
        }
        let action = fields.next()?;
        if action == "clear=1" && fields.next().is_none() {
            return Some((pid, time, None));
        }
        // This is not a general command launcher. Only extract the canonical
        // UUID. Never run an executable, directory or flags from PTY output.
        let mut argv = action.strip_prefix("argv=")?.split(',');
        let executable = STANDARD.decode(argv.next()?).ok()?;
        let executable = std::str::from_utf8(&executable).ok()?;
        if !executable.starts_with('/')
            || executable.chars().any(char::is_control)
            || STANDARD.decode(argv.next()?).ok()? != b"resume"
        {
            return None;
        }
        let id = STANDARD.decode(argv.next()?).ok()?;
        let id = Uuid::parse_str(std::str::from_utf8(&id).ok()?)
            .ok()?
            .to_string();
        if let Some(cwd) = fields.next() {
            let cwd = STANDARD.decode(cwd.strip_prefix("cwd=")?).ok()?;
            if !cwd.starts_with(b"/")
                || std::str::from_utf8(&cwd)
                    .ok()?
                    .chars()
                    .any(char::is_control)
            {
                return None;
            }
        }
        if argv.next().is_some() || fields.next().is_some() {
            return None;
        }
        Some((pid, time, Some(id)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal_agent::TerminalAgent;
    use std::process;

    fn signed(token: &str, time: u64, action: &str) -> String {
        let body = format!("pid={}:time={time}:{action}", process::id());
        let mac = Sha256::digest(format!("{body}:{token}"));
        format!("{body}:mac={mac:x}")
    }

    fn resume(id: &str) -> String {
        format!(
            "argv={},{},{}:cwd={}",
            STANDARD.encode("/bin/codex"),
            STANDARD.encode("resume"),
            STANDARD.encode(id),
            STANDARD.encode("/ignored")
        )
    }

    #[test]
    fn only_accepts_fresh_authenticated_codex_resume_or_clear() {
        let mut registration = Registration::new("test".into());
        let id = Uuid::new_v4().to_string();
        let action = resume(&id);
        let valid = signed("test", 100, &action);
        assert_eq!(
            registration.verify(&valid, 100),
            Some((process::id() as i32, 100, Some(id)))
        );
        for invalid in [
            signed("other", 100, &action),
            signed("test", 39, &action),
            signed("test", 161, &action),
            signed("test", 100, &resume("x; echo attack")),
            signed("test", 100, &action.replace("cmVzdW1l", "ZXhlYw==")),
            signed("test", 100, &action.replace(":cwd=", ",YQ==:cwd=")),
            signed("test", 100, &format!("{action}:clear=1")),
            signed("test", 100, "clear=1:clear=1"),
            valid.replace("time=100", "time=101"),
        ] {
            assert!(registration.verify(&invalid, 100).is_none());
        }
        registration.last_time = 101;
        assert!(registration.verify(&valid, 101).is_none());
    }

    #[test]
    fn live_reports_switch_and_clear_only_the_owning_terminal() -> anyhow::Result<()> {
        let (sender, receiver) = smol::channel::bounded(16);
        let mut parser = CodexReports::new(sender);
        let mut registration = Registration::new("test".into());
        let mut session = TerminalAgentSession {
            agent: TerminalAgent::Codex,
            session_id: None,
            working_directory: "/project".into(),
        };
        let time = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let foreground = unsafe { libc::getpgrp() } as u32;
        let first = Uuid::new_v4().to_string();
        let second = Uuid::new_v4().to_string();
        for expected in [Some(first), None, Some(second)] {
            let action = expected
                .as_deref()
                .map(resume)
                .unwrap_or_else(|| "clear=1".into());
            let frame = format!(
                "noise\x1b]0;title\x07\x1b]7577;{}\x1b\\",
                signed("test", time, &action)
            );
            parser.process(frame.as_bytes(), || Some(0));
            assert!(!registration.apply(receiver.try_recv()?, &mut session));
            for chunk in frame.as_bytes().chunks(1) {
                parser.process(chunk, || Some(foreground));
            }
            assert!(registration.apply(receiver.try_recv()?, &mut session));
            assert_eq!(session.session_id, expected);
            assert_eq!(session.working_directory, std::path::Path::new("/project"));
        }
        parser.process(
            format!("\x1b]7577;{}\x1b\\", "x".repeat(MAX_REPORT)).as_bytes(),
            || Some(foreground),
        );
        assert!(receiver.is_empty());
        Ok(())
    }
}
