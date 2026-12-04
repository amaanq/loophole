use std::io::{BufReader, BufWriter, Read as _};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;

use anyhow::{Context as _, Result, bail};
use async_channel::{Receiver, Sender};
use loophole_wire::{Button, FromAgent, FromClient};

use crate::decode::Decoder;
use crate::input::Input;
use crate::listener::{CursorShape, Event};
use crate::proxies::button;

const KEY_LEFTCTRL: u32 = 29;
const KEY_RIGHTCTRL: u32 = 97;
const KEY_LEFTMETA: u32 = 125;
const KEY_RIGHTMETA: u32 = 126;

pub struct Connection {
    pub name: String,
    child: Child,
    writer: mpsc::Sender<FromClient>,
    swap_ctrl_cmd: bool,
    closed: Arc<AtomicBool>,
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Relaxed);
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Clone)]
pub struct AgentInput {
    writer: mpsc::Sender<FromClient>,
    swap_ctrl_cmd: bool,
}

#[derive(Clone)]
pub struct Clipboard(mpsc::Sender<FromClient>);

impl Clipboard {
    pub fn push(&self, text: &str) -> Result<()> {
        self.0
            .send(FromClient::Clipboard(text.to_owned()))
            .context("the agent connection is closed")
    }
}

impl AgentInput {
    pub(crate) fn send(&self, input: Input) -> Result<()> {
        let message = match input {
            Input::Key(code, down) => {
                let code = match code {
                    KEY_LEFTCTRL if self.swap_ctrl_cmd => KEY_LEFTMETA,
                    KEY_RIGHTCTRL if self.swap_ctrl_cmd => KEY_RIGHTMETA,
                    KEY_LEFTMETA if self.swap_ctrl_cmd => KEY_LEFTCTRL,
                    KEY_RIGHTMETA if self.swap_ctrl_cmd => KEY_RIGHTCTRL,
                    other => other,
                };
                let Ok(code) = u16::try_from(code) else {
                    return Ok(());
                };
                FromClient::Key { code, down }
            },
            Input::Abs(x, y) => FromClient::Pointer { x, y },
            Input::Rel(..) => return Ok(()),
            Input::Button(button::WHEEL_UP, true) => FromClient::Scroll { dx: 0, dy: -1 },
            Input::Button(button::WHEEL_DOWN, true) => FromClient::Scroll { dx: 0, dy: 1 },
            Input::Button(b, down) => {
                let button = match b {
                    button::LEFT => Button::Left,
                    button::MIDDLE => Button::Middle,
                    button::RIGHT => Button::Right,
                    button::SIDE => Button::Back,
                    button::EXTRA => Button::Forward,
                    _ => return Ok(()),
                };
                FromClient::Button { button, down }
            },
        };

        self.writer
            .send(message)
            .context("the agent connection is closed")
    }
}

impl Connection {
    pub fn input(&self) -> AgentInput {
        AgentInput {
            writer: self.writer.clone(),
            swap_ctrl_cmd: self.swap_ctrl_cmd,
        }
    }

    pub fn resize(&self, width: u32, height: u32) -> Result<()> {
        self.writer
            .send(FromClient::Resize { width, height })
            .context("the agent connection is closed")
    }

    pub fn clipboard(&self) -> Clipboard {
        Clipboard(self.writer.clone())
    }
}

struct Session {
    reader: BufReader<ChildStdout>,
    writer: mpsc::Sender<FromClient>,
    events: Sender<Event>,
    decoder: Decoder,
}

impl Session {
    fn run(mut self) -> Result<()> {
        let mut broken = false;

        loop {
            match FromAgent::read(&mut self.reader)? {
                FromAgent::Hello { .. } => {},
                FromAgent::Video { keyframe, data } => {
                    if broken && !keyframe {
                        continue;
                    }

                    broken = false;

                    match self.decoder.decode(&data) {
                        Ok(Some(frame)) => {
                            if self.events.try_send(Event::Scanout(frame)).is_err() {
                                return Ok(());
                            }
                        },
                        Ok(None) => {},
                        Err(e) => {
                            eprintln!("loophole: agent: {e:#}");
                            broken = true;
                            let _ = self.writer.send(FromClient::Keyframe);
                        },
                    }
                },
                FromAgent::Cursor {
                    width,
                    height,
                    hot_x,
                    hot_y,
                    data,
                } => {
                    let shape = CursorShape {
                        width: width as i32,
                        height: height as i32,
                        hot_x: hot_x as i32,
                        hot_y: hot_y as i32,
                        data,
                    };

                    if self.events.send_blocking(Event::Cursor(shape)).is_err() {
                        return Ok(());
                    }
                },
                FromAgent::Clipboard(text) => {
                    if self.events.send_blocking(Event::Clipboard(text)).is_err() {
                        return Ok(());
                    }
                },
            }
        }
    }
}

/// Reaches the agent through ssh, which brings its own login and encryption. Blocks until the
/// agent has said hello. `options` go to ssh before the target.
pub fn connect(
    target: &str,
    options: &[String],
    port: u16,
    swap_ctrl_cmd: bool,
) -> Result<(Connection, Receiver<Event>)> {
    let mut child = Command::new("ssh")
        .args([
            "-T",
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=5",
            "-o",
            "IPQoS=lowdelay",
        ])
        .arg("-W")
        .arg(format!("127.0.0.1:{port}"))
        .args(options)
        .arg(target)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("running ssh")?;

    let stdin = child.stdin.take().context("ssh stdin")?;
    let mut reader = BufReader::with_capacity(1 << 20, child.stdout.take().context("ssh stdout")?);
    let mut stderr = child.stderr.take().context("ssh stderr")?;

    let hello = FromAgent::read(&mut reader);

    if !matches!(hello, Ok(FromAgent::Hello { .. })) {
        let _ = child.kill();
        let _ = child.wait();
    }

    let codec = match hello {
        Ok(FromAgent::Hello { codec, .. }) => codec,
        Ok(other) => bail!("{target}: the agent began with {other:?}"),
        Err(e) => {
            let mut why = String::new();
            let _ = stderr.read_to_string(&mut why);
            let why = why.trim();
            bail!(
                "{target}: no agent on port {port}: {}",
                if why.is_empty() {
                    e.to_string()
                } else {
                    why.to_owned()
                }
            );
        },
    };

    let decoder = Decoder::new(codec)?;

    std::thread::Builder::new()
        .name("agent ssh".into())
        .spawn(move || {
            let mut why = String::new();
            let _ = stderr.read_to_string(&mut why);

            if !why.trim().is_empty() {
                eprintln!("loophole: ssh: {}", why.trim());
            }
        })?;
    let (writer, outgoing) = mpsc::channel::<FromClient>();

    std::thread::Builder::new()
        .name("agent writer".into())
        .spawn(move || {
            let mut out = BufWriter::new(stdin);

            for message in outgoing {
                if message.write(&mut out).is_err() {
                    break;
                }
            }
        })?;

    let (tx, rx) = async_channel::unbounded();
    let session = Session {
        reader,
        writer: writer.clone(),
        events: tx,
        decoder,
    };
    let closed = Arc::new(AtomicBool::new(false));
    let reader_closed = closed.clone();
    let label = target.to_owned();

    std::thread::Builder::new()
        .name("agent reader".into())
        .spawn(move || {
            if let Err(e) = session.run()
                && !reader_closed.load(Ordering::Relaxed)
            {
                eprintln!("loophole: {label}: {e:#}");
            }
        })?;

    Ok((
        Connection {
            name: target.to_owned(),
            child,
            writer,
            swap_ctrl_cmd,
            closed,
        },
        rx,
    ))
}
