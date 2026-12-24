//! `cargo xtask changelog`: every entry under a released version is in CHANGELOG.md at that version's tag. A branch from
//! before a release merges its entry into the section the release renamed, without a conflict (HARN-229).

use std::fs;
use std::path::Path;
use std::process::Command;

use crate::output;

pub fn changelog(root: &Path) -> Result<(), String> {
    let git = |args: &[&str]| output(Command::new("git").current_dir(root).args(args));
    let path = root.join("CHANGELOG.md");
    let current = fs::read_to_string(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let tags = git(&["tag", "--list", "v*"])?;
    let late = late_entries(&current, |version| {
        let tag = format!("v{version}");
        if tags.lines().any(|t| t == tag) { git(&["show", &format!("{tag}:CHANGELOG.md")]).map(Some) } else { Ok(None) }
    })?;
    if late.is_empty() {
        return Ok(());
    }
    Err(format!(
        "CHANGELOG.md has entries under a version whose tag doesn't have them. Move a late one to Unreleased (or to the \
         first release that has the change); put the text of a changed one back:\n{}",
        late.join("\n")
    ))
}

/// The entries that the tag of their version doesn't have, as `<version>: <first line>`. `at_tag` returns the changelog at
/// a version's tag, None without a tag: only the newest version may lack one, between its commit and its tag.
fn late_entries(current: &str, at_tag: impl Fn(&str) -> Result<Option<String>, String>) -> Result<Vec<String>, String> {
    let mut late = Vec::new();
    let released = sections(current).into_iter().filter(|(version, _)| *version != "Unreleased");
    for (index, (version, entries)) in released.enumerate() {
        let Some(tagged) = at_tag(version)? else {
            if index == 0 {
                continue;
            }
            return Err(format!("no tag v{version}: fetch the tags (git fetch --tags)"));
        };
        // Anywhere in the tagged file: an entry moved here from an older section is where it belongs.
        let tagged: Vec<String> = sections(&tagged).into_iter().flat_map(|(_, entries)| entries).collect();
        let missing = entries.iter().filter(|entry| !tagged.contains(entry));
        late.extend(missing.map(|entry| format!("{version}: {}", entry.lines().next().unwrap_or_default())));
    }
    Ok(late)
}

/// Each `## <version> …` section with its `- ` entries, blank lines left out.
fn sections(changelog: &str) -> Vec<(&str, Vec<String>)> {
    let mut sections: Vec<(&str, Vec<String>)> = Vec::new();
    for line in changelog.lines().map(str::trim_end).filter(|line| !line.is_empty()) {
        if let Some(heading) = line.strip_prefix("## ") {
            sections.push((heading.split(' ').next().unwrap_or(heading), Vec::new()));
        } else if let Some((_, entries)) = sections.last_mut() {
            match entries.last_mut() {
                Some(entry) if !line.starts_with("- ") => {
                    entry.push('\n');
                    entry.push_str(line);
                }
                _ => entries.push(line.into()),
            }
        }
    }
    sections
}

#[cfg(test)]
mod tests {
    use super::*;

    const AT_0_1: &str = "# Changelog\n\n## 0.1.0 (2026-01-01)\n\n- One\n  more.\n";
    const AT_0_2: &str = "# Changelog\n\n## 0.2.0 (2026-02-01)\n\n- Two.\n\n## 0.1.0 (2026-01-01)\n\n- One\n  more.\n- Late.\n";

    fn late(current: &str) -> Result<Vec<String>, String> {
        late_entries(current, |version| {
            Ok(match version {
                "0.1.0" => Some(AT_0_1.into()),
                "0.2.0" => Some(AT_0_2.into()),
                _ => None,
            })
        })
    }

    #[test]
    fn an_entry_merged_into_a_released_section_is_late() {
        assert_eq!(late(AT_0_2), Ok(vec!["0.1.0: - Late.".into()]));
        assert_eq!(late(&AT_0_1.replace("more.", "changed.")), Ok(vec!["0.1.0: - One".into()]));
    }

    #[test]
    fn a_late_entry_moved_to_unreleased_or_to_the_release_that_has_it_passes() {
        assert_eq!(late("## Unreleased\n\n- Late.\n\n## 0.1.0 (2026-01-01)\n\n- One\n  more.\n"), Ok(vec![]));
        assert_eq!(late("## 0.2.0 (2026-02-01)\n\n- Two.\n- Late.\n\n## 0.1.0 (2026-01-01)\n\n- One\n  more.\n"), Ok(vec![]));
    }

    #[test]
    fn only_the_newest_version_may_have_no_tag_yet() {
        assert_eq!(late("## Unreleased\n\n## 0.3.0 (2026-03-01)\n\n- Three.\n\n## 0.1.0 (2026-01-01)\n"), Ok(vec![]));
        assert!(late("## 0.2.0 (2026-02-01)\n\n## 0.0.9 (2025-12-01)\n\n- Old.\n").unwrap_err().contains("v0.0.9"));
    }
}
