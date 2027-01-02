//! The views' clipboard when GTK runs on Wayland: GPUI's clipboard, carried straight into the page on paste and out of
//! the page on copy without going through GTK's Wayland clipboard.
//!
//! GTK's Wayland connection is not GPUI's, and none of its surfaces ever has the keyboard (the views are offscreen
//! windows). A compositor offers the selection only to the client with the keyboard focus (`wl_data_device.selection`),
//! and takes `wl_data_device.set_selection` only with the serial of a recent input event of that client: Mutter, KWin
//! and wlroots compositors immediately answer a stale serial with `wl_data_source.cancelled`, which makes GTK clear its
//! own `GtkClipboard`, while Hyprland takes GTK's selection directly (rscode#1528). As a result, neither putting GPUI's
//! clipboard into GTK's before Paste nor reading GTK's after WebKit's Copy works reliably across compositors (rscode#1332).
//!
//! Instead, when GDK runs on Wayland (`bridged`):
//! - Paste reads GPUI's clipboard in `sync` and dispatches a DOM `ClipboardEvent('paste')` directly into the focused
//!   element of the content frame (`paste_script`), falling back to `execCommand('insertText')` when the page leaves it.
//! - Copy and Cut are captured in an isolated script world (`CLIPBOARD_WORLD`) by `CLIPBOARD_ISOLATED_SCRIPT` (trusted
//!   `copy`/`cut` events, plus `navigator.clipboard.writeText`/`write` relayed from `CLIPBOARD_PAGE_SCRIPT` while
//!   `navigator.userActivation.isActive` holds) and sent over `CLIPBOARD_HANDLER` to `record_copy`, which `sync` writes
//!   into GPUI's clipboard (whose Wayland connection has the keyboard).
//! On X11 GTK's connection reads and owns the X selection as any client does, and none of this runs.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

use gpui::{App, ClipboardEntry, ClipboardItem};
use gtk::prelude::ObjectExt;
use gtk::{gdk, gio, glib};
use webkit2gtk::WebViewExt;

use super::{Offscreen, pump};

/// The script message handler a Wayland webview's isolated world posts copied text to (`CLIPBOARD_ISOLATED_SCRIPT`),
/// and the isolated world both live in so page scripts cannot reach the handler directly.
pub(super) const CLIPBOARD_HANDLER: &str = "rscodeClipboard";
pub(super) const CLIPBOARD_WORLD: &str = "rscode-clipboard";

/// Isolated-world script that captures text copied or cut in a Wayland webview (WebKit's Copy/Cut editing commands,
/// `execCommand('copy')`, and `navigator.clipboard.writeText`/`write` relayed from `CLIPBOARD_PAGE_SCRIPT`) and sends
/// it to `CLIPBOARD_HANDLER` so GPUI can publish it on the Wayland clipboard.
///
/// Only trusted `copy`/`cut` events (`e.isTrusted`) and user-activated `writeText`/`write` relays
/// (`navigator.userActivation.isActive`) are accepted. Re-adds listeners on child iframe `load` because
/// `document.open` drops earlier window listeners on `active-frame` while keeping properties on the window.
pub(super) const CLIPBOARD_ISOLATED_SCRIPT: &str = r#"(() => {
  const handler = window.webkit && window.webkit.messageHandlers && window.webkit.messageHandlers.rscodeClipboard;
  if (!handler) return;
  const send = text => {
    if (typeof text === 'string') {
      handler.postMessage(text);
    }
  };
  const selectedText = w => {
    let el = w.document.activeElement;
    while (el && el.shadowRoot && el.shadowRoot.activeElement) el = el.shadowRoot.activeElement;
    if (el && (el.tagName === 'TEXTAREA' || (el.tagName === 'INPUT' && typeof el.selectionStart === 'number'))) {
      const s = el.selectionStart, e = el.selectionEnd;
      if (s !== null && e !== null && e > s) return el.value.slice(s, e);
    }
    const sel = (el && el.getRootNode && el.getRootNode().getSelection ? el.getRootNode().getSelection() : null) || w.getSelection();
    return sel ? sel.toString() : '';
  };
  const patch = w => {
    if (!w) return;
    const state = w.__rscodeCbState ??= { current: null };
    const onData = w.__rscodeCbData ??= e => {
      if (state.current && typeof e.detail === 'string') {
        state.current.custom = e.detail;
      }
    };
    const onClear = w.__rscodeCbClear ??= () => {
      if (state.current) {
        state.current.custom = null;
      }
    };
    const onWrite = w.__rscodeCbWrite ??= e => {
      const ua = w.navigator && w.navigator.userActivation;
      if (ua && ua.isActive && typeof e.detail === 'string') {
        send(e.detail);
      }
    };
    const onCopy = w.__rscodeCbCopy ??= e => {
      if (!e.isTrusted) return;
      const fallback = selectedText(w);
      const entry = { custom: null };
      state.current = entry;
      w.setTimeout(() => {
        if (state.current === entry) state.current = null;
        if (e.defaultPrevented) {
          if (entry.custom !== null) send(entry.custom);
        } else if (fallback.length > 0) {
          send(fallback);
        }
      }, 0);
    };
    w.addEventListener('__rscode_cb_data', onData, false);
    w.addEventListener('__rscode_cb_clear', onClear, false);
    w.addEventListener('__rscode_cb_write', onWrite, false);
    w.addEventListener('copy', onCopy, true);
    w.addEventListener('cut', onCopy, true);
    const onLoad = w.__rscodeCbLoad ??= e => {
      const frame = e.target;
      if (frame instanceof w.HTMLIFrameElement && frame.contentDocument) {
        patch(frame.contentWindow);
      }
    };
    w.document.addEventListener('load', onLoad, true);
  };
  patch(window);
})();"#;

/// Page-world helper that relays `DataTransfer.prototype.setData('text/plain', ...)` and
/// `navigator.clipboard.writeText`/`write` to the isolated world (`CLIPBOARD_ISOLATED_SCRIPT`), which enforces
/// `isTrusted` and `userActivation.isActive` before forwarding to GPUI.
pub(super) const CLIPBOARD_PAGE_SCRIPT: &str = r#"(() => {
  const patch = w => {
    if (!w) return;
    const onLoad = w.__rscodeCbPageLoad ??= e => {
      const frame = e.target;
      if (frame instanceof w.HTMLIFrameElement && frame.contentDocument) {
        patch(frame.contentWindow);
      }
    };
    w.document.addEventListener('load', onLoad, true);
    const pageState = w.__rscodeCbPageState ??= { active: null };
    const trackCopy = w.__rscodeCbPageCopy ??= e => {
      if (!e.isTrusted) return;
      pageState.active = e.clipboardData;
      w.setTimeout(() => {
        if (pageState.active === e.clipboardData) pageState.active = null;
      }, 0);
    };
    w.addEventListener('copy', trackCopy, true);
    w.addEventListener('cut', trackCopy, true);
    if (w.__rscodeCbPagePatched) return;
    w.__rscodeCbPagePatched = true;
    const isPlainText = type => {
      const norm = String(type).trim().toLowerCase().split(';')[0].trim();
      return norm === 'text/plain' || norm === 'text';
    };
    const origSetData = w.DataTransfer && w.DataTransfer.prototype.setData;
    if (origSetData) {
      w.DataTransfer.prototype.setData = function(type, data) {
        if (this === pageState.active && isPlainText(type)) {
          w.dispatchEvent(new w.CustomEvent('__rscode_cb_data', { detail: String(data) }));
        }
        return origSetData.apply(this, arguments);
      };
    }
    const origClearData = w.DataTransfer && w.DataTransfer.prototype.clearData;
    if (origClearData) {
      w.DataTransfer.prototype.clearData = function(type) {
        if (this === pageState.active && (type === undefined || isPlainText(type))) {
          w.dispatchEvent(new w.CustomEvent('__rscode_cb_clear'));
        }
        return origClearData.apply(this, arguments);
      };
    }
    const cb = w.navigator && w.navigator.clipboard;
    const seqState = w.__rscodeCbSeq ??= { next: 0, sent: 0 };
    const isActive = () => !!(w.navigator && w.navigator.userActivation && w.navigator.userActivation.isActive);
    if (cb && typeof cb.writeText === 'function') {
      const orig = cb.writeText.bind(cb);
      cb.writeText = text => {
        if (!isActive()) return orig(text);
        const seq = ++seqState.next;
        seqState.sent = seq;
        w.dispatchEvent(new w.CustomEvent('__rscode_cb_write', { detail: String(text) }));
        return Promise.resolve(orig(text)).catch(() => {});
      };
    }
    if (cb && typeof cb.write === 'function') {
      const orig = cb.write.bind(cb);
      cb.write = items => {
        if (!isActive()) return orig(items);
        const seq = ++seqState.next;
        for (const item of items || []) {
          if (item && item.types && item.types.includes('text/plain')) {
            item.getType('text/plain').then(blob => blob.text()).then(text => {
              if (seq > seqState.sent) {
                seqState.sent = seq;
                w.dispatchEvent(new w.CustomEvent('__rscode_cb_write', { detail: String(text) }));
              }
            }).catch(() => {});
            break;
          }
        }
        return Promise.resolve(orig(items)).catch(() => {});
      };
    }
  };
  patch(window);
})();"#;

thread_local! {
    /// What the next `sync` does: the views to paste into, and the newest text a page copied.
    static PENDING: RefCell<Pending> = RefCell::new(Pending::default());
    /// `bridged`, once GTK has a display.
    static BRIDGED: Cell<Option<bool>> = const { Cell::new(None) };
}

#[derive(Default)]
struct Pending {
    pastes: Vec<PendingPaste>,
    copied: Option<String>,
}

/// A queued Wayland paste bound to the exact committed document (`generation` and `uri`) that requested it.
struct PendingPaste {
    view: Weak<Offscreen>,
    generation: u64,
    uri: Option<String>,
    copied: Option<String>,
}

/// Pure predicate deciding whether a queued paste still targets the same committed document.
fn should_deliver_paste(committed: bool, current_generation: u64, current_uri: Option<&str>, queued_generation: u64, queued_uri: Option<&str>) -> bool {
    committed && current_generation == queued_generation && current_uri == queued_uri
}

/// Resolves what a queued Wayland paste delivers: text copied in the same `sync` cycle (before the compositor echoes
/// `wl_data_device.selection` back to GPUI), else GPUI's current clipboard offer.
fn paste_offer(same_run_copy: Option<&str>, read_gpui: impl FnOnce() -> Option<Offer>) -> Option<Offer> {
    same_run_copy.map(|text| Offer::Text(text.to_owned())).or_else(read_gpui)
}

/// Whether GTK's clipboard is apart from GPUI's: GDK on Wayland (`gdk::Display`'s type), whatever GPUI runs on.
pub(super) fn bridged() -> bool {
    BRIDGED.with(|bridged| match bridged.get() {
        Some(bridged) => bridged,
        None => {
            let Some(display) = gdk::Display::default() else { return false };
            let wayland = is_wayland(display.type_().name());
            bridged.set(Some(wayland));
            wayland
        }
    })
}

fn is_wayland(display_type: &str) -> bool {
    display_type == "GdkWaylandDisplay"
}

/// Queues `text` copied in a Wayland webview for `sync` to write to GPUI's clipboard.
pub(super) fn record_copy(text: String) {
    PENDING.with(|pending| pending.borrow_mut().copied = Some(text));
    pump::nudge_pump();
}

/// Pastes GPUI's clipboard into `view` at the next `sync`, which has the `App`, bound to `view`'s current document.
pub(super) fn paste(view: &Rc<Offscreen>) {
    if !view.committed.get() {
        return;
    }
    PENDING.with(|pending| {
        let mut pending = pending.borrow_mut();
        let copied = pending.copied.clone();
        pending.pastes.push(PendingPaste {
            view: Rc::downgrade(view),
            generation: view.document_generation.get(),
            uri: view.web.uri().map(|uri| uri.to_string()),
            copied,
        });
    });
    pump::nudge_pump();
}

/// Drops any queued pastes targeting `view` (e.g. when its inner document is being replaced).
pub(super) fn cancel_pastes(view: &Rc<Offscreen>) {
    PENDING.with(|pending| {
        pending.borrow_mut().pastes.retain(|queued| queued.view.upgrade().is_none_or(|queued_view| !Rc::ptr_eq(&queued_view, view)));
    });
}

/// Run by `pump_gtk` after GTK's events, with the `App`: hands GPUI the text a page copied, and pastes GPUI's
/// clipboard directly into each waiting view whose committed document has not changed since queueing.
pub(super) fn sync(cx: &mut App) {
    let (pastes, copied) = PENDING.with(|pending| {
        let mut pending = pending.borrow_mut();
        (std::mem::take(&mut pending.pastes), pending.copied.take())
    });
    if let Some(text) = &copied {
        cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
    }
    for queued in pastes {
        let Some(view) = queued.view.upgrade() else { continue };
        if !should_deliver_paste(view.committed.get(), view.document_generation.get(), view.web.uri().as_deref(), queued.generation, queued.uri.as_deref()) {
            continue;
        }
        let script = match paste_offer(queued.copied.as_deref().or(copied.as_deref()), || cx.read_from_clipboard().as_ref().and_then(Offer::of)) {
            None => continue,
            Some(Offer::Text(text)) => paste_script(None, Some(&text), queued.uri.as_deref()),
            Some(Offer::Image { mime, bytes }) => paste_script(Some((mime, &bytes)), None, queued.uri.as_deref()),
        };
        view.web.evaluate_javascript(&script, None, None, None::<&gio::Cancellable>, |_| {});
        pump::nudge_pump();
    }
}

/// The script, run in the host page, that dispatches a `ClipboardEvent('paste')` with an optional image `File` and
/// optional `text/plain` at the focused element of the content frame (`active-frame`, following nested same-origin
/// iframes and open shadow roots). Because a script-dispatched paste event has no browser default action, inserts
/// `text` via `execCommand('insertText')` when the page does not cancel the event.
pub(super) fn paste_script(image: Option<(&str, &[u8])>, text: Option<&str>, expected_uri: Option<&str>) -> String {
    let uri_guard = match expected_uri {
        Some(uri) => {
            let uri = serde_json::to_string(uri).expect("a URI string serializes");
            format!("  if (window.location.href !== {uri}) return;\n")
        }
        None => String::new(),
    };
    let image_line = match image {
        Some((mime, bytes)) => {
            let encoded = glib::base64_encode(bytes);
            let filename = match mime {
                "image/png" => "image.png",
                "image/jpeg" => "image.jpg",
                "image/webp" => "image.webp",
                "image/gif" => "image.gif",
                "image/bmp" => "image.bmp",
                _ => "image",
            };
            let mime = serde_json::to_string(mime).expect("a mime string serializes");
            format!("  data.items.add(new w.File([Uint8Array.from(w.atob('{encoded}'), c => c.charCodeAt(0))], '{filename}', {{ type: {mime} }}));\n")
        }
        None => String::new(),
    };
    let text = text.map_or("null".to_owned(), |text| serde_json::to_string(text).expect("a string serializes"));
    format!(
        r#"(() => {{
{uri_guard}  const hostFocused = document.activeElement;
  const frame = document.getElementById('active-frame');
  const useFrame = (!hostFocused || hostFocused === document.body || hostFocused.tagName === 'IFRAME') && frame && frame.contentWindow;
  let w = useFrame ? frame.contentWindow : window;
  let target = useFrame ? (w.document.activeElement || w.document.body) : (hostFocused || document.body);
  while (target) {{
    if (target.shadowRoot && target.shadowRoot.activeElement) {{
      target = target.shadowRoot.activeElement;
      continue;
    }}
    if (target.tagName === 'IFRAME' && target.contentWindow) {{
      try {{
        w = target.contentWindow;
        target = w.document.activeElement || w.document.body;
        continue;
      }} catch {{
        break;
      }}
    }}
    break;
  }}
  if (!target) return;
  const data = new w.DataTransfer();
{image_line}  const text = {text};
  if (text !== null) data.setData('text/plain', text);
  const pasted = target.dispatchEvent(new w.ClipboardEvent('paste', {{ clipboardData: data, bubbles: true, cancelable: true, composed: true }}));
  let focused = w.document.activeElement || w.document.body;
  while (focused && focused.shadowRoot && focused.shadowRoot.activeElement) focused = focused.shadowRoot.activeElement;
  if (pasted && text !== null && focused === target) w.document.execCommand('insertText', false, text);
}})()"#
    )
}

/// What GPUI's clipboard offers a Wayland webview: its text, else its image in the image's own format, else nothing.
#[derive(Debug, PartialEq)]
enum Offer {
    Text(String),
    Image { mime: &'static str, bytes: Vec<u8> },
}

impl Offer {
    fn of(item: &ClipboardItem) -> Option<Self> {
        if let Some(text) = item.text() {
            return Some(Offer::Text(text));
        }
        item.entries().iter().find_map(|entry| match entry {
            ClipboardEntry::Image(image) => Some(Offer::Image { mime: image.format.mime_type(), bytes: image.bytes.clone() }),
            _ => None,
        })
    }
}

#[cfg(test)]
mod tests {
    use gpui::{ClipboardEntry, ClipboardItem, Image, ImageFormat};

    use super::{CLIPBOARD_ISOLATED_SCRIPT, CLIPBOARD_PAGE_SCRIPT, Offer, is_wayland, paste_offer, paste_script, should_deliver_paste};

    #[test]
    fn only_gdks_wayland_display_has_a_clipboard_apart_from_gpuis() {
        assert!(is_wayland("GdkWaylandDisplay"));
        assert!(!is_wayland("GdkX11Display"));
    }

    #[test]
    fn gpui_clipboard_offers_text_else_image_else_nothing() {
        assert_eq!(Offer::of(&ClipboardItem { entries: Vec::new() }), None);
        let text = ClipboardItem::new_string("a\nb".into());
        assert_eq!(Offer::of(&text), Some(Offer::Text("a\nb".into())));
        // WSLg's Weston offers a Windows image (CF_DIB) as image/bmp only.
        let image = ClipboardItem { entries: vec![ClipboardEntry::Image(Image::from_bytes(ImageFormat::Bmp, b"BM".to_vec()))] };
        assert_eq!(Offer::of(&image), Some(Offer::Image { mime: "image/bmp", bytes: b"BM".to_vec() }));
    }

    #[test]
    fn paste_script_dispatches_paste_event_for_text_and_images() {
        let text_only = paste_script(None, Some("hello\nworld"), Some("https://example.invalid/index.html"));
        assert!(text_only.contains(r#"if (window.location.href !== "https://example.invalid/index.html") return;"#));
        assert!(!text_only.contains("new w.File"));
        assert!(text_only.contains(r#"const text = "hello\nworld";"#));
        assert!(text_only.contains("data.setData('text/plain', text)"));
        assert!(text_only.contains("execCommand('insertText', false, text)"));

        let image_only = paste_script(Some(("image/png", b"PNG")), None, None);
        assert!(!image_only.contains("window.location.href"));
        assert!(image_only.contains("new w.File"));
        assert!(image_only.contains("'image.png'"));
        assert!(image_only.contains("const text = null;"));
    }

    #[test]
    fn clipboard_scripts_isolate_handler_and_gate_on_trust_and_activation() {
        assert!(CLIPBOARD_ISOLATED_SCRIPT.contains("rscodeClipboard"));
        assert!(CLIPBOARD_ISOLATED_SCRIPT.contains("e.isTrusted"));
        assert!(CLIPBOARD_ISOLATED_SCRIPT.contains("userActivation"));
        assert!(CLIPBOARD_ISOLATED_SCRIPT.contains("frame.contentDocument"));
        assert!(CLIPBOARD_ISOLATED_SCRIPT.contains("addEventListener('copy', onCopy, true)"));
        assert!(CLIPBOARD_ISOLATED_SCRIPT.contains("if (e.defaultPrevented)"));
        assert!(CLIPBOARD_ISOLATED_SCRIPT.contains("entry.custom !== null"));
        assert!(!CLIPBOARD_PAGE_SCRIPT.contains("rscodeClipboard"));
        assert!(CLIPBOARD_PAGE_SCRIPT.contains("pageState.active = e.clipboardData;"));
        assert!(CLIPBOARD_PAGE_SCRIPT.contains("this === pageState.active && isPlainText(type)"));
        assert!(CLIPBOARD_PAGE_SCRIPT.contains("this === pageState.active && (type === undefined || isPlainText(type))"));
        assert!(CLIPBOARD_PAGE_SCRIPT.contains("cb.writeText"));
        assert!(CLIPBOARD_PAGE_SCRIPT.contains("frame.contentDocument"));
        assert!(CLIPBOARD_PAGE_SCRIPT.contains("if (!isActive()) return orig(text);"));
    }

    #[test]
    fn queued_paste_is_cancelled_on_navigation_or_content_change() {
        let uri = Some("https://example.invalid/index.html");
        assert!(should_deliver_paste(true, 3, uri, 3, uri), "unchanged committed document delivers paste");
        assert!(!should_deliver_paste(false, 3, uri, 3, uri), "uncommitted document cancels paste");
        assert!(!should_deliver_paste(true, 4, uri, 3, uri), "load start/commit or content replacement cancels paste");
        assert!(!should_deliver_paste(true, 3, Some("https://other.invalid/"), 3, uri), "URI change cancels paste");
    }

    #[test]
    fn same_run_copy_wins_over_stale_gpui_clipboard_on_paste() {
        let stale = || Some(Offer::Text("stale".into()));
        assert_eq!(paste_offer(Some("fresh"), stale), Some(Offer::Text("fresh".into())));
        assert_eq!(paste_offer(None, stale), Some(Offer::Text("stale".into())));
    }
}
