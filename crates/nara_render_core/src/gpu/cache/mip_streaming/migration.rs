use super::*;

use super::super::admission::ImageReservation;

fn is_fatal_migration_error(error: &WgpuRenderError) -> bool {
    matches!(
        error,
        WgpuRenderError::DeviceLost | WgpuRenderError::DeviceUnavailable
    )
}

impl GpuImageCache {
    /// Plans and encodes transactional mip promote/demote migrations onto a pre-consumer
    /// upload `encoder` WITHOUT mutating the live cache entries yet.
    ///
    /// Call [`Self::commit_pending_migrations`] after `queue.submit` succeeds, or
    /// [`Self::rollback_pending_migrations`] if the submission is aborted, fails, or is skipped.
    pub fn stage_pending_migrations(
        &mut self,
        context: &GpuContext,
        encoder: &mut wgpu::CommandEncoder,
        work: &mut WgpuNativeWorkStats,
        frame: u64,
    ) -> Result<usize, WgpuRenderError> {
        self.check_upload_epoch(context)?;
        if !self.streaming.pending_migrations.is_empty() {
            self.rollback_pending_migrations();
        }
        self.settle_retired(context);
        self.start_upload_frame(frame);
        let config = self.streaming.config;
        if !config.enabled || config.max_mip_transitions_per_frame == 0 {
            self.streaming.partial.clear();
            self.histories().for_each(ResidencyHistory::pause);
            self.streaming.clear_demands();
            return Ok(0);
        }
        let active = self.active_bytes();
        let device = MipDevice {
            features: context.device().features(),
            backend: self.backend,
        };
        if let Some(hash) = self.streaming.blocking_image {
            self.submit_mip_demand(ImageMipDemand::pinned(hash));
        }
        self.plan_migrations(device, frame, active);
        self.streaming.clear_demands();

        self.streaming.partial.retain(|target, staged| {
            self.streaming
                .planner
                .candidates
                .iter()
                .any(|c| c.target == *target && c.target_mip == staged.base_mip)
        });
        self.stage_candidates(encoder, work, device, active)
            .inspect_err(|error| {
                self.rollback_pending_migrations();
                if is_fatal_migration_error(error) {
                    self.clear();
                }
            })
    }

    fn stage_candidates(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        work: &mut WgpuNativeWorkStats,
        device: MipDevice,
        mut committed_active: u64,
    ) -> Result<usize, WgpuRenderError> {
        let config = self.streaming.config;
        // Copy one small CPU descriptor at a time. Scratch never leaves the state,
        // even when a fatal device error unwinds the staging loop.
        for index in 0..self.streaming.planner.candidates.len() {
            if self.streaming.pending_migrations.len()
                >= config.max_mip_transitions_per_frame as usize
            {
                break;
            }
            let candidate = self.streaming.planner.candidates[index];
            let Some((plan, oversized)) = self.choose_step(device, candidate, committed_active)?
            else {
                continue;
            };
            let staged = self.stage_migration(encoder, work, candidate, plan, oversized);
            match staged {
                Ok(Some(migration)) => {
                    committed_active = committed_active
                        .saturating_sub(candidate.resident_bytes)
                        .saturating_add(migration.bytes());
                    self.streaming.pending_migration_bytes = self
                        .streaming
                        .pending_migration_bytes
                        .saturating_add(migration.bytes());
                    self.streaming.pending_migrations.push(migration);
                }
                Err(error)
                    if is_fatal_migration_error(&error)
                        || matches!(error, WgpuRenderError::ByteBudget { .. }) =>
                {
                    return Err(error);
                }
                Ok(None) | Err(_) => {}
            }
        }
        Ok(self.streaming.pending_migrations.len())
    }

    fn plan_migrations(&mut self, device: MipDevice, frame: u64, active: u64) {
        let policy = FramePolicy {
            config: self.streaming.config,
            pressure: self.streaming.pressure,
            frame,
        };
        let planner = &mut self.streaming.planner;
        planner.begin(active, self.sampled.limit());
        for (&hash, entry) in self.images.iter_mut() {
            if !entry.streamable {
                continue;
            }
            let source = MipSource::image(&entry.asset, &entry.texture);
            let resident = Residency {
                target: MigrationTarget::Image(hash),
                mip: entry.resident_base_mip,
                bytes: entry.reservation.bytes(),
                tail: source.tail(entry.asset.tail_base_mip(), policy.config),
            };
            planner.consider(
                policy,
                resident,
                entry.history.stage(),
                self.streaming.demands.get(&hash).copied(),
                |mip| source.cost(device, mip),
            );
        }
        for (&key, entry) in self.arrays.iter_mut() {
            if !entry.streamable {
                continue;
            }
            let Some(source) = MipSource::array(&entry.layers, &entry.texture) else {
                continue;
            };
            let mut tail = 0;
            let mut demand = self.streaming.array_demands.get(&key).copied();
            for layer in entry.layers.iter() {
                if layer.is_streamable() {
                    tail = tail.max(layer.tail_base_mip());
                }
                if let Some(&layer_demand) = self.streaming.demands.get(&layer.content_hash()) {
                    demand = Some(demand.map_or(layer_demand, |d| d.merge(layer_demand)));
                }
            }
            let resident = Residency {
                target: MigrationTarget::Array(key),
                mip: entry.resident_base_mip,
                bytes: entry.reservation.bytes(),
                tail: source.tail(tail, policy.config),
            };
            planner.consider(policy, resident, entry.history.stage(), demand, |mip| {
                source.cost(device, mip)
            });
        }
        planner.finish(|target, mip| target.source(&self.images, &self.arrays)?.cost(device, mip));
        // A blocking consumer rolls back every demotion until its mip-0 view exists.
        // Reserve the first attempt for that pin, still subject to normal admission.
        if let Some(hash) = self.streaming.blocking_image
            && let Some(index) = planner
                .candidates
                .iter()
                .position(|c| c.target == MigrationTarget::Image(hash))
        {
            planner.candidates[..=index].rotate_right(1);
        }
    }

    fn choose_step(
        &self,
        device: MipDevice,
        candidate: MigrationCandidate,
        active: u64,
    ) -> Result<Option<(ResolvedMipPlan, bool)>, WgpuRenderError> {
        let Some(source) = candidate.target.source(&self.images, &self.arrays) else {
            return Ok(None);
        };
        let first = self.streaming.pending_migrations.is_empty();
        let end = if candidate.promotion() {
            candidate.resident_mip
        } else {
            candidate.target_mip + 1
        };
        for mip in candidate.target_mip..end {
            let Some(plan) = source.resolve(device, mip) else {
                continue;
            };
            if plan.format == source.format
                && (if candidate.promotion() {
                    plan.base_mip >= candidate.resident_mip
                } else {
                    plan.base_mip <= candidate.resident_mip
                })
            {
                break;
            }
            let range = migration_upload_range(
                candidate.resident_mip,
                source.format,
                plan.base_mip,
                plan.format,
                source.asset.mip_level_count(),
            );
            let cost = plan.upload_cost(source.asset, source.layers, range.end)?;
            let bytes = cost.resident_bytes;
            let mut oversized = false;
            if candidate.promotion() {
                if !candidate.pinned
                    && active.saturating_add(bytes.saturating_sub(candidate.resident_bytes))
                        > self.sampled.limit()
                {
                    continue;
                }
                self.check_staging(cost)?;
                if !cost.decoded_fallback && cost.staging_bytes > self.remaining {
                    oversized = self.remaining == self.staging_bytes_per_frame
                        && ((first && mip + 1 == candidate.resident_mip)
                            || (candidate.pinned && plan.base_mip == 0));
                    if !oversized {
                        continue;
                    }
                }
            }
            if !first
                && !candidate.pinned
                && !candidate.forced_budget
                && self.streaming.pending_migration_bytes.saturating_add(bytes)
                    > self.streaming.config.migration_headroom_bytes
            {
                break;
            }
            return Ok(Some((plan, oversized)));
        }
        Ok(None)
    }

    fn stage_migration(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        work: &mut WgpuNativeWorkStats,
        candidate: MigrationCandidate,
        plan: ResolvedMipPlan,
        oversized: bool,
    ) -> Result<Option<PendingMigration>, WgpuRenderError> {
        let (layers, old, revision, history) = match candidate.target {
            MigrationTarget::Image(hash) => {
                let entry = self.images.get(&hash).expect("planned image");
                (
                    Arc::from([entry.asset.clone()]),
                    entry.texture.clone(),
                    entry.revision,
                    entry.history,
                )
            }
            MigrationTarget::Array(key) => {
                let entry = self.arrays.get(&key).expect("planned array");
                (
                    entry.layers.clone(),
                    entry.texture.clone(),
                    entry.revision,
                    entry.history,
                )
            }
        };
        let total = layers[0].mip_level_count();
        let base = plan.base_mip;
        let range = migration_upload_range(
            candidate.resident_mip,
            old.format(),
            base,
            plan.format,
            total,
        );
        let mut staged = if let Some(staged) = self
            .streaming
            .partial
            .remove(&candidate.target)
            .filter(|s| s.base_mip == base && s.upload_end == range.end)
        {
            self.check_staging(staged.cost)?;
            staged
        } else {
            self.allocate_upload(
                work,
                layers,
                &plan,
                range.end,
                base > candidate.resident_mip,
            )?
        };
        // Only the native single-step exception can exceed a frame's staging allowance.
        if oversized {
            self.remaining = staged.cost.staging_bytes;
        }
        let complete = self.advance_strips(&mut staged, work);
        if oversized {
            self.remaining = 0;
        }
        if !complete? {
            self.streaming.partial.insert(candidate.target, staged);
            return Ok(None);
        }
        let StagedImage {
            layers,
            texture,
            reservation,
            streamable,
            ..
        } = staged;
        for level in range.end.max(base)..total {
            let extent = layers[0].extent().mip_extent(level).expect("validated mip");
            encoder.copy_texture_to_texture(
                wgpu::TexelCopyTextureInfo {
                    mip_level: level - candidate.resident_mip,
                    ..old.as_image_copy()
                },
                wgpu::TexelCopyTextureInfo {
                    mip_level: level - base,
                    ..texture.as_image_copy()
                },
                wgpu::Extent3d {
                    depth_or_array_layers: layers.len() as u32,
                    ..copy_extent(extent, plan.format)
                },
            );
        }
        let is_promotion = candidate.promotion();
        let revision = revision.next();
        let history = history.migrated();
        let allocation = Arc::new(GpuAllocation::default());
        Ok(Some(match candidate.target {
            MigrationTarget::Image(hash) => PendingMigration::Image {
                hash,
                is_promotion,
                new_entry: ResidentImage {
                    view: texture.create_view(&Default::default()),
                    texture,
                    allocation,
                    revision,
                    asset: layers[0].clone(),
                    resident_base_mip: base,
                    reservation,
                    streamable,
                    history,
                },
            },
            MigrationTarget::Array(key) => PendingMigration::Array {
                key,
                is_promotion,
                new_entry: ResidentArray {
                    view: array::array_texture_view(&texture),
                    texture,
                    allocation,
                    revision,
                    layers,
                    resident_base_mip: base,
                    reservation,
                    streamable,
                    history,
                },
            },
        }))
    }

    /// Atomically publishes all staged mip migrations after `queue.submit` succeeds.
    ///
    /// Old textures move to the deferred retirement queue (`unretired_bytes`) tied to
    /// `submission`, while old [`GpuAllocation`] tokens drop immediately so every bind-group cache
    /// observes `is_live() == false` and the bumped [`PhysicalImageRevision`] on the next frame.
    pub fn commit_pending_migrations(&mut self, submission: Option<&GpuSubmission>) -> usize {
        self.streaming.blocking_image = None;
        self.histories().for_each(|history| history.finish(true));
        let mut pending = std::mem::take(&mut self.streaming.pending_migrations);
        self.streaming.pending_migration_bytes = 0;
        let mut committed = 0usize;
        for migration in pending.drain(..) {
            match migration {
                PendingMigration::Image {
                    hash,
                    new_entry,
                    is_promotion,
                } => {
                    if let Some(old) = self.images.replace_value(&hash, new_entry) {
                        self.enqueue_retired(old.texture, old.view, old.reservation, submission);
                        if is_promotion {
                            self.streaming.promotions = self.streaming.promotions.saturating_add(1);
                        } else {
                            self.streaming.demotions = self.streaming.demotions.saturating_add(1);
                        }
                        committed += 1;
                    }
                }
                PendingMigration::Array {
                    key,
                    new_entry,
                    is_promotion,
                } => {
                    if let Some(old) = self.arrays.replace_value(&key, new_entry) {
                        self.enqueue_retired(old.texture, old.view, old.reservation, submission);
                        if is_promotion {
                            self.streaming.promotions = self.streaming.promotions.saturating_add(1);
                        } else {
                            self.streaming.demotions = self.streaming.demotions.saturating_add(1);
                        }
                        committed += 1;
                    }
                }
            }
        }
        self.streaming.pending_migrations = pending;
        committed
    }

    fn histories(&mut self) -> impl Iterator<Item = &mut ResidencyHistory> {
        self.images
            .iter_mut()
            .filter(|(_, entry)| entry.streamable)
            .map(|(_, entry)| &mut entry.history)
            .chain(
                self.arrays
                    .iter_mut()
                    .filter(|(_, entry)| entry.streamable)
                    .map(|(_, entry)| &mut entry.history),
            )
    }

    fn enqueue_retired(
        &mut self,
        texture: wgpu::Texture,
        view: wgpu::TextureView,
        reservation: ImageReservation,
        submission: Option<&GpuSubmission>,
    ) {
        let still_pending = submission.is_some_and(|s| s.status() == GpuWorkStatus::Pending);
        if still_pending {
            let bytes = reservation.bytes();
            self.streaming.unretired_bytes = self.streaming.unretired_bytes.saturating_add(bytes);
            self.streaming.unretired.push(UnretiredTexture {
                texture,
                view,
                bytes,
                _backing: reservation.backing,
                submission: submission.cloned(),
            });
        }
        // When `submission` is `None` or already `Complete`, dropping `(texture, view)` releases
        // them immediately and `unretired_bytes` stays 0.
    }

    /// Release incomplete queue uploads once their source leaves the working set.
    pub(in crate::gpu::cache) fn prune_partial_migrations(&mut self) {
        self.streaming
            .partial
            .retain(|target, _| target.source(&self.images, &self.arrays).is_some());
    }

    /// Queue-written partial strips have no encoded copies and can resume on the next
    /// demand. Cancelling the demand, eviction or device loss releases their backing.
    /// Discards all uncommitted staged mip migrations (e.g., on `TargetsBusy`, encoder discard,
    /// `abort_frame`, or device loss), leaving previous live textures and allocation IDs intact.
    pub fn rollback_pending_migrations(&mut self) -> usize {
        self.histories().for_each(|history| history.finish(false));
        let count = self.streaming.pending_migrations.len();
        self.streaming.pending_migrations.clear();
        self.streaming.pending_migration_bytes = 0;
        count
    }

    /// Keeps old textures alive inside the submission's `retained` list until GPU copies finish.
    pub(in crate::gpu) fn retain_migration_sources(
        &self,
        retained: &mut Vec<Box<dyn Send + Sync>>,
    ) {
        for migration in &self.streaming.pending_migrations {
            match migration {
                PendingMigration::Image { hash, .. } => {
                    if let Some(old) = self.images.get(hash) {
                        retained.push(Box::new(old.texture.clone()) as Box<dyn Send + Sync>);
                    }
                }
                PendingMigration::Array { key, .. } => {
                    if let Some(old) = self.arrays.get(key) {
                        retained.push(Box::new(old.texture.clone()) as Box<dyn Send + Sync>);
                    }
                }
            }
        }
    }
}
