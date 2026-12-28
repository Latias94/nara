use super::*;
use fret_core::behaviors::LogicalFocusRow;
impl<K: Clone + Hash + Eq> UiCollection<K> {
    /// Pass the viewport's scroll offset or an explicit absolute scroll position.
    /// The presenter runs only for newly materialized or changed row content.
    pub fn project<S: UiCollectionSource<Key = K>>(
        &mut self,
        doc: &mut UiDocument,
        source: &S,
        offset: f64,
        present: impl FnMut(&K, S::Row) -> String,
    ) -> Result<CollectionFrame, UiCollectionError> {
        self.window(doc, source, offset, present, None)
    }
    pub(super) fn window<S: UiCollectionSource<Key = K>>(
        &mut self,
        doc: &mut UiDocument,
        source: &S,
        mut offset: f64,
        mut present: impl FnMut(&K, S::Row) -> String,
        jump: Option<(&K, u64)>,
    ) -> Result<CollectionFrame, UiCollectionError> {
        if !self.live(doc) {
            return Err(UiCollectionError::InvalidOwner);
        }
        if !offset.is_finite() {
            return Err(UiCollectionError::InvalidGeometry);
        }
        let revision = source.revision();
        let total = source.len();
        let axis = self.axis(total)?;
        let lanes = self.config.lanes;
        let height = self.config.viewport;
        let reset = self
            .revision
            .is_none_or(|r| r.generation != revision.generation);
        let reordered = !reset && self.revision.is_some_and(|r| r.order != revision.order);
        let mut recovery = None;
        if jump.is_none() && self.pending.is_none() {
            if reordered && let Some(anchor) = &self.anchor {
                offset = anchor.restore(
                    &axis,
                    height,
                    source.index_of(&anchor.key).map(|i| i / lanes),
                );
            }
            if self.scope(doc).is_some()
                && let Some(index) = self.recovery(doc, source, reordered)
            {
                recovery = source.key_at(index);
                offset = axis
                    .scroll_to_index_with_insets(
                        index,
                        ScrollAlign::Nearest,
                        offset,
                        height,
                        self.config.insets,
                    )
                    .ok_or(UiCollectionError::InvalidGeometry)?;
            }
        }
        // Exactly one origin pin keeps Fret's logical request live across recycling.
        let pin = self.focused_key(doc).and_then(|key| source.index_of(&key));
        let frame = axis.begin_frame(offset, height, ScrollAnchor::Start);
        let plan = axis.plan(
            &frame,
            self.config.overscan,
            &self.config.sticky_headers,
            pin.as_slice(),
        );
        let mut stats = CollectionFrame {
            total,
            visible: plan.visible.len(),
            first_visible: plan.visible.clone().next(),
            pinned: plan.pinned_indices.len(),
            offset: plan.scroll_offset,
            full_rebuilds: usize::from(reset),
            ..Default::default()
        };
        let mut rows = Vec::new();
        let mut seen = HashSet::new();
        for index in plan.indices() {
            let key = source.key_at(index).ok_or(UiCollectionError::InvalidKey)?;
            if !seen.insert(key.clone()) || source.index_of(&key) != Some(index) {
                return Err(UiCollectionError::InvalidKey);
            }
            let rev = source.row_revision(&key);
            let retained = self.resident.get(&key).filter(|_| {
                !reset
                    && self
                        .pool
                        .slot_token(&key)
                        .and_then(|t| self.pool.resolve_slot(doc.tree(), &key, t))
                        .is_some()
            });
            let label = if retained.is_none_or(|r| r.revision != rev) {
                stats.projected += 1;
                Some(present(&key, source.project(index, &key)?))
            } else {
                None
            };
            let logical = jump
                .filter(|(k, _)| *k == &key)
                .map(|(_, id)| id)
                .or_else(|| retained.map(|r| r.logical))
                .unwrap_or_else(identity);
            rows.push((
                key,
                pool::Resident {
                    index,
                    revision: rev,
                    logical,
                },
                label,
            ));
        }
        if stats.projected == 0
            && !reset
            && !reordered
            && jump.is_none()
            && recovery.is_none()
            && self.config.sticky_headers.is_empty()
            && rows.len() == self.pool.len()
        {
            stats.mounted = self.pool.len();
            return self.finish_frame(doc, source, &axis, stats, None, false);
        }
        doc.capture_row_actions();
        let action = doc
            .data_mut()
            .action_interner_mut()
            .intern("collection.activate");
        let tree = doc.focus_tree();
        if reset {
            self.pool.reconcile(tree, [], |_, _| {});
        }
        tree.node_mut(self.canvas)
            .and_then(|mut n| n.edit_style(|s| s.height = Length::Px(axis.total_size() as f32)))
            .map_err(|_| UiCollectionError::InvalidOwner)?;
        let mut sem = tree
            .authored_semantics(self.owner)
            .cloned()
            .unwrap_or_default();
        sem.role = SemanticsRole::ListBox;
        sem.size_of_set = Some(total);
        tree.node_mut(self.owner)
            .and_then(|mut n| n.set_semantics(Some(sem)))
            .map_err(|_| UiCollectionError::InvalidOwner)?;
        self.pool.reconcile(
            tree,
            rows.iter().map(|(k, ..)| k.clone()),
            |tree, change| {
                if let PoolChange::Bind { node, previous, .. } = change {
                    if previous.is_some() {
                        stats.recycled += 1;
                    }
                    if tree.parent(node) != Some(self.canvas) {
                        tree.append_child(self.canvas, node)
                            .expect("live pool parent");
                    }
                    tree.set_click_action(node, Some(action));
                }
            },
        );
        self.resident.clear();
        let mut order = Vec::with_capacity(rows.len());
        for (key, row, label) in rows {
            let index = row.index;
            let node = self
                .pool
                .set_item_semantics(
                    tree,
                    &key,
                    SemanticsRole::Option,
                    Some((index, total)),
                    None,
                )
                .ok_or(UiCollectionError::InvalidOwner)?;
            if let Some(label) = label {
                let mut sem = tree.authored_semantics(node).cloned().unwrap_or_default();
                sem.label = Some(label.clone().into());
                sem.actions
                    .insert(SemanticsActions::ACTIVATE | SemanticsActions::FOCUS);
                tree.node_mut(node)
                    .and_then(|mut n| n.set_semantics(Some(sem)))
                    .map_err(|_| UiCollectionError::InvalidOwner)?;
                if let Some(&text) = tree.children(node).first() {
                    tree.set_text_authoritative(text, label)
                        .map_err(|_| UiCollectionError::InvalidOwner)?;
                } else {
                    let mut text_style = NodeStyle::default();
                    text_style.text_color = self.config.text_color;
                    tree.spawn_child(node, NodeKind::Text(label.into()), text_style)
                        .map_err(|_| UiCollectionError::InvalidOwner)?;
                }
                stats.presenter_writes += 1;
            }
            let top = plan.sticky.filter(|h| h.index == index).map_or_else(
                || axis.prefix(index / lanes),
                |h| plan.scroll_offset + h.offset,
            );
            tree.node_mut(node)
                .and_then(|mut n| {
                    n.edit_style(|s| {
                        s.position = Position::Absolute;
                        s.padding =
                            fret_core::layout::EdgeInsets::all(Length::Px(self.config.padding));
                        s.focus_mode = FocusMode::All;
                        s.height = Length::Px(self.config.row_height as f32);
                        s.width = Length::Percent(100. / lanes as f32);
                        s.inset.top = Length::Px(top as f32);
                        s.inset.start =
                            Length::Percent(100. * (index % lanes) as f32 / lanes as f32);
                    })
                })
                .map_err(|_| UiCollectionError::InvalidOwner)?;
            tree.set_logical_focus_row(
                node,
                self.owner,
                LogicalFocusRow {
                    key: row.logical.to_string().into(),
                    index,
                    parent: None,
                },
            );
            order.push(node);
            self.resident.insert(key, row);
        }
        if tree.children(self.canvas) != order {
            tree.reorder_children(self.canvas, &order)
                .map_err(|_| UiCollectionError::InvalidOwner)?;
        }
        let registry = &mut doc.inner.collections;
        registry.rows.retain(|_, r| r.collection != self.id);
        for (key, node) in self.pool.slots() {
            let row = &self.resident[key];
            registry.rows.insert(
                node,
                pool::MountedRow {
                    collection: self.id,
                    logical: row.logical,
                    slot: self
                        .pool
                        .slot_token(key)
                        .ok_or(UiCollectionError::StaleLease)?,
                    generation: revision.generation,
                    revision: row.revision,
                    endpoint: (self.config.window, self.config.seat),
                    scope: self.config.scope,
                },
            );
        }
        stats.mounted = self.pool.len();
        self.finish_frame(doc, source, &axis, stats, recovery, reset || reordered)
    }
    fn finish_frame(
        &mut self,
        doc: &mut UiDocument,
        source: &impl UiCollectionSource<Key = K>,
        axis: &VirtualAxis,
        stats: CollectionFrame,
        recovery: Option<K>,
        measure: bool,
    ) -> Result<CollectionFrame, UiCollectionError> {
        self.revision = Some(source.revision());
        let height = self.config.viewport;
        let lanes = self.config.lanes;
        self.anchor = stats.first_visible.and_then(|index| {
            Some(ReadingAnchor::capture(
                axis,
                stats.offset,
                height,
                ScrollAnchor::Start,
                index / lanes,
                source.key_at(index)?,
            ))
        });
        doc.inner
            .collections
            .frames
            .insert(self.id, (self.owner, stats));
        if measure {
            doc.settle_collection()?;
        }
        let _ = doc
            .focus_tree()
            .set_scroll_offset_for_reveal_f64(self.owner, [0., stats.offset]);
        if let Some(key) = recovery {
            doc.settle_collection()?;
            self.restore(doc, &key);
        }
        Ok(stats)
    }
}
