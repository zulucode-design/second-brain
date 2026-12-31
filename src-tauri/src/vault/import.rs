use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use chrono::Utc;
use regex::Regex;
use uuid::Uuid;

use crate::types::{ImportResult, NoteMeta};
use crate::vault::frontmatter;
use crate::vault::para::ParaCategory;
use crate::vault::relocation::same_bytes;

const ATTACHMENTS: &str = ".helixnotes/attachments";

fn has_excluded_component(path: &Path, root: &Path, names: &[&str]) -> bool {
    path.strip_prefix(root)
        .unwrap_or(path)
        .components()
        .any(|component| {
            let value = component.as_os_str();
            names.iter().any(|name| value == OsStr::new(name))
        })
}

pub fn import(vault_path: &str) -> Result<ImportResult, String> {
    let vault = Path::new(vault_path);

    let mut failed = Vec::new();
    let files = list_files(vault, &mut failed)?;
    let file_index = build_file_index(vault, &files);
    let md_files: Vec<_> = files
        .iter()
        .filter(|path| {
            path.extension().and_then(|x| x.to_str()) == Some("md")
                && !has_excluded_component(path, vault, &[".helixnotes", ".trash"])
        })
        .collect();

    let wiki_embed_re =
        Regex::new(r"!\[\[([^\]|]+?)(?:\|([^\]]*))?\]\]").map_err(|e| e.to_string())?;
    let wiki_link_re =
        Regex::new(r"\[\[([^\]|]+?)(?:\|([^\]]*))?\]\]").map_err(|e| e.to_string())?;
    let highlight_re = Regex::new(r"==([^\n=]+?)==").map_err(|e| e.to_string())?;
    let comment_re = Regex::new(r"(?s)%%([\s\S]*?)%%").map_err(|e| e.to_string())?;
    let md_img_re = Regex::new(r"!\[([^\]]*)\]\(([^)]+)\)").map_err(|e| e.to_string())?;
    let md_link_re = Regex::new(r"\[([^\]]+)\]\(([^)]+)\)").map_err(|e| e.to_string())?;

    let mut result = ImportResult {
        files_converted: 0,
        links_converted: 0,
        frontmatter_normalized: 0,
        syntax_converted: 0,
        attachments_moved: 0,
        failed,
    };

    for path in &md_files {
        // This note's conversions are counted locally and added to the totals only once its
        // single write succeeds, so the reported totals describe what reached the disk and
        // there is no rollback to get wrong.
        let mut note_links = 0u64;
        let mut note_frontmatter = 0u64;
        let mut note_syntax = 0u64;
        let raw = match std::fs::read_to_string(path) {
            Ok(c) => c,
            Err(error) => {
                result.failed.push(format!("{}: {error}", path.display()));
                continue;
            }
        };
        let note_dir = path.parent().unwrap_or(Path::new(""));

        let mut content = raw.clone();

        let renamed = rename_deprecated_properties(&content);
        if renamed != content {
            content = renamed;
        }

        let (meta, body) = normalize_frontmatter(&content, path);
        let normalized = frontmatter::merge_frontmatter(&content, &meta, &body);
        if normalized != content {
            content = normalized;
            note_frontmatter += 1;
        }

        let after_syntax = convert_syntax(&content, &highlight_re, &comment_re);
        if after_syntax != content {
            content = after_syntax;
            note_syntax += 1;
        }

        let after_embeds = wiki_embed_re
            .replace_all(&content, |caps: &regex::Captures| {
                let file_ref = &caps[1];
                let alt_param = caps.get(2).map(|m| m.as_str()).unwrap_or("");
                let (file_part, anchor) = split_anchor(file_ref);
                if file_part.is_empty() {
                    if let Some(a) = anchor {
                        let display = if alt_param.is_empty() { a } else { alt_param };
                        note_links += 1;
                        return format!("[{}](#{})", display, a);
                    }
                }
                let resolved = resolve_wiki_ref(&file_index, file_part);
                let abs_target = vault.join(&resolved);
                let rel = pathdiff(
                    abs_target.to_str().unwrap_or(""),
                    note_dir.to_str().unwrap_or(""),
                )
                .unwrap_or(resolved);
                let encoded = rel.replace(' ', "%20");
                let link_target = match anchor {
                    Some(a) => format!("{}#{}", encoded, a),
                    None => encoded,
                };
                let ext = Path::new(file_part)
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("")
                    .to_lowercase();
                let is_embeddable = matches!(
                    ext.as_str(),
                    "png" | "jpg" | "jpeg" | "gif" | "svg" | "webp" | "bmp" | "ico" | "pdf"
                );
                if is_embeddable {
                    let alt = if is_dimension_spec(alt_param) {
                        ""
                    } else {
                        alt_param
                    };
                    note_links += 1;
                    format!("![{}]({})", alt, link_target)
                } else {
                    let display = if alt_param.is_empty() || is_dimension_spec(alt_param) {
                        file_part.rsplit('/').next().unwrap_or(file_part)
                    } else {
                        alt_param
                    };
                    note_links += 1;
                    format!("[{}]({})", display, link_target)
                }
            })
            .to_string();
        content = after_embeds;

        let after_links = wiki_link_re
            .replace_all(&content, |caps: &regex::Captures| {
                let note_ref = &caps[1];
                let display_param = caps.get(2).map(|m| m.as_str()).unwrap_or("");
                let (file_part, anchor) = split_anchor(note_ref);
                if file_part.is_empty() {
                    if let Some(a) = anchor {
                        let display = if display_param.is_empty() {
                            a
                        } else {
                            display_param
                        };
                        note_links += 1;
                        return format!("[{}](#{})", display, a);
                    }
                }
                let resolved = resolve_wiki_ref(&file_index, file_part);
                let abs_target = vault.join(&resolved);
                let rel = pathdiff(
                    abs_target.to_str().unwrap_or(""),
                    note_dir.to_str().unwrap_or(""),
                )
                .unwrap_or(resolved);
                let encoded = rel.replace(' ', "%20");
                let link_target = match anchor {
                    Some(a) => format!("{}#{}", encoded, a),
                    None => encoded,
                };
                let display = if display_param.is_empty() {
                    note_ref
                } else {
                    display_param
                };
                note_links += 1;
                format!("[{}]({})", display, link_target)
            })
            .to_string();
        content = after_links;

        content = fix_md_image_refs(
            &content,
            &md_img_re,
            vault,
            note_dir,
            &file_index,
            &mut note_links,
        );
        content = fix_md_link_refs(
            &content,
            &md_link_re,
            vault,
            note_dir,
            &file_index,
            &mut note_links,
        );

        // Whether to write is decided by the content, not by the counters: a pass can make a
        // real change it does not count (encoding a space in an href), and a counter that
        // stood in for "changed" would drop that rewrite.
        if content != raw {
            match crate::durable::replace(path, content.as_bytes(), crate::durable::Mode::Shared) {
                Ok(()) => {
                    result.files_converted += 1;
                    result.links_converted += note_links;
                    result.frontmatter_normalized += note_frontmatter;
                    result.syntax_converted += note_syntax;
                }
                Err(error) => result.failed.push(format!("{}: {error}", path.display())),
            }
        }
    }

    // Attachment relocation runs after every note has already been rewritten, so a failure
    // here leaves the vault changed but incomplete. Both steps record what they could not do
    // and carry on: returning early would discard the record of what did change.
    let mut moved = move_attachments(vault, &files, &mut result.failed);
    result.attachments_moved = moved.len() as u64;
    // An import that was cut short has moved attachments that notes still look for at the old place.
    for new_rel in files
        .iter()
        .filter_map(|path| path.strip_prefix(vault).ok())
    {
        if let Ok(old_rel) = new_rel.strip_prefix(ATTACHMENTS) {
            if matches!(vault.join(old_rel).try_exists(), Ok(false)) {
                moved.insert(old_rel.into(), new_rel.into());
            }
        }
    }
    if !moved.is_empty() {
        rewrite_attachment_refs(vault, &md_files, &moved, &mut result.failed);
    }

    cleanup_empty_dirs(vault);

    Ok(result)
}

/// Every file in the vault. A folder that the user may not open is reported and left out. After any
/// other error the files in it would be taken for missing, and the links to them written wrong.
fn list_files(vault: &Path, failed: &mut Vec<String>) -> Result<Vec<PathBuf>, String> {
    let mut files = Vec::new();
    for entry in walkdir::WalkDir::new(vault) {
        match entry {
            Ok(entry) => {
                let kind = entry.file_type();
                if kind.is_file() || kind.is_symlink() && entry.path().is_file() {
                    files.push(entry.into_path());
                }
            }
            Err(error)
                if error
                    .io_error()
                    .is_some_and(|error| error.kind() == ErrorKind::PermissionDenied) =>
            {
                failed.push(error.to_string())
            }
            Err(error) => return Err(format!("Could not look through the vault: {error}")),
        }
    }
    Ok(files)
}

fn build_file_index(vault: &Path, files: &[PathBuf]) -> HashMap<String, String> {
    let mut index = HashMap::new();
    for path in files {
        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            if let Ok(rel) = path.strip_prefix(vault) {
                index.insert(name.to_string(), rel.to_string_lossy().to_string());
            }
        }
    }
    index
}

fn rename_deprecated_properties(raw: &str) -> String {
    let result = frontmatter::parse_frontmatter(raw);

    if result.matter.trim().is_empty() {
        return raw.to_string();
    }

    let mut mapping: serde_yaml::Mapping = match serde_yaml::from_str(&result.matter) {
        Ok(m) => m,
        Err(_) => return raw.to_string(),
    };

    let mut renamed = false;
    for (old, new) in &[("alias", "aliases"), ("cssclass", "cssclasses")] {
        let old_key = serde_yaml::Value::String((*old).into());
        let new_key = serde_yaml::Value::String((*new).into());
        if !mapping.contains_key(&new_key) {
            if let Some(val) = mapping.remove(&old_key) {
                mapping.insert(new_key, val);
                renamed = true;
            }
        } else if mapping.remove(&old_key).is_some() {
            renamed = true;
        }
    }

    if !renamed {
        return raw.to_string();
    }

    let yaml_str = match serde_yaml::to_string(&serde_yaml::Value::Mapping(mapping)) {
        Ok(s) => s,
        Err(_) => return raw.to_string(),
    };

    format!("---\n{}---\n{}", yaml_str, result.body)
}

fn normalize_frontmatter(raw: &str, path: &Path) -> (NoteMeta, String) {
    let result = frontmatter::parse_frontmatter(raw);
    let yaml_str = result.matter.trim();

    let mapping: serde_yaml::Mapping = if yaml_str.is_empty() {
        serde_yaml::Mapping::new()
    } else {
        match serde_yaml::from_str::<serde_yaml::Mapping>(yaml_str) {
            Ok(m) => m,
            Err(_) => serde_yaml::Mapping::new(),
        }
    };

    // `id`, `title` and the `tags` list read by the rules `parse_note` follows, so a number or
    // a boolean there reads as its text; the fallbacks below are the importer's own.
    let fields = result.fields.unwrap_or_default();

    let tags = normalize_tags(&mapping, fields.tags);

    let title = fields.title.unwrap_or_else(|| {
        if let Some(h) = extract_heading_title(&result.body) {
            h
        } else {
            let fname = path
                .file_stem()
                .and_then(|n| n.to_str())
                .unwrap_or("Untitled");
            frontmatter::filename_to_title(fname)
        }
    });

    let id = fields
        .id
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| Uuid::new_v4().to_string());

    let created = ["created", "date", "ctime"]
        .iter()
        .find_map(|key| {
            mapping
                .get(serde_yaml::Value::String((*key).into()))
                .and_then(|v| v.as_str())
                .and_then(frontmatter::parse_date_flexible)
        })
        .or_else(|| file_created(path))
        .unwrap_or_else(Utc::now);

    let modified = ["modified", "mtime", "lastmod"]
        .iter()
        .find_map(|key| {
            mapping
                .get(serde_yaml::Value::String((*key).into()))
                .and_then(|v| v.as_str())
                .and_then(frontmatter::parse_date_flexible)
        })
        .or_else(|| file_modified(path))
        .unwrap_or_else(Utc::now);

    let pinned = mapping
        .get(serde_yaml::Value::String("pinned".into()))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let category = mapping
        .get(serde_yaml::Value::String("category".into()))
        .and_then(serde_yaml::Value::as_str)
        .and_then(ParaCategory::from_name);

    // Preserve a valid category already recorded by this app or another PARA-aware
    // tool. Unknown and malformed values remain uncategorised for the normal filing
    // workflow to resolve.
    let meta = NoteMeta {
        id,
        title,
        tags,
        pinned,
        created,
        modified,
        category,
        source_url: None,
    };
    (meta, result.body)
}

/// `listed` is the `tags` list as `parse_note` reads it, `None` where `tags` is not a list. A
/// `tags` that is not a list (a string, a number) and the `tag` key are the importer's own.
fn normalize_tags(mapping: &serde_yaml::Mapping, listed: Option<Vec<String>>) -> Vec<String> {
    let mut tags = Vec::new();
    let mut seen = HashSet::new();

    let from_key = |key: &str| {
        mapping
            .get(serde_yaml::Value::String(key.into()))
            .map(yaml_value_to_strings)
            .unwrap_or_default()
    };
    let plural = listed.unwrap_or_else(|| from_key("tags"));

    for raw in plural.into_iter().chain(from_key("tag")) {
        let cleaned = raw.trim().trim_start_matches('#').trim().to_string();
        if !cleaned.is_empty() && seen.insert(cleaned.to_lowercase()) {
            tags.push(cleaned);
        }
    }
    tags
}

fn yaml_value_to_strings(val: &serde_yaml::Value) -> Vec<String> {
    match val {
        serde_yaml::Value::String(s) => {
            if s.contains(',') {
                s.split(',')
                    .map(|t| t.trim().to_string())
                    .filter(|t| !t.is_empty())
                    .collect()
            } else {
                vec![s.clone()]
            }
        }
        serde_yaml::Value::Sequence(seq) => seq
            .iter()
            .filter_map(|v| match v {
                serde_yaml::Value::String(s) => Some(s.clone()),
                serde_yaml::Value::Number(n) => Some(n.to_string()),
                _ => None,
            })
            .collect(),
        serde_yaml::Value::Number(n) => vec![n.to_string()],
        serde_yaml::Value::Bool(b) => vec![b.to_string()],
        _ => Vec::new(),
    }
}

fn extract_heading_title(body: &str) -> Option<String> {
    for line in body.lines() {
        let trimmed = line.trim_start();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("# ") {
            return Some(rest.trim().to_string());
        }
        return None;
    }
    None
}

fn file_created(path: &Path) -> Option<chrono::DateTime<Utc>> {
    std::fs::metadata(path)
        .ok()
        .and_then(|m| m.created().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|d| chrono::DateTime::from_timestamp(d.as_secs() as i64, d.subsec_nanos()))
}

fn file_modified(path: &Path) -> Option<chrono::DateTime<Utc>> {
    std::fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|d| chrono::DateTime::from_timestamp(d.as_secs() as i64, d.subsec_nanos()))
}

fn convert_syntax(content: &str, highlight_re: &Regex, comment_re: &Regex) -> String {
    let segments = split_code_segments(content);
    let mut result = String::with_capacity(content.len());

    for (is_code, text) in segments {
        if is_code {
            result.push_str(&text);
        } else {
            let with_marks = highlight_re.replace_all(&text, "<mark>$1</mark>");
            let with_comments = comment_re.replace_all(&with_marks, "<!-- $1 -->");
            result.push_str(&with_comments);
        }
    }
    result
}

fn split_code_segments(content: &str) -> Vec<(bool, String)> {
    let mut segments = Vec::new();
    let mut current = String::new();
    let mut in_code = false;
    let mut fence_char = '`';

    for line in content.split_inclusive('\n') {
        let trimmed = line.trim_start();

        let is_fence = if in_code {
            trimmed.starts_with(&fence_char.to_string().repeat(3))
        } else if trimmed.starts_with("```") {
            fence_char = '`';
            true
        } else if trimmed.starts_with("~~~") {
            fence_char = '~';
            true
        } else {
            false
        };

        if is_fence {
            current.push_str(line);
            segments.push((in_code, std::mem::take(&mut current)));
            in_code = !in_code;
        } else {
            current.push_str(line);
        }
    }
    if !current.is_empty() {
        segments.push((in_code, current));
    }
    segments
}

/// Whether a link works as it is, from the folder of its note. It then never goes to another file of
/// that name. What cannot be looked at may be there.
fn is_beside(note_dir: &Path, link: &str) -> bool {
    !matches!(without_dots(&note_dir.join(link)).try_exists(), Ok(false))
}

fn fix_md_image_refs(
    content: &str,
    re: &Regex,
    vault: &Path,
    note_dir: &Path,
    file_index: &HashMap<String, String>,
    links_converted: &mut u64,
) -> String {
    re.replace_all(content, |caps: &regex::Captures| {
        let alt = &caps[1];
        let src = &caps[2];
        let decoded = percent_decode(src);
        if decoded.starts_with("http") || decoded.starts_with('/') || decoded.starts_with("data:") {
            return format!("![{}]({})", alt, src);
        }
        if !decoded.contains('/') {
            if let Some(rel) = file_index.get(&decoded) {
                let note_rel = if is_beside(note_dir, &decoded) {
                    src.to_string()
                } else {
                    pathdiff(
                        vault.join(rel).to_str().unwrap_or(""),
                        note_dir.to_str().unwrap_or(""),
                    )
                    .unwrap_or(rel.clone())
                };
                // Count what this pass actually emits, not what it resolved: a reference the
                // wiki pass already rewrote emits the string already on the page, while one
                // whose spaces need encoding is a real rewrite even though the target matches.
                let emitted = note_rel.replace(' ', "%20");
                if emitted != *src {
                    *links_converted += 1;
                }
                return format!("![{}]({})", alt, emitted);
            }
        }
        if decoded.contains('/') {
            let vault_abs = vault.join(&decoded);
            if !is_beside(note_dir, &decoded) && vault_abs.exists() {
                let note_rel = pathdiff(
                    vault_abs.to_str().unwrap_or(""),
                    note_dir.to_str().unwrap_or(""),
                )
                .unwrap_or(decoded.clone());
                if note_rel != decoded {
                    *links_converted += 1;
                    return format!("![{}]({})", alt, note_rel.replace(' ', "%20"));
                }
            }
        }
        format!("![{}]({})", alt, src)
    })
    .to_string()
}

fn fix_md_link_refs(
    content: &str,
    re: &Regex,
    vault: &Path,
    note_dir: &Path,
    file_index: &HashMap<String, String>,
    links_converted: &mut u64,
) -> String {
    re.replace_all(content, |caps: &regex::Captures| {
        let display = &caps[1];
        let href = &caps[2];
        let decoded = percent_decode(href);
        if decoded.starts_with("http")
            || decoded.starts_with('/')
            || decoded.starts_with("data:")
            || decoded.starts_with('#')
        {
            return format!("[{}]({})", display, href);
        }
        if !decoded.contains('/') {
            if let Some(rel) = file_index.get(&decoded) {
                let note_rel = if is_beside(note_dir, &decoded) {
                    href.to_string()
                } else {
                    pathdiff(
                        vault.join(rel).to_str().unwrap_or(""),
                        note_dir.to_str().unwrap_or(""),
                    )
                    .unwrap_or(rel.clone())
                };
                // Same as the image pass: the emitted href decides, so an already-rewritten
                // link is not counted twice and an encoding-only rewrite is not missed.
                let emitted = note_rel.replace(' ', "%20");
                if emitted != href {
                    *links_converted += 1;
                }
                return format!("[{}]({})", display, emitted);
            }
        }
        if decoded.contains('/') {
            let vault_abs = vault.join(&decoded);
            if !is_beside(note_dir, &decoded) && vault_abs.exists() {
                let note_rel = pathdiff(
                    vault_abs.to_str().unwrap_or(""),
                    note_dir.to_str().unwrap_or(""),
                )
                .unwrap_or(decoded.clone());
                if note_rel != decoded {
                    *links_converted += 1;
                    return format!("[{}]({})", display, note_rel.replace(' ', "%20"));
                }
            }
        }
        format!("[{}]({})", display, href)
    })
    .to_string()
}

/// Move every non-Markdown file into the vault's attachments directory, reporting what it
/// could not move through `failed` — the same channel the note rewrites use, so the caller
/// has one place to look rather than a `Result` it has to funnel back into the list.
fn move_attachments(
    vault: &Path,
    files: &[PathBuf],
    failed: &mut Vec<String>,
) -> HashMap<PathBuf, PathBuf> {
    let mut moved = HashMap::new();
    if let Err(error) = std::fs::create_dir_all(vault.join(ATTACHMENTS)) {
        failed.push(format!(
            "Failed to create the attachments directory: {error}"
        ));
        return moved;
    }

    let attachment_files = files.iter().filter(|path| {
        path.extension().and_then(|x| x.to_str()) != Some("md")
            && !path
                .file_name()
                .is_some_and(crate::durable::is_unfinished_name)
            && !has_excluded_component(
                path,
                vault,
                &[".helixnotes", ".obsidian", ".trash", ".stfolder", ".claude"],
            )
    });

    for src_path in attachment_files {
        let old_rel = match src_path.strip_prefix(vault) {
            Ok(r) => r,
            Err(error) => {
                failed.push(format!("{}: {error}", src_path.display()));
                continue;
            }
        };
        let new_rel = Path::new(ATTACHMENTS).join(old_rel);
        let dest_path = vault.join(&new_rel);

        if let Some(parent) = dest_path.parent() {
            if let Err(error) = std::fs::create_dir_all(parent) {
                failed.push(format!("{}: {error}", src_path.display()));
                continue;
            }
        }

        // A rename across filesystems fails, so fall back to copy-then-remove; only report
        // the failure when neither route moved the file. Neither replaces a file that is there.
        let result = crate::durable::rename_new(src_path, &dest_path).or_else(|rename_error| {
            move_by_copy(src_path, &dest_path)
                .map_err(|error| std::io::Error::other(format!("{rename_error}; {error}")))
        });
        match result {
            Ok(()) => {
                moved.insert(old_rel.into(), new_rel);
            }
            Err(error) => failed.push(format!("{}: {error}", src_path.display())),
        }
    }
    moved
}

/// Copy an attachment, and then remove the old one while it is the same as the copy. Where that is not
/// possible both stay: the next import finishes this when they are still the same.
fn move_by_copy(source: &Path, destination: &Path) -> std::io::Result<()> {
    let is_same = |source: &Path| same_bytes(source, destination).map_err(std::io::Error::other);
    if let Err(error) = crate::durable::copy_new(source, destination) {
        // The copy of an import that was cut short before it removed the attachment.
        let is_ours = error.kind() == ErrorKind::AlreadyExists
            && source.canonicalize().ok() != destination.canonicalize().ok()
            && matches!(is_same(source), Ok(true));
        if !is_ours {
            return Err(error);
        }
    }
    let why = match crate::durable::sync_folder_of(destination)
        .and_then(|()| crate::durable::remove_if(source, is_same))
    {
        Ok(true) => return Ok(()),
        Ok(false) => "another program changed one of the two".to_string(),
        Err(error) => error.to_string(),
    };
    Err(std::io::Error::other(format!(
        "{why}; the copy stays at {}",
        destination.display()
    )))
}

/// The path that a link with `.` or `..` in it leads to.
fn without_dots(path: &Path) -> PathBuf {
    let mut plain = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => drop(plain.pop()),
            Component::CurDir => {}
            part => plain.push(part),
        }
    }
    plain
}

/// Point every reference at its attachment's new home, reporting through `failed` for the
/// same reason `move_attachments` does.
fn rewrite_attachment_refs(
    vault: &Path,
    md_files: &[&PathBuf],
    moved: &HashMap<PathBuf, PathBuf>,
    failed: &mut Vec<String>,
) {
    let md_ref = match Regex::new(r"(!?\[[^\]]*\])\(([^)]+)\)") {
        Ok(regex) => regex,
        Err(error) => {
            failed.push(error.to_string());
            return;
        }
    };

    for path in md_files {
        let content = match std::fs::read_to_string(path) {
            Ok(c) => c,
            Err(error) => {
                failed.push(format!("{}: {error}", path.display()));
                continue;
            }
        };
        let note_dir = path.parent().unwrap_or(Path::new(""));

        let new_content = md_ref
            .replace_all(&content, |caps: &regex::Captures| {
                let prefix = &caps[1];
                let href = &caps[2];
                let decoded_href = percent_decode(href);

                if decoded_href.starts_with("http") || decoded_href.starts_with("data:") {
                    return format!("{}({})", prefix, href);
                }

                let from_note = without_dots(&note_dir.join(&decoded_href));
                let new_rel = from_note
                    .strip_prefix(vault)
                    .ok()
                    .and_then(|old_rel| moved.get(old_rel))
                    .or_else(|| {
                        moved
                            .get(Path::new(&decoded_href))
                            .filter(|_| !is_beside(note_dir, &decoded_href))
                    });

                if let Some(new_rel) = new_rel {
                    let new_note_rel = pathdiff(
                        vault.join(new_rel).to_str().unwrap_or(""),
                        note_dir.to_str().unwrap_or(""),
                    )
                    .unwrap_or_else(|()| new_rel.to_string_lossy().into_owned());
                    return format!("{}({})", prefix, new_note_rel.replace(' ', "%20"));
                }
                format!("{}({})", prefix, href)
            })
            .to_string();

        if new_content != content {
            // A note whose attachment links were not rewritten now points at a file that has
            // moved, so this failure has to reach the user rather than the log.
            if let Err(error) =
                crate::durable::replace(path, new_content.as_bytes(), crate::durable::Mode::Shared)
            {
                failed.push(format!("{}: {error}", path.display()));
            }
        }
    }
}

fn cleanup_empty_dirs(root: &Path) {
    let mut dirs: Vec<_> = walkdir::WalkDir::new(root)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().is_dir())
        .map(|e| e.path().to_path_buf())
        .collect();

    dirs.sort_by_key(|path| std::cmp::Reverse(path.components().count()));

    for dir in dirs {
        if has_excluded_component(&dir, root, &[".helixnotes", ".obsidian"]) || dir == root {
            continue;
        }
        if let Ok(mut entries) = std::fs::read_dir(&dir) {
            if entries.next().is_none() {
                let _ = std::fs::remove_dir(&dir);
            }
        }
    }
}

fn split_anchor(reference: &str) -> (&str, Option<&str>) {
    if let Some(idx) = reference.find('#') {
        let file_part = &reference[..idx];
        let anchor = &reference[idx + 1..];
        if anchor.is_empty() {
            (reference, None)
        } else {
            (file_part, Some(anchor))
        }
    } else {
        (reference, None)
    }
}

fn is_dimension_spec(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    s.chars()
        .all(|c| c.is_ascii_digit() || c == 'x' || c == 'X')
}

fn resolve_wiki_ref(file_index: &HashMap<String, String>, reference: &str) -> String {
    let reference = reference.trim();
    let reference = reference.split('#').next().unwrap_or(reference).trim();
    let reference = reference.split('^').next().unwrap_or(reference).trim();

    if let Some(rel) = file_index.get(reference) {
        return rel.clone();
    }
    let with_md = format!("{}.md", reference);
    if let Some(rel) = file_index.get(&with_md) {
        return rel.clone();
    }
    if let Some(name) = reference.rsplit('/').next() {
        if let Some(rel) = file_index.get(name) {
            return rel.clone();
        }
        let name_md = format!("{}.md", name);
        if let Some(rel) = file_index.get(&name_md) {
            return rel.clone();
        }
    }
    reference.to_string()
}

fn pathdiff(target: &str, base: &str) -> Result<String, ()> {
    let target = Path::new(target);
    let base = Path::new(base);

    let target_components: Vec<_> = target.components().collect();
    let base_components: Vec<_> = base.components().collect();

    let common = target_components
        .iter()
        .zip(base_components.iter())
        .take_while(|(a, b)| a == b)
        .count();

    let mut result = std::path::PathBuf::new();
    for _ in common..base_components.len() {
        result.push("..");
    }
    for component in &target_components[common..] {
        result.push(component);
    }
    // Relative paths produced here are written into Markdown link destinations.
    // Render their components with URL-style separators instead of leaking the
    // host platform's separator (`\\` on Windows) into the imported document.
    Ok(result
        .iter()
        .map(|component| component.to_string_lossy())
        .collect::<Vec<_>>()
        .join("/"))
}

fn percent_decode(s: &str) -> String {
    let mut result = String::with_capacity(s.len());
    let mut chars = s.bytes();
    while let Some(b) = chars.next() {
        if b == b'%' {
            let hi = chars.next();
            let lo = chars.next();
            if let (Some(h), Some(l)) = (hi, lo) {
                if let Ok(byte) = u8::from_str_radix(&format!("{}{}", h as char, l as char), 16) {
                    result.push(byte as char);
                    continue;
                }
            }
            result.push('%');
        } else {
            result.push(b as char);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_tags_comma_string() {
        let mapping: serde_yaml::Mapping = serde_yaml::from_str("tags: \"a, b, c\"").unwrap();
        let tags = normalize_tags(&mapping, None);
        assert_eq!(tags, vec!["a", "b", "c"]);
    }

    #[test]
    fn test_normalize_tags_single_string() {
        let mapping: serde_yaml::Mapping = serde_yaml::from_str("tags: only-one").unwrap();
        let tags = normalize_tags(&mapping, None);
        assert_eq!(tags, vec!["only-one"]);
    }

    #[test]
    fn test_normalize_tags_array() {
        let mapping: serde_yaml::Mapping =
            serde_yaml::from_str("tags:\n  - alpha\n  - beta").unwrap();
        let tags = normalize_tags(&mapping, None);
        assert_eq!(tags, vec!["alpha", "beta"]);
    }

    #[test]
    fn test_normalize_tags_singular_tag_key() {
        let mapping: serde_yaml::Mapping = serde_yaml::from_str("tag: solo").unwrap();
        let tags = normalize_tags(&mapping, None);
        assert_eq!(tags, vec!["solo"]);
    }

    #[test]
    fn test_normalize_tags_merge_singular_and_plural() {
        let mapping: serde_yaml::Mapping =
            serde_yaml::from_str("tags:\n  - a\n  - b\ntag: c").unwrap();
        let tags = normalize_tags(&mapping, None);
        assert_eq!(tags, vec!["a", "b", "c"]);
    }

    #[test]
    fn test_normalize_tags_dedup_case_insensitive() {
        let mapping: serde_yaml::Mapping = serde_yaml::from_str("tags: [Foo, foo]").unwrap();
        let tags = normalize_tags(&mapping, None);
        assert_eq!(tags, vec!["Foo"]);
    }

    #[test]
    fn test_normalize_tags_nested() {
        let mapping: serde_yaml::Mapping =
            serde_yaml::from_str("tags:\n  - project/work\n  - important").unwrap();
        let tags = normalize_tags(&mapping, None);
        assert_eq!(tags, vec!["project/work", "important"]);
    }

    #[test]
    fn test_split_anchor() {
        assert_eq!(split_anchor("Note"), ("Note", None));
        assert_eq!(split_anchor("Note#Heading"), ("Note", Some("Heading")));
        assert_eq!(split_anchor("Note#^block-id"), ("Note", Some("^block-id")));
        assert_eq!(split_anchor("Note#"), ("Note#", None));
    }

    #[test]
    fn test_is_dimension_spec() {
        assert!(is_dimension_spec("500"));
        assert!(is_dimension_spec("500x300"));
        assert!(is_dimension_spec("100X200"));
        assert!(!is_dimension_spec(""));
        assert!(!is_dimension_spec("alt text"));
        assert!(!is_dimension_spec("50px"));
    }

    #[test]
    fn test_convert_syntax_highlight() {
        let re = Regex::new(r"==([^\n=]+?)==").unwrap();
        let comment_re = Regex::new(r"(?s)%%([\s\S]*?)%%").unwrap();
        let input = "This is ==important== text.";
        let result = convert_syntax(input, &re, &comment_re);
        assert_eq!(result, "This is <mark>important</mark> text.");
    }

    #[test]
    fn test_convert_syntax_comment() {
        let re = Regex::new(r"==([^\n=]+?)==").unwrap();
        let comment_re = Regex::new(r"(?s)%%([\s\S]*?)%%").unwrap();
        let input = "Visible %%hidden note%% text";
        let result = convert_syntax(input, &re, &comment_re);
        assert_eq!(result, "Visible <!-- hidden note --> text");
    }

    #[test]
    fn test_convert_syntax_multiline_comment() {
        let re = Regex::new(r"==([^\n=]+?)==").unwrap();
        let comment_re = Regex::new(r"(?s)%%([\s\S]*?)%%").unwrap();
        let input = "%%line one\nline two%%";
        let result = convert_syntax(input, &re, &comment_re);
        assert_eq!(result, "<!-- line one\nline two -->");
    }

    #[test]
    fn test_convert_syntax_code_block_protection() {
        let re = Regex::new(r"==([^\n=]+?)==").unwrap();
        let comment_re = Regex::new(r"(?s)%%([\s\S]*?)%%").unwrap();
        let input = "```\n==not a highlight==\n```\n==real highlight==";
        let result = convert_syntax(input, &re, &comment_re);
        assert!(result.contains("==not a highlight=="));
        assert!(result.contains("<mark>real highlight</mark>"));
    }

    #[test]
    fn test_extract_heading_title() {
        assert_eq!(
            extract_heading_title("# My Title\n\nBody"),
            Some("My Title".to_string())
        );
        assert_eq!(
            extract_heading_title("\n\n# Spaced Title"),
            Some("Spaced Title".to_string())
        );
        assert_eq!(extract_heading_title("Body without heading"), None);
        assert_eq!(extract_heading_title("## Subheading"), None);
        assert_eq!(extract_heading_title(""), None);
    }

    #[test]
    fn test_normalize_frontmatter_generates_id() {
        let raw = "# Plain Note\n\nNo frontmatter.";
        let (meta, body) = normalize_frontmatter(raw, Path::new("Plain Note.md"));
        assert!(!meta.id.is_empty());
        assert_eq!(meta.title, "Plain Note");
        assert!(meta.tags.is_empty());
        assert!(!meta.pinned);
        assert!(body.contains("# Plain Note"));
    }

    #[test]
    fn test_normalize_frontmatter_extracts_heading_title() {
        let raw = "# My Real Title\n\nContent.";
        let (meta, _) = normalize_frontmatter(raw, Path::new("note1.md"));
        assert_eq!(meta.title, "My Real Title");
    }

    #[test]
    fn test_normalize_frontmatter_preserves_frontmatter_title() {
        let raw = "---\ntitle: Frontmatter Title\n---\n# Different Heading\n\nBody";
        let (meta, _) = normalize_frontmatter(raw, Path::new("file.md"));
        assert_eq!(meta.title, "Frontmatter Title");
    }

    #[test]
    fn test_normalize_frontmatter_tags_from_comma_string() {
        let raw = "---\ntags: a, b, c\n---\n# Note\n\nBody";
        let (meta, _) = normalize_frontmatter(raw, Path::new("note.md"));
        assert_eq!(meta.tags, vec!["a", "b", "c"]);
    }

    #[test]
    fn obsidian_import_preserves_category_and_survives_reconciliation() {
        let vault = std::env::temp_dir().join(format!("categorized-import-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&vault).unwrap();
        crate::vault::operations::ensure_vault_structure(&vault.to_string_lossy()).unwrap();

        let note_path = vault.join("Projects").join("Launch").join("Plan.md");
        std::fs::create_dir_all(note_path.parent().unwrap()).unwrap();
        std::fs::write(
            &note_path,
            "---\n\
             id: \"stable-import-id\"\n\
             title: \"Launch plan\"\n\
             tags: [launch, important]\n\
             pinned: true\n\
             created: \"2024-01-02T03:04:05Z\"\n\
             modified: \"2024-02-03T04:05:06Z\"\n\
             category: Projects\n\
             obsidian-only: keep-me\n\
             ---\n\
             # Launch plan\n\nDo the work.\n",
        )
        .unwrap();

        import(&vault.to_string_lossy()).unwrap();
        let imported_raw = std::fs::read_to_string(&note_path).unwrap();
        let (meta, body) = frontmatter::parse_note(&imported_raw, "Plan.md");
        let report =
            crate::vault::operations::reconcile_categories(&vault.to_string_lossy()).unwrap();
        let original_path_survived = note_path.is_file();

        std::fs::remove_dir_all(&vault).unwrap();

        assert_eq!(
            meta.category,
            Some(crate::vault::para::ParaCategory::Projects)
        );
        assert_eq!(meta.id, "stable-import-id");
        assert_eq!(meta.title, "Launch plan");
        assert_eq!(meta.tags, ["launch", "important"]);
        assert!(meta.pinned);
        assert!(body.contains("Do the work."));
        assert!(imported_raw.contains("obsidian-only: keep-me"));
        assert!(
            original_path_survived,
            "reconciliation must not move a correctly categorized imported note"
        );
        assert!(report.unfiled.is_empty());
    }

    /// A write that fails must not be counted as a conversion. Every per-note counter is
    /// checked, not just `files_converted`: the link, frontmatter, and syntax counters are
    /// incremented while the note is being rewritten in memory, before the single write.
    #[test]
    fn a_failed_write_is_reported_as_a_failure_rather_than_a_conversion() {
        let vault = std::env::temp_dir().join(format!("import-write-failure-{}", Uuid::new_v4()));
        let note_path = vault.join("note.md");
        std::fs::create_dir_all(&vault).unwrap();
        std::fs::write(
            &note_path,
            "---\nalias: old\n---\n\n==highlight== and a [[wiki link]]\n",
        )
        .unwrap();
        let before = std::fs::read_to_string(&note_path).unwrap();

        let result = crate::durable::tests::with_interrupted_replace(|| {
            import(&vault.to_string_lossy()).unwrap()
        });
        let after = std::fs::read_to_string(&note_path).unwrap();
        std::fs::remove_dir_all(&vault).unwrap();

        assert_eq!(
            after, before,
            "an interrupted write leaves the note as it was"
        );
        assert_eq!(
            result.files_converted, 0,
            "a failed write is not a conversion"
        );
        assert_eq!(result.links_converted, 0);
        assert_eq!(result.frontmatter_normalized, 0);
        assert_eq!(result.syntax_converted, 0);
        assert!(!result.mutated(), "nothing reached the disk");
        assert_eq!(
            result.failed.len(),
            1,
            "the failure is reported: {:?}",
            result.failed
        );
        assert!(result.failed[0].contains("note.md"));
    }

    /// Wiki links are rewritten by the wiki pass and then re-resolved by the Markdown-link
    /// pass. Only a pass that actually changes the target has converted anything: counting
    /// the second resolution too reported three converted links as five.
    /// A link whose only defect is an unencoded space is rewritten by the Markdown-link pass
    /// and must be both counted and written, even though its resolved target is unchanged.
    /// Deriving "changed" from the counters, or counting the resolved target instead of the
    /// emitted href, loses this rewrite.
    #[test]
    fn encoding_a_space_in_a_link_counts_and_is_written() {
        let vault = std::env::temp_dir().join(format!("import-space-href-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&vault).unwrap();
        std::fs::write(
            vault.join("my file.md"),
            "---\ncategory: Projects\n---\n\nbody\n",
        )
        .unwrap();
        std::fs::write(
            vault.join("index.md"),
            "---\ncategory: Projects\n---\n\nSee [a](my file.md).\n",
        )
        .unwrap();

        let result = import(&vault.to_string_lossy()).unwrap();
        let after = std::fs::read_to_string(vault.join("index.md")).unwrap();
        std::fs::remove_dir_all(&vault).unwrap();

        assert!(
            after.contains("[a](my%20file.md)"),
            "the rewrite reached the disk"
        );
        assert_eq!(
            result.links_converted, 1,
            "an encoding-only rewrite is a conversion"
        );
        assert!(result.failed.is_empty());
    }

    #[test]
    fn a_link_is_counted_once_however_many_passes_resolve_it() {
        let vault = std::env::temp_dir().join(format!("import-link-count-{}", Uuid::new_v4()));
        std::fs::create_dir_all(vault.join("Projects")).unwrap();
        std::fs::write(
            vault.join("Projects").join("launch-plan.md"),
            "---\ncategory: Projects\n---\n\nSee [[Projects/spec]] and [[launch-plan#Risks]].\n",
        )
        .unwrap();
        std::fs::write(
            vault.join("Projects").join("spec.md"),
            "---\ncategory: Projects\n---\n\nBack to [[launch-plan]].\n",
        )
        .unwrap();

        let result = import(&vault.to_string_lossy()).unwrap();
        let converted =
            std::fs::read_to_string(vault.join("Projects").join("launch-plan.md")).unwrap();
        std::fs::remove_dir_all(&vault).unwrap();

        assert_eq!(result.files_converted, 2);
        assert_eq!(
            result.links_converted, 3,
            "three wiki links exist, however many passes touch them"
        );
        assert!(converted.contains("[Projects/spec](spec.md)"));
        assert!(converted.contains("[launch-plan#Risks](launch-plan.md#Risks)"));
    }

    #[test]
    fn a_picture_in_another_folder_keeps_the_links_to_it() {
        let vault = std::env::temp_dir().join(format!("import-links-{}", Uuid::new_v4()));
        for folder in ["Areas/Kit", "Pictures", "Areas/Pictures"] {
            std::fs::create_dir_all(vault.join(folder)).unwrap();
        }
        for picture in ["Pictures/one.png", "Areas/Pictures/two.png", "three.png"] {
            std::fs::write(vault.join(picture), picture).unwrap();
        }
        let note = vault.join("Areas/Kit/Note.md");
        std::fs::write(
            &note,
            "![[one.png]] ![](../Pictures/two.png) ![](../three.png)",
        )
        .unwrap();

        assert_eq!(
            import(vault.to_str().unwrap()).unwrap().attachments_moved,
            3
        );

        let text = std::fs::read_to_string(&note).unwrap();
        for link in [
            "![](../../.helixnotes/attachments/Pictures/one.png)",
            "![](../../.helixnotes/attachments/Areas/Pictures/two.png)",
            // It never led anywhere: there is no `Areas/three.png`.
            "![](../three.png)",
        ] {
            assert!(text.contains(link), "{link} is not in {text}");
        }
        std::fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn a_link_that_works_never_goes_to_another_picture_of_that_name() {
        let vault = std::env::temp_dir().join(format!("import-same-name-{}", Uuid::new_v4()));
        // An earlier import moved the first two, and the last ones are new.
        for picture in [
            ".helixnotes/attachments/img/a.png",
            ".helixnotes/attachments/Areas/img/a.png",
            "Areas/img/a.png",
            "Areas/img/b.png",
            "img/b.png",
            "Areas/c d.png",
            "Resources/c d.png",
        ] {
            let path = vault.join(picture);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, picture).unwrap();
        }
        let note = vault.join("Areas/Note.md");
        let text = "![](img/a.png) ![](img/b.png) [b](img/b.png) ![](c%20d.png) [c](c%20d.png)";
        std::fs::write(&note, text).unwrap();

        // The new `a.png` cannot go where the earlier one is.
        assert_eq!(import(vault.to_str().unwrap()).unwrap().failed.len(), 1);

        let text = std::fs::read_to_string(&note).unwrap();
        let links = Regex::new(r"\]\(([^)]+)\)").unwrap();
        let shown: Vec<_> = links
            .captures_iter(&text)
            .map(|link| note.with_file_name(percent_decode(&link[1])))
            .map(|path| std::fs::read_to_string(path).unwrap())
            .collect();
        let (b, c) = ("Areas/img/b.png", "Areas/c d.png");
        assert_eq!(shown, ["Areas/img/a.png", b, b, c, c], "{text}");
        std::fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn an_attachment_never_takes_the_place_of_another() {
        let vault = std::env::temp_dir().join(format!("import-taken-{}", uuid::Uuid::new_v4()));
        let there = vault.join(".helixnotes/attachments/picture.png");
        std::fs::create_dir_all(there.parent().unwrap()).unwrap();
        std::fs::write(&there, "the one that was there").unwrap();
        std::fs::write(vault.join("picture.png"), "the imported one").unwrap();

        let mut failed = Vec::new();
        let files = list_files(&vault, &mut failed).unwrap();
        let moved = move_attachments(&vault, &files, &mut failed);

        assert_eq!(
            std::fs::read_to_string(&there).unwrap(),
            "the one that was there"
        );
        assert_eq!(
            std::fs::read_to_string(vault.join("picture.png")).unwrap(),
            "the imported one"
        );
        assert!(moved.is_empty());
        assert_eq!(failed.len(), 1);
        std::fs::remove_dir_all(vault).unwrap();
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn an_attachment_is_imported_from_a_folder_on_another_filesystem() {
        use crate::fault_sweep::libc_hooks::{apart, watch, Fault};
        let vault = std::env::temp_dir().join(format!("import-apart-{}", uuid::Uuid::new_v4()));
        let picture = vault.join("Mounted/picture.png");
        std::fs::create_dir_all(picture.parent().unwrap()).unwrap();
        std::fs::write(&picture, "the imported one").unwrap();

        let mut failed = Vec::new();
        let files = list_files(&vault, &mut failed).unwrap();
        let roots = std::slice::from_ref(&vault);
        let moved = watch(roots, Fault::None, false, || {
            apart("Mounted", || move_attachments(&vault, &files, &mut failed))
        })
        .result;

        assert_eq!(failed, [""; 0]);
        assert_eq!(moved.len(), 1);
        assert!(!picture.exists());
        let there = vault.join(".helixnotes/attachments/Mounted/picture.png");
        assert_eq!(std::fs::read_to_string(there).unwrap(), "the imported one");
        std::fs::remove_dir_all(vault).unwrap();
    }

    /// From a folder on another filesystem, so that it is copied, or was by an import that was cut
    /// short. The old one goes, or cannot, after another program has changed it or its copy.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn an_attachment_that_changes_during_the_import_is_not_lost() {
        use crate::fault_sweep::libc_hooks::{apart, watch, Act, Fault};
        const THERE: &str = ".helixnotes/attachments/Mounted";
        const THEIRS: &str = "what another program wrote";
        /// The vault, before the old one goes, in one step or in two.
        fn before_it_goes(step: &str) -> Option<&Path> {
            let (_, path) = step.split_once(' ')?;
            let path = path.split(" -> ").next()?;
            let goes = step.starts_with("remove ") || step.starts_with("rename ");
            let vault = path.strip_suffix("/Mounted/a.png")?;
            (goes && !vault.contains(".helixnotes")).then_some(Path::new(vault))
        }
        let cannot_go = |step: &str| before_it_goes(step).is_some();
        let edited = |step: &str| {
            if let Some(vault) = before_it_goes(step) {
                std::fs::write(vault.join("Mounted/a.png"), THEIRS).unwrap();
            }
            false
        };
        let saved = |step: &str| {
            if let Some(vault) = before_it_goes(step) {
                std::fs::remove_file(vault.join("Mounted/a.png")).unwrap();
                std::fs::write(vault.join("Mounted/a.png"), THEIRS).unwrap();
            }
            false
        };
        let copy_edited = |step: &str| {
            if let Some(vault) = before_it_goes(step) {
                std::fs::write(vault.join(THERE).join("a.png"), THEIRS).unwrap();
            }
            false
        };
        let not_flushed = |step: &str| step.starts_with("flush folder ");
        let cases: [(Act, _, _); 5] = [
            (cannot_go, "a picture", "a picture"),
            (edited, THEIRS, "a picture"),
            (saved, THEIRS, "a picture"),
            (copy_edited, "a picture", THEIRS),
            (not_flushed, "a picture", "a picture"),
        ];
        for ((act, at_source, at_copy), was_copied) in cases
            .into_iter()
            .flat_map(|case| [(case, false), (case, true)])
        {
            let vault = std::env::temp_dir().join(format!("import-edited-{}", Uuid::new_v4()));
            let (source, copy) = (vault.join("Mounted/a.png"), vault.join(THERE).join("a.png"));
            std::fs::create_dir_all(source.parent().unwrap()).unwrap();
            std::fs::write(&source, "a picture").unwrap();
            if was_copied {
                std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
                std::fs::write(&copy, "a picture").unwrap();
            }

            let mut failed = Vec::new();
            let files = [source.clone()];
            let roots = std::slice::from_ref(&vault);
            let moved = watch(roots, Fault::MeanwhileFailing(act), false, || {
                apart("Mounted", || move_attachments(&vault, &files, &mut failed))
            })
            .result;

            let read = |path: &Path| std::fs::read_to_string(path).ok();
            assert_eq!(read(&source).as_deref(), Some(at_source));
            assert_eq!(read(&copy).as_deref(), Some(at_copy));
            assert!(moved.is_empty());
            assert_eq!(failed.len(), 1);
            for path in [&source, &copy] {
                assert!(failed[0].contains(path.to_str().unwrap()), "{failed:?}");
            }

            // The next import finishes it, unless the two are different now.
            let moved = move_attachments(&vault, &files, &mut Vec::new());
            assert_eq!(moved.len(), usize::from(at_source == at_copy));
            assert_eq!(source.exists(), at_source != at_copy);
            std::fs::remove_dir_all(vault).unwrap();
        }
    }

    /// Import with every step failing or being the last, and then once more.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn an_import_that_was_cut_short_loses_nothing_and_can_be_repeated() {
        use crate::fault_sweep::{interrupt, libc_hooks::apart};
        const HEADER: &str = "---\nid: id-One\ntitle: One\ntags: []\npinned: false\ncreated: 2026-01-01T00:00:00+00:00\nmodified: 2026-01-01T00:00:00+00:00\ncategory: Areas\n---\n";
        let bodies = [
            "See ![[picture.png]] and [[Two]].",
            "See ![](../Pictures/picture.png) and [Two](Two.md).",
            "See ![](../.helixnotes/attachments/Pictures/picture.png) and [Two](Two.md).",
        ];
        for elsewhere in ["no such folder", "Pictures"] {
            let failed = std::cell::RefCell::new(Vec::new());
            interrupt(
                |vault| {
                    for folder in ["Areas", "Pictures", ".helixnotes"] {
                        std::fs::create_dir(vault.join(folder)).unwrap();
                    }
                    std::fs::write(vault.join("Areas/One.md"), format!("{HEADER}{}", bodies[0]))
                        .unwrap();
                    std::fs::write(vault.join("Areas/Two.md"), HEADER.replace("One", "Two"))
                        .unwrap();
                    std::fs::write(vault.join("Pictures/picture.png"), "a picture").unwrap();
                },
                |vault| {
                    let result = apart(elsewhere, || import(vault.to_str().unwrap()));
                    failed.replace(result.map_or_else(|error| vec![error], |done| done.failed));
                },
                |vault, at| {
                    let failed = failed.borrow();
                    let at = format!("{elsewhere}, {at}, {failed:?}");
                    let texts = bodies.map(|body| format!("{HEADER}{body}"));
                    let note = || std::fs::read_to_string(vault.join("Areas/One.md")).unwrap();
                    let is_there = |path: &str| {
                        std::fs::read_to_string(vault.join(path))
                            .is_ok_and(|text| text == "a picture")
                    };
                    let old = || is_there("Pictures/picture.png");
                    let new = || is_there(".helixnotes/attachments/Pictures/picture.png");

                    assert!(texts.contains(&note()), "{at}: {}", note());
                    assert!(old() || new(), "{at}: the picture is lost");
                    if at.contains("error at") {
                        let is_done = note() == texts[2] && new() && !old();
                        assert!(is_done || !failed.is_empty(), "{at}: not reported");
                    }
                    let again = import(vault.to_str().unwrap()).unwrap();
                    assert_eq!(again.failed, [""; 0], "{at}");
                    assert_eq!(note(), texts[2], "{at}");
                    assert!(new() && !old(), "{at}");
                },
            );
        }
    }

    #[test]
    fn attachment_import_never_moves_internal_or_tool_state() {
        let vault = std::env::temp_dir().join(format!("attachment-scope-{}", Uuid::new_v4()));
        let internal = vault.join(".helixnotes").join("state.json");
        let tool_state = vault.join(".obsidian").join("workspace.json");
        let attachment = vault.join("images").join("diagram.png");
        std::fs::create_dir_all(internal.parent().unwrap()).unwrap();
        std::fs::create_dir_all(tool_state.parent().unwrap()).unwrap();
        std::fs::create_dir_all(attachment.parent().unwrap()).unwrap();
        std::fs::write(&internal, "internal").unwrap();
        std::fs::write(&tool_state, "tool").unwrap();
        std::fs::write(&attachment, "image").unwrap();
        // The app may have died while it wrote these, or still need one to put a note back.
        let id = Uuid::new_v4();
        let unfinished = [
            format!(".{id}.tmp"),
            format!(".second-brain-backup-{id}.tmp"),
            format!(".helixnotes-directory-move-{id}"),
        ]
        .map(|name| vault.join("images").join(name));
        for path in &unfinished {
            std::fs::write(path, "part of a file").unwrap();
        }

        let mut failed = Vec::new();
        let files = list_files(&vault, &mut failed).unwrap();
        let moved = move_attachments(&vault, &files, &mut failed);
        assert!(failed.is_empty(), "nothing should fail to move: {failed:?}");
        let moved_attachment = vault
            .join(".helixnotes")
            .join("attachments")
            .join("images")
            .join("diagram.png");

        assert!(internal.is_file(), "app state must remain in place");
        assert!(tool_state.is_file(), "tool state must remain in place");
        for path in unfinished {
            assert!(path.is_file(), "{} must remain", path.display());
        }
        assert!(
            moved_attachment.is_file(),
            "regular attachments should move"
        );
        assert_eq!(moved.len(), 1);

        std::fs::remove_dir_all(&vault).unwrap();
    }

    #[test]
    fn test_normalize_tags_strips_hash() {
        let mapping: serde_yaml::Mapping = serde_yaml::from_str("tags:\n  - \"#hashed\"").unwrap();
        let tags = normalize_tags(&mapping, None);
        assert_eq!(tags, vec!["hashed"]);
    }

    #[test]
    fn test_pathdiff_same_dir() {
        assert_eq!(pathdiff("/a/b/c.md", "/a/b").unwrap(), "c.md");
    }

    #[test]
    fn test_pathdiff_subdir() {
        let relative_link = pathdiff("/a/b/c.md", "/a").unwrap();
        assert_eq!(relative_link, "b/c.md");
        assert!(!relative_link.contains('\\'));
    }

    #[test]
    fn test_pathdiff_parent_dir() {
        let relative_link = pathdiff("/a/c.md", "/a/b").unwrap();
        assert_eq!(relative_link, "../c.md");
        assert!(!relative_link.contains('\\'));
    }

    #[test]
    fn test_rename_deprecated_alias() {
        let raw = "---\nalias:\n  - Name1\n---\n# Note\n\nBody";
        let result = rename_deprecated_properties(raw);
        assert!(result.contains("aliases:"));
        assert!(!result.contains("\nalias:"));
    }

    #[test]
    fn test_rename_deprecated_cssclass() {
        let raw = "---\ncssclass: custom\n---\n# Note";
        let result = rename_deprecated_properties(raw);
        assert!(result.contains("cssclasses:"));
        assert!(!result.contains("\ncssclass:"));
    }

    #[test]
    fn test_rename_deprecated_no_override() {
        let raw = "---\naliases:\n  - A\nalias:\n  - B\n---\n# Note";
        let result = rename_deprecated_properties(raw);
        assert!(result.contains("aliases:"));
        assert!(!result.contains("\nalias:"));
    }

    #[test]
    fn test_rename_deprecated_no_change_needed() {
        let raw = "---\naliases: [A]\ncssclasses: [c]\n---\n# Note";
        let result = rename_deprecated_properties(raw);
        assert_eq!(result, raw);
    }

    #[test]
    fn test_split_anchor_same_note() {
        let (file, anchor) = split_anchor("#Heading");
        assert_eq!(file, "");
        assert_eq!(anchor, Some("Heading"));
    }

    /// What `normalize_frontmatter` reads from a table input.
    struct Normalized {
        /// `None` where the note has no id it can read, so a fresh one is generated.
        id: Option<&'static str>,
        title: String,
        tags: &'static [&'static str],
        pinned: bool,
        /// `None` where the date is missing or unreadable and the file has no time of its
        /// own, so the read time stands in.
        created: Option<&'static str>,
        modified: Option<&'static str>,
        category: Option<ParaCategory>,
    }

    impl Normalized {
        /// Nothing reads, so the id is generated and the title comes from the file name.
        fn generated() -> Normalized {
            Normalized {
                id: None,
                title: "Table note".into(),
                tags: &[],
                pinned: false,
                created: None,
                modified: None,
                category: None,
            }
        }
    }

    /// For each case of `frontmatter::tests::cases()`, in the same order: what
    /// `rename_deprecated_properties` returns, `None` meaning the input unchanged, and what
    /// `normalize_frontmatter` reads. The first rows were recorded with gray_matter 0.2.9, as
    /// the cases were. `normalize_frontmatter` reads `id`, `title` and a `tags` list by the
    /// rules `parse_note` follows and the other fields itself, so the rows that read an id or
    /// a title that is not a string (`title_number`, `overflowing_float`) follow `parse_note`,
    /// and the rows added since were recorded by running it.
    fn import_expectations() -> Vec<(&'static str, Option<String>, Normalized)> {
        let long = "x".repeat(5000);
        let mut rows = vec![
            (
                "no_frontmatter",
                None,
                Normalized {
                    title: "Heading".into(),
                    ..Normalized::generated()
                },
            ),
            ("empty_frontmatter", None, Normalized::generated()),
            ("unterminated", None, Normalized::generated()),
            ("malformed_yaml", None, Normalized::generated()),
            ("tab_indented", None, Normalized::generated()),
            ("scalar", None, Normalized::generated()),
            (
                "tags_number",
                None,
                Normalized {
                    id: Some("typed-id"),
                    title: "Typed".into(),
                    tags: &["5"],
                    category: Some(ParaCategory::Areas),
                    ..Normalized::generated()
                },
            ),
            (
                "title_number",
                None,
                Normalized {
                    id: Some("typed-id"),
                    title: "123".into(),
                    category: Some(ParaCategory::Areas),
                    ..Normalized::generated()
                },
            ),
            (
                "pinned_yes",
                None,
                Normalized {
                    id: Some("typed-id"),
                    title: "Typed".into(),
                    category: Some(ParaCategory::Areas),
                    ..Normalized::generated()
                },
            ),
            (
                "crlf",
                Some(
                    concat!(
                        "---\n",
                        "id: crlf-id\n",
                        "title: Windows note\n",
                        "tags:\n",
                        "- a\n",
                        "- b\n",
                        "category: Resources\n",
                        "aliases: old\n",
                        "---\n",
                        "line one\n",
                        "line two"
                    )
                    .into(),
                ),
                Normalized {
                    id: Some("crlf-id"),
                    title: "Windows note".into(),
                    tags: &["a", "b"],
                    category: Some(ParaCategory::Resources),
                    ..Normalized::generated()
                },
            ),
            ("crlf_malformed", None, Normalized::generated()),
            ("byte_order_mark", None, Normalized::generated()),
            (
                "unquoted_dates",
                None,
                Normalized {
                    title: "Dated".into(),
                    created: Some("2024-01-02T00:00:00+00:00"),
                    modified: Some("2024-02-03T04:05:06+00:00"),
                    ..Normalized::generated()
                },
            ),
            (
                "quoted_dates",
                None,
                Normalized {
                    title: "Dated".into(),
                    created: Some("2024-01-02T03:04:05+00:00"),
                    modified: Some("2024-02-03T02:05:06+00:00"),
                    ..Normalized::generated()
                },
            ),
            (
                "tags_without_value",
                None,
                Normalized {
                    title: "Untagged".into(),
                    ..Normalized::generated()
                },
            ),
            (
                "anchor_and_alias",
                None,
                Normalized {
                    title: "Anchored".into(),
                    category: Some(ParaCategory::Projects),
                    ..Normalized::generated()
                },
            ),
            (
                "second_delimiter_in_body",
                None,
                Normalized {
                    title: "Ruled".into(),
                    ..Normalized::generated()
                },
            ),
            ("duplicate_keys", None, Normalized::generated()),
            ("title_with_colon", None, Normalized::generated()),
            (
                "spaces_after_delimiter",
                None,
                Normalized {
                    title: "Spaced".into(),
                    ..Normalized::generated()
                },
            ),
            ("indented_delimiter", None, Normalized::generated()),
            (
                "long_title",
                None,
                Normalized {
                    title: long.clone(),
                    category: Some(ParaCategory::Archives),
                    ..Normalized::generated()
                },
            ),
            (
                "unicode_values",
                None,
                Normalized {
                    title: "Café ☕ – 日本語".into(),
                    tags: &["naïve", "東京"],
                    category: Some(ParaCategory::Areas),
                    ..Normalized::generated()
                },
            ),
            (
                "nested_unknown_keys",
                None,
                Normalized {
                    id: Some("nested-id"),
                    title: "Nested".into(),
                    category: Some(ParaCategory::Projects),
                    ..Normalized::generated()
                },
            ),
            (
                "unknown_keys_and_source_url",
                None,
                Normalized {
                    id: Some("clip-id"),
                    title: "Clip".into(),
                    tags: &["web"],
                    pinned: true,
                    created: Some("2024-01-02T03:04:05+00:00"),
                    modified: Some("2024-02-03T04:05:06+00:00"),
                    category: Some(ParaCategory::Resources),
                },
            ),
            (
                "overflowing_float",
                None,
                Normalized {
                    id: Some("float-id"),
                    category: Some(ParaCategory::Projects),
                    ..Normalized::generated()
                },
            ),
            (
                "title_capitalised_true",
                None,
                Normalized {
                    id: Some("typed-id"),
                    title: "true".into(),
                    category: Some(ParaCategory::Projects),
                    ..Normalized::generated()
                },
            ),
            (
                "capitalised_booleans_in_other_fields",
                None,
                Normalized {
                    id: Some("true"),
                    title: "false".into(),
                    category: Some(ParaCategory::Projects),
                    ..Normalized::generated()
                },
            ),
            (
                "tags_capitalised_bool",
                None,
                Normalized {
                    id: Some("typed-id"),
                    title: "Typed".into(),
                    tags: &["true"],
                    category: Some(ParaCategory::Projects),
                    ..Normalized::generated()
                },
            ),
            (
                "title_dot_nan",
                None,
                Normalized {
                    id: Some("typed-id"),
                    title: "0.0".into(),
                    category: Some(ParaCategory::Projects),
                    ..Normalized::generated()
                },
            ),
            (
                "pinned_capitalised_true",
                None,
                Normalized {
                    id: Some("typed-id"),
                    title: "Typed".into(),
                    pinned: true,
                    category: Some(ParaCategory::Projects),
                    ..Normalized::generated()
                },
            ),
            (
                "tags_inf",
                None,
                Normalized {
                    id: Some("typed-id"),
                    title: "Typed".into(),
                    tags: &["inf"],
                    category: Some(ParaCategory::Projects),
                    ..Normalized::generated()
                },
            ),
            (
                "tags_mixed_items",
                None,
                Normalized {
                    id: Some("typed-id"),
                    tags: &["a", "1", "true", "2.5"],
                    category: Some(ParaCategory::Projects),
                    ..Normalized::generated()
                },
            ),
            (
                "title_list",
                None,
                Normalized {
                    id: Some("typed-id"),
                    category: Some(ParaCategory::Projects),
                    ..Normalized::generated()
                },
            ),
            (
                "id_and_title_numbers",
                None,
                Normalized {
                    id: Some("123"),
                    title: "1.5".into(),
                    category: Some(ParaCategory::Projects),
                    ..Normalized::generated()
                },
            ),
            ("list_front_matter", None, Normalized::generated()),
        ];
        // The rows above from `title_capitalised_true` on show that `normalize_frontmatter`
        // reads an id, a title and the items of a `tags` list as `parse_note` does: a boolean
        // or a number reads as its text. `inf`, `nan`, `NaN` and `Infinity` are strings to the
        // YAML reader, so they read as titles.
        rows.extend(frontmatter::tests::SPELLED_TITLES.map(|(name, spelling)| {
            (
                name,
                None,
                Normalized {
                    id: Some("typed-id"),
                    title: spelling.into(),
                    category: Some(ParaCategory::Projects),
                    ..Normalized::generated()
                },
            )
        }));
        rows
    }

    #[test]
    fn each_table_input_renames_and_normalizes_as_expected() {
        let cases = frontmatter::tests::cases();
        let expectations = import_expectations();
        assert_eq!(cases.len(), expectations.len());
        // A file that does not exist has no times, so a missing date reads as the read time.
        let path = Path::new("no-such-folder").join("Table note.md");
        for (case, (name, renamed, expected)) in cases.iter().zip(expectations) {
            assert_eq!(case.name, name);
            assert_eq!(
                rename_deprecated_properties(&case.raw),
                renamed.unwrap_or_else(|| case.raw.clone()),
                "{name}: rename"
            );

            let before = Utc::now();
            let (meta, body) = normalize_frontmatter(&case.raw, &path);
            let read_between = (before, Utc::now());
            match expected.id {
                Some(id) => assert_eq!(meta.id, id, "{name}: id"),
                None => assert!(
                    Uuid::parse_str(&meta.id).is_ok(),
                    "{name}: expected a generated id, got {}",
                    meta.id
                ),
            }
            assert_eq!(meta.title, expected.title, "{name}: title");
            assert_eq!(meta.tags, expected.tags, "{name}: tags");
            assert_eq!(meta.pinned, expected.pinned, "{name}: pinned");
            frontmatter::tests::assert_date(
                meta.created,
                expected.created,
                read_between,
                &format!("{name}: created"),
            );
            frontmatter::tests::assert_date(
                meta.modified,
                expected.modified,
                read_between,
                &format!("{name}: modified"),
            );
            assert_eq!(meta.category, expected.category, "{name}: category");
            assert_eq!(meta.source_url, None, "{name}: source_url");
            // With gray_matter 0.2.9 this was the body `parse_note` read, too.
            assert_eq!(body, case.note.body, "{name}: body");
        }
    }

    #[test]
    fn a_number_or_boolean_id_title_and_tag_keep_their_text_on_import() {
        let raw = "---\nid: 123\ntitle: 1.5\ntags: [true]\n---\nbody\n";
        let path = Path::new("no-such-folder").join("Table note.md");

        let (meta, body) = normalize_frontmatter(raw, &path);
        let read = frontmatter::parse_note(raw, "Table note.md").0;

        assert_eq!(meta.id, "123");
        assert_eq!(meta.title, "1.5");
        assert_eq!(meta.tags, ["true"]);
        assert_eq!(
            (&meta.id, &meta.title, &meta.tags),
            (&read.id, &read.title, &read.tags)
        );
        assert_eq!(body, "body");
    }

    /// The import replaces front matter it cannot read with generated front matter, losing
    /// the category it held, and keeps the body, as it did with gray_matter 0.2.9. What it
    /// should write instead is a separate decision.
    #[test]
    fn importing_a_note_with_malformed_front_matter_keeps_its_body() {
        let vault = std::env::temp_dir().join(format!("import-malformed-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&vault).unwrap();
        let note_path = vault.join("Broken note.md");
        std::fs::write(
            &note_path,
            concat!(
                "---\n",
                "id: \"stable-id\"\n",
                "title: [broken\n",
                "category: Projects\n",
                "---\n",
                "valuable body\n",
                "\n",
                "second paragraph\n"
            ),
        )
        .unwrap();

        let result = import(&vault.to_string_lossy()).unwrap();
        let written = std::fs::read_to_string(&note_path).unwrap();
        std::fs::remove_dir_all(&vault).unwrap();

        let (meta, body) = frontmatter::parse_note(&written, "Broken note.md");
        assert_eq!(body, "valuable body\n\nsecond paragraph");
        assert!(Uuid::parse_str(&meta.id).is_ok(), "a fresh id: {written}");
        assert_eq!(meta.title, "Broken note");
        assert!(meta.tags.is_empty());
        assert!(!meta.pinned);
        assert_eq!(meta.category, None);
        assert_eq!(
            written,
            frontmatter::update_note_raw(&meta, "valuable body\n\nsecond paragraph"),
            "generated front matter, then the original body"
        );
        assert_eq!(result.files_converted, 1);
        assert_eq!(result.frontmatter_normalized, 1);
        assert!(result.failed.is_empty(), "{:?}", result.failed);
    }
}
