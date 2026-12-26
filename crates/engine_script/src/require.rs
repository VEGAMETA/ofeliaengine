//! Shared Luau require-by-string resolution (ADR 0114, ADR 0128).
//!
//! Used by both the runtime script host (`engine_app::script_require`) and static analysis
//! (`engine_luau_analysis`) so `./`, `../`, `@self`, `.luaurc` aliases, and `init.luau`
//! folder-module navigation follow one single source of truth.

use std::collections::BTreeMap;

/// Luau configuration file holding require-by-string `"aliases"`.
pub const LUAURC: &str = ".luaurc";

/// Parses the `"aliases"` table from a `.luaurc` JSON file, lowercasing keys for Luau's
/// case-insensitive alias lookup.
///
/// Returns `Ok(empty)` when valid JSON has no `"aliases"` object.
///
/// # Errors
///
/// Returns a message when `bytes` is not valid JSON.
pub fn parse_luaurc_aliases(bytes: &[u8]) -> Result<BTreeMap<String, String>, String> {
    let json: serde_json::Value = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    let Some(aliases) = json.get("aliases").and_then(serde_json::Value::as_object) else {
        return Ok(BTreeMap::new());
    };
    Ok(aliases
        .iter()
        .filter_map(|(k, v)| Some((k.to_ascii_lowercase(), v.as_str()?.to_owned())))
        .collect())
}

/// Resolves a Luau require-by-string path `spec` (`./wallet`, `../shared/math`,
/// `@self/guard`, `@lib/vector`) starting from project-relative file `from_file`
/// (using `/`, e.g. `scripts/coin.luau` or `scripts/npc/init.luau`).
///
/// - `has_file(rel_path)` reports whether a project-relative `.luau` file exists (in memory
///   or on disk).
/// - `read_aliases(dir_parts)` returns the lowercased `.luaurc` aliases map in folder
///   `dir_parts` (`&[]` = project root), or `None` when that folder has no `.luaurc`.
///
/// Returns the resolved project-relative `.luau` path (`scripts/wallet.luau`,
/// `scripts/npc/init.luau`), or `None` if `spec` is invalid, climbs above the project root,
/// or names no existing module.
pub fn resolve_module_path<FHas, FAliases>(
    from_file: &str,
    spec: &str,
    mut has_file: FHas,
    mut read_aliases: FAliases,
) -> Option<String>
where
    FHas: FnMut(&str) -> bool,
    FAliases: FnMut(&[String]) -> Option<BTreeMap<String, String>>,
{
    let mut parts = spec.split('/');
    let first = parts.next()?;
    let trimmed = from_file.strip_suffix(".luau").unwrap_or(from_file);
    let from_parts: Vec<String> = trimmed
        .split('/')
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    if from_parts.is_empty() {
        return None;
    }
    let is_init = from_parts.last().is_some_and(|l| l == "init");
    // Logical module path: for `foo/init.luau` it is `["foo"]`; for `foo/bar.luau` it is
    // `["foo", "bar"]`. Matches Luau's `RequireNavigator`: alias `.luaurc` search starts
    // by stepping to parent from the logical module path (so `npc/init.luau` searches
    // `scripts/.luaurc`, while `npc/guard.luau` searches `scripts/npc/.luaurc`).
    let mut at = if is_init {
        from_parts[..from_parts.len() - 1].to_vec()
    } else {
        from_parts.clone()
    };

    match first {
        "." => {
            at.pop()?;
        }
        ".." => {
            at.pop()?;
            at.pop()?;
        }
        alias if alias.starts_with('@') => {
            let mut cur_alias = alias[1..].to_ascii_lowercase();
            if cur_alias.is_empty() {
                return None;
            }
            // `@self` stays at the module's own logical path (an `init.luau`'s folder).
            if cur_alias != "self" {
                let mut config_dir = at.clone();
                let mut seen: Vec<String> = Vec::new();
                // Step up at least once from the logical module path, matching
                // Luau's `Navigator::navigateToAndPopulateConfig`.
                let mut target_opt = None;
                while config_dir.pop().is_some() {
                    if let Some(found) =
                        read_aliases(&config_dir).and_then(|a| a.get(&cur_alias).cloned())
                    {
                        target_opt = Some(found);
                        break;
                    }
                }
                let mut target = target_opt?;
                // Follow chained `@alias` targets with cycle protection.
                while let Some(rest) = target.strip_prefix('@') {
                    if seen.contains(&cur_alias) {
                        return None;
                    }
                    seen.push(cur_alias);
                    let (next_alias_raw, suffix) = match rest.split_once('/') {
                        Some((a, s)) => (a, Some(s)),
                        None => (rest, None),
                    };
                    let next_alias = next_alias_raw.to_ascii_lowercase();
                    if next_alias.is_empty() || next_alias == "self" {
                        return None;
                    }
                    let mut next_target =
                        read_aliases(&config_dir).and_then(|a| a.get(&next_alias).cloned());
                    if next_target.is_none() {
                        while config_dir.pop().is_some() {
                            if let Some(found) =
                                read_aliases(&config_dir).and_then(|a| a.get(&next_alias).cloned())
                            {
                                next_target = Some(found);
                                break;
                            }
                        }
                    }
                    let base = next_target?;
                    cur_alias = next_alias;
                    let resolved = match suffix {
                        Some(s) => format!("{base}/{s}"),
                        None => base,
                    };
                    target = resolved;
                }
                let is_relative = target == "."
                    || target == ".."
                    || target.starts_with("./")
                    || target.starts_with("../");
                if !is_relative {
                    config_dir.clear();
                }
                for c in target.split('/') {
                    match c {
                        "" | "." => {}
                        ".." => {
                            config_dir.pop()?;
                        }
                        c => config_dir.push(c.to_owned()),
                    }
                }
                at = config_dir;
            }
        }
        _ => return None,
    }

    for c in parts {
        match c {
            "" | "." => {}
            ".." => {
                at.pop()?;
            }
            c => at.push(c.to_owned()),
        }
    }

    let joined = at.join("/");
    if !joined.is_empty() && at.last().is_some_and(|l| l != "init") {
        let direct = format!("{joined}.luau");
        if has_file(&direct) {
            return Some(direct);
        }
    }
    let init = if joined.is_empty() {
        String::from("init.luau")
    } else {
        format!("{joined}/init.luau")
    };
    if has_file(&init) {
        return Some(init);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeSet, HashMap};

    #[test]
    fn resolves_relative_init_self_and_luaurc_aliases() {
        let files: BTreeSet<&str> = [
            "scripts/coin.luau",
            "scripts/wallet.luau",
            "scripts/npc/init.luau",
            "scripts/npc/guard.luau",
            "scripts/shared/math.luau",
            "lib/vector.luau",
            "lib/sub/init.luau",
        ]
        .into_iter()
        .collect();
        let mut configs: HashMap<Vec<String>, BTreeMap<String, String>> = HashMap::new();
        configs.insert(
            vec![],
            parse_luaurc_aliases(br#"{"aliases":{"Lib":"./lib","Shared":"scripts/shared"}}"#)
                .unwrap(),
        );
        configs.insert(
            vec![String::from("scripts")],
            parse_luaurc_aliases(br#"{"aliases":{"ParentCoin":"./coin"}}"#).unwrap(),
        );
        configs.insert(
            vec![String::from("scripts"), String::from("npc")],
            parse_luaurc_aliases(br#"{"aliases":{"Local":"./guard"}}"#).unwrap(),
        );

        let resolve = |from: &str, spec: &str| {
            resolve_module_path(
                from,
                spec,
                |p| files.contains(p),
                |dir| configs.get(dir).cloned(),
            )
        };

        assert_eq!(
            resolve("scripts/coin.luau", "./wallet").as_deref(),
            Some("scripts/wallet.luau")
        );
        assert_eq!(
            resolve("scripts/npc/guard.luau", "../shared/math").as_deref(),
            Some("scripts/shared/math.luau")
        );
        assert_eq!(resolve("scripts/npc/guard.luau", "./init"), None);
        assert_eq!(
            resolve("scripts/coin.luau", "./npc").as_deref(),
            Some("scripts/npc/init.luau")
        );
        assert_eq!(
            resolve("scripts/npc/init.luau", "./coin").as_deref(),
            Some("scripts/coin.luau")
        );
        assert_eq!(
            resolve("scripts/npc/init.luau", "@self/guard").as_deref(),
            Some("scripts/npc/guard.luau")
        );
        assert_eq!(
            resolve("scripts/npc/guard.luau", "@lib/vector").as_deref(),
            Some("lib/vector.luau")
        );
        assert_eq!(
            resolve("scripts/npc/guard.luau", "@LIB/sub").as_deref(),
            Some("lib/sub/init.luau")
        );
        assert_eq!(
            resolve("scripts/npc/guard.luau", "@local").as_deref(),
            Some("scripts/npc/guard.luau")
        );
        // `npc/init.luau`'s logical path is `scripts/npc`, so alias lookup begins at
        // parent `scripts/.luaurc` (matching Luau's `RequireNavigator`).
        assert_eq!(resolve("scripts/npc/init.luau", "@local"), None);
        assert_eq!(
            resolve("scripts/npc/init.luau", "@parentcoin").as_deref(),
            Some("scripts/coin.luau")
        );
        assert_eq!(resolve("scripts/coin.luau", "wallet"), None);
        assert_eq!(resolve("scripts/coin.luau", "../../../escape"), None);
    }
}
