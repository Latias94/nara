#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct CollectionFrame {
    pub total: usize,
    pub visible: usize,
    pub mounted: usize,
    pub pinned: usize,
    pub first_visible: Option<usize>,
    pub projected: usize,
    pub presenter_writes: usize,
    pub recycled: usize,
    pub full_rebuilds: usize,
    pub offset: f64,
}
impl From<CollectionFrame> for crate::UiVirtualizationSnapshot {
    fn from(f: CollectionFrame) -> Self {
        Self {
            total_items: f.total as u64,
            visible_items: f.visible as u32,
            mounted_items: f.mounted as u32,
            pinned_items: f.pinned as u32,
            first_visible: f.first_visible.map(|n| n as u64),
        }
    }
}
