using System.Diagnostics;
using System.Text;
using Xunit;

namespace Devolutions.Pinget.Core.Tests;

public sealed class GithubMirrorCliTests
{
    private static (int ExitCode, string Stdout, string Stderr) RunHelp(string command)
    {
        var cliDll = Path.Combine(AppContext.BaseDirectory, "pinget.dll");
        Assert.True(File.Exists(cliDll), $"Missing CLI next to the tests: {cliDll}");

        var appRoot = Path.Combine(Path.GetTempPath(), "pinget-github-mirror-help", Guid.NewGuid().ToString("N"));
        Directory.CreateDirectory(appRoot);
        try
        {
            var psi = new ProcessStartInfo("dotnet")
            {
                UseShellExecute = false,
                RedirectStandardOutput = true,
                RedirectStandardError = true,
                StandardOutputEncoding = new UTF8Encoding(false),
                StandardErrorEncoding = new UTF8Encoding(false),
            };
            psi.Environment["PINGET_APPROOT"] = appRoot;
            psi.ArgumentList.Add(cliDll);
            psi.ArgumentList.Add(command);
            psi.ArgumentList.Add("--help");

            using var process = Process.Start(psi) ?? throw new InvalidOperationException("Failed to start the CLI.");
            var stdout = process.StandardOutput.ReadToEndAsync();
            var stderr = process.StandardError.ReadToEndAsync();
            Assert.True(process.WaitForExit(120_000), "CLI did not exit in time.");
            return (process.ExitCode, stdout.GetAwaiter().GetResult(), stderr.GetAwaiter().GetResult());
        }
        finally
        {
            Directory.Delete(appRoot, recursive: true);
        }
    }

    private static (int ExitCode, string Stdout, string Stderr) RunWithoutPackageMatch(
        string command,
        string[] mirrorArguments)
    {
        var cliDll = Path.Combine(AppContext.BaseDirectory, "pinget.dll");
        Assert.True(File.Exists(cliDll), $"Missing CLI next to the tests: {cliDll}");

        var appRoot = Path.Combine(Path.GetTempPath(), "pinget-github-mirror-tests", Guid.NewGuid().ToString("N"));
        Directory.CreateDirectory(appRoot);
        try
        {
            var psi = new ProcessStartInfo("dotnet")
            {
                UseShellExecute = false,
                RedirectStandardOutput = true,
                RedirectStandardError = true,
                StandardOutputEncoding = new UTF8Encoding(false),
                StandardErrorEncoding = new UTF8Encoding(false),
            };
            psi.Environment["PINGET_APPROOT"] = appRoot;
            psi.ArgumentList.Add(cliDll);
            psi.ArgumentList.Add(command);
            foreach (var argument in mirrorArguments)
                psi.ArgumentList.Add(argument);
            if (string.Equals(command, "upgrade", StringComparison.Ordinal))
            {
                psi.ArgumentList.Add("--all");
                psi.ArgumentList.Add("--source");
                psi.ArgumentList.Add("pinget-github-mirror-no-such-source");
            }
            else
            {
                psi.ArgumentList.Add("--id");
                psi.ArgumentList.Add("Pinget.GithubMirror.NoSuchPackage");
                psi.ArgumentList.Add("--exact");
                psi.ArgumentList.Add("--source");
                psi.ArgumentList.Add("pinget-github-mirror-no-such-source");
                psi.ArgumentList.Add("--accept-package-agreements");
            }

            using var process = Process.Start(psi) ?? throw new InvalidOperationException("Failed to start the CLI.");
            var stdout = process.StandardOutput.ReadToEndAsync();
            var stderr = process.StandardError.ReadToEndAsync();
            Assert.True(process.WaitForExit(120_000), "CLI did not exit in time.");
            return (process.ExitCode, stdout.GetAwaiter().GetResult(), stderr.GetAwaiter().GetResult());
        }
        finally
        {
            Directory.Delete(appRoot, recursive: true);
        }
    }

    private static void AssertMirrorOptionIsParsed(string command)
    {
        var help = RunHelp(command);
        Assert.Equal(0, help.ExitCode);
        Assert.Contains("--github-mirror", help.Stdout);

        foreach (var mirrorArguments in new[]
                 {
                     new[] { "--github-mirror=https://mirror.example" },
                     new[] { "--github-mirror", "https://mirror.example" },
                 })
        {
            var result = RunWithoutPackageMatch(command, mirrorArguments);
            var output = $"{result.Stdout}\n{result.Stderr}";
            Assert.DoesNotContain("Unrecognized command or argument", output, StringComparison.Ordinal);
            if (string.Equals(command, "upgrade", StringComparison.Ordinal))
            {
                Assert.Equal(0, result.ExitCode);
                // The isolated app root has no Homebrew packages to upgrade off Windows.
                var expected = OperatingSystem.IsWindows()
                    ? "No applicable upgrade found."
                    : "Upgrading packages is not supported on this platform";
                Assert.Contains(expected, output, StringComparison.Ordinal);
            }
            else
            {
                Assert.Contains("Source 'pinget-github-mirror-no-such-source' not found.", output, StringComparison.Ordinal);
            }
        }
    }

    [Fact]
    public void Download_ParsesGithubMirrorInBothValueForms() => AssertMirrorOptionIsParsed("download");

    [Fact]
    public void Install_ParsesGithubMirrorInBothValueForms() => AssertMirrorOptionIsParsed("install");

    [Fact]
    public void UpgradeAll_ParsesGithubMirrorInBothValueForms() => AssertMirrorOptionIsParsed("upgrade");
}
