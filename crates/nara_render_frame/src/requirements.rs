//! Portable binding counts across all groups visible to a shader stage.

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StageRequirements {
    pub acceleration_structures: u32,
    /// Read-only and writable bindings share the stage limit.
    pub storage_buffers: u32,
    pub writable_storage_buffers: u32,
    pub sampled_textures: u32,
    pub uniform_buffers: u32,
    pub samplers: u32,
    pub storage_textures: u32,
    pub writable_storage_textures: u32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PipelineRequirements {
    pub workgroup_size: Option<[u32; 3]>,
    pub workgroup_storage_bytes: Option<u32>,
    pub vertex_attributes: u32,
    pub max_vertex_location: Option<u32>,
    pub vertex_stride: u64,
    pub requires_vertex_return: bool,
    pub vertex: StageRequirements,
    pub fragment: StageRequirements,
    pub compute: StageRequirements,
    pub bind_groups: u32,
    pub color_attachments: u32,
    pub color_bytes_per_sample: u32,
    /// Count dynamic bindings once per layout, regardless of visibility.
    pub dynamic_uniform_buffers: u32,
    pub dynamic_storage_buffers: u32,
    pub vertex_buffers: u32,
    /// Highest binding number across all groups, including sparse layouts.
    pub max_binding_index: Option<u32>,
    pub requires_vertex_storage: bool,
    pub requires_fragment_storage: bool,
    pub requires_compute: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DeviceCapabilityLimits {
    pub workgroup_size: [u32; 3],
    pub workgroup_invocations: u32,
    pub workgroup_storage_bytes: u32,
    pub vertex_attributes: u32,
    pub vertex_stride: u32,
    pub vertex_return: bool,
    pub per_stage: StageRequirements,
    /// Some native backends also limit the sum of uniform and storage buffers.
    pub combined_buffers: Option<u32>,
    pub bind_groups: u32,
    pub color_attachments: u32,
    pub color_bytes_per_sample: u32,
    pub dynamic_uniform_buffers: u32,
    pub dynamic_storage_buffers: u32,
    pub vertex_buffers: u32,
    pub max_bind_groups_plus_vertex_buffers: u32,
    pub max_bindings_per_bind_group: u32,
    pub vertex_writable_storage: bool,
    pub fragment_writable_storage: bool,
    pub vertex_storage: bool,
    pub fragment_storage: bool,
    pub compute: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PipelineStage {
    Vertex,
    Fragment,
    Compute,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StageLimit {
    StorageBuffers,
    SampledTextures,
    UniformBuffers,
    Samplers,
    StorageTextures,
    AccelerationStructures,
    CombinedBuffers,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StageLimitViolation {
    pub limit: StageLimit,
    pub required: u32,
    pub available: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PipelineRequirementViolation {
    WorkgroupAxis {
        axis: usize,
        required: u32,
        available: u32,
    },
    WorkgroupInvocations {
        required: u64,
        available: u32,
    },
    WorkgroupStorage {
        required: u32,
        available: u32,
    },
    VertexAttributes {
        required: u32,
        available: u32,
    },
    VertexLocation {
        location: u32,
        exclusive_limit: u32,
    },
    VertexStride {
        required: u64,
        available: u32,
    },
    VertexReturn,
    Stage(PipelineStage, StageLimitViolation),
    BindGroups {
        required: u32,
        available: u32,
    },
    ColorAttachments {
        required: u32,
        available: u32,
    },
    ColorBytesPerSample {
        required: u32,
        available: u32,
    },
    DynamicUniformBuffers {
        required: u32,
        available: u32,
    },
    DynamicStorageBuffers {
        required: u32,
        available: u32,
    },
    VertexBuffers {
        required: u32,
        available: u32,
    },
    BindGroupsPlusVertexBuffers {
        required: u64,
        available: u32,
    },
    BindingIndex {
        index: u32,
        exclusive_limit: u32,
    },
    VertexWritableStorage,
    FragmentWritableStorage,
    VertexStorage,
    FragmentStorage,
    Compute,
}

impl StageRequirements {
    fn uses_storage(self) -> bool {
        self.storage_buffers != 0 || self.storage_textures != 0 || self.writes_storage()
    }

    fn writes_storage(self) -> bool {
        self.writable_storage_buffers != 0 || self.writable_storage_textures != 0
    }

    pub fn check(self, limits: &DeviceCapabilityLimits) -> Result<(), StageLimitViolation> {
        use StageLimit::*;
        let max = limits.per_stage;
        let buffers = self
            .storage_buffers
            .saturating_add(self.writable_storage_buffers);
        let textures = self
            .storage_textures
            .saturating_add(self.writable_storage_textures);
        for (limit, required, available) in [
            (
                AccelerationStructures,
                self.acceleration_structures,
                max.acceleration_structures,
            ),
            (StorageBuffers, buffers, max.storage_buffers),
            (SampledTextures, self.sampled_textures, max.sampled_textures),
            (UniformBuffers, self.uniform_buffers, max.uniform_buffers),
            (Samplers, self.samplers, max.samplers),
            (StorageTextures, textures, max.storage_textures),
            (
                CombinedBuffers,
                buffers
                    .saturating_add(self.uniform_buffers)
                    .saturating_add(self.acceleration_structures),
                limits.combined_buffers.unwrap_or(u32::MAX),
            ),
        ] {
            if required > available {
                return Err(StageLimitViolation {
                    limit,
                    required,
                    available,
                });
            }
        }
        Ok(())
    }
}

impl PipelineRequirements {
    pub fn check(
        &self,
        limits: &DeviceCapabilityLimits,
    ) -> Result<(), PipelineRequirementViolation> {
        use PipelineRequirementViolation::*;
        if (self.requires_vertex_storage || self.vertex.uses_storage()) && !limits.vertex_storage {
            return Err(VertexStorage);
        }
        if (self.requires_fragment_storage || self.fragment.uses_storage())
            && !limits.fragment_storage
        {
            return Err(FragmentStorage);
        }
        if self.vertex.writes_storage() && !limits.vertex_writable_storage {
            return Err(VertexWritableStorage);
        }
        if self.fragment.writes_storage() && !limits.fragment_writable_storage {
            return Err(FragmentWritableStorage);
        }
        if (self.requires_compute
            || self.workgroup_size.is_some()
            || self.compute != StageRequirements::default())
            && !limits.compute
        {
            return Err(Compute);
        }
        if self.requires_vertex_return && !limits.vertex_return {
            return Err(VertexReturn);
        }
        if let Some(size) = self.workgroup_size {
            let mut required = 1u64;
            for (axis, n) in size.into_iter().enumerate() {
                let available = limits.workgroup_size[axis];
                if n == 0 || n > available {
                    return Err(WorkgroupAxis {
                        axis,
                        required: n,
                        available,
                    });
                }
                required = required.saturating_mul(u64::from(n));
            }
            if required > u64::from(limits.workgroup_invocations) {
                return Err(WorkgroupInvocations {
                    required,
                    available: limits.workgroup_invocations,
                });
            }
        }
        if let Some(required) = self.workgroup_storage_bytes
            && required > limits.workgroup_storage_bytes
        {
            return Err(WorkgroupStorage {
                required,
                available: limits.workgroup_storage_bytes,
            });
        }
        if self.vertex_attributes > limits.vertex_attributes {
            return Err(VertexAttributes {
                required: self.vertex_attributes,
                available: limits.vertex_attributes,
            });
        }
        if let Some(location) = self.max_vertex_location
            && location >= limits.vertex_attributes
        {
            return Err(VertexLocation {
                location,
                exclusive_limit: limits.vertex_attributes,
            });
        }
        if self.vertex_stride > u64::from(limits.vertex_stride) {
            return Err(VertexStride {
                required: self.vertex_stride,
                available: limits.vertex_stride,
            });
        }
        if self.bind_groups > limits.bind_groups {
            return Err(BindGroups {
                required: self.bind_groups,
                available: limits.bind_groups,
            });
        }
        if self.dynamic_uniform_buffers > limits.dynamic_uniform_buffers {
            return Err(DynamicUniformBuffers {
                required: self.dynamic_uniform_buffers,
                available: limits.dynamic_uniform_buffers,
            });
        }
        if self.dynamic_storage_buffers > limits.dynamic_storage_buffers {
            return Err(DynamicStorageBuffers {
                required: self.dynamic_storage_buffers,
                available: limits.dynamic_storage_buffers,
            });
        }
        if self.vertex_buffers > limits.vertex_buffers {
            return Err(VertexBuffers {
                required: self.vertex_buffers,
                available: limits.vertex_buffers,
            });
        }
        let combined = u64::from(self.bind_groups) + u64::from(self.vertex_buffers);
        if combined > u64::from(limits.max_bind_groups_plus_vertex_buffers) {
            return Err(BindGroupsPlusVertexBuffers {
                required: combined,
                available: limits.max_bind_groups_plus_vertex_buffers,
            });
        }
        if let Some(index) = self.max_binding_index
            && index >= limits.max_bindings_per_bind_group
        {
            return Err(BindingIndex {
                index,
                exclusive_limit: limits.max_bindings_per_bind_group,
            });
        }
        if self.color_attachments > limits.color_attachments {
            return Err(ColorAttachments {
                required: self.color_attachments,
                available: limits.color_attachments,
            });
        }
        if self.color_bytes_per_sample > limits.color_bytes_per_sample {
            return Err(ColorBytesPerSample {
                required: self.color_bytes_per_sample,
                available: limits.color_bytes_per_sample,
            });
        }
        for (stage, counts) in [
            (PipelineStage::Vertex, self.vertex),
            (PipelineStage::Fragment, self.fragment),
            (PipelineStage::Compute, self.compute),
        ] {
            counts.check(limits).map_err(|err| Stage(stage, err))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn independent_stages_share_limits_and_report_the_exact_violation() {
        let per_stage = StageRequirements {
            storage_buffers: 3,
            uniform_buffers: 2,
            sampled_textures: 8,
            storage_textures: 1,
            samplers: 4,
            ..Default::default()
        };
        let limits = DeviceCapabilityLimits {
            per_stage,
            combined_buffers: Some(5),
            vertex_storage: true,
            fragment_storage: true,
            compute: true,
            bind_groups: 4,
            color_attachments: 2,
            color_bytes_per_sample: 16,
            max_bind_groups_plus_vertex_buffers: 4,
            ..Default::default()
        };
        let mut layout = PipelineRequirements {
            vertex: per_stage,
            fragment: per_stage,
            bind_groups: 4,
            color_attachments: 2,
            color_bytes_per_sample: 16,
            ..Default::default()
        };
        layout.check(&limits).unwrap();
        layout.vertex.samplers += 1;
        assert_eq!(
            layout.check(&limits),
            Err(PipelineRequirementViolation::Stage(
                PipelineStage::Vertex,
                StageLimitViolation {
                    limit: StageLimit::Samplers,
                    required: 5,
                    available: 4
                }
            ))
        );
        layout.vertex = per_stage;
        layout.color_bytes_per_sample += 1;
        assert_eq!(
            layout.check(&limits),
            Err(PipelineRequirementViolation::ColorBytesPerSample {
                required: 17,
                available: 16
            })
        );
        assert_eq!(
            per_stage
                .check(&DeviceCapabilityLimits {
                    combined_buffers: Some(4),
                    ..limits
                })
                .unwrap_err()
                .limit,
            StageLimit::CombinedBuffers
        );
    }
}
