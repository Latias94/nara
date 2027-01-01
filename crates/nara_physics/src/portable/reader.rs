use super::{Codec, Wire};

/// Borrowed cursor and the receiving world's entity lookup.
pub struct Reader<'a, C: Codec> {
    pub data: &'a [u8],
    pub entities: C::Entities<'a>,
}
impl<C: Codec> Reader<'_, C> {
    pub fn get<T: Wire<C>>(&mut self) -> Result<T, C::Error> {
        T::read(self)
    }

    /// Bound the number of iterations by actual encoded bytes before allocating.
    pub fn count<T: Wire<C>>(&mut self) -> Result<usize, C::Error> {
        let n = self.get::<usize>()?;
        if T::MIN_WIRE_BYTES == 0 || n > self.data.len() / T::MIN_WIRE_BYTES {
            return Err(C::INVALID);
        }
        Ok(n)
    }
    pub(super) fn take<const N: usize>(&mut self) -> Result<[u8; N], C::Error> {
        let (head, tail) = self.data.split_first_chunk::<N>().ok_or(C::INVALID)?;
        self.data = tail;
        Ok(*head)
    }
}
