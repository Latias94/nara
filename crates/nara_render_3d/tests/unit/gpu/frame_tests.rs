use super::InstanceBuffer;

impl InstanceBuffer {
    pub(in crate::gpu) fn resident_size(&self) -> u64 {
        self.resident.as_ref().map_or(0, |(_, buffer)| {
            buffer.draws.size() + buffer.appearances.size()
        })
    }
}
