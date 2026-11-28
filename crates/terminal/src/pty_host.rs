use std::{
    io,
    net::Shutdown,
    os::{
        fd::AsRawFd,
        unix::{net::UnixStream, process::ExitStatusExt as _},
    },
    process::ExitStatus,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
        mpsc,
    },
    thread,
    time::Instant,
};

use futures::channel::mpsc::UnboundedSender;
use gpui::{Bounds, Size, px};
use parking_lot::Mutex;
use terminal_host::{ClientMessage, HostConnection, HostMessage, WindowSize};

use crate::{
    PtyEvent, TerminalBackendEvent, TerminalBounds,
    alacritty::{AlacrittyTermLock, OutputParser, ReplayEvents, clear_saved_screen, resize},
};

pub(super) struct HostedPtySender {
    messages: mpsc::Sender<ClientMessage>,
}

impl HostedPtySender {
    pub(super) fn new(
        mut connection: HostConnection,
        foreground_pid: Arc<AtomicU32>,
        term: Arc<AlacrittyTermLock>,
        replay: Arc<Mutex<ReplayEvents>>,
        events: UnboundedSender<PtyEvent>,
    ) -> io::Result<Self> {
        let mut parser = OutputParser::new();
        let reattaching = replay.lock().active;
        if reattaching {
            let outcome = receive(
                &mut connection.stream,
                &mut parser,
                &foreground_pid,
                &term,
                &replay,
                &events,
                true,
            )?;
            if outcome != ReceiveOutcome::ReplayComplete {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "PTY host closed the connection before replay completed",
                ));
            }
        }

        let (messages, pending) = mpsc::channel();
        let mut input = connection.stream.try_clone()?;
        let sender = Self { messages };
        thread::Builder::new()
            .name("PTY host input".into())
            .spawn(move || {
                for message in pending {
                    if let Err(error) = terminal_host::write_client_message(&mut input, &message) {
                        log::debug!("Failed to write to the PTY host: {error}");
                        if let Err(error) = input.shutdown(Shutdown::Both) {
                            log::debug!("Failed to close the PTY host connection: {error}");
                        }
                        return;
                    }
                }
                if let Err(error) = input.shutdown(Shutdown::Write) {
                    log::debug!("Failed to close the PTY host input: {error}");
                }
            })?;
        thread::Builder::new()
            .name("PTY host output".into())
            .spawn(move || {
                match receive(
                    &mut connection.stream,
                    &mut parser,
                    &foreground_pid,
                    &term,
                    &replay,
                    &events,
                    false,
                ) {
                    Ok(ReceiveOutcome::ChildExited) => return,
                    Ok(_) => log::debug!("The PTY host connection closed"),
                    Err(error) => log::warn!("Failed to read from the PTY host: {error}"),
                }
                if let Err(error) = events.unbounded_send(PtyEvent::HostedDisconnected) {
                    log::debug!("The disconnected PTY has no view: {error}");
                }
            })?;
        Ok(sender)
    }

    pub(super) fn write_input(&self, input: &[u8]) {
        for chunk in input.chunks(terminal_host::MAX_FRAME_SIZE) {
            if !self.send(ClientMessage::Input(chunk.to_vec())) {
                break;
            }
        }
    }

    pub(super) fn resize(&self, bounds: TerminalBounds) {
        self.send(ClientMessage::Resize(window_size(bounds)));
    }

    pub(super) fn clear(&self) -> bool {
        self.send(ClientMessage::Clear)
    }

    pub(super) fn detach(&self) {
        self.send(ClientMessage::Detach);
    }

    pub(super) fn set_colors(&self, colors: Vec<[u8; 3]>) {
        self.send(ClientMessage::SetColors(colors));
    }

    fn send(&self, message: ClientMessage) -> bool {
        if let Err(error) = self.messages.send(message) {
            log::debug!("The PTY host connection is closed: {error}");
            return false;
        }
        true
    }
}

pub(super) fn window_size(bounds: TerminalBounds) -> WindowSize {
    WindowSize {
        rows: bounds.num_lines() as u16,
        cols: bounds.num_columns() as u16,
        cell_width: f32::from(bounds.cell_width()) as u16,
        cell_height: f32::from(bounds.line_height()) as u16,
    }
}

pub(super) fn colors(theme: &theme::Theme) -> Vec<[u8; 3]> {
    (0..=268)
        .map(|index| {
            let crate::Rgb { r, g, b } = crate::to_vte_rgb(crate::get_color_at_index(index, theme));
            [r, g, b]
        })
        .collect()
}

#[cfg(target_os = "macos")]
pub(super) fn system_shell() -> (String, Vec<String>) {
    let shell = util::shell::get_system_shell();
    let Ok(user) = std::env::var("USER") else {
        return (shell, vec!["-l".to_owned()]);
    };
    let login_flags = if std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .is_some_and(|home| home.join(".hushlogin").exists())
    {
        "-qflp"
    } else {
        "-flp"
    };
    let login_name = format!("-{}", shell.rsplit('/').next().unwrap_or(&shell));
    (
        "/usr/bin/login".to_owned(),
        vec![
            login_flags.to_owned(),
            user,
            "/bin/zsh".to_owned(),
            "-fc".to_owned(),
            "exec -a \"$1\" \"$2\"".to_owned(),
            "zed-pty-host".to_owned(),
            login_name,
            shell,
        ],
    )
}

#[cfg(not(target_os = "macos"))]
pub(super) fn system_shell() -> (String, Vec<String>) {
    (util::shell::get_system_shell(), Vec::new())
}

pub(super) fn terminal_bounds(size: WindowSize) -> TerminalBounds {
    let width = f32::from(size.cell_width.max(1));
    let height = f32::from(size.cell_height.max(1));
    TerminalBounds::new(
        px(height),
        px(width),
        Bounds {
            origin: Default::default(),
            size: Size {
                width: px(f32::from(size.cols.max(1)) * width),
                height: px(f32::from(size.rows.max(1)) * height),
            },
        },
    )
}

#[derive(PartialEq, Eq)]
enum ReceiveOutcome {
    ReplayComplete,
    ChildExited,
    Disconnected,
}

fn receive(
    stream: &mut UnixStream,
    parser: &mut OutputParser,
    foreground_pid: &AtomicU32,
    term: &AlacrittyTermLock,
    replay: &Mutex<ReplayEvents>,
    events: &UnboundedSender<PtyEvent>,
    stop_after_replay: bool,
) -> io::Result<ReceiveOutcome> {
    loop {
        if let Some(deadline) = parser.sync_deadline()
            && !wait_until_readable(stream, deadline)?
        {
            parser.stop_sync(&mut term.lock());
            wakeup(events);
        }

        let Some(message) = terminal_host::read_host_message(stream)? else {
            return Ok(ReceiveOutcome::Disconnected);
        };
        match message {
            HostMessage::ReplayOutput(bytes) | HostMessage::Output(bytes) => {
                if parser.advance_hosted(&mut term.lock(), &bytes) && !replay.lock().active {
                    wakeup(events);
                }
            }
            HostMessage::ReplayResize(size) | HostMessage::Resize(size) => {
                resize(&mut term.lock(), terminal_bounds(size));
                if !replay.lock().active {
                    wakeup(events);
                }
            }
            HostMessage::Clear => {
                clear_saved_screen(&mut term.lock());
                if !replay.lock().active {
                    wakeup(events);
                }
            }
            HostMessage::ReplayComplete => {
                let mut replay = replay.lock();
                replay.active = false;
                if let Some(title) = replay.title.take() {
                    send_backend_event(events, title);
                }
                send_backend_event(events, TerminalBackendEvent::CursorBlinkingChange);
                wakeup(events);
                if stop_after_replay {
                    return Ok(ReceiveOutcome::ReplayComplete);
                }
            }
            HostMessage::ForegroundPid(pid) => {
                foreground_pid.store(pid, Ordering::Relaxed);
                wakeup(events);
            }
            HostMessage::AgentSession(session) => {
                if events
                    .unbounded_send(PtyEvent::HostedAgentSession(session))
                    .is_err()
                {
                    return Ok(ReceiveOutcome::Disconnected);
                }
            }
            HostMessage::ChildExit(status) => {
                parser.stop_sync(&mut term.lock());
                wakeup(events);
                events
                    .unbounded_send(PtyEvent::HostedChildExit(status.map(ExitStatus::from_raw)))
                    .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "PTY view closed"))?;
                return Ok(ReceiveOutcome::ChildExited);
            }
            HostMessage::Error(message) => return Err(io::Error::other(message)),
            HostMessage::Warning(message) => log::warn!("PTY host: {message}"),
            HostMessage::Ready { .. } | HostMessage::Busy => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Unexpected PTY host handshake",
                ));
            }
        }
    }
}

fn wakeup(events: &UnboundedSender<PtyEvent>) {
    send_backend_event(events, TerminalBackendEvent::Wakeup);
}

fn send_backend_event(events: &UnboundedSender<PtyEvent>, event: TerminalBackendEvent) {
    if let Err(error) = events.unbounded_send(PtyEvent::Event(event, 0)) {
        log::trace!("The PTY has no view: {error}");
    }
}

fn wait_until_readable(stream: &UnixStream, deadline: Instant) -> io::Result<bool> {
    let mut descriptor = libc::pollfd {
        fd: stream.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        let duration = deadline.saturating_duration_since(Instant::now());
        let timeout = i32::try_from(duration.as_nanos().div_ceil(1_000_000)).unwrap_or(i32::MAX);
        let ready = unsafe { libc::poll(&mut descriptor, 1, timeout) };
        if ready >= 0 {
            return Ok(ready > 0);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

#[cfg(test)]
mod tests {
    use alacritty_terminal::term::TermMode;
    use futures::{FutureExt as _, StreamExt as _, channel::mpsc::unbounded};

    use crate::{
        alacritty::{content_text, new_hosted_term, pty_term_config},
        terminal_settings::{AlternateScroll, CursorShape},
    };

    use super::*;

    #[test]
    fn replay_keeps_tui_state_without_replaying_terminal_side_effects() {
        let (events, mut receiver) = unbounded();
        let replay = Arc::new(Mutex::new(ReplayEvents {
            active: true,
            title: None,
        }));
        let term = new_hosted_term(
            &pty_term_config(100, CursorShape::Block),
            TerminalBounds::default(),
            events,
            AlternateScroll::On,
            replay.clone(),
        );
        let mut parser = OutputParser::new();

        parser.advance(
            &mut term.lock(),
            b"shell line\r\n\x1b]0;older title\x07\x1b]0;current title\x07\x1b[6n\x07\x1b[?1049h\x1b[?1006h\xc3",
        );
        assert!(receiver.next().now_or_never().is_none());
        assert!(matches!(
            replay.lock().title.as_ref(),
            Some(TerminalBackendEvent::Title(title)) if title == "current title"
        ));
        assert!(
            term.lock()
                .mode()
                .contains(TermMode::ALT_SCREEN | TermMode::SGR_MOUSE)
        );

        replay.lock().active = false;
        parser.advance(&mut term.lock(), b"\xa9\x07");
        assert!(content_text(&term.lock()).contains('é'));
        assert!(matches!(
            receiver.next().now_or_never(),
            Some(Some(PtyEvent::Event(TerminalBackendEvent::Bell, 0)))
        ));
        parser.advance(&mut term.lock(), b"\x1b[?1049l");
        assert!(content_text(&term.lock()).contains("shell line"));
    }
}
