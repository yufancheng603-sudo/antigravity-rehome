//! Lossless Protobuf wire-format parser, recursive path rewriter, and `agyhub_summaries_proto.pb` merger.

use crate::core::{
    error::{ErrorCode, RehomeError},
    paths::PathRewriter,
};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};

pub const ARH2_MEDIA_REF_PREFIX: &[u8; 8] = b"ARH2REF!";
pub const ARH2_MEDIA_REF_LEN: usize = 40;
const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
const PNG_IEND_TAIL: &[u8; 8] = b"IEND\xaeB`\x82";
const MIN_EXTERNALIZE_MEDIA_BYTES: usize = 4096;

const MAX_FIELD_NUM: u64 = 536_870_911;
const MAX_DEPTH: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireField {
    pub field_num: u64,
    pub wire_type: u8,
    pub raw_value: Vec<u8>,
}

pub fn encode_varint(mut value: u64, out: &mut Vec<u8>) {
    loop {
        let mut b = (value & 0x7F) as u8;
        value >>= 7;
        if value != 0 {
            b |= 0x80;
            out.push(b);
        } else {
            out.push(b);
            break;
        }
    }
}

pub fn read_varint(buf: &[u8], pos: &mut usize) -> Option<u64> {
    let mut val = 0_u64;
    let mut shift = 0_u32;
    while *pos < buf.len() {
        let b = buf[*pos];
        *pos += 1;
        val |= u64::from(b & 0x7F) << shift;
        if (b & 0x80) == 0 {
            return Some(val);
        }
        shift += 7;
        if shift > 63 {
            return None;
        }
    }
    None
}

pub fn parse_wire_fields(buf: &[u8]) -> Option<Vec<WireField>> {
    let mut pos = 0;
    let n = buf.len();
    if n == 0 {
        return Some(Vec::new());
    }
    let mut fields = Vec::new();
    while pos < n {
        let tag = read_varint(buf, &mut pos)?;
        let field_num = tag >> 3;
        let wire_type = (tag & 0x07) as u8;
        if field_num < 1 || field_num > MAX_FIELD_NUM {
            return None;
        }
        match wire_type {
            0 => {
                let start = pos;
                read_varint(buf, &mut pos)?;
                fields.push(WireField {
                    field_num,
                    wire_type: 0,
                    raw_value: buf[start..pos].to_vec(),
                });
            }
            1 => {
                if pos + 8 > n {
                    return None;
                }
                fields.push(WireField {
                    field_num,
                    wire_type: 1,
                    raw_value: buf[pos..pos + 8].to_vec(),
                });
                pos += 8;
            }
            2 => {
                let len = usize::try_from(read_varint(buf, &mut pos)?).ok()?;
                if pos.checked_add(len)? > n {
                    return None;
                }
                fields.push(WireField {
                    field_num,
                    wire_type: 2,
                    raw_value: buf[pos..pos + len].to_vec(),
                });
                pos += len;
            }
            5 => {
                if pos + 4 > n {
                    return None;
                }
                fields.push(WireField {
                    field_num,
                    wire_type: 5,
                    raw_value: buf[pos..pos + 4].to_vec(),
                });
                pos += 4;
            }
            _ => return None,
        }
    }
    Some(fields)
}

pub fn encode_wire_fields(fields: &[WireField]) -> Vec<u8> {
    let mut out = Vec::new();
    for field in fields {
        let tag = (field.field_num << 3) | u64::from(field.wire_type);
        encode_varint(tag, &mut out);
        if field.wire_type == 2 {
            encode_varint(field.raw_value.len() as u64, &mut out);
        }
        out.extend_from_slice(&field.raw_value);
    }
    out
}

fn clean_utf8_text(raw: &[u8]) -> Option<&str> {
    if raw.is_empty() || raw.contains(&0) {
        return None;
    }
    let text = std::str::from_utf8(raw).ok()?;
    if text
        .chars()
        .any(|c| (c as u32) < 0x20 && !matches!(c, '\r' | '\n' | '\t'))
    {
        return None;
    }
    Some(text)
}

fn rewrite_message(
    buf: &[u8],
    rewriter: &PathRewriter,
    depth: usize,
) -> Result<(Vec<u8>, bool), RehomeError> {
    if depth > MAX_DEPTH || buf.is_empty() || !rewriter.may_match_bytes(buf) {
        return Ok((buf.to_vec(), false));
    }
    let Some(fields) = parse_wire_fields(buf) else {
        return Ok((buf.to_vec(), false));
    };
    if fields.is_empty() {
        return Ok((buf.to_vec(), false));
    }

    let mut changed = false;
    let mut new_fields = Vec::with_capacity(fields.len());

    for field in &fields {
        if field.wire_type != 2
            || field.raw_value.is_empty()
            || !rewriter.may_match_bytes(&field.raw_value)
        {
            new_fields.push(field.clone());
            continue;
        }

        // Priority order: nested Protobuf message FIRST (protects nested f1 messages whose
        // length byte is printable ASCII like 0x0a 0x23 == "\n#").
        let text = clean_utf8_text(&field.raw_value);
        let sub_fields = parse_wire_fields(&field.raw_value);
        let looks_like_nested_msg = sub_fields.as_ref().is_some_and(|sf| {
            !sf.is_empty() && (text.is_none() || sf.iter().all(|item| item.field_num <= 500))
        });

        if looks_like_nested_msg {
            let (sub_out, sub_changed) =
                rewrite_message(&field.raw_value, rewriter, depth + 1)?;
            if sub_changed {
                new_fields.push(WireField {
                    field_num: field.field_num,
                    wire_type: 2,
                    raw_value: sub_out,
                });
                changed = true;
                continue;
            }
        }

        if let Some(text) = text {
            let rewritten = rewriter.rewrite_text(text);
            if rewritten != text {
                new_fields.push(WireField {
                    field_num: field.field_num,
                    wire_type: 2,
                    raw_value: rewritten.into_bytes(),
                });
                changed = true;
                continue;
            }
        }

        new_fields.push(field.clone());
    }

    if !changed {
        return Ok((buf.to_vec(), false));
    }

    let encoded = encode_wire_fields(&new_fields);
    let reparsed = parse_wire_fields(&encoded).ok_or_else(|| {
        RehomeError::new(
            ErrorCode::RestoreFailed,
            "protobuf rewrite failed structural verification",
        )
    })?;
    if reparsed.len() != fields.len()
        || reparsed
            .iter()
            .zip(fields.iter())
            .any(|(a, b)| a.field_num != b.field_num || a.wire_type != b.wire_type)
    {
        return Err(RehomeError::new(
            ErrorCode::RestoreFailed,
            "protobuf rewrite altered wire field layout",
        ));
    }
    Ok((encoded, true))
}

pub fn rewrite_proto_bytes(
    buf: &[u8],
    rewriter: &PathRewriter,
) -> Result<(Vec<u8>, bool), RehomeError> {
    if buf.is_empty() || rewriter.is_noop() || !rewriter.may_match_bytes(buf) {
        return Ok((buf.to_vec(), false));
    }
    rewrite_message(buf, rewriter, 0)
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || haystack.len() < needle.len() {
        return false;
    }
    let first = needle[0];
    let mut i = 0;
    let limit = haystack.len() - needle.len();
    while i <= limit {
        if haystack[i] == first && &haystack[i..i + needle.len()] == needle {
            return true;
        }
        i += 1;
    }
    false
}

fn is_complete_png(buf: &[u8]) -> bool {
    if buf.len() < MIN_EXTERNALIZE_MEDIA_BYTES
        || !buf.starts_with(PNG_MAGIC)
        || !buf.ends_with(PNG_IEND_TAIL)
    {
        return false;
    }
    let mut pos = 8_usize;
    while pos + 12 <= buf.len() {
        let len = u32::from_be_bytes(buf[pos..pos + 4].try_into().unwrap()) as usize;
        let ctype = &buf[pos + 4..pos + 8];
        let Some(next) = pos.checked_add(12).and_then(|v| v.checked_add(len)) else {
            return false;
        };
        if next > buf.len() {
            return false;
        }
        pos = next;
        if ctype == b"IEND" {
            return pos == buf.len();
        }
    }
    false
}

fn is_complete_jpeg(buf: &[u8]) -> bool {
    buf.len() >= MIN_EXTERNALIZE_MEDIA_BYTES
        && buf.len() >= 4
        && buf[0] == 0xFF
        && buf[1] == 0xD8
        && buf[2] == 0xFF
        && buf[buf.len() - 2] == 0xFF
        && buf[buf.len() - 1] == 0xD9
}

fn is_complete_pdf(buf: &[u8]) -> bool {
    buf.len() >= MIN_EXTERNALIZE_MEDIA_BYTES && buf.starts_with(b"%PDF-")
}

fn may_contain_externalizable_media(buf: &[u8]) -> bool {
    contains_subslice(buf, PNG_MAGIC)
        || contains_subslice(buf, b"\xFF\xD8\xFF")
        || contains_subslice(buf, b"%PDF-")
}

fn extract_media_recursive(
    buf: &[u8],
    out_media: &mut HashMap<String, (&'static str, Vec<u8>)>,
    depth: usize,
) -> (Vec<u8>, bool) {
    if depth > MAX_DEPTH
        || buf.len() < MIN_EXTERNALIZE_MEDIA_BYTES
        || !may_contain_externalizable_media(buf)
    {
        return (buf.to_vec(), false);
    }
    let Some(fields) = parse_wire_fields(buf) else {
        return (buf.to_vec(), false);
    };
    if fields.is_empty() {
        return (buf.to_vec(), false);
    }

    let mut changed = false;
    let mut new_fields = Vec::with_capacity(fields.len());

    for field in &fields {
        if field.wire_type != 2 || field.raw_value.len() < MIN_EXTERNALIZE_MEDIA_BYTES {
            new_fields.push(field.clone());
            continue;
        }
        let ext = if is_complete_png(&field.raw_value) {
            Some("png")
        } else if is_complete_jpeg(&field.raw_value) {
            Some("jpg")
        } else if is_complete_pdf(&field.raw_value) {
            Some("pdf")
        } else {
            None
        };
        if let Some(ext) = ext {
            let digest: [u8; 32] = Sha256::digest(&field.raw_value).into();
            let mut sha_hex = String::with_capacity(64);
            for b in digest {
                use std::fmt::Write;
                let _ = write!(&mut sha_hex, "{b:02x}");
            }
            out_media
                .entry(sha_hex)
                .or_insert_with(|| (ext, field.raw_value.clone()));
            let mut marker = Vec::with_capacity(ARH2_MEDIA_REF_LEN);
            marker.extend_from_slice(ARH2_MEDIA_REF_PREFIX);
            marker.extend_from_slice(&digest);
            new_fields.push(WireField {
                field_num: field.field_num,
                wire_type: 2,
                raw_value: marker,
            });
            changed = true;
            continue;
        }
        if may_contain_externalizable_media(&field.raw_value) {
            let (sub_out, sub_changed) =
                extract_media_recursive(&field.raw_value, out_media, depth + 1);
            if sub_changed {
                new_fields.push(WireField {
                    field_num: field.field_num,
                    wire_type: 2,
                    raw_value: sub_out,
                });
                changed = true;
                continue;
            }
        }
        new_fields.push(field.clone());
    }

    if !changed {
        return (buf.to_vec(), false);
    }
    let encoded = encode_wire_fields(&new_fields);
    if parse_wire_fields(&encoded).is_none_or(|rp| rp.len() != fields.len()) {
        return (buf.to_vec(), false);
    }
    (encoded, true)
}

/// Losslessly externalize exact standalone `wire_type=2` PNG/JPEG media fields inside a Protobuf
/// blob into content-addressed `ARH2REF!` pointers (automatically recalculating varint lengths).
pub fn extract_proto_media(
    buf: &[u8],
    out_media: &mut HashMap<String, (&'static str, Vec<u8>)>,
) -> (Vec<u8>, bool) {
    extract_media_recursive(buf, out_media, 0)
}

fn inline_media_recursive(
    buf: &[u8],
    media_lookup: &HashMap<String, Vec<u8>>,
    depth: usize,
) -> Result<(Vec<u8>, bool), RehomeError> {
    if depth > MAX_DEPTH
        || buf.len() < ARH2_MEDIA_REF_LEN
        || !contains_subslice(buf, ARH2_MEDIA_REF_PREFIX)
    {
        return Ok((buf.to_vec(), false));
    }
    let Some(fields) = parse_wire_fields(buf) else {
        return Ok((buf.to_vec(), false));
    };
    if fields.is_empty() {
        return Ok((buf.to_vec(), false));
    }

    let mut changed = false;
    let mut new_fields = Vec::with_capacity(fields.len());

    for field in &fields {
        if field.wire_type != 2 || field.raw_value.len() < ARH2_MEDIA_REF_LEN {
            new_fields.push(field.clone());
            continue;
        }
        if field.raw_value.len() == ARH2_MEDIA_REF_LEN
            && field.raw_value.starts_with(ARH2_MEDIA_REF_PREFIX)
        {
            let mut sha_hex = String::with_capacity(64);
            for &b in &field.raw_value[8..40] {
                use std::fmt::Write;
                let _ = write!(&mut sha_hex, "{b:02x}");
            }
            if let Some(media_bytes) = media_lookup.get(&sha_hex) {
                new_fields.push(WireField {
                    field_num: field.field_num,
                    wire_type: 2,
                    raw_value: media_bytes.clone(),
                });
                changed = true;
                continue;
            }
            return Err(RehomeError::new(
                ErrorCode::RestoreFailed,
                format!("missing externalized media CAS blob {sha_hex}"),
            ));
        }
        if contains_subslice(&field.raw_value, ARH2_MEDIA_REF_PREFIX) {
            let (sub_out, sub_changed) =
                inline_media_recursive(&field.raw_value, media_lookup, depth + 1)?;
            if sub_changed {
                new_fields.push(WireField {
                    field_num: field.field_num,
                    wire_type: 2,
                    raw_value: sub_out,
                });
                changed = true;
                continue;
            }
        }
        new_fields.push(field.clone());
    }

    if !changed {
        return Ok((buf.to_vec(), false));
    }
    let encoded = encode_wire_fields(&new_fields);
    let reparsed = parse_wire_fields(&encoded).ok_or_else(|| {
        RehomeError::new(
            ErrorCode::RestoreFailed,
            "protobuf media re-inlining failed structural verification",
        )
    })?;
    if reparsed.len() != fields.len() {
        return Err(RehomeError::new(
            ErrorCode::RestoreFailed,
            "protobuf media re-inlining altered wire field count",
        ));
    }
    Ok((encoded, true))
}

/// Re-inline `ARH2REF!` pointers back into valid Protobuf `wire_type=2` media fields.
pub fn inline_proto_media(
    buf: &[u8],
    media_lookup: &HashMap<String, Vec<u8>>,
) -> Result<(Vec<u8>, bool), RehomeError> {
    if media_lookup.is_empty()
        || buf.len() < ARH2_MEDIA_REF_LEN
        || !contains_subslice(buf, ARH2_MEDIA_REF_PREFIX)
    {
        return Ok((buf.to_vec(), false));
    }
    inline_media_recursive(buf, media_lookup, 0)
}

pub fn parse_agyhub_summaries(buf: &[u8]) -> Result<Vec<(String, Vec<u8>)>, RehomeError> {
    if buf.is_empty() {
        return Ok(Vec::new());
    }
    let top_fields = parse_wire_fields(buf).ok_or_else(|| {
        RehomeError::new(
            ErrorCode::PackageInvalid,
            "agyhub_summaries_proto.pb is not valid protobuf",
        )
    })?;
    let mut entries = Vec::new();
    for field in top_fields {
        if field.field_num != 1 || field.wire_type != 2 {
            continue;
        }
        let sub = parse_wire_fields(&field.raw_value).ok_or_else(|| {
            RehomeError::new(
                ErrorCode::PackageInvalid,
                "agyhub_summaries_proto.pb contains malformed entry",
            )
        })?;
        let mut cid = None;
        let mut summary = Vec::new();
        for sf in sub {
            if sf.field_num == 1 && sf.wire_type == 2 {
                cid = String::from_utf8(sf.raw_value).ok();
            } else if sf.field_num == 2 && sf.wire_type == 2 {
                summary = sf.raw_value;
            }
        }
        if let Some(cid) = cid {
            entries.push((cid, summary));
        }
    }
    Ok(entries)
}

pub fn encode_agyhub_entry(conversation_id: &str, raw_summary: &[u8]) -> WireField {
    let entry_fields = vec![
        WireField {
            field_num: 1,
            wire_type: 2,
            raw_value: conversation_id.as_bytes().to_vec(),
        },
        WireField {
            field_num: 2,
            wire_type: 2,
            raw_value: raw_summary.to_vec(),
        },
    ];
    WireField {
        field_num: 1,
        wire_type: 2,
        raw_value: encode_wire_fields(&entry_fields),
    }
}

pub fn merge_agyhub_summaries(
    existing_buf: &[u8],
    imported: &BTreeMap<String, Vec<u8>>,
) -> Result<Vec<u8>, RehomeError> {
    let mut preserved = Vec::new();
    let mut replaced = HashSet::new();

    if !existing_buf.is_empty() {
        let top = parse_wire_fields(existing_buf).ok_or_else(|| {
            RehomeError::new(
                ErrorCode::RestoreFailed,
                "target agyhub_summaries_proto.pb is corrupted and cannot be merged",
            )
        })?;
        for field in top {
            if field.field_num != 1 || field.wire_type != 2 {
                preserved.push(field);
                continue;
            }
            let cid = parse_wire_fields(&field.raw_value).and_then(|sub| {
                sub.into_iter()
                    .find(|sf| sf.field_num == 1 && sf.wire_type == 2)
                    .and_then(|sf| String::from_utf8(sf.raw_value).ok())
            });
            if let Some(cid) = cid {
                if let Some(new_summary) = imported.get(&cid) {
                    if replaced.insert(cid.clone()) {
                        preserved.push(encode_agyhub_entry(&cid, new_summary));
                    }
                    continue;
                }
            }
            preserved.push(field);
        }
    }

    for (cid, raw_summary) in imported {
        if !replaced.contains(cid) {
            preserved.push(encode_agyhub_entry(cid, raw_summary));
        }
    }

    let result = encode_wire_fields(&preserved);
    if !result.is_empty() && parse_wire_fields(&result).is_none() {
        return Err(RehomeError::new(
            ErrorCode::RestoreFailed,
            "merged agyhub_summaries_proto.pb failed verification",
        ));
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::models::SourceOs;

    #[test]
    fn nested_ascii_length_prefix_is_rewritten_as_protobuf() {
        let inner_str = b"file:///d:/Work/Demo/My%20App/foo00";
        assert_eq!(inner_str.len(), 35); // 0x23 == '#'
        let nested = encode_wire_fields(&[WireField {
            field_num: 1,
            wire_type: 2,
            raw_value: inner_str.to_vec(),
        }]);
        assert_eq!(
            std::str::from_utf8(&nested).unwrap(),
            "\n#file:///d:/Work/Demo/My%20App/foo00"
        );
        let outer = encode_wire_fields(&[
            WireField {
                field_num: 1,
                wire_type: 2,
                raw_value: nested,
            },
            WireField {
                field_num: 2,
                wire_type: 0,
                raw_value: vec![42],
            },
        ]);
        let rw = PathRewriter::new(
            &[(
                r"d:\Work\Demo\My App".to_owned(),
                "/Users/alice/NewLocation/My App".to_owned(),
            )],
            SourceOs::Macos,
        );
        let (out, changed) = rewrite_proto_bytes(&outer, &rw).unwrap();
        assert!(changed);
        let outer_fields = parse_wire_fields(&out).unwrap();
        assert_eq!(outer_fields.len(), 2);
        let inner_fields = parse_wire_fields(&outer_fields[0].raw_value).unwrap();
        assert_eq!(
            std::str::from_utf8(&inner_fields[0].raw_value).unwrap(),
            "file:///Users/alice/NewLocation/My%20App/foo00"
        );
    }

    #[test]
    fn opaque_binary_blob_is_preserved_verbatim() {
        let opaque: Vec<u8> = [0xFE, 0xFF, 0x06, 0x07, 0x00, 0x80, 0x81, 0x99]
            .into_iter()
            .cycle()
            .take(160)
            .collect();
        let msg = encode_wire_fields(&[
            WireField {
                field_num: 7,
                wire_type: 2,
                raw_value: b"file:///d%3A/Work/Demo/My%20App".to_vec(),
            },
            WireField {
                field_num: 15,
                wire_type: 2,
                raw_value: opaque.clone(),
            },
        ]);
        let rw = PathRewriter::new(
            &[(
                r"d:\Work\Demo\My App".to_owned(),
                r"E:\Work\My App".to_owned(),
            )],
            SourceOs::Windows,
        );
        let (out, changed) = rewrite_proto_bytes(&msg, &rw).unwrap();
        assert!(changed);
        let fields = parse_wire_fields(&out).unwrap();
        assert_eq!(fields[0].raw_value, b"file:///e%3A/Work/My%20App");
        assert_eq!(fields[1].raw_value, opaque);
    }

    #[test]
    fn agyhub_merge_preserves_untouched_entries() {
        let a = encode_wire_fields(&[WireField {
            field_num: 1,
            wire_type: 2,
            raw_value: b"Existing A".to_vec(),
        }]);
        let b_old = encode_wire_fields(&[WireField {
            field_num: 1,
            wire_type: 2,
            raw_value: b"Old B".to_vec(),
        }]);
        let existing = encode_wire_fields(&[
            encode_agyhub_entry("aaa", &a),
            encode_agyhub_entry("bbb", &b_old),
        ]);
        let b_new = encode_wire_fields(&[WireField {
            field_num: 1,
            wire_type: 2,
            raw_value: b"New B".to_vec(),
        }]);
        let c_new = encode_wire_fields(&[WireField {
            field_num: 1,
            wire_type: 2,
            raw_value: b"New C".to_vec(),
        }]);
        let mut imported = BTreeMap::new();
        imported.insert("bbb".to_owned(), b_new.clone());
        imported.insert("ccc".to_owned(), c_new.clone());
        let merged = merge_agyhub_summaries(&existing, &imported).unwrap();
        let parsed: BTreeMap<_, _> = parse_agyhub_summaries(&merged).unwrap().into_iter().collect();
        assert_eq!(parsed.get("aaa"), Some(&a));
        assert_eq!(parsed.get("bbb"), Some(&b_new));
        assert_eq!(parsed.get("ccc"), Some(&c_new));
    }
}
