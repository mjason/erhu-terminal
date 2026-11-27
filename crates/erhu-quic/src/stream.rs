use anyhow::Result;
use erhu_protocol::{HEADER_LEN, Kind, decode_header, header};
use quinn::{RecvStream, SendStream};

pub fn prioritize_interactive(stream: &SendStream) -> Result<()> {
    // File and preview streams keep Quinn's default priority (0).
    stream.set_priority(1)?;
    Ok(())
}

pub async fn send(stream: &mut SendStream, kind: Kind, payload: &[u8]) -> Result<()> {
    let header = header(kind, payload.len())?;
    const SMALL_PAYLOAD: usize = 256;
    if payload.len() <= SMALL_PAYLOAD {
        let mut frame = [0; HEADER_LEN + SMALL_PAYLOAD];
        let length = HEADER_LEN + payload.len();
        frame[..HEADER_LEN].copy_from_slice(&header);
        frame[HEADER_LEN..length].copy_from_slice(payload);
        stream.write_all(&frame[..length]).await?;
        return Ok(());
    }
    stream.write_all(&header).await?;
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
