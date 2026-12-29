//! Command and document navigation panels share focus and stale-hit checks.
mod outline;
use super::{Action, App, Document, Hit};
use crate::editor::Editor;
use crate::ui::{self, Icon, Rect};
use gio::prelude::FileExt;
use jwm_content_core::commands::{Command, matching};
use std::path::PathBuf;
use unicode_segmentation::UnicodeSegmentation;

pub(super) const LINE_BREAKS: [char; 5] = ['\r', '\n', '\u{85}', '\u{2028}', '\u{2029}'];

#[derive(PartialEq)]
pub(super) enum Scope {
    Notes(Option<PathBuf>, u64),
    Image(Option<PathBuf>, usize),
    Media(PathBuf),
}
impl Scope {
    pub fn current(app: &App) -> Self {
        match &app.document {
            Document::Notes(notes) => Self::Notes(
                notes
                    .document
                    .as_ref()
                    .and_then(|document| document.file.path()),
                notes.editor.revision,
            ),
            Document::Media(media) => Self::Media(media.path().to_owned()),
            Document::Image(viewer) => {
                Self::Image(viewer.paths.get(viewer.index).cloned(), viewer.index)
            }
        }
    }
}
pub(super) struct Section {
    level: u8,
    title: String,
    detail: String,
    search: String,
    pub offset: usize,
}

// A checkpoint every 128 lines bounds the index even for an 8 MiB document
// consisting entirely of newlines. Editing the address scans only one block.
const LINE_STRIDE: usize = 128;

fn line_breaks(text: &str) -> impl Iterator<Item = usize> {
    text.match_indices(['\r', '\n']).filter_map(|(i, ch)| {
        (ch == "\n" || text.as_bytes().get(i + 1) != Some(&b'\n')).then_some(i + 1)
    })
}

pub(super) struct LineJump {
    pub source: Box<str>,
    checkpoints: Vec<usize>,
    lines: usize,
    total: String,
    pub status: String,
    pub target: Option<usize>,
}

impl LineJump {
    pub fn new(text: &str) -> Self {
        let mut checkpoints = vec![0];
        let mut lines = 1usize;
        for offset in line_breaks(text) {
            if lines.is_multiple_of(LINE_STRIDE) {
                checkpoints.push(offset);
            }
            lines += 1;
        }
        let total = format!("共 {lines} 行");
        Self {
            source: text.into(),
            checkpoints,
            lines,
            total,
            status: String::new(),
            target: None,
        }
    }

    fn resolve(&self, query: &str) -> Result<(usize, usize, usize), String> {
        const FORMAT: &str = "请输入行号或行号和列号，例如 12:3";
        if query.len() > 64 {
            return Err(FORMAT.into());
        }
        let number = |s: &str| {
            s.trim()
                .chars()
                .try_fold(0usize, |n, digit| {
                    let d = match digit {
                        '0'..='9' => digit as usize - '0' as usize,
                        '０'..='９' => digit as usize - '０' as usize,
                        _ => return None,
                    };
                    n.checked_mul(10)?.checked_add(d)
                })
                .filter(|&n| n > 0)
                .ok_or(FORMAT)
        };
        let (line, column) = match query.split_once([':', '：']) {
            Some((line, column)) => (number(line)?, number(column)?),
            None => (number(query)?, 1),
        };
        if line > self.lines {
            return Err(format!("行号超出范围，{}", self.total));
        }
        let block_start = self.checkpoints[(line - 1) / LINE_STRIDE];
        let start = block_start
            + std::iter::once(0)
                .chain(line_breaks(&self.source[block_start..]))
                .nth((line - 1) % LINE_STRIDE)
                .expect("indexed line in the same immutable document");
        // Include the legal insertion point after the last grapheme. Never
        // cross into another line, split a CRLF or bisect an emoji sequence.
        let mut offset = start;
        let mut last = 1;
        for grapheme in self.source[start..].graphemes(true) {
            if last == column || matches!(grapheme, "\r" | "\n" | "\r\n") {
                break;
            }
            offset += grapheme.len();
            last += 1;
        }
        if column == last {
            Ok((line, column, offset))
        } else {
            Err(format!("列号超出范围，第 {line} 行最后可用的列号是 {last}"))
        }
    }

    pub fn update(&mut self, query: &str) {
        self.target = None;
        self.status = if query.trim().is_empty() {
            format!("{}，行号和列号从 1 开始", self.total)
        } else {
            match self.resolve(query) {
                Ok((line, column, offset)) => {
                    self.target = Some(offset);
                    format!("第 {line} 行 · 第 {column} 列")
                }
                Err(message) => message,
            }
        };
    }
}

pub(super) enum Catalog {
    Commands(Vec<Command<Action>>),
    LineJump(LineJump),
    Outline {
        // A reload can replace the editor and reset its revision to zero.
        source: Box<str>,
        sections: Vec<Section>,
        truncated: bool,
    },
}

impl Catalog {
    pub fn outline(editor: &Editor) -> Result<Self, String> {
        let text = &editor.text;
        if text.len() > crate::preview::MAX_PREVIEW_BYTES {
            return Err("文档超过 256 KiB，无法显示大纲。".into());
        }
        let outline = jwm_markdown::source_outline::from_markdown(text);
        let mut previous = 0;
        let mut line = 1;
        let mut sections = Vec::with_capacity(outline.headings.len());
        for heading in outline.headings {
            // The parser yields offsets in document order. Count each logical
            // line ending once, including CRLF, without rescanning prefixes.
            line += line_breaks(&text[previous..heading.offset]).count();
            previous = heading.offset;
            let detail = format!("H{} · 第 {line} 行", heading.level);
            sections.push(Section {
                level: heading.level,
                search: format!("{} {detail}", heading.title).to_lowercase(),
                title: heading.title,
                detail,
                offset: heading.offset,
            });
        }
        Ok(Self::Outline {
            source: text.as_str().into(),
            sections,
            truncated: outline.headings_truncated,
        })
    }

    pub fn document_outline(
        editor: &Editor,
        format: crate::preview::Format,
    ) -> Result<Self, String> {
        if format == crate::preview::Format::Markdown {
            return Self::outline(editor);
        }
        let text = &editor.text;
        if text.len() > crate::preview::MAX_PREVIEW_BYTES {
            return Err("文档超过 256 KiB，无法显示大纲。".into());
        }
        let outline = outline::parse(text, format);
        let mut previous = 0;
        let mut line = 1;
        let sections = outline
            .entries
            .into_iter()
            .map(|entry| {
                line += line_breaks(&text[previous..entry.offset]).count();
                previous = entry.offset;
                let detail = format!("{} · 第 {line} 行", entry.kind);
                Section {
                    level: entry.level,
                    search: format!("{} {detail}", entry.title).to_lowercase(),
                    title: entry.title,
                    detail,
                    offset: entry.offset,
                }
            })
            .collect();
        Ok(Self::Outline {
            source: text.as_str().into(),
            sections,
            truncated: outline.truncated,
        })
    }

    fn matches(&mut self, query: &str) -> Vec<usize> {
        match self {
            Self::Commands(commands) => matching(commands, query),
            Self::LineJump(jump) => {
                jump.update(query);
                jump.target.map(|_| 0).into_iter().collect()
            }
            Self::Outline { sections, .. } => {
                let query = query
                    .trim()
                    .chars()
                    .take(256)
                    .collect::<String>()
                    .to_lowercase();
                sections
                    .iter()
                    .enumerate()
                    .filter_map(|(i, section)| {
                        query
                            .split_whitespace()
                            .all(|word| section.search.contains(word))
                            .then_some(i)
                    })
                    .collect()
            }
        }
    }

    pub fn depth(&self, index: usize) -> u8 {
        match self {
            Self::Commands(_) | Self::LineJump(_) => 0,
            Self::Outline { sections, .. } => sections[index].level.saturating_sub(1),
        }
    }

    pub fn row(&self, index: usize) -> (&str, Option<&str>) {
        match self {
            Self::Commands(commands) => (commands[index].title, commands[index].shortcut),
            Self::LineJump(jump) => (&jump.status, Some(&jump.total)),
            Self::Outline { sections, .. } => {
                (&sections[index].title, Some(&sections[index].detail))
            }
        }
    }

    pub fn title(&self) -> &'static str {
        match self {
            Self::Commands(_) => "命令面板",
            Self::LineJump(_) => "跳转到行",
            Self::Outline {
                truncated: true, ..
            } => "文档大纲 · 仅显示前 256 项",
            Self::Outline { .. } => "文档大纲",
        }
    }

    pub fn field_label(&self) -> &'static str {
        match self {
            Self::Commands(_) => "搜索命令",
            Self::LineJump(_) => "行号或行号和列号",
            Self::Outline { .. } => "搜索标题",
        }
    }

    pub fn placeholder(&self) -> &'static str {
        match self {
            Self::Commands(_) => "搜索命令名称、关键词或快捷键",
            Self::Outline { .. } => "搜索标题、符号、类型或行号",
            Self::LineJump(_) => "输入行号或行号:列号，例如 12:3",
        }
    }

    pub fn hint(&self) -> &'static str {
        match self {
            Self::Commands(_) => "↑ ↓  选择    Enter  执行",
            Self::Outline { .. } => "↑ ↓  选择    Enter  跳转",
            Self::LineJump(jump) if jump.target.is_none() => "列按字素计算",
            Self::LineJump(_) => "Enter  跳转    列按字素计算",
        }
    }

    pub fn empty_label(&self) -> &str {
        match self {
            Self::Commands(_) => "没有匹配的命令",
            Self::LineJump(jump) => &jump.status,
            Self::Outline { sections, .. } if sections.is_empty() => "当前文档没有可导航的结构",
            Self::Outline { .. } => "没有匹配的文档结构",
        }
    }
}

pub(super) struct Palette {
    pub query: Editor,
    pub catalog: Catalog,
    pub matches: Vec<usize>,
    pub selected: usize,
    pub offset: usize,
    pub page_size: usize,
    pub pointer_active: bool,
    pub session: u64,
    pub scope: Scope,
}
impl Palette {
    pub fn new(app: &App, session: u64, mut catalog: Catalog) -> Self {
        let matches = catalog.matches("");
        let selected = match (&catalog, &app.document) {
            (Catalog::Outline { sections, .. }, Document::Notes(notes)) => sections
                .partition_point(|section| section.offset <= notes.editor.cursor)
                .saturating_sub(1),
            _ => 0,
        };
        Self {
            query: Editor::default(),
            catalog,
            matches,
            selected,
            offset: 0,
            page_size: 4,
            pointer_active: false,
            session,
            scope: Scope::current(app),
        }
    }
    pub fn refresh(&mut self) {
        self.pointer_active = false;
        self.matches = self.catalog.matches(&self.query.text);
        self.selected = 0;
        self.offset = 0;
    }
    // Single-line editors normally remove line breaks, which could turn
    // two separate line numbers into a valid but unintended destination.
    pub fn paste_position(&mut self, input: &str) {
        let Catalog::LineJump(jump) = &mut self.catalog else {
            return;
        };
        let input = input.trim();
        if input.contains(LINE_BREAKS) {
            jump.status = "请一次只输入一个位置。".into();
            jump.target = None;
            // Preserve the field and selection for correction, but don't
            // let Enter or an old pointer hit execute the previous address.
            self.matches.clear();
            return;
        }
        self.query.insert(input);
        self.refresh();
    }
    pub fn move_selection(&mut self, delta: isize) {
        if delta != 0 {
            self.pointer_active = false;
        }
        self.selected = self
            .selected
            .saturating_add_signed(delta)
            .min(self.matches.len().saturating_sub(1));
        // Growing the window at the last result should reveal the preceding rows.
        self.offset = self
            .offset
            .min(self.matches.len().saturating_sub(self.page_size));
        if self.selected < self.offset {
            self.offset = self.selected;
        }
        if self.selected >= self.offset + self.page_size {
            self.offset = self.selected + 1 - self.page_size;
        }
    }
    pub fn clear_action(&self) -> Option<Action> {
        (!self.query.text.is_empty() && self.query.preedit.is_empty())
            .then_some(Action::PaletteClear(self.session, self.query.revision))
    }

    pub fn position(&self) -> String {
        if self.matches.is_empty() {
            "0 项结果".into()
        } else {
            format!("{} / {}", self.selected + 1, self.matches.len())
        }
    }

    pub fn action(&self) -> Option<Action> {
        self.matches
            .get(self.selected)
            .map(|index| Action::PaletteExecute(*index, self.session, self.query.revision))
    }
}

// Reserve just the space the trailing label needs, leaving the remainder for
// long titles. Command shortcuts share the same edge as outline line numbers.
fn trailing(cr: &cairo::Context, area: Rect, label: &str, key: bool, selected: bool) -> f64 {
    let padding = if key { 9. } else { 0. };
    let limit = area.w * 0.45;
    let layout = ui::layout(cr, label, 12., limit, false);
    let (width, height) = layout.pixel_size();
    let x = area.x + area.w - 12. - f64::from(width) - padding;
    let y = area.y + (area.h - f64::from(height)) / 2.;
    if key {
        ui::rounded(
            cr,
            Rect::new(
                x - padding,
                y - 2.,
                f64::from(width) + 2. * padding,
                f64::from(height) + 4.,
            ),
            ui::canvas(),
        );
    }
    ui::color(
        cr,
        if selected || key {
            ui::text_color()
        } else {
            ui::muted()
        },
    );
    cr.move_to(x, y);
    pangocairo::functions::show_layout(cr, &layout);
    x - padding - 12.
}

impl App {
    pub(super) fn draw_palette(&mut self, cr: &cairo::Context, r: Rect, view: &mut Palette) {
        let jump = matches!(view.catalog, Catalog::LineJump(_));
        let commands = matches!(view.catalog, Catalog::Commands(_));
        let rect = |y, h| Rect::new(r.x + 20., r.y + y, r.w - 40., h);
        let mut header = rect(12., 32.);
        header.x += 4.;
        header.w -= 4.;
        if !jump {
            header.w = trailing(cr, header, &view.position(), false, false) - header.x;
        }
        ui::text(cr, view.catalog.title(), header, 17., ui::text_color());

        let line_height = f64::from(ui::layout(cr, "文Ag", 13., 256., false).pixel_size().1);
        let field = rect(54., (line_height + 14.).clamp(40., 50.));
        ui::rounded(cr, field, ui::accent());
        ui::rounded(
            cr,
            Rect::new(field.x + 1.5, field.y + 1.5, field.w - 3., field.h - 3.),
            ui::canvas(),
        );
        let mut hit = field;
        let clear = view.clear_action();
        if clear.is_some() {
            hit.w -= field.h;
        }
        let left = if jump {
            14.
        } else {
            ui::icon(
                cr,
                Icon::Search,
                field.x + 11.,
                field.y + (field.h - 19.2) / 2.,
            );
            40.
        };
        let h = line_height.min(field.h - 4.);
        let input = Rect::new(
            hit.x + left,
            hit.y + (field.h - h) / 2.,
            hit.w - left - 8.,
            h,
        );
        view.query.draw(cr, input, true, self.caret, false);
        if view.query.text.is_empty() && view.query.preedit.is_empty() {
            ui::text(
                cr,
                view.catalog.placeholder(),
                Rect {
                    x: input.x + 4.,
                    w: input.w - 4.,
                    ..input
                },
                13.,
                ui::muted(),
            );
        }
        self.hits.push(Hit {
            rect: hit,
            action: Action::PaletteField,
            label: view.catalog.field_label().into(),
        });
        if let Some(action) = clear {
            self.button(
                cr,
                Rect::new(hit.x + hit.w, hit.y + 4., field.h - 6., field.h - 8.),
                Icon::Close,
                action,
                "清空输入 (Ctrl+U)",
                true,
            );
        }

        let top = field.y + field.h + 10.;
        let space = r.y + r.h - 58. - top;
        let min_step = (34. * ui::density()).max(line_height + 10.).max(32.);
        view.page_size = (space / min_step).floor().max(1.) as usize;
        let step = (space / view.page_size as f64).min(min_step + 6.).floor();
        view.move_selection(0);
        let rows = view
            .matches
            .iter()
            .enumerate()
            .skip(view.offset)
            .take(view.page_size);
        for (row, &index) in rows {
            let area = Rect::new(
                field.x,
                top + (row - view.offset) as f64 * step,
                field.w,
                step - 2.,
            );
            let selected = row == view.selected;
            if selected {
                ui::rounded(cr, area, ui::select());
                ui::rounded(
                    cr,
                    Rect::new(area.x + 5., area.y + 8., 3., area.h - 16.),
                    ui::accent(),
                );
            } else if view.pointer_active && area.contains(self.pointer.0, self.pointer.1) {
                ui::rounded(cr, area, ui::hover());
            }
            let (title, detail) = view.catalog.row(index);
            let indent = (f64::from(view.catalog.depth(index)) * 14.).min(area.w * 0.25);
            let start = area.x + 16. + indent;
            let end = detail.map_or(area.x + area.w - 12., |label| {
                trailing(cr, area, label, commands, selected)
            });
            ui::text(
                cr,
                title,
                Rect::new(start, area.y, end - start, area.h),
                13.,
                ui::text_color(),
            );
            self.hits.push(Hit {
                rect: area,
                action: Action::PaletteExecute(index, view.session, view.query.revision),
                label: if let (false, Some(detail)) = (commands, detail) {
                    format!("{title} · {detail}")
                } else {
                    title.into()
                },
            });
        }
        if view.matches.is_empty() {
            ui::text(
                cr,
                view.catalog.empty_label(),
                Rect::new(field.x + 4., top, field.w - 8., step),
                14.,
                ui::text_color(),
            );
        } else if view.matches.len() > view.page_size {
            let track = step * view.page_size as f64 - 4.;
            let height = (track * view.page_size as f64 / view.matches.len() as f64).max(16.);
            let offset = (track - height) * view.offset as f64
                / (view.matches.len() - view.page_size) as f64;
            ui::rounded(
                cr,
                Rect::new(field.x + field.w + 6., top + 2. + offset, 3., height),
                ui::muted(),
            );
        }

        let hint = if view.matches.is_empty() && !jump {
            if view.clear_action().is_some() {
                "Ctrl+U  清空输入"
            } else {
                ""
            }
        } else {
            view.catalog.hint()
        };
        let cancel = "取消  Esc";
        let cancel_width = f64::from(
            ui::layout(cr, cancel, 13., field.w * 0.35, false)
                .pixel_size()
                .0,
        ) + 24.;
        ui::text(
            cr,
            hint,
            Rect::new(
                field.x + 4.,
                r.y + r.h - 50.,
                field.w - cancel_width - 20.,
                32.,
            ),
            12.,
            ui::muted(),
        );
        self.text_button(
            cr,
            Rect::new(
                field.x + field.w - cancel_width,
                r.y + r.h - 50.,
                cancel_width,
                32.,
            ),
            cancel,
            Action::Cancel,
            false,
        );
    }
}

fn command(
    id: Action,
    title: &'static str,
    keywords: &'static [&'static str],
    shortcut: Option<&'static str>,
) -> Command<Action> {
    Command {
        id,
        title,
        keywords,
        shortcut,
    }
}
pub(super) fn catalog(app: &App) -> Vec<Command<Action>> {
    let mut result = vec![
        command(
            Action::Open,
            "打开文件",
            &["open", "file", "打开"],
            Some("Ctrl+O"),
        ),
        command(
            Action::Close,
            "关闭窗口",
            &["close", "window", "关闭"],
            Some("Ctrl+W"),
        ),
        command(
            Action::Minimize,
            "最小化窗口",
            &["minimize", "最小化"],
            None,
        ),
        command(
            Action::Maximize,
            "最大化或还原窗口",
            &["maximize", "restore", "最大化", "还原"],
            None,
        ),
    ];
    match &app.document {
        Document::Notes(notes) => {
            result.extend([
                command(
                    Action::New,
                    if notes.managed {
                        "新建空白笔记"
                    } else {
                        "打开笔记本"
                    },
                    &["new", "blank", "note", "空白"],
                    Some("Ctrl+N"),
                ),
                command(Action::Save, "保存笔记", &["save", "保存"], Some("Ctrl+S")),
                command(
                    Action::SaveAs(false),
                    "导出或另存为",
                    &["save as", "export", "导出", "另存为"],
                    Some("Ctrl+Shift+S"),
                ),
                command(
                    Action::TogglePreview,
                    notes.preview.format.command(),
                    &["preview", "预览"],
                    Some("Ctrl+Shift+P"),
                ),
                command(
                    Action::FindReplace,
                    "查找替换",
                    &["replace", "find", "查找替换", "替换"],
                    Some("Ctrl+H"),
                ),
                command(
                    Action::Outline,
                    "跳转到文档结构",
                    &[
                        "outline", "heading", "symbol", "markdown", "大纲", "目录", "章节", "函数",
                        "符号",
                    ],
                    Some("Ctrl+Shift+O"),
                ),
                command(
                    Action::GoToLine,
                    "跳转到行或列",
                    &["go to line", "goto", "column", "行号", "列号", "定位"],
                    Some("Ctrl+G"),
                ),
            ]);
            result.push(command(
                Action::ToggleReading,
                "打开阅读模式",
                &["reader", "reading", "阅读", "沉浸"],
                Some("F8"),
            ));
            if app.markdown_source() {
                result.push(command(
                    Action::ToggleFormatBar,
                    "切换格式工具栏",
                    &["format", "toolbar", "格式", "markdown"],
                    Some("Ctrl+Shift+M"),
                ));
                if app.focus == super::Focus::Editor {
                    result.extend(super::writing::commands());
                }
            }
            if notes.find.enabled {
                result.extend([
                    command(
                        Action::FindCase,
                        "切换区分大小写",
                        &["match case", "大小写"],
                        Some("Alt+C"),
                    ),
                    command(
                        Action::FindWord,
                        "切换全词匹配",
                        &["whole word", "全词", "整词"],
                        Some("Alt+W"),
                    ),
                ]);
            }
            if notes.sync_scope().is_some() {
                result.push(command(
                    Action::SyncPreview,
                    "SSH 笔记同步预览",
                    &["ssh", "sync", "remote", "同步", "远程", "只读"],
                    None,
                ));
                result.push(command(
                    Action::SyncOffers,
                    "SSH 远程笔记导入预览",
                    &["ssh", "sync", "remote", "import", "导入", "远程", "只读"],
                    None,
                ));
            }
            if notes.managed {
                result.extend([
                    command(
                        Action::CopyBlockLink,
                        "复制当前块的稳定链接",
                        &["block", "anchor", "块", "锚点"],
                        None,
                    ),
                    command(
                        Action::Daily,
                        "打开今日日记",
                        &["daily", "today", "日记", "今天"],
                        Some("Ctrl+Shift+D"),
                    ),
                    command(
                        Action::Template,
                        "从模板新建笔记",
                        &["template", "模板"],
                        Some("Ctrl+Shift+T"),
                    ),
                    command(
                        Action::EvidenceTemplate(crate::notes::EvidenceTemplate::Research),
                        "从研究模板新建记录",
                        &["research", "template", "研究", "证据", "模板"],
                        None,
                    ),
                    command(
                        Action::EvidenceTemplate(crate::notes::EvidenceTemplate::Engineering),
                        "从工程验证模板新建记录",
                        &[
                            "engineering",
                            "verification",
                            "template",
                            "工程",
                            "验证",
                            "模板",
                        ],
                        None,
                    ),
                    command(
                        Action::QuickCapture,
                        "快速记录",
                        &["capture", "quick", "记录"],
                        Some("Ctrl+Shift+Q"),
                    ),
                    command(
                        Action::History,
                        "浏览版本历史",
                        &["history", "version", "历史", "恢复"],
                        Some("Ctrl+Shift+H"),
                    ),
                    command(
                        Action::RecordVoice,
                        "开始录制语音便签",
                        &["record", "voice", "microphone", "录音", "麦克风"],
                        Some("Ctrl+Shift+R"),
                    ),
                    command(
                        Action::Attach,
                        "插入附件",
                        &[
                            "attach",
                            "attachment",
                            "附件",
                            "图片",
                            "视频",
                            "语音",
                            "image",
                            "video",
                            "audio",
                        ],
                        Some("Ctrl+Shift+A"),
                    ),
                    command(
                        Action::CaptureVideo,
                        "插入 Video A–B 片段",
                        &["video", "citation", "片段"],
                        None,
                    ),
                    command(
                        Action::CapturePicture,
                        "插入 Picture 区域引用",
                        &["picture", "image", "citation", "图片", "区域"],
                        None,
                    ),
                    command(
                        Action::Search,
                        "搜索笔记本",
                        &["search", "find", "搜索"],
                        Some("Ctrl+F"),
                    ),
                    command(
                        Action::RefreshNotebook,
                        "刷新笔记本列表",
                        &["refresh", "reload", "刷新"],
                        Some("F5"),
                    ),
                    command(
                        Action::Trash,
                        "移至废纸篓",
                        &["trash", "delete", "废纸篓", "删除"],
                        None,
                    ),
                ]);
                if notes.has_backlinks_identity() {
                    result.push(command(
                        Action::Backlinks,
                        "查看反向链接",
                        &["backlinks", "反向", "链接"],
                        Some("Ctrl+Shift+B"),
                    ));
                }
            } else {
                result.extend([
                    command(
                        Action::Find,
                        "查找文档内容",
                        &["find", "search", "查找"],
                        Some("Ctrl+F"),
                    ),
                    command(
                        Action::ReloadExternal,
                        "重新载入外部文档",
                        &["reload", "refresh", "重新载入"],
                        Some("F5"),
                    ),
                    command(
                        Action::ToggleCodeView,
                        "切换等宽代码视图",
                        &["code", "monospace", "代码", "等宽"],
                        None,
                    ),
                ]);
            }
            if notes.has_followable_link() {
                result.push(command(
                    Action::FollowLink,
                    "打开光标处链接",
                    &["follow", "link", "attachment", "链接"],
                    Some("Ctrl+Enter"),
                ));
            }
        }
        Document::Media(view) => {
            if view.is_playable() {
                result.extend([
                    command(
                        Action::TogglePlayback,
                        view.playback_label(),
                        &["play", "pause", "resume", "播放", "暂停", "继续"],
                        Some("Space"),
                    ),
                    command(Action::MediaStop, "停止播放", &["stop", "停止"], Some("S")),
                    command(
                        Action::MediaSkip(false),
                        "快退 10 秒",
                        &["seek", "back", "快退"],
                        Some("Left"),
                    ),
                    command(
                        Action::MediaSkip(true),
                        "快进 10 秒",
                        &["seek", "forward", "快进"],
                        Some("Right"),
                    ),
                ]);
            } else {
                result.extend([
                    command(
                        Action::ZoomIn,
                        "放大图片",
                        &["zoom", "in", "放大"],
                        Some("+"),
                    ),
                    command(
                        Action::ZoomOut,
                        "缩小图片",
                        &["zoom", "out", "缩小"],
                        Some("-"),
                    ),
                    command(Action::Fit, "图片适应窗口", &["fit", "适应"], Some("0")),
                ]);
            }
        }
        Document::Image(viewer) => {
            if viewer.can_search_photos() {
                result.push(command(
                    Action::SearchPhotos,
                    "搜索图片",
                    &[
                        "find",
                        "search",
                        "photos",
                        "metadata",
                        "exif",
                        "搜索",
                        "元数据",
                    ],
                    Some("Ctrl+F"),
                ));
            }
            result.push(command(
                Action::Fullscreen,
                "切换全屏",
                &["fullscreen", "全屏"],
                Some("F11"),
            ));
            if !viewer.paths.is_empty() {
                result.push(command(
                    Action::Gallery,
                    "切换图片网格",
                    &["gallery", "grid", "网格"],
                    Some("G"),
                ));
                if !viewer.gallery.grid && viewer.paths.len() > 1 {
                    result.push(command(
                        Action::Filmstrip,
                        "切换底部胶片栏",
                        &["filmstrip", "胶片"],
                        Some("T"),
                    ));
                }
            }
            if viewer.paths.len() > 1 {
                result.extend([
                    command(
                        Action::Previous,
                        "上一张图片",
                        &["previous", "上一张"],
                        Some("←"),
                    ),
                    command(Action::Next, "下一张图片", &["next", "下一张"], Some("→")),
                    command(
                        Action::First,
                        "第一张图片",
                        &["first", "第一张"],
                        Some("Home"),
                    ),
                    command(
                        Action::Last,
                        "最后一张图片",
                        &["last", "最后一张"],
                        Some("End"),
                    ),
                ]);
            }
            if viewer.has_navigation_source() && !viewer.gallery.grid {
                if viewer.can_inspect_image() {
                    result.push(command(
                        Action::ImageMetadata,
                        "查看图片信息",
                        &[
                            "information",
                            "metadata",
                            "exif",
                            "gps",
                            "icc",
                            "拍摄时间",
                            "图片信息",
                        ],
                        Some("I"),
                    ));
                }
                result.extend([
                    command(Action::ZoomIn, "放大图片", &["zoom in", "放大"], Some("+")),
                    command(
                        Action::ZoomOut,
                        "缩小图片",
                        &["zoom out", "缩小"],
                        Some("-"),
                    ),
                    command(
                        Action::Actual,
                        "原始像素大小",
                        &["actual", "size", "原始"],
                        Some("1"),
                    ),
                    command(
                        Action::Fit,
                        "适应窗口",
                        &["fit", "window", "适应"],
                        Some("F"),
                    ),
                    command(
                        Action::Rotate,
                        "顺时针旋转图片",
                        &["rotate", "rotation", "旋转"],
                        Some("R"),
                    ),
                    command(
                        Action::Mirror(true),
                        "水平镜像图片",
                        &["mirror", "horizontal", "镜像"],
                        None,
                    ),
                    command(
                        Action::Mirror(false),
                        "垂直镜像图片",
                        &["mirror", "vertical", "镜像"],
                        None,
                    ),
                    command(Action::Crop, "切换裁剪模式", &["crop", "裁剪"], Some("C")),
                ]);
                if !viewer.can_request_fit() {
                    result.retain(|entry| entry.id != Action::Fit);
                }
                if !viewer.can_crop() {
                    result.retain(|entry| entry.id != Action::Crop);
                }
                if viewer.cropping() {
                    result.push(command(
                        Action::ExportCrop,
                        "导出裁剪结果",
                        &["export", "crop", "导出", "裁剪"],
                        Some("Enter"),
                    ));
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
    fn document_outline_uses_unsaved_source_and_preserves_utf8_offsets_and_logical_lines() {
        let mut editor = Editor::new("<h1>Saved</h1>".into());
        editor.select_all();
        editor.insert("<!-- ignored -->\r\n<p>prose</p>\r<h2>新 <b>标题</b></h2>\n<h3>Last</h3>");
        let revision = editor.revision;
        let source = editor.text.clone();
        let mut catalog = Catalog::document_outline(&editor, crate::preview::Format::Html).unwrap();
        assert_eq!(catalog.matches("新 h2 3"), [0]);
        let Catalog::Outline {
            source: snapshot,
            sections,
            truncated,
        } = &catalog
        else {
            unreachable!()
        };
        assert_eq!(snapshot.as_ref(), source);
        assert!(!truncated);
        assert_eq!(sections[0].detail, "H2 · 第 3 行");
        assert_eq!(sections[0].offset, source.find("<h2>").unwrap());
        assert_eq!(sections[1].detail, "H3 · 第 4 行");
        assert_eq!(editor.text, source);
        assert_eq!(editor.revision, revision);
        let digest = "a".repeat(32);
        let source = format!("# manifest\n{digest} *中文.wav\r\nwrong");
        let mut catalog = Catalog::document_outline(
            &Editor::new(source),
            crate::preview::Format::Checksums("MD5", 32),
        )
        .unwrap();
        assert_eq!(catalog.matches("格式错误 3"), [1]);
        let mut markdown = Catalog::document_outline(
            &Editor::new("# Markdown\n".into()),
            crate::preview::Format::Markdown,
        )
        .unwrap();
        assert_eq!(markdown.matches("h1 markdown"), [0]);
        assert!(
            Catalog::document_outline(
                &Editor::new("a".repeat(crate::preview::MAX_PREVIEW_BYTES + 1)),
                crate::preview::Format::Html
            )
            .is_err()
        );
    }

    #[test]
    fn shortcut_filters_select_the_matching_command_in_each_app() {
        for (notes, query, expected) in [
            (true, "key:Ctrl+S", Action::Save),
            (true, "key:Ctrl+H", Action::FindReplace),
            (true, "快捷键：Shift＋Ctrl＋Ｓ", Action::SaveAs(false)),
            (true, "key:none minimize", Action::Minimize),
            (false, "快捷键：有 全屏", Action::Fullscreen),
            (false, "key:F11", Action::Fullscreen),
        ] {
            let app = App::new(notes, Vec::new()).unwrap();
            let mut palette = Palette::new(&app, 1, Catalog::Commands(catalog(&app)));
            palette.query.insert(query);
            palette.refresh();
            let Catalog::Commands(commands) = &palette.catalog else {
                unreachable!()
            };
            assert_eq!(palette.matches.len(), 1);
            assert!(commands[palette.matches[0]].id == expected);
            palette.query.insert("+");
            palette.refresh();
            assert!(palette.action().is_none());
        }

        let mut outline = Catalog::outline(&Editor::new("# Key:Ctrl+S\n".into())).unwrap();
        assert_eq!(outline.matches("key:Ctrl+S"), [0]);
    }
}
