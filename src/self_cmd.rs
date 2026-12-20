//! `lest self` — manage the lest installation.
//!
//! `install` copies the running binary into a managed directory (`~/.lest/bin`)
//! and adds that directory to the user's PATH; `uninstall` reverses both. The
//! managed location is stable so a future `self update` can swap the binary in
//! place. PATH edits are always user-scoped — never system-wide, never needing
//! admin: on Windows through the `HKCU\Environment\Path` registry value
//! (via native Win32 Registry APIs with `WM_SETTINGCHANGE` broadcast so new
//! shells see the change); on Unix through a marked `export` line in the usual
//! shell rc files.

use std::path::{Path, PathBuf};

use crate::error::ToolError;

/// Managed install directory: `~/.lest/bin`.
fn install_dir() -> Result<PathBuf, ToolError> {
    Ok(home_dir()?.join(".lest").join("bin"))
}

/// The managed binary path: `~/.lest/bin/lest[.exe]`.
fn managed_binary() -> Result<PathBuf, ToolError> {
    Ok(install_dir()?.join(format!("lest{}", std::env::consts::EXE_SUFFIX)))
}

fn home_dir() -> Result<PathBuf, ToolError> {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| {
            ToolError::new(format!(
                "cannot locate your home directory (${var} is not set)"
            ))
        })
}

/// `lest self install`: copy the binary into `~/.lest/bin` and add it to PATH.
pub fn install() -> Result<(), ToolError> {
    let current = std::env::current_exe()
        .map_err(|e| ToolError::new(format!("cannot locate the running lest executable: {e}")))?;
    let dir = install_dir()?;
    let dest = managed_binary()?;

    std::fs::create_dir_all(&dir)
        .map_err(|e| ToolError::new(format!("cannot create {}: {e}", dir.display())))?;

    if same_file(&current, &dest) {
        // Phrased so the sentence does not *start* with the brand: `lest` is
        // deliberately lowercase everywhere, and status lines are capitalized
        // sentences — the two rules meet by rewording, not by capitalizing.
        println!("Already installed at {}.", dest.display());
    } else {
        let bytes = std::fs::read(&current)
            .map_err(|e| ToolError::new(format!("cannot read {}: {e}", current.display())))?;
        crate::fs_util::atomic_write(&dest, &bytes).map_err(|e| {
            ToolError::new(format!(
                "cannot install {} to {}: {e}",
                current.display(),
                dest.display()
            ))
        })?;
        #[cfg(unix)]
        make_executable(&dest)?;
        println!("Installed lest to {}.", dest.display());
    }

    if add_to_path(&dir)? {
        println!("Added {} to PATH.", dir.display());
        println!("Restart your shell (or open a new terminal) for `lest` to be found.");
    } else {
        println!("{} is already on your PATH.", dir.display());
    }
    Ok(())
}

/// `lest self uninstall`: remove `~/.lest/bin` from PATH and delete it.
pub fn uninstall() -> Result<(), ToolError> {
    let dir = install_dir()?;
    let removed_from_path = remove_from_path(&dir)?;
    let existed = dir.exists();

    if !removed_from_path && !existed {
        // Reworded so the capitalized sentence does not start with the
        // deliberately lowercase brand name.
        println!("Nothing to remove — lest is not installed.");
        return Ok(());
    }

    if removed_from_path {
        println!("Removed {} from PATH.", dir.display());
    }
    if existed {
        let bin = managed_binary()?;
        let _ = std::fs::remove_file(&bin);
        match std::fs::remove_dir(&dir) {
            Ok(()) => println!("Deleted {}.", dir.display()),
            // On Windows a running binary can't delete itself, or the user may
            // have unrelated files in the directory.
            Err(e) => println!(
                "Left {} in place ({e}) — delete it manually once lest isn't running from there.",
                dir.display()
            ),
        }
    }
    if removed_from_path {
        println!("Restart your shell for the PATH change to take effect.");
    }
    Ok(())
}

/// True when both paths resolve to the same on-disk file (so re-installing from
/// the managed copy skips a needless self-copy).
fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

#[cfg(unix)]
fn make_executable(path: &Path) -> Result<(), ToolError> {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = std::fs::metadata(path)
        .map_err(|e| {
            ToolError::new(format!(
                "cannot read permissions of {}: {e}",
                path.display()
            ))
        })?
        .permissions();
    perms.set_mode(perms.mode() | 0o755);
    std::fs::set_permissions(path, perms)
        .map_err(|e| ToolError::new(format!("cannot mark {} executable: {e}", path.display())))
}

// ---------------------------------------------------------------------------
// Windows: edit the user's `HKCU\Environment\Path` via native Win32 Registry
// APIs. The value is read *raw* (`%VAR%` references unexpanded) as UTF-16 and
// written back with its registry kind (`REG_SZ` / `REG_EXPAND_SZ`) preserved,
// avoiding expansion loss and codepage corruption. Raw registry writes do not
// notify running processes, so the write broadcasts `WM_SETTINGCHANGE` via
// `SendMessageTimeoutW` so newly opened shells pick up the change.
// ---------------------------------------------------------------------------

#[cfg(windows)]
fn add_to_path(dir: &Path) -> Result<bool, ToolError> {
    let (current, kind) = windows_user_path()?;
    match with_dir_added(&current, dir) {
        Some(new) => {
            windows_set_user_path(&new, kind)?;
            Ok(true)
        }
        None => Ok(false),
    }
}

#[cfg(windows)]
fn remove_from_path(dir: &Path) -> Result<bool, ToolError> {
    let (current, kind) = windows_user_path()?;
    match with_dir_removed(&current, dir) {
        Some(new) => {
            windows_set_user_path(&new, kind)?;
            Ok(true)
        }
        None => Ok(false),
    }
}

/// New PATH string with `dir` appended, or `None` when it's already present.
#[cfg(windows)]
fn with_dir_added(current: &str, dir: &Path) -> Option<String> {
    let mut entries = split_path(current);
    if entries.iter().any(|e| path_eq(e, dir)) {
        return None;
    }
    entries.push(dir.to_string_lossy().into_owned());
    Some(entries.join(";"))
}

/// New PATH string with every occurrence of `dir` removed, or `None` when it
/// wasn't present.
#[cfg(windows)]
fn with_dir_removed(current: &str, dir: &Path) -> Option<String> {
    let entries = split_path(current);
    let kept: Vec<String> = entries
        .iter()
        .filter(|e| !path_eq(e, dir))
        .cloned()
        .collect();
    if kept.len() == entries.len() {
        return None;
    }
    Some(kept.join(";"))
}

#[cfg(windows)]
fn split_path(value: &str) -> Vec<String> {
    let mut entries = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    for ch in value.chars() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
                current.push(ch);
            }
            ';' if !in_quotes => {
                if !current.is_empty() {
                    entries.push(std::mem::take(&mut current));
                }
            }
            _ => current.push(ch),
        }
    }
    if !current.is_empty() {
        entries.push(current);
    }
    entries
}

/// Windows paths are case-insensitive; normalize quotes, slashes, and trailing separators.
#[cfg(windows)]
fn path_eq(entry: &str, dir: &Path) -> bool {
    let norm = |s: &str| {
        s.trim()
            .trim_matches('"')
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_ascii_lowercase()
    };
    norm(entry) == norm(&dir.to_string_lossy())
}

/// The registry kind of the user PATH value, carried from the read to the
/// write so the rewrite preserves it. Flattening `REG_EXPAND_SZ` to `REG_SZ`
/// would stop every `%VAR%` entry on the PATH from expanding.
#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PathKind {
    /// `REG_SZ` — a literal string.
    Literal,
    /// `REG_EXPAND_SZ` — `%VAR%` references expand at read time. Also the
    /// kind chosen when no PATH value exists yet: it is what Windows itself
    /// creates, and literal paths are unaffected by it.
    Expand,
}

#[cfg(windows)]
fn to_wide_null(s: &str) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    std::ffi::OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// Reads `HKCU\Environment\Path` directly via Win32 Registry APIs
/// (`RegOpenKeyExW` / `RegQueryValueExW`), preserving its registry kind
/// (`REG_SZ` or `REG_EXPAND_SZ`) and keeping `%VAR%` entries unexpanded.
///
/// The raw bytes are decoded strictly with `String::from_utf16` rather than
/// lossy decoding so a non-UTF-16/corrupted value fails loudly instead of being
/// rewritten with replacement characters; callers pair this with
/// `windows_set_user_path`, which writes the preserved kind back and broadcasts
/// `WM_SETTINGCHANGE` via `SendMessageTimeoutW`.
#[cfg(windows)]
fn windows_user_path() -> Result<(String, PathKind), ToolError> {
    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_READ, REG_EXPAND_SZ, REG_SZ, RegCloseKey, RegOpenKeyExW,
        RegQueryValueExW,
    };

    let subkey = to_wide_null("Environment");
    let value_name = to_wide_null("Path");
    let mut hkey: HKEY = std::ptr::null_mut();
    let status =
        unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_READ, &mut hkey) };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok((String::new(), PathKind::Expand));
    }
    if status != ERROR_SUCCESS {
        return Err(ToolError::new(format!(
            "cannot open HKCU\\Environment (Win32 error {status})"
        )));
    }
    struct KeyGuard(HKEY);
    impl Drop for KeyGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = RegCloseKey(self.0);
            }
        }
    }
    let _guard = KeyGuard(hkey);

    let mut reg_type = 0u32;
    let mut byte_len = 0u32;
    let status = unsafe {
        RegQueryValueExW(
            hkey,
            value_name.as_ptr(),
            std::ptr::null(),
            &mut reg_type,
            std::ptr::null_mut(),
            &mut byte_len,
        )
    };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok((String::new(), PathKind::Expand));
    }
    if status != ERROR_SUCCESS {
        return Err(ToolError::new(format!(
            "cannot query HKCU\\Environment\\Path (Win32 error {status})"
        )));
    }
    let kind = match reg_type {
        REG_SZ => PathKind::Literal,
        REG_EXPAND_SZ => PathKind::Expand,
        other => {
            return Err(ToolError::new(format!(
                "cannot update the user PATH — its registry value has the unexpected type \
                 ({other}); add the install directory to your PATH by hand (Settings → System → \
                 About → Advanced system settings → Environment Variables)"
            )));
        }
    };
    if byte_len == 0 {
        return Ok((String::new(), kind));
    }
    let word_len = (byte_len as usize).div_ceil(2);
    let mut buf = vec![0u16; word_len];
    let status = unsafe {
        RegQueryValueExW(
            hkey,
            value_name.as_ptr(),
            std::ptr::null(),
            &mut reg_type,
            buf.as_mut_ptr().cast::<u8>(),
            &mut byte_len,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(ToolError::new(format!(
            "cannot read HKCU\\Environment\\Path (Win32 error {status})"
        )));
    }
    let used_words = (byte_len as usize) / 2;
    let slice = &buf[..used_words.min(buf.len())];
    let trimmed = match slice.iter().position(|&w| w == 0) {
        Some(end) => &slice[..end],
        None => slice,
    };
    let text = String::from_utf16(trimmed).map_err(|_| {
        ToolError::new(
            "cannot decode your PATH as UTF-16 — add the install directory to your PATH by hand",
        )
    })?;
    Ok((text, kind))
}

#[cfg(windows)]
fn windows_set_user_path(value: &str, kind: PathKind) -> Result<(), ToolError> {
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_WRITE, REG_EXPAND_SZ, REG_OPTION_NON_VOLATILE, REG_SZ,
        RegCloseKey, RegCreateKeyExW, RegSetValueExW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        HWND_BROADCAST, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_SETTINGCHANGE,
    };

    let subkey = to_wide_null("Environment");
    let value_name = to_wide_null("Path");
    let mut hkey: HKEY = std::ptr::null_mut();
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            std::ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            std::ptr::null(),
            &mut hkey,
            std::ptr::null_mut(),
        )
    };
    if status != ERROR_SUCCESS {
        return Err(ToolError::new(format!(
            "cannot open HKCU\\Environment for writing (Win32 error {status})"
        )));
    }
    struct KeyGuard(HKEY);
    impl Drop for KeyGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = RegCloseKey(self.0);
            }
        }
    }
    let _guard = KeyGuard(hkey);

    let reg_type = match kind {
        PathKind::Literal => REG_SZ,
        PathKind::Expand => REG_EXPAND_SZ,
    };
    let wide = to_wide_null(value);
    let byte_len = u32::try_from(wide.len() * 2)
        .map_err(|_| ToolError::new("PATH value exceeds Win32 registry size limit"))?;
    let status = unsafe {
        RegSetValueExW(
            hkey,
            value_name.as_ptr(),
            0,
            reg_type,
            wide.as_ptr().cast::<u8>(),
            byte_len,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(ToolError::new(format!(
            "cannot update HKCU\\Environment\\Path (Win32 error {status})"
        )));
    }
    let env_label = to_wide_null("Environment");
    let mut _result = 0usize;
    unsafe {
        SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SETTINGCHANGE,
            0,
            env_label.as_ptr() as isize,
            SMTO_ABORTIFHUNG,
            1000,
            &mut _result,
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Unix: manage a single marked `export` line in the common shell rc files.
// ---------------------------------------------------------------------------

#[cfg(unix)]
const MARKER: &str = "# added by lest (self install)";

#[cfg(unix)]
fn rc_targets() -> Vec<PathBuf> {
    let Ok(home) = home_dir() else {
        return Vec::new();
    };
    [".profile", ".bashrc", ".zshrc"]
        .iter()
        .map(|f| home.join(f))
        .collect()
}

/// `dir` is deliberately unused: the rc line is written with a literal `$HOME`
/// rather than the expanded path [`install_dir`] just produced. The two always
/// name the same directory — `install_dir` *is* `$HOME/.lest/bin` — but the
/// unexpanded form survives a home directory that later moves or is mounted
/// somewhere else, and an rc file is read for years after it is written.
#[cfg(unix)]
fn add_to_path(_dir: &Path) -> Result<bool, ToolError> {
    let line = format!("export PATH=\"$HOME/.lest/bin:$PATH\" {MARKER}\n");
    let mut changed = false;
    let mut touched_existing = false;
    for rc in rc_targets() {
        if !rc.exists() {
            continue;
        }
        touched_existing = true;
        let content = read(&rc)?;
        if content.contains(MARKER) {
            continue;
        }
        let mut new = content;
        if !new.is_empty() && !new.ends_with('\n') {
            new.push('\n');
        }
        new.push_str(&line);
        write(&rc, &new)?;
        changed = true;
    }
    // No shell rc files at all — establish PATH through a fresh ~/.profile.
    if !touched_existing {
        let profile = home_dir()?.join(".profile");
        write(&profile, &line)?;
        changed = true;
    }
    Ok(changed)
}

/// `dir` is unused for the same reason `add_to_path` ignores it: the line is
/// found by its marker comment, not by the path it exports.
#[cfg(unix)]
fn remove_from_path(_dir: &Path) -> Result<bool, ToolError> {
    let mut changed = false;
    for rc in rc_targets() {
        if !rc.exists() {
            continue;
        }
        let content = read(&rc)?;
        if !content.contains(MARKER) {
            continue;
        }
        write(&rc, &without_marked_lines(&content))?;
        changed = true;
    }
    Ok(changed)
}

#[cfg(unix)]
fn without_marked_lines(content: &str) -> String {
    content
        .lines()
        .filter(|l| !l.contains(MARKER))
        .map(|l| format!("{l}\n"))
        .collect()
}

#[cfg(unix)]
fn read(path: &Path) -> Result<String, ToolError> {
    std::fs::read_to_string(path)
        .map_err(|e| ToolError::new(format!("cannot read {}: {e}", path.display())))
}

#[cfg(unix)]
fn write(path: &Path, content: &str) -> Result<(), ToolError> {
    std::fs::write(path, content)
        .map_err(|e| ToolError::new(format!("cannot write {}: {e}", path.display())))
}

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    use super::*;
    #[cfg(windows)]
    use std::path::PathBuf;

    #[cfg(windows)]
    #[test]
    fn adds_dir_only_when_absent() {
        let dir = PathBuf::from("C:\\Users\\x\\.lest\\bin");
        assert_eq!(
            with_dir_added("C:\\a;C:\\b", &dir).as_deref(),
            Some("C:\\a;C:\\b;C:\\Users\\x\\.lest\\bin")
        );
        // Already present (case-insensitive, trailing slash) → no change.
        assert_eq!(
            with_dir_added("C:\\A;C:\\USERS\\X\\.LEST\\BIN\\", &dir),
            None
        );
    }

    #[cfg(windows)]
    #[test]
    fn removes_every_occurrence() {
        let dir = PathBuf::from("C:\\Users\\x\\.lest\\bin");
        assert_eq!(
            with_dir_removed("C:\\a;C:\\Users\\x\\.lest\\bin;C:\\b", &dir).as_deref(),
            Some("C:\\a;C:\\b")
        );
        assert_eq!(with_dir_removed("C:\\a;C:\\b", &dir), None);
    }

    #[cfg(unix)]
    #[test]
    fn strips_only_marked_lines() {
        let content = "export A=1\nexport PATH=\"$HOME/.lest/bin:$PATH\" # added by lest (self install)\nexport B=2\n";
        assert_eq!(
            super::without_marked_lines(content),
            "export A=1\nexport B=2\n"
        );
    }
}
