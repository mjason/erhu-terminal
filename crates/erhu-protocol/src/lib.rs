//! Wire framing shared by the CLI and daemon. See README.md for the Swift client contract.

pub mod native_status;
#[cfg(unix)]
pub mod preview_origin;
pub mod spc;
use std::io;

pub const ALPN: &[u8] = b"erhu/2";
pub const MAX_PAYLOAD: usize = 16 * 1024;
pub const TOKEN_LEN: usize = 32;
pub const HEADER_LEN: usize = 5;
pub const MAIN_SESSION: &str = "main";
pub const REMOTE_CLIPBOARD_ENV: &str = "ERHU_REMOTE_CLIPBOARD";
pub const INPUT_METHOD_SCOPE_LEN: usize = 32;
pub const INPUT_METHOD_MARKER: &str = "\x1b]8;;erhu-ime:";
pub const NATIVE_STATUS: u32 = 1;
pub const SPC_IME: u32 = 2;
pub const SESSION_RESUME: u32 = 4;
pub const NATIVE_SPC: u32 = 8;
pub const NATIVE_METRICS: u32 = 16;
/// With NATIVE_STATUS, all reported rows belong to the terminal.
pub const EXTERNAL_STATUS: u32 = 0x20;
pub const TAB_ACTIONS: u32 = 0x40;
pub const TASK_INPUT: u32 = 0x80;
pub type ResumeId = [u8; 16];

pub fn decode_capabilities(bytes: &[u8]) -> io::Result<(u32, &[u8])> {
    let (mask, body) = bytes
        .split_first_chunk::<4>()
        .ok_or_else(|| invalid("missing capability mask"))?;
    Ok((u32::from_be_bytes(*mask), body))
}

#[derive(Debug, PartialEq, Eq)]
pub struct SelectTab {
    pub request_id: u32,
    pub epoch: u64,
    pub tab_id: u64,
}

impl SelectTab {
    pub fn decode(bytes: &[u8]) -> io::Result<Self> {
        let (id, tail) = bytes
            .split_first_chunk::<4>()
            .ok_or_else(|| invalid("missing request ID"))?;
        let (epoch, tab) = tail
            .split_first_chunk::<8>()
            .ok_or_else(|| invalid("missing epoch"))?;
        Ok(Self {
            request_id: u32::from_be_bytes(*id),
            epoch: u64::from_be_bytes(*epoch),
            tab_id: u64::from_be_bytes(tab.try_into().map_err(|_| invalid("invalid tab ID"))?),
        })
    }
}

pub const TAKEN_OVER: u32 = 0x4552;

#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    Attach = 1,
    Ready = 2,
    Input = 3,
    Output = 4,
    Resize = 5,
    Detach = 6,
    Exit = 7,
    Error = 8,
    ListSessions = 9,
    SessionList = 10,
    AttachWithInputMethod = 11,
    InputMethod = 12,
    Takeover = 13,
    TakeoverResult = 14,
    Workspace = 32,
    Resume = 33,
    SpcAction = 34,
    MetricsSubscription = 35,
    MetricsSample = 36,
    MoveTab = 37,
    RenameTab = 38,
    CloseTab = 39,
    TaskInput = 40,
    ClipboardUpload = 25,
    ClipboardFileUpload = 26,
    AttachWithCapabilities = 27,
    ReadyWithCapabilities = 28,
    StatusSnapshot = 29,
    SelectTab = 30,
    StatusResult = 31,
}

impl TryFrom<u8> for Kind {
    type Error = io::Error;

    fn try_from(value: u8) -> io::Result<Self> {
        match value {
            1 => Ok(Self::Attach),
            2 => Ok(Self::Ready),
            3 => Ok(Self::Input),
            4 => Ok(Self::Output),
            5 => Ok(Self::Resize),
            6 => Ok(Self::Detach),
            7 => Ok(Self::Exit),
            8 => Ok(Self::Error),
            9 => Ok(Self::ListSessions),
            10 => Ok(Self::SessionList),
            11 => Ok(Self::AttachWithInputMethod),
            12 => Ok(Self::InputMethod),
            13 => Ok(Self::Takeover),
            14 => Ok(Self::TakeoverResult),
            32 => Ok(Self::Workspace),
            33 => Ok(Self::Resume),
            34 => Ok(Self::SpcAction),
            35 => Ok(Self::MetricsSubscription),
            36 => Ok(Self::MetricsSample),
            37 => Ok(Self::MoveTab),
            38 => Ok(Self::RenameTab),
            39 => Ok(Self::CloseTab),
            40 => Ok(Self::TaskInput),
            25 => Ok(Self::ClipboardUpload),
            26 => Ok(Self::ClipboardFileUpload),
            27 => Ok(Self::AttachWithCapabilities),
            28 => Ok(Self::ReadyWithCapabilities),
            29 => Ok(Self::StatusSnapshot),
            30 => Ok(Self::SelectTab),
            31 => Ok(Self::StatusResult),
            _ => Err(invalid("unknown frame type")),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Takeover {
    pub id: u32,
    pub size: Size,
}

impl Takeover {
    pub fn encode(self) -> [u8; 8] {
        let [a, b, c, d] = self.id.to_be_bytes();
        let [e, f, g, h] = self.size.encode();
        [a, b, c, d, e, f, g, h]
    }

    pub fn decode(bytes: &[u8]) -> io::Result<Self> {
        let (id, size) = bytes
            .split_first_chunk::<4>()
            .ok_or_else(|| invalid("missing takeover request ID"))?;
        Ok(Self {
            id: u32::from_be_bytes(*id),
            size: Size::decode(size)?,
        })
    }
}

#[derive(Debug, Eq, PartialEq)]
pub struct TakeoverResult<'a> {
    pub id: u32,
    pub detached: u16,
    pub error: Option<&'a str>,
}

impl<'a> TakeoverResult<'a> {
    pub fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend(self.id.to_be_bytes());
        bytes.push(u8::from(self.error.is_some()));
        bytes.extend(self.detached.to_be_bytes());
        if let Some(error) = self.error {
            bytes.extend(error.as_bytes());
        }
        bytes
    }

    pub fn decode(bytes: &'a [u8]) -> io::Result<Self> {
        let ([a, b, c, d, status, count_hi, count_lo], tail) = bytes
            .split_first_chunk::<7>()
            .ok_or_else(|| invalid("incomplete takeover result"))?;
        let error = match *status {
            0 if tail.is_empty() => None,
            1 if !tail.is_empty() => {
                Some(std::str::from_utf8(tail).map_err(|_| invalid("invalid takeover error"))?)
            }
            _ => return Err(invalid("invalid takeover status")),
        };
        Ok(Self {
            id: u32::from_be_bytes([*a, *b, *c, *d]),
            detached: u16::from_be_bytes([*count_hi, *count_lo]),
            error,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InputMethod {
    pub ascii: bool,
    pub scope: [u8; INPUT_METHOD_SCOPE_LEN],
}

impl InputMethod {
    pub fn encode(self) -> [u8; INPUT_METHOD_SCOPE_LEN + 1] {
        let mut payload = [0; INPUT_METHOD_SCOPE_LEN + 1];
        payload[0] = self.ascii.into();
        payload[1..].copy_from_slice(&self.scope);
        payload
    }

    pub fn decode(payload: &[u8]) -> io::Result<Self> {
        let (mode, scope) = payload
            .split_first()
            .ok_or_else(|| invalid("empty input method event"))?;
        if !matches!(mode, 0 | 1) || !scope.iter().all(u8::is_ascii_hexdigit) {
            return Err(invalid("invalid input method event"));
        }
        Ok(Self {
            ascii: *mode == 1,
            scope: scope
                .try_into()
                .map_err(|_| invalid("invalid input method scope"))?,
        })
    }
}

pub fn header(kind: Kind, len: usize) -> io::Result<[u8; HEADER_LEN]> {
    if len > MAX_PAYLOAD {
        return Err(invalid("frame too large"));
    }
    let mut bytes = [0; HEADER_LEN];
    bytes[0] = kind as u8;
    bytes[1..].copy_from_slice(&(len as u32).to_be_bytes());
    Ok(bytes)
}

pub fn decode_header(bytes: [u8; HEADER_LEN]) -> io::Result<(Kind, usize)> {
    let [kind, a, b, c, d] = bytes;
    let len = u32::from_be_bytes([a, b, c, d]) as usize;
    let kind = Kind::try_from(kind)?;
    header(kind, len)?;
    Ok((kind, len))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Size {
    pub cols: u16,
    pub rows: u16,
}

impl Size {
    pub fn encode(self) -> [u8; 4] {
        let [a, b] = self.cols.to_be_bytes();
        let [c, d] = self.rows.to_be_bytes();
        [a, b, c, d]
    }

    pub fn decode(bytes: &[u8]) -> io::Result<Self> {
        let &[a, b, c, d] = bytes else {
            return Err(invalid("invalid terminal size"));
        };
        let cols = u16::from_be_bytes([a, b]);
        let rows = u16::from_be_bytes([c, d]);
        if !(1..=1000).contains(&cols) || !(1..=1000).contains(&rows) {
            return Err(invalid("terminal size out of range"));
        }
        Ok(Self { cols, rows })
    }
}

pub struct Attach<'a> {
    pub token: &'a [u8; TOKEN_LEN],
    pub size: Size,
    pub session: &'a str,
    pub client: Option<&'a str>,
}

/// Resume is a distinct first frame: an older peer must never treat it as
/// permission for an unconditional attach.
pub fn decode_resume(bytes: &[u8]) -> io::Result<(u32, ResumeId, Attach<'_>)> {
    let (mask, body) = decode_capabilities(bytes)?;
    let (id, rest) = body
        .split_first_chunk::<16>()
        .ok_or_else(|| invalid("missing resume ID"))?;
    let request = Attach::decode(rest)?;
    if mask & SESSION_RESUME == 0 || request.client.is_some() {
        return Err(invalid("invalid resume request"));
    }
    Ok((mask, *id, request))
}

impl Attach<'_> {
    pub fn encode(&self) -> io::Result<Vec<u8>> {
        if !self.session.is_empty() {
            validate_name(self.session)?;
        }
        let size = self.size.encode();
        Size::decode(&size)?;
        let mut bytes = Vec::with_capacity(TOKEN_LEN + size.len() + self.session.len());
        bytes.extend(self.token);
        bytes.extend(size);
        bytes.extend(self.session.as_bytes());
        if let Some(client) = self.client {
            validate_name(client)?;
            bytes.push(0);
            bytes.extend(client.as_bytes());
        }
        Ok(bytes)
    }

    pub fn decode(bytes: &[u8]) -> io::Result<Attach<'_>> {
        let (token, remaining) = bytes
            .split_first_chunk::<TOKEN_LEN>()
            .ok_or_else(|| invalid("incomplete attach request"))?;
        let (size, session) = remaining
            .split_first_chunk::<4>()
            .ok_or_else(|| invalid("missing initial terminal size"))?;
        let session = std::str::from_utf8(session).map_err(|_| invalid("invalid session name"))?;
        let (session, client) = match session.split_once('\0') {
            Some((session, client)) => (session, Some(client)),
            None => (session, None),
        };
        let session = if session.is_empty() {
            MAIN_SESSION
        } else {
            validate_name(session)?;
            session
        };
        if let Some(client) = client {
            validate_name(client)?;
        }
        Ok(Attach {
            token,
            size: Size::decode(size)?,
            session,
            client,
        })
    }
}

pub fn validate_name(session: &str) -> io::Result<()> {
    if session.len() <= 64
        && session
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && session
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        Ok(())
    } else {
        Err(invalid(
            "name must be 1–64 ASCII letters, digits, underscores or hyphens and start with a letter or digit",
        ))
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_requires_an_id_capability_and_an_unnamed_attach() {
        let mut bytes = 5u32.to_be_bytes().to_vec();
        bytes.extend([3; 16]);
        bytes.extend([42; TOKEN_LEN]);
        bytes.extend([0, 80, 0, 24]);
        bytes.extend(b"work");
        assert_eq!(Kind::try_from(33).unwrap(), Kind::Resume);
        let (mask, id, request) = decode_resume(&bytes).unwrap();
        assert_eq!(mask, NATIVE_STATUS | SESSION_RESUME);
        assert_eq!(id, [3; 16]);
        assert_eq!(request.session, "work");
        assert_eq!(request.token, &[42; TOKEN_LEN]);
        for end in 0..56 {
            assert!(decode_resume(&bytes[..end]).is_err());
        }
        bytes[3] = 1;
        assert!(decode_resume(&bytes).is_err());
        bytes[3] = 5;
        bytes.extend(b"\0other");
        assert!(decode_resume(&bytes).is_err());
    }

    #[test]
    fn native_status_wire_vectors() {
        let request = [0, 0, 0, 42, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 3];
        assert_eq!(
            header(Kind::SelectTab, request.len()).unwrap(),
            [30, 0, 0, 0, 20]
        );
        assert_eq!(
            SelectTab::decode(&request).unwrap(),
            SelectTab {
                request_id: 42,
                epoch: 1,
                tab_id: 3
            }
        );
        assert!(SelectTab::decode(&request[1..]).is_err());
        assert!(SelectTab::decode(&[0; 21]).is_err());
        assert!(decode_capabilities(&[0; 3]).is_err());
        assert_eq!(
            decode_capabilities(&[0, 0, 0, 3, 42]).unwrap(),
            (NATIVE_STATUS | SPC_IME, &[42][..])
        );
    }

    #[test]
    fn attach_preserves_wire_order() {
        let request = Attach {
            token: &[0x42; TOKEN_LEN],
            size: Size {
                cols: 160,
                rows: 48,
            },
            session: "work-1",
            client: None,
        };
        let bytes = request.encode().unwrap();
        assert_eq!(&bytes[TOKEN_LEN..], b"\x00\xa0\x00\x30work-1");
        let decoded = Attach::decode(&bytes).unwrap();
        assert_eq!(decoded.token, request.token);
        assert_eq!(decoded.size, request.size);
        assert_eq!(decoded.session, request.session);
    }

    #[test]
    fn rejects_invalid_frames_and_attach_arguments() {
        assert!(decode_header([1, 0, 0, 64, 1]).is_err());
        for retired in [15, 16] {
            assert!(decode_header([retired, 0, 0, 0, 0]).is_err());
        }
        assert!(decode_header([99, 0, 0, 0, 0]).is_err());
        assert!(Size::decode(&[0; 4]).is_err());
        assert!(validate_name("--create").is_err());
        assert!(validate_name("../work").is_err());
    }

    #[test]
    fn named_attach_uses_a_nul_separator() {
        let request = Attach {
            token: &[0; TOKEN_LEN],
            size: Size {
                cols: 120,
                rows: 40,
            },
            session: "work",
            client: Some("desk"),
        };
        let bytes = request.encode().unwrap();
        assert_eq!(&bytes[TOKEN_LEN..], b"\x00\x78\x00\x28work\x00desk");
        assert_eq!(Attach::decode(&bytes).unwrap().client, Some("desk"));
        assert!(Attach::decode(&bytes[..37]).is_ok());
        assert!(Attach::decode(&bytes[..41]).is_err());
    }

    #[test]
    fn omitted_session_defaults_to_main() {
        for client in [None, Some("desk")] {
            let bytes = Attach {
                token: &[0; TOKEN_LEN],
                size: Size { cols: 80, rows: 24 },
                session: "",
                client,
            }
            .encode()
            .unwrap();
            let request = Attach::decode(&bytes).unwrap();
            assert_eq!(request.session, MAIN_SESSION);
            assert_eq!(request.client, client);
        }
    }

    #[test]
    fn takeover_carries_dimensions_and_a_correlated_result() {
        let request = Takeover {
            id: 42,
            size: Size {
                cols: 153,
                rows: 44,
            },
        };
        assert_eq!(request.encode(), [0, 0, 0, 42, 0, 153, 0, 44]);
        assert_eq!(Takeover::decode(&request.encode()).unwrap(), request);
        assert!(Takeover::decode(&[0; 8]).is_err());

        let result = TakeoverResult {
            id: 42,
            detached: 1,
            error: None,
        };
        assert_eq!(result.encode(), [0, 0, 0, 42, 0, 0, 1]);
        assert_eq!(TakeoverResult::decode(&result.encode()).unwrap(), result);
        let result = TakeoverResult {
            id: 42,
            detached: 0,
            error: Some("another takeover is in progress"),
        };
        assert_eq!(TakeoverResult::decode(&result.encode()).unwrap(), result);
    }
}
