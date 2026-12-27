use std::sync::atomic::{AtomicBool, Ordering};

use native_tls::{Certificate, TlsConnector};
use schannel::cert_store::CertStoreBuilder;

use crate::ApiError;

static EXPLICIT_ROOTS: AtomicBool = AtomicBool::new(false);

/// Enable before creating clients on Wine. Wine 11.23 can report success
/// for a partial chain when the issuer is absent. This is a one-way opt-in
/// to an additional check for all subsequent HTTPS and WSS clients.
pub fn require_explicit_windows_roots() {
    EXPLICIT_ROOTS.store(true, Ordering::Release);
}

pub(super) fn connector() -> Result<Option<TlsConnector>, ApiError> {
    if !EXPLICIT_ROOTS.load(Ordering::Acquire) {
        return Ok(None);
    }
    let unavailable = || ApiError::transport_unavailable("client_build");
    let store = CertStoreBuilder::new()
        .read_only()
        .open_current_user("ROOT")
        .map_err(|_| unavailable())?;
    // native-tls on Schannel first applies the OS certificate and name
    // policy, then requires a chain member in this explicit root set.
    let mut tls = TlsConnector::builder();
    tls.disable_built_in_roots(true);
    for root in store.certs() {
        tls.add_root_certificate(Certificate::from_der(root.to_der()).map_err(|_| unavailable())?);
    }
    tls.build().map(Some).map_err(|_| unavailable())
}
