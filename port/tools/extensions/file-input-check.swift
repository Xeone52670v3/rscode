// Run the file chooser's document check in real WKFrameInfo targets, in the same isolated world as
// UIDelegate. A message from each input supplies its frame without opening a native sheet (rscode#1446).
// Usage: swift port/tools/extensions/file-input-check.swift native/crates/app/src/webview/file_input.js
import AppKit
import WebKit

let script = try String(contentsOfFile: CommandLine.arguments[1], encoding: .utf8)

@MainActor final class Frames: NSObject, WKURLSchemeHandler, WKScriptMessageHandler {
    var inputs = [String: WKFrameInfo]()
    var retired = [String]()

    func userContentController(_ controller: WKUserContentController, didReceive message: WKScriptMessage) {
        guard let id = message.body as? String else { return }
        if message.name == "ready" { inputs[id] = message.frameInfo }
        else { retired.append(id) }
    }

    func webView(_ webView: WKWebView, start task: WKURLSchemeTask) {
        let url = task.request.url!
        let page: String
        switch url.path {
        case "/index.html":
            page = """
            <body id="host"><input type="file">
            <iframe id="active-frame" sandbox="allow-scripts allow-same-origin allow-forms" src="/fake.html" width="700" height="420"></iframe>
            <iframe id="sibling" srcdoc="<body id=sibling><input type=file>"></iframe>
            """
        case "/fake.html":
            // pre/index.html::getVsCodeApiScript hides the host from the page world.
            page = """
            <script>window.parent = window; window.top = window; window.frameElement = null;</script>
            <body id="active"><input type="file">
            <iframe id="inner" srcdoc="<body id=nested><input type=file>"></iframe>
            <iframe sandbox="allow-scripts" srcdoc="<body id=opaque><input type=file>"></iframe>
            <iframe src="vscode-webview://other/foreign.html"></iframe>
            """
        case "/foreign.html":
            page = """
            <body id="foreign"><input type="file">
            <iframe src="vscode-webview://extension/child.html"></iframe>
            """
        default:
            page = "<body id=behindForeign><input type=file>"
        }
        let data = Data(("<!doctype html>" + page).utf8)
        task.didReceive(URLResponse(url: url, mimeType: "text/html", expectedContentLength: data.count, textEncodingName: "utf-8"))
        task.didReceive(data)
        task.didFinish()
    }

    func webView(_ webView: WKWebView, stop task: WKURLSchemeTask) {}

    func input(_ id: String) async -> WKFrameInfo {
        for _ in 0..<100 {
            if let frame = inputs[id] { return frame }
            try? await Task.sleep(nanoseconds: 100_000_000)
        }
        print("Missing input in \(id)")
        exit(1)
    }
}

let app = NSApplication.shared
app.setActivationPolicy(.regular)
let frames = MainActor.assumeIsolated { Frames() }
let configuration = WKWebViewConfiguration()
configuration.setURLSchemeHandler(frames, forURLScheme: "vscode-webview")
let controller = configuration.userContentController
controller.add(frames, name: "ready")
controller.add(frames, contentWorld: .defaultClient, name: "retired")
let ready = "if (document.querySelector('input[type=file]')) webkit.messageHandlers.ready.postMessage(document.body.id)"
controller.addUserScript(WKUserScript(source: ready, injectionTime: .atDocumentEnd, forMainFrameOnly: false))
let view = WKWebView(frame: NSRect(x: 0, y: 0, width: 1000, height: 700), configuration: configuration)
let window = NSWindow(contentRect: view.frame, styleMask: [.titled], backing: .buffered, defer: false)
window.contentView = view
window.makeKeyAndOrderFront(nil)
app.activate(ignoringOtherApps: true)
view.load(URLRequest(url: URL(string: "vscode-webview://extension/index.html")!))

func expect(_ step: String, _ ok: Bool) {
    print("\(ok ? "PASS" : "FAIL") \(step)")
    if !ok { exit(1) }
}

@MainActor func check(_ step: String, _ frame: WKFrameInfo, _ generation: Int, opening: Bool, allowed: Bool) async {
    let call = "(\(script))('\(generation)', \(opening), 'retired')"
    do {
        let result = try await view.evaluateJavaScript(call, in: frame, contentWorld: .defaultClient)
        expect(step, result as? Bool == allowed)
    } catch {
        // Only a detached target or denied frame access can stand in for an explicit rejection.
        let message = (error as NSError).userInfo["WKJavaScriptExceptionMessage"] as? String
        let detached = (error as? WKError)?.code == .javaScriptInvalidFrameTarget
        expect("\(step) (\(error))", !allowed && (detached || message?.contains("SecurityError") == true))
    }
}

Task { @MainActor in
    let active = await frames.input("active")
    let nested = await frames.input("nested")
    let origin = nested.securityOrigin
    expect("srcdoc inherits the assigned host", nested.request.url != nil && origin.protocol == "vscode-webview" && origin.host == "extension" && origin.port == 0)
    await check("direct input", active, 1, opening: true, allowed: true)
    await check("nested input", nested, 2, opening: true, allowed: true)
    await check("nested delivery", nested, 2, opening: false, allowed: true)
    await check("different generation", nested, 1, opening: false, allowed: false)
    for id in ["host", "sibling", "opaque", "foreign", "behindForeign"] {
        await check("reject \(id)", await frames.input(id), 3, opening: true, allowed: false)
    }
    do {
        _ = try await view.evaluateJavaScript("document.getElementById('sibling').id = 'pending-frame'")
        await check("pending replacement", nested, 2, opening: false, allowed: false)
        _ = try await view.evaluateJavaScript("document.getElementById('pending-frame').id = 'sibling'")
        _ = try await view.evaluateJavaScript("frames[0].document.getElementById('inner').style.display = 'none'")
        await check("hidden requester", nested, 2, opening: false, allowed: false)
        _ = try await view.evaluateJavaScript("frames[0].document.getElementById('inner').style.display = 'block'")
        await check("visible again", nested, 4, opening: true, allowed: true)
        _ = try await view.evaluateJavaScript("document.getElementById('active-frame').style.visibility = 'hidden'")
        await check("hidden ancestor", nested, 4, opening: false, allowed: false)
        _ = try await view.evaluateJavaScript("document.getElementById('active-frame').style.visibility = 'visible'")
        await check("next nested input", nested, 5, opening: true, allowed: true)
        _ = try await view.evaluateJavaScript("frames[0].document.getElementById('inner').srcdoc = '<body id=replaced><input type=file>'")
        let replaced = await frames.input("replaced")
        await check("stale frame", nested, 5, opening: false, allowed: false)
        _ = try await view.evaluateJavaScript("void (document.documentElement.fileInput = { document, generation: '5' })", in: replaced, contentWorld: .page)
        await check("same URL, new document", replaced, 5, opening: false, allowed: false)
        await check("new input", replaced, 6, opening: true, allowed: true)
        expect("pagehide retired the old request once", frames.retired.filter { $0 == "5" }.count == 1)
        exit(0)
    } catch {
        print(error)
        exit(1)
    }
}
app.run()
