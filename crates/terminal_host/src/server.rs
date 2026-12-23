use crate::{
    ClientMessage, HostMessage, LaunchOptions, WindowSize, agent_checkpoint, lock_session_startup,
    protocol::{
        LaunchRequest, PROTOCOL_VERSION, read_client_message, read_host_message, write_host_message,
    },
    session_directory,
    shadow_terminal::ShadowTerminal,
    unreachable_socket,
};
use std::{
    ffi::CString,
    fs::{self, File},
    io::{self, Read as _, Write as _},
    mem::MaybeUninit,
    net::Shutdown,
    os::{
        fd::{AsRawFd, FromRawFd as _},
        unix::{
            ffi::OsStrExt as _,
            fs::FileExt as _,
            net::{UnixListener, UnixStream},
            process::{CommandExt as _, ExitStatusExt as _},
        },
    },
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{
        Arc, Condvar, Mutex, PoisonError,
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError},
    },
    time::{Duration, Instant},
};
use util::terminal_agent::{TerminalAgentIntegration, TerminalAgentSession};
use uuid::Uuid;

const PROCESS_POLL_INTERVAL: Duration = Duration::from_millis(100);
const FINAL_OUTPUT_TIMEOUT: Duration = Duration::from_secs(1);
const EXIT_ATTACH_GRACE: Duration = Duration::from_secs(3);
const SOCKET_WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_LAUNCH_BYTES: u64 = 12 * 1024 * 1024;

enum Event {
    Attach(UnixStream),
    Stop(UnixStream),
    Command(u64, ClientMessage),
    Detached(u64),
    Output(Vec<u8>),
    PtyClosed,
    ChildExited(Option<i32>),
    AgentSession {
        session: Option<TerminalAgentSession>,
        warning: Option<String>,
    },
}

struct SessionState {
    written: u64,
    connection: Option<u64>,
    foreground_pid: u32,
    agent_session: Option<Option<TerminalAgentSession>>,
    agent_checkpoint_warning: Option<String>,
    exit_status: Option<Option<i32>>,
    journal_error: Option<String>,
}

struct Session {
    journal: File,
    state: Mutex<SessionState>,
    changed: Condvar,
    child_pid: u32,
    initial_size: WindowSize,
}

impl Session {
    fn update(&self, update: impl FnOnce(&mut SessionState)) {
        update(&mut self.state.lock().unwrap_or_else(PoisonError::into_inner));
        self.changed.notify_all();
    }

    fn record(&self, journal: &mut File, message: HostMessage) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.journal_error.is_some() {
            return;
        }
        match write_host_message(journal, &message)
            .and_then(|()| io::Seek::stream_position(journal))
        {
            Ok(written) => state.written = written,
            Err(error) => {
                state.journal_error = Some(format!("could not retain terminal output: {error}"))
            }
        }
        self.changed.notify_all();
    }
}

struct SocketPath(PathBuf);

impl Drop for SocketPath {
    fn drop(&mut self) {
        match fs::remove_file(&self.0) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => eprintln!("Could not remove PTY socket: {error}"),
        }
    }
}

pub(crate) fn serve(id: Uuid) -> io::Result<()> {
    let mut bytes = Vec::new();
    io::stdin()
        .take(MAX_LAUNCH_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_LAUNCH_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "PTY launch request is too large",
        ));
    }
    let mut options = LaunchOptions::from(serde_json::from_slice::<LaunchRequest>(&bytes)?);
    drop(bytes);
    let directory = session_directory()?;
    let socket_path = directory.join(format!("{id}.sock"));
    let lock = lock_session_startup()?;
    let control_path = directory.join(format!("{id}.ctl"));
    for path in [&control_path, &socket_path] {
        match UnixStream::connect(path) {
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "terminal session already exists",
                ));
            }
            Err(error) if unreachable_socket(&error) => {}
            Err(error) => return Err(error),
        }
    }
    let (listener, _socket_path) =
        bind_socket(socket_path).map_err(|error| startup_error("bind PTY socket", error))?;
    let (control, _control_path) = bind_socket(control_path)
        .map_err(|error| startup_error("bind PTY control socket", error))?;
    drop(lock);

    let mut journal = tempfile::tempfile_in(&directory)
        .map_err(|error| startup_error("create terminal history file", error))?;
    let reader_journal = journal.try_clone()?;
    let (integration, mut reports) = if let Some(helper) = &options.agent_integration {
        let mut integration = TerminalAgentIntegration::new().map_err(io::Error::other)?;
        let reports = integration.track_codex_reports();
        let environment = integration
            .environment_with_helper(
                &options
                    .agent_shell
                    .as_deref()
                    .unwrap_or_else(|| options.program.as_os_str())
                    .to_string_lossy(),
                helper,
            )
            .map_err(io::Error::other)?;
        options.env.extend(
            environment
                .into_iter()
                .map(|(key, value)| (key.into(), value.into())),
        );
        (Some(integration), Some(reports))
    } else {
        (None, None)
    };
    let initial_size = options.size;
    let checkpoint = options.agent_state_path.take();
    let mut shadow = ShadowTerminal::new(
        initial_size,
        std::mem::take(&mut options.colors),
        options.scrolling_history,
        options.alternate_scroll,
    );
    let (master, slave) =
        open_pty(initial_size).map_err(|error| startup_error("open PTY", error))?;
    let mut reader = master.try_clone()?;
    let mut writer = master.try_clone()?;
    let mut child = spawn_shell(options, slave)
        .map_err(|error| startup_error("start terminal shell", error))?;
    let child_pid = child.id();
    let session = Arc::new(Session {
        journal: reader_journal,
        state: Mutex::new(SessionState {
            written: 0,
            connection: None,
            foreground_pid: child_pid,
            agent_session: integration.as_ref().map(|_| None),
            agent_checkpoint_warning: None,
            exit_status: None,
            journal_error: None,
        }),
        changed: Condvar::new(),
        child_pid,
        initial_size,
    });

    if let Err(error) = writeln!(io::stdout(), "READY") {
        if let Err(kill_error) = child.kill() {
            eprintln!("Could not stop shell after PTY startup failed: {kill_error}");
        }
        if let Err(wait_error) = child.wait() {
            eprintln!("Could not wait for shell after PTY startup failed: {wait_error}");
        }
        return Err(error);
    }
    let (events, event_receiver) = mpsc::sync_channel(64);
    let (input, input_receiver) = mpsc::sync_channel::<Vec<u8>>(32);

    let connections = events.clone();
    std::thread::spawn(move || {
        for connection in listener.incoming() {
            match connection {
                Ok(stream) => {
                    if connections.send(Event::Attach(stream)).is_err() {
                        break;
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => {
                    eprintln!("Could not accept PTY connection: {error}");
                    break;
                }
            }
        }
    });
    let control_events = events.clone();
    std::thread::spawn(move || {
        for connection in control.incoming() {
            let mut stream = match connection {
                Ok(stream) => stream,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    eprintln!("Could not accept PTY control connection: {error}");
                    break;
                }
            };
            if let Err(error) = stream.set_read_timeout(Some(FINAL_OUTPUT_TIMEOUT)) {
                eprintln!("Could not set PTY control timeout: {error}");
                continue;
            }
            match read_client_message(&mut stream) {
                Ok(Some(ClientMessage::Terminate)) => {
                    if control_events.send(Event::Stop(stream)).is_err() {
                        break;
                    }
                }
                Ok(_) => {}
                Err(error) => eprintln!("Could not read PTY control request: {error}"),
            }
        }
    });
    let output_events = events.clone();
    std::thread::spawn(move || {
        let mut buffer = [0u8; 16 * 1024];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => {
                    if let Some(reports) = &mut reports {
                        reports.process(&buffer[..read], || foreground_process(&reader));
                    }
                    if output_events
                        .send(Event::Output(buffer[..read].to_vec()))
                        .is_err()
                    {
                        return;
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.raw_os_error() == Some(libc::EIO) => break,
                Err(error) => {
                    eprintln!("Could not read PTY: {error}");
                    break;
                }
            }
        }
        send_event(&output_events, Event::PtyClosed);
    });
    std::thread::spawn(move || {
        for bytes in input_receiver {
            if let Err(error) = writer.write_all(&bytes) {
                eprintln!("Could not write PTY: {error}");
                break;
            }
        }
    });
    let child_events = events.clone();
    std::thread::spawn(move || {
        let status = match child.wait() {
            Ok(status) => Some(status.into_raw()),
            Err(error) => {
                eprintln!("Could not wait for shell: {error}");
                None
            }
        };
        send_event(&child_events, Event::ChildExited(status));
    });
    let (stop_agent_worker, worker_stop) = smol::channel::bounded::<()>(1);
    let agent_worker = integration.map(|mut integration| {
        let agent_events = events.clone();
        std::thread::spawn(move || {
            smol::block_on(async move {
                loop {
                    let result = smol::future::race(
                        async { Some(integration.next_session().await) },
                        async {
                            worker_stop.recv().await.ok();
                            None
                        },
                    )
                    .await;
                    match result {
                        Some(Ok(session)) => {
                            let warning = checkpoint.as_ref().and_then(|path| {
                                agent_checkpoint::save(path, session.as_ref())
                                    .err()
                                    .map(|error| {
                                        let warning =
                                            format!("could not save terminal agent state: {error}");
                                        eprintln!("{warning}");
                                        warning
                                    })
                            });
                            if agent_events
                                .send(Event::AgentSession { session, warning })
                                .is_err()
                            {
                                break;
                            }
                        }
                        Some(Err(error)) => {
                            eprintln!("Could not read terminal agent event: {error:#}");
                            break;
                        }
                        None => break,
                    }
                }
            })
        })
    });
    let result = run_session(
        &session,
        &mut journal,
        master,
        events,
        event_receiver,
        input,
        &mut shadow,
    );
    drop(stop_agent_worker);
    if let Some(worker) = agent_worker
        && worker.join().is_err()
    {
        eprintln!("Terminal agent worker panicked");
    }
    result
}

fn bind_socket(path: PathBuf) -> io::Result<(UnixListener, SocketPath)> {
    match fs::remove_file(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    Ok((UnixListener::bind(&path)?, SocketPath(path)))
}

fn startup_error(operation: &str, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("could not {operation}: {error}"))
}

fn open_pty(size: WindowSize) -> io::Result<(File, File)> {
    let mut master = -1;
    let mut slave = -1;
    let mut size = kernel_size(size);
    if unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut size,
        )
    } == -1
    {
        return Err(io::Error::last_os_error());
    }
    let (master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
    for file in [&master, &slave] {
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
            return Err(io::Error::last_os_error());
        }
    }
    let mut termios = MaybeUninit::uninit();
    if unsafe { libc::tcgetattr(slave.as_raw_fd(), termios.as_mut_ptr()) } == -1 {
        return Err(io::Error::last_os_error());
    }
    let mut termios = unsafe { termios.assume_init() };
    termios.c_iflag |= libc::IUTF8;
    if unsafe { libc::tcsetattr(slave.as_raw_fd(), libc::TCSANOW, &termios) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok((master, slave))
}

fn kernel_size(size: WindowSize) -> libc::winsize {
    libc::winsize {
        ws_row: size.rows.max(1),
        ws_col: size.cols.max(1),
        ws_xpixel: size.cols.saturating_mul(size.cell_width),
        ws_ypixel: size.rows.saturating_mul(size.cell_height),
    }
}

fn spawn_shell(options: LaunchOptions, slave: File) -> io::Result<Child> {
    let cwd = options
        .cwd
        .and_then(|path| CString::new(path.as_os_str().as_bytes()).ok());
    let mut command = Command::new(options.program);
    command
        .args(options.args)
        .envs(options.env)
        .env_remove("DESKTOP_STARTUP_ID")
        .env_remove("XDG_ACTIVATION_TOKEN")
        .stdin(Stdio::from(slave.try_clone()?))
        .stdout(Stdio::from(slave.try_clone()?))
        .stderr(Stdio::from(slave));
    unsafe {
        command.pre_exec(move || {
            if libc::setsid() == -1 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            if let Some(cwd) = &cwd {
                libc::chdir(cwd.as_ptr());
            }
            let mut empty_mask = MaybeUninit::uninit();
            if libc::sigemptyset(empty_mask.as_mut_ptr()) != 0 {
                return Err(io::Error::last_os_error());
            }
            let result =
                libc::pthread_sigmask(libc::SIG_SETMASK, empty_mask.as_ptr(), std::ptr::null_mut());
            if result != 0 {
                return Err(io::Error::from_raw_os_error(result));
            }
            for signal in [
                libc::SIGCHLD,
                libc::SIGHUP,
                libc::SIGINT,
                libc::SIGQUIT,
                libc::SIGTERM,
                libc::SIGALRM,
            ] {
                libc::signal(signal, libc::SIG_DFL);
            }
            Ok(())
        });
    }
    command.spawn()
}

fn run_session(
    session: &Arc<Session>,
    journal: &mut File,
    master: File,
    events: SyncSender<Event>,
    event_receiver: Receiver<Event>,
    input: SyncSender<Vec<u8>>,
    shadow: &mut ShadowTerminal,
) -> io::Result<()> {
    let mut active = None;
    let mut generation = 0;
    let mut foreground_pid = session.child_pid;
    let mut process_checked_at = Instant::now();
    let mut child_exit = None;
    let mut stop_requests = Vec::new();
    let mut pty_closed = false;
    let mut exit_deadline = None;
    let mut current_size = session.initial_size;
    loop {
        match event_receiver.recv_timeout(PROCESS_POLL_INTERVAL) {
            Ok(Event::Attach(mut stream)) => {
                if let Some((id, previous)) = active.as_ref()
                    && peer_closed(previous)
                {
                    let id = *id;
                    detach_if_current(&mut active, session, id);
                }
                if active.is_some() {
                    if let Err(error) = write_host_message(&mut stream, &HostMessage::Busy) {
                        eprintln!("Could not reject competing terminal attachment: {error}");
                    }
                    continue;
                }
                generation += 1;
                let id = generation;
                match attach(session, stream, id, events.clone()) {
                    Ok(stream) => active = Some((id, stream)),
                    Err(error) => eprintln!("Could not attach to PTY: {error}"),
                }
            }
            Ok(Event::Detached(id)) => detach_if_current(&mut active, session, id),
            Ok(Event::Stop(stream)) => {
                if let Some((status, _)) = child_exit {
                    report_termination(stream, status);
                } else {
                    if stop_requests.is_empty() {
                        terminate(&master, session.child_pid);
                    }
                    stop_requests.push(stream);
                }
            }
            Ok(Event::Command(id, command))
                if active
                    .as_ref()
                    .is_some_and(|(active_id, _)| *active_id == id) =>
            {
                match command {
                    ClientMessage::Input(bytes) => {
                        if let Err(error) = input.try_send(bytes) {
                            match error {
                                TrySendError::Full(_) => {
                                    eprintln!("Terminal input queue is full; detaching client");
                                    detach_if_current(&mut active, session, id);
                                }
                                TrySendError::Disconnected(_) => {}
                            }
                        }
                    }
                    ClientMessage::Resize(size) if size != current_size => {
                        if unsafe {
                            libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ, &kernel_size(size))
                        } == -1
                        {
                            eprintln!("Could not resize PTY: {}", io::Error::last_os_error());
                        } else {
                            current_size = size;
                            shadow.resize(size);
                            session.record(journal, HostMessage::Resize(size));
                        }
                    }
                    ClientMessage::Resize(_) => {}
                    ClientMessage::Terminate if child_exit.is_none() => {
                        terminate(&master, session.child_pid)
                    }
                    ClientMessage::Terminate => {}
                    ClientMessage::Detach => detach_if_current(&mut active, session, id),
                    ClientMessage::Clear => {
                        shadow.clear();
                        session.record(journal, HostMessage::Clear);
                    }
                    ClientMessage::SetColors(colors) => shadow.set_colors(colors),
                }
            }
            Ok(Event::Command(_, _)) => {}
            Ok(Event::Output(bytes)) => {
                enqueue_reply(&input, shadow.process(&bytes));
                session.record(journal, HostMessage::Output(bytes));
            }
            Ok(Event::PtyClosed) => pty_closed = true,
            Ok(Event::ChildExited(status)) => {
                child_exit = Some((status, Instant::now()));
                for stream in stop_requests.drain(..) {
                    report_termination(stream, status);
                }
            }
            Ok(Event::AgentSession {
                session: agent_session,
                warning,
            }) => session.update(|state| {
                state.agent_session = Some(agent_session);
                state.agent_checkpoint_warning = warning;
            }),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        enqueue_reply(&input, shadow.complete_sync_if_due());
        if process_checked_at.elapsed() >= PROCESS_POLL_INTERVAL {
            process_checked_at = Instant::now();
            let new_foreground = foreground_process(&master).unwrap_or(session.child_pid);
            if foreground_pid != new_foreground {
                foreground_pid = new_foreground;
                session.update(|state| state.foreground_pid = new_foreground);
            }
        }
        if let Some((status, at)) = child_exit
            && (pty_closed || at.elapsed() >= FINAL_OUTPUT_TIMEOUT)
            && exit_deadline.is_none()
        {
            session.update(|state| state.exit_status = Some(status));
            exit_deadline = Some(Instant::now() + EXIT_ATTACH_GRACE);
        }
        if let Some(deadline) = exit_deadline
            && (Instant::now() >= deadline || active.is_none() && generation != 0)
        {
            break;
        }
    }
    if let Some((id, _)) = active.as_ref() {
        let id = *id;
        detach_if_current(&mut active, session, id);
    }
    Ok(())
}

fn enqueue_reply(input: &SyncSender<Vec<u8>>, reply: Vec<u8>) {
    if !reply.is_empty()
        && let Err(error) = input.try_send(reply)
        && matches!(error, TrySendError::Full(_))
    {
        eprintln!("Terminal input queue is full; could not send terminal reply");
    }
}

fn foreground_process(master: &File) -> Option<u32> {
    let pid = unsafe { libc::tcgetpgrp(master.as_raw_fd()) };
    (pid > 0).then_some(pid as u32)
}

fn peer_closed(stream: &UnixStream) -> bool {
    let mut byte = 0u8;
    let result = unsafe {
        libc::recv(
            stream.as_raw_fd(),
            (&mut byte as *mut u8).cast(),
            1,
            libc::MSG_PEEK | libc::MSG_DONTWAIT,
        )
    };
    result == 0
        || (result == -1 && io::Error::last_os_error().kind() == io::ErrorKind::ConnectionReset)
}

fn terminate(master: &File, shell_pid: u32) {
    for pid in foreground_process(master)
        .filter(|pid| *pid != shell_pid)
        .into_iter()
        .chain([shell_pid])
    {
        if unsafe { libc::killpg(pid as i32, libc::SIGKILL) } != 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::ESRCH) {
                eprintln!("Could not stop terminal process group: {error}");
            }
        }
    }
}

fn report_termination(mut stream: UnixStream, status: Option<i32>) {
    if let Err(error) = write_host_message(&mut stream, &HostMessage::ChildExit(status)) {
        eprintln!("Could not confirm terminal termination: {error}");
    }
}

fn attach(
    session: &Arc<Session>,
    stream: UnixStream,
    id: u64,
    events: SyncSender<Event>,
) -> io::Result<UnixStream> {
    stream.set_write_timeout(Some(SOCKET_WRITE_TIMEOUT))?;
    let mut reader = stream.try_clone()?;
    let mut writer = stream.try_clone()?;
    let replay_length = {
        let mut state = session.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.connection = Some(id);
        state.written
    };
    let reader_events = events.clone();
    std::thread::spawn(move || {
        loop {
            match read_client_message(&mut reader) {
                Ok(Some(command)) => {
                    if reader_events.send(Event::Command(id, command)).is_err() {
                        return;
                    }
                }
                Ok(None) => break,
                Err(error) => {
                    if !matches!(
                        error.kind(),
                        io::ErrorKind::ConnectionReset | io::ErrorKind::BrokenPipe
                    ) {
                        eprintln!("Could not read PTY connection: {error}");
                    }
                    break;
                }
            }
        }
        send_event(&reader_events, Event::Detached(id));
    });
    let session = session.clone();
    std::thread::spawn(move || {
        if let Err(error) = stream_session(&session, &mut writer, id, replay_length)
            && !matches!(
                error.kind(),
                io::ErrorKind::ConnectionReset | io::ErrorKind::BrokenPipe
            )
        {
            eprintln!("Could not stream PTY session: {error}");
        }
        send_event(&events, Event::Detached(id));
    });
    Ok(stream)
}

fn detach_if_current(active: &mut Option<(u64, UnixStream)>, session: &Session, id: u64) {
    if active
        .as_ref()
        .is_none_or(|(active_id, _)| *active_id != id)
    {
        return;
    }
    if let Some((_, stream)) = active.take()
        && let Err(error) = stream.shutdown(Shutdown::Both)
        && error.kind() != io::ErrorKind::NotConnected
    {
        eprintln!("Could not detach terminal connection: {error}");
    }
    session.update(|state| state.connection = None);
}

fn stream_session(
    session: &Session,
    stream: &mut UnixStream,
    id: u64,
    replay_length: u64,
) -> io::Result<()> {
    write_host_message(
        stream,
        &HostMessage::Ready {
            version: PROTOCOL_VERSION,
            child_pid: session.child_pid,
            initial_size: session.initial_size,
        },
    )?;
    let mut journal = JournalReader {
        file: &session.journal,
        offset: 0,
    };
    while journal.offset < replay_length {
        let message = match next_journal_message(&mut journal)? {
            HostMessage::Output(bytes) => HostMessage::ReplayOutput(bytes),
            HostMessage::Resize(size) => HostMessage::ReplayResize(size),
            HostMessage::Clear => HostMessage::Clear,
            _ => return Err(io::Error::other("invalid replay record")),
        };
        write_host_message(stream, &message)?;
    }
    write_host_message(stream, &HostMessage::ReplayComplete)?;
    let mut foreground_pid = None;
    let mut agent_session = None;
    let mut checkpoint_warning = None;
    loop {
        let state = session.state.lock().unwrap_or_else(PoisonError::into_inner);
        let state = session
            .changed
            .wait_while(state, |state| {
                state.connection == Some(id)
                    && state.written == journal.offset
                    && foreground_pid == Some(state.foreground_pid)
                    && agent_session == state.agent_session
                    && checkpoint_warning == state.agent_checkpoint_warning
                    && state.exit_status.is_none()
                    && state.journal_error.is_none()
            })
            .unwrap_or_else(PoisonError::into_inner);
        if state.connection != Some(id) {
            return Ok(());
        }
        let written = state.written;
        let exit_status = state.exit_status;
        let error = state.journal_error.clone();
        let next_foreground = state.foreground_pid;
        let next_agent_session = state.agent_session.clone();
        let next_checkpoint_warning = state.agent_checkpoint_warning.clone();
        drop(state);

        if foreground_pid != Some(next_foreground) {
            write_host_message(stream, &HostMessage::ForegroundPid(next_foreground))?;
            foreground_pid = Some(next_foreground);
        }
        if agent_session != next_agent_session {
            if let Some(agent_session) = &next_agent_session {
                write_host_message(stream, &HostMessage::AgentSession(agent_session.clone()))?;
            }
            agent_session = next_agent_session;
        }
        if checkpoint_warning != next_checkpoint_warning {
            if let Some(warning) = &next_checkpoint_warning {
                write_host_message(stream, &HostMessage::Warning(warning.clone()))?;
            }
            checkpoint_warning = next_checkpoint_warning;
        }
        while journal.offset < written {
            write_host_message(stream, &next_journal_message(&mut journal)?)?;
        }
        if let Some(error) = error {
            return write_host_message(stream, &HostMessage::Error(error));
        }
        if let Some(status) = exit_status {
            return write_host_message(stream, &HostMessage::ChildExit(status));
        }
    }
}

struct JournalReader<'a> {
    file: &'a File,
    offset: u64,
}

impl std::io::Read for JournalReader<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let count = self.file.read_at(bytes, self.offset)?;
        self.offset += count as u64;
        Ok(count)
    }
}

fn next_journal_message(reader: &mut JournalReader<'_>) -> io::Result<HostMessage> {
    read_host_message(reader)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "PTY history truncated"))
}

fn send_event(events: &SyncSender<Event>, event: Event) {
    if events.send(event).is_err() {
        // The receiver has already stopped the host.
    }
}
