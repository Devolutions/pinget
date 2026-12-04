//! Response-file (`@file.rsp`) expansion for `pinget repository` commands, aligned with `psign-tool`.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

const MAX_DEPTH: usize = 8;
const MAX_LINES: usize = 4096;

/// Expands `@file.rsp` tokens for `repository` subcommands while leaving other commands untouched.
pub(crate) fn expand_repository_args(args: Vec<OsString>) -> Result<Vec<OsString>> {
    let Some(repo_index) = find_repository_subcommand(&args) else {
        return Ok(args);
    };
    let mut expanded = Vec::with_capacity(args.len());
    expanded.extend_from_slice(&args[..=repo_index]);
    let mut line_count = 0usize;
    for arg in &args[repo_index + 1..] {
        expand_token(arg, None, 0, &mut line_count, &mut expanded)?;
    }
    Ok(expanded)
}

fn find_repository_subcommand(args: &[OsString]) -> Option<usize> {
    let mut index = 1;
    while index < args.len() {
        let token = args[index].to_str()?;
        if token == "--" {
            return None;
        }
        if matches!(token, "-o" | "--output") {
            index += 2;
            continue;
        }
        if token.starts_with("--output=")
            || (token.starts_with("-o") && token.len() > 2)
            || matches!(
                token,
                "--info"
                    | "--disable-interactivity"
                    | "--ignore-warnings"
                    | "--nowarn"
                    | "--accept-source-agreements"
                    | "--wait"
                    | "--verbose-logs"
                    | "--verbose"
                    | "--no-vt"
                    | "--no-progress"
            )
        {
            index += 1;
            continue;
        }
        return (token == "repository").then_some(index);
    }
    None
}

fn expand_token(
    token: &OsString,
    base_dir: Option<&Path>,
    depth: usize,
    line_count: &mut usize,
    out: &mut Vec<OsString>,
) -> Result<()> {
    let Some(text) = token.to_str() else {
        out.push(token.clone());
        return Ok(());
    };
    if let Some(escaped) = text.strip_prefix("@@") {
        out.push(OsString::from(format!("@{escaped}")));
        return Ok(());
    }
    let Some(raw_path) = text.strip_prefix('@') else {
        out.push(token.clone());
        return Ok(());
    };
    if raw_path.is_empty() {
        out.push(token.clone());
        return Ok(());
    }
    if depth >= MAX_DEPTH {
        bail!("response file nesting depth exceeded limit ({MAX_DEPTH}): {raw_path}");
    }
    let path = resolve_response_path(raw_path, base_dir);
    let bytes = fs::read(&path).with_context(|| format!("failed to read response file: {}", path.display()))?;
    let content = decode_response_bytes(&bytes, &path)?;
    let parent = path.parent();
    for raw_line in content.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        *line_count += 1;
        if *line_count > MAX_LINES {
            bail!("response file expansion exceeded maximum of {MAX_LINES} lines");
        }
        let parsed = parse_response_line(trimmed)?;
        expand_token(&OsString::from(parsed), parent, depth + 1, line_count, out)?;
    }
    Ok(())
}

fn resolve_response_path(raw_path: &str, base_dir: Option<&Path>) -> PathBuf {
    let candidate = PathBuf::from(raw_path);
    if candidate.is_absolute() {
        return candidate;
    }
    match base_dir {
        Some(dir) if !dir.as_os_str().is_empty() => dir.join(candidate),
        _ => candidate,
    }
}

fn decode_response_bytes(bytes: &[u8], path: &Path) -> Result<String> {
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8(rest.to_vec())
            .with_context(|| format!("response file is not valid UTF-8: {}", path.display()));
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        return decode_utf16(rest, true, path);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        return decode_utf16(rest, false, path);
    }
    if let Ok(text) = std::str::from_utf8(bytes) {
        return Ok(text.to_owned());
    }
    if bytes.len().is_multiple_of(2) {
        return decode_utf16(bytes, true, path);
    }
    bail!("response file is neither valid UTF-8 nor UTF-16: {}", path.display())
}

fn decode_utf16(bytes: &[u8], little_endian: bool, path: &Path) -> Result<String> {
    if !bytes.len().is_multiple_of(2) {
        bail!("response file has odd UTF-16 byte length: {}", path.display());
    }
    let units = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|chunk| {
            if little_endian {
                u16::from_le_bytes(*chunk)
            } else {
                u16::from_be_bytes(*chunk)
            }
        })
        .collect::<Vec<_>>();
    String::from_utf16(&units).with_context(|| format!("response file is not valid UTF-16: {}", path.display()))
}

fn parse_response_line(line: &str) -> Result<String> {
    let Some(rest) = line.strip_prefix('"') else {
        return Ok(line.to_owned());
    };
    let Some(inner) = rest.strip_suffix('"') else {
        bail!("unterminated quoted line in response file");
    };
    Ok(inner.replace("\"\"", "\""))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn to_os(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    #[test]
    fn leaves_non_repository_commands_unchanged() {
        let args = to_os(&["pinget", "search", "@scope/pkg"]);
        let expanded = expand_repository_args(args.clone()).expect("non-repository args should succeed");
        assert_eq!(expanded, args);
    }

    #[test]
    fn expands_repository_response_files_quotes_nesting_and_escapes() {
        let temp = std::env::temp_dir().join(format!("pinget-rsp-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp);
        fs::create_dir_all(temp.join("nested")).expect("create temp dir");
        fs::write(
            temp.join("nested").join("child.rsp"),
            "\u{FEFF}\"--password=sec\"\"ret\"\n\n--digest\nsha256\n",
        )
        .expect("write child rsp");
        fs::write(
            temp.join("root.rsp"),
            "--pfx\n\"C:\\path with spaces\\cert.pfx\"\n@nested/child.rsp\n@@literal\n",
        )
        .expect("write root rsp");

        let root_arg = format!("@{}", temp.join("root.rsp").display());
        let expanded = expand_repository_args(to_os(&["pinget", "--output", "json", "repository", "sign", &root_arg]))
            .expect("expand response file");

        assert_eq!(
            expanded,
            to_os(&[
                "pinget",
                "--output",
                "json",
                "repository",
                "sign",
                "--pfx",
                "C:\\path with spaces\\cert.pfx",
                "--password=sec\"ret",
                "--digest",
                "sha256",
                "@literal",
            ])
        );
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn decodes_utf16_le_response_file_with_bom() {
        let temp = std::env::temp_dir().join(format!("pinget-rsp-utf16-{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp);
        fs::create_dir_all(&temp).expect("create temp dir");
        let text = "--pfx\r\ncert.pfx\r\n";
        let mut bytes = vec![0xFF, 0xFE];
        for unit in text.encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        let path = temp.join("utf16.rsp");
        fs::write(&path, bytes).expect("write utf16 rsp");

        let expanded = expand_repository_args(to_os(&[
            "pinget",
            "repository",
            "sign",
            &format!("@{}", path.display()),
        ]))
        .expect("expand utf16 response file");
        assert_eq!(expanded, to_os(&["pinget", "repository", "sign", "--pfx", "cert.pfx"]));
        let _ = fs::remove_dir_all(&temp);
    }
}
