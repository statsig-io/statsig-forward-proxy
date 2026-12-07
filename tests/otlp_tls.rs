use async_trait::async_trait;
use opentelemetry::metrics::MeterProvider;
use opentelemetry_otlp::{
    tonic_types::transport::{Certificate, ClientTlsConfig},
    MetricExporter, Protocol, WithExportConfig, WithTonicConfig,
};
use opentelemetry_proto::tonic::collector::metrics::v1::{
    metrics_service_server::{MetricsService, MetricsServiceServer},
    ExportMetricsServiceRequest, ExportMetricsServiceResponse,
};
use opentelemetry_proto::tonic::metrics::v1::metric;
use opentelemetry_sdk::metrics::SdkMeterProvider;
use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};
use statsig_forward_proxy::otlp::build_metrics_exporter;
use std::time::Duration;
use tokio::{
    net::TcpListener,
    sync::{mpsc, oneshot},
};
use tokio_stream::wrappers::TcpListenerStream;
use tonic_otel::transport::{Identity, Server, ServerTlsConfig};

#[derive(Debug)]
struct Receiver(mpsc::UnboundedSender<ExportMetricsServiceRequest>);

#[tokio::test]
async fn plaintext_ipv6_exporter_builds_without_tls_configuration() {
    temp_env::with_vars(
        [
            ("OTEL_EXPORTER_OTLP_ENDPOINT", None::<&str>),
            ("OTEL_EXPORTER_OTLP_METRICS_ENDPOINT", None),
            ("OTEL_EXPORTER_OTLP_CERTIFICATE", None),
            ("OTEL_EXPORTER_OTLP_METRICS_CERTIFICATE", None),
        ],
        || build_metrics_exporter(Protocol::Grpc, Some("http://[::1]:4317")),
    )
    .expect("plaintext IPv6 must not construct a TLS server name");
}

#[tokio::test]
async fn plaintext_exporters_ignore_unreadable_ca_files() {
    for endpoint in [
        None,
        Some("http://127.0.0.1:4317"),
        Some("http://[::1]:4317"),
    ] {
        temp_env::with_vars(
            [
                ("OTEL_EXPORTER_OTLP_ENDPOINT", None),
                ("OTEL_EXPORTER_OTLP_METRICS_ENDPOINT", None),
                ("OTEL_EXPORTER_OTLP_CERTIFICATE", Some("/does/not/exist")),
                (
                    "OTEL_EXPORTER_OTLP_METRICS_CERTIFICATE",
                    Some("/also/not/present"),
                ),
            ],
            || build_metrics_exporter(Protocol::Grpc, endpoint),
        )
        .expect("plaintext exporters must not load CA files, including the default endpoint");
    }
}

#[tokio::test]
async fn tls_configuration_follows_the_effective_endpoint_scheme() {
    let http = "http://[::1]:4317";
    let https = "https://localhost:4317";
    for (explicit, metrics, general, tls) in [
        (Some(http), Some(https), Some(https), false),
        (Some(https), Some(http), Some(http), true),
        (None, Some(http), Some(https), false),
        (None, Some(https), Some(http), true),
        (Some(""), Some(https), Some(http), true),
        (None, None, Some(http), false),
        (None, None, Some(https), true),
    ] {
        let exporter = temp_env::with_vars(
            [
                ("OTEL_EXPORTER_OTLP_ENDPOINT", general),
                ("OTEL_EXPORTER_OTLP_METRICS_ENDPOINT", metrics),
                ("OTEL_EXPORTER_OTLP_CERTIFICATE", Some("/does/not/exist")),
                ("OTEL_EXPORTER_OTLP_METRICS_CERTIFICATE", None),
            ],
            || build_metrics_exporter(Protocol::Grpc, explicit),
        );
        if tls {
            assert!(
                matches!(
                    exporter,
                    Err(opentelemetry_otlp::ExporterBuildError::InvalidConfig { .. })
                ),
                "HTTPS must load and validate its configured CA file"
            );
        } else {
            exporter.expect("the selected plaintext endpoint must ignore TLS configuration");
        }
    }
}

#[async_trait]
impl MetricsService for Receiver {
    async fn export(
        &self,
        request: tonic_otel::Request<ExportMetricsServiceRequest>,
    ) -> Result<tonic_otel::Response<ExportMetricsServiceResponse>, tonic_otel::Status> {
        self.0.send(request.into_inner()).unwrap();
        Ok(tonic_otel::Response::new(
            ExportMetricsServiceResponse::default(),
        ))
    }
}

// All keys are generated in memory for this test. Nothing is installed in the
// machine trust store, included in the production binary, or sent off loopback.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn grpc_tls_exports_only_with_a_trusted_ca_and_matching_hostname() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut ca_params = CertificateParams::new(vec![]).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca_key = KeyPair::generate().unwrap();
    let ca = ca_params.self_signed(&ca_key).unwrap();
    let key = KeyPair::generate().unwrap();
    let leaf = CertificateParams::new(vec!["localhost".into()])
        .unwrap()
        .signed_by(&key, &ca, &ca_key)
        .unwrap();
    let ca_dir = tempfile::tempdir().unwrap();
    let ca_path = ca_dir.path().join("ca.pem");
    std::fs::write(&ca_path, ca.pem()).unwrap();
    let ca_path = ca_path.to_str().unwrap();

    // Direct upstream configuration is the fixture's positive control. The
    // following cases then exercise the same builder used by the proxy.
    for (case, hostname, general_ca, metrics_ca, expected_success) in [
        ("control", "localhost", None, None, true),
        (
            "metrics CA",
            "localhost",
            Some("/does/not/exist"),
            Some(ca_path),
            true,
        ),
        ("general CA", "localhost", Some(ca_path), None, true),
        ("empty override", "localhost", Some(ca_path), Some(""), true),
        ("unknown issuer", "localhost", None, None, false),
        ("wrong hostname", "127.0.0.1", None, Some(ca_path), false),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!(
            "https://{hostname}:{}",
            listener.local_addr().unwrap().port()
        );
        let (sender, mut requests) = mpsc::unbounded_channel();
        let (shutdown, stopped) = oneshot::channel();
        let server = tokio::spawn(
            Server::builder()
                .tls_config(
                    ServerTlsConfig::new()
                        .identity(Identity::from_pem(leaf.pem(), key.serialize_pem())),
                )
                .unwrap()
                .add_service(MetricsServiceServer::new(Receiver(sender)))
                .serve_with_incoming_shutdown(TcpListenerStream::new(listener), async {
                    let _ = stopped.await;
                }),
        );
        let exporter = temp_env::with_vars(
            [
                ("OTEL_EXPORTER_OTLP_ENDPOINT", None),
                ("OTEL_EXPORTER_OTLP_METRICS_ENDPOINT", None),
                ("OTEL_EXPORTER_OTLP_CERTIFICATE", general_ca),
                ("OTEL_EXPORTER_OTLP_METRICS_CERTIFICATE", metrics_ca),
                ("OTEL_EXPORTER_OTLP_METRICS_TIMEOUT", Some("2000")),
            ],
            || {
                if case == "control" {
                    MetricExporter::builder()
                        .with_tonic()
                        .with_endpoint(&endpoint)
                        .with_tls_config(
                            ClientTlsConfig::new().ca_certificate(Certificate::from_pem(ca.pem())),
                        )
                        .build()
                        .unwrap()
                } else {
                    build_metrics_exporter(Protocol::Grpc, Some(&endpoint)).unwrap()
                }
            },
        );
        let provider = SdkMeterProvider::builder()
            .with_periodic_exporter(exporter)
            .build();
        provider
            .meter("tls.test")
            .u64_counter("tls.export.count")
            .build()
            .add(7, &[]);
        // force_flush waits for the actual export acknowledgement, not merely
        // TCP connection or a TLS ClientHello.
        let flushed = provider.force_flush();
        if expected_success {
            assert!(flushed.is_ok(), "{case}: {flushed:?}");
            let request = tokio::time::timeout(Duration::from_secs(3), requests.recv())
                .await
                .unwrap()
                .unwrap();
            let sum = request
                .resource_metrics
                .iter()
                .flat_map(|r| &r.scope_metrics)
                .flat_map(|s| &s.metrics)
                .find_map(|m| match &m.data {
                    Some(metric::Data::Sum(sum)) if m.name == "tls.export.count" => Some(sum),
                    _ => None,
                })
                .expect("receiver must accept the actual counter");
            assert_eq!(sum.data_points.len(), 1, "{case}");
            assert_eq!(
                sum.data_points[0].value,
                Some(opentelemetry_proto::tonic::metrics::v1::number_data_point::Value::AsInt(7)),
                "{case}"
            );
        } else {
            assert!(flushed.is_err(), "{case} must reject the export");
            assert!(
                requests.try_recv().is_err(),
                "{case} must not reach the receiver"
            );
        }
        let _ = provider.shutdown();
        shutdown.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(3), server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}

#[tokio::test]
async fn unreadable_ca_file_fails_without_disclosing_its_path() {
    let sensitive_path = "/missing/synthetic-sensitive-path.pem";
    let error = temp_env::with_vars(
        [
            ("OTEL_EXPORTER_OTLP_CERTIFICATE", Some(sensitive_path)),
            ("OTEL_EXPORTER_OTLP_METRICS_CERTIFICATE", None),
        ],
        || build_metrics_exporter(Protocol::Grpc, Some("https://localhost:4317")),
    )
    .expect_err("a configured but unreadable CA must not be silently ignored");
    assert!(error.to_string().contains("OTEL_EXPORTER_OTLP_CERTIFICATE"));
    assert!(!error.to_string().contains(sensitive_path));
}

#[tokio::test]
async fn invalid_ca_file_is_rejected_instead_of_falling_back() {
    let file = tempfile::NamedTempFile::new().unwrap();
    for contents in [
        "",
        "synthetic-sensitive-content",
        "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n",
    ] {
        std::fs::write(file.path(), contents).unwrap();
        let error = temp_env::with_vars(
            [
                ("OTEL_EXPORTER_OTLP_CERTIFICATE", Some("/does/not/exist")),
                (
                    "OTEL_EXPORTER_OTLP_METRICS_CERTIFICATE",
                    file.path().to_str(),
                ),
            ],
            || build_metrics_exporter(Protocol::Grpc, Some("https://localhost:4317")),
        )
        .expect_err("an invalid signal-specific CA must not fall back to another trust source");
        let error = error.to_string();
        assert!(error.starts_with("OTEL_EXPORTER_OTLP_METRICS_CERTIFICATE:"));
        assert!(!error.contains("synthetic-sensitive-content"));
    }
}
