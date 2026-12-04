use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use super::{Repository, RepositoryOptions, SourceKind, homebrew_source, parse_packaged_source_kind};

static TEMP_ID: AtomicU64 = AtomicU64::new(0);

fn temporary_directory() -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "pinget-homebrew-source-test-{}-{}",
        std::process::id(),
        TEMP_ID.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&path).expect("create test directory");
    path
}

#[test]
fn source_registration_persists_publisher_and_trust_anchors() {
    if cfg!(windows) {
        return;
    }

    let app_root = temporary_directory();
    let root = app_root.join("test-root.cer");
    fs::write(&root, b"test certificate placeholder").expect("write test root");
    let mut repository =
        Repository::open_with_options(RepositoryOptions::new(app_root.clone())).expect("open repository");
    repository
        .add_homebrew_source(
            "homebrew",
            "https://packages.example.test/brew/",
            "CN=Pinget Homebrew Source",
            std::slice::from_ref(&root),
        )
        .expect("register Homebrew source");

    let source = repository
        .list_sources()
        .into_iter()
        .find(|source| source.name == "homebrew")
        .expect("registered Homebrew source");
    assert_eq!(source.kind, SourceKind::HomebrewPreIndexed);
    assert_eq!(source.arg, "https://packages.example.test/brew");
    assert_eq!(source.publisher.as_deref(), Some("CN=Pinget Homebrew Source"));
    assert_eq!(
        source.trusted_ca,
        [root
            .canonicalize()
            .expect("canonical root")
            .to_string_lossy()
            .into_owned()]
    );

    let reopened = Repository::open_with_options(RepositoryOptions::new(app_root.clone())).expect("reopen repository");
    let restored = reopened
        .list_sources()
        .into_iter()
        .find(|source| source.name == "homebrew")
        .expect("persisted Homebrew source");
    assert_eq!(restored.publisher, source.publisher);
    assert_eq!(restored.trusted_ca, source.trusted_ca);
    assert_eq!(
        parse_packaged_source_kind("Pinget.PreIndexed.Homebrew"),
        Some(SourceKind::HomebrewPreIndexed)
    );

    fs::remove_dir_all(app_root).expect("remove test directory");
}

#[test]
fn source_registration_rejects_secret_or_ambiguous_urls() {
    if cfg!(windows) {
        return;
    }

    let app_root = temporary_directory();
    let mut repository =
        Repository::open_with_options(RepositoryOptions::new(app_root.clone())).expect("open repository");
    for url in [
        "https://user@packages.example.test/brew",
        "https://packages.example.test/brew?token=secret",
        "https://packages.example.test/brew/../private",
        "https://packages.example.test/brew%2fprivate",
    ] {
        assert!(
            repository
                .add_homebrew_source("homebrew", url, "CN=Pinget Homebrew Source", &[])
                .is_err(),
            "should reject {url}"
        );
    }
    fs::remove_dir_all(app_root).expect("remove test directory");
}

#[test]
fn msix_verification_rejects_invalid_signatures_without_an_external_tool() {
    let directory = temporary_directory();
    let package_path = directory.join("brew.msix");
    let file = fs::File::create(&package_path).expect("create fake MSIX");
    let mut archive = zip::ZipWriter::new(file);
    let options = zip::write::SimpleFileOptions::default();
    archive
        .start_file("AppxManifest.xml", options)
        .expect("start package manifest");
    std::io::Write::write_all(
        &mut archive,
        br#"<Package xmlns="http://schemas.microsoft.com/appx/manifest/foundation/windows10"><Identity Name="Pinget.HomebrewSource" Publisher="CN=Pinget Homebrew Source" Version="1.0.0.0" /></Package>"#,
    )
    .expect("write package manifest");
    archive
        .start_file("AppxSignature.p7x", options)
        .expect("start package signature");
    std::io::Write::write_all(&mut archive, &[1, 2, 3]).expect("write fake signature");
    archive.finish().expect("finish fake MSIX");

    let source = super::SourceRecord {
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
        publisher: Some("CN=Pinget Homebrew Source".to_owned()),
        trusted_ca: Vec::new(),
        cert_thumbprints: Vec::new(),
        artifact_signing_publisher_ids: Vec::new(),
    };
    let error =
        homebrew_source::verify_msix(&package_path, &source).expect_err("invalid signature must fail in-process");
    assert!(
        error.to_string().contains("MSIX signature verification failed"),
        "{error:#}"
    );

    fs::remove_dir_all(directory).expect("remove test directory");
}

fn signature_fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../../tests/fixtures/signatures")
        .join(name)
}

fn signed_fixture_source(trusted_ca: &str) -> super::SourceRecord {
    super::SourceRecord {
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
        trusted_ca: vec![signature_fixture(trusted_ca).to_string_lossy().into_owned()],
        cert_thumbprints: Vec::new(),
        artifact_signing_publisher_ids: Vec::new(),
    }
}

#[test]
fn msix_verification_accepts_trusted_and_validly_timestamped_fixtures() {
    for name in ["signed.msix", "expired-timestamped.msix"] {
        let index = homebrew_source::verify_msix(&signature_fixture(name), &signed_fixture_source("root.cer"))
            .unwrap_or_else(|error| panic!("{name} should verify: {error:#}"));
        assert!(index.starts_with(b"SQLite format 3"), "{name} index payload");
    }
}

#[test]
fn msix_verification_rejects_expired_signers_without_trusted_timestamps() {
    for name in [
        "expired.msix",
        "expired-invalid-timestamp.msix",
        "expired-untrusted-timestamp.msix",
        "expired-signing-time-only.msix",
    ] {
        homebrew_source::verify_msix(&signature_fixture(name), &signed_fixture_source("root.cer")).expect_err(name);
    }
}

#[test]
fn msix_verification_rejects_wrong_publisher_missing_eku_and_untrusted_root() {
    let mut wrong_publisher = signed_fixture_source("root.cer");
    wrong_publisher.publisher = Some("CN=Other".to_owned());
    let error = homebrew_source::verify_msix(&signature_fixture("signed.msix"), &wrong_publisher)
        .expect_err("publisher mismatch");
    assert!(error.to_string().contains("publisher mismatch"), "{error:#}");

    homebrew_source::verify_msix(
        &signature_fixture("no-code-signing-eku.msix"),
        &signed_fixture_source("root.cer"),
    )
    .expect_err("missing Code Signing EKU");

    let error = homebrew_source::verify_msix(
        &signature_fixture("signed.msix"),
        &signed_fixture_source("unrelated-root.cer"),
    )
    .expect_err("untrusted root");
    assert!(error.to_string().contains("trust verification failed"), "{error:#}");
}

#[test]
fn msix_verification_rejects_tampered_index_payload() {
    let directory = temporary_directory();
    let package_path = directory.join("tampered.msix");
    let mut source = zip::ZipArchive::new(fs::File::open(signature_fixture("signed.msix")).expect("open fixture"))
        .expect("read fixture");
    let mut writer = zip::ZipWriter::new(fs::File::create(&package_path).expect("create tampered package"));
    for index in 0..source.len() {
        let entry = source.by_index(index).expect("fixture entry");
        if entry.name() == "Public/index.db" {
            let name = entry.name().to_owned();
            drop(entry);
            writer
                .start_file(name, zip::write::SimpleFileOptions::default())
                .expect("start tampered index");
            std::io::Write::write_all(&mut writer, b"SQLite format 3\0tampered").expect("write tampered index");
        } else {
            writer.raw_copy_file(entry).expect("copy fixture entry");
        }
    }
    writer.finish().expect("finish tampered package");

    homebrew_source::verify_msix(&package_path, &signed_fixture_source("root.cer")).expect_err("tampered payload");
    fs::remove_dir_all(directory).expect("remove test directory");
}
