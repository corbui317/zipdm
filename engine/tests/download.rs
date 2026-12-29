mod server;

use server::{Parts, Reply, Server};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::Notify;
use zipdm_engine::{Engine, Event};

/// A fresh folder per test, removed when the test ends.
struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Folder {
        let path = std::env::temp_dir().join(format!("zipdm-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Folder(path)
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
        let _ = std::fs::remove_dir_all(&self.0);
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
    let (engine, events) = Engine::new();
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
            total: Some(50_000)
        }
    );
    let last = events.iter().rev().find(|e| matches!(e, Event::Progress { .. }));
    assert_eq!(
        last,
        Some(&Event::Progress {
            id: 1,
            downloaded: 50_000,
            total: Some(50_000),
            speed: last_speed(&events)
        })
    );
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
    let (engine, mut events) = Engine::new();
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
async fn a_dropped_connection_fails_and_leaves_nothing_behind() {
    for reply in [
        Reply::ok(content(100_000)).cut_after(40_000),
        Reply::ok(content(100_000)).unknown_size().cut_after(40_000),
    ] {
        let server = Server::start(vec![("/big.iso", reply)]).await;
        let folder = Folder::new("cut");

        let events = download(&server.url("/big.iso"), &folder.0).await;

        assert_eq!(
            failure(&events),
            "The connection was lost before the file was complete."
        );
        assert_eq!(folder.names(), Vec::<String>::new());
    }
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
    let (engine, _events) = Engine::new();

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
        let (engine, events) = Engine::new();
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
async fn a_stream_that_drops_fails_the_download_and_leaves_nothing_behind() {
    let reply = Reply::ok(content(100_000)).parts(Parts::Honest).cut_after(5_000);
    let server = Server::start(vec![("/a.bin", reply)]).await;
    let folder = Folder::new("stream-cut");

    let events = download(&server.url("/a.bin"), &folder.0).await;

    assert_eq!(
        failure(&events),
        "The connection was lost before the file was complete."
    );
    assert_eq!(folder.names(), Vec::<String>::new());
}

#[tokio::test]
async fn speed_is_reported_and_falls_to_zero_when_the_download_stalls() {
    let release = Arc::new(Notify::new());
    let reply = Reply::ok(content(100_000)).hold_halfway(release.clone());
    let server = Server::start(vec![("/a.bin", reply)]).await;
    let folder = Folder::new("speed");
    let (engine, mut events) = Engine::new();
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
    let (engine, mut events) = Engine::new();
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
