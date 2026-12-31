//! Timestamp allocation for serial and parallel encoder scopes.

use super::*;

#[cfg(not(target_family = "wasm"))]
impl ParallelTimestampRange {
    pub(in crate::gpu) fn begin(&mut self, encoder: &mut wgpu::CommandEncoder) {
        if let Some(scope) = &mut self.recording.scope {
            scope.cpu_start = TraceInstant::now();
            if self.mode == TimestampWriteMode::Encoder {
                encoder.write_timestamp(&self.allocator.queries, 2 * u32::from(scope.index));
            }
        }
    }

    pub(in crate::gpu) fn allocate_pass_timestamps(
        &mut self,
    ) -> Option<(&wgpu::QuerySet, u32, u32)> {
        if self.mode == TimestampWriteMode::Encoder {
            return None;
        }
        let r = &mut self.recording;
        let Some(start) = self.allocator.claim(&mut r.pass_samples, r.owner_scope) else {
            r.dropped_passes = r.dropped_passes.saturating_add(1);
            return None;
        };
        Some((&self.allocator.queries, start, start + 1))
    }

    pub(in crate::gpu) fn finish(
        mut self,
        encoder: &mut wgpu::CommandEncoder,
    ) -> CompletedParallelTiming {
        if let Some(scope) = &mut self.recording.scope {
            if self.mode == TimestampWriteMode::Encoder {
                encoder.write_timestamp(&self.allocator.queries, 2 * u32::from(scope.index) + 1);
            }
            scope.cpu_duration = TraceInstant::now().saturating_duration_since(scope.cpu_start);
        }
        self.recording
    }
}

impl TimestampRecording {
    pub(in crate::gpu) fn profiles_subpasses(&self) -> bool {
        self.profile_subpasses && self.active.is_some()
    }

    pub(in crate::gpu) fn writes_encoder_timestamps(&self) -> bool {
        self.write_mode == TimestampWriteMode::Encoder
    }

    pub(super) fn used_queries(&self) -> u32 {
        if self.writes_encoder_timestamps() {
            2 * self.scopes.len().max(1) as u32
        } else {
            2 * self.allocator.next_pass.load(Ordering::Relaxed)
        }
    }

    fn record_dropped(&mut self, owner: Option<u16>, count: u32) {
        self.dropped = self.dropped.saturating_add(count);
        if let Some(index) = owner {
            let parent = &mut self.scopes[usize::from(index)];
            parent.dropped_children = parent.dropped_children.saturating_add(count);
        }
    }

    pub(in crate::gpu) fn allocate_pass_timestamps(
        &mut self,
    ) -> Option<(&wgpu::QuerySet, u32, u32)> {
        if self.writes_encoder_timestamps() {
            return None;
        }
        let Some(start) = self.allocator.claim(&mut self.pass_samples, self.active) else {
            self.record_dropped(self.active, 1);
            return None;
        };
        Some((&self.allocator.queries, start, start + 1))
    }

    pub(super) fn allocate_scope(&mut self, kind: GpuScopeKind) -> Option<u16> {
        if self.scopes.len() == MAX_PROFILED_SCOPES {
            self.record_dropped(self.active, 1);
            return None;
        }
        let parent = self.active;
        let parent_scope = parent.and_then(|index| self.scopes.get(usize::from(index)));
        let index = self.scopes.len() as u16;
        self.scopes.push(GpuTimingScope {
            dropped_children: 0,
            index,
            parent,
            depth: parent_scope.map_or(0, |scope| scope.depth + 1),
            kind,
            label: kind.label(),
            target: match kind {
                GpuScopeKind::Target(target) => Some(target),
                _ => parent_scope.and_then(|scope| scope.target),
            },
            cpu_start: TraceInstant::now(),
            cpu_duration: Duration::ZERO,
            gpu_start_offset: None,
            gpu_duration: None,
        });
        Some(index)
    }

    #[cfg(not(target_family = "wasm"))]
    pub(in crate::gpu) fn reserve_parallel_range(
        &mut self,
        label: &'static str,
    ) -> Option<ParallelTimestampRange> {
        let index = if self.profiles_subpasses() {
            self.allocate_scope(GpuScopeKind::Subpass(label))
        } else {
            None
        };
        if index.is_none() && self.writes_encoder_timestamps() {
            return None;
        }
        Some(ParallelTimestampRange {
            recording: CompletedParallelTiming {
                scope: index.map(|i| self.scopes[usize::from(i)]),
                owner_scope: index.or(self.active),
                pass_samples: Vec::new(),
                dropped_passes: 0,
            },
            allocator: self.allocator.clone(),
            mode: self.write_mode,
        })
    }

    #[cfg(not(target_family = "wasm"))]
    pub(in crate::gpu) fn merge_parallel_scope(&mut self, timing: CompletedParallelTiming) {
        if let Some(scope) = timing.scope {
            self.scopes[usize::from(scope.index)] = scope;
        }
        self.pass_samples.extend(timing.pass_samples);
        self.record_dropped(timing.owner_scope, timing.dropped_passes);
    }

    pub(in crate::gpu) fn begin_nested_scope(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        kind: GpuScopeKind,
    ) -> Option<u16> {
        if kind == GpuScopeKind::Frame
            || self.active.is_none()
            || (!self.profile_subpasses && matches!(kind, GpuScopeKind::Subpass(_)))
        {
            return None;
        }
        self.begin_scope(encoder, kind)
    }

    pub(super) fn begin_scope(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        kind: GpuScopeKind,
    ) -> Option<u16> {
        let index = self.allocate_scope(kind)?;
        self.active = Some(index);
        self.write_timestamp(encoder, 2 * u32::from(index));
        Some(index)
    }

    pub(in crate::gpu) fn end_scope(&mut self, encoder: &mut wgpu::CommandEncoder, index: u16) {
        if let Some(scope) = self.scopes.get_mut(usize::from(index)) {
            scope.cpu_duration = TraceInstant::now().saturating_duration_since(scope.cpu_start);
            self.active = scope.parent;
            self.write_timestamp(encoder, 2 * u32::from(index) + 1);
        }
    }

    pub(super) fn write_timestamp(&self, encoder: &mut wgpu::CommandEncoder, index: u32) {
        if self.writes_encoder_timestamps() {
            encoder.write_timestamp(&self.allocator.queries, index);
        }
    }

    pub(in crate::gpu) fn end_frame(&mut self, encoder: &mut wgpu::CommandEncoder) {
        if self.scopes.is_empty() {
            self.write_timestamp(encoder, 1);
        } else {
            self.end_scope(encoder, 0);
        }
    }

    /// Isolated target encoders can be discarded while the frame remains open.
    pub(in crate::gpu) fn checkpoint(&self) -> TimestampCheckpoint {
        TimestampCheckpoint {
            scopes: self.scopes.len(),
            pass_samples: self.pass_samples.len(),
            next_pass: self.allocator.next_pass.load(Ordering::Relaxed),
            dropped: self.dropped,
            active: self.active,
            dropped_children: self
                .active
                .map_or(0, |i| self.scopes[usize::from(i)].dropped_children),
        }
    }

    pub(in crate::gpu) fn discard_target(&mut self, checkpoint: TimestampCheckpoint) {
        // All target jobs have joined before the encoder and query reservations are discarded.
        self.scopes.truncate(checkpoint.scopes);
        self.pass_samples.truncate(checkpoint.pass_samples);
        self.allocator
            .next_pass
            .store(checkpoint.next_pass, Ordering::Relaxed);
        self.dropped = checkpoint.dropped;
        self.active = checkpoint.active;
        if let Some(i) = self.active {
            self.scopes[usize::from(i)].dropped_children = checkpoint.dropped_children;
        }
    }
}
