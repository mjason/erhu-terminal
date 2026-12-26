use anyhow::{Result, bail, ensure};
use erhu_protocol::MAX_PAYLOAD;
use erhu_protocol::preview_origin::Origin;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const REQUEST: u8 = 16; // local socket only
pub const OFFER: u8 = 17;
pub const ACCEPT: u8 = 18;
pub const ENTRY: u8 = 19;
pub const DATA: u8 = 20;
pub const DONE: u8 = 21;
pub const ERROR: u8 = 22;
pub const FETCH: u8 = 23;
pub const RESOURCE: u8 = 24;

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Get,
    Put,
    Preview,
    Web,
}

#[derive(Deserialize, Serialize)]
pub struct Offer {
    pub action: Action,
    #[serde(with = "byte_string")]
    pub name: Vec<u8>,
}

#[derive(Deserialize, Serialize)]
pub struct Request {
    pub session: String,
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<Origin>,
    pub offer: Offer,
}

#[derive(Deserialize, Serialize)]
pub struct UploadSource {
    #[serde(with = "byte_string")]
    pub name: Vec<u8>,
}

pub(super) mod byte_string {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&STANDARD.encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        STANDARD
            .decode(String::deserialize(deserializer)?)
            .map_err(D::Error::custom)
    }
}

pub async fn write(out: &mut (impl AsyncWrite + Unpin), kind: u8, bytes: &[u8]) -> Result<()> {
    ensure!(bytes.len() <= MAX_PAYLOAD, "file frame too large");
    let mut header = [kind, 0, 0, 0, 0];
    header[1..].copy_from_slice(&(bytes.len() as u32).to_be_bytes());
    out.write_all(&header).await?;
    out.write_all(bytes).await?;
    Ok(())
}

pub async fn read<'a>(
    input: &mut (impl AsyncRead + Unpin),
    bytes: &'a mut [u8; MAX_PAYLOAD],
) -> Result<(u8, &'a [u8])> {
    let mut header = [0; 5];
    input.read_exact(&mut header).await?;
    let [kind, a, b, c, d] = header;
    let len = u32::from_be_bytes([a, b, c, d]) as usize;
    ensure!(len <= MAX_PAYLOAD, "file frame too large");
    input.read_exact(&mut bytes[..len]).await?;
    if kind == ERROR {
        bail!("{}", String::from_utf8_lossy(&bytes[..len]));
    }
    Ok((kind, &bytes[..len]))
}

pub async fn send_json(
    out: &mut (impl AsyncWrite + Unpin),
    kind: u8,
    value: &impl Serialize,
) -> Result<()> {
    write(out, kind, &serde_json::to_vec(value)?).await
}

pub async fn receive_json<T: DeserializeOwned>(
    input: &mut (impl AsyncRead + Unpin),
    expected: u8,
) -> Result<T> {
    let mut buffer = [0; MAX_PAYLOAD];
    let (kind, payload) = read(input, &mut buffer).await?;
    ensure!(kind == expected, "unexpected file frame {kind}");
    Ok(serde_json::from_slice(payload)?)
}

pub async fn expect(input: &mut (impl AsyncRead + Unpin), expected: u8) -> Result<()> {
    let mut buffer = [0; MAX_PAYLOAD];
    let (kind, body) = read(input, &mut buffer).await?;
    ensure!(
        kind == expected && body.is_empty(),
        "unexpected file frame {kind}"
    );
    Ok(())
}

pub async fn error(out: &mut (impl AsyncWrite + Unpin), error: &anyhow::Error) {
    let message = format!("{error:#}");
    let end = message.floor_char_boundary(message.len().min(MAX_PAYLOAD));
    let _ = write(out, ERROR, &message.as_bytes()[..end]).await;
}
