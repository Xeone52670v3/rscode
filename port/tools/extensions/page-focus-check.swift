// Checks native/crates/app/src/webview/page_focus.js, which tells the app that an extension's page focused itself while
// the WKWebView has no keyboard (rscode#2099). A text field holds the keyboard next to a WKWebView, in a window that
// refuses the view the keyboard as GPUI's does (native_views.rs `may_take_input`). The top frame loads the script at
// document start and writes an extension document into an iframe under a nonce CSP, as pre/index.html does.
// Check the sending frame, dedicated handler and generation across focus calls, hides and content replacement.
// Prints one JSON line per step; exits 1 when a step fails. `--without` leaves the script out, to see the failure.
// Usage: swift port/tools/extensions/page-focus-check.swift <page_focus.js> [--without]
import AppKit
import WebKit

let arguments = CommandLine.arguments
let script = try String(contentsOfFile: arguments[1], encoding: .utf8)
let withScript = !arguments.contains("--without")

let document = """
<!DOCTYPE html><html><head><meta http-equiv="Content-Security-Policy" content="default-src 'none'; script-src 'nonce-check'"></head><body>
<div contenteditable id="input">x</div><div id="plain">not focusable</div><script nonce="check">
const run = { input: () => document.getElementById('input').focus(), plain: () => document.getElementById('plain').focus(), window: () => window.focus() };
window.addEventListener('message', e => run[e.data]());
</script></body></html>
"""

let page = """
<!DOCTYPE html><html><body style="margin:0"><iframe id="pending-frame" style="border:0;width:400px;height:200px"></iframe><script>
const source = \(String(data: try JSONSerialization.data(withJSONObject: [document], options: []), encoding: .utf8)!)[0];
let frame = document.querySelector('iframe');
const content = generation => globalThis.__vscodeSetPageFocus?.(generation, { contents: source })?.contents ?? source;
const writePage = contents => {
    const parsed = new DOMParser().parseFromString(structuredClone(contents), 'text/html');
    // pre/index.html's getVsCodeApiScript runs before the app's script, including its attempt to clear frameElement.
    const defaults = parsed.createElement('script');
    defaults.textContent = 'window.parent = window; window.top = window; window.frameElement = null;';
    parsed.head.prepend(defaults);
    parsed.querySelectorAll('script').forEach(script => script.setAttribute('nonce', 'check'));
    frame.contentDocument.open();
    frame.contentDocument.write('<!DOCTYPE html>' + parsed.documentElement.outerHTML);
    frame.contentDocument.close();
};
const replacePage = contents => {
    const next = frame.cloneNode(false);
    frame.replaceWith(next);
    frame = next;
    writePage(contents);
};
let outgoing, replacement;
writePage(content('1'));
const { port1, port2 } = new MessageChannel();
port1.onmessage = e => {
    if (e.data.channel === 'focus') frame.contentWindow.focus();
    else if (e.data.channel === 'execCommand') frame.contentDocument.getElementById('input').focus();
    else frame.contentWindow.dispatchEvent(new MessageEvent('message', { data: e.data.args }));
};
const send = args => port2.postMessage({ channel: 'message', args });
</script></body></html>
"""

final class Messages: NSObject, WKScriptMessageHandler {
    var received: [String] = []
    func userContentController(_ controller: WKUserContentController, didReceive message: WKScriptMessage) {
        received.append("\(message.frameInfo.isMainFrame ? "top" : "frame"):\(message.name):\(message.body)")
    }
}

/// Refuses the view the keyboard when WebKit asks for it, as GPUI's window does unless GPUI focused the view.
final class RefusingWindow: NSWindow {
    var givesViewKeyboard = false
    override func makeFirstResponder(_ responder: NSResponder?) -> Bool {
        if !givesViewKeyboard, (responder as? NSView)?.isDescendant(of: webView) == true {
            return false
        }
        return super.makeFirstResponder(responder)
    }
}

let app = NSApplication.shared
app.setActivationPolicy(.regular)
let messages = Messages()
let configuration = WKWebViewConfiguration()
configuration.userContentController.add(messages, name: "vscodeWebviewHost")
configuration.userContentController.add(messages, name: "request-focus")
if withScript {
    configuration.userContentController.addUserScript(WKUserScript(source: script, injectionTime: .atDocumentStart, forMainFrameOnly: true))
}
let webView = WKWebView(frame: NSRect(x: 0, y: 0, width: 400, height: 200), configuration: configuration)
let editor = NSTextField(frame: NSRect(x: 0, y: 210, width: 400, height: 30))
let window = RefusingWindow(contentRect: NSRect(x: 100, y: 100, width: 400, height: 250), styleMask: [.titled], backing: .buffered, defer: false)
window.contentView!.addSubview(webView)
window.contentView!.addSubview(editor)
window.makeKeyAndOrderFront(nil)
app.activate(ignoringOtherApps: true)
webView.loadHTMLString(page, baseURL: URL(string: "https://page-focus-check.invalid/"))

@MainActor func evaluate(_ script: String) async -> String {
    do {
        return "\(try await webView.evaluateJavaScript(script) ?? "")"
    } catch {
        return "<\((error as NSError).userInfo["WKJavaScriptExceptionMessage"] ?? error)>"
    }
}

@MainActor func pause(_ milliseconds: UInt64) async {
    try? await Task.sleep(nanoseconds: milliseconds * 1_000_000)
}

@MainActor func viewHasKeyboard() -> Bool {
    (window.firstResponder as? NSView)?.isDescendant(of: webView) ?? false
}

var failed = false
/// Runs `action` with the keyboard in the editor, or in the view, and compares the messages and what the page reports.
@MainActor func check(_ step: String, _ action: String, keyboardInView: Bool = false, _ want: [String], state: String? = nil) async {
    _ = await evaluate("frame.contentDocument.activeElement?.blur()")
    window.givesViewKeyboard = keyboardInView
    window.makeFirstResponder(keyboardInView ? webView : editor)
    await pause(300)
    messages.received = []
    let result = await evaluate("(\(action), 'ok')")
    await pause(300)
    let got = await evaluate("`active=${frame.contentDocument.activeElement?.id} hasFocus=${frame.contentDocument.hasFocus()}`") + " view=\(viewHasKeyboard())"
    let ok = result == "ok" && messages.received == want && (state == nil || got == state)
    failed = failed || !ok
    let line: [String: Any] = ["step": step, "ok": ok, "action": result, "got": messages.received, "expected": want, "state": got]
    print(String(data: try! JSONSerialization.data(withJSONObject: line, options: [.sortedKeys]), encoding: .utf8)!)
}

/// `document.hasFocus()` is true in the key window only, and the app the check runs from may keep the front at first.
@MainActor func becomeKey() async -> Bool {
    for _ in 0..<50 where !window.isKeyWindow {
        app.activate(ignoringOtherApps: true)
        window.makeKeyAndOrderFront(nil)
        await pause(100)
    }
    return window.isKeyWindow
}

Task { @MainActor in
    guard await becomeKey() else {
        print("the check's window did not become key; run it again with no other app taking the front")
        exit(1)
    }
    for _ in 0..<100 where await evaluate("String(typeof send === 'function')") != "true" {
        await pause(50)
    }
    let request = ["top:request-focus:1"]
    await check("a page in a pending frame asks for nothing", "send('input')", [])
    await check("a missing active frame cannot authorize a request", "globalThis.__vscodeRequestFocus?.(undefined, '1')", [])
    _ = await evaluate("void (frame.id = 'active-frame')")
    await check("element.focus() asks for the keyboard, which the window leaves in the editor", "send('input')", request, state: "active=input hasFocus=false view=false")
    await check("focus() on an element that takes none asks for nothing", "send('plain')", [])
    await check("window.focus() asks for the keyboard", "send('window')", request)
    await check("the host page's own focus of the content asks for nothing", "port2.postMessage({ channel: 'focus' })", [])
    await check("an edit command restoring the input asks for nothing", "port2.postMessage({ channel: 'execCommand' })", [])
    await check("another document cannot ask for the active frame", "globalThis.__vscodeRequestFocus?.(document, '1')", [])
    await check("a retained page echoes the new visibility generation", "globalThis.__vscodeSetPageFocus?.('2'), send('input')", ["top:request-focus:2"])
    await check("the outgoing frame cannot ask while its replacement loads", "outgoing = content('3'), replacement = content('4'), send('window')", [])
    await check("an earlier update parsed late cannot borrow the new stamp", "replacePage(outgoing), send('input')", [], state: "active=input hasFocus=false view=false")
    await check("the replacement can ask for itself", "replacePage(replacement), send('input')", ["top:request-focus:4"])
    _ = await becomeKey()
    await check("a page with the keyboard asks for nothing", "frame.contentWindow.focus(), send('input')", keyboardInView: true, [])
    exit(failed ? 1 : 0)
}
app.run()
