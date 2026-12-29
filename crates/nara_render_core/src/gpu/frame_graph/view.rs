use super::*;

impl ViewGraph<'_> {
    /// Whether a compiled submission pass publishes this texture before destination recording.
    pub fn has_submission_texture(&self, key: GraphResourceKey) -> bool {
        self.submission.is_some_and(|plan| plan.has_texture(key))
    }

    pub fn has_submission_textures(&self) -> bool {
        self.submission.is_some_and(|plan| !plan.is_empty())
    }

    /// Imports a published texture as a read-only input to this destination's graph.
    pub fn submission_texture(&mut self, key: GraphResourceKey) -> Option<GraphTextureHandle> {
        if !self.has_submission_texture(key) {
            return None;
        }
        let resource = if let Some(&(_, resource)) =
            self.submission_textures.iter().find(|entry| entry.0 == key)
        {
            resource
        } else {
            let resource = self.graph.import_read_only(key.name);
            self.submission_textures.push((key, resource));
            resource
        };
        Some(GraphTextureHandle { resource, key })
    }

    /// Declares a group of ping-pong histories required by this view's nodes.
    /// Optional groups are admitted together and may fall back without temporal accumulation.
    pub fn history_textures(
        &mut self,
        requests: impl IntoIterator<Item = (&'static str, PooledTextureDescriptor)>,
        optional: bool,
    ) {
        self.history.push(history_group(
            self.packet,
            self.packet.views()[self.view].id,
            requests,
            optional,
        ));
    }

    /// Runs camera effects that consume the opaque raster before transparent geometry.
    pub fn process_opaque_color(
        &mut self,
        color: GraphTextureHandle,
        reads: &[(&str, GraphTextureHandle)],
    ) -> Result<GraphTextureHandle, WgpuRenderError> {
        let mut result = color;
        for candidate in self.effects.iter().filter(|effect| {
            effect.view == Some(self.view) && effect.stage == PostProcessStage::BeforeTransparent
        }) {
            let Some(effect) = candidate.resolve_reads(|label| {
                reads
                    .iter()
                    .find(|(name, _)| *name == label)
                    .map(|(_, handle)| handle.resource)
                    .or_else(|| shared_resource(self.shared_transients, label, Some(self.view)))
            })?
            else {
                continue;
            };
            self.history.extend(candidate.history.clone());
            let (resource, pass) = append_effect(
                self.graph,
                result.resource,
                self.last.as_slice(),
                &effect,
                Some(self.view),
            );
            self.last = Some(pass);
            result = GraphTextureHandle {
                resource,
                key: color.key,
            };
        }
        Ok(result)
    }

    pub const fn device(&self) -> &wgpu::Device {
        self.device
    }

    pub const fn extent(&self) -> Extent2d {
        self.extent
    }

    pub const fn format(&self) -> wgpu::TextureFormat {
        self.format
    }

    /// An isolated camera draws into its own layer before viewport composition.
    pub const fn is_isolated(&self) -> bool {
        self.isolated
    }

    pub const fn view_index(&self) -> usize {
        self.view
    }

    /// Index within the pipeline-specific packet passed to extraction and recording.
    pub const fn pipeline_view_index(&self) -> usize {
        self.pipeline_view_index
    }

    pub const fn has_view_overlays(&self) -> bool {
        self.has_overlays
    }

    pub const fn scene_color(&self) -> GraphTextureHandle {
        GraphTextureHandle {
            resource: self.color,
            key: GraphResourceKey::SCENE_COLOR,
        }
    }

    /// Publishes the latest version of the shared scene color attachment.
    /// A version of another attachment rejects the frame plan.
    pub fn set_scene_color(&mut self, color: GraphTextureHandle) {
        self.replaced_scene |= !self.graph.same_root(self.color, color.resource);
        self.color = color.resource;
    }

    /// Supplies the version of view depth read by subsequent overlays.
    pub fn set_view_depth(&mut self, depth: GraphTextureHandle) {
        self.depth = Some(depth.resource);
    }

    pub fn transient(
        &mut self,
        key: GraphResourceKey,
        descriptor: PooledTextureDescriptor,
    ) -> GraphTextureHandle {
        GraphTextureHandle {
            resource: self.graph.transient(key.name, descriptor.normalized()),
            key,
        }
    }

    /// Whether an active post-process plan requests this named view attachment.
    pub fn has_shared_transient_consumer(&self, label: &'static str) -> bool {
        self.shared_consumers.contains(&label)
    }

    fn shared_scope(&self, label: &'static str) -> Option<usize> {
        (self.isolated
            && self.shared_consumers.contains(&label)
            && !self.target_consumers.contains(&label))
        .then_some(self.view)
    }

    /// Whether a preceding declaration scheduled a writer for the named attachment.
    pub fn has_shared_transient_producer(&self, label: &'static str) -> bool {
        self.shared_transients.iter().any(|entry| {
            entry.label == label
                && entry.scope == self.shared_scope(label)
                && !entry.writers.is_empty()
        })
    }

    /// Declares or reuses the attachment with this shared label on the current target.
    /// When the returned flag is true, declare its first producer. Reusing the label returns
    /// the latest written version. To update it in place, write a `next_version` of that ID.
    ///
    /// # Errors
    ///
    /// Returns [`WgpuRenderError::InvalidTarget`] if the label already has a different descriptor.
    pub fn shared_transient(
        &mut self,
        label: &'static str,
        key: GraphResourceKey,
        descriptor: PooledTextureDescriptor,
    ) -> Result<(GraphTextureHandle, bool), WgpuRenderError> {
        let descriptor = descriptor.normalized();
        let scope = self.shared_scope(label);
        if let Some(shared) = self
            .shared_transients
            .iter()
            .find(|shared| shared.label == label && shared.scope == scope)
        {
            if shared.descriptor != descriptor {
                return Err(WgpuRenderError::InvalidTarget(
                    "shared transient uses conflicting texture descriptors",
                ));
            }
            return Ok((
                GraphTextureHandle {
                    resource: shared.resource,
                    key,
                },
                shared.writers.is_empty(),
            ));
        }
        let resource = self.graph.transient(label, descriptor);
        self.shared_transients.push(SharedTransient {
            label,
            descriptor,
            resource,
            writers: Vec::new(),
            scope,
        });
        Ok((GraphTextureHandle { resource, key }, true))
    }

    pub fn next_version(&mut self, previous: GraphTextureHandle) -> GraphTextureHandle {
        GraphTextureHandle {
            resource: self.graph.next_version(previous.resource),
            ..previous
        }
    }

    /// Schedules a view step that reads the completed scene color after the view's overlays.
    pub fn read_final_color(&mut self, id: PassId, step: ViewStepId) {
        self.final_color_reads.push((id, step));
    }

    /// A view records its steps in declaration order within the destination's graph.
    pub fn add_pass(
        &mut self,
        id: PassId,
        step: ViewStepId,
        reads: &[GraphTextureHandle],
        writes: &[GraphTextureHandle],
    ) {
        self.add_typed_pass(id, step, RenderGraphPassKind::View, reads, writes);
    }

    pub(super) fn add_typed_pass(
        &mut self,
        id: PassId,
        step: ViewStepId,
        kind: RenderGraphPassKind,
        reads: &[GraphTextureHandle],
        writes: &[GraphTextureHandle],
    ) {
        let keys_start = self.keys.len();
        for handles in [reads, writes] {
            self.invalid_bindings |= handles.iter().enumerate().any(|(index, handle)| {
                handles[..index].iter().any(|other| other.key == handle.key)
            });
            self.keys.extend(handles.iter().map(|handle| handle.key));
        }
        let reads: Vec<_> = reads.iter().map(|handle| handle.resource).collect();
        let writes: Vec<_> = writes.iter().map(|handle| handle.resource).collect();
        self.append(
            id,
            FrameNode::View {
                view: self.view,
                pipeline: self.pipeline,
                step,
                kind,
                keys_start,
                scene: self.scene,
            },
            &reads,
            &writes,
        );
    }

    pub(super) fn append(
        &mut self,
        id: PassId,
        node: FrameNode,
        reads: &[ResourceId],
        writes: &[ResourceId],
    ) {
        for entry in &mut *self.shared_transients {
            if let Some(resource) = writes
                .iter()
                .rev()
                .find(|&&resource| self.graph.same_root(entry.resource, resource))
            {
                entry.resource = *resource;
                if entry.writers.last() != Some(&self.view) {
                    entry.writers.push(self.view);
                }
            }
        }
        self.last = Some(
            self.graph
                .add_pass(id, node, reads, writes, self.last.as_slice()),
        );
    }

    pub(super) fn clear(&mut self, preserve_outside: bool) {
        let next = self.graph.next_version(self.color);
        let previous = (preserve_outside && self.last.is_some()).then_some(self.color);
        self.append(
            PassId("nara.view.clear"),
            FrameNode::Clear(Some(self.view)),
            previous.as_slice(),
            &[next],
        );
        self.color = next;
    }

    pub(super) fn overlay(
        &mut self,
        overlay: usize,
        id: PassId,
        scratch: &[PooledTextureDescriptor],
    ) {
        let next = self.graph.next_version(self.color);
        let mut writes = vec![next];
        let reads = [self.color, self.depth.unwrap_or(self.color)];
        append_overlay_scratch(self.graph, &mut writes, scratch);
        self.append(
            id,
            FrameNode::ViewOverlay {
                view: self.view,
                overlay,
                depth: self.depth.is_some(),
            },
            &reads[..1 + usize::from(self.depth.is_some())],
            &writes,
        );
        self.color = next;
    }
}
