#[cfg(target_os = "macos")]
mod capture;
#[cfg(target_os = "macos")]
mod cursor;
#[cfg(target_os = "macos")]
mod input;
#[cfg(target_os = "macos")]
mod mode;
#[cfg(target_os = "macos")]
mod pasteboard;

#[cfg(target_os = "macos")]
fn main() -> anyhow::Result<()> {
    use std::io::{BufReader, BufWriter};
    use std::net::{TcpListener, TcpStream};
    use std::sync::mpsc;
    use std::thread;

    use anyhow::Context as _;
    use loophole_wire::{FromAgent, FromClient, PORT};

    use crate::capture::Capture;
    use crate::cursor;
    use crate::input::Injector;
    use crate::pasteboard::Pasteboard;

    fn serve(stream: TcpStream, pasteboard: &Pasteboard) -> anyhow::Result<()> {
        stream.set_nodelay(true)?;
        let (tx, rx) = mpsc::channel::<FromAgent>();
        let mut writer = BufWriter::with_capacity(1 << 16, stream.try_clone()?);

        thread::spawn(move || {
            for message in rx {
                if message.write(&mut writer).is_err() {
                    break;
                }
            }
        });

        let _watch = pasteboard.watch(tx.clone());
        let mut reader = BufReader::new(stream);

        // A new display mode needs a new capture, encoder and pointer scale.
        loop {
            let capture = Capture::start(tx.clone())?;
            let mut injector = Injector::new(capture.size())?;
            let _cursor = cursor::watch(tx.clone(), injector.pixels_per_point());

            loop {
                match FromClient::read(&mut reader) {
                    Ok(FromClient::Clipboard(text)) => pasteboard.set(&text),
                    Ok(FromClient::Keyframe) => capture.keyframe(),
                    Ok(FromClient::Resize { width, height }) => match mode::fit(width, height) {
                        Ok(true) => break,
                        Ok(false) => {},
                        Err(e) => eprintln!("loophole-agent: {e:#}"),
                    },
                    Ok(event) => injector.inject(&event),
                    Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(()),
                    Err(e) => return Err(e.into()),
                }
            }
        }
    }

    let listener = TcpListener::bind(("127.0.0.1", PORT)).context("binding the agent port")?;
    let pasteboard = Pasteboard::start();
    eprintln!("loophole-agent: listening on 127.0.0.1:{PORT}");

    for stream in listener.incoming() {
        let stream = stream?;
        let pasteboard = pasteboard.clone();

        thread::spawn(move || {
            let peer = stream
                .peer_addr()
                .map_or_else(|_| "?".into(), |p| p.to_string());

            if let Err(e) = serve(stream, &pasteboard) {
                eprintln!("loophole-agent: {peer}: {e:#}");
            }
        });
    }

    Ok(())
}

#[cfg(target_os = "linux")]
mod encode;
#[cfg(target_os = "linux")]
mod qemu;
#[cfg(target_os = "linux")]
mod readback;

#[cfg(target_os = "linux")]
fn main() -> anyhow::Result<()> {
    qemu::main()
}
