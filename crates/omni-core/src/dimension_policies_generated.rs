// =====================================================================
// Omni 维度执行策略静态保底映射 (Dimension Execution Policies Generated)
// 由 scripts/convert-dimension-to-ts.js 自动生成，请勿手动编辑！
// 事实源: fileDimension_zh-CN.json + controlled-concepts.json
// =====================================================================

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// 单个维度的执行与打标裁决策略契约
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DimensionExecutionPolicy {
    pub id: u32,
    #[serde(default = "default_threshold")]
    pub threshold: f32,
    #[serde(default)]
    pub applicable_file_types: Vec<String>,
    #[serde(default)]
    pub context_hints: Vec<String>,
    #[serde(default)]
    pub metadata: Option<DimensionPolicyMetadata>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DimensionPolicyMetadata {
    #[serde(default)]
    pub flag: Option<DimensionPolicyFlag>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DimensionPolicyFlag {
    #[serde(default)]
    pub is_pan_dimension: Option<bool>,
    #[serde(default)]
    pub is_requires_ai: Option<bool>,
    #[serde(default)]
    pub is_multi_select: Option<bool>,
}

fn default_threshold() -> f32 {
    0.60
}

impl DimensionExecutionPolicy {
    /// 判定本维度是否允许多选（多实体并存）；若未配置或为 false 则为单选互斥
    pub fn is_multi_select(&self) -> bool {
        self.metadata
            .as_ref()
            .and_then(|m| m.flag.as_ref())
            .and_then(|f| f.is_multi_select)
            .unwrap_or(false)
    }

    /// 判定本维度是否需要 AI 推理
    pub fn is_requires_ai(&self) -> bool {
        self.metadata
            .as_ref()
            .and_then(|m| m.flag.as_ref())
            .and_then(|f| f.is_requires_ai)
            .unwrap_or(false)
    }

    /// 判定本维度是否为泛维度
    pub fn is_pan_dimension(&self) -> bool {
        self.metadata
            .as_ref()
            .and_then(|m| m.flag.as_ref())
            .and_then(|f| f.is_pan_dimension)
            .unwrap_or(false)
    }
}

/// 编译期保底策略 JSON 字符串
pub static DEFAULT_DIMENSION_POLICIES_JSON: &str = r##"{
  "builtin.file_type": {
    "id": 1,
    "threshold": 0.6,
    "applicableFileTypes": [
      "*"
    ],
    "contextHints": [
      "扩展名",
      "MIME类型",
      "文件签名"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": false
      }
    }
  },
  "builtin.file_purpose": {
    "id": 2,
    "threshold": 0.6,
    "applicableFileTypes": [
      "*"
    ],
    "contextHints": [
      "存储路径",
      "命名模式",
      "关联应用"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": true
      }
    }
  },
  "builtin.file_source": {
    "id": 3,
    "threshold": 0.6,
    "applicableFileTypes": [
      "*"
    ],
    "contextHints": [
      "路径特征",
      "传输日志"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": false
      }
    }
  },
  "hownet.000000043396.n": {
    "id": 4,
    "threshold": 0.6,
    "applicableFileTypes": [
      "text",
      "document",
      "ebook",
      "image",
      "code",
      "video",
      "audio"
    ],
    "contextHints": [
      "元数据",
      "数字签名",
      "水印"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": true,
        "isRequiresAI": true,
        "isMultiSelect": true
      }
    }
  },
  "builtin.application_data_segmentation": {
    "id": 5,
    "threshold": 0.6,
    "applicableFileTypes": [
      "application"
    ],
    "contextHints": [
      "格式特征"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": false
      }
    }
  },
  "builtin.image_subdivision": {
    "id": 6,
    "threshold": 0.6,
    "applicableFileTypes": [
      "image"
    ],
    "contextHints": [
      "EXIF数据",
      "内容识别"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": true
      }
    }
  },
  "builtin.video_segmentation": {
    "id": 7,
    "threshold": 0.6,
    "applicableFileTypes": [
      "video"
    ],
    "contextHints": [
      "时长特征",
      "关键帧分析"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": true
      }
    }
  },
  "builtin.audio_segmentation": {
    "id": 8,
    "threshold": 0.6,
    "applicableFileTypes": [
      "audio"
    ],
    "contextHints": [
      "频谱特征",
      "元数据"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": false
      }
    }
  },
  "builtin.compressed_package_breakdown": {
    "id": 9,
    "threshold": 0.6,
    "applicableFileTypes": [
      "archive"
    ],
    "contextHints": [
      "压缩算法",
      "文件头签名",
      "加密检测"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": false
      }
    }
  },
  "builtin.program_segmentation": {
    "id": 10,
    "threshold": 0.6,
    "applicableFileTypes": [
      "executable"
    ],
    "contextHints": [
      "平台特征",
      "签名证书"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": true
      }
    }
  },
  "builtin.operating_platform": {
    "id": 163,
    "threshold": 0.6,
    "applicableFileTypes": [
      "executable"
    ],
    "contextHints": [
      "PE头特征",
      "ELF头特征",
      "Mach-O头特征"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": false
      }
    }
  },
  "builtin.runtime_framework": {
    "id": 164,
    "threshold": 0.6,
    "applicableFileTypes": [
      "executable"
    ],
    "contextHints": [
      "依赖库探测",
      "打包特征"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": false
      }
    }
  },
  "builtin.program_ability_characteristics": {
    "id": 165,
    "threshold": 0.6,
    "applicableFileTypes": [
      "executable"
    ],
    "contextHints": [
      "IAT符号聚类",
      "能力探测"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": true
      }
    }
  },
  "builtin.language_segmentation": {
    "id": 11,
    "threshold": 0.6,
    "applicableFileTypes": [
      "document",
      "text",
      "ebook",
      "audio",
      "video"
    ],
    "contextHints": [
      "字符编码",
      "语法特征"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": false
      }
    }
  },
  "builtin.system_file_breakdown": {
    "id": 12,
    "threshold": 0.6,
    "applicableFileTypes": [
      "filesystem"
    ],
    "contextHints": [
      "路径位置",
      "权限特征"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": false
      }
    }
  },
  "builtin.publication_status": {
    "id": 13,
    "threshold": 0.6,
    "applicableFileTypes": [
      "ebook",
      "video",
      "audio"
    ],
    "contextHints": [
      "版权页",
      "ISBN号",
      "发布平台"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": true
      }
    }
  },
  "builtin.database_segmentation": {
    "id": 14,
    "threshold": 0.6,
    "applicableFileTypes": [
      "database"
    ],
    "contextHints": [
      "文件签名",
      "结构特征"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": true
      }
    }
  },
  "builtin.disk_image_segmentation": {
    "id": 15,
    "threshold": 0.6,
    "applicableFileTypes": [
      "diskimage"
    ],
    "contextHints": [
      "卷标信息",
      "分区结构"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": true
      }
    }
  },
  "builtin.geographical_location": {
    "id": 16,
    "threshold": 0.6,
    "applicableFileTypes": [
      "image",
      "video"
    ],
    "contextHints": [
      "GPS坐标",
      "地标识别"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": true,
        "isRequiresAI": false,
        "isMultiSelect": true
      }
    }
  },
  "builtin.security_level": {
    "id": 17,
    "threshold": 0.6,
    "applicableFileTypes": [
      "document",
      "code",
      "archive",
      "database"
    ],
    "contextHints": [
      "加密状态",
      "权限设置"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": false
      }
    }
  },
  "builtin.processing_status": {
    "id": 18,
    "threshold": 0.6,
    "applicableFileTypes": [
      "document",
      "code",
      "design"
    ],
    "contextHints": [
      "修改时间",
      "版本标记"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": true
      }
    }
  },
  "builtin.software_nature": {
    "id": 19,
    "threshold": 0.6,
    "applicableFileTypes": [
      "executable"
    ],
    "contextHints": [
      "许可证文件",
      "授权标识"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": true
      }
    }
  },
  "builtin.travel_content": {
    "id": 20,
    "threshold": 0.6,
    "applicableFileTypes": [
      "image",
      "video",
      "document"
    ],
    "contextHints": [
      "场景识别",
      "时间特征"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": true
      }
    }
  },
  "builtin.financial_type": {
    "id": 21,
    "threshold": 0.6,
    "applicableFileTypes": [
      "document"
    ],
    "contextHints": [
      "票据识别",
      "金额模式"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": true
      }
    }
  },
  "builtin.game_type": {
    "id": 22,
    "threshold": 0.6,
    "applicableFileTypes": [
      "video",
      "ebook",
      "executable"
    ],
    "contextHints": [
      "游戏"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": true
      }
    }
  },
  "builtin.subject_area": {
    "id": 23,
    "threshold": 0.6,
    "applicableFileTypes": [
      "document",
      "video",
      "ebook",
      "code"
    ],
    "contextHints": [
      "学科术语密度",
      "教材章节结构",
      "课程平台标识"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": true
      }
    }
  },
  "builtin.e_book_segmentation": {
    "id": 24,
    "threshold": 0.6,
    "applicableFileTypes": [
      "ebook"
    ],
    "contextHints": [
      "章节结构",
      "DRM状态"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": true
      }
    }
  },
  "builtin.theme": {
    "id": 25,
    "threshold": 0.6,
    "applicableFileTypes": [
      "video",
      "audio",
      "ebook",
      "executable"
    ],
    "contextHints": [
      "时长特征",
      "关键帧分析",
      "内容特征"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": true
      }
    }
  },
  "builtin.music_type": {
    "id": 26,
    "threshold": 0.6,
    "applicableFileTypes": [
      "audio"
    ],
    "contextHints": [
      "时长特征",
      "内容特征"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": true
      }
    }
  },
  "builtin.document_quality": {
    "id": 27,
    "threshold": 0.6,
    "applicableFileTypes": [
      "*"
    ],
    "contextHints": [
      "内容质量",
      "技术质量",
      "美学质量"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": false
      }
    }
  },
  "builtin.content_tags": {
    "id": 28,
    "threshold": 0.6,
    "applicableFileTypes": [
      "*"
    ],
    "contextHints": [
      "文本内容",
      "视觉描述",
      "语音转录"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": true,
        "isRequiresAI": true,
        "isMultiSelect": true
      }
    }
  },
  "builtin.family_life_segmentation": {
    "id": 29,
    "threshold": 0.6,
    "applicableFileTypes": [
      "text",
      "document",
      "ebook",
      "image",
      "video",
      "audio",
      "design"
    ],
    "contextHints": [
      "存储路径",
      "命名模式",
      "关联应用"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": true
      }
    }
  },
  "builtin.text_subdivision": {
    "id": 100,
    "threshold": 0.6,
    "applicableFileTypes": [
      "text"
    ],
    "contextHints": [
      "格式特征"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": true
      }
    }
  },
  "builtin.document_subdivision": {
    "id": 101,
    "threshold": 0.6,
    "applicableFileTypes": [
      "document"
    ],
    "contextHints": [
      "格式特征"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": false
      }
    }
  },
  "builtin.application_data_extensions": {
    "id": 102,
    "threshold": 0.6,
    "applicableFileTypes": [
      "application"
    ],
    "contextHints": [
      "文件扩展名"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": false
      }
    }
  },
  "builtin.database_extensions": {
    "id": 103,
    "threshold": 0.6,
    "applicableFileTypes": [
      "database"
    ],
    "contextHints": [
      "文件扩展名"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": false
      }
    }
  },
  "builtin.disk_image_extensions": {
    "id": 104,
    "threshold": 0.6,
    "applicableFileTypes": [
      "diskimage"
    ],
    "contextHints": [
      "文件扩展名"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": false
      }
    }
  },
  "builtin.source_code_segmentation": {
    "id": 105,
    "threshold": 0.6,
    "applicableFileTypes": [
      "code"
    ],
    "contextHints": [
      "语法特征",
      "解释器路径"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": true
      }
    }
  },
  "builtin.font_segmentation": {
    "id": 106,
    "threshold": 0.6,
    "applicableFileTypes": [
      "font"
    ],
    "contextHints": [
      "字体格式",
      "字符集"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": false
      }
    }
  },
  "builtin.system_file_extensions": {
    "id": 107,
    "threshold": 0.6,
    "applicableFileTypes": [
      "filesystem"
    ],
    "contextHints": [
      "文件扩展名"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": false
      }
    }
  },
  "builtin.document_extensions": {
    "id": 108,
    "threshold": 0.6,
    "applicableFileTypes": [
      "document"
    ],
    "contextHints": [
      "文件扩展名"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": false
      }
    }
  },
  "builtin.text_extensions": {
    "id": 109,
    "threshold": 0.6,
    "applicableFileTypes": [
      "text"
    ],
    "contextHints": [
      "文件扩展名"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": false
      }
    }
  },
  "builtin.image_extensions": {
    "id": 110,
    "threshold": 0.6,
    "applicableFileTypes": [
      "image"
    ],
    "contextHints": [
      "文件扩展名"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": false
      }
    }
  },
  "builtin.video_extensions": {
    "id": 111,
    "threshold": 0.6,
    "applicableFileTypes": [
      "video"
    ],
    "contextHints": [
      "文件扩展名"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": false
      }
    }
  },
  "builtin.audio_extensions": {
    "id": 112,
    "threshold": 0.6,
    "applicableFileTypes": [
      "audio"
    ],
    "contextHints": [
      "文件扩展名"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": false
      }
    }
  },
  "builtin.compressed_package_extensions": {
    "id": 113,
    "threshold": 0.6,
    "applicableFileTypes": [
      "archive"
    ],
    "contextHints": [
      "文件扩展名"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": false
      }
    }
  },
  "builtin.source_code_extensions": {
    "id": 114,
    "threshold": 0.6,
    "applicableFileTypes": [
      "code"
    ],
    "contextHints": [
      "文件扩展名"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": false
      }
    }
  },
  "builtin.program_extensions": {
    "id": 115,
    "threshold": 0.6,
    "applicableFileTypes": [
      "executable"
    ],
    "contextHints": [
      "文件扩展名"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": false
      }
    }
  },
  "builtin.ebook_extensions": {
    "id": 116,
    "threshold": 0.6,
    "applicableFileTypes": [
      "ebook"
    ],
    "contextHints": [
      "文件扩展名"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": false
      }
    }
  },
  "builtin.font_extensions": {
    "id": 117,
    "threshold": 0.6,
    "applicableFileTypes": [
      "font"
    ],
    "contextHints": [
      "文件扩展名"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": false
      }
    }
  },
  "builtin.comic_categories": {
    "id": 118,
    "threshold": 0.6,
    "applicableFileTypes": [
      "ebook",
      "image",
      "archive"
    ],
    "contextHints": [
      "内容特征",
      "受众标识"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": true
      }
    }
  },
  "builtin.game_platform": {
    "id": 119,
    "threshold": 0.6,
    "applicableFileTypes": [
      "video",
      "ebook",
      "archive",
      "executable"
    ],
    "contextHints": [
      "平台标识",
      "文件格式"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": true
      }
    }
  },
  "builtin.source_of_work": {
    "id": 120,
    "threshold": 0.6,
    "applicableFileTypes": [
      "ebook",
      "image",
      "video",
      "audio",
      "archive"
    ],
    "contextHints": [
      "创作声明",
      "数字水印",
      "元数据"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": false
      }
    }
  },
  "builtin.emotion_tags": {
    "id": 121,
    "threshold": 0.6,
    "applicableFileTypes": [
      "ebook",
      "image",
      "video",
      "audio"
    ],
    "contextHints": [
      "情感分析",
      "内容基调"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": true
      }
    }
  },
  "builtin.image_quality_level": {
    "id": 122,
    "threshold": 0.6,
    "applicableFileTypes": [
      "image",
      "video"
    ],
    "contextHints": [
      "分辨率检测",
      "编码参数"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": false
      }
    }
  },
  "builtin.erotic_scale": {
    "id": 123,
    "threshold": 0.6,
    "applicableFileTypes": [
      "ebook",
      "image",
      "video",
      "audio",
      "archive",
      "document",
      "text"
    ],
    "contextHints": [
      "内容审查",
      "分级标识"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": false
      }
    }
  },
  "builtin.mosaic_censorship_level": {
    "id": 124,
    "threshold": 0.6,
    "applicableFileTypes": [
      "image",
      "video"
    ],
    "contextHints": [
      "内容审查",
      "分级标识"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": false
      }
    }
  },
  "builtin.watermark_level": {
    "id": 125,
    "threshold": 0.6,
    "applicableFileTypes": [
      "image",
      "video"
    ],
    "contextHints": [
      "内容审查",
      "分级标识",
      "版权标识"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": false
      }
    }
  },
  "builtin.photo_categories": {
    "id": 126,
    "threshold": 0.6,
    "applicableFileTypes": [
      "image"
    ],
    "contextHints": [
      "EXIF数据",
      "题材识别",
      "场景感知"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": true
      }
    }
  },
  "builtin.photo_quality": {
    "id": 127,
    "threshold": 0.6,
    "applicableFileTypes": [
      "image"
    ],
    "contextHints": [
      "画质检测",
      "曝光分析",
      "清晰度评估"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": true
      }
    }
  },
  "builtin.contracts_bills_breakdown": {
    "id": 128,
    "threshold": 0.6,
    "applicableFileTypes": [
      "image",
      "document"
    ],
    "contextHints": [
      "版式识别",
      "公章印鉴",
      "财务表格"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": true
      }
    }
  },
  "builtin.license_and_permit_categories": {
    "id": 129,
    "threshold": 0.6,
    "applicableFileTypes": [
      "image",
      "document"
    ],
    "contextHints": [
      "卡证边框",
      "防伪底纹",
      "官方证件"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": false
      }
    }
  },
  "builtin.sensitive_content": {
    "id": 130,
    "threshold": 0.6,
    "applicableFileTypes": [
      "ebook",
      "image",
      "video",
      "audio",
      "archive",
      "document",
      "text"
    ],
    "contextHints": [
      "敏感内容审查",
      "合规安全检测",
      "违规过滤"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": true
      }
    }
  },
  "builtin.bloody_segmentation": {
    "id": 131,
    "threshold": 0.6,
    "applicableFileTypes": [
      "ebook",
      "image",
      "video",
      "audio",
      "archive",
      "document",
      "text"
    ],
    "contextHints": [
      "暴力审查",
      "血腥评级",
      "猎奇检测"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": true
      }
    }
  },
  "builtin.political_subcategories": {
    "id": 132,
    "threshold": 0.6,
    "applicableFileTypes": [
      "ebook",
      "image",
      "video",
      "audio",
      "archive",
      "document",
      "text"
    ],
    "contextHints": [
      "政治合规",
      "敏感人物",
      "意识形态审查"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": true
      }
    }
  },
  "builtin.violation_categories": {
    "id": 133,
    "threshold": 0.6,
    "applicableFileTypes": [
      "ebook",
      "image",
      "video",
      "audio",
      "archive",
      "document",
      "text"
    ],
    "contextHints": [
      "违法检测",
      "违禁品识别",
      "黑产过滤"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": true
      }
    }
  },
  "builtin.pornography_subgenres": {
    "id": 134,
    "threshold": 0.6,
    "applicableFileTypes": [
      "ebook",
      "image",
      "video",
      "audio",
      "archive",
      "document",
      "text"
    ],
    "contextHints": [
      "成人审查",
      "题材分类",
      "情色识别"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": true
      }
    }
  },
  "builtin.screenshot_categories": {
    "id": 135,
    "threshold": 0.6,
    "applicableFileTypes": [
      "image"
    ],
    "contextHints": [
      "屏幕捕获",
      "界面分析",
      "截图识别"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": true
      }
    }
  },
  "builtin.generation_medium": {
    "id": 136,
    "threshold": 0.6,
    "applicableFileTypes": [
      "image",
      "video"
    ],
    "contextHints": [
      "生成方式",
      "渲染类型",
      "载体识别"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": false
      }
    }
  },
  "builtin.shot_size": {
    "id": 137,
    "threshold": 0.6,
    "applicableFileTypes": [
      "image"
    ],
    "contextHints": [
      "取景范围",
      "画幅构图",
      "人物景别"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": false
      }
    }
  },
  "builtin.illumination": {
    "id": 138,
    "threshold": 0.6,
    "applicableFileTypes": [
      "image"
    ],
    "contextHints": [
      "光线分析",
      "拍摄时间",
      "氛围识别"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": false
      }
    }
  },
  "hownet.000000237195.n": {
    "id": 139,
    "threshold": 0.6,
    "applicableFileTypes": [
      "image"
    ],
    "contextHints": [
      "Alpha通道",
      "背景抠图",
      "设计素材"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": false
      }
    }
  },
  "builtin.perspective": {
    "id": 140,
    "threshold": 0.6,
    "applicableFileTypes": [
      "image",
      "video"
    ],
    "contextHints": [
      "拍摄视角",
      "镜头透视",
      "观察角度"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": false
      }
    }
  },
  "builtin.layout": {
    "id": 141,
    "threshold": 0.6,
    "applicableFileTypes": [
      "document",
      "image"
    ],
    "contextHints": [
      "排版结构",
      "版面分析",
      "图文比例"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": true
      }
    }
  },
  "builtin.system_ecology": {
    "id": 142,
    "threshold": 0.6,
    "applicableFileTypes": [
      "image"
    ],
    "contextHints": [
      "操作系统",
      "界面风格",
      "设备来源"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": false
      }
    }
  },
  "builtin.frame": {
    "id": 143,
    "threshold": 0.6,
    "applicableFileTypes": [
      "image",
      "video"
    ],
    "contextHints": [
      "宽高比",
      "分辨率分析",
      "画幅走向"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": false
      }
    }
  },
  "builtin.number_of_subjects": {
    "id": 144,
    "threshold": 0.6,
    "applicableFileTypes": [
      "image"
    ],
    "contextHints": [
      "主体计数",
      "人像检测",
      "场景构成"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": false
      }
    }
  },
  "builtin.subject_type": {
    "id": 145,
    "threshold": 0.6,
    "applicableFileTypes": [
      "image"
    ],
    "contextHints": [
      "目标检测",
      "主体识别",
      "视觉焦点"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": true
      }
    }
  },
  "builtin.text_density": {
    "id": 146,
    "threshold": 0.6,
    "applicableFileTypes": [
      "image"
    ],
    "contextHints": [
      "OCR识别",
      "文本覆盖率",
      "文字排版"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": false
      }
    }
  },
  "builtin.texture_style": {
    "id": 147,
    "threshold": 0.6,
    "applicableFileTypes": [
      "image"
    ],
    "contextHints": [
      "色彩风格",
      "质感渲染",
      "艺术格调"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": true
      }
    }
  },
  "builtin.time_season": {
    "id": 148,
    "threshold": 0.6,
    "applicableFileTypes": [
      "image"
    ],
    "contextHints": [
      "时序色彩",
      "季节植物",
      "气候特征"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": false
      }
    }
  },
  "builtin.main_color": {
    "id": 149,
    "threshold": 0.6,
    "applicableFileTypes": [
      "image",
      "video"
    ],
    "contextHints": [
      "色温分析",
      "色彩直方图",
      "色调倾向"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": true
      }
    }
  },
  "builtin.family_incest_breakdown": {
    "id": 150,
    "threshold": 0.6,
    "applicableFileTypes": [
      "ebook",
      "image",
      "video",
      "audio",
      "archive",
      "document",
      "text"
    ],
    "contextHints": [
      "近亲题材",
      "伦理禁忌",
      "血缘叙事"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": true
      }
    }
  },
  "builtin.extramarital_lust_breakdown": {
    "id": 151,
    "threshold": 0.6,
    "applicableFileTypes": [
      "ebook",
      "image",
      "video",
      "audio",
      "archive",
      "document",
      "text"
    ],
    "contextHints": [
      "伴侣互换",
      "婚外隐秘",
      "人妻题材"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": true
      }
    }
  },
  "builtin.teacher_student_erotica_breakdown": {
    "id": 152,
    "threshold": 0.6,
    "applicableFileTypes": [
      "ebook",
      "image",
      "video",
      "audio",
      "archive",
      "document",
      "text"
    ],
    "contextHints": [
      "师生情欲",
      "校园性爱",
      "同窗情色"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": true
      }
    }
  },
  "builtin.workplace_erotica_breakdown": {
    "id": 153,
    "threshold": 0.6,
    "applicableFileTypes": [
      "ebook",
      "image",
      "video",
      "audio",
      "archive",
      "document",
      "text"
    ],
    "contextHints": [
      "职场情欲",
      "邻里情色",
      "社交情欲"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": true
      }
    }
  },
  "builtin.multi_person_group_segmentation": {
    "id": 154,
    "threshold": 0.6,
    "applicableFileTypes": [
      "ebook",
      "image",
      "video",
      "audio",
      "archive",
      "document",
      "text"
    ],
    "contextHints": [
      "多主体色情互动",
      "群体色情互动",
      "性爱聚会场景"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": true
      }
    }
  },
  "builtin.sex_training_breakdown": {
    "id": 155,
    "threshold": 0.6,
    "applicableFileTypes": [
      "ebook",
      "image",
      "video",
      "audio",
      "archive",
      "document",
      "text"
    ],
    "contextHints": [
      "亚文化调教",
      "支配顺从",
      "重度对抗"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": true
      }
    }
  },
  "builtin.peep_wardrobe_malfunction_segmentation": {
    "id": 156,
    "threshold": 0.6,
    "applicableFileTypes": [
      "ebook",
      "image",
      "video",
      "audio",
      "archive",
      "document",
      "text"
    ],
    "contextHints": [
      "空间暴露",
      "偷拍盗摄",
      "户外展示"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": true
      }
    }
  },
  "builtin.uniform_seduction_breakdown": {
    "id": 157,
    "threshold": 0.6,
    "applicableFileTypes": [
      "ebook",
      "image",
      "video",
      "audio",
      "archive",
      "document",
      "text"
    ],
    "contextHints": [
      "制服人设",
      "行业职业",
      "角色扮演"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": true
      }
    }
  },
  "builtin.erotic_literature_subcategories": {
    "id": 158,
    "threshold": 0.6,
    "applicableFileTypes": [
      "ebook",
      "image",
      "video",
      "audio",
      "archive",
      "document",
      "text"
    ],
    "contextHints": [
      "情色文学",
      "背景设定",
      "文学流派"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": true
      }
    }
  },
  "builtin.physiological_breakdown_of_desire": {
    "id": 159,
    "threshold": 0.6,
    "applicableFileTypes": [
      "ebook",
      "image",
      "video",
      "audio",
      "archive",
      "document",
      "text"
    ],
    "contextHints": [
      "生理动作",
      "器官特写",
      "性感写真"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": true
      }
    }
  },
  "builtin.involuntary_assault_breakdown": {
    "id": 160,
    "threshold": 0.6,
    "applicableFileTypes": [
      "ebook",
      "image",
      "video",
      "audio",
      "archive",
      "document",
      "text"
    ],
    "contextHints": [
      "违背意愿",
      "侵害违规",
      "强迫侵犯"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": true
      }
    }
  },
  "builtin.diverse_sexual_orientation_subcategories": {
    "id": 161,
    "threshold": 0.6,
    "applicableFileTypes": [
      "ebook",
      "image",
      "video",
      "audio",
      "archive",
      "document",
      "text"
    ],
    "contextHints": [
      "多元性取向",
      "同性题材",
      "性向分类"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": true
      }
    }
  },
  "builtin.content_rating": {
    "id": 162,
    "threshold": 0.6,
    "applicableFileTypes": [
      "ebook",
      "image",
      "video",
      "audio",
      "archive",
      "document",
      "text"
    ],
    "contextHints": [
      "年龄适宜性分级",
      "内容分级",
      "受众年龄审查"
    ],
    "metadata": {
      "flag": {
        "isPanDimension": false,
        "isRequiresAI": false,
        "isMultiSelect": false
      }
    }
  }
}"##;

/// 获取默认/编译期保底的维度执行策略表 (Code -> Policy)
pub fn get_default_dimension_policies() -> HashMap<String, DimensionExecutionPolicy> {
    serde_json::from_str(DEFAULT_DIMENSION_POLICIES_JSON)
        .expect("编译期内置 DEFAULT_DIMENSION_POLICIES_JSON 反序列化不可失败")
}

static DEFAULT_POLICIES_MAP: std::sync::OnceLock<HashMap<String, DimensionExecutionPolicy>> = std::sync::OnceLock::new();

/// 获取常驻全局默认策略表引用
pub fn default_dimension_policies_map() -> &'static HashMap<String, DimensionExecutionPolicy> {
    DEFAULT_POLICIES_MAP.get_or_init(get_default_dimension_policies)
}

/// 快速判定指定维度代码（或父级代码）是否为多选
pub fn is_dimension_code_multi_select(dim_code: &str) -> bool {
    let clean = dim_code.trim();
    if clean.is_empty() {
        return false;
    }
    let map = default_dimension_policies_map();
    if let Some(policy) = map.get(clean) {
        return policy.is_multi_select();
    }
    // 兼容根据 Concept 查询（经跨注册表桥接，见 GH #719）
    if let Some(concept) = crate::tag_identity::concept_from_code(clean) {
        if let Some(policy) = map.get(concept.code()) {
            return policy.is_multi_select();
        }
    }
    false
}

/// 获取指定维度代码的策略（若不存在返回 None）
pub fn get_dimension_policy(dim_code: &str) -> Option<&'static DimensionExecutionPolicy> {
    default_dimension_policies_map().get(dim_code.trim())
}

/// 查找标签所属的标准受控维度代码（若未匹配到返回 None）
pub fn find_tag_dimension_code(
    tag: &crate::TagChainItem,
    policies: &HashMap<String, DimensionExecutionPolicy>,
) -> Option<String> {
    // 1. 优先检查 via_parent_code (消歧锚，直接指向父维度)
    if let Some(ref via) = tag.via_parent_code {
        if policies.contains_key(via) || get_dimension_policy(via).is_some() {
            return Some(via.clone());
        }
    }
    // 2. 检查 parent_codes
    for p in &tag.parent_codes {
        if policies.contains_key(p) || get_dimension_policy(p).is_some() {
            return Some(p.clone());
        }
    }
    // 3. 检查 code_path (parent_code_chain 已废除，由 code_path 取代)
    if let Some(ref path) = tag.code_path {
        for part in path.rsplit('/') {
            let trimmed = part.trim();
            if !trimmed.is_empty() && trimmed != tag.code && (policies.contains_key(trimmed) || get_dimension_policy(trimmed).is_some()) {
                return Some(trimmed.to_string());
            }
        }
    }
    // 4. 检查自身 code 是否为维度
    if policies.contains_key(&tag.code) || get_dimension_policy(&tag.code).is_some() {
        return Some(tag.code.clone());
    }
    None
}

/// 校验维度策略的 `applicable_file_types` 门禁是否允许当前文件类型 (H4)
pub fn is_file_type_applicable(applicable_file_types: &[String], file_type: &str) -> bool {
    if applicable_file_types.is_empty() || file_type.trim().is_empty() {
        return true;
    }
    let ft = file_type.trim().to_ascii_lowercase();
    for allowed in applicable_file_types {
        let a = allowed.trim().to_ascii_lowercase();
        if a == "*" || a == ft {
            return true;
        }
        // 纯文本(text)属于文档(document)大类的子集，若维度允许 document 则放行 text
        if a == "document" && ft == "text" {
            return true;
        }
        // 漫画(manga)涵盖单页图片、电子书与压缩包归档形态，与 TS controlled-topology.ts 对齐
        if ft == "manga" && matches!(a.as_str(), "image" | "ebook" | "archive") {
            return true;
        }
    }
    false
}

/// 基于维度策略执行单选互斥 argmax 与多选维度放行最终一致性仲裁 (DEC-06 / Slice 4)
pub fn arbitrate_tags_by_dimension_policies(
    tags: Vec<crate::TagChainItem>,
    policies: &HashMap<String, DimensionExecutionPolicy>,
) -> Vec<crate::TagChainItem> {
    arbitrate_tags_by_dimension_policies_for_file_type(tags, policies, None)
}

/// 带文件类型门禁的维度策略仲裁：当 `file_type` 命中某维度的 `applicable_file_types` 拦截时，
/// 开放内容标签降级回落至 `builtin.content_tags`（避免 `.txt` 小说中的「动作」「冒险」错挂入游戏类型），
/// 纯维度抽屉节点则直接丢弃。
pub fn arbitrate_tags_by_dimension_policies_for_file_type(
    mut tags: Vec<crate::TagChainItem>,
    policies: &HashMap<String, DimensionExecutionPolicy>,
    file_type: Option<&str>,
) -> Vec<crate::TagChainItem> {
    // 记录单选维度中胜出的标签 (max_conf, first_seen_index)
    let mut single_select_best: HashMap<String, (f32, usize)> = HashMap::new();

    // 第一遍：文件类型门禁 + 阈值过滤，并统计单选维度的 argmax 胜出者
    let mut tag_dims: Vec<Option<(String, bool, f32)>> = Vec::with_capacity(tags.len());

    for (idx, tag) in tags.iter_mut().enumerate() {
        if let Some(dim_code) = find_tag_dimension_code(tag, policies) {
            let policy_opt = policies
                .get(&dim_code)
                .or_else(|| get_dimension_policy(&dim_code));

            // 文件类型适用性门禁 (applicable_file_types)
            if let (Some(ft), Some(p)) = (file_type, policy_opt) {
                if !is_file_type_applicable(&p.applicable_file_types, ft) {
                    if tag.code == dim_code {
                        tracing::debug!(
                            "[维度裁决:文件类型门禁淘汰维度节点] tag={} code={} dim={} file_type={}",
                            tag.name, tag.code, dim_code, ft
                        );
                        tag_dims.push(None);
                        continue;
                    }
                    // 物理文件类型与物理扩展名受控码被文件类型门禁否决时直接丢弃，严禁降级至 builtin.content_tags 引发桌面端回弹
                    if crate::is_physical_file_type_or_extension_code(&tag.code) {
                        tracing::debug!(
                            "[维度裁决:文件类型门禁丢弃物理码] tag={} code={} blocked_dim={} file_type={}",
                            tag.name, tag.code, dim_code, ft
                        );
                        tag_dims.push(None);
                        continue;
                    }
                    // 非纯维度节点的开放/多义标签降级回落至内容标签(builtin.content_tags)
                    if !tag.confidence.is_nan() && tag.confidence >= 0.60 {
                        tracing::debug!(
                            "[维度裁决:文件类型门禁降级至内容标签] tag={} code={} blocked_dim={} file_type={}",
                            tag.name, tag.code, dim_code, ft
                        );
                        let content_tags_code = crate::concepts::Concept::内容标签.code().to_string();
                        tag.via_parent_code = Some(content_tags_code.clone());
                        tag.parent_codes = vec![content_tags_code];
                        tag.code_path = None;
                        tag_dims.push(Some(("".to_string(), true, 0.60)));
                    } else {
                        tag_dims.push(None);
                    }
                    continue;
                }
            }

            let (is_multi, threshold) = if let Some(p) = policy_opt {
                (p.is_multi_select(), p.threshold)
            } else {
                (true, 0.60)
            };

            if tag.confidence.is_nan() || tag.confidence < threshold {
                tracing::debug!(
                    "[维度裁决:置信度不足或NaN淘汰] tag={} code={} dim={} conf={:.3} < threshold={:.2}",
                    tag.name, tag.code, dim_code, tag.confidence, threshold
                );
                tag_dims.push(None);
                continue;
            }

            if !is_multi {
                match single_select_best.get(&dim_code) {
                    Some(&(best_conf, _)) if tag.confidence > best_conf => {
                        single_select_best.insert(dim_code.clone(), (tag.confidence, idx));
                    }
                    None => {
                        single_select_best.insert(dim_code.clone(), (tag.confidence, idx));
                    }
                    _ => {}
                }
            }
            tag_dims.push(Some((dim_code, is_multi, threshold)));
        } else {
            // 没有所属维度政策的标签，基础置信度保留 (排除 NaN)
            if !tag.confidence.is_nan() && tag.confidence >= 0.60 {
                tag_dims.push(Some(("".to_string(), true, 0.60)));
            } else {
                tag_dims.push(None);
            }
        }
    }

    // ★ 语义对立对互斥（多选维度内的语义对立裁决，泛化解算器驱动）
    //   多选维度（如情绪「builtin.emotion_tags」id 121，属 DEC-02 多选白名单）内的互补标签
    //   （「致郁 + 压抑 + 紧张」）必须能并存，故不能靠单选 argmax 兜底；但同一语义轴两端的
    //   **对立对**同维共现即自相矛盾（真实事故：DSC01875.jpg 同时挂载「兴奋」「压抑」）。
    //   对立关系来源不再限于「情绪专用硬编码」，而是可组合的受控注册表
    //   （情绪轴 + 视觉/画幅/色调轴，见 crate::concept_opposition）：有限受控本体的互斥关系由
    //   注册表承担，OWM 反义图谱（semantic.pack）在装配层作为**追加外部源**注入，
    //   二者经由同一解算器判定（omni-core 内无 DB 连接时退回纯受控注册表）。
    //   此处仅对已通过门限的候选做裁决：保留置信度更高一侧，同分保留先到者（确定性）。
    let opposition = crate::concept_opposition::OppositionResolver::controlled_only();
    let opposition_faces: Vec<Option<(crate::concepts::Concept, f32)>> = tags
        .iter()
        .enumerate()
        .map(|(idx, tag)| {
            // 未通过门限的候选不参与裁决（避免低分幽灵标签反向压制有效标签）
            if !matches!(tag_dims.get(idx), Some(Some(_))) {
                return None;
            }
            let concept_item = crate::tag_identity::concept_from_code_or_alias(&tag.code)?;
            (!opposition
                .counterparts(crate::concept_opposition::RelationKind::Antonym, concept_item)
                .is_empty())
            .then_some((concept_item, tag.confidence))
        })
        .collect();
    let dropped_opposition_idx = opposition.resolve_conflicts(&opposition_faces);

    // 第二遍：组装胜出标签列表
    let mut result = Vec::with_capacity(tags.len());
    let mut seen_codes = std::collections::HashSet::new();

    for (idx, tag) in tags.into_iter().enumerate() {
        if dropped_opposition_idx.contains(&idx) {
            tracing::debug!(
                "[维度裁决:语义对立互斥淘汰] tag={} code={} conf={:.3}",
                tag.name, tag.code, tag.confidence
            );
            continue;
        }
        if let Some(Some((dim_code, is_multi, _))) = tag_dims.get(idx) {
            if *is_multi {
                if seen_codes.insert(tag.code.clone()) {
                    result.push(tag);
                }
            } else {
                // 单选维度：只有索引等于 best_idx 的胜出者才入选
                if let Some(&(_, best_idx)) = single_select_best.get(dim_code) {
                    if idx == best_idx {
                        if seen_codes.insert(tag.code.clone()) {
                            result.push(tag);
                        }
                    } else {
                        tracing::debug!(
                            "[维度裁决:单选互斥淘汰] tag={} code={} dim={} conf={:.3} (落选于胜出者索引={})",
                            tag.name, tag.code, dim_code, tag.confidence, best_idx
                        );
                    }
                }
            }
        }
    }

    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_dimension_policies_load() {
        let policies = get_default_dimension_policies();
        assert_eq!(policies.len(), 95);

        // 验证多选白名单维度
        let subject_type = policies.get("builtin.subject_type").expect("builtin.subject_type 必须存在");
        assert!(subject_type.is_multi_select());
        assert_eq!(subject_type.id, 145);

        let theme = policies.get("builtin.theme").expect("builtin.theme 必须存在");
        assert!(theme.is_multi_select());
        assert_eq!(theme.id, 25);

        // 验证单选互斥维度
        let file_type = policies.get("builtin.file_type").expect("builtin.file_type 必须存在");
        assert!(!file_type.is_multi_select());
        assert_eq!(file_type.id, 1);

        // 验证快捷判定函数
        assert!(is_dimension_code_multi_select("builtin.subject_type"));
        assert!(is_dimension_code_multi_select("builtin.theme"));
        assert!(!is_dimension_code_multi_select("builtin.file_type"));
    }

    #[test]
    fn test_arbitrate_tags_by_dimension_policies_multiselect_and_argmax() {
        let policies = get_default_dimension_policies();

        let tags = vec![
            // 多选维度 1: 主体类型 (ID 145, builtin.subject_type) -> 多实体并存全放行
            crate::TagChainItem {
                code: "builtin.character_subject".to_string(),
                name: "人物".to_string(),
                confidence: 0.88,
                via_parent_code: Some("builtin.subject_type".to_string()),
                ..Default::default()
            },
            crate::TagChainItem {
                code: "builtin.animal_pets".to_string(),
                name: "宠物".to_string(),
                confidence: 0.82,
                via_parent_code: Some("builtin.subject_type".to_string()),
                ..Default::default()
            },
            // 多选维度 2: 题材 (ID 25, builtin.theme) -> 多题材并存全放行
            crate::TagChainItem {
                code: "builtin.science_fiction".to_string(),
                name: "科幻".to_string(),
                confidence: 0.85,
                via_parent_code: Some("builtin.theme".to_string()),
                ..Default::default()
            },
            crate::TagChainItem {
                code: "builtin.suspense".to_string(),
                name: "悬疑".to_string(),
                confidence: 0.79,
                via_parent_code: Some("builtin.theme".to_string()),
                ..Default::default()
            },
            // 单选互斥维度: 系统生态 (ID 142, builtin.system_ecology) -> 严格 argmax 取胜者
            crate::TagChainItem {
                code: "builtin.windows_screenshot".to_string(),
                name: "Windows截图".to_string(),
                confidence: 0.92,
                via_parent_code: Some("builtin.system_ecology".to_string()),
                ..Default::default()
            },
            crate::TagChainItem {
                code: "builtin.macos_screenshot".to_string(),
                name: "macOS截图".to_string(),
                confidence: 0.77,
                via_parent_code: Some("builtin.system_ecology".to_string()),
                ..Default::default()
            },
            // 置信度不足门限项 (低于 0.60 淘汰)
            crate::TagChainItem {
                code: "builtin.shot_type_close_up".to_string(),
                name: "特写".to_string(),
                confidence: 0.45,
                via_parent_code: Some("builtin.shot_type".to_string()),
                ..Default::default()
            },
            // NaN 异常置信度项 (被淘汰)
            crate::TagChainItem {
                code: "builtin.shot_type_medium".to_string(),
                name: "半身".to_string(),
                confidence: f32::NAN,
                via_parent_code: Some("builtin.shot_type".to_string()),
                ..Default::default()
            },
            // 独立非维度标签 (保全)
            crate::TagChainItem {
                code: "_ext.custom_tool.a1b2c3d4".to_string(),
                name: "自定义工具".to_string(),
                confidence: 0.75,
                ..Default::default()
            },
        ];

        let arbitrated = arbitrate_tags_by_dimension_policies(tags, &policies);

        // 验证多选维度：人物与宠物同时保留
        assert!(arbitrated.iter().any(|t| t.code == "builtin.character_subject"));
        assert!(arbitrated.iter().any(|t| t.code == "builtin.animal_pets"));

        // 验证多选维度：科幻与悬疑同时保留
        assert!(arbitrated.iter().any(|t| t.code == "builtin.science_fiction"));
        assert!(arbitrated.iter().any(|t| t.code == "builtin.suspense"));

        // 验证单选互斥维度：高置信度 Windows 保留，低置信度 macOS 被淘汰
        assert!(arbitrated.iter().any(|t| t.code == "builtin.windows_screenshot"));
        assert!(!arbitrated.iter().any(|t| t.code == "builtin.macos_screenshot"));

        // 验证门限与异常过滤：0.45 的特写与 NaN 半身被淘汰
        assert!(!arbitrated.iter().any(|t| t.code == "builtin.shot_type_close_up"));
        assert!(!arbitrated.iter().any(|t| t.code == "builtin.shot_type_medium"));

        // 验证独立标签：保全
        assert!(arbitrated.iter().any(|t| t.code == "_ext.custom_tool.a1b2c3d4"));

        // 总胜出标签数量 = 2 (主体) + 2 (题材) + 1 (系统单选胜出) + 1 (独立标签) = 6
        assert_eq!(arbitrated.len(), 6);
    }

    #[test]
    fn test_arbitrate_tags_by_dimension_policies_opposing_emotion_mutex() {
        let policies = get_default_dimension_policies();

        let emotion_tag = |concept_item: crate::concepts::Concept, confidence: f32| {
            crate::TagChainItem {
                code: concept_item.code().to_string(),
                name: concept_item.zh_name().to_string(),
                confidence,
                via_parent_code: Some(crate::concepts::Concept::情绪标签.code().to_string()),
                ..Default::default()
            }
        };

        // 真实事故复现：DSC01875.jpg 同维共现「兴奋」「压抑」，且伴随互补情绪「紧张」「致郁」
        let tags = vec![
            emotion_tag(crate::concepts::Concept::兴奋, 0.66),
            emotion_tag(crate::concepts::Concept::压抑, 0.84),
            emotion_tag(crate::concepts::Concept::紧张, 0.71),
            emotion_tag(crate::concepts::Concept::致郁, 0.75),
        ];

        let arbitrated = arbitrate_tags_by_dimension_policies(tags, &policies);

        // 对立对只留高分侧：压抑保留，兴奋淘汰
        assert!(
            arbitrated.iter().any(|t| t.code == crate::concepts::Concept::压抑.code()),
            "高分侧「压抑」必须保留"
        );
        assert!(
            !arbitrated.iter().any(|t| t.code == crate::concepts::Concept::兴奋.code()),
            "「兴奋」与「压抑」对立，低分侧必须落选"
        );
        // 互补情绪照旧多选并存（多选维度契约不被收窄）
        assert!(arbitrated.iter().any(|t| t.code == crate::concepts::Concept::紧张.code()));
        assert!(arbitrated.iter().any(|t| t.code == crate::concepts::Concept::致郁.code()));
        assert_eq!(arbitrated.len(), 3);
    }

    #[test]
    fn test_arbitrate_tags_applicable_file_types_downgrades_txt_game_tags_to_content_tags() {
        let policies = get_default_dimension_policies();
        let make_game_action_tag = || crate::TagChainItem {
            code: crate::concepts::Concept::动作.code().to_string(),
            name: crate::concepts::Concept::动作.zh_name().to_string(),
            confidence: 0.85,
            via_parent_code: Some(crate::concepts::Concept::游戏类型.code().to_string()),
            parent_codes: vec![crate::concepts::Concept::游戏类型.code().to_string()],
            code_path: Some(format!(
                "/{}/{}/{}/{}",
                crate::concepts::Concept::文件用途.code(),
                crate::concepts::Concept::游戏娱乐.code(),
                crate::concepts::Concept::游戏类型.code(),
                crate::concepts::Concept::动作.code()
            )),
            ..Default::default()
        };

        // 1. 纯文本 (.txt) 不满足游戏类型 applicable_file_types，开放标签「动作」必须降级到内容标签
        let txt_out = arbitrate_tags_by_dimension_policies_for_file_type(
            vec![make_game_action_tag()],
            &policies,
            Some("text"),
        );
        assert_eq!(txt_out.len(), 1);
        assert_eq!(
            txt_out[0].via_parent_code.as_deref(),
            Some(crate::concepts::Concept::内容标签.code())
        );
        assert_eq!(
            txt_out[0].parent_codes,
            vec![crate::concepts::Concept::内容标签.code().to_string()]
        );
        assert!(txt_out[0].code_path.is_none());

        // 2. 可执行程序 (.exe) 满足游戏类型 applicable_file_types，保持游戏类型父级
        let exe_out = arbitrate_tags_by_dimension_policies_for_file_type(
            vec![make_game_action_tag()],
            &policies,
            Some("executable"),
        );
        assert_eq!(exe_out.len(), 1);
        assert_eq!(
            exe_out[0].via_parent_code.as_deref(),
            Some(crate::concepts::Concept::游戏类型.code())
        );
    }
}
