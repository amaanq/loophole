use std::io::{BufReader, BufWriter};
use std::net::{TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use async_channel::{Receiver, Sender};
use async_io::Timer;
use futures_lite::future;
use loophole_display::input::{Input, Sink};
use loophole_display::proxies::button;
use loophole_display::{Display, Source};
use loophole_vm::qmp;
use loophole_wire::{Button, Codec, FromAgent, FromClient, PORT, clipboard};

use crate::encode::Encoder;
use crate::readback::Readback;

const FRAME: Duration = Duration::from_micros(16_667);
const MAX_WIDTH: u32 = 2560;

/// QEMU's socket chardev serves one client and leaves later ones blocked in connect, so the agent
/// holds the guest's port for its whole life and hands copies to the newest viewer.
#[derive(Default)]
struct Guest {
    port: Mutex<Option<UnixStream>>,
    viewer: Mutex<Option<Sender<String>>>,
}

impl Guest {
    fn bridge(&self, path: &Path) -> ! {
        let mut reported = false;

        loop {
            match UnixStream::connect(path).and_then(|port| Ok((port.try_clone()?, port))) {
                Ok((reader, port)) => {
                    reported = false;
                    *self.port.lock().unwrap_or_else(PoisonError::into_inner) = Some(port);
                    let mut reader = BufReader::new(reader);

                    while let Ok(Some(text)) = clipboard::read_text(&mut reader) {
                        let viewer = self.viewer.lock().unwrap_or_else(PoisonError::into_inner);

                        if let Some(viewer) = &*viewer {
                            let _ = viewer.send_blocking(text);
                        }
                    }

                    *self.port.lock().unwrap_or_else(PoisonError::into_inner) = None;
                },
                Err(e) if !reported => {
                    eprintln!("loophole-agent: {}: {e}", path.display());
                    reported = true;
                },
                Err(_) => {},
            }

            thread::sleep(Duration::from_secs(1));
        }
    }

    fn offer(&self, text: &str) {
        let port = self.port.lock().unwrap_or_else(PoisonError::into_inner);

        if let Some(port) = &*port
            && let Err(e) = clipboard::write_text(&mut &*port, text)
        {
            eprintln!("loophole-agent: offering the host's clipboard: {e}");
        }
    }
}

enum Message {
    Display(loophole_display::listener::Event),
    Client(FromClient),
    GuestCopied(String),
    Tick,
}

/// Serves one QEMU VM on this host, attached through its QMP socket, to loophole over ssh. The
/// optional clipboard socket is a chardev on a virtio serial port that loophole-guest serves.
pub fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let qmp: PathBuf = args
        .next()
        .context("usage: loophole-agent QMP_SOCKET [PORT [CLIPBOARD_SOCKET]]")?
        .into();
    let port = match args.next() {
        Some(p) => p.to_string_lossy().parse().context("the port")?,
        None => PORT,
    };
    let guest = args.next().map(|path| {
        let guest = Arc::new(Guest::default());
        let bridged = guest.clone();
        thread::spawn(move || bridged.bridge(Path::new(&path)));
        guest
    });
    let listener = TcpListener::bind(("127.0.0.1", port)).context("binding the agent port")?;
    eprintln!(
        "loophole-agent: serving {} on 127.0.0.1:{port}",
        qmp.display()
    );

    for stream in listener.incoming() {
        let stream = stream?;
        let (qmp, guest) = (qmp.clone(), guest.clone());

        thread::spawn(move || {
            if let Err(e) = serve(stream, &qmp, guest.as_deref()) {
                eprintln!("loophole-agent: {e:#}");
            }
        });
    }

    Ok(())
}

fn serve(stream: TcpStream, qmp: &Path, guest: Option<&Guest>) -> Result<()> {
    stream.set_nodelay(true)?;
    let dbus = qmp::attach_display(qmp)?;
    let (tx, rx) = mpsc::channel::<FromAgent>();
    let mut writer = BufWriter::with_capacity(1 << 16, stream.try_clone()?);

    thread::spawn(move || {
        for message in rx {
            if message.write(&mut writer).is_err() {
                break;
            }
        }
    });

    let (client_tx, client) = async_channel::unbounded();
    let mut reader = BufReader::new(stream);

    thread::spawn(move || {
        while let Ok(message) = FromClient::read(&mut reader) {
            if client_tx.send_blocking(message).is_err() {
                break;
            }
        }
    });

    let guest = guest.map(|guest| {
        let (copied_tx, copied) = async_channel::unbounded();
        *guest.viewer.lock().unwrap_or_else(PoisonError::into_inner) = Some(copied_tx);
        (guest, copied)
    });

    future::block_on(session(dbus, &client, &tx, guest))
}

#[expect(
    clippy::future_not_send,
    reason = "block_on runs it on the connection's own thread"
)]
async fn session(
    dbus: UnixStream,
    client: &Receiver<FromClient>,
    tx: &mpsc::Sender<FromAgent>,
    guest: Option<(&Guest, Receiver<String>)>,
) -> Result<()> {
    let (mut display, events) = Display::connect(dbus).await?;
    let mut sink = display.sink();
    // The guest reports the text it was just given as a new copy.
    let mut offered: Option<String> = None;
    let started = Instant::now();
    let mut encoder: Option<Encoder> = None;
    let mut readback: Option<Readback> = None;
    let mut cursor = None;
    let mut last = started;
    let (mut pending, mut keyframe) = (false, false);

    loop {
        let wait = pending.then(|| (last + FRAME).saturating_duration_since(Instant::now()));
        let message = future::or(
            future::or(
                future::or(
                    async { events.recv().await.map(Message::Display).ok() },
                    async { client.recv().await.map(Message::Client).ok() },
                ),
                async {
                    match &guest {
                        // A newer viewer took the copies, the picture goes on.
                        Some((_, copied)) => match copied.recv().await {
                            Ok(text) => Some(Message::GuestCopied(text)),
                            Err(_) => future::pending().await,
                        },
                        None => future::pending().await,
                    }
                },
            ),
            async {
                match wait {
                    Some(d) => {
                        Timer::after(d).await;
                        Some(Message::Tick)
                    },
                    None => future::pending().await,
                }
            },
        )
        .await;

        match message {
            None => return Ok(()),
            Some(Message::Display(event)) => {
                let changed = display.event(event);
                pending |= changed.frame;

                if let Some(shape) = changed.cursor {
                    cursor = Some(FromAgent::Cursor {
                        width: shape.width as u32,
                        height: shape.height as u32,
                        hot_x: shape.hot_x.max(0) as u32,
                        hot_y: shape.hot_y.max(0) as u32,
                        data: shape.data,
                    });
                }

                // loophole reads the Hello first, and it waits for the first picture.
                if encoder.is_some()
                    && let Some(message) = cursor.take()
                {
                    let _ = tx.send(message);
                }
            },
            Some(Message::Client(first)) => {
                // Each input waits on QEMU's main thread, which also runs virgl, so pointer
                // moves pile up faster than they drain. Only the last of a run is sent.
                let mut batch = vec![first];
                batch.extend(std::iter::from_fn(|| client.try_recv().ok()));
                let mut batch = batch.into_iter().peekable();

                while let Some(message) = batch.next() {
                    if matches!(message, FromClient::Pointer { .. })
                        && matches!(batch.peek(), Some(FromClient::Pointer { .. }))
                    {
                        continue;
                    }

                    match message {
                        FromClient::Keyframe => (pending, keyframe) = (true, true),
                        FromClient::Resize { width, height } => {
                            // Every pixel goes through the CPU twice, so a HiDPI window gets a
                            // guest at half its size, which loophole scales up.
                            let (mut across, mut down) = (width, height);

                            while across > MAX_WIDTH {
                                (across, down) = (across / 2, down / 2);
                            }

                            if let Err(e) = display.resize(across, down).await {
                                eprintln!("loophole-agent: resizing: {e:#}");
                            }
                        },
                        FromClient::Clipboard(text) => {
                            if let Some((guest, _)) = &guest {
                                guest.offer(&text);
                                offered = Some(text);
                            }
                        },
                        input => inject(&mut sink, input).await?,
                    }
                }
            },
            // loophole reads the Hello first.
            Some(Message::GuestCopied(text)) => {
                if encoder.is_some() && offered.as_ref() != Some(&text) {
                    let _ = tx.send(FromAgent::Clipboard(text));
                }
            },
            Some(Message::Tick) => {},
        }

        if !pending || last.elapsed() < FRAME {
            continue;
        }

        // Frames start a FRAME apart, so the work on one overlaps the wait for the next.
        let began = Instant::now();

        let changed = display.take_dirty();
        let Some(source) = &display.source else {
            pending = false;
            continue;
        };
        let (width, height) = source.size();
        let mut full = false;

        if encoder
            .as_ref()
            .is_none_or(|e| e.size != (width & !1, height & !1))
        {
            let e = Encoder::new(width, height)?;
            let _ = tx.send(FromAgent::Hello {
                width: e.size.0,
                height: e.size.1,
                codec: Codec::H264,
            });
            encoder = Some(e);
            keyframe = true;
            full = true;

            if let Some(message) = cursor.take() {
                let _ = tx.send(message);
            }
        }

        let e = encoder.as_mut().expect("set above");
        let millis = started.elapsed().as_millis() as i64;

        let region = if full { None } else { changed };

        match source {
            Source::Memory { stride, data, .. } => e.convert(data, *stride, region)?,
            Source::Dmabuf { buf, key } => {
                let readback = match &mut readback {
                    Some(r) => r,
                    None => readback.insert(Readback::new()?),
                };
                let size = e.size;
                readback.read(*key, buf, display.y0_top, size, e.planes()?)?;
            },
        }

        if let Some((key, unit)) = e.encode(keyframe, millis)? {
            let _ = tx.send(FromAgent::Video {
                keyframe: key,
                data: unit,
            });
        }

        (pending, keyframe, last) = (false, false, began);
    }
}

async fn inject(sink: &mut Sink, message: FromClient) -> Result<()> {
    let input = match message {
        FromClient::Key { code, down } => Input::Key(code.into(), down),
        FromClient::Pointer { x, y } => Input::Abs(x, y),
        FromClient::Button { button, down } => Input::Button(
            match button {
                Button::Left => button::LEFT,
                Button::Right => button::RIGHT,
                Button::Middle => button::MIDDLE,
                Button::Back => button::SIDE,
                Button::Forward => button::EXTRA,
            },
            down,
        ),
        FromClient::Scroll { dy, .. } => {
            let wheel = if dy > 0 {
                button::WHEEL_DOWN
            } else {
                button::WHEEL_UP
            };

            for _ in 0..dy.unsigned_abs() {
                sink.send(Input::Button(wheel, true)).await?;
                sink.send(Input::Button(wheel, false)).await?;
            }

            return Ok(());
        },
        FromClient::Keyframe | FromClient::Clipboard(_) | FromClient::Resize { .. } => {
            return Ok(());
        },
    };

    sink.send(input).await
}
