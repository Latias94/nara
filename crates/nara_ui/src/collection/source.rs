use super::*;
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CollectionRevision {
    pub generation: u64,
    pub order: u64,
    pub content: u64,
}
/// Key lookup in either direction must be indexed. Change generation on wholesale replacement.
pub trait UiCollectionSource {
    type Key: Clone + Eq + Hash;
    type Row;
    fn revision(&self) -> CollectionRevision;
    fn len(&self) -> usize;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    fn key_at(&self, index: usize) -> Option<Self::Key>;
    fn index_of(&self, key: &Self::Key) -> Option<usize>;
    fn project(&self, index: usize, key: &Self::Key) -> Result<Self::Row, UiCollectionError>;
    fn row_revision(&self, key: &Self::Key) -> u64;
}
/// Persist this index in ECS. Only structural changes rebuild positions.
#[derive(nara_ecs::Resource)]
pub struct IndexedCollectionSource<K: Send + Sync + 'static, R: Send + Sync + 'static> {
    order: Vec<K>,
    rows: HashMap<K, (usize, u64, R)>,
    revision: CollectionRevision,
}
impl<K: Clone + Hash + Eq + Send + Sync + 'static, R: Send + Sync + 'static>
    IndexedCollectionSource<K, R>
{
    pub fn new(items: impl IntoIterator<Item = (K, R)>) -> Result<Self, UiCollectionError> {
        let mut rows = HashMap::new();
        let mut order = Vec::new();
        for (key, row) in items {
            if rows.insert(key.clone(), (order.len(), 0, row)).is_some() {
                return Err(UiCollectionError::InvalidKey);
            }
            order.push(key);
        }
        Ok(Self {
            order,
            rows,
            revision: CollectionRevision {
                generation: identity(),
                ..Default::default()
            },
        })
    }
    pub fn update(&mut self, key: &K, row: R) -> Result<(), UiCollectionError> {
        let (_, rev, value) = self
            .rows
            .get_mut(key)
            .ok_or(UiCollectionError::InvalidKey)?;
        self.revision.content += 1;
        *rev = self.revision.content;
        *value = row;
        Ok(())
    }
    pub fn reorder(&mut self, order: Vec<K>) -> Result<(), UiCollectionError> {
        if order.len() != self.rows.len()
            || order.iter().any(|k| !self.rows.contains_key(k))
            || order.iter().collect::<HashSet<_>>().len() != order.len()
        {
            return Err(UiCollectionError::InvalidKey);
        }
        self.order = order;
        self.reindex(0);
        Ok(())
    }
    pub fn insert(&mut self, index: usize, key: K, row: R) -> Result<(), UiCollectionError> {
        if index > self.order.len() || self.rows.contains_key(&key) {
            return Err(UiCollectionError::InvalidKey);
        }
        self.revision.content += 1;
        self.order.insert(index, key.clone());
        self.rows.insert(key, (index, self.revision.content, row));
        self.reindex(index + 1);
        Ok(())
    }
    pub fn remove(&mut self, key: &K) -> Option<R> {
        let (index, _, value) = self.rows.remove(key)?;
        self.order.remove(index);
        self.reindex(index);
        Some(value)
    }
    fn reindex(&mut self, start: usize) {
        for (i, k) in self.order.iter().enumerate().skip(start) {
            self.rows.get_mut(k).expect("indexed row").0 = i;
        }
        self.revision.order += 1;
    }
}
impl<K: Clone + Hash + Eq + Send + Sync + 'static, R: Clone + Send + Sync + 'static>
    UiCollectionSource for IndexedCollectionSource<K, R>
{
    type Key = K;
    type Row = R;
    fn revision(&self) -> CollectionRevision {
        self.revision
    }
    fn len(&self) -> usize {
        self.order.len()
    }
    fn key_at(&self, index: usize) -> Option<K> {
        self.order.get(index).cloned()
    }
    fn index_of(&self, key: &K) -> Option<usize> {
        Some(self.rows.get(key)?.0)
    }
    fn project(&self, index: usize, key: &K) -> Result<R, UiCollectionError> {
        self.rows
            .get(key)
            .filter(|r| r.0 == index)
            .map(|r| r.2.clone())
            .ok_or(UiCollectionError::InvalidKey)
    }
    fn row_revision(&self, key: &K) -> u64 {
        self.rows.get(key).map_or(0, |r| r.1)
    }
}
