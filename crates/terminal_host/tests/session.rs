#![cfg(unix)]

use std::{
    io::{self, BufRead as _, BufReader},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use terminal_host::{
    ClientMessage, HostConnection, HostMessage, WindowSize, read_host_message, write_client_message,
};
use uuid::Uuid;

#[test]
fn detached_shell_replays_output_and_resize_and_can_be_terminated_without_attaching()
-> io::Result<()> {
    let id = Uuid::new_v4();
    let script = r#"
        printf 'shell-pid=%s\n' "$$"
        while IFS= read -r command; do
            case "$command" in
                later)
                    printf 'scheduled!\n'
                    sleep 0.15
                    saved_mode=$(stty -g)
                    stty -icanon -echo min 1
                    printf '\033[5n'
                    reply=$(dd bs=1 count=4 2>/dev/null)
                    stty "$saved_mode"
                    if [ "$reply" = "$(printf '\033[0n')" ]; then
                        printf 'while-detached!\n'
                    fi
                    ;;
                size) stty size ;;
            esac
        done
    "#;
    let mut host = Command::new(env!("CARGO_BIN_EXE_zed-pty-host"))
        .args(["--serve", &id.to_string()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut guard = HostGuard(&mut host);
    let mut input = guard
        .0
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("missing host stdin"))?;
    let original_size = WindowSize {
        rows: 24,
        cols: 80,
        cell_width: 8,
        cell_height: 16,
    };
    serde_json::to_writer(
        &mut input,
        &serde_json::json!({
            "program": b"/bin/sh",
            "args": [b"-c".as_slice(), script.as_bytes()],
            "cwd": null,
            "env": [],
            "size": original_size,
            "agent_integration": null,
        }),
    )?;
    drop(input);
    let stdout = guard
        .0
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("missing host stdout"))?;
    let mut startup = String::new();
    BufReader::new(stdout).read_line(&mut startup)?;
    assert_eq!(startup, "READY\n");

    let mut first = connect_until_ready(id)?;
    let pid = first.child_pid;
    assert_eq!(first.initial_size, original_size);
    expect_output(&mut first, &format!("shell-pid={pid}"))?;
    assert!(
        matches!(HostConnection::connect(id), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
    );
    let resized = WindowSize {
        rows: 37,
        cols: 102,
        ..original_size
    };
    write_client_message(&mut first.stream, &ClientMessage::Resize(resized))?;
    write_client_message(&mut first.stream, &ClientMessage::Input(b"size\n".to_vec()))?;
    expect_output(&mut first, "37 102")?;
    write_client_message(
        &mut first.stream,
        &ClientMessage::Input(b"later\n".to_vec()),
    )?;
    expect_output(&mut first, "scheduled!")?;
    drop(first);
    thread::sleep(Duration::from_millis(350));

    let mut second = connect_until_ready(id)?;
    assert_eq!(second.child_pid, pid);
    assert_eq!(second.initial_size, original_size);
    let mut replayed_resize = false;
    let mut replay = Vec::new();
    loop {
        match read_host_message(&mut second.stream)? {
            Some(HostMessage::ReplayResize(size)) => replayed_resize = size == resized,
            Some(HostMessage::ReplayOutput(bytes)) => replay.extend(bytes),
            Some(HostMessage::ReplayComplete) => break,
            message => {
                return Err(io::Error::other(format!(
                    "unexpected replay message: {message:?}"
                )));
            }
        }
    }
    assert!(replayed_resize);
    let replay = String::from_utf8_lossy(&replay);
    assert_eq!(replay.matches("while-detached!").count(), 1);
    assert_eq!(replay.matches(&format!("shell-pid={pid}")).count(), 1);
    drop(second);
    HostConnection::terminate(id)?;
    HostConnection::terminate(id)?;
    assert!(guard.wait()?.success());
    assert!(HostConnection::connect(id)?.is_none());
    Ok(())
}

fn connect_until_ready(id: Uuid) -> io::Result<HostConnection> {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match HostConnection::connect(id) {
            Ok(Some(connection)) => {
                connection
                    .stream
                    .set_read_timeout(Some(Duration::from_secs(3)))?;
                return Ok(connection);
            }
            Ok(None) if Instant::now() < deadline => {}
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline => {}
            Err(error) => return Err(error),
            Ok(None) => {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "host did not accept attachment",
                ));
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn expect_output(connection: &mut HostConnection, text: &str) -> io::Result<()> {
    let mut output = Vec::new();
    while let Some(message) = read_host_message(&mut connection.stream)? {
        if let HostMessage::Output(bytes) | HostMessage::ReplayOutput(bytes) = message {
            output.extend(bytes);
            if String::from_utf8_lossy(&output).contains(text) {
                return Ok(());
            }
        }
    }
    Err(io::Error::other(format!(
        "terminal exited before printing {text}"
    )))
}

struct HostGuard<'a>(&'a mut Child);

impl HostGuard<'_> {
    fn wait(&mut self) -> io::Result<std::process::ExitStatus> {
        self.0.wait()
    }
}

impl Drop for HostGuard<'_> {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            if let Err(error) = self.0.kill() {
                eprintln!("Could not stop test PTY host: {error}");
            }
            if let Err(error) = self.0.wait() {
                eprintln!("Could not reap test PTY host: {error}");
            }
        }
    }
}
