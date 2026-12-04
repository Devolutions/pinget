using System.Text;
using Pinget.Publisher;

namespace Devolutions.Pinget.Cli;

/// <summary>
/// Expands <c>psign-tool</c>-compatible <c>@file.rsp</c> response files for <c>pinget repository</c> invocations.
/// </summary>
internal static class ResponseFileExpander
{
    internal const int MaxNestingDepth = 8;
    internal const int MaxTotalLines = 4096;

    private static readonly HashSet<string> GlobalBooleanOptions = new(StringComparer.Ordinal)
    {
        "--info",
        "--disable-interactivity",
        "--ignore-warnings",
        "--nowarn",
        "--accept-source-agreements",
        "--wait",
        "--verbose-logs",
        "--verbose",
        "--no-vt",
        "--no-progress",
    };

    public static string[] ExpandIfRepositoryCommand(string[] args, string? baseDirectory = null)
    {
        var repositoryIndex = FindRepositoryCommandIndex(args);
        if (repositoryIndex < 0)
            return args;

        var rootDir = string.IsNullOrEmpty(baseDirectory) ? Environment.CurrentDirectory : Path.GetFullPath(baseDirectory);
        var expanded = new List<string>(args.Length);
        for (var i = 0; i <= repositoryIndex; i++)
            expanded.Add(args[i]);

        var totalLines = 0;
        for (var i = repositoryIndex + 1; i < args.Length; i++)
        {
            var token = args[i];
            if (token.StartsWith("@@", StringComparison.Ordinal))
            {
                expanded.Add(token[1..]);
            }
            else if (token.StartsWith('@'))
            {
                ExpandFile(token[1..], rootDir, depth: 1, ref totalLines, expanded);
            }
            else
            {
                expanded.Add(token);
            }
        }

        return expanded.ToArray();
    }

    internal static int FindRepositoryCommandIndex(string[] args)
    {
        for (var i = 0; i < args.Length; i++)
        {
            var token = args[i];
            if (token is "-o" or "--output")
            {
                i++;
                continue;
            }
            if (token.StartsWith("-o=", StringComparison.Ordinal)
                || token.StartsWith("-o:", StringComparison.Ordinal)
                || token.StartsWith("--output=", StringComparison.Ordinal)
                || token.StartsWith("--output:", StringComparison.Ordinal))
            {
                continue;
            }
            if (GlobalBooleanOptions.Contains(token))
                continue;
            if (token == "--" || token.StartsWith('-'))
                return -1;

            return string.Equals(token, "repository", StringComparison.Ordinal) ? i : -1;
        }

        return -1;
    }

    private static void ExpandFile(
        string rawPath,
        string baseDirectory,
        int depth,
        ref int totalLines,
        List<string> output)
    {
        if (depth > MaxNestingDepth)
            throw new PublisherException($"Response file nesting depth exceeds maximum of {MaxNestingDepth}.");
        if (string.IsNullOrWhiteSpace(rawPath))
            throw new PublisherException("Response file path after '@' must not be empty.");

        var resolvedPath = Path.GetFullPath(Path.Combine(baseDirectory, rawPath));
        if (Directory.Exists(resolvedPath) || !File.Exists(resolvedPath))
            throw new PublisherException($"Response file not found: {resolvedPath}");

        var bytes = File.ReadAllBytes(resolvedPath);
        var content = DecodeResponseFileBytes(bytes, resolvedPath);
        var parentDirectory = Path.GetDirectoryName(resolvedPath) ?? baseDirectory;

        using var reader = new StringReader(content);
        while (reader.ReadLine() is { } line)
        {
            totalLines++;
            if (totalLines > MaxTotalLines)
                throw new PublisherException($"Response file expansion exceeds maximum of {MaxTotalLines} lines.");

            var trimmed = line.Trim();
            if (trimmed.Length == 0)
                continue;

            if (trimmed.StartsWith('"'))
            {
                output.Add(UnquoteLine(trimmed, resolvedPath));
            }
            else if (trimmed.StartsWith("@@", StringComparison.Ordinal))
            {
                output.Add(trimmed[1..]);
            }
            else if (trimmed.StartsWith('@'))
            {
                ExpandFile(trimmed[1..], parentDirectory, depth + 1, ref totalLines, output);
            }
            else
            {
                output.Add(trimmed);
            }
        }
    }

    private static string DecodeResponseFileBytes(byte[] bytes, string path)
    {
        var strictUtf8 = new UTF8Encoding(encoderShouldEmitUTF8Identifier: false, throwOnInvalidBytes: true);
        var strictUtf16Le = new UnicodeEncoding(bigEndian: false, byteOrderMark: false, throwOnInvalidBytes: true);
        var strictUtf16Be = new UnicodeEncoding(bigEndian: true, byteOrderMark: false, throwOnInvalidBytes: true);

        if (bytes.Length >= 3 && bytes[0] == 0xEF && bytes[1] == 0xBB && bytes[2] == 0xBF)
            return DecodeStrict(strictUtf8, bytes.AsSpan(3), path);
        if (bytes.Length >= 2 && bytes[0] == 0xFF && bytes[1] == 0xFE)
            return DecodeStrict(strictUtf16Le, bytes.AsSpan(2), path);
        if (bytes.Length >= 2 && bytes[0] == 0xFE && bytes[1] == 0xFF)
            return DecodeStrict(strictUtf16Be, bytes.AsSpan(2), path);

        try
        {
            return strictUtf8.GetString(bytes);
        }
        catch (DecoderFallbackException)
        {
            if (bytes.Length % 2 != 0)
                throw new PublisherException($"Response file '{path}' is not valid UTF-8 or UTF-16.");
            return DecodeStrict(strictUtf16Le, bytes, path);
        }
    }

    private static string DecodeStrict(Encoding encoding, ReadOnlySpan<byte> bytes, string path)
    {
        try
        {
            return encoding.GetString(bytes);
        }
        catch (DecoderFallbackException ex)
        {
            throw new PublisherException($"Response file '{path}' contains invalid character encoding.", ex);
        }
    }

    private static string UnquoteLine(string trimmed, string path)
    {
        if (trimmed.Length < 2 || !trimmed.EndsWith('"'))
            throw new PublisherException($"Unterminated quoted argument in response file '{path}'.");

        var builder = new StringBuilder(trimmed.Length - 2);
        for (var i = 1; i < trimmed.Length - 1; i++)
        {
            var ch = trimmed[i];
            if (ch == '"')
            {
                if (i + 1 < trimmed.Length - 1 && trimmed[i + 1] == '"')
                {
                    builder.Append('"');
                    i++;
                }
                else
                {
                    throw new PublisherException($"Unescaped quote in response file '{path}'.");
                }
            }
            else
            {
                builder.Append(ch);
            }
        }

        return builder.ToString();
    }
}
