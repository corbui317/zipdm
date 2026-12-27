mod server;

use server::{Reply, Server};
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
    let (engine, mut events) = Engine::new();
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
            total: Some(50_000)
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

#[cfg(windows)]
#[tokio::test]
async fn a_finished_file_is_marked_as_from_the_internet() {
    let server = Server::start(vec![("/setup.exe", Reply::ok(content(10)))]).await;
    let folder = Folder::new("marked");

    let events = download(&server.url("/setup.exe"), &folder.0).await;

    let mut mark = finished_path(&events).as_os_str().to_owned();
    mark.push(":Zone.Identifier");
    assert_eq!(
        std::fs::read_to_string(mark).unwrap(),
        "[ZoneTransfer]\r\nZoneId=3\r\n"
    );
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
