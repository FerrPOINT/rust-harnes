//! Private OpenSSH helper protocol. Frames are prefixed with a big-endian
//! u32 length. Version 5 includes normalized image transfer.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::{
    events::{SandboxMode, ToolError},
    lsp::LspConfig,
    message::{ContentBlock, ImageAttachmentRef, ImageMediaType},
    terminal::Signal,
};

pub const VERSION: u32 = 5;
pub const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_PENDING: usize = 128;
pub const MAX_PROCESSES: usize = 128;
pub const MAX_PROCESS_IO: usize = 8 * 1024 * 1024;
pub const PROCESS_CHUNK_BYTES: usize = 16 * 1024;
pub const MAX_TERMINAL_INPUT: usize = 64 * 1024;
/// Maximum execution deadline for one terminal frame.
pub const MAX_TERMINAL_TIMEOUT_MS: u32 = 600_000;
pub const MIN_LEASE_MS: u64 = 3_000;
pub const MAX_LEASE_MS: u64 = 600_000;

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Frame {
    Request {
        id: Uuid,
        #[serde(flatten)]
        request: Request,
    },
    Result {
        id: Uuid,
        value: Value,
    },
    Error {
        id: Uuid,
        error: Failure,
    },
    Cancel {
        id: Uuid,
    },
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "method", content = "params")]
pub enum Request {
    #[serde(rename = "hello")]
    Hello(HelloRequest),
    #[serde(rename = "heartbeat")]
    Heartbeat(Empty),
    #[serde(rename = "close")]
    Close(Empty),
    #[serde(rename = "fs.resolve")]
    Resolve(ResolveRequest),
    #[serde(rename = "fs.readText")]
    ReadText(ReadTextRequest),
    #[serde(rename = "fs.readImage")]
    ReadImage(ReadImageRequest),
    #[serde(rename = "fs.directory")]
    ResolveDirectory(ResolveRequest),
    #[serde(rename = "fs.tools")]
    FileTools(Empty),
    #[serde(rename = "fs.invoke")]
    InvokeFileTool(FileToolCall),
    #[serde(rename = "skill.list")]
    ListSkills(SkillList),
    #[serde(rename = "skill.get")]
    GetSkill(SkillGet),
    #[serde(rename = "lsp.configure")]
    ConfigureLsp(LspConfig),
    #[serde(rename = "lsp.invoke")]
    InvokeLsp(LspCall),
    #[serde(rename = "process.prepare")]
    PrepareProcess(ProcessRequest),
    #[serde(rename = "process.start")]
    StartProcess(ProcessId),
    #[serde(rename = "process.writeInput")]
    WriteProcessInput(ProcessWrite),
    #[serde(rename = "process.readOutput")]
    ReadProcessOutput(ProcessRead),
    #[serde(rename = "process.done")]
    ProcessDone(ProcessId),
    #[serde(rename = "process.terminate")]
    TerminateProcess(ProcessId),
    #[serde(rename = "terminal.open")]
    OpenTerminal(TerminalOpen),
    #[serde(rename = "terminal.send")]
    SendTerminal(TerminalSend),
    #[serde(rename = "terminal.sendFrame")]
    SendTerminalFrame(TerminalSendFrame),
    #[serde(rename = "terminal.read")]
    ReadTerminal(TerminalRead),
    #[serde(rename = "terminal.resize")]
    ResizeTerminal(TerminalResize),
    #[serde(rename = "terminal.signal")]
    SignalTerminal(TerminalSignal),
    #[serde(rename = "terminal.list")]
    ListTerminals(Empty),
    #[serde(rename = "terminal.close")]
    CloseTerminal(TerminalId),
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Empty {}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HelloRequest {
    pub protocol: u32,
    pub workspace: String,
    pub lease_ms: u64,
    /// The deployment's process policy. Omission selects a filesystem session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_mode: Option<SandboxMode>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Hello {
    pub protocol: u32,
    pub hash: String,
    pub platform: Platform,
    pub workspace: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_mode: Option<SandboxMode>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Platform {
    Linux,
    Darwin,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ResolveRequest {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Target {
    pub target_key: String,
    pub display_path: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReadTextRequest {
    pub target: Target,
}

/// Read a raster through the authenticated helper's workspace capability.
#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReadImageRequest {
    pub path: String,
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declared: Option<ImageMediaType>,
    /// Connection limit for the complete JSON response frame.
    pub max_frame_bytes: usize,
}

/// One verified, normalized raster and the remote path used to read it.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReadImageResult {
    pub path: String,
    pub reference: ImageAttachmentRef,
    /// Canonical base64 of the normalized object.
    pub data: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FileToolCall {
    pub cwd: String,
    pub name: String,
    pub arguments: Value,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub enum ToolResult {
    Success {
        value: Value,
        content: Vec<ContentBlock>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        meta: Option<Value>,
    },
    Failure {
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<ToolError>,
    },
}

/// Execute the bound LSP tool in the current SSH workspace directory.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LspCall {
    pub cwd: String,
    pub arguments: Value,
}

/// Discover project skills in the specified workspace directory.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SkillList {
    pub cwd: String,
}

/// Load a skill by name in the current project. No file path crosses this seam.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SkillGet {
    pub cwd: String,
    pub name: String,
}

/// An ordinary process with independently configured standard streams.
#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProcessRequest {
    pub argv: Vec<String>,
    /// Absolute working directory in the verified remote workspace.
    pub cwd: String,
    pub stdin: ProcessInput,
    pub stdout_max_bytes: usize,
    pub stderr_max_bytes: usize,
    /// Stream complete output with backpressure while retaining the final tail.
    #[serde(default)]
    pub stdout_stream: bool,
    #[serde(default)]
    pub stderr_stream: bool,
    /// Attach the inherited duplex subprocess control channel.
    #[serde(default)]
    pub control_stream: bool,
    /// Process execution deadline, independent of administrative RPC timeouts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum ProcessInput {
    #[default]
    Null,
    Bytes {
        base64: String,
    },
    Stream,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ProcessStream {
    Stdout,
    Stderr,
    Control,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ProcessWriteStream {
    Stdin,
    Control,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProcessWrite {
    pub id: Uuid,
    pub stream: ProcessWriteStream,
    pub offset: u64,
    pub data: String,
    /// Finish the write direction after these bytes are sent.
    pub eof: bool,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProcessWritten {
    pub next_offset: u64,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProcessRead {
    pub id: Uuid,
    pub stream: ProcessStream,
    pub offset: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProcessChunk {
    pub data: String,
    pub next_offset: u64,
    /// A separate empty chunk confirms the end of this output stream.
    pub eof: bool,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProcessId {
    pub id: Uuid,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProcessStarted {
    pub pid: u32,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProcessOutput {
    /// Retained tail encoded as base64. This also preserves non-UTF-8 bytes.
    pub tail: String,
    pub total_bytes: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProcessResult {
    pub exit_code: Option<i32>,
    pub signal: Option<String>,
    pub timed_out: bool,
    pub stdout: ProcessOutput,
    pub stderr: ProcessOutput,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalOpen {
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalId {
    pub id: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalSend {
    pub id: String,
    pub text: String,
    pub submit: bool,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TerminalSendFrame {
    pub id: String,
    pub text: String,
    pub start_line: String,
    pub status_prefix: String,
    pub timeout_ms: u32,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalRead {
    pub id: String,
    pub offset: usize,
    pub count: usize,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalResize {
    pub id: String,
    pub rows: u16,
    pub cols: u16,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalSignal {
    pub id: String,
    pub signal: Signal,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Failure {
    pub name: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}
