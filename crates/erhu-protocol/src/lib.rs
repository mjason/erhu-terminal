//! Wire framing shared by the CLI and daemon. See README.md for the Swift client contract.

use std::io;

pub const ALPN: &[u8] = b"erhu/2";
pub const MAX_PAYLOAD: usize = 16 * 1024;
pub const TOKEN_LEN: usize = 32;
pub const HEADER_LEN: usize = 5;
pub const MAIN_SESSION: &str = "main";
pub const INPUT_METHOD_SCOPE_LEN: usize = 32;
pub const INPUT_METHOD_MARKER: &str = "\x1b]8;;erhu-ime:";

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
            _ => Err(invalid("unknown frame type")),
        }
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
}
