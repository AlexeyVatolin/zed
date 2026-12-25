use std::{borrow::Cow, path::Path, sync::Arc, time::Duration};

use anyhow::{Context as _, Result, bail, ensure};
use futures_lite::AsyncReadExt;
use gpui::{App, BackgroundExecutor};
use project::{Project, WorktreeId};
use remote::{RemoteConnection, RemoteConnectionOptions};
use serde::Deserialize;
use util::command::Stdio;

use crate::arc_workspaces::{script_command, validate_relative_path};

#[derive(Clone, Debug, Deserialize)]
pub struct PullRequest {
    pub id: u64,
    pub summary: String,
    pub author: String,
    pub status: String,
    pub to_branch: String,
    pub from_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct Change {
    pub path: String,
    pub status: String,
    #[serde(rename = "type")]
    kind: String,
    source: Option<Source>,
}

#[derive(Debug, Deserialize)]
struct Source {
    path: String,
    commit: String,
}

#[derive(Debug)]
pub struct Snapshot {
    pub request: PullRequest,
    pub head: String,
    pub base: String,
    pub merge: String,
    pub files: Vec<Change>,
    pub project_path: Option<String>,
}

pub type RevealPullRequest = fn(
    &mut crate::Workspace,
    Arc<Snapshot>,
    &mut gpui::Window,
    &mut gpui::Context<crate::Workspace>,
);

pub struct FileContents {
    pub before: Option<String>,
    pub after: Option<String>,
    pub binary: bool,
}

#[derive(Clone)]
pub struct ArcRepository {
    pub worktree_id: WorktreeId,
    directory: String,
    connection: Option<Arc<dyn RemoteConnection>>,
    executor: BackgroundExecutor,
}

const ARC: &str = r#"
set -eu
cd -- "$1"
shift
while [[ ! -e .arcadia.root && ! -e .cloudia.root ]]; do
    [[ "$PWD" != / ]] || { echo 'Open a project inside an Arc mount' >&2; exit 1; }
    cd ..
done
export ARC_DISABLE_TELEMETRY=yes
exec arc "$@"
"#;

impl ArcRepository {
    pub fn supported(project: &Project, cx: &App) -> bool {
        (project.is_local() && cfg!(unix))
            || matches!(
                project.remote_connection_options(cx),
                Some(RemoteConnectionOptions::Ssh(_))
            )
    }

    pub fn new(project: &Project, cx: &App) -> Result<Self> {
        let connection = if project.is_local() && cfg!(unix) {
            None
        } else {
            ensure!(
                Self::supported(project, cx),
                "Arc pull requests require a local Unix or SSH project"
            );
            Some(
                project
                    .remote_client()
                    .and_then(|client| client.read(cx).remote_connection())
                    .context("SSH connection is unavailable")?,
            )
        };
        let worktree = project
            .active_entry()
            .and_then(|entry| project.worktree_for_entry(entry, cx))
            .filter(|tree| tree.read(cx).is_visible())
            .or_else(|| project.visible_worktrees(cx).next())
            .context("Open an Arc project first")?;
        let worktree = worktree.read(cx);
        Ok(Self {
            worktree_id: worktree.id(),
            directory: worktree
                .abs_path()
                .to_str()
                .context("Invalid project path")?
                .to_owned(),
            connection,
            executor: cx.background_executor().clone(),
        })
    }

    fn command(&self, args: &[&str]) -> Result<util::command::Command> {
        let mut arguments = vec![self.directory.clone()];
        arguments.extend(args.iter().map(|s| s.to_string()));
        script_command(self.connection.as_deref(), ARC, &arguments)
    }

    async fn run(&self, args: &[&str], limit: u64) -> Result<Vec<u8>> {
        let mut command = self.command(args)?;
        let mut child = command
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let stdout = child.stdout.take().context("Missing Arc stdout")?;
        let stderr = child.stderr.take().context("Missing Arc stderr")?;
        let timeout = self.executor.timer(Duration::from_secs(60));
        futures_lite::future::or(
            async {
                let (output, errors) = futures::try_join!(
                    read_limited(stdout, limit),
                    read_limited(stderr, 64 << 10)
                )?;
                ensure!(
                    child.status().await?.success(),
                    "Arc failed: {}",
                    String::from_utf8_lossy(&errors).trim()
                );
                Ok(output)
            },
            async {
                timeout.await;
                bail!(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "Arc request timed out"
                ))
            },
        )
        .await
    }

    pub async fn list(&self, incoming: bool, limit: usize) -> Result<Vec<PullRequest>> {
        let output = self
            .run(
                &[
                    "pr",
                    "list",
                    if incoming { "--in" } else { "--out" },
                    "--status",
                    "open",
                    "--json",
                    "--limit",
                    &limit.to_string(),
                ],
                8 << 20,
            )
            .await?;
        parse_list(&output)
    }

    pub async fn snapshot(&self, selected: &PullRequest) -> Result<Snapshot> {
        let id = selected.id.to_string();
        let patch = self.run(&["pr", "changes", &id], 32 << 20).await?;
        let (base, merge) = revisions(&patch)?;
        drop(patch);
        // A new iteration may have been submitted between listing and opening this PR.
        let request: PullRequest =
            serde_json::from_slice(&self.run(&["pr", "status", "--json", &id], 1 << 20).await?)?;
        let head = request.from_id.clone().context("No Arc head in this PR")?;
        ensure!(
            request.id == selected.id
                && valid_hash(&head)
                && selected.from_id.as_ref() == Some(&head),
            "PR changed or has no valid head. Refresh the list and try again"
        );
        let output = self
            .run(
                &[
                    "diff",
                    "--name-status",
                    "--json",
                    "--resolve-moves",
                    "true",
                    &base,
                    &merge,
                ],
                8 << 20,
            )
            .await?;
        let files = parse_changes(&output)?;
        let root = String::from_utf8(self.run(&["root"], 4096).await?)?;
        let project_path = Path::new(&self.directory)
            .strip_prefix(root.trim_end())
            .ok()
            .and_then(Path::to_str)
            .filter(|path| !path.is_empty())
            .map(str::to_owned);
        Ok(Snapshot {
            request,
            head,
            base,
            merge,
            files,
            project_path,
        })
    }

    pub async fn read_batch(
        &self,
        snapshot: &Snapshot,
        indices: &[usize],
    ) -> Vec<(usize, Result<FileContents>)> {
        let mut results = Vec::with_capacity(indices.len());
        let mut pending = vec![indices];
        while let Some(group) = pending.pop() {
            if group.is_empty() {
                continue;
            }
            let versions = group
                .iter()
                .map(|&index| snapshot.files[index].versions(snapshot))
                .collect::<Vec<_>>();
            let mut args = vec!["show", "--json"];
            args.extend(versions.iter().flatten().flatten().map(String::as_str));
            let batch = self
                .run(&args, 16 << 20)
                .await
                .and_then(|output| parse_blobs(&output, &versions));
            match batch {
                Ok(files) => results.extend(group.iter().copied().zip(files.into_iter().map(Ok))),
                // Isolate unavailable files and unusually large batches, but don't retry
                // transport failures or timeouts for every file in the batch.
                Err(error) if group.len() > 1 && !error.is::<std::io::Error>() => {
                    log::debug!("Splitting Arc preview request: {error:#}");
                    let (left, right) = group.split_at(group.len() / 2);
                    pending.extend([right, left]);
                }
                Err(error) => {
                    results.extend(
                        group
                            .iter()
                            .map(|&index| (index, Err(anyhow::anyhow!("{error:#}")))),
                    );
                }
            }
        }
        results
    }
}

const MAX_FILE_BYTES: u64 = 2 << 20;

impl Change {
    fn versions(&self, snapshot: &Snapshot) -> [Option<String>; 2] {
        let before = match (&*self.status, &self.source) {
            ("new file", _) => None,
            ("renamed" | "copied", Some(source)) => {
                Some(format!("{}:{}", source.commit, source.path))
            }
            _ => Some(format!("{}:{}", snapshot.base, self.path)),
        };
        let after = (self.status != "deleted").then(|| format!("{}:{}", snapshot.merge, self.path));
        [before, after]
    }
}

fn parse_blobs(output: &[u8], versions: &[[Option<String>; 2]]) -> Result<Vec<FileContents>> {
    #[derive(Deserialize)]
    struct Blob<'a> {
        #[serde(rename = "type")]
        kind: String,
        // Arc writes non-UTF-8 bytes verbatim, even inside JSON strings.
        #[serde(borrow)]
        content: Cow<'a, [u8]>,
    }
    // Arc returns one object per revision:path argument in argument order, including duplicates.
    let blobs: Vec<Blob> = serde_json::from_slice(output)?;
    ensure!(
        blobs.len() == versions.iter().flatten().flatten().count(),
        "Unexpected Arc blob count"
    );
    let mut blobs = blobs.into_iter();
    let mut files = Vec::with_capacity(versions.len());
    for pair in versions {
        let mut binary = false;
        let mut contents = [None, None];
        for (version, slot) in pair.iter().zip(&mut contents) {
            if version.is_some() {
                let blob = blobs.next().context("Missing Arc blob")?;
                ensure!(blob.kind == "blob", "Expected an Arc blob");
                ensure!(
                    blob.content.len() as u64 <= MAX_FILE_BYTES,
                    "Arc file exceeds the preview size limit"
                );
                binary |= blob.content.contains(&0);
                *slot = Some(match String::from_utf8(blob.content.into_owned()) {
                    Ok(text) => text,
                    Err(_) => {
                        binary = true;
                        String::new()
                    }
                });
            }
        }
        let [before, after] = contents;
        files.push(FileContents {
            before,
            after,
            binary,
        });
    }
    Ok(files)
}

async fn read_limited(reader: impl futures_lite::AsyncRead + Unpin, limit: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader.take(limit + 1).read_to_end(&mut bytes).await?;
    ensure!(
        bytes.len() as u64 <= limit,
        "Arc output exceeds the preview size limit"
    );
    Ok(bytes)
}

fn parse_list(bytes: &[u8]) -> Result<Vec<PullRequest>> {
    serde_json::Deserializer::from_slice(bytes)
        .into_iter()
        .collect::<Result<_, _>>()
        .context("Invalid arc pr list response")
}

pub(crate) fn valid_hash(value: &str) -> bool {
    value.len() == 40
        && value.bytes().all(|b| b.is_ascii_hexdigit())
        && value.bytes().any(|b| b != b'0')
}

// Arc exposes the submitted base/merge pair only in the colored arcdiff headers.
// Strip SGR prefixes only, never search arbitrary added/deleted lines for a header.
fn revisions(patch: &[u8]) -> Result<(String, String)> {
    let mut base: Option<&str> = None;
    let mut merge: Option<&str> = None;
    for line in patch.split(|&b| b == b'\n') {
        let mut line = line;
        while let Some(rest) = line.strip_prefix(b"\x1b[") {
            let Some(end) = rest.iter().position(|b| !b.is_ascii_digit() && *b != b';') else {
                break;
            };
            if rest[end] != b'm' {
                break;
            }
            line = &rest[end + 1..];
        }
        let Some(header) = line.strip_prefix(b"arc diff ") else {
            continue;
        };
        let mut parts = header.split(|&b| b == b' ');
        for side in [&mut base, &mut merge] {
            let hash = std::str::from_utf8(parts.next().context("Incomplete Arc diff header")?)?;
            if hash == "0000000000000000000000000000000000000000" {
                continue;
            }
            ensure!(
                valid_hash(hash) && side.is_none_or(|previous| previous == hash),
                "Inconsistent Arc diff revisions"
            );
            *side = Some(hash);
        }
    }
    Ok((
        base.context("No base revision in Arc diff")?.to_owned(),
        merge.context("No merge revision in Arc diff")?.to_owned(),
    ))
}

fn parse_changes(bytes: &[u8]) -> Result<Vec<Change>> {
    #[derive(Deserialize)]
    struct Group {
        names: Vec<Change>,
    }
    let groups: Vec<Group> = serde_json::from_slice(bytes)?;
    let mut files = Vec::new();
    for file in groups.into_iter().flat_map(|g| g.names) {
        if file.kind == "directory" {
            continue;
        }
        validate_relative_path(&file.path)?;
        match file.status.as_str() {
            "renamed" | "copied" => {
                let source = file.source.as_ref().context("Missing Arc copy source")?;
                validate_relative_path(&source.path)?;
                ensure!(valid_hash(&source.commit), "Invalid Arc copy source");
            }
            "new file" | "modified" | "deleted" => {}
            status => bail!("Unknown Arc file status: {status}"),
        }
        files.push(file);
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    async fn forwards_arc_arguments_to_remote_without_a_tty(
        cx: &mut gpui::TestAppContext,
        server: &mut gpui::TestAppContext,
    ) {
        let (options, _session, guard) = remote::RemoteClient::fake_server(cx, server);
        drop(guard);
        let connection =
            remote::connect(options, Arc::new(remote::MockDelegate), &mut cx.to_async())
                .await
                .expect("mock remote");
        let repo = ArcRepository {
            worktree_id: WorktreeId::from_usize(1),
            directory: "/remote/project 'one'".into(),
            connection: Some(connection),
            executor: cx.executor().clone(),
        };
        let spec = repo
            .command(&["show", "abc:path with $shell characters"])
            .expect("remote command");
        assert_eq!(spec.get_program(), "mock");
        let args = spec
            .get_args()
            .map(|value| value.to_string_lossy())
            .collect::<Vec<_>>();
        assert_eq!(
            args,
            [
                "-T",
                "bash",
                "-c",
                ARC,
                "zed-arc-workspace",
                "/remote/project 'one'",
                "show",
                "abc:path with $shell characters"
            ]
        );
    }

    #[test]
    fn handles_json_lines_and_empty_inbox() -> Result<()> {
        assert!(parse_list(b"")?.is_empty());
        let list = parse_list(br#"{"id":3,"summary":"A","author":"one","status":"open","to_branch":"trunk","unused":5}
{"id":7,"summary":"B","author":"two","status":"draft","to_branch":"release","from_id":"abc"}"#)?;
        assert_eq!(list.len(), 2);
        assert_eq!(list[1].id, 7);
        assert!(list[0].from_id.is_none());
        assert!(parse_list(b"Not authenticated").is_err());
        Ok(())
    }

    #[test]
    fn reads_colored_headers_without_trusting_patch_lines() -> Result<()> {
        let base = "a".repeat(40);
        let merge = "b".repeat(40);
        let empty = "0".repeat(40);
        let patch = format!(
            "\x1b[1marc diff {base} {empty} a\n\x1b[32m+arc diff {merge} {base} x\n\x1b[22;39m\x1b[1marc diff {empty} {merge} b\n"
        );
        assert_eq!(revisions(patch.as_bytes())?, (base.clone(), merge.clone()));
        assert!(revisions(format!("{patch}arc diff {merge} {base} c").as_bytes()).is_err());
        assert!(revisions(b"+arc diff bogus bogus path").is_err());
        assert!(revisions(b"arc diff --help trunk path").is_err());
        assert!(!valid_hash(&empty));
        Ok(())
    }

    #[test]
    fn decodes_ordered_arc_blobs_with_missing_sides_and_binary_data() -> Result<()> {
        let versions = [
            [None, Some("merge:new".into())],
            [Some("base:old".into()), None],
            [Some("source:old".into()), Some("merge:renamed".into())],
            [Some("base:binary".into()), Some("merge:binary".into())],
        ];
        let output = b"[
            {\"type\":\"blob\",\"content\":\"new\\n\"},
            {\"type\":\"blob\",\"content\":\"old\"},
            {\"type\":\"blob\",\"content\":\"old\"},
            {\"type\":\"blob\",\"content\":\"renamed\"},
            {\"type\":\"blob\",\"content\":\"\x89PNG\"},
            {\"type\":\"blob\",\"content\":\"\\u0000\"}
        ]";
        let files = parse_blobs(output, &versions)?;
        assert_eq!(files.len(), 4);
        assert_eq!(files[0].before, None);
        assert_eq!(files[0].after.as_deref(), Some("new\n"));
        assert_eq!(files[1].before.as_deref(), Some("old"));
        assert_eq!(files[1].after, None);
        assert_eq!(files[2].before.as_deref(), Some("old"));
        assert_eq!(files[2].after.as_deref(), Some("renamed"));
        assert!(!files[2].binary);
        assert!(files[3].binary);
        assert!(parse_blobs(output, &versions[..3]).is_err());
        assert!(parse_blobs(b"[]", &versions).is_err());
        assert!(parse_blobs(br#"[{"type":"tree","content":""}]"#, &versions[..1]).is_err());
        Ok(())
    }

    #[test]
    fn preserves_file_status_and_rejects_unsafe_paths() -> Result<()> {
        let files = parse_changes(br#"[{"names":[
            {"type":"directory","status":"new file","path":"src"},
            {"type":"file","status":"new file","path":"src/new file"},
            {"type":"file","status":"deleted","path":"old"},
            {"type":"file","status":"renamed","path":"dst","source":{"path":"src/a","commit":"abcdef0123456789abcdef0123456789abcdef01"}}
        ]}]"#)?;
        assert_eq!(files.len(), 3);
        assert_eq!(files[0].path, "src/new file");
        assert_eq!(
            files[2].source.as_ref().map(|s| s.path.as_str()),
            Some("src/a")
        );
        for path in ["../x", "/private/file", "dir/../file", "foo\nbar"] {
            let input =
                serde_json::json!([{"names":[{"type":"file","path":path,"status":"modified"}]}]);
            assert!(parse_changes(&serde_json::to_vec(&input)?).is_err());
        }
        Ok(())
    }
}
