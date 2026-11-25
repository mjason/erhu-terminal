use anyhow::Result;
use erhu_protocol::{HEADER_LEN, Kind, decode_header, header};
use quinn::{RecvStream, SendStream};

pub async fn send(stream: &mut SendStream, kind: Kind, payload: &[u8]) -> Result<()> {
    stream.write_all(&header(kind, payload.len())?).await?;
    stream.write_all(payload).await?;
    Ok(())
}

pub async fn receive<'a>(
    stream: &mut RecvStream,
    payload: &'a mut [u8; erhu_protocol::MAX_PAYLOAD],
) -> Result<(Kind, &'a [u8])> {
    let mut bytes = [0; HEADER_LEN];
    stream.read_exact(&mut bytes).await?;
    let (kind, len) = decode_header(bytes)?;
    stream.read_exact(&mut payload[..len]).await?;
    Ok((kind, &payload[..len]))
}
