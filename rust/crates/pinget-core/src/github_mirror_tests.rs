use super::*;

#[test]
fn github_mirror_rewrites_release_assets_and_preserves_original_url() {
    let url = "https://github.com/Kitware/CMake/releases/download/v4.5.1/cmake-4.5.1-windows-x86_64.msi?download=1";

    assert_eq!(
        github_mirror_url(Some("https://mirror.example/cache/"), url).expect("valid mirror prefix"),
        Some(format!("https://mirror.example/cache/{url}"))
    );
}

#[test]
fn github_mirror_leaves_non_release_and_lookalike_urls_unchanged() {
    for url in [
        "http://github.com/owner/repo/releases/download/v1/asset.exe",
        "https://github.com.evil.example/owner/repo/releases/download/v1/asset.exe",
        "https://notgithub.com/owner/repo/releases/download/v1/asset.exe",
        "https://github.com/owner/repo/releases/tag/v1",
        "https://github.com/owner/repo/archive/v1.zip",
        "https://user@github.com/owner/repo/releases/download/v1/asset.exe",
    ] {
        assert_eq!(
            github_mirror_url(Some("https://mirror.example"), url).expect("valid mirror prefix"),
            None,
            "URL should not be mirrored: {url}"
        );
    }
}

#[test]
fn github_mirror_rejects_non_https_or_ambiguous_prefixes() {
    let url = "https://github.com/owner/repo/releases/download/v1/asset.exe";
    for mirror in [
        "http://mirror.example",
        "https://user@mirror.example",
        "https://mirror.example?token=secret",
        "https://mirror.example/#fragment",
        "mirror.example",
    ] {
        assert!(
            github_mirror_url(Some(mirror), url).is_err(),
            "unsafe mirror prefix should be rejected: {mirror}"
        );
    }
}

#[test]
fn github_mirror_requires_a_hash_and_rejects_hash_override() {
    let url = "https://github.com/owner/repo/releases/download/v1/asset.exe";
    let mirror = Some("https://mirror.example");

    assert!(
        effective_installer_download_url(url, mirror, None, false)
            .expect_err("mirrored downloads require a hash")
            .to_string()
            .contains(MISSING_INSTALLER_HASH_ERROR)
    );
    assert!(
        effective_installer_download_url(url, mirror, Some("sha256"), true)
            .expect_err("mirrored downloads cannot ignore hashes")
            .to_string()
            .contains(GITHUB_MIRROR_HASH_OVERRIDE_ERROR)
    );
    assert_eq!(
        effective_installer_download_url("https://example.com/installer.exe", mirror, None, true)
            .expect("non-GitHub URLs are not rewritten"),
        "https://example.com/installer.exe"
    );
}

#[test]
fn dependency_install_request_inherits_github_mirror() {
    let mut request = InstallRequest::new(PackageQuery::default());
    request.github_mirror = Some("https://mirror.example".to_owned());

    let dependency = Repository::create_dependency_install_request("Dependency.Package".to_owned(), &request);

    assert_eq!(dependency.github_mirror.as_deref(), request.github_mirror.as_deref());
}
