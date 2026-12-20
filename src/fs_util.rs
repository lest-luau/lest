use std::borrow::Cow;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};

use crate::error::ToolError;

/// Directories skipped by both spec discovery and file watching.
pub const IGNORED_DIRS: &[&str] = &[
    "target",
    "node_modules",
    "Packages",
    "luau_packages",
    "lune_packages",
];

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Builds a `GlobSet` with `literal_separator(true)` so single `*` does not cross `/`.
pub fn build_glob_set(patterns: &[String]) -> Result<GlobSet, ToolError> {
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        let glob = GlobBuilder::new(pattern)
            .literal_separator(true)
            .build()
            .map_err(|e| ToolError::new(format!("invalid glob \"{pattern}\": {e}")))?;
        builder.add(glob);
    }
    builder
        .build()
        .map_err(|e| ToolError::new(format!("invalid glob set: {e}")))
}

/// Writes `contents` to `path` via a unique sibling temp file and atomic rename.
/// On Windows, replaces an existing target cleanly without leaving truncated data on crash.
pub fn atomic_write(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let pid = std::process::id();

    let (temp_path, mut file) = loop {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!("{file_name}.lest-tmp-{pid}-{seq}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => break (candidate, file),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    };

    let write_res = (|| -> std::io::Result<()> {
        file.write_all(contents)?;
        file.sync_all()?;
        drop(file);
        replace_file(&temp_path, path)
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    write_res
}

#[cfg(windows)]
fn replace_file(from: &Path, to: &Path) -> std::io::Result<()> {
    match fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(err) => {
            if to.exists() {
                // On Windows, `rename` can fail if the target already exists in older/specific
                // filesystem contexts; remove target only after temp is flushed to disk.
                fs::remove_file(to)?;
                fs::rename(from, to)
            } else {
                Err(err)
            }
        }
    }
}

#[cfg(not(windows))]
fn replace_file(from: &Path, to: &Path) -> std::io::Result<()> {
    fs::rename(from, to)
}

/// Strips ANSI CSI/OSC escape sequences and C0/DEL control characters (except `\n` and `\t`)
/// from untrusted strings before writing them to a terminal.
pub fn sanitize_terminal(text: &str) -> Cow<'_, str> {
    if !text
        .bytes()
        .any(|b| b == 0x1b || b == 0x7f || (b < 0x20 && b != b'\n' && b != b'\t'))
    {
        return Cow::Borrowed(text);
    }

    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == 0x1b {
            i += 1;
            if i < bytes.len() && bytes[i] == b'[' {
                // CSI sequence: ESC [ <params/intermediates 0x20..=0x3f> <final 0x40..=0x7e>
                i += 1;
                while i < bytes.len() && (0x20..=0x3f).contains(&bytes[i]) {
                    i += 1;
                }
                if i < bytes.len() && (0x40..=0x7e).contains(&bytes[i]) {
                    i += 1;
                }
            } else if i < bytes.len() && bytes[i] == b']' {
                // OSC sequence: ESC ] ... (BEL or ST ESC \)
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == 0x07 {
                        i += 1;
                        break;
                    }
                    if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                        i += 2;
                        break;
                    }
                    i += 1;
                }
            } else if i < bytes.len() {
                // Two-byte escape sequence
                i += 1;
            }
            continue;
        }
        if b == 0x7f || (b < 0x20 && b != b'\n' && b != b'\t') {
            i += 1;
            continue;
        }
        // Copy valid UTF-8 char starting at `i`
        let ch_len = text[i..].chars().next().map_or(1, char::len_utf8);
        out.push_str(&text[i..i + ch_len]);
        i += ch_len;
    }
    Cow::Owned(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_terminal_passes_plain_text_and_strips_csi_osc_controls() {
        assert!(matches!(
            sanitize_terminal("hello\n\tworld"),
            Cow::Borrowed("hello\n\tworld")
        ));
        assert_eq!(
            sanitize_terminal("\x1b[1;31mboom\x1b[0m\r\n\x1b]52;c;abcd\x07ok\x00"),
            "boom\nok"
        );
        assert_eq!(sanitize_terminal("\x1b]0;title\x1b\\done"), "done");
        assert_eq!(sanitize_terminal("café\x1b[32m!\x1b[0m"), "café!");
    }

    #[test]
    fn atomic_write_creates_and_replaces() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("state.txt");
        atomic_write(&file, b"first").unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "first");
        atomic_write(&file, b"second").unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "second");
        let leftovers: Vec<_> = fs::read_dir(dir.path()).unwrap().collect();
        assert_eq!(leftovers.len(), 1);
    }
}
