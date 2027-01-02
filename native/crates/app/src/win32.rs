//! Win32 window state and system certificate queries.

use gpui::Window;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GWL_EXSTYLE, GetWindowLongPtrW, HWND_NOTOPMOST, HWND_TOPMOST, IsIconic, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowPos, WS_EX_TOPMOST,
};

/// The HWND of a GPUI window; none on GPUI's test platform.
fn hwnd(window: &Window) -> Option<HWND> {
    match HasWindowHandle::window_handle(window).ok()?.as_raw() {
        RawWindowHandle::Win32(handle) => Some(handle.hwnd.get() as HWND),
        _ => None,
    }
}

/// Whether the Win32 window is minimized (`IsIconic`).
pub fn is_minimized(window: &Window) -> bool {
    // SAFETY: a live window's HWND.
    hwnd(window).is_some_and(|hwnd| unsafe { IsIconic(hwnd) } != 0)
}

/// Only a chain consisting of one system-trusted root can supply a trust anchor. Exporting an intermediate
/// from the CA store as a new root would omit the checks above it in the extension host.
fn trusted_root(error_status: u32, chain_count: u32, element_count: u32) -> bool {
    error_status == 0 && chain_count == 1 && element_count == 1
}

/// Ask the Windows chain engine to apply the local trust, time, distrust and server authentication policies.
/// Test builds never open the system store.
#[cfg(not(test))]
pub fn system_root_certificates_der() -> Vec<Vec<u8>> {
    use windows_sys::Win32::Security::Cryptography::{
        CERT_CHAIN_CACHE_ONLY_URL_RETRIEVAL, CERT_CHAIN_DISABLE_AUTH_ROOT_AUTO_UPDATE, CERT_CHAIN_PARA, CertCloseStore,
        CertEnumCertificatesInStore, CertFreeCertificateChain, CertGetCertificateChain, CertOpenSystemStoreW,
    };

    let mut certs = Vec::new();
    let name: Vec<_> = "ROOT".encode_utf16().chain([0]).collect();
    // SAFETY: name is NUL-terminated UTF-16 and lives through the call. The handle is closed once below.
    let store = unsafe { CertOpenSystemStoreW(0, name.as_ptr()) };
    if store.is_null() {
        return certs;
    }
    // szOID_PKIX_KP_SERVER_AUTH, the TLS server authentication enhanced key usage.
    let mut oid = *b"1.3.6.1.5.5.7.3.1\0";
    let mut usage = oid.as_mut_ptr();
    let mut parameters = CERT_CHAIN_PARA { cbSize: size_of::<CERT_CHAIN_PARA>() as u32, ..Default::default() };
    parameters.RequestedUsage.Usage.cUsageIdentifier = 1;
    parameters.RequestedUsage.Usage.rgpszUsageIdentifier = &mut usage;
    let flags = CERT_CHAIN_CACHE_ONLY_URL_RETRIEVAL | CERT_CHAIN_DISABLE_AUTH_ROOT_AUTO_UPDATE;
    let mut certificate = std::ptr::null();
    loop {
        // SAFETY: the open store owns the enumeration. Passing back the previous context releases it, including at the end.
        certificate = unsafe { CertEnumCertificatesInStore(store, certificate) };
        if certificate.is_null() {
            break;
        }
        let mut chain = Default::default();
        // SAFETY: the enumerated certificate, parameters, usage pointer and OID stay live through this synchronous
        // call. Null arguments select the default engine, current time and no additional store.
        let built = unsafe {
            CertGetCertificateChain(Default::default(), certificate, std::ptr::null(), Default::default(), &parameters, flags, std::ptr::null_mut(), &mut chain)
        };
        if built == 0 || chain.is_null() {
            continue;
        }
        // SAFETY: a successful chain context owns cChain simple-chain pointers until CertFreeCertificateChain.
        let trusted = unsafe {
            let chain = &*chain;
            let elements = if chain.cChain == 1 && !chain.rgpChain.is_null() && !(*chain.rgpChain).is_null() {
                (**chain.rgpChain).cElement
            } else {
                0
            };
            trusted_root(chain.TrustStatus.dwErrorStatus, chain.cChain, elements)
        };
        // SAFETY: the chain belongs to this loop iteration and is no longer borrowed.
        unsafe { CertFreeCertificateChain(chain) };
        if trusted {
            // SAFETY: enumeration keeps the certificate and cbCertEncoded bytes alive until the next iteration.
            unsafe {
                let record = &*certificate;
                if !record.pbCertEncoded.is_null() && record.cbCertEncoded > 0 {
                    certs.push(std::slice::from_raw_parts(record.pbCertEncoded, record.cbCertEncoded as usize).to_vec());
                }
            }
        }
    }
    // SAFETY: this is the one close of the open store, after the enumeration released its final context.
    unsafe { CertCloseStore(store, 0) };
    certs
}

/// Chromium's HWNDMessageHandler `SetAlwaysOnTop` reads it back from the extended style.
pub fn is_always_on_top(window: &Window) -> bool {
    // SAFETY: a live window's HWND.
    hwnd(window).is_some_and(|hwnd| unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32 & WS_EX_TOPMOST != 0)
}

pub fn set_always_on_top(window: &Window, on_top: bool) {
    let hwnd = hwnd(window).expect("Windows windows are Win32 windows");
    let after = if on_top { HWND_TOPMOST } else { HWND_NOTOPMOST };
    // SAFETY: a live window's HWND; only the z-order changes.
    unsafe { SetWindowPos(hwnd, after, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE) };
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_a_trusted_single_certificate_chain_can_supply_a_tls_root() {
        use windows_sys::Win32::Security::Cryptography::{
            CERT_TRUST_IS_EXPLICIT_DISTRUST, CERT_TRUST_IS_NOT_TIME_VALID, CERT_TRUST_IS_NOT_VALID_FOR_USAGE,
            CERT_TRUST_IS_REVOKED, CERT_TRUST_IS_UNTRUSTED_ROOT, CERT_TRUST_REVOCATION_STATUS_UNKNOWN,
        };
        assert!(super::trusted_root(0, 1, 1));
        assert!(!super::trusted_root(0, 1, 2));
        assert!(!super::trusted_root(0, 0, 0));
        assert!(!super::trusted_root(0, 2, 1));
        for error in [
            CERT_TRUST_IS_EXPLICIT_DISTRUST, CERT_TRUST_IS_NOT_TIME_VALID, CERT_TRUST_IS_NOT_VALID_FOR_USAGE,
            CERT_TRUST_IS_REVOKED, CERT_TRUST_IS_UNTRUSTED_ROOT, CERT_TRUST_REVOCATION_STATUS_UNKNOWN,
        ] {
            assert!(!super::trusted_root(error, 1, 1));
        }
    }
}
