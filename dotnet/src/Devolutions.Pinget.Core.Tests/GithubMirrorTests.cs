using Xunit;

namespace Devolutions.Pinget.Core.Tests;

public sealed class GithubMirrorTests
{
    [Fact]
    public void GithubMirrorUrl_RewritesReleaseAssetsAndPreservesOriginalUrl()
    {
        const string url = "https://github.com/Kitware/CMake/releases/download/v4.5.1/cmake-4.5.1-windows-x86_64.msi?download=1";

        Assert.Equal(
            $"https://mirror.example/cache/{url}",
            Repository.GithubMirrorUrl("https://mirror.example/cache/", url));
    }

    [Theory]
    [InlineData("http://github.com/owner/repo/releases/download/v1/asset.exe")]
    [InlineData("https://github.com.evil.example/owner/repo/releases/download/v1/asset.exe")]
    [InlineData("https://notgithub.com/owner/repo/releases/download/v1/asset.exe")]
    [InlineData("https://github.com/owner/repo/releases/tag/v1")]
    [InlineData("https://github.com/owner/repo/archive/v1.zip")]
    [InlineData("https://user@github.com/owner/repo/releases/download/v1/asset.exe")]
    public void GithubMirrorUrl_LeavesNonReleaseAndLookalikeUrlsUnchanged(string url)
    {
        Assert.Null(Repository.GithubMirrorUrl("https://mirror.example", url));
    }

    [Theory]
    [InlineData("http://mirror.example")]
    [InlineData("https://user@mirror.example")]
    [InlineData("https://mirror.example?token=secret")]
    [InlineData("https://mirror.example/#fragment")]
    [InlineData("mirror.example")]
    public void GithubMirrorUrl_RejectsNonHttpsOrAmbiguousPrefixes(string mirror)
    {
        const string url = "https://github.com/owner/repo/releases/download/v1/asset.exe";

        Assert.Throws<InvalidOperationException>(() => Repository.GithubMirrorUrl(mirror, url));
    }

    [Fact]
    public void EffectiveInstallerDownloadUrl_RequiresHashAndRejectsHashOverride()
    {
        const string url = "https://github.com/owner/repo/releases/download/v1/asset.exe";

        var missingHash = Assert.Throws<InvalidOperationException>(() =>
            Repository.EffectiveInstallerDownloadUrl(url, "https://mirror.example", null, false));
        Assert.Contains(Repository.MissingInstallerHashError, missingHash.Message, StringComparison.Ordinal);

        var ignoredHash = Assert.Throws<InvalidOperationException>(() =>
            Repository.EffectiveInstallerDownloadUrl(url, "https://mirror.example", "sha256", true));
        Assert.Contains(Repository.GithubMirrorHashOverrideError, ignoredHash.Message, StringComparison.Ordinal);

        Assert.Equal(
            "https://example.com/installer.exe",
            Repository.EffectiveInstallerDownloadUrl("https://example.com/installer.exe", "https://mirror.example", null, true));
    }

    [Fact]
    public void CreateDependencyInstallRequest_InheritsGithubMirror()
    {
        var request = new InstallRequest
        {
            Query = new PackageQuery(),
            GithubMirror = "https://mirror.example",
        };

        var dependency = Repository.CreateDependencyInstallRequest("Dependency.Package", request);

        Assert.Equal(request.GithubMirror, dependency.GithubMirror);
    }
}
