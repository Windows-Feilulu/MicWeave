//! 中文字体回退。
//!
//! egui 自带的 `Ubuntu-Light` / `Hack` 不含 CJK 字形，界面切到中文后每个汉字都是
//! 豆腐块（`□`）。这里从系统字体目录加载一款中文字体，追加到 `Proportional` 与
//! `Monospace` 回退链的**末尾**：拉丁字符仍用 egui 默认字体（保证中英混排的观感与
//! 度量不变），只有默认字体没有的字符才回退到这里。
//!
//! 找不到任何系统字体时不报错，只返回 `None`（由调用方记一条日志），界面依然可用。

use eframe::egui::{Context, FontData, FontDefinitions, FontFamily};

/// 回退字体在 `FontDefinitions` 里的名字。
const FALLBACK_NAME: &str = "system-cjk";

/// 各平台自带的中文字体，按观感优先排序；找到第一个可读的即用。
///
/// 全部是 `.ttc`/`.ttf` 覆盖常用汉字（GB2312 及常用扩展区），不依赖用户额外安装。
const CANDIDATES: &[&str] = &[
    // Windows：微软雅黑 → 等线 → 黑体 → 宋体
    "C:/Windows/Fonts/msyh.ttc",
    "C:/Windows/Fonts/Deng.ttf",
    "C:/Windows/Fonts/simhei.ttf",
    "C:/Windows/Fonts/simsun.ttc",
    // macOS：苹方 → 黑体-简
    "/System/Library/Fonts/PingFang.ttc",
    "/System/Library/Fonts/STHeiti Medium.ttc",
    // Linux：Noto CJK → 文泉驿 → 文鼎
    "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
    "/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc",
    "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
    "/usr/share/fonts/truetype/arphic/uming.ttc",
];

/// 读取第一款可用的系统中文字体。返回 `(路径, 字节)`。
fn load() -> Option<(&'static str, Vec<u8>)> {
    CANDIDATES.iter().find_map(|path| {
        let bytes = std::fs::read(path).ok()?;
        // 空文件或读到的不是字体（极小文件）直接跳过，继续找下一款。
        (bytes.len() > 1024 * 1024).then_some((*path, bytes))
    })
}

/// 把系统中文字体装进 `ctx` 的字体回退链。成功时返回字体文件路径（用于日志展示）。
pub fn install_cjk_fallback(ctx: &Context) -> Option<&'static str> {
    let (path, bytes) = load()?;
    let mut fonts = FontDefinitions::default();
    let mut data = FontData::from_owned(bytes);
    // `.ttc` 是字体集合，0 号字面就是常规体（雅黑 Regular / 宋体 Regular）。
    data.index = 0;
    fonts
        .font_data
        .insert(FALLBACK_NAME.to_owned(), data.into());
    for family in [FontFamily::Proportional, FontFamily::Monospace] {
        // 追加而非插入队首：中英混排时拉丁字符的字体与度量保持原样。
        fonts
            .families
            .entry(family)
            .or_default()
            .push(FALLBACK_NAME.to_owned());
    }
    ctx.set_fonts(fonts);
    Some(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::FontId;

    #[test]
    fn candidates_cover_the_three_desktop_platforms() {
        for prefix in [
            "C:/Windows/Fonts/",
            "/System/Library/Fonts/",
            "/usr/share/fonts/",
        ] {
            assert!(
                CANDIDATES.iter().any(|p| p.starts_with(prefix)),
                "缺少 {prefix} 下的中文字体候选"
            );
        }
    }

    /// 关键回归测试：默认字体渲染不了汉字，装上系统字体后能。
    #[test]
    fn chinese_glyphs_resolve_only_after_install() {
        let ctx = Context::default();
        let proportional = FontId::proportional(14.0);
        let monospace = FontId::monospace(14.0);

        assert!(
            !ctx.fonts_mut(|f| f.has_glyph(&proportional, '回')),
            "egui 默认字体不该含 CJK 字形，否则本模块没有必要"
        );

        if install_cjk_fallback(&ctx).is_none() {
            // 本机（如精简容器）没有中文字体，跳过断言而不是让测试假红。
            return;
        }

        for ch in ['回', '声', '取', '麦'] {
            assert!(
                ctx.fonts_mut(|f| f.has_glyph(&proportional, ch)),
                "Proportional 回退链缺少 {ch} 的字形"
            );
            assert!(
                ctx.fonts_mut(|f| f.has_glyph(&monospace, ch)),
                "Monospace 回退链缺少 {ch} 的字形"
            );
        }
        // 拉丁字符仍由原字体承担（回退字体只做补充，不替换）。
        assert!(ctx.fonts_mut(|f| f.has_glyph(&proportional, 'A')));
    }
}
