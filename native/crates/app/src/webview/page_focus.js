// Tells the app when an extension's page moves the focus into itself on macOS (rscode#2099). In Electron the page is a
// frame of the workbench's document, so an `element.focus()` or `window.focus()` in it takes the focus from the editor,
// as Claude Code's chat does for a mention added from there. WebKit asks the window for the keyboard on an
// `element.focus()` only, and GPUI's window refuses it (native_views.rs `may_take_input`): `document.hasFocus()` stays
// false, so index.html's `trackFocus` reports nothing. Runs in the top frame before
// index.html's script and puts its script at the head of each document `toContentHtml` parses, as edit_context.js does.
(() => {
  const native = window.webkit.messageHandlers['request-focus'];
  let generation, content;
  // The app changes the generation before replacing the content or showing a retained view again. Keep the content's
  // identity across a hide or a move. A replaced frame can still be active while index.html loads the next one.
  globalThis.__vscodeSetPageFocus = (value, args) => {
    generation = value;
    if (args) {
      content = value;
      // pre/index.html awaits workerReady before toContentHtml passes contents straight to the parser. Keep the
      // stamp with those bytes across the MessagePort, even if another content update has already been sent.
      args.contents = { page: value, html: args.contents };
      return args;
    }
  };
  // Only the top frame can ask WebKit. Match the actual active document, including when a pending frame has a copy
  // of the script. Ignore index.html's own focus calls, while letting an extension's 'message' move the focus.
  globalThis.__vscodeRequestFocus = (source, page) => {
    const channel = window.event?.data?.channel;
    if (source && page && page === content && source === document.getElementById('active-frame')?.contentDocument
        && channel !== 'focus' && channel !== 'execCommand') {
      native.postMessage(generation);
    }
  };
  const install = page => {
    const request = () => {
      // index.html sets the content's `window.parent` to the content itself.
      if (!document.hasFocus()) {
        window.frameElement?.ownerDocument.defaultView.__vscodeRequestFocus(document, page);
      }
    };
    const focusElement = HTMLElement.prototype.focus;
    HTMLElement.prototype.focus = function focus(...args) {
      focusElement.apply(this, args);
      const active = this.getRootNode().activeElement;
      // `delegatesFocus` focuses an element in this one's shadow root, which its own root reports as this one.
      if (active && active === this) {
        request();
      }
    };
    const focusWindow = window.focus;
    window.focus = function focus() {
      focusWindow.call(window);
      request();
    };
  };
  const parseFromString = DOMParser.prototype.parseFromString;
  DOMParser.prototype.parseFromString = function (text, type) {
    if (type !== 'text/html' || typeof text?.page !== 'string' || !/^[1-9]\d*$/.test(text.page)) {
      return parseFromString.call(this, text, type);
    }
    const parsed = parseFromString.call(this, text.html, type);
    if (text.page === content) {
      const script = parsed.createElement('script');
      script.textContent = `(${install})(${JSON.stringify(text.page)});`;
      parsed.head.prepend(script);
    }
    return parsed;
  };
})();
