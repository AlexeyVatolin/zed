#![cfg(unix)]

mod agent_checkpoint;
mod protocol;
mod server;
mod shadow_terminal;

pub use protocol::{
    ClientMessage, HostMessage, MAX_FRAME_SIZE, WindowSize, read_host_message, write_client_message,
};

use protocol::{LaunchRequest, PROTOCOL_VERSION};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufRead, Write as _},
    os::{
        fd::AsRawFd as _,
        unix::{
            fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _},
            net::UnixStream,
            process::CommandExt as _,
        },
    },
    path::PathBuf,
    process::{Command, Stdio},
    time::{Duration, Instant},
};
use uuid::Uuid;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub struct LaunchOptions {
    pub program: PathBuf,
    pub args: Vec<std::ffi::OsString>,
    pub cwd: Option<PathBuf>,
    pub env: Vec<(std::ffi::OsString, std::ffi::OsString)>,
    pub size: WindowSize,
    pub agent_integration: Option<PathBuf>,
    pub agent_shell: Option<std::ffi::OsString>,
    pub agent_state_path: Option<PathBuf>,
    pub colors: Vec<[u8; 3]>,
    pub scrolling_history: usize,
    pub alternate_scroll: bool,
}

pub struct HostConnection {
    pub stream: UnixStream,
    pub child_pid: u32,
    pub initial_size: WindowSize,
}

impl HostConnection {
    pub fn connect(id: Uuid) -> io::Result<Option<Self>> {
        let Some(stream) = connect_socket(&session_directory()?.join(format!("{id}.sock")))? else {
            return Ok(None);
        };
        stream.set_read_timeout(Some(CONNECT_TIMEOUT))?;
        let connection = match read_host_message(&mut &stream)? {
            Some(HostMessage::Ready {
                version,
                child_pid,
                initial_size,
            }) => {
                if version != PROTOCOL_VERSION {
                    return Err(io::Error::other(format!(
                        "incompatible PTY host protocol {version}"
                    )));
                }
                Self {
                    stream,
                    child_pid,
                    initial_size,
                }
            }
            Some(HostMessage::Busy) => {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "terminal already has an attached window",
                ));
            }
            Some(HostMessage::Error(error)) => return Err(io::Error::other(error)),
            _ => {
                return Err(io::Error::other(
                    "PTY host closed the connection before its handshake",
                ));
            }
        };
        connection.stream.set_read_timeout(None)?;
        Ok(Some(connection))
    }

    pub fn terminate(id: Uuid) -> io::Result<()> {
        let directory = session_directory()?;
        let control_path = directory.join(format!("{id}.ctl"));
        let terminal_path = directory.join(format!("{id}.sock"));
        let deadline = Instant::now() + Duration::from_millis(500);
        loop {
            let result = if let Some(mut stream) = connect_socket(&control_path)? {
                stream.set_read_timeout(Some(CONNECT_TIMEOUT))?;
                stream.set_write_timeout(Some(CONNECT_TIMEOUT))?;
                write_client_message(&mut stream, &ClientMessage::Terminate)
                    .and_then(|()| read_host_message(&mut stream))
            } else if connect_socket(&terminal_path)?.is_none() {
                return Ok(());
            } else {
                Ok(None)
            };
            match result {
                Ok(Some(HostMessage::ChildExit(_))) => return Ok(()),
                Ok(Some(HostMessage::Error(error))) => return Err(io::Error::other(error)),
                Ok(None) if Instant::now() < deadline => {}
                Err(error)
                    if Instant::now() < deadline
                        && matches!(
                            error.kind(),
                            io::ErrorKind::BrokenPipe
                                | io::ErrorKind::ConnectionReset
                                | io::ErrorKind::UnexpectedEof
                        ) => {}
                Err(error) => return Err(error),
                _ => {
                    return Err(io::Error::other(
                        "PTY host closed before confirming termination",
                    ));
                }
            }
            // A concurrent stop may have exited between connect and acknowledgement.
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub fn spawn(id: Uuid, options: LaunchOptions) -> io::Result<Self> {
        let request = LaunchRequest::from(options);
        let mut command = Command::new(host_program()?);
        command
            .arg("--serve")
            .arg(id.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command.spawn()?;
        let launch = (|| {
            let mut input = child
                .stdin
                .take()
                .ok_or_else(|| io::Error::other("missing PTY host startup pipe"))?;
            serde_json::to_writer(&mut input, &request)?;
            input.flush()?;
            drop(input);
            let output = child
                .stdout
                .take()
                .ok_or_else(|| io::Error::other("missing PTY host response pipe"))?;
            let mut poll_fd = libc::pollfd {
                fd: output.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let ready = unsafe { libc::poll(&mut poll_fd, 1, CONNECT_TIMEOUT.as_millis() as i32) };
            if ready < 0 {
                return Err(io::Error::last_os_error());
            }
            if ready == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "PTY host startup timed out",
                ));
            }
            let mut response = String::new();
            io::BufReader::new(output).read_line(&mut response)?;
            match response.trim_end() {
                "READY" => Ok(()),
                "EXISTS" => Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "terminal session already exists",
                )),
                response => Err(io::Error::other(
                    response
                        .strip_prefix("ERROR ")
                        .filter(|error| !error.is_empty())
                        .unwrap_or("PTY host exited while starting")
                        .to_owned(),
                )),
            }
        })();
        if launch
            .as_ref()
            .is_err_and(|error| error.kind() != io::ErrorKind::AlreadyExists)
        {
            if let Err(error) = child.kill() {
                eprintln!("Could not stop failing PTY host: {error}");
            }
        }
        std::thread::spawn(move || {
            if let Err(error) = child.wait() {
                eprintln!("Could not wait for PTY host: {error}");
            }
        });
        launch?;
        Self::connect(id)?.ok_or_else(|| io::Error::other("PTY host exited before attach"))
    }
}

pub fn available() -> bool {
    host_program().is_ok()
}

fn host_program() -> io::Result<PathBuf> {
    let path = match std::env::var_os("ZED_PTY_HOST") {
        Some(path) => PathBuf::from(path),
        None => std::env::current_exe()?.with_file_name("zed-pty-host"),
    };
    if fs::metadata(&path).is_ok_and(|metadata| metadata.is_file() && metadata.mode() & 0o111 != 0)
    {
        Ok(path)
    } else {
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("PTY host executable not found: {}", path.display()),
        ))
    }
}

fn unreachable_socket(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
    )
}

fn connect_socket(path: &std::path::Path) -> io::Result<Option<UnixStream>> {
    let first = UnixStream::connect(path);
    let result = match first {
        Err(error) if unreachable_socket(&error) => {
            let _lock = lock_session_startup()?;
            UnixStream::connect(path)
        }
        result => result,
    };
    match result {
        Ok(stream) => Ok(Some(stream)),
        Err(error) if unreachable_socket(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

pub fn session_directory() -> io::Result<PathBuf> {
    let user_id = unsafe { libc::geteuid() };
    let directory = PathBuf::from(format!("/tmp/zed-pty-{user_id}"));
    match fs::DirBuilder::new().mode(0o700).create(&directory) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let metadata = fs::symlink_metadata(&directory)?;
    if !metadata.is_dir() || metadata.uid() != user_id || metadata.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "invalid PTY runtime directory",
        ));
    }
    Ok(directory)
}

fn lock_session_startup() -> io::Result<File> {
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(session_directory()?.join("startup.lock"))?;
    loop {
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } == 0 {
            return Ok(lock);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

#[doc(hidden)]
pub fn serve(id: Uuid) -> io::Result<()> {
    server::serve(id)
}
