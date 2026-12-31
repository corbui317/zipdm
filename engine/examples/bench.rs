//! Downloads links with the engine and prints the seconds taken, for `scripts/bench.mjs`.
//! Usage: bench <folder> <streams> <files at once> <url>...

use std::path::PathBuf;
use std::time::Instant;
use zipdm_engine::{Engine, Event};

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [folder, streams, at_once, urls @ ..] = &args[..] else {
        panic!("usage: bench <folder> <streams> <files at once> <url>...");
    };
    let folder = PathBuf::from(folder);
    let (engine, mut events) = Engine::new(folder.join(".state")).unwrap();
    engine.set_streams(streams.parse().unwrap());
    engine.set_limit(at_once.parse().unwrap()).unwrap();
    let start = Instant::now();
    for url in urls {
        engine.add(url, folder.clone()).unwrap();
    }
    let mut left = urls.len();
    while left > 0 {
        match events.recv().await.expect("engine stopped") {
            Event::Finished { .. } => left -= 1,
            Event::Failed { message, .. } => panic!("{message}"),
            Event::Retrying { .. } => eprintln!("zipdm lost the connection and is retrying"),
            _ => {}
        }
    }
    println!("{}", start.elapsed().as_secs_f64());
}
