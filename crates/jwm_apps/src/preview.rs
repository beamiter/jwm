//! Inert, bounded Markdown rendering: no HTML, script, file or network execution.
mod diagrams;
use crate::ui::{self, Rect};

const MAX_PREVIEW_BYTES: usize = 256 * 1024;

pub(crate) fn markup(source: &str) -> String {
    jwm_markdown::advanced_pango_markup(source, MAX_PREVIEW_BYTES, |html| {
        html.trim_end_matches(['\r', '\n'])
            .strip_prefix("<!-- jwm-block-id: ")
            .and_then(|value| value.strip_suffix(" -->"))
            .is_some_and(|id| {
                id.len() == 32
                    && id
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            })
    })
    .unwrap_or_else(|| "预览限于 256 KiB；源文件仍可编辑和保存。".into())
}

struct ParsedMarkup {
    text: gio::glib::GString,
    attributes: pango::AttrList,
}

#[derive(Default)]
pub(crate) struct Preview {
    pub enabled: bool,
    pub scroll: f64,
    diagrams: Option<diagrams::Diagrams>,
    diagram_revision: Option<u64>,
    scroll_limit: f64,
    page_height: f64,
    revision: Option<u64>,
    parsed: Option<ParsedMarkup>,
    layout: Option<(ui::TextLayoutKey, pango::Layout)>,
}
impl Preview {
    pub fn poll(&mut self, revision: u64) -> bool {
        if !self.enabled
            || self
                .diagrams
                .as_ref()
                .is_some_and(|diagrams| diagrams.revision != revision)
        {
            self.diagrams = None;
            self.diagram_revision = None;
            return false;
        }
        self.diagrams.as_mut().is_some_and(diagrams::Diagrams::poll)
    }

    pub(crate) fn scroll_by(&mut self, delta: f64) {
        if delta.is_finite() {
            self.scroll = (self.scroll + delta).clamp(0., self.scroll_limit);
        }
    }

    pub(crate) fn scroll_key(&mut self, key: winit::keyboard::NamedKey) {
        use winit::keyboard::NamedKey;
        let page = (self.page_height - 36.).max(36.);
        let next = match key {
            NamedKey::ArrowUp => self.scroll - 36.,
            NamedKey::ArrowDown => self.scroll + 36.,
            NamedKey::PageUp => self.scroll - page,
            NamedKey::PageDown => self.scroll + page,
            NamedKey::Home => 0.,
            NamedKey::End => self.scroll_limit,
            _ => return,
        };
        self.scroll = next.clamp(0., self.scroll_limit);
    }

    fn layout_for_draw(
        &mut self,
        cr: &cairo::Context,
        width: f64,
        source: &str,
        revision: u64,
    ) -> pango::Layout {
        if self.revision != Some(revision) {
            self.parsed = pango::parse_markup(&markup(source), '\0')
                .ok()
                .map(|(attributes, text, _)| ParsedMarkup { text, attributes });
            self.revision = Some(revision);
            self.layout = None;
        }
        let key = ui::TextLayoutKey::for_draw(cr, width);
        if let (Some(key), Some((cached_key, layout))) = (&key, &self.layout)
            && key == cached_key
        {
            // Even an unchanged PangoCairo update can invalidate shaped lines.
            return layout.clone();
        }

        let layout = ui::layout(cr, "", 15., width, true);
        if let Some(parsed) = &self.parsed {
            layout.set_text(parsed.text.as_str());
            layout.set_attributes(Some(&parsed.attributes));
        }
        self.layout = key.map(|key| (key, layout.clone()));
        layout
    }

    pub fn draw(&mut self, cr: &cairo::Context, area: Rect, source: &str, revision: u64) {
        if self.diagram_revision != Some(revision)
            || self
                .diagrams
                .as_ref()
                .is_some_and(|diagrams| !diagrams.current(cr, area.w, revision))
        {
            self.diagrams = None;
            self.diagrams = diagrams::Diagrams::new(cr, area.w, source, revision);
            self.diagram_revision = Some(revision);
        }
        if let Some(diagrams) = &self.diagrams {
            self.page_height = area.h;
            let at_end = self.scroll_limit > 0. && self.scroll >= self.scroll_limit - 0.5;
            self.scroll_limit = (diagrams.height() - area.h).max(0.);
            self.scroll = if at_end {
                self.scroll_limit
            } else {
                self.scroll.clamp(0., self.scroll_limit)
            };
            let _ = cr.save();
            cr.rectangle(area.x, area.y, area.w, area.h);
            cr.clip();
            diagrams.draw(cr, area.x, area.y - self.scroll);
            let _ = cr.restore();
            return;
        }
        let layout = self.layout_for_draw(cr, area.w, source, revision);
        self.page_height = area.h;
        self.scroll_limit = (f64::from(layout.pixel_size().1) - area.h).max(0.);
        self.scroll = self.scroll.clamp(0., self.scroll_limit);
        let _ = cr.save();
        cr.rectangle(area.x, area.y, area.w, area.h);
        cr.clip();
        cr.move_to(area.x, area.y - self.scroll);
        ui::color(cr, ui::text_color());
        pangocairo::functions::show_layout(cr, &layout);
        let _ = cr.restore();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn block_anchor_preview_hides_only_valid_standalone_top_level_markers() {
        let marker = "<!-- jwm-block-id: 0123456789abcdef0123456789abcdef -->";
        for block in [
            "paragraph",
            "# Heading",
            "- one\n- two",
            "> quote",
            "```text\ncode\n```",
            "    indented",
            "a | b\n--|--\nc | d",
            "---",
        ] {
            let source = format!("{marker}\n{block}");
            assert_eq!(markup(&source), markup(block));
            assert!(
                jwm_markdown::pango_markup(&source, MAX_PREVIEW_BYTES)
                    .unwrap()
                    .contains("jwm-block-id")
            );
        }
        for source in [
            format!("text {marker} inline"),
            format!("`{marker}`"),
            format!("```markdown\n{marker}\n```"),
            format!("> {marker}\n> quote"),
            format!("- {marker}\n  text"),
            "<!-- jwm-block-id: malformed -->".into(),
            format!("{marker} trailing"),
            format!(" {marker}"),
            format!("{marker} "),
            "<!-- jwm-block-id: ABCDEF0123456789abcdef0123456789 -->".into(),
            "<script>bad</script>".into(),
        ] {
            assert_eq!(
                markup(&source),
                jwm_markdown::pango_markup(&source, MAX_PREVIEW_BYTES).unwrap()
            );
        }
    }

    #[test]
    fn highlighted_language_tokens_preserve_all_code_and_literal_fallbacks() {
        for language in [
            "rust",
            "rs",
            "python",
            "py",
            "javascript",
            "typescript",
            "c",
            "cpp",
            "java",
            "go",
            "json",
            "sql",
            "bash",
            "sh",
        ] {
            let source = format!(
                "```{language}\nlet α = 42; // <tag>&\n\"quoted \\\" string\" # comment\n```\n"
            );
            let (_, advanced, _) = pango::parse_markup(&markup(&source), '\0').unwrap();
            let plain = jwm_markdown::pango_markup(&source, MAX_PREVIEW_BYTES).unwrap();
            let (_, plain, _) = pango::parse_markup(&plain, '\0').unwrap();
            assert_eq!(advanced, plain, "{language}");
        }
        for source in [
            r"$\unknown{x}$",
            r"$\frac{x}$",
            r"$\text{<script>&}$",
            "```mermaid\ngraph TD; A-->B\n```",
            "`$x^2$`",
            "```python\n# $x^2$\n```",
        ] {
            assert!(pango::parse_markup(&markup(source), '\0').is_ok());
        }
    }

    #[test]
    fn nested_exponent_and_denominator_have_distinct_painted_baselines() {
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 300, 120).unwrap();
        let cr = cairo::Context::new(&surface).unwrap();
        let layout = ui::layout(&cr, "", 18., 280., false);
        layout.set_markup(&markup(r"$\frac{b^2}{2a}$"));
        let text = layout.text();
        let numerator = layout.index_to_pos(text.find('b').unwrap() as i32);
        let exponent = layout.index_to_pos(text.find('2').unwrap() as i32);
        let denominator = layout.index_to_pos(text.rfind('2').unwrap() as i32);
        assert!(
            exponent.y() < numerator.y(),
            "exponent must be visibly above numerator"
        );
        assert!(
            denominator.y() > numerator.y(),
            "denominator must be visibly below numerator"
        );
    }

    #[test]
    fn advanced_formulas_and_code_shape_as_safe_pango_without_source_mutation() {
        let formula = r"$$\frac{-b\pm\sqrt{b^2-4ac}}{2a}$$";
        let source = format!(
            "# Offline mathematics\n\nInline $E=mc^2$ and $x_i\\leq \\alpha$.\n\n{formula}\n\n```rust\nfn square(x: i32) -> i32 {{\n    // owned fixture\n    let message = \"<script>&\";\n    x * x + 42\n}}\n```\n"
        );
        let rendered = markup(&source);
        let (_, text, _) = pango::parse_markup(&rendered, '\0').unwrap();
        assert!(text.contains('√') && text.contains('⁄') && text.contains('±'));
        assert!(text.contains("let message = \"<script>&\";"));
        assert!(!text.contains("\\frac"));
        assert!(rendered.contains("overline=\"single\""));
        let mut preview = Preview::default();
        for scale in [1., 2.] {
            let width = 760;
            let height = 540;
            let mut surface = cairo::ImageSurface::create(
                cairo::Format::ARgb32,
                (width as f64 * scale) as i32,
                (height as f64 * scale) as i32,
            )
            .unwrap();
            surface.set_device_scale(scale, scale);
            let cr = cairo::Context::new(&surface).unwrap();
            cr.set_source_rgb(0.08, 0.09, 0.11);
            cr.paint().unwrap();
            preview.draw(&cr, Rect::new(20., 20., 720., 500.), &source, 1);
            drop(cr);
            let stride = surface.stride() as usize;
            let image_width = surface.width() as usize;
            let image_height = surface.height() as usize;
            let pixels = surface.data().unwrap();
            let accented = pixels
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|pixel| {
                    let color = u32::from_ne_bytes([pixel[0], pixel[1], pixel[2], pixel[3]]);
                    let r = (color >> 16) & 255;
                    let g = (color >> 8) & 255;
                    let b = color & 255;
                    r.max(g).max(b) - r.min(g).min(b) > 50 && r.max(g).max(b) > 150
                })
                .count();
            assert!(accented > 100, "semantic code accents were not painted");
            if let Some(directory) = std::env::var_os("JWM_MARKDOWN_RENDER_EVIDENCE") {
                let directory = std::path::PathBuf::from(directory);
                std::fs::create_dir_all(&directory).unwrap();
                let mut ppm = format!("P6\n{image_width} {image_height}\n255\n").into_bytes();
                for y in 0..image_height {
                    for x in 0..image_width {
                        let p = y * stride + x * 4;
                        let color = u32::from_ne_bytes([
                            pixels[p],
                            pixels[p + 1],
                            pixels[p + 2],
                            pixels[p + 3],
                        ]);
                        ppm.extend_from_slice(&[
                            (color >> 16) as u8,
                            (color >> 8) as u8,
                            color as u8,
                        ]);
                    }
                }
                std::fs::write(directory.join(format!("advanced-scale-{scale}.ppm")), ppm).unwrap();
                std::fs::write(directory.join("fixture.md"), &source).unwrap();
            }
        }
    }

    #[test]
    fn markdown_styles_and_unicode_are_preserved() {
        let rendered = markup("# 标题\n\n**粗体** *斜体* `a < b`\n\n- [x] 完成");
        assert!(rendered.contains("标题</span>"));
        assert!(rendered.contains("<b>粗体</b>"));
        assert!(rendered.contains("<i>斜体</i>"));
        assert!(rendered.contains("<tt>a &lt; b</tt>"));
        assert!(rendered.contains("☑ 完成"));
        assert!(pango::parse_markup(&rendered, '\0').is_ok());
    }
    #[test]
    fn hostile_markup_and_urls_are_inert() {
        let rendered = markup(
            "<script>alert(1)</script>\n\n[x](javascript:alert) ![alt](file:///secret)\n\n<span foreground=\"red\">raw</span>",
        );
        assert!(rendered.contains("&lt;script&gt;"));
        assert!(!rendered.contains("javascript:"));
        assert!(!rendered.contains("file:///"));
        assert!(rendered.contains("[图片：alt]"));
        assert!(pango::parse_markup(&rendered, '\0').is_ok());
    }
    #[test]
    fn ordered_lists_and_complex_markup_remain_valid() {
        for source in [
            "3. one\n4. two\n   - child",
            "# *em **bold*** & <tag>\n",
            "| a | b |\n|---|---|\n| *x* | `y` |",
            "> quote\n>\n> paragraph",
        ] {
            let rendered = markup(source);
            assert!(pango::parse_markup(&rendered, '\0').is_ok(), "{rendered}");
        }
        assert!(markup("3. one\n4. two").contains("4. two"));
    }
    #[test]
    fn same_revision_document_switch_resets_preview_cache() {
        let path =
            std::env::temp_dir().join(format!("jwm-preview-cache-{}.md", std::process::id()));
        std::fs::write(&path, "# first").unwrap();
        let mut notes = crate::notes::Notes::new(Some(path.clone())).unwrap();
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 200, 100).unwrap();
        let cr = cairo::Context::new(&surface).unwrap();
        let area = Rect::new(0., 0., 200., 100.);
        notes
            .preview
            .draw(&cr, area, &notes.editor.text, notes.editor.revision);
        let text = &notes.preview.parsed.as_ref().unwrap().text;
        assert!(text.contains("first"));
        notes.preview.enabled = true;
        notes.preview.scroll = 20.;
        std::fs::write(&path, "# second").unwrap();
        notes.load(path.clone()).unwrap();
        assert!(!notes.preview.enabled);
        assert_eq!(notes.preview.scroll, 0.);
        notes
            .preview
            .draw(&cr, area, &notes.editor.text, notes.editor.revision);
        let text = &notes.preview.parsed.as_ref().unwrap().text;
        assert!(text.contains("second"));
        assert!(!text.contains("first"));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn cached_markup_keeps_pixels_and_reflows_at_current_width_and_scale() {
        let source = "# Heading\n\n**Bold** and *italic* text that wraps.";
        let next_source = "second revision";
        let mut preview = Preview::default();
        for (width, scale) in [(180., 1.), (180., 1.), (92., 1.), (92., 2.), (92., 2.)] {
            let height = 140.;
            let area = Rect::new(0., 0., width, height);
            let render = |draw: &mut dyn FnMut(&cairo::Context)| {
                let mut surface = cairo::ImageSurface::create(
                    cairo::Format::ARgb32,
                    (width * scale) as i32,
                    (height * scale) as i32,
                )
                .unwrap();
                surface.set_device_scale(scale, scale);
                let cr = cairo::Context::new(&surface).unwrap();
                draw(&cr);
                drop(cr);
                surface.data().unwrap().to_vec()
            };
            let expected = render(&mut |cr| {
                let layout = ui::layout(cr, "", 15., width, true);
                layout.set_markup(&markup(source));
                cr.move_to(0., 0.);
                ui::color(cr, ui::text_color());
                pangocairo::functions::show_layout(cr, &layout);
            });
            let actual = render(&mut |cr| {
                // The revision, not a redraw, drives replacement of the parse.
                let text = if preview.revision.is_some() {
                    next_source
                } else {
                    source
                };
                preview.draw(cr, area, text, 1);
            });
            assert!(expected.iter().any(|&byte| byte != 0));
            assert_eq!(actual, expected, "width {width}, scale {scale}");
        }
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 180, 140).unwrap();
        let cr = cairo::Context::new(&surface).unwrap();
        preview.draw(&cr, Rect::new(0., 0., 180., 140.), next_source, 2);
        assert_eq!(
            preview.parsed.as_ref().unwrap().text.as_str(),
            "second revision\n\n"
        );
    }

    #[test]
    fn scrolling_preserves_shaped_lines_until_render_inputs_change() {
        let source = "# Heading\n\n".repeat(24);
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 400, 280).unwrap();
        let cr = cairo::Context::new(&surface).unwrap();
        let mut preview = Preview::default();
        preview.draw(&cr, Rect::new(0., 0., 180., 90.), &source, 1);
        let initial = preview.layout.as_ref().unwrap().1.clone();
        let serial = initial.serial();
        preview.scroll_by(36.);
        assert_eq!(preview.scroll, 36.);

        let next_cr = cairo::Context::new(&surface).unwrap();
        preview.draw(&next_cr, Rect::new(12., 12., 180., 110.), &source, 1);
        assert_eq!(&initial, &preview.layout.as_ref().unwrap().1);
        assert_eq!(initial.serial(), serial);
        assert_eq!(preview.scroll, 36.);

        next_cr.translate(4., 6.);
        let translated = preview.layout_for_draw(&next_cr, 180., &source, 1);
        assert_eq!(initial, translated);
        assert_eq!(translated.serial(), serial);

        next_cr.scale(1.25, 1.);
        let transformed = preview.layout_for_draw(&next_cr, 180., &source, 1);
        assert_ne!(initial, transformed);
        assert_eq!(initial.serial(), serial);

        let mut options = next_cr.font_options().unwrap();
        options.set_hint_metrics(cairo::HintMetrics::Off);
        next_cr.set_font_options(&options);
        let options_changed = preview.layout_for_draw(&next_cr, 180., &source, 1);
        assert_ne!(transformed, options_changed);

        let narrow = preview.layout_for_draw(&next_cr, 92., &source, 1);
        assert_ne!(options_changed, narrow);
        let hidpi = cairo::ImageSurface::create(cairo::Format::ARgb32, 400, 280).unwrap();
        hidpi.set_device_scale(2., 2.);
        let hidpi_cr = cairo::Context::new(&hidpi).unwrap();
        let resized = preview.layout_for_draw(&hidpi_cr, 92., &source, 1);
        assert_ne!(narrow, resized);

        let updated = preview.layout_for_draw(&hidpi_cr, 92., "New document revision", 2);
        assert_ne!(resized, updated);
        assert!(updated.text().contains("New document revision"));
    }

    #[test]
    fn large_preview_is_bounded_without_truncating_source() {
        let source = "文".repeat(MAX_PREVIEW_BYTES);
        assert!(markup(&source).contains("256 KiB"));
        assert_eq!(source.len(), MAX_PREVIEW_BYTES * 3);
    }
}
