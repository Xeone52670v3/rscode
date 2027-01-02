//! The workbench's side of `exthost::main_thread::MainThread`: a request the workbench answers goes to the GPUI
//! thread while the session thread waits, and what the workbench queued for the host goes out before the reply.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use exthost::extension_management::{Installer, WindowExtensions};
use exthost::main_thread::{MainThread, Outbox, Path, SharedOutbox, serialized_error};
use exthost::main_thread_files::{Providers, resource};
use exthost::rpc::{Arg, Reply};
use exthost::session::{CallResult, ForwardedRequest, Session, URL_PROTOCOL};
use files::FileSystem;
use futures::channel::mpsc::UnboundedSender;
use futures::channel::oneshot;
use serde_json::{Value, json};

use crate::host_sync::{ExtensionsReply, HostMessage};
use crate::uri::Uri;
use crate::workbench::text_model_resolver::ContentProviders;

#[cfg(test)]
mod tests;

/// uriIdentityService.ts `asCanonicalUri` for a file system provider. Both the editor and the extension host
/// open `/ws//a.txt` as `/ws/a.txt` (rscode#2090). Keep the original URI when the path is already normalized.
pub(crate) fn normalize_document_uri(uri: &Value) -> Option<Value> {
    let path = uri["path"].as_str().filter(|path| path.starts_with('/'))?;
    if !(path.contains("//") || path.contains("/.") || cfg!(windows) && uri["scheme"] == "file") {
        return None;
    }
    let normalized = match uri["scheme"].as_str() {
        Some("file") => config::uri::normalize_file_path(uri["authority"].as_str().unwrap_or_default(), path),
        _ => config::uri::normalize_path(path),
    };
    if normalized == path {
        return None;
    }
    let mut uri = uri.clone();
    uri["path"] = Value::String(normalized);
    // What `URI.toJSON` cached of the old path, which `URI.revive` would take over it.
    for cached in ["external", "fsPath"] {
        uri.as_object_mut().expect("it has a path").remove(cached);
    }
    Some(uri)
}

pub struct HostRequest {
    pub proxy: &'static str,
    pub method: String,
    pub args: Vec<Value>,
    pub reply: Sender<Result<Value, Value>>,
}

type ReplySender = oneshot::Sender<Result<Value, Value>>;

/// Keep command replies behind earlier host requests. Activation follows $registerCommand,
/// and a menu callback can forward its argument to $executeCommand without awaiting it.
pub enum HostEvent {
    Request(ForwardedRequest),
    CommandReply { reply: ReplySender, result: Result<Value, Value>, webview_menu: Option<String> },
}

enum ReplyOrder {
    Direct,
    Command { webview_menu: Option<String> },
}

pub struct PendingCall {
    req: u32,
    cancellable: bool,
    cancel: Option<Arc<AtomicBool>>,
    order: ReplyOrder,
    reply: ReplySender,
}

pub struct WorkbenchMainThread {
    pub requests: UnboundedSender<HostRequest>,
    pub outbox: Arc<Mutex<WorkbenchOutbox>>,
    pub content_providers: ContentProviders,
    pub extensions: WindowExtensions,
    pub waker: exthost::Waker,
    /// Start a disk worker only when this window has an extension job.
    pub installer: Option<Installer<ExtensionsReply>>,
}

impl MainThread for WorkbenchMainThread {
    fn handle(&mut self, session: &mut Session, proxy: &'static str, method: &str, args: &[Arg]) -> Option<Result<Reply, Value>> {
        let mut args: Vec<Value> = args
            .iter()
            .map(|arg| match arg {
                Arg::Json(value) => value.clone(),
                _ => Value::Null,
            })
            .collect();
        // The arms below index args[0]/args[1]; a short call from an extension reaches upstream as undefined, not a
        // crash, so pad to that arity and read a missing argument as null (#816).
        if args.len() < 2 {
            args.resize(2, Value::Null);
        }
        match (proxy, method) {
            ("MainThreadDocumentContentProviders", "$registerTextContentProvider") => {
                self.content_providers.register(args[0].clone(), args[1].as_str().unwrap_or_default().to_string());
                return Some(Ok(Reply::Empty));
            }
            ("MainThreadDocumentContentProviders", "$unregisterTextContentProvider") => {
                self.content_providers.unregister(&args[0]);
                return Some(Ok(Reply::Empty));
            }
            ("MainThreadWindow", "$asExternalUri") => return Some(as_external_uri(session, &args[0])),
            // Recorded for Developer: Startup Performance; the session still handles them.
            ("MainThreadExtensionService", "$setPerformanceMarks") => {
                crate::perf::set_ext_host_marks(&args[0]);
                return None;
            }
            ("MainThreadExtensionService", "$onDidActivateExtension") => {
                crate::perf::extension_activated(&args);
                return None;
            }
            ("MainThreadExtensionService", "$onExtensionRuntimeError") => {
                crate::perf::extension_runtime_error(&args);
                return None;
            }
            // `DataTransferFileCache.resolveFileData`: the workbench names the transfer's file, its bytes are read here.
            ("MainThreadLanguageFeatures", "$resolvePasteFileData" | "$resolveDocumentOnDropFileData") => {
                return Some(self.ask(proxy, method, args).and_then(|path| {
                    std::fs::read(path.as_str().unwrap_or_default()).map(Reply::Buffer).map_err(|error| serialized_error(&error.to_string()))
                }));
            }
            _ if crate::main_thread_commands::path(proxy, method) != Some(Path::Blocking) => return None,
            _ => {}
        }
        // mainThreadFileSystem.ts reads and writes through the extension host; the session thread can call it, the GPUI thread cannot.
        // Other host requests can come without arguments; only these two carry the document uri first.
        let is_document_request = matches!(method, "$tryOpenDocument" | "$trySaveDocument");
        let scheme = if is_document_request { args[0]["scheme"].as_str().unwrap_or_default() } else { "" };
        let capabilities = if is_document_request { (Providers { session: &mut *session }).capabilities(scheme) } else { None };
        // host_requests.rs opens `vscode` documents: the default settings content lives in the workbench.
        let through_provider = scheme != "file" && scheme != "vscode" && capabilities.is_some();
        if method == "$tryOpenDocument" {
            if capabilities.is_some() && let Some(normalized) = normalize_document_uri(&args[0]) {
                args[0] = normalized;
            }
            // host_requests.rs reads the provider's bytes at 2 and whether paths ignore case at 3.
            args.resize(3, Value::Null);
            args.push(json!(capabilities.is_some_and(|capabilities| capabilities & files::PATH_CASE_SENSITIVE == 0)));
        }
        if method == "$trySaveDocument" && self.ask("workbench", "isDirty", vec![args[0].clone()]) == Ok(json!(true)) {
            participate_in_save(session, &args[0]);
        }
        let result = match (method, through_provider) {
            ("$tryOpenDocument", true) => match files::read_file(&mut Providers { session: &mut *session }, &resource(&args[0])) {
                Ok(bytes) => {
                    args[2] = json!(bytes);
                    self.ask(proxy, method, args)
                }
                Err(error) => Err(serialized_error(&format!("cannot open {}. Detail: {error}", uri_text(&args[0])))),
            },
            ("$trySaveDocument", true) => self.save_through_provider(session, &args[0]),
            ("$trySaveDocument", false) => return self.save(session, proxy, method, args),
            ("$tryOpenDocument", false) if self.has_content_provider(&args[0]) && self.ask("workbench", "hasModel", vec![args[0].clone()]) == Ok(json!(false)) => {
                match self.provide_text_content(session, &args[0]) {
                    Ok(text) => {
                        args[2] = json!(text);
                        self.ask(proxy, method, args)
                    }
                    Err(detail) => Err(serialized_error(&format!("cannot open {}. Detail: {detail}", uri_text(&args[0])))),
                }
            }
            _ => self.ask(proxy, method, args),
        };
        Some(result.map(|value| if value.is_null() { Reply::Empty } else { Reply::Json(value) }))
    }

    fn polls(&self) -> bool {
        let outbox = self.outbox.lock().unwrap();
        !outbox.saves.is_empty() || outbox.waiting.iter().any(|call| call.cancellable)
    }

    fn outbox(&self) -> Option<SharedOutbox> {
        Some(self.outbox.clone())
    }

    fn flush(&mut self, session: &mut Session) {
        self.apply_finished_jobs(session);
        // Unlocked while a message's work waits for the host, so that `send_answers` runs meanwhile.
        while let Some(message) = { let mut outbox = self.outbox.lock().unwrap(); outbox.send_up_to_work(session) } {
            if let Some(work) = message.files {
                work.run(&mut Providers { session: &mut *session });
            } else if let Some((job, reply)) = message.extensions {
                let installer = self.installer.get_or_insert_with(|| Installer::new(self.extensions.user.clone_for_profile(), self.extensions.builtins.clone(), self.waker.clone()));
                installer.queue(job, reply);
                continue;
            } else if message.method == "stopExtensionHost" {
                session.host.terminate();
            } else {
                assert_eq!(message.method, "resolveTextContent");
                let content = self.resolve_text_content(session, &message.args[0]);
                drop(message.reply.expect("resolveTextContent waits for its answer").send(content));
            }
            // A provider can pump the session and consume the wake of a job that finished while it waited.
            self.apply_finished_jobs(session);
        }
        self.outbox.lock().unwrap().take_results(session);
    }
}

/// What goes to the host: the workbench's messages and the answers of its saves.
pub struct WorkbenchOutbox {
    messages: Receiver<HostMessage>,
    /// Forwarded requests and the command replies that must follow them share this queue.
    pub events: UnboundedSender<HostEvent>,
    /// Messages `send_answers` left for `flush`: their work runs on the session thread, one after the other.
    work: VecDeque<HostMessage>,
    /// Host calls the workbench made with `HostSync::call`, waiting for their answer, and whether a dropped receiver
    /// still has to cancel the request.
    waiting: Vec<PendingCall>,
    /// The host's saves the workbench has not answered yet, by their `req`.
    saves: Vec<(u32, Receiver<Result<Value, Value>>)>,
    /// Answers that go out after the messages queued before them.
    answered: Vec<(u32, Result<Value, Value>)>,
}

impl Outbox for WorkbenchOutbox {
    /// Upstream sends the host's messages while a file operation or a content provider is awaited. The port does so only
    /// while a save is not answered, since the provider may await it, and the save a formatter's result.
    fn send_answers(&mut self, session: &mut Session) -> bool {
        if self.saves.is_empty() && self.answered.is_empty() {
            return false;
        }
        self.take_answers();
        while let Ok(message) = self.messages.try_recv() {
            match runs_here(&message) {
                true => self.work.push_back(message),
                false => self.send(session, message),
            }
        }
        self.reply_answered(session);
        self.take_results(session);
        !self.saves.is_empty()
    }
}

/// Work of the session thread that may wait for the host, not a message to it.
fn runs_here(message: &HostMessage) -> bool {
    message.files.is_some() || message.extensions.is_some() || message.proxy == "workbench" && message.method != "setWorkspaceFolders"
}

impl WorkbenchOutbox {
    pub fn new(messages: Receiver<HostMessage>, events: UnboundedSender<HostEvent>) -> Arc<Mutex<Self>> {
        Arc::new(Mutex::new(Self { messages, events, work: VecDeque::new(), waiting: Vec::new(), saves: Vec::new(), answered: Vec::new() }))
    }

    /// Before the messages are taken: what the workbench queued before it answered goes first.
    fn take_answers(&mut self) {
        self.saves.retain(|(req, answer)| {
            let result = match answer.try_recv() {
                Ok(result) => result,
                Err(TryRecvError::Empty) => return true,
                Err(TryRecvError::Disconnected) => Err(serialized_error("Canceled")),
            };
            self.answered.push((*req, result));
            false
        });
    }

    fn reply_answered(&mut self, session: &mut Session) {
        for (req, result) in self.answered.drain(..) {
            session.reply(req, result);
        }
    }

    /// Sends the messages up to one whose work `flush` has to do, or all of them and then the answers.
    fn send_up_to_work(&mut self, session: &mut Session) -> Option<HostMessage> {
        self.take_answers();
        while let Some(message) = self.work.pop_front().or_else(|| self.messages.try_recv().ok()) {
            if runs_here(&message) {
                return Some(message);
            }
            self.send(session, message);
        }
        self.reply_answered(session);
        None
    }

    /// Hands the host's answers to the workbench.
    fn take_results(&mut self, session: &mut Session) {
        let mut still_waiting = Vec::new();
        for mut call in self.waiting.drain(..) {
            match session.take_result(call.req) {
                Some(result) => match call.order {
                    ReplyOrder::Direct => drop(call.reply.send(result)),
                    ReplyOrder::Command { webview_menu } => {
                        let _ = self.events.unbounded_send(HostEvent::CommandReply { reply: call.reply, result, webview_menu });
                    }
                },
                None => {
                    let canceled = call.reply.is_canceled() || call.cancel.as_ref().is_some_and(|flag| flag.load(Ordering::Acquire));
                    if call.cancellable && canceled {
                        session.cancel(call.req);
                        call.cancellable = false;
                    }
                    still_waiting.push(call);
                }
            }
        }
        self.waiting = still_waiting;
    }

    fn send(&mut self, session: &mut Session, message: HostMessage) {
        // The session's own search folders, in their turn: the host hears of them next.
        if message.method == "setWorkspaceFolders" {
            if let Some(workspace) = session.workspace.as_mut() {
                workspace.set_folders(message.args.iter().filter_map(exthost::session::folder_of_data).collect());
            }
            return;
        }
        if std::env::var_os("EXTHOST_TRACE").is_some() {
            eprintln!("main> {}.{} {}", message.proxy, message.method, Value::Array(message.args.clone()));
        }
        let order = match (message.proxy, message.method) {
            ("ExtHostExtensionService", "$activateByEvent") if message.args.first().and_then(Value::as_str).is_some_and(|event| event.starts_with("onCommand:")) => {
                ReplyOrder::Command { webview_menu: None }
            }
            ("ExtHostCommands", "$executeContributedCommand") => message.args.first().and_then(|id| id["webviewMenu"].as_str())
                .map_or(ReplyOrder::Direct, |key| ReplyOrder::Command { webview_menu: Some(key.to_owned()) }),
            _ => ReplyOrder::Direct,
        };
        let req = if message.cancellable {
            session.notify_cancellable(message.proxy, message.method, message.args)
        } else {
            let mut args: Vec<Arg> = message.args.into_iter().map(Arg::from_value).collect();
            // extHostWebview.ts `$onMessage` reads its last argument as a SerializableObjectWithBuffers of VSBuffers,
            // which the workbench passes as base64 strings.
            if (message.proxy, message.method) == ("ExtHostWebviews", "$onMessage") && let Some(Arg::Json(encoded)) = args.pop() {
                let buffers: Vec<Vec<u8>> = encoded.as_array().into_iter().flatten().map(|text| STANDARD.decode(text.as_str().unwrap_or_default()).unwrap_or_default()).collect();
                let json = (0..buffers.len()).map(|index| json!({ "$$ref$$": index })).collect();
                args.push(Arg::JsonWithBuffers { json, buffers });
            }
            // webviewViewPane.ts passes the title it was never given as `undefined`, which the view's getter returns.
            if (message.proxy, message.method) == ("ExtHostWebviewViews", "$resolveWebviewView") && matches!(args.get(2), Some(Arg::Json(Value::Null))) {
                args[2] = Arg::Undefined;
            }
            match TOKEN_METHODS.contains(&(message.proxy, message.method)) {
                true => session.send_cancellable_request(message.proxy, message.method, args),
                false => session.send_request(message.proxy, message.method, args),
            }
        };
        match message.reply {
            Some(reply) => self.waiting.push(PendingCall { req, cancellable: message.cancellable, cancel: message.cancel, order, reply }),
            None => session.forget_result(req),
        }
    }
}

impl WorkbenchMainThread {
    /// Applying a delta can itself consume a later job's wake. Take the next result after each host reply.
    fn apply_finished_jobs(&mut self, session: &mut Session) {
        let Some(installer) = &self.installer else { return };
        for (result, reply) in installer.finished() {
            if session.host_stopped() {
                break;
            }
            let result = result.and_then(|(to_add, to_remove)| self.extensions.apply(session, to_add, to_remove));
            let _ = reply.send(result.map_err(|error| format!("{error:#}")));
        }
    }

    /// Runs one request on the GPUI thread and waits for its answer.
    fn ask(&self, proxy: &'static str, method: &str, args: Vec<Value>) -> Result<Value, Value> {
        let (reply, receiver) = channel();
        let request = HostRequest { proxy, method: method.to_string(), args, reply };
        // The workbench is gone once its window closes; the host hears the request was canceled.
        if self.requests.unbounded_send(request).is_err() {
            return Err(serialized_error("Canceled"));
        }
        receiver.recv().unwrap_or_else(|_| Err(serialized_error("Canceled")))
    }

    /// `$trySaveDocument` is async upstream: the save waits on the workbench's dialogs and host calls (format on save),
    /// which may need other requests of the host answered first. `flush` sends the answer.
    fn save(&mut self, session: &mut Session, proxy: &'static str, method: &str, args: Vec<Value>) -> Option<Result<Reply, Value>> {
        let (reply, answer) = channel();
        if self.requests.unbounded_send(HostRequest { proxy, method: method.to_string(), args, reply }).is_err() {
            return Some(Err(serialized_error("Canceled")));
        }
        self.outbox.lock().unwrap().saves.push((session.defer_reply(), answer));
        None
    }

    fn has_content_provider(&self, uri: &Value) -> bool {
        self.content_providers.has(uri["scheme"].as_str().unwrap_or_default())
    }

    /// `ResourceModelCollection.ensureResolvedTextModelContent`: the first provider of the scheme that gives a string;
    /// a provider that fails fails the open.
    fn provide_text_content(&self, session: &mut Session, uri: &Value) -> Result<String, String> {
        for handle in self.content_providers.handles(uri["scheme"].as_str().unwrap_or_default()) {
            let args = vec![Arg::Json(handle), Arg::Json(uri.clone())];
            match session.request("ExtHostDocumentContentProviders", "$provideTextDocumentContent", args, None) {
                Ok(CallResult::Ok(Reply::Json(Value::String(text)))) => return Ok(text),
                Ok(CallResult::Ok(_)) => {}
                Ok(CallResult::Err(error)) => return Err(error.and_then(|error| error["message"].as_str().map(String::from)).unwrap_or_default()),
                Err(error) => return Err(error.to_string()),
            }
        }
        Err(format!("Unable to resolve text model content for resource {}", uri_text(uri)))
    }

    /// `ITextModelService.createModelReference` for a resource the workbench has no model of: the text of the scheme's
    /// content provider, else the bytes of its file system provider, in the form `$tryOpenDocument` reads at 2.
    fn resolve_text_content(&self, session: &mut Session, uri: &Value) -> Result<Value, Value> {
        if self.has_content_provider(uri) {
            return self.provide_text_content(session, uri).map(Value::String).map_err(|detail| serialized_error(&format!("cannot open {}. Detail: {detail}", uri_text(uri))));
        }
        // The provider may register on `onFileSystem:<scheme>` during this first read.
        let mut providers = Providers { session };
        let normalized = providers.capabilities(uri["scheme"].as_str().unwrap_or_default()).and_then(|_| normalize_document_uri(uri));
        let uri = normalized.as_ref().unwrap_or(uri);
        match files::read_file(&mut providers, &resource(uri)) {
            Ok(bytes) => Ok(json!(bytes)),
            Err(error) => Err(serialized_error(&format!("cannot open {}. Detail: {error}", uri_text(uri)))),
        }
    }

    /// `$trySaveDocument` of a provider's document: the workbench gives the bytes, the provider writes it, the model is clean.
    fn save_through_provider(&self, session: &mut Session, uri: &Value) -> Result<Value, Value> {
        let bytes = match self.ask("workbench", "providerSaveText", vec![uri.clone()])? {
            bytes @ Value::Array(_) => serde_json::from_value::<Vec<u8>>(bytes).expect("bytes from the workbench"),
            saved_or_missing => return Ok(saved_or_missing),
        };
        if let Err(error) = files::write_file(&mut Providers { session }, &resource(uri), &bytes) {
            return Err(serialized_error(&crate::nls::localize_args("vs/platform/files/common/fileService#err.write", "Unable to write file '{0}' ({1})", &[&uri_text(uri), &error.to_string()])));
        }
        self.ask("workbench", "providerSaved", vec![uri.clone()])
    }
}


/// Workbench calls whose host method ends with a `CancellationToken` (extHost.protocol.ts): rpcProtocol.ts sends
/// them as requests with cancellation, so the host passes a token instead of `undefined`.
const TOKEN_METHODS: [(&str, &str); 14] = [
    ("ExtHostDebugService", "$provideDebugConfigurations"),
    ("ExtHostDebugService", "$provideDebugVisualizers"),
    ("ExtHostDebugService", "$resolveDebugVisualizer"),
    ("ExtHostDebugService", "$resolveDebugConfiguration"),
    ("ExtHostDebugService", "$resolveDebugConfigurationWithSubstitutedVariables"),
    ("ExtHostTesting", "$runControllerTests"),
    ("ExtHostTesting", "$startContinuousRun"),
    ("ExtHostTesting", "$getCoverageDetails"),
    ("ExtHostTesting", "$refreshTests"),
    ("ExtHostTesting", "$getTestsRelatedToCode"),
    ("ExtHostTesting", "$getCodeRelatedToTest"),
    ("ExtHostTesting", "$provideTestFollowups"),
    ("ExtHostNotebook", "$dataToNotebook"),
    ("ExtHostNotebook", "$notebookToData"),
];

/// mainThreadSaveParticipant.ts: the host's `onWillSaveTextDocument` listeners apply their edits through
/// `$tryApplyWorkspaceEdit` while this waits; a failed or late listener is logged and the save goes on.
fn participate_in_save(session: &mut Session, uri: &Value) {
    // SaveReason.EXPLICIT
    let args = vec![uri.clone(), json!(1)];
    if session.request_cancellable("ExtHostDocumentSaveParticipant", "$participateInSave", args, Duration::from_millis(1750)).is_none() {
        eprintln!("[exthost] Aborted onWillSaveTextDocument-event after 1750ms");
    }
}

/// window.ts `resolveExternalUri` without tunnels: a resource a file system provider serves becomes an app uri that
/// opens it; nothing else resolves, and extHost.api.impl.ts then keeps an http or https uri as it is.
fn as_external_uri(session: &mut Session, uri: &Value) -> Result<Reply, Value> {
    let uri = Uri::from_json(uri).map_err(|error| serialized_error(&error))?;
    if (Providers { session }).capabilities(&uri.scheme).is_none() {
        return Err(serialized_error(&format!("Could not resolve external URI: {}", uri.to_string(false))));
    }
    Ok(Reply::Json(json!({ "$mid": 1, "scheme": URL_PROTOCOL, "path": "workspace", "query": uri.to_string(false) })))
}

fn uri_text(uri: &Value) -> String {
    let part = |key: &str| uri[key].as_str().unwrap_or_default();
    match part("authority") {
        "" => format!("{}:{}", part("scheme"), part("path")),
        authority => format!("{}://{authority}{}", part("scheme"), part("path")),
    }
}
