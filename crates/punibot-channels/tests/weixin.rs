//! WeChat (iLink) driver against a fake iLink + CDN server and a fake
//! OpenAI server: QR sign-in end to end (refresh, verification code), long
//! polling, replies with the context token, pairing, chatroom rule, media
//! both ways (AES-128-ECB), and session expiry.

use base64::Engine;
use punibot_channels::weixin::crypto;
use punibot_core::channels::{self, ChannelState, LoginStep};
use punibot_core::config::{Config, ProviderConfig};
use punibot_core::db::DbStore;
use punibot_core::state::AppState;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

type Log = Arc<Mutex<Vec<Value>>>;

struct Request {
    method: String,
    path: String,
    headers: String,
    body: Vec<u8>,
}

async fn read_request(sock: &mut TcpStream) -> Option<Request> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 8192];
    loop {
        let n = sock.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..pos]).to_string();
            let len = head
                .lines()
                .find_map(|l| l.to_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0)))
                .unwrap_or(0);
            while buf.len() < pos + 4 + len {
                let n = sock.read(&mut tmp).await.ok()?;
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
            }
            let mut first = head.lines().next().unwrap_or("").split(' ');
            let method = first.next().unwrap_or("").to_string();
            let path = first.next().unwrap_or("").to_string();
            let end = (pos + 4 + len).min(buf.len());
            return Some(Request { method, path, headers: head.to_lowercase(), body: buf[pos + 4..end].to_vec() });
        }
    }
}

async fn respond(sock: &mut TcpStream, ctype: &str, extra: &str, body: &[u8]) {
    let head = format!("HTTP/1.1 200 OK\r\ncontent-type: {ctype}\r\ncontent-length: {}\r\n{extra}connection: close\r\n\r\n", body.len());
    let _ = sock.write_all(head.as_bytes()).await;
    let _ = sock.write_all(body).await;
    let _ = sock.shutdown().await;
}

async fn fake_llm(answer: &'static str, log: Log) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let log = log.clone();
            tokio::spawn(async move {
                let Some(req) = read_request(&mut sock).await else { return };
                log.lock().unwrap().push(serde_json::from_slice(&req.body).unwrap_or(Value::Null));
                let mut sse = String::new();
                for c in [json!({"choices": [{"delta": {"content": answer}}]}), json!({"choices": [{"delta": {}, "finish_reason": "stop"}]})] {
                    sse.push_str(&format!("data: {c}\n\n"));
                }
                sse.push_str("data: [DONE]\n\n");
                respond(&mut sock, "text/event-stream", "", sse.as_bytes()).await;
            });
        }
    });
    format!("http://{addr}/v1")
}

fn query(path: &str, key: &str) -> Option<String> {
    let q = path.split_once('?')?.1;
    q.split('&').find_map(|kv| kv.split_once('=').filter(|(k, _)| *k == key).map(|(_, v)| urlencoding::decode(v).unwrap().into_owned()))
}

struct Fake {
    log: Log,
    uploads: Arc<Mutex<Vec<Vec<u8>>>>,
    updates: mpsc::UnboundedSender<Value>,
    port: u16,
}

/// The fake iLink API and CDN on one port.
async fn fake_ilink(image: Vec<u8>, image_key: [u8; 16]) -> Fake {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let log: Log = Arc::default();
    let uploads: Arc<Mutex<Vec<Vec<u8>>>> = Arc::default();
    let (tx, rx) = mpsc::unbounded_channel::<Value>();
    let rx = Arc::new(tokio::sync::Mutex::new(rx));
    let qr_count = Arc::new(AtomicUsize::new(0));
    let status_count = Arc::new(AtomicUsize::new(0));
    let (l, u) = (log.clone(), uploads.clone());
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let (log, uploads, rx, image) = (l.clone(), u.clone(), rx.clone(), image.clone());
            let (qr_count, status_count) = (qr_count.clone(), status_count.clone());
            tokio::spawn(async move {
                let Some(req) = read_request(&mut sock).await else { return };
                let endpoint = req.path.split('?').next().unwrap_or("").to_string();
                let body: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
                let auth = req.headers.lines().find_map(|l| l.strip_prefix("authorization:")).unwrap_or("").trim().to_string();
                log.lock().unwrap().push(json!({ "endpoint": endpoint, "path": req.path, "auth": auth, "body": body, "method": req.method }));
                let reply = match endpoint.as_str() {
                    "/ilink/bot/get_bot_qrcode" => {
                        let n = qr_count.fetch_add(1, Ordering::SeqCst) + 1;
                        json!({ "qrcode": format!("qr{n}"), "qrcode_img_content": format!("https://qr.example/{n}") })
                    }
                    "/ilink/bot/get_qrcode_status" => {
                        let qr = query(&req.path, "qrcode").unwrap_or_default();
                        let code = query(&req.path, "verify_code");
                        let status = match (qr.as_str(), code.as_deref()) {
                            ("qr1", _) => "expired",
                            (_, Some("42")) => "confirmed",
                            (_, Some(_)) => "need_verifycode",
                            _ => match status_count.fetch_add(1, Ordering::SeqCst) {
                                0 => "wait",
                                1 => "scaned",
                                _ => "need_verifycode",
                            },
                        };
                        json!({ "status": status, "bot_token": "tok-new", "ilink_user_id": "bot@im.bot", "baseurl": "" })
                    }
                    "/ilink/bot/getupdates" => {
                        let next = tokio::time::timeout(Duration::from_millis(300), async { rx.lock().await.recv().await }).await.ok().flatten();
                        next.unwrap_or_else(|| json!({ "ret": 0, "msgs": [], "get_updates_buf": "buf-1" }))
                    }
                    "/ilink/bot/getconfig" => json!({ "ret": 0, "typing_ticket": "ticket-1" }),
                    "/ilink/bot/getuploadurl" if body["rawsize"] == 7 => json!({ "ret": 1, "errmsg": "not allowed" }),
                    "/ilink/bot/getuploadurl" => json!({ "ret": 0, "upload_param": "up-1" }),
                    "/upload" => {
                        uploads.lock().unwrap().push(req.body.clone());
                        respond(&mut sock, "application/octet-stream", "x-encrypted-param: dl-1\r\n", b"").await;
                        return;
                    }
                    "/download" => {
                        // (Whoever is the first to ask for this one waits in vain.)
                        let first = calls(&log.lock().unwrap(), "/download").len() == 1;
                        if first && req.path.ends_with("=slow") {
                            tokio::time::sleep(Duration::from_secs(60)).await;
                        }
                        let enc = crypto::aes_ecb_encrypt(&image, &image_key);
                        respond(&mut sock, "application/octet-stream", "", &enc).await;
                        return;
                    }
                    _ => json!({ "ret": 0 }),
                };
                respond(&mut sock, "application/json", "", reply.to_string().as_bytes()).await;
            });
        }
    });
    Fake { log, uploads, updates: tx, port }
}

async fn wait_for<T: Clone + std::fmt::Debug>(log: &Arc<Mutex<Vec<T>>>, what: &str, pred: impl Fn(&[T]) -> bool) -> Vec<T> {
    for _ in 0..400 {
        let l = log.lock().unwrap().clone();
        if pred(&l) {
            return l;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("timed out waiting for {what}; log: {:#?}", log.lock().unwrap());
}

async fn wait_step(state: &Arc<AppState>, what: &str, pred: impl Fn(&LoginStep) -> bool) -> LoginStep {
    for _ in 0..400 {
        if let Some(step) = state.channels.login_step("weixin") {
            if pred(&step) {
                return step;
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("timed out waiting for {what}; step: {:?}", state.channels.login_step("weixin"));
}

fn calls(log: &[Value], endpoint: &str) -> Vec<Value> {
    log.iter().filter(|r| r["endpoint"] == endpoint).cloned().collect()
}

fn texts_to(log: &[Value], user: &str) -> Vec<String> {
    calls(log, "/ilink/bot/sendmessage")
        .iter()
        .filter(|r| r["body"]["msg"]["to_user_id"] == user)
        .filter_map(|r| r["body"]["msg"]["item_list"][0]["text_item"]["text"].as_str().map(str::to_string))
        .collect()
}

fn update(from: &str, ctx: &str, id: u64, items: Value) -> Value {
    json!({ "ret": 0, "get_updates_buf": format!("buf-{id}"), "msgs": [{
        "message_id": id, "from_user_id": from, "message_type": 1, "context_token": ctx, "item_list": items,
    }]})
}

/// The data folder is one for the whole program: the tests take turns.
static HOME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// PUNI is closed while it loads a file somebody has sent. What it had not read by
/// then comes again at the next start, and what it had is not answered twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_was_not_read_yet_comes_again() {
    let _turn = HOME.lock().await;
    let root = std::env::temp_dir().join(format!("punibot-weixin-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(root.join("workspace")).unwrap();
    std::env::set_var("PUNIBOT_HOME", root.join("home"));
    let fake = fake_ilink(b"a file".to_vec(), [7; 16]).await;
    let base = format!("http://127.0.0.1:{}", fake.port);
    let mut cfg = Config::default();
    cfg.agents.defaults.workspace = root.join("workspace").to_string_lossy().to_string();
    cfg.agents.defaults.model = "fake-model".into();
    cfg.agents.defaults.provider = "custom".into();
    cfg.providers.insert("custom".into(), ProviderConfig { api_base: Some(fake_llm("**done**", Log::default()).await), api_key: Some("k".into()), ..Default::default() });
    let dir = root.join("wx");
    let section = json!({ "enabled": true, "token": "t", "baseUrl": base, "cdnBaseUrl": base, "allowFrom": ["alice@im.wechat"], "stateDir": dir.to_string_lossy() });
    cfg.channels.insert("weixin".into(), section);
    let state = AppState::new(cfg.clone(), DbStore::open(&root.join("s.sqlite3")).unwrap());
    channels::register_driver(Arc::new(punibot_channels::weixin::Factory));
    let saved = || -> Value { serde_json::from_str(&std::fs::read_to_string(dir.join("account.json")).unwrap()).unwrap() };

    let text = |t: &str| json!([{ "type": 1, "text_item": { "text": t } }]);
    let file = json!([{ "type": 4, "file_item": { "file_name": "big.zip", "aeskey": crypto::hex(&[7; 16]), "media": { "encrypt_query_param": "slow" } } }]);
    let msgs: Vec<Value> = (1..).zip([text("hello"), file, text("and a question")]).map(|(id, items)| update("alice@im.wechat", "ctx-a", id, items)["msgs"][0].clone()).collect();
    let batch = json!({ "ret": 0, "get_updates_buf": "behind", "msgs": msgs });
    fake.updates.send(batch.clone()).unwrap();
    state.channels.sync_channel(&state, &cfg, "weixin").await;
    wait_for(&fake.log, "the download and an answer", |l| !calls(l, "/download").is_empty() && !texts_to(l, "alice@im.wechat").is_empty()).await;
    state.channels.stop_all().await;
    wait_for(&fake.log, "the end", |l| !calls(l, "/ilink/bot/msg/notifystop").is_empty()).await;
    assert_eq!((&saved()["get_updates_buf"], &saved()["handled"]), (&json!(""), &json!(["1"])));

    // WeChat gives out again what lies behind the place it is asked for.
    fake.updates.send(batch).unwrap();
    state.channels.sync_channel(&state, &cfg, "weixin").await;
    let places = |l: &[Value]| calls(l, "/ilink/bot/getupdates").iter().map(|r| r["body"]["get_updates_buf"].clone()).collect::<Vec<_>>();
    let log = wait_for(&fake.log, "all of it to be read", |l| places(l).contains(&json!("behind"))).await;
    assert_eq!(places(&log)[..3], ["", "", "behind"]);
    assert!(saved().get("handled").is_none(), "nothing lies behind the new place");
    let key = "weixin:alice@im.wechat";
    for _ in 0..400 {
        if !punibot_core::sessions::is_running(&state, key).await {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let said: Vec<String> = state.db.lock().unwrap().get_messages(key).unwrap().into_iter().filter(|m| m.role == "user").map(|m| m.content).collect();
    let said = said.join("\n");
    for words in ["hello", "[file: big.zip]", "and a question"] {
        assert_eq!(said.matches(words).count(), 1, "{words}: {said}");
    }
    state.channels.stop_all().await;
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn weixin_end_to_end() {
    let _turn = HOME.lock().await;
    let root = std::env::temp_dir().join(format!("punibot-weixin-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(root.join("workspace")).unwrap();
    let home = root.join("home");
    std::env::set_var("PUNIBOT_HOME", &home);
    let image: Vec<u8> = (0..300u32).map(|i| (i * 7 % 251) as u8).collect();
    let image_key: [u8; 16] = std::array::from_fn(|i| (i * 3 + 1) as u8);
    let fake = fake_ilink(image.clone(), image_key).await;
    let base = format!("http://127.0.0.1:{}", fake.port);
    let llm_log: Log = Arc::default();

    let mut cfg = Config::default();
    cfg.agents.defaults.workspace = root.join("workspace").to_string_lossy().to_string();
    cfg.agents.defaults.model = "fake-model".into();
    cfg.agents.defaults.provider = "custom".into();
    cfg.providers
        .insert("custom".into(), ProviderConfig { api_base: Some(fake_llm("**done**", llm_log.clone()).await), api_key: Some("k".into()), ..Default::default() });
    let section = json!({ "enabled": true, "baseUrl": base, "cdnBaseUrl": base, "allowFrom": ["alice@im.wechat", "carol@im.wechat"] });
    cfg.channels.insert("weixin".into(), section.clone());
    let state = AppState::new(cfg.clone(), DbStore::open(&root.join("s.sqlite3")).unwrap());
    channels::register_driver(Arc::new(punibot_channels::weixin::Factory));

    // Not signed in yet.
    let ctx = channels::ChannelContext::new(state.clone(), "weixin", section.as_object().unwrap().clone(), &cfg);
    assert!(channels::ChannelFactory::verify(&punibot_channels::weixin::Factory, &ctx).await.is_err());

    // QR sign-in: the first code expires and is refreshed, the scan asks
    // for the verification number, a wrong one is asked again.
    state.channels.start_login(&state, "weixin", section.as_object().unwrap().clone()).unwrap();
    let qr = wait_step(&state, "refreshed QR", |s| matches!(s, LoginStep::Qr { data, .. } if data == "https://qr.example/2")).await;
    assert!(matches!(qr, LoginStep::Qr { hint, .. } if hint.contains("expired")));
    let ask = wait_step(&state, "verify code prompt", |s| matches!(s, LoginStep::AskCode(_))).await;
    assert!(matches!(&ask, LoginStep::AskCode(p) if p.contains("number shown in WeChat")), "{ask:?}");
    state.channels.login_answer("weixin", "41");
    wait_step(&state, "second prompt", |s| matches!(s, LoginStep::AskCode(p) if p.contains("did not match"))).await;
    state.channels.login_answer("weixin", "42");
    let done = wait_step(&state, "done", |s| matches!(s, LoginStep::Done(_) | LoginStep::Failed(_))).await;
    assert_eq!(done, LoginStep::Done("WeChat is connected (bot@im.bot).".into()));
    let log = fake.log.lock().unwrap().clone();
    assert_eq!(calls(&log, "/ilink/bot/get_bot_qrcode").len(), 2);
    assert!(calls(&log, "/ilink/bot/get_qrcode_status").iter().any(|r| query(r["path"].as_str().unwrap(), "verify_code").as_deref() == Some("42")));
    assert_eq!(state.config.read().await.channels["weixin"]["token"], "tok-new");
    let saved: Value = serde_json::from_str(&std::fs::read_to_string(home.join("weixin").join("account.json")).unwrap()).unwrap();
    assert_eq!(saved["token"], "tok-new");

    // The login restarted the channel with the new token.
    for _ in 0..200 {
        if state.channels.status("weixin").await.state == ChannelState::Running {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(state.channels.status("weixin").await.state, ChannelState::Running);
    let log = wait_for(&fake.log, "polling", |l| !calls(l, "/ilink/bot/getupdates").is_empty()).await;
    let poll = &calls(&log, "/ilink/bot/getupdates")[0];
    assert_eq!(poll["auth"], "bearer tok-new");
    assert_eq!(poll["body"]["base_info"]["channel_version"], "2.4.6");
    assert!(!calls(&log, "/ilink/bot/msg/notifystart").is_empty());

    // An allowed user gets the answer with their context token, and the
    // typing indicator is shown and cleared.
    fake.updates.send(update("alice@im.wechat", "ctx-a", 1, json!([{ "type": 1, "text_item": { "text": "hello" } }]))).unwrap();
    let log = wait_for(&fake.log, "answer", |l| !texts_to(l, "alice@im.wechat").is_empty()).await;
    assert_eq!(texts_to(&log, "alice@im.wechat"), vec!["**done**".to_string()]);
    let sent = calls(&log, "/ilink/bot/sendmessage").into_iter().find(|r| r["body"]["msg"]["to_user_id"] == "alice@im.wechat").unwrap();
    assert_eq!(sent["body"]["msg"]["context_token"], "ctx-a");
    assert_eq!(sent["body"]["msg"]["message_type"], 2);
    assert!(sent["body"]["msg"]["client_id"].as_str().unwrap().starts_with("punibot-"));
    let log = wait_for(&fake.log, "typing cleared", |l| calls(l, "/ilink/bot/sendtyping").iter().any(|r| r["body"]["status"] == 2)).await;
    assert!(calls(&log, "/ilink/bot/sendtyping").iter().any(|r| r["body"]["status"] == 1 && r["body"]["typing_ticket"] == "ticket-1"));
    let prompt = llm_log.lock().unwrap()[0]["messages"].to_string();
    assert!(prompt.contains("hello"), "{prompt}");

    // An unknown user gets a pairing code (with their context token), no turn.
    let llm_calls = llm_log.lock().unwrap().len();
    fake.updates.send(update("bob@im.wechat", "ctx-b", 2, json!([{ "type": 1, "text_item": { "text": "hi" } }]))).unwrap();
    let log = wait_for(&fake.log, "pairing reply", |l| !texts_to(l, "bob@im.wechat").is_empty()).await;
    assert!(texts_to(&log, "bob@im.wechat")[0].contains("pairing code"));
    let pairing = calls(&log, "/ilink/bot/sendmessage").into_iter().find(|r| r["body"]["msg"]["to_user_id"] == "bob@im.wechat").unwrap();
    assert_eq!(pairing["body"]["msg"]["context_token"], "ctx-b");

    // A chatroom that is not allowed is ignored silently.
    fake.updates.send(update("123@chatroom", "ctx-g", 3, json!([{ "type": 1, "text_item": { "text": "hey all" } }]))).unwrap();
    // Duplicate delivery of message 1 is ignored too.
    fake.updates.send(update("alice@im.wechat", "ctx-a", 1, json!([{ "type": 1, "text_item": { "text": "hello" } }]))).unwrap();
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert!(texts_to(&fake.log.lock().unwrap(), "123@chatroom").is_empty());
    assert_eq!(llm_log.lock().unwrap().len(), llm_calls);

    // Inbound image: downloaded from the CDN and decrypted.
    let img = json!([{ "type": 2, "image_item": { "aeskey": crypto::hex(&image_key), "media": { "encrypt_query_param": "img-1" } } }]);
    fake.updates.send(update("alice@im.wechat", "ctx-a2", 4, img)).unwrap();
    wait_for(&llm_log, "image turn", |l| l.len() > llm_calls).await;
    let dl = calls(&fake.log.lock().unwrap(), "/download");
    assert_eq!(query(dl[0]["path"].as_str().unwrap(), "encrypted_query_param").as_deref(), Some("img-1"));
    let saved: Vec<Vec<u8>> = std::fs::read_dir(home.join("media").join("weixin")).unwrap().filter_map(|e| std::fs::read(e.ok()?.path()).ok()).collect();
    assert!(saved.contains(&image), "decrypted image not saved");

    // (Its answer is on its way: what is sent next has to come behind it.)
    wait_for(&fake.log, "answer to the image", |l| texts_to(l, "alice@im.wechat").len() > 1).await;

    // Outbound media through the message tool: getuploadurl, encrypted CDN
    // upload, then an image item and the text.
    let file = root.join("pic.png");
    let data: Vec<u8> = (0..1000u32).map(|i| (i % 256) as u8).collect();
    std::fs::write(&file, &data).unwrap();
    channels::send_outbound(&state, "weixin", "alice@im.wechat", "here", &[file], &[]).await.unwrap();
    let log = fake.log.lock().unwrap().clone();
    let up = &calls(&log, "/ilink/bot/getuploadurl")[0]["body"];
    assert_eq!((up["rawsize"].as_u64(), up["filesize"].as_u64(), up["media_type"].as_i64()), (Some(1000), Some(1008), Some(1)));
    assert_eq!(up["rawfilemd5"], crypto::md5_hex(&data));
    let key = crypto::key_from_hex(up["aeskey"].as_str().unwrap()).unwrap();
    let uploaded = fake.uploads.lock().unwrap()[0].clone();
    assert_eq!(crypto::aes_ecb_decrypt(&uploaded, &key).unwrap(), data);
    let media_msg = calls(&log, "/ilink/bot/sendmessage").into_iter().find(|r| r["body"]["msg"]["item_list"][0]["type"] == 2).unwrap();
    let item = &media_msg["body"]["msg"]["item_list"][0]["image_item"];
    assert_eq!(item["media"]["encrypt_query_param"], "dl-1");
    let b64_key = base64::engine::general_purpose::STANDARD.encode(crypto::hex(&key));
    assert_eq!(item["media"]["aes_key"], b64_key);
    assert_eq!(crypto::parse_aes_key(&b64_key).unwrap(), key);
    assert_eq!(texts_to(&log, "alice@im.wechat").last().unwrap(), "here");

    // Files that cannot go: the words are there, once, and whoever sent them
    // hears what is missing. The chat says nothing of it.
    let refused = root.join("refused.pdf");
    std::fs::write(&refused, "refused").unwrap();
    let files = [refused, root.join("gone.pdf")];
    let e = channels::send_outbound(&state, "weixin", "alice@im.wechat", "the report", &files, &[]).await.unwrap_err();
    assert!(e.starts_with("The message went out, but without refused.pdf (WeChat error 1: not allowed), gone.pdf (cannot be read"), "{e}");
    let texts = texts_to(&fake.log.lock().unwrap(), "alice@im.wechat");
    assert_eq!(texts[texts.len() - 2..], ["here", "the report"]);
    let e = channels::send_outbound(&state, "weixin", "alice@im.wechat", "", &files[1..], &[]).await.unwrap_err();
    assert!(e.starts_with("Nothing was sent: gone.pdf ("), "{e}");
    assert_eq!(texts_to(&fake.log.lock().unwrap(), "alice@im.wechat").len(), texts.len());

    // A message that has to wait for the user goes out when nobody listens any
    // more: then the chat says which file is missing.
    let e = channels::send_outbound(&state, "weixin", "carol@im.wechat", "for later", &files[1..], &[]).await.unwrap_err();
    assert!(e.contains("kept and sent then"), "{e}");
    fake.updates.send(update("carol@im.wechat", "ctx-c", 5, json!([{ "type": 1, "text_item": { "text": "hi" } }]))).unwrap();
    let log = wait_for(&fake.log, "what was kept", |l| texts_to(l, "carol@im.wechat").len() >= 3).await;
    assert_eq!(texts_to(&log, "carol@im.wechat"), ["[Failed to send: gone.pdf]", "for later", "**done**"]);

    // A command is one as well when it answers a message.
    let stop = json!([{ "type": 1, "text_item": { "text": "/stop" }, "ref_msg": { "title": "Alice", "message_item": { "type": 1, "text_item": { "text": "hello" } } } }]);
    fake.updates.send(update("alice@im.wechat", "ctx-a3", 6, stop)).unwrap();
    let log = wait_for(&fake.log, "the reply to /stop", |l| texts_to(l, "alice@im.wechat").len() > texts.len()).await;
    assert_ne!(texts_to(&log, "alice@im.wechat").last().unwrap(), "**done**");

    // The token stops working: the channel fails and asks for a new sign-in.
    fake.updates.send(json!({ "ret": -14, "errmsg": "session timeout" })).unwrap();
    let mut st = state.channels.status("weixin").await;
    for _ in 0..200 {
        if st.state == ChannelState::Failed {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
        st = state.channels.status("weixin").await;
    }
    assert_eq!(st.state, ChannelState::Failed, "{st:?}");
    assert!(st.error.unwrap_or_default().contains("Sign in again"));

    state.channels.stop_all().await;
    let _ = std::fs::remove_dir_all(root);
}
