//! W3-31 S3 skill update diff engine. Port of upstream
//! `skill-update-diff.ts`: bounded LCS unified line diff
//! with shared budgets (4M cells/file, 24M cells and 1M
//! chars per response, 1,000 files), omitted-path
//! `not_compared` rows from scan warnings, and the
//! repository-subset partial snapshot refusal.

use std::collections::{BTreeMap, HashSet};

use serde_json::{Value, json};

use super::skill_scan::{InventoryFile, PackageMode, ScannedSkillSource};

const MAX_DIFF_CELLS: usize = 4_000_000;
const MAX_UPDATE_DIFF_CELLS: usize = 24_000_000;
const MAX_UPDATE_DIFF_CHARS: usize = 1_000_000;
const MAX_UPDATE_DIFF_FILES: usize = 1_000;
const CONTEXT_LINES: usize = 3;
const NO_FINAL_NEWLINE: &str = "\n\\ No newline at end of file";

#[derive(Debug, Clone)]
pub struct DiffFile {
    pub path: String,
    pub content: String,
    pub encoding: Option<String>,
    pub executable: bool,
}

impl From<&InventoryFile> for DiffFile {
    fn from(file: &InventoryFile) -> Self {
        DiffFile {
            path: file.path.clone(),
            content: file.content.clone(),
            encoding: file.encoding.clone(),
            executable: file.executable,
        }
    }
}

fn file_lines(text: &str) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut lines: Vec<String> = text.split('\n').map(str::to_owned).collect();
    match lines.last() {
        Some(last) if last.is_empty() => {
            lines.pop();
        }
        _ => {
            if let Some(last) = lines.last_mut() {
                last.push_str(NO_FINAL_NEWLINE);
            }
        }
    }
    lines
}

struct DiffRow {
    kind: char,
    text: String,
    old_line: usize,
    new_line: usize,
}

fn line_diff(before: &str, after: &str, max_cells: usize) -> (Option<String>, usize) {
    if before == after {
        return (Some(String::new()), 0);
    }
    let a = file_lines(before);
    let b = file_lines(after);
    let mut head = 0usize;
    while head < a.len() && head < b.len() && a[head] == b[head] {
        head += 1;
    }
    let mut tail = 0usize;
    while tail < a.len() - head
        && tail < b.len() - head
        && a[a.len() - 1 - tail] == b[b.len() - 1 - tail]
    {
        tail += 1;
    }
    let mid_a = &a[head..a.len() - tail];
    let mid_b = &b[head..b.len() - tail];
    let cells = (mid_a.len() + 1) * (mid_b.len() + 1);
    if cells > max_cells {
        return (None, cells);
    }
    let width = mid_b.len() + 1;
    let mut lcs = vec![vec![0u32; width]; mid_a.len() + 1];
    for i in (0..mid_a.len()).rev() {
        for j in (0..mid_b.len()).rev() {
            lcs[i][j] = if mid_a[i] == mid_b[j] {
                lcs[i + 1][j + 1] + 1
            } else {
                lcs[i + 1][j].max(lcs[i][j + 1])
            };
        }
    }
    let mut rows: Vec<DiffRow> = Vec::new();
    for (k, line) in a.iter().take(head).enumerate() {
        rows.push(DiffRow {
            kind: ' ',
            text: line.clone(),
            old_line: k + 1,
            new_line: k + 1,
        });
    }
    let (mut i, mut j) = (0usize, 0usize);
    while i < mid_a.len() || j < mid_b.len() {
        if i < mid_a.len() && j < mid_b.len() && mid_a[i] == mid_b[j] {
            rows.push(DiffRow {
                kind: ' ',
                text: mid_a[i].clone(),
                old_line: head + i + 1,
                new_line: head + j + 1,
            });
            i += 1;
            j += 1;
        } else if i < mid_a.len() && (j >= mid_b.len() || lcs[i + 1][j] >= lcs[i][j + 1]) {
            rows.push(DiffRow {
                kind: '-',
                text: mid_a[i].clone(),
                old_line: head + i + 1,
                new_line: head + j,
            });
            i += 1;
        } else {
            rows.push(DiffRow {
                kind: '+',
                text: mid_b[j].clone(),
                old_line: head + i,
                new_line: head + j + 1,
            });
            j += 1;
        }
    }
    for k in 0..tail {
        rows.push(DiffRow {
            kind: ' ',
            text: a[a.len() - tail + k].clone(),
            old_line: a.len() - tail + k + 1,
            new_line: b.len() - tail + k + 1,
        });
    }
    let changed: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter(|(_, row)| row.kind != ' ')
        .map(|(index, _)| index)
        .collect();
    let mut hunks: Vec<(usize, usize)> = Vec::new();
    for index in changed {
        let start = index.saturating_sub(CONTEXT_LINES);
        let end = (index + CONTEXT_LINES).min(rows.len() - 1);
        match hunks.last_mut() {
            Some(last) if start <= last.1 + 1 => {
                last.1 = last.1.max(end);
            }
            _ => hunks.push((start, end)),
        }
    }
    let diff = hunks
        .iter()
        .map(|&(start, end)| {
            let slice = &rows[start..=end];
            let old_count = slice.iter().filter(|row| row.kind != '+').count();
            let new_count = slice.iter().filter(|row| row.kind != '-').count();
            let old_start = if old_count > 0 {
                slice
                    .iter()
                    .find(|row| row.kind != '+')
                    .map(|row| row.old_line)
                    .unwrap_or(0)
            } else {
                slice.first().map(|row| row.old_line).unwrap_or(0)
            };
            let new_start = if new_count > 0 {
                slice
                    .iter()
                    .find(|row| row.kind != '-')
                    .map(|row| row.new_line)
                    .unwrap_or(0)
            } else {
                slice.first().map(|row| row.new_line).unwrap_or(0)
            };
            let mut out = format!("@@ -{old_start},{old_count} +{new_start},{new_count} @@");
            for row in slice {
                out.push('\n');
                out.push(row.kind);
                out.push_str(&row.text);
            }
            out
        })
        .collect::<Vec<String>>()
        .join("\n");
    (Some(diff), cells)
}

pub struct SkillPackageDiff {
    pub files: Vec<Value>,
    pub truncated: bool,
}

pub fn diff_skill_package_files(
    installed: &[DiffFile],
    latest: &[DiffFile],
    omitted_installed: &HashSet<String>,
    omitted_latest: &HashSet<String>,
) -> SkillPackageDiff {
    let before: BTreeMap<&str, &DiffFile> = installed
        .iter()
        .map(|file| (file.path.as_str(), file))
        .collect();
    let after: BTreeMap<&str, &DiffFile> = latest
        .iter()
        .map(|file| (file.path.as_str(), file))
        .collect();
    let mut paths: Vec<&str> = Vec::new();
    for path in before
        .keys()
        .copied()
        .chain(after.keys().copied())
        .chain(omitted_installed.iter().map(String::as_str))
        .chain(omitted_latest.iter().map(String::as_str))
    {
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    paths.sort_unstable();
    fn text_of(file: &DiffFile) -> Option<&str> {
        if file.encoding.as_deref() == Some("base64") {
            None
        } else {
            Some(file.content.as_str())
        }
    }
    let mut files: Vec<Value> = Vec::new();
    let mut cells = 0usize;
    let mut chars = 0usize;
    let mut truncated = false;
    let last_path = paths.last().copied();
    for file_path in paths {
        let old = before.get(file_path).copied();
        let next = after.get(file_path).copied();
        if omitted_installed.contains(file_path) || omitted_latest.contains(file_path) {
            files.push(json!({
                "path": file_path,
                "change": "not_compared",
                "binary": false,
                "executableChanged": false,
                "diff": null,
                "diffUnavailable": "omitted",
            }));
        } else {
            let same_content = old.is_some()
                && next.is_some()
                && old.unwrap().content == next.unwrap().content
                && old.unwrap().encoding.as_deref().unwrap_or("utf8")
                    == next.unwrap().encoding.as_deref().unwrap_or("utf8");
            let executable_changed = old.is_some()
                && next.is_some()
                && old.unwrap().executable != next.unwrap().executable;
            if !(same_content && !executable_changed) {
                let change = if old.is_none() {
                    "added"
                } else if next.is_none() {
                    "removed"
                } else {
                    "modified"
                };
                let old_text = old.and_then(text_of);
                let new_text = next.and_then(text_of);
                let binary =
                    (old.is_some() && old_text.is_none()) || (next.is_some() && new_text.is_none());
                let mut diff: Option<String> = None;
                let mut diff_unavailable: Option<&str> = if binary { Some("binary") } else { None };
                if !binary {
                    let budget = MAX_DIFF_CELLS.min(MAX_UPDATE_DIFF_CELLS.saturating_sub(cells));
                    let (result, result_cells) =
                        line_diff(old_text.unwrap_or(""), new_text.unwrap_or(""), budget);
                    match result {
                        None => {
                            diff_unavailable = Some(if result_cells > MAX_DIFF_CELLS {
                                "too_large"
                            } else {
                                "budget"
                            });
                            if diff_unavailable == Some("budget") {
                                truncated = true;
                            }
                        }
                        Some(text) => {
                            if chars + text.len() > MAX_UPDATE_DIFF_CHARS {
                                cells += result_cells;
                                diff_unavailable = Some("budget");
                                truncated = true;
                            } else {
                                cells += result_cells;
                                chars += text.len();
                                diff = Some(text);
                            }
                        }
                    }
                }
                files.push(json!({
                    "path": file_path,
                    "change": change,
                    "binary": binary,
                    "executableChanged": executable_changed,
                    "diff": diff,
                    "diffUnavailable": diff_unavailable,
                }));
            }
        }
        if files.len() >= MAX_UPDATE_DIFF_FILES && Some(file_path) != last_path {
            truncated = true;
            break;
        }
    }
    SkillPackageDiff { files, truncated }
}

fn omitted_paths<F>(warnings: &[String], mut to_package_path: F) -> HashSet<String>
where
    F: FnMut(&str) -> Option<String>,
{
    let mut paths = HashSet::new();
    for warning in warnings {
        let Some((path, rest)) = warning.split_once(" — ") else {
            continue;
        };
        if !rest.contains("not included") && !rest.contains("couldn’t be included") {
            continue;
        }
        if let Some(package_path) = to_package_path(path.trim()) {
            paths.insert(package_path);
        }
    }
    paths
}

pub enum PackageSnapshot {
    Files(Vec<DiffFile>, HashSet<String>),
    Partial(String),
}

pub fn package_snapshot(
    scan: &ScannedSkillSource,
    package_mode: Option<PackageMode>,
    skill_path: &str,
) -> PackageSnapshot {
    if package_mode == Some(PackageMode::Repository) {
        if scan.package_mode != Some(PackageMode::Repository)
            || scan.repository_subset == Some(true)
            || scan.repository_files.is_none()
        {
            return PackageSnapshot::Partial(
                "The repository is larger than the supported package size, so its revisions cannot be compared file by file."
                    .to_owned(),
            );
        }
        let mut warnings = scan.warnings.clone();
        if let Some(pkg) = &scan.repository_package {
            warnings.extend(pkg.warnings.iter().cloned());
        }
        let omitted = omitted_paths(&warnings, |path| Some(path.to_owned()));
        let files = scan
            .repository_files
            .as_ref()
            .map(|files| files.iter().map(DiffFile::from).collect())
            .unwrap_or_default();
        return PackageSnapshot::Files(files, omitted);
    }
    let skill = scan.skills.iter().find(|s| s.path == skill_path);
    let dir = match skill_path.rsplit_once('/') {
        Some((dir, _)) => dir.to_owned(),
        None => ".".to_owned(),
    };
    let prefix = if dir == "." {
        String::new()
    } else {
        format!("{dir}/")
    };
    let omitted = match skill {
        Some(skill) => omitted_paths(&skill.warnings, |repository_path| {
            if repository_path == skill_path {
                Some("SKILL.md".to_owned())
            } else {
                repository_path
                    .strip_prefix(prefix.as_str())
                    .map(str::to_owned)
            }
        }),
        None => HashSet::new(),
    };
    let files = skill
        .map(|skill| skill.files.iter().map(DiffFile::from).collect())
        .unwrap_or_default();
    PackageSnapshot::Files(files, omitted)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str, content: &str) -> DiffFile {
        DiffFile {
            path: path.to_owned(),
            content: content.to_owned(),
            encoding: None,
            executable: false,
        }
    }

    #[test]
    fn unified_diff_hunk_shape() {
        let diff = diff_skill_package_files(
            &[file("SKILL.md", "a\nb\nc\n")],
            &[file("SKILL.md", "a\nx\nc\n")],
            &HashSet::new(),
            &HashSet::new(),
        );
        assert!(!diff.truncated);
        assert_eq!(diff.files.len(), 1);
        assert_eq!(diff.files[0]["change"], json!("modified"));
        assert_eq!(
            diff.files[0]["diff"],
            json!("@@ -1,3 +1,3 @@\n a\n-b\n+x\n c")
        );
    }

    #[test]
    fn added_removed_and_binary_rows() {
        let binary = DiffFile {
            path: "bin.dat".to_owned(),
            content: "AA==".to_owned(),
            encoding: Some("base64".to_owned()),
            executable: false,
        };
        let binary_new = DiffFile {
            content: "AQ==".to_owned(),
            ..binary.clone()
        };
        let diff = diff_skill_package_files(
            &[file("old.txt", "gone\n"), binary],
            &[file("new.txt", "fresh\n"), binary_new],
            &HashSet::new(),
            &HashSet::new(),
        );
        let by_path: std::collections::HashMap<&str, &Value> = diff
            .files
            .iter()
            .map(|f| (f["path"].as_str().unwrap(), f))
            .collect();
        assert_eq!(by_path["old.txt"]["change"], json!("removed"));
        assert_eq!(by_path["new.txt"]["change"], json!("added"));
        assert_eq!(by_path["bin.dat"]["change"], json!("modified"));
        assert_eq!(by_path["bin.dat"]["diffUnavailable"], json!("binary"));
    }

    #[test]
    fn omitted_paths_are_not_compared() {
        let mut omitted = HashSet::new();
        omitted.insert("big.bin".to_owned());
        let diff =
            diff_skill_package_files(&[file("big.bin", "x\n")], &[], &omitted, &HashSet::new());
        assert_eq!(diff.files.len(), 1);
        assert_eq!(diff.files[0]["change"], json!("not_compared"));
        assert_eq!(diff.files[0]["diffUnavailable"], json!("omitted"));
    }
}
