//! Photos and files sent to the bot: intake, albums, refusals, submission and retries.

use super::*;

const GROUP: i64 = -1001234;
/// A JPEG header: APP0, then a frame header for 640×480.
const JPEG: &[u8] = &[
    0xff, 0xd8, 0xff, 0xe0, 0x00, 0x04, b'J', b'F', 0xff, 0xc0, 0x00, 0x11, 0x08, 0x01, 0xe0, 0x02, 0x80,
];
const ELF: &[u8] = b"\x7fELF\x02\x01\x01\0\0\0";

/// getFile and the file download, from a table of file IDs to bytes. Counts downloads.
struct Files(Vec<(&'static str, Vec<u8>)>, Arc<std::sync::atomic::AtomicUsize>);
impl Respond for Files {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        if req.url.path().ends_with("/getFile") {
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            let id = body["file_id"].as_str().unwrap();
            return match self.0.iter().find(|(f, _)| *f == id) {
                Some((f, data)) => ResponseTemplate::new(200).set_body_json(
                    json!({"ok": true, "result": {"file_id": f, "file_size": data.len(), "file_path": format!("documents/{f}.bin")}}),
                ),
                None => ResponseTemplate::new(400)
                    .set_body_json(json!({"ok": false, "error_code": 400, "description": "Bad Request: invalid file_id"})),
            };
        }
        self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let name = req.url.path().rsplit('/').next().unwrap().trim_end_matches(".bin");
        let (_, data) = self.0.iter().find(|(f, _)| *f == name).unwrap();
        ResponseTemplate::new(200).set_body_bytes(data.clone())
    }
}

async fn media_setup(
    dir: &std::path::Path,
    files: Vec<(&'static str, Vec<u8>)>,
) -> (
    Arc<Bridge>,
    MockServer,
    MockServer,
    Arc<FakeOpenCode>,
    Arc<std::sync::atomic::AtomicUsize>,
) {
    let (bridge, tg, oc, fake) = setup_full(&dir.join("q.sqlite3"), "allowed_chat_ids = [-1001234]", "").await;
    let downloads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    Mock::given(path_regex(r"^/(bot123:test-token/getFile|file/bot123:test-token/.*)$"))
        .respond_with(Files(files, downloads.clone()))
        .mount(&tg)
        .await;
    bridge.startup_checks().await.unwrap();
    (bridge, tg, oc, fake, downloads)
}

/// A message update with extra fields (photo, document, caption, media_group_id, …).
fn media_update(update_id: i64, from: i64, chat: i64, kind: &str, extra: Value) -> Update {
    let mut msg = json!({"message_id": update_id * 10, "from": {"id": from, "is_bot": false}, "chat": {"id": chat, "type": kind}, "date": 0});
    for (k, v) in extra.as_object().unwrap() {
        msg[k] = v.clone();
    }
    serde_json::from_value(json!({"update_id": update_id, "message": msg})).unwrap()
}

fn photo(id: &str) -> Value {
    json!([{"file_id": format!("{id}_small"), "width": 90, "height": 90, "file_size": 10},
           {"file_id": id, "width": 800, "height": 600, "file_size": 10}])
}

fn doc(id: &str, name: &str, size: usize) -> Value {
    json!({"file_id": id, "file_name": name, "mime_type": "text/plain", "file_size": size})
}

/// The bodies of OpenCode prompt submissions.
async fn prompt_bodies(oc: &MockServer) -> Vec<Value> {
    oc.received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.method.as_str() == "POST" && r.url.path().ends_with("/prompt"))
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect()
}

fn worker(bridge: &Arc<Bridge>) -> tokio::task::JoinHandle<anyhow::Result<()>> {
    let b = bridge.clone();
    tokio::spawn(async move { b.work().await })
}

#[tokio::test]
async fn a_photo_with_a_caption_is_sent_inline_once() {
    let dir = tempfile::tempdir().unwrap();
    let (bridge, tg, oc, fake, downloads) = media_setup(dir.path(), vec![("p1", JPEG.to_vec())]).await;

    let up = media_update(
        1,
        USER,
        USER,
        "private",
        json!({"photo": photo("p1"), "caption": "what is this?"}),
    );
    bridge.handle_update(up.clone()).await.unwrap();
    assert!(
        sent_texts(&tg).await.is_empty(),
        "no acknowledgement before the files are stored"
    );
    bridge.flush_media(false).await.unwrap();
    assert_eq!(
        sent_texts(&tg).await,
        ["Queued with 1 file. Nothing ahead of it.\n📁 p · 📝 plan · 🧵 a new session"]
    );

    // Telegram delivers the update again (say, after a crash before the offset was saved): nothing new.
    bridge.handle_update(up).await.unwrap();
    bridge.flush_media(true).await.unwrap();
    assert_eq!(sent_texts(&tg).await.len(), 1);
    assert_eq!(bridge.pending_count_for_test(), 1);

    let w = worker(&bridge);
    until(async || sent_texts(&tg).await.len() == 2).await;
    assert_eq!(
        sent_texts(&tg).await[1],
        "📁 p · 📝 plan · 🧵 a new session\n\nanswer to what is this?"
    );
    let bodies = prompt_bodies(&oc).await;
    assert_eq!(bodies.len(), 1);
    let files = bodies[0]["files"].as_array().unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0]["name"], "telegram-1.jpg");
    assert_eq!(
        files[0]["uri"],
        format!(
            "data:image/jpeg;base64,{}",
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, JPEG)
        )
    );
    assert_eq!(
        downloads.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the large size, fetched once"
    );
    assert_eq!(fake.prompts.lock().unwrap().len(), 1);

    // /retry sends the same files again, under a new message ID.
    bridge
        .handle_update(update(2, USER, USER, "private", "/retry"))
        .await
        .unwrap();
    until(async || prompt_bodies(&oc).await.len() == 2).await;
    let again = &prompt_bodies(&oc).await[1];
    assert_eq!(again["files"], bodies[0]["files"]);
    assert_ne!(again["id"], bodies[0]["id"]);
    w.abort();
}

#[tokio::test]
async fn a_group_album_with_the_mention_on_one_part_becomes_one_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let files = vec![
        ("a1", JPEG.to_vec()),
        ("a2", b"%PDF-1.7\n%\xe2\xe3\xcf\xd3\n".to_vec()),
        ("a3", b"fn main() {}\n".to_vec()),
    ];
    let (bridge, tg, oc, _fake, _) = media_setup(dir.path(), files).await;
    let album = |id, extra: Value| {
        let mut e = json!({"media_group_id": "777"});
        for (k, v) in extra.as_object().unwrap() {
            e[k] = v.clone();
        }
        media_update(id, USER, GROUP, "supergroup", e)
    };
    bridge
        .handle_update(album(1, json!({"photo": photo("a1")})))
        .await
        .unwrap();
    bridge
        .handle_update(album(
            2,
            json!({"document": doc("a2", "spec.pdf", 20), "caption": "@example_bot compare these"}),
        ))
        .await
        .unwrap();
    bridge
        .handle_update(album(3, json!({"document": doc("a3", "main.rs", 13)})))
        .await
        .unwrap();
    // The album waits for more parts.
    bridge.flush_media(false).await.unwrap();
    assert!(sent_texts(&tg).await.is_empty());
    bridge.flush_media(true).await.unwrap();
    assert_eq!(
        sent_texts(&tg).await,
        ["Queued with 3 files. Nothing ahead of it.\n📁 p · 📝 plan · 🧵 a new session"]
    );

    let w = worker(&bridge);
    until(async || prompt_bodies(&oc).await.len() == 1).await;
    let body = &prompt_bodies(&oc).await[0];
    assert_eq!(body["text"], "compare these", "the mention is removed");
    let names: Vec<_> = body["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["telegram-1.jpg", "spec.pdf", "main.rs"]);
    let uris: Vec<_> = body["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["uri"].as_str().unwrap()[..30].to_string())
        .collect();
    assert!(uris[1].starts_with("data:application/pdf;base64,"));
    assert!(uris[2].starts_with("data:text/plain;base64,"));
    w.abort();
}

#[tokio::test]
async fn files_from_others_or_not_meant_for_the_bot_are_never_downloaded() {
    let dir = tempfile::tempdir().unwrap();
    let (bridge, tg, _oc, _fake, downloads) = media_setup(dir.path(), vec![("x", JPEG.to_vec())]).await;
    // A stranger in private, another member in the group, the owner in an unknown group.
    bridge
        .handle_update(media_update(1, 999, 999, "private", json!({"photo": photo("x")})))
        .await
        .unwrap();
    bridge
        .handle_update(media_update(
            2,
            999,
            GROUP,
            "supergroup",
            json!({"photo": photo("x"), "caption": "@example_bot hi", "media_group_id": "1"}),
        ))
        .await
        .unwrap();
    bridge
        .handle_update(media_update(
            3,
            USER,
            -555,
            "group",
            json!({"photo": photo("x"), "caption": "@example_bot hi"}),
        ))
        .await
        .unwrap();
    // The owner's group album without a mention: ordinary chatter.
    bridge
        .handle_update(media_update(
            4,
            USER,
            GROUP,
            "supergroup",
            json!({"photo": photo("x"), "media_group_id": "2"}),
        ))
        .await
        .unwrap();
    bridge
        .handle_update(media_update(5, USER, GROUP, "supergroup", json!({"photo": photo("x")})))
        .await
        .unwrap();
    bridge.flush_media(true).await.unwrap();
    assert!(sent_texts(&tg).await.is_empty());
    assert_eq!(downloads.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(bridge.pending_count_for_test(), 0);
}

#[tokio::test]
async fn refused_files_are_explained_and_nothing_is_queued() {
    let dir = tempfile::tempdir().unwrap();
    let files = vec![("ok", b"notes\n".to_vec()), ("elf", ELF.to_vec())];
    let (bridge, tg, _oc, _fake, downloads) = media_setup(dir.path(), files).await;

    // A program named like a text file, in an album with a good file: the whole message is refused.
    bridge
        .handle_update(media_update(
            1,
            USER,
            USER,
            "private",
            json!({"document": doc("ok", "a.txt", 6), "media_group_id": "9"}),
        ))
        .await
        .unwrap();
    bridge
        .handle_update(media_update(
            2,
            USER,
            USER,
            "private",
            json!({"document": doc("elf", "../notes.txt", 10), "media_group_id": "9"}),
        ))
        .await
        .unwrap();
    bridge.flush_media(true).await.unwrap();
    let texts = sent_texts(&tg).await;
    assert_eq!(texts.len(), 1);
    assert!(
        texts[0].starts_with("Nothing was queued. notes.txt: it isn't one of the accepted types"),
        "{}",
        texts[0]
    );

    // Too large by Telegram's own size: refused without downloading.
    let before = downloads.load(std::sync::atomic::Ordering::SeqCst);
    bridge
        .handle_update(media_update(
            3,
            USER,
            USER,
            "private",
            json!({"document": doc("big", "big.pdf", 30_000_000)}),
        ))
        .await
        .unwrap();
    bridge.flush_media(true).await.unwrap();
    assert!(sent_texts(&tg).await[1].contains("big.pdf: it is larger than 10 MB"));
    assert_eq!(downloads.load(std::sync::atomic::Ordering::SeqCst), before);

    // Voice messages and commands other than /ask with a file.
    bridge
        .handle_update(media_update(
            4,
            USER,
            USER,
            "private",
            json!({"voice": {"file_id": "v"}}),
        ))
        .await
        .unwrap();
    bridge
        .handle_update(media_update(
            5,
            USER,
            USER,
            "private",
            json!({"document": doc("ok", "a.txt", 6), "caption": "/status"}),
        ))
        .await
        .unwrap();
    bridge.flush_media(true).await.unwrap();
    let texts = sent_texts(&tg).await;
    assert!(texts[2].starts_with("I can't take voice messages."), "{}", texts[2]);
    assert!(
        texts[3].starts_with("Files go with a plain caption or /ask"),
        "{}",
        texts[3]
    );
    assert_eq!(bridge.pending_count_for_test(), 0);
}

#[tokio::test]
async fn files_survive_a_restart_before_their_prompt_is_built() {
    let dir = tempfile::tempdir().unwrap();
    let (bridge, tg, _oc, _fake, _) = media_setup(dir.path(), vec![("p", JPEG.to_vec())]).await;
    bridge
        .handle_update(media_update(
            1,
            USER,
            USER,
            "private",
            json!({"photo": photo("p"), "media_group_id": "5"}),
        ))
        .await
        .unwrap();
    drop(bridge);
    // The update was acknowledged to Telegram, but its reference is in the database.
    let (bridge2, tg2, _oc2, _fake2, _) = media_setup(dir.path(), vec![("p", JPEG.to_vec())]).await;
    bridge2.flush_media(true).await.unwrap();
    assert!(sent_texts(&tg).await.is_empty());
    assert_eq!(
        sent_texts(&tg2).await,
        ["Queued with 1 file. Nothing ahead of it.\n📁 p · 📝 plan · 🧵 a new session"]
    );
}

fn album_part(id: i64, chat: i64, kind: &str, group: &str, extra: Value) -> Update {
    let mut e = json!({"media_group_id": group});
    for (k, v) in extra.as_object().unwrap() {
        e[k] = v.clone();
    }
    media_update(id, USER, chat, kind, e)
}

#[tokio::test]
async fn one_unusable_album_part_refuses_the_whole_album() {
    let dir = tempfile::tempdir().unwrap();
    let (bridge, tg, _oc, _fake, downloads) =
        media_setup(dir.path(), vec![("p1", JPEG.to_vec()), ("p2", JPEG.to_vec())]).await;
    // A photo with the caption and a video without one.
    bridge
        .handle_update(album_part(
            1,
            USER,
            "private",
            "a",
            json!({"photo": photo("p1"), "caption": "look"}),
        ))
        .await
        .unwrap();
    bridge
        .handle_update(album_part(2, USER, "private", "a", json!({"video": {"file_id": "v"}})))
        .await
        .unwrap();
    // A command as the caption of one part.
    bridge
        .handle_update(album_part(3, USER, "private", "b", json!({"photo": photo("p1")})))
        .await
        .unwrap();
    bridge
        .handle_update(album_part(
            4,
            USER,
            "private",
            "b",
            json!({"photo": photo("p2"), "caption": "/stop"}),
        ))
        .await
        .unwrap();
    bridge.flush_media(true).await.unwrap();
    let texts = sent_texts(&tg).await;
    assert_eq!(texts.len(), 2, "{texts:?}");
    assert!(
        texts[0].starts_with("Nothing was queued. Part 2: I can't take videos."),
        "{}",
        texts[0]
    );
    assert!(
        texts[1].starts_with("Nothing was queued. Part 2: Files go with a plain caption or /ask"),
        "{}",
        texts[1]
    );
    assert_eq!(bridge.pending_count_for_test(), 0);
    assert_eq!(
        downloads.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "nothing downloaded"
    );
}

#[tokio::test]
async fn late_album_parts_are_never_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let files = vec![("p1", JPEG.to_vec()), ("p2", JPEG.to_vec()), ("p3", JPEG.to_vec())];
    let (bridge, tg, _oc, _fake, _) = media_setup(dir.path(), files).await;

    // Private: a part arriving after its album was built becomes its own prompt.
    bridge
        .handle_update(album_part(
            1,
            USER,
            "private",
            "a",
            json!({"photo": photo("p1"), "caption": "two"}),
        ))
        .await
        .unwrap();
    bridge
        .handle_update(album_part(2, USER, "private", "a", json!({"photo": photo("p2")})))
        .await
        .unwrap();
    bridge.flush_media(true).await.unwrap();
    bridge
        .handle_update(album_part(3, USER, "private", "a", json!({"photo": photo("p3")})))
        .await
        .unwrap();
    bridge.flush_media(true).await.unwrap();
    assert_eq!(
        sent_texts(&tg).await,
        [
            "Queued with 2 files. Nothing ahead of it.\n📁 p · 📝 plan · 🧵 a new session",
            "Queued with 1 file. 1 prompt ahead of it.\n📁 p · 📝 plan · 🧵 a new session"
        ]
    );

    // Group: parts without the mention wait for the one with it, even when it comes after a flush.
    bridge
        .handle_update(album_part(10, GROUP, "supergroup", "g", json!({"photo": photo("p1")})))
        .await
        .unwrap();
    bridge
        .handle_update(album_part(11, GROUP, "supergroup", "g", json!({"photo": photo("p2")})))
        .await
        .unwrap();
    bridge.flush_media(true).await.unwrap();
    assert_eq!(sent_texts(&tg).await.len(), 2, "waiting for a part meant for the bot");
    bridge
        .handle_update(album_part(
            12,
            GROUP,
            "supergroup",
            "g",
            json!({"photo": photo("p3"), "caption": "@example_bot all three"}),
        ))
        .await
        .unwrap();
    bridge.flush_media(true).await.unwrap();
    assert_eq!(
        sent_texts(&tg).await[2],
        "Queued with 3 files. 2 prompts ahead of it.\n📁 p · 📝 plan · 🧵 a new session"
    );
    // And a late part without the mention, after that album was built, still belongs to the bot.
    bridge
        .handle_update(album_part(13, GROUP, "supergroup", "g", json!({"photo": photo("p1")})))
        .await
        .unwrap();
    bridge.flush_media(true).await.unwrap();
    assert_eq!(
        sent_texts(&tg).await[3],
        "Queued with 1 file. 3 prompts ahead of it.\n📁 p · 📝 plan · 🧵 a new session"
    );
    assert_eq!(bridge.pending_count_for_test(), 4);
}

#[tokio::test]
async fn downloads_stop_at_the_message_limit() {
    let dir = tempfile::tempdir().unwrap();
    let pdf = |n: usize| {
        let mut d = b"%PDF-1.7\n".to_vec();
        d.resize(n, b' ');
        d
    };
    let nine = 9 * 1024 * 1024;
    let files = vec![("d1", pdf(nine)), ("d2", pdf(nine)), ("d3", pdf(nine))];
    let (bridge, tg, _oc, _fake, _) = media_setup(dir.path(), files).await;
    // Telegram reports no sizes here, so only the download itself can stop at the limit.
    for (i, id) in ["d1", "d2", "d3"].iter().enumerate() {
        let doc = json!({"file_id": id, "file_name": format!("{id}.pdf")});
        bridge
            .handle_update(album_part(i as i64 + 1, USER, "private", "x", json!({"document": doc})))
            .await
            .unwrap();
    }
    bridge.flush_media(true).await.unwrap();
    let texts = sent_texts(&tg).await;
    assert!(
        texts[0].starts_with("Nothing was queued. d3.pdf: together with the files before it, it is larger than 20 MB."),
        "{}",
        texts[0]
    );
    assert_eq!(bridge.pending_count_for_test(), 0);
}
