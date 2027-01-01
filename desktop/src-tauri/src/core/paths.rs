use crate::core::{
    error::{ErrorCode, RehomeError},
    models::SourceOs,
};
use std::{
    collections::{BTreeMap, HashSet},
    path::{Path, PathBuf},
};
use uuid::Uuid;

pub fn normal_project_path(path: &Path) -> Result<String, RehomeError> {
    let text = path.to_str().ok_or_else(|| {
        RehomeError::new(
            ErrorCode::RestoreFailed,
            "project path cannot be represented in UTF-8 metadata without loss",
        )
    })?;
    Ok(strip_windows_verbatim(text))
}

pub fn strip_windows_verbatim(text: &str) -> String {
    if let Some(unc) = text.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{unc}");
    }
    if let Some(drive) = text.strip_prefix(r"\\?\") {
        let bytes = drive.as_bytes();
        if bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && matches!(bytes[2], b'\\' | b'/')
        {
            return drive.to_owned();
        }
    }
    text.to_owned()
}

pub fn is_windows_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
}

pub fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| input.to_owned())
}

pub fn percent_encode_segment(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for &b in segment.as_bytes() {
        let safe = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~');
        if safe {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX_UPPER[(b >> 4) as usize] as char);
            out.push(HEX_UPPER[(b & 0x0F) as usize] as char);
        }
    }
    out
}

const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Decode an Antigravity `folderUri` (e.g. `file:///d%3A/Work/Demo/My%20App` or `file:///Users/a/proj`).
pub fn uri_to_local_path(uri: &str) -> Option<String> {
    let rest = uri.strip_prefix("file://")?;
    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
    let decoded = percent_decode(rest);
    let bytes = decoded.as_bytes();
    if bytes.len() >= 3
        && bytes[0] == b'/'
        && bytes[1].is_ascii_alphabetic()
        && bytes[2] == b':'
        && (bytes.len() == 3 || bytes[3] == b'/')
    {
        let drive = &decoded[1..3];
        let tail = if decoded.len() > 3 {
            decoded[3..].replace('/', "\\")
        } else {
            "\\".to_owned()
        };
        return Some(format!("{drive}{tail}"));
    }
    if decoded.starts_with('/') {
        return Some(decoded);
    }
    None
}

/// Encode a Windows or macOS path to Antigravity's native `file:///` URI format.
pub fn local_path_to_uri(local_path: &str, target_os: SourceOs, encode_colon: bool) -> String {
    let cleaned = strip_windows_verbatim(local_path);
    let cleaned = cleaned.trim_end_matches(['\\', '/']);
    let bytes = cleaned.as_bytes();
    let looks_windows = is_windows_path(cleaned)
        || (target_os == SourceOs::Windows
            && bytes.len() >= 2
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':');
    if looks_windows {
        let drive = (bytes[0] as char).to_ascii_lowercase();
        let rest_raw = cleaned[2..].replace('\\', "/");
        let rest = if rest_raw.starts_with('/') {
            rest_raw
        } else {
            format!("/{rest_raw}")
        };
        let encoded_rest = rest
            .split('/')
            .map(percent_encode_segment)
            .collect::<Vec<_>>()
            .join("/");
        let colon = if encode_colon { "%3A" } else { ":" };
        return format!("file:///{drive}{colon}{encoded_rest}");
    }
    let posix_raw = cleaned.replace('\\', "/");
    let posix = if posix_raw.starts_with('/') {
        posix_raw
    } else {
        format!("/{posix_raw}")
    };
    let encoded = posix
        .split('/')
        .map(percent_encode_segment)
        .collect::<Vec<_>>()
        .join("/");
    format!("file://{encoded}")
}

pub fn canonical_path_key(path: &str) -> String {
    let cleaned = strip_windows_verbatim(path)
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_owned();
    let bytes = cleaned.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        cleaned.to_ascii_lowercase()
    } else {
        cleaned
    }
}

pub fn portable_project_dir_name(source_path: &str, fallback: &str) -> String {
    let cleaned = strip_windows_verbatim(source_path);
    let trimmed = cleaned.trim_end_matches(['\\', '/']);
    let raw_name = trimmed
        .rsplit(['/', '\\'])
        .next()
        .filter(|part| !part.is_empty())
        .unwrap_or(fallback);
    let sanitized: String = raw_name
        .chars()
        .map(|c| {
            if matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
                || (c as u32) < 0x20
            {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed_sanitized = sanitized.trim_matches([' ', '.']);
    if trimmed_sanitized.is_empty() || is_windows_device_name(trimmed_sanitized) {
        fallback.to_owned()
    } else {
        trimmed_sanitized.to_owned()
    }
}

pub fn allocate_project_dir_names(
    projects: &[(Uuid, String, String)],
) -> BTreeMap<Uuid, String> {
    let mut ordered = projects.to_vec();
    ordered.sort_by_key(|(id, _, _)| *id);
    let mut used = HashSet::new();
    let mut mapping = BTreeMap::new();
    for (project_id, name, source_path) in ordered {
        let fallback = format!("project-{}", &project_id.to_string()[..8]);
        let input = if source_path.is_empty() {
            name.as_str()
        } else {
            source_path.as_str()
        };
        let base = portable_project_dir_name(input, &fallback);
        let mut candidate = base.clone();
        let mut idx = 2_u32;
        while !used.insert(candidate.to_ascii_lowercase()) {
            candidate = if idx == 2 {
                format!("{base}-{}", &project_id.to_string()[..8])
            } else {
                format!("{base}-{idx}")
            };
            idx += 1;
        }
        mapping.insert(project_id, candidate);
    }
    mapping
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RewriteStyle {
    Uri,
    WinJsonEscaped,
    WinBackslash,
    Slash,
}

#[derive(Debug, Clone)]
struct RewriteRule {
    needle: String,
    needle_lower: String,
    replacement: String,
    case_insensitive: bool,
    style: RewriteStyle,
}

#[derive(Debug, Clone)]
pub struct PathRewriter {
    rules: Vec<RewriteRule>,
    byte_needles: Vec<Vec<u8>>,
}

impl PathRewriter {
    pub fn new(mappings: &[(String, String)], target_os: SourceOs) -> Self {
        let mut seen = HashSet::new();
        let mut cleaned = Vec::new();
        for (src, dst) in mappings {
            let s = strip_windows_verbatim(src)
                .trim_end_matches(['\\', '/'])
                .to_owned();
            let d = strip_windows_verbatim(dst)
                .trim_end_matches(['\\', '/'])
                .to_owned();
            if s.is_empty() || d.is_empty() || canonical_path_key(&s) == canonical_path_key(&d) {
                continue;
            }
            let key = (canonical_path_key(&s), canonical_path_key(&d));
            if seen.insert(key) {
                cleaned.push((s, d));
            }
        }
        // Longest source path first so nested paths rewrite before parents.
        cleaned.sort_by(|a, b| b.0.len().cmp(&a.0.len()));

        let mut rules = Vec::new();
        let mut byte_needles: Vec<Vec<u8>> = Vec::new();

        let mut push_rule =
            |needle: String, replacement: String, case_insensitive: bool, style: RewriteStyle| {
                if needle.is_empty() {
                    return;
                }
                let lower = needle.to_ascii_lowercase();
                let b = lower.as_bytes().to_vec();
                if !byte_needles.contains(&b) {
                    byte_needles.push(b);
                }
                rules.push(RewriteRule {
                    needle,
                    needle_lower: lower,
                    replacement,
                    case_insensitive,
                    style,
                });
            };

        for (src, dst) in &cleaned {
            let src_is_win = is_windows_path(src);
            let dst_is_win = is_windows_path(dst) || target_os == SourceOs::Windows;
            let src_os = if src_is_win {
                SourceOs::Windows
            } else {
                SourceOs::Macos
            };

            let src_uri_enc = local_path_to_uri(src, src_os, true);
            let dst_uri_enc = local_path_to_uri(dst, target_os, true);
            let src_uri_col = local_path_to_uri(src, src_os, false);
            let dst_uri_col = local_path_to_uri(dst, target_os, false);
            let src_uri_raw = if src_is_win {
                format!(
                    "file:///{}:{}",
                    src.as_bytes()[0].to_ascii_lowercase() as char,
                    src[2..].replace('\\', "/")
                )
            } else {
                format!("file://{}", src.replace('\\', "/"))
            };
            let dst_uri_raw = if dst_is_win {
                format!(
                    "file:///{}:{}",
                    dst.as_bytes()[0].to_ascii_lowercase() as char,
                    dst[2..].replace('\\', "/")
                )
            } else {
                format!("file://{}", dst.replace('\\', "/"))
            };

            push_rule(src_uri_enc.clone(), dst_uri_enc, src_is_win, RewriteStyle::Uri);
            if !src_uri_col.eq_ignore_ascii_case(&src_uri_enc) {
                push_rule(src_uri_col.clone(), dst_uri_col, src_is_win, RewriteStyle::Uri);
            }
            if !src_uri_raw.eq_ignore_ascii_case(&src_uri_enc)
                && !src_uri_raw.eq_ignore_ascii_case(&src_uri_col)
            {
                push_rule(src_uri_raw, dst_uri_raw, src_is_win, RewriteStyle::Uri);
            }

            let src_slash = src.replace('\\', "/");
            let dst_slash = dst.replace('\\', "/");
            let dst_native = if dst_is_win {
                dst.replace('/', "\\")
            } else {
                dst_slash.clone()
            };

            if src_is_win {
                let src_bs = src.replace('/', "\\");
                let src_json = src_bs.replace('\\', "\\\\");
                let dst_json = if dst_is_win {
                    dst_native.replace('\\', "\\\\")
                } else {
                    dst_slash.clone()
                };
                push_rule(
                    src_json,
                    dst_json,
                    true,
                    if dst_is_win {
                        RewriteStyle::WinJsonEscaped
                    } else {
                        RewriteStyle::Slash
                    },
                );
                push_rule(
                    src_bs,
                    dst_native,
                    true,
                    if dst_is_win {
                        RewriteStyle::WinBackslash
                    } else {
                        RewriteStyle::Slash
                    },
                );
                push_rule(src_slash, dst_slash, true, RewriteStyle::Slash);
            } else {
                push_rule(
                    src_slash,
                    dst_native,
                    false,
                    if dst_is_win {
                        RewriteStyle::WinBackslash
                    } else {
                        RewriteStyle::Slash
                    },
                );
            }
        }

        Self {
            rules,
            byte_needles,
        }
    }

    pub fn is_noop(&self) -> bool {
        self.rules.is_empty()
    }

    pub fn may_match_bytes(&self, buf: &[u8]) -> bool {
        if self.byte_needles.is_empty() || buf.is_empty() {
            return false;
        }
        let lower: Vec<u8> = buf.iter().map(u8::to_ascii_lowercase).collect();
        self.byte_needles
            .iter()
            .any(|needle| find_subslice(&lower, needle).is_some())
    }

    pub fn rewrite_text(&self, text: &str) -> String {
        if text.is_empty() || self.rules.is_empty() {
            return text.to_owned();
        }
        let mut out = text.to_owned();
        for rule in &self.rules {
            let replaced = replace_boundary_aware(
                &out,
                &rule.needle,
                &rule.needle_lower,
                &rule.replacement,
                rule.case_insensitive,
            );
            if let Some(mut next) = replaced {
                if rule.style == RewriteStyle::Slash && next.contains('\\') {
                    next = normalize_following_separators(&next, &rule.replacement, '/');
                } else if rule.style == RewriteStyle::WinBackslash && next.contains('/') {
                    next = normalize_following_separators(&next, &rule.replacement, '\\');
                }
                out = next;
            }
        }
        out
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn is_path_boundary(next: Option<u8>) -> bool {
    match next {
        None => true,
        Some(b) => matches!(
            b,
            b'/' | b'\\'
                | b' '
                | b'"'
                | b'\''
                | b')'
                | b']'
                | b'}'
                | b','
                | b';'
                | b'?'
                | b'#'
                | b'\r'
                | b'\n'
                | b'\t'
        ),
    }
}

fn replace_boundary_aware(
    text: &str,
    needle: &str,
    needle_lower: &str,
    replacement: &str,
    case_insensitive: bool,
) -> Option<String> {
    let hay_bytes = text.as_bytes();
    let cmp_hay: Vec<u8> = if case_insensitive {
        hay_bytes.iter().map(u8::to_ascii_lowercase).collect()
    } else {
        hay_bytes.to_vec()
    };
    let cmp_needle = if case_insensitive {
        needle_lower.as_bytes()
    } else {
        needle.as_bytes()
    };
    let nlen = cmp_needle.len();
    if nlen == 0 || nlen > cmp_hay.len() {
        return None;
    }

    let mut out: Option<String> = None;
    let mut cursor = 0;
    let mut scan = 0;
    while scan + nlen <= cmp_hay.len() {
        if &cmp_hay[scan..scan + nlen] == cmp_needle
            && text.is_char_boundary(scan)
            && text.is_char_boundary(scan + nlen)
            && is_path_boundary(hay_bytes.get(scan + nlen).copied())
        {
            let buf = out.get_or_insert_with(|| String::with_capacity(text.len()));
            buf.push_str(&text[cursor..scan]);
            buf.push_str(replacement);
            cursor = scan + nlen;
            scan = cursor;
        } else {
            scan += 1;
        }
    }
    if let Some(mut buf) = out {
        buf.push_str(&text[cursor..]);
        Some(buf)
    } else {
        None
    }
}

fn normalize_following_separators(text: &str, prefix: &str, target_sep: char) -> String {
    let wrong_sep = if target_sep == '/' { '\\' } else { '/' };
    let mut out = String::with_capacity(text.len());
    let mut idx = 0;
    let plen = prefix.len();
    let bytes = text.as_bytes();
    while idx < text.len() {
        let Some(rel) = text[idx..].find(prefix) else {
            out.push_str(&text[idx..]);
            break;
        };
        let pos = idx + rel;
        out.push_str(&text[idx..pos + plen]);
        let cur = pos + plen;
        if cur < bytes.len() && bytes[cur] as char == wrong_sep {
            let mut seg_end = cur;
            while seg_end < bytes.len()
                && !matches!(
                    bytes[seg_end],
                    b' ' | b'"' | b'\'' | b')' | b']' | b'}' | b',' | b';' | b'?' | b'#' | b'\r' | b'\n' | b'\t'
                )
            {
                seg_end += 1;
            }
            if text.is_char_boundary(seg_end) {
                out.push_str(&text[cur..seg_end].replace(wrong_sep, &target_sep.to_string()));
                idx = seg_end;
            } else {
                idx = cur;
            }
        } else {
            idx = cur;
        }
    }
    out
}

pub(crate) fn agents_skills_root(gemini_home: &Path) -> Result<PathBuf, RehomeError> {
    gemini_home
        .parent()
        .map(|parent| parent.join(".agents").join("skills"))
        .ok_or_else(|| {
            RehomeError::new(
                ErrorCode::RestoreFailed,
                "target Gemini home has no user-home parent",
            )
        })
}

pub(crate) fn restore_target_root(
    gemini_home: &Path,
    projects_root: &Path,
    source: &str,
    target: &Path,
) -> Result<PathBuf, RehomeError> {
    if let Some(relative) = source.strip_prefix("agents/skills/") {
        let relative = normalize_entry(Path::new(relative))?;
        let root = agents_skills_root(gemini_home)?;
        let expected = relative
            .split('/')
            .fold(root.clone(), |path, part| path.join(part));
        if target == expected {
            return Ok(root);
        }
    } else if target.starts_with(gemini_home) {
        return Ok(gemini_home.to_path_buf());
    } else if target.starts_with(projects_root) {
        return Ok(projects_root.to_path_buf());
    }
    Err(RehomeError::new(
        ErrorCode::RestoreFailed,
        format!(
            "restore target escapes the planned roots: {}",
            target.display()
        ),
    ))
}

pub fn normalize_entry(path: &Path) -> Result<String, RehomeError> {
    let raw = path
        .to_str()
        .ok_or_else(|| invalid_entry("entry name is not UTF-8"))?;
    if raw.is_empty() || raw.contains('\0') {
        return Err(invalid_entry("entry name is empty or contains NUL"));
    }
    if raw.starts_with('/') || raw.starts_with('\\') {
        return Err(invalid_entry("absolute archive entries are not allowed"));
    }

    let normalized = raw.replace('\\', "/");
    if normalized.ends_with('/') {
        return Err(invalid_entry(
            "archive entry has an empty trailing component",
        ));
    }

    let mut components = Vec::new();
    for component in normalized.split('/') {
        if component.is_empty() || component == "." || component == ".." {
            return Err(invalid_entry(
                "archive entry contains an ambiguous component",
            ));
        }
        if component.contains(':') {
            return Err(invalid_entry(
                "drive prefixes and alternate data streams are not allowed",
            ));
        }
        if component.chars().any(|character| {
            matches!(character, '<' | '>' | '"' | '|' | '?' | '*')
                || ('\u{1}'..='\u{1f}').contains(&character)
        }) {
            return Err(invalid_entry(
                "archive entry contains characters forbidden on Windows",
            ));
        }
        if component.trim() != component || component.ends_with('.') {
            return Err(invalid_entry("archive entry is not portable"));
        }
        if is_windows_device_name(component) {
            return Err(invalid_entry("Windows device names are not allowed"));
        }
        components.push(component);
    }

    Ok(components.join("/"))
}

pub fn validate_source_containment(root: &Path, candidate: &Path) -> Result<(), RehomeError> {
    let canonical_root = root
        .canonicalize()
        .map_err(|_| invalid_entry("selected source root cannot be resolved"))?;
    let canonical_candidate = candidate
        .canonicalize()
        .map_err(|_| invalid_entry("selected source path cannot be resolved"))?;

    if !canonical_candidate.starts_with(&canonical_root) {
        return Err(invalid_entry("selected source path escapes its root"));
    }
    Ok(())
}

fn is_windows_device_name(component: &str) -> bool {
    let stem = component
        .split_once('.')
        .map_or(component, |(stem, _)| stem)
        .to_ascii_lowercase();
    matches!(stem.as_str(), "con" | "prn" | "aux" | "nul")
        || stem
            .strip_prefix("com")
            .or_else(|| stem.strip_prefix("lpt"))
            .is_some_and(|number| {
                matches!(number, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9")
            })
}

fn invalid_entry(message: impl Into<String>) -> RehomeError {
    RehomeError::new(ErrorCode::PackageInvalid, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_uri_roundtrip_handles_cjk_and_spaces() {
        let win = r"d:\Work\Demo\中文示例";
        let uri = local_path_to_uri(win, SourceOs::Windows, true);
        assert_eq!(
            uri,
            "file:///d%3A/Work/Demo/%E4%B8%AD%E6%96%87%E7%A4%BA%E4%BE%8B"
        );
        assert_eq!(uri_to_local_path(&uri).as_deref(), Some(win));
    }

    #[test]
    fn path_rewriter_is_boundary_safe_win_to_mac() {
        let rw = PathRewriter::new(
            &[(
                r"d:\Work\Demo\My App".to_owned(),
                "/Users/alice/Work/My App".to_owned(),
            )],
            SourceOs::Macos,
        );
        assert_eq!(
            rw.rewrite_text("file:///d%3A/Work/Demo/My%20App"),
            "file:///Users/alice/Work/My%20App"
        );
        assert_eq!(
            rw.rewrite_text("file:///d:/Work/Demo/My%20App/src/a.py"),
            "file:///Users/alice/Work/My%20App/src/a.py"
        );
        assert_eq!(
            rw.rewrite_text(r"d:\Work\Demo\My App\src\a.py"),
            "/Users/alice/Work/My App/src/a.py"
        );
        assert_eq!(
            rw.rewrite_text("file:///d%3A/Work/Demo/My%20App%202"),
            "file:///d%3A/Work/Demo/My%20App%202"
        );
    }
}
