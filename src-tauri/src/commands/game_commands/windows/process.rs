use super::*;

// ── Windows process pattern builders ─────────────────────────────────────────

pub(crate) fn map_native_path_to_wine_path(
    prefix_root: &std::path::Path,
    native_path: &std::path::Path,
) -> Option<String> {
    let canonical_native = canonicalize_or_original(native_path);
    let dosdevices_dir = prefix_root.join("dosdevices");
    if dosdevices_dir.is_dir() {
        let entries = fs::read_dir(&dosdevices_dir).ok()?;
        for entry in entries.filter_map(|entry| entry.ok()) {
            let device_name = entry.file_name().to_string_lossy().to_string();
            if device_name.len() != 2 || !device_name.ends_with(':') {
                continue;
            }

            let mapped_target = fs::canonicalize(entry.path()).unwrap_or_else(|_| entry.path());
            if !canonical_native.starts_with(&mapped_target) {
                continue;
            }

            let relative = canonical_native.strip_prefix(&mapped_target).ok()?;
            let mut wine_path = format!("{}\\", device_name.to_uppercase());
            let relative_path = relative
                .components()
                .map(|component| component.as_os_str().to_string_lossy().to_string())
                .collect::<Vec<_>>()
                .join("\\");
            wine_path.push_str(&relative_path);
            return Some(wine_path.trim_end_matches('\\').to_string());
        }
    }

    let drive_c_root = prefix_root.join("drive_c");
    let canonical_drive_c = canonicalize_or_original(&drive_c_root);
    if canonical_native.starts_with(&canonical_drive_c) {
        let relative = canonical_native.strip_prefix(&canonical_drive_c).ok()?;
        let relative_path = relative
            .components()
            .map(|component| component.as_os_str().to_string_lossy().to_string())
            .collect::<Vec<_>>()
            .join("\\");
        return Some(format!("C:\\{}", relative_path));
    }

    None
}

/// Give a Wine bottle a drive letter that reaches `share_root`, so a path
/// beneath it can be written into a Windows-side config. This is what
/// `winecfg` does to map a drive: one symlink in `dosdevices`. Nothing else in
/// the bottle is touched, and an existing mapping is left as it is.
///
/// Returns the letter that was added, or `None` when nothing had to be done.
pub(crate) fn ensure_wine_drive_for_path(
    prefix_root: &std::path::Path,
    share_root: &std::path::Path,
) -> Result<Option<char>, String> {
    if map_native_path_to_wine_path(prefix_root, share_root).is_some() {
        return Ok(None);
    }
    let dosdevices = prefix_root.join("dosdevices");
    if !dosdevices.is_dir() || !share_root.is_dir() {
        return Ok(None);
    }
    let target = fs::canonicalize(share_root).map_err(|error| error.to_string())?;
    let letter = ('d'..='y')
        .rev()
        .find(|letter| fs::symlink_metadata(dosdevices.join(format!("{letter}:"))).is_err())
        .ok_or_else(|| "Every drive letter in this Wine bottle is already in use".to_string())?;
    #[cfg(unix)]
    std::os::unix::fs::symlink(&target, dosdevices.join(format!("{letter}:")))
        .map_err(|error| format!("Could not map drive {letter}: in the Wine bottle: {error}"))?;
    #[cfg(not(unix))]
    return Ok(None);
    if map_native_path_to_wine_path(prefix_root, share_root).is_none() {
        return Err(format!(
            "The Wine bottle still cannot reach {}",
            share_root.display()
        ));
    }
    log::info!(
        "[wine] Mapped drive {}: to {} in {}",
        letter.to_ascii_uppercase(),
        target.display(),
        prefix_root.display()
    );
    Ok(Some(letter))
}

pub(crate) fn build_windows_process_match_patterns(
    executable_path: &std::path::Path,
) -> Vec<String> {
    let mut patterns = Vec::new();
    push_unique_pattern(&mut patterns, build_process_match_pattern(executable_path));

    let prefix_root = find_wine_prefix_root(executable_path);

    if let Some(ref prefix_root) = prefix_root {
        if let Some(windows_path) = map_native_path_to_wine_path(prefix_root, executable_path) {
            push_unique_pattern(&mut patterns, regex::escape(&windows_path));
        }
    }

    if let Some(file_name) = executable_path.file_name().and_then(|value| value.to_str()) {
        push_unique_pattern(&mut patterns, regex::escape(file_name));
        // On Unix/macOS, Wine runs all Windows executables as `wine64` — the exe name
        // does not appear as the process name. Add a case-insensitive variant so that
        // `pgrep -f` can still find it when Wine includes it in the command-line args.
        #[cfg(unix)]
        {
            let file_name_lower = file_name.to_lowercase();
            if file_name_lower != file_name {
                push_unique_pattern(&mut patterns, regex::escape(&file_name_lower));
            }
        }
    }

    patterns
}

/// Returns process-match patterns that use the Wineskin/PortingKit bundle's `wineserver`
/// as a sentinel process.
///
/// On macOS, Wine renames all Windows processes to `wine64`, so the game's own
/// executable name never appears in `ps aux`. The `wineserver` for a given bundle
/// is alive as long as ANY Wine process (game, Steam, helper) runs inside that prefix,
/// and its full path is unique to that bundle.
///
/// **Important**: These patterns MUST NOT be used for the pre-launch "is already running"
/// check, because the wineserver may already be running from Steam or another app inside
/// the same bundle. Use them only for `wait_for_process_start_patterns` after launching.
#[cfg(target_os = "macos")]
pub(crate) fn build_windows_wineskin_bundle_patterns(
    executable_path: &std::path::Path,
) -> Option<Vec<String>> {
    let prefix_root = find_wine_prefix_root(executable_path);

    let bundle_path = find_enclosing_app_bundle(executable_path)
        .or_else(|| prefix_root.as_deref().and_then(find_enclosing_app_bundle))?;

    // Confirm this is a Wineskin/KegWorks-style bundle.
    let macos_dir = bundle_path.join("Contents").join("MacOS");
    let is_wineskin = [
        "Sikarugir",
        "launcher",
        "wineskinlauncher",
        "WineskinLauncher",
    ]
    .iter()
    .any(|name| macos_dir.join(name).exists());

    if !is_wineskin {
        return None;
    }

    let mut patterns = Vec::new();

    // Primary: the canonical wineserver binary path — unique to this bundle.
    let wineserver_path = bundle_path
        .join("Contents")
        .join("SharedSupport")
        .join("wine")
        .join("bin")
        .join("wineserver");
    if wineserver_path.exists() {
        push_unique_pattern(
            &mut patterns,
            regex::escape(&wineserver_path.to_string_lossy()),
        );
    }

    // Fallback: the bundle path itself appears in the wineserver cmdline on macOS
    // (e.g. ".../Steambuild 32 64bit DXVK.app/.../wineserver").
    push_unique_pattern(&mut patterns, regex::escape(&bundle_path.to_string_lossy()));

    if patterns.is_empty() {
        None
    } else {
        Some(patterns)
    }
}

#[cfg(windows)]
pub(crate) fn unescape_regex_literal(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut escaped = false;

    for ch in text.chars() {
        if escaped {
            out.push(ch);
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else {
            out.push(ch);
        }
    }

    out
}

#[cfg(windows)]
pub(crate) fn windows_image_name_from_pattern(pattern: &str) -> Option<String> {
    let literal = unescape_regex_literal(pattern);
    let image_name = literal
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(literal.as_str())
        .trim_matches('"')
        .trim();

    if image_name.is_empty() {
        None
    } else {
        Some(image_name.to_string())
    }
}

#[cfg(windows)]
pub(crate) fn is_windows_process_running_tasklist(image_name: &str) -> bool {
    use std::os::windows::process::CommandExt;

    std::process::Command::new("tasklist")
        .creation_flags(0x08000000)
        .args([
            "/FI",
            &format!("IMAGENAME eq {}", image_name),
            "/NH",
            "/FO",
            "CSV",
        ])
        .output()
        .map(|out| {
            if !out.status.success() {
                return false;
            }
            let text = String::from_utf8_lossy(&out.stdout).to_lowercase();
            text.contains(&image_name.to_lowercase())
        })
        .unwrap_or(false)
}

#[cfg(all(test, unix))]
mod profile_path_translation_tests {
    use super::*;

    /// A profile lives on the host; the game inside the bottle reads Windows
    /// paths, so a profile-rooted BepInEx has to be handed over translated.
    #[test]
    fn a_host_profile_becomes_a_drive_letter_path() {
        let root = std::env::temp_dir().join(format!(
            "r2modmac-winpath-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let prefix = root.join("Bottles/Steam");
        let home = root.join("home");
        fs::create_dir_all(prefix.join("dosdevices")).unwrap();
        fs::create_dir_all(prefix.join("drive_c")).unwrap();
        fs::create_dir_all(home.join("profiles/abc/BepInEx/core")).unwrap();
        std::os::unix::fs::symlink(prefix.join("drive_c"), prefix.join("dosdevices/c:")).unwrap();
        std::os::unix::fs::symlink(&root, prefix.join("dosdevices/z:")).unwrap();

        let translated =
            map_native_path_to_wine_path(&prefix, &home.join("profiles/abc/BepInEx")).unwrap();

        assert!(translated.starts_with("Z:\\"), "{translated}");
        assert!(
            translated.ends_with("profiles\\abc\\BepInEx"),
            "{translated}"
        );
        assert!(!translated.contains('/'), "{translated}");

        // Any mapped drive is a valid answer for a path inside the bottle, so
        // this only asks for a drive-letter path, not for a particular letter.
        // The drive's own root is just `C:`, so it may be as short as two bytes.
        let inside = map_native_path_to_wine_path(&prefix, &prefix.join("drive_c")).unwrap();
        assert!(inside.len() >= 2 && inside.as_bytes()[1] == b':', "{inside}");

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_path_outside_every_mapped_drive_translates_to_nothing() {
        let root = std::env::temp_dir().join(format!(
            "r2modmac-winpath-none-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let prefix = root.join("prefix");
        fs::create_dir_all(prefix.join("dosdevices")).unwrap();
        fs::create_dir_all(prefix.join("drive_c")).unwrap();
        std::os::unix::fs::symlink(prefix.join("drive_c"), prefix.join("dosdevices/c:")).unwrap();

        assert!(map_native_path_to_wine_path(&prefix, &root.join("elsewhere")).is_none());

        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_bottle_without_a_drive_for_the_share_gets_exactly_one_link() {
        let root = std::env::temp_dir().join(format!("r2modmac-winmap-{}", uuid::Uuid::new_v4()));
        let prefix = root.join("Bottle");
        let share = root.join("data/profiles");
        fs::create_dir_all(prefix.join("dosdevices")).unwrap();
        fs::create_dir_all(prefix.join("drive_c")).unwrap();
        fs::create_dir_all(share.join("abc/BepInEx")).unwrap();
        std::os::unix::fs::symlink(prefix.join("drive_c"), prefix.join("dosdevices/c:")).unwrap();
        // The newest letter is taken already, so the next free one is used.
        let _ = std::os::unix::fs::symlink(root.join("nowhere"), prefix.join("dosdevices/y:"));

        let before = fs::read_dir(prefix.join("dosdevices")).unwrap().count();
        let added = ensure_wine_drive_for_path(&prefix, &share).unwrap();
        assert!(added.is_some() || map_native_path_to_wine_path(&prefix, &share).is_some());
        let mapped = map_native_path_to_wine_path(&prefix, &share.join("abc/BepInEx")).unwrap();
        assert!(mapped.ends_with(":\\abc\\BepInEx"), "{mapped}");
        assert!(!mapped.contains('/'));

        // Already reachable: nothing more is added.
        let after = fs::read_dir(prefix.join("dosdevices")).unwrap().count();
        assert_eq!(ensure_wine_drive_for_path(&prefix, &share).unwrap(), None);
        assert_eq!(
            fs::read_dir(prefix.join("dosdevices")).unwrap().count(),
            after
        );
        assert!(after <= before + 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn an_existing_drive_that_reaches_the_share_is_left_alone() {
        let root = std::env::temp_dir().join(format!("r2modmac-winmap-{}", uuid::Uuid::new_v4()));
        let prefix = root.join("Bottle");
        let share = root.join("data/profiles");
        fs::create_dir_all(prefix.join("dosdevices")).unwrap();
        fs::create_dir_all(&share).unwrap();
        std::os::unix::fs::symlink(&root, prefix.join("dosdevices/z:")).unwrap();
        assert_eq!(ensure_wine_drive_for_path(&prefix, &share).unwrap(), None);
        assert_eq!(fs::read_dir(prefix.join("dosdevices")).unwrap().count(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_path_that_is_not_a_bottle_is_never_modified() {
        let root = std::env::temp_dir().join(format!("r2modmac-winmap-{}", uuid::Uuid::new_v4()));
        let share = root.join("profiles");
        fs::create_dir_all(&share).unwrap();
        assert_eq!(
            ensure_wine_drive_for_path(&root.join("no-bottle"), &share).unwrap(),
            None
        );
        assert!(!root.join("no-bottle").exists());
        fs::remove_dir_all(root).unwrap();
    }
}
