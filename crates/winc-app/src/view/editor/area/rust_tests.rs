//! Rust 测试代码块的底色：测试函数和 `#[cfg(test)]` 项铺一层半透明的底色，并淡化其中的文字。
//!
//! 颜色和淡化程度取自主题的 `colors.syntax` 配置（`rustTestTint`、`rustTestColor`、
//! `rustTestOpacity`）；底色在这里绘制，文字不透明度由 `line.rs` 传给字形绘制。
//!
//! 底色在当前行和选区之前绘制，位于文字之下；测试代码的行范围由
//! [`Document::rust_test_lines`] 给出（行号从 0 起，升序且互不相接）。

use super::*;

impl Screen<'_> {
    /// 为可见范围内的 Rust 测试代码块铺一层底色，覆盖整行显示的各段。
    pub(super) fn draw_rust_test_tints(&self, frame: &mut Frame<'_>) {
        let Some(color) = self.app.palette.rust_test_tint else {
            return;
        };
        let ranges = self.doc.rust_test_lines();
        if ranges.is_empty() || self.visible.is_empty() {
            return;
        }
        let editor = self.editor;
        let clip = Rect::new(editor.x, self.text_rect.y, editor.w, self.text_rect.h);
        let first = ranges.partition_point(|range| range.end <= self.visible.start);
        for range in &ranges[first..] {
            if range.start >= self.visible.end {
                break;
            }
            let start = range.start.max(self.visible.start);
            let end = range.end.min(self.visible.end);
            for line in start..end {
                if !self.shown(line) {
                    continue;
                }
                let h = self.doc.rows_of(line) as f32 * self.lh;
                let band = Rect::new(editor.x, self.row_y(line), editor.w, h);
                frame.rect_clipped(band, 0.0, color, clip);
            }
        }
    }
}
