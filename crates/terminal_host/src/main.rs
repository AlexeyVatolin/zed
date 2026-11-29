#[cfg(unix)]
fn main() -> std::process::ExitCode {
    use std::io::{self, Write as _};

    let mut args = std::env::args();
    let _program = args.next();
    let mode = args.next();
    let id = args
        .next()
        .and_then(|argument| uuid::Uuid::parse_str(&argument).ok());
    let Some(id) = id.filter(|_| mode.as_deref() == Some("--serve") && args.next().is_none())
    else {
        eprintln!("usage: zed-pty-host --serve <session-id>");
        return std::process::ExitCode::FAILURE;
    };
    match terminal_host::serve(id) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            if error.kind() == io::ErrorKind::AlreadyExists {
                if let Err(error) = writeln!(io::stdout(), "EXISTS") {
                    eprintln!("Could not report PTY host startup: {error}");
                }
            } else if let Err(write_error) = writeln!(io::stdout(), "ERROR {error}") {
                eprintln!("PTY host failed: {error}; could not report failure: {write_error}");
            }
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(not(unix))]
fn main() {}
