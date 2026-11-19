use crate::{load, LoadError, Skills, ENTRY};
use mindcode_core::{ControlKind, Message};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::Mutex;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
struct Entry {
    name: String,
    description: String,
    source: String,
}

#[derive(Deserialize, Serialize)]
struct Update {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    reset: bool,
    added: Vec<Entry>,
    updated: Vec<Entry>,
    removed: Vec<String>,
    notices: Vec<String>,
}

/// A catalog shared by one engine's context updates and `skill_read` tool.
/// Disclosure is reconstructed from the context, so compaction and restored
/// conversations do not depend on a separate in-memory counter.
pub struct SkillCatalog {
    roots: Vec<PathBuf>,
    snapshot: Mutex<Option<Skills>>,
}

impl SkillCatalog {
    pub fn new(roots: Vec<PathBuf>) -> Self {
        Self {
            roots,
            snapshot: Mutex::new(None),
        }
    }

    /// Rescans metadata and reports only changes not already in this context.
    /// An IO failure retains the last complete snapshot and reports a notice.
    pub fn updates(&self, messages: &[Message]) -> Vec<Message> {
        let mut known = BTreeMap::new();
        let mut has_catalog = false;
        let mut previous_notices = Vec::new();
        for message in messages {
            if message.control != Some(ControlKind::Skills) {
                continue;
            }
            let Ok(update) = serde_json::from_str::<Update>(&message.content) else {
                continue;
            };
            if update.kind != "skills_update" {
                continue;
            }
            if update.reset {
                known.clear();
            }
            // Older updates had no reset marker. Entries still establish a
            // catalog; an error notice alone never does.
            has_catalog |= update.reset
                || !update.added.is_empty()
                || !update.updated.is_empty()
                || !update.removed.is_empty();
            for entry in update.added.into_iter().chain(update.updated) {
                known.insert(entry.name.clone(), entry);
            }
            for name in update.removed {
                known.remove(&name);
            }
            previous_notices = update.notices;
        }

        let mut snapshot = self.snapshot.lock().unwrap();
        let mut update = Update {
            kind: "skills_update".into(),
            reset: false,
            added: Vec::new(),
            updated: Vec::new(),
            removed: Vec::new(),
            notices: Vec::new(),
        };
        match scan(&self.roots) {
            Ok((skills, notices)) => {
                update.notices = notices;
                *snapshot = Some(skills);
            }
            Err(problem) => {
                let state = if snapshot.is_some() {
                    "the previous catalog is retained and may be stale"
                } else {
                    "no catalog is available; earlier skill descriptions are unverified and skill_read is unavailable until a scan succeeds"
                };
                update
                    .notices
                    .push(format!("Skill scan failed; {state}: {problem}"));
            }
        }
        if let Some(skills) = snapshot.as_ref() {
            update.reset = !has_catalog;
            let current: BTreeMap<_, _> = skills
                .iter()
                .map(|skill| {
                    (
                        skill.name.clone(),
                        Entry {
                            name: skill.name.clone(),
                            description: skill.description.clone(),
                            source: skill.root.join(ENTRY).display().to_string(),
                        },
                    )
                })
                .collect();
            for (name, entry) in &current {
                match known.get(name) {
                    None => update.added.push(entry.clone()),
                    Some(previous) if previous != entry => update.updated.push(entry.clone()),
                    _ => {}
                }
            }
            update.removed = known
                .keys()
                .filter(|name| !current.contains_key(*name))
                .cloned()
                .collect();
        }
        if !update.reset
            && update.added.is_empty()
            && update.updated.is_empty()
            && update.removed.is_empty()
            && update.notices == previous_notices
        {
            return Vec::new();
        }
        vec![Message::control(
            ControlKind::Skills,
            serde_json::to_string(&update).expect("skill updates serialize"),
        )]
    }

    pub(crate) fn read(&self, skill: &str, path: &str) -> Result<String, (&'static str, String)> {
        let snapshot = self.snapshot.lock().unwrap();
        let skills = snapshot.as_ref().ok_or_else(|| {
            (
                "catalog_unavailable",
                "no successful skill scan is available yet".into(),
            )
        })?;
        skills.read(skill, path)
    }
}

/// A failed filesystem inspection must not look like a successful deletion.
fn scan(roots: &[PathBuf]) -> Result<(Skills, Vec<String>), String> {
    let mut skills: BTreeMap<String, crate::Skill> = BTreeMap::new();
    let mut notices = Vec::new();
    for root in roots {
        let failed = |error: io::Error| format!("cannot scan {}: {error}", root.display());
        let entries = match fs::read_dir(root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(failed(error)),
        };
        let mut directories = Vec::new();
        for entry in entries {
            let directory = entry.map_err(&failed)?.path();
            let metadata = match fs::metadata(&directory) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(failed(error)),
            };
            if !metadata.is_dir() {
                continue;
            }
            let metadata = match fs::metadata(directory.join(ENTRY)) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(failed(error)),
            };
            if metadata.is_file() {
                directories.push(directory);
            }
        }
        directories.sort();
        for directory in directories {
            match load(&directory) {
                Ok(skill) => match skills.get(&skill.name) {
                    Some(known) => {
                        notices.push(format!(
                            "skill {} in {} is hidden by the one in {}",
                            skill.name,
                            directory.display(),
                            known.root.display()
                        ));
                    }
                    None => {
                        skills.insert(skill.name.clone(), skill);
                    }
                },
                Err(LoadError::Invalid(reason)) => notices.push(format!(
                    "skipped {}: {reason}",
                    directory.join(ENTRY).display()
                )),
                Err(LoadError::Io(error)) => return Err(failed(error)),
            }
        }
    }
    Ok((
        Skills {
            skills: skills.into_values().collect(),
        },
        notices,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    struct Directory(PathBuf);

    impl Directory {
        fn new() -> Self {
            let path = std::env::temp_dir().join(mindcode_core::new_id("skill-catalog"));
            fs::create_dir_all(&path).unwrap();
            Self(path.canonicalize().unwrap())
        }

        fn roots(&self) -> Vec<PathBuf> {
            vec![self.0.join("first"), self.0.join("second")]
        }

        fn skill(&self, root: &str, name: &str, description: &str) -> PathBuf {
            let directory = self.0.join(root).join(name);
            fs::create_dir_all(&directory).unwrap();
            fs::write(
                directory.join(ENTRY),
                format!("---\ndescription: {description}\n---\nDetailed body\n"),
            )
            .unwrap();
            directory
        }
    }

    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn next(catalog: &SkillCatalog, context: &mut Vec<Message>) -> Value {
        let updates = catalog.updates(context);
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].control, Some(ControlKind::Skills));
        let update = serde_json::from_str(&updates[0].content).unwrap();
        context.extend(updates);
        update
    }

    #[test]
    fn additions_changes_and_deletions_are_disclosed_once() {
        let directory = Directory::new();
        let catalog = SkillCatalog::new(directory.roots());
        let mut context = Vec::new();
        let update = next(&catalog, &mut context);
        assert_eq!(update["reset"], true);
        assert_eq!(update["added"], serde_json::json!([]));
        assert!(catalog.updates(&context).is_empty());

        let review = directory.skill("first", "review", "Review changes.");
        let update = next(&catalog, &mut context);
        assert_eq!(update["type"], "skills_update");
        assert_eq!(update["reset"], false);
        assert_eq!(update["added"][0]["name"], "review");
        assert_eq!(
            update["added"][0]["source"],
            review.join(ENTRY).to_str().unwrap()
        );
        assert!(!context.last().unwrap().content.contains("Detailed body"));
        assert!(catalog.updates(&context).is_empty());

        directory.skill("first", "review", "Review Rust changes.");
        let update = next(&catalog, &mut context);
        assert_eq!(update["updated"][0]["description"], "Review Rust changes.");
        assert_eq!(update["added"], serde_json::json!([]));
        assert!(catalog.updates(&context).is_empty());

        fs::remove_dir_all(review).unwrap();
        directory.skill("first", "test", "Test changes.");
        let update = next(&catalog, &mut context);
        assert_eq!(update["removed"], serde_json::json!(["review"]));
        assert_eq!(update["added"][0]["name"], "test");

        fs::remove_dir_all(directory.roots()[0].clone()).unwrap();
        let update = next(&catalog, &mut context);
        assert_eq!(update["removed"], serde_json::json!(["test"]));
        assert!(catalog.updates(&context).is_empty());
    }

    #[test]
    fn source_changes_follow_root_precedence() {
        let directory = Directory::new();
        let first = directory.skill("first", "review", "Review.");
        let second = directory.skill("second", "review", "Review.");
        let catalog = SkillCatalog::new(directory.roots());
        let mut context = Vec::new();
        let update = next(&catalog, &mut context);
        assert_eq!(
            update["added"][0]["source"],
            first.join(ENTRY).to_str().unwrap()
        );
        assert_eq!(update["notices"].as_array().unwrap().len(), 1);
        assert!(catalog.updates(&context).is_empty());

        fs::remove_dir_all(first).unwrap();
        let update = next(&catalog, &mut context);
        assert_eq!(
            update["updated"][0]["source"],
            second.join(ENTRY).to_str().unwrap()
        );
        assert_eq!(update["notices"], serde_json::json!([]));
    }

    #[test]
    fn restored_context_deduplicates_and_compacted_context_gets_a_fresh_index() {
        let directory = Directory::new();
        directory.skill("first", "review", "Review.");
        directory.skill("second", "test", "Test.");
        let catalog = SkillCatalog::new(directory.roots());
        let mut context = Vec::new();
        next(&catalog, &mut context);
        let stored = serde_json::to_string(&context).unwrap();
        let restored: Vec<Message> = serde_json::from_str(&stored).unwrap();
        let restarted = SkillCatalog::new(directory.roots());
        assert!(restarted.updates(&restored).is_empty());
        assert!(restarted.read("review", ENTRY).is_ok());

        let mut compacted = vec![Message::control(ControlKind::Summary, "Work so far.")];
        let update = next(&restarted, &mut compacted);
        assert_eq!(update["reset"], true);
        assert_eq!(update["added"].as_array().unwrap().len(), 2);
        assert!(restarted.updates(&compacted).is_empty());

        fs::remove_dir_all(directory.roots()[0].clone()).unwrap();
        fs::remove_dir_all(directory.roots()[1].clone()).unwrap();
        let mut compacted = vec![Message::control(
            ControlKind::Summary,
            "Use review and test.",
        )];
        let update = next(&restarted, &mut compacted);
        assert_eq!(update["reset"], true);
        assert_eq!(update["added"], serde_json::json!([]));
        assert!(restarted.updates(&compacted).is_empty());
    }

    #[test]
    fn filesystem_failures_retain_the_catalog_and_recover_without_false_removals() {
        let directory = Directory::new();
        directory.skill("first", "review", "Review.");
        let catalog = SkillCatalog::new(directory.roots());
        let mut context = Vec::new();
        next(&catalog, &mut context);

        // A file where a root should be fails independently of user permissions.
        fs::write(directory.roots()[1].clone(), "not a directory").unwrap();
        let update = next(&catalog, &mut context);
        assert_eq!(update["removed"], serde_json::json!([]));
        assert!(update["notices"][0].as_str().unwrap().contains("retained"));
        assert!(catalog.read("review", ENTRY).is_ok());
        assert!(catalog.updates(&context).is_empty());

        let mut compacted = vec![Message::control(ControlKind::Summary, "Work so far.")];
        let update = next(&catalog, &mut compacted);
        assert_eq!(update["added"][0]["name"], "review");
        assert!(catalog.updates(&compacted).is_empty());

        let restarted = SkillCatalog::new(directory.roots());
        let mut restored = context.clone();
        let update = next(&restarted, &mut restored);
        assert!(update["notices"][0]
            .as_str()
            .unwrap()
            .contains("no catalog is available"));
        assert_eq!(update["removed"], serde_json::json!([]));
        assert_eq!(
            restarted.read("review", ENTRY).unwrap_err().0,
            "catalog_unavailable"
        );
        assert!(restarted.updates(&restored).is_empty());
        fs::remove_file(directory.roots()[1].clone()).unwrap();
        directory.skill("second", "test", "Test.");
        let update = next(&catalog, &mut context);
        assert_eq!(update["added"][0]["name"], "test");
        assert_eq!(update["notices"], serde_json::json!([]));
        assert!(catalog.read("test", ENTRY).is_ok());
    }

    #[test]
    fn malformed_skills_are_reported_without_blocking_valid_skills() {
        let directory = Directory::new();
        let broken = directory.skill("first", "broken", "Broken.");
        fs::write(broken.join(ENTRY), "no front matter").unwrap();
        directory.skill("first", "review", "Review.");
        let catalog = SkillCatalog::new(directory.roots());
        let mut context = Vec::new();
        let update = next(&catalog, &mut context);
        assert_eq!(update["added"].as_array().unwrap().len(), 1);
        assert_eq!(update["added"][0]["name"], "review");
        assert!(update["notices"][0]
            .as_str()
            .unwrap()
            .contains("front matter"));
        assert!(catalog.updates(&context).is_empty());
    }

    #[test]
    fn an_initial_scan_error_does_not_establish_an_empty_catalog() {
        let directory = Directory::new();
        let roots = directory.roots();
        fs::write(&roots[0], "not a directory").unwrap();
        let catalog = SkillCatalog::new(roots.clone());
        let mut context = Vec::new();
        let update = next(&catalog, &mut context);
        assert_eq!(update["reset"], false);
        assert_eq!(update["added"], serde_json::json!([]));
        assert!(!update["notices"].as_array().unwrap().is_empty());
        assert!(catalog.updates(&context).is_empty());

        fs::remove_file(&roots[0]).unwrap();
        let update = next(&catalog, &mut context);
        assert_eq!(update["reset"], true);
        assert_eq!(update["added"], serde_json::json!([]));
        assert_eq!(update["notices"], serde_json::json!([]));
        assert!(catalog.updates(&context).is_empty());
        assert!(SkillCatalog::new(roots).updates(&context).is_empty());
    }

    #[test]
    fn reset_replaces_earlier_entries_and_legacy_updates_remain_readable() {
        let directory = Directory::new();
        directory.skill("first", "review", "Review.");
        let catalog = SkillCatalog::new(directory.roots());
        let mut context = Vec::new();
        let mut update = next(&catalog, &mut context);
        update.as_object_mut().unwrap().remove("reset");
        context[0].content = update.to_string();
        assert!(SkillCatalog::new(directory.roots())
            .updates(&context)
            .is_empty());

        fs::remove_dir_all(directory.roots()[0].clone()).unwrap();
        context.extend(catalog.updates(&[]));
        assert!(catalog.updates(&context).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_source_paths_do_not_break_serialization() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let directory = Directory::new();
        let root = directory.0.join("unavailable");
        fs::write(&root, "not a directory").unwrap();
        let skill = directory
            .0
            .join(OsString::from_vec(b"review-\xff".to_vec()));
        // Some filesystems reject non-UTF-8 names, so exercise disclosure of
        // a retained snapshot without creating such a directory on disk.
        let catalog = SkillCatalog {
            roots: vec![root],
            snapshot: Mutex::new(Some(Skills {
                skills: vec![crate::Skill {
                    name: "review".into(),
                    description: "Review.".into(),
                    root: skill.clone(),
                }],
            })),
        };
        let mut context = Vec::new();
        let update = next(&catalog, &mut context);
        assert_eq!(
            update["added"][0]["source"],
            skill.join(ENTRY).display().to_string()
        );
        assert_eq!(
            catalog.snapshot.lock().unwrap().as_ref().unwrap().skills[0].root,
            skill
        );
        assert!(catalog.updates(&context).is_empty());
    }
}
