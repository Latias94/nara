//! Connected components and seam links shared by shading and atlas generation.
use super::{MeshBuilder3d, Result, budget, gather};

pub(super) struct Components(Vec<usize>);

impl Components {
    pub(super) fn new(count: usize) -> Result<Self> {
        let mut parents = Vec::new();
        parents.try_reserve_exact(count)?;
        parents.extend(0..count);
        Ok(Self(parents))
    }

    pub(super) fn root(&mut self, mut index: usize) -> usize {
        while self.0[index] != index {
            self.0[index] = self.0[self.0[index]];
            index = self.0[index];
        }
        index
    }

    pub(super) fn join(&mut self, first: usize, second: usize) {
        let (first, second) = (self.root(first), self.root(second));
        self.0[first.max(second)] = first.min(second);
    }
}

pub(super) fn edges(vertices: [u32; 3]) -> impl Iterator<Item = (usize, usize)> {
    [(0, 1), (1, 2), (2, 0)]
        .into_iter()
        .map(move |(start, end)| {
            if vertices[start] < vertices[end] {
                (start, end)
            } else {
                (end, start)
            }
        })
}

pub(super) fn merge_seams<T: Copy>(
    values: &mut [T],
    pairs: impl Iterator<Item = (usize, usize)>,
    merge: impl Fn(&mut T, T),
) -> Result<()> {
    let mut pairs = pairs.peekable();
    if pairs.peek().is_none() {
        return Ok(());
    }
    let mut components = Components::new(values.len())?;
    for (a, b) in pairs {
        components.join(a, b);
    }
    for i in 0..values.len() {
        let root = components.root(i);
        if i != root {
            let v = values[i];
            merge(&mut values[root], v);
        }
    }
    for i in 0..values.len() {
        values[i] = values[components.root(i)];
    }
    Ok(())
}

impl MeshBuilder3d {
    // Split each source vertex once per connected fan or chart. Keep seam links
    // only between copies in the same component, in their original reduction order.
    pub(super) fn split_by_component(
        &mut self,
        components: impl Iterator<Item = usize>,
    ) -> Result<Vec<usize>> {
        let mut copies = std::collections::HashMap::new();
        let mut sources = Vec::new();
        let mut keys = Vec::new();
        let mut indices = Vec::new();
        indices.try_reserve_exact(self.indices.len())?;
        for (&id, key) in self.indices.iter().zip(components) {
            copies.try_reserve(1)?;
            let index = match copies.entry((id, key)) {
                std::collections::hash_map::Entry::Occupied(e) => *e.get(),
                std::collections::hash_map::Entry::Vacant(e) => {
                    budget(sources.len() + 1, self.indices.len())?;
                    sources.try_reserve(1)?;
                    keys.try_reserve(1)?;
                    sources.push(id);
                    keys.push(key);
                    *e.insert((sources.len() - 1) as u32)
                }
            };
            indices.push(index);
        }
        budget(sources.len(), indices.len())?;
        let mut seams = Vec::new();
        let mut ordered = Vec::new();
        if !self.seams.is_empty() {
            ordered.try_reserve_exact(copies.len())?;
            ordered.extend(copies.iter().map(|(&key, &index)| (key, index)));
            ordered.sort_unstable();
        }
        for &(a, b) in &self.seams {
            let start = ordered.partition_point(|&((id, _), _)| id < a);
            for &((_, key), first) in ordered[start..].iter().take_while(|row| row.0.0 == a) {
                if let Some(&second) = copies.get(&(b, key)) {
                    seams.try_reserve(1)?;
                    seams.push((first, second));
                }
            }
        }
        let mut vertices = Vec::new();
        vertices.try_reserve_exact(sources.len())?;
        vertices.extend(sources.iter().map(|&i| self.vertices[i as usize]));
        let tangents = gather(&self.tangents, &sources)?;
        let aux = gather(&self.aux, &sources)?;
        self.uv1 = gather(&self.uv1, &sources)?;
        self.aux = aux;
        self.tangents = tangents;
        self.vertices = vertices;
        self.indices = indices;
        self.seams = seams;
        Ok(keys)
    }
}
