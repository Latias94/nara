use super::*;
#[derive(Debug)]
struct ColumnLayout {
    type_hash: u64,
    schema_hash: [u8; 32],
    row_count: usize,
    data_start: usize,
    data_end: usize,
}

/// Wire metadata shared by every visit and subtree cursor for a resident asset.
#[derive(Debug)]
pub(crate) struct SceneLayout {
    pub(crate) bytes: Arc<[u8]>,
    pub(crate) assets: Vec<AssetProductRef>,
    pub(crate) deferred_assets: Vec<AssetProductRef>,
    entities: Vec<EntityRow>,
    order: Vec<usize>,
    columns: Vec<ColumnLayout>,
    animation_targets: Arc<AnimationTargetBindings>,
}

impl SceneLayout {
    pub(crate) fn parse<E: From<CookedSceneError>>(
        bytes: Arc<[u8]>,
        inspect: impl FnOnce(&CookedScene<'_>) -> Result<(), E>,
    ) -> Result<Self, E> {
        let scene = CookedScene::parse(&bytes)?;
        inspect(&scene)?;
        let CookedRows {
            assets,
            deferred_assets,
            entities,
            columns,
            animation_targets,
        } = scene.rows;
        let order = wire::hierarchy_order(
            entities.len(),
            |slot| entities[slot].parent,
            |slot| CookedSceneError::HierarchyCycle(entities[slot].id),
        )?;
        let columns = columns
            .into_iter()
            .map(|col| {
                let data_start = bytes.len() - col.remaining_at_start;
                ColumnLayout {
                    type_hash: col.type_hash,
                    schema_hash: col.schema_hash,
                    row_count: col.row_count,
                    data_start,
                    data_end: data_start + col.data().len(),
                }
            })
            .collect();
        Ok(Self {
            bytes,
            assets,
            deferred_assets,
            entities,
            order,
            columns,
            animation_targets,
        })
    }
}

struct RowSelection {
    root: Option<EntityUuid>,
    suppressed: BTreeSet<EntityUuid>,
    keep: Vec<bool>,
    remap: Vec<Option<usize>>,
    rows: Vec<EntityRow>,
    ids: BTreeSet<EntityUuid>,
    scanned: usize,
}

impl RowSelection {
    // Parent-first selection, stable wire-order compaction, then forward parent references.
    fn advance(&mut self, layout: &SceneLayout) {
        let n = layout.entities.len();
        let i = self.scanned % n;
        match self.scanned / n {
            0 => {
                let slot = layout.order[i];
                let row = layout.entities[slot];
                self.keep[slot] = !self.suppressed.contains(&row.id)
                    && (Some(row.id) == self.root
                        || row.parent.map_or(self.root.is_none(), |p| self.keep[p]));
            }
            1 if self.keep[i] => {
                self.remap[i] = Some(self.rows.len());
                self.rows.push(layout.entities[i]);
                self.ids.insert(layout.entities[i].id);
            }
            2 => {
                if let Some(slot) = self.remap[i] {
                    self.rows[slot].parent = layout.entities[i].parent.and_then(|p| self.remap[p]);
                }
            }
            _ => {}
        }
        self.scanned += 1;
    }
}

enum ActiveColumnState {
    Typed {
        entry: registry::Entry,
        decoder: Box<dyn registry::IncrementalColumnDecoder>,
    },
    Skipped {
        type_hash: u64,
        surviving_rows: usize,
    },
}

struct ActiveColumnCursor {
    column_index: usize,
    byte_offset: usize,
    decoded_rows: usize,
    previous_entity: Option<usize>,
    state: ActiveColumnState,
}

pub(crate) enum IncrementalPrepareStep {
    InProgress {
        decoded_columns: usize,
        total_columns: usize,
        decoded_rows: usize,
        total_rows: usize,
        columns_done: usize,
        rows_done: usize,
    },
    Complete {
        prepared: PreparedScene<'static>,
        columns_done: usize,
        rows_done: usize,
    },
}

/// Resumable, 100% off-world column/row decoder producing an owned [`PreparedScene<'static>`]
/// across multiple frames under a shared [`crate::SceneWorkBudget`] without spawning any ECS
/// entities until atomic publish.
pub(crate) struct IncrementalScenePrepare {
    layout: Arc<SceneLayout>,
    selection: RowSelection,
    entries: Vec<Option<registry::Entry>>,
    next_column: usize,
    active_column: Option<ActiveColumnCursor>,
    ready_columns: Vec<Box<dyn registry::ReadyColumn>>,
    skipped: SkippedColumns,
    total_rows: usize,
    decoded_rows: usize,
}

impl IncrementalScenePrepare {
    pub(crate) fn new(
        layout: Arc<SceneLayout>,
        registry: &CookedRegistry,
        unknown: UnknownComponentPolicy,
        suppressed: BTreeSet<EntityUuid>,
        root: Option<EntityUuid>,
    ) -> Result<Self, CookedSceneError> {
        let n = layout.entities.len();
        let entries = layout
            .columns
            .iter()
            .map(|col| registry.lookup_column_entry(col.type_hash, &col.schema_hash, unknown))
            .collect::<Result<_, _>>()?;
        let total_rows = 3 * n + layout.columns.iter().map(|c| c.row_count).sum::<usize>();
        Ok(Self {
            layout,
            entries,
            selection: RowSelection {
                root,
                suppressed,
                keep: vec![false; n],
                remap: vec![None; n],
                rows: Vec::new(),
                ids: BTreeSet::new(),
                scanned: 0,
            },
            next_column: 0,
            active_column: None,
            ready_columns: Vec::new(),
            skipped: SkippedColumns::default(),
            total_rows,
            decoded_rows: 0,
        })
    }

    pub(crate) fn progress(&self) -> (usize, usize, usize, usize) {
        (
            self.next_column,
            self.layout.columns.len(),
            self.decoded_rows,
            self.total_rows,
        )
    }

    pub(crate) fn step(
        &mut self,
        max_columns: usize,
        max_rows: usize,
        should_stop: &mut impl FnMut() -> bool,
    ) -> Result<IncrementalPrepareStep, CookedSceneError> {
        let mut columns_done = 0usize;
        let mut rows_done = 0usize;

        while self.selection.scanned < self.layout.entities.len() * 3 {
            if rows_done >= max_rows || (rows_done > 0 && should_stop()) {
                return Ok(IncrementalPrepareStep::InProgress {
                    decoded_columns: 0,
                    total_columns: self.layout.columns.len(),
                    decoded_rows: self.decoded_rows,
                    total_rows: self.total_rows,
                    columns_done,
                    rows_done,
                });
            }
            self.selection.advance(&self.layout);
            self.decoded_rows += 1;
            rows_done += 1;
        }
        while self.next_column < self.layout.columns.len() {
            if self.active_column.is_none() {
                if columns_done >= max_columns
                    || rows_done >= max_rows
                    || ((columns_done > 0 || rows_done > 0) && should_stop())
                {
                    break;
                }
                let plan = &self.layout.columns[self.next_column];
                let state = match &self.entries[self.next_column] {
                    Some(entry) => {
                        let capacity = plan.row_count.min(self.selection.rows.len());
                        ActiveColumnState::Typed {
                            entry: entry.clone(),
                            decoder: entry.create_builder(capacity)?,
                        }
                    }
                    None => ActiveColumnState::Skipped {
                        type_hash: plan.type_hash,
                        surviving_rows: 0,
                    },
                };
                self.active_column = Some(ActiveColumnCursor {
                    column_index: self.next_column,
                    byte_offset: 0,
                    decoded_rows: 0,
                    previous_entity: None,
                    state,
                });
            }

            let mut finished_column = false;
            if let Some(cursor) = &mut self.active_column {
                let plan = &self.layout.columns[cursor.column_index];
                let col_bytes = &self.layout.bytes[plan.data_start..plan.data_end];
                while cursor.decoded_rows < plan.row_count {
                    if rows_done >= max_rows || (rows_done > 0 && should_stop()) {
                        break;
                    }
                    // Charge the attempt even when the row header or payload is malformed.
                    self.decoded_rows += 1;
                    let mut reader = Reader::new(&col_bytes[cursor.byte_offset..]);
                    let entity_slot = reader.read_u32()? as usize;
                    let payload_size = reader.read_u32()? as usize;
                    if entity_slot >= self.layout.entities.len()
                        || cursor
                            .previous_entity
                            .is_some_and(|prev| prev >= entity_slot)
                    {
                        return Err(CookedSceneError::Format(
                            "invalid column entity order or index",
                        ));
                    }
                    let payload = reader.take(payload_size)?;
                    cursor.byte_offset += wire::COLUMN_ROW_HEADER_LEN + payload_size;
                    cursor.previous_entity = Some(entity_slot);
                    cursor.decoded_rows += 1;
                    rows_done += 1;

                    if let Some(target_slot) = self.selection.remap[entity_slot] {
                        match &mut cursor.state {
                            ActiveColumnState::Typed { entry, decoder } => {
                                entry.decode_filtered_row(
                                    &self.layout.entities,
                                    &self.layout.assets,
                                    &self.layout.deferred_assets,
                                    registry::FilteredRowTarget {
                                        wire_slot: entity_slot,
                                        target_slot,
                                        payload,
                                    },
                                    decoder.as_mut(),
                                )?;
                            }
                            ActiveColumnState::Skipped {
                                type_hash,
                                surviving_rows,
                            } => {
                                self.skipped
                                    .rows
                                    .entry(target_slot)
                                    .or_default()
                                    .push(*type_hash);
                                *surviving_rows += 1;
                            }
                        }
                    }
                }
                if cursor.decoded_rows == plan.row_count {
                    if cursor.byte_offset != col_bytes.len() {
                        return Err(CookedSceneError::Format("unexpected trailing bytes"));
                    }
                    finished_column = true;
                }
            }

            if finished_column {
                let cursor = self.active_column.take().expect("active column");
                match cursor.state {
                    ActiveColumnState::Typed { decoder, .. } => {
                        self.ready_columns.push(decoder.finish());
                    }
                    ActiveColumnState::Skipped {
                        type_hash,
                        surviving_rows,
                    } => {
                        if surviving_rows > 0 {
                            self.skipped.summary.push(SkippedComponent {
                                type_hash,
                                row_count: surviving_rows,
                            });
                        }
                    }
                }
                self.next_column += 1;
                columns_done += 1;
            } else {
                break;
            }
        }

        if self.next_column < self.layout.columns.len() {
            return Ok(IncrementalPrepareStep::InProgress {
                decoded_columns: self.next_column,
                total_columns: self.layout.columns.len(),
                decoded_rows: self.decoded_rows,
                total_rows: self.total_rows,
                columns_done,
                rows_done,
            });
        }

        let filtered_bindings = Arc::new(filter_animation_targets(
            &self.layout.animation_targets,
            &self.selection.ids,
        ));
        let prepared = PreparedScene {
            columns: std::mem::take(&mut self.ready_columns),
            skipped: std::mem::take(&mut self.skipped),
            entities: Cow::Owned(std::mem::take(&mut self.selection.rows)),
            by_id: None,
            animation_targets: Arc::clone(&filtered_bindings),
            implicit_origin_roots: None,
        };
        if !filtered_bindings.validate(|owner| {
            prepared
                .row(owner)
                .is_some_and(|row| row.get::<crate::components::AnimationSource>().is_some())
        }) {
            return Err(CookedSceneError::Format(
                "animation binding owner has no animation source",
            ));
        }
        Ok(IncrementalPrepareStep::Complete {
            prepared,
            columns_done,
            rows_done,
        })
    }
}

#[cfg(all(test, feature = "runtime"))]
#[test]
fn large_inbound_layout_charges_selection_and_skipped_wire_rows() {
    const N: usize = 60_000;
    let mut bytes = Vec::with_capacity(N * 8);
    let entities: Vec<_> = (0..N)
        .map(|i| {
            bytes.extend_from_slice(&(i as u32).to_le_bytes());
            bytes.extend_from_slice(&0u32.to_le_bytes());
            EntityRow {
                id: EntityUuid::try_from_bytes(((i + 1) as u128).to_be_bytes()).unwrap(),
                parent: None,
            }
        })
        .collect();
    let root = entities[N - 1].id;
    let layout = Arc::new(SceneLayout {
        bytes: bytes.into(),
        entities,
        order: (0..N).collect(),
        assets: Vec::new(),
        deferred_assets: Vec::new(),
        animation_targets: Arc::default(),
        columns: vec![ColumnLayout {
            type_hash: 0,
            schema_hash: [0; 32],
            row_count: N,
            data_start: 0,
            data_end: N * 8,
        }],
    });
    let mut cursor = IncrementalScenePrepare::new(
        layout,
        &CookedRegistry::new(),
        UnknownComponentPolicy::Skip,
        BTreeSet::new(),
        Some(root),
    )
    .unwrap();
    for expected in 1..=3 {
        assert!(matches!(
            cursor.step(1, N, &mut || false).unwrap(),
            IncrementalPrepareStep::InProgress {
                rows_done: N,
                columns_done: 0,
                ..
            }
        ));
        assert_eq!(cursor.progress().2, expected * N);
    }
    assert!(matches!(
        cursor.step(1, 1, &mut || false).unwrap(),
        IncrementalPrepareStep::InProgress {
            rows_done: 1,
            columns_done: 0,
            ..
        }
    ));
    let IncrementalPrepareStep::Complete {
        prepared,
        rows_done,
        ..
    } = cursor.step(1, N, &mut || false).unwrap()
    else {
        panic!("cursor did not finish")
    };
    assert_eq!(rows_done, N - 1);
    assert_eq!(prepared.rows().len(), 1);
    assert_eq!(prepared.rows().next().unwrap().id(), root);
}
