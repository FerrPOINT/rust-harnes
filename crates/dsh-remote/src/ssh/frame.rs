use dsh_protocol::ssh::Frame;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::SshError;

pub(super) async fn receive<R: AsyncRead + Unpin>(
    input: &mut R,
    limit: usize,
) -> Result<Option<Frame>, SshError> {
    let mut prefix = [0; 4];
    if input.read(&mut prefix[..1]).await? == 0 {
        return Ok(None);
    }
    input.read_exact(&mut prefix[1..]).await?;
    let size = u32::from_be_bytes(prefix) as usize;
    if size == 0 || size > limit {
        return Err(SshError::FrameLength);
    }
    let mut payload = vec![0; size];
    input.read_exact(&mut payload).await?;
    Ok(Some(serde_json::from_slice(&payload)?))
}

pub(super) async fn send<W: AsyncWrite + Unpin>(
    output: &mut W,
    frame: &Frame,
    limit: usize,
) -> Result<(), SshError> {
    let payload = serde_json::to_vec(frame)?;
    if payload.len() > limit {
        return Err(SshError::FrameLength);
    }
    let length = u32::try_from(payload.len()).map_err(|_| SshError::FrameLength)?;
    output.write_all(&length.to_be_bytes()).await?;
    output.write_all(&payload).await?;
    output.flush().await?;
    Ok(())
}
