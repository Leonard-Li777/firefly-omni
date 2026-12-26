//! `profile.rs` — 目录画像高速采样引擎（Everything IPC 优先 + Rust 多线程分层 BFS 降轨）
//!
//! 为桌面端 `DirectoryProfiler` 提供零 ML、免 UAC、受严格时间盒与配额约束的目录画像采样：
//! 1. Windows 下若 Everything 后台运行且索引命中，通过 `WM_COPYDATA QUERY2W`（空关键词 `path:"dir"`）
//!    毫秒级召回目录树条目，并按深度、自适应下钻阈值与子树均衡配额聚合；
//! 2. Everything 不可用、超时或返回空集时，限频告警并无缝降轨至 Rust `std::thread::scope`
//!    并行分层 BFS，严格遵守 `time_budget_ms`、`max_depth`/`adaptive_max_depth`、`adaptive_min_samples`、
//!    `per_subtree_quota` 与隐藏/黑名单目录剪枝契约。

use crate::{
    is_everything_available, num_threads, query_everything_ipc_with_timeout,
    warn_everything_fallback_rate_limited, FsSearchItem,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

const OBSERVED_ENTRY_DEPTH0_CAP: usize = 80;
const OBSERVED_ENTRY_DEPTH1_CAP: usize = 48;
const TOP_LEVEL_SUBDIR_CAP: usize = 24;
const SAMPLED_FILE_NAMES_CAP: usize = 300;
const SAMPLED_FILE_NAMES_PER_EXT_CAP: usize = 48;
const MEDIA_CANDIDATES_PER_MODALITY_CAP: usize = 30;
const DEFERRED_QUEUE_CAP: usize = 200;
const BFS_QUEUE_CAP: usize = 1000;

/// 与桌面端 `directory-profiler-service.ts::IGNORED_DIRECTORY_NAMES` 保持完全一致
const IGNORED_DIRECTORY_NAMES: &[&str] = &[
    ".git",
    ".svn",
    ".hg",
    "node_modules",
    "$recycle.bin",
    "system volume information",
    "__pycache__",
    ".venv",
    "venv",
    ".cargo",
    "target",
    "target-runs",
    "dist",
    "dist-electron",
    "build",
    "out",
    ".next",
    ".nuxt",
    "pods",
    ".idea",
    ".vscode",
    ".trash",
    ".ds_store",
    ".worktrees",
];

const VIDEO_EXTENSIONS: &[&str] = &[
    "mp4", "mkv", "mov", "avi", "wmv", "flv", "webm", "m4v", "rmvb", "rm", "3gp", "ts", "mpg",
    "mpeg", "vob", "m2ts", "mts",
];

const AUDIO_EXTENSIONS: &[&str] = &[
    "mp3", "wav", "flac", "aac", "ogg", "m4a", "ape", "wma", "opus", "dsf", "dff",
];

const IMAGE_EXTENSIONS: &[&str] = &[
    "jpg", "jpeg", "png", "gif", "webp", "svg", "bmp", "ico", "tiff", "tif", "heic", "heif",
    "avif", "raw", "cr2", "cr3", "nef", "arw", "dng", "psd", "ai", "eps", "sketch", "xd", "fig",
];

fn is_ignored_dir_name(lower_name: &str) -> bool {
    IGNORED_DIRECTORY_NAMES.contains(&lower_name)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MediaModality {
    Video,
    Audio,
    Pdf,
    Image,
}

fn classify_media_modality(ext_lower: &str) -> Option<MediaModality> {
    if ext_lower.is_empty() {
        return None;
    }
    if ext_lower == "pdf" {
        return Some(MediaModality::Pdf);
    }
    if VIDEO_EXTENSIONS.contains(&ext_lower) {
        return Some(MediaModality::Video);
    }
    if AUDIO_EXTENSIONS.contains(&ext_lower) {
        return Some(MediaModality::Audio);
    }
    if IMAGE_EXTENSIONS.contains(&ext_lower) {
        return Some(MediaModality::Image);
    }
    None
}

fn extract_ext_lower(file_name: &str) -> String {
    Path::new(file_name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default()
}

/// 目录画像采样配置参数
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsProfileOptions {
    /// 初始扫描深度（默认 2，表示深度 0/1/2）
    #[serde(default = "default_max_depth")]
    pub max_depth: usize,
    /// 自适应下钻最大深度（默认 5；若等于 max_depth 则严格截断）
    #[serde(default = "default_adaptive_max_depth")]
    pub adaptive_max_depth: usize,
    /// 触发逐层下钻的最低样本数阈值（默认 3000）
    #[serde(default = "default_adaptive_min_samples")]
    pub adaptive_min_samples: usize,
    /// 最大采样文件数上限（默认 3000）
    #[serde(default = "default_max_files")]
    pub max_files: usize,
    /// 总时间预算（毫秒，默认 1500，钳制在 100..=15000）
    #[serde(default = "default_time_budget_ms")]
    pub time_budget_ms: u64,
    /// 是否允许优先尝试 Everything IPC（默认 true，单测可显式关闭测试 fast_walk）
    #[serde(default = "default_enable_everything")]
    pub enable_everything: bool,
}

fn default_max_depth() -> usize {
    2
}
fn default_adaptive_max_depth() -> usize {
    5
}
fn default_adaptive_min_samples() -> usize {
    3000
}
fn default_max_files() -> usize {
    3000
}
fn default_time_budget_ms() -> u64 {
    1500
}
fn default_enable_everything() -> bool {
    true
}

impl Default for FsProfileOptions {
    fn default() -> Self {
        Self {
            max_depth: default_max_depth(),
            adaptive_max_depth: default_adaptive_max_depth(),
            adaptive_min_samples: default_adaptive_min_samples(),
            max_files: default_max_files(),
            time_budget_ms: default_time_budget_ms(),
            enable_everything: default_enable_everything(),
        }
    }
}

impl FsProfileOptions {
    pub fn sanitized(mut self) -> Self {
        self.max_depth = self.max_depth.min(10);
        self.adaptive_max_depth = self.adaptive_max_depth.clamp(self.max_depth, 10);
        self.adaptive_min_samples = self.adaptive_min_samples.clamp(1, 50_000);
        self.max_files = self.max_files.clamp(1, 50_000);
        self.time_budget_ms = self.time_budget_ms.clamp(100, 15_000);
        self
    }
}

/// 供 L0 体积分位数与 L1 媒体头探针复用的候选媒体文件
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct FsProfileCandidateFile {
    pub path: String,
    pub name: String,
    pub ext: String,
    pub size: u64,
}

/// 目录画像采样响应体
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsProfileResponse {
    pub total_sampled: usize,
    pub counts_by_ext: HashMap<String, usize>,
    pub observed_entry_names: Vec<String>,
    pub top_level_sub_dir_names: Vec<String>,
    pub sampled_file_names: Vec<String>,
    pub media_candidates: Vec<FsProfileCandidateFile>,
    pub effective_depth: usize,
    pub duration_ms: u64,
    pub hit_time_budget: bool,
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

struct MediaCandidateBuckets {
    video: Vec<FsProfileCandidateFile>,
    audio: Vec<FsProfileCandidateFile>,
    pdf: Vec<FsProfileCandidateFile>,
    image: Vec<FsProfileCandidateFile>,
}

impl MediaCandidateBuckets {
    fn new() -> Self {
        Self {
            video: Vec::new(),
            audio: Vec::new(),
            pdf: Vec::new(),
            image: Vec::new(),
        }
    }

    fn needs_more(&self, modality: MediaModality) -> bool {
        match modality {
            MediaModality::Video => self.video.len() < MEDIA_CANDIDATES_PER_MODALITY_CAP,
            MediaModality::Audio => self.audio.len() < MEDIA_CANDIDATES_PER_MODALITY_CAP,
            MediaModality::Pdf => self.pdf.len() < MEDIA_CANDIDATES_PER_MODALITY_CAP,
            MediaModality::Image => self.image.len() < MEDIA_CANDIDATES_PER_MODALITY_CAP,
        }
    }

    fn push(&mut self, modality: MediaModality, item: FsProfileCandidateFile) {
        let bucket = match modality {
            MediaModality::Video => &mut self.video,
            MediaModality::Audio => &mut self.audio,
            MediaModality::Pdf => &mut self.pdf,
            MediaModality::Image => &mut self.image,
        };
        if bucket.len() < MEDIA_CANDIDATES_PER_MODALITY_CAP {
            bucket.push(item);
        }
    }

    fn into_vec(mut self) -> Vec<FsProfileCandidateFile> {
        let mut out = Vec::with_capacity(
            self.video.len() + self.audio.len() + self.pdf.len() + self.image.len(),
        );
        out.append(&mut self.video);
        out.append(&mut self.audio);
        out.append(&mut self.pdf);
        out.append(&mut self.image);
        out
    }
}

/// 统一双轨目录画像入口（Everything IPC 优先 + Rust 多线程分层 BFS 降轨）
pub fn profile_directory(dir: &str, opts: FsProfileOptions) -> FsProfileResponse {
    let start = Instant::now();
    let opts = opts.sanitized();
    let deadline = start + Duration::from_millis(opts.time_budget_ms);
    let root = Path::new(dir);

    if dir.trim().is_empty() || !root.exists() || !root.is_dir() {
        let err_msg = if dir.trim().is_empty() || !root.exists() {
            format!("目录不存在: {dir}")
        } else {
            format!("目标路径不是目录: {dir}")
        };
        return FsProfileResponse {
            total_sampled: 0,
            counts_by_ext: HashMap::new(),
            observed_entry_names: Vec::new(),
            top_level_sub_dir_names: Vec::new(),
            sampled_file_names: Vec::new(),
            media_candidates: Vec::new(),
            effective_depth: opts.max_depth,
            duration_ms: start.elapsed().as_millis() as u64,
            hit_time_budget: false,
            source: "fast_walk".to_string(),
            error: Some(err_msg),
        };
    }

    #[cfg(windows)]
    if opts.enable_everything {
        if is_everything_available() {
            // 为 Everything IPC 分配最多一半总预算（上限 600ms，下限 50ms 且不超过总预算的一半），
            // 确保若 Everything 阻塞或未索引目标目录，仍保留充足预算无缝降轨至 fast_walk。
            let ipc_timeout_ms = (opts.time_budget_ms / 2).clamp(50, 600);
            let query_limit = (opts.max_files.saturating_mul(2).max(500)).min(50_000);
            match query_everything_ipc_with_timeout(
                dir,
                "",
                query_limit,
                Duration::from_millis(ipc_timeout_ms),
            ) {
                Some(items) if !items.is_empty() => {
                    if let Some(resp) =
                        aggregate_everything_items(root, &items, &opts, start)
                    {
                        if resp.total_sampled > 0 {
                            return resp;
                        }
                        warn_everything_fallback_rate_limited("everything_profile_filtered_empty");
                    }
                }
                Some(_) => {
                    warn_everything_fallback_rate_limited("everything_profile_empty_result");
                }
                None => {
                    warn_everything_fallback_rate_limited("everything_profile_failed_or_timeout");
                }
            }
        } else {
            warn_everything_fallback_rate_limited("everything_window_not_found");
        }
    }

    profile_fast_walk_with_deadline(root, &opts, start, deadline)
}

#[cfg(windows)]
fn relative_components_under_root<'a>(
    item_path: &'a Path,
    root_comps: &[Component<'_>],
) -> Option<Vec<String>> {
    let simplified = dunce::simplified(item_path);
    let item_comps: Vec<Component<'_>> = simplified
        .components()
        .filter(|c| !matches!(c, Component::CurDir))
        .collect();
    if item_comps.len() <= root_comps.len() {
        return None;
    }
    for (r, i) in root_comps.iter().zip(item_comps.iter()) {
        if !r
            .as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case(&i.as_os_str().to_string_lossy())
        {
            return None;
        }
    }
    Some(
        item_comps[root_comps.len()..]
            .iter()
            .map(|c| c.as_os_str().to_string_lossy().to_string())
            .collect(),
    )
}

#[cfg(windows)]
fn aggregate_everything_items(
    root: &Path,
    items: &[FsSearchItem],
    opts: &FsProfileOptions,
    start: Instant,
) -> Option<FsProfileResponse> {
    let root_simplified = dunce::simplified(root);
    let root_comps: Vec<Component<'_>> = root_simplified
        .components()
        .filter(|c| !matches!(c, Component::CurDir))
        .collect();
    if root_comps.is_empty() {
        return None;
    }

    let mut observed_depth0_vec: Vec<String> = Vec::new();
    let mut observed_depth0_set: HashSet<String> = HashSet::new();
    let mut observed_depth1_vec: Vec<String> = Vec::new();
    let mut observed_depth1_set: HashSet<String> = HashSet::new();
    let mut top_level_subdirs: Vec<String> = Vec::new();
    let mut top_level_subdirs_seen: HashSet<String> = HashSet::new();

    struct ParsedFile<'a> {
        depth: usize,
        root_subdir: Option<String>,
        item: &'a FsSearchItem,
    }

    let mut files_by_depth: Vec<Vec<ParsedFile<'_>>> =
        (0..=opts.adaptive_max_depth).map(|_| Vec::new()).collect();

    for item in items {
        let Some(rel) = relative_components_under_root(Path::new(&item.path), &root_comps) else {
            continue;
        };
        if rel.is_empty() {
            continue;
        }
        let depth = rel.len() - 1;

        // 在跳过隐藏/黑名单目录之前先收集深度 0~1 条目名（使 .obsidian 等隐藏特征可见）
        if depth == 0 && observed_depth0_vec.len() < OBSERVED_ENTRY_DEPTH0_CAP {
            let lower = rel[0].trim().to_ascii_lowercase();
            if !lower.is_empty() && observed_depth0_set.insert(lower.clone()) {
                observed_depth0_vec.push(lower);
            }
        } else if depth == 1 && observed_depth1_vec.len() < OBSERVED_ENTRY_DEPTH1_CAP {
            let parent_lower = rel[0].to_ascii_lowercase();
            if !is_ignored_dir_name(&parent_lower) && !parent_lower.starts_with('.') {
                let lower = rel[1].trim().to_ascii_lowercase();
                if !lower.is_empty()
                    && !observed_depth0_set.contains(&lower)
                    && observed_depth1_set.insert(lower.clone())
                {
                    observed_depth1_vec.push(lower);
                }
            }
        }

        // 记录有效顶层子目录
        if depth == 0 && item.is_directory {
            let lower = rel[0].to_ascii_lowercase();
            if !is_ignored_dir_name(&lower) && !lower.starts_with('.') {
                if top_level_subdirs_seen.insert(lower)
                    && top_level_subdirs.len() < TOP_LEVEL_SUBDIR_CAP
                {
                    top_level_subdirs.push(rel[0].clone());
                }
            }
            continue;
        }

        if item.is_directory || depth > opts.adaptive_max_depth {
            continue;
        }

        // 跳过任何位于黑名单或隐藏目录之下、以及隐藏文件本身
        let mut blocked = false;
        for dir_seg in &rel[..rel.len() - 1] {
            let seg_lower = dir_seg.to_ascii_lowercase();
            if is_ignored_dir_name(&seg_lower) || seg_lower.starts_with('.') {
                blocked = true;
                break;
            }
        }
        if blocked || item.name.starts_with('.') {
            continue;
        }

        // 若目录项未被 Everything 单独列出，也可从 rel[0] 补齐有效顶层子目录集合
        if depth >= 1 {
            let top_lower = rel[0].to_ascii_lowercase();
            if !is_ignored_dir_name(&top_lower)
                && !top_lower.starts_with('.')
                && top_level_subdirs_seen.insert(top_lower)
                && top_level_subdirs.len() < TOP_LEVEL_SUBDIR_CAP
            {
                top_level_subdirs.push(rel[0].clone());
            }
        }

        let root_subdir = if depth >= 1 {
            Some(rel[0].clone())
        } else {
            None
        };
        files_by_depth[depth].push(ParsedFile {
            depth,
            root_subdir,
            item,
        });
    }

    // 自适应深度计算：从 max_depth 开始，若累计文件数低于 adaptive_min_samples 则逐层放宽至 adaptive_max_depth
    let mut effective_depth = opts.max_depth;
    let mut cumulative: usize = (0..=effective_depth)
        .map(|d| files_by_depth[d].len())
        .sum();
    while cumulative < opts.adaptive_min_samples && effective_depth < opts.adaptive_max_depth {
        effective_depth += 1;
        cumulative += files_by_depth[effective_depth].len();
    }

    let valid_top_subdirs = top_level_subdirs_seen.len();
    let per_subtree_quota = if valid_top_subdirs >= 2 {
        (opts.max_files / valid_top_subdirs.min(6)).max(40)
    } else {
        opts.max_files
    };

    let mut total_sampled = 0usize;
    let mut counts_by_ext: HashMap<String, usize> = HashMap::new();
    let mut subtree_counts: HashMap<String, usize> = HashMap::new();
    let mut sampled_file_names: Vec<String> = Vec::new();
    let mut sampled_names_per_ext: HashMap<String, usize> = HashMap::new();
    let mut media_buckets = MediaCandidateBuckets::new();

    for depth_bucket in files_by_depth.iter().take(effective_depth + 1) {
        for pf in depth_bucket {
            if total_sampled >= opts.max_files {
                break;
            }
            if let Some(ref sub_key) = pf.root_subdir {
                let entry = subtree_counts.entry(sub_key.clone()).or_insert(0);
                if *entry >= per_subtree_quota {
                    continue;
                }
                *entry += 1;
            }
            let _ = pf.depth;
            total_sampled += 1;
            let ext = pf
                .item
                .extension
                .clone()
                .unwrap_or_else(|| extract_ext_lower(&pf.item.name));
            if !ext.is_empty() {
                *counts_by_ext.entry(ext.clone()).or_insert(0) += 1;
            }
            if sampled_file_names.len() < SAMPLED_FILE_NAMES_CAP {
                let ext_name_cnt = sampled_names_per_ext.entry(ext.clone()).or_insert(0);
                if *ext_name_cnt < SAMPLED_FILE_NAMES_PER_EXT_CAP {
                    *ext_name_cnt += 1;
                    sampled_file_names.push(pf.item.name.clone());
                }
            }
            if let Some(modality) = classify_media_modality(&ext) {
                if media_buckets.needs_more(modality) {
                    media_buckets.push(
                        modality,
                        FsProfileCandidateFile {
                            path: pf.item.path.clone(),
                            name: pf.item.name.clone(),
                            ext,
                            size: pf.item.size,
                        },
                    );
                }
            }
        }
        if total_sampled >= opts.max_files {
            break;
        }
    }

    let mut observed_entry_names = observed_depth0_vec;
    observed_entry_names.extend(observed_depth1_vec);

    Some(FsProfileResponse {
        total_sampled,
        counts_by_ext,
        observed_entry_names,
        top_level_sub_dir_names: top_level_subdirs,
        sampled_file_names,
        media_candidates: media_buckets.into_vec(),
        effective_depth,
        duration_ms: start.elapsed().as_millis() as u64,
        hit_time_budget: false,
        source: "everything".to_string(),
        error: None,
    })
}

struct BfsTask {
    dir_path: PathBuf,
    depth: usize,
    root_subdir: Option<String>,
}

struct ReadDirEntryLite {
    name: String,
    path: PathBuf,
    is_dir: bool,
    is_file: bool,
    is_symlink: bool,
    /// 仅对媒体候选按需延迟读取，避免对数千个普通文本文件做多余 stat
    size_hint: Option<u64>,
}

fn read_single_dir(dir_path: &Path, deadline: Instant) -> Vec<ReadDirEntryLite> {
    if Instant::now() >= deadline {
        return Vec::new();
    }
    let Ok(rd) = fs::read_dir(dir_path) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (idx, entry_res) in rd.enumerate() {
        if idx & 63 == 63 && Instant::now() >= deadline {
            break;
        }
        let Ok(entry) = entry_res else {
            continue;
        };
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().to_string();
        out.push(ReadDirEntryLite {
            name,
            path: entry.path(),
            is_dir: ft.is_dir(),
            is_file: ft.is_file(),
            is_symlink: ft.is_symlink(),
            size_hint: None,
        });
    }
    out
}

/// Rust 多线程分层 BFS 降轨采样（免 UAC、跨 NTFS/FAT32/exFAT/NAS）
pub fn profile_fast_walk(dir: &str, opts: FsProfileOptions) -> FsProfileResponse {
    let start = Instant::now();
    let opts = opts.sanitized();
    let deadline = start + Duration::from_millis(opts.time_budget_ms);
    let root = Path::new(dir);
    if dir.trim().is_empty() || !root.exists() || !root.is_dir() {
        let err_msg = if dir.trim().is_empty() || !root.exists() {
            format!("目录不存在: {dir}")
        } else {
            format!("目标路径不是目录: {dir}")
        };
        return FsProfileResponse {
            total_sampled: 0,
            counts_by_ext: HashMap::new(),
            observed_entry_names: Vec::new(),
            top_level_sub_dir_names: Vec::new(),
            sampled_file_names: Vec::new(),
            media_candidates: Vec::new(),
            effective_depth: opts.max_depth,
            duration_ms: start.elapsed().as_millis() as u64,
            hit_time_budget: false,
            source: "fast_walk".to_string(),
            error: Some(err_msg),
        };
    }
    profile_fast_walk_with_deadline(root, &opts, start, deadline)
}

fn profile_fast_walk_with_deadline(
    root: &Path,
    opts: &FsProfileOptions,
    start: Instant,
    deadline: Instant,
) -> FsProfileResponse {
    let mut current_max_depth = opts.max_depth;
    let mut queue: VecDeque<BfsTask> = VecDeque::new();
    queue.push_back(BfsTask {
        dir_path: root.to_path_buf(),
        depth: 0,
        root_subdir: None,
    });
    let mut deferred_queue: Vec<BfsTask> = Vec::new();

    let mut total_sampled = 0usize;
    let mut hit_time_budget = false;
    let mut counts_by_ext: HashMap<String, usize> = HashMap::new();
    let mut observed_depth0_vec: Vec<String> = Vec::new();
    let mut observed_depth0_set: HashSet<String> = HashSet::new();
    let mut observed_depth1_vec: Vec<String> = Vec::new();
    let mut observed_depth1_set: HashSet<String> = HashSet::new();
    let mut top_level_subdirs: Vec<String> = Vec::new();
    let mut subtree_counts: HashMap<String, usize> = HashMap::new();
    let mut per_subtree_quota = opts.max_files;
    let mut sampled_file_names: Vec<String> = Vec::new();
    let mut sampled_names_per_ext: HashMap<String, usize> = HashMap::new();
    let mut media_buckets = MediaCandidateBuckets::new();

    let threads = num_threads();

    loop {
        if total_sampled >= opts.max_files {
            break;
        }
        if queue.is_empty() {
            // 当前深度已扫完：若样本不足阈值且未超时且还有更深候选目录，自动放宽 1 层继续下钻
            if total_sampled < opts.adaptive_min_samples
                && !deferred_queue.is_empty()
                && current_max_depth < opts.adaptive_max_depth
                && Instant::now() < deadline
            {
                current_max_depth += 1;
                let mut remaining = Vec::new();
                for item in deferred_queue.drain(..) {
                    if item.depth <= current_max_depth {
                        queue.push_back(item);
                    } else {
                        remaining.push(item);
                    }
                }
                deferred_queue = remaining;
                if queue.is_empty() {
                    break;
                }
            } else {
                break;
            }
        }
        if Instant::now() >= deadline {
            hit_time_budget = true;
            break;
        }

        // 取出一批同层待读目录（最多 threads * 4 个）并行 read_dir，兼顾吞吐与早停响应
        let batch_cap = (threads * 4).max(8);
        let mut batch: Vec<BfsTask> = Vec::with_capacity(batch_cap);
        let target_depth = queue.front().map(|t| t.depth).unwrap_or(0);
        while batch.len() < batch_cap {
            let Some(front) = queue.front() else {
                break;
            };
            if front.depth != target_depth {
                break;
            }
            let task = queue.pop_front().unwrap();
            if let Some(ref sub_key) = task.root_subdir {
                if subtree_counts.get(sub_key).copied().unwrap_or(0) >= per_subtree_quota {
                    continue;
                }
            }
            batch.push(task);
        }

        if batch.is_empty() {
            continue;
        }

        // 并发读取本批次目录项（单个目录时直接主线程读，避免线程开销）
        let batch_results: Vec<(BfsTask, Vec<ReadDirEntryLite>)> = if batch.len() <= 2 {
            batch
                .into_iter()
                .map(|task| {
                    let entries = read_single_dir(&task.dir_path, deadline);
                    (task, entries)
                })
                .collect()
        } else {
            let worker_count = threads.min(batch.len());
            let chunk_size = batch.len().div_ceil(worker_count);
            let mut indexed: Vec<(usize, BfsTask)> = batch.into_iter().enumerate().collect();
            let mut collected: Vec<(usize, BfsTask, Vec<ReadDirEntryLite>)> =
                Vec::with_capacity(indexed.len());

            std::thread::scope(|s| {
                let mut handles = Vec::with_capacity(worker_count);
                while !indexed.is_empty() {
                    let take = chunk_size.min(indexed.len());
                    let chunk: Vec<(usize, BfsTask)> = indexed.drain(..take).collect();
                    handles.push(s.spawn(move || {
                        chunk
                            .into_iter()
                            .map(|(idx, task)| {
                                let entries = read_single_dir(&task.dir_path, deadline);
                                (idx, task, entries)
                            })
                            .collect::<Vec<_>>()
                    }));
                }
                for h in handles {
                    if let Ok(part) = h.join() {
                        collected.extend(part);
                    }
                }
            });
            collected.sort_by_key(|(idx, _, _)| *idx);
            collected
                .into_iter()
                .map(|(_, task, entries)| (task, entries))
                .collect()
        };

        for (current, entries) in batch_results {
            if total_sampled >= opts.max_files {
                break;
            }
            let allow_root_drain = current.depth == 0 && total_sampled < opts.max_files;
            if !allow_root_drain && Instant::now() >= deadline {
                hit_time_budget = true;
                break;
            }

            // 深度 0 预统计顶层有效子目录数量与均衡配额
            if current.depth == 0 {
                let mut valid_top_subdirs = 0usize;
                for e in &entries {
                    if e.is_symlink || !e.is_dir {
                        continue;
                    }
                    let lower = e.name.to_ascii_lowercase();
                    if is_ignored_dir_name(&lower) || lower.starts_with('.') {
                        continue;
                    }
                    valid_top_subdirs += 1;
                    if top_level_subdirs.len() < TOP_LEVEL_SUBDIR_CAP {
                        top_level_subdirs.push(e.name.clone());
                    }
                }
                if valid_top_subdirs >= 2 {
                    per_subtree_quota = (opts.max_files / valid_top_subdirs.min(6)).max(40);
                }
            }

            for entry in entries {
                if total_sampled >= opts.max_files {
                    break;
                }
                if !allow_root_drain && Instant::now() >= deadline {
                    hit_time_budget = true;
                    break;
                }
                if entry.is_symlink {
                    continue;
                }

                // 在跳过隐藏/黑名单目录之前先收集深度 0~1 条目名
                if current.depth == 0 && observed_depth0_vec.len() < OBSERVED_ENTRY_DEPTH0_CAP {
                    let lower = entry.name.trim().to_ascii_lowercase();
                    if !lower.is_empty() && observed_depth0_set.insert(lower.clone()) {
                        observed_depth0_vec.push(lower);
                    }
                } else if current.depth == 1
                    && observed_depth1_vec.len() < OBSERVED_ENTRY_DEPTH1_CAP
                {
                    let lower = entry.name.trim().to_ascii_lowercase();
                    if !lower.is_empty()
                        && !observed_depth0_set.contains(&lower)
                        && observed_depth1_set.insert(lower.clone())
                    {
                        observed_depth1_vec.push(lower);
                    }
                }

                if entry.is_dir {
                    let dir_lower = entry.name.to_ascii_lowercase();
                    if is_ignored_dir_name(&dir_lower) || dir_lower.starts_with('.') {
                        continue;
                    }
                    let next_root_subdir = if current.depth == 0 {
                        Some(entry.name.clone())
                    } else {
                        current.root_subdir.clone()
                    };
                    if current.depth < current_max_depth && queue.len() < BFS_QUEUE_CAP {
                        queue.push_back(BfsTask {
                            dir_path: entry.path,
                            depth: current.depth + 1,
                            root_subdir: next_root_subdir,
                        });
                    } else if current.depth == current_max_depth
                        && current_max_depth < opts.adaptive_max_depth
                        && deferred_queue.len() < DEFERRED_QUEUE_CAP
                    {
                        deferred_queue.push(BfsTask {
                            dir_path: entry.path,
                            depth: current.depth + 1,
                            root_subdir: next_root_subdir,
                        });
                    }
                } else if entry.is_file {
                    if entry.name.starts_with('.') {
                        continue;
                    }
                    if let Some(ref sub_key) = current.root_subdir {
                        let sub_cnt = subtree_counts.entry(sub_key.clone()).or_insert(0);
                        if *sub_cnt >= per_subtree_quota {
                            continue;
                        }
                        *sub_cnt += 1;
                    }

                    total_sampled += 1;
                    let ext = extract_ext_lower(&entry.name);
                    if !ext.is_empty() {
                        *counts_by_ext.entry(ext.clone()).or_insert(0) += 1;
                    }
                    if sampled_file_names.len() < SAMPLED_FILE_NAMES_CAP {
                        let ext_name_cnt = sampled_names_per_ext.entry(ext.clone()).or_insert(0);
                        if *ext_name_cnt < SAMPLED_FILE_NAMES_PER_EXT_CAP {
                            *ext_name_cnt += 1;
                            sampled_file_names.push(entry.name.clone());
                        }
                    }
                    if let Some(modality) = classify_media_modality(&ext) {
                        if media_buckets.needs_more(modality) {
                            let size = entry
                                .size_hint
                                .or_else(|| fs::metadata(&entry.path).ok().map(|m| m.len()))
                                .unwrap_or(0);
                            media_buckets.push(
                                modality,
                                FsProfileCandidateFile {
                                    path: dunce::simplified(&entry.path)
                                        .to_string_lossy()
                                        .to_string(),
                                    name: entry.name,
                                    ext,
                                    size,
                                },
                            );
                        }
                    }
                }
            }
        }
    }

    let mut observed_entry_names = observed_depth0_vec;
    observed_entry_names.extend(observed_depth1_vec);

    FsProfileResponse {
        total_sampled,
        counts_by_ext,
        observed_entry_names,
        top_level_sub_dir_names: top_level_subdirs,
        sampled_file_names,
        media_candidates: media_buckets.into_vec(),
        effective_depth: current_max_depth,
        duration_ms: start.elapsed().as_millis() as u64,
        hit_time_budget,
        source: "fast_walk".to_string(),
        error: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn test_profile_adaptive_deepening_and_strict_cutoff() {
        let tmp = TempDir::new().unwrap();
        let deep = tmp.path().join("series").join("year_1999").join("volume_01");
        fs::create_dir_all(&deep).unwrap();
        for i in 0..25 {
            fs::write(deep.join(format!("chapter_{i:02}.txt")), "hello").unwrap();
        }

        let adaptive = profile_directory(
            tmp.path().to_str().unwrap(),
            FsProfileOptions {
                max_depth: 2,
                adaptive_max_depth: 5,
                adaptive_min_samples: 3000,
                max_files: 3000,
                time_budget_ms: 1500,
                enable_everything: false,
            },
        );
        assert_eq!(adaptive.total_sampled, 25);
        assert_eq!(adaptive.counts_by_ext.get("txt").copied(), Some(25));
        assert!(adaptive.effective_depth >= 3);
        assert_eq!(adaptive.source, "fast_walk");

        let strict = profile_directory(
            tmp.path().to_str().unwrap(),
            FsProfileOptions {
                max_depth: 2,
                adaptive_max_depth: 2,
                adaptive_min_samples: 3000,
                max_files: 3000,
                time_budget_ms: 1500,
                enable_everything: false,
            },
        );
        assert_eq!(strict.total_sampled, 0);
        assert_eq!(strict.counts_by_ext.get("txt"), None);
    }

    #[test]
    fn test_profile_captures_hidden_marker_without_recursing_and_skips_ignored() {
        let tmp = TempDir::new().unwrap();
        let obsidian = tmp.path().join(".obsidian");
        let node_modules = tmp.path().join("node_modules");
        let notes = tmp.path().join("notes");
        fs::create_dir_all(&obsidian).unwrap();
        fs::create_dir_all(&node_modules).unwrap();
        fs::create_dir_all(&notes).unwrap();
        fs::write(obsidian.join("secret.md"), "hidden").unwrap();
        fs::write(node_modules.join("pkg.js"), "ignored").unwrap();
        fs::write(notes.join("readme.md"), "visible").unwrap();

        let resp = profile_directory(
            tmp.path().to_str().unwrap(),
            FsProfileOptions {
                enable_everything: false,
                ..FsProfileOptions::default()
            },
        );
        assert!(resp.observed_entry_names.contains(&".obsidian".to_string()));
        assert!(!resp.observed_entry_names.contains(&"secret.md".to_string()));
        assert_eq!(resp.total_sampled, 1);
        assert_eq!(resp.counts_by_ext.get("md").copied(), Some(1));
        assert_eq!(resp.counts_by_ext.get("js"), None);
    }

    #[test]
    fn test_profile_threshold_stops_when_enough_samples_at_level_2() {
        let tmp = TempDir::new().unwrap();
        let l2 = tmp.path().join("l1").join("l2");
        let l3 = l2.join("l3");
        fs::create_dir_all(&l3).unwrap();
        for i in 0..10 {
            fs::write(l2.join(format!("l2_{i}.txt")), "a").unwrap();
        }
        for i in 0..15 {
            fs::write(l3.join(format!("l3_{i}.txt")), "b").unwrap();
        }

        let stop_at_2 = profile_directory(
            tmp.path().to_str().unwrap(),
            FsProfileOptions {
                max_depth: 2,
                adaptive_max_depth: 5,
                adaptive_min_samples: 5,
                max_files: 3000,
                time_budget_ms: 1500,
                enable_everything: false,
            },
        );
        assert_eq!(stop_at_2.total_sampled, 10);

        let drill_to_3 = profile_directory(
            tmp.path().to_str().unwrap(),
            FsProfileOptions {
                max_depth: 2,
                adaptive_max_depth: 5,
                adaptive_min_samples: 20,
                max_files: 3000,
                time_budget_ms: 1500,
                enable_everything: false,
            },
        );
        assert_eq!(drill_to_3.total_sampled, 25);
    }

    #[test]
    fn test_profile_rejects_regular_file_path() {
        let tmp = TempDir::new().unwrap();
        let file_path = tmp.path().join("only_a_file.txt");
        fs::write(&file_path, "hello").unwrap();

        let resp = profile_directory(
            file_path.to_str().unwrap(),
            FsProfileOptions {
                enable_everything: false,
                ..FsProfileOptions::default()
            },
        );
        assert!(resp.error.is_some());
        assert_eq!(resp.total_sampled, 0);
    }

    #[test]
    fn test_profile_sampled_names_keep_multi_extension_diversity() {
        let tmp = TempDir::new().unwrap();
        for i in 0..80 {
            fs::write(tmp.path().join(format!("a_{i:03}.txt")), "t").unwrap();
        }
        for i in 0..5 {
            fs::write(tmp.path().join(format!("z_{i:03}.pdf")), "p").unwrap();
        }
        let resp = profile_directory(
            tmp.path().to_str().unwrap(),
            FsProfileOptions {
                enable_everything: false,
                ..FsProfileOptions::default()
            },
        );
        assert_eq!(resp.total_sampled, 85);
        assert!(resp.sampled_file_names.iter().any(|n| n.ends_with(".pdf")));
        let txt_names = resp
            .sampled_file_names
            .iter()
            .filter(|n| n.ends_with(".txt"))
            .count();
        assert_eq!(txt_names, SAMPLED_FILE_NAMES_PER_EXT_CAP);
    }
}
