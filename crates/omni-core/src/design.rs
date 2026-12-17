//! Pro Design Asset Parsing & Multimodal Pipeline core contracts (Spec v1.8.4).
//!
//! Houses:
//! - `ProCoverGate` open-core isolation trait
//! - `SnapshotDecision`, `CoverMeta`, `LayerError`, `LayerErrorCode`
//! - `DesignMetadata` (16 KiB serialized cap + 5 non-droppable fields)
//! - `ResourceLimits`, `ZipBudgetTracker`, `XmlLimits`, `preflight_raster`
//! - `file_fingerprint(file: &File)` (O(1) single-fd fstat + head/tail 64 KiB BLAKE3)
//! - Pure-Rust standard BLAKE3 (0 new crate dependencies for P0 baseline)

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

// ============================================================================
// Pure-Rust Standard BLAKE3 (Reference Implementation, 256-bit output)
// ============================================================================

const BLAKE3_OUT_LEN: usize = 32;
const BLAKE3_BLOCK_LEN: usize = 64;
const BLAKE3_CHUNK_LEN: usize = 1024;

const CHUNK_START: u32 = 1 << 0;
const CHUNK_END: u32 = 1 << 1;
const PARENT: u32 = 1 << 2;
const ROOT: u32 = 1 << 3;

const IV: [u32; 8] = [
    0x6A09E667, 0xBB67AE85, 0x3C6EF372, 0xA54FF53A,
    0x510E527F, 0x9B05688C, 0x1F83D9AB, 0x5BE0CD19,
];

const MSG_PERMUTATION: [usize; 16] = [2, 6, 3, 10, 7, 0, 4, 13, 1, 11, 12, 5, 9, 14, 15, 8];

#[inline]
fn g(state: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize, mx: u32, my: u32) {
    state[a] = state[a].wrapping_add(state[b]).wrapping_add(mx);
    state[d] = (state[d] ^ state[a]).rotate_right(16);
    state[c] = state[c].wrapping_add(state[d]);
    state[b] = (state[b] ^ state[c]).rotate_right(12);
    state[a] = state[a].wrapping_add(state[b]).wrapping_add(my);
    state[d] = (state[d] ^ state[a]).rotate_right(8);
    state[c] = state[c].wrapping_add(state[d]);
    state[b] = (state[b] ^ state[c]).rotate_right(7);
}

fn round(state: &mut [u32; 16], m: &[u32; 16]) {
    // Columns
    g(state, 0, 4, 8, 12, m[0], m[1]);
    g(state, 1, 5, 9, 13, m[2], m[3]);
    g(state, 2, 6, 10, 14, m[4], m[5]);
    g(state, 3, 7, 11, 15, m[6], m[7]);
    // Diagonals
    g(state, 0, 5, 10, 15, m[8], m[9]);
    g(state, 1, 6, 11, 12, m[10], m[11]);
    g(state, 2, 7, 8, 13, m[12], m[13]);
    g(state, 3, 4, 9, 14, m[14], m[15]);
}

fn permute(m: &mut [u32; 16]) {
    let mut permuted = [0u32; 16];
    for i in 0..16 {
        permuted[i] = m[MSG_PERMUTATION[i]];
    }
    *m = permuted;
}

fn compress(
    chaining_value: &[u32; 8],
    block_words: &[u32; 16],
    counter: u64,
    block_len: u32,
    flags: u32,
) -> [u32; 16] {
    let mut state = [
        chaining_value[0],
        chaining_value[1],
        chaining_value[2],
        chaining_value[3],
        chaining_value[4],
        chaining_value[5],
        chaining_value[6],
        chaining_value[7],
        IV[0],
        IV[1],
        IV[2],
        IV[3],
        counter as u32,
        (counter >> 32) as u32,
        block_len,
        flags,
    ];
    let mut block = *block_words;

    round(&mut state, &block); // round 1
    permute(&mut block);
    round(&mut state, &block); // round 2
    permute(&mut block);
    round(&mut state, &block); // round 3
    permute(&mut block);
    round(&mut state, &block); // round 4
    permute(&mut block);
    round(&mut state, &block); // round 5
    permute(&mut block);
    round(&mut state, &block); // round 6
    permute(&mut block);
    round(&mut state, &block); // round 7

    for i in 0..8 {
        state[i] ^= state[i + 8];
        state[i + 8] ^= chaining_value[i];
    }
    state
}

fn first_8_words(compression_output: [u32; 16]) -> [u32; 8] {
    let mut out = [0u32; 8];
    out.copy_from_slice(&compression_output[0..8]);
    out
}

fn words_from_little_endian_bytes(bytes: &[u8], words: &mut [u32]) {
    for (chunk, word) in bytes.chunks_exact(4).zip(words.iter_mut()) {
        *word = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
    }
}

struct Blake3Output {
    input_chaining_value: [u32; 8],
    block_words: [u32; 16],
    counter: u64,
    block_len: u32,
    flags: u32,
}

impl Blake3Output {
    fn chaining_value(&self) -> [u32; 8] {
        first_8_words(compress(
            &self.input_chaining_value,
            &self.block_words,
            self.counter,
            self.block_len,
            self.flags,
        ))
    }

    fn root_output_bytes(&self) -> [u8; BLAKE3_OUT_LEN] {
        let words = compress(
            &self.input_chaining_value,
            &self.block_words,
            0,
            self.block_len,
            self.flags | ROOT,
        );
        let mut out = [0u8; BLAKE3_OUT_LEN];
        for (i, word) in words[..8].iter().enumerate() {
            out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_le_bytes());
        }
        out
    }
}

struct ChunkState {
    chaining_value: [u32; 8],
    chunk_counter: u64,
    block: [u8; BLAKE3_BLOCK_LEN],
    block_len: u8,
    blocks_compressed: u8,
}

impl ChunkState {
    fn new(key_words: [u32; 8], chunk_counter: u64) -> Self {
        Self {
            chaining_value: key_words,
            chunk_counter,
            block: [0; BLAKE3_BLOCK_LEN],
            block_len: 0,
            blocks_compressed: 0,
        }
    }

    fn len(&self) -> usize {
        BLAKE3_BLOCK_LEN * self.blocks_compressed as usize + self.block_len as usize
    }

    fn start_flag(&self) -> u32 {
        if self.blocks_compressed == 0 {
            CHUNK_START
        } else {
            0
        }
    }

    fn update(&mut self, mut input: &[u8]) {
        while !input.is_empty() {
            if self.block_len as usize == BLAKE3_BLOCK_LEN {
                let mut block_words = [0u32; 16];
                words_from_little_endian_bytes(&self.block, &mut block_words);
                self.chaining_value = first_8_words(compress(
                    &self.chaining_value,
                    &block_words,
                    self.chunk_counter,
                    BLAKE3_BLOCK_LEN as u32,
                    self.start_flag(),
                ));
                self.blocks_compressed += 1;
                self.block = [0; BLAKE3_BLOCK_LEN];
                self.block_len = 0;
            }
            let want = BLAKE3_BLOCK_LEN - self.block_len as usize;
            let take = want.min(input.len());
            self.block[self.block_len as usize..self.block_len as usize + take]
                .copy_from_slice(&input[..take]);
            self.block_len += take as u8;
            input = &input[take..];
        }
    }

    fn output(&self) -> Blake3Output {
        let mut block_words = [0u32; 16];
        words_from_little_endian_bytes(&self.block, &mut block_words);
        Blake3Output {
            input_chaining_value: self.chaining_value,
            block_words,
            counter: self.chunk_counter,
            block_len: self.block_len as u32,
            flags: self.start_flag() | CHUNK_END,
        }
    }
}

fn parent_output(left_child_cv: [u32; 8], right_child_cv: [u32; 8], key_words: [u32; 8]) -> Blake3Output {
    let mut block_words = [0u32; 16];
    block_words[..8].copy_from_slice(&left_child_cv);
    block_words[8..].copy_from_slice(&right_child_cv);
    Blake3Output {
        input_chaining_value: key_words,
        block_words,
        counter: 0,
        block_len: BLAKE3_BLOCK_LEN as u32,
        flags: PARENT,
    }
}

/// Compute standard 256-bit BLAKE3 digest.
pub fn blake3_hash(mut input: &[u8]) -> [u8; 32] {
    let mut chunk_state = ChunkState::new(IV, 0);
    let mut cv_stack: [[u32; 8]; 54] = [[0; 8]; 54];
    let mut cv_stack_len: usize = 0;

    while !input.is_empty() {
        if chunk_state.len() == BLAKE3_CHUNK_LEN {
            let chunk_cv = chunk_state.output().chaining_value();
            let total_chunks = chunk_state.chunk_counter + 1;
            let mut new_cv = chunk_cv;
            let mut t = total_chunks;
            while t & 1 == 0 {
                cv_stack_len -= 1;
                new_cv = parent_output(cv_stack[cv_stack_len], new_cv, IV).chaining_value();
                t >>= 1;
            }
            cv_stack[cv_stack_len] = new_cv;
            cv_stack_len += 1;
            chunk_state = ChunkState::new(IV, total_chunks);
        }
        let want = BLAKE3_CHUNK_LEN - chunk_state.len();
        let take = want.min(input.len());
        chunk_state.update(&input[..take]);
        input = &input[take..];
    }

    let mut output = chunk_state.output();
    while cv_stack_len > 0 {
        cv_stack_len -= 1;
        output = parent_output(cv_stack[cv_stack_len], output.chaining_value(), IV);
    }
    output.root_output_bytes()
}

/// Compute standard 64-character lowercase hexadecimal BLAKE3 digest.
pub fn blake3_hex(input: &[u8]) -> String {
    hex::encode(blake3_hash(input))
}

// ============================================================================
// Open-Core Isolation Trait: ProCoverGate (Spec §3.1)
// ============================================================================

/// Open-core isolation gate for cover candidate routing & SSOT extension policy lookup.
///
/// - `omni-pro` implements this by reading the synced mirror `file-extension-policies.json`.
/// - `omni-pro-stub` implements this with only the open-source basic subset.
/// - `omni-server` delegates all extension routing through this trait without ever
///   referencing `omni-pro` private asset paths or maintaining a hardcoded whitelist.
pub trait ProCoverGate: Send + Sync {
    /// Whether `path` is a candidate for `GET /api/cover` rendering.
    fn is_cover_candidate_extension(&self, path: &Path) -> bool;

    /// Whether `path` belongs to `categories.modality_ext_map.visual_design_asset`.
    fn is_visual_design_asset(&self, path: &Path) -> bool;

    /// Whether `path` belongs to `categories.subcategories.raw_photo`.
    fn is_raw_photo(&self, path: &Path) -> bool;

    /// Ordered `perception_policies.providers.<ext>.thumbnail` fallback list (closed with `"none"`).
    fn thumbnail_providers(&self, path: &Path) -> Vec<String>;

    /// Whether `providers.thumbnail` includes `"offscreen_flyfish"` (strictly 2D, never `.dcm`/`.dicom`).
    fn supports_offscreen_flyfish(&self, path: &Path) -> bool {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();
        if ext == "dcm" || ext == "dicom" {
            return false;
        }
        self.thumbnail_providers(path)
            .iter()
            .any(|p| p == "offscreen_flyfish")
    }
}

/// Returns true if the path has a `.dcm` or `.dicom` extension (case-insensitive).
pub fn is_dicom_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| {
            let l = e.to_ascii_lowercase();
            l == "dcm" || l == "dicom"
        })
        .unwrap_or(false)
}

/// Returns true if the extension is a pure engineering/config file that must NEVER receive visual dimensions.
pub fn is_pure_engineering_config_ext(ext: &str) -> bool {
    matches!(
        ext.to_ascii_lowercase().trim_start_matches('.'),
        "unity" | "mat" | "wproj" | "prefab" | "meta" | "asset" | "tres" | "tscn" | "godot" | "tmx" | "tsx"
    )
}

// ============================================================================
// Perception Result Extensions (Spec §3.2)
// ============================================================================

/// Omni-side L3 snapshot routing decision (Spec §3.2).
/// Note: `CacheHit` and `SkippedBusy` are Desktop-local states and are NEVER returned by Omni.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SnapshotDecision {
    NotNeeded,
    Requested,
    Unsupported,
    Failed,
}

/// Cover WebP metadata returned alongside `cover_webp_base64` and `GET /api/cover` headers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoverMeta {
    pub width: u32,
    pub height: u32,
    pub bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_fingerprint: Option<String>,
    pub content_fingerprint: String,
}

/// Strongly-typed per-layer error codes (Spec §3.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[allow(non_camel_case_types)]
pub enum LayerErrorCode {
    PIXEL_BUDGET_EXCEEDED,
    ARCHIVE_LIMIT_EXCEEDED,
    XML_LIMIT_EXCEEDED,
    DECODE_TIMEOUT,
    DECODE_WORKER_CRASH,
    CORRUPT_ASSET,
    UNSUPPORTED_DESIGN_FORMAT,
    EXIFTOOL_FAILED,
    COVER_UNAVAILABLE,
}

impl LayerErrorCode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::PIXEL_BUDGET_EXCEEDED => "PIXEL_BUDGET_EXCEEDED",
            Self::ARCHIVE_LIMIT_EXCEEDED => "ARCHIVE_LIMIT_EXCEEDED",
            Self::XML_LIMIT_EXCEEDED => "XML_LIMIT_EXCEEDED",
            Self::DECODE_TIMEOUT => "DECODE_TIMEOUT",
            Self::DECODE_WORKER_CRASH => "DECODE_WORKER_CRASH",
            Self::CORRUPT_ASSET => "CORRUPT_ASSET",
            Self::UNSUPPORTED_DESIGN_FORMAT => "UNSUPPORTED_DESIGN_FORMAT",
            Self::EXIFTOOL_FAILED => "EXIFTOOL_FAILED",
            Self::COVER_UNAVAILABLE => "COVER_UNAVAILABLE",
        }
    }

    /// Whether this L3 error deterministically terminates `offscreen_flyfish` (maps to `SnapshotDecision::Unsupported`).
    pub fn is_deterministic_l3_unsupported(&self) -> bool {
        matches!(
            self,
            Self::PIXEL_BUDGET_EXCEEDED
                | Self::UNSUPPORTED_DESIGN_FORMAT
                | Self::ARCHIVE_LIMIT_EXCEEDED
                | Self::XML_LIMIT_EXCEEDED
                | Self::CORRUPT_ASSET
                | Self::DECODE_WORKER_CRASH
        )
    }
}

/// Per-layer error entry attached to `OmniPerceptionResult.layer_errors` and `POST /api/vision`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayerError {
    /// Perception layer: 1 (metadata), 2 (structured content), or 3 (representative image / vision).
    pub layer: u8,
    pub code: LayerErrorCode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl LayerError {
    pub fn new(layer: u8, code: LayerErrorCode) -> Self {
        Self {
            layer,
            code,
            message: None,
        }
    }

    pub fn with_message(layer: u8, code: LayerErrorCode, message: impl Into<String>) -> Self {
        Self {
            layer,
            code,
            message: Some(message.into()),
        }
    }
}

// ============================================================================
// DesignMetadata (Spec §3.2 — ≤ 16 KiB serialized, 5 non-droppable fields)
// ============================================================================

pub const DESIGN_METADATA_MAX_BYTES: usize = 16 * 1024;
pub const DESIGN_STRING_MAX_BYTES: usize = 256;
pub const DESIGN_EXTRA_MAX_ENTRIES: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesignCanvas {
    pub w: u32,
    pub h: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RawCameraMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub make: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lens: Option<String>,
}

/// Strictly 5-field DICOM technical whitelist (Spec §3.2).
/// Patient group `(0010,x)`, physician, institution, address, and UID tags are NEVER stored here.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DicomMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modality: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rows: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub columns: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bits_allocated: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub photometric: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct DesignMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub software: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub software_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color_mode: Option<String>,
    /// Non-droppable field 1
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bit_depth: Option<u16>,
    /// Non-droppable field 2
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dpi: Option<f32>,
    /// Non-droppable field 3
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canvas: Option<DesignCanvas>,
    /// Non-droppable field 4
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layer_count: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_camera: Option<RawCameraMetadata>,
    /// Non-droppable field 5 (strictly 5 technical whitelist fields)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dicom: Option<DicomMetadata>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, String>,
}

/// Truncate a string to at most `max_bytes` bytes on a valid UTF-8 character boundary.
pub fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

impl DesignMetadata {
    /// Enforces Spec §3.2 truncation rules:
    /// 1. All free string fields (`software`, `software_version`, `color_mode`, `raw_camera.*`)
    ///    truncated on UTF-8 char boundary to `<= 256 B`.
    /// 2. Strongly typed fields take precedence over duplicate keys in `extra`.
    /// 3. `extra`: drop entries with value `> 256 B` (with `tracing::warn!`), keep first 16
    ///    lexicographically (with `tracing::warn!`).
    /// 4. If serialized JSON still exceeds `16 KiB`, drop in order:
    ///    `extra` → `software_version` → `raw_camera` → `software` (truncate to 128 B) → `color_mode`.
    ///    `dicom`, `canvas`, `bit_depth`, `dpi`, `layer_count` are NEVER dropped.
    pub fn normalize_and_truncate(&mut self) {
        if let Some(ref s) = self.software {
            self.software = Some(truncate_utf8_bytes(s, DESIGN_STRING_MAX_BYTES));
        }
        if let Some(ref s) = self.software_version {
            self.software_version = Some(truncate_utf8_bytes(s, DESIGN_STRING_MAX_BYTES));
        }
        if let Some(ref s) = self.color_mode {
            self.color_mode = Some(truncate_utf8_bytes(s, DESIGN_STRING_MAX_BYTES));
        }
        if let Some(ref mut cam) = self.raw_camera {
            if let Some(ref s) = cam.make {
                cam.make = Some(truncate_utf8_bytes(s, DESIGN_STRING_MAX_BYTES));
            }
            if let Some(ref s) = cam.model {
                cam.model = Some(truncate_utf8_bytes(s, DESIGN_STRING_MAX_BYTES));
            }
            if let Some(ref s) = cam.lens {
                cam.lens = Some(truncate_utf8_bytes(s, DESIGN_STRING_MAX_BYTES));
            }
        }
        if let Some(ref mut dicom) = self.dicom {
            if let Some(ref s) = dicom.modality {
                dicom.modality = Some(truncate_utf8_bytes(s, 64));
            }
            if let Some(ref s) = dicom.photometric {
                dicom.photometric = Some(truncate_utf8_bytes(s, 64));
            }
        }

        // Strongly-typed fields take precedence over same-named keys in `extra`.
        let reserved = [
            "software",
            "software_version",
            "color_mode",
            "bit_depth",
            "dpi",
            "canvas",
            "layer_count",
            "raw_camera",
            "dicom",
        ];
        for key in reserved {
            self.extra.remove(key);
        }

        // Drop extra entries with value > 256 B
        let oversized_keys: Vec<String> = self
            .extra
            .iter()
            .filter(|(_, v)| v.len() > DESIGN_STRING_MAX_BYTES)
            .map(|(k, _)| k.clone())
            .collect();
        for k in oversized_keys {
            tracing::warn!(key = %k, "DesignMetadata.extra value exceeds 256 B, dropping entry");
            self.extra.remove(&k);
        }

        // Keep at most 16 entries in lexicographic order
        if self.extra.len() > DESIGN_EXTRA_MAX_ENTRIES {
            let drop_keys: Vec<String> = self
                .extra
                .keys()
                .skip(DESIGN_EXTRA_MAX_ENTRIES)
                .cloned()
                .collect();
            tracing::warn!(
                dropped = drop_keys.len(),
                "DesignMetadata.extra exceeds 16 entries, truncating lexicographically"
            );
            for k in drop_keys {
                self.extra.remove(&k);
            }
        }

        // Check total serialized size <= 16 KiB; drop in strict priority order if exceeded
        if self.serialized_len() > DESIGN_METADATA_MAX_BYTES && !self.extra.is_empty() {
            tracing::warn!("DesignMetadata exceeds 16 KiB, dropping extra");
            self.extra.clear();
        }
        if self.serialized_len() > DESIGN_METADATA_MAX_BYTES && self.software_version.is_some() {
            tracing::warn!("DesignMetadata exceeds 16 KiB, dropping software_version");
            self.software_version = None;
        }
        if self.serialized_len() > DESIGN_METADATA_MAX_BYTES && self.raw_camera.is_some() {
            tracing::warn!("DesignMetadata exceeds 16 KiB, dropping raw_camera");
            self.raw_camera = None;
        }
        if self.serialized_len() > DESIGN_METADATA_MAX_BYTES {
            if let Some(ref s) = self.software {
                if s.len() > 128 {
                    tracing::warn!("DesignMetadata exceeds 16 KiB, truncating software to 128 B");
                    self.software = Some(truncate_utf8_bytes(s, 128));
                }
            }
        }
        if self.serialized_len() > DESIGN_METADATA_MAX_BYTES && self.color_mode.is_some() {
            tracing::warn!("DesignMetadata exceeds 16 KiB, dropping color_mode");
            self.color_mode = None;
        }
    }

    pub fn serialized_len(&self) -> usize {
        serde_json::to_vec(self).map(|v| v.len()).unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.software.is_none()
            && self.software_version.is_none()
            && self.color_mode.is_none()
            && self.bit_depth.is_none()
            && self.dpi.is_none()
            && self.canvas.is_none()
            && self.layer_count.is_none()
            && self.raw_camera.is_none()
            && self.dicom.is_none()
            && self.extra.is_empty()
    }
}

// ============================================================================
// ResourceLimits, ZIP Budget, XML Limits, and Raster Preflight (Spec §3.2)
// ============================================================================

pub const ZIP_MAX_ENTRIES: usize = 4_096;
pub const ZIP_MAX_ENTRY_BYTES: u64 = 32 * 1024 * 1024; // 32 MiB
pub const ZIP_MAX_TOTAL_BYTES: u64 = 64 * 1024 * 1024; // 64 MiB (shared across nested archives)
pub const ZIP_MAX_COMPRESSION_RATIO: u64 = 100;
pub const ZIP_MAX_DEPTH: usize = 2;
pub const ZIP_MAX_TEXT_BYTES: usize = 4 * 1024 * 1024; // 4 MiB

pub const XML_MAX_DEPTH: usize = 32;
pub const XML_MAX_NODES: usize = 200_000;
pub const XML_MAX_VALUE_BYTES: usize = 256 * 1024; // 256 KiB
pub const XML_MAX_TEXT_BYTES: usize = 4 * 1024 * 1024; // 4 MiB

pub const RASTER_MAX_PIXELS_P0: u64 = 16_777_216; // 4096^2 = 16 MP
pub const RASTER_MAX_PIXELS_P1_RAW_JPEG: u64 = 64_000_000; // 64 MP (P1 RAW embedded 8-bit JPEG only)
pub const RASTER_MAX_TASK_BYTES: u64 = 268_435_456; // 256 MiB
pub const RASTER_GLOBAL_BUDGET_BYTES: u64 = 536_870_912; // 512 MiB
pub const RASTER_MAX_BLOB_BYTES: u64 = 32 * 1024 * 1024; // 32 MiB

pub const VISION_API_MAX_PAYLOAD_BYTES: usize = 12 * 1024 * 1024; // 12 MiB
pub const VISION_API_MAX_PIXEL_BYTES: u64 = 8 * 1024 * 1024; // 8 MiB
pub const VISION_API_MAX_EDGE: u32 = 1024;
pub const COVER_WEBP_MAX_BYTES: usize = 384 * 1024; // 384 KiB (<= 512 KiB base64)

#[derive(Debug, Clone, Copy)]
pub struct ResourceLimits {
    pub zip_max_entries: usize,
    pub zip_max_entry_bytes: u64,
    pub zip_max_total_bytes: u64,
    pub zip_max_compression_ratio: u64,
    pub zip_max_depth: usize,
    pub zip_max_text_bytes: usize,
    pub xml_max_depth: usize,
    pub xml_max_nodes: usize,
    pub xml_max_value_bytes: usize,
    pub xml_max_text_bytes: usize,
    pub raster_max_pixels: u64,
    pub raster_max_task_bytes: u64,
    pub raster_max_blob_bytes: u64,
}

impl Default for ResourceLimits {
    fn default() -> Self {
        Self {
            zip_max_entries: ZIP_MAX_ENTRIES,
            zip_max_entry_bytes: ZIP_MAX_ENTRY_BYTES,
            zip_max_total_bytes: ZIP_MAX_TOTAL_BYTES,
            zip_max_compression_ratio: ZIP_MAX_COMPRESSION_RATIO,
            zip_max_depth: ZIP_MAX_DEPTH,
            zip_max_text_bytes: ZIP_MAX_TEXT_BYTES,
            xml_max_depth: XML_MAX_DEPTH,
            xml_max_nodes: XML_MAX_NODES,
            xml_max_value_bytes: XML_MAX_VALUE_BYTES,
            xml_max_text_bytes: XML_MAX_TEXT_BYTES,
            raster_max_pixels: RASTER_MAX_PIXELS_P0,
            raster_max_task_bytes: RASTER_MAX_TASK_BYTES,
            raster_max_blob_bytes: RASTER_MAX_BLOB_BYTES,
        }
    }
}

/// Shared cumulative decompression budget across nested ZIP containers (Spec §3.2).
/// Nested child archives share the exact same `total_expanded` atomic counter — NEVER reset per depth.
#[derive(Debug, Clone)]
pub struct ZipBudgetTracker {
    limits: ResourceLimits,
    depth: usize,
    total_expanded: Arc<AtomicU64>,
}

impl ZipBudgetTracker {
    pub fn new(limits: ResourceLimits) -> Self {
        Self {
            limits,
            depth: 0,
            total_expanded: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn limits(&self) -> ResourceLimits {
        self.limits
    }

    pub fn depth(&self) -> usize {
        self.depth
    }

    pub fn total_expanded(&self) -> u64 {
        self.total_expanded.load(Ordering::Relaxed)
    }

    /// Enter a nested archive while sharing the parent's `total_expanded` budget.
    pub fn enter_nested(&self) -> Result<Self, LayerErrorCode> {
        let next_depth = self.depth + 1;
        if next_depth > self.limits.zip_max_depth {
            return Err(LayerErrorCode::ARCHIVE_LIMIT_EXCEEDED);
        }
        Ok(Self {
            limits: self.limits,
            depth: next_depth,
            total_expanded: Arc::clone(&self.total_expanded),
        })
    }

    pub fn check_entry_count(&self, entry_count: usize) -> Result<(), LayerErrorCode> {
        if entry_count > self.limits.zip_max_entries {
            return Err(LayerErrorCode::ARCHIVE_LIMIT_EXCEEDED);
        }
        Ok(())
    }

    pub fn check_entry_header(
        &self,
        compressed_size: u64,
        uncompressed_size: u64,
    ) -> Result<(), LayerErrorCode> {
        if uncompressed_size > self.limits.zip_max_entry_bytes {
            return Err(LayerErrorCode::ARCHIVE_LIMIT_EXCEEDED);
        }
        if uncompressed_size > 0 {
            if compressed_size == 0 {
                return Err(LayerErrorCode::ARCHIVE_LIMIT_EXCEEDED);
            }
            // 小于 1 MiB 的高冗余单色位图（如 CorelDRAW 内嵌 BMP 缩略图）压缩比常 > 100x，
            // 仅对超过 1 MiB 的解压体积启用压缩比防炸弹门控，避免误杀合法小缩略图。
            const ZIP_RATIO_CHECK_MIN_BYTES: u64 = 1024 * 1024;
            if uncompressed_size > ZIP_RATIO_CHECK_MIN_BYTES {
                let ratio = uncompressed_size / compressed_size;
                if ratio > self.limits.zip_max_compression_ratio {
                    return Err(LayerErrorCode::ARCHIVE_LIMIT_EXCEEDED);
                }
            }
        }
        Ok(())
    }

    /// Consume `bytes` from the shared cumulative decompression budget.
    pub fn consume_bytes(&self, bytes: u64) -> Result<(), LayerErrorCode> {
        let prev = self.total_expanded.fetch_add(bytes, Ordering::Relaxed);
        let new_total = prev.saturating_add(bytes);
        if new_total > self.limits.zip_max_total_bytes {
            return Err(LayerErrorCode::ARCHIVE_LIMIT_EXCEEDED);
        }
        Ok(())
    }

    /// Read from `reader` enforcing both single-entry limit, compression ratio, and shared cumulative budget.
    pub fn read_entry_bounded<R: Read>(
        &self,
        reader: &mut R,
        compressed_size: u64,
        declared_uncompressed_size: u64,
    ) -> Result<Vec<u8>, LayerErrorCode> {
        self.check_entry_header(compressed_size, declared_uncompressed_size)?;
        let cap = declared_uncompressed_size.min(64 * 1024) as usize;
        let mut out = Vec::with_capacity(cap);
        let mut buf = [0u8; 16 * 1024];
        let mut entry_total: u64 = 0;
        loop {
            let n = reader
                .read(&mut buf)
                .map_err(|_| LayerErrorCode::CORRUPT_ASSET)?;
            if n == 0 {
                break;
            }
            let n_u64 = n as u64;
            entry_total = entry_total.saturating_add(n_u64);
            if entry_total > self.limits.zip_max_entry_bytes {
                return Err(LayerErrorCode::ARCHIVE_LIMIT_EXCEEDED);
            }
            const ZIP_RATIO_CHECK_MIN_BYTES: u64 = 1024 * 1024;
            if compressed_size > 0
                && entry_total > ZIP_RATIO_CHECK_MIN_BYTES
                && entry_total / compressed_size > self.limits.zip_max_compression_ratio
            {
                return Err(LayerErrorCode::ARCHIVE_LIMIT_EXCEEDED);
            }
            self.consume_bytes(n_u64)?;
            out.extend_from_slice(&buf[..n]);
        }
        Ok(out)
    }
}

/// Pre-allocation raster budget check (Spec §3.2).
///
/// MUST be invoked BEFORE allocating any pixel buffer:
/// - `w == 0 || h == 0 || channels == 0` -> `CORRUPT_ASSET`
/// - `blob_len > RASTER_MAX_BLOB_BYTES (32 MiB)` -> `PIXEL_BUDGET_EXCEEDED`
/// - `w * h` checked_mul overflow or `> max_pixels` -> `PIXEL_BUDGET_EXCEEDED`
/// - `pixels * channels * bytes_per_channel` checked_mul overflow or `> max_task_bytes` -> `PIXEL_BUDGET_EXCEEDED`
pub fn preflight_raster(
    width: u32,
    height: u32,
    channels: u8,
    bit_depth: u8,
    blob_len: u64,
    max_pixels: u64,
    max_task_bytes: u64,
) -> Result<u64, LayerErrorCode> {
    if width == 0 || height == 0 || channels == 0 {
        return Err(LayerErrorCode::CORRUPT_ASSET);
    }
    if blob_len > RASTER_MAX_BLOB_BYTES {
        return Err(LayerErrorCode::PIXEL_BUDGET_EXCEEDED);
    }
    let pixels = (width as u64)
        .checked_mul(height as u64)
        .ok_or(LayerErrorCode::PIXEL_BUDGET_EXCEEDED)?;
    if pixels > max_pixels {
        return Err(LayerErrorCode::PIXEL_BUDGET_EXCEEDED);
    }
    let bytes_per_channel = ((bit_depth.max(8) as u64) + 7) / 8;
    let total_bytes = pixels
        .checked_mul(channels as u64)
        .and_then(|v| v.checked_mul(bytes_per_channel))
        .ok_or(LayerErrorCode::PIXEL_BUDGET_EXCEEDED)?;
    if total_bytes > max_task_bytes {
        return Err(LayerErrorCode::PIXEL_BUDGET_EXCEEDED);
    }
    Ok(total_bytes)
}

/// Convenience P0 preflight with standard 16 MP / 256 MiB bounds.
pub fn preflight_raster_p0(
    width: u32,
    height: u32,
    channels: u8,
    bit_depth: u8,
    blob_len: u64,
) -> Result<u64, LayerErrorCode> {
    preflight_raster(
        width,
        height,
        channels,
        bit_depth,
        blob_len,
        RASTER_MAX_PIXELS_P0,
        RASTER_MAX_TASK_BYTES,
    )
}

/// Validate XML raw bytes for forbidden DTD/ENTITY declarations before parsing (Spec §3.2).
pub fn reject_xml_dtd_or_entity(raw: &[u8]) -> Result<(), LayerErrorCode> {
    // Case-insensitive ASCII scan for `<!DOCTYPE` or `<!ENTITY`
    let upper: Vec<u8> = raw.iter().map(|b| b.to_ascii_uppercase()).collect();
    if upper.windows(9).any(|w| w == b"<!DOCTYPE") || upper.windows(8).any(|w| w == b"<!ENTITY") {
        return Err(LayerErrorCode::XML_LIMIT_EXCEEDED);
    }
    Ok(())
}

// ============================================================================
// Single-fd O(1) File Fingerprint (Spec §3.2)
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FingerprintError {
    Io(String),
    StaleFingerprint,
}

impl std::fmt::Display for FingerprintError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "fingerprint I/O error: {}", e),
            Self::StaleFingerprint => write!(f, "STALE_FINGERPRINT"),
        }
    }
}

impl std::error::Error for FingerprintError {}

/// Compute `mtime_ms = floor(unix_epoch_mtime_nsec / 1_000_000).max(0)` without float precision loss.
/// Aligns bit-for-bit with JS `BigInt`: `mtimeNs < 0n ? 0n : mtimeNs / 1_000_000n`.
pub fn mtime_nsec_to_ms(mtime_nsec_since_epoch: i128) -> u64 {
    if mtime_nsec_since_epoch <= 0 {
        0
    } else {
        (mtime_nsec_since_epoch / 1_000_000) as u64
    }
}

fn fstat_size_and_mtime_ms(file: &File) -> Result<(u64, u64), FingerprintError> {
    let meta = file
        .metadata()
        .map_err(|e| FingerprintError::Io(e.to_string()))?;
    let size = meta.len();
    let mtime_ms = match meta.modified() {
        Ok(sys_time) => match sys_time.duration_since(UNIX_EPOCH) {
            Ok(dur) => {
                let nsec = (dur.as_secs() as i128) * 1_000_000_000i128 + (dur.subsec_nanos() as i128);
                mtime_nsec_to_ms(nsec)
            }
            Err(_) => 0, // Pre-1970 (e.g. Windows 1601 epoch) clamps to 0
        },
        Err(_) => 0,
    };
    Ok((size, mtime_ms))
}

/// Compute O(1) fast version fingerprint from an already-opened read-only `&File` (Spec §3.2).
///
/// Format: `"v1:{size}:{mtime_ms}:{head_hex64}:{tail_hex64}"`
/// - Performs `fstat` before and after reading head/tail 64 KiB on the same fd.
/// - Returns `Err(FingerprintError::StaleFingerprint)` if `(size, mtime_ms)` changed mid-read.
/// - For `size < 131_072`, `head_hex64 == tail_hex64 == blake3(full_file)`.
pub fn file_fingerprint(file: &File) -> Result<String, FingerprintError> {
    const SAMPLE_LEN: u64 = 65_536; // 64 KiB
    const SMALL_THRESHOLD: u64 = 131_072; // 128 KiB

    let (size_before, mtime_before) = fstat_size_and_mtime_ms(file)?;

    let mut f = file;
    f.seek(SeekFrom::Start(0))
        .map_err(|e| FingerprintError::Io(e.to_string()))?;

    let (head_hex, tail_hex) = if size_before < SMALL_THRESHOLD {
        let mut buf = vec![0u8; size_before as usize];
        f.read_exact(&mut buf)
            .map_err(|e| FingerprintError::Io(e.to_string()))?;
        let digest = blake3_hex(&buf);
        (digest.clone(), digest)
    } else {
        let mut head_buf = vec![0u8; SAMPLE_LEN as usize];
        f.read_exact(&mut head_buf)
            .map_err(|e| FingerprintError::Io(e.to_string()))?;
        f.seek(SeekFrom::Start(size_before - SAMPLE_LEN))
            .map_err(|e| FingerprintError::Io(e.to_string()))?;
        let mut tail_buf = vec![0u8; SAMPLE_LEN as usize];
        f.read_exact(&mut tail_buf)
            .map_err(|e| FingerprintError::Io(e.to_string()))?;
        (blake3_hex(&head_buf), blake3_hex(&tail_buf))
    };

    // Reset cursor to 0 so downstream callers sharing this fd start cleanly.
    let _ = f.seek(SeekFrom::Start(0));

    let (size_after, mtime_after) = fstat_size_and_mtime_ms(file)?;
    if size_before != size_after || mtime_before != mtime_after {
        return Err(FingerprintError::StaleFingerprint);
    }

    Ok(format!(
        "v1:{}:{}:{}:{}",
        size_before, mtime_before, head_hex, tail_hex
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn blake3_matches_official_test_vectors() {
        // Official BLAKE3 test vector for empty input ""
        assert_eq!(
            blake3_hex(b""),
            "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262"
        );
        // Official BLAKE3 test vector for 3 bytes [0, 1, 2]
        assert_eq!(
            blake3_hex(&[0, 1, 2]),
            "e1be4d7a8ab5560aa4199eea339849ba8e293d55ca0a81006726d184519e647f"
        );
        // Multi-chunk (> 1024 bytes): 2048 bytes of i % 251 (verified against official blake3 C impl)
        let input_2048: Vec<u8> = (0..2048).map(|i| (i % 251) as u8).collect();
        assert_eq!(
            blake3_hex(&input_2048),
            "e776b6028c7cd22a4d0ba182a8bf62205d2ef576467e838ed6f2529b85fba24a"
        );
    }

    #[test]
    fn legacy_perception_result_without_layer_errors_deserializes_cleanly() {
        let legacy_json = serde_json::json!({
            "file_path": "/tmp/sample.psd",
            "mime_type": "image/vnd.adobe.photoshop",
            "file_size": 1024,
            "category": "image",
            "markdown_content": "",
            "ocr_text": null,
            "metadata": {},
            "file_source": null,
            "file_source_code": null,
            "source_url": null,
            "workflow_state": null,
            "workflow_state_code": null,
            "security_level": null,
            "security_level_code": null,
            "has_watermark": null,
            "watermark_level": null,
            "watermark_status": null,
            "has_mosaic": null,
            "mosaic_level": null,
            "mosaic_status": null,
            "has_text": null,
            "aesthetic_score": null,
            "quality_score": null,
            "photo_type": null,
            "quality_issues": [],
            "visual_tags": [],
            "morphology_tags": [],
            "clip_tags": [],
            "nsfw_tags": [],
            "sensitive_types": [],
            "content_rating": null,
            "audio_events": [],
            "geo_address": null,
            "phash": null,
            "is_corrupted": false,
            "benchmark": null
        });
        let parsed: crate::OmniPerceptionResult =
            serde_json::from_value(legacy_json).expect("legacy JSON without layer_errors must deserialize");
        assert!(parsed.layer_errors.is_empty());
        assert!(parsed.file_fingerprint.is_none());
        assert!(parsed.snapshot_decision.is_none());
        assert!(parsed.cover_meta.is_none());
    }

    #[test]
    fn mtime_nsec_to_ms_matches_js_bigint_boundaries() {
        // Negative / Windows 1601 epoch clamps to 0
        assert_eq!(mtime_nsec_to_ms(-11_644_473_600_000_000_000), 0);
        assert_eq!(mtime_nsec_to_ms(-1), 0);
        assert_eq!(mtime_nsec_to_ms(0), 0);
        // .9999 ms boundary (floor, never round up!)
        assert_eq!(mtime_nsec_to_ms(1_700_000_000_999_999_900), 1_700_000_000_999);
        // .0001 ms boundary
        assert_eq!(mtime_nsec_to_ms(1_700_000_000_000_100_000), 1_700_000_000_000);
    }

    #[test]
    fn file_fingerprint_small_and_large_files() {
        let dir = std::env::temp_dir().join(format!(
            "omni_fp_test_{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);

        // Small file (< 128 KiB): head == tail
        let small_path = dir.join("small.bin");
        std::fs::write(&small_path, b"hello-firefly-design").unwrap();
        let f_small = File::open(&small_path).unwrap();
        let fp_small = file_fingerprint(&f_small).unwrap();
        let parts: Vec<&str> = fp_small.split(':').collect();
        assert_eq!(parts.len(), 5);
        assert_eq!(parts[0], "v1");
        assert_eq!(parts[1], "20");
        assert_eq!(parts[3], parts[4]);
        assert_eq!(parts[3], blake3_hex(b"hello-firefly-design"));

        // Large file (>= 128 KiB): head != tail
        let large_path = dir.join("large.bin");
        let mut buf = vec![0xAAu8; 65_536];
        buf.extend_from_slice(&vec![0x55u8; 65_536]);
        buf.extend_from_slice(&vec![0xBBu8; 1024]);
        std::fs::write(&large_path, &buf).unwrap();
        let f_large = File::open(&large_path).unwrap();
        let fp_large = file_fingerprint(&f_large).unwrap();
        let lparts: Vec<&str> = fp_large.split(':').collect();
        assert_eq!(lparts.len(), 5);
        assert_eq!(lparts[1], buf.len().to_string());
        assert_ne!(lparts[3], lparts[4]);
        assert_eq!(lparts[3], blake3_hex(&buf[..65_536]));
        assert_eq!(lparts[4], blake3_hex(&buf[buf.len() - 65_536..]));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn preflight_raster_blocks_overflow_and_oversized_cmyk16() {
        // Zero dimensions -> CORRUPT_ASSET
        assert_eq!(
            preflight_raster_p0(0, 100, 4, 8, 1024),
            Err(LayerErrorCode::CORRUPT_ASSET)
        );
        // u64::checked_mul overflow -> PIXEL_BUDGET_EXCEEDED
        assert_eq!(
            preflight_raster(u32::MAX, u32::MAX, 4, 16, 1024, u64::MAX, RASTER_MAX_TASK_BYTES),
            Err(LayerErrorCode::PIXEL_BUDGET_EXCEEDED)
        );
        // 16-bit CMYK 8000x8000 = 64M * 4 * 2 = 512 MiB > 256 MiB -> PIXEL_BUDGET_EXCEEDED
        assert_eq!(
            preflight_raster_p0(8000, 8000, 4, 16, 1024),
            Err(LayerErrorCode::PIXEL_BUDGET_EXCEEDED)
        );
        // Valid 1024x1024 RGBA8 = 4 MiB
        assert_eq!(
            preflight_raster_p0(1024, 1024, 4, 8, 1024),
            Ok(4 * 1024 * 1024)
        );
    }

    #[test]
    fn zip_budget_tracker_shares_cumulative_budget_across_nested_archives() {
        let limits = ResourceLimits {
            zip_max_total_bytes: 100,
            zip_max_depth: 2,
            ..Default::default()
        };
        let parent = ZipBudgetTracker::new(limits);
        assert!(parent.consume_bytes(60).is_ok());

        let child = parent.enter_nested().unwrap();
        assert_eq!(child.depth(), 1);
        // Child shares parent's 60 bytes; consuming 50 more exceeds 100!
        assert_eq!(child.consume_bytes(50), Err(LayerErrorCode::ARCHIVE_LIMIT_EXCEEDED));

        let grandchild = child.enter_nested().unwrap();
        assert_eq!(grandchild.depth(), 2);
        // Depth 3 exceeds zip_max_depth=2
        assert_eq!(grandchild.enter_nested().unwrap_err(), LayerErrorCode::ARCHIVE_LIMIT_EXCEEDED);
    }

    #[test]
    fn design_metadata_enforces_truncation_and_preserves_5_non_droppable_fields() {
        let mut meta = DesignMetadata {
            software: Some("A".repeat(400)),
            software_version: Some("1.0".to_string()),
            color_mode: Some("CMYK".to_string()),
            bit_depth: Some(16),
            dpi: Some(300.0),
            canvas: Some(DesignCanvas { w: 3840, h: 2160 }),
            layer_count: Some(42),
            dicom: Some(DicomMetadata {
                modality: Some("CT".to_string()),
                rows: Some(512),
                columns: Some(512),
                bits_allocated: Some(16),
                photometric: Some("MONOCHROME2".to_string()),
            }),
            ..Default::default()
        };
        // Insert 20 valid extra entries + 1 oversized (>256B) + 1 duplicate of reserved key
        for i in 0..20 {
            meta.extra.insert(format!("k{:02}", i), "val".to_string());
        }
        meta.extra.insert("oversized".to_string(), "X".repeat(300));
        meta.extra.insert("software".to_string(), "shadow".to_string());

        meta.normalize_and_truncate();
        assert_eq!(meta.software.as_deref().unwrap().len(), 256);
        assert!(!meta.extra.contains_key("oversized"));
        assert!(!meta.extra.contains_key("software"));
        assert_eq!(meta.extra.len(), 16);
        assert!(meta.serialized_len() <= DESIGN_METADATA_MAX_BYTES);
        // 5 non-droppable fields intact
        assert_eq!(meta.bit_depth, Some(16));
        assert_eq!(meta.dpi, Some(300.0));
        assert_eq!(meta.canvas, Some(DesignCanvas { w: 3840, h: 2160 }));
        assert_eq!(meta.layer_count, Some(42));
        assert!(meta.dicom.is_some());
    }

    #[test]
    fn xml_dtd_and_entity_rejected() {
        let dtd = b"<?xml version=\"1.0\"?><!DOCTYPE foo [<!ENTITY xxe SYSTEM \"file:///etc/passwd\">]><svg/>";
        assert_eq!(reject_xml_dtd_or_entity(dtd), Err(LayerErrorCode::XML_LIMIT_EXCEEDED));
        let clean = b"<svg><title>Hello</title></svg>";
        assert!(reject_xml_dtd_or_entity(clean).is_ok());
    }
}
