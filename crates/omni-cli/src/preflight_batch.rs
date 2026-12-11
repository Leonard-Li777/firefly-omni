//! 单源只读批量预检模块（`firefly-omni --preflight-batch <req.json> --output <res.json>`）
//!
//! 严格遵循 Spec v1.9 §3.4 冻结契约：
//! - 由 `main()` 首行短路调用，严禁初始化 Tokio/HTTP/SQLite/ORT/GPU/单实例锁；
//! - 全程只读、禁止 `mmap`、零解密（不接触任何密钥材料、不读取加密 `semantic.pack`）；
//! - 诊断日志仅写 `stderr`，结果 JSON 写入 `--output`（体积严格 `<= 1 MiB`）；
//! - 复用 `omni_core::plugin_dir::validate_physical_dir_files` 与
//!   `omni_core::ffp_crypto::parse_v2_header_with_file_size` 达成真正单源门禁。

use omni_core::ffp_crypto::{
    parse_v2_header_with_file_size, FfpError, LOCAL_KEY_EPOCH, MAX_V2_HEADER_LEN,
    MIN_V2_HEADER_LEN, TAG_LEN,
};
use omni_core::plugin_dir::{
    builtin_expected_slot, canonicalize_existing_dir, validate_physical_dir_files,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

/// `--output` 响应 JSON 硬体积上限（1 MiB）
pub const MAX_OUTPUT_JSON_BYTES: usize = 1_048_576;
/// 单文件 `vocab_v.meta.json` 读取上限（64 MiB，防畸形输入 OOM）
const MAX_VOCAB_META_BYTES: u64 = 64 * 1024 * 1024;
/// `.ffpc` 递归扫描最大深度
const MAX_FFPC_SCAN_DEPTH: usize = 4;
/// 视觉词表标准向量维度
const VISUAL_VOCAB_EMBED_DIM: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PreflightHashPolicy {
    #[default]
    Strict,
    AllowOutdatedOffline,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PreflightCompatState {
    Current,
    CompatibleOutdated,
    Incompatible,
    RequestInvalid,
}

impl PreflightCompatState {
    fn rank(self) -> u8 {
        match self {
            Self::Current => 0,
            Self::CompatibleOutdated => 1,
            Self::Incompatible => 2,
            Self::RequestInvalid => 3,
        }
    }

    fn merge(self, other: Self) -> Self {
        if other.rank() > self.rank() {
            other
        } else {
            self
        }
    }

    fn is_ok(self) -> bool {
        matches!(self, Self::Current | Self::CompatibleOutdated)
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreflightVisualVocabExpected {
    #[serde(default)]
    pub encoder_id: Option<u32>,
    #[serde(default)]
    pub expected_schema_version: Option<u32>,
    #[serde(default)]
    pub expected_domain_order_version: Option<u32>,
    #[serde(default)]
    pub expected_bake_revision: Option<u32>,
    #[serde(default)]
    pub min_bake_revision: Option<u32>,
    #[serde(default)]
    pub encoder_digest_prefix: Option<String>,
    #[serde(default)]
    pub recommended_matrix_sha256: Option<String>,
    #[serde(default)]
    pub recommended_meta_sha256: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreflightBatchItem {
    pub resource_id: String,
    pub dir: String,
    #[serde(default)]
    pub capability_slot: Option<String>,
    #[serde(default)]
    pub required_file_groups: Vec<Vec<String>>,
    #[serde(default)]
    pub min_primary_file_bytes: u64,
    #[serde(default)]
    pub visual_vocab_expected: Option<PreflightVisualVocabExpected>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreflightBatchRequest {
    #[serde(default)]
    pub hash_policy: PreflightHashPolicy,
    #[serde(default)]
    pub plugins_root: Option<String>,
    #[serde(default)]
    pub items: Vec<PreflightBatchItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreflightItemResult {
    pub resource_id: String,
    pub ok: bool,
    pub compat_state: PreflightCompatState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnostic_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreflightBatchResponse {
    pub overall_compat_state: PreflightCompatState,
    pub results: Vec<PreflightItemResult>,
}

#[derive(Debug, Deserialize)]
struct VocabMetaLite {
    schema_version: u32,
    bake_revision: u32,
    encoder_id: u32,
    encoder_digest: String,
    embed_dim: usize,
    dtype: String,
    count: usize,
    matrix_file: String,
    matrix_sha256: String,
    #[serde(default)]
    domain_order_version: Option<u32>,
    #[serde(default)]
    entries: Vec<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct ReadyMarkerLite {
    #[serde(rename = "visualVocab")]
    visual_vocab: Option<ReadyVisualVocabLite>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReadyVisualVocabLite {
    encoder_id: Option<u32>,
    bake_revision: Option<u32>,
    schema_version: Option<u32>,
    encoder_digest: Option<String>,
    matrix_sha256: Option<String>,
    meta_sha256: Option<String>,
}

/// 在 `main()` 首行拦截 `--preflight-batch`，返回 `Some(exit_code)` 表示已处理并应立即退出。
/// 若参数中包含 `--help`/`-h` 或不包含 `--preflight-batch`，返回 `None` 交由常规 CLI 处理。
pub fn try_run_from_env_args() -> Option<i32> {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    try_run_from_args(&args)
}

pub fn try_run_from_args(args: &[OsString]) -> Option<i32> {
    let mut has_preflight = false;
    let mut has_help = false;
    let mut req_path: Option<PathBuf> = None;
    let mut out_path: Option<PathBuf> = None;

    let mut idx = 0usize;
    while idx < args.len() {
        let arg = args[idx].to_string_lossy();
        if arg == "--help" || arg == "-h" {
            has_help = true;
        } else if arg == "--preflight-batch" {
            has_preflight = true;
            if idx + 1 < args.len() {
                let next = args[idx + 1].to_string_lossy();
                if !next.starts_with("--") {
                    req_path = Some(PathBuf::from(&args[idx + 1]));
                    idx += 1;
                }
            }
        } else if let Some(val) = arg.strip_prefix("--preflight-batch=") {
            has_preflight = true;
            if !val.is_empty() {
                req_path = Some(PathBuf::from(val));
            }
        } else if arg == "--output" {
            if idx + 1 < args.len() {
                let next = args[idx + 1].to_string_lossy();
                if !next.starts_with("--") {
                    out_path = Some(PathBuf::from(&args[idx + 1]));
                    idx += 1;
                }
            }
        } else if let Some(val) = arg.strip_prefix("--output=") {
            if !val.is_empty() {
                out_path = Some(PathBuf::from(val));
            }
        }
        idx += 1;
    }

    if !has_preflight || has_help {
        return None;
    }

    let Some(req) = req_path else {
        eprintln!("[preflight-batch] 缺少 --preflight-batch <req.json> 参数");
        return Some(2);
    };
    let Some(out) = out_path else {
        eprintln!("[preflight-batch] 缺少 --output <res.json> 参数");
        return Some(2);
    };

    match run_preflight_batch_file(&req, &out) {
        Ok(()) => Some(0),
        Err(err) => {
            eprintln!("[preflight-batch] 执行失败: {err}");
            Some(2)
        }
    }
}

/// 从请求文件读取 JSON、执行批量只读预检，并将 <= 1 MiB 的结果 JSON 写入输出文件。
pub fn run_preflight_batch_file(req_path: &Path, out_path: &Path) -> Result<(), String> {
    let raw = fs::read_to_string(req_path)
        .map_err(|e| format!("读取请求文件 {} 失败: {e}", req_path.display()))?;
    let req: PreflightBatchRequest = serde_json::from_str(&raw)
        .map_err(|e| format!("解析请求 JSON 失败: {e}"))?;

    let mut resp = evaluate_preflight_batch(&req);
    let bytes = serialize_bounded_response(&mut resp)?;
    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("创建输出目录 {} 失败: {e}", parent.display()))?;
        }
    }
    fs::write(out_path, bytes)
        .map_err(|e| format!("写入输出文件 {} 失败: {e}", out_path.display()))?;
    Ok(())
}

fn serialize_bounded_response(resp: &mut PreflightBatchResponse) -> Result<Vec<u8>, String> {
    let bytes = serde_json::to_vec(resp).map_err(|e| format!("序列化响应失败: {e}"))?;
    if bytes.len() <= MAX_OUTPUT_JSON_BYTES {
        return Ok(bytes);
    }
    for item in &mut resp.results {
        if let Some(ref mut msg) = item.message {
            if msg.chars().count() > 128 {
                let truncated: String = msg.chars().take(125).collect();
                *msg = format!("{truncated}...");
            }
        }
    }
    let bytes = serde_json::to_vec(resp).map_err(|e| format!("序列化响应失败: {e}"))?;
    if bytes.len() <= MAX_OUTPUT_JSON_BYTES {
        return Ok(bytes);
    }
    for item in &mut resp.results {
        item.message = None;
    }
    let bytes = serde_json::to_vec(resp).map_err(|e| format!("序列化响应失败: {e}"))?;
    if bytes.len() <= MAX_OUTPUT_JSON_BYTES {
        return Ok(bytes);
    }
    Err(format!(
        "输出 JSON 体积 {} 超过硬上限 {} 字节",
        bytes.len(),
        MAX_OUTPUT_JSON_BYTES
    ))
}

/// 纯函数批量预检入口（供 CLI 与 Rust 单元/集成测试直接调用）
pub fn evaluate_preflight_batch(req: &PreflightBatchRequest) -> PreflightBatchResponse {
    let canon_root_res: Option<Result<PathBuf, String>> = req
        .plugins_root
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(|root| canonicalize_existing_dir(Path::new(root)));

    let mut overall = if matches!(canon_root_res, Some(Err(_))) {
        PreflightCompatState::RequestInvalid
    } else {
        PreflightCompatState::Current
    };
    let mut results = Vec::with_capacity(req.items.len());

    for item in &req.items {
        let res = match &canon_root_res {
            Some(Err(root_err)) => make_result(
                &item.resource_id,
                PreflightCompatState::RequestInvalid,
                Some("PREFLIGHT_REQUEST_INVALID"),
                Some(format!("pluginsRoot 无效: {root_err}")),
            ),
            Some(Ok(canon_root)) => evaluate_single_item(item, req.hash_policy, Some(canon_root)),
            None => evaluate_single_item(item, req.hash_policy, None),
        };
        overall = overall.merge(res.compat_state);
        results.push(res);
    }

    PreflightBatchResponse {
        overall_compat_state: overall,
        results,
    }
}

fn make_result(
    resource_id: &str,
    compat_state: PreflightCompatState,
    diagnostic_code: Option<&str>,
    message: Option<String>,
) -> PreflightItemResult {
    PreflightItemResult {
        resource_id: resource_id.to_string(),
        ok: compat_state.is_ok(),
        compat_state,
        diagnostic_code: diagnostic_code.map(|s| s.to_string()),
        message,
    }
}

fn evaluate_single_item(
    item: &PreflightBatchItem,
    hash_policy: PreflightHashPolicy,
    canon_plugins_root: Option<&Path>,
) -> PreflightItemResult {
    let rid = item.resource_id.trim();
    if rid.is_empty() || item.dir.trim().is_empty() {
        return make_result(
            &item.resource_id,
            PreflightCompatState::RequestInvalid,
            Some("PREFLIGHT_REQUEST_INVALID"),
            Some("resourceId 或 dir 为空".to_string()),
        );
    }

    // 1. 不依赖磁盘的静态强前置校验（优先于目录存在性/越界检查，严格维持 request_invalid > incompatible 优先级）
    let static_is_visual =
        item.visual_vocab_expected.is_some() || matches!(rid, "chinese-clip" | "mobile-clip");
    let validated_vocab_expected = if static_is_visual {
        match validate_visual_vocab_expected(item.visual_vocab_expected.as_ref()) {
            Ok(v) => Some(v),
            Err(reason) => {
                return make_result(
                    rid,
                    PreflightCompatState::RequestInvalid,
                    Some("PREFLIGHT_REQUEST_INVALID"),
                    Some(reason),
                );
            }
        }
    } else {
        None
    };

    let raw_dir = PathBuf::from(&item.dir);
    let canon_dir = match canonicalize_existing_dir(&raw_dir) {
        Ok(d) => d,
        Err(e) => {
            return make_result(
                rid,
                PreflightCompatState::Incompatible,
                Some("PHYSICAL_DIR_MISSING"),
                Some(e),
            );
        }
    };

    if let Some(root) = canon_plugins_root {
        if !canon_dir.starts_with(root) || canon_dir == root {
            return make_result(
                rid,
                PreflightCompatState::Incompatible,
                Some("PATH_ESCAPE_REJECTED"),
                Some(format!(
                    "目标目录越界，未落于 pluginsRoot 之下: {}",
                    canon_dir.display()
                )),
            );
        }
    }

    // 1b. 磁盘证据强前置：若目录中存在 vocab_v.* 但调用方未提供 visualVocabExpected -> request_invalid
    let has_disk_vocab = canon_dir.join("vocab_v.meta.json").is_file()
        || canon_dir.join("vocab_v.f16").is_file();
    if has_disk_vocab && validated_vocab_expected.is_none() {
        return make_result(
            rid,
            PreflightCompatState::RequestInvalid,
            Some("PREFLIGHT_REQUEST_INVALID"),
            Some("目录含视觉词表 vocab_v.* 但请求缺少 visualVocabExpected 契约".to_string()),
        );
    }

    // 2. 复用 omni_core::plugin_dir::validate_physical_dir_files 物理门禁
    if let Err(err) = validate_physical_dir_files(
        rid,
        &canon_dir,
        &item.required_file_groups,
        item.min_primary_file_bytes,
    ) {
        return make_result(
            rid,
            PreflightCompatState::Incompatible,
            Some("PHYSICAL_FILES_INVALID"),
            Some(err),
        );
    }

    // 3. 复用 ffp_crypto 零解密 v2 Header 校验（扫描目录内所有 .ffpc 容器）
    let ffpc_files = match collect_ffpc_files(&canon_dir) {
        Ok(list) => list,
        Err(err) => {
            return make_result(
                rid,
                PreflightCompatState::Incompatible,
                Some("PATH_ESCAPE_REJECTED"),
                Some(err),
            );
        }
    };
    let expected_slot = item
        .capability_slot
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| builtin_expected_slot(rid));
    for ffpc_path in &ffpc_files {
        if let Err((code, msg)) = verify_ffpc_header_readonly(ffpc_path, rid, expected_slot) {
            return make_result(rid, PreflightCompatState::Incompatible, Some(code), Some(msg));
        }
    }

    // 4. 视觉词表 Stage A/B 自洽 + 单调版本方向校验（零 mmap、零 SQLite）
    if let Some(exp) = validated_vocab_expected {
        return verify_visual_vocab_readonly(rid, &canon_dir, &exp, hash_policy);
    }

    make_result(rid, PreflightCompatState::Current, None, None)
}

#[derive(Debug)]
struct ValidatedVisualExpected {
    encoder_id: u32,
    expected_bake_revision: u32,
    min_bake_revision: u32,
    encoder_digest_prefix: String,
    recommended_matrix_sha256: Option<String>,
    recommended_meta_sha256: Option<String>,
}

fn is_valid_lowercase_hex_prefix_16(s: &str) -> bool {
    s.len() >= 16 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn validate_visual_vocab_expected(
    raw: Option<&PreflightVisualVocabExpected>,
) -> Result<ValidatedVisualExpected, String> {
    let Some(exp) = raw else {
        return Err("视觉资源缺少 visualVocabExpected 契约".to_string());
    };
    let Some(encoder_id) = exp.encoder_id else {
        return Err("visualVocabExpected 缺少 encoderId".to_string());
    };
    if encoder_id == 0 {
        return Err("visualVocabExpected.encoderId 不能为 0".to_string());
    }
    if exp.expected_schema_version != Some(2) {
        return Err(format!(
            "visualVocabExpected.expectedSchemaVersion 必须为 2 (actual={:?})",
            exp.expected_schema_version
        ));
    }
    if exp.expected_domain_order_version != Some(2) {
        return Err(format!(
            "visualVocabExpected.expectedDomainOrderVersion 必须为 2 (actual={:?})",
            exp.expected_domain_order_version
        ));
    }
    let Some(expected_bake_revision) = exp.expected_bake_revision else {
        return Err("visualVocabExpected 缺少 expectedBakeRevision".to_string());
    };
    let Some(min_bake_revision) = exp.min_bake_revision else {
        return Err("visualVocabExpected 缺少 minBakeRevision".to_string());
    };
    if min_bake_revision == 0 || expected_bake_revision == 0 {
        return Err(format!(
            "visualVocabExpected 修订号必须 > 0 (min={min_bake_revision}, expected={expected_bake_revision})"
        ));
    }
    if min_bake_revision > expected_bake_revision {
        return Err(format!(
            "visualVocabExpected.minBakeRevision ({min_bake_revision}) > expectedBakeRevision ({expected_bake_revision})"
        ));
    }
    let Some(prefix) = exp.encoder_digest_prefix.as_deref() else {
        return Err("visualVocabExpected 缺少 encoderDigestPrefix".to_string());
    };
    if !is_valid_lowercase_hex_prefix_16(prefix) {
        return Err(format!(
            "visualVocabExpected.encoderDigestPrefix 非法（须 >= 16 位小写 hex，len={}）",
            prefix.len()
        ));
    }
    let Some(rec_matrix) = exp.recommended_matrix_sha256.as_deref().map(str::trim) else {
        return Err("visualVocabExpected 缺少 recommendedMatrixSha256".to_string());
    };
    if !is_valid_sha256_hex(rec_matrix) {
        return Err("visualVocabExpected.recommendedMatrixSha256 须为 64 位 hex".to_string());
    }
    let Some(rec_meta) = exp.recommended_meta_sha256.as_deref().map(str::trim) else {
        return Err("visualVocabExpected 缺少 recommendedMetaSha256".to_string());
    };
    if !is_valid_sha256_hex(rec_meta) {
        return Err("visualVocabExpected.recommendedMetaSha256 须为 64 位 hex".to_string());
    }
    Ok(ValidatedVisualExpected {
        encoder_id,
        expected_bake_revision,
        min_bake_revision,
        encoder_digest_prefix: prefix.to_string(),
        recommended_matrix_sha256: Some(rec_matrix.to_string()),
        recommended_meta_sha256: Some(rec_meta.to_string()),
    })
}

fn collect_ffpc_files(canon_dir: &Path) -> Result<Vec<PathBuf>, String> {
    let mut found = BTreeSet::new();
    scan_ffpc_recursive(canon_dir, canon_dir, 0, &mut found)?;
    Ok(found.into_iter().collect())
}

fn scan_ffpc_recursive(
    canon_root: &Path,
    dir: &Path,
    depth: usize,
    out: &mut BTreeSet<PathBuf>,
) -> Result<(), String> {
    if depth > MAX_FFPC_SCAN_DEPTH {
        return Ok(());
    }
    let entries = fs::read_dir(dir)
        .map_err(|e| format!("读取目录 {} 失败: {e}", dir.display()))?;
    for entry_res in entries {
        let entry = entry_res.map_err(|e| format!("遍历目录项失败: {e}"))?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| format!("读取路径元数据失败 {}: {e}", path.display()))?;
        let canon = fs::canonicalize(&path)
            .map_err(|e| format!("规范化路径失败 {}: {e}", path.display()))?;
        if !canon.starts_with(canon_root) {
            return Err(format!(
                "检测到越界符号链接逃逸目录: {} -> {}",
                path.display(),
                canon.display()
            ));
        }
        if meta.file_type().is_dir() || (meta.file_type().is_symlink() && canon.is_dir()) {
            scan_ffpc_recursive(canon_root, &canon, depth + 1, out)?;
        } else if canon
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("ffpc"))
        {
            out.insert(canon);
        }
    }
    Ok(())
}

/// 零解密校验 `.ffpc` v2 Header（仅读取前 `<= 178B` + `file_size`，不读取正文、不接触密钥）
fn verify_ffpc_header_readonly(
    path: &Path,
    resource_id: &str,
    expected_slot: Option<&str>,
) -> Result<(), (&'static str, String)> {
    let mut file = File::open(path)
        .map_err(|e| ("FFPC_HEADER_INVALID", format!("打开 .ffpc 失败: {e}")))?;
    let file_size = file
        .metadata()
        .map_err(|e| ("FFPC_HEADER_INVALID", format!("读取 .ffpc 元数据失败: {e}")))?
        .len();

    let min_container_bytes = (MIN_V2_HEADER_LEN + TAG_LEN) as u64;
    if file_size < min_container_bytes {
        return Err((
            "FFPC_HEADER_INVALID",
            format!(
                ".ffpc 容器体积 {file_size} 小于最小合法容器下限 {min_container_bytes} 字节"
            ),
        ));
    }

    let to_read = (file_size as usize).min(MAX_V2_HEADER_LEN);
    let mut buf = [0u8; MAX_V2_HEADER_LEN];
    let mut read_total = 0usize;
    while read_total < to_read {
        let n = file
            .read(&mut buf[read_total..to_read])
            .map_err(|e| ("FFPC_HEADER_INVALID", format!("读取 .ffpc Header 失败: {e}")))?;
        if n == 0 {
            break;
        }
        read_total += n;
    }

    let header = parse_v2_header_with_file_size(&buf[..read_total], file_size).map_err(|e| {
        let code = match e {
            FfpError::UnsupportedVersion(_) => "FFPC_FORMAT_VERSION_UNSUPPORTED",
            _ => "FFPC_HEADER_INVALID",
        };
        (code, format!("FFPC v2 Header 校验失败: {e}"))
    })?;

    // 校验 resource_id_hash (SHA-256 前 16 字节)
    let expected_rid_hash = Sha256::digest(resource_id.as_bytes());
    if header.resource_id_hash != &expected_rid_hash[..16] {
        return Err((
            "FFPC_RESOURCE_ID_MISMATCH",
            format!("FFPC Header resource_id_hash 与 {resource_id} 不匹配"),
        ));
    }

    // 校验 slot
    if let Some(exp_slot) = expected_slot {
        if header.slot != exp_slot {
            return Err((
                "FFPC_SLOT_MISMATCH",
                format!(
                    "FFPC Header slot 失配: actual={}, expected={exp_slot}",
                    header.slot
                ),
            ));
        }
    }

    // 校验 key_epoch 方向（区分过旧与过新）
    let local_epoch = LOCAL_KEY_EPOCH as u32;
    if header.key_epoch < local_epoch {
        return Err((
            "FFPC_KEY_EPOCH_TOO_OLD",
            format!(
                "FFPC key_epoch 过旧: container={}, local={local_epoch}",
                header.key_epoch
            ),
        ));
    }
    if header.key_epoch > local_epoch {
        return Err((
            "FFPC_KEY_EPOCH_TOO_NEW",
            format!(
                "FFPC key_epoch 过新: container={}, local={local_epoch}",
                header.key_epoch
            ),
        ));
    }

    Ok(())
}

fn sha256_file_streaming(path: &Path) -> Result<(String, u64), String> {
    let mut file = File::open(path).map_err(|e| format!("打开文件失败: {e}"))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65_536];
    let mut total = 0u64;
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("读取文件失败: {e}"))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok((hex::encode(hasher.finalize()), total))
}

fn ensure_contained_file(canon_dir: &Path, file_name: &str) -> Result<PathBuf, (&'static str, String)> {
    let candidate = canon_dir.join(file_name);
    let canon = fs::canonicalize(&candidate).map_err(|e| {
        (
            "VISUAL_VOCAB_MISSING",
            format!("视觉词表文件 {file_name} 缺失或不可访问: {e}"),
        )
    })?;
    if !canon.starts_with(canon_dir) || !canon.is_file() {
        return Err((
            "PATH_ESCAPE_REJECTED",
            format!("视觉词表文件 {file_name} 越界或非常规文件"),
        ));
    }
    Ok(canon)
}

/// 视觉词表 Stage A/B 磁盘自洽与单调版本方向校验（零 mmap、零 SQLite）
fn verify_visual_vocab_readonly(
    resource_id: &str,
    canon_dir: &Path,
    exp: &ValidatedVisualExpected,
    hash_policy: PreflightHashPolicy,
) -> PreflightItemResult {
    let meta_path = match ensure_contained_file(canon_dir, "vocab_v.meta.json") {
        Ok(p) => p,
        Err((code, msg)) => {
            return make_result(
                resource_id,
                PreflightCompatState::Incompatible,
                Some(code),
                Some(msg),
            );
        }
    };
    let meta_size = match fs::metadata(&meta_path) {
        Ok(m) => m.len(),
        Err(e) => {
            return make_result(
                resource_id,
                PreflightCompatState::Incompatible,
                Some("VISUAL_VOCAB_CORRUPT"),
                Some(format!("读取 vocab_v.meta.json 元数据失败: {e}")),
            );
        }
    };
    if meta_size == 0 || meta_size > MAX_VOCAB_META_BYTES {
        return make_result(
            resource_id,
            PreflightCompatState::Incompatible,
            Some("VISUAL_VOCAB_CORRUPT"),
            Some(format!("vocab_v.meta.json 体积异常: {meta_size}")),
        );
    }
    let meta_bytes = match fs::read(&meta_path) {
        Ok(b) => b,
        Err(e) => {
            return make_result(
                resource_id,
                PreflightCompatState::Incompatible,
                Some("VISUAL_VOCAB_CORRUPT"),
                Some(format!("读取 vocab_v.meta.json 失败: {e}")),
            );
        }
    };

    // Stage A: schema_version 嗅探
    let raw_val: serde_json::Value = match serde_json::from_slice(&meta_bytes) {
        Ok(v) => v,
        Err(e) => {
            return make_result(
                resource_id,
                PreflightCompatState::Incompatible,
                Some("VISUAL_VOCAB_CORRUPT"),
                Some(format!("vocab_v.meta.json 非合法 JSON: {e}")),
            );
        }
    };
    match raw_val.get("schema_version").and_then(|v| v.as_u64()) {
        Some(2) => {}
        Some(sv) if sv < 2 => {
            return make_result(
                resource_id,
                PreflightCompatState::Incompatible,
                Some("VISUAL_VOCAB_SCHEMA_TOO_OLD"),
                Some(format!("vocab_v schema_version={sv} 过旧（要求 2）")),
            );
        }
        Some(sv) => {
            return make_result(
                resource_id,
                PreflightCompatState::Incompatible,
                Some("VISUAL_VOCAB_SCHEMA_TOO_NEW"),
                Some(format!("vocab_v schema_version={sv} 过新（要求 2）")),
            );
        }
        None => {
            return make_result(
                resource_id,
                PreflightCompatState::Incompatible,
                Some("VISUAL_VOCAB_CORRUPT"),
                Some("vocab_v.meta.json 缺少合法整数 schema_version".to_string()),
            );
        }
    }

    let meta: VocabMetaLite = match serde_json::from_slice(&meta_bytes) {
        Ok(m) => m,
        Err(e) => {
            return make_result(
                resource_id,
                PreflightCompatState::Incompatible,
                Some("VISUAL_VOCAB_CORRUPT"),
                Some(format!("vocab_v.meta.json v2 反序列化失败: {e}")),
            );
        }
    };

    if meta.schema_version != 2
        || meta.embed_dim != VISUAL_VOCAB_EMBED_DIM
        || meta.dtype != "f16"
        || meta.count == 0
        || meta.entries.len() != meta.count
        || meta.matrix_file != "vocab_v.f16"
    {
        return make_result(
            resource_id,
            PreflightCompatState::Incompatible,
            Some("VISUAL_VOCAB_CORRUPT"),
            Some("vocab_v.meta.json 结构不变量校验失败".to_string()),
        );
    }

    if let Some(dov) = meta.domain_order_version {
        if dov != 2 {
            let code = if dov < 2 {
                "VISUAL_VOCAB_DOMAIN_ORDER_TOO_OLD"
            } else {
                "VISUAL_VOCAB_DOMAIN_ORDER_TOO_NEW"
            };
            return make_result(
                resource_id,
                PreflightCompatState::Incompatible,
                Some(code),
                Some(format!("domain_order_version={dov} 不兼容（要求 2）")),
            );
        }
    }

    // Stage B: 流式计算 vocab_v.f16 体积与 SHA-256（零 mmap）
    let f16_path = match ensure_contained_file(canon_dir, "vocab_v.f16") {
        Ok(p) => p,
        Err((code, msg)) => {
            return make_result(
                resource_id,
                PreflightCompatState::Incompatible,
                Some(code),
                Some(msg),
            );
        }
    };
    let expected_f16_bytes = (meta.count as u64)
        .saturating_mul(meta.embed_dim as u64)
        .saturating_mul(2);
    let (actual_matrix_sha, actual_f16_bytes) = match sha256_file_streaming(&f16_path) {
        Ok(r) => r,
        Err(e) => {
            return make_result(
                resource_id,
                PreflightCompatState::Incompatible,
                Some("VISUAL_VOCAB_CORRUPT"),
                Some(format!("计算 vocab_v.f16 哈希失败: {e}")),
            );
        }
    };
    if actual_f16_bytes != expected_f16_bytes {
        return make_result(
            resource_id,
            PreflightCompatState::Incompatible,
            Some("VISUAL_VOCAB_CORRUPT"),
            Some(format!(
                "vocab_v.f16 体积不符: actual={actual_f16_bytes}, expected={expected_f16_bytes}"
            )),
        );
    }
    if !actual_matrix_sha.eq_ignore_ascii_case(&meta.matrix_sha256) {
        return make_result(
            resource_id,
            PreflightCompatState::Incompatible,
            Some("VISUAL_VOCAB_CORRUPT"),
            Some("vocab_v.f16 磁盘哈希与 vocab_v.meta.json 不一致".to_string()),
        );
    }

    let actual_meta_sha = hex::encode(Sha256::digest(&meta_bytes));

    // 若存在 .ready.json 且含 visualVocab 字段，强制校验其与磁盘实算一致
    let ready_path = canon_dir.join(".ready.json");
    if ready_path.exists() {
        if let Ok(canon_ready) = fs::canonicalize(&ready_path) {
            if !canon_ready.starts_with(canon_dir) {
                return make_result(
                    resource_id,
                    PreflightCompatState::Incompatible,
                    Some("PATH_ESCAPE_REJECTED"),
                    Some(".ready.json 越界符号链接".to_string()),
                );
            }
            if let Ok(ready_bytes) = fs::read(&canon_ready) {
                if let Ok(marker) = serde_json::from_slice::<ReadyMarkerLite>(&ready_bytes) {
                    if let Some(vv) = marker.visual_vocab {
                        let mismatch = vv.encoder_id.is_some_and(|id| id != meta.encoder_id)
                            || vv.bake_revision.is_some_and(|r| r != meta.bake_revision)
                            || vv.schema_version.is_some_and(|sv| sv != meta.schema_version)
                            || vv
                                .encoder_digest
                                .as_deref()
                                .filter(|s| !s.is_empty())
                                .is_some_and(|d| !d.eq_ignore_ascii_case(&meta.encoder_digest))
                            || vv
                                .matrix_sha256
                                .as_deref()
                                .is_some_and(|h| !h.eq_ignore_ascii_case(&actual_matrix_sha))
                            || vv
                                .meta_sha256
                                .as_deref()
                                .is_some_and(|h| !h.eq_ignore_ascii_case(&actual_meta_sha));
                        if mismatch {
                            return make_result(
                                resource_id,
                                PreflightCompatState::Incompatible,
                                Some("VISUAL_VOCAB_CORRUPT"),
                                Some(".ready.json.visualVocab 与磁盘 vocab_v 实算摘要不一致".to_string()),
                            );
                        }
                    }
                }
            }
        }
    }

    // Stage C: 编码器身份 + 前缀 + 单调 bake_revision 滑窗判定
    if meta.encoder_id != exp.encoder_id {
        return make_result(
            resource_id,
            PreflightCompatState::Incompatible,
            Some("VISUAL_VOCAB_ENCODER_MISMATCH"),
            Some(format!(
                "encoder_id 失配: actual={}, expected={}",
                meta.encoder_id, exp.encoder_id
            )),
        );
    }

    let actual_digest_lower = meta.encoder_digest.to_ascii_lowercase();
    if !actual_digest_lower.starts_with(&exp.encoder_digest_prefix) {
        return make_result(
            resource_id,
            PreflightCompatState::Incompatible,
            Some("VISUAL_VOCAB_ENCODER_DIGEST_MISMATCH"),
            Some("encoder_digest 前缀不匹配".to_string()),
        );
    }

    if meta.bake_revision < exp.min_bake_revision {
        return make_result(
            resource_id,
            PreflightCompatState::Incompatible,
            Some("VISUAL_VOCAB_BAKE_REVISION_TOO_OLD"),
            Some(format!(
                "bake_revision={} 低于滑窗硬下界 {}",
                meta.bake_revision, exp.min_bake_revision
            )),
        );
    }

    if meta.bake_revision < exp.expected_bake_revision {
        return match hash_policy {
            PreflightHashPolicy::Strict => make_result(
                resource_id,
                PreflightCompatState::Incompatible,
                Some("VISUAL_VOCAB_STRICT_OUTDATED"),
                Some(format!(
                    "strict 策略拒绝旧版 bake_revision={} (< expected={})",
                    meta.bake_revision, exp.expected_bake_revision
                )),
            ),
            PreflightHashPolicy::AllowOutdatedOffline => make_result(
                resource_id,
                PreflightCompatState::CompatibleOutdated,
                None,
                None,
            ),
        };
    }

    if meta.bake_revision == exp.expected_bake_revision {
        let matrix_mismatch = exp
            .recommended_matrix_sha256
            .as_deref()
            .is_some_and(|h| !actual_matrix_sha.eq_ignore_ascii_case(h));
        let meta_mismatch = exp
            .recommended_meta_sha256
            .as_deref()
            .is_some_and(|h| !actual_meta_sha.eq_ignore_ascii_case(h));
        if matrix_mismatch || meta_mismatch {
            return make_result(
                resource_id,
                PreflightCompatState::Incompatible,
                Some("VISUAL_VOCAB_SAME_REV_HASH_MISMATCH"),
                Some(format!(
                    "同版本号 (bake_revision={}) 磁盘哈希与推荐基线不一致",
                    meta.bake_revision
                )),
            );
        }
        return make_result(resource_id, PreflightCompatState::Current, None, None);
    }

    // meta.bake_revision > exp.expected_bake_revision
    if hash_policy == PreflightHashPolicy::Strict {
        let matrix_mismatch = exp
            .recommended_matrix_sha256
            .as_deref()
            .is_some_and(|h| !actual_matrix_sha.eq_ignore_ascii_case(h));
        let meta_mismatch = exp
            .recommended_meta_sha256
            .as_deref()
            .is_some_and(|h| !actual_meta_sha.eq_ignore_ascii_case(h));
        if matrix_mismatch || meta_mismatch {
            return make_result(
                resource_id,
                PreflightCompatState::Incompatible,
                Some("VISUAL_VOCAB_STRICT_HASH_MISMATCH"),
                Some("strict 策略要求精确命中推荐基线哈希".to_string()),
            );
        }
    }

    make_result(resource_id, PreflightCompatState::Current, None, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "omni_preflight_batch_test_{}_{}_{}",
            label,
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    /// 构造标准 FFPC v2 容器字节（纯测试用，仅填充 Header + 占位密文 + 16B tag）
    fn build_ffpc_v2_bytes(
        format_version: u16,
        header_len: u16,
        cipher_suite: u8,
        key_epoch: u32,
        resource_id: &str,
        slot: &str,
        plaintext_len: u64,
        trailing_garbage: usize,
    ) -> Vec<u8> {
        let mut hdr = vec![0u8; header_len as usize];
        hdr[0..4].copy_from_slice(b"FFPC");
        hdr[4..6].copy_from_slice(&format_version.to_le_bytes());
        hdr[6..8].copy_from_slice(&header_len.to_le_bytes());
        hdr[8] = cipher_suite;
        hdr[9..13].copy_from_slice(&key_epoch.to_le_bytes());
        let rid_hash = Sha256::digest(resource_id.as_bytes());
        hdr[13..29].copy_from_slice(&rid_hash[..16]);
        // nonce [29..41] = 0
        hdr[41..49].copy_from_slice(&plaintext_len.to_le_bytes());
        // orig_sha256 [49..81] = 0, pack_sha256 [81..113] = 0
        let slot_bytes = slot.as_bytes();
        hdr[113] = slot_bytes.len() as u8;
        let max_slot = (header_len as usize).saturating_sub(116);
        let copy_len = slot_bytes.len().min(max_slot);
        hdr[114..114 + copy_len].copy_from_slice(&slot_bytes[..copy_len]);
        // flags [114+slot_len..116+slot_len] = 0

        let body_len = (plaintext_len as usize) + TAG_LEN + trailing_garbage;
        let mut out = Vec::with_capacity(hdr.len() + body_len);
        out.extend_from_slice(&hdr);
        out.resize(hdr.len() + body_len, 0xAB);
        out
    }

    fn write_vocab_files(
        dir: &Path,
        encoder_id: u32,
        bake_revision: u32,
        encoder_digest: &str,
    ) -> (String, String) {
        let f16_bytes = vec![0u8; VISUAL_VOCAB_EMBED_DIM * 2];
        let matrix_sha = hex::encode(Sha256::digest(&f16_bytes));
        fs::write(dir.join("vocab_v.f16"), &f16_bytes).unwrap();

        let meta = serde_json::json!({
            "version": "2.0.0",
            "schema_version": 2,
            "domain_order_version": 2,
            "bake_revision": bake_revision,
            "encoder_id": encoder_id,
            "encoder_digest": encoder_digest,
            "embed_dim": 512,
            "dtype": "f16",
            "count": 1,
            "matrix_file": "vocab_v.f16",
            "matrix_sha256": matrix_sha,
            "entries": [{ "code": "builtin.landscape_photos", "threshold": 0.22 }]
        });
        let meta_bytes = serde_json::to_vec_pretty(&meta).unwrap();
        let meta_sha = hex::encode(Sha256::digest(&meta_bytes));
        fs::write(dir.join("vocab_v.meta.json"), &meta_bytes).unwrap();
        (matrix_sha, meta_sha)
    }

    #[test]
    fn ffpc_v2_header_boundary_short_container_and_key_epoch_direction() {
        let root = make_temp_dir("ffpc_boundaries");
        let rid = "custom-test-plugin";
        let slot = "voice_asr";

        // 1. 合法短容器：header_len = 116 + 9 = 125, plaintext = 10, tag = 16 -> total = 151B (>= 132B && < 178B)
        let d_short = root.join("short_ok");
        fs::create_dir_all(&d_short).unwrap();
        let bytes_short = build_ffpc_v2_bytes(
            2,
            (116 + slot.len()) as u16,
            1,
            LOCAL_KEY_EPOCH as u32,
            rid,
            slot,
            10,
            0,
        );
        assert!(bytes_short.len() >= 132 && bytes_short.len() < 178);
        fs::write(d_short.join("model.ffpc"), &bytes_short).unwrap();

        // 2. < 132B 截断容器
        let d_tiny = root.join("tiny_bad");
        fs::create_dir_all(&d_tiny).unwrap();
        fs::write(d_tiny.join("model.ffpc"), vec![0u8; 131]).unwrap();

        // 3. header_len = 115 (< 116)
        let d_h115 = root.join("h115_bad");
        fs::create_dir_all(&d_h115).unwrap();
        let mut b115 = vec![0u8; 140];
        b115[0..4].copy_from_slice(b"FFPC");
        b115[4..6].copy_from_slice(&2u16.to_le_bytes());
        b115[6..8].copy_from_slice(&115u16.to_le_bytes());
        fs::write(d_h115.join("model.ffpc"), &b115).unwrap();

        // 4. header_len = 179 (> 178)
        let d_h179 = root.join("h179_bad");
        fs::create_dir_all(&d_h179).unwrap();
        let mut b179 = vec![0u8; 220];
        b179[0..4].copy_from_slice(b"FFPC");
        b179[4..6].copy_from_slice(&2u16.to_le_bytes());
        b179[6..8].copy_from_slice(&179u16.to_le_bytes());
        fs::write(d_h179.join("model.ffpc"), &b179).unwrap();

        // 5. 尾随 1 字节垃圾
        let d_trail = root.join("trail_bad");
        fs::create_dir_all(&d_trail).unwrap();
        let bytes_trail = build_ffpc_v2_bytes(
            2,
            (116 + slot.len()) as u16,
            1,
            LOCAL_KEY_EPOCH as u32,
            rid,
            slot,
            10,
            1,
        );
        fs::write(d_trail.join("model.ffpc"), &bytes_trail).unwrap();

        // 6. format_version != 2
        let d_ver = root.join("ver_bad");
        fs::create_dir_all(&d_ver).unwrap();
        let bytes_ver = build_ffpc_v2_bytes(
            3,
            (116 + slot.len()) as u16,
            1,
            LOCAL_KEY_EPOCH as u32,
            rid,
            slot,
            10,
            0,
        );
        fs::write(d_ver.join("model.ffpc"), &bytes_ver).unwrap();

        // 7. slot 不符
        let d_slot = root.join("slot_bad");
        fs::create_dir_all(&d_slot).unwrap();
        let bytes_slot = build_ffpc_v2_bytes(
            2,
            (116 + "voice_tts".len()) as u16,
            1,
            LOCAL_KEY_EPOCH as u32,
            rid,
            "voice_tts",
            10,
            0,
        );
        fs::write(d_slot.join("model.ffpc"), &bytes_slot).unwrap();

        // 8. key_epoch 过旧 & 过新
        let d_old = root.join("epoch_old");
        fs::create_dir_all(&d_old).unwrap();
        let bytes_old = build_ffpc_v2_bytes(
            2,
            (116 + slot.len()) as u16,
            1,
            (LOCAL_KEY_EPOCH as u32).saturating_sub(1),
            rid,
            slot,
            10,
            0,
        );
        fs::write(d_old.join("model.ffpc"), &bytes_old).unwrap();

        let d_new = root.join("epoch_new");
        fs::create_dir_all(&d_new).unwrap();
        let bytes_new = build_ffpc_v2_bytes(
            2,
            (116 + slot.len()) as u16,
            1,
            (LOCAL_KEY_EPOCH as u32) + 1,
            rid,
            slot,
            10,
            0,
        );
        fs::write(d_new.join("model.ffpc"), &bytes_new).unwrap();

        let mk_item = |dir: &Path| PreflightBatchItem {
            resource_id: rid.to_string(),
            dir: dir.to_string_lossy().to_string(),
            capability_slot: Some(slot.to_string()),
            required_file_groups: vec![vec!["model.ffpc".to_string()]],
            min_primary_file_bytes: 1,
            visual_vocab_expected: None,
        };

        let req = PreflightBatchRequest {
            hash_policy: PreflightHashPolicy::AllowOutdatedOffline,
            plugins_root: Some(root.to_string_lossy().to_string()),
            items: vec![
                mk_item(&d_short),
                mk_item(&d_tiny),
                mk_item(&d_h115),
                mk_item(&d_h179),
                mk_item(&d_trail),
                mk_item(&d_ver),
                mk_item(&d_slot),
                mk_item(&d_old),
                mk_item(&d_new),
            ],
        };
        let resp = evaluate_preflight_batch(&req);
        assert_eq!(resp.results.len(), 9);
        assert_eq!(resp.overall_compat_state, PreflightCompatState::Incompatible);

        assert!(resp.results[0].ok);
        assert_eq!(resp.results[0].compat_state, PreflightCompatState::Current);

        assert_eq!(resp.results[1].diagnostic_code.as_deref(), Some("FFPC_HEADER_INVALID"));
        assert_eq!(resp.results[2].diagnostic_code.as_deref(), Some("FFPC_HEADER_INVALID"));
        assert_eq!(resp.results[3].diagnostic_code.as_deref(), Some("FFPC_HEADER_INVALID"));
        assert_eq!(resp.results[4].diagnostic_code.as_deref(), Some("FFPC_HEADER_INVALID"));
        assert_eq!(
            resp.results[5].diagnostic_code.as_deref(),
            Some("FFPC_FORMAT_VERSION_UNSUPPORTED")
        );
        assert_eq!(resp.results[6].diagnostic_code.as_deref(), Some("FFPC_SLOT_MISMATCH"));
        assert_eq!(resp.results[7].diagnostic_code.as_deref(), Some("FFPC_KEY_EPOCH_TOO_OLD"));
        assert_eq!(resp.results[8].diagnostic_code.as_deref(), Some("FFPC_KEY_EPOCH_TOO_NEW"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn visual_vocab_request_invalid_and_sliding_window_states() {
        let root = make_temp_dir("visual_vocab_preflight");
        let dir = root.join("chinese-clip");
        fs::create_dir_all(&dir).unwrap();
        let digest = "eb8b109d72539d85abcdef0123456789";
        let (mat_sha, meta_sha) = write_vocab_files(&dir, 2, 4, digest);
        // 满足 chinese-clip 物理文件断言（测试使用自定义 resource_id 避开 10MB builtin floor，
        // 同时用磁盘 vocab_v.* 证据触发视觉强前置校验）
        let rid = "custom-visual-clip";
        fs::write(dir.join("model.onnx"), vec![1u8; 64]).unwrap();

        let base_item = |expected: Option<PreflightVisualVocabExpected>| PreflightBatchItem {
            resource_id: rid.to_string(),
            dir: dir.to_string_lossy().to_string(),
            capability_slot: Some("base_embedding".to_string()),
            required_file_groups: vec![vec!["model.onnx".to_string()]],
            min_primary_file_bytes: 16,
            visual_vocab_expected: expected,
        };

        // 1. 缺失 visualVocabExpected -> request_invalid
        let r_missing = evaluate_preflight_batch(&PreflightBatchRequest {
            hash_policy: PreflightHashPolicy::AllowOutdatedOffline,
            plugins_root: Some(root.to_string_lossy().to_string()),
            items: vec![base_item(None)],
        });
        assert_eq!(r_missing.overall_compat_state, PreflightCompatState::RequestInvalid);
        assert_eq!(r_missing.results[0].compat_state, PreflightCompatState::RequestInvalid);

        // 2. encoderDigestPrefix < 16 hex -> request_invalid
        let r_short_prefix = evaluate_preflight_batch(&PreflightBatchRequest {
            hash_policy: PreflightHashPolicy::AllowOutdatedOffline,
            plugins_root: Some(root.to_string_lossy().to_string()),
            items: vec![base_item(Some(PreflightVisualVocabExpected {
                encoder_id: Some(2),
                expected_schema_version: Some(2),
                expected_domain_order_version: Some(2),
                expected_bake_revision: Some(5),
                min_bake_revision: Some(4),
                encoder_digest_prefix: Some("eb8b109d".to_string()),
                recommended_matrix_sha256: Some(mat_sha.clone()),
                recommended_meta_sha256: Some(meta_sha.clone()),
            }))],
        });
        assert_eq!(r_short_prefix.results[0].compat_state, PreflightCompatState::RequestInvalid);

        // 3. 滑窗内旧版 rev=4 vs [4, 5]: allow_outdated_offline -> compatible_outdated; strict -> incompatible
        let window_exp = PreflightVisualVocabExpected {
            encoder_id: Some(2),
            expected_schema_version: Some(2),
            expected_domain_order_version: Some(2),
            expected_bake_revision: Some(5),
            min_bake_revision: Some(4),
            encoder_digest_prefix: Some("eb8b109d72539d85".to_string()),
            recommended_matrix_sha256: Some("f".repeat(64)),
            recommended_meta_sha256: Some("e".repeat(64)),
        };
        let r_outdated = evaluate_preflight_batch(&PreflightBatchRequest {
            hash_policy: PreflightHashPolicy::AllowOutdatedOffline,
            plugins_root: Some(root.to_string_lossy().to_string()),
            items: vec![base_item(Some(window_exp.clone()))],
        });
        assert_eq!(r_outdated.overall_compat_state, PreflightCompatState::CompatibleOutdated);
        assert!(r_outdated.results[0].ok);

        let r_strict_outdated = evaluate_preflight_batch(&PreflightBatchRequest {
            hash_policy: PreflightHashPolicy::Strict,
            plugins_root: Some(root.to_string_lossy().to_string()),
            items: vec![base_item(Some(window_exp))],
        });
        assert_eq!(r_strict_outdated.results[0].compat_state, PreflightCompatState::Incompatible);
        assert_eq!(
            r_strict_outdated.results[0].diagnostic_code.as_deref(),
            Some("VISUAL_VOCAB_STRICT_OUTDATED")
        );

        // 4. 同版异哈希 (rev=4 == expected=4, sha mismatch) -> incompatible
        let r_same_rev = evaluate_preflight_batch(&PreflightBatchRequest {
            hash_policy: PreflightHashPolicy::AllowOutdatedOffline,
            plugins_root: Some(root.to_string_lossy().to_string()),
            items: vec![base_item(Some(PreflightVisualVocabExpected {
                encoder_id: Some(2),
                expected_schema_version: Some(2),
                expected_domain_order_version: Some(2),
                expected_bake_revision: Some(4),
                min_bake_revision: Some(3),
                encoder_digest_prefix: Some("eb8b109d72539d85".to_string()),
                recommended_matrix_sha256: Some("a".repeat(64)),
                recommended_meta_sha256: Some(meta_sha.clone()),
            }))],
        });
        assert_eq!(r_same_rev.results[0].compat_state, PreflightCompatState::Incompatible);
        assert_eq!(
            r_same_rev.results[0].diagnostic_code.as_deref(),
            Some("VISUAL_VOCAB_SAME_REV_HASH_MISMATCH")
        );

        // 5. 超前版本 (rev=4 > expected=3) 在 allow_outdated_offline 下暂判 current
        let r_future = evaluate_preflight_batch(&PreflightBatchRequest {
            hash_policy: PreflightHashPolicy::AllowOutdatedOffline,
            plugins_root: Some(root.to_string_lossy().to_string()),
            items: vec![base_item(Some(PreflightVisualVocabExpected {
                encoder_id: Some(2),
                expected_schema_version: Some(2),
                expected_domain_order_version: Some(2),
                expected_bake_revision: Some(3),
                min_bake_revision: Some(2),
                encoder_digest_prefix: Some("eb8b109d72539d85".to_string()),
                recommended_matrix_sha256: Some("a".repeat(64)),
                recommended_meta_sha256: Some("b".repeat(64)),
            }))],
        });
        assert_eq!(r_future.results[0].compat_state, PreflightCompatState::Current);
        assert!(r_future.results[0].ok);

        // 6. 低于滑窗下界 (rev=4 < min=5) -> incompatible
        let r_too_old = evaluate_preflight_batch(&PreflightBatchRequest {
            hash_policy: PreflightHashPolicy::AllowOutdatedOffline,
            plugins_root: Some(root.to_string_lossy().to_string()),
            items: vec![base_item(Some(PreflightVisualVocabExpected {
                encoder_id: Some(2),
                expected_schema_version: Some(2),
                expected_domain_order_version: Some(2),
                expected_bake_revision: Some(6),
                min_bake_revision: Some(5),
                encoder_digest_prefix: Some("eb8b109d72539d85".to_string()),
                recommended_matrix_sha256: Some(mat_sha),
                recommended_meta_sha256: Some(meta_sha),
            }))],
        });
        assert_eq!(r_too_old.results[0].compat_state, PreflightCompatState::Incompatible);
        assert_eq!(
            r_too_old.results[0].diagnostic_code.as_deref(),
            Some("VISUAL_VOCAB_BAKE_REVISION_TOO_OLD")
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn cli_short_circuit_writes_response_file_and_rejects_path_escape() {
        let root = make_temp_dir("cli_short_circuit");
        let outside = make_temp_dir("cli_outside");
        let inside = root.join("ok-plugin");
        fs::create_dir_all(&inside).unwrap();
        fs::write(inside.join("payload.bin"), vec![1u8; 64]).unwrap();
        fs::write(outside.join("payload.bin"), vec![1u8; 64]).unwrap();

        let req_path = root.join("req.json");
        let out_path = root.join("res.json");
        let req_json = serde_json::json!({
            "hashPolicy": "allow_outdated_offline",
            "pluginsRoot": root.to_string_lossy(),
            "items": [
                {
                    "resourceId": "ok-plugin",
                    "dir": inside.to_string_lossy(),
                    "requiredFileGroups": [["payload.bin"]],
                    "minPrimaryFileBytes": 16
                },
                {
                    "resourceId": "escape-plugin",
                    "dir": outside.to_string_lossy(),
                    "requiredFileGroups": [["payload.bin"]],
                    "minPrimaryFileBytes": 16
                }
            ]
        });
        fs::write(&req_path, serde_json::to_vec(&req_json).unwrap()).unwrap();

        let args = vec![
            OsString::from("--preflight-batch"),
            req_path.as_os_str().to_os_string(),
            OsString::from("--output"),
            out_path.as_os_str().to_os_string(),
        ];
        assert_eq!(try_run_from_args(&args), Some(0));

        let resp: PreflightBatchResponse =
            serde_json::from_slice(&fs::read(&out_path).unwrap()).unwrap();
        assert_eq!(resp.overall_compat_state, PreflightCompatState::Incompatible);
        assert_eq!(resp.results.len(), 2);
        assert!(resp.results[0].ok);
        assert_eq!(resp.results[0].compat_state, PreflightCompatState::Current);
        assert!(!resp.results[1].ok);
        assert_eq!(
            resp.results[1].diagnostic_code.as_deref(),
            Some("PATH_ESCAPE_REJECTED")
        );

        // pluginsRoot 非法且 items 为空 -> overallCompatState 必须为 request_invalid
        let r_bad_root = evaluate_preflight_batch(&PreflightBatchRequest {
            hash_policy: PreflightHashPolicy::Strict,
            plugins_root: Some(root.join("non_existent_root").to_string_lossy().to_string()),
            items: vec![],
        });
        assert_eq!(r_bad_root.overall_compat_state, PreflightCompatState::RequestInvalid);

        // 视觉资源请求非法且 dir 不存在 -> 优先返回 request_invalid（而非 incompatible）
        let r_static_priority = evaluate_preflight_batch(&PreflightBatchRequest {
            hash_policy: PreflightHashPolicy::AllowOutdatedOffline,
            plugins_root: Some(root.to_string_lossy().to_string()),
            items: vec![PreflightBatchItem {
                resource_id: "chinese-clip".to_string(),
                dir: root.join("missing_dir").to_string_lossy().to_string(),
                capability_slot: None,
                required_file_groups: vec![vec!["model.onnx".to_string()]],
                min_primary_file_bytes: 16,
                visual_vocab_expected: None,
            }],
        });
        assert_eq!(r_static_priority.overall_compat_state, PreflightCompatState::RequestInvalid);
        assert_eq!(r_static_priority.results[0].compat_state, PreflightCompatState::RequestInvalid);

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&outside);
    }
}
