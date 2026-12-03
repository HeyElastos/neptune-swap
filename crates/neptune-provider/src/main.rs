use std::io::{self, BufRead, Write};
use std::sync::mpsc;

/// How often the lock watch looks at Base.
const TICK: std::time::Duration = std::time::Duration::from_secs(30);

use neptune_provider::Provider;

fn main() {
    eprintln!("neptune-provider: starting v{}", env!("CARGO_PKG_VERSION"));
    let mut provider = Provider::from_env();
    let mut stdout = io::stdout();
    // Requests and the lock watch's ticks arrive on one channel and are handled one at a time,
    // so the wallet's files are only ever touched from this loop.
    enum Event {
        Line(String),
        Tick,
        Closed,
    }
    let (events, next) = mpsc::channel();
    let lines = events.clone();
    std::thread::spawn(move || {
        for line in io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            if lines.send(Event::Line(line)).is_err() {
                return;
            }
        }
        let _ = lines.send(Event::Closed);
    });
    std::thread::spawn(move || loop {
        std::thread::sleep(TICK);
        if events.send(Event::Tick).is_err() {
            break;
        }
    });
    while let Ok(event) = next.recv() {
        match event {
            Event::Line(line) if line.trim().is_empty() => {}
            Event::Line(line) => {
                let (response, shutdown) = provider.handle_line(&line);
                writeln!(stdout, "{response}").and_then(|()| stdout.flush()).expect("stdout closed");
                if shutdown {
                    break;
                }
            }
            Event::Tick => provider.tick(),
            Event::Closed => break,
        }
    }
    eprintln!("neptune-provider: exiting");
}
