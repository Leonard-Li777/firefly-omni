#[cfg(not(any(feature = "pro", feature = "stub")))]
compile_error!("omni-extract 必须显式选择 pro 或 stub 后端（features = [\"pro\"] 或 features = [\"stub\"]）");

#[cfg(all(feature = "stub", not(feature = "pro")))]
use omni_pro_stub as omni_pro;

use omni_core::{to_native_path_str, OmniConfig, OmniExtractionResult};
use omni_pro::OmniVisionEngine;
use anyhow::Result;
use encoding_rs::{GBK, UTF_8, UTF_16LE};
use lofty::prelude::*;
use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::path::Path;
use tracing::{info, warn};

pub mod design_tier0;

/// 原生事实标签抽取引擎 (Task 2)：元数据直读 + 下沉物理事实 → 受控标签链 `fact_tags`
pub use omni_pro::fact_tags::*;

/// Ticket 02 (`T11`): 统一安全提取文件来源元数据（ADS / `.lnk` / PE `.rsrc` / PDF / OOXML / EXIF）
pub fn extract_file_provenance_meta(
    path: &Path,
    existing_metadata: Option<&serde_json::Value>,
) -> omni_core::FileProvenanceMeta {
    use omni_core::provenance::{
        detect_is_likely_screenshot, parse_lnk_bytes, parse_zone_identifier_content,
        safe_extract_pe_version_info, safe_read_file_bounded, safe_read_zone_identifier,
        DEFAULT_PROVENANCE_IO_TIMEOUT_MS, PROVENANCE_BINARY_READ_LIMIT_BYTES,
    };

    let mut meta = omni_core::FileProvenanceMeta {
        provenance_status: "ok".to_string(),
        ..Default::default()
    };

    // 1. ADS `:Zone.Identifier` 安全读取 + 出口域名脱敏
    match safe_read_zone_identifier(path, None, DEFAULT_PROVENANCE_IO_TIMEOUT_MS) {
        omni_core::SafeReadOutcome::Ok(content) => {
            let (_, domain) = parse_zone_identifier_content(&content);
            meta.download_host = domain;
        }
        omni_core::SafeReadOutcome::Timeout => {
            meta.provenance_status = "unknown".to_string();
            return meta;
        }
        omni_core::SafeReadOutcome::Rejected(_) => {
            meta.provenance_status = "skipped".to_string();
            return meta;
        }
        omni_core::SafeReadOutcome::NotFound => {}
    }

    let ext_lower = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    // 2. `.lnk` (MS-SHLLINK, <= 64 KB) + one-hop local `.exe` PE `VS_VERSIONINFO`
    if ext_lower == "lnk" {
        match safe_read_file_bounded(
            path,
            PROVENANCE_BINARY_READ_LIMIT_BYTES,
            None,
            DEFAULT_PROVENANCE_IO_TIMEOUT_MS,
        ) {
            omni_core::SafeReadOutcome::Ok(bytes) => {
                if let Some(sc) = parse_lnk_bytes(&bytes) {
                    meta.target_program = sc.target_program;
                    meta.shortcut_description = sc.shortcut_description;
                    if let Some(target_path) = sc.target_path.as_deref() {
                        if omni_core::provenance::validate_local_exe_path_syntax(target_path).is_ok() {
                            match safe_extract_pe_version_info(
                                Path::new(target_path),
                                None,
                                DEFAULT_PROVENANCE_IO_TIMEOUT_MS,
                            ) {
                                omni_core::SafeReadOutcome::Ok(pe) => {
                                    meta.file_description = pe.file_description;
                                    meta.product_name = pe.product_name;
                                    meta.target_kind = Some("pe_exe".to_string());
                                }
                                omni_core::SafeReadOutcome::Timeout => {
                                    meta.provenance_status = "unknown".to_string();
                                }
                                omni_core::SafeReadOutcome::Rejected(_) => {
                                    // Safety guard rejected target `.exe` — keep `.lnk` metadata, degrade cleanly
                                }
                                omni_core::SafeReadOutcome::NotFound => {}
                            }
                        }
                    }
                }
            }
            omni_core::SafeReadOutcome::Timeout => {
                meta.provenance_status = "unknown".to_string();
                return meta;
            }
            omni_core::SafeReadOutcome::Rejected(_) => {
                meta.provenance_status = "skipped".to_string();
                return meta;
            }
            omni_core::SafeReadOutcome::NotFound => {}
        }
    }

    // 3. PE `.rsrc` (`VS_VERSIONINFO`, 精准 seek + 64KB 累计读预算与深度熔断)
    if matches!(ext_lower.as_str(), "exe" | "dll" | "scr" | "sys" | "ocx") {
        match safe_extract_pe_version_info(path, None, DEFAULT_PROVENANCE_IO_TIMEOUT_MS) {
            omni_core::SafeReadOutcome::Ok(pe) => {
                meta.file_description = pe.file_description;
                meta.product_name = pe.product_name;
                if ext_lower == "exe" {
                    meta.target_kind = Some("pe_exe".to_string());
                }
            }
            omni_core::SafeReadOutcome::Timeout => {
                meta.provenance_status = "unknown".to_string();
                return meta;
            }
            omni_core::SafeReadOutcome::Rejected(_) => {
                meta.provenance_status = "skipped".to_string();
                return meta;
            }
            omni_core::SafeReadOutcome::NotFound => {}
        }
    }

    // 4. 聚合已有文档（PDF / OOXML）与图像 EXIF 字段 + `is_likely_screenshot`
    if let Some(m) = existing_metadata {
        let pick_str = |keys: &[&str]| -> Option<String> {
            for k in keys {
                if let Some(v) = m.get(*k).and_then(|x| x.as_str()) {
                    let t = v.trim();
                    if !t.is_empty() {
                        return Some(t.to_string());
                    }
                }
            }
            None
        };
        meta.doc_title = pick_str(&["title", "doc_title", "pdf_title"]);
        meta.doc_subject = pick_str(&["subject", "doc_subject", "pdf_subject"]);
        meta.doc_creator = pick_str(&["creator", "author", "doc_creator", "pdf_creator"]);

        let exif_obj = m.get("exif").or_else(|| m.get("image").and_then(|i| i.get("exif")));
        let exif_make = exif_obj
            .and_then(|e| e.get("Make").or_else(|| e.get("make")))
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let exif_model = exif_obj
            .and_then(|e| e.get("Model").or_else(|| e.get("model")))
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let exif_software = exif_obj
            .and_then(|e| e.get("Software").or_else(|| e.get("software")))
            .and_then(|v| v.as_str());

        meta.exif_make = exif_make.clone();
        meta.exif_model = exif_model.clone();
        if matches!(ext_lower.as_str(), "png" | "jpg" | "jpeg" | "webp" | "bmp" | "heic") {
            let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            meta.is_likely_screenshot = Some(detect_is_likely_screenshot(
                fname,
                exif_make.as_deref(),
                exif_model.as_deref(),
                exif_software,
            ));
        }
    }

    meta
}


/// 统一构造 `metadata["magika"]` 的单一事实源（SSOT）纯函数（严格单参，严禁传入磁盘 `ext`）。
///
/// - `group` 优先级：优先保留 `detected.group`（非空且非 `"unknown"`）；仅为空或 `"unknown"` 时
///   回退调用 `determine_file_group("", &detected.mime_type)`（显式传空 `ext`，防伪装后缀覆写大类）。
/// - `extensions` 归一化：`trim` → 去前导 `.` → 小写化 → 过滤空串 → 保序去重。
// @pitfall: 必须以 detect_file_type 真实结果为唯一真源，严禁用磁盘 ext 或 0.995 覆写
pub fn build_magika_metadata_value(detected: &omni_core::FileTypeDetection) -> serde_json::Value {
    let trimmed_group = detected.group.trim();
    let mime_lower = detected.mime_type.trim().to_ascii_lowercase();
    let group = if !trimmed_group.is_empty() && !trimmed_group.eq_ignore_ascii_case("unknown") {
        trimmed_group.to_ascii_lowercase()
    } else {
        determine_file_group("", &mime_lower).to_string()
    };

    let mut normalized_extensions: Vec<String> = Vec::with_capacity(detected.extensions.len());
    for raw in &detected.extensions {
        let cleaned = raw
            .trim()
            .trim_start_matches('.')
            .trim()
            .to_ascii_lowercase();
        if !cleaned.is_empty() && !normalized_extensions.iter().any(|e| e == &cleaned) {
            normalized_extensions.push(cleaned);
        }
    }

    serde_json::json!({
        "label": detected.label,
        "mime_type": detected.mime_type,
        "group": group,
        "name": detected.description,
        "score": detected.score,
        "description": detected.description,
        "extensions": normalized_extensions,
        "source": detected.source
    })
}

/// 基于 `FileTypeDetection` 与磁盘扩展名判定 `(is_image, is_video, is_audio)` 媒体分支。
///
/// 高置信真实 MIME（`score >= 0.8` 且 `mime_type` 非空且非 `application/octet-stream`）时，
/// 严格以 `detected.mime_type` 为准（杜绝伪装 `.png` 的纯文本误入 `is_image`，同时保证伪装 `.txt` 的 PNG 命中 `is_image`）；
/// 仅当 MIME 未知或低置信时才回退结合磁盘 `ext` 判断。
// @pitfall: 必须以 detect_file_type 真实结果为唯一真源，严禁用磁盘 ext 或 0.995 覆写
pub fn resolve_media_routing(
    detected: &omni_core::FileTypeDetection,
    disk_ext: &str,
) -> (bool, bool, bool) {
    let mime_lower = detected.mime_type.trim().to_ascii_lowercase();
    let high_conf_mime = detected.score >= 0.8
        && !mime_lower.is_empty()
        && mime_lower != "application/octet-stream";

    if high_conf_mime {
        (
            mime_lower.starts_with("image/"),
            mime_lower.starts_with("video/"),
            mime_lower.starts_with("audio/"),
        )
    } else {
        let ext = disk_ext
            .trim()
            .trim_start_matches('.')
            .trim()
            .to_ascii_lowercase();
        let is_image = mime_lower.starts_with("image/")
            || matches!(
                ext.as_str(),
                "png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp" | "tiff"
            );
        let is_video = mime_lower.starts_with("video/") || omni_core::is_video_ext(&ext);
        let is_audio = mime_lower.starts_with("audio/") || omni_core::is_audio_ext(&ext);
        (is_image, is_video, is_audio)
    }
}

/// 文档与元数据全量提取引擎 (完全对齐 Node.js 端全功能 Pipeline)
pub struct OmniExtractor;

impl OmniExtractor {
    pub fn extract_full_exiftool_metadata<P: AsRef<Path>>(path: P) -> serde_json::Map<String, serde_json::Value> {
        extract_full_exiftool_metadata(path.as_ref())
    }

    pub async fn extract<P: AsRef<Path>>(path: P, config: &OmniConfig) -> Result<OmniExtractionResult> {
        Self::extract_with_detection(path, config, None).await
    }

    /// 复用前置 `FileTypeDetection` 的文档与元数据提取入口：
    /// 当 `pre_detected` 为 `Some(detected)` 时，严禁再次调用 `detect_file_type` 或触发第二次 ONNX 推理。
    // @pitfall: 必须以 detect_file_type 真实结果为唯一真源，严禁用磁盘 ext 或 0.995 覆写
    pub async fn extract_with_detection<P: AsRef<Path>>(
        path: P,
        config: &OmniConfig,
        pre_detected: Option<omni_core::FileTypeDetection>,
    ) -> Result<OmniExtractionResult> {
        Self::extract_with_detector(path, config, pre_detected, |p| {
            OmniVisionEngine::detect_file_type(p)
        })
        .await
    }

    async fn extract_with_detector<P, F>(
        path: P,
        config: &OmniConfig,
        pre_detected: Option<omni_core::FileTypeDetection>,
        detect_fn: F,
    ) -> Result<OmniExtractionResult>
    where
        P: AsRef<Path>,
        F: FnOnce(&Path) -> omni_core::FileTypeDetection,
    {
        let t_extract_start = std::time::Instant::now();
        let p = path.as_ref();
        let path_str = to_native_path_str(p);
        let metadata = std::fs::metadata(p)?;
        let file_size = metadata.len();

        // 识别真实 MIME 类型与扩展名（Pro: Magika ONNX / 魔数快判；CE: 确定性魔数头，严禁伪造固定高置信度）
        // 当上游已透传 pre_detected（Some）时直接复用，确保全链路 1× 类型探测 / 1× ONNX 推理。
        // @pitfall: 必须以 detect_file_type 真实结果为唯一真源，严禁用磁盘 ext 或 0.995 覆写
        let (detected, magika_duration_ms) = match pre_detected {
            Some(d) => (d, 0u64),
            None => {
                let t_magika_start = std::time::Instant::now();
                let d = detect_fn(p);
                let ms = t_magika_start.elapsed().as_millis() as u64;
                (d, ms)
            }
        };
        let mime_type = detected.mime_type.clone();
        let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();

        let mut result = OmniExtractionResult {
            file_path: path_str.clone(),
            mime_type: mime_type.clone(),
            file_size,
            markdown_content: String::new(),
            metadata: serde_json::json!({
                "magika": build_magika_metadata_value(&detected)
            }),
            phash: None,
            is_corrupted: file_size == 0,
            benchmark: None,
        };

        // 超过单文件上限大小直接返回
        if file_size > config.max_file_size_mb * 1024 * 1024 {
            warn!("File {} exceeds max file size limit of {} MB", path_str, config.max_file_size_mb);
            return Ok(result);
        }

        // 2. 尝试通过 ExifTool CLI / exiftool-rs 全量提取所有文件格式的 ExifTool 元数据 (PDF, Office, 音视频, 图像等)
        // 迁入 spawn_blocking，防止外部进程管道读取或常驻池锁阻塞 Tokio 异步 worker 导致 SSE / /api/cover 假死
        let t_meta_start = std::time::Instant::now();
        let p_meta = p.to_path_buf();
        let exiftool_map = tokio::task::spawn_blocking(move || extract_full_exiftool_metadata(&p_meta))
            .await
            .unwrap_or_default();
        if !exiftool_map.is_empty() {
            result.metadata["exiftool"] = serde_json::Value::Object(exiftool_map.clone());
        }
        let metadata_duration_ms = t_meta_start.elapsed().as_millis() as u64;

        // 3. 校验文件分类
        let is_ai_pdf = ext == "ai"
            && std::fs::File::open(p)
                .ok()
                .and_then(|mut f| {
                    let mut h = [0u8; 5];
                    f.read_exact(&mut h).ok().map(|_| &h == b"%PDF-")
                })
                .unwrap_or(false);
        let is_pdf = ext == "pdf" || mime_type == "application/pdf" || is_ai_pdf;
        let (is_image, is_video, is_audio) = resolve_media_routing(&detected, &ext);
        let is_office = matches!(ext.as_str(), "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "odt" | "ods" | "odp" | "numbers" | "rtf" | "epub" | "fb2" | "mobi");
        let is_unknown_raw = !is_image && !is_audio && !is_video && !is_pdf && !is_office;
        let is_text_or_code = is_plain_text_or_code_ext(&ext) || mime_type.starts_with("text/") || mime_type.contains("json") || mime_type.contains("xml") || is_unknown_raw;

        // 3.5 Tier 0 专业设计/CAD/图表/3D/字体元数据与结构化正文提取
        let mut handled_by_design_tier0 = false;
        if let Ok(Some(t0)) = design_tier0::extract_tier0_text_and_meta(p, &ext) {
            if !t0.markdown_content.is_empty() {
                result.markdown_content = t0.markdown_content;
            }
            if let Some(dm) = t0.design_meta {
                if let Ok(val) = serde_json::to_value(dm) {
                    result.metadata["design"] = val;
                }
            }
            handled_by_design_tier0 = true;
        }

        // 4. 根据分析模式 (analysis_mode) 执行文本内容提取
        let mode = config.analysis_mode.to_lowercase();
        let should_extract_content = !handled_by_design_tier0
            && match mode.as_str() {
                "simple" => is_text_or_code,
                "document" | "full" | _ => is_text_or_code || is_pdf || is_office,
            };

        let mut doc_duration_ms: Option<u64> = None;
        let mut text_duration_ms: Option<u64> = None;
        let mut ocr_duration_ms: Option<u64> = None;

        if should_extract_content {
            let max_bytes = config.max_content_bytes();

            if is_pdf || is_office {
                let t_doc_start = std::time::Instant::now();
                if let Ok((doc_text, doc_meta, doc_ocr_ms)) = extract_pdf_content_and_meta(p, max_bytes, config) {
                    result.markdown_content = doc_text;
                    result.metadata["document"] = doc_meta;
                    if let Some(ocr_ms) = doc_ocr_ms {
                        ocr_duration_ms = Some(ocr_ms);
                    }
                }
                let total_doc_ms = t_doc_start.elapsed().as_millis() as u64;
                let ocr_ms = ocr_duration_ms.unwrap_or(0);
                // 将纯文本解析与 OCR 耗时剥离
                doc_duration_ms = Some(total_doc_ms.saturating_sub(ocr_ms));
            } else if is_text_or_code {
                let t_text_start = std::time::Instant::now();
                if let Ok(content) = extract_plain_text(p, max_bytes) {
                    if ext == "csv" || ext == "tsv" {
                        let delim = if ext == "tsv" { '\t' } else { ',' };
                        result.metadata["spreadsheet"] = parse_delimited_table_structure(&content, delim);
                    }
                    result.markdown_content = content;
                }
                text_duration_ms = Some(t_text_start.elapsed().as_millis() as u64);
            }
        }

        // 4.5 Excel 全工作簿结构保真提取（Ticket 01：脱离 30KB 正文截断，独立提取全工作簿表名、合并大标题与真实表头）
        if matches!(ext.as_str(), "xlsx" | "xlsm") {
            if let Ok(wb_meta) = extract_xlsx_workbook_structure(p) {
                result.metadata["spreadsheet"] = wb_meta;
            }
        }

        // 5. 补充文档精细元数据 (document) 与 文本统计 (text_stats)
        if is_pdf || is_office {
            let mut doc_meta = result.metadata.get("document").and_then(|v| v.as_object()).cloned().unwrap_or_default();
            if !doc_meta.contains_key("extractor") {
                doc_meta.insert("extractor".into(), "anydoc".into());
            }

            if let Some(val) = exiftool_map.get("Title") { doc_meta.insert("title".into(), val.clone()); }
            if let Some((clean_author, authors_list)) = extract_and_clean_authors(&[
                exiftool_map.get("Author"),
                exiftool_map.get("Creator"),
                exiftool_map.get("Artist"),
                exiftool_map.get("By-line"),
            ]) {
                doc_meta.insert("author".into(), clean_author.into());
                doc_meta.insert("authors".into(), serde_json::Value::Array(authors_list.iter().map(|a| serde_json::Value::String(a.clone())).collect()));
                result.metadata["authors"] = serde_json::Value::Array(authors_list.into_iter().map(serde_json::Value::String).collect());
            }
            if let Some(val) = exiftool_map.get("Subject") { doc_meta.insert("subject".into(), val.clone()); }
            if let Some(val) = exiftool_map.get("Keywords") { doc_meta.insert("keywords".into(), val.clone()); }
            if let Some(val) = exiftool_map.get("Creator") { doc_meta.insert("creator".into(), val.clone()); }
            if let Some(val) = exiftool_map.get("Producer") { doc_meta.insert("producer".into(), val.clone()); }
            if let Some(val) = exiftool_map.get("PageCount") {
                if let Ok(n) = val.as_str().unwrap_or("").parse::<u64>() {
                    doc_meta.insert("page_count".into(), n.into());
                } else {
                    doc_meta.insert("page_count".into(), val.clone());
                }
            }
            if let Some(val) = exiftool_map.get("WordCount") {
                if let Ok(n) = val.as_str().unwrap_or("").parse::<u64>() {
                    doc_meta.insert("word_count".into(), n.into());
                }
            }
            if let Some(val) = exiftool_map.get("CreateDate") { doc_meta.insert("creation_date".into(), val.clone()); }
            if let Some(val) = exiftool_map.get("ModifyDate") { doc_meta.insert("modify_date".into(), val.clone()); }

            result.metadata["document"] = serde_json::Value::Object(doc_meta);
        }

        // 5. 补充文档精细元数据 (document) 与 文本统计 (text_stats)
        // 如果提取到了文本内容，写入标准的 text_stats（字符数、行数、词数、编码统计）
        if !result.markdown_content.is_empty() {
            let lines = result.markdown_content.lines().count();
            let words = result.markdown_content.split_whitespace().count();
            let chars = result.markdown_content.chars().count();
            let mut text_stats = serde_json::Map::new();
            text_stats.insert("encoding".into(), "UTF-8".into());
            text_stats.insert("line_count".into(), lines.into());
            text_stats.insert("word_count".into(), words.into());
            text_stats.insert("char_count".into(), chars.into());
            result.metadata["text_stats"] = serde_json::Value::Object(text_stats);
        }

        // 6. 提取图像 EXIF 、尺寸与 pHash 及 PP-OCRv6 文字识别
        if is_image {
            result.phash = OmniExtractionResult::compute_phash(p);

            let mut img_meta = serde_json::Map::new();
            if let Ok((width, height)) = image::image_dimensions(p) {
                img_meta.insert("width".into(), width.into());
                img_meta.insert("height".into(), height.into());
                img_meta.insert("resolution".into(), format!("{}x{}", width, height).into());
            } else if let (Some(w), Some(h)) = (exiftool_map.get("ImageWidth"), exiftool_map.get("ImageHeight")) {
                img_meta.insert("width".into(), w.clone());
                img_meta.insert("height".into(), h.clone());
                img_meta.insert("resolution".into(), format!("{}x{}", w.as_str().unwrap_or(""), h.as_str().unwrap_or("")).into());
            }

            let mut camera_exif = serde_json::Map::new();
            if let Ok(file) = File::open(p) {
                let mut buf_reader = std::io::BufReader::new(file);
                if let Ok(exif_reader) = exif::Reader::new().read_from_container(&mut buf_reader) {
                    for field in exif_reader.fields() {
                        let tag_name = field.tag.to_string();
                        let val_str = field.display_value().with_unit(&exif_reader).to_string();
                        camera_exif.insert(tag_name, val_str.into());
                    }
                }
            }

            if camera_exif.is_empty() && !exiftool_map.is_empty() {
                for (k, v) in &exiftool_map {
                    camera_exif.insert(k.clone(), v.clone());
                }
            }

            if !camera_exif.is_empty() {
                img_meta.insert("exif".into(), serde_json::Value::Object(camera_exif));
            }
            result.metadata["image"] = serde_json::Value::Object(img_meta);

            // 图片 OCR 必须在任何模型初始化（fast_detect_has_text / get_or_init）之前短路：
            // 关闭时零 OCR 调用、零 Session 加载，杜绝多工作区串扰与冷启动抖动。
            if config.enable_image_ocr {
                let t_ocr_start = std::time::Instant::now();
                if let Ok(ocr_text) = OmniVisionEngine::recognize_ocr_text_with_size(p, &config.ocr_model_size) {
                    if !ocr_text.trim().is_empty() {
                        result.markdown_content = ocr_text;
                    }
                }
                ocr_duration_ms = Some(t_ocr_start.elapsed().as_millis() as u64);
            }

            // AIGC Prompt 专有通道：从 ExifTool 元数据提取正向提示词，落盘至 metadata["prompt"]
            // 严禁混入 effective_text / markdown_content（会污染有字图物理事实与全文检索）
            let raw_prompt = exiftool_map
                .get("Parameters")
                .or_else(|| exiftool_map.get("parameters"))
                .or_else(|| exiftool_map.get("Prompt"))
                .or_else(|| exiftool_map.get("prompt"))
                .or_else(|| exiftool_map.get("UserComment").filter(|v| v.as_str().map_or(false, is_valid_text_comment)))
                .or_else(|| exiftool_map.get("user_comment").filter(|v| v.as_str().map_or(false, is_valid_text_comment)))
                .or_else(|| exiftool_map.get("Comment").filter(|v| v.as_str().map_or(false, is_valid_text_comment)))
                .or_else(|| exiftool_map.get("comment").filter(|v| v.as_str().map_or(false, is_valid_text_comment)))
                .and_then(|v| v.as_str());
            if let Some(raw) = raw_prompt {
                let clean = extract_clean_prompt(raw, p);
                if !clean.is_empty() {
                    result.metadata["prompt"] = serde_json::Value::String(clean);
                } else {
                    tracing::warn!(
                        "AIGC Prompt extracted but all-negative or unsupported format, discarding: {}",
                        p.display()
                    );
                }
            }
        }

        // 7. 提取音频 Tag 与精细属性 (audio)
        if is_audio {
            let mut audio_meta = serde_json::Map::new();
            if let Ok(tagged_file) = lofty::probe::Probe::open(p).and_then(|pr| pr.read()) {
                if let Some(tag) = tagged_file.primary_tag() {
                    use lofty::tag::Accessor;
                    if let Some(title) = tag.title() { audio_meta.insert("title".into(), title.to_string().into()); }
                    if let Some(artist) = tag.artist() { audio_meta.insert("artist".into(), artist.to_string().into()); }
                    if let Some(album) = tag.album() { audio_meta.insert("album".into(), album.to_string().into()); }
                    if let Some(genre) = tag.genre() { audio_meta.insert("genre".into(), genre.to_string().into()); }
                    if let Some(track) = tag.track() { audio_meta.insert("track".into(), track.into()); }
                    if let Some(year) = tag.year() { audio_meta.insert("year".into(), year.into()); }

                    // 从 lofty Tag 读取内嵌歌词 (ItemKey::Lyrics)
                    if let Some(lyrics_item) = tag.get(&lofty::tag::ItemKey::Lyrics) {
                        if let Some(text) = lyrics_item.value().text() {
                            let clean_lyrics = extract_pure_lyrics(text);
                            if !clean_lyrics.is_empty() {
                                audio_meta.insert("lrc".into(), clean_lyrics.into());
                            }
                        }
                    }
                }
                let properties = tagged_file.properties();
                let secs = properties.duration().as_secs();
                audio_meta.insert("duration_seconds".into(), secs.into());
                audio_meta.insert("duration_formatted".into(), format!("{:02}:{:02}", secs / 60, secs % 60).into());
                audio_meta.insert("bitrate".into(), properties.audio_bitrate().unwrap_or(0).into());
                if let Some(sr) = properties.sample_rate() { audio_meta.insert("sample_rate".into(), sr.into()); }
                if let Some(ch) = properties.channels() { audio_meta.insert("channels".into(), ch.into()); }
            }
            if let Some(val) = exiftool_map.get("Title") { audio_meta.entry("title".to_string()).or_insert(val.clone()); }
            if let Some(val) = exiftool_map.get("Artist") { audio_meta.entry("artist".to_string()).or_insert(val.clone()); }
            if let Some(val) = exiftool_map.get("Album") { audio_meta.entry("album".to_string()).or_insert(val.clone()); }

            // ExifTool 兜底提取歌词
            if !audio_meta.contains_key("lrc") {
                let exif_lrc = exiftool_map
                    .get("Lyrics")
                    .or_else(|| exiftool_map.get("UnsynchronizedLyrics"))
                    .or_else(|| exiftool_map.get("SynchronizedLyrics"))
                    .and_then(|v| v.as_str());
                if let Some(raw_lrc) = exif_lrc {
                    let clean = extract_pure_lyrics(raw_lrc);
                    if !clean.is_empty() {
                        audio_meta.insert("lrc".into(), clean.into());
                    }
                }
            }

            // 音频艺术家清洗与多作者拆分
            let artist_val = audio_meta.get("artist").and_then(|v| v.as_str()).map(String::from);
            if let Some(artist_str) = artist_val {
                let (clean_artist, artists_list) = clean_and_split_authors(&artist_str);
                if !artists_list.is_empty() {
                    audio_meta.insert("artist".into(), clean_artist.into());
                    audio_meta.insert("artists".into(), serde_json::Value::Array(artists_list.iter().map(|a| serde_json::Value::String(a.clone())).collect()));
                    if result.metadata.get("authors").is_none() {
                        result.metadata["authors"] = serde_json::Value::Array(artists_list.into_iter().map(serde_json::Value::String).collect());
                    }
                }
            }

            // 若提取到有效歌词，同时挂载到 result.metadata["lrc"]，供顶层和感知层直接获取
            if let Some(lrc_val) = audio_meta.get("lrc") {
                result.metadata["lrc"] = lrc_val.clone();
            }

            result.metadata["audio"] = serde_json::Value::Object(audio_meta);
        }

        // 8. 提取视频精细属性 (video)
        if is_video {
            let mut video_meta = serde_json::Map::new();
            if let Ok(tagged_file) = lofty::probe::Probe::open(p).and_then(|pr| pr.read()) {
                let properties = tagged_file.properties();
                let secs = properties.duration().as_secs();
                video_meta.insert("duration_seconds".into(), secs.into());
                video_meta.insert("duration_formatted".into(), format!("{:02}:{:02}:{:02}", secs / 3600, (secs % 3600) / 60, secs % 60).into());
            }
            if let Some(val) = exiftool_map.get("CompressorName").or_else(|| exiftool_map.get("VideoCodec")) {
                video_meta.insert("codec".into(), val.clone());
            }
            if let (Some(w), Some(h)) = (exiftool_map.get("ImageWidth"), exiftool_map.get("ImageHeight")) {
                video_meta.insert("width".into(), w.clone());
                video_meta.insert("height".into(), h.clone());
                video_meta.insert("resolution".into(), format!("{} x {} px", w.as_str().unwrap_or(""), h.as_str().unwrap_or("")).into());
            }
            if let Some(val) = exiftool_map.get("VideoFrameRate").or_else(|| exiftool_map.get("FrameRate")) {
                video_meta.insert("frame_rate".into(), val.clone());
            }
            result.metadata["video"] = serde_json::Value::Object(video_meta);
        }



        // 10. 提取 PE 可执行程序属性 (executable / exe)
        let is_exe = matches!(ext.as_str(), "exe" | "dll" | "sys" | "so" | "dylib")
            || mime_type.contains("x-msdownload")
            || mime_type.contains("x-executable")
            || mime_type.contains("application/vnd.microsoft.portable-executable")
            || (mime_type.contains("application/octet-stream") && matches!(ext.as_str(), "exe" | "dll" | "sys"));

        if is_exe || exiftool_map.contains_key("CompanyName") || exiftool_map.contains_key("FileDescription") {
            let mut exe_meta = serde_json::Map::new();
            if let Some(val) = exiftool_map.get("FileDescription").or_else(|| exiftool_map.get("Description")) {
                exe_meta.insert("file_description".into(), val.clone());
            }
            if let Some(val) = exiftool_map.get("CompanyName").or_else(|| exiftool_map.get("Company")) {
                exe_meta.insert("company_name".into(), val.clone());
            }
            if let Some(val) = exiftool_map.get("ProductName").or_else(|| exiftool_map.get("Product")) {
                exe_meta.insert("product_name".into(), val.clone());
            }
            if let Some(val) = exiftool_map.get("FileVersion") {
                exe_meta.insert("file_version".into(), val.clone());
            }
            if let Some(val) = exiftool_map.get("ProductVersion") {
                exe_meta.insert("product_version".into(), val.clone());
            }
            if let Some(val) = exiftool_map.get("LegalCopyright").or_else(|| exiftool_map.get("Copyright")) {
                exe_meta.insert("legal_copyright".into(), val.clone());
            }
            if let Some(val) = exiftool_map.get("OriginalFileName") {
                exe_meta.insert("original_file_name".into(), val.clone());
            }
            if let Some(val) = exiftool_map.get("InternalName") {
                exe_meta.insert("internal_name".into(), val.clone());
            }
            if let Some(val) = exiftool_map.get("PEType").or_else(|| exiftool_map.get("MachineType")) {
                exe_meta.insert("pe_type".into(), val.clone());
            }
            if let Some(val) = exiftool_map.get("Subsystem") {
                exe_meta.insert("subsystem".into(), val.clone());
            }

            if !exe_meta.is_empty() {
                result.metadata["executable"] = serde_json::Value::Object(exe_meta);
            }
        }

        // 11. 提取 压缩包/磁盘镜像 属性 (archive)
        let is_archive = matches!(ext.as_str(), "7z" | "7zip" | "zip" | "rar" | "tar" | "gz" | "gzip" | "bz2" | "xz" | "tgz" | "tbz2" | "iso" | "dmg" | "deb" | "rpm" | "jar" | "war" | "ear" | "pkg" | "xar" | "cbr" | "cbz" | "vhd" | "vhdx" | "vmdk" | "img" | "qcow2" | "vdi" | "ova");
        if is_archive || exiftool_map.contains_key("ZipFileName") || exiftool_map.contains_key("ZipUncompressedSize") {
            let mut archive_meta = serde_json::Map::new();
            if let Some(val) = exiftool_map.get("ZipFileName").or_else(|| exiftool_map.get("ArchiveFormat")).or_else(|| exiftool_map.get("FileType")) {
                archive_meta.insert("format".into(), val.clone());
            }
            if let Some(val) = exiftool_map.get("ZipUncompressedSize").or_else(|| exiftool_map.get("UncompressedSize")) {
                archive_meta.insert("uncompressed_size".into(), val.clone());
            }
            if let Some(val) = exiftool_map.get("ZipFileCount").or_else(|| exiftool_map.get("FileCount")) {
                archive_meta.insert("file_count".into(), val.clone());
            }
            if !archive_meta.is_empty() {
                result.metadata["archive"] = serde_json::Value::Object(archive_meta);
            }
        }

        // 12. 提取 数据库 文件属性 (database)
        let is_database = matches!(ext.as_str(), "db" | "db3" | "sqlite" | "sqlite3" | "sqlitedb" | "mdb" | "accdb" | "fdb" | "dbf");
        if is_database {
            let mut db_meta = serde_json::Map::new();
            if let Some(val) = exiftool_map.get("FileType") {
                db_meta.insert("engine".into(), val.clone());
            } else {
                db_meta.insert("engine".into(), ext.to_uppercase().into());
            }
            db_meta.insert("file_size".into(), file_size.into());
            result.metadata["database"] = serde_json::Value::Object(db_meta);
        }

        // 13. 提取 AI 模型/神经网络 属性 (model)
        let is_model = matches!(ext.as_str(), "onnx" | "gguf" | "safetensors" | "pt" | "pth" | "tflite" | "h5");
        if is_model {
            let mut model_meta = serde_json::Map::new();
            if let Some(val) = exiftool_map.get("FileType") {
                model_meta.insert("model_format".into(), val.clone());
            } else {
                model_meta.insert("model_format".into(), ext.to_uppercase().into());
            }
            model_meta.insert("file_size".into(), file_size.into());
            result.metadata["model"] = serde_json::Value::Object(model_meta);
        }

        // 14. 提取 字体 文件属性 (font)
        let is_font = matches!(ext.as_str(), "ttf" | "otf" | "woff" | "woff2" | "ttc" | "eot");
        if is_font || exiftool_map.contains_key("FontName") {
            let mut font_meta = serde_json::Map::new();
            if let Some(val) = exiftool_map.get("FontName").or_else(|| exiftool_map.get("FamilyName")) {
                font_meta.insert("font_name".into(), val.clone());
            }
            if let Some(val) = exiftool_map.get("FontSubfamily") {
                font_meta.insert("subfamily".into(), val.clone());
            }
            if let Some(val) = exiftool_map.get("FontVersion") {
                font_meta.insert("version".into(), val.clone());
            }
            if !font_meta.is_empty() {
                result.metadata["font"] = serde_json::Value::Object(font_meta);
            }
        }

        // 15. 统一安全提取文件来源元数据（ADS / `.lnk` / PE `.rsrc` 一跳 / PDF / OOXML / EXIF）
        let prov = extract_file_provenance_meta(p, Some(&result.metadata));
        if let Ok(val) = serde_json::to_value(&prov) {
            result.metadata["provenance"] = val;
        }

        let text_duration = text_duration_ms.or(doc_duration_ms);
        let max_parallel_ms = magika_duration_ms
            .max(metadata_duration_ms)
            .max(text_duration.unwrap_or(0))
            .max(ocr_duration_ms.unwrap_or(0));

        result.benchmark = Some(omni_core::OmniBenchmark {
            total_ms: max_parallel_ms,
            magika_ms: Some(magika_duration_ms),
            metadata_ms: if metadata_duration_ms > 0 { Some(metadata_duration_ms) } else { None },
            text_ms: text_duration,
            document_ms: None, // 彻底废弃旧的冗余正文字段
            ocr_ms: ocr_duration_ms,
            html_ms: None,
            thumbnail_ms: None,
        });

        info!(
            "Successfully extracted file information for {} in {}ms (Max parallel: {}ms)",
            path_str,
            t_extract_start.elapsed().as_millis(),
            max_parallel_ms
        );
        Ok(result)
    }

    /// 将 OCR 文字格式化为 100% 兼容 MarkItDown 与 react-markdown 的多行 Blockquote 块
    pub fn format_markitdown_ocr_block(ocr_text: &str) -> String {
        let trimmed = ocr_text.trim();
        if trimmed.is_empty() {
            return String::new();
        }

        let block_lines: Vec<String> = trimmed
            .lines()
            .map(|l| format!("> {}", l))
            .collect();

        format!(
            "\n\n> 📷 **[Image Text / 图片内提取文字]**\n>\n{}\n\n",
            block_lines.join("\n>\n")
        )
    }

    /// 嵌入图片 OCR 文字提取与 Markdown 原始占位符原位替换
    pub fn replace_embedded_image_ocr(markdown: &str, image_ocr_map: &HashMap<String, String>) -> String {
        let mut substituted = markdown.to_string();
        for (img_name, ocr_text) in image_ocr_map {
            if ocr_text.trim().is_empty() {
                continue;
            }
            let pattern = format!("![{}]", img_name);
            let replacement = Self::format_markitdown_ocr_block(ocr_text);
            substituted = substituted.replace(&pattern, &replacement);
        }
        substituted
    }
}

/// 查找三大平台 (Windows / macOS / Linux) 原生解耦的 ExifTool 可执行文件
/// exiftool 可执行文件路径缓存（仅查找一次，避免每次提取都重复启动 Perl 进程探测）
static EXIFTOOL_EXE_CACHE: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();

/// 基于显式 `&ResourceLayout` 定位 ExifTool（随包优先于系统 PATH，阻断系统旧版劫持漏洞）
pub fn resolve_exiftool_with_layout(
    layout: Option<&omni_core::ResourceLayout>,
) -> Option<std::path::PathBuf> {
    if let Some(l) = layout {
        let bundled = l.exiftool_bin();
        if bundled.is_file() {
            return Some(bundled);
        }
    }
    if let Some(global) = omni_core::global_resource_layout() {
        let bundled = global.exiftool_bin();
        if bundled.is_file() {
            return Some(bundled);
        }
    }

    let is_win = cfg!(target_os = "windows");
    let exe_name = if is_win { "exiftool.exe" } else { "exiftool" };
    let platform_dir = match std::env::consts::OS {
        "windows" => "win32",
        "macos" => "darwin",
        "linux" => "linux",
        other => other,
    };

    // 1. 优先随包 exe 相对目录（严禁系统 PATH 劫持随包版本）
    if let Ok(exe_dir) = std::env::current_exe().map(|p| p.parent().unwrap_or(std::path::Path::new("")).to_path_buf()) {
        let mut curr: Option<&std::path::Path> = Some(exe_dir.as_path());
        for _ in 0..4 {
            let Some(dir) = curr else { break };
            let candidates = [
                dir.join(format!("resources/bin/exiftool/{}", exe_name)),
                dir.join(format!("bin/exiftool/{}", exe_name)),
                dir.join(format!("build/extraResources/bin/exiftool/{}", exe_name)),
                dir.join(format!("extraResources/bin/exiftool/{}", exe_name)),
                dir.join(format!("resources/bin/{}/{}", platform_dir, exe_name)),
                dir.join(format!("resources/bin/{}", exe_name)),
            ];
            for cand in candidates {
                if cand.is_file() {
                    return Some(cand);
                }
            }
            curr = dir.parent();
        }
    }

    // 2. 末位兜底：系统 PATH（仅当随包缺失时回退）
    if let Ok(path_env) = std::env::var("PATH") {
        let sep = if is_win { ';' } else { ':' };
        for dir in path_env.split(sep) {
            if dir.trim().is_empty() {
                continue;
            }
            let candidate = std::path::Path::new(dir).join(exe_name);
            if candidate.is_file() {
                return Some(candidate);
            }
            if is_win {
                let candidate2 = std::path::Path::new(dir).join("exiftool");
                if candidate2.is_file() {
                    return Some(candidate2);
                }
            }
        }
    }

    None
}

fn find_exiftool_executable() -> Option<std::path::PathBuf> {
    EXIFTOOL_EXE_CACHE
        .get_or_init(|| resolve_exiftool_with_layout(None))
        .clone()
}


/// 格式化 PDF 内部日期字符串 (例如: D:20250407143317+08'00' -> 2025:04:07 14:33:17+08:00)
fn format_pdf_date(raw: &str) -> String {
    let s = raw.strip_prefix("D:").unwrap_or(raw);
    if s.len() >= 14 {
        let year = &s[0..4];
        let month = &s[4..6];
        let day = &s[6..8];
        let hour = &s[8..10];
        let min = &s[10..12];
        let sec = &s[12..14];
        let rest = &s[14..];
        let tz = rest.replace('\'', ":").trim_end_matches(':').to_string();
        if !tz.is_empty() {
            format!("{}:{}:{} {}:{}:{}{}", year, month, day, hour, min, sec, tz)
        } else {
            format!("{}:{}:{} {}:{}:{}", year, month, day, hour, min, sec)
        }
    } else {
        s.to_string()
    }
}

/// Rust 原生极速解析 PDF 元数据字典 (通过 lopdf，耗时通常 < 3ms，完全免疫 ExifTool 在 AES-256 加密 PDF 上的 3.5s 解密卡顿)
fn extract_pdf_metadata_native(p: &Path) -> Option<serde_json::Map<String, serde_json::Value>> {
    let doc = lopdf::Document::load(p).ok()?;
    let mut map = serde_json::Map::new();

    map.insert("FileType".into(), "PDF".into());
    map.insert("FileTypeExtension".into(), "pdf".into());
    map.insert("MIMEType".into(), "application/pdf".into());
    map.insert("PDFVersion".into(), doc.version.clone().into());

    let page_count = doc.get_pages().len();
    if page_count > 0 {
        map.insert("PageCount".into(), (page_count as u64).into());
    }

    // 从 Trailer 查找 Info 字典
    let info_obj = if let Ok(info_ref) = doc.trailer.get(b"Info") {
        match info_ref {
            lopdf::Object::Reference(id) => doc.get_object(*id).ok(),
            lopdf::Object::Dictionary(_) => Some(info_ref),
            _ => None,
        }
    } else {
        None
    };

    if let Some(lopdf::Object::Dictionary(dict)) = info_obj {
        for (key, val) in dict.iter() {
            let key_str = String::from_utf8_lossy(key).to_string();
            let val_str = match val {
                lopdf::Object::String(bytes, _) => {
                    if bytes.starts_with(&[0xFE, 0xFF]) {
                        let u16_vec: Vec<u16> = bytes[2..]
                            .chunks_exact(2)
                            .map(|c| u16::from_be_bytes([c[0], c[1]]))
                            .collect();
                        String::from_utf16_lossy(&u16_vec)
                    } else {
                        String::from_utf8_lossy(bytes).to_string()
                    }
                }
                lopdf::Object::Name(bytes) => String::from_utf8_lossy(bytes).to_string(),
                lopdf::Object::Integer(i) => i.to_string(),
                lopdf::Object::Real(f) => f.to_string(),
                lopdf::Object::Boolean(b) => b.to_string(),
                _ => continue,
            };

            let trimmed = val_str.trim();
            if trimmed.is_empty() {
                continue;
            }

            let formatted_val = if (key_str == "CreationDate" || key_str == "ModDate") && trimmed.starts_with("D:") {
                format_pdf_date(trimmed)
            } else {
                trimmed.to_string()
            };

            let std_key = match key_str.as_str() {
                "CreationDate" => "CreateDate",
                "ModDate" => "ModifyDate",
                other => other,
            };

            map.insert(std_key.to_string(), formatted_val.into());
        }
    }

    if map.len() >= 3 {
        Some(map)
    } else {
        None
    }
}

#[cfg(windows)]
struct JobHandle(windows_sys::Win32::Foundation::HANDLE);

#[cfg(windows)]
unsafe impl Send for JobHandle {}
#[cfg(windows)]
unsafe impl Sync for JobHandle {}

#[cfg(windows)]
impl Drop for JobHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(self.0);
            }
        }
    }
}

#[cfg(windows)]
fn bind_to_kill_on_close_job(child: &std::process::Child) -> Option<JobHandle> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, SetInformationJobObject,
        JobObjectExtendedLimitInformation, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };

    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            tracing::warn!("[ExifToolDaemon] 无法创建 Windows Job Object");
            return None;
        }

        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

        let set_res = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const std::ffi::c_void,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        );

        if set_res == 0 {
            tracing::warn!("[ExifToolDaemon] 设置 Windows Job Object 限制信息失败");
            CloseHandle(job);
            return None;
        }

        let child_handle = child.as_raw_handle() as HANDLE;
        let assign_res = AssignProcessToJobObject(job, child_handle);
        if assign_res == 0 {
            tracing::warn!("[ExifToolDaemon] 将 ExifTool 进程分配到 Windows Job Object 失败");
            CloseHandle(job);
            return None;
        }

        tracing::info!("[ExifToolDaemon] ExifTool 守护进程已成功关联 Windows Job Object (JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE)");
        Some(JobHandle(job))
    }
}

/// ExifTool -stay_open 守护进程句柄（常驻池 worker，支持空闲 60s 自退、有界超时与安全规范路径）
struct ExifToolDaemon {
    child: std::process::Child,
    stdin: std::process::ChildStdin,
    stdout_rx: std::sync::mpsc::Receiver<Option<String>>,
    last_used: std::time::Instant,
    #[cfg(windows)]
    _job: Option<JobHandle>,
}

enum ExifToolQueryOutcome {
    Ok(serde_json::Map<String, serde_json::Value>),
    Empty,
    Timeout,
    Broken,
}

const EXIFTOOL_POOL_MAX_WORKERS: usize = 2;
const EXIFTOOL_IDLE_RETIRE_SECS: u64 = 60;
const EXIFTOOL_QUERY_TIMEOUT_SECS: u64 = 15;

/// 将 canonical 绝对路径规范化为 ExifTool -stay_open 可安全读取的路径：
/// 1. 强制绝对路径，拒绝 NUL/换行符与 `-` 开头（防止参数注入，替代会在 -stay_open 中吞掉 `-execute` 导致死锁的 `--`）；
/// 2. Windows 下剥离 `std::fs::canonicalize` 附加的 `\\?\` 扩展前缀（否则 Perl/ExifTool 会报 `File not found - //?/...`）。
fn normalize_exiftool_path(canonical_path: &std::path::Path) -> Option<String> {
    if !canonical_path.is_absolute() {
        return None;
    }
    let raw = canonical_path.to_str()?;
    if raw.is_empty() || raw.contains('\0') || raw.contains('\n') || raw.contains('\r') {
        return None;
    }
    let clean = if cfg!(windows) {
        if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
            format!(r"\\{}", unc)
        } else {
            raw.strip_prefix(r"\\?\").unwrap_or(raw).to_string()
        }
    } else {
        raw.to_string()
    };
    if clean.is_empty() || clean.starts_with('-') {
        return None;
    }
    Some(clean)
}

/// 构造 ExifTool `-stay_open True -@ -` 协议请求块（严禁插入 `--`，否则 `-execute` 会被当作文件名导致永久阻塞）
fn build_exiftool_stay_open_command(clean_path: &str) -> String {
    format!(
        "-json\n-fast2\n-charset\nfilename=utf8\n{}\n-execute\n",
        clean_path
    )
}

impl ExifToolDaemon {
    fn spawn(exe: &std::path::Path) -> Option<Self> {
        use std::io::BufRead;
        use std::process::{Command, Stdio};
        let mut cmd = Command::new(exe);
        if let Some(parent) = exe.parent() {
            cmd.current_dir(parent);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
        }
        cmd.args(["-stay_open", "True", "-@", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());

        let mut child = cmd.spawn().ok()?;
        #[cfg(windows)]
        let _job = bind_to_kill_on_close_job(&child);
        let stdin = child.stdin.take()?;
        let stdout = child.stdout.take()?;

        let (tx, stdout_rx) = std::sync::mpsc::channel::<Option<String>>();
        let _ = std::thread::Builder::new()
            .name("exiftool-stdout".to_string())
            .spawn(move || {
                let mut reader = std::io::BufReader::new(stdout);
                loop {
                    let mut line = String::new();
                    match reader.read_line(&mut line) {
                        Ok(0) => {
                            let _ = tx.send(None);
                            break;
                        }
                        Ok(_) => {
                            if tx.send(Some(line)).is_err() {
                                break;
                            }
                        }
                        Err(_) => {
                            let _ = tx.send(None);
                            break;
                        }
                    }
                }
            });

        Some(ExifToolDaemon {
            child,
            stdin,
            stdout_rx,
            last_used: std::time::Instant::now(),
            #[cfg(windows)]
            _job,
        })
    }

    fn is_idle_expired(&self) -> bool {
        self.last_used.elapsed() >= std::time::Duration::from_secs(EXIFTOOL_IDLE_RETIRE_SECS)
    }

    fn query(&mut self, canonical_path: &std::path::Path) -> ExifToolQueryOutcome {
        use std::io::Write;

        let clean_path = match normalize_exiftool_path(canonical_path) {
            Some(p) => p,
            None => return ExifToolQueryOutcome::Empty,
        };

        let cmd = build_exiftool_stay_open_command(&clean_path);
        if self.stdin.write_all(cmd.as_bytes()).is_err() || self.stdin.flush().is_err() {
            return ExifToolQueryOutcome::Broken;
        }

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(EXIFTOOL_QUERY_TIMEOUT_SECS);
        let mut output = String::new();
        loop {
            let now = std::time::Instant::now();
            if now >= deadline {
                tracing::warn!(
                    "[ExifToolDaemon] 查询超时 ({}s)，将终止并回收子进程: {}",
                    EXIFTOOL_QUERY_TIMEOUT_SECS,
                    clean_path
                );
                return ExifToolQueryOutcome::Timeout;
            }
            let remaining = deadline.saturating_duration_since(now);
            match self.stdout_rx.recv_timeout(remaining) {
                Ok(Some(line)) => {
                    if line.trim() == "{ready}" {
                        break;
                    }
                    output.push_str(&line);
                }
                Ok(None) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    return ExifToolQueryOutcome::Broken;
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    tracing::warn!(
                        "[ExifToolDaemon] 查询超时 ({}s)，将终止并回收子进程: {}",
                        EXIFTOOL_QUERY_TIMEOUT_SECS,
                        clean_path
                    );
                    return ExifToolQueryOutcome::Timeout;
                }
            }
        }

        self.last_used = std::time::Instant::now();
        let trimmed = output.trim();
        if trimmed.is_empty() {
            return ExifToolQueryOutcome::Empty;
        }

        match serde_json::from_str::<serde_json::Value>(trimmed)
            .ok()
            .and_then(|val| val.as_array()?.first()?.as_object().cloned())
        {
            Some(obj) => ExifToolQueryOutcome::Ok(obj),
            None => ExifToolQueryOutcome::Empty,
        }
    }
}

impl Drop for ExifToolDaemon {
    fn drop(&mut self) {
        use std::io::Write;
        let _ = self.stdin.write_all(b"-stay_open\nFalse\n");
        let _ = self.stdin.flush();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// 全局 ExifTool 常驻池（并发 ≤ 2，空闲 60s 自退）
static EXIFTOOL_POOL: std::sync::OnceLock<[std::sync::Mutex<Option<ExifToolDaemon>>; EXIFTOOL_POOL_MAX_WORKERS]> =
    std::sync::OnceLock::new();
static EXIFTOOL_POOL_RR: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn get_exiftool_pool() -> &'static [std::sync::Mutex<Option<ExifToolDaemon>>; EXIFTOOL_POOL_MAX_WORKERS] {
    EXIFTOOL_POOL.get_or_init(|| [std::sync::Mutex::new(None), std::sync::Mutex::new(None)])
}

/// 显式关闭 ExifTool 守护进程池（供 CLI 模式在进程退出前释放所有管道资源）
pub fn shutdown_exiftool_daemon() {
    if let Some(pool) = EXIFTOOL_POOL.get() {
        for slot in pool {
            if let Ok(mut guard) = slot.lock() {
                // Drop 内部会发送 -stay_open False、终止并 wait 回收子进程
                drop(guard.take());
            }
        }
    }
}

/// 提取全量 ExifTool 字典 (包含 Creator, Producer, CreateDate, ModifyDate, PDFVersion, PageCount 等全量 100+ 属性)
/// 对于 DICOM (`.dcm`/`.dicom`) 硬性禁用 ExifTool（Spec §2.1 / §3.1 隐私脱敏铁律）；
/// 对于 PDF 优先使用 Rust 原生 lopdf 毫秒级提取；对于其他文件使用常驻池（并发 ≤ 2，空闲 60s 自退）。
pub fn extract_full_exiftool_metadata(p: &Path) -> serde_json::Map<String, serde_json::Value> {
    let mut map = serde_json::Map::new();

    // 硬性隐私防线：DICOM 严禁调用 ExifTool
    if omni_core::is_dicom_extension(p) {
        return map;
    }

    let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
    // 优先 0：对于 PDF 文件，优先使用 Rust 原生 lopdf 提取（<3ms，彻底避免 ExifTool 在 AES 加密 PDF 上的 3.5s 卡顿）
    if ext == "pdf" {
        if let Some(pdf_map) = extract_pdf_metadata_native(p) {
            return pdf_map;
        }
    }

    let canonical_path = match std::fs::canonicalize(p) {
        Ok(c) => c,
        Err(_) => return map,
    };

    // 优先 1：调用 exiftool -stay_open 常驻池（并发 ≤ 2，空闲 60s 自退）
    if let Some(exe_path) = find_exiftool_executable() {
        let pool = get_exiftool_pool();
        let slot_idx = EXIFTOOL_POOL_RR.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % EXIFTOOL_POOL_MAX_WORKERS;

        let mut first_obj_opt = None;
        if let Ok(mut guard) = pool[slot_idx].lock() {
            if let Some(daemon) = guard.as_ref() {
                if daemon.is_idle_expired() {
                    *guard = None;
                }
            }
            if guard.is_none() {
                *guard = ExifToolDaemon::spawn(&exe_path);
            }
            if let Some(daemon) = guard.as_mut() {
                match daemon.query(&canonical_path) {
                    ExifToolQueryOutcome::Ok(obj) => {
                        first_obj_opt = Some(obj);
                    }
                    ExifToolQueryOutcome::Empty => {
                        // 子进程健康返回 {ready} 但无元数据，无需重启
                    }
                    ExifToolQueryOutcome::Timeout => {
                        // 超时说明子进程可能卡死，立即击杀回收且不再重试同一卡顿文件
                        *guard = None;
                    }
                    ExifToolQueryOutcome::Broken => {
                        // 子进程异常退出或管道断开，重启一次并重试
                        *guard = ExifToolDaemon::spawn(&exe_path);
                        if let Some(restarted) = guard.as_mut() {
                            match restarted.query(&canonical_path) {
                                ExifToolQueryOutcome::Ok(obj) => first_obj_opt = Some(obj),
                                ExifToolQueryOutcome::Timeout | ExifToolQueryOutcome::Broken => {
                                    *guard = None;
                                }
                                ExifToolQueryOutcome::Empty => {}
                            }
                        }
                    }
                }
            }
        }

        if let Some(first_obj) = first_obj_opt {
            let skip_keys = [
                "SourceFile", "ExifToolVersion", "Directory", "FilePermissions",
                "ThumbnailImage", "PreviewImage", "JpgFromRaw", "OtherImage",
                "MakerNotes", "MakerNoteSony", "MakerNoteCanon", "MakerNoteNikon",
                "SonyDateTime2", "SonyToneCurve", "PrintIM"
            ];
            for (k, v) in &first_obj {
                if skip_keys.contains(&k.as_str()) || v.is_null() {
                    continue;
                }
                // 如果是字符串，限制单字段长度：
                // - AIGC 专有字段（parameters / prompt / workflow）放宽至 64KB，支持长 SD/ComfyUI 提示词；
                // - 其余字段维持 2KB 门控，过滤 base64/二进制 hex dump 噪声。
                if let Some(s) = v.as_str() {
                    let k_lower = k.to_lowercase();
                    let is_comment_field = matches!(
                        k_lower.as_str(),
                        "usercomment" | "user_comment" | "comment" | "xpcomment"
                    );
                    if is_comment_field && !is_valid_text_comment(s) {
                        continue;
                    }
                    let is_aigc_field = matches!(
                        k_lower.as_str(),
                        "parameters" | "prompt" | "workflow" | "positive prompt" | "negative prompt" | "usercomment" | "comment"
                    );
                    let max_len = if is_aigc_field { 65536 } else { 2048 };
                    if s.len() > max_len {
                        continue;
                    }
                }
                // 如果是数组，且元素过多（超过 200 项的直方图/色彩空间表），跳过以减小传输开销
                if let Some(arr) = v.as_array() {
                    if arr.len() > 200 {
                        continue;
                    }
                }
                map.insert(k.clone(), v.clone());
            }
        }
    }

    // 备选 2：如果 exiftool 未找到或不可用，降级使用 exiftool-rs
    if map.is_empty() {
        if let Ok(exif_result) = exiftool_rs::image_info(p) {
            for (k, v) in exif_result {
                map.insert(k, v.to_string().into());
            }
        }
    }

    map
}



/// 智能解析纯文本/代码文件（自动检测 UTF-8 / GBK / UTF-16 编码，并检测二进制 NUL 字符防乱码）
fn extract_plain_text(path: &Path, max_bytes: usize) -> Result<String> {
    let mut file = File::open(path)?;
    let mut buffer = Vec::new();
    file.read_to_end(&mut buffer)?;

    if buffer.is_empty() {
        return Ok(String::new());
    }

    // 1. 检查 UTF-8 / UTF-16 BOM 头
    if buffer.len() >= 3 && buffer[0] == 0xEF && buffer[1] == 0xBB && buffer[2] == 0xBF {
        let (utf8_decoded, _, _) = UTF_8.decode(&buffer[3..]);
        return Ok(truncate_string(&utf8_decoded, max_bytes));
    }
    if buffer.len() >= 2 {
        if buffer[0] == 0xFF && buffer[1] == 0xFE {
            let (utf16_decoded, _, _) = UTF_16LE.decode(&buffer[2..]);
            return Ok(truncate_string(&utf16_decoded, max_bytes));
        } else if buffer[0] == 0xFE && buffer[1] == 0xFF {
            let (utf16_decoded, _, _) = encoding_rs::UTF_16BE.decode(&buffer[2..]);
            return Ok(truncate_string(&utf16_decoded, max_bytes));
        }
    }

    // 2. 检查前 1000 字节是否存在 \x00 NUL 字符（排除 UTF-16 BOM 后若有密集 NUL 说明是二进制流）
    if buffer.iter().take(1000).any(|&b| b == 0) {
        // 如果奇偶位存在大量 0x00，且符合 UTF-16LE 无 BOM 结构
        let sample = &buffer[..buffer.len().min(1000)];
        let nul_odd = sample.iter().enumerate().filter(|(i, &b)| i % 2 == 1 && b == 0).count();
        let nul_even = sample.iter().enumerate().filter(|(i, &b)| i % 2 == 0 && b == 0).count();
        if (nul_odd > sample.len() / 4 && nul_even == 0) || (nul_even > sample.len() / 4 && nul_odd == 0) {
            let (utf16_decoded, _, utf16_errors) = UTF_16LE.decode(&buffer);
            if !utf16_errors {
                return Ok(truncate_string(&utf16_decoded, max_bytes));
            }
        }
        // 二进制文件检测到 NUL 字节，文本内容跳过并保持为空，严禁填入调试占位符导致文本分析提取垃圾标签与伪智能命名
        return Ok(String::new());
    }

    // 3. 严格验证是否为标准 UTF-8（中文及现代文本事实标准，不允许任何解码错误）
    if let Ok(utf8_str) = std::str::from_utf8(&buffer) {
        return Ok(truncate_string(utf8_str, max_bytes));
    }

    // 4. 尝试 GBK 编码解码（常见于 Windows 中文记事本 ANSI 格式）
    let (gbk_decoded, _, gbk_errors) = GBK.decode(&buffer);
    if !gbk_errors {
        return Ok(truncate_string(&gbk_decoded, max_bytes));
    }

    // 5. 降级：选择 UTF-8 lossy 与 GBK lossy 中错误替换符最少的解码结果
    let (utf8_lossy, _, _) = UTF_8.decode(&buffer);
    let utf8_rep_count = utf8_lossy.chars().filter(|&c| c == '\u{FFFD}').count();
    let gbk_rep_count = gbk_decoded.chars().filter(|&c| c == '\u{FFFD}').count();

    if gbk_rep_count < utf8_rep_count {
        Ok(truncate_string(&gbk_decoded, max_bytes))
    } else {
        Ok(truncate_string(&utf8_lossy, max_bytes))
    }
}


/// `extract_pages` 预切片产生的临时 PDF 文件的 RAII 守卫：任何早退路径都会清理临时文件，
/// 避免"PDF 分页只提取前 N 页"特性在系统临时目录持续堆积垃圾。
struct TempPdfSlice(Option<std::path::PathBuf>);

impl Drop for TempPdfSlice {
    fn drop(&mut self) {
        if let Some(ref p) = self.0 {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// 借助 `omni-extract/Cargo.toml` 既有 `lopdf` 依赖把 PDF 预切片为"仅前 N 页"的临时文件。
/// `pages <= 0`（含前端 `-1` 表不限）返回 `None` 走全本；仅在 `pages > 0` 且确实存在更多页时切片。
/// 任何失败显式 `warn` 上报后回退全本，绝不静默吞异常。
fn slice_pdf_first_n_pages(path: &Path, pages: i32) -> Option<std::path::PathBuf> {
    if pages <= 0 {
        return None;
    }
    let mut doc = match lopdf::Document::load(path) {
        Ok(d) => d,
        Err(e) => {
            warn!("PDF 分页预切片加载失败，回退全本: {}", e);
            return None;
        }
    };
    let page_numbers: Vec<u32> = doc.get_pages().into_keys().collect();
    let keep = pages as usize;
    if page_numbers.len() <= keep {
        return None;
    }
    let to_delete: Vec<u32> = page_numbers.into_iter().skip(keep).collect();
    doc.delete_pages(&to_delete);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut tmp = std::env::temp_dir();
    tmp.push(format!(
        "ff_pdf_slice_{}_{}_{}.pdf",
        std::process::id(),
        nanos,
        keep
    ));
    if let Err(e) = doc.save(&tmp) {
        warn!("PDF 分页预切片落盘失败，回退全本: {}", e);
        return None;
    }
    Some(tmp)
}

/// 原生文档提纯解析器 (支持 PDF/DOC/DOCX/EPUB/PPT/PPTX/HTML/XLS/XLSX 等格式毫秒级解析并输出 Markdown，对于 DOCX/PDF 优先提取原生文本层，并在文本层不足且开启 OCR 时分页/分图 OCR 且动态按上限提前终止)
fn extract_pdf_content_and_meta(path: &Path, max_bytes: usize, config: &OmniConfig) -> Result<(String, serde_json::Value, Option<u64>)> {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();

    // 1. 对于 DOCX 文档：
    if ext == "docx" {
        // 1.1 若开启了文档 OCR (max_document_ocr_items != 0)
        if config.max_document_ocr_items != 0 {
            // 先检查 anydoc 提取的原生文本层大小
            if let Ok(raw_markdown) = anydoc::to_markdown(path) {
                let raw_len = raw_markdown.trim().len();
                // 如果原生文本层已经满足或超过 max_bytes 限制 (max_bytes > 0)，则无需进行昂贵的图片 OCR 扫描，节约性能
                if max_bytes > 0 && raw_len >= max_bytes {
                    tracing::info!(
                        "DOCX 原生文本层 ({} 字节) 已达到内容上限 ({} 字节)，跳过嵌入图片 OCR 识别",
                        raw_len,
                        max_bytes
                    );
                    let truncated_content = truncate_string(&raw_markdown, max_bytes);
                    let meta = serde_json::json!({
                        "extractor": "anydoc",
                        "ocr_skipped_due_to_content_limit": true
                    });
                    return Ok((truncated_content, meta, None));
                }
            }

            // 原生文本层未超限，进行嵌入图片 OCR 提纯与原位融合
            let t_docx_ocr_start = std::time::Instant::now();
            if let Ok((docx_text, docx_meta)) = extract_docx_with_embedded_image_ocr(path, max_bytes, config) {
                let docx_ocr_ms = t_docx_ocr_start.elapsed().as_millis() as u64;
                if !docx_text.trim().is_empty() {
                    return Ok((docx_text, docx_meta, Some(docx_ocr_ms)));
                }
            }
        }

        // 1.2 未开启 OCR，或 OCR 融合未提取到内容：优先使用 anydoc 极速提取原生 Markdown
        if let Ok(raw_markdown) = anydoc::to_markdown(path) {
            if !raw_markdown.trim().is_empty() {
                let truncated_content = truncate_string(&raw_markdown, max_bytes);
                let meta = serde_json::json!({
                    "extractor": "anydoc",
                });
                return Ok((truncated_content, meta, None));
            }
        }

        // 1.3 若 anydoc 解析为空或异常，兜底直接解析 word/document.xml 原生段落流
        if let Ok((docx_text, docx_meta)) = extract_docx_xml_fallback(path, max_bytes) {
            if !docx_text.trim().is_empty() {
                return Ok((docx_text, docx_meta, None));
            }
        }
    }

    // 2. 对于 PDF 文档：先用 pdf-inspector 检查类型，再决定是否需要 anydoc 解析
    if ext == "pdf" {
        let mut base_text = String::new();
        // 逐请求 extract_pages 预切片：解析/探活/OCR 统一消费切片后的文件，RAII 自动清理临时件
        let page_slice = TempPdfSlice(slice_pdf_first_n_pages(path, config.extract_pages));
        let parse_path = page_slice.0.as_deref().unwrap_or(path);
        let pdf_type_res = pdf_inspector::detect_pdf_type(parse_path).ok();
        let is_text_pdf = matches!(pdf_type_res.as_ref().map(|r| r.pdf_type), Some(pdf_inspector::PdfType::TextBased));
        let is_scanned = matches!(pdf_type_res.as_ref().map(|r| r.pdf_type), Some(pdf_inspector::PdfType::Scanned));

        // 若是纯图片扫描件且未开启文档 OCR，无需 anydoc 解析，直接返回空
        if is_scanned && config.max_document_ocr_items == 0 {
            let meta = serde_json::json!({
                "extractor": "pdf-inspector",
                "is_text_pdf": false,
                "pdf_type": pdf_type_res.as_ref().map(|r| format!("{:?}", r.pdf_type)),
                "no_text_layer": true,
            });
            return Ok((String::new(), meta, None));
        }

        // 非纯扫描件，或开启了 OCR：尝试提取 anydoc 基础 Markdown 文本层（仅前 N 页）
        if let Ok(markdown) = anydoc::to_markdown(parse_path) {
            base_text = markdown;
        }
        let raw_len = base_text.trim().len();

        // 判定条件：如果是文本型 PDF 且提取到了有效文本层（或文本层已达上限），直接输出并标记跳过 OCR
        if (is_text_pdf && raw_len > 0) || (max_bytes > 0 && raw_len >= max_bytes) {
            tracing::info!(
                "PDF 为原生文本类型 (is_text_pdf={}, 提取文本 {} 字节)，跳过后续分页 OCR 识别",
                is_text_pdf,
                raw_len
            );
            let truncated_content = truncate_string(&base_text, max_bytes);
            let meta = serde_json::json!({
                "extractor": "anydoc+pdf-inspector",
                "is_text_pdf": is_text_pdf,
                "pdf_type": pdf_type_res.as_ref().map(|r| format!("{:?}", r.pdf_type)),
                "ocr_skipped": true,
                "ocr_skipped_reason": if is_text_pdf { "native_text_pdf" } else { "content_limit_reached" }
            });
            return Ok((truncated_content, meta, None));
        }

        // 严格遵循用户文档 OCR 配置：仅当用户开启了文档 OCR (max_document_ocr_items != 0) 且文本层不足时才执行 OCR 扫描；
        // 若用户未开启文档 OCR (max_document_ocr_items == 0)，即使无文本层也绝不强行 OCR。
        let max_ocr_pages = config.max_document_ocr_items;

        if max_ocr_pages != 0 {
            let max_limit_bytes = if max_bytes > 0 { max_bytes } else { usize::MAX };
            let page_limit = if max_ocr_pages < 0 { 0usize } else { max_ocr_pages as usize };

            let t_pdf_ocr_start = std::time::Instant::now();
            if let Ok(page_images) = omni_pro::CoverRenderer::render_pdf_page_images(parse_path, page_limit) {
                if !page_images.is_empty() {
                    tracing::info!(
                        "PDF 包含 {} 页待 OCR 扫描页面，开始执行原生 MuPDF + PP-OCRv6 极速识别",
                        page_images.len()
                    );
                    let mut ocr_page_texts = Vec::new();
                    let mut current_bytes = raw_len;

                    for (page_idx, img) in page_images.iter().enumerate() {
                        if current_bytes >= max_limit_bytes {
                            tracing::info!(
                                "PDF OCR 识别文本已达到上限 ({} 字节)，在第 {} 页提前终止",
                                current_bytes,
                                page_idx + 1
                            );
                            break;
                        }

                        if let Ok(page_text) = OmniVisionEngine::recognize_ocr_dynamic_image(img, &config.ocr_model_size) {
                            let trimmed = page_text.trim();
                            if !trimmed.is_empty() {
                                current_bytes += trimmed.len();
                                ocr_page_texts.push(format!("## Page {}\n{}", page_idx + 1, trimmed));
                            }
                        }
                    }

                    let ocr_elapsed_ms = t_pdf_ocr_start.elapsed().as_millis() as u64;

                    if !ocr_page_texts.is_empty() {
                        let combined_ocr = ocr_page_texts.join("\n\n");
                        let final_markdown = if raw_len > 0 {
                            format!("{}\n\n---\n\n### 🔍 OCR Text / 图像识别文本\n\n{}", base_text.trim(), combined_ocr)
                        } else {
                            combined_ocr
                        };

                        let truncated_content = truncate_string(&final_markdown, max_bytes);
                        let meta = serde_json::json!({
                            "extractor": "anydoc+mupdf_ocr",
                            "is_text_pdf": false,
                            "pdf_type": pdf_type_res.as_ref().map(|r| format!("{:?}", r.pdf_type)),
                            "ocr_pages_processed": ocr_page_texts.len(),
                        });
                        return Ok((truncated_content, meta, Some(ocr_elapsed_ms)));
                    }
                }
            }
        }

        // 针对 PDF，若原生文本与 OCR 均无内容，返回结构化元数据摘要，坚决不进入二进制 fallback
        if base_text.trim().is_empty() {
            // 提取内容为空（无文本层且未开启OCR），返回空字符串，不生成任何提示文案
            let meta = serde_json::json!({
                "extractor": "anydoc+pdf-inspector",
                "is_text_pdf": false,
                "pdf_type": pdf_type_res.as_ref().map(|r| format!("{:?}", r.pdf_type)),
                "no_text_layer": true,
            });
            return Ok((String::new(), meta, None));
        }

        let truncated_content = truncate_string(&base_text, max_bytes);
        let meta = serde_json::json!({
            "extractor": "anydoc",
            "is_text_pdf": Some(is_text_pdf),
            "pdf_type": pdf_type_res.as_ref().map(|r| format!("{:?}", r.pdf_type)),
        });
        return Ok((truncated_content, meta, None));
    }

    // 3. 对于 DOC / PPT / PPTX / XLS / XLSX / ODT / ODS / ODP / EPUB / RTF 等所有结构化文档：
    // 使用 anydoc 进行原生提纯解析
    match anydoc::to_markdown(path) {
        Ok(raw_markdown) => {
            let trimmed = raw_markdown.trim();
            if !trimmed.is_empty() {
                let truncated_content = truncate_string(trimmed, max_bytes);
                let meta = serde_json::json!({
                    "extractor": "anydoc",
                    "format": ext,
                });
                return Ok((truncated_content, meta, None));
            }
        }
        Err(err) => {
            tracing::warn!("anydoc 解析文档 {} ({}) 失败: {:?}，尝试安全兜底", path.display(), ext, err);
        }
    }

    // 4. 兜底回退 (仅对 Office/其他文档进行纯文本试探，严格杜绝输出二进制乱码)
    let (fallback_content, fallback_meta) = extract_document_fallback(path, max_bytes)?;
    Ok((fallback_content, fallback_meta, None))
}

/// 解析 DOCX 文档中的嵌入图片，执行 PP-OCRv6 文字提取并在 word/document.xml 段落中精确定位原位替换
fn extract_docx_with_embedded_image_ocr(path: &Path, max_bytes: usize, config: &OmniConfig) -> Result<(String, serde_json::Value)> {
    let file = File::open(path)?;
    let mut archive = zip::ZipArchive::new(file)?;

    // 1. 读取 word/_rels/document.xml.rels 构建 rId -> Target 图像路径映射表
    let mut rel_image_map = HashMap::new();
    let mut rels_content = String::new();
    if let Ok(mut rels_file) = archive.by_name("word/_rels/document.xml.rels") {
        let _ = rels_file.read_to_string(&mut rels_content);
    }

    let rel_re = regex::Regex::new(r#"<Relationship\s+[^>]*Id="([^"]+)"[^>]*Target="([^"]+)""#).unwrap();
    for cap in rel_re.captures_iter(&rels_content) {
        let r_id = cap[1].to_string();
        let target = cap[2].to_string();
        let target_lower = target.to_lowercase();
        if target_lower.contains("image") || target_lower.ends_with(".png") || target_lower.ends_with(".jpg") || target_lower.ends_with(".jpeg") || target_lower.ends_with(".webp") || target_lower.ends_with(".gif") {
            rel_image_map.insert(r_id, target);
        }
    }

    // 2. 遍历 ZIP 提取 word/media/ 下的所有嵌入图片，根据 max_document_ocr_items 及 max_bytes 限制提取识别
    let mut image_ocr_map = HashMap::new();
    let max_ocr_items = config.max_document_ocr_items;
    let max_limit_bytes = if config.max_content_size_kb > 0 {
        config.max_content_bytes()
    } else {
        0
    };

    if max_ocr_items != 0 {
        let mut recognized_count = 0;
        let mut accumulated_ocr_bytes = 0usize;

        for i in 0..archive.len() {
            if max_ocr_items > 0 && recognized_count >= max_ocr_items as usize {
                break;
            }
            // 若提取的 OCR 累计字节数已达到内容上限，提前终止后续图片的 OCR 处理
            if max_limit_bytes > 0 && accumulated_ocr_bytes >= max_limit_bytes {
                tracing::info!(
                    "DOCX 嵌入图片 OCR 提取文本大小已达上限 ({} KB)，提前终止后续图片识别",
                    config.max_content_size_kb
                );
                break;
            }

            let mut file = archive.by_index(i)?;
            let name = file.name().to_string();
            let name_lower = name.to_lowercase();
            if name_lower.starts_with("word/media/") || name_lower.starts_with("media/") {
                let mut bytes = Vec::new();
                if file.read_to_end(&mut bytes).is_ok() && !bytes.is_empty() {
                    if let Ok(ocr_text) = OmniVisionEngine::recognize_ocr_image_bytes(&bytes, &config.ocr_model_size) {
                        if !ocr_text.trim().is_empty() {
                            let clean_name = name.trim_start_matches("word/").to_string();
                            accumulated_ocr_bytes += ocr_text.len();
                            image_ocr_map.insert(name.clone(), ocr_text.clone());
                            image_ocr_map.insert(clean_name.clone(), ocr_text.clone());
                            if let Some(filename) = Path::new(&name).file_name().and_then(|n| n.to_str()) {
                                image_ocr_map.insert(filename.to_string(), ocr_text.clone());
                            }
                            recognized_count += 1;

                            // 识别单张后若已超限，立即打断循环
                            if max_limit_bytes > 0 && accumulated_ocr_bytes >= max_limit_bytes {
                                tracing::info!(
                                    "DOCX 嵌入图片 OCR 文本识别达到上限 ({} KB)，终止后续图片处理",
                                    config.max_content_size_kb
                                );
                                break;
                            }
                        }
                    }
                }
            }
        }
    }

    // 3. Ticket 01 (<30KB .docx 结构恢复): 优先保留 anydoc::to_markdown 产出的 `#` 标题层级与 GFM 表格，
    //    并在其上完成嵌入式图片 OCR 占位符原位替换；仅当 anydoc 输出为空时才回退 quick_xml 段落流。
    let base_markdown = anydoc::to_markdown(path).unwrap_or_default();

    let mut final_markdown = if !base_markdown.trim().is_empty() {
        if image_ocr_map.is_empty() {
            base_markdown.clone()
        } else {
            let mut merged = OmniExtractor::replace_embedded_image_ocr(&base_markdown, &image_ocr_map);
            // 若 anydoc::to_markdown 未输出图片占位符，补充追加尚未出现的图片 OCR 块以保证零信息丢失
            for ocr_text in image_ocr_map.values() {
                let clean = ocr_text.trim();
                if !clean.is_empty() && !merged.contains(clean) {
                    merged.push_str("\n\n");
                    merged.push_str(&OmniExtractor::format_markitdown_ocr_block(clean));
                }
            }
            merged
        }
    } else {
        String::new()
    };

    // 4. 仅当 anydoc 基础 Markdown 为空时，回退解析 word/document.xml 段落流并原位插入 OCR 文字
    if final_markdown.trim().is_empty() {
        let mut doc_content = String::new();
        if let Ok(mut doc_file) = archive.by_name("word/document.xml") {
            let _ = doc_file.read_to_string(&mut doc_content);
        }

        if !doc_content.is_empty() {
            use quick_xml::events::Event;
            use quick_xml::reader::Reader;

            let mut reader = Reader::from_str(&doc_content);
            reader.config_mut().trim_text(true);

            let mut buf = Vec::new();
            let mut in_text = false;
            let mut current_p_text = String::new();
            let mut paragraph_lines = Vec::new();

            loop {
                match reader.read_event_into(&mut buf) {
                    Ok(Event::Start(e)) => {
                        let name_bytes = e.name().into_inner();
                        let name_str = String::from_utf8_lossy(name_bytes);
                        if name_str == "w:p" {
                            current_p_text.clear();
                        } else if name_str == "w:t" {
                            in_text = true;
                        }

                        // 检查 r:embed 或 r:id 关联图片属性
                        for attr in e.attributes().flatten() {
                            let key_str = String::from_utf8_lossy(attr.key.into_inner());
                            if key_str == "r:embed" || key_str == "r:id" {
                                let r_id = String::from_utf8_lossy(&attr.value).to_string();
                                if let Some(target_image) = rel_image_map.get(&r_id) {
                                    let filename_opt = Path::new(target_image).file_name().and_then(|f| f.to_str());
                                    if let Some(ocr_text) = image_ocr_map.get(target_image)
                                        .or_else(|| image_ocr_map.get(&format!("word/{}", target_image)))
                                        .or_else(|| filename_opt.and_then(|fn_str| image_ocr_map.get(fn_str)))
                                    {
                                        if !ocr_text.trim().is_empty() {
                                            let replacement = OmniExtractor::format_markitdown_ocr_block(ocr_text);
                                            current_p_text.push_str(&replacement);
                                        }
                                    }
                                }
                            }
                        }
                    }
                    Ok(Event::Empty(e)) => {
                        for attr in e.attributes().flatten() {
                            let key_str = String::from_utf8_lossy(attr.key.into_inner());
                            if key_str == "r:embed" || key_str == "r:id" {
                                let r_id = String::from_utf8_lossy(&attr.value).to_string();
                                if let Some(target_image) = rel_image_map.get(&r_id) {
                                    let filename_opt = Path::new(target_image).file_name().and_then(|f| f.to_str());
                                    if let Some(ocr_text) = image_ocr_map.get(target_image)
                                        .or_else(|| image_ocr_map.get(&format!("word/{}", target_image)))
                                        .or_else(|| filename_opt.and_then(|fn_str| image_ocr_map.get(fn_str)))
                                    {
                                        if !ocr_text.trim().is_empty() {
                                            let replacement = OmniExtractor::format_markitdown_ocr_block(ocr_text);
                                            current_p_text.push_str(&replacement);
                                        }
                                    }
                                }
                            }
                        }
                    }
                    Ok(Event::Text(e)) => {
                        if in_text {
                            if let Ok(t) = e.unescape() {
                                current_p_text.push_str(&t);
                            }
                        }
                    }
                    Ok(Event::End(e)) => {
                        let name_bytes = e.name().into_inner();
                        let name_str = String::from_utf8_lossy(name_bytes);
                        if name_str == "w:p" {
                            if !current_p_text.trim().is_empty() {
                                paragraph_lines.push(current_p_text.trim().to_string());
                            }
                        } else if name_str == "w:t" {
                            in_text = false;
                        }
                    }
                    Ok(Event::Eof) => break,
                    Err(_) => break,
                    _ => {}
                }
                buf.clear();
            }

            if !paragraph_lines.is_empty() {
                final_markdown = paragraph_lines.join("\n\n");
            }
        }
    }

    let truncated = truncate_string(&final_markdown, max_bytes);
    let meta = serde_json::json!({
        "extractor": "anydoc+docx_embedded_ocr",
        "embedded_images_count": rel_image_map.len(),
        "ocr_recognized_count": image_ocr_map.len()
    });

    Ok((truncated, meta))
}

/// 解析 DOCX 文档中 word/document.xml 的文本段落流（纯 XML 极速解析兜底）
fn extract_docx_xml_fallback(path: &Path, max_bytes: usize) -> Result<(String, serde_json::Value)> {
    let file = File::open(path)?;
    let mut archive = zip::ZipArchive::new(file)?;
    let mut doc_content = String::new();
    if let Ok(mut doc_file) = archive.by_name("word/document.xml") {
        let _ = doc_file.read_to_string(&mut doc_content);
    }

    if doc_content.is_empty() {
        return Ok((String::new(), serde_json::json!({ "extractor": "docx_xml_fallback" })));
    }

    use quick_xml::events::Event;
    use quick_xml::reader::Reader;

    let mut reader = Reader::from_str(&doc_content);
    reader.config_mut().trim_text(true);

    let mut buf = Vec::new();
    let mut in_text = false;
    let mut current_p_text = String::new();
    let mut paragraph_lines = Vec::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name_bytes = e.name().into_inner();
                let name_str = String::from_utf8_lossy(name_bytes);
                if name_str == "w:p" {
                    current_p_text.clear();
                } else if name_str == "w:t" {
                    in_text = true;
                }
            }
            Ok(Event::Text(e)) => {
                if in_text {
                    if let Ok(t) = e.unescape() {
                        current_p_text.push_str(&t);
                    }
                }
            }
            Ok(Event::End(e)) => {
                let name_bytes = e.name().into_inner();
                let name_str = String::from_utf8_lossy(name_bytes);
                if name_str == "w:p" {
                    if !current_p_text.trim().is_empty() {
                        paragraph_lines.push(current_p_text.trim().to_string());
                    }
                } else if name_str == "w:t" {
                    in_text = false;
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
        buf.clear();
    }

    let final_markdown = paragraph_lines.join("\n\n");
    let truncated = truncate_string(&final_markdown, max_bytes);
    let meta = serde_json::json!({
        "extractor": "docx_xml_fallback",
        "paragraphs_count": paragraph_lines.len(),
    });

    Ok((truncated, meta))
}

fn extract_document_fallback(path: &Path, max_bytes: usize) -> Result<(String, serde_json::Value)> {
    let title_candidate = path.file_stem().unwrap_or_default().to_string_lossy();
    let ext = path.extension().unwrap_or_default().to_string_lossy().to_lowercase();

    // 严禁将未知二进制文件直接作为文本输出乱码，返回干净的结构化占位信息
    let content_text = format!("Document Title: {}\nFormat: {}\nStatus: Binary document format structure processed.", title_candidate, ext);

    let doc_meta = serde_json::json!({
        "fallback": true,
        "format": ext,
        "binary_fallback_safe": true,
    });

    Ok((truncate_string(&content_text, max_bytes), doc_meta))
}

/// 解析 CSV / TSV 首行字段列名与行数规模（Ticket 01：`.csv` 表格头解析接入）
pub fn parse_delimited_table_structure(content: &str, delimiter: char) -> serde_json::Value {
    let mut non_empty_lines = content.lines().map(str::trim).filter(|l| !l.is_empty());
    let first_line = non_empty_lines.next().unwrap_or("");
    let headers = parse_delimited_row(first_line, delimiter);
    let data_rows = non_empty_lines.count();
    serde_json::json!({
        "headers": headers,
        "column_count": headers.len(),
        "estimated_rows": data_rows,
        "sheet_names": Vec::<String>::new(),
        "table_banner_title": serde_json::Value::Null,
    })
}

/// RFC-4180 兼容单行分隔字段解析（支持双引号包裹含分隔符与转义引号）
fn parse_delimited_row(line: &str, delimiter: char) -> Vec<String> {
    let mut fields = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut chars = line.chars().peekable();

    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    current.push('"');
                    chars.next();
                } else {
                    in_quotes = false;
                }
            } else {
                current.push(ch);
            }
        } else if ch == '"' && current.trim().is_empty() {
            in_quotes = true;
        } else if ch == delimiter {
            let trimmed = current.trim().to_string();
            if !trimmed.is_empty() {
                fields.push(trimmed);
            }
            current.clear();
        } else {
            current.push(ch);
        }
    }
    let last = current.trim().to_string();
    if !last.is_empty() {
        fields.push(last);
    }
    fields
}

/// 解析单元格引用（如 `"B12"`）为 `(col_index_1based, row_index_1based)`
fn parse_cell_ref(cell_ref: &str) -> Option<(usize, usize)> {
    let mut col: usize = 0;
    let mut row_start = 0;
    for (idx, b) in cell_ref.bytes().enumerate() {
        if b.is_ascii_alphabetic() {
            col = col * 26 + ((b.to_ascii_uppercase() - b'A') as usize + 1);
            row_start = idx + 1;
        } else {
            break;
        }
    }
    if col == 0 || row_start >= cell_ref.len() {
        return None;
    }
    let row = cell_ref[row_start..].parse::<usize>().ok()?;
    Some((col, row))
}

/// Excel (.xlsx / .xlsm) 全工作簿结构保真提取（Ticket 01：脱离 30KB 截断）
///
/// 独立解析 `xl/workbook.xml`、`xl/_rels/workbook.xml.rels`、`xl/sharedStrings.xml` 与各工作表 XML：
/// - 完整提取全工作簿 `sheet_names`；
/// - 提取每个工作表前 3 行非空行；
/// - 识别首行跨列合并单格大标题为 `table_banner_title`，次行识别为真实 `headers`。
pub fn extract_xlsx_workbook_structure(path: &Path) -> Result<serde_json::Value> {
    use quick_xml::events::Event;
    use quick_xml::reader::Reader;

    let file = File::open(path)?;
    let mut archive = zip::ZipArchive::new(file)?;

    // 1. 解析 xl/workbook.xml 获取所有工作表名称及 r:id
    let mut sheets: Vec<(String, String)> = Vec::new();
    if let Ok(mut wb_file) = archive.by_name("xl/workbook.xml") {
        let mut wb_xml = String::new();
        let _ = wb_file.read_to_string(&mut wb_xml);
        let mut reader = Reader::from_str(&wb_xml);
        let mut buf = Vec::new();
        loop {
            match reader.read_event_into(&mut buf) {
                Ok(Event::Empty(e)) | Ok(Event::Start(e)) => {
                    let local = e.local_name();
                    if local.as_ref() == b"sheet" {
                        let mut name = String::new();
                        let mut r_id = String::new();
                        for attr in e.attributes().flatten() {
                            let k = String::from_utf8_lossy(attr.key.as_ref());
                            let v = attr.unescape_value().unwrap_or_default().to_string();
                            if k == "name" {
                                name = v;
                            } else if k.ends_with(":id") || k == "r:id" {
                                r_id = v;
                            }
                        }
                        if !name.is_empty() {
                            sheets.push((name, r_id));
                        }
                    }
                }
                Ok(Event::Eof) | Err(_) => break,
                _ => {}
            }
            buf.clear();
        }
    }

    let sheet_names: Vec<String> = sheets.iter().map(|(n, _)| n.clone()).collect();

    // 2. 解析 xl/_rels/workbook.xml.rels 获取 rId -> Target 映射
    let mut rel_map: HashMap<String, String> = HashMap::new();
    if let Ok(mut rels_file) = archive.by_name("xl/_rels/workbook.xml.rels") {
        let mut rels_xml = String::new();
        let _ = rels_file.read_to_string(&mut rels_xml);
        let mut reader = Reader::from_str(&rels_xml);
        let mut buf = Vec::new();
        loop {
            match reader.read_event_into(&mut buf) {
                Ok(Event::Empty(e)) | Ok(Event::Start(e)) => {
                    if e.local_name().as_ref() == b"Relationship" {
                        let mut id = String::new();
                        let mut target = String::new();
                        for attr in e.attributes().flatten() {
                            let k = String::from_utf8_lossy(attr.key.as_ref());
                            let v = attr.unescape_value().unwrap_or_default().to_string();
                            if k == "Id" {
                                id = v;
                            } else if k == "Target" {
                                target = v;
                            }
                        }
                        if !id.is_empty() && !target.is_empty() {
                            let normalized = if target.starts_with('/') {
                                target.trim_start_matches('/').to_string()
                            } else if target.starts_with("xl/") {
                                target
                            } else {
                                format!("xl/{}", target)
                            };
                            rel_map.insert(id, normalized);
                        }
                    }
                }
                Ok(Event::Eof) | Err(_) => break,
                _ => {}
            }
            buf.clear();
        }
    }

    // 3. 解析 xl/sharedStrings.xml 共享字符串表
    let mut shared_strings: Vec<String> = Vec::new();
    if let Ok(mut ss_file) = archive.by_name("xl/sharedStrings.xml") {
        let mut ss_xml = String::new();
        let _ = ss_file.read_to_string(&mut ss_xml);
        let mut reader = Reader::from_str(&ss_xml);
        let mut buf = Vec::new();
        let mut in_si = false;
        let mut in_t = false;
        let mut cur_si = String::new();
        loop {
            match reader.read_event_into(&mut buf) {
                Ok(Event::Start(e)) => match e.local_name().as_ref() {
                    b"si" => {
                        in_si = true;
                        cur_si.clear();
                    }
                    b"t" if in_si => in_t = true,
                    _ => {}
                },
                Ok(Event::Text(e)) if in_si && in_t => {
                    if let Ok(t) = e.unescape() {
                        cur_si.push_str(&t);
                    }
                }
                Ok(Event::End(e)) => match e.local_name().as_ref() {
                    b"t" => in_t = false,
                    b"si" => {
                        in_si = false;
                        shared_strings.push(cur_si.trim().to_string());
                    }
                    _ => {}
                },
                Ok(Event::Eof) | Err(_) => break,
                _ => {}
            }
            buf.clear();
        }
    }

    // 4. 遍历每个工作表，提取前 3 行非空行、首行跨列合并信息与行数统计
    let mut table_banner_title: Option<String> = None;
    let mut primary_headers: Vec<String> = Vec::new();
    let mut primary_estimated_rows: usize = 0;
    let mut sheet_previews: Vec<serde_json::Value> = Vec::new();

    for (idx, (sheet_name, r_id)) in sheets.iter().enumerate() {
        let target_path = rel_map
            .get(r_id)
            .cloned()
            .unwrap_or_else(|| format!("xl/worksheets/sheet{}.xml", idx + 1));

        let mut sheet_xml = String::new();
        if let Ok(mut sf) = archive.by_name(&target_path) {
            let _ = sf.read_to_string(&mut sheet_xml);
        }
        if sheet_xml.is_empty() {
            continue;
        }

        let mut reader = Reader::from_str(&sheet_xml);
        let mut buf = Vec::new();
        let mut top_rows: Vec<(usize, Vec<String>)> = Vec::new();
        let mut total_non_empty_rows: usize = 0;
        let mut row1_has_merged_banner = false;

        let mut in_row = false;
        let mut cur_row_idx: usize = 0;
        let mut cur_row_cells: Vec<String> = Vec::new();
        let mut cur_cell_type = String::new();
        let mut in_v = false;
        let mut in_is_t = false;
        let mut cur_cell_text = String::new();

        loop {
            match reader.read_event_into(&mut buf) {
                Ok(Event::Start(e)) => match e.local_name().as_ref() {
                    b"row" => {
                        in_row = true;
                        cur_row_cells.clear();
                        cur_row_idx = e
                            .attributes()
                            .flatten()
                            .find(|a| a.key.as_ref() == b"r")
                            .and_then(|a| a.unescape_value().ok())
                            .and_then(|s| s.parse::<usize>().ok())
                            .unwrap_or(total_non_empty_rows + 1);
                    }
                    b"c" if in_row => {
                        cur_cell_type.clear();
                        cur_cell_text.clear();
                        for attr in e.attributes().flatten() {
                            if attr.key.as_ref() == b"t" {
                                cur_cell_type = attr.unescape_value().unwrap_or_default().to_string();
                            }
                        }
                    }
                    b"v" if in_row => in_v = true,
                    b"t" if in_row => in_is_t = true,
                    _ => {}
                },
                Ok(Event::Empty(e)) => {
                    if e.local_name().as_ref() == b"mergeCell" {
                        if let Some(ref_val) = e
                            .attributes()
                            .flatten()
                            .find(|a| a.key.as_ref() == b"ref")
                            .and_then(|a| a.unescape_value().ok())
                        {
                            if let Some((start, end)) = ref_val.split_once(':') {
                                if let (Some((sc, sr)), Some((ec, er))) =
                                    (parse_cell_ref(start), parse_cell_ref(end))
                                {
                                    if sr == 1 && er == 1 && ec > sc {
                                        row1_has_merged_banner = true;
                                    }
                                }
                            }
                        }
                    }
                }
                Ok(Event::Text(e)) if in_row && (in_v || in_is_t) => {
                    if let Ok(t) = e.unescape() {
                        cur_cell_text.push_str(&t);
                    }
                }
                Ok(Event::End(e)) => match e.local_name().as_ref() {
                    b"v" => in_v = false,
                    b"t" => in_is_t = false,
                    b"c" if in_row => {
                        let resolved = if cur_cell_type == "s" {
                            cur_cell_text
                                .trim()
                                .parse::<usize>()
                                .ok()
                                .and_then(|i| shared_strings.get(i))
                                .cloned()
                                .unwrap_or_default()
                        } else {
                            cur_cell_text.trim().to_string()
                        };
                        if !resolved.is_empty() {
                            cur_row_cells.push(resolved);
                        }
                    }
                    b"row" if in_row => {
                        in_row = false;
                        if !cur_row_cells.is_empty() {
                            total_non_empty_rows += 1;
                            if top_rows.len() < 3 {
                                top_rows.push((cur_row_idx, std::mem::take(&mut cur_row_cells)));
                            }
                        }
                    }
                    _ => {}
                },
                Ok(Event::Eof) | Err(_) => break,
                _ => {}
            }
            buf.clear();
        }

        // 判定大标题与真实表头：首行跨列合并单格大标题，或首行仅 1 非空格且次行 ≥2 非空格
        let (banner, headers) = if top_rows.len() >= 2
            && (row1_has_merged_banner || top_rows[0].1.len() == 1)
            && top_rows[0].1.len() == 1
            && top_rows[1].1.len() >= 2
        {
            (Some(top_rows[0].1[0].clone()), top_rows[1].1.clone())
        } else if !top_rows.is_empty() {
            (None, top_rows[0].1.clone())
        } else {
            (None, Vec::new())
        };

        if primary_headers.is_empty() && !headers.is_empty() {
            table_banner_title = banner.clone();
            primary_headers = headers.clone();
            let header_rows_consumed = if banner.is_some() { 2 } else { 1 };
            primary_estimated_rows = total_non_empty_rows.saturating_sub(header_rows_consumed);
        }

        sheet_previews.push(serde_json::json!({
            "name": sheet_name,
            "banner_title": banner,
            "headers": headers,
            "non_empty_rows": total_non_empty_rows,
        }));
    }

    Ok(serde_json::json!({
        "sheet_names": sheet_names,
        "table_banner_title": table_banner_title,
        "headers": primary_headers,
        "column_count": primary_headers.len(),
        "estimated_rows": primary_estimated_rows,
        "sheets": sheet_previews,
    }))
}


fn is_plain_text_or_code_ext(ext: &str) -> bool {
    matches!(
        ext,
        "txt" | "md" | "json" | "xml" | "csv" | "log" | "py" | "ts" | "tsx" | "js" | "jsx" | "rs"
        | "c" | "cpp" | "h" | "hpp" | "java" | "go" | "sh" | "bat" | "ps1" | "yml" | "yaml"
        | "toml" | "ini" | "env" | "css" | "scss" | "html" | "htm" | "sql"
    )
}

fn truncate_string(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        s.to_string()
    } else {
        let mut valid_end = max_bytes;
        while valid_end > 0 && !s.is_char_boundary(valid_end) {
            valid_end -= 1;
        }
        format!("{}\n\n[Content truncated at {} KB limit]", &s[..valid_end], max_bytes / 1024)
    }
}

/// 作者清洗与多分隔符拆分规则 (Omni 提取清洗归位)
/// 自动识别常见分隔符（中英文逗号、分号、顿号、斜杠、&、and），过滤垃圾签名（admin、word 等），并去重
pub fn clean_and_split_authors(raw: &str) -> (String, Vec<String>) {
    let raw_trimmed = raw.trim();
    if raw_trimmed.is_empty() {
        return (String::new(), Vec::new());
    }

    // 黑名单关键词列表（大小写不敏感）
    const BLACKLIST: &[&str] = &[
        "unknown", "admin", "administrator", "user", "author", "creator",
        "microsoft", "microsoft office", "microsoft word", "microsoft excel",
        "microsoft powerpoint", "wps", "wps office", "adobe", "acrobat",
        "windows user", "null", "undefined", "none", "anonymous", "test",
        "未命名", "未知", "管理员"
    ];

    let is_noisy = |name: &str| -> bool {
        let lower = name.trim().to_lowercase();
        if lower.is_empty() || lower.len() < 2 || lower.len() > 64 {
            return true;
        }
        // 检查是否全由纯符号或数字组成
        if lower.chars().all(|c| !c.is_alphabetic()) {
            return true;
        }
        for bad in BLACKLIST {
            if lower == *bad || lower.starts_with(&format!("{} ", bad)) || lower.ends_with(&format!(" {}", bad)) {
                return true;
            }
        }
        false
    };

    // 多字符切分
    let delimiters = [',', '，', ';', '；', '、', '/', '\\', '|', '\n', '\r'];
    let mut parts = Vec::new();
    for seg in raw_trimmed.split(|c| delimiters.contains(&c)) {
        // 对 " & " 或 " and " 二次切分
        for sub in seg.split(" & ") {
            for sub2 in sub.split(" and ") {
                let trimmed = sub2.trim().trim_matches(|c| c == '"' || c == '\'' || c == '`');
                if !is_noisy(trimmed) {
                    parts.push(trimmed.to_string());
                }
            }
        }
    }

    // 有序去重
    let mut deduped: Vec<String> = Vec::new();
    for p in parts {
        if !deduped.iter().any(|x| x.eq_ignore_ascii_case(&p)) {
            deduped.push(p);
        }
    }

    let joined = deduped.join(", ");
    (joined, deduped)
}

/// 萃取纯文本歌词：移除时间轴 `[00:00.00]` 和元数据标签 `[ti:xxx]`、`[ar:xxx]` 等
pub fn extract_pure_lyrics(text: &str) -> String {
    if text.trim().is_empty() {
        return String::new();
    }

    use std::sync::OnceLock;
    static RE_TIMESTAMP: OnceLock<regex::Regex> = OnceLock::new();
    static RE_TAG: OnceLock<regex::Regex> = OnceLock::new();
    static RE_EMPTY_BRACKET: OnceLock<regex::Regex> = OnceLock::new();

    let re_ts = RE_TIMESTAMP.get_or_init(|| {
        regex::Regex::new(r"\[\d{1,2}:\d{2}([:\.]\d{1,3})?\]").unwrap()
    });
    let re_tag = RE_TAG.get_or_init(|| {
        regex::Regex::new(r"(?i)\[[a-z0-9]{1,10}:.*\]").unwrap()
    });
    let re_empty = RE_EMPTY_BRACKET.get_or_init(|| {
        regex::Regex::new(r"\[\s*\]").unwrap()
    });

    let no_ts = re_ts.replace_all(text, "");
    let no_tag = re_tag.replace_all(&no_ts, "");
    let no_empty = re_empty.replace_all(&no_tag, "");

    no_empty
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .collect::<Vec<&str>>()
        .join("\n")
}

/// 从多个候选元数据字段中提取并清洗作者
pub fn extract_and_clean_authors(values: &[Option<&serde_json::Value>]) -> Option<(String, Vec<String>)> {
    for val_opt in values {
        if let Some(val) = val_opt {
            let raw_str = match val {
                serde_json::Value::String(s) => s.as_str(),
                _ => continue,
            };
            let (joined, list) = clean_and_split_authors(raw_str);
            if !list.is_empty() {
                return Some((joined, list));
            }
        }
    }
    None
}

/// 根据扩展名与 MIME 类型判定权威 FileGroup（优先扩展名字典，未命中由 Magika / MIME 补齐）
pub fn determine_file_group(ext: &str, mime_type: &str) -> &'static str {
    let clean_ext = ext.trim().trim_start_matches('.').to_lowercase();

    // 1. 优先按照扩展名映射
    match clean_ext.as_str() {
        // 图片
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "bmp" | "svg" | "ico" | "tiff" | "tif"
        | "avif" | "heic" | "heif" | "raw" | "cr2" | "nef" | "arw" | "dng" | "psd" | "ai"
        | "jxl" | "jp2" => return "image",

        // 视频
        "mp4" | "mkv" | "mov" | "avi" | "wmv" | "flv" | "webm" | "m4v" | "3gp" | "mts" | "m2ts"
        | "rmvb" | "vob" => return "video",

        // ts 扩展名：若明确为视频流则判定为 video，否则默认归类为 TypeScript code
        "ts" => {
            if mime_type.starts_with("video/") || mime_type.contains("mp2t") {
                return "video";
            } else {
                return "code";
            }
        }

        // 音频
        "mp3" | "wav" | "flac" | "aac" | "ogg" | "m4a" | "ape" | "wma" | "opus" | "aiff"
        | "mid" | "midi" => return "audio",

        // 办公文档
        "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "odt" | "ods" | "odp"
        | "rtf" | "pdf" | "csv" | "tsv" | "pages" | "numbers" | "key" => return "document",

        // 电子书
        "epub" | "mobi" | "azw3" | "fb2" | "djvu" | "cbr" | "cbz" => return "ebook",

        // 源代码与工程
        "js" | "jsx" | "tsx" | "py" | "java" | "c" | "cpp" | "cc" | "cxx" | "h" | "hpp"
        | "rs" | "go" | "php" | "rb" | "swift" | "kt" | "kts" | "scala" | "cs" | "html" | "htm"
        | "css" | "scss" | "less" | "vue" | "svelte" | "sh" | "bash" | "ps1" | "bat" | "cmd"
        | "json" | "xml" | "yaml" | "yml" | "toml" | "sql" | "lua" | "dart" | "zig" => return "code",

        // 纯文本
        "txt" | "md" | "markdown" | "log" | "diff" | "patch" | "tex" | "rst" | "asciidoc" => return "text",

        // 压缩包
        "zip" | "rar" | "7z" | "tar" | "gz" | "bz2" | "xz" | "tgz" | "iso" | "z" => return "archive",

        // 可执行程序
        "exe" | "msi" | "apk" | "app" | "dmg" | "deb" | "rpm" | "bin" | "dll" | "so" | "dylib" => return "executable",

        // 字体
        "ttf" | "otf" | "woff" | "woff2" | "eot" | "ttc" => return "font",

        // 磁盘镜像
        "img" | "vhd" | "vhdx" | "vmdk" | "qcow2" => return "diskimage",

        // 数据库
        "db" | "sqlite" | "sqlite3" | "mdb" | "accdb" => return "database",

        // 模型
        "onnx" | "gguf" | "safetensors" | "pt" | "pth" => return "model",

        _ => {}
    }

    // 2. 扩展名未命中，由 MIME 类型补齐
    if mime_type.starts_with("image/") {
        "image"
    } else if mime_type.starts_with("video/") {
        "video"
    } else if mime_type.starts_with("audio/") {
        "audio"
    } else if mime_type.starts_with("text/") {
        "text"
    } else if mime_type == "application/pdf" || mime_type.contains("officedocument") || mime_type.contains("msword") || mime_type.contains("ms-excel") || mime_type.contains("ms-powerpoint") {
        "document"
    } else if mime_type.contains("zip") || mime_type.contains("compressed") || mime_type.contains("tar") || mime_type.contains("archive") {
        "archive"
    } else if mime_type.contains("font") {
        "font"
    } else {
        "unknown"
    }
}

/// 判定 Exif 中的 Comment / UserComment 是否为有效纯文本（过滤相机的私有二进制块与乱码）
pub fn is_valid_text_comment(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }

    // 1. ExifTool 对无法解码的二进制字段输出的标记
    if trimmed.starts_with("(Binary data ") && trimmed.ends_with(")") {
        return false;
    }
    if trimmed.starts_with("Binary data ") {
        return false;
    }

    // 2. 规范剥离带 NUL 终结符的标准 EXIF 编码头（UNICODE\0, ASCII\0, UTF-8\0, JIS\0）
    // 严禁剥离裸 ASCII / UNICODE 前缀（防止误伤以 "ASCII art" 等合法词汇开头的提示词）
    let mut s = trimmed;
    const EXIF_HEADERS: &[&str] = &["UNICODE\0", "ASCII\0", "UTF-8\0", "JIS\0"];
    for prefix in EXIF_HEADERS {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest.trim_start_matches('\0').trim();
            break;
        }
    }

    if s.len() < 3 {
        return false;
    }

    // 3. 统计字符分布，严格拦截不可打印控制字符，容差 \u{FFFD} <= 1%
    let mut printable_count = 0usize;
    let mut fffd_count = 0usize;
    let mut total_chars = 0usize;

    for c in s.chars() {
        total_chars += 1;
        // 严格拦截任何 NUL 字节
        if c == '\0' {
            return false;
        }
        if c == '\u{FFFD}' {
            fffd_count += 1;
            continue;
        }
        // 允许的空白控制字符：换行、回车、制表符
        if c == '\n' || c == '\r' || c == '\t' {
            printable_count += 1;
        } else if c.is_control() {
            // 其余任何控制字符直接视为二进制杂乱数据
            return false;
        } else {
            printable_count += 1;
        }
    }

    if total_chars < 3 {
        return false;
    }

    // 可打印字符比例必须 >= 90%，且 Unicode 替换符 FFFD 比例 <= 1%
    (printable_count as f64 / total_chars as f64) >= 0.90
        && (fffd_count as f64 / total_chars as f64) <= 0.01
}

/// AIGC Prompt 结构化清洗器（规范 §3.2 / Gate F4）
///
/// 覆盖格式矩阵：
/// - A1111 (SD WebUI)：`<正向提示词>\nNegative prompt: <负向>\nSteps: ...` 明文格式
/// - ComfyUI / NovelAI：通常在 `parameters` 或 `prompt` chunk 中，格式同 A1111 或 JSON
/// - Fooocus：Fooocus-style key-value 或类 A1111
/// - Midjourney / 未知格式：无法识别时返回 Unsupported + warn!（严禁原始 EXIF 进入送审链路）
#[derive(Debug, PartialEq, Eq)]
pub enum PromptExtractOutcome {
    Clean(String),
    Unsupported { reason: &'static str },
}

fn earliest_marker_pos(text: &str, markers: &[&str]) -> Option<usize> {
    markers.iter().filter_map(|m| text.find(m)).min()
}

/// 过滤否定修饰词（no nsfw, sfw, not explicit）与低权重语法（(word:weight) weight < 0.3）
pub fn filter_negated_or_low_weight_terms(text: &str) -> String {
    // 1. 屏蔽低权重语法：如 "(nsfw:0.1)"，"(explicit: 0.2)"
    let mut cleaned = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '(' {
            let mut inner = String::new();
            let mut closed = false;
            while let Some(&ic) = chars.peek() {
                if ic == ')' {
                    chars.next();
                    closed = true;
                    break;
                }
                inner.push(chars.next().unwrap());
                if inner.len() > 128 {
                    break;
                }
            }
            if closed && inner.contains(':') {
                let parts: Vec<&str> = inner.splitn(2, ':').collect();
                if parts.len() == 2 {
                    if let Ok(weight) = parts[1].trim().parse::<f32>() {
                        if weight < 0.3 {
                            // 低权重语法，剔除此项
                            continue;
                        }
                    }
                }
            }
            cleaned.push('(');
            cleaned.push_str(&inner);
            if closed {
                cleaned.push(')');
            }
        } else {
            cleaned.push(c);
        }
    }

    // 2. 屏蔽否定短语，防止负向词被下游误拾取为敏感意图
    let patterns = &[
        ("no nsfw", "sfw_neutral"),
        ("not nsfw", "sfw_neutral"),
        ("not explicit", "sfw_neutral"),
        ("no explicit", "sfw_neutral"),
        ("without nsfw", "sfw_neutral"),
    ];
    let mut res = cleaned;
    for (pat, rep) in patterns {
        while let Some(pos) = res.to_lowercase().find(pat) {
            res.replace_range(pos..pos + pat.len(), rep);
        }
    }
    res
}

pub fn extract_clean_prompt_checked(raw: &str) -> PromptExtractOutcome {
    let text = raw.trim();
    if text.is_empty() {
        return PromptExtractOutcome::Clean(String::new());
    }

    // 0a. Midjourney 参数尾缀探测：首个 " --" + ASCII 字母即判未受控格式，正向置空
    if let Some(pos) = text.find(" --") {
        if text[pos + 3..].chars().next().is_some_and(|c| c.is_ascii_alphabetic()) {
            return PromptExtractOutcome::Unsupported { reason: "midjourney_params" };
        }
    }
    // 0b. 纯 Hex EXIF 残块探测：长纯十六进制串判未受控格式
    if text.len() >= 32 && text.chars().all(|c| c.is_ascii_hexdigit() || c.is_whitespace()) {
        return PromptExtractOutcome::Unsupported { reason: "hex_blob" };
    }

    // 0c. JSON 嗅探分治（ComfyUI workflow / API prompt 节点图）
    if text.starts_with('{') {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(text) {
            if let Some(obj) = val.as_object() {
                // 模式 1: ComfyUI API 节点图字典 (寻找 KSampler 的 inputs.positive 溯源)
                for (_k, v) in obj {
                    let class_type = v.get("class_type").and_then(|ct| ct.as_str()).unwrap_or("");
                    if class_type.contains("KSampler") {
                        if let Some(pos_link) = v.pointer("/inputs/positive/0") {
                            let target_id = if let Some(id_str) = pos_link.as_str() {
                                id_str.to_string()
                            } else if let Some(id_num) = pos_link.as_i64() {
                                id_num.to_string()
                            } else {
                                String::new()
                            };
                            if !target_id.is_empty() {
                                if let Some(target_node) = obj.get(&target_id) {
                                    if let Some(text_val) = target_node.pointer("/inputs/text").and_then(|t| t.as_str()) {
                                        let clean_text = filter_negated_or_low_weight_terms(text_val.trim());
                                        return PromptExtractOutcome::Clean(clean_text);
                                    }
                                }
                            }
                        }
                    }
                }

                // 模式 2: ComfyUI UI 节点图 (nodes 数组中查找正向 CLIPTextEncode)
                if let Some(nodes) = val.get("nodes").and_then(|n| n.as_array()) {
                    for node in nodes {
                        let node_type = node.get("type").and_then(|t| t.as_str()).unwrap_or("");
                        if node_type == "CLIPTextEncode" {
                            let title = node
                                .pointer("/properties/Node name for S&R")
                                .or_else(|| node.pointer("/title"))
                                .and_then(|t| t.as_str())
                                .unwrap_or("");
                            if !title.to_lowercase().contains("negative") {
                                if let Some(text_val) = node
                                    .get("widgets_values")
                                    .and_then(|w| w.as_array())
                                    .and_then(|arr| arr.first())
                                    .and_then(|v| v.as_str())
                                {
                                    let clean_text = filter_negated_or_low_weight_terms(text_val.trim());
                                    return PromptExtractOutcome::Clean(clean_text);
                                }
                            }
                        }
                    }
                }
            }
            return PromptExtractOutcome::Unsupported { reason: "workflow_unresolved" };
        }
    }

    let text = text.strip_prefix("parameters").unwrap_or(text).trim();
    let text = text.strip_prefix(' ').unwrap_or(text).trim();

    const EXIF_HEADERS: &[&str] = &["UNICODE ", "ASCII ", "UTF-8 ", "JIS "];
    let mut s = text;
    for prefix in EXIF_HEADERS {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest.trim_start_matches(' ').trim();
            break;
        }
    }

    // 1. 最小位置截断多格式负向提示词分隔符 (A1111 / NovelAI / Fooocus / InvokeAI)
    const NEGATIVE_MARKERS: &[&str] = &[
        "Negative prompt:",
        "negative prompt:",
        "Undesired Content:",
        "undesired content:",
        "[negative]",
        "[Negative]",
        "Negative:",
        "negative:",
        "### Negative Prompt",
        "### negative prompt",
    ];
    let mut positive = s;
    if let Some(pos) = earliest_marker_pos(positive, NEGATIVE_MARKERS) {
        positive = &positive[..pos];
    }

    // 2. 最小位置截断生成参数尾缀 (Steps / Sampler / CFG 等)
    const PARAM_MARKERS: &[&str] = &[
        "Steps:",
        "steps:",
        "Sampler:",
        "sampler:",
        "CFG scale:",
        "cfg scale:",
        "Size:",
        "size:",
    ];
    if let Some(pos) = earliest_marker_pos(positive, PARAM_MARKERS) {
        positive = &positive[..pos];
    }

    let clean = filter_negated_or_low_weight_terms(positive.trim());
    PromptExtractOutcome::Clean(clean.trim().to_string())
}

pub fn extract_clean_prompt(raw: &str, path: &std::path::Path) -> String {
    match extract_clean_prompt_checked(raw) {
        PromptExtractOutcome::Clean(s) => s,
        PromptExtractOutcome::Unsupported { reason } => {
            tracing::warn!(
                "[extract_clean_prompt] Unsupported format ({}), discarding prompt for {}",
                reason,
                path.display()
            );
            String::new()
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::Write;

    #[test]
    fn test_clean_and_split_authors() {
        let raw = "张三, 李四; 王五 / Microsoft Word, admin & 赵六 and 孙七";
        let (joined, list) = clean_and_split_authors(raw);
        assert_eq!(list, vec!["张三", "李四", "王五", "赵六", "孙七"]);
        assert_eq!(joined, "张三, 李四, 王五, 赵六, 孙七");

        let noisy = "Administrator; unknown, Microsoft Office";
        let (joined_noisy, list_noisy) = clean_and_split_authors(noisy);
        assert!(list_noisy.is_empty());
        assert!(joined_noisy.is_empty());
    }

    #[test]
    fn test_determine_file_group() {
        assert_eq!(determine_file_group("png", "application/octet-stream"), "image");
        assert_eq!(determine_file_group(".docx", "application/octet-stream"), "document");
        assert_eq!(determine_file_group("mp3", "application/octet-stream"), "audio");
        assert_eq!(determine_file_group("py", "application/octet-stream"), "code");
        assert_eq!(determine_file_group("xyz_unknown", "image/webp"), "image");
        assert_eq!(determine_file_group("", "application/pdf"), "document");
    }

    #[test]
    fn test_replace_embedded_image_ocr() {
        let markdown = "# Title\n\n![img1.png]\nSome description...\n![img2.jpg]";
        let mut map = HashMap::new();
        map.insert("img1.png".to_string(), "识别结果一".to_string());
        map.insert("img2.jpg".to_string(), "Line 1\nLine 2".to_string());

        let result = OmniExtractor::replace_embedded_image_ocr(markdown, &map);
        assert!(result.contains("📷 **[Image Text / 图片内提取文字]**"));
        assert!(result.contains("识别结果一"));
        assert!(result.contains("> Line 1"));
        assert!(result.contains("> Line 2"));
    }

    #[tokio::test]
    async fn test_pdf_extraction_real_file() {
        let pdf_path = std::path::PathBuf::from("../../tests/work-folder/SPEEDY/成都市解除静态管理通知.pdf");
        if pdf_path.exists() {
            let config = OmniConfig::default();
            let res = OmniExtractor::extract(&pdf_path, &config).await.unwrap();
            println!("--- TEST PDF EXTRACT OUTPUT ---\n{}", res.markdown_content);
            assert!(res.markdown_content.contains("成都市") || res.markdown_content.contains("静态管理"));
            assert!(!res.markdown_content.contains("Identity-H"));
        }
    }


    #[tokio::test]
    async fn test_extract_plain_text_utf8() {
        let temp_path = std::env::temp_dir().join("omni_test_utf8.txt");
        let mut file = File::create(&temp_path).unwrap();
        writeln!(file, "Hello Firefly Omni! 测试中文文本").unwrap();

        let config = OmniConfig::default();
        let res = OmniExtractor::extract(&temp_path, &config).await.unwrap();
        let _ = std::fs::remove_file(&temp_path);

        assert_eq!(res.mime_type, "text/plain");
        assert!(res.markdown_content.contains("Hello Firefly Omni!"));
        assert!(res.markdown_content.contains("测试中文文本"));
        assert!(!res.is_corrupted);
    }

    #[tokio::test]
    async fn test_extract_plain_text_utf8_truncation() {
        let temp_path = std::env::temp_dir().join("omni_test_utf8_long.txt");
        let mut file = File::create(&temp_path).unwrap();
        // 构造一个大于 30KB 的中文 UTF-8 文本
        let sample = "角色：你是一位海报设计大师。智能分析系统匹配规则。\n";
        for _ in 0..1000 {
            file.write_all(sample.as_bytes()).unwrap();
        }

        let config = OmniConfig {
            max_content_size_kb: 30,
            ..Default::default()
        };
        let res = OmniExtractor::extract(&temp_path, &config).await.unwrap();
        let _ = std::fs::remove_file(&temp_path);

        assert_eq!(res.mime_type, "text/plain");
        assert!(res.markdown_content.contains("海报设计大师"));
        assert!(res.markdown_content.contains("[Content truncated at 30 KB limit]"));
    }

    #[tokio::test]
    async fn test_extract_binary_nul_detection() {
        let temp_path = std::env::temp_dir().join("omni_test_binary.bin");
        let mut file = File::create(&temp_path).unwrap();
        file.write_all(b"Header\x00BinaryStream123456789").unwrap();

        let config = OmniConfig::default();
        let res = OmniExtractor::extract(&temp_path, &config).await.unwrap();
        let _ = std::fs::remove_file(&temp_path);

        assert!(res.markdown_content.is_empty());
    }

    #[tokio::test]
    async fn test_user_sync_space_docx() {
        let candidates = [
            std::path::PathBuf::from("../../tests/work-folder/SPEEDY/PRIVATE/项目资料_新手教程_同步空间使用指南_V1.docx"),
            std::path::PathBuf::from("../../tests/work-folder/PRIVATE/项目资料_新手教程_同步空间使用指南_V1.docx"),
            std::path::PathBuf::from(r"F:\lilun\Desktop\项目资料_新手教程_同步空间使用指南_V1.docx"),
        ];
        let docx_path = candidates.into_iter().find(|p| p.exists());
        if let Some(path) = docx_path {
            let config = OmniConfig {
                max_document_ocr_items: 5,
                ..Default::default()
            };
            let res = OmniExtractor::extract(&path, &config).await.unwrap();
            println!("--- USER DOCX MARKDOWN CONTENT ---\n{}", res.markdown_content);
            assert!(res.markdown_content.contains("📷 **[图片内提取文字]**"), "DOCX should contain in-place image OCR replacement!");
            assert!(res.markdown_content.contains("网盘") || res.markdown_content.contains("历史版本"), "DOCX OCR should contain recognized image text!");
        }
    }

    #[tokio::test]
    async fn test_user_grammar_doc_and_docx() {
        let doc_candidates = [
            std::path::PathBuf::from("../../tests/work-folder/SPEEDY/PRIVATE/语法学习_初级_英语文法概述.doc"),
            std::path::PathBuf::from(r"F:\lilun\Desktop\语法学习_初级_英语文法概述.doc"),
        ];
        if let Some(doc_path) = doc_candidates.into_iter().find(|p| p.exists()) {
            let config = OmniConfig::default();
            let res = OmniExtractor::extract(&doc_path, &config).await.unwrap();
            assert!(!res.is_corrupted);
            assert!(!res.markdown_content.trim().is_empty());
            assert!(res.markdown_content.contains("基本句型") || res.markdown_content.contains("單句") || res.markdown_content.contains("Sentence"));
            assert_eq!(res.metadata.get("document").and_then(|d| d.get("extractor")).and_then(|e| e.as_str()), Some("anydoc"));
        }

        let docx_candidates = [
            std::path::PathBuf::from("../../tests/work-folder/SPEEDY/PRIVATE/语法学习_基础语法_单复句结构与高级句型详解.docx"),
            std::path::PathBuf::from(r"F:\lilun\Desktop\语法学习_基础语法_单复句结构与高级句型详解.docx"),
        ];
        if let Some(docx_path) = docx_candidates.into_iter().find(|p| p.exists()) {
            let config = OmniConfig::default();
            let res = OmniExtractor::extract(&docx_path, &config).await.unwrap();
            assert!(!res.is_corrupted);
            assert!(!res.markdown_content.trim().is_empty());
            assert!(res.markdown_content.contains("英文文法魔法师") || res.markdown_content.contains("基本句型"));
        }
    }

    #[tokio::test]
    async fn test_user_share_platform_docx() {
        let docx_candidates = [
            std::path::PathBuf::from("../../tests/work-folder/SPEEDY/PRIVATE/[文档]网盘内容管理工具_共享协作平台_2026-07-02.docx"),
            std::path::PathBuf::from(r"F:\lilun\Desktop\[文档]网盘内容管理工具_共享协作平台_2026-07-02.docx"),
        ];
        if let Some(docx_path) = docx_candidates.into_iter().find(|p| p.exists()) {
            let config = OmniConfig::default();
            let res = OmniExtractor::extract(&docx_path, &config).await.unwrap();
            assert!(!res.is_corrupted);
            assert!(!res.markdown_content.trim().is_empty());
        }
    }

    #[test]
    fn test_extract_pure_lyrics() {
        let raw = "[ti:海阔天空]\n[ar:Beyond]\n[al:乐与怒]\n[00:00.00]海阔天空 - Beyond\n[00:18.52]今天我 寒夜里看雪飘过\n[00:25.10]怀着冷却了的心窝漂远方\n[00:30.85]风雨里追赶 雾里分不清影踪\n[00:36.52]天空海阔你与我 可会变\n[02:15.00][03:40.00]原谅我这一生不羁放纵爱自由";
        let clean = extract_pure_lyrics(raw);
        assert!(!clean.contains("[ti:"));
        assert!(!clean.contains("[ar:"));
        assert!(!clean.contains("[00:18.52]"));
        assert!(!clean.contains("[02:15.00]"));
        assert!(clean.contains("今天我 寒夜里看雪飘过"));
        assert!(clean.contains("原谅我这一生不羁放纵爱自由"));
    }

    #[test]
    fn test_extract_clean_prompt_format_matrix() {
        // 1. A1111: strips negative and steps
        let a1111 = "score_9, 1girl\nNegative prompt: nsfw, nude\nSteps: 30, ...";
        let result = extract_clean_prompt(a1111, std::path::Path::new("test.png"));
        assert_eq!(result.trim(), "score_9, 1girl");
        assert!(!result.contains("nsfw"));

        // 2. ComfyUI API 溯源成功
        let comfy_api = r#"{
            "3": {"class_type": "KSampler", "inputs": {"positive": ["6", 0], "negative": ["7", 0]}},
            "6": {"class_type": "CLIPTextEncode", "inputs": {"text": "masterpiece, 1girl, smiling"}},
            "7": {"class_type": "CLIPTextEncode", "inputs": {"text": "nsfw, lowres"}}
        }"#;
        let res_comfy = extract_clean_prompt(comfy_api, std::path::Path::new("comfy.png"));
        assert_eq!(res_comfy.trim(), "masterpiece, 1girl, smiling");

        // 3. ComfyUI 无法溯源则 Unsupported 返回空
        let comfy_bad = r#"{"nodes": []}"#;
        let result = extract_clean_prompt(comfy_bad, std::path::Path::new("comfy.png"));
        assert!(result.is_empty(), "ComfyUI without positive node must be discarded");

        // 4. Midjourney 参数丢弃
        let mj = "beautiful landscape --ar 16:9 --v 6 --no people";
        let result = extract_clean_prompt(mj, std::path::Path::new("mj.png"));
        assert!(result.is_empty(), "Midjourney format must be discarded");

        // 5. 否定修饰过滤 (no nsfw, (nsfw:0.1))
        let neg_prompt = "masterpiece, 1girl, no nsfw, (nsfw:0.1), safe";
        let clean_neg = extract_clean_prompt(neg_prompt, std::path::Path::new("neg.png"));
        assert!(!clean_neg.contains("no nsfw"));
        assert!(!clean_neg.contains("0.1"));
        assert!(clean_neg.contains("masterpiece, 1girl"));

        // 6. NovelAI / Fooocus
        let novel = "masterpiece, best quality\nNegative prompt: lowres, bad anatomy";
        let result = extract_clean_prompt(novel, std::path::Path::new("novel.png"));
        assert_eq!(result.trim(), "masterpiece, best quality");
    }

    #[test]
    fn test_is_valid_text_comment() {
        // Gate F5: 9类边界样本单测
        // 1. 纯 ASCII 提示词（含 ASCII art 开头不被误剥离）
        assert!(is_valid_text_comment("masterpiece, best quality, 1girl, swimsuit"));
        assert!(is_valid_text_comment("ASCII art of a cyberpunk city, detailed"));
        assert!(is_valid_text_comment("UNICODE symbols in prompt"));

        // 2. 中文纯文本提示词
        assert!(is_valid_text_comment("杰作，高画质，美丽少女，海滩"));

        // 3. 日文纯文本提示词
        assert!(is_valid_text_comment("傑作、最高品質、少女、水着"));

        // 4. UNICODE\0 规范头
        assert!(is_valid_text_comment("UNICODE\0score_9, solo, 1girl"));

        // 5. ASCII\0 规范头
        assert!(is_valid_text_comment("ASCII\0\0\0masterpiece, 1girl"));
        assert!(is_valid_text_comment("UTF-8\0masterpiece, 1girl"));
        assert!(is_valid_text_comment("JIS\0masterpiece, 1girl"));

        // 6. 内部嵌入 NUL 字节（100% 拦截）
        assert!(!is_valid_text_comment("hello\0world"));
        assert!(!is_valid_text_comment("SONY\0\x01\x02\x03\x04\x05"));
        assert!(!is_valid_text_comment("\0\0\0\0\0\0\0\0"));
        assert!(!is_valid_text_comment("UNICODE\0\0\0\0"));

        // 7. Unicode 替换字符 \u{FFFD}：<= 1% 放行，> 1% 拦截
        let valid_fffd = format!("{} \u{FFFD}", "a".repeat(200));
        assert!(is_valid_text_comment(&valid_fffd));
        let invalid_fffd = format!("{} \u{FFFD} \u{FFFD}", "a".repeat(50));
        assert!(!is_valid_text_comment(&invalid_fffd));

        // 8. ExifTool (Binary data...) 占位符（100% 拦截）
        assert!(!is_valid_text_comment("(Binary data 4096 bytes, use -b option to extract)"));
        assert!(!is_valid_text_comment("Binary data 128 bytes"));

        // 9. 相机二进制乱码块 / 纯空白 / 过短（100% 拦截）
        assert!(!is_valid_text_comment("   "));
        assert!(!is_valid_text_comment("ab"));
        assert!(!is_valid_text_comment("valid\x00\x01text"));
        assert!(!is_valid_text_comment("valid\x07text"));
    }

    fn make_five_page_pdf(path: &std::path::Path) {
        use lopdf::{dictionary, Object};

        let mut doc = lopdf::Document::new();
        let pages_id = doc.new_object_id();
        let mut page_ids = Vec::new();
        for _ in 0..5 {
            let page_id = doc.new_object_id();
            doc.objects.insert(
                page_id,
                dictionary! {
                    "Type" => "Page",
                    "Parent" => pages_id,
                    "MediaBox" => vec![0.into(), 0.into(), 200.into(), 200.into()],
                }
                .into(),
            );
            page_ids.push(Object::Reference(page_id));
        }
        doc.objects.insert(
            pages_id,
            dictionary! {
                "Type" => "Pages",
                "Kids" => page_ids,
                "Count" => 5,
            }
            .into(),
        );
        let catalog_id = doc.new_object_id();
        doc.objects.insert(
            catalog_id,
            dictionary! { "Type" => "Catalog", "Pages" => pages_id }.into(),
        );
        doc.trailer.set("Root", Object::Reference(catalog_id));
        doc.save(path).expect("save fixture pdf");
    }

    #[test]
    fn test_extract_pages_slices_pdf_and_caps_beyond_total() {
        let mut src = std::env::temp_dir();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        src.push(format!("ff_extract_pages_fixture_{}_{}.pdf", std::process::id(), nanos));
        make_five_page_pdf(&src);

        // > 0：仅前 2 页
        let sliced = slice_pdf_first_n_pages(&src, 2).expect("slice should succeed");
        let sliced_doc = lopdf::Document::load(&sliced).expect("load sliced pdf");
        assert_eq!(sliced_doc.get_pages().len(), 2);
        let _ = std::fs::remove_file(&sliced);

        // <= 0 / -1：全本，不产生临时切片
        assert!(slice_pdf_first_n_pages(&src, -1).is_none());
        assert!(slice_pdf_first_n_pages(&src, 0).is_none());
        // 超过总页数：不切片，直接全本
        assert!(slice_pdf_first_n_pages(&src, 10).is_none());

        let _ = std::fs::remove_file(&src);
    }
}


#[cfg(test)]
mod resource_layout_extract_tests {
    use super::*;

    #[test]
    fn exiftool_layout_takes_precedence_over_system_path() {
        let base = std::env::temp_dir().join(format!("ff-exiftool-layout-{}", std::process::id()));
        let bundled_dir = base.join("resources").join("bin").join("exiftool");
        let fake_path_dir = base.join("fake_path");
        std::fs::create_dir_all(&bundled_dir).unwrap();
        std::fs::create_dir_all(&fake_path_dir).unwrap();

        let exe_name = if cfg!(target_os = "windows") { "exiftool.exe" } else { "exiftool" };
        let bundled_bin = bundled_dir.join(exe_name);
        let fake_path_bin = fake_path_dir.join(exe_name);
        std::fs::write(&bundled_bin, b"bundled").unwrap();
        std::fs::write(&fake_path_bin, b"fake-old-system").unwrap();

        let layout = omni_core::ResourceLayout::from_root(base.join("resources"));
        let resolved = resolve_exiftool_with_layout(Some(&layout)).expect("应命中随包 exiftool");
        assert_eq!(resolved, bundled_bin);

        let _ = std::fs::remove_dir_all(&base);
    }
}

#[cfg(test)]
mod structural_fidelity_tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn test_csv_header_extraction_and_row_count() {
        let csv = "OrderID,Customer Name,\"Total, USD\",Date\n1001,Acme Corp,1250.00,2026-03-01\n1002,Beta LLC,890.50,2026-03-02\n";
        let meta = parse_delimited_table_structure(csv, ',');
        let headers: Vec<String> = meta["headers"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect();
        assert_eq!(headers, vec!["OrderID", "Customer Name", "Total, USD", "Date"]);
        assert_eq!(meta["column_count"].as_u64(), Some(4));
        assert_eq!(meta["estimated_rows"].as_u64(), Some(2));
    }

    #[test]
    fn test_xlsx_multi_sheet_and_merged_banner_title_separation() {
        let mut xlsx_path = std::env::temp_dir();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        xlsx_path.push(format!("ff_ticket01_wb_{}_{}.xlsx", std::process::id(), nanos));

        {
            let file = File::create(&xlsx_path).expect("create xlsx");
            let mut zip = zip::ZipWriter::new(file);
            let opts = zip::write::SimpleFileOptions::default();

            zip.start_file("xl/workbook.xml", opts).unwrap();
            zip.write_all(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets>
    <sheet name="Q1预算汇总" sheetId="1" r:id="rId1"/>
    <sheet name="研发部明细" sheetId="2" r:id="rId2"/>
    <sheet name="市场部明细" sheetId="3" r:id="rId3"/>
  </sheets>
</workbook>"#
                    .as_bytes(),
            )
            .unwrap();

            zip.start_file("xl/_rels/workbook.xml.rels", opts).unwrap();
            zip.write_all(
                br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Target="worksheets/sheet1.xml"/>
  <Relationship Id="rId2" Target="worksheets/sheet2.xml"/>
  <Relationship Id="rId3" Target="worksheets/sheet3.xml"/>
</Relationships>"#,
            )
            .unwrap();

            zip.start_file("xl/sharedStrings.xml", opts).unwrap();
            zip.write_all(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <si><t>2026年第一季度各部门预算审批总表</t></si>
  <si><t>部门名称</t></si>
  <si><t>负责人</t></si>
  <si><t>预算金额</t></si>
  <si><t>研发部</t></si>
  <si><t>张三</t></si>
</sst>"#
                    .as_bytes(),
            )
            .unwrap();

            zip.start_file("xl/worksheets/sheet1.xml", opts).unwrap();
            zip.write_all(
                br#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row r="1"><c r="A1" t="s"><v>0</v></c></row>
    <row r="2"><c r="A2" t="s"><v>1</v></c><c r="B2" t="s"><v>2</v></c><c r="C2" t="s"><v>3</v></c></row>
    <row r="3"><c r="A3" t="s"><v>4</v></c><c r="B3" t="s"><v>5</v></c><c r="C3"><v>500000</v></c></row>
  </sheetData>
  <mergeCells count="1"><mergeCell ref="A1:C1"/></mergeCells>
</worksheet>"#,
            )
            .unwrap();

            zip.start_file("xl/worksheets/sheet2.xml", opts).unwrap();
            zip.write_all(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row r="1"><c r="A1" t="inlineStr"><is><t>项目</t></is></c><c r="B1" t="inlineStr"><is><t>金额</t></is></c></row>
  </sheetData>
</worksheet>"#
                    .as_bytes(),
            )
            .unwrap();

            zip.finish().unwrap();
        }

        let wb = extract_xlsx_workbook_structure(&xlsx_path).expect("extract xlsx structure");
        let sheets: Vec<String> = wb["sheet_names"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect();
        assert_eq!(sheets, vec!["Q1预算汇总", "研发部明细", "市场部明细"]);
        assert_eq!(
            wb["table_banner_title"].as_str(),
            Some("2026年第一季度各部门预算审批总表")
        );
        let headers: Vec<String> = wb["headers"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect();
        assert_eq!(headers, vec!["部门名称", "负责人", "预算金额"]);
        assert_eq!(wb["estimated_rows"].as_u64(), Some(1));

        let _ = std::fs::remove_file(&xlsx_path);
    }

    #[test]
    fn test_exiftool_stay_open_command_and_path_normalization() {
        // 严禁在 -stay_open True -@ - 协议中插入 `--`，否则 `-execute` 会被当作文件名导致永久死锁
        let cmd = build_exiftool_stay_open_command(r"D:\assets\sample_photo.afphoto");
        assert!(!cmd.contains("\n--\n"), "stay_open 命令不可包含 -- 分隔符");
        assert!(cmd.ends_with("-execute\n"));
        assert!(cmd.contains(r"D:\assets\sample_photo.afphoto"));

        // 拒绝相对路径、NUL、换行及 `-` 开头
        assert!(normalize_exiftool_path(Path::new("relative/sample.afphoto")).is_none());
        assert!(normalize_exiftool_path(Path::new("-evil.afphoto")).is_none());

        #[cfg(windows)]
        {
            let norm = normalize_exiftool_path(Path::new(r"\\?\D:\assets\sample_photo.afphoto"))
                .expect("Windows verbatim path should normalize");
            assert_eq!(norm, r"D:\assets\sample_photo.afphoto");
        }
    }

    #[test]
    fn test_build_magika_metadata_value_group_priority_and_extensions_normalization() {
        // 1) detected.group 非空且非 unknown 时严格保留（绝不被外部磁盘后缀污染）
        let detected_img = omni_core::FileTypeDetection {
            label: "png".to_string(),
            mime_type: "image/png".to_string(),
            group: "image".to_string(),
            description: "PNG image data".to_string(),
            score: 1.0,
            extensions: vec![
                " .PNG ".to_string(),
                "png".to_string(),
                "".to_string(),
                "   ".to_string(),
                "..APNG".to_string(),
                ".Png".to_string(),
            ],
            source: "magic_header".to_string(),
        };
        let val = build_magika_metadata_value(&detected_img);
        assert_eq!(val["label"], "png");
        assert_eq!(val["mime_type"], "image/png");
        assert_eq!(val["group"], "image");
        assert_eq!(val["score"], 1.0);
        assert_ne!(val["score"].as_f64().unwrap(), 0.995);
        assert_eq!(val["source"], "magic_header");
        assert_eq!(val["extensions"], serde_json::json!(["png", "apng"]));

        // 2) detected.group 为 "unknown" 或空串时，仅按 MIME 回退（显式传空 ext）
        let detected_unknown_group = omni_core::FileTypeDetection {
            label: "pdf".to_string(),
            mime_type: "application/pdf".to_string(),
            group: "unknown".to_string(),
            description: "PDF document".to_string(),
            score: 0.98,
            extensions: vec![".PDF".to_string()],
            source: "magika_onnx".to_string(),
        };
        let val_pdf = build_magika_metadata_value(&detected_unknown_group);
        assert_eq!(val_pdf["group"], "document");
        assert_eq!(val_pdf["extensions"], serde_json::json!(["pdf"]));

        let detected_empty_group = omni_core::FileTypeDetection {
            label: "txt".to_string(),
            mime_type: "text/plain".to_string(),
            group: "   ".to_string(),
            description: "Plain text".to_string(),
            score: 0.92,
            extensions: vec!["txt".to_string()],
            source: "magika_onnx".to_string(),
        };
        let val_txt = build_magika_metadata_value(&detected_empty_group);
        assert_eq!(val_txt["group"], "text");
    }

    #[test]
    fn test_resolve_media_routing_high_confidence_mime_beats_disguised_ext() {
        // AC-1: 伪装 .png 的纯文本（高置信 text/plain）不进入 is_image
        let fake_png_text = omni_core::FileTypeDetection {
            label: "txt".to_string(),
            mime_type: "text/plain".to_string(),
            group: "text".to_string(),
            description: "Plain text".to_string(),
            score: 0.96,
            extensions: vec!["txt".to_string()],
            source: "magika_onnx".to_string(),
        };
        assert_eq!(resolve_media_routing(&fake_png_text, "png"), (false, false, false));

        // AC-1: 伪装 .txt 的真实 PNG（高置信 image/png）正确进入 is_image
        let fake_txt_png = omni_core::FileTypeDetection {
            label: "png".to_string(),
            mime_type: "image/png".to_string(),
            group: "image".to_string(),
            description: "PNG image data".to_string(),
            score: 1.0,
            extensions: vec!["png".to_string()],
            source: "magic_header".to_string(),
        };
        assert_eq!(resolve_media_routing(&fake_txt_png, "txt"), (true, false, false));

        // 伪装 .mp3 的纯文本不进入 is_audio
        assert_eq!(resolve_media_routing(&fake_png_text, "mp3"), (false, false, false));

        // 低置信度或 application/octet-stream 时回退磁盘 ext
        let low_conf = omni_core::FileTypeDetection {
            label: "unknown".to_string(),
            mime_type: "application/octet-stream".to_string(),
            group: "unknown".to_string(),
            description: "Unknown".to_string(),
            score: 0.5,
            extensions: vec![],
            source: "extension_policy".to_string(),
        };
        assert_eq!(resolve_media_routing(&low_conf, "png"), (true, false, false));
        assert_eq!(resolve_media_routing(&low_conf, "mp4"), (false, true, false));
        assert_eq!(resolve_media_routing(&low_conf, "mp3"), (false, false, true));
    }

    #[tokio::test]
    async fn test_extract_with_detection_skips_second_detect_and_keeps_magika_ssot() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        // 构造伪装为 .png 的纯文本文件（使用 pid + 纳秒时间戳防并行测试竞态）
        let unique_ns = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let temp_path = std::env::temp_dir().join(format!(
            "omni_test_disguised_text_{}_{}.png",
            std::process::id(),
            unique_ns
        ));
        {
            let mut file = File::create(&temp_path).unwrap();
            writeln!(file, "这是一段伪装为 png 后缀的纯文本内容 Hello Magika SSOT").unwrap();
        }

        let detect_calls = AtomicUsize::new(0);
        // 模拟上游 /api/perceive 第 1 步仅调用 1 次 detect_file_type
        let pre_detected = {
            detect_calls.fetch_add(1, Ordering::SeqCst);
            omni_core::FileTypeDetection {
                label: "txt".to_string(),
                mime_type: "text/plain".to_string(),
                group: "text".to_string(),
                description: "Plain text".to_string(),
                score: 0.94,
                extensions: vec![".TXT".to_string(), "txt".to_string()],
                source: "magika_onnx".to_string(),
            }
        };

        let mut config = OmniConfig::default();
        config.enable_image_ocr = false;

        let res = OmniExtractor::extract_with_detector(
            &temp_path,
            &config,
            Some(pre_detected),
            |_| {
                detect_calls.fetch_add(1, Ordering::SeqCst);
                panic!("pre_detected 为 Some 时严禁触发第二次 detect_file_type");
            },
        )
        .await
        .expect("extract_with_detection should succeed");

        let _ = std::fs::remove_file(&temp_path);

        // AC-2: detect_file_type 全链路总调用次数严格 === 1
        assert_eq!(detect_calls.load(Ordering::SeqCst), 1);
        // AC-1: 伪装 .png 纯文本不入 is_image（无 image 元数据，成功提取纯文本正文）
        assert!(res.metadata.get("image").is_none());
        assert!(res.markdown_content.contains("Hello Magika SSOT"));
        assert_eq!(res.metadata["magika"]["group"], "text");
        assert_eq!(res.metadata["magika"]["extensions"], serde_json::json!(["txt"]));
        assert_ne!(res.metadata["magika"]["score"].as_f64().unwrap(), 0.995);
    }

    #[test]
    fn t03_lnk_one_hop_pe_produces_target_kind_without_pro() {
        let base = std::env::temp_dir().join(format!("omni_t03_lnk_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        // Build a synthetic minimal PE `.exe` with `.rsrc` VS_VERSIONINFO
        let rsrc_offset = 1024usize;
        let rsrc_vaddr = 0x0001_0000u32;
        let mut vs_payload = Vec::new();
        for (k, v) in [
            ("FileDescription", "Demo Desktop App"),
            ("ProductName", "DemoApp"),
        ] {
            for ch in k.encode_utf16() {
                vs_payload.extend_from_slice(&ch.to_le_bytes());
            }
            vs_payload.extend_from_slice(&[0, 0, 0, 0]);
            for ch in v.encode_utf16() {
                vs_payload.extend_from_slice(&ch.to_le_bytes());
            }
            vs_payload.extend_from_slice(&[0, 0]);
        }
        let mut rsrc = vec![0u8; 88 + vs_payload.len()];
        rsrc[14..16].copy_from_slice(&1u16.to_le_bytes());
        rsrc[16..20].copy_from_slice(&16u32.to_le_bytes());
        rsrc[20..24].copy_from_slice(&(0x8000_0000u32 | 24u32).to_le_bytes());
        rsrc[24 + 14..24 + 16].copy_from_slice(&1u16.to_le_bytes());
        rsrc[24 + 16..24 + 20].copy_from_slice(&1u32.to_le_bytes());
        rsrc[24 + 20..24 + 24].copy_from_slice(&(0x8000_0000u32 | 48u32).to_le_bytes());
        rsrc[48 + 14..48 + 16].copy_from_slice(&1u16.to_le_bytes());
        rsrc[48 + 16..48 + 20].copy_from_slice(&1033u32.to_le_bytes());
        rsrc[48 + 20..48 + 24].copy_from_slice(&72u32.to_le_bytes());
        rsrc[72..76].copy_from_slice(&(rsrc_vaddr + 88).to_le_bytes());
        rsrc[76..80].copy_from_slice(&(vs_payload.len() as u32).to_le_bytes());
        rsrc[88..].copy_from_slice(&vs_payload);

        let mut pe = vec![0u8; rsrc_offset + rsrc.len()];
        pe[0..2].copy_from_slice(b"MZ");
        pe[60..64].copy_from_slice(&0x80u32.to_le_bytes());
        pe[0x80..0x84].copy_from_slice(b"PE\0\0");
        pe[0x80 + 6..0x80 + 8].copy_from_slice(&1u16.to_le_bytes());
        pe[0x80 + 20..0x80 + 22].copy_from_slice(&0u16.to_le_bytes());
        let sec_off = 0x80 + 24;
        pe[sec_off..sec_off + 8].copy_from_slice(b".rsrc\0\0\0");
        pe[sec_off + 12..sec_off + 16].copy_from_slice(&rsrc_vaddr.to_le_bytes());
        pe[sec_off + 16..sec_off + 20].copy_from_slice(&(rsrc.len() as u32).to_le_bytes());
        pe[sec_off + 20..sec_off + 24].copy_from_slice(&(rsrc_offset as u32).to_le_bytes());
        pe[rsrc_offset..].copy_from_slice(&rsrc);

        let exe_path = base.join("demo.exe");
        std::fs::write(&exe_path, &pe).unwrap();

        // Build `.lnk` pointing to `exe_path`
        let mut lnk = vec![0u8; 76];
        lnk[0..4].copy_from_slice(&0x4Cu32.to_le_bytes());
        lnk[4..20].copy_from_slice(&[
            0x01, 0x14, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0xC0, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x46,
        ]);
        let flags: u32 = (1 << 1) | (1 << 2) | (1 << 7);
        lnk[20..24].copy_from_slice(&flags.to_le_bytes());
        let target_bytes = format!("{}\0", exe_path.to_string_lossy()).into_bytes();
        let li_hdr_size = 28u32;
        let li_size = li_hdr_size + target_bytes.len() as u32;
        let mut li = vec![0u8; li_size as usize];
        li[0..4].copy_from_slice(&li_size.to_le_bytes());
        li[4..8].copy_from_slice(&li_hdr_size.to_le_bytes());
        li[8..12].copy_from_slice(&1u32.to_le_bytes());
        li[16..20].copy_from_slice(&li_hdr_size.to_le_bytes());
        li[li_hdr_size as usize..].copy_from_slice(&target_bytes);
        lnk.extend_from_slice(&li);
        let desc_u16: Vec<u16> = "Demo Shortcut".encode_utf16().collect();
        lnk.extend_from_slice(&(desc_u16.len() as u16).to_le_bytes());
        for ch in desc_u16 {
            lnk.extend_from_slice(&ch.to_le_bytes());
        }

        let lnk_path = base.join("Demo.lnk");
        std::fs::write(&lnk_path, &lnk).unwrap();

        let meta = extract_file_provenance_meta(&lnk_path, None);
        let json = serde_json::to_value(&meta).unwrap();
        let _ = std::fs::remove_dir_all(&base);

        assert_eq!(meta.provenance_status, "ok");
        assert_eq!(meta.target_program.as_deref(), Some("demo.exe"));
        assert_eq!(meta.shortcut_description.as_deref(), Some("Demo Shortcut"));
        assert_eq!(meta.target_kind.as_deref(), Some("pe_exe"));
        assert_eq!(meta.file_description.as_deref(), Some("Demo Desktop App"));
        assert_eq!(meta.product_name.as_deref(), Some("DemoApp"));
        assert_eq!(json["targetKind"], "pe_exe");
    }
}
