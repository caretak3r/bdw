//! Remembers which groups are folded, per project, in
//! `~/.config/bdw/folds/<project path>` (one group key per line).

use std::collections::HashSet;
use std::path::{Path, PathBuf};

fn file_for(root: &Path) -> Option<PathBuf> {
    // Hex-escape everything but alphanumerics so distinct paths never share a file.
    let name: String = root
        .to_string_lossy()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_string()
            } else {
                format!("_{:x}_", c as u32)
            }
        })
        .collect();
    crate::theme::config_dir().map(|dir| dir.join("folds").join(name))
}

fn parse(text: &str) -> HashSet<String> {
    text.lines()
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

/// Best-effort: a missing or unreadable file means nothing is folded.
pub(crate) fn load(root: &Path) -> HashSet<String> {
    file_for(root)
        .and_then(|path| std::fs::read_to_string(path).ok())
        .map(|text| parse(&text))
        .unwrap_or_default()
}

/// Best-effort, like the theme file: a write failure only costs persistence.
/// An empty set removes the file instead of leaving a stale one behind.
pub(crate) fn save(root: &Path, collapsed: &HashSet<String>) {
    let Some(path) = file_for(root) else {
        return;
    };
    if collapsed.is_empty() {
        let _ = std::fs::remove_file(path);
        return;
    }
    if let Some(parent) = path.parent() {
        if std::fs::create_dir_all(parent).is_err() {
            return;
        }
    }
    let mut keys: Vec<&str> = collapsed.iter().map(String::as_str).collect();
    keys.sort_unstable();
    let _ = std::fs::write(path, keys.join("\n"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_roundtrip_through_the_file_format() {
        let keys: HashSet<String> = ["status:CLOSED", "epic:bdw-3am", "epic:(no epic)"]
            .map(String::from)
            .into();
        let mut sorted: Vec<&str> = keys.iter().map(String::as_str).collect();
        sorted.sort_unstable();
        assert_eq!(parse(&sorted.join("\n")), keys);
    }

    #[test]
    fn different_projects_get_different_files() {
        assert_ne!(
            file_for(Path::new("/work/a-b")),
            file_for(Path::new("/work/a/b"))
        );
    }
}
