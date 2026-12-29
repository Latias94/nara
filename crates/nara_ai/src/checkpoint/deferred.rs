//! A persistent radix tree over increasing tick numbers. Each leaf owns one immutable
//! tick. Appending or pruning copies at most 64 branch nodes. Captures clone one Arc.
use super::*;

#[derive(Clone, Default)]
pub(crate) struct Deferred(Option<Arc<Node>>);
struct Node {
    first: Tick,
    last: Tick,
    len: usize,
    digest: [u8; 32],
    data: Data,
}
enum Data {
    Tick(Box<[AiEffect]>),
    Split(Arc<Node>, Arc<Node>),
}
impl Node {
    fn join(left: Arc<Self>, right: Arc<Self>) -> Arc<Self> {
        let mut h = CanonicalHasher::new(b"nara.ai.deferred.split");
        h.update(&left.digest);
        h.update(&right.digest);
        Arc::new(Self {
            first: left.first,
            last: right.last,
            len: left.len + right.len,
            digest: h.finalize(),
            data: Data::Split(left, right),
        })
    }
    fn append(old: &Arc<Self>, leaf: Arc<Self>) -> Arc<Self> {
        // Split at the highest differing bit, independent of earlier retirements.
        if let Data::Split(left, right) = &old.data
            && (old.first.0 ^ old.last.0).leading_zeros()
                == (old.first.0 ^ leaf.last.0).leading_zeros()
        {
            return Self::join(left.clone(), Self::append(right, leaf));
        }
        Self::join(old.clone(), leaf)
    }
    fn drain(node: &Arc<Self>, through: Tick, out: &mut Vec<AiEffect>) -> Option<Arc<Self>> {
        if node.first > through {
            return Some(node.clone());
        }
        match &node.data {
            Data::Tick(edges) => {
                out.extend_from_slice(edges);
                None
            }
            Data::Split(left, right) => match Self::drain(left, through, out) {
                Some(rest) => Some(Self::join(rest, right.clone())),
                None => Self::drain(right, through, out),
            },
        }
    }
}
impl Deferred {
    pub const LIMIT: usize = 1 << 20;
    pub fn last_tick(&self) -> Option<Tick> {
        self.0.as_ref().map(|node| node.last)
    }
    pub fn len(&self) -> usize {
        self.0.as_ref().map_or(0, |n| n.len)
    }
    pub fn digest(&self) -> [u8; 32] {
        self.0.as_ref().map_or([0; 32], |n| n.digest)
    }
    pub fn append(&mut self, edges: &[AiEffect]) -> Result<(), AiError> {
        let Some(first) = edges.first() else {
            return Ok(());
        };
        let tick = first.tick;
        if edges.len() > Self::LIMIT - self.len() {
            return Err(AiError::DeferredCapacity);
        }
        if self.0.as_ref().is_some_and(|n| n.last >= tick) {
            return Err(AiError::InvalidSnapshot);
        }
        let mut size = WireWriter::sizing();
        for e in edges {
            if e.tick != tick {
                return Err(AiError::InvalidSnapshot);
            }
            write_effect(&mut size, e)?;
        }
        let mut bytes = vec![0; size.finish()];
        let mut w = WireWriter::new(&mut bytes);
        for e in edges {
            write_effect(&mut w, e)?;
        }
        let mut h = CanonicalHasher::new(b"nara.ai.deferred.tick");
        h.update(&bytes);
        let leaf = Arc::new(Node {
            first: tick,
            last: tick,
            len: edges.len(),
            digest: h.finalize(),
            data: Data::Tick(edges.into()),
        });
        self.0 = Some(match &self.0 {
            None => leaf,
            Some(root) => Node::append(root, leaf),
        });
        Ok(())
    }
    pub fn drain(&mut self, through: Tick) -> Vec<AiEffect> {
        let mut out = Vec::new();
        self.0 = self
            .0
            .as_ref()
            .and_then(|n| Node::drain(n, through, &mut out));
        out
    }
    pub fn iter(&self) -> impl Iterator<Item = &AiEffect> {
        let mut stack: Vec<_> = self.0.as_deref().into_iter().collect();
        std::iter::from_fn(move || {
            loop {
                match &stack.pop()?.data {
                    Data::Tick(edges) => return Some(edges.iter()),
                    Data::Split(left, right) => {
                        stack.push(right);
                        stack.push(left);
                    }
                }
            }
        })
        .flatten()
    }
}
