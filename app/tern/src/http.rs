//! The HTTP agent for Stencil's services (the issuer, the build service,
//! the signed manifests): one agent everything that talks to them takes, so
//! they share one way of connecting.

use std::time::Duration;

use ureq::tls::{RootCerts, TlsConfig, TlsProvider};

mod tcp;

/// Each request's budget for the first response bytes (connecting within
/// 10 s of it).
pub(crate) const RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);

/// The HTTP agent for Stencil (the issuer, the updater): rustls with the
/// platform's trust store, connecting within 10 s, non-2xx statuses as
/// responses, redirects not followed, over TCP connections that read an
/// answer the server reset after rather than fail ([`tcp`]). `total`
/// bounds each request, headers and body (`None`: only the body, within an
/// hour: a download).
pub(crate) fn agent(total: Option<Duration>) -> ureq::Agent {
	let tls = TlsConfig::builder()
		.provider(TlsProvider::Rustls)
		.root_certs(RootCerts::PlatformVerifier)
		.build();
	let config = ureq::Agent::config_builder()
		.tls_config(tls)
		.timeout_global(total)
		.timeout_connect(Some(Duration::from_secs(10)))
		.timeout_recv_response(Some(RESPONSE_TIMEOUT))
		.timeout_recv_body(total.is_none().then_some(Duration::from_hours(1)))
		.http_status_as_error(false)
		.max_redirects(0)
		.user_agent(format!("Tern/{}", crate::VERSION))
		.build();
	ureq::Agent::with_parts(config, tcp::connector(), stencil_thread::ureq::Resolver)
}
