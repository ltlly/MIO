use super::*;
use gpui_kit::assets::IconName;

pub(super) const MAX_RENDER_PREVIEW_BYTES: usize = 128 * 1024;
const MAX_HTML_PARAGRAPH_BYTES: usize = 16 * 1024;
const MAX_HTML_CODE_BLOCK_BYTES: usize = 16 * 1024;
const MAX_HTML_TOTAL_TEXT_BYTES: usize = 128 * 1024;
const MAX_HTML_TITLE_BYTES: usize = 4 * 1024;
const MAX_HTML_HEADING_BYTES: usize = 2 * 1024;
const MAX_HTML_CELL_BYTES: usize = 1024;
const MAX_HTML_FORM_VALUE_BYTES: usize = 2 * 1024;
const PLAIN_TEXT_CODEC_CHAR_LIMIT: usize = 16_384;
const XML_CODEC_PREVIEW_BYTE_LIMIT: usize = 16 * 1024;

pub(super) struct CachedRenderedTable {
    headers: Vec<SharedString>,
    rows: Vec<Vec<SharedString>>,
}

pub(super) struct CachedRenderedLink {
    href: SharedString,
    display_text: SharedString,
}

pub(super) struct CachedRenderedForm {
    header: SharedString,
    inputs: Vec<SharedString>,
}

pub(super) struct CachedRenderedHtml {
    title: Option<SharedString>,
    meta_description: Option<SharedString>,
    headings: Vec<(u8, SharedString)>,
    paragraphs: Vec<SharedString>,
    tables_header: Option<SharedString>,
    tables: Vec<CachedRenderedTable>,
    code_header: Option<SharedString>,
    code_blocks: Vec<SharedString>,
    links_header: Option<SharedString>,
    links: Vec<CachedRenderedLink>,
    forms_header: Option<SharedString>,
    forms: Vec<CachedRenderedForm>,
    images_header: Option<SharedString>,
    images: Vec<SharedString>,
    assets_header: Option<SharedString>,
    assets: Vec<SharedString>,
    css_swatches: Vec<(SharedString, u32)>,
}

pub(super) enum CachedRenderedDisplay {
    Html(Box<CachedRenderedHtml>),
    Xml {
        header: SharedString,
        pretty: SharedString,
    },
    Json {
        header: SharedString,
        pretty: SharedString,
    },
    Image {
        header: SharedString,
        mime_line: SharedString,
        dims_line: SharedString,
        size_line: SharedString,
    },
    PlainText {
        header: SharedString,
        text: SharedString,
    },
    Binary {
        header: SharedString,
        hex_preview: SharedString,
    },
}

pub(super) struct CachedRenderedResponse {
    status_line: SharedString,
    status_code: Option<u16>,
    header_meta_label: SharedString,
    content_type_for_browser: SharedString,
    location: Option<(SharedString, SharedString)>,
    display: CachedRenderedDisplay,
    body_for_browser: std::sync::Arc<Vec<u8>>,
    inline_image: Option<(std::sync::Arc<gpui_kit::RenderImage>, u32, u32)>,
}

fn truncation_notice(shown_bytes: usize, total_bytes: usize) -> String {
    format!(
        "\n\n…（预览已截断：仅显示前 {shown_bytes} 字节，原始正文共 {total_bytes} 字节；请切换到 Raw/Pretty 视图或点击「在系统浏览器中预览响应」查看完整内容）"
    )
}

fn truncate_preview_text(text: String, max_bytes: usize, total_bytes: usize) -> SharedString {
    if text.len() <= max_bytes {
        return SharedString::from(text);
    }
    let cut = text.floor_char_boundary(max_bytes);
    let notice = truncation_notice(cut, total_bytes);
    let mut out = String::with_capacity(cut + notice.len());
    out.push_str(&text[..cut]);
    out.push_str(&notice);
    SharedString::from(out)
}

fn truncate_inline_snippet(text: String, max_bytes: usize) -> SharedString {
    if text.len() <= max_bytes {
        return SharedString::from(text);
    }
    let cut = text.floor_char_boundary(max_bytes);
    let mut out = String::with_capacity(cut + 64);
    out.push_str(&text[..cut]);
    out.push_str(&format!("…（已截断，共 {} 字节）", text.len()));
    SharedString::from(out)
}

fn cap_html_text_blocks(
    blocks: Vec<String>,
    per_block_max: usize,
    total_max: usize,
    total_body_bytes: usize,
) -> Vec<SharedString> {
    let mut out = Vec::with_capacity(blocks.len().min(64));
    let mut used = 0usize;
    let mut truncated = false;
    for block in blocks {
        if used >= total_max {
            truncated = true;
            break;
        }
        let remaining = total_max - used;
        let limit = per_block_max.min(remaining);
        if block.len() > limit {
            let cut = block.floor_char_boundary(limit);
            let mut snippet = String::with_capacity(cut + 64);
            snippet.push_str(&block[..cut]);
            snippet.push_str(&format!("…（已截断，此段共 {} 字节）", block.len()));
            used += cut;
            out.push(SharedString::from(snippet));
            truncated = true;
        } else {
            used += block.len();
            out.push(SharedString::from(block));
        }
    }
    if truncated {
        out.push(SharedString::from(
            truncation_notice(used, total_body_bytes).trim_start().to_owned(),
        ));
    }
    out
}

impl CachedRenderedDisplay {
    pub(super) fn from_summary(summary: editing::RenderedBodySummary, body_len: usize) -> Self {
        match summary {
            editing::RenderedBodySummary::Html(html_summary) => {
                let editing::RenderedHtmlSummary {
                    title,
                    meta_description,
                    headings,
                    paragraphs,
                    links,
                    forms,
                    scripts,
                    stylesheets,
                    images,
                    tables,
                    code_blocks,
                    inline_theme,
                } = *html_summary;
                let title = title.map(|t| truncate_inline_snippet(t, MAX_HTML_TITLE_BYTES));
                let meta_description = meta_description
                    .map(|d| truncate_inline_snippet(d, MAX_HTML_HEADING_BYTES));
                let headings = headings
                    .into_iter()
                    .map(|(lvl, heading)| {
                        let clipped = truncate_inline_snippet(heading, MAX_HTML_HEADING_BYTES);
                        (lvl, SharedString::from(format!("H{lvl} · {clipped}")))
                    })
                    .collect();
                let paragraphs = cap_html_text_blocks(
                    paragraphs,
                    MAX_HTML_PARAGRAPH_BYTES,
                    MAX_HTML_TOTAL_TEXT_BYTES,
                    body_len,
                );
                let tables_header = (!tables.is_empty())
                    .then(|| SharedString::from(format!("静态表格内容 ({})", tables.len())));
                let tables = tables
                    .into_iter()
                    .map(|table| CachedRenderedTable {
                        headers: table
                            .headers
                            .into_iter()
                            .map(|col| truncate_inline_snippet(col, MAX_HTML_CELL_BYTES))
                            .collect(),
                        rows: table
                            .rows
                            .into_iter()
                            .map(|row| {
                                row.into_iter()
                                    .map(|cell| truncate_inline_snippet(cell, MAX_HTML_CELL_BYTES))
                                    .collect()
                            })
                            .collect(),
                    })
                    .collect();
                let code_header = (!code_blocks.is_empty())
                    .then(|| SharedString::from(format!("代码块片段 ({})", code_blocks.len())));
                let code_blocks = cap_html_text_blocks(
                    code_blocks,
                    MAX_HTML_CODE_BLOCK_BYTES,
                    MAX_HTML_TOTAL_TEXT_BYTES,
                    body_len,
                );
                let links_header = (!links.is_empty())
                    .then(|| SharedString::from(format!("超链接列表 ({})", links.len())));
                let links = links
                    .into_iter()
                    .map(|link| {
                        let display_text = if link.text.is_empty() {
                            SharedString::from(link.href.clone())
                        } else {
                            SharedString::from(format!("{} — {}", link.text, link.href))
                        };
                        CachedRenderedLink {
                            href: SharedString::from(link.href),
                            display_text,
                        }
                    })
                    .collect();
                let forms_header = (!forms.is_empty())
                    .then(|| SharedString::from(format!("表单与输入控件 ({})", forms.len())));
                let forms = forms
                    .into_iter()
                    .map(|form| CachedRenderedForm {
                        header: SharedString::from(format!("{} {}", form.method, form.action)),
                        inputs: form
                            .inputs
                            .into_iter()
                            .map(|inp| {
                                let val =
                                    truncate_inline_snippet(inp.value, MAX_HTML_FORM_VALUE_BYTES);
                                SharedString::from(format!(
                                    "[{}] name=\"{}\" value=\"{}\"",
                                    inp.input_type, inp.name, val
                                ))
                            })
                            .collect(),
                    })
                    .collect();
                let images_header = (!images.is_empty())
                    .then(|| SharedString::from(format!("静态图片引用 ({})", images.len())));
                let images = images
                    .into_iter()
                    .map(|image_ref| {
                        if image_ref.alt.is_empty() {
                            SharedString::from(image_ref.src)
                        } else {
                            SharedString::from(format!("{} [alt: {}]", image_ref.src, image_ref.alt))
                        }
                    })
                    .collect();
                let assets_header = (!scripts.is_empty() || !stylesheets.is_empty()).then(|| {
                    SharedString::from(format!(
                        "外部脚本与样式引用 ({} JS · {} CSS)",
                        scripts.len(),
                        stylesheets.len()
                    ))
                });
                let mut assets = Vec::with_capacity(scripts.len() + stylesheets.len());
                for src in scripts {
                    assets.push(SharedString::from(format!("[JS] {src}")));
                }
                for href in stylesheets {
                    assets.push(SharedString::from(format!("[CSS] {href}")));
                }
                let mut css_swatches = Vec::new();
                for (label, maybe_hex) in [
                    ("背景", inline_theme.background_hex),
                    ("正文", inline_theme.text_hex),
                    ("强调", inline_theme.accent_hex),
                ] {
                    if let Some(hex_val) = maybe_hex {
                        css_swatches.push((
                            SharedString::from(format!("{label}: #{hex_val:06x}")),
                            hex_val,
                        ));
                    }
                }
                Self::Html(Box::new(CachedRenderedHtml {
                    title,
                    meta_description,
                    headings,
                    paragraphs,
                    tables_header,
                    tables,
                    code_header,
                    code_blocks,
                    links_header,
                    links,
                    forms_header,
                    forms,
                    images_header,
                    images,
                    assets_header,
                    assets,
                    css_swatches,
                }))
            }
            editing::RenderedBodySummary::Xml {
                root_tag,
                node_count,
                pretty,
                byte_len,
            } => {
                let root_label = root_tag.as_deref().unwrap_or("root");
                let header = SharedString::from(format!(
                    "XML 结构化响应卡片 (<{root_label}> · {node_count} 节点 · {byte_len} 字节)"
                ));
                let pretty = if pretty.len() > MAX_RENDER_PREVIEW_BYTES {
                    truncate_preview_text(pretty, MAX_RENDER_PREVIEW_BYTES, byte_len)
                } else if byte_len > pretty.len() && pretty.len() >= XML_CODEC_PREVIEW_BYTE_LIMIT {
                    let shown = pretty.len();
                    let notice = truncation_notice(shown, byte_len);
                    let mut out = String::with_capacity(shown + notice.len());
                    out.push_str(&pretty);
                    out.push_str(&notice);
                    SharedString::from(out)
                } else {
                    SharedString::from(pretty)
                };
                Self::Xml { header, pretty }
            }
            editing::RenderedBodySummary::Json { pretty, byte_len } => {
                let header = SharedString::from(format!("JSON 结构化响应卡片 ({byte_len} 字节)"));
                let pretty = truncate_preview_text(pretty, MAX_RENDER_PREVIEW_BYTES, byte_len);
                Self::Json { header, pretty }
            }
            editing::RenderedBodySummary::Image {
                format_name,
                mime_type,
                width,
                height,
                byte_len,
            } => {
                let dims = match (width, height) {
                    (Some(w), Some(h)) => format!("{w} × {h} px"),
                    _ => "尺寸未声明".into(),
                };
                Self::Image {
                    header: SharedString::from(format!("图像离线静态预览 · {format_name}")),
                    mime_line: SharedString::from(format!("MIME 类型：{mime_type}")),
                    dims_line: SharedString::from(format!("图像尺寸：{dims}")),
                    size_line: SharedString::from(format!("载荷大小：{byte_len} 字节")),
                }
            }
            editing::RenderedBodySummary::PlainText { text, byte_len } => {
                let header = SharedString::from(format!("纯文本响应预览 ({byte_len} 字节)"));
                let text = if text.len() > MAX_RENDER_PREVIEW_BYTES {
                    truncate_preview_text(text, MAX_RENDER_PREVIEW_BYTES, byte_len)
                } else if byte_len > text.len()
                    && text.chars().count() >= PLAIN_TEXT_CODEC_CHAR_LIMIT
                {
                    let shown = text.len();
                    let notice = truncation_notice(shown, byte_len);
                    let mut out = String::with_capacity(shown + notice.len());
                    out.push_str(&text);
                    out.push_str(&notice);
                    SharedString::from(out)
                } else {
                    SharedString::from(text)
                };
                Self::PlainText { header, text }
            }
            editing::RenderedBodySummary::Binary {
                byte_len,
                hex_preview,
            } => Self::Binary {
                header: SharedString::from(format!(
                    "二进制响应载荷 ({byte_len} 字节，可通过右键菜单保存响应体到文件)"
                )),
                hex_preview: SharedString::from(hex_preview),
            },
        }
    }
}

impl CachedRenderedResponse {
    #[allow(clippy::too_many_arguments)]
    fn from_parts(
        status_line: String,
        status_code: Option<u16>,
        content_type: Option<String>,
        location: Option<String>,
        body: Vec<u8>,
        body_len: usize,
        summary: editing::RenderedBodySummary,
        inline_image: Option<(std::sync::Arc<gpui_kit::RenderImage>, u32, u32)>,
    ) -> Self {
        let ct_label = content_type.as_deref().unwrap_or("未声明 Content-Type");
        let header_meta_label = SharedString::from(format!("{ct_label} · {body_len} 字节"));
        let content_type_for_browser =
            SharedString::from(content_type.unwrap_or_else(|| "text/html; charset=utf-8".into()));
        let location = location.map(|loc| {
            let tooltip = SharedString::from(format!("复制 Location 标头：{loc}"));
            (SharedString::from(loc), tooltip)
        });
        let display = CachedRenderedDisplay::from_summary(summary, body_len);
        let body_for_browser = std::sync::Arc::new(body);
        Self {
            status_line: SharedString::from(status_line),
            status_code,
            header_meta_label,
            content_type_for_browser,
            location,
            display,
            body_for_browser,
            inline_image,
        }
    }

    #[cfg(test)]
    pub(super) fn from_raw_without_image(raw: &[u8]) -> Self {
        let parsed = editing::parse_rendered_http_response(raw);
        Self::from_parts(
            parsed.status_line,
            parsed.status_code,
            parsed.content_type,
            parsed.location,
            parsed.body,
            parsed.body_len,
            parsed.summary,
            None,
        )
    }

    #[cfg(test)]
    pub(super) fn preview_text(&self) -> Option<&str> {
        match &self.display {
            CachedRenderedDisplay::Xml { pretty, .. }
            | CachedRenderedDisplay::Json { pretty, .. } => Some(pretty.as_ref()),
            CachedRenderedDisplay::PlainText { text, .. } => Some(text.as_ref()),
            CachedRenderedDisplay::Binary { hex_preview, .. } => Some(hex_preview.as_ref()),
            CachedRenderedDisplay::Html(_) | CachedRenderedDisplay::Image { .. } => None,
        }
    }

    #[cfg(test)]
    pub(super) fn html_paragraphs(&self) -> Option<&[SharedString]> {
        match &self.display {
            CachedRenderedDisplay::Html(html) => Some(&html.paragraphs),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(super) fn body_for_browser(&self) -> &[u8] {
        self.body_for_browser.as_slice()
    }
}

fn decode_static_inline_image(
    body: &[u8],
    format_name: &str,
    width: Option<u32>,
    height: Option<u32>,
    cx: &App,
) -> Option<(std::sync::Arc<gpui_kit::RenderImage>, u32, u32)> {
    if format_name == "SVG" {
        if body.len() > 512 * 1024 {
            return None;
        }
        let img = cx.svg_renderer().render_single_frame(body, 1.0).ok()?;
        let w = width.unwrap_or(320).clamp(32, 4096);
        let h = height.unwrap_or(180).clamp(32, 4096);
        return Some((img, w, h));
    }
    if body.len() > 4 * 1024 * 1024 {
        return None;
    }
    if let (Some(w), Some(h)) = (width, height)
        && (w == 0 || h == 0 || w > 4096 || h > 4096)
    {
        return None;
    }
    let decoded = image::load_from_memory(body).ok()?;
    let w = decoded.width();
    let h = decoded.height();
    if w == 0 || h == 0 || w > 4096 || h > 4096 {
        return None;
    }
    let mut rgba = decoded.into_rgba8();
    for pixel in rgba.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    Some((
        std::sync::Arc::new(gpui_kit::RenderImage::new(vec![image::Frame::new(rgba)])),
        w,
        h,
    ))
}

fn fit_preview_box(w: u32, h: u32, max_w: f32, max_h: f32) -> (f32, f32) {
    let wf = w.max(1) as f32;
    let hf = h.max(1) as f32;
    let scale = (max_w / wf).min(max_h / hf).min(1.0);
    ((wf * scale).max(16.0), (hf * scale).max(16.0))
}

impl Workbench {
    pub(in crate::workbench) fn render_response_editor_body(
        &self,
        slot: EditorSlot,
        response: &MessageEditor,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if response.render_active {
            return self.render_response_visual_card(slot.id(), response, cx);
        }
        editing::message_editor(response)
            .readonly(true)
            .size_full()
            .context_menu(self.request_context_menu(response.state(), true))
            .aria_label("响应消息编辑器")
            .into_any_element()
    }

    #[inline(never)]
    pub(in crate::workbench) fn render_response_visual_card(
        &self,
        id: &'static str,
        response: &MessageEditor,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let rev_key = crate::workbench::inspector::message_editor_rev_key(response, cx);
        let cached = self
            .editor_ui_caches
            .rendered_response_cache
            .borrow()
            .iter()
            .find(|(k, _)| *k == rev_key)
            .map(|(_, val)| val.clone());
        let entry = if let Some(hit) = cached {
            hit
        } else {
            let raw = response.bytes_lossless(cx);
            let computed = if raw.is_empty() {
                None
            } else {
                let parsed = editing::parse_rendered_http_response(&raw);
                let inline_image = match &parsed.summary {
                    editing::RenderedBodySummary::Image {
                        format_name,
                        width,
                        height,
                        ..
                    } => decode_static_inline_image(&parsed.body, format_name, *width, *height, cx),
                    _ => None,
                };
                Some(std::rc::Rc::new(CachedRenderedResponse::from_parts(
                    parsed.status_line,
                    parsed.status_code,
                    parsed.content_type,
                    parsed.location,
                    parsed.body,
                    parsed.body_len,
                    parsed.summary,
                    inline_image,
                )))
            };
            {
                let mut entries = self.editor_ui_caches.rendered_response_cache.borrow_mut();
                if let Some(pos) = entries.iter().position(|(k, _)| *k == rev_key) {
                    entries.remove(pos);
                } else if entries.len() >= 4 {
                    entries.remove(0);
                }
                entries.push((rev_key, computed.clone()));
            }
            computed
        };
        let Some(parsed) = entry else {
            return div()
                .id(SharedString::from(format!("{id}-render-card")))
                .test_support()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(theme::surface())
                .text_color(theme::muted_foreground())
                .child("暂无响应内容可供渲染预览")
                .into_any_element();
        };
        let dark = theme::is_dark();
        let card_bg = rgb(if dark { 0x25282e } else { 0xf8f9fb });
        let badge_color = parsed
            .status_code
            .map(|code| editing::status_code_color(code, dark, false))
            .unwrap_or_else(theme::foreground);
        let body_for_browser = std::sync::Arc::clone(&parsed.body_for_browser);
        let ct_for_browser = parsed.content_type_for_browser.clone();

        let mut header_bar = div()
            .w_full()
            .p(px(10.))
            .rounded(px(6.))
            .border_1()
            .border_color(theme::border())
            .bg(card_bg)
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.))
            .child(
                div()
                    .font_family(theme::mono_font_family())
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(badge_color)
                    .child(parsed.status_line.clone()),
            )
            .child(
                div()
                    .px(px(6.))
                    .py(px(1.))
                    .rounded(px(4.))
                    .bg(theme::toolbar_surface())
                    .text_size(theme::scaled_px(11.5))
                    .text_color(theme::muted_foreground())
                    .child(parsed.header_meta_label.clone()),
            )
            .child(div().flex_1())
            .child(
                button(
                    SharedString::from(format!("{id}-render-open-browser")),
                    "在系统浏览器中预览响应",
                )
                .icon(IconName::ExternalLink)
                .tooltip("将当前响应正文写入本地工作区预览文件并在系统默认浏览器中打开")
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.open_rendered_response_in_browser(
                        &body_for_browser,
                        ct_for_browser.as_ref(),
                        cx,
                    );
                })),
            );

        if let Some((loc, tooltip)) = &parsed.location {
            let loc_copy = loc.clone();
            header_bar = header_bar.child(
                button(
                    SharedString::from(format!("{id}-render-copy-location")),
                    "复制重定向链接",
                )
                .icon(IconName::Link)
                .tooltip(tooltip.clone())
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(
                        loc_copy.to_string(),
                    ));
                    this.status = "已复制重定向 Location 链接到剪贴板。".into();
                    cx.notify();
                })),
            );
        }

        let mut content = div()
            .id(SharedString::from(format!("{id}-render-card")))
            .test_support()
            .size_full()
            .overflow_y_scroll()
            .p(px(12.))
            .flex()
            .flex_col()
            .gap(px(10.))
            .bg(theme::surface())
            .child(header_bar);

        match &parsed.display {
            CachedRenderedDisplay::Html(html_summary) => {
                let CachedRenderedHtml {
                    title,
                    meta_description,
                    headings,
                    paragraphs,
                    tables_header,
                    tables,
                    code_header,
                    code_blocks,
                    links_header,
                    links,
                    forms_header,
                    forms,
                    images_header,
                    images,
                    assets_header,
                    assets,
                    css_swatches,
                } = html_summary.as_ref();
                if title.is_some() || meta_description.is_some() {
                    content = content.child(
                        div()
                            .p(px(10.))
                            .rounded(px(6.))
                            .border_1()
                            .border_color(theme::border())
                            .bg(card_bg)
                            .flex()
                            .flex_col()
                            .gap(px(4.))
                            .when_some(title.clone(), |box_el, page_title| {
                                box_el
                                    .child(
                                        div()
                                            .text_size(theme::scaled_px(11.))
                                            .text_color(theme::muted_foreground())
                                            .child("页面标题 (<title>)"),
                                    )
                                    .child(
                                        div()
                                            .text_size(theme::scaled_px(14.5))
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .child(page_title),
                                    )
                            })
                            .when_some(meta_description.clone(), |box_el, desc| {
                                box_el.child(
                                    div()
                                        .text_size(theme::scaled_px(11.5))
                                        .text_color(theme::muted_foreground())
                                        .child(desc),
                                )
                            }),
                    );
                }
                if !css_swatches.is_empty() {
                    let mut swatches = div()
                        .id(SharedString::from(format!("{id}-render-css-theme")))
                        .test_support()
                        .p(px(10.))
                        .rounded(px(6.))
                        .border_1()
                        .border_color(theme::border())
                        .bg(card_bg)
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            div()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .child("静态 CSS 配色提取"),
                        );
                    for (swatch_label, hex_val) in css_swatches {
                        swatches = swatches.child(
                            div()
                                .px(px(6.))
                                .py(px(2.))
                                .rounded(px(4.))
                                .border_1()
                                .border_color(theme::border())
                                .flex()
                                .items_center()
                                .gap(px(5.))
                                .child(
                                    div()
                                        .w(px(12.))
                                        .h(px(12.))
                                        .rounded(px(2.))
                                        .border_1()
                                        .border_color(theme::border())
                                        .bg(rgb(*hex_val)),
                                )
                                .child(
                                    div()
                                        .font_family(theme::mono_font_family())
                                        .text_size(theme::scaled_px(11.))
                                        .child(swatch_label.clone()),
                                ),
                        );
                    }
                    content = content.child(swatches);
                }
                if !headings.is_empty() || !paragraphs.is_empty() {
                    let mut body_box = div()
                        .p(px(10.))
                        .rounded(px(6.))
                        .border_1()
                        .border_color(theme::border())
                        .bg(card_bg)
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .child(
                            div()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .child("可见页面文本摘要"),
                        );
                    for (lvl, heading) in headings {
                        body_box = body_box.child(
                            div()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_size(theme::scaled_px((16.0 - f32::from(*lvl)).max(12.0)))
                                .child(heading.clone()),
                        );
                    }
                    for para in paragraphs {
                        body_box = body_box.child(div().child(para.clone()));
                    }
                    content = content.child(body_box);
                }
                if let Some(header) = tables_header {
                    let mut tables_box = div()
                        .id(SharedString::from(format!("{id}-render-tables")))
                        .test_support()
                        .p(px(10.))
                        .rounded(px(6.))
                        .border_1()
                        .border_color(theme::border())
                        .bg(card_bg)
                        .flex()
                        .flex_col()
                        .gap(px(8.))
                        .child(
                            div()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .child(header.clone()),
                        );
                    for table in tables {
                        let mut grid = div()
                            .rounded(px(4.))
                            .border_1()
                            .border_color(theme::border())
                            .bg(theme::surface())
                            .overflow_hidden()
                            .flex()
                            .flex_col();
                        if !table.headers.is_empty() {
                            let mut hdr_row = div()
                                .w_full()
                                .px(px(8.))
                                .py(px(4.))
                                .bg(theme::toolbar_surface())
                                .border_b_1()
                                .border_color(theme::border())
                                .flex()
                                .gap(px(8.));
                            for col in &table.headers {
                                hdr_row = hdr_row.child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .text_size(theme::scaled_px(11.5))
                                        .child(col.clone()),
                                );
                            }
                            grid = grid.child(hdr_row);
                        }
                        for (r_idx, row) in table.rows.iter().enumerate() {
                            let mut row_el = div()
                                .w_full()
                                .px(px(8.))
                                .py(px(3.))
                                .when(r_idx % 2 == 1, |r| r.bg(card_bg))
                                .flex()
                                .gap(px(8.));
                            for cell in row {
                                row_el = row_el.child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(theme::scaled_px(11.5))
                                        .child(cell.clone()),
                                );
                            }
                            grid = grid.child(row_el);
                        }
                        tables_box = tables_box.child(grid);
                    }
                    content = content.child(tables_box);
                }
                if let Some(header) = code_header {
                    let mut code_box = div()
                        .id(SharedString::from(format!("{id}-render-code")))
                        .test_support()
                        .p(px(10.))
                        .rounded(px(6.))
                        .border_1()
                        .border_color(theme::border())
                        .bg(card_bg)
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .child(
                            div()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .child(header.clone()),
                        );
                    for block in code_blocks {
                        code_box = code_box.child(
                            div()
                                .p(px(8.))
                                .rounded(px(4.))
                                .border_1()
                                .border_color(theme::border())
                                .bg(theme::surface())
                                .font_family(theme::mono_font_family())
                                .text_size(theme::scaled_px(11.5))
                                .child(block.clone()),
                        );
                    }
                    content = content.child(code_box);
                }
                if let Some(header) = links_header {
                    let mut links_box = div()
                        .p(px(10.))
                        .rounded(px(6.))
                        .border_1()
                        .border_color(theme::border())
                        .bg(card_bg)
                        .flex()
                        .flex_col()
                        .gap(px(5.))
                        .child(
                            div()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .child(header.clone()),
                        );
                    for (idx, link) in links.iter().enumerate() {
                        let href_copy = link.href.clone();
                        links_box = links_box.child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .font_family(theme::mono_font_family())
                                        .text_size(theme::scaled_px(11.5))
                                        .child(link.display_text.clone()),
                                )
                                .child(
                                    button(
                                        (SharedString::from(format!("{id}-copy-href")), idx),
                                        "复制链接",
                                    )
                                    .icon(IconName::Copy)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.write_to_clipboard(
                                            gpui_kit::ClipboardItem::new_string(
                                                href_copy.to_string(),
                                            ),
                                        );
                                        this.status = "已复制超链接地址到剪贴板。".into();
                                        cx.notify();
                                    })),
                                ),
                        );
                    }
                    content = content.child(links_box);
                }
                if let Some(header) = forms_header {
                    let mut forms_box = div()
                        .p(px(10.))
                        .rounded(px(6.))
                        .border_1()
                        .border_color(theme::border())
                        .bg(card_bg)
                        .flex()
                        .flex_col()
                        .gap(px(8.))
                        .child(
                            div()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .child(header.clone()),
                        );
                    for form in forms {
                        let mut form_card = div()
                            .p(px(8.))
                            .rounded(px(4.))
                            .border_1()
                            .border_color(theme::border())
                            .bg(theme::surface())
                            .flex()
                            .flex_col()
                            .gap(px(4.))
                            .child(
                                div()
                                    .font_family(theme::mono_font_family())
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .child(form.header.clone()),
                            );
                        for inp in &form.inputs {
                            form_card = form_card.child(
                                div()
                                    .font_family(theme::mono_font_family())
                                    .text_size(theme::scaled_px(11.5))
                                    .text_color(theme::muted_foreground())
                                    .child(inp.clone()),
                            );
                        }
                        forms_box = forms_box.child(form_card);
                    }
                    content = content.child(forms_box);
                }
                if let Some(header) = images_header {
                    let mut imgs_box = div()
                        .p(px(10.))
                        .rounded(px(6.))
                        .border_1()
                        .border_color(theme::border())
                        .bg(card_bg)
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .child(
                            div()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .child(header.clone()),
                        );
                    for line in images {
                        imgs_box = imgs_box.child(
                            div()
                                .font_family(theme::mono_font_family())
                                .text_size(theme::scaled_px(11.5))
                                .child(line.clone()),
                        );
                    }
                    content = content.child(imgs_box);
                }
                if let Some(header) = assets_header {
                    let mut assets_box = div()
                        .p(px(10.))
                        .rounded(px(6.))
                        .border_1()
                        .border_color(theme::border())
                        .bg(card_bg)
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .child(
                            div()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .child(header.clone()),
                        );
                    for line in assets {
                        assets_box = assets_box.child(
                            div()
                                .font_family(theme::mono_font_family())
                                .text_size(theme::scaled_px(11.5))
                                .child(line.clone()),
                        );
                    }
                    content = content.child(assets_box);
                }
            }
            CachedRenderedDisplay::Xml { header, pretty } => {
                content = content.child(
                    div()
                        .id(SharedString::from(format!("{id}-render-xml")))
                        .test_support()
                        .p(px(10.))
                        .rounded(px(6.))
                        .border_1()
                        .border_color(theme::border())
                        .bg(card_bg)
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .child(
                            div()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .child(header.clone()),
                        )
                        .child(
                            div()
                                .font_family(theme::mono_font_family())
                                .text_size(theme::scaled_px(12.))
                                .child(pretty.clone()),
                        ),
                );
            }
            CachedRenderedDisplay::Json { header, pretty } => {
                content = content.child(
                    div()
                        .p(px(10.))
                        .rounded(px(6.))
                        .border_1()
                        .border_color(theme::border())
                        .bg(card_bg)
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .child(
                            div()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .child(header.clone()),
                        )
                        .child(
                            div()
                                .font_family(theme::mono_font_family())
                                .text_size(theme::scaled_px(12.))
                                .child(pretty.clone()),
                        ),
                );
            }
            CachedRenderedDisplay::Image {
                header,
                mime_line,
                dims_line,
                size_line,
            } => {
                content = content.child(
                    div()
                        .p(px(12.))
                        .rounded(px(6.))
                        .border_1()
                        .border_color(theme::border())
                        .bg(card_bg)
                        .flex()
                        .flex_col()
                        .gap(px(8.))
                        .child(
                            div()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .child(header.clone()),
                        )
                        .when_some(parsed.inline_image.clone(), |card, (img_handle, iw, ih)| {
                            let (disp_w, disp_h) = fit_preview_box(iw, ih, 420.0, 280.0);
                            card.child(
                                div()
                                    .id(SharedString::from(format!("{id}-render-image-preview")))
                                    .test_support()
                                    .p(px(8.))
                                    .rounded(px(4.))
                                    .border_1()
                                    .border_color(theme::border())
                                    .bg(theme::surface())
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(gpui_kit::img(img_handle).w(px(disp_w)).h(px(disp_h))),
                            )
                        })
                        .child(div().child(mime_line.clone()))
                        .child(div().child(dims_line.clone()))
                        .child(div().child(size_line.clone())),
                );
            }
            CachedRenderedDisplay::PlainText { header, text } => {
                content = content.child(
                    div()
                        .p(px(10.))
                        .rounded(px(6.))
                        .border_1()
                        .border_color(theme::border())
                        .bg(card_bg)
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .child(
                            div()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .child(header.clone()),
                        )
                        .child(
                            div()
                                .font_family(theme::mono_font_family())
                                .text_size(theme::scaled_px(12.))
                                .child(text.clone()),
                        ),
                );
            }
            CachedRenderedDisplay::Binary {
                header,
                hex_preview,
            } => {
                content = content.child(
                    div()
                        .p(px(10.))
                        .rounded(px(6.))
                        .border_1()
                        .border_color(theme::border())
                        .bg(card_bg)
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .child(
                            div()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .child(header.clone()),
                        )
                        .child(
                            div()
                                .font_family(theme::mono_font_family())
                                .text_size(theme::scaled_px(11.5))
                                .child(hex_preview.clone()),
                        ),
                );
            }
        }
        content.into_any_element()
    }

    pub(super) fn open_rendered_response_in_browser(
        &mut self,
        body_bytes: &[u8],
        content_type: &str,
        cx: &mut Context<Self>,
    ) {
        let lower_ct = content_type.to_ascii_lowercase();
        let ext = if lower_ct.contains("json") {
            "json"
        } else if lower_ct.contains("svg") {
            "svg"
        } else if lower_ct.contains("png") {
            "png"
        } else if lower_ct.contains("jpeg") || lower_ct.contains("jpg") {
            "jpg"
        } else if lower_ct.contains("gif") {
            "gif"
        } else if lower_ct.contains("webp") {
            "webp"
        } else if lower_ct.contains("plain") {
            "txt"
        } else {
            "html"
        };
        let preview_dir = self
            .project_path
            .as_ref()
            .and_then(|p| p.parent().map(PathBuf::from))
            .or_else(|| {
                mio_core::default_user_preferences_path()
                    .ok()
                    .and_then(|p| p.parent().map(|dir| dir.join("render-previews")))
            })
            .unwrap_or_else(|| PathBuf::from(".local/render-previews"));
        let project = self.project;
        let ext = ext.to_owned();
        let body = body_bytes.to_vec();
        cx.spawn(async move |this, cx| {
            let write_result = cx
                .background_executor()
                .spawn(async move {
                    mio_core::ui_files::write_response_preview_file(&preview_dir, &ext, &body)
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.project != project {
                    return;
                }
                match write_result {
                    Ok(abs_path) => {
                        let path_display = abs_path.to_string_lossy().replace('\\', "/");
                        let file_url = if path_display.starts_with('/') {
                            format!("file://{path_display}")
                        } else {
                            format!("file:///{path_display}")
                        };
                        cx.open_url(&file_url);
                        view.error = None;
                        view.status =
                            format!("已在系统浏览器中打开响应预览：{}", abs_path.display());
                        cx.notify();
                    }
                    Err(error) => {
                        view.fail(format!("写入响应预览文件失败：{error}"), cx);
                    }
                }
            });
        })
        .detach();
    }

}
