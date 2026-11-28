#[cfg(target_os = "macos")]
mod capture;
#[cfg(target_os = "macos")]
mod input;

#[cfg(target_os = "macos")]
fn main() -> anyhow::Result<()> {
    use std::io::{BufReader, BufWriter};
    use std::net::{TcpListener, TcpStream};
    use std::sync::mpsc;
    use std::thread;

    use anyhow::Context as _;
    use loophole_wire::{FromAgent, FromClient, PORT};

    use crate::capture::Capture;
    use crate::input::Injector;

    fn serve(stream: TcpStream) -> anyhow::Result<()> {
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

        let capture = Capture::start(tx)?;
        let mut injector = Injector::new(capture.size())?;
        let mut reader = BufReader::new(stream);

        loop {
            match FromClient::read(&mut reader) {
                Ok(FromClient::Keyframe) => capture.keyframe(),
                Ok(event) => injector.inject(&event),
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(()),
                Err(e) => return Err(e.into()),
            }
        }
    }

    let listener = TcpListener::bind(("127.0.0.1", PORT)).context("binding the agent port")?;
    eprintln!("loophole-agent: listening on 127.0.0.1:{PORT}");

    for stream in listener.incoming() {
        let stream = stream?;

        thread::spawn(move || {
            let peer = stream
                .peer_addr()
                .map_or_else(|_| "?".into(), |p| p.to_string());

            if let Err(e) = serve(stream) {
                eprintln!("loophole-agent: {peer}: {e:#}");
            }
        });
    }

    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("loophole-agent runs in macOS guests");
    std::process::exit(1);
}
