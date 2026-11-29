use crate::LaunchOptions;
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsString,
    io::{self, Read, Write},
    os::unix::ffi::{OsStrExt as _, OsStringExt as _},
    path::PathBuf,
};
use util::terminal_agent::TerminalAgentSession;

pub const PROTOCOL_VERSION: u32 = 1;
pub const MAX_FRAME_SIZE: usize = 1024 * 1024;
pub(crate) const COLOR_COUNT: usize = 269;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowSize {
    pub rows: u16,
    pub cols: u16,
    pub cell_width: u16,
    pub cell_height: u16,
}

impl WindowSize {
    fn bytes(self) -> [u8; 8] {
        let [row_low, row_high] = self.rows.to_le_bytes();
        let [col_low, col_high] = self.cols.to_le_bytes();
        let [width_low, width_high] = self.cell_width.to_le_bytes();
        let [height_low, height_high] = self.cell_height.to_le_bytes();
        [
            row_low,
            row_high,
            col_low,
            col_high,
            width_low,
            width_high,
            height_low,
            height_high,
        ]
    }

    fn decode(bytes: &[u8]) -> io::Result<Self> {
        let [
            row_low,
            row_high,
            col_low,
            col_high,
            width_low,
            width_high,
            height_low,
            height_high,
        ] = fixed_bytes(bytes)?;
        Ok(Self {
            rows: u16::from_le_bytes([row_low, row_high]),
            cols: u16::from_le_bytes([col_low, col_high]),
            cell_width: u16::from_le_bytes([width_low, width_high]),
            cell_height: u16::from_le_bytes([height_low, height_high]),
        })
    }
}

#[derive(Debug)]
pub enum ClientMessage {
    Input(Vec<u8>),
    Resize(WindowSize),
    Terminate,
    Detach,
    Clear,
    SetColors(Vec<[u8; 3]>),
}

#[derive(Debug)]
pub enum HostMessage {
    Ready {
        version: u32,
        child_pid: u32,
        initial_size: WindowSize,
    },
    ReplayOutput(Vec<u8>),
    ReplayResize(WindowSize),
    ReplayComplete,
    Output(Vec<u8>),
    Resize(WindowSize),
    ChildExit(Option<i32>),
    ForegroundPid(u32),
    Error(String),
    Busy,
    AgentSession(Option<TerminalAgentSession>),
    Clear,
    Warning(String),
}

#[derive(Serialize, Deserialize)]
pub(crate) struct LaunchRequest {
    program: Vec<u8>,
    args: Vec<Vec<u8>>,
    cwd: Option<Vec<u8>>,
    env: Vec<(Vec<u8>, Vec<u8>)>,
    size: WindowSize,
    agent_integration: Option<Vec<u8>>,
    agent_shell: Option<Vec<u8>>,
    #[serde(default)]
    agent_state_path: Option<Vec<u8>>,
    #[serde(default)]
    colors: Vec<[u8; 3]>,
    #[serde(default)]
    scrolling_history: usize,
    #[serde(default = "alternate_scroll_default")]
    alternate_scroll: bool,
}

fn alternate_scroll_default() -> bool {
    true
}

impl From<LaunchOptions> for LaunchRequest {
    fn from(value: LaunchOptions) -> Self {
        Self {
            program: value.program.as_os_str().as_bytes().to_vec(),
            args: value
                .args
                .into_iter()
                .map(|argument| argument.into_vec())
                .collect(),
            cwd: value.cwd.map(|path| path.into_os_string().into_vec()),
            env: value
                .env
                .into_iter()
                .map(|(key, value)| (key.into_vec(), value.into_vec()))
                .collect(),
            size: value.size,
            colors: value.colors,
            scrolling_history: value.scrolling_history,
            alternate_scroll: value.alternate_scroll,
            agent_shell: value.agent_shell.map(|shell| shell.into_vec()),
            agent_state_path: value
                .agent_state_path
                .map(|path| path.into_os_string().into_vec()),
            agent_integration: value
                .agent_integration
                .map(|path| path.into_os_string().into_vec()),
        }
    }
}

impl From<LaunchRequest> for LaunchOptions {
    fn from(value: LaunchRequest) -> Self {
        Self {
            program: PathBuf::from(OsString::from_vec(value.program)),
            args: value.args.into_iter().map(OsString::from_vec).collect(),
            cwd: value
                .cwd
                .map(|bytes| PathBuf::from(OsString::from_vec(bytes))),
            env: value
                .env
                .into_iter()
                .map(|(key, value)| (OsString::from_vec(key), OsString::from_vec(value)))
                .collect(),
            size: value.size,
            colors: value.colors,
            scrolling_history: value.scrolling_history,
            alternate_scroll: value.alternate_scroll,
            agent_shell: value.agent_shell.map(OsString::from_vec),
            agent_state_path: value
                .agent_state_path
                .map(|path| PathBuf::from(OsString::from_vec(path))),
            agent_integration: value
                .agent_integration
                .map(|bytes| PathBuf::from(OsString::from_vec(bytes))),
        }
    }
}

pub fn write_client_message(writer: &mut impl Write, message: &ClientMessage) -> io::Result<()> {
    match message {
        ClientMessage::Input(bytes) => write_frame(writer, 1, bytes),
        ClientMessage::Resize(size) => write_frame(writer, 2, &size.bytes()),
        ClientMessage::Terminate => write_frame(writer, 3, &[]),
        ClientMessage::Detach => write_frame(writer, 4, &[]),
        ClientMessage::Clear => write_frame(writer, 5, &[]),
        ClientMessage::SetColors(colors) if colors.len() <= COLOR_COUNT => {
            write_frame(writer, 6, colors.as_flattened())
        }
        ClientMessage::SetColors(_) => Err(invalid_frame()),
    }
}

pub(crate) fn read_client_message(reader: &mut impl Read) -> io::Result<Option<ClientMessage>> {
    let Some((tag, bytes)) = read_frame(reader)? else {
        return Ok(None);
    };
    Ok(Some(match tag {
        1 => ClientMessage::Input(bytes),
        2 => ClientMessage::Resize(WindowSize::decode(&bytes)?),
        3 if bytes.is_empty() => ClientMessage::Terminate,
        4 if bytes.is_empty() => ClientMessage::Detach,
        5 if bytes.is_empty() => ClientMessage::Clear,
        6 if bytes.len() <= 3 * COLOR_COUNT && bytes.len() % 3 == 0 => ClientMessage::SetColors(
            bytes
                .chunks_exact(3)
                .map(fixed_bytes)
                .collect::<io::Result<_>>()?,
        ),
        _ => return Err(invalid_frame()),
    }))
}

pub(crate) fn write_host_message(writer: &mut impl Write, message: &HostMessage) -> io::Result<()> {
    match message {
        HostMessage::Ready {
            version,
            child_pid,
            initial_size,
        } => {
            let mut payload = [0; 16];
            payload[..4].copy_from_slice(&version.to_le_bytes());
            payload[4..8].copy_from_slice(&child_pid.to_le_bytes());
            payload[8..].copy_from_slice(&initial_size.bytes());
            write_frame(writer, 0x80, &payload)
        }
        HostMessage::ReplayOutput(bytes) => write_frame(writer, 0x81, bytes),
        HostMessage::ReplayResize(size) => write_frame(writer, 0x82, &size.bytes()),
        HostMessage::ReplayComplete => write_frame(writer, 0x83, &[]),
        HostMessage::Output(bytes) => write_frame(writer, 0x84, bytes),
        HostMessage::Resize(size) => write_frame(writer, 0x85, &size.bytes()),
        HostMessage::ChildExit(Some(status)) => write_frame(writer, 0x86, &status.to_le_bytes()),
        HostMessage::ChildExit(None) => write_frame(writer, 0x86, &[]),
        HostMessage::ForegroundPid(pid) => write_frame(writer, 0x87, &pid.to_le_bytes()),
        HostMessage::Error(error) => write_frame(writer, 0x88, error.as_bytes()),
        HostMessage::Busy => write_frame(writer, 0x89, &[]),
        HostMessage::AgentSession(session) => {
            write_frame(writer, 0x8a, &serde_json::to_vec(session)?)
        }
        HostMessage::Clear => write_frame(writer, 0x8b, &[]),
        HostMessage::Warning(warning) => write_frame(writer, 0x8c, warning.as_bytes()),
    }
}

pub fn read_host_message(reader: &mut impl Read) -> io::Result<Option<HostMessage>> {
    let Some((tag, bytes)) = read_frame(reader)? else {
        return Ok(None);
    };
    Ok(Some(match tag {
        0x80 if bytes.len() == 16 => HostMessage::Ready {
            version: u32::from_le_bytes(fixed_bytes(&bytes[..4])?),
            child_pid: u32::from_le_bytes(fixed_bytes(&bytes[4..8])?),
            initial_size: WindowSize::decode(&bytes[8..])?,
        },
        0x81 => HostMessage::ReplayOutput(bytes),
        0x82 => HostMessage::ReplayResize(WindowSize::decode(&bytes)?),
        0x83 if bytes.is_empty() => HostMessage::ReplayComplete,
        0x84 => HostMessage::Output(bytes),
        0x85 => HostMessage::Resize(WindowSize::decode(&bytes)?),
        0x86 if bytes.is_empty() => HostMessage::ChildExit(None),
        0x86 => HostMessage::ChildExit(Some(i32::from_le_bytes(fixed_bytes(&bytes)?))),
        0x87 => HostMessage::ForegroundPid(u32::from_le_bytes(fixed_bytes(&bytes)?)),
        0x88 => HostMessage::Error(String::from_utf8(bytes).map_err(|_| invalid_frame())?),
        0x89 if bytes.is_empty() => HostMessage::Busy,
        0x8a => HostMessage::AgentSession(serde_json::from_slice(&bytes)?),
        0x8b if bytes.is_empty() => HostMessage::Clear,
        0x8c => HostMessage::Warning(String::from_utf8(bytes).map_err(|_| invalid_frame())?),
        _ => return Err(invalid_frame()),
    }))
}

fn write_frame(writer: &mut impl Write, tag: u8, bytes: &[u8]) -> io::Result<()> {
    if bytes.len() > MAX_FRAME_SIZE {
        return Err(invalid_frame());
    }
    let length = (bytes.len() as u32).to_le_bytes();
    writer.write_all(&[tag, length[0], length[1], length[2], length[3]])?;
    writer.write_all(bytes)
}

fn read_frame(reader: &mut impl Read) -> io::Result<Option<(u8, Vec<u8>)>> {
    let mut tag = [0u8; 1];
    loop {
        match reader.read(&mut tag) {
            Ok(0) => return Ok(None),
            Ok(_) => break,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    let mut length = [0u8; 4];
    reader.read_exact(&mut length)?;
    let length = u32::from_le_bytes(length) as usize;
    if length > MAX_FRAME_SIZE {
        return Err(invalid_frame());
    }
    let mut bytes = vec![0; length];
    reader.read_exact(&mut bytes)?;
    Ok(Some((tag[0], bytes)))
}

fn fixed_bytes<const N: usize>(bytes: &[u8]) -> io::Result<[u8; N]> {
    bytes.try_into().map_err(|_| invalid_frame())
}

fn invalid_frame() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid PTY host frame")
}
