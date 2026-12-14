use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

const MAX_FALLBACK_SESSIONS: usize = 8;

pub(crate) fn recent_sessions(home: &Path, already_checked: Option<&Path>) -> Vec<PathBuf> {
    let Ok(projects) = std::fs::read_dir(home.join(".claude/projects")) else {
        return Vec::new();
    };
    let mut sessions = Vec::new();
    for project in projects.flatten().filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir())) {
        let Ok(files) = std::fs::read_dir(project.path()) else { continue };
        for file in files.flatten() {
            let path = file.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl")
                || Some(path.as_path()) == already_checked
            {
                continue;
            }
            if let Ok(meta) = file.metadata() && meta.is_file() {
                sessions.push((meta.modified().unwrap_or(UNIX_EPOCH), path));
            }
        }
    }
    sessions.sort_unstable_by(|left, right| right.cmp(left));
    sessions.into_iter().take(MAX_FALLBACK_SESSIONS).map(|(_, path)| path).collect()
}
