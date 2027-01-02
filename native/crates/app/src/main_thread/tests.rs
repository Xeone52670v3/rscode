use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use exthost::extension_management::{Job, UserExtensions, WindowExtensions};
use exthost::frame::{Frame, FrameReader, FrameType, encode_frame};
use exthost::proposed_api::ProposedApi;
use exthost::rpc::{self, Arg, Message, Reply};
use exthost::session::Session;
use exthost::{ExtensionHost, Inbox, SilentPeer, Waker, proxy_id};
use futures::channel::mpsc::{UnboundedSender, unbounded};
use serde_json::json;

use super::{WorkbenchMainThread, WorkbenchOutbox, normalize_document_uri};
use crate::host_sync::HostSync;

fn main_thread(waker: Waker, requests: UnboundedSender<super::HostRequest>, outbox: Arc<Mutex<WorkbenchOutbox>>) -> WorkbenchMainThread {
    let extensions = WindowExtensions { builtins: Vec::new(), user: UserExtensions::new(std::env::temp_dir(), "1.151.0"), running: Vec::new(), proposed_api: ProposedApi::unbuilt() };
    WorkbenchMainThread { requests, outbox, content_providers: Default::default(), extensions, waker, installer: None }
}

fn next_request(peer: &mut SilentPeer, reader: &mut FrameReader, expected: &str) -> (u32, Vec<Arg>) {
    let mut chunk = [0; 1024];
    loop {
        if let Some(frame) = reader.next_frame().unwrap() {
            if frame.kind == FrameType::Regular && let Message::Request { req, method, args, .. } = rpc::decode(&frame.data).unwrap() {
                assert_eq!(method, expected);
                return (req, args);
            }
            continue;
        }
        let read = peer.read(&mut chunk).expect("the session sends a request");
        assert!(read > 0, "the session ended before {expected}");
        reader.push(&chunk[..read]);
    }
}

fn send_message(peer: &mut SilentPeer, id: u32, message: Message) {
    let mut bytes = Vec::new();
    encode_frame(&Frame { kind: FrameType::Regular, id, ack: 0, data: rpc::encode(&message) }, &mut bytes);
    peer.write_all(&bytes).unwrap();
}

/// An eager extension waits for a job before `$startExtensionHost` can answer. Only the installer wakes the session
/// after the flush that serves `$onWillActivateExtension` queues the job.
#[test]
fn an_extension_job_finishes_while_the_session_waits_for_startup() {
    use exthost::session::CallResult;

    let inbox = Inbox::default();
    let (sender, messages) = std::sync::mpsc::channel();
    let handler = main_thread(inbox.waker(), unbounded().0, WorkbenchOutbox::new(messages, unbounded().0));
    let (host, mut peer) = ExtensionHost::silent(inbox);
    let mut session = Session::new(host);
    session.main_thread = Some(Box::new(handler));
    let startup = std::thread::spawn(move || {
        session.request("ExtHostExtensionService", "$startExtensionHost", Vec::new(), Some(Duration::from_secs(5)))
    });

    peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let (start, _) = next_request(&mut peer, &mut FrameReader::default(), "$startExtensionHost");
    let receipt = HostSync::new(sender).run_extensions(Job::Delta(Vec::new(), Vec::new()));
    send_message(&mut peer, 1, Message::Request {
        req: 7, rpc_id: proxy_id("MainThreadExtensionService"), method: "$onWillActivateExtension".into(),
        args: vec![Arg::Json(json!({ "value": "example.eager" }))], cancellable: false,
    });
    let running = futures::executor::block_on(receipt).expect("the job finishes before startup").unwrap();
    assert!(running.is_empty());
    send_message(&mut peer, 2, Message::ReplyOk { req: start, value: Reply::Empty });
    assert!(matches!(startup.join().unwrap().unwrap(), CallResult::Ok(Reply::Empty)));
}

/// A nested delta may consume the peer close. The startup request must see the same close
/// immediately, even though its own receive channel still has a live installer.
#[test]
fn a_disconnect_during_a_delta_ends_the_startup_wait() {
    let inbox = Inbox::default();
    let (sender, messages) = std::sync::mpsc::channel();
    let handler = main_thread(inbox.waker(), unbounded().0, WorkbenchOutbox::new(messages, unbounded().0));
    let (host, mut peer) = ExtensionHost::silent(inbox);
    let mut session = Session::new(host);
    session.main_thread = Some(Box::new(handler));
    let extension = exthost::scan::ScannedExtension {
        id: "example.test".into(), location: std::env::temp_dir(), description: json!({ "identifier": { "value": "example.test" } }).into(),
    };
    let receipt = HostSync::new(sender).run_extensions(Job::Delta(vec![extension], Vec::new()));
    session.flush_main_thread();
    let startup = std::thread::spawn(move || {
        session.request("ExtHostExtensionService", "$startExtensionHost", Vec::new(), Some(Duration::from_secs(5)))
    });
    let mut reader = FrameReader::default();
    peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    next_request(&mut peer, &mut reader, "$startExtensionHost");
    next_request(&mut peer, &mut reader, "$deltaExtensions");
    drop(peer);
    let error = startup.join().unwrap().expect_err("the host disconnected");
    assert!(error.to_string().contains("extension host exited"), "{error}");
    assert!(futures::executor::block_on(receipt).unwrap().is_err());
}

/// abstractExtensionService.ts `_handleDeltaExtensions` finishes each delta before starting the next. A workbench
/// message queued during the first host call must still go out when that call takes its wake.
#[test]
fn extension_jobs_apply_in_order_and_flush_messages_queued_during_a_delta() {
    check_queued_deltas(false);
}

/// An activation announced before the first delta answers rules out removal by the next delta.
#[test]
fn activation_during_the_first_delta_prevents_a_queued_uninstall() {
    check_queued_deltas(true);
}

fn check_queued_deltas(activate: bool) {
    let inbox = Inbox::default();
    let (sender, messages) = std::sync::mpsc::channel();
    let jobs = HostSync::new(sender.clone());
    let workbench = HostSync::new(exthost::WakingSender::new(sender, inbox.waker()));
    let handler = main_thread(inbox.waker(), unbounded().0, WorkbenchOutbox::new(messages, unbounded().0));
    let (host, mut peer) = ExtensionHost::silent(inbox);
    let mut session = Session::new(host);
    session.main_thread = Some(Box::new(handler));
    let extension = exthost::scan::ScannedExtension {
        id: "example.test".into(), location: std::env::temp_dir(), description: json!({ "identifier": { "value": "example.test" } }).into(),
    };
    let mut added = jobs.run_extensions(Job::Delta(vec![extension], Vec::new()));
    let mut removed = jobs.run_extensions(Job::Delta(Vec::new(), vec!["example.test".into()]));
    session.flush_main_thread();
    assert_eq!(session.idle_timeout(), Duration::MAX, "the installer wakes the session");
    // Both results are ready before the session applies either one.
    for _ in 0..2 {
        assert!(matches!(session.host.recv_timeout(Duration::from_secs(5)), Some(exthost::Incoming::Wake)));
    }
    let flush = std::thread::spawn(move || session.flush_main_thread());
    peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut reader = FrameReader::default();
    let (add, args) = next_request(&mut peer, &mut reader, "$deltaExtensions");
    assert!(matches!(args.as_slice(), [Arg::Json(delta)] if delta["toAdd"][0]["identifier"]["value"] == "example.test"));
    assert!(added.try_recv().unwrap().is_none());
    workbench.send("ExtHostExtensionService", "$test_latency", vec![json!(7)]);
    if activate {
        send_message(&mut peer, 1, Message::Request {
            req: 7, rpc_id: proxy_id("MainThreadExtensionService"), method: "$onWillActivateExtension".into(),
            args: vec![Arg::Json(json!({ "value": "Example.Test" }))], cancellable: false,
        });
        send_message(&mut peer, 2, Message::ReplyOk { req: add, value: Reply::Empty });
        next_request(&mut peer, &mut reader, "$test_latency");
        flush.join().unwrap();
        for mut receipt in [added, removed] {
            let running = receipt.try_recv().unwrap().expect("both jobs finished").unwrap();
            assert_eq!(running[0].id, "example.test");
        }
        return;
    }
    send_message(&mut peer, 1, Message::ReplyOk { req: add, value: Reply::Empty });
    let (remove, args) = next_request(&mut peer, &mut reader, "$deltaExtensions");
    assert!(matches!(args.as_slice(), [Arg::Json(delta)] if delta["toRemove"][0]["value"] == "example.test"));
    let running = added.try_recv().unwrap().expect("the first job was answered before the next delta").unwrap();
    assert_eq!(running[0].id, "example.test");
    assert!(removed.try_recv().unwrap().is_none());
    send_message(&mut peer, 2, Message::ReplyOk { req: remove, value: Reply::Empty });
    next_request(&mut peer, &mut reader, "$test_latency");
    flush.join().unwrap();
    assert!(removed.try_recv().unwrap().expect("the second job was answered").unwrap().is_empty());
}

/// mainThreadLanguageFeatures.ts `$resolvePasteFileData`: the bytes of the data transfer's file, read on the session
/// thread once the workbench named the file.
#[test]
fn resolve_paste_file_data_answers_the_files_bytes() {
    let file = std::env::temp_dir().join(format!("resolve-paste-file-data-{}", std::process::id()));
    std::fs::write(&file, b"pasted bytes").unwrap();
    let inbox = Inbox::default();
    let waker = inbox.waker();
    let (host, mut peer) = ExtensionHost::silent(inbox);
    let mut session = Session::new(host);
    let (forward, mut forwarded) = futures::channel::mpsc::unbounded();
    session.forward(crate::main_thread_commands::path, move |request| drop(forward.unbounded_send(request.method)), std::sync::mpsc::channel().1);
    let (requests, mut asked) = futures::channel::mpsc::unbounded();
    session.main_thread = Some(Box::new(main_thread(waker, requests, WorkbenchOutbox::new(std::sync::mpsc::channel().1, unbounded().0))));

    let args = vec![Arg::Json(json!(7)), Arg::Json(json!(1)), Arg::Json(json!("file-id"))];
    let request = Message::Request { req: 1, rpc_id: proxy_id("MainThreadLanguageFeatures"), method: "$resolvePasteFileData".into(), args, cancellable: false };
    let mut bytes = Vec::new();
    encode_frame(&Frame { kind: FrameType::Regular, id: 1, ack: 0, data: rpc::encode(&request) }, &mut bytes);
    peer.write_all(&bytes).unwrap();
    std::thread::spawn(move || drop(session.pump(Duration::from_secs(5))));

    let deadline = Instant::now() + Duration::from_secs(5);
    let asked = loop {
        if let Ok(request) = asked.try_recv() {
            break request;
        }
        assert!(Instant::now() < deadline, "the session thread never asked the workbench; forwarded: {:?}", forwarded.try_recv());
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(asked.method, "$resolvePasteFileData");
    asked.reply.send(Ok(json!(file.to_str().unwrap()))).unwrap();

    peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut reader = FrameReader::default();
    let mut chunk = vec![0; 64 * 1024];
    let reply = loop {
        if let Some(frame) = reader.next_frame().unwrap() {
            match rpc::decode(&frame.data) {
                Ok(Message::ReplyOk { value, .. }) if frame.kind == FrameType::Regular => break Ok(value),
                Ok(Message::ReplyErr { error, .. }) if frame.kind == FrameType::Regular => break Err(error),
                _ => continue,
            }
        }
        let read = peer.read(&mut chunk).expect("the session answers");
        reader.push(&chunk[..read]);
    };
    std::fs::remove_file(&file).unwrap();
    assert_eq!(reply, Ok(Reply::Buffer(b"pasted bytes".to_vec())));
}

/// mainThreadWorkspace.ts `_onDidChangeWorkspace`: a folder change reaches the session's search folders.
#[test]
fn workspace_folders_sent_by_the_workbench_become_the_sessions_search_folders() {
    let root = std::env::temp_dir();
    let settings = std::sync::Arc::new(std::sync::Mutex::new(config::service::Settings::load(config::registry::Registry::with_extensions(&[]), root.join("User"), None)));
    let inbox = Inbox::default();
    let waker = inbox.waker();
    let (host, _peer) = ExtensionHost::silent(inbox);
    let mut session = Session::new(host);
    session.workspace = Some(exthost::main_thread_workspace::MainThreadWorkspace::new(Vec::new(), settings, std::path::Path::new("/app"), waker.clone()));
    let (sender, messages) = std::sync::mpsc::channel();
    let mut main_thread = main_thread(waker, unbounded().0, WorkbenchOutbox::new(messages, unbounded().0));

    crate::host_sync::HostSync::new(sender).send_workspace_data(&config::workspace::Workspace::folder(root.clone()));
    exthost::main_thread::MainThread::flush(&mut main_thread, &mut session);
    assert_eq!(session.workspace.as_ref().unwrap().file_folders(), [root]);
}

/// mainThreadCommands.ts registers the handler before commandService.ts looks it up
/// after activation. Hold the window queue until both wire messages have arrived.
#[test]
fn command_activation_waits_for_the_forwarded_registration() {
    ordered_command_reply(
        "ExtHostExtensionService", "$activateByEvent", vec![json!("onCommand:example.typescript.answer"), json!(0)],
        "$registerCommand", vec![Arg::Json(json!("example.typescript.answer"))],
    );
}

/// A callback can start Copy and return without awaiting its result. Its menu key must
/// still be live when the workbench processes the earlier Copy request.
#[test]
fn a_webview_menu_reply_waits_for_the_forwarded_copy() {
    let context = json!({ "webview": "preview" });
    ordered_command_reply(
        "ExtHostCommands", "$executeContributedCommand", vec![json!({ "id": "port.item", "webviewMenu": "invocation" }), context.clone()],
        "$executeCommand", vec![Arg::Json(json!("editor.action.clipboardCopyAction")), Arg::Json(json!([context])), Arg::Json(json!(true)), Arg::Json(json!("invocation"))],
    );
}

fn ordered_command_reply(proxy: &'static str, method: &'static str, args: Vec<serde_json::Value>, forwarded: &str, forwarded_args: Vec<Arg>) {
    use super::HostEvent;

    let inbox = Inbox::default();
    let waker = inbox.waker();
    let (host, mut peer) = ExtensionHost::silent(inbox);
    let mut session = Session::new(host);
    let (events, mut queue) = unbounded();
    let forward = events.clone();
    session.forward(crate::main_thread_commands::path, move |request| drop(forward.unbounded_send(HostEvent::Request(request))), std::sync::mpsc::channel().1);
    let (sender, messages) = std::sync::mpsc::channel();
    session.main_thread = Some(Box::new(main_thread(waker, unbounded().0, WorkbenchOutbox::new(messages, events))));
    let expected_menu = args.first().and_then(|id| id["webviewMenu"].as_str()).map(str::to_owned);
    let mut completion = HostSync::new(sender).call(proxy, method, args);
    session.flush_main_thread();
    let request = Message::Request {
        req: 2,
        rpc_id: proxy_id("MainThreadCommands"),
        method: forwarded.into(),
        args: forwarded_args,
        cancellable: false,
    };
    let mut bytes = Vec::new();
    for (id, message) in [(1, request), (2, Message::ReplyOk { req: 1, value: Reply::Empty })] {
        encode_frame(&Frame { kind: FrameType::Regular, id, ack: 0, data: rpc::encode(&message) }, &mut bytes);
    }
    peer.write_all(&bytes).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut received = Vec::new();
    while received.len() < 2 {
        assert!(Instant::now() < deadline);
        session.pump(Duration::from_millis(50)).unwrap();
        session.flush_main_thread();
        assert_eq!(completion.try_recv().unwrap(), None, "completion overtook {forwarded}");
        while let Ok(event) = queue.try_recv() {
            received.push(event);
        }
    }
    let mut received = received.into_iter();
    let Some(HostEvent::Request(request)) = received.next() else { panic!("expected {forwarded} first") };
    assert_eq!(request.method, forwarded);
    let Some(HostEvent::CommandReply { reply, result, webview_menu }) = received.next() else { panic!("expected command reply") };
    assert_eq!(webview_menu, expected_menu);
    reply.send(result).unwrap();
    assert_eq!(completion.try_recv().unwrap(), Some(Ok(json!(null))));
}

/// mainThreadDocuments.ts `$trySaveDocument` is async: while a save waits, the host's other requests are answered,
/// forwarded ones and another save included. A formatter that awaits one could not finish otherwise, nor the save that
/// waits for it.
#[test]
fn a_waiting_save_holds_back_no_other_request() {
    let inbox = Inbox::default();
    let waker = inbox.waker();
    let (host, mut peer) = ExtensionHost::silent(inbox);
    let mut session = Session::new(host);
    let settings = std::sync::Arc::new(std::sync::Mutex::new(config::service::Settings::load(config::registry::Registry::with_extensions(&[]), std::env::temp_dir().join("User"), None)));
    session.files = Some(exthost::main_thread_files::MainThreadFiles::new(&Default::default(), &[], settings, Inbox::default().waker(), std::sync::Arc::new(|_| {})));
    let (answers, replies) = std::sync::mpsc::channel();
    session.forward(crate::main_thread_commands::path, move |request| drop(answers.send((request.req, Ok(json!(request.method))))), replies);
    let (requests, mut asked) = futures::channel::mpsc::unbounded::<super::HostRequest>();
    session.main_thread = Some(Box::new(main_thread(waker, requests, WorkbenchOutbox::new(std::sync::mpsc::channel().1, unbounded().0))));
    let mut bytes = Vec::new();
    for (id, proxy, method, path) in [
        (1, "MainThreadDocuments", "$trySaveDocument", "/a.txt"),
        (2, "MainThreadDocuments", "$tryOpenDocument", "/config.json"),
        (3, "MainThreadMessageService", "$showMessage", ""),
        (4, "MainThreadDocuments", "$trySaveDocument", "/b.txt"),
    ] {
        let args = vec![Arg::Json(json!({ "scheme": "file", "path": path }))];
        let request = Message::Request { req: id, rpc_id: proxy_id(proxy), method: method.into(), args, cancellable: false };
        encode_frame(&Frame { kind: FrameType::Regular, id, ack: 0, data: rpc::encode(&request) }, &mut bytes);
    }
    peer.write_all(&bytes).unwrap();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stopped = stop.clone();
    // As `extension_host_start.rs` runs it.
    let session = std::thread::spawn(move || {
        while !stopped.load(std::sync::atomic::Ordering::Relaxed) {
            session.flush_main_thread();
            session.pump(session.idle_timeout().min(Duration::from_millis(50))).unwrap();
        }
    });

    let mut next = |method: &str| {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match asked.try_recv() {
                Ok(request) if request.method == "isDirty" => request.reply.send(Ok(json!(false))).unwrap(),
                Ok(request) => {
                    assert_eq!(request.method, method);
                    break request;
                }
                Err(_) => {
                    assert!(Instant::now() < deadline, "the session never asked for {method}");
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        }
    };
    peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut reader = FrameReader::default();
    let mut host = peer.try_clone().unwrap();
    let provide = std::cell::Cell::new(None);
    let mut answered = |count: usize| {
        let (mut chunk, mut replies) = (vec![0; 64 * 1024], Vec::new());
        while replies.len() < count {
            match reader.next_frame().unwrap() {
                Some(frame) => {
                    if frame.kind != FrameType::Regular {
                        continue;
                    }
                    match rpc::decode(&frame.data) {
                        Ok(Message::ReplyOk { req, value: Reply::Json(value) }) => replies.push((req, value)),
                        Ok(Message::Request { req, method, .. }) if method == "$provideTextDocumentContent" => provide.set(Some(req)),
                        _ => {}
                    }
                }
                None => {
                    let read = peer.read(&mut chunk).expect("the session answers");
                    reader.push(&chunk[..read]);
                }
            }
        }
        replies.sort_by_key(|(req, _)| *req);
        replies
    };
    let first = next("$trySaveDocument");
    next("$tryOpenDocument").reply.send(Ok(json!("opened"))).unwrap();
    let second = next("$trySaveDocument");
    assert_eq!(answered(2), [(2, json!("opened")), (3, json!("$showMessage"))]);
    first.reply.send(Ok(json!(true))).unwrap();
    assert_eq!(answered(1), [(1, json!(true))], "the second save still waits");
    second.reply.send(Ok(json!(false))).unwrap();
    assert_eq!(answered(1), [(4, json!(false))]);

    // A content provider that awaits a save before it answers: its document is opened by a handler that waits for it.
    let mut send = |id, message| {
        let mut bytes = Vec::new();
        encode_frame(&Frame { kind: FrameType::Regular, id, ack: 0, data: rpc::encode(&message) }, &mut bytes);
        host.write_all(&bytes).unwrap();
    };
    let request = |req, proxy, method: &str, args: Vec<serde_json::Value>| Message::Request { req, rpc_id: proxy_id(proxy), method: method.into(), args: args.into_iter().map(Arg::Json).collect(), cancellable: false };
    send(5, request(5, "MainThreadDocumentContentProviders", "$registerTextContentProvider", vec![json!(1), json!("virtual")]));
    send(6, request(6, "MainThreadDocuments", "$trySaveDocument", vec![json!({ "scheme": "file", "path": "/c.txt" })]));
    send(7, request(7, "MainThreadDocuments", "$tryOpenDocument", vec![json!({ "scheme": "virtual", "path": "/d.txt" })]));
    let save = next("$trySaveDocument");
    next("hasModel").reply.send(Ok(json!(false))).unwrap();
    save.reply.send(Ok(json!(true))).unwrap();
    assert_eq!(answered(1), [(6, json!(true))], "the open still waits for its provider");
    send(8, Message::ReplyOk { req: provide.get().expect("sent before the save's answer"), value: Reply::Json(json!("text")) });
    let open = next("$tryOpenDocument");
    assert_eq!(open.args[2], json!("text"));
    open.reply.send(Ok(json!("opened"))).unwrap();
    assert_eq!(answered(1), [(7, json!("opened"))]);
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    session.join().unwrap();
}

/// The workbench's queue waits for a content provider, which awaits two saves: one was answered before, the other needs
/// its formatter first. The messages, the formatter's result and the answers pass meanwhile, the queue's own work does not.
#[test]
fn saves_are_answered_while_the_queue_waits_for_a_provider() {
    let inbox = Inbox::default();
    let waker = inbox.waker();
    let (host, mut peer) = ExtensionHost::silent(inbox);
    let mut session = Session::new(host);
    let (to_session, messages) = std::sync::mpsc::channel();
    let mut main_thread = main_thread(waker, unbounded().0, WorkbenchOutbox::new(messages, unbounded().0));
    main_thread.content_providers.register(json!(1), "virtual".into());
    let [first_save, second_save] = [8, 9].map(|req| {
        let (save, answer) = std::sync::mpsc::channel();
        main_thread.outbox.lock().unwrap().saves.push((req, answer));
        save
    });
    session.main_thread = Some(Box::new(main_thread));
    let send = |proxy, method, args| {
        let (reply, answer) = futures::channel::oneshot::channel();
        to_session.send(crate::host_sync::HostMessage { proxy, method, args, reply: Some(reply), cancellable: false, cancel: None, files: None, extensions: None }).unwrap();
        answer
    };
    let _saved = send("ExtHostDocuments", "$acceptModelSaved", Vec::new());
    let contents = ["/a.txt", "/b.txt"].map(|path| send("workbench", "resolveTextContent", vec![json!({ "scheme": "virtual", "path": path })]));
    let _dirty = send("ExtHostDocuments", "$acceptDirtyStateChanged", Vec::new());
    let formatted = send("ExtHostLanguageFeatures", "$provideDocumentFormattingEdits", Vec::new());
    first_save.send(Ok(json!(true))).unwrap();
    std::thread::spawn(move || session.flush_main_thread());

    peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut host = peer.try_clone().unwrap();
    let (mut reader, mut chunk) = (FrameReader::default(), vec![0; 64 * 1024]);
    let mut next = || loop {
        let Some(frame) = reader.next_frame().unwrap() else {
            let read = peer.read(&mut chunk).expect("the session goes on");
            reader.push(&chunk[..read]);
            continue;
        };
        if frame.kind == FrameType::Regular {
            match rpc::decode(&frame.data) {
                Ok(Message::Request { req, method, .. }) => return (method, req),
                Ok(Message::ReplyOk { req, .. }) => return ("answer".into(), req),
                _ => {}
            }
        }
    };
    let mut id = 0;
    let mut answer = |req, value| {
        id += 1;
        let mut bytes = Vec::new();
        encode_frame(&Frame { kind: FrameType::Regular, id, ack: 0, data: rpc::encode(&Message::ReplyOk { req, value: Reply::Json(value) }) }, &mut bytes);
        host.write_all(&bytes).unwrap();
    };
    let result = |mut receiver: futures::channel::oneshot::Receiver<Result<serde_json::Value, serde_json::Value>>| {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(result) = receiver.try_recv().unwrap() {
                return result;
            }
            assert!(Instant::now() < deadline, "no result");
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    assert_eq!(next().0, "$acceptModelSaved");
    let (method, provide) = next();
    assert_eq!(method, "$provideTextDocumentContent");
    assert_eq!(next().0, "$acceptDirtyStateChanged");
    let (method, format) = next();
    assert_eq!(method, "$provideDocumentFormattingEdits");
    assert_eq!(next(), ("answer".into(), 8));
    answer(format, json!([]));
    assert_eq!(result(formatted), Ok(json!([])));
    second_save.send(Ok(json!(true))).unwrap();
    assert_eq!(next(), ("answer".into(), 9));
    answer(provide, json!("a"));
    let (method, provide) = next();
    assert_eq!(method, "$provideTextDocumentContent", "the second one waited for its turn");
    answer(provide, json!("b"));
    assert_eq!(contents.map(result), [Ok(json!("a")), Ok(json!("b"))]);
}

/// While a provider holds the queue and a save waits, a folder change is the session's before the host hears of it, and
/// a command's activation completes, behind the registrations that came before it.
#[test]
fn folder_changes_and_activations_pass_a_waiting_provider() {
    use super::HostEvent;
    use exthost::main_thread::Outbox;

    let root = std::env::temp_dir();
    let settings = std::sync::Arc::new(std::sync::Mutex::new(config::service::Settings::load(config::registry::Registry::with_extensions(&[]), root.join("User"), None)));
    let inbox = Inbox::default();
    let waker = inbox.waker();
    let (host, mut peer) = ExtensionHost::silent(inbox);
    let mut session = Session::new(host);
    session.workspace = Some(exthost::main_thread_workspace::MainThreadWorkspace::new(Vec::new(), settings, std::path::Path::new("/app"), waker));
    let (events, mut queue) = futures::channel::mpsc::unbounded();
    let forward = events.clone();
    session.forward(crate::main_thread_commands::path, move |request| drop(forward.unbounded_send(HostEvent::Request(request))), std::sync::mpsc::channel().1);
    let (to_session, messages) = std::sync::mpsc::channel();
    let outbox = WorkbenchOutbox::new(messages, events);
    let mut outbox = outbox.lock().unwrap();
    let (_save, answer) = std::sync::mpsc::channel();
    outbox.saves.push((9, answer));
    let host_sync = crate::host_sync::HostSync::new(to_session);
    let _content = host_sync.call("workbench", "resolveTextContent", vec![json!({ "scheme": "virtual", "path": "/a.txt" })]);
    host_sync.send_workspace_data(&config::workspace::Workspace::folder(root.clone()));
    let _activation = host_sync.call("ExtHostExtensionService", "$activateByEvent", vec![json!("onCommand:example.format"), json!(0)]);

    assert!(outbox.send_answers(&mut session));
    assert_eq!(session.workspace.as_ref().unwrap().file_folders(), [root]);
    assert_eq!(outbox.work.iter().map(|message| message.method).collect::<Vec<_>>(), ["resolveTextContent"]);

    peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let (mut reader, mut chunk) = (FrameReader::default(), vec![0; 64 * 1024]);
    let mut sent = Vec::new();
    while sent.last().is_none_or(|(method, _)| method != "$activateByEvent") {
        let Some(frame) = reader.next_frame().unwrap() else {
            let read = peer.read(&mut chunk).expect("the activation is sent");
            reader.push(&chunk[..read]);
            continue;
        };
        if frame.kind == FrameType::Regular && let Ok(Message::Request { req, method, .. }) = rpc::decode(&frame.data) {
            sent.push((method, req));
        }
    }
    assert_eq!(sent[0].0, "$acceptWorkspaceData");
    let registration = Message::Request {
        req: 2,
        rpc_id: proxy_id("MainThreadCommands"),
        method: "$registerCommand".into(),
        args: vec![Arg::Json(json!("example.format"))],
        cancellable: false,
    };
    let mut bytes = Vec::new();
    for (id, message) in [(1, registration), (2, Message::ReplyOk { req: sent.last().unwrap().1, value: Reply::Empty })] {
        encode_frame(&Frame { kind: FrameType::Regular, id, ack: 0, data: rpc::encode(&message) }, &mut bytes);
    }
    peer.write_all(&bytes).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut received = Vec::new();
    while received.len() < 2 {
        assert!(Instant::now() < deadline, "the activation did not complete");
        session.pump(Duration::from_millis(50)).unwrap();
        outbox.send_answers(&mut session);
        while let Ok(event) = queue.try_recv() {
            received.push(event);
        }
    }
    assert!(matches!(&received[0], HostEvent::Request(request) if request.method == "$registerCommand"));
    assert!(matches!(received[1], HostEvent::CommandReply { webview_menu: None, .. }));
}

/// uriIdentityService.ts `asCanonicalUri`: the Bookmarks extension opens `<folder>//<file>`, and `openTextDocument`
/// rejects when the answer is not the URI the extension host knows the document by (rscode#2090).
#[test]
fn a_document_uri_is_normalized_before_it_opens() {
    let normalized = |path: &str| {
        let uri = json!({ "$mid": 1, "scheme": "file", "path": path, "external": format!("file://{path}"), "query": "q" });
        normalize_document_uri(&uri).unwrap_or(uri)
    };
    for path in ["/ws//a b.txt", "/ws/./a b.txt", "/ws/x/../a b.txt", "//ws/a b.txt"] {
        assert_eq!(normalized(path), json!({ "$mid": 1, "scheme": "file", "path": "/ws/a b.txt", "query": "q" }));
    }
    let provided = json!({ "$mid": 1, "scheme": "memfs", "path": "/x:" });
    assert!(normalize_document_uri(&provided).is_none(), "a drive is a folder name for another scheme");
    let alias = json!({ "$mid": 1, "scheme": "memfs", "authority": "server", "path": "/x:/../A", "query": "ref=Ab//Cd", "fragment": "L2", "fsPath": "/x:/../A", "external": "memfs://server/x%3A/../A" });
    assert_eq!(normalize_document_uri(&alias), Some(json!({ "$mid": 1, "scheme": "memfs", "authority": "server", "path": "/A", "query": "ref=Ab//Cd", "fragment": "L2" })));
    assert_eq!(normalized("/ws/a.txt")["external"], "file:///ws/a.txt", "a normal path keeps its URI as it is");
}
