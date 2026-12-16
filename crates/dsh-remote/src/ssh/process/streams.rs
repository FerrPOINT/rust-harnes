use std::io;

use base64::{Engine, engine::general_purpose::STANDARD};
use dsh_protocol::ssh::{
    Failure, PROCESS_CHUNK_BYTES, ProcessChunk, ProcessInput, ProcessRead, ProcessStream,
    ProcessWrite, ProcessWriteStream, ProcessWritten,
};
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;

use super::super::helper::refusal;

const QUEUE_CHUNKS: usize = 4;
pub(super) const STREAM_BUDGET: usize = (QUEUE_CHUNKS + 4) * PROCESS_CHUNK_BYTES;

pub(super) struct Streams {
    stdin: Option<Mutex<InputWriter>>,
    stdout: Option<Mutex<OutputReader>>,
    stderr: Option<Mutex<OutputReader>>,
    control_input: Option<Mutex<InputWriter>>,
    control_output: Option<Mutex<OutputReader>>,
}

pub(super) enum PreparedInput {
    Null,
    Bytes(Vec<u8>),
    Stream,
}

impl PreparedInput {
    pub(super) fn decode(input: ProcessInput, limit: usize) -> Result<Self, Failure> {
        match input {
            ProcessInput::Null => Ok(Self::Null),
            ProcessInput::Bytes { base64 } => decode(&base64, limit).map(Self::Bytes),
            ProcessInput::Stream => Ok(Self::Stream),
        }
    }

    pub(super) fn budget(&self) -> usize {
        match self {
            Self::Null => 0,
            Self::Bytes(bytes) => bytes.len(),
            Self::Stream => STREAM_BUDGET,
        }
    }
}

pub(super) enum InputPipe {
    Null,
    Bytes(Vec<u8>),
    Stream(mpsc::Receiver<InputChunk>),
}

pub(super) struct Pipes {
    pub(super) stdin: InputPipe,
    pub(super) stdout: Option<mpsc::Sender<Vec<u8>>>,
    pub(super) stderr: Option<mpsc::Sender<Vec<u8>>>,
    pub(super) control: Option<ControlPipes>,
}

pub(super) struct ControlPipes {
    pub(super) input: InputPipe,
    pub(super) output: mpsc::Sender<Vec<u8>>,
}

pub(super) struct InputChunk {
    bytes: Vec<u8>,
    eof: bool,
}

struct InputWriter {
    queue: mpsc::Sender<InputChunk>,
    offset: u64,
    eof: bool,
}

struct OutputReader {
    queue: mpsc::Receiver<Vec<u8>>,
    offset: u64,
    pending: Option<ProcessChunk>,
    settled: bool,
}

impl Streams {
    pub(super) fn open(
        input: PreparedInput,
        stdout: bool,
        stderr: bool,
        control: bool,
    ) -> (Self, Pipes) {
        let (writer, stdin) = match input {
            PreparedInput::Null => (None, InputPipe::Null),
            PreparedInput::Bytes(bytes) => (None, InputPipe::Bytes(bytes)),
            PreparedInput::Stream => {
                let (writer, pipe) = input_pipe();
                (Some(writer), pipe)
            }
        };
        let (stdout_reader, stdout) = output_pipe(stdout);
        let (stderr_reader, stderr) = output_pipe(stderr);
        let (control_input, control_output, control) = if control {
            let (writer, input) = input_pipe();
            let (reader, output) = output_channel();
            (
                Some(writer),
                Some(reader),
                Some(ControlPipes { input, output }),
            )
        } else {
            (None, None, None)
        };
        (
            Self {
                stdin: writer,
                stdout: stdout_reader,
                stderr: stderr_reader,
                control_input,
                control_output,
            },
            Pipes {
                stdin,
                stdout,
                stderr,
                control,
            },
        )
    }

    pub(super) fn settled(&self) -> bool {
        [&self.stdout, &self.stderr, &self.control_output]
            .into_iter()
            .all(|reader| {
                reader
                    .as_ref()
                    .is_none_or(|reader| reader.try_lock().is_ok_and(|state| state.settled))
            })
    }

    pub(super) async fn write(&self, request: ProcessWrite) -> Result<ProcessWritten, Failure> {
        let bytes = decode(&request.data, PROCESS_CHUNK_BYTES)?;
        if bytes.is_empty() && !request.eof {
            return Err(refusal(
                "SSH_PROCESS_INVALID",
                "empty input chunk requires EOF",
            ));
        }
        let writer = match request.stream {
            ProcessWriteStream::Stdin => &self.stdin,
            ProcessWriteStream::Control => &self.control_input,
        };
        let mut writer = writer.as_ref().ok_or_else(unavailable)?.lock().await;
        if writer.eof {
            return Err(input_closed(request.stream));
        }
        if request.offset != writer.offset {
            return Err(cursor());
        }
        let next_offset = writer
            .offset
            .checked_add(bytes.len() as u64)
            .ok_or_else(cursor)?;
        // A cancelled reservation does not publish input. Once a permit is
        // obtained, enqueue the bytes and advance the cursor in the same poll.
        writer
            .queue
            .reserve()
            .await
            .map_err(|_| input_closed(request.stream))?
            .send(InputChunk {
                bytes,
                eof: request.eof,
            });
        writer.offset = next_offset;
        writer.eof = request.eof;
        Ok(ProcessWritten { next_offset })
    }

    pub(super) async fn read(&self, request: ProcessRead) -> Result<ProcessChunk, Failure> {
        let reader = match request.stream {
            ProcessStream::Stdout => &self.stdout,
            ProcessStream::Stderr => &self.stderr,
            ProcessStream::Control => &self.control_output,
        };
        let mut reader = reader.as_ref().ok_or_else(unavailable)?.lock().await;
        if let Some(chunk) = &reader.pending {
            if request.offset == reader.offset {
                return Ok(chunk.clone());
            }
            if chunk.eof || request.offset != chunk.next_offset {
                return Err(cursor());
            }
            reader.offset = chunk.next_offset;
            reader.pending = None;
        }
        if request.offset != reader.offset {
            return Err(cursor());
        }
        let Some(bytes) = reader.queue.recv().await else {
            reader.settled = true;
            return Err(refusal(
                "SSH_PROCESS_OUTPUT_INTERRUPTED",
                "output stopped before the end of the stream",
            ));
        };
        let chunk = ProcessChunk {
            data: STANDARD.encode(&bytes),
            next_offset: reader
                .offset
                .checked_add(bytes.len() as u64)
                .ok_or_else(cursor)?,
            eof: bytes.is_empty(),
        };
        reader.settled = chunk.eof;
        reader.pending = Some(chunk.clone());
        Ok(chunk)
    }
}

fn input_pipe() -> (Mutex<InputWriter>, InputPipe) {
    let (queue, receiver) = mpsc::channel(QUEUE_CHUNKS);
    let writer = InputWriter {
        queue,
        offset: 0,
        eof: false,
    };
    (Mutex::new(writer), InputPipe::Stream(receiver))
}

fn output_pipe(enabled: bool) -> (Option<Mutex<OutputReader>>, Option<mpsc::Sender<Vec<u8>>>) {
    if enabled {
        let (reader, sender) = output_channel();
        (Some(reader), Some(sender))
    } else {
        (None, None)
    }
}

fn output_channel() -> (Mutex<OutputReader>, mpsc::Sender<Vec<u8>>) {
    let (sender, queue) = mpsc::channel(QUEUE_CHUNKS);
    let reader = OutputReader {
        queue,
        offset: 0,
        pending: None,
        settled: false,
    };
    (Mutex::new(reader), sender)
}

pub(super) async fn write_input(
    mut writer: impl AsyncWrite + Unpin,
    input: InputPipe,
    stop: CancellationToken,
) -> io::Result<()> {
    let transfer = async {
        match input {
            InputPipe::Null => (),
            InputPipe::Bytes(bytes) => writer.write_all(&bytes).await?,
            InputPipe::Stream(mut queue) => {
                while let Some(chunk) = queue.recv().await {
                    writer.write_all(&chunk.bytes).await?;
                    if chunk.eof {
                        break;
                    }
                }
            }
        }
        writer.shutdown().await
    };
    tokio::select! {
        biased;
        _ = stop.cancelled() => Ok(()),
        result = transfer => match result {
            Err(error) if matches!(error.kind(), io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset | io::ErrorKind::NotConnected) => Ok(()),
            result => result,
        },
    }
}

fn decode(encoded: &str, limit: usize) -> Result<Vec<u8>, Failure> {
    let invalid = || {
        refusal(
            "SSH_PROCESS_INVALID",
            "invalid base64 input or input chunk size",
        )
    };
    if encoded.len() > limit.div_ceil(3) * 4 {
        return Err(invalid());
    }
    STANDARD
        .decode(encoded)
        .ok()
        .filter(|bytes| bytes.len() <= limit)
        .ok_or_else(invalid)
}

fn unavailable() -> Failure {
    refusal(
        "SSH_PROCESS_STDIO_UNAVAILABLE",
        "the requested stream was not opened",
    )
}

fn cursor() -> Failure {
    refusal("SSH_PROCESS_CURSOR", "unexpected process stream offset")
}

fn input_closed(stream: ProcessWriteStream) -> Failure {
    match stream {
        ProcessWriteStream::Stdin => refusal("SSH_PROCESS_STDIN_CLOSED", "process stdin is closed"),
        ProcessWriteStream::Control => refusal(
            "SSH_PROCESS_CONTROL_CLOSED",
            "process control input is closed",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use uuid::Uuid;

    #[tokio::test]
    async fn cancelling_a_blocked_write_does_not_advance_stdin() {
        let (streams, pipes) = Streams::open(PreparedInput::Stream, false, false, false);
        let InputPipe::Stream(mut input) = pipes.stdin else {
            panic!("expected streamed stdin");
        };
        let id = Uuid::new_v4();
        let write = |offset: usize| ProcessWrite {
            id,
            stream: ProcessWriteStream::Stdin,
            offset: offset as u64,
            data: STANDARD.encode([offset as u8]),
            eof: false,
        };
        for offset in 0..QUEUE_CHUNKS {
            streams.write(write(offset)).await.unwrap();
        }
        let blocked = streams.write(write(QUEUE_CHUNKS));
        assert!(
            tokio::time::timeout(Duration::from_millis(50), blocked)
                .await
                .is_err()
        );
        assert_eq!(input.recv().await.unwrap().bytes, [0]);
        let result = streams.write(write(QUEUE_CHUNKS)).await.unwrap();
        assert_eq!(result.next_offset, (QUEUE_CHUNKS + 1) as u64);
        for offset in 1..=QUEUE_CHUNKS {
            assert_eq!(input.recv().await.unwrap().bytes, [offset as u8]);
        }
    }

    #[tokio::test]
    async fn output_remains_owned_until_eof_or_interruption_is_observed() {
        let (streams, pipes) = Streams::open(PreparedInput::Null, true, true, false);
        let stdout = pipes.stdout.unwrap();
        let id = Uuid::new_v4();
        let read = |stream, offset| ProcessRead { id, stream, offset };
        stdout.send(vec![0, 0xff]).await.unwrap();
        let first = streams.read(read(ProcessStream::Stdout, 0)).await.unwrap();
        assert_eq!(first.next_offset, 2);
        let repeated = streams.read(read(ProcessStream::Stdout, 0)).await.unwrap();
        assert_eq!(repeated.data, first.data);
        assert!(!streams.settled());

        let following = streams.read(read(ProcessStream::Stdout, 2));
        assert!(
            tokio::time::timeout(Duration::from_millis(50), following)
                .await
                .is_err()
        );
        stdout.send(Vec::new()).await.unwrap();
        let eof = streams.read(read(ProcessStream::Stdout, 2)).await.unwrap();
        assert!(eof.eof);
        assert_eq!(eof.next_offset, 2);
        assert!(!streams.settled());

        drop(pipes.stderr);
        let interrupted = streams
            .read(read(ProcessStream::Stderr, 0))
            .await
            .unwrap_err();
        assert_eq!(
            interrupted.code.as_deref(),
            Some("SSH_PROCESS_OUTPUT_INTERRUPTED")
        );
        assert!(streams.settled());
    }
}
