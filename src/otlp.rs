use opentelemetry_otlp::{
    tonic_types::transport::ClientTlsConfig, ExporterBuildError, MetricExporter, Protocol,
    WithExportConfig, WithTonicConfig, OTEL_EXPORTER_OTLP_ENDPOINT,
    OTEL_EXPORTER_OTLP_METRICS_ENDPOINT,
};
use rustls::pki_types::{pem::PemObject, CertificateDer};
use tonic::codegen::http::{uri::Scheme, Uri};

fn grpc_endpoint(endpoint: Option<&str>) -> String {
    // Match opentelemetry-otlp 0.32's TonicExporterBuilder::resolve_endpoint,
    // including its treatment of empty explicit values versus empty env values.
    endpoint
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| std::env::var(OTEL_EXPORTER_OTLP_METRICS_ENDPOINT).ok())
        .or_else(|| std::env::var(OTEL_EXPORTER_OTLP_ENDPOINT).ok())
        .unwrap_or_else(|| "http://localhost:4317".into())
}

fn grpc_trust_roots() -> Result<rustls::RootCertStore, ExporterBuildError> {
    // Enabling the dependency feature alone does not select these roots in
    // opentelemetry-otlp's Endpoint::from_shared channel construction.
    let mut roots =
        rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    for name in [
        "OTEL_EXPORTER_OTLP_METRICS_CERTIFICATE",
        "OTEL_EXPORTER_OTLP_CERTIFICATE",
    ] {
        if let Some(path) = std::env::var_os(name).filter(|path| !path.is_empty()) {
            let invalid = || ExporterBuildError::InvalidConfig {
                name: name.into(),
                reason: "expected a readable PEM CA certificate file".into(),
            };
            // Avoid including file contents or paths in exporter errors.
            let pem = std::fs::read(path).map_err(|_| invalid())?;
            let mut custom_roots = rustls::RootCertStore::empty();
            for cert in CertificateDer::pem_slice_iter(&pem) {
                custom_roots
                    .add(cert.map_err(|_| invalid())?)
                    .map_err(|_| invalid())?;
            }
            if custom_roots.is_empty() {
                return Err(invalid());
            }
            roots.roots.extend(custom_roots.roots);
            break; // Signal-specific settings take precedence over general ones.
        }
    }
    Ok(roots)
}

pub fn build_metrics_exporter(
    protocol: Protocol,
    endpoint: Option<&str>,
) -> Result<MetricExporter, ExporterBuildError> {
    match protocol {
        Protocol::Grpc => {
            let endpoint = grpc_endpoint(endpoint);
            let uri = endpoint.parse::<Uri>().map_err(|error| {
                ExporterBuildError::InvalidUri(endpoint.clone(), error.to_string())
            })?;
            let mut builder = MetricExporter::builder()
                .with_tonic()
                .with_protocol(Protocol::Grpc)
                .with_endpoint(endpoint);
            if uri.scheme() == Some(&Scheme::HTTPS) {
                builder = builder.with_tls_config(
                    ClientTlsConfig::new().trust_anchors(grpc_trust_roots()?.roots),
                );
            }
            builder.build()
        }
        Protocol::HttpBinary | Protocol::HttpJson => {
            let mut builder = MetricExporter::builder()
                .with_http()
                .with_protocol(protocol);
            if let Some(endpoint) = endpoint {
                builder = builder.with_endpoint(endpoint);
            }
            builder.build()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grpc_endpoint_preserves_upstream_precedence() {
        for (explicit, metrics, general, expected) in [
            (
                Some("http://explicit:4317"),
                Some("https://metrics:4317"),
                Some("https://general:4317"),
                "http://explicit:4317",
            ),
            (
                None,
                Some("https://metrics:4317"),
                Some("http://general:4317"),
                "https://metrics:4317",
            ),
            (
                Some(""),
                Some("http://metrics:4317"),
                Some("https://general:4317"),
                "http://metrics:4317",
            ),
            (None, None, Some("http://[::1]:4317"), "http://[::1]:4317"),
            (None, None, None, "http://localhost:4317"),
            (None, Some(""), Some("http://general:4317"), ""),
            (None, None, Some(""), ""),
        ] {
            let actual = temp_env::with_vars(
                [
                    (OTEL_EXPORTER_OTLP_METRICS_ENDPOINT, metrics),
                    (OTEL_EXPORTER_OTLP_ENDPOINT, general),
                ],
                || grpc_endpoint(explicit),
            );
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn default_grpc_trust_store_can_build_a_verifier() {
        let roots = temp_env::with_vars(
            [
                ("OTEL_EXPORTER_OTLP_CERTIFICATE", None::<&str>),
                ("OTEL_EXPORTER_OTLP_METRICS_CERTIFICATE", None),
            ],
            || grpc_trust_roots().unwrap(),
        );
        // An empty store (the original failure) cannot construct a verifier.
        rustls::client::WebPkiServerVerifier::builder_with_provider(
            std::sync::Arc::new(roots),
            std::sync::Arc::new(rustls::crypto::ring::default_provider()),
        )
        .build()
        .expect("the default gRPC channel must have usable trust anchors");
    }
}
