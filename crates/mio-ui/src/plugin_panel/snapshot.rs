use std::sync::atomic::Ordering;

use super::*;

impl NativePanel {
    pub(crate) fn replace(
        &mut self,
        snapshot: Arc<PanelSnapshot>,
        editor_bases: &[EditorSnapshot],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        self.replace_with_sync(snapshot, editor_bases, None, &[], window, cx)
    }

    pub(crate) fn replace_with_sync(
        &mut self,
        snapshot: Arc<PanelSnapshot>,
        editor_bases: &[EditorSnapshot],
        synced_ui_seq: Option<u64>,
        rejected_ui_seqs: &[u64],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        snapshot.validate()?;
        if snapshot.revision < self.snapshot.revision {
            return Err("忽略已过期的插件面板。".into());
        }
        let newer_revision = snapshot.revision > self.snapshot.revision;
        let sync_cutoff = synced_ui_seq.unwrap_or(u64::MAX);
        let mut nodes = Vec::new();
        let Some(root) = snapshot.root.as_ref() else {
            return Err("插件面板缺少根节点。".into());
        };
        walk(root, &mut nodes);
        let ids: HashSet<_> = nodes.iter().map(|node| node.id).collect();
        let mut doc_revs = HashMap::with_capacity(self.documents.len());
        let pending_input: HashSet<_> = self
            .documents
            .iter()
            .filter_map(|(id, document)| {
                let (has_pending, doc_rev) = document.state.update(cx, |state, cx| {
                    let doc_rev = state.document_revision();
                    if state.marked_text_range(window, cx).is_some() {
                        return (true, doc_rev);
                    }
                    if document.is_synced_rev(doc_rev) {
                        return (false, doc_rev);
                    }
                    #[cfg(test)]
                    document
                        .fallback_compare_count
                        .set(document.fallback_compare_count.get() + 1);
                    let matches = value_matches_bytes(
                        state.value().as_ref(),
                        &document.snapshot.contents,
                        document.format,
                    );
                    if matches && !document.pending_rebase {
                        document.mark_synced_rev(doc_rev);
                    }
                    (!matches, doc_rev)
                });
                doc_revs.insert(*id, doc_rev);
                has_pending.then_some(*id)
            })
            .collect();
        let mut rebased = Vec::new();
        for (id, document) in &mut self.documents {
            // Change observers can run after this layout update, including after unbinding.
            document.unsaved |= pending_input.contains(id);
            document.live = false;
        }
        for node in &nodes {
            let Some(kind) = node.kind.as_ref() else {
                continue;
            };
            match kind {
                node::Kind::Editor(editor) => {
                    let format = EditorFormat::try_from(editor.format).unwrap_or(EditorFormat::Utf8);
                    if let Some(document) = self.documents.get_mut(&editor.document_id) {
                        document.live = true;
                        document.node_id = node.id;
                        document.label.clone_from(&node.accessibility_label);
                        document.read_only = editor.read_only;
                        let unharvested = pending_input.contains(&editor.document_id);
                        let retain = document.retains_local(editor, unharvested, editor_bases);
                        let same = editor.contents == document.snapshot.contents
                            && format == document.format;
                        if !retain
                            && editor.revision >= document.snapshot.revision
                            && (editor.revision > document.snapshot.revision || same)
                        {
                            let synced_rev = if !same {
                                let value = display_bytes(&editor.contents, format);
                                Some(document.state.update(cx, |state, cx| {
                                    let selection = state.selected_range();
                                    let start = value
                                        .floor_char_boundary(selection.start.min(value.len()));
                                    let end = value
                                        .floor_char_boundary(selection.end.min(value.len()))
                                        .max(start);
                                    state.set_value(value, window, cx);
                                    state.set_selected_range(start..end, cx);
                                    state.document_revision()
                                }))
                            } else {
                                doc_revs.get(&editor.document_id).copied()
                            };
                            document.format = format;
                            document.snapshot = initial_snapshot(editor);
                            document.pending_rebase = false;
                            if let Some(doc_rev) = synced_rev {
                                document.mark_synced_rev(doc_rev);
                            } else {
                                document.clear_synced_rev();
                            }
                            match self.save_mode {
                                PanelSaveMode::PluginManaged => {
                                    document.saved_contents = (editor.contents.clone(), format);
                                    document.unsaved = false;
                                }
                                PanelSaveMode::HostCommit => {
                                    if !document.unsaved {
                                        document.saved_contents = (editor.contents.clone(), format);
                                    } else {
                                        document.unsaved = document.snapshot.contents
                                            != document.saved_contents.0
                                            || document.format != document.saved_contents.1;
                                    }
                                }
                            }
                        } else if retain && editor.revision >= document.snapshot.revision {
                            if unharvested {
                                // Marked text and partial Hex stay native until a safe capture.
                                document.snapshot.revision = editor.revision;
                                document.pending_rebase = true;
                                document.clear_synced_rev();
                            } else {
                                document.snapshot.revision = editor
                                    .revision
                                    .checked_add(1)
                                    .ok_or("编辑器 revision 已溢出。")?;
                                rebased.push((node.id, document.snapshot.clone()));
                                document.pending_rebase = false;
                                if let Some(&doc_rev) = doc_revs.get(&editor.document_id) {
                                    document.mark_synced_rev(doc_rev);
                                } else {
                                    document.clear_synced_rev();
                                }
                            }
                        }
                    } else {
                        let state = editing::new_editor(window, cx);
                        let initial_doc_rev = state.update(cx, |state, cx| {
                            state.set_value(display_bytes(&editor.contents, format), window, cx);
                            state.document_revision()
                        });
                        let id = editor.document_id;
                        let subscription =
                            cx.subscribe_in(&state, window, move |this, _, event, window, cx| {
                                this.editor_event(id, event, window, cx);
                            });
                        let selection_seq = Rc::new(Cell::new(0));
                        let seq_for_observe = selection_seq.clone();
                        let last_sel = Cell::new((0usize, 0usize, false));
                        let selection_subscription = cx.observe(&state, move |_, editor, cx| {
                            let st = editor.read(cx);
                            let r = st.selected_range();
                            let cur = (r.start, r.end, st.is_selecting());
                            let prev = last_sel.get();
                            if cur == prev {
                                return;
                            }
                            last_sel.set(cur);
                            if r.is_empty() && prev.0 == prev.1 && cur.2 == prev.2 {
                                return;
                            }
                            if !r.is_empty() {
                                seq_for_observe.set(
                                    editing::NEXT_SELECTION_SEQ.fetch_add(1, Ordering::Relaxed),
                                );
                            }
                            cx.emit(PanelEvent::Edited);
                            cx.notify();
                        });
                        self.documents.insert(
                            id,
                            Document {
                                node_id: node.id,
                                label: node.accessibility_label.clone(),
                                state,
                                snapshot: initial_snapshot(editor),
                                saved_contents: (editor.contents.clone(), format),
                                format,
                                read_only: editor.read_only,
                                live: true,
                                unsaved: false,
                                pending_rebase: false,
                                last_synced_doc_rev: Cell::new(Some(SyncedDocRev {
                                    snapshot_revision: editor.revision,
                                    editor_doc_rev: initial_doc_rev,
                                    format,
                                })),
                                #[cfg(test)]
                                fallback_compare_count: Cell::new(0),
                                selection_seq,
                                _subscription: subscription,
                                _selection_subscription: selection_subscription,
                            },
                        );
                    }
                }
                node::Kind::VirtualTable(table) => {
                    if let Some(state) = self.tables.get_mut(&node.id) {
                        state.viewport.reconcile(
                            table,
                            newer_revision,
                            sync_cutoff,
                            rejected_ui_seqs,
                        );
                        state
                            .selected
                            .retain(|id| table.rows.iter().any(|row| &row.id == id));
                        if table.rows.is_empty() {
                            state.cursor = None;
                            state.anchor = None;
                        } else {
                            if state.cursor.is_some_and(|idx| idx >= table.rows.len()) {
                                state.cursor = None;
                            }
                            if state.anchor.is_some_and(|idx| idx >= table.rows.len()) {
                                state.anchor = None;
                            }
                        }
                    } else {
                        let filter =
                            cx.new(|cx| InputState::new(window, cx).placeholder("筛选此表格"));
                        let id = node.id;
                        let subscription =
                            cx.subscribe_in(&filter, window, move |this, _, event, window, cx| {
                                match event {
                                    InputEvent::PressEnter { .. } => {
                                        this.filter_table(id, window, cx)
                                    }
                                    InputEvent::Focus => {
                                        this.emit(id, ui_event::Event::Focus(true), cx)
                                    }
                                    InputEvent::Blur => {
                                        this.emit(id, ui_event::Event::Focus(false), cx)
                                    }
                                    _ => {}
                                }
                            });
                        let focus = cx.focus_handle();
                        let focused = cx.on_focus(&focus, window, move |this, _, cx| {
                            this.emit(id, ui_event::Event::Focus(true), cx)
                        });
                        let blurred = cx.on_blur(&focus, window, move |this, _, cx| {
                            this.emit(id, ui_event::Event::Focus(false), cx)
                        });
                        self.tables.insert(
                            id,
                            Table {
                                filter,
                                selected: vec![],
                                anchor: None,
                                cursor: None,
                                focus,
                                scroll: UniformListScrollHandle::new(),
                                horizontal: ScrollHandle::new(),
                                viewport: TableViewportTracker::new(table.viewport_revision),
                                _subscription: subscription,
                                _focus_subscriptions: vec![focused, blurred],
                            },
                        );
                    }
                }
                node::Kind::Canvas(model) => {
                    let entry = self.drawings.entry(node.id).or_insert_with(|| Drawing {
                        model: model.clone(),
                        prepared: None,
                        shaped_text: Rc::new(RefCell::new(canvas::CanvasShapedTextCache::default())),
                        images: Arc::new(Vec::new()),
                        error: None,
                        bounds: Rc::new(Cell::new(Bounds::default())),
                        focus: HashMap::new(),
                        dirty: true,
                        pixel_budget: 0,
                    });
                    if entry.model != *model {
                        entry.model = model.clone();
                        entry.prepared = None;
                        entry.shaped_text.borrow_mut().clear();
                        entry.images = Arc::new(Vec::new());
                        entry.dirty = true;
                        entry.error = None;
                    }
                    entry.focus.retain(|id, _| {
                        model
                            .hit_regions
                            .iter()
                            .any(|hit| hit.id == *id && hit.focusable)
                    });
                    for hit in model.hit_regions.iter().filter(|hit| hit.focusable) {
                        entry.focus.entry(hit.id).or_insert_with(|| {
                            let handle = cx.focus_handle();
                            let id = node.id;
                            let focused = cx.on_focus(&handle, window, move |this, _, cx| {
                                this.emit(id, ui_event::Event::Focus(true), cx)
                            });
                            let blurred = cx.on_blur(&handle, window, move |this, _, cx| {
                                this.cancel_pointer(cx);
                                this.emit(id, ui_event::Event::Focus(false), cx);
                            });
                            CanvasFocus {
                                handle,
                                _subscriptions: vec![focused, blurred],
                            }
                        });
                    }
                }
                node::Kind::Split(_) => {
                    self.geometry
                        .entry(node.id)
                        .or_insert_with(|| Rc::new(Cell::new(Bounds::default())));
                }
                _ => {}
            }
        }
        self.tables.retain(|id, _| ids.contains(id));
        self.drawings.retain(|id, _| ids.contains(id));
        self.geometry.retain(|id, _| ids.contains(id));
        if self.save_mode == PanelSaveMode::PluginManaged {
            for (id, document) in &mut self.documents {
                if !document.live
                    && !pending_input.contains(id)
                    && editor_bases.iter().any(|base| {
                        base.document_id == document.snapshot.document_id
                            && base.revision == document.snapshot.revision
                            && base.contents == document.snapshot.contents
                    })
                {
                    document.unsaved = false;
                }
            }
        }
        self.documents
            .retain(|_, document| document.live || document.unsaved);
        if self
            .recovery
            .is_some_and(|id| !self.documents.contains_key(&id))
        {
            self.recovery = None;
        }
        if self
            .focused_document
            .is_some_and(|id| !self.documents.contains_key(&id))
        {
            self.focused_document = None;
        }
        if newer_revision {
            self.overlays.retain_semantic(
                sync_cutoff,
                rejected_ui_seqs,
                self.snapshot.root.as_ref(),
                snapshot.root.as_ref(),
            );
        } else {
            self.overlays.prune(sync_cutoff, rejected_ui_seqs);
        }
        if let Some(capture) = self.capture
            && !self.drawings.get(&capture.node_id).is_some_and(|drawing| {
                drawing
                    .model
                    .hit_regions
                    .iter()
                    .any(|hit| hit.id == capture.hit_id && hit.capture_pointer)
            })
        {
            self.cancel_pointer(cx);
        }
        if self
            .resize
            .is_some_and(|resize| !ids.contains(&resize.node_id))
        {
            self.resize = None;
        }
        self.snapshot = snapshot;
        self.remember_visible_document();
        self.prepare_drawings(window, cx);
        for (node, editor) in rebased {
            if self
                .documents
                .get(&editor.document_id)
                .is_some_and(|document| !document.read_only)
            {
                self.emit(node, ui_event::Event::EditorChanged(editor), cx);
            }
        }
        cx.notify();
        Ok(())
    }

    pub(in crate::plugin_panel) fn prepare_drawings(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut visible = Vec::new();
        if let Some(root) = self.snapshot.root.as_ref() {
            self.visible_nodes(root, &mut visible);
        }
        let visible: HashSet<_> = visible.into_iter().collect();
        for (id, drawing) in &mut self.drawings {
            if !visible.contains(id) {
                drawing.prepared = None;
                drawing.shaped_text.borrow_mut().clear();
                drawing.images = Arc::new(Vec::new());
                drawing.dirty = true;
            }
        }
        let count = self
            .drawings
            .keys()
            .filter(|id| visible.contains(id))
            .count()
            .max(1);
        // All visible canvases in this panel share the same raster budget; inactive tabs
        // release their decoded PNGs instead of multiplying the per-canvas allocation limit.
        let pixel_budget = canvas::PANEL_PIXEL_BUDGET / count;
        for (id, drawing) in &mut self.drawings {
            if visible.contains(id) && drawing.pixel_budget != pixel_budget {
                drawing.pixel_budget = pixel_budget;
                drawing.dirty = true;
            }
        }
        let mut pending_images = Vec::new();
        for (&id, drawing) in &mut self.drawings {
            if !drawing.dirty || !visible.contains(&id) {
                continue;
            }
            match canvas::prepare_canvas(&drawing.model, pixel_budget) {
                Ok(prepared) => {
                    let has_images = prepared.image_count > 0;
                    drawing.prepared = Some(Arc::new(prepared));
                    drawing.shaped_text.borrow_mut().clear();
                    drawing.images = Arc::new(Vec::new());
                    drawing.error = None;
                    if has_images {
                        pending_images.push((id, drawing.model.clone()));
                    } else {
                        drawing.dirty = false;
                    }
                }
                Err(error) => {
                    drawing.prepared = None;
                    drawing.shaped_text.borrow_mut().clear();
                    drawing.images = Arc::new(Vec::new());
                    drawing.error = Some(error);
                    drawing.dirty = false;
                }
            }
        }
        if self.image_task.is_some() || pending_images.is_empty() {
            return;
        }
        let decode = cx.background_executor().spawn(async move {
            pending_images
                .into_iter()
                .map(|(id, model)| {
                    let result = canvas::decode_canvas_images(&model, pixel_budget);
                    (id, model, result)
                })
                .collect::<Vec<_>>()
        });
        self.image_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = decode.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.image_task = None;
                let mut visible = Vec::new();
                if let Some(root) = this.snapshot.root.as_ref() {
                    this.visible_nodes(root, &mut visible);
                }
                for (id, model, result) in result {
                    if let Some(drawing) = this.drawings.get_mut(&id)
                        && drawing.model == model
                        && drawing.pixel_budget == pixel_budget
                        && visible.contains(&id)
                    {
                        drawing.dirty = false;
                        match result {
                            Ok(images) => {
                                drawing.images = Arc::new(images);
                                drawing.error = None;
                            }
                            Err(error) => {
                                drawing.prepared = None;
                                drawing.shaped_text.borrow_mut().clear();
                                drawing.images = Arc::new(Vec::new());
                                drawing.error = Some(error);
                            }
                        }
                    }
                }
                // Coalesce patches received during this one background job. Never spawn an
                // unbounded queue of decode jobs or install images for a replaced canvas.
                this.prepare_drawings(window, cx);
                cx.notify();
            });
        }));
    }

    pub(in crate::plugin_panel) fn visible_nodes(&self, node: &Node, output: &mut Vec<u64>) {
        output.push(node.id);
        let Some(kind) = node.kind.as_ref() else {
            return;
        };
        match kind {
            node::Kind::Row(container)
            | node::Kind::Column(container)
            | node::Kind::ScrollColumn(container) => {
                for child in &container.children {
                    self.visible_nodes(child, output);
                }
            }
            node::Kind::Split(split) => {
                if let Some(first) = split.first.as_ref() {
                    self.visible_nodes(first, output);
                }
                if let Some(second) = split.second.as_ref() {
                    self.visible_nodes(second, output);
                }
            }
            node::Kind::Tabs(tabs) => {
                let active = self.overlays.latest_tab(node.id).unwrap_or(tabs.active);
                if let Some(child) = tabs
                    .tabs
                    .iter()
                    .filter_map(|tab| tab.content.as_ref())
                    .find(|node| node.id == active)
                {
                    self.visible_nodes(child, output);
                }
            }
            _ => {}
        }
    }
}
