use std::rc::Rc;

use gpui_kit::uniform_list;

use super::*;

fn fnv1a_update(mut hash: u64, bytes: &[u8]) -> u64 {
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn tree_nodes_signature(nodes: &[SiteMapNode]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for node in nodes {
        hash = fnv1a_update(hash, &(node.key.len() as u64).to_le_bytes());
        hash = fnv1a_update(hash, node.key.as_bytes());
        if let Some(parent) = node.parent_key.as_deref() {
            hash = fnv1a_update(hash, &[1]);
            hash = fnv1a_update(hash, parent.as_bytes());
        } else {
            hash = fnv1a_update(hash, &[0]);
        }
        hash = fnv1a_update(hash, &(node.label.len() as u64).to_le_bytes());
        hash = fnv1a_update(hash, node.label.as_bytes());
        hash = fnv1a_update(hash, &(node.url_prefix.len() as u64).to_le_bytes());
        hash = fnv1a_update(hash, node.url_prefix.as_bytes());
        let kind_byte = match node.kind {
            SiteMapNodeKind::Origin => 0u8,
            SiteMapNodeKind::Folder => 1u8,
            SiteMapNodeKind::File => 2u8,
        };
        hash = fnv1a_update(
            hash,
            &[kind_byte, node.depth, u8::from(node.in_scope)],
        );
        hash = fnv1a_update(hash, &(node.direct_count as u64).to_le_bytes());
        hash = fnv1a_update(hash, &(node.subtree_count as u64).to_le_bytes());
    }
    hash
}

fn expanded_signature(expanded: &HashSet<String>) -> u64 {
    expanded.iter().fold(0u64, |acc, key| {
        let mut h = fnv1a_update(0xcbf2_9ce4_8422_2325u64, key.as_bytes());
        h ^= h >> 30;
        h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
        h ^= h >> 27;
        h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
        acc.wrapping_add(h ^ (h >> 31))
    })
}

fn crawl_items_signature(items: &[HistoryRow]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for row in items {
        let raw_id = match row.id() {
            HistoryEntryId::Live(flow_id) => flow_id.as_u128(),
            HistoryEntryId::External { source_id, item_id } => {
                source_id.as_u128() ^ item_id.as_u128().rotate_left(17)
            }
        };
        hash = fnv1a_update(hash, &raw_id.to_le_bytes());
        if let Some(status) = row_status_code(row) {
            hash = fnv1a_update(hash, &status.to_le_bytes());
        }
    }
    hash
}

fn format_tree_aria_text(display_label: &str, subtree_count: usize, in_scope: bool) -> String {
    format!(
        "{} ({}){}",
        display_label,
        subtree_count,
        if in_scope { " · in scope" } else { "" }
    )
}

fn build_crawl_path_tree_rows(
    nodes: &[SiteMapNode],
    visible: &[&SiteMapNode],
    expanded_set: &HashSet<String>,
    items: &[HistoryRow],
) -> Vec<CachedTargetTreeRow> {
    let mut child_count_by_key: HashMap<&str, usize> = HashMap::with_capacity(nodes.len());
    for n in nodes {
        if let Some(parent) = n.parent_key.as_deref() {
            *child_count_by_key.entry(parent).or_insert(0) += 1;
        }
    }

    let mut row_by_prefix: HashMap<String, (String, HistoryRow)> = HashMap::new();
    for row in items {
        let summary = super::mime::target_row_summary(row);
        let path_clean = summary
            .url
            .split('?')
            .next()
            .unwrap_or(summary.url.as_str())
            .trim_end_matches('/');
        let full_url = format!("{}{}", summary.host.trim_end_matches('/'), summary.url);
        let method = if summary.method.is_empty() {
            "GET".to_owned()
        } else {
            summary.method.clone()
        };
        let norm_prefix = format!(
            "{}{}",
            summary.host.trim_end_matches('/'),
            if path_clean.is_empty() { "/" } else { path_clean }
        );
        row_by_prefix
            .entry(norm_prefix)
            .or_insert_with(|| (method.clone(), row.clone()));
        row_by_prefix
            .entry(full_url)
            .or_insert_with(|| (method, row.clone()));
    }

    let mut out = Vec::with_capacity(visible.len());
    for node in visible {
        let out_degree = child_count_by_key.get(node.key.as_str()).copied().unwrap_or(0);
        let has_children = out_degree > 0 || node.subtree_count > node.direct_count;
        let expanded = expanded_set.contains(&node.key);
        if node.kind == SiteMapNodeKind::Origin {
            let host_label = display_tree_node_label(node);
            let display_label = format!("[Direct] → {host_label}");
            let aria_text = format_tree_aria_text(&display_label, node.subtree_count, node.in_scope);
            out.push(CachedTargetTreeRow {
                key: node.key.clone(),
                display_label,
                aria_text,
                depth: node.depth,
                kind: node.kind,
                is_https: origin_is_https(node),
                has_children,
                expanded,
                matched_row: None,
            });
            continue;
        }
        let clean_prefix = node.url_prefix.trim_end_matches('/');
        let matched = row_by_prefix
            .get(node.url_prefix.as_str())
            .or_else(|| row_by_prefix.get(clean_prefix))
            .or_else(|| row_by_prefix.get(node.key.as_str()))
            .cloned();
        let method = matched
            .as_ref()
            .map(|(m, _)| m.as_str())
            .unwrap_or(if node.kind == SiteMapNodeKind::Folder {
                "NAV"
            } else {
                "GET"
            });
        let seg = format!("/{}", node.label.trim_start_matches('/'));
        let display_label = if out_degree > 0 {
            format!("↳ {method} {seg} (→{out_degree})")
        } else {
            format!("↳ {method} {seg}")
        };
        let aria_text = format_tree_aria_text(&display_label, node.subtree_count, node.in_scope);
        out.push(CachedTargetTreeRow {
            key: node.key.clone(),
            display_label,
            aria_text,
            depth: node.depth,
            kind: node.kind,
            is_https: false,
            has_children,
            expanded,
            matched_row: matched.map(|(_, r)| r),
        });
    }
    out
}

fn build_url_tree_rows(
    tree_state: &TargetTreeState,
    visible: &[&SiteMapNode],
) -> Vec<CachedTargetTreeRow> {
    let mut out = Vec::with_capacity(visible.len());
    for node in visible {
        let display_label = display_tree_node_label(node);
        let aria_text = format_tree_aria_text(&display_label, node.subtree_count, node.in_scope);
        let expanded = tree_state.expanded.contains(&node.key);
        let has_children = tree_state.has_children(node);
        out.push(CachedTargetTreeRow {
            key: node.key.clone(),
            display_label,
            aria_text,
            depth: node.depth,
            kind: node.kind,
            is_https: origin_is_https(node),
            has_children,
            expanded,
            matched_row: None,
        });
    }
    out
}

fn render_target_tree_row(
    index: usize,
    row: &CachedTargetTreeRow,
    selected: bool,
    hover_bg: gpui_kit::Hsla,
    weak: &WeakEntity<Workbench>,
) -> AnyElement {
    let row_id = ("target-sitemap-node", index);
    let fold_id = ("target-sitemap-fold", index);
    let menu_view = weak.clone();
    let right_view = weak.clone();
    let click_view = weak.clone();
    let key_right = row.key.clone();
    let key_click = row.key.clone();
    let key_menu = row.key.clone();
    let matched_row = row.matched_row.clone();
    let icon_el: AnyElement = match row.kind {
        SiteMapNodeKind::Origin => site_map_host_icon(
            row.is_https,
            if selected {
                theme::selected()
            } else {
                theme::surface()
            },
        ),
        SiteMapNodeKind::Folder => Icon::new(if row.expanded && row.has_children {
            IconName::FolderOpen
        } else {
            IconName::Folder
        })
        .size(theme::scaled_px(13.))
        .text_color(theme::muted_foreground())
        .into_any_element(),
        SiteMapNodeKind::File => Icon::new(IconName::FileText)
            .size(theme::scaled_px(13.))
            .text_color(theme::muted_foreground())
            .into_any_element(),
    };
    let disclosure_el: AnyElement = if row.has_children {
        let fold_view = weak.clone();
        let key_fold = row.key.clone();
        div()
            .id(fold_id)
            .test_support()
            .w(px(14.))
            .h(px(16.))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .on_click(move |_, _, cx| {
                cx.stop_propagation();
                let _ = fold_view.update(cx, |this, cx| {
                    this.target_pane.tree_state.toggle_node(key_fold.clone());
                    cx.notify();
                });
            })
            .child(
                Icon::new(if row.expanded {
                    IconName::ChevronDown
                } else {
                    IconName::ChevronRight
                })
                .size(px(11.))
                .text_color(theme::muted_foreground()),
            )
            .into_any_element()
    } else {
        div().w(px(14.)).flex_shrink_0().into_any_element()
    };
    div()
        .id(row_id)
        .test_support()
        .aria_label(row.aria_text.clone())
        .aria_selected(selected)
        .w_full()
        .h(theme::scaled_px(21.))
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(px(5.))
        .pl(px(6. + f32::from(row.depth) * 16.))
        .pr(px(8.))
        .cursor_pointer()
        .bg(if selected {
            theme::selected()
        } else {
            theme::surface()
        })
        .when(!selected, |el| el.hover(move |s| s.bg(hover_bg)))
        .on_mouse_down(MouseButton::Right, move |_, window, cx| {
            let _ = right_view.update(cx, |this, cx| {
                this.select_target_node(Some(key_right.clone()), window, cx);
            });
        })
        .on_click(move |_, window, cx| {
            cx.stop_propagation();
            let _ = click_view.update(cx, |this, cx| {
                this.select_target_node(Some(key_click.clone()), window, cx);
                if let Some(matched) = &matched_row {
                    this.select_target_row(matched, window, cx);
                }
            });
        })
        .context_menu(move |menu, window, cx| {
            target_node_menu(menu_view.clone(), key_menu.clone(), menu, window, cx)
        })
        .child(disclosure_el)
        .child(icon_el)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(theme::ui_font_size())
                .text_color(theme::foreground())
                .child(row.display_label.clone()),
        )
        .into_any_element()
}

fn display_tree_node_label(node: &SiteMapNode) -> String {
    if node.kind != SiteMapNodeKind::Origin {
        return node.label.clone();
    }
    let raw = node.label.trim();
    if let Some((scheme_raw, rest)) = raw.split_once("://") {
        let scheme = scheme_raw.to_ascii_lowercase();
        let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
        let stripped = if scheme == "http" {
            authority.strip_suffix(":80").unwrap_or(authority)
        } else if scheme == "https" {
            authority.strip_suffix(":443").unwrap_or(authority)
        } else {
            authority
        };
        if !stripped.is_empty() {
            return stripped.to_owned();
        }
    }
    raw.strip_suffix(":80")
        .or_else(|| raw.strip_suffix(":443"))
        .unwrap_or(raw)
        .to_owned()
}

pub(super) fn origin_is_https(node: &SiteMapNode) -> bool {
    node.url_prefix
        .trim()
        .to_ascii_lowercase()
        .starts_with("https://")
        || node
            .key
            .trim()
            .to_ascii_lowercase()
            .starts_with("https://")
}

pub(super) fn site_map_host_icon(is_https: bool, halo_bg: gpui_kit::Hsla) -> AnyElement {
    let dark = theme::is_dark();
    let globe_color: gpui_kit::Hsla = rgb(if dark { 0x6ba4e8 } else { 0x26649d }).into();
    let lock_color: gpui_kit::Hsla = if is_https {
        rgb(if dark { 0x40c057 } else { 0x2b8a3e }).into()
    } else {
        rgb(if dark { 0xff6b6b } else { 0xd92d20 }).into()
    };
    // External host icon: crisp 15x15 padlock (open red shackle for HTTP, closed green shackle
    // for HTTPS) with a keyhole, overlaid at bottom-right by a small blue globe badge.
    let lock_svg: &'static [u8] = if is_https {
        b"<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 16 16\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"1.6\" stroke-linecap=\"round\" stroke-linejoin=\"round\"><rect x=\"2\" y=\"6.8\" width=\"10.5\" height=\"7.4\" rx=\"1.4\"/><path d=\"M4.4 6.8V4.6a2.85 2.85 0 0 1 5.7 0v2.2\"/><circle cx=\"7.25\" cy=\"10.1\" r=\"1\" fill=\"currentColor\" stroke=\"none\"/><path d=\"M7.25 10.6v1.7\" stroke-width=\"1.4\"/></svg>"
    } else {
        b"<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 16 16\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"1.6\" stroke-linecap=\"round\" stroke-linejoin=\"round\"><rect x=\"2\" y=\"6.8\" width=\"10.5\" height=\"7.4\" rx=\"1.4\"/><path d=\"M4.4 6.8V4.6a2.85 2.85 0 0 1 5.1-1.7\"/><circle cx=\"7.25\" cy=\"10.1\" r=\"1\" fill=\"currentColor\" stroke=\"none\"/><path d=\"M7.25 10.6v1.7\" stroke-width=\"1.4\"/></svg>"
    };
    div()
        .relative()
        .w(px(16.))
        .h(px(16.))
        .flex_shrink_0()
        .child(
            div()
                .absolute()
                .top_0()
                .left_0()
                .child(
                    Icon::default()
                        .data(lock_svg)
                        .size(px(15.))
                        .text_color(lock_color),
                ),
        )
        .child(
            div()
                .absolute()
                .bottom_0()
                .right_0()
                .rounded_full()
                .bg(halo_bg)
                .child(
                    Icon::new(IconName::Globe)
                        .size(px(8.5))
                        .text_color(globe_color),
                ),
        )
        .into_any_element()
}

impl Workbench {
    pub(in crate::workbench::target) fn resolve_cached_target_tree_rows(
        &self,
        view_mode: SiteMapViewMode,
    ) -> Rc<Vec<CachedTargetTreeRow>> {
        let hide_empty = self.target_pane.hide_empty_folders;
        let tree_state = &self.target_pane.tree_state;
        let nodes_ptr = tree_state.nodes.as_ptr() as usize;
        let nodes_len = tree_state.nodes.len();
        let nodes_sig = tree_nodes_signature(&tree_state.nodes);
        let expanded_len = tree_state.expanded.len();
        let expanded_sig = expanded_signature(&tree_state.expanded);
        let (crawl_items_ptr, crawl_items_len, crawl_items_sig) =
            if view_mode == SiteMapViewMode::CrawlPathsView {
                (
                    self.target_pane.items.as_ptr() as usize,
                    self.target_pane.items.len(),
                    crawl_items_signature(&self.target_pane.items),
                )
            } else {
                (0, 0, 0)
            };

        let cache_hit = tree_state.render_cache.borrow().as_ref().and_then(|cached| {
            let k = &cached.key;
            (k.view_mode == view_mode
                && k.hide_empty_folders == hide_empty
                && k.nodes_ptr == nodes_ptr
                && k.nodes_len == nodes_len
                && k.nodes_sig == nodes_sig
                && k.expanded_len == expanded_len
                && k.expanded_sig == expanded_sig
                && k.hidden_prefixes == tree_state.hidden_prefixes
                && k.crawl_items_ptr == crawl_items_ptr
                && k.crawl_items_len == crawl_items_len
                && k.crawl_items_sig == crawl_items_sig)
                .then(|| Rc::clone(&cached.rows))
        });
        if let Some(hit) = cache_hit {
            return hit;
        }

        let visible: Vec<&SiteMapNode> = tree_state
            .visible_nodes()
            .into_iter()
            .filter(|node| {
                !(hide_empty && node.kind == SiteMapNodeKind::Folder && node.subtree_count == 0)
            })
            .collect();
        let built = Rc::new(if view_mode == SiteMapViewMode::CrawlPathsView {
            build_crawl_path_tree_rows(
                &tree_state.nodes,
                &visible,
                &tree_state.expanded,
                &self.target_pane.items,
            )
        } else {
            build_url_tree_rows(tree_state, &visible)
        });

        *tree_state.render_cache.borrow_mut() = Some(CachedTargetTreeRows {
            key: TargetTreeRowsCacheKey {
                view_mode,
                hide_empty_folders: hide_empty,
                nodes_ptr,
                nodes_len,
                nodes_sig,
                expanded_len,
                expanded_sig,
                hidden_prefixes: tree_state.hidden_prefixes.clone(),
                crawl_items_ptr,
                crawl_items_len,
                crawl_items_sig,
            },
            rows: Rc::clone(&built),
        });
        built
    }

    pub(super) fn render_target_tree(
        &mut self,
        view_ctx: &TargetViewContext<'_>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let view_mode = view_ctx.site_map_view_mode;
        let cached_rows = self.resolve_cached_target_tree_rows(view_mode);
        let item_count = cached_rows.len();
        let weak = cx.weak_entity();
        let all_menu_view = weak.clone();
        let list_weak = weak.clone();
        let list_rows = Rc::clone(&cached_rows);
        let hover_bg: gpui_kit::Hsla = rgb(if theme::is_dark() { 0x32353a } else { 0xf0f2f5 }).into();
        let tree_scroll = view_ctx.tree_scroll.clone();

        let list = uniform_list("target-sitemap-tree-list", item_count, move |range, _, cx| {
            let Some(owner) = list_weak.upgrade() else {
                return Vec::new();
            };
            let selected_key = owner.read(cx).target_pane.tree_state.selected_key.clone();
            range
                .filter_map(|index| list_rows.get(index).map(|row| (index, row)))
                .map(|(index, row)| {
                    render_target_tree_row(
                        index,
                        row,
                        selected_key.as_deref() == Some(row.key.as_str()),
                        hover_bg,
                        &list_weak,
                    )
                })
                .collect::<Vec<_>>()
        })
        .track_scroll(&tree_scroll)
        .size_full();

        let rows = div()
            .id("target-sitemap-tree")
            .test_support()
            .key_context("DataTable")
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col()
            .py(px(3.))
            .bg(theme::surface())
            .on_click(cx.listener(|this, _, window, cx| {
                if this.target_pane.tree_state.selected_key.is_some() {
                    this.select_target_node(None, window, cx);
                }
            }))
            .context_menu(move |menu, _, cx| {
                super::menus_tree::target_all_menu(all_menu_view.clone(), menu, cx)
            })
            .child(div().flex_1().min_h_0().w_full().child(list));

        div()
            .size_full()
            .min_h_0()
            .flex()
            .border_r_1()
            .border_color(theme::border())
            .bg(theme::surface())
            .child(rows)
            .child(mio_vertical_scrollbar_track(
                "target-sitemap-tree-vscroll",
                &tree_scroll,
            ))
            .into_any_element()
    }
}
