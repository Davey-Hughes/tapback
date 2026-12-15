//! Path normalization, directory Tab completion, and local file inspection for the Attach modal.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use tapback_core::session::AttachmentKind;
use tapback_core::stage::validate_local_file;

/// Maximum completion candidates displayed beneath the Attach modal input.
pub const MAX_COMPLETIONS: usize = 8;

/// A validated local file staged on a chat's compose box, ready to send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedAttachment {
    pub path: PathBuf,
    pub name: String,
    pub bytes: u64,
    pub kind: AttachmentKind,
}

/// Output of one Tab completion pass on an attach path input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionResult {
    pub completed: String,
    pub candidates: Vec<String>,
}

/// Normalizes typed or drag-and-dropped path input: trims whitespace, strips matching outer
/// quotes, decodes `file://` URIs, expands leading `~`, and unescapes shell backslashes when the
/// literal path does not exist on disk.
#[must_use]
pub fn normalize_path_input(raw: &str, home: Option<&Path>) -> PathBuf {
    let text = raw.trim();
    let unquoted = if text.len() >= 2 && text.starts_with('\'') && text.ends_with('\'') {
        text[1..text.len() - 1].replace(r"'\''", "'")
    } else if text.len() >= 2 && text.starts_with('"') && text.ends_with('"') {
        text[1..text.len() - 1].to_owned()
    } else {
        text.to_owned()
    };
    let decoded = if let Some(rest) = unquoted.strip_prefix("file://") {
        let path_part = rest.strip_prefix("localhost").unwrap_or(rest);
        let decoded = percent_decode(path_part);
        strip_windows_uri_drive_slash(&decoded)
    } else {
        unquoted
    };
    let literal = expand_tilde(&decoded, home);
    #[cfg(not(windows))]
    if !literal.exists() && decoded.contains('\\') {
        let unescaped = expand_tilde(&unescape_shell_path(&decoded), home);
        if unescaped.exists() {
            return unescaped;
        }
    }
    literal
}

/// Completes `input` against entries in its directory, returning the longest common prefix
/// (appending `/`, or `\` on Windows unless `/` was typed, for directories) and up to
/// [`MAX_COMPLETIONS`] sorted candidate display names.
#[must_use]
pub fn complete_path(input: &str, home: Option<&Path>) -> CompletionResult {
    complete_path_with(input, home, cfg!(windows))
}

fn complete_path_with(input: &str, home: Option<&Path>, windows_paths: bool) -> CompletionResult {
    let trimmed = input.trim_start();
    let default_sep = if windows_paths { '\\' } else { '/' };
    if trimmed == "~" && home.is_some() {
        return CompletionResult {
            completed: format!("~{default_sep}"),
            candidates: Vec::new(),
        };
    }
    let (display_dir, file_prefix, fs_dir, dir_sep) =
        split_completion_target(trimmed, home, windows_paths);
    let Ok(entries) = fs::read_dir(&fs_dir) else {
        return CompletionResult {
            completed: trimmed.to_owned(),
            candidates: Vec::new(),
        };
    };
    let items = entries.flatten().filter_map(|entry| {
        let name = entry.file_name().to_str().map(str::to_owned)?;
        Some((name, entry.path().is_dir()))
    });
    finish_completion(display_dir, file_prefix, dir_sep, trimmed, items)
}

fn split_completion_target<'a>(
    trimmed: &'a str,
    home: Option<&Path>,
    windows_paths: bool,
) -> (&'a str, &'a str, PathBuf, char) {
    let last_sep = if windows_paths {
        trimmed.rfind(['/', '\\'])
    } else {
        trimmed.rfind('/')
    };
    let (display_dir, file_prefix, fs_dir) = match last_sep {
        Some(slash) => {
            let dir_part = &trimmed[..=slash];
            let prefix = &trimmed[slash + 1..];
            (dir_part, prefix, expand_tilde(dir_part, home))
        }
        None => ("", trimmed, PathBuf::from(".")),
    };
    let dir_sep = if windows_paths && !display_dir.ends_with('/') {
        '\\'
    } else {
        '/'
    };
    (display_dir, file_prefix, fs_dir, dir_sep)
}

fn finish_completion(
    display_dir: &str,
    file_prefix: &str,
    dir_sep: char,
    trimmed: &str,
    entries: impl Iterator<Item = (String, bool)>,
) -> CompletionResult {
    let show_hidden = file_prefix.starts_with('.');
    let mut matches: Vec<String> = Vec::new();
    for (name, is_dir) in entries {
        if !show_hidden && name.starts_with('.') {
            continue;
        }
        if !name.starts_with(file_prefix) {
            continue;
        }
        let mut label = name;
        if is_dir {
            label.push(dir_sep);
        }
        matches.push(label);
    }
    matches.sort();
    if matches.is_empty() {
        return CompletionResult {
            completed: trimmed.to_owned(),
            candidates: Vec::new(),
        };
    }
    let lcp = longest_common_prefix(&matches);
    let completed = format!("{display_dir}{lcp}");
    matches.truncate(MAX_COMPLETIONS);
    CompletionResult {
        completed,
        candidates: matches,
    }
}

/// Validates `path` for upload and extracts display metadata.
///
/// # Errors
/// Returns a concise user-facing error when `path` is missing, unreadable, a directory, empty, or
/// exceeds [`tapback_core::stage::MAX_UPLOAD_BYTES`].
pub fn inspect_attachment(path: &Path) -> Result<StagedAttachment, String> {
    let (canonical, bytes) = validate_local_file(path).map_err(|err| match err.kind() {
        io::ErrorKind::NotFound => "file not found".to_owned(),
        io::ErrorKind::PermissionDenied => "file is not readable".to_owned(),
        _ => err.to_string(),
    })?;
    let name = canonical
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "attachment".to_owned());
    let kind = classify_kind(&canonical);
    Ok(StagedAttachment {
        path: canonical,
        name,
        bytes,
        kind,
    })
}

fn strip_windows_uri_drive_slash(path: &str) -> String {
    let bytes = path.as_bytes();
    if bytes.len() >= 4
        && bytes[0] == b'/'
        && bytes[1].is_ascii_alphabetic()
        && bytes[2] == b':'
        && matches!(bytes[3], b'/' | b'\\')
    {
        path[1..].to_owned()
    } else {
        path.to_owned()
    }
}

fn expand_tilde(text: &str, home: Option<&Path>) -> PathBuf {
    if text == "~" {
        return home.map_or_else(|| PathBuf::from(text), Path::to_path_buf);
    }
    if let Some(rest) = text.strip_prefix("~/").or_else(|| text.strip_prefix(r"~\")) {
        return home.map_or_else(|| PathBuf::from(text), |h| h.join(rest));
    }
    PathBuf::from(text)
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| input.to_owned())
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(not(windows))]
fn unescape_shell_path(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\'
            && let Some(&next) = chars.peek()
            && matches!(next, ' ' | '(' | ')' | '\'' | '"' | '\\')
        {
            out.push(next);
            chars.next();
            continue;
        }
        out.push(c);
    }
    out
}

fn longest_common_prefix(items: &[String]) -> String {
    let Some(first) = items.first() else {
        return String::new();
    };
    let mut prefix: Vec<char> = first.chars().collect();
    for item in &items[1..] {
        let len = prefix
            .iter()
            .zip(item.chars())
            .take_while(|&(a, b)| *a == b)
            .count();
        prefix.truncate(len);
    }
    prefix.into_iter().collect()
}

fn classify_kind(path: &Path) -> AttachmentKind {
    let is_photo = path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "jpg" | "jpeg" | "png" | "gif" | "webp" | "heic" | "heif" | "bmp" | "tiff" | "tif"
            )
        });
    if is_photo {
        AttachmentKind::Photo
    } else {
        AttachmentKind::File
    }
}

#[cfg(test)]
mod tests {
    use std::fs::{self, File};

    use tapback_core::stage::MAX_UPLOAD_BYTES;

    use super::*;

    #[test]
    fn normalize_path_handles_quotes_file_uri_tilde_and_escaped_spaces() {
        let home = Path::new("/home/test");
        assert_eq!(
            normalize_path_input("'/tmp/my photo.png'\n", Some(home)),
            PathBuf::from("/tmp/my photo.png")
        );
        assert_eq!(
            normalize_path_input(r"'/tmp/it'\''s a photo.png'", Some(home)),
            PathBuf::from("/tmp/it's a photo.png")
        );
        assert_eq!(
            normalize_path_input("\"/tmp/my photo.png\"", Some(home)),
            PathBuf::from("/tmp/my photo.png")
        );
        assert_eq!(
            normalize_path_input(r"file:///C:\Users\me\shot.png", Some(home)),
            PathBuf::from(r"C:\Users\me\shot.png")
        );
        assert_eq!(
            normalize_path_input("file:///C:%5CUsers%5Cme%5Cmy%20shot.png", Some(home)),
            PathBuf::from(r"C:\Users\me\my shot.png")
        );
        assert_eq!(
            normalize_path_input("file:///tmp/my%20photo.png", Some(home)),
            PathBuf::from("/tmp/my photo.png")
        );
        assert_eq!(
            normalize_path_input("file://localhost/tmp/a%281%29.png", Some(home)),
            PathBuf::from("/tmp/a(1).png")
        );
        assert_eq!(
            normalize_path_input("~/Pictures/a.jpg", Some(home)),
            PathBuf::from("/home/test/Pictures/a.jpg")
        );
        assert_eq!(normalize_path_input("~", Some(home)), PathBuf::from(home));

        #[cfg(not(windows))]
        {
            let dir = tempfile::tempdir().unwrap();
            let spaced = dir.path().join("my photo.png");
            fs::write(&spaced, b"x").unwrap();
            let escaped_input = format!("{}/my\\ photo.png", dir.path().display());
            assert_eq!(normalize_path_input(&escaped_input, Some(home)), spaced);

            // Literal backslash in filename is preserved when the literal file exists on disk.
            let literal = dir.path().join(r"keep\ space.png");
            fs::write(&literal, b"y").unwrap();
            let literal_input = literal.to_string_lossy().into_owned();
            assert_eq!(normalize_path_input(&literal_input, Some(home)), literal);
        }
    }

    #[test]
    fn normalize_path_handles_windows_file_uris_and_tilde_backslash() {
        let home = Path::new("/home/test");
        assert_eq!(
            normalize_path_input("file:///C:/Users/me/my%20photo.png", Some(home)),
            PathBuf::from("C:/Users/me/my photo.png")
        );
        assert_eq!(
            normalize_path_input("file://localhost/D:/Docs/a%281%29.pdf", Some(home)),
            PathBuf::from("D:/Docs/a(1).pdf")
        );
        assert_eq!(
            normalize_path_input("file:///c%3A/Users/me/shot.png", Some(home)),
            PathBuf::from("c:/Users/me/shot.png")
        );
        assert_eq!(
            normalize_path_input(r"file:///C:\Users\me\shot.png", Some(home)),
            PathBuf::from(r"C:\Users\me\shot.png")
        );
        assert_eq!(
            normalize_path_input("file:///C:%5CUsers%5Cme%5Cmy%20shot.png", Some(home)),
            PathBuf::from(r"C:\Users\me\my shot.png")
        );
        assert_eq!(
            normalize_path_input("file:///tmp/my%20photo.png", Some(home)),
            PathBuf::from("/tmp/my photo.png")
        );
        assert_eq!(
            normalize_path_input("file:///1:/not-a-drive.png", Some(home)),
            PathBuf::from("/1:/not-a-drive.png")
        );
        assert_eq!(
            normalize_path_input(r"~\Pictures\a.jpg", Some(home)),
            home.join(r"Pictures\a.jpg")
        );
    }

    #[test]
    fn complete_path_completes_common_prefix_and_appends_slash_for_dirs() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("alpha.png"), b"a").unwrap();
        fs::write(dir.path().join("alpine.jpg"), b"b").unwrap();
        fs::write(dir.path().join(".hidden"), b"h").unwrap();
        fs::create_dir(dir.path().join("assets")).unwrap();

        let prefix = format!("{}/a", dir.path().display());
        let res = complete_path(&prefix, None);
        assert_eq!(res.completed, prefix);
        assert_eq!(res.candidates, ["alpha.png", "alpine.jpg", "assets/"]);

        let al = format!("{}/al", dir.path().display());
        let res = complete_path(&al, None);
        assert_eq!(res.completed, format!("{}/alp", dir.path().display()));
        assert_eq!(res.candidates, ["alpha.png", "alpine.jpg"]);

        let ass = format!("{}/ass", dir.path().display());
        let res = complete_path(&ass, None);
        assert_eq!(res.completed, format!("{}/assets/", dir.path().display()));
        assert_eq!(res.candidates, ["assets/"]);

        // Dotfiles only show when prefix starts with '.'.
        let dot = format!("{}/.", dir.path().display());
        let res = complete_path(&dot, None);
        assert_eq!(res.candidates, [".hidden"]);

        // Bare "~" completes to "~/" on Unix and "~\" on Windows.
        let tilde = complete_path("~", Some(Path::new("/home/test")));
        let expected_tilde = if cfg!(windows) { r"~\" } else { "~/" };
        assert_eq!(tilde.completed, expected_tilde);
    }

    #[test]
    fn complete_path_handles_windows_separators() {
        let home = Path::new("/home/test");

        // Bare "~" on Windows completes to "~\".
        let tilde = complete_path_with("~", Some(home), true);
        assert_eq!(tilde.completed, r"~\");

        // Splitting on Windows accepts both '\' and '/' and defaults dir_sep to '\' unless '/' typed.
        assert_eq!(
            split_completion_target(r"C:\Users\me\al", Some(home), true),
            (r"C:\Users\me\", "al", PathBuf::from(r"C:\Users\me\"), '\\',)
        );
        assert_eq!(
            split_completion_target("C:/Users/me/al", Some(home), true),
            ("C:/Users/me/", "al", PathBuf::from("C:/Users/me/"), '/')
        );
        assert_eq!(
            split_completion_target(r"~\a", Some(home), true),
            (r"~\", "a", home.join(""), '\\')
        );
        assert_eq!(
            split_completion_target("ass", Some(home), true),
            ("", "ass", PathBuf::from("."), '\\')
        );
        assert_eq!(
            split_completion_target("ass", Some(home), false),
            ("", "ass", PathBuf::from("."), '/')
        );

        // Completion formatting uses '\' for directories when Windows backslash paths are used,
        // and preserves '/' when the input directory used '/'.
        let entries = [
            ("alpha.png".to_owned(), false),
            ("alpine.jpg".to_owned(), false),
            ("assets".to_owned(), true),
        ];
        let backslash_res = finish_completion(
            r"C:\Users\me\",
            "a",
            '\\',
            r"C:\Users\me\a",
            entries.iter().cloned(),
        );
        assert_eq!(backslash_res.completed, r"C:\Users\me\a");
        assert_eq!(
            backslash_res.candidates,
            ["alpha.png", "alpine.jpg", r"assets\"]
        );

        let dir_only = finish_completion(
            r"C:\Users\me\",
            "ass",
            '\\',
            r"C:\Users\me\ass",
            entries.iter().cloned(),
        );
        assert_eq!(dir_only.completed, r"C:\Users\me\assets\");
        assert_eq!(dir_only.candidates, [r"assets\"]);

        // Preserves '/' if typed, even when windows_paths is true.
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("alpha.png"), b"a").unwrap();
        fs::create_dir(dir.path().join("assets")).unwrap();
        let fwd_prefix = format!("{}/ass", dir.path().display());
        let fwd_res = complete_path_with(&fwd_prefix, None, true);
        assert_eq!(
            fwd_res.completed,
            format!("{}/assets/", dir.path().display())
        );
        assert_eq!(fwd_res.candidates, ["assets/"]);

        #[cfg(windows)]
        {
            let win_prefix = format!(r"{}\a", dir.path().display());
            let win_res = complete_path(&win_prefix, None);
            assert_eq!(win_res.completed, win_prefix);
            assert_eq!(win_res.candidates, ["alpha.png", r"assets\"]);

            let win_dir = format!(r"{}\ass", dir.path().display());
            let win_dir_res = complete_path(&win_dir, None);
            assert_eq!(
                win_dir_res.completed,
                format!(r"{}\assets\", dir.path().display())
            );
            assert_eq!(win_dir_res.candidates, [r"assets\"]);
        }
    }

    #[test]
    fn inspect_attachment_classifies_photo_vs_file_and_rejects_invalid() {
        let dir = tempfile::tempdir().unwrap();
        let photo = dir.path().join("shot.PNG");
        fs::write(&photo, b"1234").unwrap();
        let staged = inspect_attachment(&photo).unwrap();
        assert_eq!(staged.kind, AttachmentKind::Photo);
        assert_eq!(staged.name, "shot.PNG");
        assert_eq!(staged.bytes, 4);

        let doc = dir.path().join("notes.pdf");
        fs::write(&doc, b"pdf").unwrap();
        let staged = inspect_attachment(&doc).unwrap();
        assert_eq!(staged.kind, AttachmentKind::File);
        assert_eq!(staged.name, "notes.pdf");

        assert!(inspect_attachment(&dir.path().join("missing.png")).is_err());
        assert!(inspect_attachment(dir.path()).is_err());

        let empty = dir.path().join("empty.png");
        fs::write(&empty, b"").unwrap();
        assert!(inspect_attachment(&empty).is_err());

        let huge = dir.path().join("huge.bin");
        File::create(&huge)
            .unwrap()
            .set_len(MAX_UPLOAD_BYTES + 1)
            .unwrap();
        assert!(inspect_attachment(&huge).is_err());
    }
}
