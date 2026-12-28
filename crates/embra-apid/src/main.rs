//! embra-apid — gRPC + REST API gateway for embraOS.

mod config;
mod grpc;
mod rest;
mod proxy;

use config::ApidConfig;
use grpc::EmbraApiImpl;
use proxy::BackendConnections;

use embra_common::proto::apid::embra_api_server::EmbraApiServer;
use tonic::transport::Server as TonicServer;
use tracing::info;

/// The default log filter: this crate and every other at INFO. `RUST_LOG`
/// overrides it (`log_filter`). A bare `tracing_subscriber::fmt::init()`
/// read `RUST_LOG` too, and when it was unset — embrad sets it for no
/// child — fell back to ERROR alone, so the log embrad captured for this
/// service stayed empty on the image.
const DEFAULT_LOG_DIRECTIVE: &str = "info";

/// The filter `main` installs: `RUST_LOG` when it is set and parses,
/// otherwise the default.
fn log_filter() -> tracing_subscriber::EnvFilter {
    log_filter_from(std::env::var("RUST_LOG").ok().as_deref())
}

fn log_filter_from(rust_log: Option<&str>) -> tracing_subscriber::EnvFilter {
    rust_log
        .and_then(|spec| tracing_subscriber::EnvFilter::try_new(spec).ok())
        .unwrap_or_else(|| tracing_subscriber::EnvFilter::new(DEFAULT_LOG_DIRECTIVE))
}

/// The callers the gateway takes, by their certificates, in the handshake:
/// the web console and the console.
pub(crate) const CALLERS: &[&str] = &["embra-web", "embra-console"];

fn gateway_callers() -> embra_common::tls::Callers {
    embra_common::tls::Callers::Only(CALLERS.iter().map(|service| service.to_string()).collect())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // The subscriber never prints its own complaint: that is an eprintln!, a
    // panic when the log stream refuses a write (a full tmpfs, a dead console).
    tracing_subscriber::fmt().with_env_filter(log_filter()).with_ansi(false).log_internal_errors(false).init();
    let config = ApidConfig::from_args();

    info!("embra-apid starting (gRPC={}, REST={})", config.grpc_listen(), config.rest_port);

    let backends = BackendConnections::new(
        config.brain_addr,
        config.trust_addr,
    );

    // gRPC server: loopback unless `--grpc-bind` says otherwise
    // (`ApidConfig::grpc_bind`), over TLS with the certificate the trust
    // service mints for this service's name under `localhost`, and to the
    // web console and the console alone (`CALLERS`): a caller that shows
    // another certificate, or none, is refused in the handshake.
    let grpc_addr: std::net::SocketAddr = config.grpc_listen().parse()?;
    let grpc_service = EmbraApiImpl::new(backends.clone());
    let trust = embra_common::tls::Trust { address: config.trust_addr, ..embra_common::tls::Trust::os() };
    let identity = embra_common::tls::own_identity(&trust, "embra-apid", embra_common::proto::trust::CertRole::Server)
        .await
        .map_err(|e| anyhow::anyhow!("the gateway has no certificate to serve with: {e}"))?;
    let listener = tokio::net::TcpListener::bind(grpc_addr).await?;
    let connections = embra_common::tls::serving(listener, &trust.authority()?, &identity, gateway_callers())?;

    let grpc_handle = tokio::spawn(async move {
        info!("gRPC server listening on {} over TLS, to {}", grpc_addr, CALLERS.join(" "));
        TonicServer::builder()
            .add_service(
                // PutMedia requests from embra-web carry raw image bytes.
                EmbraApiServer::new(grpc_service)
                    .max_decoding_message_size(embra_common::GRPC_MAX_MESSAGE_BYTES),
            )
            .serve_with_incoming(connections)
            .await
            .expect("gRPC server failed");
    });

    // REST server: every interface, so that the build guides can check a
    // boot from the host through QEMU's forward of this port with
    // `/health`, which is all it answers (`rest.rs`).
    let rest_addr: std::net::SocketAddr = format!("0.0.0.0:{}", config.rest_port).parse()?;
    let rest_router = rest::build_router();

    let rest_handle = tokio::spawn(async move {
        info!("REST server listening on {}", rest_addr);
        let listener = tokio::net::TcpListener::bind(rest_addr).await.expect("REST bind failed");
        embra_common::open_port::answer(listener, embra_common::open_port::Places::new(rest::KEEPS), rest_router).await;
    });

    // Wait for either server to exit (shouldn't happen)
    tokio::select! {
        _ = grpc_handle => { info!("gRPC server exited"); }
        _ = rest_handle => { info!("REST server exited"); }
    }

    Ok(())
}

#[cfg(test)]
mod caller_tests {
    use embra_common::tls::test_support::{TestCa, Usage, caller_through, stand_in_service};
    use embra_common::tls::{self, Identity};

    /// The gateway takes the web console's certificate and the console's,
    /// and no other caller's: the brain's, the swarm service's, its own, a
    /// client with none, or the web console's under another CA. And the
    /// gateway serves over TLS with these callers.
    #[tokio::test]
    async fn the_gateway_answers_the_web_console_and_the_console_and_no_other_caller() {
        assert_eq!(super::CALLERS, ["embra-web", "embra-console"]);
        let ca = TestCa::new();
        let gateway = stand_in_service(&ca, "embra-apid", super::gateway_callers()).await;
        let through = |identity: Option<Identity>| {
            let config = tls::client_config(&ca.authority(), identity.as_ref(), tls::ALPN_H2).unwrap();
            caller_through(tls::channel(config, gateway, "embra-apid", Some(std::time::Duration::from_secs(10))))
        };
        for caller in ["embra-web", "embra-console"] {
            assert_eq!(through(Some(ca.service(caller, Usage::Client))).await.unwrap(), caller);
        }
        for other in ["embra-brain", "embra-swarmd", "embra-apid"] {
            assert!(through(Some(ca.service(other, Usage::Client))).await.is_err(), "{other}");
        }
        assert!(through(None).await.is_err(), "no certificate");
        assert!(through(Some(TestCa::new().service("embra-web", Usage::Client))).await.is_err(), "another CA's");
        let code = include_str!("main.rs");
        let code = code.split("\n#[cfg(test)]\nmod ").next().unwrap();
        assert!(code.contains("embra_common::tls::serving(listener, &trust.authority()?, &identity, gateway_callers())?;") && code.contains(".serve_with_incoming(connections)"), "main serves over TLS with the list");
        assert!(code.contains("embra_common::tls::own_identity(&trust, \"embra-apid\", embra_common::proto::trust::CertRole::Server)"), "as itself, a server");
        assert!(!code.contains(".serve(grpc_addr)"), "never in plain text");
    }
}

#[cfg(test)]
mod log_filter_tests {
    use super::log_filter_from;
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    /// A writer the subscriber under test appends to.
    #[derive(Clone, Default)]
    struct Sink(Arc<Mutex<Vec<u8>>>);

    impl Write for Sink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// The lines a subscriber built like `main`'s writes under a filter,
    /// with the sink in place of stderr.
    fn logged_under(rust_log: Option<&str>, emit: impl FnOnce()) -> String {
        let sink = Sink::default();
        let writer = sink.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_env_filter(log_filter_from(rust_log))
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish();
        tracing::subscriber::with_default(subscriber, emit);
        String::from_utf8(sink.0.lock().unwrap().clone()).unwrap()
    }

    /// Without `RUST_LOG`, the crate's INFO lines are written and nothing
    /// quieter; another crate's warnings still reach the log. The bare
    /// `fmt::init()` wrote ERROR alone here, and the service's log on the
    /// image was empty.
    #[test]
    fn the_default_filter_passes_the_crates_info_lines_and_nothing_quieter() {
        let out = logged_under(None, || {
            tracing::info!(target: "embra_apid", "an info line of the service");
            tracing::debug!(target: "embra_apid", "a debug line of the service");
            tracing::warn!(target: "h2::proto", "another crate's warning");
            tracing::debug!(target: "h2::proto", "another crate's debug line");
        });
        assert!(out.contains("an info line of the service"), "{out}");
        assert!(!out.contains("a debug line of the service"), "{out}");
        assert!(out.contains("another crate's warning"), "{out}");
        assert!(!out.contains("another crate's debug line"), "{out}");
    }

    /// `RUST_LOG` wins when it parses; one that does not falls back to the
    /// default instead of silencing the service.
    #[test]
    fn rust_log_overrides_the_default_and_an_unparseable_one_falls_back() {
        let out = logged_under(Some("embra_apid=debug"), || {
            tracing::debug!(target: "embra_apid", "a debug line of the service");
        });
        assert!(out.contains("a debug line of the service"), "{out}");
        let out = logged_under(Some("=not a directive="), || {
            tracing::info!(target: "embra_apid", "still logged");
        });
        assert!(out.contains("still logged"), "{out}");
    }
}
