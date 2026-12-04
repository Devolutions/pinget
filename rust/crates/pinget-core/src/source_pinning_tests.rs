use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};

use super::{
    Repository, RepositoryOptions, SourceKind, SourceRecord, SourceSigningPinKind, SourceSigningPinOptions,
    SourceStore, homebrew_source, merge_source_cache_metadata,
};

static TEMP_ID: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "pinget-source-pin-{label}-{}-{}",
        std::process::id(),
        TEMP_ID.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).expect("create temp test dir");
    path
}

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../../tests/fixtures/signatures")
        .join(name)
}

struct StubHttpServer {
    addr: SocketAddr,
    running: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl StubHttpServer {
    fn start(routes: Vec<(String, u16, Vec<u8>)>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback server");
        let addr = listener.local_addr().expect("local addr");
        let running = Arc::new(AtomicBool::new(true));
        let thread_running = Arc::clone(&running);
        let handle = thread::spawn(move || {
            while thread_running.load(Ordering::SeqCst) {
                let Ok((mut stream, _)) = listener.accept() else {
                    continue;
                };
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
                let mut req = Vec::new();
                let mut buf = [0u8; 4096];
                while !String::from_utf8_lossy(&req).contains("\r\n\r\n") {
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => req.extend_from_slice(&buf[..n]),
                    }
                }
                let text = String::from_utf8_lossy(&req);
                let first_line = text.lines().next().unwrap_or_default();
                let mut parts = first_line.split_whitespace();
                let method = parts.next().unwrap_or("GET");
                let path = parts.next().unwrap_or("/");
                if let Some((_, status, body)) = routes.iter().find(|(p, _, _)| p == path) {
                    let reason = if *status == 200 { "OK" } else { "Not Found" };
                    let header = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nETag: \"v1\"\r\nx-ms-meta-sourceversion: 1.0.0.0\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(header.as_bytes());
                    if method != "HEAD" {
                        let _ = stream.write_all(body);
                    }
                } else {
                    let _ =
                        stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                }
            }
        });
        Self {
            addr,
            running,
            handle: Some(handle),
        }
    }

    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }
}

impl Drop for StubHttpServer {
    fn drop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
        let _ = std::net::TcpStream::connect(self.addr);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[test]
fn normalize_cert_thumbprint_accepts_sha256_and_sha1_and_rejects_invalid() {
    let sha256_raw = "SHA256:AB:CD-EF 0123456789abcdef0123456789abcdef0123456789abcdef0123456789";
    assert_eq!(
        homebrew_source::normalize_cert_thumbprint(sha256_raw).expect("valid sha256"),
        "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789"
    );

    let sha1_raw = "sha1:01:23:45:67:89:AB:CD:EF:01:23:45:67:89:AB:CD:EF:01:23:45:67";
    assert_eq!(
        homebrew_source::normalize_cert_thumbprint(sha1_raw).expect("valid sha1"),
        "0123456789abcdef0123456789abcdef01234567"
    );

    assert!(homebrew_source::normalize_cert_thumbprint("").is_err());
    assert!(homebrew_source::normalize_cert_thumbprint("sha256:0123456789abcdef0123456789abcdef01234567").is_err());
    assert!(
        homebrew_source::normalize_cert_thumbprint(
            "sha1:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
        )
        .is_err()
    );
    assert!(homebrew_source::normalize_cert_thumbprint("zzzz").is_err());
}

#[test]
fn normalize_artifact_signing_publisher_id_strips_prefixes_and_rejects_invalid() {
    assert_eq!(
        homebrew_source::normalize_artifact_signing_publisher_id("285218949.549339218.252840042.443064405")
            .expect("bare publisher ID"),
        "285218949.549339218.252840042.443064405"
    );
    assert_eq!(
        homebrew_source::normalize_artifact_signing_publisher_id(
            "1.3.6.1.4.1.311.97.285218949.549339218.252840042.443064405"
        )
        .expect("public trust OID"),
        "285218949.549339218.252840042.443064405"
    );
    assert_eq!(
        homebrew_source::normalize_artifact_signing_publisher_id("1.3.6.1.4.1.311.97.1.3.1.42.99")
            .expect("private trust OID"),
        "42.99"
    );
    assert_eq!(
        homebrew_source::normalize_artifact_signing_publisher_id("1.3.6.1.4.1.311.97.1.2.7.8")
            .expect("public trust test OID"),
        "7.8"
    );
    assert!(homebrew_source::normalize_artifact_signing_publisher_id("1.3.6.1.4.1.311.97.1.0").is_err());
    assert!(homebrew_source::normalize_artifact_signing_publisher_id("1.3.6.1.4.1.311.97.1.4.1.123").is_err());
    assert!(homebrew_source::normalize_artifact_signing_publisher_id("abc.def").is_err());
    assert!(homebrew_source::normalize_artifact_signing_publisher_id("").is_err());
}

#[test]
fn source_store_round_trips_pins_and_preserves_them_across_mirror_merge() {
    let legacy_json = r#"{
        "sources": [
            {
                "name": "legacy",
                "kind": "PreIndexed",
                "arg": "https://packages.example.com/feed",
                "identifier": "legacy",
                "trustLevel": "Trusted",
                "explicit": false,
                "priority": 0
            }
        ]
    }"#;
    let legacy: SourceStore = serde_json::from_str(legacy_json).expect("deserialize legacy store");
    assert!(!legacy.sources[0].has_signing_pins());
    assert!(legacy.sources[0].cert_thumbprints.is_empty());
    assert!(legacy.sources[0].artifact_signing_publisher_ids.is_empty());

    let mut prior = legacy.clone();
    prior.sources[0].cert_thumbprints = vec!["a".repeat(64)];
    prior.sources[0].artifact_signing_publisher_ids = vec!["1.2.3.4".to_owned()];
    prior.sources[0].publisher = Some("CN=Example".to_owned());
    prior.sources[0].trusted_ca = vec!["C:\\ca\\root.cer".to_owned()];

    let mut target = legacy;
    merge_source_cache_metadata(&mut target, &prior);
    assert_eq!(target.sources[0].cert_thumbprints, prior.sources[0].cert_thumbprints);
    assert_eq!(
        target.sources[0].artifact_signing_publisher_ids,
        prior.sources[0].artifact_signing_publisher_ids
    );
    assert_eq!(target.sources[0].publisher, prior.sources[0].publisher);
    assert_eq!(target.sources[0].trusted_ca, prior.sources[0].trusted_ca);
}

#[test]
fn preindexed_thumbprint_pinning_verifies_matching_and_rejects_mismatch_unsigned_and_expired() {
    let signed_bytes = fs::read(fixture("signed.msix")).expect("read signed.msix");
    let unsigned_bytes = fs::read(fixture("unsigned.msix")).expect("read unsigned.msix");
    let expired_bytes = fs::read(fixture("expired.msix")).expect("read expired.msix");
    let root_cer = fixture("root.cer");

    let inspected = homebrew_source::inspect_and_verify_for_auto_pin(
        &fixture("signed.msix"),
        &signed_bytes,
        SourceKind::PreIndexed,
        None,
        &[root_cer.to_string_lossy().into_owned()],
    )
    .expect("inspect signed fixture");
    assert_eq!(inspected.pin.pin_kind, SourceSigningPinKind::CertificateSha256);
    let sha256_pin = inspected.pin.signer_sha256_thumbprint;
    let sha1_pin = inspected.pin.signer_sha1_thumbprint;

    let server = StubHttpServer::start(vec![
        ("/good/source2.msix".to_owned(), 200, signed_bytes.clone()),
        ("/good-sha1/source2.msix".to_owned(), 200, signed_bytes.clone()),
        ("/unsigned/source2.msix".to_owned(), 200, unsigned_bytes),
        ("/unsigned/source.msix".to_owned(), 200, signed_bytes),
        ("/expired/source2.msix".to_owned(), 200, expired_bytes),
    ]);

    let app_root = temp_dir("thumbprint-preindexed");
    let mut repo = Repository::open_with_options(RepositoryOptions::new(app_root.clone())).expect("open repo");

    // Pin by SHA-256 without explicit --trusted-ca (pinned leaf trust).
    repo.add_source_with_signing_pins_unvalidated(
        "pinned-sha256",
        &format!("{}/good", server.url()),
        SourceKind::PreIndexed,
        Some("Trusted"),
        false,
        0,
        Some(&SourceSigningPinOptions {
            cert_thumbprints: vec![format!("sha256:{}", sha256_pin.to_ascii_uppercase())],
            ..Default::default()
        }),
    )
    .expect("add sha256 pinned source");
    let results = repo
        .update_sources(Some("pinned-sha256"))
        .expect("update pinned-sha256");
    assert!(results[0].success, "expected success: {:?}", results[0]);

    // Pin by SHA-1 with explicit --trusted-ca.
    repo.add_source_with_signing_pins_unvalidated(
        "pinned-sha1",
        &format!("{}/good-sha1", server.url()),
        SourceKind::PreIndexed,
        Some("Trusted"),
        false,
        0,
        Some(&SourceSigningPinOptions {
            cert_thumbprints: vec![sha1_pin],
            trusted_ca: vec![root_cer.clone()],
            ..Default::default()
        }),
    )
    .expect("add sha1 pinned source");
    let sha1_results = repo.update_sources(Some("pinned-sha1")).expect("update pinned-sha1");
    assert!(sha1_results[0].success, "expected success: {:?}", sha1_results[0]);

    // Wrong thumbprint must fail.
    repo.add_source_with_signing_pins_unvalidated(
        "wrong-pin",
        &format!("{}/good?variant=wrong", server.url()),
        SourceKind::PreIndexed,
        Some("Trusted"),
        false,
        0,
        Some(&SourceSigningPinOptions {
            cert_thumbprints: vec!["0".repeat(64)],
            trusted_ca: vec![root_cer],
            ..Default::default()
        }),
    )
    .expect("add wrong-pin source");
    let wrong_results = repo.update_sources(Some("wrong-pin")).expect("update wrong-pin");
    assert!(!wrong_results[0].success, "wrong thumbprint must fail");

    // HTTP 200 unsigned source2.msix must fail and MUST NOT fall back to signed source.msix.
    repo.add_source_with_signing_pins_unvalidated(
        "unsigned-feed",
        &format!("{}/unsigned", server.url()),
        SourceKind::PreIndexed,
        Some("Trusted"),
        false,
        0,
        Some(&SourceSigningPinOptions {
            cert_thumbprints: vec![sha256_pin],
            ..Default::default()
        }),
    )
    .expect("add unsigned-feed");
    let unsigned_results = repo
        .update_sources(Some("unsigned-feed"))
        .expect("update unsigned-feed");
    assert!(!unsigned_results[0].success, "unsigned source2.msix must fail");

    // Expired untimestamped MSIX must fail even if thumbprint matches.
    let expired_der = psign_core::verify_msix_signature_without_trust(
        &fs::read(fixture("expired.msix")).expect("read expired.msix"),
        "msix",
    )
    .expect("bound expired signer");
    let expired_sha256 = psign_core::cert_der_sha256_hex(&expired_der);
    repo.add_source_with_signing_pins_unvalidated(
        "expired-feed",
        &format!("{}/expired", server.url()),
        SourceKind::PreIndexed,
        Some("Trusted"),
        false,
        0,
        Some(&SourceSigningPinOptions {
            cert_thumbprints: vec![expired_sha256],
            ..Default::default()
        }),
    )
    .expect("add expired-feed");
    let expired_results = repo.update_sources(Some("expired-feed")).expect("update expired-feed");
    assert!(
        !expired_results[0].success,
        "expired untimestamped cert must fail even when thumbprint matches"
    );

    let _ = fs::remove_dir_all(app_root);
}

#[test]
fn auto_pin_on_source_add_and_edit_works_and_fails_closed_when_untrusted() {
    let signed_bytes = fs::read(fixture("signed.msix")).expect("read signed.msix");
    let root_cer = fixture("root.cer");
    let server = StubHttpServer::start(vec![("/feed/source2.msix".to_owned(), 200, signed_bytes)]);

    let app_root = temp_dir("auto-pin");
    let mut repo = Repository::open_with_options(RepositoryOptions::new(app_root.clone())).expect("open repo");

    // Untrusted cert without --trusted-ca must fail closed and NOT add the source.
    let err = repo
        .add_source_with_signing_pins_unvalidated(
            "untrusted-auto",
            &format!("{}/feed", server.url()),
            SourceKind::PreIndexed,
            None,
            false,
            0,
            Some(&SourceSigningPinOptions {
                auto_pin: true,
                ..Default::default()
            }),
        )
        .expect_err("auto-pin on untrusted cert without trusted_ca must fail closed");
    assert!(err.to_string().contains("auto-pin"), "{err:#}");
    assert!(
        !repo.list_sources().iter().any(|s| s.name == "untrusted-auto"),
        "failed auto-pin must not leave source registered"
    );

    // Reject auto-pin on REST and reject combining --auto-pin with explicit pins.
    assert!(
        repo.add_source_with_signing_pins_unvalidated(
            "rest-pin",
            "https://packages.example.com/rest",
            SourceKind::Rest,
            None,
            false,
            0,
            Some(&SourceSigningPinOptions {
                auto_pin: true,
                ..Default::default()
            }),
        )
        .is_err()
    );
    assert!(
        repo.add_source_with_signing_pins_unvalidated(
            "conflict-pin",
            &format!("{}/feed", server.url()),
            SourceKind::PreIndexed,
            None,
            false,
            0,
            Some(&SourceSigningPinOptions {
                auto_pin: true,
                cert_thumbprints: vec!["a".repeat(64)],
                ..Default::default()
            }),
        )
        .is_err()
    );

    // Valid --auto-pin with --trusted-ca succeeds, pins SHA-256, and caches the verified index.
    let pinned = repo
        .add_source_with_signing_pins_unvalidated(
            "auto-feed",
            &format!("{}/feed", server.url()),
            SourceKind::PreIndexed,
            None,
            false,
            0,
            Some(&SourceSigningPinOptions {
                trusted_ca: vec![root_cer],
                auto_pin: true,
                ..Default::default()
            }),
        )
        .expect("auto-pin with trusted root should succeed")
        .expect("auto-pin should return pin details");
    assert_eq!(pinned.pin_kind, SourceSigningPinKind::CertificateSha256);
    assert_eq!(pinned.pin_value, pinned.signer_sha256_thumbprint);
    assert_eq!(pinned.pin_value.len(), 64);

    let stored = repo
        .list_sources()
        .into_iter()
        .find(|s| s.name == "auto-feed")
        .expect("stored auto-pinned source");
    assert_eq!(stored.cert_thumbprints, vec![pinned.pin_value.clone()]);
    assert_eq!(stored.etag.as_deref(), Some("\"v1\""));
    assert_eq!(stored.source_version.as_deref(), Some("1.0.0.0"));

    // Editing pins clears cached HTTP validators so the next update re-verifies.
    repo.edit_source_with_signing_pins(
        "auto-feed",
        None,
        None,
        Some(&SourceSigningPinOptions {
            cert_thumbprints: vec![pinned.signer_sha1_thumbprint.clone()],
            ..Default::default()
        }),
        false,
    )
    .expect("edit pin to sha1");
    let after_edit = repo
        .list_sources()
        .into_iter()
        .find(|s| s.name == "auto-feed")
        .expect("stored after edit");
    assert_eq!(after_edit.cert_thumbprints, vec![pinned.signer_sha1_thumbprint]);
    assert!(after_edit.etag.is_none());
    assert!(after_edit.source_version.is_none());

    // Clearing signing pins removes thumbprints and publisher IDs.
    repo.edit_source_with_signing_pins("auto-feed", None, None, None, true)
        .expect("clear signing pins");
    let after_clear = repo
        .list_sources()
        .into_iter()
        .find(|s| s.name == "auto-feed")
        .expect("stored after clear");
    assert!(after_clear.cert_thumbprints.is_empty());
    assert!(after_clear.artifact_signing_publisher_ids.is_empty());

    let _ = fs::remove_dir_all(app_root);
}

#[test]
fn homebrew_verify_msix_enforces_thumbprint_and_publisher_id_pins() {
    let signed_path = fixture("signed.msix");
    let signed_bytes = fs::read(&signed_path).expect("read signed.msix");
    let root_cer = fixture("root.cer").to_string_lossy().into_owned();
    let inspected = homebrew_source::inspect_and_verify_for_auto_pin(
        &signed_path,
        &signed_bytes,
        SourceKind::HomebrewPreIndexed,
        Some("CN=Pinget Signer"),
        std::slice::from_ref(&root_cer),
    )
    .expect("inspect homebrew fixture");

    let mut source = SourceRecord {
        name: "homebrew".to_owned(),
        kind: SourceKind::HomebrewPreIndexed,
        arg: "https://packages.example.test/brew".to_owned(),
        identifier: "homebrew".to_owned(),
        trust_level: "Trusted".to_owned(),
        explicit: false,
        priority: 0,
        last_update: None,
        source_version: None,
        etag: None,
        last_modified: None,
        publisher: Some("CN=Pinget Signer".to_owned()),
        trusted_ca: vec![root_cer],
        cert_thumbprints: vec![inspected.pin.signer_sha256_thumbprint],
        artifact_signing_publisher_ids: Vec::new(),
    };
    homebrew_source::verify_msix(&signed_path, &source).expect("matching thumbprint pin should succeed");

    source.cert_thumbprints = vec!["f".repeat(64)];
    assert!(
        homebrew_source::verify_msix(&signed_path, &source).is_err(),
        "mismatched thumbprint must fail"
    );

    source.cert_thumbprints.clear();
    source.artifact_signing_publisher_ids = vec!["285218949.549339218.252840042.443064405".to_owned()];
    assert!(
        homebrew_source::verify_msix(&signed_path, &source).is_err(),
        "non-Artifact-Signing cert must fail publisher ID pin"
    );
}
