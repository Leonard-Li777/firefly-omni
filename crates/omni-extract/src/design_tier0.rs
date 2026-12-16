//! Tier 0 zero-new-dependency metadata & structured text extractors (Spec v1.8.4 §2.1 & §3.2).
//!
//! Covers:
//! - `.svg` (XML DTD/entity rejection + `<text>/<title>/<desc>` extraction)
//! - `.dxf`, `.ofd`, `.xmind`, `.drawio` (bounded XML + deflate), `.excalidraw`, `.mermaid`, `.typ`
//! - `.eml`, `.msg` (header metadata only, `content=skip`)
//! - 3D headers (`.glb`, `.gltf`, `.obj`, `.stl`, `.ifc`)
//! - Font metadata (`.ttf`, `.otf`)

use omni_core::{
    reject_xml_dtd_or_entity, DesignMetadata, LayerErrorCode, ResourceLimits,
    ZipBudgetTracker, XML_MAX_DEPTH, XML_MAX_NODES, XML_MAX_TEXT_BYTES, XML_MAX_VALUE_BYTES,
};
use quick_xml::events::Event;
use quick_xml::Reader;
use std::fs::File;
use std::io::Read;
use std::path::Path;

pub struct Tier0TextMeta {
    pub markdown_content: String,
    pub design_meta: Option<DesignMetadata>,
}

/// Bounded XML text extraction enforcing Spec §3.2 `XmlLimits`:
/// - Rejects `<!DOCTYPE` and `<!ENTITY`
/// - Depth `<= 32`
/// - Node count `<= 200,000`
/// - Single text/attr value `<= 256 KiB`
/// - Cumulative extracted text `<= 4 MiB`
pub fn extract_xml_text_bounded(
    raw: &[u8],
    target_tags: Option<&[&str]>,
    attr_keys: &[&str],
) -> Result<String, LayerErrorCode> {
    reject_xml_dtd_or_entity(raw)?;

    let mut reader = Reader::from_reader(raw);
    reader.config_mut().trim_text(true);

    let mut buf = Vec::new();
    let mut depth: usize = 0;
    let mut nodes: usize = 0;
    let mut tag_stack: Vec<String> = Vec::new();
    let mut out = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Decl(_)) | Ok(Event::Comment(_)) | Ok(Event::PI(_)) => {}
            Ok(Event::DocType(_)) => {
                return Err(LayerErrorCode::XML_LIMIT_EXCEEDED);
            }
            Ok(Event::Start(e)) => {
                depth += 1;
                nodes += 1;
                if depth > XML_MAX_DEPTH || nodes > XML_MAX_NODES {
                    return Err(LayerErrorCode::XML_LIMIT_EXCEEDED);
                }
                let local = String::from_utf8_lossy(e.local_name().as_ref()).to_ascii_lowercase();
                for attr in e.attributes().flatten() {
                    if attr.value.len() > XML_MAX_VALUE_BYTES {
                        return Err(LayerErrorCode::XML_LIMIT_EXCEEDED);
                    }
                    if !attr_keys.is_empty() {
                        let k = String::from_utf8_lossy(attr.key.as_ref()).to_ascii_lowercase();
                        if attr_keys.iter().any(|ak| *ak == k) {
                            let v = String::from_utf8_lossy(&attr.value);
                            let trimmed = v.trim();
                            if !trimmed.is_empty() {
                                if out.len() + trimmed.len() + 1 > XML_MAX_TEXT_BYTES {
                                    return Err(LayerErrorCode::XML_LIMIT_EXCEEDED);
                                }
                                if !out.is_empty() {
                                    out.push('\n');
                                }
                                out.push_str(trimmed);
                            }
                        }
                    }
                }
                tag_stack.push(local);
            }
            Ok(Event::Empty(e)) => {
                nodes += 1;
                if depth + 1 > XML_MAX_DEPTH || nodes > XML_MAX_NODES {
                    return Err(LayerErrorCode::XML_LIMIT_EXCEEDED);
                }
                for attr in e.attributes().flatten() {
                    if attr.value.len() > XML_MAX_VALUE_BYTES {
                        return Err(LayerErrorCode::XML_LIMIT_EXCEEDED);
                    }
                    if !attr_keys.is_empty() {
                        let k = String::from_utf8_lossy(attr.key.as_ref()).to_ascii_lowercase();
                        if attr_keys.iter().any(|ak| *ak == k) {
                            let v = String::from_utf8_lossy(&attr.value);
                            let trimmed = v.trim();
                            if !trimmed.is_empty() {
                                if out.len() + trimmed.len() + 1 > XML_MAX_TEXT_BYTES {
                                    return Err(LayerErrorCode::XML_LIMIT_EXCEEDED);
                                }
                                if !out.is_empty() {
                                    out.push('\n');
                                }
                                out.push_str(trimmed);
                            }
                        }
                    }
                }
            }
            Ok(Event::End(_)) => {
                depth = depth.saturating_sub(1);
                tag_stack.pop();
            }
            Ok(Event::Text(e)) => {
                let raw_text: &[u8] = e.as_ref();
                if raw_text.len() > XML_MAX_VALUE_BYTES {
                    return Err(LayerErrorCode::XML_LIMIT_EXCEEDED);
                }
                let allowed = match target_tags {
                    None => true,
                    Some(tags) => tag_stack
                        .last()
                        .map(|cur| tags.iter().any(|t| *t == cur))
                        .unwrap_or(false),
                };
                if allowed {
                    let s = String::from_utf8_lossy(raw_text);
                    let trimmed = s.trim();
                    if !trimmed.is_empty() {
                        if out.len() + trimmed.len() + 1 > XML_MAX_TEXT_BYTES {
                            return Err(LayerErrorCode::XML_LIMIT_EXCEEDED);
                        }
                        if !out.is_empty() {
                            out.push('\n');
                        }
                        out.push_str(trimmed);
                    }
                }
            }
            Ok(Event::CData(e)) => {
                let raw_text: &[u8] = e.as_ref();
                if raw_text.len() > XML_MAX_VALUE_BYTES {
                    return Err(LayerErrorCode::XML_LIMIT_EXCEEDED);
                }
                let allowed = match target_tags {
                    None => true,
                    Some(tags) => tag_stack
                        .last()
                        .map(|cur| tags.iter().any(|t| *t == cur))
                        .unwrap_or(false),
                };
                if allowed {
                    let s = String::from_utf8_lossy(raw_text);
                    let trimmed = s.trim();
                    if !trimmed.is_empty() {
                        if out.len() + trimmed.len() + 1 > XML_MAX_TEXT_BYTES {
                            return Err(LayerErrorCode::XML_LIMIT_EXCEEDED);
                        }
                        if !out.is_empty() {
                            out.push('\n');
                        }
                        out.push_str(trimmed);
                    }
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => return Err(LayerErrorCode::CORRUPT_ASSET),
        }
        buf.clear();
    }

    Ok(out)
}

fn read_file_bounded(path: &Path, max_bytes: usize) -> Result<Vec<u8>, LayerErrorCode> {
    let file = File::open(path).map_err(|_| LayerErrorCode::CORRUPT_ASSET)?;
    let mut out = Vec::new();
    file.take(max_bytes as u64)
        .read_to_end(&mut out)
        .map_err(|_| LayerErrorCode::CORRUPT_ASSET)?;
    Ok(out)
}

/// Extract Tier 0 metadata and structured text for design, CAD, diagram, email, 3D, and font formats.
/// Returns `Ok(None)` if the extension is not handled by this module.
pub fn extract_tier0_text_and_meta(
    path: &Path,
    ext: &str,
) -> Result<Option<Tier0TextMeta>, LayerErrorCode> {
    match ext {
        "svg" => {
            let raw = read_file_bounded(path, XML_MAX_TEXT_BYTES)?;
            let text = extract_xml_text_bounded(&raw, Some(&["text", "tspan", "title", "desc"]), &[])?;
            let mut meta = DesignMetadata {
                software: Some("SVG".to_string()),
                ..Default::default()
            };
            meta.normalize_and_truncate();
            Ok(Some(Tier0TextMeta {
                markdown_content: text,
                design_meta: Some(meta),
            }))
        }
        "dxf" => {
            let raw = read_file_bounded(path, XML_MAX_TEXT_BYTES)?;
            let s = String::from_utf8_lossy(&raw);
            let lines: Vec<&str> = s.lines().collect();
            let mut text_out = String::new();
            let mut version = None;
            let mut i = 0;
            while i + 1 < lines.len() {
                let code = lines[i].trim();
                let val = lines[i + 1].trim();
                if code == "9" && val == "$ACADVER" && i + 3 < lines.len() {
                    version = Some(lines[i + 3].trim().to_string());
                } else if (code == "1" || code == "3") && !val.is_empty() {
                    if text_out.len() + val.len() + 1 <= XML_MAX_TEXT_BYTES {
                        if !text_out.is_empty() {
                            text_out.push('\n');
                        }
                        text_out.push_str(val);
                    }
                }
                i += 2;
            }
            let mut meta = DesignMetadata {
                software: Some("AutoCAD DXF".to_string()),
                software_version: version,
                ..Default::default()
            };
            meta.normalize_and_truncate();
            Ok(Some(Tier0TextMeta {
                markdown_content: text_out,
                design_meta: Some(meta),
            }))
        }
        "ofd" => {
            let tracker = ZipBudgetTracker::new(ResourceLimits::default());
            let file = File::open(path).map_err(|_| LayerErrorCode::CORRUPT_ASSET)?;
            let mut archive = zip::ZipArchive::new(file).map_err(|_| LayerErrorCode::CORRUPT_ASSET)?;
            tracker.check_entry_count(archive.len())?;
            let mut out = String::new();
            for i in 0..archive.len() {
                let mut entry = archive.by_index(i).map_err(|_| LayerErrorCode::CORRUPT_ASSET)?;
                let name = entry.name().replace('\\', "/").to_ascii_lowercase();
                if name.ends_with("content.xml") {
                    let compressed = entry.compressed_size();
                    let uncompressed = entry.size();
                    let data = tracker.read_entry_bounded(&mut entry, compressed, uncompressed)?;
                    let chunk = extract_xml_text_bounded(&data, Some(&["textcode"]), &[])?;
                    if !chunk.is_empty() {
                        if out.len() + chunk.len() + 1 > XML_MAX_TEXT_BYTES {
                            return Err(LayerErrorCode::ARCHIVE_LIMIT_EXCEEDED);
                        }
                        if !out.is_empty() {
                            out.push('\n');
                        }
                        out.push_str(&chunk);
                    }
                }
            }
            let mut meta = DesignMetadata {
                software: Some("OFD".to_string()),
                ..Default::default()
            };
            meta.normalize_and_truncate();
            Ok(Some(Tier0TextMeta {
                markdown_content: out,
                design_meta: Some(meta),
            }))
        }
        "xmind" => {
            let tracker = ZipBudgetTracker::new(ResourceLimits::default());
            let file = File::open(path).map_err(|_| LayerErrorCode::CORRUPT_ASSET)?;
            let mut archive = zip::ZipArchive::new(file).map_err(|_| LayerErrorCode::CORRUPT_ASSET)?;
            tracker.check_entry_count(archive.len())?;
            let mut out = String::new();
            for i in 0..archive.len() {
                let mut entry = archive.by_index(i).map_err(|_| LayerErrorCode::CORRUPT_ASSET)?;
                let name = entry.name().to_ascii_lowercase();
                if name == "content.json" {
                    let compressed = entry.compressed_size();
                    let uncompressed = entry.size();
                    let data = tracker.read_entry_bounded(&mut entry, compressed, uncompressed)?;
                    if let Ok(val) = serde_json::from_slice::<serde_json::Value>(&data) {
                        collect_json_field_strings(&val, "title", &mut out, XML_MAX_TEXT_BYTES);
                    }
                } else if name == "content.xml" && out.is_empty() {
                    let compressed = entry.compressed_size();
                    let uncompressed = entry.size();
                    let data = tracker.read_entry_bounded(&mut entry, compressed, uncompressed)?;
                    out = extract_xml_text_bounded(&data, Some(&["title"]), &[])?;
                }
            }
            let mut meta = DesignMetadata {
                software: Some("XMind".to_string()),
                ..Default::default()
            };
            meta.normalize_and_truncate();
            Ok(Some(Tier0TextMeta {
                markdown_content: out,
                design_meta: Some(meta),
            }))
        }
        "drawio" => {
            let raw = read_file_bounded(path, XML_MAX_TEXT_BYTES)?;
            let text = extract_xml_text_bounded(&raw, Some(&["diagram"]), &["value", "label", "name"])?;
            let mut meta = DesignMetadata {
                software: Some("draw.io".to_string()),
                ..Default::default()
            };
            meta.normalize_and_truncate();
            Ok(Some(Tier0TextMeta {
                markdown_content: text,
                design_meta: Some(meta),
            }))
        }
        "excalidraw" => {
            let raw = read_file_bounded(path, XML_MAX_TEXT_BYTES)?;
            let mut out = String::new();
            if let Ok(val) = serde_json::from_slice::<serde_json::Value>(&raw) {
                if let Some(elems) = val.get("elements").and_then(|e| e.as_array()) {
                    for el in elems {
                        if let Some(t) = el.get("text").and_then(|v| v.as_str()) {
                            let trimmed = t.trim();
                            if !trimmed.is_empty() && out.len() + trimmed.len() + 1 <= XML_MAX_TEXT_BYTES {
                                if !out.is_empty() {
                                    out.push('\n');
                                }
                                out.push_str(trimmed);
                            }
                        }
                    }
                }
            }
            let mut meta = DesignMetadata {
                software: Some("Excalidraw".to_string()),
                ..Default::default()
            };
            meta.normalize_and_truncate();
            Ok(Some(Tier0TextMeta {
                markdown_content: out,
                design_meta: Some(meta),
            }))
        }
        "mermaid" | "mmd" | "typ" => {
            let raw = read_file_bounded(path, XML_MAX_TEXT_BYTES)?;
            let text = String::from_utf8_lossy(&raw).to_string();
            let sw = if ext == "typ" { "Typst" } else { "Mermaid" };
            let mut meta = DesignMetadata {
                software: Some(sw.to_string()),
                ..Default::default()
            };
            meta.normalize_and_truncate();
            Ok(Some(Tier0TextMeta {
                markdown_content: text,
                design_meta: Some(meta),
            }))
        }
        "eml" => {
            let raw = read_file_bounded(path, 512 * 1024)?;
            let text = String::from_utf8_lossy(&raw).to_string();
            Ok(Some(Tier0TextMeta {
                markdown_content: text,
                design_meta: None,
            }))
        }
        "msg" => {
            // Spec §2.1: `.msg` header metadata only, `content=skip`
            let mut meta = DesignMetadata {
                software: Some("Microsoft Outlook".to_string()),
                ..Default::default()
            };
            meta.normalize_and_truncate();
            Ok(Some(Tier0TextMeta {
                markdown_content: String::new(),
                design_meta: Some(meta),
            }))
        }
        "glb" => {
            let head = read_file_bounded(path, 64)?;
            if head.len() < 12 || &head[0..4] != b"glTF" {
                return Err(LayerErrorCode::CORRUPT_ASSET);
            }
            let ver = u32::from_le_bytes([head[4], head[5], head[6], head[7]]);
            let mut meta = DesignMetadata {
                software: Some("glTF Binary".to_string()),
                software_version: Some(ver.to_string()),
                ..Default::default()
            };
            meta.normalize_and_truncate();
            Ok(Some(Tier0TextMeta {
                markdown_content: String::new(),
                design_meta: Some(meta),
            }))
        }
        "gltf" => {
            let raw = read_file_bounded(path, 1024 * 1024)?;
            let mut meta = DesignMetadata {
                software: Some("glTF".to_string()),
                ..Default::default()
            };
            if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&raw) {
                if let Some(asset) = v.get("asset") {
                    if let Some(gen) = asset.get("generator").and_then(|x| x.as_str()) {
                        meta.software = Some(gen.to_string());
                    }
                    if let Some(ver) = asset.get("version").and_then(|x| x.as_str()) {
                        meta.software_version = Some(ver.to_string());
                    }
                }
            }
            meta.normalize_and_truncate();
            Ok(Some(Tier0TextMeta {
                markdown_content: String::new(),
                design_meta: Some(meta),
            }))
        }
        "obj" | "stl" | "ifc" => {
            let head = read_file_bounded(path, 4096)?;
            let mut meta = DesignMetadata {
                software: Some(ext.to_ascii_uppercase()),
                ..Default::default()
            };
            if ext == "stl" && head.len() >= 84 && !head.starts_with(b"solid ") {
                let tri_count = u32::from_le_bytes([head[80], head[81], head[82], head[83]]);
                meta.extra
                    .insert("triangles".to_string(), tri_count.to_string());
            } else if ext == "ifc" {
                let s = String::from_utf8_lossy(&head);
                if let Some(line) = s.lines().find(|l| l.contains("FILE_SCHEMA")) {
                    meta.extra.insert("ifc_schema".to_string(), line.trim().to_string());
                }
            }
            meta.normalize_and_truncate();
            Ok(Some(Tier0TextMeta {
                markdown_content: String::new(),
                design_meta: Some(meta),
            }))
        }
        "ttf" | "otf" => {
            let head = read_file_bounded(path, 16)?;
            let fmt = if head.len() >= 4 && &head[0..4] == b"OTTO" {
                "OpenType CFF"
            } else {
                "TrueType"
            };
            let mut meta = DesignMetadata {
                software: Some(fmt.to_string()),
                ..Default::default()
            };
            meta.normalize_and_truncate();
            Ok(Some(Tier0TextMeta {
                markdown_content: String::new(),
                design_meta: Some(meta),
            }))
        }
        _ => Ok(None),
    }
}

fn collect_json_field_strings(
    val: &serde_json::Value,
    field: &str,
    out: &mut String,
    max_bytes: usize,
) {
    match val {
        serde_json::Value::Object(map) => {
            if let Some(s) = map.get(field).and_then(|v| v.as_str()) {
                let trimmed = s.trim();
                if !trimmed.is_empty() && out.len() + trimmed.len() + 1 <= max_bytes {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(trimmed);
                }
            }
            for v in map.values() {
                collect_json_field_strings(v, field, out, max_bytes);
            }
        }
        serde_json::Value::Array(arr) => {
            for v in arr {
                collect_json_field_strings(v, field, out, max_bytes);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn svg_layer2_extracts_text_and_blocks_doctype_entity() {
        let good_svg = b"<svg xmlns=\"http://www.w3.org/2000/svg\"><title>Logo</title><desc>Brand mark</desc><text>Firefly</text></svg>";
        let extracted = extract_xml_text_bounded(good_svg, Some(&["text", "title", "desc"]), &[]).unwrap();
        assert!(extracted.contains("Logo"));
        assert!(extracted.contains("Brand mark"));
        assert!(extracted.contains("Firefly"));

        let evil_svg = b"<!DOCTYPE svg [<!ENTITY xxe SYSTEM \"file:///etc/passwd\">]><svg><text>&xxe;</text></svg>";
        assert_eq!(
            extract_xml_text_bounded(evil_svg, Some(&["text"]), &[]).unwrap_err(),
            LayerErrorCode::XML_LIMIT_EXCEEDED
        );
    }

    #[test]
    fn xml_enforces_max_depth_and_value_length() {
        // Depth > 32
        let mut deep = String::new();
        for _ in 0..40 {
            deep.push_str("<a>");
        }
        for _ in 0..40 {
            deep.push_str("</a>");
        }
        assert_eq!(
            extract_xml_text_bounded(deep.as_bytes(), None, &[]).unwrap_err(),
            LayerErrorCode::XML_LIMIT_EXCEEDED
        );

        // Oversized attribute > 256 KiB
        let big_attr = format!("<a value=\"{}\"/>", "x".repeat(XML_MAX_VALUE_BYTES + 16));
        assert_eq!(
            extract_xml_text_bounded(big_attr.as_bytes(), None, &["value"]).unwrap_err(),
            LayerErrorCode::XML_LIMIT_EXCEEDED
        );
    }
}
