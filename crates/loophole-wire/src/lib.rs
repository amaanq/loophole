//! The stream between loophole and loophole-agent. Each message is a kind byte, a little-endian
//! u32 payload length, then the payload.

use std::io::{self, Read, Write};

pub mod clipboard;

/// The agent listens here on the guest's loopback, and loophole reaches it over ssh.
pub const PORT: u16 = 15900;

const MAX_PAYLOAD: u32 = 64 << 20;

/// Sent by the agent.
#[derive(Debug, PartialEq, Eq)]
pub enum FromAgent {
    /// The size of the video in pixels, sent before the first picture and on every change.
    Hello {
        width: u32,
        height: u32,
        codec: Codec,
    },
    /// One access unit in Annex B form. Keyframes carry the parameter sets.
    Video {
        keyframe: bool,
        data: Vec<u8>,
    },
    Clipboard(String),
    /// The pointer's image, in video pixels, as straight-alpha BGRA rows.
    Cursor {
        width: u32,
        height: u32,
        hot_x: u32,
        hot_y: u32,
        data: Vec<u8>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    Hevc,
    H264,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Button {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

/// Sent by loophole.
#[derive(Debug, PartialEq, Eq)]
pub enum FromClient {
    /// A Linux evdev key code.
    Key {
        code: u16,
        down: bool,
    },
    /// A position in video pixels.
    Pointer {
        x: u32,
        y: u32,
    },
    Button {
        button: Button,
        down: bool,
    },
    /// Lines, positive is down and right.
    Scroll {
        dx: i32,
        dy: i32,
    },
    Keyframe,
    Clipboard(String),
    /// The pixels loophole has room for. The agent switches to the closest display mode.
    Resize {
        width: u32,
        height: u32,
    },
}

fn invalid(what: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what.into())
}

fn send(w: &mut impl Write, kind: u8, payload: &[u8]) -> io::Result<()> {
    let len = u32::try_from(payload.len()).map_err(|_| invalid("payload over 4 GiB"))?;
    let mut head = [0; 5];
    head[0] = kind;
    head[1..].copy_from_slice(&len.to_le_bytes());
    w.write_all(&head)?;
    w.write_all(payload)?;
    w.flush()
}

fn receive(r: &mut impl Read) -> io::Result<(u8, Vec<u8>)> {
    let mut head = [0; 5];
    r.read_exact(&mut head)?;
    let len = u32::from_le_bytes([head[1], head[2], head[3], head[4]]);

    if len > MAX_PAYLOAD {
        return Err(invalid(format!("a {len} byte message")));
    }

    let mut payload = vec![0; len as usize];
    r.read_exact(&mut payload)?;
    Ok((head[0], payload))
}

struct Fields<'a>(&'a [u8]);

impl Fields<'_> {
    fn take<const N: usize>(&mut self) -> io::Result<[u8; N]> {
        let (head, rest) = self
            .0
            .split_first_chunk()
            .ok_or_else(|| invalid("short message"))?;
        self.0 = rest;
        Ok(*head)
    }

    fn u32(&mut self) -> io::Result<u32> {
        self.take().map(u32::from_le_bytes)
    }

    fn i32(&mut self) -> io::Result<i32> {
        self.take().map(i32::from_le_bytes)
    }

    fn flag(&mut self) -> io::Result<bool> {
        self.take::<1>().map(|[b]| b != 0)
    }
}

fn text(payload: Vec<u8>) -> io::Result<String> {
    String::from_utf8(payload).map_err(|_| invalid("clipboard text is not UTF-8"))
}

impl FromAgent {
    pub fn write(&self, w: &mut impl Write) -> io::Result<()> {
        match self {
            Self::Hello {
                width,
                height,
                codec,
            } => {
                let mut p = [0; 9];
                p[..4].copy_from_slice(&width.to_le_bytes());
                p[4..8].copy_from_slice(&height.to_le_bytes());
                p[8] = *codec as u8;
                send(w, 0, &p)
            },
            Self::Video { keyframe, data } => {
                let len = u32::try_from(data.len() + 1).map_err(|_| invalid("huge picture"))?;
                let mut head = [0; 6];
                head[0] = 1;
                head[1..5].copy_from_slice(&len.to_le_bytes());
                head[5] = u8::from(*keyframe);
                w.write_all(&head)?;
                w.write_all(data)?;
                w.flush()
            },
            Self::Clipboard(text) => send(w, 2, text.as_bytes()),
            Self::Cursor {
                width,
                height,
                hot_x,
                hot_y,
                data,
            } => {
                let mut p = Vec::with_capacity(16 + data.len());

                for v in [width, height, hot_x, hot_y] {
                    p.extend_from_slice(&v.to_le_bytes());
                }

                p.extend_from_slice(data);
                send(w, 3, &p)
            },
        }
    }

    pub fn read(r: &mut impl Read) -> io::Result<Self> {
        let (kind, mut payload) = receive(r)?;
        let mut f = Fields(&payload);

        Ok(match kind {
            0 => Self::Hello {
                width: f.u32()?,
                height: f.u32()?,
                codec: match f.take()? {
                    [0] => Codec::Hevc,
                    [1] => Codec::H264,
                    [c] => return Err(invalid(format!("codec {c}"))),
                },
            },
            1 => {
                let keyframe = f.flag()?;
                payload.remove(0);
                Self::Video {
                    keyframe,
                    data: payload,
                }
            },
            2 => Self::Clipboard(text(payload)?),
            3 => {
                let (width, height, hot_x, hot_y) = (f.u32()?, f.u32()?, f.u32()?, f.u32()?);
                let data = f.0.to_vec();

                if Some(data.len()) != (width as usize).checked_mul(height as usize * 4) {
                    return Err(invalid(format!(
                        "a {width}x{height} cursor of {} bytes",
                        data.len()
                    )));
                }

                Self::Cursor {
                    width,
                    height,
                    hot_x,
                    hot_y,
                    data,
                }
            },
            _ => return Err(invalid(format!("agent message kind {kind}"))),
        })
    }
}

impl Button {
    const ALL: [Self; 5] = [
        Self::Left,
        Self::Right,
        Self::Middle,
        Self::Back,
        Self::Forward,
    ];
}

impl FromClient {
    pub fn write(&self, w: &mut impl Write) -> io::Result<()> {
        match self {
            Self::Key { code, down } => {
                let [lo, hi] = code.to_le_bytes();
                send(w, 0, &[lo, hi, u8::from(*down)])
            },
            Self::Pointer { x, y } => {
                let mut p = [0; 8];
                p[..4].copy_from_slice(&x.to_le_bytes());
                p[4..].copy_from_slice(&y.to_le_bytes());
                send(w, 1, &p)
            },
            Self::Button { button, down } => send(w, 2, &[*button as u8, u8::from(*down)]),
            Self::Scroll { dx, dy } => {
                let mut p = [0; 8];
                p[..4].copy_from_slice(&dx.to_le_bytes());
                p[4..].copy_from_slice(&dy.to_le_bytes());
                send(w, 3, &p)
            },
            Self::Keyframe => send(w, 4, &[]),
            Self::Clipboard(text) => send(w, 5, text.as_bytes()),
            Self::Resize { width, height } => {
                let mut p = [0; 8];
                p[..4].copy_from_slice(&width.to_le_bytes());
                p[4..].copy_from_slice(&height.to_le_bytes());
                send(w, 6, &p)
            },
        }
    }

    pub fn read(r: &mut impl Read) -> io::Result<Self> {
        let (kind, payload) = receive(r)?;
        let mut f = Fields(&payload);

        Ok(match kind {
            0 => Self::Key {
                code: f.take().map(u16::from_le_bytes)?,
                down: f.flag()?,
            },
            1 => Self::Pointer {
                x: f.u32()?,
                y: f.u32()?,
            },
            2 => {
                let [b] = f.take()?;
                let button = *Button::ALL
                    .get(usize::from(b))
                    .ok_or_else(|| invalid(format!("button {b}")))?;
                Self::Button {
                    button,
                    down: f.flag()?,
                }
            },
            3 => Self::Scroll {
                dx: f.i32()?,
                dy: f.i32()?,
            },
            4 => Self::Keyframe,
            5 => Self::Clipboard(text(payload)?),
            6 => Self::Resize {
                width: f.u32()?,
                height: f.u32()?,
            },
            _ => return Err(invalid(format!("client message kind {kind}"))),
        })
    }
}
