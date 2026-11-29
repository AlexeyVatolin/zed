use std::{
    fs::{self, File},
    io,
    os::unix::fs::{DirBuilderExt as _, MetadataExt as _},
    path::Path,
};
use tempfile::NamedTempFile;
use util::terminal_agent::TerminalAgentSession;

pub(crate) fn save(path: &Path, session: Option<&TerminalAgentSession>) -> io::Result<()> {
    let directory = path
        .parent()
        .filter(|directory| directory.is_absolute())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid terminal agent state path",
            )
        })?;
    match fs::DirBuilder::new().mode(0o700).create(directory) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let metadata = fs::symlink_metadata(directory)?;
    if !metadata.is_dir()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o077 != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "terminal agent state directory must be owner-only",
        ));
    }

    let mut temporary = NamedTempFile::new_in(directory)?;
    serde_json::to_writer(temporary.as_file_mut(), &session)?;
    temporary.as_file().sync_all()?;
    temporary.persist(path).map_err(|error| error.error)?;
    File::open(directory)?.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use util::terminal_agent::TerminalAgent;

    #[test]
    fn persists_typed_agent_state_and_replaces_it_with_null_on_exit() -> io::Result<()> {
        let temporary = tempfile::tempdir()?;
        let directory = temporary.path().join("state");
        let path = directory.join("agent.json");
        let session = TerminalAgentSession {
            agent: TerminalAgent::Codex,
            session_id: Some("978e906c-aca2-4901-aed8-58abbc62711e".into()),
            working_directory: PathBuf::from("/tmp"),
        };
        save(&path, Some(&session))?;
        assert_eq!(fs::metadata(&directory)?.mode() & 0o777, 0o700);
        assert_eq!(fs::metadata(&path)?.mode() & 0o777, 0o600);
        assert_eq!(
            serde_json::from_reader::<_, Option<TerminalAgentSession>>(File::open(&path)?)?,
            Some(session)
        );

        save(&path, None)?;
        assert_eq!(fs::read(&path)?, b"null");
        assert_eq!(fs::read_dir(&directory)?.count(), 1);
        Ok(())
    }
}
