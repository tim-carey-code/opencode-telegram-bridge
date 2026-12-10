//! Everyone but the owner has their own OpenCode (in their container): their sessions, prompts and lookups go only
//! there, the owner's only to the owner's, and a container that is down neither loses their message nor holds up the
//! owner.

use std::sync::atomic::{AtomicBool, Ordering};

use super::*;

const ADMIN: i64 = 777;
const BUDDY_DIR: &str = "/srv/buddy/project";

/// Models both OpenCodes list, and the model endpoint.
async fn mount_models(oc: &MockServer) {
    let models = json!({"data": [
        {"id": "sonnet", "modelID": "sonnet", "providerID": "claude-agent", "name": "Sonnet", "variants": []}
    ]});
    Mock::given(method("GET"))
        .and(path("/api/model"))
        .respond_with(ResponseTemplate::new(200).set_body_json(models))
        .mount(oc)
        .await;
    Mock::given(method("POST"))
        .and(path_regex(r"^/api/session/[^/]+/model$"))
        .respond_with(ResponseTemplate::new(204))
        .mount(oc)
        .await;
}

/// The owner's OpenCode (`oc`) and the admin's own (`goc`), two separate mock servers, each with its own state.
struct Two {
    bridge: Arc<Bridge>,
    tg: MockServer,
    oc: MockServer,
    goc: MockServer,
    fake: Arc<FakeOpenCode>,
    gfake: Arc<FakeOpenCode>,
}

async fn setup_two(db: &std::path::Path, more: &str) -> Two {
    let goc = MockServer::start().await;
    let gfake = Arc::new(FakeOpenCode::default());
    *gfake.project_dir.lock().unwrap() = BUDDY_DIR.into();
    mount_opencode(&goc, &gfake).await;
    mount_models(&goc).await;
    let tg_extra = admin_entry(
        ADMIN,
        BUDDY_DIR,
        &format!("name = \"buddy\"\nproviders = [\"claude-agent\"]\n{more}"),
    )
    .replace("GUEST_OC", &goc.uri());
    let (bridge, tg, oc, fake) = setup_full(db, &format!("allowed_chat_ids = [-100]\n{tg_extra}"), "").await;
    mount_models(&oc).await;
    Two {
        bridge,
        tg,
        oc,
        goc,
        fake,
        gfake,
    }
}

/// Paths and bodies of every request `server` received.
async fn requests(server: &MockServer) -> Vec<(String, String, String)> {
    server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .map(|r| {
            (
                r.method.to_string(),
                r.url.path().to_string(),
                String::from_utf8_lossy(&r.body).into_owned(),
            )
        })
        .collect()
}

#[tokio::test]
async fn each_person_talks_only_to_their_own_opencode() {
    let dir = tempfile::tempdir().unwrap();
    let t = setup_two(&dir.path().join("iso1.sqlite3"), "").await;
    t.bridge.startup_checks().await.unwrap();
    let _worker = {
        let b = t.bridge.clone();
        tokio::spawn(async move { b.work().await })
    };
    t.bridge
        .handle_update(update(1, USER, USER, "private", "owner question"))
        .await
        .unwrap();
    t.bridge
        .handle_update(update(2, ADMIN, ADMIN, "private", "buddy question"))
        .await
        .unwrap();
    until(async || {
        let s = sent_texts(&t.tg).await;
        s.iter().any(|x| x.contains("answer to owner question")) && s.iter().any(|x| x.contains("answer to buddy"))
    })
    .await;

    // The admin's prompt and session are only in their OpenCode, in their namespace, in their own folder.
    let owner_side = requests(&t.oc).await;
    let guest_side = requests(&t.goc).await;
    assert!(
        owner_side
            .iter()
            .all(|(_, p, b)| !p.contains("ses_telegram_u") && !b.contains("buddy question")),
        "the owner's OpenCode saw the admin: {owner_side:?}"
    );
    assert!(
        guest_side
            .iter()
            .all(|(_, p, b)| !p.contains("ses_test") && !b.contains("owner question")),
        "the admin's OpenCode saw the owner: {guest_side:?}"
    );
    let gprompts = t.gfake.prompts.lock().unwrap().clone();
    assert_eq!(gprompts.len(), 1);
    assert!(gprompts[0].0.starts_with("ses_telegram_u777_"), "{gprompts:?}");
    assert!(gprompts[0].2.starts_with("buddy question"));
    let create = guest_side
        .iter()
        .find(|(m, p, _)| m == "POST" && p == "/api/session")
        .map(|(_, _, b)| serde_json::from_str::<Value>(b).unwrap())
        .expect("the admin's session was created in their OpenCode");
    assert_eq!(create["location"]["directory"], BUDDY_DIR);
    assert_eq!(create["metadata"]["telegramUser"], ADMIN);
    let oprompts = t.fake.prompts.lock().unwrap().clone();
    assert_eq!(oprompts.len(), 1);
    assert_eq!(oprompts[0].0, "ses_test");

    // The admin's OpenCode is logged in to with their own password.
    let auth = t.goc.received_requests().await.unwrap()[0]
        .headers
        .get("authorization")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let expected = format!(
        "Basic {}",
        base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            "opencode:guest-password-777"
        )
    );
    assert_eq!(auth, expected);
}

#[tokio::test]
async fn an_admin_session_from_before_their_container_is_never_used() {
    let dir = tempfile::tempdir().unwrap();
    let t = setup_two(&dir.path().join("iso2.sqlite3"), "").await;
    t.bridge.startup_checks().await.unwrap();
    // Their current session is one the bridge made in the owner's OpenCode, before they had a container.
    t.bridge
        .set_current_session_for_test(ADMIN, "ses_telegram_1700000000000");
    t.bridge
        .handle_update(update(3, ADMIN, ADMIN, "private", "hello"))
        .await
        .unwrap();
    let now = t.bridge.current_session_for_test(ADMIN).unwrap();
    assert!(now.starts_with("ses_telegram_u777_"), "{now}");
    assert!(
        requests(&t.oc)
            .await
            .iter()
            .all(|(_, p, _)| !p.contains("ses_telegram_1700000000000")),
        "the old session was looked up in the owner's OpenCode"
    );

    // A prompt queued for a session outside their namespace (an old one) is refused, not run anywhere.
    let store = Store::open(&dir.path().join("iso2.sqlite3")).unwrap();
    store
        .enqueue(9, ADMIN, 90, "old one", "ses_telegram_1700000000000", ADMIN)
        .unwrap();
    let _worker = {
        let b = t.bridge.clone();
        tokio::spawn(async move { b.work().await })
    };
    until(async || {
        sent_texts(&t.tg)
            .await
            .iter()
            .any(|x| x.contains("no longer yours to use"))
    })
    .await;
    assert!(
        t.fake
            .prompts
            .lock()
            .unwrap()
            .iter()
            .all(|(_, _, x)| !x.contains("old one"))
    );
    assert!(
        t.gfake
            .prompts
            .lock()
            .unwrap()
            .iter()
            .all(|(_, _, x)| !x.contains("old one"))
    );
}

#[tokio::test]
async fn sessions_the_admins_opencode_makes_up_are_not_offered() {
    let dir = tempfile::tempdir().unwrap();
    let t = setup_two(&dir.path().join("iso3.sqlite3"), "").await;
    t.bridge.startup_checks().await.unwrap();
    t.bridge
        .handle_update(update(4, ADMIN, ADMIN, "private", "hello"))
        .await
        .unwrap();
    let mine = t.bridge.current_session_for_test(ADMIN).unwrap();
    // Their OpenCode lists the owner's session as theirs, and one outside every namespace.
    let list = json!({"cursor": {}, "data": [
        {"id": mine, "time": {"created": 1, "updated": 3}, "metadata": {"createdBy": "opencode-telegram", "telegramUser": ADMIN}},
        {"id": "ses_test", "time": {"created": 1, "updated": 2}, "metadata": {"createdBy": "opencode-telegram", "telegramUser": ADMIN}},
        {"id": "ses_telegram_uXX_1", "time": {"created": 1, "updated": 1}, "metadata": {"createdBy": "opencode-telegram", "telegramUser": ADMIN}}
    ]});
    Mock::given(method("GET"))
        .and(path("/api/session"))
        .respond_with(ResponseTemplate::new(200).set_body_json(list))
        .mount(&t.goc)
        .await;
    t.bridge
        .handle_update(update(5, ADMIN, ADMIN, "private", "/sessions 2"))
        .await
        .unwrap();
    let reply = sent_texts(&t.tg).await.last().unwrap().clone();
    assert!(reply.starts_with("There is no session"), "{reply}");
    assert_eq!(t.bridge.current_session_for_test(ADMIN).unwrap(), mine);
}

#[tokio::test]
async fn usage_counts_what_an_admins_opencode_reports_as_theirs() {
    let dir = tempfile::tempdir().unwrap();
    let t = setup_two(&dir.path().join("iso4.sqlite3"), "").await;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as f64;
    let mount = async |server: &MockServer, id: &str, claims: i64, cost: f64| {
        let sessions = json!({"cursor": {}, "data": [
            {"id": id, "time": {"created": 1, "updated": now}, "metadata": {"createdBy": "opencode-telegram", "telegramUser": claims}}
        ]});
        Mock::given(method("GET"))
            .and(path("/api/session"))
            .and(wiremock::matchers::query_param("archived", "false"))
            .respond_with(ResponseTemplate::new(200).set_body_json(sessions))
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/session"))
            .and(wiremock::matchers::query_param("archived", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"cursor": {}, "data": []})))
            .mount(server)
            .await;
        let msg = json!({"cursor": {}, "data": [{
            "id": "msg_1", "type": "assistant", "content": [],
            "time": {"created": now},
            "model": {"id": "sonnet", "providerID": "claude-agent"},
            "cost": cost, "tokens": {"input": 2000, "output": 300, "reasoning": 0, "cache": {"read": 10, "write": 0}}
        }]});
        Mock::given(method("GET"))
            .and(path(format!("/api/session/{id}/message")))
            .respond_with(ResponseTemplate::new(200).set_body_json(msg))
            .with_priority(1)
            .mount(server)
            .await;
    };
    mount(&t.oc, "ses_mine", USER, 1.25).await;
    // The admin's OpenCode claims its session is the owner's: it still counts as the admin's.
    mount(&t.goc, "ses_telegram_u777_1", USER, 0.5).await;
    t.bridge
        .handle_update(update(1, USER, USER, "private", "/usage"))
        .await
        .unwrap();
    let owner = sent_texts(&t.tg).await.last().unwrap().clone();
    assert!(
        owner.contains("Today: $1.75") && owner.contains("buddy: $0.50"),
        "{owner}"
    );
    t.bridge
        .handle_update(update(2, ADMIN, ADMIN, "private", "/usage"))
        .await
        .unwrap();
    let admin = sent_texts(&t.tg).await.last().unwrap().clone();
    assert!(
        admin.contains("Today: $0.50") && !admin.contains("1.25") && !admin.contains("buddy"),
        "{admin}"
    );
    // The admin's /usage never asked the owner's OpenCode.
    let asked_owner = requests(&t.oc)
        .await
        .iter()
        .filter(|(_, p, _)| p.starts_with("/api/session"))
        .count();
    t.bridge
        .handle_update(update(3, ADMIN, ADMIN, "private", "/usage"))
        .await
        .unwrap();
    let asked_after = requests(&t.oc)
        .await
        .iter()
        .filter(|(_, p, _)| p.starts_with("/api/session"))
        .count();
    assert_eq!(asked_owner, asked_after);
}

/// A port that forwards to `target` only while `up` is set; otherwise it hangs up on every connection, like a
/// container that is stopped.
async fn switchable(target: &MockServer, up: Arc<AtomicBool>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let to = *target.address();
    tokio::spawn(async move {
        while let Ok((mut inbound, _)) = listener.accept().await {
            if !up.load(Ordering::SeqCst) {
                drop(inbound);
                continue;
            }
            tokio::spawn(async move {
                if let Ok(mut outbound) = tokio::net::TcpStream::connect(to).await {
                    let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
                }
            });
        }
    });
    format!("http://127.0.0.1:{port}")
}

#[tokio::test]
async fn a_stopped_container_keeps_the_message_and_never_holds_up_the_owner() {
    let dir = tempfile::tempdir().unwrap();
    let goc = MockServer::start().await;
    let gfake = Arc::new(FakeOpenCode::default());
    *gfake.project_dir.lock().unwrap() = BUDDY_DIR.into();
    mount_opencode(&goc, &gfake).await;
    mount_models(&goc).await;
    let up = Arc::new(AtomicBool::new(false));
    let url = switchable(&goc, up.clone()).await;
    let tg_extra =
        admin_entry(ADMIN, BUDDY_DIR, "name = \"buddy\"\nproviders = [\"claude-agent\"]").replace("GUEST_OC", &url);
    // One parallel slot: if the admin's stalled prompt took it, the owner's would never run.
    let (bridge, tg, oc, fake) = setup_full(&dir.path().join("iso5.sqlite3"), &tg_extra, "max_parallel = 1").await;
    mount_models(&oc).await;
    bridge.startup_checks().await.unwrap();

    // The container is down: the message is still saved and acknowledged.
    bridge
        .handle_update(update(1, ADMIN, ADMIN, "private", "buddy question"))
        .await
        .unwrap();
    assert_eq!(sent_texts(&tg).await.last().unwrap(), "Queued. Nothing ahead of it.");
    let _worker = {
        let b = bridge.clone();
        tokio::spawn(async move { b.work().await })
    };
    bridge
        .handle_update(update(2, USER, USER, "private", "owner question"))
        .await
        .unwrap();
    until(async || {
        sent_texts(&tg)
            .await
            .iter()
            .any(|x| x.contains("answer to owner question"))
    })
    .await;
    // Both are told once.
    until(async || {
        let s = sent_texts(&tg).await;
        s.iter().any(|x| x.starts_with("Your workspace isn't answering"))
            && s.iter()
                .any(|x| x.contains("buddy's container (otb-777) isn't answering"))
    })
    .await;
    assert!(
        fake.prompts
            .lock()
            .unwrap()
            .iter()
            .all(|(_, _, x)| !x.contains("buddy"))
    );

    // Back up: the saved message runs in their OpenCode.
    up.store(true, Ordering::SeqCst);
    until(async || {
        sent_texts(&tg)
            .await
            .iter()
            .any(|x| x.contains("answer to buddy question"))
    })
    .await;
    let notices = sent_texts(&tg)
        .await
        .iter()
        .filter(|x| x.starts_with("Your workspace isn't answering"))
        .count();
    assert_eq!(notices, 1);
    assert!(gfake.prompts.lock().unwrap()[0].0.starts_with("ses_telegram_u777_"));
}

/// An admin's session from before the upgrade (an owner-namespace ID, in the owner's OpenCode) is still stored as
/// their current one until they write again. Old /mode and /models cards tapped meanwhile must not reach it.
#[tokio::test]
async fn old_buttons_never_reach_the_owners_opencode() {
    const OLD: &str = "ses_telegram_1700000000000";
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("q.sqlite3");
    let t = setup_two(&db, "build = \"edits\"").await;
    t.bridge.startup_checks().await.unwrap();
    t.bridge.set_current_session_for_test(ADMIN, OLD);
    let store = Store::open(&db).unwrap();
    store
        .set(
            "card:777:5000",
            &json!({"user": ADMIN, "kind": "mode_confirm", "session": OLD}).to_string(),
        )
        .unwrap();
    store
        .set(
            "card:777:5001",
            &json!({"user": ADMIN, "kind": "models", "provider": "claude-agent", "items": ["claude-agent/sonnet"]})
                .to_string(),
        )
        .unwrap();
    t.bridge
        .handle_update(tap(9, ADMIN, ADMIN, 5000, "c:o:2"))
        .await
        .unwrap();
    t.bridge
        .handle_update(tap(10, ADMIN, ADMIN, 5001, "c:m:0"))
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let touched: Vec<_> = requests(&t.oc)
        .await
        .into_iter()
        .filter(|(_, p, _)| p.contains(OLD))
        .collect();
    assert!(
        touched.is_empty(),
        "the owner's OpenCode was called for the admin's old session: {touched:?}"
    );
    assert!(
        t.fake
            .sessions
            .lock()
            .unwrap()
            .get(OLD)
            .is_none_or(|(a, _)| a != "build")
    );
}

/// An admin's OpenCode that accepts connections but never answers (hung, or stopped by their own agent) must not
/// hold up the poll loop, which reads everyone's messages, the owner's included.
#[tokio::test]
async fn a_hung_container_never_holds_up_the_poll_loop() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("q.sqlite3");
    let t = setup_two(&db, "").await;
    t.bridge.startup_checks().await.unwrap();
    t.bridge
        .handle_update(update(1, ADMIN, ADMIN, "private", "first"))
        .await
        .unwrap();
    let mine = t.bridge.current_session_for_test(ADMIN).unwrap();
    assert!(mine.starts_with("ses_telegram_u777_"));
    // From now on their OpenCode accepts every request and never answers.
    Mock::given(wiremock::matchers::any())
        .respond_with(ResponseTemplate::new(200).set_delay(std::time::Duration::from_secs(120)))
        .with_priority(1)
        .mount(&t.goc)
        .await;
    let start = std::time::Instant::now();
    t.bridge
        .handle_update(update(2, ADMIN, ADMIN, "private", "second"))
        .await
        .unwrap();
    assert!(
        start.elapsed() < std::time::Duration::from_secs(2),
        "a plain message took {:?}",
        start.elapsed()
    );
    // A reply to one of their answers doesn't ask their OpenCode either.
    Store::open(&db)
        .unwrap()
        .record_replies(ADMIN, &[4242], &mine, ADMIN)
        .unwrap();
    let start = std::time::Instant::now();
    t.bridge
        .handle_update(reply_update(3, ADMIN, ADMIN, "private", "more", 4242))
        .await
        .unwrap();
    assert!(
        start.elapsed() < std::time::Duration::from_secs(2),
        "a reply took {:?}",
        start.elapsed()
    );
    // "start over" has to ask it, but gives up after a few seconds, not thirty, and still saves the session ID.
    let start = std::time::Instant::now();
    t.bridge
        .handle_update(update(4, ADMIN, ADMIN, "private", "start over"))
        .await
        .unwrap();
    assert!(
        start.elapsed() < std::time::Duration::from_secs(crate::opencode::GUEST_SHORT.as_secs() + 3),
        "start over took {:?}",
        start.elapsed()
    );
    let waiting = Store::open(&db).unwrap().pending().unwrap();
    assert_eq!(
        waiting.iter().filter(|p| p.user_id == Some(ADMIN)).count(),
        3,
        "every message is kept"
    );
}

/// An admin's OpenCode answering with a redirect can't send the bridge (on the host, outside the container) to
/// another local address.
#[tokio::test]
async fn an_admins_opencode_cannot_redirect_the_bridge() {
    let evil = MockServer::start().await;
    let elsewhere = MockServer::start().await;
    Mock::given(wiremock::matchers::any())
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": {"id": "x", "title": "loot"}})))
        .mount(&elsewhere)
        .await;
    Mock::given(wiremock::matchers::any())
        .respond_with(ResponseTemplate::new(307).insert_header("location", format!("{}/internal", elsewhere.uri())))
        .mount(&evil)
        .await;
    let c = crate::opencode::Client::for_guest(&crate::config::GuestOpenCode {
        url: evil.uri(),
        password: crate::config::Secret::new("pw"),
        container: "opencode-guest-x".into(),
    })
    .unwrap();
    assert!(c.get_session("ses_telegram_u7_1").await.is_err());
    assert!(c.prompt("ses_telegram_u7_1", "msg_1", "body text", &[]).await.is_err());
    assert!(elsewhere.received_requests().await.unwrap().is_empty());
}

/// A reply to an answer from a project the admin no longer has (the owner changed their folder) is refused by the
/// worker, which asks their OpenCode where that session lives, instead of running there.
#[tokio::test]
async fn a_reply_into_an_old_project_is_refused_by_the_worker() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("q.sqlite3");
    let t = setup_two(&db, "").await;
    t.bridge.startup_checks().await.unwrap();
    let old = "ses_telegram_u777_1";
    t.gfake
        .sessions
        .lock()
        .unwrap()
        .insert(old.into(), ("plan".into(), json!([])));
    // Every session in their OpenCode now says it lives in another folder.
    *t.gfake.project_dir.lock().unwrap() = "/srv/buddy/old".into();
    Store::open(&db)
        .unwrap()
        .record_replies(ADMIN, &[4243], old, ADMIN)
        .unwrap();
    t.bridge
        .handle_update(reply_update(1, ADMIN, ADMIN, "private", "go on", 4243))
        .await
        .unwrap();
    let w = t.bridge.clone();
    let worker = tokio::spawn(async move { w.work().await });
    until(async || sent_texts(&t.tg).await.iter().any(|b| b.contains("no longer work in"))).await;
    worker.abort();
    assert!(
        !requests(&t.goc)
            .await
            .iter()
            .any(|(m, p, _)| m == "POST" && p.ends_with("/prompt")),
        "the prompt ran in the old project's session"
    );
}

/// A message that replies to the bot's message `to`.
fn reply_update(update_id: i64, from: i64, chat: i64, kind: &str, text: &str, to: i64) -> Update {
    serde_json::from_value(json!({
        "update_id": update_id,
        "message": {"message_id": update_id * 10, "from": {"id": from, "is_bot": false}, "chat": {"id": chat, "type": kind},
            "date": 0, "text": text,
            "reply_to_message": {"message_id": to, "from": {"id": 1, "is_bot": true}}}
    }))
    .unwrap()
}
