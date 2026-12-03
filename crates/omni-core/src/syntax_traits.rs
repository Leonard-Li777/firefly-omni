//! Ticket 08 / Spec §9: `syntax_trait_mask: u16` 位域契约与 `32×32` 视觉超类簇搭配矩阵
//!
//! 与 `apps/desktop/pro/scripts/taxonomy/step3_hownet.py` 及
//! `apps/desktop/pro/scripts/build-semantic-pack.ts` 保持逐位确定性一致。

/// 词法微类（Bits 0..2, mask `0x0007`）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u16)]
pub enum SyntaxMicroClass {
    None = 0,
    /// 人/动物生命体（`noun.person` / `noun.animal`）
    Animate = 1,
    /// 具象器物/食物/植物/载具
    ConcreteObject = 2,
    /// 自然景观/建筑/室内外空间场景
    ScenePlace = 3,
    /// 抽象主题/情绪/概念
    AbstractTheme = 4,
    /// 艺术载体/体裁（摄影/绘画/插画/海报）
    ArtCarrier = 5,
    /// 物理元数据（横屏/竖屏/方图/有字图/无字图 — 物理禁入文本）
    PhysicalMeta = 6,
}

impl SyntaxMicroClass {
    #[inline]
    pub fn from_mask(mask: u16) -> Self {
        match mask & 0x0007 {
            1 => Self::Animate,
            2 => Self::ConcreteObject,
            3 => Self::ScenePlace,
            4 => Self::AbstractTheme,
            5 => Self::ArtCarrier,
            6 => Self::PhysicalMeta,
            _ => Self::None,
        }
    }
}

/// 五维定语槽与视觉语法控制位（Bits 3..11）
pub mod trait_bits {
    pub const MICRO_CLASS_MASK: u16 = 0x0007;
    /// Bit 3: 视角景别（航拍/微距/特写/俯拍/广角等）
    pub const MOD_VIEWPOINT: u16 = 1 << 3;
    /// Bit 4: 光影天气（逆光/夕阳/雪景/夜景/晨雾等）
    pub const MOD_LIGHTING_WEATHER: u16 = 1 << 4;
    /// Bit 5: 色彩影调（暖色调/黑白/高饱和/赛博霓虹等）
    pub const MOD_COLOR_TONE: u16 = 1 << 5;
    /// Bit 6: 艺术流派（水彩/油画/像素/极简/赛博朋克等）
    pub const MOD_ART_STYLE: u16 = 1 << 6;
    /// Bit 7: 材质状态（磨砂/金属/透明/复古做旧/手绘等）
    pub const MOD_MATERIAL_STATE: u16 = 1 << 7;
    /// Bit 8: 可见静态/持续姿态（卧/立/飞翔/奔跑/盛开等）
    pub const STATIVE_VISUAL_POSE: u16 = 1 << 8;
    /// Bit 9: 办公/抽象事务动词（开展/梳理/审计等 — 视觉分支物理封杀）
    pub const OFFICE_ACTION_VERB: u16 = 1 << 9;
    /// Bit 10: 受控「质感风格/绘画/漫画/设计」子树许可位（仅命中时允许追加“风格/风/style”）
    pub const STYLE_SUFFIX_ALLOWED: u16 = 1 << 10;
    /// Bit 11: 功能与专业域（医学影像/工程图纸/应用图标/证照/表情包 — 硬剥光影情绪修辞）
    pub const FUNCTIONAL_DOMAIN: u16 = 1 << 11;

    /// 五维定语联合掩码
    pub const ALL_MODIFIER_BITS: u16 =
        MOD_VIEWPOINT | MOD_LIGHTING_WEATHER | MOD_COLOR_TONE | MOD_ART_STYLE | MOD_MATERIAL_STATE;
}

/// 空间方位介词枚举（对齐 `visual_collocation_matrix.prep_code`）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum SpatialPreposition {
    /// 同类平级实体并列或无空间关系
    Coordinate = 0,
    /// 置于…上 / 位于…上（on）
    On = 1,
    /// 位于…中 / 在…内（in）
    In = 2,
    /// …映衬下（against）
    Against = 3,
    /// 旁/边（beside）
    Beside = 4,
    /// 手持/佩戴/伴随（with）
    With = 5,
}

impl SpatialPreposition {
    #[inline]
    pub fn from_code(code: u8) -> Self {
        match code {
            1 => Self::On,
            2 => Self::In,
            3 => Self::Against,
            4 => Self::Beside,
            5 => Self::With,
            _ => Self::Coordinate,
        }
    }
}

/// 确定性 `32×32` 视觉超类簇搭配查询（与 `build-semantic-pack.ts` 烘焙表 100% 同源，零 IO 兜底）
///
/// 簇区间划分：
/// - `0..4`: Animate（人物/动物）
/// - `4..12`: ConcreteObject（器物/载具/食物/植物）
/// - `12..20`: SupportSurface（桌面/草地/街道/水面/雪地/床/地板/山坡）
/// - `20..28`: EnclosedOrScene（室内/森林/城市/海滩/教室/办公室/展厅/公园）
/// - `28..32`: Backdrop（天空/夕阳/夜景/霓虹/纯色背景）
#[inline]
pub fn lookup_visual_collocation(primary_cluster: u8, secondary_cluster: u8) -> SpatialPreposition {
    let p = primary_cluster.min(31);
    let s = secondary_cluster.min(31);
    if p == s {
        SpatialPreposition::Coordinate
    } else if p < 12 && (12..20).contains(&s) {
        SpatialPreposition::On
    } else if p < 12 && (20..28).contains(&s) {
        SpatialPreposition::In
    } else if p < 20 && s >= 28 {
        SpatialPreposition::Against
    } else if p < 4 && (4..12).contains(&s) {
        SpatialPreposition::With
    } else if (4..12).contains(&p) && (4..12).contains(&s) {
        SpatialPreposition::Beside
    } else {
        SpatialPreposition::Coordinate
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_syntax_trait_mask_encode_decode_parity() {
        let mask = (SyntaxMicroClass::Animate as u16)
            | trait_bits::MOD_LIGHTING_WEATHER
            | trait_bits::STATIVE_VISUAL_POSE;
        assert_eq!(SyntaxMicroClass::from_mask(mask), SyntaxMicroClass::Animate);
        assert_ne!(mask & trait_bits::MOD_LIGHTING_WEATHER, 0);
        assert_ne!(mask & trait_bits::STATIVE_VISUAL_POSE, 0);
        assert_eq!(mask & trait_bits::OFFICE_ACTION_VERB, 0);
        assert_eq!(mask & trait_bits::STYLE_SUFFIX_ALLOWED, 0);

        let phys = SyntaxMicroClass::PhysicalMeta as u16;
        assert_eq!(SyntaxMicroClass::from_mask(phys), SyntaxMicroClass::PhysicalMeta);
    }

    #[test]
    fn test_visual_collocation_matrix_32x32_deterministic() {
        // 同簇并列
        assert_eq!(lookup_visual_collocation(1, 1), SpatialPreposition::Coordinate);
        // 动物(1) + 草地支撑面(13) -> On
        assert_eq!(lookup_visual_collocation(1, 13), SpatialPreposition::On);
        // 人物(0) + 森林场景(21) -> In
        assert_eq!(lookup_visual_collocation(0, 21), SpatialPreposition::In);
        // 建筑/支撑面(14) + 夕阳背景(29) -> Against
        assert_eq!(lookup_visual_collocation(14, 29), SpatialPreposition::Against);
        // 人物(0) + 器物(6) -> With
        assert_eq!(lookup_visual_collocation(0, 6), SpatialPreposition::With);
        // 器物(5) + 器物(8) -> Beside
        assert_eq!(lookup_visual_collocation(5, 8), SpatialPreposition::Beside);
    }
}
