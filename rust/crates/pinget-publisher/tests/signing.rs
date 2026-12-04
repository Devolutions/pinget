//! End-to-end tests for built-in in-process MSIX code signing via `psign-signing`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use pinget_publisher::{
    BuildOptions, PackageOptions, PublishOptions, SigningOptions, build, doctor, package, publish, sign_msix,
    verify_published_destination,
};
use psign_signing::test_pki::{
    CodeSigningCertSpec, GeneratedCertMaterial, RootCaSpec, TlsServerCertSpec, encode_pfx_der, generate_root_ca,
    issue_code_signing_cert, issue_tls_server_cert, load_ca_issuer_from_pfx,
};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("pinget-signing-{label}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp test dir");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct EphemeralPki {
    root_cer: PathBuf,
    pfx_path: PathBuf,
    password: String,
    publisher: String,
    leaf: GeneratedCertMaterial,
    tls_pfx_path: PathBuf,
    wrong_subject_pfx_path: PathBuf,
    untrusted_root_cer: PathBuf,
}

impl EphemeralPki {
    fn generate(root_dir: &Path) -> Self {
        let pki_dir = root_dir.join("pki");
        fs::create_dir_all(&pki_dir).expect("create pki dir");
        let publisher = "CN=Pinget Rust Signing Test".to_owned();
        let password = "ephemeral-secret-pass!".to_owned();

        let root_ca = generate_root_ca(&RootCaSpec {
            subject: "CN=Pinget Rust Test Root CA".to_owned(),
            validity_days: 365,
            key_bits: 2048,
        })
        .expect("generate test root CA");
        let root_pfx = encode_pfx_der(&root_ca, &password).expect("encode root PFX");
        let ca_issuer = load_ca_issuer_from_pfx(&root_pfx, &password).expect("load CA issuer");

        let leaf = issue_code_signing_cert(
            &ca_issuer,
            &CodeSigningCertSpec {
                subject: publisher.clone(),
                validity_days: 30,
                key_bits: 2048,
                extra_eku_oids: Vec::new(),
            },
        )
        .expect("issue code signing cert");

        let wrong_subject = issue_code_signing_cert(
            &ca_issuer,
            &CodeSigningCertSpec {
                subject: "CN=Someone Else".to_owned(),
                validity_days: 30,
                key_bits: 2048,
                extra_eku_oids: Vec::new(),
            },
        )
        .expect("issue wrong-subject code signing cert");

        let tls_leaf = issue_tls_server_cert(
            &ca_issuer,
            &TlsServerCertSpec {
                subject: Some(publisher.clone()),
                dns_names: vec!["localhost".to_owned()],
                ip_addresses: Vec::new(),
                validity_days: 30,
                key_bits: 2048,
            },
        )
        .expect("issue TLS cert without code signing EKU");

        let untrusted_root = generate_root_ca(&RootCaSpec {
            subject: "CN=Untrusted Other Root CA".to_owned(),
            validity_days: 365,
            key_bits: 2048,
        })
        .expect("generate untrusted root CA");

        let root_cer = pki_dir.join("root.cer");
        let pfx_path = pki_dir.join("codesign.pfx");
        let tls_pfx_path = pki_dir.join("tls.pfx");
        let wrong_subject_pfx_path = pki_dir.join("wrong-subject.pfx");
        let untrusted_root_cer = pki_dir.join("untrusted-root.cer");

        fs::write(&root_cer, &root_ca.cert_der).expect("write root.cer");
        fs::write(&pfx_path, encode_pfx_der(&leaf, &password).expect("encode leaf PFX")).expect("write codesign.pfx");
        fs::write(
            &tls_pfx_path,
            encode_pfx_der(&tls_leaf, &password).expect("encode TLS PFX"),
        )
        .expect("write tls.pfx");
        fs::write(
            &wrong_subject_pfx_path,
            encode_pfx_der(&wrong_subject, &password).expect("encode wrong-subject PFX"),
        )
        .expect("write wrong-subject.pfx");
        fs::write(&untrusted_root_cer, &untrusted_root.cert_der).expect("write untrusted-root.cer");

        Self {
            root_cer,
            pfx_path,
            password,
            publisher,
            leaf,
            tls_pfx_path,
            wrong_subject_pfx_path,
            untrusted_root_cer,
        }
    }

    fn pfx_signing_options(&self) -> SigningOptions {
        SigningOptions {
            pfx: Some(self.pfx_path.clone()),
            password: Some(self.password.clone()),
            ..Default::default()
        }
    }
}

fn create_state(root: &Path) -> (PathBuf, String) {
    let manifests = root.join("manifests");
    let state = root.join("state");
    fs::create_dir_all(&manifests).expect("create manifests dir");
    fs::write(
        manifests.join("Example.App.yaml"),
        "PackageIdentifier: Example.App\n\
         PackageVersion: 1.0.0\n\
         PackageLocale: en-US\n\
         Publisher: Example\n\
         PackageName: Example App\n\
         License: MIT\n\
         ShortDescription: Example app\n\
         Installers:\n\
           - Architecture: x64\n\
             InstallerType: zip\n\
             InstallerUrl: https://example.com/app-1.0.0.zip\n\
             InstallerSha256: 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\n\
         ManifestType: singleton\n\
         ManifestVersion: 1.6.0\n",
    )
    .expect("write manifest");
    let built = build(&BuildOptions {
        input: manifests,
        state: state.clone(),
    })
    .expect("build snapshot");
    (state, built.build_id)
}

#[test]
fn single_step_inline_publish_signs_and_verifies_without_external_tool() {
    let temp = TempDir::new("single-step");
    let pki = EphemeralPki::generate(&temp.path);
    let (state, build_id) = create_state(&temp.path);
    let destination = temp.path.join("public");

    let report = publish(&PublishOptions {
        state,
        build_id: Some(build_id.clone()),
        destination: destination.clone(),
        msix: None,
        name: Some("Pinget.Test.SingleStep".to_owned()),
        publisher: Some(pki.publisher.clone()),
        version: Some("1.0.0.0".to_owned()),
        unsigned_development: false,
        psign_tool: None,
        trusted_ca: vec![pki.root_cer.clone()],
        signing: Some(pki.pfx_signing_options()),
    })
    .expect("single-step signed publish should succeed");

    assert!(report.valid);
    assert!(!report.unsigned_development);
    assert_eq!(report.build_id, build_id);
    assert!(destination.join("source2.msix").is_file());

    let verified = verify_published_destination(&destination, None, &[pki.root_cer])
        .expect("published destination should verify with trusted root");
    assert!(verified.valid);

    let untrusted = verify_published_destination(&destination, None, &[pki.untrusted_root_cer])
        .expect_err("published destination must reject untrusted root");
    assert!(untrusted.to_string().contains("trust"), "{untrusted}");
}

#[test]
fn package_with_signing_writes_signed_msix_and_rejects_invalid_certs() {
    let temp = TempDir::new("package-signed");
    let pki = EphemeralPki::generate(&temp.path);
    let (state, build_id) = create_state(&temp.path);

    let wrong_subject_msix = temp.path.join("wrong-subject.msix");
    let wrong_subject_err = package(&PackageOptions {
        state: state.clone(),
        build_id: Some(build_id.clone()),
        msix: wrong_subject_msix.clone(),
        name: "Pinget.Test.SignedPackage".to_owned(),
        publisher: pki.publisher.clone(),
        version: "1.0.0.0".to_owned(),
        destination: None,
        signing: Some(SigningOptions {
            pfx: Some(pki.wrong_subject_pfx_path.clone()),
            password: Some(pki.password.clone()),
            ..Default::default()
        }),
    })
    .expect_err("wrong certificate subject must fail at package time");
    assert!(
        wrong_subject_err.to_string().contains("does not match --publisher"),
        "{wrong_subject_err}"
    );
    assert!(!wrong_subject_msix.exists());

    let no_eku_msix = temp.path.join("no-eku.msix");
    let no_eku_err = package(&PackageOptions {
        state: state.clone(),
        build_id: Some(build_id.clone()),
        msix: no_eku_msix.clone(),
        name: "Pinget.Test.SignedPackage".to_owned(),
        publisher: pki.publisher.clone(),
        version: "1.0.0.0".to_owned(),
        destination: None,
        signing: Some(SigningOptions {
            pfx: Some(pki.tls_pfx_path.clone()),
            password: Some(pki.password.clone()),
            ..Default::default()
        }),
    })
    .expect_err("certificate without Code Signing EKU must fail at package time");
    assert!(
        no_eku_err.to_string().to_ascii_lowercase().contains("code-signing")
            || no_eku_err.to_string().to_ascii_lowercase().contains("code signing"),
        "{no_eku_err}"
    );
    assert!(!no_eku_msix.exists());

    let signed_msix = temp.path.join("signed.msix");
    let pkg = package(&PackageOptions {
        state: state.clone(),
        build_id: Some(build_id.clone()),
        msix: signed_msix.clone(),
        name: "Pinget.Test.SignedPackage".to_owned(),
        publisher: pki.publisher.clone(),
        version: "1.0.0.0".to_owned(),
        destination: None,
        signing: Some(pki.pfx_signing_options()),
    })
    .expect("signed package should succeed");
    assert!(pkg.msix_path.is_file());

    let destination = temp.path.join("public");
    let published = publish(&PublishOptions {
        state,
        build_id: Some(build_id),
        destination: destination.clone(),
        msix: Some(signed_msix),
        unsigned_development: false,
        trusted_ca: vec![pki.root_cer.clone()],
        ..Default::default()
    })
    .expect("publish should accept MSIX signed by package");
    assert!(published.valid);
    verify_published_destination(&destination, None, &[pki.root_cer]).expect("verify published destination");
}

#[test]
fn publish_with_unsigned_msix_and_inline_signing_preserves_original_file() {
    let temp = TempDir::new("unsigned-plus-sign");
    let pki = EphemeralPki::generate(&temp.path);
    let (state, build_id) = create_state(&temp.path);
    let unsigned_msix = temp.path.join("unsigned.msix");

    package(&PackageOptions {
        state: state.clone(),
        build_id: Some(build_id.clone()),
        msix: unsigned_msix.clone(),
        name: "Pinget.Test.SignOnPublish".to_owned(),
        publisher: pki.publisher.clone(),
        version: "1.0.0.0".to_owned(),
        destination: None,
        signing: None,
    })
    .expect("package unsigned MSIX");
    let original_bytes = fs::read(&unsigned_msix).expect("read unsigned bytes");

    let destination = temp.path.join("public");
    let published = publish(&PublishOptions {
        state: state.clone(),
        build_id: Some(build_id.clone()),
        destination: destination.clone(),
        msix: Some(unsigned_msix.clone()),
        unsigned_development: false,
        trusted_ca: vec![pki.root_cer.clone()],
        signing: Some(pki.pfx_signing_options()),
        ..Default::default()
    })
    .expect("publish with unsigned --msix and inline signing should succeed");
    assert!(published.valid);
    assert_eq!(
        fs::read(&unsigned_msix).expect("read original bytes after publish"),
        original_bytes,
        "publish must not mutate caller's input --msix"
    );

    // Passing an already-signed MSIX together with signing options must be rejected.
    let signed_msix = temp.path.join("already-signed.msix");
    fs::copy(destination.join("source2.msix"), &signed_msix).expect("copy signed msix");
    let err = publish(&PublishOptions {
        state,
        build_id: Some(build_id),
        destination: temp.path.join("public2"),
        msix: Some(signed_msix),
        unsigned_development: false,
        trusted_ca: vec![pki.root_cer.clone()],
        signing: Some(pki.pfx_signing_options()),
        ..Default::default()
    })
    .expect_err("already-signed --msix with signing options must fail");
    assert!(err.to_string().contains("already signed"), "{err}");
}

#[test]
fn sign_msix_validates_options_redacts_secrets_and_supports_portable_cert_store() {
    let temp = TempDir::new("sign-and-store");
    let pki = EphemeralPki::generate(&temp.path);
    let (state, build_id) = create_state(&temp.path);

    // Non-MSIX extension rejected.
    let txt = temp.path.join("not-msix.txt");
    fs::write(&txt, b"hello").expect("write txt");
    let ext_err = sign_msix(&txt, &pki.pfx_signing_options()).expect_err("non-msix must fail");
    assert!(ext_err.to_string().contains("MSIX-family"), "{ext_err}");

    let target = temp.path.join("standalone.msix");
    package(&PackageOptions {
        state: state.clone(),
        build_id: Some(build_id.clone()),
        msix: target.clone(),
        name: "Pinget.Test.StandaloneSign".to_owned(),
        publisher: pki.publisher.clone(),
        version: "1.0.0.0".to_owned(),
        destination: None,
        signing: None,
    })
    .expect("package unsigned MSIX");

    // Windows mode rejected cleanly.
    let win_mode_err = sign_msix(
        &target,
        &SigningOptions {
            mode: Some("windows".to_owned()),
            pfx: Some(pki.pfx_path.clone()),
            password: Some(pki.password.clone()),
            ..Default::default()
        },
    )
    .expect_err("windows mode must fail");
    assert!(
        win_mode_err.to_string().contains("psign-tool --mode windows"),
        "{win_mode_err}"
    );

    // Multiple providers rejected.
    let multi_err = sign_msix(
        &target,
        &SigningOptions {
            pfx: Some(pki.pfx_path.clone()),
            cert_sha1: Some(pki.leaf.summary.thumbprint_sha1.clone()),
            ..Default::default()
        },
    )
    .expect_err("multiple providers must fail");
    assert!(
        multi_err.to_string().contains("Multiple signing providers"),
        "{multi_err}"
    );

    // Orphan options rejected.
    let orphan_err = sign_msix(
        &target,
        &SigningOptions {
            password: Some("super-secret-value".to_owned()),
            ..Default::default()
        },
    )
    .expect_err("orphan password must fail");
    assert!(
        orphan_err.to_string().contains("--password requires --pfx"),
        "{orphan_err}"
    );

    // Debug output redacts secrets.
    let secret_opts = SigningOptions {
        pfx: Some(pki.pfx_path.clone()),
        password: Some("super-secret-value".to_owned()),
        azure_key_vault_client_secret: Some("akv-secret-value".to_owned()),
        artifact_signing_access_token: Some("as-token-value".to_owned()),
        ..Default::default()
    };
    let debug = format!("{secret_opts:?}");
    assert!(!debug.contains("super-secret-value"), "{debug}");
    assert!(!debug.contains("akv-secret-value"), "{debug}");
    assert!(!debug.contains("as-token-value"), "{debug}");

    // Portable cert store signing via --cert-sha1 + --cert-store-dir succeeds end-to-end.
    let store_dir = temp.path.join("cert-store");
    let my_store = store_dir.join("CurrentUser").join("MY");
    fs::create_dir_all(&my_store).expect("create store dir");
    let sha1 = pki.leaf.summary.thumbprint_sha1.to_ascii_uppercase();
    fs::write(my_store.join(format!("{sha1}.der")), &pki.leaf.cert_der).expect("write store cert");
    fs::write(my_store.join(format!("{sha1}.key")), &pki.leaf.private_key_pem).expect("write store key");

    let sign_report = sign_msix(
        &target,
        &SigningOptions {
            cert_sha1: Some(sha1.to_ascii_lowercase()),
            cert_store_dir: Some(store_dir),
            digest: Some("sha256".to_owned()),
            ..Default::default()
        },
    )
    .expect("portable cert-store signing should succeed");
    assert!(sign_report.signed);
    assert_eq!(sign_report.digest_algorithm, "sha256");
    assert!(!sign_report.timestamped);
    assert_eq!(sign_report.signing_backend, "psign-signing");

    let destination = temp.path.join("public-store");
    publish(&PublishOptions {
        state,
        build_id: Some(build_id),
        destination: destination.clone(),
        msix: Some(target),
        unsigned_development: false,
        trusted_ca: vec![pki.root_cer.clone()],
        ..Default::default()
    })
    .expect("publish should accept MSIX signed via portable cert store");
    verify_published_destination(&destination, None, &[pki.root_cer]).expect("verify published destination");
}

#[test]
fn doctor_reports_bundled_code_signing_backend() {
    let report = doctor();
    assert!(report.signed_publish);
    assert!(report.built_in_signing_available);
    assert!(report.psign_tool_path.is_none());
    assert_eq!(report.code_signing_backend, "psign-signing");
    assert_eq!(report.signature_verification_backend, "psign-core");
}

#[test]
fn artifact_signing_publisher_id_pinning_and_auto_pin_work_end_to_end() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::thread;

    use pinget_core::{Repository, RepositoryOptions, SourceKind, SourceRecord};
    use psign_core::{MsixRecommendedPin, verify_msix_for_pinning};

    let temp = TempDir::new("artifact-signing-pin");
    let (state, build_id) = create_state(&temp.path);
    let publisher_dn = "CN=Pinget Artifact Signing Test".to_owned();
    let publisher_id = "123456.789012.345678";
    let password = "ephemeral-acs-secret!".to_owned();

    let root_ca = generate_root_ca(&RootCaSpec {
        subject: "CN=Pinget Private Trust Test Root CA".to_owned(),
        validity_days: 365,
        key_bits: 2048,
    })
    .expect("generate private trust root CA");
    let root_pfx = encode_pfx_der(&root_ca, &password).expect("encode root PFX");
    let ca_issuer = load_ca_issuer_from_pfx(&root_pfx, &password).expect("load CA issuer");
    let root_cer = temp.path.join("private-root.cer");
    fs::write(&root_cer, &root_ca.cert_der).expect("write private-root.cer");

    let acs_leaf = issue_code_signing_cert(
        &ca_issuer,
        &CodeSigningCertSpec {
            subject: publisher_dn.clone(),
            validity_days: 30,
            key_bits: 2048,
            extra_eku_oids: vec![format!("1.3.6.1.4.1.311.97.1.3.1.{publisher_id}")],
        },
    )
    .expect("issue Private Trust Artifact Signing leaf");
    let acs_pfx = temp.path.join("acs-leaf.pfx");
    fs::write(&acs_pfx, encode_pfx_der(&acs_leaf, &password).expect("encode acs PFX")).expect("write acs-leaf.pfx");

    let ci_leaf = issue_code_signing_cert(
        &ca_issuer,
        &CodeSigningCertSpec {
            subject: publisher_dn.clone(),
            validity_days: 30,
            key_bits: 2048,
            extra_eku_oids: vec![format!("1.3.6.1.4.1.311.97.1.4.1.{publisher_id}")],
        },
    )
    .expect("issue CI policy leaf");
    let ci_pfx = temp.path.join("ci-leaf.pfx");
    fs::write(&ci_pfx, encode_pfx_der(&ci_leaf, &password).expect("encode ci PFX")).expect("write ci-leaf.pfx");

    let acs_msix = temp.path.join("acs-source2.msix");
    package(&PackageOptions {
        state: state.clone(),
        build_id: Some(build_id.clone()),
        msix: acs_msix.clone(),
        name: "Pinget.Test.AcsSource".to_owned(),
        publisher: publisher_dn.clone(),
        version: "1.0.0.0".to_owned(),
        destination: None,
        signing: Some(SigningOptions {
            pfx: Some(acs_pfx),
            password: Some(password.clone()),
            ..Default::default()
        }),
    })
    .expect("package & sign Private Trust Artifact Signing MSIX");

    let ci_msix = temp.path.join("ci-source2.msix");
    package(&PackageOptions {
        state,
        build_id: Some(build_id),
        msix: ci_msix.clone(),
        name: "Pinget.Test.AcsCiSource".to_owned(),
        publisher: publisher_dn,
        version: "1.0.0.0".to_owned(),
        destination: None,
        signing: Some(SigningOptions {
            pfx: Some(ci_pfx),
            password: Some(password),
            ..Default::default()
        }),
    })
    .expect("package & sign CI policy MSIX");

    let acs_bytes = fs::read(&acs_msix).expect("read acs msix");
    let ci_bytes = fs::read(&ci_msix).expect("read ci msix");

    // Auto-pin inspection recommends ArtifactSigningPublisherId for the Private Trust Artifact Signing MSIX.
    let verified = verify_msix_for_pinning(&acs_bytes, "msix", std::slice::from_ref(&root_cer))
        .expect("verify Private Trust Artifact Signing MSIX for pinning");
    assert_eq!(
        verified.recommended_pin,
        MsixRecommendedPin::ArtifactSigningPublisherId(publisher_id.to_owned())
    );
    assert!(
        verify_msix_for_pinning(&ci_bytes, "msix", std::slice::from_ref(&root_cer)).is_err(),
        "Private Trust CI Policy EKU must be rejected for code signing"
    );

    // Serve both MSIX files over loopback HTTP and verify pinget-core Repository::update_sources enforcement.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("addr");
    let running = Arc::new(AtomicBool::new(true));
    let thread_running = Arc::clone(&running);
    let routes = [
        ("/acs/source2.msix".to_owned(), acs_bytes),
        ("/ci/source2.msix".to_owned(), ci_bytes),
    ];
    let server_handle = thread::spawn(move || {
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
            let path = text
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .unwrap_or("/");
            if let Some((_, body)) = routes.iter().find(|(p, _)| p == path) {
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(hdr.as_bytes());
                let _ = stream.write_all(body);
            } else {
                let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            }
        }
    });

    let client_root = temp.path.join("client");
    fs::create_dir_all(&client_root).expect("create client root");
    let sources_json = serde_json::json!({
        "sources": [
            SourceRecord {
                name: "acs-ok".to_owned(),
                kind: SourceKind::PreIndexed,
                arg: format!("http://{addr}/acs"),
                identifier: "acs-ok".to_owned(),
                trust_level: "Trusted".to_owned(),
                explicit: false,
                priority: 0,
                last_update: None,
                source_version: None,
                etag: None,
                last_modified: None,
                publisher: None,
                trusted_ca: vec![root_cer.to_string_lossy().into_owned()],
                cert_thumbprints: Vec::new(),
                artifact_signing_publisher_ids: vec![publisher_id.to_owned()],
            },
            SourceRecord {
                name: "acs-wrong-id".to_owned(),
                kind: SourceKind::PreIndexed,
                arg: format!("http://{addr}/acs"),
                identifier: "acs-wrong-id".to_owned(),
                trust_level: "Trusted".to_owned(),
                explicit: false,
                priority: 0,
                last_update: None,
                source_version: None,
                etag: None,
                last_modified: None,
                publisher: None,
                trusted_ca: vec![root_cer.to_string_lossy().into_owned()],
                cert_thumbprints: Vec::new(),
                artifact_signing_publisher_ids: vec!["999.888.777".to_owned()],
            },
            SourceRecord {
                name: "acs-ci-rejected".to_owned(),
                kind: SourceKind::PreIndexed,
                arg: format!("http://{addr}/ci"),
                identifier: "acs-ci-rejected".to_owned(),
                trust_level: "Trusted".to_owned(),
                explicit: false,
                priority: 0,
                last_update: None,
                source_version: None,
                etag: None,
                last_modified: None,
                publisher: None,
                trusted_ca: vec![root_cer.to_string_lossy().into_owned()],
                cert_thumbprints: Vec::new(),
                artifact_signing_publisher_ids: vec![publisher_id.to_owned()],
            },
        ]
    });
    fs::write(
        client_root.join("sources.json"),
        serde_json::to_string_pretty(&sources_json).expect("serialize sources"),
    )
    .expect("write sources.json");

    let mut repo = Repository::open_with_options(RepositoryOptions::new(client_root)).expect("open client repo");
    let ok_res = repo.update_sources(Some("acs-ok")).expect("update acs-ok");
    assert!(
        ok_res[0].success,
        "matching Artifact Signing publisher ID should succeed: {:?}",
        ok_res[0]
    );

    let wrong_res = repo.update_sources(Some("acs-wrong-id")).expect("update acs-wrong-id");
    assert!(!wrong_res[0].success, "wrong Artifact Signing publisher ID must fail");

    let ci_res = repo
        .update_sources(Some("acs-ci-rejected"))
        .expect("update acs-ci-rejected");
    assert!(!ci_res[0].success, "CI policy EKU must be rejected");

    running.store(false, Ordering::SeqCst);
    let _ = std::net::TcpStream::connect(addr);
    let _ = server_handle.join();
}
