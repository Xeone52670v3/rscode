// Evaluated in the requesting WKFrameInfo in WebKit's isolated client world. Upstream's pre/index.html
// keeps nested iframes in toContentHtml. Every hop must lead through a live, same-origin document to
// the visible active-frame. A denied access returns no frame or throws, which cancels the request.
(generation, opening, closed) => {
    const root = document.documentElement;
    if (!root || window === top) return false;
    let child = window;
    while (child !== top) {
        const frame = child.frameElement;
        if (!frame?.isConnected || frame.contentDocument !== child.document || child.document.hidden) return false;
        const parent = frame.ownerDocument.defaultView;
        if (!parent || parent.document !== frame.ownerDocument) return false;
        const rect = frame.getBoundingClientRect();
        const style = parent.getComputedStyle(frame);
        if (!rect.width || !rect.height || style.visibility !== 'visible' || style.opacity === '0') return false;
        if (parent === top && (frame !== top.document.getElementById('active-frame') ||
            top.document.getElementById('pending-frame'))) return false;
        child = parent;
    }
    // Keep both identities. A document can replace its root, and a root can be adopted by another document.
    if (opening) {
        if (root.fileInput?.document !== document) {
            const input = { document };
            root.fileInput = input;
            const retire = () => {
                document.removeEventListener('visibilitychange', checkVisibility);
                removeEventListener('pagehide', retire);
                webkit.messageHandlers[closed].postMessage(input.generation);
                if (root.fileInput === input) delete root.fileInput;
            };
            const checkVisibility = () => { if (document.hidden) retire(); };
            document.addEventListener('visibilitychange', checkVisibility);
            addEventListener('pagehide', retire);
        }
        root.fileInput.generation = generation;
    }
    return root.fileInput?.document === document && root.fileInput.generation === generation;
}
