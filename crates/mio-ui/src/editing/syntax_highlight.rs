use std::{ops::Range, rc::Rc};

use gpui_kit::base::input::{
    EditorState, FoldRange, HighlightStyleResolver, InputEdit, InputHighlighter,
    InputHighlighterFactory, Rope,
};
use gpui_kit::{Context, FontWeight, HighlightStyle, Hsla, SharedString, Window, hsla, rgb};

pub(crate) const MAX_HIGHLIGHT_BYTES: usize = 4 * 1024 * 1024;
const LAZY_HIGHLIGHT_WINDOW_BYTES: usize = 256 * 1024;
const LAZY_CACHE_MIN_WINDOW_BYTES: usize = 64 * 1024;
const LAZY_LOOKBACK_BYTES: usize = 2048;
const TAIL_CACHE_CAPACITY: usize = 4;
const EAGER_JSON_CHECKPOINT_STRIDE: usize = 64 * 1024;
const JSON_CHECKPOINT_STRIDE: usize = 256 * 1024;
const PAYLOAD_MARKER_B0: u8 = 0xC2;
const PAYLOAD_MARKER_B1: u8 = 0xA7;
const PAYLOAD_MARKER_LEN: usize = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TokenKind {
    Method,
    Uri,
    QueryPunct,
    QueryValue,
    HttpVersion,
    Status2xx,
    Status3xx,
    Status4xx,
    Status5xx,
    HeaderName,
    HeaderSep,
    HeaderValue,
    SensitiveHeaderValue,
    JsonKey,
    JsonString,
    JsonNumber,
    JsonKeyword,
    XmlBracket,
    XmlTag,
    XmlAttrName,
    XmlString,
    PayloadMarker,
    NonPrintableBadge,
}

impl TokenKind {
    pub(crate) fn style(self, dark: bool) -> HighlightStyle {
        let color_style = |light: u32, dark_hex: u32, weight: Option<FontWeight>| HighlightStyle {
            color: Some(rgb(if dark { dark_hex } else { light }).into()),
            font_weight: weight,
            ..Default::default()
        };
        match self {
            Self::Method => color_style(0x141414, 0xff7b72, None),
            Self::Uri => color_style(0x141414, 0xd1e8f9, None),
            Self::QueryPunct | Self::HeaderSep => color_style(0x202020, 0xd1e8f9, None),
            Self::XmlAttrName => color_style(0x0000c0, 0xbbcdff, None),
            Self::QueryValue | Self::SensitiveHeaderValue => color_style(0xa31616, 0xa5c35b, None),
            Self::XmlString => color_style(0xa01010, 0xa5c35b, None),
            Self::HttpVersion => color_style(0x141414, 0xd1e8f9, None),
            Self::Status2xx => color_style(0x141414, 0x56d364, None),
            Self::Status3xx => color_style(0x141414, 0x58a6ff, None),
            Self::Status4xx => color_style(0x141414, 0xf0883e, None),
            Self::Status5xx => color_style(0x141414, 0xff7b72, None),
            Self::HeaderName => color_style(0x030075, 0xd1e8f9, None),
            Self::HeaderValue => color_style(0x202020, 0xbababa, None),
            Self::JsonKey => color_style(0x030075, 0xe9c063, None),
            Self::JsonString => color_style(0x008000, 0x93c763, None),
            Self::JsonNumber => color_style(0x0000ff, 0x79c1f4, None),
            Self::JsonKeyword => color_style(0x030075, 0xff9e57, Some(FontWeight::MEDIUM)),
            Self::XmlBracket => color_style(0x800000, 0xcecece, None),
            Self::XmlTag => color_style(0x800000, 0xe9c063, None),
            Self::PayloadMarker => {
                let fg: Hsla = rgb(0xdb612f).into();
                let bg = hsla(fg.h, fg.s, fg.l, if dark { 0.24 } else { 0.16 });
                HighlightStyle {
                    color: Some(fg),
                    background_color: Some(bg),
                    font_weight: Some(FontWeight::BOLD),
                    ..Default::default()
                }
            }
            Self::NonPrintableBadge => HighlightStyle {
                color: Some(rgb(if dark { 0xd4d4d4 } else { 0x2b2b2b }).into()),
                background_color: Some(rgb(if dark { 0x3c3f41 } else { 0xe1e0e0 }).into()),
                ..Default::default()
            },
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum BodyKind {
    #[default]
    None,
    Json,
    Plain,
    Other,
}

struct CachedTailWindow {
    win_start: usize,
    win_end: usize,
    tokens: Vec<(Range<usize>, TokenKind)>,
}

#[derive(Default)]
pub(crate) struct HttpSyntaxHighlighter {
    tokens: Vec<(Range<usize>, TokenKind)>,
    extra_wrap_boundaries: Rc<[usize]>,
    badge_ranges: Rc<[Range<usize>]>,
    payload_marker_spans: Rc<[Range<usize>]>,
    has_any_payload_marker: bool,
    text_len: usize,
    eager_end: usize,
    body_offset: usize,
    content_type: String,
    body_kind: BodyKind,
    plain_body_safe_offset: usize,
    rope: Option<Rope>,
    eager_json_checkpoints: Vec<(usize, super::syntax_highlight_body::JsonLexState)>,
    json_checkpoints: std::cell::RefCell<Vec<(usize, super::syntax_highlight_body::JsonLexState)>>,
    tail_cache: std::cell::RefCell<Vec<CachedTailWindow>>,
    #[cfg(test)]
    tail_cache_hits: std::cell::Cell<usize>,
    #[cfg(test)]
    tail_cache_misses: std::cell::Cell<usize>,
    #[cfg(test)]
    full_parses: usize,
    #[cfg(test)]
    incremental_updates: usize,
}

pub(crate) fn http_highlighter_factory() -> InputHighlighterFactory {
    Rc::new(|language| {
        (language.eq_ignore_ascii_case("http"))
            .then(|| Box::new(HttpSyntaxHighlighter::default()) as Box<dyn InputHighlighter>)
    })
}

pub(crate) fn http_highlighter_factory_with_badges(
    badge_ranges: Vec<Range<usize>>,
) -> InputHighlighterFactory {
    let badge_ranges: Rc<[Range<usize>]> = badge_ranges.into();
    Rc::new(move |language| {
        (language.eq_ignore_ascii_case("http")).then(|| {
            Box::new(HttpSyntaxHighlighter {
                badge_ranges: badge_ranges.clone(),
                ..Default::default()
            }) as Box<dyn InputHighlighter>
        })
    })
}

impl HttpSyntaxHighlighter {
    #[cfg(test)]
    pub(crate) fn with_badges(badge_ranges: Vec<Range<usize>>) -> Self {
        Self {
            badge_ranges: badge_ranges.into(),
            ..Default::default()
        }
    }

    #[cfg(test)]
    pub(crate) fn parse_str(&mut self, text: &str) {
        let cap = floor_char_boundary(text, text.len().min(MAX_HIGHLIGHT_BYTES));
        let slice = &text[..cap];
        let (payload_markers, has_any_marker) =
            find_payload_markers_in_chunks_with_flag(std::iter::once(text));
        let rope = (text.len() > cap).then(|| Rope::from(text));
        self.parse_full_from_slice(slice, text.len(), payload_markers, has_any_marker, rope);
    }

    #[cfg(test)]
    pub(crate) fn apply_edit_for_test(&mut self, edit: Option<InputEdit>, text: &Rope) {
        self.apply_update(edit, text);
    }

    #[cfg(test)]
    pub(crate) fn tokens_snapshot(&self) -> &[(Range<usize>, TokenKind)] {
        &self.tokens
    }

    #[cfg(test)]
    pub(crate) fn tail_cache_stats(&self) -> (usize, usize) {
        (self.tail_cache_hits.get(), self.tail_cache_misses.get())
    }

    #[cfg(test)]
    pub(crate) fn update_stats(&self) -> (usize, usize) {
        (self.full_parses, self.incremental_updates)
    }

    fn parse_full_from_slice(
        &mut self,
        slice: &str,
        total_len: usize,
        payload_markers: Vec<Range<usize>>,
        has_any_marker: bool,
        rope: Option<Rope>,
    ) {
        let cap = slice.len();
        let meta = tokenize_http_with_badges_and_meta(slice, &self.badge_ranges, &payload_markers);
        self.text_len = total_len;
        self.tokens = meta.tokens;
        self.eager_end = cap;
        self.body_offset = meta.body_offset;
        self.content_type = meta.content_type;
        self.body_kind = meta.body_kind;
        self.plain_body_safe_offset = meta.plain_body_safe_offset;
        self.extra_wrap_boundaries = request_start_line_wrap_boundaries(slice, &self.tokens);
        self.payload_marker_spans = payload_markers.into();
        self.has_any_payload_marker = has_any_marker;
        self.rope = rope;
        self.eager_json_checkpoints = meta.eager_json_checkpoints;
        self.json_checkpoints = std::cell::RefCell::new(if total_len > cap {
            meta.json_state
                .into_iter()
                .map(|state| (cap, state))
                .collect()
        } else {
            Vec::new()
        });
        self.tail_cache.borrow_mut().clear();
        #[cfg(test)]
        {
            self.full_parses += 1;
        }
    }

    fn parse_full_rope(&mut self, text: &Rope) {
        let cap = clip_rope_char_end(text, text.len().min(MAX_HIGHLIGHT_BYTES));
        let slice = text.slice(0..cap).to_string();
        let (payload_markers, has_any_marker) =
            find_payload_markers_in_chunks_with_flag(text.chunks());
        let rope = (text.len() > cap).then(|| text.clone());
        self.parse_full_from_slice(&slice, text.len(), payload_markers, has_any_marker, rope);
    }

    fn edit_matches_current_doc(&self, edit: &InputEdit, new_len: usize) -> bool {
        if edit.start_byte > edit.old_end_byte
            || edit.old_end_byte > self.text_len
            || edit.start_byte > edit.new_end_byte
            || edit.new_end_byte > new_len
        {
            return false;
        }
        let removed = edit.old_end_byte - edit.start_byte;
        let inserted = edit.new_end_byte - edit.start_byte;
        self.text_len
            .checked_sub(removed)
            .and_then(|n| n.checked_add(inserted))
            == Some(new_len)
    }

    fn try_incremental_update(&mut self, edit: InputEdit, text: &Rope) -> bool {
        if self.body_offset == 0
            || self.eager_end == 0
            || !self.badge_ranges.is_empty()
            || edit.start_byte < self.body_offset
            || !self.edit_matches_current_doc(&edit, text.len())
        {
            return false;
        }

        let new_len = text.len();
        let new_cap = clip_rope_char_end(text, new_len.min(MAX_HIGHLIGHT_BYTES));
        let inserted_has_marker =
            rope_range_contains_payload_marker(text, edit.start_byte..edit.new_end_byte);

        // Case A: Edit is entirely past `eager_end` when the document already exceeded the eager cap.
        if self.rope.is_some()
            && edit.start_byte >= self.eager_end
            && new_cap == self.eager_end
        {
            if self.has_any_payload_marker || inserted_has_marker {
                let (new_markers, has_any) =
                    find_payload_markers_in_chunks_with_flag(text.chunks());
                let old_eager =
                    clip_ranges_to_window(&self.payload_marker_spans, 0, self.eager_end);
                let new_eager = clip_ranges_to_window(&new_markers, 0, self.eager_end);
                if old_eager != new_eager {
                    return false;
                }
                self.payload_marker_spans = new_markers.into();
                self.has_any_payload_marker = has_any;
            }
            self.text_len = new_len;
            self.rope = (new_len > new_cap).then(|| text.clone());
            if new_len > new_cap {
                let mut cps = self.json_checkpoints.borrow_mut();
                if cps.len() > 1 {
                    let keep = cps
                        .partition_point(|(pos, _)| *pos < edit.start_byte)
                        .max(1);
                    cps.truncate(keep);
                }
            } else {
                self.json_checkpoints.borrow_mut().clear();
            }
            self.tail_cache.borrow_mut().clear();
            #[cfg(test)]
            {
                self.incremental_updates += 1;
            }
            return true;
        }

        // Case B: Edit inside a JSON body within `body_offset..eager_end` with recorded checkpoints.
        if self.body_kind == BodyKind::Json && !self.eager_json_checkpoints.is_empty() {
            let cp_idx = self
                .eager_json_checkpoints
                .partition_point(|(pos, _)| *pos <= edit.start_byte)
                .saturating_sub(1);
            let (cp_pos, mut state) = self.eager_json_checkpoints[cp_idx].clone();
            if cp_pos <= edit.start_byte
                && cp_pos <= new_cap
                && (cp_pos > self.body_offset || self.content_type.contains("json"))
            {
                let markers_update = if self.has_any_payload_marker || inserted_has_marker {
                    let (new_markers, has_any) =
                        find_payload_markers_in_chunks_with_flag(text.chunks());
                    let old_crosses = self
                        .payload_marker_spans
                        .iter()
                        .any(|r| r.start < cp_pos && r.end > cp_pos);
                    let new_crosses = new_markers
                        .iter()
                        .any(|r| r.start < cp_pos && r.end > cp_pos);
                    if old_crosses || new_crosses {
                        return false;
                    }
                    let old_before = clip_ranges_to_window(&self.payload_marker_spans, 0, cp_pos);
                    let new_before = clip_ranges_to_window(&new_markers, 0, cp_pos);
                    if old_before != new_before {
                        return false;
                    }
                    Some((new_markers, has_any))
                } else {
                    None
                };

                self.eager_json_checkpoints.truncate(cp_idx + 1);
                let keep_tokens = self.tokens.partition_point(|(r, _)| r.end <= cp_pos);
                self.tokens.truncate(keep_tokens);

                let slice = text.slice(cp_pos..new_cap).to_string();
                let mut new_tokens = Vec::new();
                if !slice.is_empty() {
                    super::syntax_highlight_body::tokenize_json_from_state_with_checkpoints(
                        &slice,
                        cp_pos,
                        &mut state,
                        EAGER_JSON_CHECKPOINT_STRIDE,
                        &mut new_tokens,
                        &mut self.eager_json_checkpoints,
                    );
                }
                if let Some((new_markers, has_any)) = markers_update {
                    let tail_markers = clip_ranges_to_window(&new_markers, cp_pos, new_cap);
                    if !tail_markers.is_empty() {
                        new_tokens =
                            overlay_spans(new_tokens, &tail_markers, TokenKind::PayloadMarker);
                    }
                    self.payload_marker_spans = new_markers.into();
                    self.has_any_payload_marker = has_any;
                }
                self.tokens.extend(new_tokens);
                self.text_len = new_len;
                self.eager_end = new_cap;
                self.rope = (new_len > new_cap).then(|| text.clone());
                self.json_checkpoints = std::cell::RefCell::new(if new_len > new_cap {
                    vec![(new_cap, state)]
                } else {
                    Vec::new()
                });
                self.tail_cache.borrow_mut().clear();
                #[cfg(test)]
                {
                    self.incremental_updates += 1;
                }
                return true;
            }
        }

        // Case C: Plain/other body with zero body tokens past the format-detection prefix.
        if self.body_kind == BodyKind::Plain && edit.start_byte >= self.plain_body_safe_offset {
            if self.has_any_payload_marker || inserted_has_marker {
                let (new_markers, has_any) =
                    find_payload_markers_in_chunks_with_flag(text.chunks());
                let old_eager =
                    clip_ranges_to_window(&self.payload_marker_spans, 0, self.eager_end);
                let new_eager = clip_ranges_to_window(&new_markers, 0, new_cap);
                if old_eager != new_eager {
                    return false;
                }
                self.payload_marker_spans = new_markers.into();
                self.has_any_payload_marker = has_any;
            }
            self.text_len = new_len;
            self.eager_end = new_cap;
            self.rope = (new_len > new_cap).then(|| text.clone());
            self.json_checkpoints.borrow_mut().clear();
            self.tail_cache.borrow_mut().clear();
            #[cfg(test)]
            {
                self.incremental_updates += 1;
            }
            return true;
        }

        false
    }

    pub(crate) fn apply_update(&mut self, edit: Option<InputEdit>, text: &Rope) {
        if let Some(edit) = edit
            && self.try_incremental_update(edit, text)
        {
            return;
        }
        self.parse_full_rope(text);
    }

    fn json_state_at(
        &self,
        rope: &Rope,
        target: usize,
    ) -> Option<super::syntax_highlight_body::JsonLexState> {
        let mut checkpoints = self.json_checkpoints.borrow_mut();
        if checkpoints.is_empty() {
            return None;
        }
        let idx = checkpoints
            .partition_point(|(pos, _)| *pos <= target)
            .saturating_sub(1);
        let (mut cur, mut state) = checkpoints[idx].clone();
        while cur < target {
            let next_raw = cur.saturating_add(JSON_CHECKPOINT_STRIDE).min(target);
            let step_end = clip_rope_char_end(rope, next_raw).max(cur);
            if step_end == cur {
                break;
            }
            let chunk = rope.slice(cur..step_end).to_string();
            super::syntax_highlight_body::advance_json_state(&chunk, &mut state);
            cur = step_end;
            if let Some((last_pos, _)) = checkpoints.last()
                && cur > *last_pos
                && (cur - *last_pos >= JSON_CHECKPOINT_STRIDE || cur < target)
            {
                checkpoints.push((cur, state.clone()));
            }
        }
        Some(state)
    }

    pub(crate) fn styles_for_mode(
        &self,
        range: &Range<usize>,
        dark: bool,
    ) -> Vec<(Range<usize>, HighlightStyle)> {
        let start = range.start.min(self.text_len);
        let end = range.end.min(self.text_len).max(start);
        if start >= end {
            return Vec::new();
        }
        let mut runs = Vec::new();
        let eager_slice_end = end.min(self.eager_end);
        if start < eager_slice_end {
            push_token_runs(&self.tokens, start..eager_slice_end, dark, &mut runs);
        }
        if end > self.eager_end {
            let tail_start = start.max(self.eager_end);
            if let Some(rope) = &self.rope {
                let win_target_end =
                    end.min(tail_start.saturating_add(LAZY_HIGHLIGHT_WINDOW_BYTES));
                let emit_end =
                    clip_rope_char_end(rope, win_target_end.max(tail_start)).max(tail_start);
                let mut cache = self.tail_cache.borrow_mut();
                if let Some(hit_idx) = cache
                    .iter()
                    .rposition(|w| w.win_start <= tail_start && w.win_end >= emit_end)
                {
                    #[cfg(test)]
                    self.tail_cache_hits.set(self.tail_cache_hits.get() + 1);
                    let last_idx = cache.len() - 1;
                    if hit_idx != last_idx {
                        let entry = cache.remove(hit_idx);
                        cache.push(entry);
                    }
                    push_token_runs(&cache[last_idx].tokens, tail_start..emit_end, dark, &mut runs);
                } else {
                    drop(cache);
                    #[cfg(test)]
                    self.tail_cache_misses.set(self.tail_cache_misses.get() + 1);
                    let cache_target_end = tail_start
                        .saturating_add(LAZY_CACHE_MIN_WINDOW_BYTES)
                        .max(win_target_end)
                        .min(tail_start.saturating_add(LAZY_HIGHLIGHT_WINDOW_BYTES))
                        .min(self.text_len);
                    let mut tail_tokens = Vec::new();
                    let (win_start, win_end) = if let Some((win_start, mut state)) = {
                        let start_boundary = clip_rope_char_end(rope, tail_start);
                        self.json_state_at(rope, start_boundary)
                            .map(|st| (start_boundary, st))
                    } {
                        let win_end = clip_rope_char_end(rope, cache_target_end.max(win_start))
                            .max(win_start);
                        let win_str = rope.slice(win_start..win_end).to_string();
                        if !win_str.is_empty() {
                            super::syntax_highlight_body::tokenize_json_from_state(
                                &win_str,
                                win_start,
                                &mut state,
                                &mut tail_tokens,
                            );
                        }
                        (win_start, win_end)
                    } else {
                        let lookback_floor = self.body_offset.min(tail_start);
                        let raw_win_start = tail_start
                            .saturating_sub(LAZY_LOOKBACK_BYTES)
                            .max(lookback_floor);
                        let mut win_start = clip_rope_char_end(rope, raw_win_start);
                        let win_end = clip_rope_char_end(rope, cache_target_end.max(tail_start))
                            .max(win_start);
                        let mut win_str = rope.slice(win_start..win_end).to_string();
                        if win_start > lookback_floor
                            && let Some(adj) = safe_body_resync_offset(
                                &win_str,
                                tail_start.saturating_sub(win_start),
                                &self.content_type,
                            )
                        {
                            win_start += adj;
                            win_str.drain(..adj);
                        }
                        if !win_str.is_empty() {
                            let _ = tokenize_body(
                                &win_str,
                                win_start,
                                &self.content_type,
                                &self.badge_ranges,
                                &mut tail_tokens,
                                None,
                            );
                        }
                        (win_start, win_end)
                    };
                    if win_start < win_end {
                        let markers =
                            clip_ranges_to_window(&self.payload_marker_spans, win_start, win_end);
                        if !markers.is_empty() {
                            tail_tokens =
                                overlay_spans(tail_tokens, &markers, TokenKind::PayloadMarker);
                        }
                        let overlapping =
                            clip_ranges_to_window(&self.badge_ranges, win_start, win_end);
                        if !overlapping.is_empty() {
                            tail_tokens = overlay_spans(
                                tail_tokens,
                                &overlapping,
                                TokenKind::NonPrintableBadge,
                            );
                        }
                    }
                    let actual_emit_end = emit_end.min(win_end).max(tail_start);
                    push_token_runs(&tail_tokens, tail_start..actual_emit_end, dark, &mut runs);
                    let mut cache = self.tail_cache.borrow_mut();
                    if cache.len() >= TAIL_CACHE_CAPACITY {
                        cache.remove(0);
                    }
                    cache.push(CachedTailWindow {
                        win_start,
                        win_end,
                        tokens: tail_tokens,
                    });
                }
                if emit_end < end {
                    runs.push((emit_end..end, HighlightStyle::default()));
                }
            } else {
                runs.push((tail_start..end, HighlightStyle::default()));
            }
        }
        runs
    }
}

fn push_token_runs(
    tokens: &[(Range<usize>, TokenKind)],
    query: Range<usize>,
    dark: bool,
    runs: &mut Vec<(Range<usize>, HighlightStyle)>,
) {
    let start = query.start;
    let end = query.end;
    if start >= end {
        return;
    }
    let first = tokens.partition_point(|(tok, _)| tok.end <= start);
    let mut cursor = start;
    for (tok, kind) in &tokens[first..] {
        if tok.start >= end {
            break;
        }
        let s = tok.start.max(start);
        let e = tok.end.min(end);
        if s >= e || e <= cursor {
            continue;
        }
        if cursor < s {
            runs.push((cursor..s, HighlightStyle::default()));
        }
        runs.push((s..e, kind.style(dark)));
        cursor = e;
    }
    if cursor < end {
        runs.push((cursor..end, HighlightStyle::default()));
    }
}

fn safe_body_resync_offset(slice: &str, max_rel: usize, content_type: &str) -> Option<usize> {
    let clamped_rel = slice.floor_char_boundary(max_rel.min(slice.len()));
    let prefix = &slice[..clamped_rel];
    if let Some(nl) = prefix.find('\n') {
        let after_nl = nl + 1;
        let rest = prefix[after_nl..].trim_start();
        let trimmed_offset = after_nl + (prefix[after_nl..].len() - rest.len());
        if trimmed_offset < max_rel {
            if content_type.contains("json") || matches!(rest.as_bytes().first(), Some(b'{' | b'[' | b'"' | b'-' | b'0'..=b'9' | b't' | b'f' | b'n')) {
                return Some(trimmed_offset);
            }
            if rest.starts_with('<') {
                return Some(trimmed_offset);
            }
        }
    }
    if content_type.contains("json") || slice.trim_start().starts_with('{') || slice.trim_start().starts_with('[') {
        for (idx, b) in prefix.bytes().enumerate() {
            if matches!(b, b'{' | b'[') {
                return Some(idx);
            }
        }
        if let Some(comma) = prefix.find(',') {
            let after = comma + 1;
            let rest = &prefix[after..];
            let ws = rest.len() - rest.trim_start().len();
            let pos = after + ws;
            if pos < max_rel {
                return Some(pos);
            }
        }
    }
    if let Some(lt) = prefix.find('<') {
        return Some(lt);
    }
    None
}

impl InputHighlighter for HttpSyntaxHighlighter {
    fn language(&self) -> SharedString {
        "http".into()
    }

    fn update(
        &mut self,
        edit: Option<InputEdit>,
        text: &Rope,
        _folding: bool,
        _window: &mut Window,
        _cx: &mut Context<EditorState>,
    ) {
        self.apply_update(edit, text);
    }

    fn update_batch(
        &mut self,
        edits: &[(InputEdit, Rope)],
        folding: bool,
        window: &mut Window,
        cx: &mut Context<EditorState>,
    ) {
        if edits.len() == 1 {
            let (edit, text) = &edits[0];
            self.update(Some(*edit), text, folding, window, cx);
        } else if let Some((_, text)) = edits.last() {
            self.update(None, text, folding, window, cx);
        }
    }

    fn styles(
        &self,
        range: &Range<usize>,
        _resolver: &dyn HighlightStyleResolver,
    ) -> Vec<(Range<usize>, HighlightStyle)> {
        self.styles_for_mode(range, crate::theme::is_dark())
    }

    fn fold_ranges(&self, _text: &Rope) -> Vec<FoldRange> {
        Vec::new()
    }

    fn extra_wrap_boundaries(&self, _text: &Rope) -> Rc<[usize]> {
        self.extra_wrap_boundaries.clone()
    }
}

fn request_start_line_wrap_boundaries(
    text: &str,
    tokens: &[(Range<usize>, TokenKind)],
) -> Rc<[usize]> {
    if text.is_empty() || text.starts_with("HTTP/") {
        return Rc::from([]);
    }
    let first_nl = text.find('\n').unwrap_or(text.len());
    let first_end = text[..first_nl]
        .strip_suffix('\r')
        .map_or(first_nl, str::len);
    let first_line = &text[..first_end];
    if !is_http_start_line(first_line) {
        return Rc::from([]);
    }
    let mut boundaries = Vec::new();
    for (range, kind) in tokens {
        if range.start >= first_end {
            break;
        }
        if *kind == TokenKind::QueryPunct
            && range.end <= first_end
            && text.get(range.clone()) == Some("&")
        {
            boundaries.push(range.end);
        }
    }
    Rc::from(boundaries)
}

fn clip_rope_char_end(text: &Rope, byte_limit: usize) -> usize {
    if byte_limit >= text.len() {
        return text.len();
    }
    let char_ix = text.byte_to_char_idx(byte_limit);
    text.char_to_byte_idx(char_ix)
}

#[cfg(test)]
fn floor_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

#[cfg(test)]
pub(crate) fn tokenize_http(text: &str) -> Vec<(Range<usize>, TokenKind)> {
    tokenize_http_with_badges(text, &[])
}

#[cfg(test)]
pub(crate) fn tokenize_http_with_badges(
    text: &str,
    badges: &[Range<usize>],
) -> Vec<(Range<usize>, TokenKind)> {
    let payload_markers = find_payload_markers(text);
    tokenize_http_with_badges_and_meta(text, badges, &payload_markers).tokens
}

struct TokenizeHttpMeta {
    tokens: Vec<(Range<usize>, TokenKind)>,
    body_offset: usize,
    content_type: String,
    body_kind: BodyKind,
    plain_body_safe_offset: usize,
    json_state: Option<super::syntax_highlight_body::JsonLexState>,
    eager_json_checkpoints: Vec<(usize, super::syntax_highlight_body::JsonLexState)>,
}

fn tokenize_http_with_badges_and_meta(
    text: &str,
    badges: &[Range<usize>],
    payload_markers: &[Range<usize>],
) -> TokenizeHttpMeta {
    if text.is_empty() {
        return TokenizeHttpMeta {
            tokens: Vec::new(),
            body_offset: 0,
            content_type: String::new(),
            body_kind: BodyKind::None,
            plain_body_safe_offset: usize::MAX,
            json_state: None,
            eager_json_checkpoints: Vec::new(),
        };
    }
    let mut base = Vec::new();
    let mut body_offset = 0usize;
    let mut content_type = String::new();
    let mut body_kind = BodyKind::None;
    let mut plain_body_safe_offset = usize::MAX;
    let mut json_state = None;
    let mut eager_json_checkpoints = Vec::new();
    let first_nl = text.find('\n').unwrap_or(text.len());
    let first_end = text[..first_nl]
        .strip_suffix('\r')
        .map_or(first_nl, str::len);
    let first_line = &text[..first_end];

    if is_http_start_line(first_line) {
        tokenize_start_line(first_line, 0, badges, &mut base);
        let cursor = (first_nl + 1).min(text.len());
        let (parsed_body_offset, has_body_sep) =
            tokenize_headers_block(text, cursor, badges, &mut content_type, &mut base);
        if has_body_sep {
            body_offset = parsed_body_offset;
            if body_offset < text.len() {
                let res = tokenize_body(
                    &text[body_offset..],
                    body_offset,
                    &content_type,
                    badges,
                    &mut base,
                    Some(&mut eager_json_checkpoints),
                );
                body_kind = res.body_kind;
                plain_body_safe_offset = res.plain_body_safe_offset;
                json_state = res.json_state;
            } else if content_type.contains("json") {
                let st = super::syntax_highlight_body::JsonLexState::new();
                eager_json_checkpoints.push((body_offset, st.clone()));
                json_state = Some(st);
                body_kind = BodyKind::Json;
            }
        }
    } else {
        let res = tokenize_body(text, 0, "", badges, &mut base, None);
        body_kind = res.body_kind;
        plain_body_safe_offset = res.plain_body_safe_offset;
        json_state = res.json_state;
    }

    let markers = clip_ranges_to_window(payload_markers, 0, text.len());
    if !markers.is_empty() {
        base = overlay_spans(base, &markers, TokenKind::PayloadMarker);
    }
    if !badges.is_empty() {
        let capped_end = text.len();
        let mut valid_badges = Vec::new();
        for range in badges {
            if range.start >= capped_end {
                break;
            }
            let end = range.end.min(capped_end);
            if range.start < end
                && text.is_char_boundary(range.start)
                && text.is_char_boundary(end)
            {
                valid_badges.push(range.start..end);
            }
        }
        if !valid_badges.is_empty() {
            base = overlay_spans(base, &valid_badges, TokenKind::NonPrintableBadge);
        }
    }
    TokenizeHttpMeta {
        tokens: base,
        body_offset,
        content_type,
        body_kind,
        plain_body_safe_offset,
        json_state,
        eager_json_checkpoints,
    }
}

fn line_offset(whole: &str, part: &str) -> Range<usize> {
    let start = part.as_ptr() as usize - whole.as_ptr() as usize;
    start..start + part.len()
}

fn tokenize_headers_block(
    text: &str,
    start_cursor: usize,
    badges: &[Range<usize>],
    content_type: &mut String,
    out: &mut Vec<(Range<usize>, TokenKind)>,
) -> (usize, bool) {
    let rest = &text[start_cursor..];
    if badges.is_empty()
        && let Some((rel_end, spans)) = mio_core::parse_http_header_spans(rest.as_bytes())
    {
        for span in spans {
            let name_range = start_cursor + span.name.start..start_cursor + span.name.end;
            let name = &text[name_range.clone()];
            out.push((name_range.clone(), TokenKind::HeaderName));
            let after_name = &text[name_range.end..];
            if let Some(colon_rel) = after_name.find(':') {
                let colon_pos = name_range.end + colon_rel;
                out.push((colon_pos..colon_pos + 1, TokenKind::HeaderSep));
            }
            if !span.value.is_empty() {
                let val_range = start_cursor + span.value.start..start_cursor + span.value.end;
                let kind = if name.eq_ignore_ascii_case("cookie")
                    || name.eq_ignore_ascii_case("set-cookie")
                    || name.eq_ignore_ascii_case("authorization")
                    || name.eq_ignore_ascii_case("proxy-authorization")
                {
                    TokenKind::SensitiveHeaderValue
                } else {
                    TokenKind::HeaderValue
                };
                out.push((val_range.clone(), kind));
                if name.eq_ignore_ascii_case("content-type") {
                    *content_type = text[val_range].to_ascii_lowercase();
                }
            }
        }
        return (start_cursor + rel_end, true);
    }

    let mut cursor = start_cursor;
    let mut found_separator = false;
    while cursor < text.len() {
        let rel_nl = text[cursor..].find('\n').unwrap_or(text.len() - cursor);
        let line_nl = cursor + rel_nl;
        let line_end = text[cursor..line_nl]
            .strip_suffix('\r')
            .map_or(line_nl, |s| cursor + s.len());
        let raw_line = &text[cursor..line_end];
        let line = trim_line_badges(raw_line, cursor, badges);
        let has_nl = line_nl < text.len();
        cursor = (line_nl + 1).min(text.len());
        if line.is_empty() {
            found_separator = has_nl;
            break;
        }
        if let Some(colon) = line.find(':') {
            let name = &line[..colon];
            if !name.is_empty() {
                out.push((line_offset(text, name), TokenKind::HeaderName));
            }
            let sep_pos = line_offset(text, &line[colon..colon + 1]);
            out.push((sep_pos, TokenKind::HeaderSep));
            let val_slice = &line[colon + 1..];
            let trimmed = val_slice.trim_start_matches([' ', '\t']);
            if !trimmed.is_empty() {
                let kind = if name.eq_ignore_ascii_case("cookie")
                    || name.eq_ignore_ascii_case("set-cookie")
                    || name.eq_ignore_ascii_case("authorization")
                    || name.eq_ignore_ascii_case("proxy-authorization")
                {
                    TokenKind::SensitiveHeaderValue
                } else {
                    TokenKind::HeaderValue
                };
                out.push((line_offset(text, trimmed), kind));
            }
            if name.eq_ignore_ascii_case("content-type") {
                *content_type = trimmed.to_ascii_lowercase();
            }
        }
    }
    (cursor, found_separator)
}

fn trim_line_badges<'a>(
    line: &'a str,
    line_offset_start: usize,
    badges: &[Range<usize>],
) -> &'a str {
    if badges.is_empty() || line.is_empty() {
        return line;
    }
    let line_end = line_offset_start + line.len();
    let mut cut = line.len();
    let idx = badges.partition_point(|r| r.end <= line_end);
    for r in badges[..idx].iter().rev() {
        if r.end < line_offset_start {
            break;
        }
        let rel_start = r.start.saturating_sub(line_offset_start);
        let rel_end = r.end.saturating_sub(line_offset_start);
        if rel_start <= rel_end
            && rel_end <= cut
            && line.is_char_boundary(rel_start)
            && line.is_char_boundary(rel_end)
            && line[rel_end..cut].bytes().all(|b| b == b' ')
        {
            cut = rel_start;
        } else {
            break;
        }
    }
    &line[..cut]
}

fn is_http_method(token: &str) -> bool {
    matches!(
        token,
        "GET" | "POST" | "PUT" | "DELETE" | "PATCH" | "OPTIONS" | "HEAD" | "CONNECT" | "TRACE"
    )
}

fn is_http_start_line(line: &str) -> bool {
    if line.starts_with("HTTP/") {
        return true;
    }
    let Some((first, rest)) = line.split_once(' ') else {
        return false;
    };
    is_http_method(first) || rest.contains("HTTP/")
}

fn tokenize_start_line(
    line: &str,
    offset: usize,
    badges: &[Range<usize>],
    out: &mut Vec<(Range<usize>, TokenKind)>,
) {
    let line = trim_line_badges(line, offset, badges);
    if line.starts_with("HTTP/") {
        let ver_end = line.find(' ').unwrap_or(line.len());
        out.push((offset..offset + ver_end, TokenKind::HttpVersion));
        let rest = &line[ver_end..];
        let ws = rest.len() - rest.trim_start_matches(' ').len();
        let code_start = ver_end + ws;
        let after_ws = &line[code_start..];
        let code_len = after_ws.bytes().take_while(|b| b.is_ascii_digit()).count();
        if code_len >= 3
            && let Ok(code) = after_ws[..3].parse::<u16>()
        {
            let status_end = after_ws.len();
            let kind = match code {
                200..=299 => TokenKind::Status2xx,
                300..=399 => TokenKind::Status3xx,
                400..=499 => TokenKind::Status4xx,
                500..=599 => TokenKind::Status5xx,
                _ => TokenKind::HeaderValue,
            };
            out.push((offset + code_start..offset + code_start + status_end, kind));
        }
        return;
    }

    let Some(sp1) = line.find(' ') else {
        return;
    };
    if sp1 > 0 {
        out.push((offset..offset + sp1, TokenKind::Method));
    }
    let after_method = &line[sp1..];
    let ws1 = after_method.len() - after_method.trim_start_matches(' ').len();
    let uri_start = sp1 + ws1;
    let rest = &line[uri_start..];
    let (uri, ver_range) = if let Some(sp2) = rest.rfind(' ') {
        let tail = &rest[sp2 + 1..];
        if tail.starts_with("HTTP/") {
            (
                &rest[..sp2],
                Some(offset + uri_start + sp2 + 1..offset + line.len()),
            )
        } else {
            (rest, None)
        }
    } else {
        (rest, None)
    };
    tokenize_uri(uri, offset + uri_start, out);
    if let Some(vr) = ver_range {
        out.push((vr, TokenKind::HttpVersion));
    }
}

fn tokenize_uri(uri: &str, offset: usize, out: &mut Vec<(Range<usize>, TokenKind)>) {
    if uri.is_empty() {
        return;
    }
    let Some(q_idx) = uri.find('?') else {
        out.push((offset..offset + uri.len(), TokenKind::Uri));
        return;
    };
    if q_idx > 0 {
        out.push((offset..offset + q_idx, TokenKind::Uri));
    }
    out.push((offset + q_idx..offset + q_idx + 1, TokenKind::QueryPunct));
    let query_and_frag = &uri[q_idx + 1..];
    let q_end = query_and_frag.find('#').unwrap_or(query_and_frag.len());
    tokenize_form_pairs(&query_and_frag[..q_end], offset + q_idx + 1, out);
    if q_end < query_and_frag.len() {
        out.push((
            offset + q_idx + 1 + q_end..offset + uri.len(),
            TokenKind::Uri,
        ));
    }
}

fn tokenize_form_pairs(input: &str, offset: usize, out: &mut Vec<(Range<usize>, TokenKind)>) {
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let delim = input[i..]
            .find(['&', '\r', '\n'])
            .map_or(bytes.len(), |rel| i + rel);
        let seg = &input[i..delim];
        if let Some(eq_rel) = seg.find('=') {
            if eq_rel > 0 {
                out.push((offset + i..offset + i + eq_rel, TokenKind::HeaderName));
            }
            out.push((
                offset + i + eq_rel..offset + i + eq_rel + 1,
                TokenKind::QueryPunct,
            ));
            if eq_rel + 1 < seg.len() {
                out.push((offset + i + eq_rel + 1..offset + delim, TokenKind::QueryValue));
            }
        } else if !seg.is_empty() {
            out.push((offset + i..offset + delim, TokenKind::HeaderName));
        }
        if delim < bytes.len() {
            if bytes[delim] == b'&' {
                out.push((offset + delim..offset + delim + 1, TokenKind::QueryPunct));
            }
            i = delim + 1;
        } else {
            break;
        }
    }
}

struct TokenizeBodyResult {
    body_kind: BodyKind,
    plain_body_safe_offset: usize,
    json_state: Option<super::syntax_highlight_body::JsonLexState>,
}

fn tokenize_body(
    body: &str,
    offset: usize,
    content_type: &str,
    badges: &[Range<usize>],
    out: &mut Vec<(Range<usize>, TokenKind)>,
    eager_checkpoints: Option<&mut Vec<(usize, super::syntax_highlight_body::JsonLexState)>>,
) -> TokenizeBodyResult {
    let trimmed = body.trim_start();
    if trimmed.is_empty() {
        if content_type.contains("json") {
            let st = super::syntax_highlight_body::JsonLexState::new();
            if let Some(cps) = eager_checkpoints {
                cps.push((offset, st.clone()));
            }
            return TokenizeBodyResult {
                body_kind: BodyKind::Json,
                plain_body_safe_offset: usize::MAX,
                json_state: Some(st),
            };
        }
        return TokenizeBodyResult {
            body_kind: BodyKind::Plain,
            plain_body_safe_offset: usize::MAX,
            json_state: None,
        };
    }
    if content_type.contains("event-stream") {
        tokenize_event_stream(body, offset, out);
        return TokenizeBodyResult {
            body_kind: BodyKind::Other,
            plain_body_safe_offset: usize::MAX,
            json_state: None,
        };
    }
    if content_type.contains("json") || trimmed.starts_with('{') || trimmed.starts_with('[') {
        let state = if let Some(cps) = eager_checkpoints {
            super::syntax_highlight_body::tokenize_json_stateful_with_checkpoints(
                body,
                offset,
                EAGER_JSON_CHECKPOINT_STRIDE,
                out,
                cps,
            )
        } else {
            super::syntax_highlight_body::tokenize_json_stateful(body, offset, out)
        };
        return TokenizeBodyResult {
            body_kind: BodyKind::Json,
            plain_body_safe_offset: usize::MAX,
            json_state: Some(state),
        };
    }
    if content_type.contains("html") || content_type.contains("xml") || trimmed.starts_with('<') {
        super::syntax_highlight_body::tokenize_markup(body, offset, out);
        return TokenizeBodyResult {
            body_kind: BodyKind::Other,
            plain_body_safe_offset: usize::MAX,
            json_state: None,
        };
    }
    let lead = body.len() - trimmed.len();
    if content_type.contains("x-www-form-urlencoded")
        || looks_like_form_urlencoded(trimmed, offset + lead, badges)
    {
        let end = trimmed.trim_end_matches(['\r', '\n']).len();
        tokenize_form_body_pairs(&trimmed[..end], offset + lead, badges, out);
        return TokenizeBodyResult {
            body_kind: BodyKind::Other,
            plain_body_safe_offset: usize::MAX,
            json_state: None,
        };
    }
    let first_char_end = lead + trimmed.chars().next().map_or(0, char::len_utf8);
    let plain_body_safe_offset = if !trimmed.as_bytes()[0].is_ascii_graphic() {
        offset + first_char_end
    } else {
        body.as_bytes()[first_char_end..]
            .iter()
            .position(|&b| b == b'\n' || !b.is_ascii_graphic())
            .map_or(usize::MAX, |rel| offset + first_char_end + rel + 1)
    };
    TokenizeBodyResult {
        body_kind: BodyKind::Plain,
        plain_body_safe_offset,
        json_state: None,
    }
}

fn tokenize_event_stream(body: &str, offset: usize, out: &mut Vec<(Range<usize>, TokenKind)>) {
    let mut pos = 0usize;
    let mut json_state: Option<super::syntax_highlight_body::JsonLexState> = None;
    for raw_line in body.split_inclusive('\n') {
        let line = raw_line.trim_end_matches(['\r', '\n']);
        let line_offset = offset + pos;
        pos += raw_line.len();
        if line.is_empty() {
            json_state = None;
            continue;
        }
        if let Some(state) = json_state.as_mut()
            && line.starts_with("  ")
        {
            super::syntax_highlight_body::tokenize_json_from_state(line, line_offset, state, out);
            if state.stack.is_empty() && state.started {
                json_state = None;
            }
            continue;
        }
        json_state = None;
        if line.starts_with(':') {
            out.push((line_offset..line_offset + line.len(), TokenKind::HeaderValue));
            continue;
        }
        if let Some(colon) = line.find(':') {
            let field = &line[..colon];
            if matches!(field, "id" | "event" | "data" | "retry") {
                out.push((line_offset..line_offset + colon, TokenKind::HeaderName));
                out.push((
                    line_offset + colon..line_offset + colon + 1,
                    TokenKind::HeaderSep,
                ));
                let value_start = colon + 1 + usize::from(line.as_bytes().get(colon + 1) == Some(&b' '));
                if value_start < line.len() {
                    let value = &line[value_start..];
                    let trimmed = value.trim_start();
                    if field == "data" && (trimmed.starts_with('{') || trimmed.starts_with('[')) {
                        let mut st = super::syntax_highlight_body::tokenize_json_stateful(
                            value,
                            line_offset + value_start,
                            out,
                        );
                        if !st.stack.is_empty() {
                            st.active = true;
                            json_state = Some(st);
                        }
                    } else {
                        out.push((
                            line_offset + value_start..line_offset + line.len(),
                            TokenKind::HeaderValue,
                        ));
                    }
                }
            }
        }
    }
}

fn tokenize_form_body_pairs(
    input: &str,
    offset: usize,
    badges: &[Range<usize>],
    out: &mut Vec<(Range<usize>, TokenKind)>,
) {
    let input = trim_line_badges(input, offset, badges);
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let delim = input[i..]
            .find(['&', ' ', '\t', '\r', '\n'])
            .map_or(bytes.len(), |rel| i + rel);
        let seg = &input[i..delim];
        if let Some(eq_rel) = seg.find('=') {
            if eq_rel > 0 {
                out.push((offset + i..offset + i + eq_rel, TokenKind::HeaderName));
            }
            out.push((
                offset + i + eq_rel..offset + i + eq_rel + 1,
                TokenKind::QueryPunct,
            ));
            if eq_rel + 1 < seg.len() {
                out.push((
                    offset + i + eq_rel + 1..offset + delim,
                    TokenKind::QueryValue,
                ));
            }
        } else if !seg.is_empty() {
            out.push((offset + i..offset + delim, TokenKind::HeaderName));
        }
        if delim < bytes.len() && bytes[delim] == b'&' {
            out.push((offset + delim..offset + delim + 1, TokenKind::QueryPunct));
            i = delim + 1;
        } else {
            break;
        }
    }
}

fn looks_like_form_urlencoded(s: &str, offset: usize, badges: &[Range<usize>]) -> bool {
    let first_line = s.lines().next().unwrap_or("");
    let line = trim_line_badges(first_line, offset, badges);
    !line.is_empty()
        && line.contains('=')
        && !line.contains(' ')
        && !line.contains('\t')
        && line.bytes().all(|b| b.is_ascii_graphic())
}

#[cfg(test)]
fn find_payload_markers(text: &str) -> Vec<Range<usize>> {
    find_payload_markers_in_chunks_with_flag(std::iter::once(text)).0
}

fn bytes_contain_payload_marker(bytes: &[u8]) -> bool {
    let mut i = 0;
    while let Some(rel) = bytes[i..].iter().position(|&b| b == PAYLOAD_MARKER_B0) {
        let pos = i + rel;
        if bytes.get(pos + 1) == Some(&PAYLOAD_MARKER_B1) {
            return true;
        }
        i = pos + 1;
    }
    false
}

fn rope_range_contains_payload_marker(rope: &Rope, range: Range<usize>) -> bool {
    if range.is_empty() {
        return false;
    }
    rope.slice(range)
        .chunks()
        .any(|chunk| bytes_contain_payload_marker(chunk.as_bytes()))
}

fn find_payload_markers_in_chunks_with_flag<'a>(
    chunks: impl Iterator<Item = &'a str>,
) -> (Vec<Range<usize>>, bool) {
    let mut out = Vec::new();
    let mut open_pos: Option<usize> = None;
    let mut has_any = false;
    let mut base = 0usize;
    for chunk in chunks {
        let bytes = chunk.as_bytes();
        let mut i = 0;
        while let Some(rel) = bytes[i..].iter().position(|&b| b == PAYLOAD_MARKER_B0) {
            let pos = i + rel;
            if bytes.get(pos + 1) == Some(&PAYLOAD_MARKER_B1) {
                has_any = true;
                let abs = base + pos;
                if let Some(open) = open_pos.take() {
                    out.push(open..abs + PAYLOAD_MARKER_LEN);
                } else {
                    open_pos = Some(abs);
                }
                i = pos + PAYLOAD_MARKER_LEN;
            } else {
                i = pos + 1;
            }
        }
        base += bytes.len();
    }
    (out, has_any)
}

fn clip_ranges_to_window(
    ranges: &[Range<usize>],
    win_start: usize,
    win_end: usize,
) -> Vec<Range<usize>> {
    if ranges.is_empty() || win_start >= win_end {
        return Vec::new();
    }
    let first = ranges.partition_point(|r| r.end <= win_start);
    let mut clipped = Vec::new();
    for range in &ranges[first..] {
        if range.start >= win_end {
            break;
        }
        let s = range.start.max(win_start);
        let e = range.end.min(win_end);
        if s < e {
            clipped.push(s..e);
        }
    }
    clipped
}

fn overlay_spans(
    base: Vec<(Range<usize>, TokenKind)>,
    spans: &[Range<usize>],
    span_kind: TokenKind,
) -> Vec<(Range<usize>, TokenKind)> {
    let mut out = Vec::with_capacity(base.len() + spans.len() * 2);
    let mut span_index = 0;
    let mut covered_until = 0;
    for (mut range, kind) in base {
        range.start = range.start.max(covered_until);
        if range.start >= range.end {
            continue;
        }
        while span_index < spans.len() && spans[span_index].start < range.end {
            let span = &spans[span_index];
            if range.start < span.start {
                out.push((range.start..span.start, kind));
            }
            out.push((span.clone(), span_kind));
            covered_until = span.end;
            range.start = range.start.max(span.end);
            span_index += 1;
            if range.start >= range.end {
                break;
            }
        }
        if range.start < range.end {
            out.push((range, kind));
        }
    }
    out.extend(spans[span_index..].iter().cloned().map(|range| (range, span_kind)));
    out
}
