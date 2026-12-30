mod server;

use server::{Parts, Reply, Server};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::Notify;
use zipdm_engine::{Engine, Event};

/// A fresh folder per test, removed when the test ends.
struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Folder {
        let path = std::env::temp_dir().join(format!("zipdm-test-{}-{name}", std::process::id()));
        let folder = Folder(path);
        folder.clear();
        std::fs::create_dir_all(&folder.0).unwrap();
        folder
    }

    /// Where the engine keeps its unfinished downloads: next to the folder, not in it.
    fn state(&self) -> PathBuf {
        self.0.with_extension("state")
    }

    fn engine(&self) -> (Engine, UnboundedReceiver<Event>) {
        Engine::new(self.state()).unwrap()
    }

    fn clear(&self) {
        let _ = std::fs::remove_dir_all(&self.0);
        let _ = std::fs::remove_dir_all(self.state());
    }

    fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(&self.0)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        self.clear();
    }
}

/// Bytes that don't repeat on any boundary, so misplaced data shows up.
fn content(len: usize) -> Vec<u8> {
    (0..len as u32)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8)
        .collect()
}

async fn next(events: &mut UnboundedReceiver<Event>) -> Event {
    tokio::time::timeout(std::time::Duration::from_secs(10), events.recv())
        .await
        .expect("engine went quiet")
        .expect("engine dropped its events")
}

/// Downloads one link and returns every event up to the last one.
async fn download(url: &str, folder: &Path) -> Vec<Event> {
    let state = folder.with_extension("state");
    let (engine, events) = Engine::new(state).unwrap();
    run(engine, events, url, folder).await
}

async fn run(engine: Engine, mut events: UnboundedReceiver<Event>, url: &str, folder: &Path) -> Vec<Event> {
    engine.add(url, folder.to_path_buf()).unwrap();
    let mut seen = Vec::new();
    loop {
        let event = next(&mut events).await;
        let done = matches!(event, Event::Finished { .. } | Event::Failed { .. });
        seen.push(event);
        if done {
            return seen;
        }
    }
}

fn last_speed(events: &[Event]) -> u64 {
    let mut speeds = events.iter().filter_map(|e| match e {
        Event::Progress { speed, .. } => Some(*speed),
        _ => None,
    });
    speeds.next_back().expect("no progress")
}

fn finished_path(events: &[Event]) -> &Path {
    match events.last() {
        Some(Event::Finished { path, .. }) => path,
        other => panic!("expected Finished, got {other:?}"),
    }
}

fn failure(events: &[Event]) -> &str {
    match events.last() {
        Some(Event::Failed { message, .. }) => message,
        other => panic!("expected Failed, got {other:?}"),
    }
}

#[tokio::test]
async fn file_arrives_with_exactly_the_original_contents() {
    let body = content(300_007);
    let server = Server::start(vec![("/files/big%20file.bin", Reply::ok(body.clone()))]).await;
    let folder = Folder::new("exact");

    let events = download(&server.url("/files/big%20file.bin"), &folder.0).await;

    assert_eq!(finished_path(&events), folder.0.join("big file.bin"));
    assert_eq!(std::fs::read(finished_path(&events)).unwrap(), body);
    assert_eq!(folder.names(), ["big file.bin"]);
}

#[tokio::test]
async fn progress_reaches_the_full_size() {
    let server = Server::start(vec![("/a.bin", Reply::ok(content(50_000)))]).await;
    let folder = Folder::new("progress");

    let events = download(&server.url("/a.bin"), &folder.0).await;

    assert_eq!(
        events[0],
        Event::Started {
            id: 1,
            name: "a.bin".into(),
            total: Some(50_000),
            resumable: Some(false),
            added: date_added(&events),
            link: server.url("/a.bin"),
            folder: folder.0.clone(),
            error: None,
        }
    );
    let last = events.iter().rev().find(|e| matches!(e, Event::Progress { .. }));
    assert_eq!(
        last,
        Some(&Event::Progress {
            id: 1,
            downloaded: 50_000,
            total: Some(50_000),
            speed: last_speed(&events),
            streams: vec![(50_000, Some(50_000))]
        })
    );
}

#[tokio::test]
async fn progress_is_given_for_each_stream_and_a_stream_of_unknown_size_has_no_end() {
    let server = Server::start(vec![
        ("/a.bin", Reply::ok(content(100_003)).parts(Parts::Honest)),
        ("/b.bin", Reply::ok(content(5_000)).unknown_size()),
    ])
    .await;
    let folder = Folder::new("streams");

    for (link, expected) in [
        (
            "/a.bin",
            [vec![(25_001, Some(25_001)); 3], vec![(25_000, Some(25_000))]].concat(),
        ),
        ("/b.bin", vec![(5_000, None)]),
    ] {
        let (engine, mut events) = folder.engine();
        engine.set_streams(4);
        engine.add(&server.url(link), folder.0.clone()).unwrap();
        let mut last = Vec::new();
        loop {
            match next(&mut events).await {
                Event::Progress { streams, .. } => last = streams,
                Event::Finished { .. } => break,
                Event::Started { .. } => {}
                other => panic!("expected Finished, got {other:?}"),
            }
        }
        assert_eq!(last, expected, "{link}");
    }
}

#[tokio::test]
async fn progress_is_reported_while_partial_data_stays_under_a_temporary_name() {
    let release = Arc::new(Notify::new());
    let server = Server::start(vec![(
        "/movie.mp4",
        Reply::ok(content(100_000)).hold_halfway(release.clone()),
    )])
    .await;
    let folder = Folder::new("temporary");
    let (engine, mut events) = folder.engine();
    engine.add(&server.url("/movie.mp4"), folder.0.clone()).unwrap();

    assert!(matches!(next(&mut events).await, Event::Started { .. }));
    match next(&mut events).await {
        Event::Progress {
            downloaded,
            total: Some(100_000),
            ..
        } => {
            assert!(downloaded > 0 && downloaded < 100_000, "{downloaded}")
        }
        other => panic!("expected partial progress, got {other:?}"),
    }
    assert_eq!(folder.names(), ["movie.mp4.zipdm-part"]);

    release.notify_one();
    loop {
        match next(&mut events).await {
            Event::Finished { .. } => break,
            Event::Progress { .. } => {}
            other => panic!("expected Finished, got {other:?}"),
        }
    }
    assert_eq!(folder.names(), ["movie.mp4"]);
}

#[tokio::test]
async fn the_server_can_name_the_file_but_not_choose_where_it_goes() {
    for (header, expected) in [
        (r#"attachment; filename="report.pdf""#, "report.pdf"),
        (r#"attachment; filename="../../evil.exe""#, "evil.exe"),
        (r#"attachment; filename="C:\Windows\evil.dll""#, "evil.dll"),
        (r#"attachment; filename="a<b>:c?.txt. ""#, "a_b__c_.txt"),
        (r#"attachment; filename="con.txt""#, "_con.txt"),
        (r#"attachment; filename="..""#, "get"),
        (r#"attachment; filename="""#, "get"),
        // Direction overrides would make "fdp.exe" read as "exe.pdf".
        (
            "attachment; filename*=UTF-8''invoice%E2%80%AEfdp.exe",
            "invoice_fdp.exe",
        ),
        ("attachment; filename=plain.zip; size=4", "plain.zip"),
        (
            r#"attachment; filename="x.txt"; filename*=UTF-8''%E2%82%AC%20rates.txt"#,
            "€ rates.txt",
        ),
    ] {
        let reply = Reply::ok(content(10)).header(&format!("Content-Disposition: {header}"));
        let server = Server::start(vec![("/get", reply)]).await;
        let folder = Folder::new("names");

        let events = download(&server.url("/get"), &folder.0).await;

        assert_eq!(finished_path(&events), folder.0.join(expected), "{header}");
        assert_eq!(folder.names(), [expected], "{header}");
    }
}

#[tokio::test]
async fn a_very_long_name_is_shortened_and_keeps_its_extension() {
    let header = format!(
        "Content-Disposition: attachment; filename={}.iso",
        "é".repeat(300)
    );
    let server = Server::start(vec![("/get", Reply::ok(content(10)).header(&header))]).await;
    let folder = Folder::new("long-name");

    let events = download(&server.url("/get"), &folder.0).await;

    let name = finished_path(&events)
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(name.ends_with(".iso") && name.len() <= 200, "{name}");
}

#[tokio::test]
async fn an_existing_file_is_never_overwritten() {
    let server = Server::start(vec![("/notes.txt", Reply::ok(b"new".to_vec()))]).await;
    let folder = Folder::new("clash");
    std::fs::write(folder.0.join("notes.txt"), "old").unwrap();
    std::fs::write(folder.0.join("notes.txt.zipdm-part"), "someone else's").unwrap();

    let events = download(&server.url("/notes.txt"), &folder.0).await;

    assert_eq!(finished_path(&events), folder.0.join("notes (1).txt"));
    assert_eq!(std::fs::read(folder.0.join("notes.txt")).unwrap(), b"old");
    assert_eq!(
        std::fs::read(folder.0.join("notes.txt.zipdm-part")).unwrap(),
        b"someone else's"
    );
    assert_eq!(
        folder.names(),
        ["notes (1).txt", "notes.txt", "notes.txt.zipdm-part"]
    );
}

#[tokio::test]
async fn a_redirect_is_followed_and_names_the_file() {
    let server = Server::start(vec![
        (
            "/latest",
            Reply::status("302 Found", Vec::new()).header("Location: /tool-2.1.msi"),
        ),
        ("/tool-2.1.msi", Reply::ok(content(1_000))),
    ])
    .await;
    let folder = Folder::new("redirect");

    let events = download(&server.url("/latest"), &folder.0).await;

    assert_eq!(finished_path(&events), folder.0.join("tool-2.1.msi"));
}

#[tokio::test]
async fn a_file_of_unknown_size_downloads_exactly() {
    let body = content(70_001);
    let server = Server::start(vec![("/stream", Reply::ok(body.clone()).unknown_size())]).await;
    let folder = Folder::new("unknown");

    let events = download(&server.url("/stream"), &folder.0).await;

    assert!(matches!(events[0], Event::Started { total: None, .. }));
    assert_eq!(std::fs::read(finished_path(&events)).unwrap(), body);
}

#[tokio::test]
async fn an_empty_file_downloads() {
    let server = Server::start(vec![("/empty", Reply::ok(Vec::new()))]).await;
    let folder = Folder::new("empty");

    let events = download(&server.url("/empty"), &folder.0).await;

    assert_eq!(std::fs::read(finished_path(&events)).unwrap(), b"");
}

#[tokio::test]
async fn a_refusal_from_the_server_is_explained_and_leaves_nothing_behind() {
    for status in [
        "404 Not Found",
        "500 Internal Server Error",
        "206 Partial Content",
        "204 No Content",
    ] {
        let server = Server::start(vec![("/x", Reply::status(status, b"sorry".to_vec()))]).await;
        let folder = Folder::new("refused");

        let events = download(&server.url("/x"), &folder.0).await;

        assert_eq!(failure(&events), format!("The server answered {status}."));
        assert_eq!(folder.names(), Vec::<String>::new());
    }
}

#[tokio::test]
async fn a_dropped_connection_that_cant_resume_is_fetched_again_from_the_start() {
    let body = content(100_000);
    for cut in [
        Reply::ok(body.clone()).cut_after(40_000),
        Reply::ok(body.clone()).unknown_size().cut_after(40_000),
    ] {
        let server = Server::start(vec![("/big.iso", cut)]).await;
        let folder = Folder::new("cut");
        let (engine, mut events) = folder.engine();
        engine.add(&server.url("/big.iso"), folder.0.clone()).unwrap();
        until(&mut events, retrying).await;
        server.replace("/big.iso", Reply::ok(body.clone()));

        let seen = until(&mut events, finished).await;

        assert_eq!(std::fs::read(finished_path(&seen)).unwrap(), body);
        assert_eq!(folder.names(), ["big.iso"]);
    }
}

#[tokio::test]
async fn a_retry_that_cant_resume_asks_before_taking_a_different_file() {
    let old = content(100_000);
    let reply = Reply::ok(old).header("ETag: \"a\"").cut_after(40_000);
    let server = Server::start(vec![("/a.bin", reply)]).await;
    let folder = Folder::new("cut-changed");
    let (engine, mut events) = folder.engine();
    let id = engine.add(&server.url("/a.bin"), folder.0.clone()).unwrap();
    until(&mut events, retrying).await;
    let new = content(60_000);
    server.replace("/a.bin", Reply::ok(new.clone()).header("ETag: \"b\""));

    until(&mut events, |e| matches!(e, Event::Changed { .. })).await;
    // Trying again asks again.
    engine.resume(id);
    until(&mut events, |e| matches!(e, Event::Changed { .. })).await;
    assert_eq!(folder.names(), ["a.bin.zipdm-part"]);

    engine.start_over(id);
    let seen = until(&mut events, finished).await;
    assert_eq!(std::fs::read(finished_path(&seen)).unwrap(), new);
    assert_eq!(folder.names(), ["a.bin"]);
}

#[tokio::test]
async fn a_download_that_has_retried_is_never_thrown_away() {
    let reply = Reply::ok(content(100_000)).cut_after(40_000);
    let server = Server::start(vec![("/a.bin", reply)]).await;
    let folder = Folder::new("kept");
    let (engine, mut events) = folder.engine();
    engine.add(&server.url("/a.bin"), folder.0.clone()).unwrap();
    let seen = until(&mut events, retrying).await;
    let lost = "The connection was lost before the file was complete.";
    assert!(
        matches!(seen.last(), Some(Event::Retrying { message, .. }) if message == lost),
        "{seen:?}"
    );
    quit(engine, events).await;
    server.replace("/a.bin", Reply::status("404 Not Found", Vec::new()));
    let (engine, mut events) = folder.engine();
    engine.restore();
    match next(&mut events).await {
        Event::Started { error, .. } => assert_eq!(error.as_deref(), Some(lost)),
        other => panic!("expected Started, got {other:?}"),
    }

    until(&mut events, expired).await;
}

fn expired(event: &Event) -> bool {
    matches!(event, Event::Expired { .. })
}

fn changed(event: &Event) -> bool {
    matches!(event, Event::Changed { .. })
}

/// Part way through, paused, and then `/a.bin` is refused.
async fn expired_part_way(
    folder: &Folder,
    body: &[u8],
    status: &'static str,
) -> (Server, Engine, UnboundedReceiver<Event>, u64) {
    let reply = Reply::ok(body.to_vec()).parts(Parts::Honest).slowly();
    let server = Server::start(vec![("/a.bin", reply)]).await;
    let (engine, mut events) = folder.engine();
    engine.set_streams(1);
    let id = engine.add(&server.url("/a.bin"), folder.0.clone()).unwrap();
    progress_past(&mut events, 100_000).await;
    engine.pause(id);
    until(&mut events, paused).await;
    server.replace("/a.bin", Reply::status(status, Vec::new()));
    engine.resume(id);
    until(&mut events, expired).await;
    (server, engine, events, id)
}

#[tokio::test]
async fn an_expired_link_stops_and_a_fresh_one_continues_from_where_it_was() {
    let body = content(400_000);
    for status in ["401 Unauthorized", "403 Forbidden", "404 Not Found", "410 Gone"] {
        let folder = Folder::new("expired");
        let (server, engine, events, id) = expired_part_way(&folder, &body, status).await;
        assert_eq!(engine.running(), 0);
        let kept = std::fs::metadata(folder.0.join("a.bin.zipdm-part"))
            .unwrap()
            .len();
        // Starting over would only lose what is kept, as the link is dead.
        engine.start_over(id);
        // Still asking after zipdm is reopened.
        quit(engine, events).await;
        let (engine, mut events) = folder.engine();
        engine.restore();
        until(&mut events, expired).await;
        assert_eq!(
            std::fs::metadata(folder.0.join("a.bin.zipdm-part"))
                .unwrap()
                .len(),
            kept
        );

        server.replace("/b.bin", Reply::ok(body.clone()).parts(Parts::Honest));
        let before = server.ranges().len();
        engine.set_link(id, &server.url("/b.bin")).unwrap();
        let seen = until(&mut events, finished).await;

        assert_eq!(std::fs::read(finished_path(&seen)).unwrap(), body, "{status}");
        let first = server.ranges()[before].clone();
        assert!(!first.starts_with("bytes=0-"), "{status}: {first}");
    }
}

#[tokio::test]
async fn a_fresh_link_to_a_different_file_is_refused_until_start_over() {
    let body = content(400_000);
    let other = content(500_000);
    let folder = Folder::new("expired-other");
    let (server, engine, mut events, id) = expired_part_way(&folder, &body, "403 Forbidden").await;
    let partial = folder.0.join("a.bin.zipdm-part");
    let kept = std::fs::read(&partial).unwrap();
    server.replace("/b.bin", Reply::ok(other.clone()).parts(Parts::Honest));

    engine.set_link(id, &server.url("/b.bin")).unwrap();
    until(&mut events, changed).await;
    assert_eq!(std::fs::read(&partial).unwrap(), kept);

    engine.start_over(id);
    let seen = until(&mut events, finished).await;
    assert_eq!(std::fs::read(finished_path(&seen)).unwrap(), other);
}

/// Nothing is kept that could be joined, but it still mustn't take another file without asking.
#[tokio::test]
async fn a_stop_before_a_fresh_link_answers_doesnt_skip_the_check() {
    let folder = Folder::new("expired-stopped");
    let reply = Reply::ok(content(400_000)).slowly();
    let server = Server::start(vec![("/a.bin", reply)]).await;
    let (engine, mut events) = folder.engine();
    let id = engine.add(&server.url("/a.bin"), folder.0.clone()).unwrap();
    progress_past(&mut events, 50_000).await;
    engine.pause(id);
    until(&mut events, paused).await;
    server.replace("/b.bin", Reply::ok(content(500_000)).slowly());

    engine.set_link(id, &server.url("/b.bin")).unwrap();
    engine.pause(id);
    until(&mut events, paused).await;
    engine.resume(id);
    until(&mut events, changed).await;
}

#[tokio::test]
async fn a_fresh_link_that_is_dead_too_keeps_the_data_and_asks_again() {
    let body = content(400_000);
    let folder = Folder::new("expired-twice");
    let (server, engine, mut events, id) = expired_part_way(&folder, &body, "403 Forbidden").await;
    assert!(engine.set_link(id, "ftp://nope").is_err());

    engine.set_link(id, &server.url("/gone.bin")).unwrap();
    until(&mut events, expired).await;
    assert_eq!(folder.names(), ["a.bin.zipdm-part"]);

    server.replace("/b.bin", Reply::ok(body.clone()).parts(Parts::Honest));
    engine.set_link(id, &server.url("/b.bin")).unwrap();
    let seen = until(&mut events, finished).await;
    assert_eq!(std::fs::read(finished_path(&seen)).unwrap(), body);
}

#[tokio::test]
async fn an_unreachable_server_is_explained() {
    let folder = Folder::new("unreachable");

    // Port 1 is privileged and unused, so the connection is refused.
    let events = download("http://127.0.0.1:1/file", &folder.0).await;

    assert_eq!(failure(&events), "Couldn't connect to the server.");
    assert_eq!(folder.names(), Vec::<String>::new());
}

#[tokio::test]
async fn a_folder_that_cant_be_written_to_is_explained() {
    let server = Server::start(vec![("/a", Reply::ok(content(10)))]).await;
    let folder = Folder::new("unwritable");

    let events = download(&server.url("/a"), &folder.0.join("missing")).await;

    assert!(
        failure(&events).starts_with("Couldn't save the file:"),
        "{}",
        failure(&events)
    );
}

#[tokio::test]
async fn only_http_and_https_links_are_accepted() {
    let folder = Folder::new("schemes");
    let (engine, _events) = folder.engine();

    for link in ["not a link", "ftp://example.com/a", "file:///etc/passwd", ""] {
        let error = engine.add(link, std::env::temp_dir()).unwrap_err();
        assert_eq!(error, "That isn't an HTTP or HTTPS link.", "{link}");
    }
}

#[tokio::test]
async fn a_shortened_name_never_ends_in_a_dot_or_space() {
    let header = format!(
        "Content-Disposition: attachment; filename={} {}",
        "a".repeat(199),
        "b".repeat(50)
    );
    let server = Server::start(vec![("/get", Reply::ok(content(10)).header(&header))]).await;
    let folder = Folder::new("shortened");

    let events = download(&server.url("/get"), &folder.0).await;

    assert_eq!(finished_path(&events), folder.0.join("a".repeat(199)));
}

#[tokio::test]
async fn a_server_that_hangs_up_is_explained_without_repeating_the_link() {
    let server = Server::start(vec![("/x?token=secret", Reply::hang_up())]).await;
    let folder = Folder::new("hang-up");

    let events = download(&server.url("/x?token=secret"), &folder.0).await;

    assert_eq!(
        failure(&events),
        "The server closed the connection without answering."
    );
}

#[tokio::test]
async fn a_compressed_copy_is_not_saved_as_the_file() {
    let reply = Reply::ok(content(100)).header("Content-Encoding: gzip");
    let server = Server::start(vec![("/report.pdf", reply.clone()), ("/src.tar.gz", reply)]).await;
    let folder = Folder::new("compressed");

    let events = download(&server.url("/report.pdf"), &folder.0).await;
    assert_eq!(
        failure(&events),
        "The server sent a compressed copy instead of the file."
    );
    assert_eq!(folder.names(), Vec::<String>::new());

    // Many servers label .gz files this way; the bytes are the file itself.
    let events = download(&server.url("/src.tar.gz"), &folder.0).await;
    assert_eq!(std::fs::read(finished_path(&events)).unwrap(), content(100));
}

#[tokio::test]
async fn an_https_link_is_accepted() {
    let folder = Folder::new("https");

    // Nothing listens here: getting as far as connecting shows HTTPS is wired up.
    let events = download("https://127.0.0.1:1/file", &folder.0).await;

    assert_eq!(failure(&events), "Couldn't connect to the server.");
}

/// The requests a ranged download of `len` bytes made, in file order.
fn sorted_ranges(server: &Server) -> Vec<String> {
    let mut ranges = server.ranges();
    ranges.sort_by_key(|r| r[6..r.find('-').unwrap()].parse::<usize>().unwrap());
    ranges
}

#[tokio::test]
async fn a_file_is_fetched_in_eight_streams_by_default() {
    let body = content(80_003);
    let server = Server::start(vec![("/a.bin", Reply::ok(body.clone()).parts(Parts::Honest))]).await;
    let folder = Folder::new("eight");

    let events = download(&server.url("/a.bin"), &folder.0).await;

    assert_eq!(std::fs::read(finished_path(&events)).unwrap(), body);
    assert_eq!(folder.names(), ["a.bin"]);
    assert_eq!(
        sorted_ranges(&server),
        [
            "bytes=0-",
            "bytes=10001-20001",
            "bytes=20002-30002",
            "bytes=30003-40002",
            "bytes=40003-50002",
            "bytes=50003-60002",
            "bytes=60003-70002",
            "bytes=70003-80002",
        ]
    );
}

#[tokio::test]
async fn the_number_of_streams_is_adjustable() {
    // Out of range numbers are pulled back to 1..=32.
    for (streams, requests) in [(1, 1), (3, 3), (0, 1), (1000, 32)] {
        let body = content(64_000);
        let server = Server::start(vec![("/a.bin", Reply::ok(body.clone()).parts(Parts::Honest))]).await;
        let folder = Folder::new("adjustable");
        let (engine, events) = folder.engine();
        engine.set_streams(streams);

        let events = run(engine, events, &server.url("/a.bin"), &folder.0).await;

        assert_eq!(std::fs::read(finished_path(&events)).unwrap(), body);
        assert_eq!(server.ranges().len(), requests, "{streams} streams");
    }
}

#[tokio::test]
async fn small_and_uneven_files_arrive_exactly() {
    for len in [0, 1, 5, 7, 8, 9, 17, 100_001] {
        let body = content(len);
        let server = Server::start(vec![("/a.bin", Reply::ok(body.clone()).parts(Parts::Honest))]).await;
        let folder = Folder::new("small");

        let events = download(&server.url("/a.bin"), &folder.0).await;

        assert_eq!(
            std::fs::read(finished_path(&events)).unwrap(),
            body,
            "{len} bytes"
        );
    }
}

#[tokio::test]
async fn a_server_that_mishandles_parts_never_corrupts_the_file() {
    for parts in [
        Parts::Ignored,
        Parts::Refused,
        Parts::WrongRange,
        Parts::Changed,
        Parts::Queued,
        Parts::Rejected,
    ] {
        let body = content(100_003);
        let server = Server::start(vec![("/a.bin", Reply::ok(body.clone()).parts(parts))]).await;
        let folder = Folder::new("mishandled");

        let events = download(&server.url("/a.bin"), &folder.0).await;

        assert_eq!(std::fs::read(finished_path(&events)).unwrap(), body);
        assert_eq!(folder.names(), ["a.bin"]);
    }
}

#[tokio::test]
async fn a_connection_cut_again_and_again_still_gives_the_exact_file() {
    let body = content(100_000);
    // Every answer stops short, so each of the eight parts takes three goes.
    let reply = Reply::ok(body.clone()).parts(Parts::Honest).cut_after(5_000);
    let server = Server::start(vec![("/a.bin", reply)]).await;
    let folder = Folder::new("cut-again");

    let events = download(&server.url("/a.bin"), &folder.0).await;

    assert!(events.iter().any(retrying), "{events:?}");
    assert_eq!(std::fs::read(finished_path(&events)).unwrap(), body);
    assert_eq!(folder.names(), ["a.bin"]);
}

#[tokio::test]
async fn one_dropped_stream_doesnt_restart_the_others() {
    let body = content(400_000);
    let reply = Reply::ok(body.clone())
        .parts(Parts::Honest)
        .slowly()
        .cut_later_part_once(20_000);
    let server = Server::start(vec![("/a.bin", reply)]).await;
    let folder = Folder::new("one-stream");
    let (engine, mut events) = folder.engine();
    engine.set_streams(2);
    engine.add(&server.url("/a.bin"), folder.0.clone()).unwrap();

    let seen = until(&mut events, finished).await;

    assert!(!seen.iter().any(retrying), "{seen:?}");
    assert_eq!(std::fs::read(finished_path(&seen)).unwrap(), body);
    let ranges = server.ranges();
    assert_eq!(ranges.len(), 3, "{ranges:?}");
    assert_eq!(ranges[2], "bytes=220000-399999");
}

#[tokio::test]
async fn retries_go_on_with_growing_waits_until_the_network_returns() {
    let body = content(400_000);
    let reply = Reply::ok(body.clone()).parts(Parts::Honest).slowly();
    let server = Server::start(vec![("/a.bin", reply)]).await;
    let folder = Folder::new("outage");
    let (engine, mut events) = folder.engine();
    engine.set_streams(1);
    engine.add(&server.url("/a.bin"), folder.0.clone()).unwrap();
    progress_past(&mut events, 100_000).await;

    server.go_down();
    until(&mut events, retrying).await;
    assert_eq!(engine.running(), 0, "a waiting download kept its place");
    let requests = server.ranges().len();
    tokio::time::sleep(Duration::from_millis(4_500)).await;
    // Waits of 1 and 2 seconds fit in that; the 4 second one is still going.
    assert_eq!(server.ranges().len() - requests, 2);
    server.come_back();

    let seen = until(&mut events, finished).await;

    assert_eq!(std::fs::read(finished_path(&seen)).unwrap(), body);
    let last = server.ranges().pop().unwrap();
    assert!(
        last.ends_with("-399999") && !last.starts_with("bytes=0-"),
        "{last}"
    );
}

#[tokio::test]
async fn a_retrying_download_can_be_stopped_or_removed() {
    let reply = Reply::ok(content(400_000)).parts(Parts::Honest).slowly();
    let server = Server::start(vec![("/a.bin", reply)]).await;
    let folder = Folder::new("stop-retrying");
    let (engine, mut events) = folder.engine();
    let id = engine.add(&server.url("/a.bin"), folder.0.clone()).unwrap();
    progress_past(&mut events, 50_000).await;
    server.go_down();
    until(&mut events, retrying).await;

    engine.pause(id);
    until(&mut events, paused).await;
    let requests = server.ranges().len();
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    assert_eq!(server.ranges().len(), requests, "a stopped download retried");

    engine.resume(id);
    until(&mut events, retrying).await;
    // Quitting doesn't wait out the retry.
    tokio::time::timeout(Duration::from_millis(500), engine.close())
        .await
        .expect("close hung");
    let (engine, mut events) = {
        drop(engine);
        while events.recv().await.is_some() {}
        folder.engine()
    };
    engine.restore();
    until(&mut events, retrying).await;
    engine.remove(id);
    until(&mut events, |e| matches!(e, Event::Removed { .. })).await;
    assert_eq!(folder.names(), Vec::<String>::new());
}

#[tokio::test]
async fn a_file_that_changed_while_offline_is_not_retried() {
    let reply = Reply::ok(content(400_000)).parts(Parts::Honest).slowly();
    let server = Server::start(vec![("/a.bin", reply)]).await;
    let folder = Folder::new("changed-offline");
    let (engine, mut events) = folder.engine();
    engine.add(&server.url("/a.bin"), folder.0.clone()).unwrap();
    progress_past(&mut events, 50_000).await;
    server.go_down();
    until(&mut events, retrying).await;
    server.replace("/a.bin", Reply::ok(content(500_000)).parts(Parts::Honest));
    server.come_back();

    until(&mut events, |e| matches!(e, Event::Changed { .. })).await;
    let requests = server.ranges().len();
    tokio::time::sleep(Duration::from_millis(1_500)).await;

    assert_eq!(server.ranges().len(), requests, "a changed file was retried");
    assert_eq!(folder.names(), ["a.bin.zipdm-part"]);
}

#[tokio::test]
async fn speed_is_reported_and_falls_to_zero_when_the_download_stalls() {
    let release = Arc::new(Notify::new());
    let reply = Reply::ok(content(100_000)).hold_halfway(release.clone());
    let server = Server::start(vec![("/a.bin", reply)]).await;
    let folder = Folder::new("speed");
    let (engine, mut events) = folder.engine();
    engine.add(&server.url("/a.bin"), folder.0.clone()).unwrap();

    let mut moving = false;
    loop {
        match next(&mut events).await {
            Event::Progress { speed: 0, .. } if moving => break,
            Event::Progress { speed, .. } => moving |= speed > 0,
            Event::Started { .. } => {}
            other => panic!("expected progress, got {other:?}"),
        }
    }
    release.notify_one();
    while !matches!(next(&mut events).await, Event::Finished { .. }) {}
}

/// Reads events until one is at least `bytes` in.
async fn progress_past(events: &mut UnboundedReceiver<Event>, bytes: u64) {
    loop {
        match next(events).await {
            Event::Progress { downloaded, .. } if downloaded >= bytes => return,
            Event::Progress { .. } | Event::Started { .. } => {}
            other => panic!("expected progress, got {other:?}"),
        }
    }
}

async fn until(events: &mut UnboundedReceiver<Event>, wanted: fn(&Event) -> bool) -> Vec<Event> {
    let mut seen = vec![next(events).await];
    while !wanted(seen.last().unwrap()) {
        seen.push(next(events).await);
    }
    seen
}

fn paused(event: &Event) -> bool {
    matches!(event, Event::Paused { .. })
}

fn retrying(event: &Event) -> bool {
    matches!(event, Event::Retrying { .. })
}

fn finished(event: &Event) -> bool {
    matches!(event, Event::Finished { .. })
}

/// Drops the engine and waits until its downloads have saved and stopped.
async fn quit(engine: Engine, mut events: UnboundedReceiver<Event>) {
    drop(engine);
    while events.recv().await.is_some() {}
}

#[tokio::test]
async fn closing_stops_traffic_and_saves_progress_before_returning() {
    let body = content(400_000);
    let reply = Reply::ok(body.clone()).parts(Parts::Honest).slowly();
    let server = Server::start(vec![("/a.bin", reply)]).await;
    let folder = Folder::new("close");
    let (engine, mut events) = folder.engine();
    engine.set_streams(4);
    engine.add(&server.url("/a.bin"), folder.0.clone()).unwrap();
    progress_past(&mut events, 100_000).await;

    tokio::time::timeout(Duration::from_secs(5), engine.close())
        .await
        .expect("close hung");
    assert_eq!(engine.running(), 0);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let sent = server.sent();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(server.sent(), sent, "data still flowing after close");
    drop(engine);

    let (engine, mut events) = folder.engine();
    engine.restore();
    let seen = until(&mut events, finished).await;
    assert_eq!(std::fs::read(finished_path(&seen)).unwrap(), body);
    let offsets = resumed_offsets(&server, body.len());
    assert!(
        offsets.len() == 4 && offsets.iter().all(|&o| o > 0),
        "{offsets:?}"
    );
}

#[tokio::test]
async fn closing_returns_with_a_paused_download_which_stays_paused() {
    let reply = Reply::ok(content(400_000)).parts(Parts::Honest).slowly();
    let server = Server::start(vec![("/a.bin", reply)]).await;
    let folder = Folder::new("close-paused");
    let (engine, mut events) = folder.engine();
    let id = engine.add(&server.url("/a.bin"), folder.0.clone()).unwrap();
    progress_past(&mut events, 50_000).await;
    engine.pause(id);
    until(&mut events, paused).await;

    tokio::time::timeout(Duration::from_secs(5), engine.close())
        .await
        .expect("close hung");
    drop(engine);

    let (engine, _events) = folder.engine();
    engine.restore();
    assert_eq!(engine.running(), 0);
}

/// Where each request after the first batch of `len` bytes in 4 streams began, within its part.
fn resumed_offsets(server: &Server, len: usize) -> Vec<usize> {
    server.ranges()[4..]
        .iter()
        .map(|r| r[6..r.find('-').unwrap()].parse::<usize>().unwrap() % (len / 4))
        .collect()
}

#[tokio::test]
async fn pause_stops_traffic_and_resume_fetches_only_what_is_missing() {
    let body = content(400_000);
    let reply = Reply::ok(body.clone()).parts(Parts::Honest).slowly();
    let server = Server::start(vec![("/a.bin", reply)]).await;
    let folder = Folder::new("pause");
    let (engine, mut events) = folder.engine();
    engine.set_streams(4);
    let id = engine.add(&server.url("/a.bin"), folder.0.clone()).unwrap();

    progress_past(&mut events, 100_000).await;
    engine.pause(id);
    until(&mut events, paused).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let sent = server.sent();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(server.sent(), sent, "data still flowing after pause");
    assert!(sent < body.len());

    engine.resume(id);
    let seen = until(&mut events, finished).await;

    assert_eq!(std::fs::read(finished_path(&seen)).unwrap(), body);
    assert_eq!(folder.names(), ["a.bin"]);
    let offsets = resumed_offsets(&server, body.len());
    assert!(
        offsets.len() == 4 && offsets.iter().all(|&o| o > 0),
        "{offsets:?}"
    );
}

#[tokio::test]
async fn a_download_carries_on_after_quitting_and_reopening() {
    let body = content(400_000);
    let reply = Reply::ok(body.clone()).parts(Parts::Honest).slowly();
    let server = Server::start(vec![("/a.bin", reply)]).await;
    let folder = Folder::new("reopen");
    let (engine, mut events) = folder.engine();
    engine.set_streams(4);
    engine.add(&server.url("/a.bin"), folder.0.clone()).unwrap();
    progress_past(&mut events, 100_000).await;
    quit(engine, events).await;

    let (engine, mut events) = folder.engine();
    engine.restore();
    let seen = until(&mut events, finished).await;

    assert_eq!(std::fs::read(finished_path(&seen)).unwrap(), body);
    let offsets = resumed_offsets(&server, body.len());
    assert!(
        offsets.len() == 4 && offsets.iter().all(|&o| o > 0),
        "{offsets:?}"
    );
    assert_eq!(folder.names(), ["a.bin"]);
}

#[tokio::test]
async fn a_paused_download_stays_paused_after_reopening_and_can_be_removed() {
    let reply = Reply::ok(content(400_000)).parts(Parts::Honest).slowly();
    let server = Server::start(vec![("/a.bin", reply)]).await;
    let folder = Folder::new("stays-paused");
    let (engine, mut events) = folder.engine();
    let id = engine.add(&server.url("/a.bin"), folder.0.clone()).unwrap();
    progress_past(&mut events, 50_000).await;
    engine.pause(id);
    until(&mut events, paused).await;
    quit(engine, events).await;
    let requests = server.ranges().len();

    let (engine, mut events) = folder.engine();
    engine.restore();
    let seen = until(&mut events, paused).await;
    assert!(
        matches!(seen[1], Event::Progress { downloaded, .. } if downloaded >= 50_000),
        "{seen:?}"
    );
    assert_eq!(
        server.ranges().len(),
        requests,
        "a paused download asked the server"
    );

    engine.remove(id);
    assert_eq!(next(&mut events).await, Event::Removed { id });
    assert_eq!(folder.names(), Vec::<String>::new());
    quit(engine, events).await;
    let (engine, events) = folder.engine();
    engine.restore();
    quit(engine, events).await;
    assert_eq!(server.ranges().len(), requests);
}

fn date_added(events: &[Event]) -> u64 {
    events
        .iter()
        .find_map(|event| match event {
            Event::Started { added, .. } => Some(*added),
            _ => None,
        })
        .expect("never started")
}

#[tokio::test]
async fn the_date_added_is_reported_and_survives_reopening() {
    let reply = Reply::ok(content(400_000)).parts(Parts::Honest).slowly();
    let server = Server::start(vec![("/a.bin", reply)]).await;
    let folder = Folder::new("added");
    let (engine, mut events) = folder.engine();
    let now = || std::time::UNIX_EPOCH.elapsed().unwrap().as_secs();
    let before = now();
    let id = engine.add(&server.url("/a.bin"), folder.0.clone()).unwrap();
    let added = date_added(&[next(&mut events).await]);
    assert!((before..=now()).contains(&added), "{added}");
    progress_past(&mut events, 50_000).await;
    engine.pause(id);
    until(&mut events, paused).await;
    quit(engine, events).await;

    tokio::time::sleep(Duration::from_millis(1100)).await;
    let (engine, mut events) = folder.engine();
    engine.restore();
    assert_eq!(date_added(&until(&mut events, paused).await), added);
}

#[tokio::test]
async fn a_download_that_finished_just_before_a_crash_leaves_the_list() {
    let folder = Folder::new("gone");
    std::fs::create_dir_all(folder.state()).unwrap();
    // The record a crash leaves between the file's last rename and the record's removal.
    let record = format!(
        r#"{{"link":"http://127.0.0.1:1/a","folder":{folder:?},"streams":1,"paused":false,"name":"a",
        "temporary":{temporary:?},"total":1,"version":[null,null,null],"resumable":true,
        "parts":[{{"start":0,"end":1,"done":1}}]}}"#,
        folder = folder.0,
        temporary = folder.0.join("a.zipdm-part"),
    );
    std::fs::write(folder.state().join("7.json"), record).unwrap();
    let (engine, mut events) = folder.engine();
    engine.restore();
    let seen = until(&mut events, |event| matches!(event, Event::Removed { .. })).await;
    assert_eq!(seen.last(), Some(&Event::Removed { id: 7 }));
}

#[tokio::test]
async fn resuming_never_joins_a_different_version_of_the_file() {
    for parts in [Parts::Changed, Parts::ChangedLater, Parts::Refused] {
        // Four streams refused at first leave one, which is what gets paused.
        let reply = Reply::ok(content(400_000)).parts(parts).slowly();
        let server = Server::start(vec![("/a.bin", reply)]).await;
        let folder = Folder::new("changed");
        let (engine, mut events) = folder.engine();
        // Two streams, so `ChangedLater` changes only the second part.
        engine.set_streams(if parts == Parts::ChangedLater { 2 } else { 8 });
        let id = engine.add(&server.url("/a.bin"), folder.0.clone()).unwrap();
        progress_past(&mut events, 100_000).await;
        engine.pause(id);
        until(&mut events, paused).await;

        engine.resume(id);
        let seen = until(&mut events, |e| retrying(e) || matches!(e, Event::Changed { .. })).await;

        match parts {
            // A busy server may let it continue later.
            Parts::Refused => assert!(seen.last().is_some_and(retrying), "{seen:?}"),
            _ => assert!(matches!(seen.last(), Some(Event::Changed { .. })), "{seen:?}"),
        }
        assert_eq!(folder.names(), ["a.bin.zipdm-part"]);
    }
}

#[tokio::test]
async fn a_server_that_limits_connections_is_resumed_one_part_at_a_time() {
    let body = content(400_000);
    let reply = Reply::ok(body.clone()).parts(Parts::Honest).slowly();
    let server = Server::start(vec![("/a.bin", reply)]).await;
    let folder = Folder::new("limited");
    let (engine, mut events) = folder.engine();
    engine.set_streams(4);
    let id = engine.add(&server.url("/a.bin"), folder.0.clone()).unwrap();
    progress_past(&mut events, 100_000).await;
    engine.pause(id);
    until(&mut events, paused).await;

    // Let the server notice that the paused connections are gone.
    tokio::time::sleep(Duration::from_millis(200)).await;
    server.limit_to_one_connection();
    engine.resume(id);
    let seen = until(&mut events, finished).await;

    assert_eq!(std::fs::read(finished_path(&seen)).unwrap(), body);
}

#[tokio::test]
async fn a_download_that_cant_resume_starts_over_cleanly() {
    let body = content(200_000);
    let server = Server::start(vec![("/a.bin", Reply::ok(body.clone()).slowly())]).await;
    let folder = Folder::new("start-over");
    let (engine, mut events) = folder.engine();
    let id = engine.add(&server.url("/a.bin"), folder.0.clone()).unwrap();
    progress_past(&mut events, 50_000).await;
    engine.pause(id);
    until(&mut events, paused).await;

    engine.resume(id);
    let seen = until(&mut events, finished).await;

    assert_eq!(std::fs::read(finished_path(&seen)).unwrap(), body);
    assert_eq!(folder.names(), ["a.bin"]);
}

#[tokio::test]
async fn a_second_engine_cant_use_the_same_downloads() {
    let folder = Folder::new("second");
    let _first = folder.engine();

    let error = Engine::new(folder.state()).err();

    assert_eq!(error.as_deref(), Some("zipdm is already running."));
}

#[tokio::test]
async fn an_engine_waits_for_one_that_is_still_closing() {
    let folder = Folder::new("handover");
    let first = folder.engine();
    let closing = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(500));
        drop(first);
    });

    assert!(Engine::new(folder.state()).is_ok());
    closing.join().unwrap();
}

/// Not a test on its own: the engine process that the crash test below starts and kills.
#[tokio::test]
#[ignore]
async fn engine_process() {
    let (Ok(url), Ok(folder)) = (std::env::var("CRASH_URL"), std::env::var("CRASH_FOLDER")) else {
        return;
    };
    let folder = Folder(PathBuf::from(folder));
    let (engine, mut events) = folder.engine();
    engine.restore();
    // Nothing saved and no file yet: this is the first run, or it was killed before saving anything.
    let saved = std::fs::read_dir(folder.state())
        .unwrap()
        .any(|e| e.unwrap().path().extension().is_some_and(|x| x == "json"));
    if !saved && !folder.0.join("a.bin").exists() {
        engine.add(&url, folder.0.clone()).unwrap();
    }
    if saved || !folder.0.join("a.bin").exists() {
        while !matches!(
            events.recv().await.expect("engine stopped"),
            // Removed: it had already finished when it was killed.
            Event::Finished { .. } | Event::Removed { .. }
        ) {}
    }
    // The parent owns the folder.
    std::mem::forget(folder);
}

#[tokio::test(flavor = "multi_thread")]
async fn killing_the_engine_at_random_points_never_corrupts_the_file() {
    let body = content(1_600_000);
    let reply = Reply::ok(body.clone()).parts(Parts::Honest).very_slowly();
    let server = Server::start(vec![("/a.bin", reply)]).await;
    let folder = Folder::new("crash");

    let mut kills = 0;
    for run in 0.. {
        assert!(run < 40, "never finished");
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["engine_process", "--exact", "--ignored"])
            .env("CRASH_URL", server.url("/a.bin"))
            .env("CRASH_FOLDER", &folder.0)
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        // Kills are timed from what the server has seen, not from the spawn: starting a process takes
        // over a second on a busy Windows machine. The first run gets half the file, so it has saved, the
        // second gets all its requests out, and the rest die anywhere, every third one while starting.
        let random = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos() as u64;
        let requests = server.ranges().len();
        let started = std::time::Instant::now();
        let mut underway = None;
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break Some(status);
            }
            if underway.is_none() && server.ranges().len() > requests {
                underway = Some(std::time::Instant::now());
            }
            let due = match run {
                0 => server.sent() >= body.len() / 2,
                1 => server.ranges().len() >= requests + 8,
                _ if run % 3 == 2 => started.elapsed() >= Duration::from_millis(random % 500),
                _ => underway.is_some_and(|u| u.elapsed() >= Duration::from_millis(100 + random % 2_000)),
            };
            // A child with nothing left to ask for is only caught by the time limit.
            if due || started.elapsed() >= Duration::from_secs(20) {
                child.kill().unwrap();
                child.wait().unwrap();
                break None;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        match status {
            Some(status) => {
                assert!(status.success(), "the engine process failed");
                break;
            }
            None => kills += 1,
        }
    }

    assert!(kills > 0, "finished before it could be killed");
    assert_eq!(std::fs::read(folder.0.join("a.bin")).unwrap(), body);
    assert_eq!(folder.names(), ["a.bin"]);
    // The first run got about half way into each part. The second must carry on from well into
    // every one of them: a crash costs seconds, not the download.
    let asked = server.ranges();
    assert!(
        asked[8..16]
            .iter()
            .all(|r| r[6..r.find('-').unwrap()].parse::<usize>().unwrap() % (body.len() / 8) >= 10_000),
        "{asked:?}"
    );
}

#[tokio::test]
async fn a_finished_part_is_not_fetched_again() {
    let body = content(400_000);
    let reply = Reply::ok(body.clone()).parts(Parts::Honest).slowly().fast_first();
    let server = Server::start(vec![("/a.bin", reply)]).await;
    let folder = Folder::new("finished-part");
    let (engine, mut events) = folder.engine();
    engine.set_streams(4);
    let id = engine.add(&server.url("/a.bin"), folder.0.clone()).unwrap();
    progress_past(&mut events, 130_000).await;
    engine.pause(id);
    until(&mut events, paused).await;

    engine.resume(id);
    let seen = until(&mut events, finished).await;

    assert_eq!(std::fs::read(finished_path(&seen)).unwrap(), body);
    let resumed = &server.ranges()[4..];
    assert_eq!(resumed.len(), 3, "{resumed:?}");
    assert!(resumed.iter().all(|r| !r.ends_with("-99999")), "{resumed:?}");
}

#[tokio::test]
async fn a_server_with_no_tag_or_date_cant_be_resumed() {
    let reply = Reply::ok(content(1_000)).parts(Parts::Untagged);
    let server = Server::start(vec![("/a.bin", reply)]).await;
    let folder = Folder::new("untagged");

    let events = download(&server.url("/a.bin"), &folder.0).await;

    assert!(
        matches!(
            events[0],
            Event::Started {
                resumable: Some(false),
                ..
            }
        ),
        "{events:?}"
    );
}

#[tokio::test]
async fn a_download_survives_its_folder_being_unavailable_at_restart() {
    let body = content(400_000);
    let reply = Reply::ok(body.clone()).parts(Parts::Honest).slowly();
    let server = Server::start(vec![("/a.bin", reply)]).await;
    let folder = Folder::new("unplugged");
    let (engine, mut events) = folder.engine();
    let id = engine.add(&server.url("/a.bin"), folder.0.clone()).unwrap();
    progress_past(&mut events, 100_000).await;
    quit(engine, events).await;
    let elsewhere = folder.0.with_extension("unplugged");
    std::fs::rename(&folder.0, &elsewhere).unwrap();

    let (engine, mut events) = folder.engine();
    engine.restore();
    until(&mut events, |e| {
        matches!(e, Event::Failed { resumable: true, .. })
    })
    .await;
    std::fs::rename(&elsewhere, &folder.0).unwrap();
    engine.resume(id);
    let seen = until(&mut events, finished).await;

    assert_eq!(std::fs::read(finished_path(&seen)).unwrap(), body);
    assert_eq!(folder.names(), ["a.bin"]);
}

#[tokio::test]
async fn reopening_offline_keeps_a_download_that_cant_resume() {
    let reply = Reply::ok(content(200_000)).slowly();
    let server = Server::start(vec![("/a.bin", reply)]).await;
    let folder = Folder::new("offline");
    let (engine, mut events) = folder.engine();
    engine.add(&server.url("/a.bin"), folder.0.clone()).unwrap();
    progress_past(&mut events, 50_000).await;
    quit(engine, events).await;
    server.go_down();

    for _ in 0..2 {
        let (engine, mut events) = folder.engine();
        engine.restore();
        let seen = until(&mut events, retrying).await;
        assert!(
            matches!(seen[0], Event::Started { .. }),
            "no name for the row: {seen:?}"
        );
        quit(engine, events).await;
    }
}

#[cfg(any(windows, target_os = "macos"))]
#[tokio::test]
async fn a_finished_file_is_marked_as_from_the_internet() {
    // Large enough to arrive in several streams, so the mark is checked on a file put together that way.
    let body = content(80_003);
    let reply = Reply::ok(body.clone()).parts(Parts::Honest);
    let server = Server::start(vec![("/setup.exe", reply)]).await;
    let folder = Folder::new("marked");

    let events = download(&server.url("/setup.exe"), &folder.0).await;
    assert_eq!(server.ranges().len(), 8);
    assert_eq!(std::fs::read(finished_path(&events)).unwrap(), body);
    assert!(matches!(
        events.last(),
        Some(Event::Finished { marked: true, .. })
    ));

    #[cfg(windows)]
    {
        let mut mark = finished_path(&events).as_os_str().to_owned();
        mark.push(":Zone.Identifier");
        assert_eq!(
            std::fs::read_to_string(mark).unwrap(),
            "[ZoneTransfer]\r\nZoneId=3\r\n"
        );
    }
    #[cfg(target_os = "macos")]
    {
        let mark = std::process::Command::new("/usr/bin/xattr")
            .args(["-p", "com.apple.quarantine"])
            .arg(finished_path(&events))
            .output()
            .unwrap();
        let mark = String::from_utf8(mark.stdout).unwrap();
        assert!(
            mark.starts_with("0081;") && mark.contains(";zipdm;"),
            "quarantine mark: {mark:?}"
        );
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
#[tokio::test]
async fn no_mark_is_claimed_where_none_can_be_added() {
    let server = Server::start(vec![("/a.bin", Reply::ok(content(10)))]).await;
    let folder = Folder::new("unmarked");
    let events = download(&server.url("/a.bin"), &folder.0).await;
    assert!(matches!(
        events.last(),
        Some(Event::Finished { marked: false, .. })
    ));
}

#[tokio::test]
async fn a_pasted_checksum_is_compared_with_the_file() {
    let folder = Folder::new("checksum");
    let path = folder.0.join("abc.txt");
    std::fs::write(&path, "abc").unwrap();

    // The published digests of "abc", as download pages and tools print them.
    for pasted in [
        "900150983cd24fb0d6963f7d28e17f72",
        "  A9993E364706816ABA3E25717850C26C9CD0D89D\n",
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad  abc.txt",
        "SHA256: ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        "sha512:ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f",
    ] {
        assert_eq!(zipdm_engine::verify(&path, pasted).await, Ok(true), "{pasted}");
    }
}

#[tokio::test]
async fn a_mismatch_is_reported_and_the_file_is_kept() {
    let folder = Folder::new("mismatch");
    let path = folder.0.join("abc.txt");
    std::fs::write(&path, "abd").unwrap();

    let result = zipdm_engine::verify(&path, "900150983cd24fb0d6963f7d28e17f72").await;

    assert_eq!(result, Ok(false));
    assert_eq!(std::fs::read(&path).unwrap(), b"abd");
}

#[tokio::test]
async fn an_ambiguous_paste_is_refused_rather_than_called_a_mismatch() {
    let path = std::path::Path::new("unused");
    let list = format!("{}  a.iso\n{}  b.iso", "0".repeat(64), "1".repeat(64));
    for (pasted, expected) in [
        (list, "Paste only"),
        (format!("SHA3-256: {}", "0".repeat(64)), "SHA-3 and BLAKE"),
    ] {
        let error = zipdm_engine::verify(path, &pasted).await.unwrap_err();
        assert!(error.starts_with(expected), "{error}");
    }
}

#[tokio::test]
async fn text_that_isnt_a_checksum_and_a_missing_file_are_explained() {
    let folder = Folder::new("not-a-checksum");
    let path = folder.0.join("gone");

    for pasted in ["", "hello", "abc123", &"g".repeat(64)] {
        let error = zipdm_engine::verify(&path, pasted).await.unwrap_err();
        assert!(error.starts_with("That isn't an MD5"), "{error}");
    }
    let error = zipdm_engine::verify(&path, &"0".repeat(64)).await.unwrap_err();
    assert!(error.starts_with("Couldn't read the file:"), "{error}");
}

#[tokio::test]
async fn counts_a_split_download_as_one_running_until_it_ends() {
    let release = Arc::new(Notify::new());
    let reply = Reply::ok(content(80_003))
        .parts(Parts::Honest)
        .hold_halfway(release.clone());
    let server = Server::start(vec![("/file", reply)]).await;
    let folder = Folder::new("running");
    let (engine, mut events) = folder.engine();
    assert_eq!(engine.running(), 0);

    engine.add(&server.url("/file"), folder.0.clone()).unwrap();
    assert_eq!(engine.running(), 1);

    // Every held stream needs its own release.
    let releasing = tokio::spawn(async move {
        loop {
            release.notify_one();
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    });
    while !matches!(next(&mut events).await, Event::Finished { .. }) {}
    releasing.abort();
    assert_eq!(engine.running(), 0);
    assert_eq!(sorted_ranges(&server).len(), 8);
}

#[tokio::test]
async fn a_paused_download_doesnt_count_as_running() {
    let reply = Reply::ok(content(400_000)).parts(Parts::Honest).slowly();
    let server = Server::start(vec![("/a.bin", reply)]).await;
    let folder = Folder::new("idle");
    let (engine, mut events) = folder.engine();
    let id = engine.add(&server.url("/a.bin"), folder.0.clone()).unwrap();
    progress_past(&mut events, 50_000).await;

    engine.pause(id);
    until(&mut events, paused).await;
    assert_eq!(engine.running(), 0);
    quit(engine, events).await;

    let (engine, mut events) = folder.engine();
    engine.restore();
    assert_eq!(engine.running(), 0);
    until(&mut events, paused).await;
    engine.resume(id);
    until(&mut events, |e| matches!(e, Event::Progress { .. })).await;
    assert_eq!(engine.running(), 1);
    until(&mut events, finished).await;
    assert_eq!(engine.running(), 0);
}

#[tokio::test]
async fn a_changed_file_keeps_the_old_data_until_the_user_starts_over() {
    let old = content(400_000);
    let same_size: Vec<u8> = old.iter().map(|b| !b).collect();
    let tagged = |body: &[u8], header: &str| Reply::ok(body.to_vec()).header(header).slowly();
    let cases = [
        // What changes: the tag, the date, only the size, or the file is now too short to continue.
        ("ETag: \"a\"", "ETag: \"b\"", same_size.clone()),
        (
            "Last-Modified: Mon, 01 Jan 2024 00:00:00 GMT",
            "Last-Modified: Tue, 02 Jan 2024 00:00:00 GMT",
            same_size.clone(),
        ),
        ("ETag: \"a\"", "ETag: \"a\"", content(500_000)),
        ("ETag: \"a\"", "ETag: \"b\"", content(10)),
    ];
    // The last one answers a resume with the whole file, at another size.
    let whole = ("ETag: \"a\"", "ETag: \"a\"", content(500_000));
    let cases = cases.into_iter().map(|case| (case, true)).chain([(whole, false)]);
    for ((before, after, new), serves_parts) in cases {
        let reply = tagged(&old, before).parts(Parts::Untagged);
        let server = Server::start(vec![("/a.bin", reply)]).await;
        let folder = Folder::new("start-over-changed");
        let (engine, mut events) = folder.engine();
        engine.set_streams(1);
        let id = engine.add(&server.url("/a.bin"), folder.0.clone()).unwrap();
        progress_past(&mut events, 100_000).await;
        engine.pause(id);
        until(&mut events, paused).await;
        let partial = folder.0.join("a.bin.zipdm-part");
        let kept = std::fs::read(&partial).unwrap();
        let mut reply = tagged(&new, after);
        if serves_parts {
            reply = reply.parts(Parts::Untagged);
        }
        server.replace("/a.bin", reply);

        engine.resume(id);
        until(&mut events, |e| matches!(e, Event::Changed { .. })).await;
        assert_eq!(std::fs::read(&partial).unwrap(), kept, "{after}");
        // Still asking after zipdm is reopened.
        quit(engine, events).await;
        let (engine, mut events) = folder.engine();
        engine.restore();
        until(&mut events, |e| matches!(e, Event::Changed { .. })).await;

        engine.start_over(id);
        let seen = until(&mut events, finished).await;

        assert_eq!(std::fs::read(finished_path(&seen)).unwrap(), new, "{after}");
        assert_eq!(folder.names(), ["a.bin"]);
    }
}

#[tokio::test]
async fn a_changed_file_can_be_cancelled() {
    let reply = Reply::ok(content(400_000)).parts(Parts::Changed).slowly();
    let server = Server::start(vec![("/a.bin", reply)]).await;
    let folder = Folder::new("cancel-changed");
    let (engine, mut events) = folder.engine();
    let id = engine.add(&server.url("/a.bin"), folder.0.clone()).unwrap();
    progress_past(&mut events, 100_000).await;
    engine.pause(id);
    until(&mut events, paused).await;
    engine.resume(id);
    until(&mut events, |e| matches!(e, Event::Changed { .. })).await;
    // Trying again is safe: it asks the server again and deletes nothing.
    engine.resume(id);
    until(&mut events, |e| matches!(e, Event::Changed { .. })).await;
    assert_eq!(folder.names(), ["a.bin.zipdm-part"]);

    engine.remove(id);
    until(&mut events, |e| matches!(e, Event::Removed { .. })).await;

    assert_eq!(folder.names(), Vec::<String>::new());
}

/// With no tag or date there is nothing to compare, so it never continues: it starts from the beginning.
#[tokio::test]
async fn a_changed_file_with_no_identifier_is_fetched_whole() {
    let server = Server::start(vec![(
        "/a.bin",
        Reply::ok(content(200_000)).parts(Parts::Untagged).slowly(),
    )])
    .await;
    let folder = Folder::new("unidentified");
    let (engine, mut events) = folder.engine();
    let id = engine.add(&server.url("/a.bin"), folder.0.clone()).unwrap();
    progress_past(&mut events, 50_000).await;
    engine.pause(id);
    until(&mut events, paused).await;
    let new: Vec<u8> = content(200_000).iter().map(|b| !b).collect();
    server.replace("/a.bin", Reply::ok(new.clone()).parts(Parts::Untagged));

    engine.resume(id);
    let seen = until(&mut events, finished).await;

    assert_eq!(std::fs::read(finished_path(&seen)).unwrap(), new);
}

/// Quits, reopens and returns what is said about the saved downloads, up to the first `Finished`.
async fn reopened(
    folder: &Folder,
    engine: Engine,
    events: UnboundedReceiver<Event>,
) -> (Engine, UnboundedReceiver<Event>, Vec<Event>) {
    quit(engine, events).await;
    let (engine, mut events) = folder.engine();
    engine.restore();
    let seen = until(&mut events, finished).await;
    (engine, events, seen)
}

#[tokio::test]
async fn a_finished_download_stays_listed_until_removed_and_its_file_is_kept() {
    let server = Server::start(vec![("/a.bin", Reply::ok(content(1000)))]).await;
    let folder = Folder::new("kept-in-list");
    let (engine, mut events) = folder.engine();
    let id = engine.add(&server.url("/a.bin"), folder.0.clone()).unwrap();
    until(&mut events, finished).await;

    let (engine, mut events, seen) = reopened(&folder, engine, events).await;
    assert!(
        matches!(&seen[0], Event::Started { name, total: Some(1000), .. } if name == "a.bin"),
        "{seen:?}"
    );
    assert!(matches!(seen.last(), Some(Event::Finished { earlier: true, .. })));
    assert_eq!(finished_path(&seen), folder.0.join("a.bin"));
    assert_eq!(engine.running(), 0);

    engine.remove(id);
    assert_eq!(next(&mut events).await, Event::Removed { id });
    assert_eq!(folder.names(), ["a.bin"]);
    quit(engine, events).await;
    let (engine, mut events) = folder.engine();
    engine.restore();
    drop(engine);
    assert_eq!(events.recv().await, None);
}

#[tokio::test]
async fn a_finished_file_goes_to_the_trash_only_when_asked_and_only_if_it_is_still_that_file() {
    // Unique names: these really do land in the trash of whoever runs the tests.
    let name = format!("zipdm-test-{}.bin", std::process::id());
    let route = format!("/{name}");
    let server = Server::start(vec![(&route, Reply::ok(content(1000)))]).await;
    let folder = Folder::new("trash");
    let (engine, mut events) = folder.engine();
    let id = engine.add(&server.url(&route), folder.0.clone()).unwrap();
    let path = finished_path(&until(&mut events, finished).await).to_path_buf();

    std::fs::write(&path, b"something else now").unwrap();
    let refused = engine.trash(id).await.unwrap_err();
    assert!(refused.contains("has changed"), "{refused}");
    assert!(path.exists());

    std::fs::write(&path, content(1000)).unwrap();
    assert_eq!(engine.trash(id).await, Ok(true));
    assert!(!path.exists());
    // Already gone, whoever took it.
    assert_eq!(engine.trash(id).await, Ok(false));
    engine.remove(id);
    assert_eq!(next(&mut events).await, Event::Removed { id });
}

/// Runs the engine on `a.bin` in another process, and returns whether it got to the end.
fn run_engine(url: &str, folder: &Folder, kill_at: &str) -> bool {
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command
        .args(["engine_process", "--exact", "--ignored"])
        .env("CRASH_URL", url)
        .env("CRASH_FOLDER", &folder.0)
        .env("ZIPDM_KILL_AT", kill_at)
        .stdout(std::process::Stdio::null());
    if kill_at == "placeholder" {
        command.env("ZIPDM_NO_HARD_LINKS", "1");
    }
    command.status().unwrap().success()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_kill_at_either_end_of_a_download_leaves_no_extra_file() {
    // An empty file too: it must not be mistaken for the empty one that holds a name.
    for (size, label, parts) in [
        (100_000, "parts", Parts::Honest),
        (100_000, "whole", Parts::Ignored),
        (100_000, "untagged", Parts::Untagged),
        (0, "empty", Parts::Ignored),
    ] {
        let body = content(size);
        let server = Server::start(vec![("/a.bin", Reply::ok(body.clone()).parts(parts))]).await;
        for at in ["created", "placeholder", "linked", "renamed"] {
            let folder = Folder::new(&format!("kill-{at}-{label}"));
            let url = server.url("/a.bin");
            assert!(!run_engine(&url, &folder, at), "never reached {at}");
            assert!(run_engine(&url, &folder, ""), "{at} {label}");
            assert_eq!(folder.names(), ["a.bin"], "{at} {label}");
            assert_eq!(std::fs::read(folder.0.join("a.bin")).unwrap(), body);
        }
    }
}

#[tokio::test]
async fn a_link_someone_made_to_a_paused_download_isnt_taken_for_the_finished_file() {
    let body = content(400_000);
    let reply = Reply::ok(body.clone()).parts(Parts::Honest).slowly();
    let server = Server::start(vec![("/a.bin", reply)]).await;
    let folder = Folder::new("linked-by-hand");
    let (engine, mut events) = folder.engine();
    let id = engine.add(&server.url("/a.bin"), folder.0.clone()).unwrap();
    progress_past(&mut events, 130_000).await;
    engine.pause(id);
    until(&mut events, paused).await;
    std::fs::hard_link(folder.0.join("a.bin.zipdm-part"), folder.0.join("a.bin")).unwrap();

    engine.resume(id);
    let seen = until(&mut events, finished).await;

    assert_eq!(std::fs::read(finished_path(&seen)).unwrap(), body);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_that_took_the_claimed_name_is_left_alone() {
    let body = content(100_000);
    let server = Server::start(vec![("/a.bin", Reply::ok(body.clone()).parts(Parts::Honest))]).await;
    let folder = Folder::new("kill-claimed");
    let url = server.url("/a.bin");
    assert!(!run_engine(&url, &folder, "created"));
    std::fs::write(folder.0.join("a.bin.zipdm-part"), "someone else's").unwrap();

    assert!(run_engine(&url, &folder, ""));

    assert_eq!(folder.names(), ["a.bin", "a.bin.zipdm-part"]);
    assert_eq!(
        std::fs::read(folder.0.join("a.bin.zipdm-part")).unwrap(),
        b"someone else's"
    );
}

/// Reads events until `id` says it is finished.
async fn finish_of(events: &mut UnboundedReceiver<Event>, id: u64) {
    loop {
        if matches!(next(events).await, Event::Finished { id: done, .. } if done == id) {
            return;
        }
    }
}

async fn queued(events: &mut UnboundedReceiver<Event>, id: u64, held: bool) {
    loop {
        if next(events).await == (Event::Queued { id, held }) {
            return;
        }
    }
}

fn slow_files() -> Vec<(&'static str, Reply)> {
    ["/a", "/b", "/c", "/d", "/e"]
        // Slow enough that a stall on a busy runner doesn't let one finish early.
        .map(|path| {
            (
                path,
                Reply::ok(content(150_000)).parts(Parts::Honest).very_slowly(),
            )
        })
        .to_vec()
}

#[tokio::test]
async fn only_so_many_run_at_once_and_the_next_starts_in_turn() {
    let server = Server::start(slow_files()).await;
    let folder = Folder::new("queue-limit");
    let (engine, mut events) = folder.engine();
    assert_eq!(engine.queue(), (false, 3));
    for path in ["/a", "/b", "/c", "/d", "/e"] {
        engine.add(&server.url(path), folder.0.clone()).unwrap();
    }
    assert_eq!(engine.running(), 3);

    let (mut waiting, mut done) = (Vec::new(), Vec::new());
    while done.len() < 5 {
        match next(&mut events).await {
            Event::Queued { id, .. } => waiting.push(id),
            Event::Finished { id, .. } => done.push(id),
            Event::Failed { message, .. } => panic!("{message}"),
            _ => {}
        }
        assert!(engine.running() <= 3);
    }
    waiting.sort();
    assert_eq!(waiting, [4, 5]);
    done.sort();
    assert_eq!(done, [1, 2, 3, 4, 5]);
    assert_eq!(engine.running(), 0);
}

#[tokio::test]
async fn a_reordered_queue_starts_in_that_order_and_keeps_it_across_a_restart() {
    let server = Server::start(slow_files()).await;
    let folder = Folder::new("queue-order");
    let (engine, mut events) = folder.engine();
    engine.set_streams(1);
    engine.set_limit(1).unwrap();
    let first = engine.add(&server.url("/a"), folder.0.clone()).unwrap();
    let second = engine.add(&server.url("/b"), folder.0.clone()).unwrap();
    let third = engine.add(&server.url("/c"), folder.0.clone()).unwrap();
    until(&mut events, |e| matches!(e, Event::Progress { id: 1, .. })).await;

    // The third goes above even the running one, which carries on.
    engine.reorder(vec![third, first, second]).unwrap();
    assert_eq!(engine.running(), 1);
    finish_of(&mut events, first).await;
    finish_of(&mut events, third).await;

    engine.stop_queue().unwrap();
    let fourth = engine.add(&server.url("/d"), folder.0.clone()).unwrap();
    engine.reorder(vec![third, first, fourth, second]).unwrap();
    quit(engine, events).await;

    let (engine, mut events) = folder.engine();
    assert_eq!(engine.order(), [third, first, fourth, second]);
    engine.restore();
    engine.start_queue().unwrap();
    let mut done = Vec::new();
    while done.len() < 2 {
        if let Event::Finished {
            id, earlier: false, ..
        } = next(&mut events).await
        {
            done.push(id);
        }
    }
    assert_eq!(done, [fourth, second]);
}

#[tokio::test]
async fn a_removed_downloads_place_in_the_order_isnt_passed_to_a_new_one() {
    let folder = Folder::new("queue-order-reuse");
    let (engine, events) = folder.engine();
    engine.stop_queue().unwrap();
    let kept = engine.add("http://127.0.0.1:1/a", folder.0.clone()).unwrap();
    let removed = engine.add("http://127.0.0.1:1/b", folder.0.clone()).unwrap();
    engine.reorder(vec![removed, kept]).unwrap();
    engine.remove(removed);
    until_gone(&folder, removed).await;
    quit(engine, events).await;

    // Its number is free again.
    let (engine, _events) = folder.engine();
    assert_eq!(engine.order(), [kept]);
}

async fn until_gone(folder: &Folder, id: u64) {
    let record = folder.state().join(format!("{id}.json"));
    while record.exists() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn a_failed_or_stopped_download_gives_its_place_to_the_next() {
    let server = Server::start(slow_files()).await;
    let folder = Folder::new("queue-next");
    let (engine, mut events) = folder.engine();
    engine.set_streams(1);
    engine.set_limit(1).unwrap();
    let missing = engine.add(&server.url("/missing"), folder.0.clone()).unwrap();
    let stopped = engine.add(&server.url("/a"), folder.0.clone()).unwrap();
    let last = engine.add(&server.url("/b"), folder.0.clone()).unwrap();

    until(&mut events, |e| matches!(e, Event::Failed { id: 1, .. })).await;
    assert_eq!(missing, 1);
    progress_past(&mut events, 1).await;
    engine.pause(stopped);
    finish_of(&mut events, last).await;
}

#[tokio::test]
async fn a_stopped_queue_holds_its_downloads_across_a_restart_and_leaves_stopped_ones() {
    let server = Server::start(slow_files()).await;
    let folder = Folder::new("queue-stop");
    let (engine, mut events) = folder.engine();
    engine.set_streams(1);
    engine.set_limit(2).unwrap();
    let held = engine.add(&server.url("/a"), folder.0.clone()).unwrap();
    let by_user = engine.add(&server.url("/b"), folder.0.clone()).unwrap();
    until(&mut events, |e| matches!(e, Event::Progress { id: 2, .. })).await;
    engine.pause(by_user);
    until(&mut events, paused).await;

    engine.stop_queue().unwrap();
    queued(&mut events, held, true).await;
    let later = engine.add(&server.url("/c"), folder.0.clone()).unwrap();
    queued(&mut events, later, false).await;
    assert_eq!(engine.running(), 0);
    quit(engine, events).await;

    let (engine, mut events) = folder.engine();
    assert_eq!(engine.queue(), (true, 2));
    engine.restore();
    queued(&mut events, held, true).await;
    assert_eq!(engine.running(), 0);

    engine.start_queue().unwrap();
    let mut done = Vec::new();
    while done.len() < 2 {
        if let Event::Finished { id, .. } = next(&mut events).await {
            done.push(id);
        }
    }
    done.sort();
    assert_eq!(done, [held, later]);
    assert_eq!(engine.running(), 0, "the one the user stopped started again");
}

#[tokio::test]
async fn resuming_by_hand_starts_at_once_and_carries_on_after_a_restart() {
    let server = Server::start(slow_files()).await;
    let folder = Folder::new("queue-hand");
    let (engine, mut events) = folder.engine();
    engine.set_streams(1);
    engine.set_limit(1).unwrap();
    engine.add(&server.url("/a"), folder.0.clone()).unwrap();
    let second = engine.add(&server.url("/b"), folder.0.clone()).unwrap();
    queued(&mut events, second, false).await;

    // Beyond the limit.
    engine.resume(second);
    until(&mut events, |e| matches!(e, Event::Progress { id: 2, .. })).await;
    assert_eq!(engine.running(), 2);

    // With the queue stopped.
    engine.stop_queue().unwrap();
    queued(&mut events, second, true).await;
    engine.resume(second);
    until(&mut events, |e| matches!(e, Event::Progress { id: 2, .. })).await;
    quit(engine, events).await;

    let (engine, mut events) = folder.engine();
    engine.restore();
    assert_eq!(engine.running(), 1);
    finish_of(&mut events, second).await;
}

#[tokio::test]
async fn a_download_waiting_to_retry_lets_the_next_one_start() {
    let cut = Reply::ok(content(400_000)).parts(Parts::Honest).slowly();
    // Held, so it still has the only place when the first one's wait ends.
    let release = Arc::new(Notify::new());
    let other = Reply::ok(content(150_000))
        .parts(Parts::Honest)
        .hold_halfway(release.clone());
    let server = Server::start(vec![("/a", cut.clone())]).await;
    let second = Server::start(vec![("/b", other)]).await;
    let folder = Folder::new("queue-retry");
    let (engine, mut events) = folder.engine();
    engine.set_streams(1);
    engine.set_limit(1).unwrap();
    let first = engine.add(&server.url("/a"), folder.0.clone()).unwrap();
    let next_up = engine.add(&second.url("/b"), folder.0.clone()).unwrap();
    until(&mut events, |e| {
        matches!(
            e,
            Event::Progress {
                downloaded: 50_000..,
                ..
            }
        )
    })
    .await;

    server.go_down();
    until(&mut events, retrying).await;
    until(&mut events, |e| matches!(e, Event::Progress { id: 2, .. })).await;
    server.come_back();
    // Its wait ends while the other still has the only place.
    queued(&mut events, first, false).await;
    release.notify_one();
    finish_of(&mut events, next_up).await;
    finish_of(&mut events, first).await;
}

#[tokio::test]
async fn a_network_drop_keeps_the_downloads_still_waiting_their_turn() {
    let server = Server::start(slow_files()).await;
    let folder = Folder::new("queue-offline");
    let (engine, mut events) = folder.engine();
    engine.set_streams(1);
    engine.set_limit(1).unwrap();
    for path in ["/a", "/b", "/c"] {
        engine.add(&server.url(path), folder.0.clone()).unwrap();
    }
    until(&mut events, |e| matches!(e, Event::Progress { .. })).await;
    server.go_down();
    let mut waiting = Vec::new();
    while waiting.len() < 3 {
        let event = next(&mut events).await;
        // Shown if this fails: it has gone quiet on Windows once.
        if !matches!(event, Event::Progress { .. }) {
            eprintln!("{event:?}");
        }
        match event {
            Event::Retrying { id, .. } if !waiting.contains(&id) => waiting.push(id),
            Event::Failed { message, .. } => panic!("thrown away: {message}"),
            _ => {}
        }
    }
}

#[tokio::test]
async fn after_a_restart_the_running_ones_carry_on_and_waiting_ones_keep_to_the_limit() {
    let server = Server::start(slow_files()).await;
    let folder = Folder::new("queue-restart");
    let (engine, mut events) = folder.engine();
    engine.set_streams(1);
    engine.set_limit(1).unwrap();
    engine.add(&server.url("/a"), folder.0.clone()).unwrap();
    let second = engine.add(&server.url("/b"), folder.0.clone()).unwrap();
    queued(&mut events, second, false).await;
    engine.resume(second);
    until(&mut events, |e| matches!(e, Event::Progress { id: 2, .. })).await;
    engine.close().await;
    quit(engine, events).await;

    // Both were running, one over the limit.
    let (engine, mut events) = folder.engine();
    engine.restore();
    assert_eq!(engine.running(), 2);

    // Hand-started ones that lose the connection give up their places, and don't all take one back.
    server.go_down();
    let mut waiting = Vec::new();
    while waiting.len() < 2 {
        if let Event::Retrying { id, .. } = next(&mut events).await {
            waiting.push(id);
        }
    }
    engine.close().await;
    quit(engine, events).await;
    let (engine, _events) = folder.engine();
    engine.restore();
    assert_eq!(engine.running(), 1);
}

#[tokio::test]
async fn starting_the_queue_again_stops_calling_a_download_stopped() {
    let server = Server::start(slow_files()).await;
    let folder = Folder::new("queue-again");
    let (engine, mut events) = folder.engine();
    engine.set_streams(1);
    engine.set_limit(1).unwrap();
    engine.add(&server.url("/a"), folder.0.clone()).unwrap();
    let second = engine.add(&server.url("/b"), folder.0.clone()).unwrap();
    queued(&mut events, second, false).await;
    engine.resume(second);
    until(&mut events, |e| matches!(e, Event::Progress { id: 2, .. })).await;
    engine.stop_queue().unwrap();
    queued(&mut events, second, true).await;
    engine.start_queue().unwrap();
    queued(&mut events, second, false).await;
}

/// Open and Show in folder ask the engine where a download went, so no path comes from the page.
#[tokio::test]
async fn a_finished_download_can_be_found_by_its_id() {
    let server = Server::start(vec![("/file.bin", Reply::ok(content(100)))]).await;
    let folder = Folder::new("found");
    let (engine, mut events) = folder.engine();

    let id = engine.add(&server.url("/file.bin"), folder.0.clone()).unwrap();
    assert_eq!(engine.finished_path(id), None);
    let mut seen = Vec::new();
    while !seen.last().is_some_and(finished) {
        seen.push(next(&mut events).await);
    }

    assert_eq!(engine.finished_path(id), Some(folder.0.join("file.bin")));
    assert_eq!(engine.finished_path(id + 1), None);
}

#[tokio::test]
async fn probe_gives_name_and_size_without_adding() {
    let server = Server::start(vec![(
        "/get",
        Reply::ok(content(1_000)).header("Content-Disposition: attachment; filename=\"a.zip\""),
    )])
    .await;
    let folder = Folder::new("probe");
    let (engine, _events) = folder.engine();

    let found = engine.probe(&server.url("/get")).await;

    assert_eq!(found, Ok(("a.zip".to_string(), Some(1_000))));
    assert!(engine.listed(vec![server.url("/get")]).is_empty());
    assert!(engine.probe("ftp://x/a").await.is_err());
}

#[tokio::test]
async fn a_link_already_added_is_listed() {
    let server = Server::start(vec![("/a.bin", Reply::ok(content(10)))]).await;
    let folder = Folder::new("listed");
    let (engine, _events) = folder.engine();
    engine.add(&server.url("/a.bin"), folder.0.clone()).unwrap();

    let asked = vec![format!(" {} ", server.url("/a.bin")), server.url("/b.bin")];

    assert_eq!(engine.listed(asked.clone()), asked[..1]);
}

#[tokio::test]
async fn add_now_starts_although_the_queue_is_stopped() {
    let server = Server::start(vec![("/a.bin", Reply::ok(content(1_000)))]).await;
    let folder = Folder::new("now");
    let (engine, mut events) = folder.engine();
    engine.stop_queue().unwrap();

    engine.add_now(&server.url("/a.bin"), folder.0.clone()).unwrap();

    while !matches!(next(&mut events).await, Event::Finished { .. }) {}
}

#[tokio::test]
async fn the_speed_limit_is_shared_by_all_downloads_and_streams() {
    let data = content(100_000);
    let server = Server::start(vec![("/a.bin", Reply::ok(data.clone()).parts(Parts::Honest))]).await;
    let folder = Folder::new("limit-shared");
    let (engine, mut events) = folder.engine();
    engine.set_speed_limit(true, 100).unwrap();
    let began = std::time::Instant::now();
    for _ in 0..2 {
        engine.add(&server.url("/a.bin"), folder.0.clone()).unwrap();
    }
    for _ in 0..2 {
        until(&mut events, finished).await;
    }
    // 200,000 bytes at 100 KB a second is 1.95 s. The upper bound leaves room for a slow runner.
    let took = began.elapsed();
    assert!(took > Duration::from_millis(1700), "too fast: {took:?}");
    assert!(took < Duration::from_secs(9), "too slow: {took:?}");
    assert_eq!(std::fs::read(folder.0.join("a.bin")).unwrap(), data);
}

#[tokio::test]
async fn the_speed_limit_can_be_turned_off_while_a_download_runs() {
    let data = content(100_000);
    let server = Server::start(vec![("/a.bin", Reply::ok(data.clone()).parts(Parts::Honest))]).await;
    let folder = Folder::new("limit-off");
    let (engine, mut events) = folder.engine();
    // At this rate it would take 100 seconds, and `next` gives up after 10.
    engine.set_speed_limit(true, 1).unwrap();
    engine.add(&server.url("/a.bin"), folder.0.clone()).unwrap();
    progress_past(&mut events, 0).await;
    engine.set_speed_limit(false, 1).unwrap();
    until(&mut events, finished).await;
    assert_eq!(std::fs::read(folder.0.join("a.bin")).unwrap(), data);
}

#[tokio::test]
async fn the_speed_limit_survives_a_restart() {
    let folder = Folder::new("limit-kept");
    let (engine, events) = folder.engine();
    assert_eq!(engine.speed_limit(), (false, 1024));
    engine.set_speed_limit(true, 300).unwrap();
    quit(engine, events).await;
    assert_eq!(folder.engine().0.speed_limit(), (true, 300));
}

#[tokio::test]
async fn a_server_that_sends_only_from_the_start_is_found_out_and_cant_be_resumed() {
    let body = content(100_000);
    let server = Server::start(vec![("/a.bin", Reply::ok(body.clone()).parts(Parts::Ignored))]).await;
    let folder = Folder::new("ignores-parts");

    let events = download(&server.url("/a.bin"), &folder.0).await;

    let last = events.iter().rev().find_map(|e| match e {
        Event::Started { resumable, .. } => Some(*resumable),
        _ => None,
    });
    assert_eq!(last, Some(Some(false)), "{events:?}");
    assert_eq!(std::fs::read(finished_path(&events)).unwrap(), body);
}

#[tokio::test]
async fn a_resume_answered_with_the_whole_file_starts_over_instead_of_sticking() {
    let body = content(200_000);
    let reply = Reply::ok(body.clone()).parts(Parts::Ignored).slowly();
    let server = Server::start(vec![("/a.bin", reply)]).await;
    let folder = Folder::new("ignores-resume");
    let (engine, mut events) = folder.engine();
    engine.set_streams(1);
    let id = engine.add(&server.url("/a.bin"), folder.0.clone()).unwrap();
    progress_past(&mut events, 50_000).await;
    engine.pause(id);
    until(&mut events, paused).await;

    engine.resume(id);
    let seen = until(&mut events, finished).await;

    let found_out = seen.iter().any(|e| {
        matches!(
            e,
            Event::Started {
                resumable: Some(false),
                ..
            }
        )
    });
    assert!(found_out, "{seen:?}");
    assert_eq!(std::fs::read(finished_path(&seen)).unwrap(), body);
    assert_eq!(folder.names(), ["a.bin"]);
}

#[tokio::test]
async fn a_finished_file_is_sorted_by_type_and_an_unknown_type_goes_to_other() {
    let server = Server::start(vec![
        ("/Song.MP3", Reply::ok(content(10))),
        ("/thing.xyz", Reply::ok(content(10))),
    ])
    .await;
    let folder = Folder::new("sorted");
    let (engine, mut events) = folder.engine();

    for (link, expected) in [("/Song.MP3", "Music/Song.MP3"), ("/thing.xyz", "Other/thing.xyz")] {
        engine
            .add_sorted(&server.url(link), folder.0.clone(), false)
            .unwrap();
        assert_eq!(
            finished_path(&until(&mut events, finished).await).to_path_buf(),
            folder.0.join(expected)
        );
    }
    assert_eq!(folder.names(), ["Music", "Other"]);
}

#[tokio::test]
async fn edited_types_and_folders_are_kept_and_used() {
    let server = Server::start(vec![("/a.xyz", Reply::ok(content(10)))]).await;
    let folder = Folder::new("sort-edited");
    let elsewhere = Folder::new("sort-elsewhere");
    {
        let (engine, _events) = folder.engine();
        let mut rules = engine.sorting();
        rules[1].folder = elsewhere.0.join("films").display().to_string();
        rules[1].extensions = " .XYZ, mkv ".into();
        engine.set_sorting(rules).unwrap();
    }

    let (engine, mut events) = folder.engine();
    assert_eq!(engine.sorting()[1].extensions, "xyz mkv");
    engine
        .add_sorted(&server.url("/a.xyz"), folder.0.clone(), false)
        .unwrap();

    assert_eq!(
        finished_path(&until(&mut events, finished).await).to_path_buf(),
        elsewhere.0.join("films").join("a.xyz")
    );
    let mut rules = engine.sorting();
    rules[0].folder = "  ".into();
    assert!(engine.set_sorting(rules).is_err());
}

#[tokio::test]
async fn sorted_downloads_that_finish_together_never_share_a_name() {
    let server = Server::start(vec![("/a.zip", Reply::ok(content(100_000)))]).await;
    let folder = Folder::new("sort-clash");
    let (engine, mut events) = folder.engine();

    engine
        .add_sorted(&server.url("/a.zip"), folder.0.clone(), false)
        .unwrap();
    engine
        .add_sorted(&server.url("/a.zip"), folder.0.clone(), false)
        .unwrap();
    let mut paths = [
        finished_path(&until(&mut events, finished).await).to_path_buf(),
        finished_path(&until(&mut events, finished).await).to_path_buf(),
    ];
    paths.sort();

    let compressed = folder.0.join("Compressed");
    assert_eq!(paths, [compressed.join("a (1).zip"), compressed.join("a.zip")]);
}

#[tokio::test]
async fn a_sorting_folder_that_cant_be_made_keeps_the_download() {
    let server = Server::start(vec![("/src.tar.gz", Reply::ok(content(10)))]).await;
    let folder = Folder::new("sort-blocked");
    std::fs::write(
        folder.0.join("Compressed"),
        "a file, so no folder can have this name",
    )
    .unwrap();
    let (engine, mut events) = folder.engine();
    let mut rules = engine.sorting();
    rules[4].extensions = "tar.gz".into();
    engine.set_sorting(rules).unwrap();

    let id = engine
        .add_sorted(&server.url("/src.tar.gz"), folder.0.clone(), false)
        .unwrap();
    let seen = until(&mut events, |e| matches!(e, Event::Failed { .. })).await;
    assert!(
        matches!(seen.last(), Some(Event::Failed { resumable: true, .. })),
        "{seen:?}"
    );

    std::fs::remove_file(folder.0.join("Compressed")).unwrap();
    engine.resume(id);
    let path = finished_path(&until(&mut events, finished).await).to_path_buf();
    assert_eq!(path, folder.0.join("Compressed").join("src.tar.gz"));
}

#[tokio::test]
async fn a_stopped_download_whose_sorting_folder_was_deleted_starts_again() {
    let body = content(100_000);
    let server = Server::start(vec![(
        "/a.zip",
        Reply::ok(body.clone()).hold_halfway(Arc::default()),
    )])
    .await;
    let folder = Folder::new("sort-deleted");
    let (engine, mut events) = folder.engine();
    let id = engine
        .add_sorted(&server.url("/a.zip"), folder.0.clone(), false)
        .unwrap();
    until(&mut events, |e| matches!(e, Event::Progress { .. })).await;
    engine.pause(id);
    until(&mut events, paused).await;

    std::fs::remove_dir_all(folder.0.join("Compressed")).unwrap();
    server.replace("/a.zip", Reply::ok(body.clone()));
    engine.resume(id);

    let path = finished_path(&until(&mut events, finished).await).to_path_buf();
    assert_eq!(std::fs::read(path).unwrap(), body);
}

#[cfg(windows)]
#[tokio::test]
async fn a_folder_relative_to_a_drive_is_refused() {
    let folder = Folder::new("sort-drive");
    let (engine, _events) = folder.engine();
    let mut rules = engine.sorting();
    rules[0].folder = "C:Music".into();
    assert!(engine.set_sorting(rules).is_err());
}

/// Runs the engine on several links in another process until all have finished, adding any not yet listed.
/// With `STRESS_QUIT_MS` it closes the engine after that long instead, as quitting the app does.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "run by the stress test"]
async fn stress_process() {
    let (Ok(urls), Ok(folder)) = (std::env::var("STRESS_URLS"), std::env::var("CRASH_FOLDER")) else {
        return;
    };
    let folder = Folder(PathBuf::from(folder));
    let (engine, mut events) = folder.engine();
    engine.restore();
    let urls: Vec<String> = urls.split(' ').map(str::to_string).collect();
    let listed = engine.listed(urls.clone());
    // A kill just after the rename drops a finished download from the list, so its file says it is done.
    let dropped =
        |url: &&String| !listed.contains(url) && folder.0.join(url.rsplit('/').next().unwrap()).exists();
    let mut gone = urls.iter().filter(dropped).count();
    for url in urls.iter().filter(|url| !listed.contains(url) && !dropped(url)) {
        engine.add(url, folder.0.clone()).unwrap();
    }
    let quit_after = std::env::var("STRESS_QUIT_MS").ok().map(|ms| ms.parse().unwrap());
    let all_finished = async {
        let mut done = std::collections::HashSet::new();
        while done.len() + gone < urls.len() {
            match events.recv().await.expect("engine stopped") {
                Event::Finished { id, .. } => done.insert(id),
                // The same kill, met by this start.
                Event::Removed { .. } => {
                    gone += 1;
                    continue;
                }
                Event::Failed { id, message, .. } => panic!("download {id} failed: {message}"),
                _ => continue,
            };
        }
    };
    // The parent owns the folder.
    std::mem::forget(folder);
    tokio::select! {
        () = all_finished => {}
        () = tokio::time::sleep(Duration::from_millis(quit_after.unwrap_or(u64::MAX / 2))) => {
            engine.close().await;
            std::process::exit(QUIT);
        }
    }
}

const QUIT: i32 = 3;

/// xorshift, so a failing run can be repeated from its seed.
fn roll(state: &mut u64, below: u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state % below
}

/// Several downloads through kills, quits, restarts and network cuts, together, at random.
/// `ZIPDM_STRESS_RUNS` repeats it; `ZIPDM_STRESS_SEED` repeats one run's choices (not its timing).
#[tokio::test(flavor = "multi_thread")]
async fn kills_quits_and_network_cuts_together_never_corrupt_a_file() {
    let number = |name: &str| std::env::var(name).ok().and_then(|v| v.parse::<u64>().ok());
    let first = number("ZIPDM_STRESS_SEED").unwrap_or_else(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as u64
    });
    for run in 0..number("ZIPDM_STRESS_RUNS").unwrap_or(1) {
        stress(first.wrapping_add(run)).await;
    }
}

async fn stress(seed: u64) {
    println!("ZIPDM_STRESS_SEED={seed}");
    // Spread out, so that neighbouring seeds don't make the same choices.
    let mut random = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let files = [
        ("a.bin", 1_500_000, Parts::Honest),
        ("b.bin", 1_100_007, Parts::Honest),
        ("c.bin", 700_001, Parts::Honest),
        ("d.bin", 120_000, Parts::Untagged),
        ("e.bin", 90_000, Parts::Ignored),
    ];
    // Each file differs, so data landing in the wrong one shows up.
    let body = |i: usize, size: usize| content(size + i).split_off(i);
    let routes: Vec<(String, Reply)> = files
        .iter()
        .enumerate()
        .map(|(i, &(name, size, parts))| {
            let reply = Reply::ok(body(i, size)).parts(parts).very_slowly();
            (format!("/{name}"), reply)
        })
        .collect();
    let server = Server::start(routes.iter().map(|(p, r)| (p.as_str(), r.clone())).collect()).await;
    let urls: Vec<String> = routes.iter().map(|(path, _)| server.url(path)).collect();
    let folder = Folder::new(&format!("stress-{seed}"));

    let (mut kills, mut quits, mut cuts) = (0, 0, 0);
    let mut network_back = None;
    'restarts: for start in 0.. {
        assert!(start < 100, "seed {seed}: never finished");
        // After enough trouble, the last start is left alone to finish.
        let calm = kills + quits >= 12;
        if calm {
            server.come_back();
            network_back = None;
        }
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args(["stress_process", "--exact", "--ignored", "--nocapture"])
            .env("STRESS_URLS", urls.join(" "))
            .env("CRASH_FOLDER", &folder.0)
            .stdout(std::process::Stdio::null());
        if !calm && roll(&mut random, 4) == 0 {
            command.env("STRESS_QUIT_MS", (200 + roll(&mut random, 2_000)).to_string());
        }
        let mut child = command.spawn().unwrap();
        let started = std::time::Instant::now();
        let requests = server.ranges().len();
        // Faults are timed from what the server has seen, as starting a process can take over a second.
        // None before every link has been added and named: a new link that can't connect is let go.
        let mut next_fault = None;
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                if status.code() == Some(QUIT) {
                    quits += 1;
                    continue 'restarts;
                }
                assert!(status.success(), "seed {seed}: {status}");
                break 'restarts;
            }
            let now = std::time::Instant::now();
            if network_back.is_some_and(|at| now >= at) {
                server.come_back();
                network_back = None;
            }
            let under_way = server.ranges().len() > requests && (start > 0 || server.sent() >= 100_000);
            if next_fault.is_none() && under_way {
                next_fault = Some(now + Duration::from_millis(100 + roll(&mut random, 1_500)));
            }
            if calm {
                if started.elapsed() >= Duration::from_secs(120) {
                    let _ = child.kill();
                    panic!("seed {seed}: stuck after {kills} kills, {quits} quits, {cuts} cuts");
                }
            } else if next_fault.is_some_and(|at| now >= at) {
                next_fault = Some(now + Duration::from_millis(100 + roll(&mut random, 1_500)));
                // A network cut can outlast the process, so some restarts happen offline.
                if roll(&mut random, 2) == 0 {
                    server.go_down();
                    network_back = Some(now + Duration::from_millis(100 + roll(&mut random, 2_000)));
                    cuts += 1;
                } else {
                    child.kill().unwrap();
                    child.wait().unwrap();
                    kills += 1;
                    continue 'restarts;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    println!("{kills} kills, {quits} quits, {cuts} network cuts");
    assert!(
        kills + quits >= 3,
        "seed {seed}: too few restarts to mean anything"
    );
    // Some request picked up inside a stream's share, so data was kept and not all fetched again.
    let share_starts: Vec<usize> = files
        .iter()
        .flat_map(|&(_, size, _)| (0..8).map(move |i| size / 8 * i + i.min(size % 8)))
        .collect();
    let resumed = server.ranges().iter().any(|range| {
        let from = range.strip_prefix("bytes=").and_then(|r| r.split_once('-'));
        from.is_some_and(|(from, _)| !share_starts.contains(&from.parse().unwrap()))
    });
    assert!(resumed, "seed {seed}: nothing was ever resumed");
    let names: Vec<&str> = files.iter().map(|f| f.0).collect();
    assert_eq!(folder.names(), names, "seed {seed}");
    for (i, &(name, size, _)) in files.iter().enumerate() {
        let same = std::fs::read(folder.0.join(name)).unwrap() == body(i, size);
        assert!(same, "seed {seed}: {name} differs from the original");
    }
}
