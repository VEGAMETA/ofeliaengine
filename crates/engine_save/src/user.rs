use std::path::{Path, PathBuf};

/// Resolve a portable `user://` name relative to the game's per-user folder.
/// Use the player's existing save folder as the root. Rejects absolute paths,
/// empty segments, traversal, reserved device names and Windows aliases.
/// This is lexical validation for game paths. It does not follow or check symlinks.
///
/// ```
/// use std::path::Path;
/// let root = Path::new("profile");
/// assert_eq!(engine_save::user_path(root, "user://quick.save"), Some(root.join("quick.save")));
/// assert_eq!(engine_save::user_path(root, "user://../other"), None);
/// ```
pub fn user_path(root: &Path, uri: &str) -> Option<PathBuf> {
    let tail = uri.strip_prefix("user://")?;
    let mut path = root.to_owned();
    if tail.is_empty() {
        return Some(path);
    }
    for part in tail.split('/') {
        if part.is_empty()
            || part.ends_with(['.', ' '])
            || part
                .chars()
                .any(|c| c.is_control() || r#"<>:"\|?*"#.contains(c))
        {
            return None;
        }
        let base = part.split('.').next()?.trim_end().to_ascii_uppercase();
        if matches!(
            base.as_str(),
            "CON" | "NUL" | "PRN" | "AUX" | "CONIN$" | "CONOUT$"
        ) || ["COM", "LPT"].iter().any(|p| {
            base.strip_prefix(p).is_some_and(|tail| {
                matches!(
                    tail,
                    "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
            })
        }) {
            return None;
        }
        path.push(part);
    }
    Some(path)
}

#[test]
fn game_paths_stay_relative_on_all_hosts() {
    let root = Path::new("player");
    assert_eq!(user_path(root, "user://"), Some(root.to_owned()));
    assert_eq!(
        user_path(root, "user://音乐/slot.save"),
        Some(root.join("音乐").join("slot.save"))
    );
    for bad in [
        "../x",
        "/x",
        "x/./a",
        "C:/file",
        "a//b",
        "a\\..\\b",
        "slot:ads",
        "file.",
        "foo/COM3.save",
        "NUL",
        "lpt².bin",
        "dir /x",
    ] {
        assert!(user_path(root, &format!("user://{bad}")).is_none(), "{bad}");
    }
    assert!(user_path(root, "x.save").is_none());
}
