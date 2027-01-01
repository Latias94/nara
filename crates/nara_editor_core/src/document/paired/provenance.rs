use super::*;

impl DocumentWorkspace {
    /// Queries compact or opt-in field-level prefab provenance for an open document with strict
    /// pagination and wire byte-budget enforcement.
    pub fn query_prefab_provenance(
        &self,
        query: &nara_dev_protocol::editor_ipc::QueryPrefabProvenanceWire,
    ) -> Result<
        nara_dev_protocol::editor_ipc::PrefabProvenanceReplyWire,
        (nara_dev_protocol::editor_ipc::EditorIpcErrorCode, String),
    > {
        use nara_dev_protocol::editor_ipc::{
            ComponentProvenanceWire, EditorIpcErrorCode, EntityPrefabProvenanceWire,
            FieldLayerContributionWire, PrefabEdgeKindWire, PrefabGraphEdgeWire,
            PrefabProvenanceReplyWire,
        };
        use nara_scene::authoring::prefab::{
            ExpandOptions, PrefabEdgeKind, expand_prefab_variant_for_editor_with_options,
            expand_prefabs_for_editor_with_options,
        };

        let (limit, max_bytes) = query.validate_bounds().map_err(|code| {
            (
                code,
                "Invalid limit or max_bytes for prefab provenance query".to_owned(),
            )
        })?;
        let session = self.sessions.get(&query.document_id).ok_or_else(|| {
            (
                EditorIpcErrorCode::NotFound,
                format!("Document {} is not open", query.document_id),
            )
        })?;

        let mut reply = PrefabProvenanceReplyWire {
            document_id: query.document_id,
            prefab_chains: Vec::new(),
            entities: Vec::new(),
            total_entities: 0,
            next_cursor: None,
            truncated: false,
        };
        let scene = &session.document.scene;
        let detailed;
        let expanded = if query.include_field_provenance {
            let load = |asset| {
                self.sources
                    .get(&asset)
                    .and_then(|id| self.sessions.get(id))
                    .map(|tab| &tab.document.scene)
                    .or_else(|| session.prefabs.get(&asset))
                    .cloned()
                    .ok_or_else(|| format!("missing prefab {asset}"))
            };
            let options = ExpandOptions::default().with_field_provenance(true);
            let catalog = session.registry.draft_catalog();
            let result = if scene.variant.is_some() {
                let asset = session
                    .asset_id
                    .or_else(|| self.source_asset(scene.id))
                    .or_else(|| AssetId::try_from_uuid(scene.id.as_uuid()).ok())
                    .ok_or_else(|| {
                        (
                            EditorIpcErrorCode::Internal,
                            "invalid document UUID for variant resolution".to_owned(),
                        )
                    })?;
                expand_prefab_variant_for_editor_with_options(asset, scene, catalog, options, load)
            } else if scene.entities.iter().any(|r| r.prefab.is_some()) {
                expand_prefabs_for_editor_with_options(scene, catalog, options, load)
            } else {
                return Ok(reply);
            };
            detailed = result.map_err(|err| (EditorIpcErrorCode::Internal, err.to_string()))?;
            &detailed
        } else if let Some(expanded) = session.expanded_scene() {
            expanded
        } else {
            return Ok(reply);
        };

        let variant_root = scene.variant.as_ref().and_then(|_| {
            expanded
                .document
                .entities
                .iter()
                .find(|row| row.parent.is_none())
                .map(|row| row.id)
        });
        let matching_ids: Vec<_> = expanded
            .provenance
            .keys()
            .chain(expanded.entity_chains.keys())
            .copied()
            .filter(|id| query.entity.is_none_or(|target| *id == target))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        reply.total_entities = matching_ids.len() as u32;
        let start = (query.cursor as usize).min(matching_ids.len());

        let map_kind = |kind: PrefabEdgeKind| match kind {
            PrefabEdgeKind::Variant => PrefabEdgeKindWire::Variant,
            PrefabEdgeKind::Mount => PrefabEdgeKindWire::Mount,
        };

        // Track an upper bound on serialized JSON bytes incrementally so pagination stays O(N)
        // instead of re-serializing the full reply on every entity. Only invoke exact
        // `encoded_json_bytes()` when the running bound reaches `max_bytes`.
        const CURSOR_AND_TRUNCATED_OVERHEAD: usize = 40;
        let mut running_bytes = reply
            .encoded_json_bytes()
            .saturating_add(CURSOR_AND_TRUNCATED_OVERHEAD);
        let mut next_index = start;
        for &entity_id in matching_ids[start..].iter().take(limit as usize) {
            let origin = expanded.provenance.get(&entity_id);
            let prefab_root = origin.map(|o| o.instance).or(variant_root);
            let prefab_asset = origin
                .and_then(|o| {
                    expanded
                        .mount_chain(o.instance, &o.child_path)
                        .first()
                        .map(|&(_, asset)| asset)
                })
                .or_else(|| {
                    expanded
                        .chain(entity_id)
                        .and_then(|edges| edges.first())
                        .map(|edge| edge.to)
                })
                .or_else(|| scene.variant.as_ref().map(|v| v.base_prefab));
            let child_path = if let Some(origin) = origin {
                origin.child_path.clone()
            } else if Some(entity_id) == variant_root {
                Vec::new()
            } else {
                vec![entity_id]
            };

            let prev_chains_len = reply.prefab_chains.len();
            let mut added_chain_bytes = 0usize;
            let prefab_chain_id = expanded.chain(entity_id).map(|edges| {
                let wire_edges: Vec<PrefabGraphEdgeWire> = edges
                    .iter()
                    .map(|e| PrefabGraphEdgeWire {
                        from: e.from,
                        to: e.to,
                        kind: map_kind(e.kind),
                    })
                    .collect();
                if let Some(pos) = reply
                    .prefab_chains
                    .iter()
                    .position(|existing| existing == &wire_edges)
                {
                    pos as u32
                } else {
                    let encoded_len =
                        PrefabProvenanceReplyWire::encoded_chain_json_bytes(&wire_edges);
                    added_chain_bytes = if prev_chains_len == 0 {
                        encoded_len.saturating_add(20)
                    } else {
                        encoded_len.saturating_add(1)
                    };
                    let id = reply.prefab_chains.len() as u32;
                    reply.prefab_chains.push(wire_edges);
                    id
                }
            });

            let mut field_provenance = BTreeMap::new();
            if query.include_field_provenance
                && let Some(components) = expanded.entity_field_provenance(entity_id)
            {
                for (comp_id, prov) in components {
                    if let Some(filter) = &query.component
                        && comp_id.as_str() != filter.as_str()
                    {
                        continue;
                    }
                    let fields = prov
                        .fields
                        .iter()
                        .map(|(field_key, contribs)| {
                            (
                                field_key.clone(),
                                contribs
                                    .iter()
                                    .map(|c| FieldLayerContributionWire {
                                        asset: c.asset,
                                        kind: map_kind(c.kind),
                                        address: c.address.clone(),
                                        overridden: c.overridden,
                                    })
                                    .collect(),
                            )
                        })
                        .collect();
                    field_provenance.insert(
                        comp_id.as_str().to_owned(),
                        ComponentProvenanceWire { fields },
                    );
                }
            }

            let entry = EntityPrefabProvenanceWire {
                entity: entity_id,
                prefab_root,
                prefab_asset,
                child_path,
                prefab_chain_id,
                override_count: expanded.override_count(entity_id),
                field_provenance,
            };
            let entry_bytes = entry.encoded_json_bytes().saturating_add(1);
            reply.entities.push(entry);
            let remaining_after = next_index + 1 < matching_ids.len();
            reply.next_cursor = remaining_after.then_some((next_index + 1) as u32);
            reply.truncated = remaining_after;

            let candidate_bytes = running_bytes
                .saturating_add(added_chain_bytes)
                .saturating_add(entry_bytes);
            if candidate_bytes > max_bytes as usize {
                let exact = reply.encoded_json_bytes();
                if exact > max_bytes as usize {
                    reply.entities.pop();
                    reply.prefab_chains.truncate(prev_chains_len);
                    if reply.entities.is_empty() {
                        return Err((
                            EditorIpcErrorCode::PayloadTooLarge,
                            format!(
                                "Single provenance record exceeds max_bytes={max_bytes}; narrow by entity/component or increase max_bytes"
                            ),
                        ));
                    }
                    reply.next_cursor = Some(next_index as u32);
                    reply.truncated = true;
                    break;
                }
                running_bytes = exact.saturating_add(CURSOR_AND_TRUNCATED_OVERHEAD);
            } else {
                running_bytes = candidate_bytes;
            }
            next_index += 1;
        }
        Ok(reply)
    }
}
